//! Установщик одним файлом: к программе дописаны настройки подключения (docs/design.md, «Установщик»).
//!
//! Компьютер сначала подключается прямо из памяти и только после `welcome` получает программу
//! и ключ. Поэтому отказ не оставляет следов, а приглашение на диск не попадает.

use crate::{
    endpoint::{self, Endpoint},
    invalid,
    link::{Greeting, Link},
    log,
    modules::has_user,
    net::{self, Notifier},
    place::Place,
    runner::{self, HANDSHAKE},
    service,
    session::random_up_to,
    setup::{self, Options},
    sysinfo, PRODUCT, VERSION,
};
use homectl_proto::setup::{decode, Setup, MAX_TAIL};
use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    sync::Arc,
    time::{Duration, Instant},
};

const PAUSE_MIN: Duration = Duration::from_secs(1);
const PAUSE_MAX: Duration = Duration::from_secs(10);

/// Разговор с человеком у экрана.
pub trait Ui {
    fn say(&mut self, text: &str);
    fn confirm(&mut self, question: &str) -> bool;
}

/// Машина, которую сервер уже принял.
pub struct Machine {
    pub key: [u8; 32],
    pub endpoints: Vec<Endpoint>,
}

#[derive(Debug, PartialEq)]
pub enum End {
    Done,
    /// Дальше работает новое окно с правами администратора.
    HandedOver,
}

/// Настройки из конца файла программы и длина самой программы.
pub fn split(f: &mut File) -> io::Result<(Option<Setup>, u64)> {
    let size = f.metadata()?.len();
    let mut tail = Vec::new();
    f.seek(SeekFrom::Start(size.saturating_sub(MAX_TAIL as u64)))?;
    f.take(MAX_TAIL as u64).read_to_end(&mut tail)?;
    match decode(&tail) {
        Ok(Some((setup, cut))) => Ok((Some(setup), size - cut as u64)),
        Ok(None) => Ok((None, size)),
        Err(e) => Err(invalid(format!("{e}, скачайте файл заново"))),
    }
}

/// Настройки, с которыми запущена эта программа.
pub fn own() -> io::Result<Option<Setup>> {
    Ok(split(&mut File::open(std::env::current_exe()?)?)?.0)
}

/// `may_elevate`: можно ли просить права администратора.
pub fn run(setup: &Setup, o: &Options, may_elevate: bool, ui: &mut dyn Ui) -> io::Result<End> {
    ui.say(&format!(
        "{PRODUCT} {VERSION}: подключение этого компьютера к вашему серверу\n"
    ));
    let endpoints = check(setup)?;
    if already_installed(o, ui)? {
        return Ok(End::Done);
    }
    if !sysinfo::privileged() {
        if ask_rights(may_elevate, ui) {
            return Ok(End::HandedOver);
        }
        let question = "Установить только для текущего пользователя? \
                        Компьютер будет доступен, лишь пока этот пользователь в системе.";
        if !ui.confirm(question) {
            return Err(io::Error::other("ничего не установлено"));
        }
    }
    // Всё, что может помешать установке, выясняется до того, как потрачено приглашение.
    setup::check_free(o)?;
    let machine = enroll(endpoints, setup.t.as_deref(), PAUSE_MIN, ui)?;
    ui.say("Сервер принял компьютер, устанавливаю...");
    loop {
        // Пока владелец сверял код, агента могли поставить из другого окна.
        if already_installed(o, ui)? {
            return Ok(End::Done);
        }
        let Err(e) = setup::install_machine(o, &machine, ui) else {
            return Ok(End::Done);
        };
        ui.say(&format!("Не удалось установить: {e}"));
        if !ui.confirm("Попробовать ещё раз?") {
            return Err(io::Error::other(
                "программа не установлена; лишнюю запись об этом компьютере удалите в панели",
            ));
        }
    }
}

fn check(setup: &Setup) -> io::Result<Vec<Endpoint>> {
    let mut list: Vec<_> = setup.e.iter().map(Endpoint::from).collect();
    let token = setup.t.as_ref();
    if endpoint::check(&list).is_err() || token.is_some_and(|t| t.is_empty() || t.len() > 512) {
        return Err(invalid(
            "настройки в файле установщика не подходят, скачайте файл заново",
        ));
    }
    list.sort_by_key(|e| e.priority);
    Ok(list)
}

fn already_installed(o: &Options, ui: &mut dyn Ui) -> io::Result<bool> {
    #[cfg(unix)]
    if let Some(user) = o.of_sudo_user() {
        ui.say(&format!(
            "{PRODUCT} уже стоит у пользователя {user}, ничего не изменено.\n\
             Чтобы поставить службу, сначала удалите программу: запустите эту программу от {user} с -uninstall."
        ));
        return Ok(true);
    }
    let Some(p) = o.installed()? else {
        return Ok(false);
    };
    ui.say(&format!(
        "{PRODUCT} на этом компьютере уже стоит, ничего не изменено.\n  \
         {} {}: {}\n  программа: {}\n\
         Чтобы подключить компьютер заново, сначала удалите программу: запустите этот файл с -uninstall.",
        p.kind(),
        p.name,
        service::state(&p),
        p.exe().display()
    ));
    Ok(true)
}

