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
    own::Own,
    place::Place,
    runner::{self, HANDSHAKE},
    service,
    session::random_up_to,
    setup::{self, Options},
    state::Known,
    sysinfo, PRODUCT, VERSION,
};
use homectl_proto::setup::Setup;
use std::{
    io,
    path::Path,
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
    /// Всё сделало новое окно с правами администратора.
    HandedOver,
}

/// С чем запущен установщик.
pub struct Start<'a> {
    pub own: &'a Own,
    pub options: &'a Options,
    /// Можно ли просить права администратора.
    pub may_elevate: bool,
    /// Чьё окно попросило права: SID пользователя Windows.
    pub from_user: Option<&'a str>,
    /// В том окне на вопрос об удалении уже ответили «да».
    pub remove: bool,
}

/// Кем машина станет после установки.
pub(crate) enum Identity<'a> {
    /// Прежней.
    Keep,
    Connect(&'a str),
    Accepted(&'a Machine),
}

pub fn run(s: &Start, ui: &mut dyn Ui) -> io::Result<End> {
    let (setup, o) = (s.own.setup.as_ref(), s.options);
    let setup = setup.ok_or_else(|| invalid("в файле нет настроек подключения"))?;
    ui.say(&format!(
        "{PRODUCT} {VERSION}: подключение этого компьютера к вашему серверу\n"
    ));
    let endpoints = check(setup)?;
    if let Some(user) = o.at_other_user(s.from_user) {
        ui.say(&format!(
            "{PRODUCT} уже стоит у пользователя {user}, ничего не изменено.\n\
             Чтобы поставить программу для всего компьютера, запустите этот файл \
             от имени {user} и согласитесь её удалить."
        ));
        return Ok(End::Done);
    }
    if let Some(p) = o.installed()? {
        if !s.remove && !setup::is_working(&p) && wake(s, &p, ui) {
            return Ok(End::HandedOver);
        }
        return offer_removal(s, &p, ui);
    }
    if s.remove {
        ui.say("Программа уже удалена.");
        return Ok(End::Done);
    }
    let service = sysinfo::privileged();
    let broken_user = o.broken(false)?.is_some();
    if service && o.broken(true)?.is_none() && broken_user {
        return Err(io::Error::other(
            "программа стояла только для этого пользователя и повреждена; \
             запустите этот файл без прав администратора, и она восстановится",
        ));
    }
    let only_user = !service && broken_user && o.at(true)?.is_none();
    if !service && !only_user {
        if ask_rights(s, false, ui) {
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
    let old = match o.broken(service)? {
        Some(old) => match revive(&old, &endpoints, ui)? {
            Some(plan) => Some(plan),
            None if ui.confirm("Подключить этот компьютер заново?") => {
                None
            }
            None => {
                ui.say("Ничего не изменено.");
                return Ok(End::Done);
            }
        },
        None => None,
    };
    let plan = match old {
        Some(plan) => plan,
        None => {
            let m = enroll(endpoints, setup.t.as_deref(), PAUSE_MIN, ui)?;
            ui.say("Сервер принял компьютер, устанавливаю...");
            Plan::New(m)
        }
    };
    let mut tried = false;
    loop {
        // Пока владелец сверял код, агента могли поставить из другого окна. Своя неудачная
        // попытка тоже могла оставить программу: её надо довести до конца.
        if let Some(p) = o.installed()? {
            if !(tried && o.has_key(p.service, plan.key())?) {
                describe(&p, ui);
                return Ok(End::Done);
            }
        }
        tried = true;
        let identity = match &plan {
            Plan::Keep(_) => Identity::Keep,
            Plan::New(m) | Plan::Moved(m) => Identity::Accepted(m),
        };
        let Err(e) = setup::install_machine(o, identity, s.own, ui) else {
            break;
        };
        ui.say(&format!("Не удалось установить: {e}"));
        if !ui.confirm("Попробовать ещё раз?") {
            let left = matches!(o.installed(), Ok(Some(_)));
            return Err(io::Error::other(match plan {
                _ if left => {
                    "программа установлена, но не работает; чтобы попробовать позже, \
                     запустите этот файл ещё раз"
                }
                Plan::New(_) => {
                    "программа не установлена; лишнюю запись об этом компьютере удалите в панели"
                }
                _ => "программа не установлена",
            }));
        }
    }
    if setup.t.is_some() && s.own.is_on_builtin_disk() {
        offer_delete(s.own, ui);
    }
    Ok(End::Done)
}

/// Программа стоит, но не работает: удаление стёрло бы её ключ и запреты, поэтому сначала запуск.
/// `true`: этим занялось новое окно с правами администратора.
fn wake(s: &Start, p: &Place, ui: &mut dyn Ui) -> bool {
    ui.say("Программа уже стоит, но не работает.");
    let privileged = sysinfo::privileged();
    if p.service && !privileged {
        return ask_rights(s, false, ui);
    }
    if !p.service && privileged {
        // Агент пользователя получил бы права администратора.
        ui.say("Чтобы запустить её, откройте этот файл без прав администратора.\n");
        return false;
    }
    ui.say("Запускаю её...");
    match setup::wake(p) {
        Ok(true) => ui.say("Программа снова работает, компьютер на связи.\n"),
        Ok(false) => ui
            .say("Программа снова работает, но связи с сервером пока нет. Она подключится сама.\n"),
        Err(e) => ui.say(&format!(
            "Запустить не удалось: {e}\nПри удалении сотрутся и её ключ, и настройки.\n"
        )),
    }
    false
}

/// Этим файлом вор подключил бы украденный компьютер заново.
fn offer_delete(own: &Own, ui: &mut dyn Ui) {
    let question = "\nС этим файлом к вашему серверу можно подключить любой компьютер. \
                    Удалить файл отсюда?";
    if !ui.confirm(question) {
        return;
    }
    match own.delete() {
        Ok(()) if cfg!(windows) => ui.say("Файл удалится, когда вы закроете это окно."),
        Ok(()) => ui.say("Файл удалён."),
        Err(e) => ui.say(&format!("Удалить не вышло ({e}), удалите файл сами.")),
    }
}

enum Plan {
    /// Прежний ключ и прежние адреса.
    Keep([u8; 32]),
    /// Прежний ключ, адреса из файла: по прежним сервер не ответил.
    Moved(Machine),
    New(Machine),
}

impl Plan {
    fn key(&self) -> &[u8; 32] {
        match self {
            Self::Keep(key) => key,
            Self::Moved(m) | Self::New(m) => &m.key,
        }
    }
}

/// Ключ и настройки целы, а программы нет. `None`: прежний ключ больше не годится.
fn revive(old: &Known, fresh: &[Endpoint], ui: &mut dyn Ui) -> io::Result<Option<Plan>> {
    ui.say(
        "Программа с этого компьютера пропала (её мог удалить антивирус), но её ключ и настройки \
         целы. Восстанавливаю.",
    );
    let known = &old.config.endpoints;
    if !known.iter().any(|a| fresh.iter().any(|b| a.key == b.key)) {
        ui.say("Раньше этот компьютер был подключён к другому серверу.");
        return Ok(None);
    }
    let notifier = Arc::new(Notifier::new()?);
    for (list, is_known) in [(known.as_slice(), true), (fresh, false)] {
        let mut e = Enroll {
            endpoints: list,
            token: old.config.enroll_token.as_deref(),
            pair: false,
            key: old.key,
            pause: PAUSE_MIN,
            notifier: notifier.clone(),
            code: None,
            trouble: false,
            ui: &mut *ui,
        };
        let Some(answer) = list.iter().find_map(|ep| e.attempt(ep).ok()) else {
            continue;
        };
        return Ok(match answer.as_deref() {
            Some("revoked" | "unknown_device" | "bad_token") => {
                ui.say(
                    "Владелец отключил этот компьютер, прежний ключ больше не действует. \
                     Продолжать стоит, только если это ваш компьютер.",
                );
                None
            }
            None if !is_known => Some(Plan::Moved(Machine {
                key: old.key,
                endpoints: fresh.into(),
            })),
            // Остальные отказы временные, с ними разберётся сам агент.
            _ => Some(Plan::Keep(old.key)),
        });
    }
    ui.say("Сервер сейчас не отвечает, программа подключится позже сама.");
    Ok(Some(Plan::Keep(old.key)))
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

fn describe(p: &Place, ui: &mut dyn Ui) {
    ui.say(&format!(
        "{PRODUCT} на этом компьютере уже стоит.\n  {} {}: {}\n  программа: {}\n",
        p.kind(),
        p.name,
        service::state(p),
        p.exe().display()
    ));
}

fn offer_removal(s: &Start, p: &Place, ui: &mut dyn Ui) -> io::Result<End> {
    if !s.remove {
        describe(p, ui);
        if !ui.confirm("Удалить программу с этого компьютера?") {
            ui.say("Ничего не изменено.");
            return Ok(End::Done);
        }
    }
    if p.service && !sysinfo::privileged() {
        if ask_rights(s, true, ui) {
            return Ok(End::HandedOver);
        }
        return Err(io::Error::other(
            "программа не удалена: нужны права администратора",
        ));
    }
    setup::uninstall(p)?;
    ui.say(
        "Чтобы подключить компьютер снова, запустите этот файл ещё раз. \
         Прежнюю запись о нём удалите в панели.",
    );
    Ok(End::Done)
}

/// `true`: права дали, и всё остальное сделало другое окно.
#[cfg(windows)]
fn ask_rights(s: &Start, remove: bool, ui: &mut dyn Ui) -> bool {
    if s.may_elevate {
        ui.say("Сейчас Windows спросит разрешение на изменения, ответьте «Да».");
        let sid = crate::win::my_sid().ok();
        let mut extra = vec![NO_ELEVATE];
        extra.extend(sid.iter().flat_map(|sid| [FROM_USER, sid]));
        extra.extend(remove.then_some(REMOVE));
        match crate::win::run_elevated(&s.own.path, &extra) {
            Ok(true) => return true,
            Ok(false) => {}
            Err(e) => ui.say(&format!(
                "Windows не дала запустить программу с правами администратора: {e}\n\
                 Если файл лежит на сетевом диске, скопируйте его на этот компьютер."
            )),
        }
    }
    ui.say("Прав администратора нет, а для службы они нужны.");
    false
}

#[cfg(unix)]
fn ask_rights(s: &Start, _: bool, ui: &mut dyn Ui) -> bool {
    let exe = s.own.path.to_string_lossy().replace('\'', r"'\''");
    ui.say(&format!(
        "Для службы нужны права root. Запустите так:\n  sudo '{exe}'\n"
    ));
    false
}

/// Аргументы новому окну. Права уже спрашивали, второй раз не надо.
pub const NO_ELEVATE: &str = "--no-elevate";
pub const FROM_USER: &str = "--from-user";
pub const REMOVE: &str = "--remove";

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
        pair: token.is_none(),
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
        "pair_off" => {
            "Подключение по коду выключено в панели, включите его в разделе «Установщик»."
        }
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
    pair: bool,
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
        hello.pair = self.pair;
        hello.temporary = true;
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
    /// Установка другого пользователя, от чьего имени просили права: у `sudo` это тот, кто его
    /// вызвал, у Windows тот, чьё окно спросило администратора. Второй агент ему не нужен.
    fn at_other_user(&self, from_user: Option<&str>) -> Option<String> {
        #[cfg(unix)]
        let (user, dir) = {
            let _ = from_user;
            let user = service::default_user()?;
            let home = crate::modules::home(&user)?;
            (user, home.join(".local/share"))
        };
        #[cfg(windows)]
        let (user, dir) = {
            let sid = from_user.filter(|s| crate::win::my_sid().is_ok_and(|me| me != *s))?;
            let home = crate::win::profile_dir(sid)?;
            let user = home.file_name()?.to_string_lossy().into_owned();
            (user, home.join(r"AppData\Local"))
        };
        self.is_under(&dir).then_some(user)
    }

    /// Стоит ли программа в каталоге пользователя. Запись без программы это обломки.
    fn is_under(&self, dir: &Path) -> bool {
        let name = self.service_name.as_deref();
        let dir = dir.join(name.unwrap_or(crate::place::DEFAULT_NAME));
        crate::place::program_in(&dir).is_some_and(|exe| exe.is_file())
    }

    /// Ставилась ли эта установка с таким ключом.
    fn has_key(&self, service: bool, key: &[u8; 32]) -> io::Result<bool> {
        Ok(self.broken(service)?.is_some_and(|k| k.key == *key))
    }

    /// Готовая установка для системы или для этого пользователя.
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

    /// Ключ и настройки установки, от которой остались только они.
    fn broken(&self, service: bool) -> io::Result<Option<Known>> {
        Ok(self.data(service)?.known())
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
    fn other_user_is_checked() {
        let dir = std::env::temp_dir().join(format!("homectl-other-{}", std::process::id()));
        let o = Options::default();
        assert!(!o.is_under(&dir));
        let program = dir.join("homectl");
        std::fs::create_dir_all(&program).unwrap();
        let place = Place {
            service: false,
            name: "homectl".into(),
            bin: "node".into(),
            program: program.clone(),
            data: program,
        };
        place.save().unwrap();
        // Обломки прежней установки ставить не мешают.
        let debris = o.is_under(&dir);
        std::fs::write(place.exe(), "").unwrap();
        let found = o.is_under(&dir);
        std::fs::write(place.file(), r#"{"service":false,"bin_name":"../x"}"#).unwrap();
        let planted = o.is_under(&dir);
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(!debris && found && !planted);
        // Свой SID это не другой пользователь, а подложенный текст никуда не ведёт.
        #[cfg(windows)]
        for sid in [crate::win::my_sid().unwrap().as_str(), r"S-1-5\..\..", ""] {
            assert_eq!(o.at_other_user(Some(sid)), None, "{sid}");
        }
    }

    #[test]
    fn refusals_are_explained() {
        for code in [
            "pair_denied",
            "pair_expired",
            "pair_busy",
            "pair_off",
            "new_code",
        ] {
            assert!(refusal(code, false).1, "{code}");
        }
        assert!(!refusal("bad_token", true).1);
        assert!(!refusal("proto_unsupported", false).1);
        assert!(!refusal("a\x1b[2J", false).0.contains('\x1b'));
    }
}