/// `true`: права дали, и установку продолжит другое окно.
#[cfg(windows)]
fn ask_rights(may_elevate: bool, ui: &mut dyn Ui) -> bool {
    if may_elevate {
        ui.say("Сейчас Windows спросит разрешение на изменения, ответьте «Да».");
        match crate::win::run_elevated(NO_ELEVATE) {
            Ok(true) => return true,
            Ok(false) => {}
            Err(e) => ui.say(&format!(
                "Windows не дала запустить программу с правами администратора: {e}\n\
                 Если файл лежит на сетевом диске, скопируйте его на этот компьютер."
            )),
        }
    }
    ui.say("Прав администратора нет, поэтому службу поставить нельзя.");
    false
}

#[cfg(unix)]
fn ask_rights(_: bool, ui: &mut dyn Ui) -> bool {
    let exe = std::env::current_exe().unwrap_or_default();
    let exe = exe.to_string_lossy().replace('\'', r"'\''");
    ui.say(&format!(
        "Чтобы поставить службу, нужны права root. Запустите так:\n  sudo '{exe}'\n"
    ));
    false
}

/// Аргумент новому окну: права уже спрашивали, второй раз не надо.
pub const NO_ELEVATE: &str = "--no-elevate";

/// Подключает машину с новым ключом, который пока есть только в памяти.
/// Ошибка значит, что сервер отказал и человек больше не пробует.
pub fn enroll(
    endpoints: Vec<Endpoint>,
    token: Option<&str>,
    pause: Duration,
    ui: &mut dyn Ui,
) -> io::Result<Machine> {
    let key = homectl_noise::generate_keypair()
        .map_err(io::Error::other)?
        .private;
    let mut e = Enroll {
        endpoints: &endpoints,
        token,
        key,
        pause,
        notifier: Arc::new(Notifier::new()?),
        code: None,
        trouble: false,
        ui,
    };
    while let Some(code) = e.until_answer() {
        let (text, again) = refusal(&code, token.is_some());
        e.ui.say(&text);
        if !again || !e.ui.confirm("Попробовать ещё раз?") {
            return Err(io::Error::other(
                "компьютер не подключён, ничего не установлено",
            ));
        }
        e.code = None;
    }
    Ok(Machine { key, endpoints })
}

/// Что сказать человеку и есть ли смысл повторять.
fn refusal(code: &str, invited: bool) -> (String, bool) {
    let text = match code {
        "pair_denied" => "Владелец отклонил подключение этого компьютера.",
        "pair_expired" => "Время вышло: подключение никто не подтвердил.",
        "pair_busy" => "Подтверждения ждёт слишком много компьютеров. Подождите несколько минут.",
        "bad_token" | "unknown_device" if invited => {
            return (
                "Приглашение в этом файле больше не действует: владелец его отозвал. \
                 Скачайте новый файл в панели."
                    .into(),
                false,
            )
        }
        "bad_token" | "unknown_device" => {
            return (
                "Сервер не принимает подключение по коду. Обновите сервер.".into(),
                false,
            )
        }
        "proto_unsupported" => {
            return (
                "Файл установщика устарел. Скачайте новый в панели.".into(),
                false,
            )
        }
        other => return (format!("Сервер отказал: {}.", log::clean(other, 64)), true),
    };
    (text.into(), true)
}

struct Enroll<'a> {
    endpoints: &'a [Endpoint],
    token: Option<&'a str>,
    key: [u8; 32],
    pause: Duration,
    notifier: Arc<Notifier>,
    /// Код, который уже на экране.
    code: Option<String>,
    /// Об обрыве уже сказано.
    trouble: bool,
    ui: &'a mut dyn Ui,
}

impl Enroll<'_> {
    /// `None`: сервер принял машину, иначе код отказа. Обрывы пережидает.
    fn until_answer(&mut self) -> Option<String> {
        self.ui.say("Подключаюсь к серверу...");
        let mut pause = self.pause;
        loop {
            let since = Instant::now();
            let mut why = None;
            for ep in self.endpoints {
                match self.attempt(ep) {
                    Ok(answer) => return answer,
                    Err(e) => why = Some(e),
                }
            }
            if let Some(e) = why.filter(|_| !self.trouble) {
                self.trouble = true;
                self.ui.say(&format!(
                    "Связи с сервером нет ({e}). Пробую снова, окно не закрывайте."
                ));
            }
            // Соединение, которое держалось, не повод ждать дольше.
            if since.elapsed() > PAUSE_MAX {
                pause = self.pause;
            }
            self.notifier.sleep(random_up_to(pause));
            pause = (pause * 2).min(PAUSE_MAX);
        }
    }

    fn attempt(&mut self, ep: &Endpoint) -> io::Result<Option<String>> {
        let server = ep.server_key()?;
        let ws = net::connect(ep, self.notifier.clone(), HANDSHAKE)?;
        let mut link = Link::handshake(Box::new(ws), &self.key, &server, HANDSHAKE)?;
        let mut hello = runner::hello();
        hello.user_session = has_user(service::default_user().as_deref());
        hello.enroll_token = self.token.map(Into::into);
        hello.pair = self.token.is_none();
        let mut greeting = link.greet(hello, HANDSHAKE)?;
        loop {
            match greeting {
                Greeting::Welcome(_) => {
                    link.close();
                    return Ok(None);
                }
                Greeting::Reject(r) => {
                    link.close();
                    return Ok(Some(r.code));
                }
                Greeting::Pair(p) => {
                    self.show(&p.code, p.expires_in_s);
                    greeting = link.decision()?;
                }
            }
        }
    }

    fn show(&mut self, code: &str, expires_in_s: u64) {
        let code = log::clean(code, 16);
        let was_trouble = std::mem::take(&mut self.trouble);
        if self.code.as_ref() == Some(&code) {
            if was_trouble {
                self.ui.say("Связь восстановлена, код прежний.");
            }
            return;
        }
        let minutes = expires_in_s.div_ceil(60).min(24 * 60);
        self.ui.say(&format!(
            "\n  Компьютер: {}\n  Код:\n\n{}\n\
             Откройте панель {PRODUCT}, сверьте код и подтвердите подключение.\n\
             Код действует {minutes} мин. Окно не закрывайте.\n",
            sysinfo::hostname(),
            big(&code)
        ));
        self.code = Some(code);
    }
}

/// Код крупно, чтобы его было видно через комнату. Не из одних цифр: как есть.
fn big(code: &str) -> String {
    /// Строки рисунка сверху вниз, по три бита.
    const DIGITS: [[u8; 5]; 10] = [
        [7, 5, 5, 5, 7],
        [2, 6, 2, 2, 7],
        [7, 1, 7, 4, 7],
        [7, 1, 7, 1, 7],
        [5, 5, 7, 1, 1],
        [7, 4, 7, 1, 7],
        [7, 4, 7, 5, 7],
        [7, 1, 1, 1, 1],
        [7, 5, 7, 5, 7],
        [7, 5, 7, 1, 7],
    ];
    let digit = |c: char| c.to_digit(10).map(|d| DIGITS[d as usize]);
    let digits: Option<Vec<_>> = code.chars().map(digit).collect();
    let Some(digits) = digits.filter(|d| !d.is_empty() && d.len() <= 8) else {
        return format!("  {code}\n");
    };
    let mut out = String::new();
    for row in 0..5 {
        out.push_str("  ");
        for d in &digits {
            for bit in [4, 2, 1] {
                let on = d[row] & bit != 0;
                out.push_str(if on { "██" } else { "  " });
            }
            out.push_str("   ");
        }
        out.truncate(out.trim_end().len());
        out.push('\n');
    }
    // И обычным текстом: не каждый шрифт умеет рисовать блоки.
    out + &format!("\n  {code}\n")
}

impl From<&homectl_proto::setup::Endpoint> for Endpoint {
    fn from(e: &homectl_proto::setup::Endpoint) -> Self {
        Self {
            url: e.u.clone(),
            key: e.k.clone(),
            priority: e.p,
        }
    }
}

impl Options {
    /// Под `sudo` каталог вызвавшего пользователя уже не свой, а второй агент ему не нужен.
    #[cfg(unix)]
    fn of_sudo_user(&self) -> Option<String> {
        let user = service::default_user()?;
        let name = self.service_name.as_deref();
        let dir = crate::modules::home(&user)?
            .join(".local/share")
            .join(name.unwrap_or(crate::place::DEFAULT_NAME));
        dir.join("install.json").exists().then_some(user)
    }

    /// Готовая установка для системы или для этого пользователя. Прерванная на полпути не в счёт:
    /// иначе её было бы не доделать.
    fn installed(&self) -> io::Result<Option<Place>> {
        for service in [true, false] {
            if let Some(p) = self.at(service)? {
                if p.exe().exists() && service::exists(&p)? {
                    return Ok(Some(p));
                }
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn code_is_drawn() {
        let text = big("41");
        let rows: Vec<_> = text.lines().collect();
        assert_eq!(rows[0], "  ██  ██     ██");
        assert_eq!(rows[4], "      ██   ██████");
        assert!(text.ends_with("\n  41\n"));
        assert_eq!(big("12ab"), "  12ab\n");
        assert_eq!(big(""), "  \n");
    }

    #[test]
    fn refusals_are_explained() {
        for code in ["pair_denied", "pair_expired", "pair_busy", "new_code"] {
            assert!(refusal(code, false).1, "{code}");
        }
        assert!(!refusal("bad_token", true).1);
        assert!(!refusal("proto_unsupported", false).1);
        assert!(!refusal("a\x1b[2J", false).0.contains('\x1b'));
    }
}
