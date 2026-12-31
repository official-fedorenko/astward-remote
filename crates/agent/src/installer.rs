//! Установщик одним файлом: к программе дописаны настройки подключения (docs/design.md, «Установщик»).
//!
//! Компьютер сначала подключается прямо из памяти и только после `welcome` получает программу
//! и ключ. Поэтому отказ не оставляет следов, а приглашение на диск не попадает.

use crate::{
    embed::Host,
    endpoint::{self, Endpoint},
    invalid,
    link::{Greeting, Link},
    log,
    modules::has_user,
    net::{self, Notifier},
    own::Own,
    place::Place,
    runner::{self, Stopper, HANDSHAKE},
    service,
    session::random_up_to,
    setup::{self, Options},
    state::Known,
    sysinfo, PRODUCT, VERSION,
};
use homectl_proto::{msg::Hello, setup::Setup};
use std::{
    io,
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

const PAUSE_MIN: Duration = Duration::from_secs(1);
const PAUSE_MAX: Duration = Duration::from_secs(10);

/// Разговор с человеком у экрана. Без переопределений это текстовый режим.
pub trait Ui {
    fn is_window(&self) -> bool {
        false
    }
    fn say(&mut self, text: &str);
    fn confirm(&mut self, question: &str) -> bool;
    /// Ошибка, после которой можно попробовать ещё раз.
    fn again(&mut self, error: &str) -> bool {
        self.say(error);
        self.confirm("Попробовать ещё раз?")
    }
    /// Что происходит сейчас. Текстовый режим говорит об этом сам.
    fn status(&mut self, _text: &str, _detail: &str, _can_cancel: bool) {}
    /// Сейчас Windows спросит про права администратора.
    #[cfg(windows)]
    fn before_rights(&mut self) {
        self.say("Сейчас Windows спросит разрешение на изменения, ответьте «Да».");
    }
    /// Права дали: дальше говорит окно другой программы.
    #[cfg(windows)]
    fn hand_over(&mut self, _to: &crate::win::Elevated) {}
    fn code(&mut self, code: &str, hostname: &str, minutes: u64) {
        self.say(&format!(
            "\n  Компьютер: {hostname}\n  Код:\n\n{}\n\
             Откройте панель {PRODUCT}, сверьте код и подтвердите подключение.\n\
             Код действует {minutes} мин. Окно не закрывайте.\n",
            big(code)
        ));
    }
    fn done(&mut self, text: &str) {
        self.say(&format!("\n{text}"));
    }
    fn tell(&mut self, heading: &str, text: &str) {
        self.say(&format!("{heading}\n{text}"));
    }
    /// Программа стоит. `true`: человек решил её удалить.
    fn wants_removal(&mut self, state: &str, details: &str) -> bool {
        self.say(&format!("{state}\n{details}"));
        self.confirm("Удалить программу с этого компьютера?")
    }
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
    /// Новое окно не справилось и само об этом сказало.
    Told,
}

/// Код выхода: не вышло, и человек об этом уже прочёл. Единицу даёт и диспетчер задач.
pub const TOLD: u8 = 3;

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

const NEED_RIGHTS: &str = "нужны права администратора, ничего не установлено";
const NOT_REMOVED: &str = "нужны права администратора, программа не удалена";

pub fn run(s: &Start, ui: &mut dyn Ui) -> io::Result<End> {
    let (setup, o) = (s.own.setup.as_ref(), s.options);
    let setup = setup.ok_or_else(|| invalid("в файле нет настроек подключения"))?;
    ui.say(&format!(
        "{PRODUCT} {VERSION}: подключение этого компьютера к вашему серверу\n"
    ));
    let endpoints = check(setup)?;
    if let Some(user) = o.at_other_user(s.from_user) {
        ui.tell(
            &format!("{PRODUCT} уже стоит у пользователя {user}, ничего не изменено."),
            &format!(
                "Чтобы поставить программу для всего компьютера, запустите этот файл \
                 от имени {user} и согласитесь её удалить."
            ),
        );
        return Ok(End::Done);
    }
    // Ключ установки, которая стоит, но не запускается.
    let mut damaged = None;
    let mut damaged_user = false;
    if let Some(p) = o.installed()? {
        let state = if s.remove || setup::is_working(&p) {
            format!("{PRODUCT} уже установлен и работает.")
        } else {
            match wake(s, &p, ui)? {
                Wake::HandedOver(end) => return Ok(end),
                Wake::State(text) => text,
                Wake::Damaged => String::new(),
            }
        };
        if !state.is_empty() {
            return offer_removal(s, &p, &state, ui);
        }
        damaged = Some(o.key(p.service)?);
        damaged_user = !p.service;
    }
    if s.remove {
        ui.tell("Программа уже удалена.", "");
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
    // Повреждённую установку пользователя чинят без прав, даже если её ключ потерян: окно
    // с правами отправило бы обратно.
    let only_user = !service && (damaged_user || broken_user && o.at(true)?.is_none());
    if !service && !only_user {
        if ui.is_window() {
            if s.may_elevate {
                return ask_rights(s, false, ui)?.ok_or_else(|| io::Error::other(NEED_RIGHTS));
            }
            // Окну, которое уже получило права, ставить без них нельзя. Иначе это
            // `--no-elevate` из командной строки: только для пользователя.
            if s.from_user.is_some() {
                return Err(io::Error::other(NEED_RIGHTS));
            }
        } else {
            if let Some(end) = ask_rights(s, false, ui)? {
                return Ok(end);
            }
            let question = "Установить только для текущего пользователя? \
                            Компьютер будет доступен, лишь пока этот пользователь в системе.";
            if !ui.confirm(question) {
                return Err(io::Error::other("ничего не установлено"));
            }
        }
    }
    ui.status("Подключаюсь к серверу…", "", true);
    // Всё, что может помешать установке, выясняется до того, как потрачено приглашение.
    setup::check_free(o)?;
    let old = match o.broken(service)? {
        Some(old) => match revive(&old, &endpoints, ui)? {
            Ok(plan) => Some(plan),
            Err(why) => {
                if !ui.confirm(&format!("{why}\nПодключить этот компьютер заново?"))
                {
                    ui.say("Ничего не изменено.");
                    return Ok(End::Done);
                }
                None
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
    let (place, online) = loop {
        ui.status("Устанавливаю…", "", false);
        // Пока владелец сверял код, агента могли поставить из другого окна. Своя неудачная
        // попытка тоже могла оставить программу: её надо довести до конца. То же с той,
        // что не запустилась в начале.
        if let Some(p) = o.installed()? {
            let key = o.key(p.service)?;
            let ours = tried && key == Some(*plan.key()) || damaged == Some(key);
            if !ours {
                ui.tell(&format!("{PRODUCT} уже установлен."), &describe(&p));
                return Ok(End::Done);
            }
        }
        tried = true;
        let identity = match &plan {
            Plan::Keep(_) => Identity::Keep,
            Plan::New(m) | Plan::Moved(m) => Identity::Accepted(m),
        };
        let e = match setup::install_machine(o, identity, s.own, ui) {
            Ok(r) => break r,
            Err(e) => e,
        };
        let left = matches!(o.installed(), Ok(Some(_)));
        let after = match plan {
            _ if left => {
                "программа установлена, но не работает; чтобы попробовать позже, \
                 запустите этот файл ещё раз"
            }
            Plan::New(_) => {
                "программа не установлена; лишнюю запись об этом компьютере удалите в панели"
            }
            _ => "программа не установлена",
        };
        let mut text = format!("Не удалось установить: {e}");
        if ui.is_window() {
            text += &format!("\n\nЕсли закрыть окно: {after}.");
        }
        if !ui.again(&text) {
            return Err(io::Error::other(after));
        }
    };
    // При починке файл не тратится.
    if matches!(plan, Plan::New(_)) {
        delete_file(s.own, &place, ui);
    }
    ui.done(if online {
        "Готово, компьютер подключён."
    } else {
        "Программа установлена, но связи с сервером пока нет. Она подключится сама."
    });
    Ok(End::Done)
}

enum Wake {
    /// Этим занялось новое окно с правами администратора.
    HandedOver(End),
    State(String),
    /// Не запускается: ставить заново с прежним ключом.
    Damaged,
}

/// Программа стоит, но не работает.
fn wake(s: &Start, p: &Place, ui: &mut dyn Ui) -> io::Result<Wake> {
    ui.say("Программа уже стоит, но не работает. Запускаю её...");
    let privileged = sysinfo::privileged();
    if p.service && !privileged {
        if let Some(end) = ask_rights(s, false, ui)? {
            return Ok(Wake::HandedOver(end));
        }
        return Err(io::Error::other(
            "программа стоит, но не работает; чтобы запустить её, нужны права администратора",
        ));
    }
    if !p.service && privileged {
        // Агент пользователя получил бы права администратора.
        return Err(io::Error::other(
            "программа стоит, но не работает; чтобы запустить её, \
             откройте этот файл без прав администратора",
        ));
    }
    ui.status(
        "Программа уже стоит, но не работает.",
        "Запускаю её…",
        false,
    );
    Ok(match setup::wake(p) {
        Ok(true) => Wake::State(format!("{PRODUCT} снова работает, компьютер на связи.")),
        Ok(false) => Wake::State(format!(
            "{PRODUCT} снова работает, но связи с сервером пока нет. Она появится сама."
        )),
        Err(e) => {
            ui.say(&format!("Запустить не удалось: {e}"));
            Wake::Damaged
        }
    })
}

/// Этим файлом вор подключил бы украденный компьютер заново. На съёмном диске он остаётся:
/// владелец носит его с собой.
fn delete_file(own: &Own, place: &Place, ui: &mut dyn Ui) {
    if !own.is_on_builtin_disk() {
        return;
    }
    match own.delete() {
        Ok(()) if cfg!(windows) => ui.say("Файл установщика сейчас удалится."),
        Ok(()) => ui.say("Файл установщика удалён."),
        Err(e) => {
            ui.say(&format!("Файл установщика удалить не вышло: {e}"));
            #[cfg(windows)]
            {
                log::to_file(crate::state::Data::log_path(&place.data));
                crate::log!("файл установщика удалить не вышло: {e}");
                log::close_file();
            }
            #[cfg(unix)]
            let _ = place;
        }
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

/// Ключ и настройки целы, а программы нет или она не запускается.
/// Внутри `Err`: почему прежний ключ больше не годится.
fn revive(
    old: &Known,
    fresh: &[Endpoint],
    ui: &mut dyn Ui,
) -> io::Result<Result<Plan, &'static str>> {
    ui.say(
        "Программа на этом компьютере пропала или повреждена, но её ключ и настройки целы. \
         Восстанавливаю.",
    );
    let known = &old.config.endpoints;
    if !known.iter().any(|a| fresh.iter().any(|b| a.key == b.key)) {
        return Ok(Err(
            "Раньше этот компьютер был подключён к другому серверу.",
        ));
    }
    let stop = Stopper::new()?;
    for (list, is_known) in [(known.as_slice(), true), (fresh, false)] {
        let mut e = Enroll {
            host: None,
            endpoints: list,
            token: old.config.enroll_token.as_deref(),
            pair: false,
            key: old.key,
            pause: PAUSE_MIN,
            notifier: stop.notifier(),
            stop: stop.clone(),
            code: None,
            trouble: false,
            ui: &mut *ui,
        };
        let Some(answer) = list.iter().find_map(|ep| e.attempt(ep).ok()) else {
            continue;
        };
        return Ok(match answer.as_deref() {
            Some("revoked" | "unknown_device" | "bad_token") => Err(
                "Владелец отключил этот компьютер, прежний ключ больше не действует. \
                 Продолжать стоит, только если это ваш компьютер.",
            ),
            None if !is_known => Ok(Plan::Moved(Machine {
                key: old.key,
                endpoints: fresh.into(),
            })),
            // Остальные отказы временные, с ними разберётся сам агент.
            _ => Ok(Plan::Keep(old.key)),
        });
    }
    ui.say("Сервер сейчас не отвечает, программа подключится позже сама.");
    Ok(Ok(Plan::Keep(old.key)))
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

fn describe(p: &Place) -> String {
    format!(
        "  {} {}: {}\n  программа: {}\n",
        p.kind(),
        p.name,
        service::state(p),
        p.exe().display()
    )
}

fn offer_removal(s: &Start, p: &Place, state: &str, ui: &mut dyn Ui) -> io::Result<End> {
    if !s.remove && !ui.wants_removal(state, &describe(p)) {
        ui.say("Ничего не изменено.");
        return Ok(End::Done);
    }
    if p.service && !sysinfo::privileged() {
        if let Some(end) = ask_rights(s, true, ui)? {
            return Ok(end);
        }
        return Err(io::Error::other(NOT_REMOVED));
    }
    ui.status("Удаляю программу…", "", false);
    setup::uninstall(p)?;
    ui.tell(
        "Программа удалена с этого компьютера.",
        "Чтобы подключить компьютер снова, запустите этот файл ещё раз. \
         Прежнюю запись о нём удалите в панели.",
    );
    Ok(End::Done)
}

/// `Some`: права дали, и всё остальное сделало другое окно. В окне отказ можно повторить сразу,
/// а если человек закрыл его, это ошибка. В текстовом режиме отказ это `None`.
#[cfg(windows)]
fn ask_rights(s: &Start, remove: bool, ui: &mut dyn Ui) -> io::Result<Option<End>> {
    let need = if remove { NOT_REMOVED } else { NEED_RIGHTS };
    if !s.may_elevate {
        if ui.is_window() {
            return Err(io::Error::other(need));
        }
        ui.say("Прав администратора нет, а для службы они нужны.");
        return Ok(None);
    }
    let sid = crate::win::my_sid().ok();
    let mut extra = vec![NO_ELEVATE];
    extra.extend(sid.iter().flat_map(|sid| [FROM_USER, sid]));
    extra.extend(remove.then_some(REMOVE));
    loop {
        ui.before_rights();
        let why = match crate::win::run_elevated(&s.own.path, &extra) {
            Ok(Some(child)) => {
                ui.hand_over(&child);
                let code = child.finish()?;
                match code {
                    0 => return Ok(Some(End::HandedOver)),
                    c if c == u32::from(TOLD) => return Ok(Some(End::Told)),
                    _ => {}
                }
                // Сказать человеку об этом больше некому.
                return Err(io::Error::other(format!(
                    "окно с правами администратора неожиданно закрылось (код {code:#x}), \
                     работа могла остаться незаконченной; запустите этот файл ещё раз, \
                     и он проверит, что успело сделаться"
                )));
            }
            Ok(None) => String::new(),
            Err(e) => format!(
                "\nWindows не дала запустить программу с правами администратора: {e}\n\
                 Если файл лежит на сетевом диске, скопируйте его на этот компьютер."
            ),
        };
        if !ui.is_window() {
            ui.say(&format!(
                "Прав администратора нет, а для службы они нужны.{why}"
            ));
            return Ok(None);
        }
        if !ui.again(&crate::cli::sentence(&format!("{need}{why}"))) {
            return Err(io::Error::other(need));
        }
    }
}

#[cfg(unix)]
fn ask_rights(s: &Start, _: bool, ui: &mut dyn Ui) -> io::Result<Option<End>> {
    let exe = s.own.path.to_string_lossy().replace('\'', r"'\''");
    ui.say(&format!(
        "Для службы нужны права root. Запустите так:\n  sudo '{exe}'\n"
    ));
    Ok(None)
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
    enroll_as(None, Stopper::new()?, endpoints, token, pause, ui)
}

/// `host`: сведения о машине от приложения, в которое встроен агент. `stop` прерывает попытки.
pub fn enroll_as(
    host: Option<&Host>,
    stop: Stopper,
    endpoints: Vec<Endpoint>,
    token: Option<&str>,
    pause: Duration,
    ui: &mut dyn Ui,
) -> io::Result<Machine> {
    let key = homectl_noise::generate_keypair()
        .map_err(io::Error::other)?
        .private;
    let mut e = Enroll {
        host,
        endpoints: &endpoints,
        token,
        pair: token.is_none(),
        key,
        pause,
        notifier: stop.notifier(),
        stop,
        code: None,
        trouble: false,
        ui,
    };
    while let Some(code) = e.until_answer()? {
        let (text, again) = refusal(&code, token.is_some());
        let nothing = "компьютер не подключён, ничего не установлено";
        if !again {
            return Err(io::Error::other(format!("{text}\n{nothing}")));
        }
        if !e.ui.again(&text) {
            return Err(io::Error::other(nothing));
        }
        e.code = None;
    }
    Ok(Machine { key, endpoints })
}

/// Что сказать человеку и есть ли смысл повторять.
fn refusal(code: &str, invited: bool) -> (String, bool) {
    let text = match code {
        "pair_denied" => "Владелец отклонил подключение.",
        "pair_expired" => "Время вышло: подключение никто не подтвердил.",
        "pair_busy" => "Подтверждения ждёт слишком много устройств. Подождите несколько минут.",
        "pair_off" => {
            "Подключение по коду выключено в панели, включите его в разделе «Установщик»."
        }
        "bad_token" | "unknown_device" if invited => {
            return (
                "Приглашение в этом файле больше не действует: владелец его отозвал. \
                 Скачайте файл заново."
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
        "link_busy" => {
            "За последний час подключилось слишком много новых устройств. Попробуйте через час."
        }
        "proto_unsupported" => return ("Этот файл устарел. Скачайте его заново.".into(), false),
        other => return (format!("Сервер отказал: {}.", log::clean(other, 64)), true),
    };
    (text.into(), true)
}

struct Enroll<'a> {
    host: Option<&'a Host>,
    endpoints: &'a [Endpoint],
    token: Option<&'a str>,
    pair: bool,
    key: [u8; 32],
    pause: Duration,
    stop: Stopper,
    notifier: Arc<Notifier>,
    /// Код, который уже на экране.
    code: Option<String>,
    /// Об обрыве уже сказано.
    trouble: bool,
    ui: &'a mut dyn Ui,
}

impl Enroll<'_> {
    /// `None`: сервер принял машину, иначе код отказа. Обрывы пережидает, ошибка только при отмене.
    fn until_answer(&mut self) -> io::Result<Option<String>> {
        self.ui.say("Подключаюсь к серверу...");
        self.ui.status("Подключаюсь к серверу…", "", true);
        let mut pause = self.pause;
        loop {
            let since = Instant::now();
            let mut why = None;
            for ep in self.endpoints {
                if self.stop.is_set() {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                match self.attempt(ep) {
                    Ok(answer) => return Ok(answer),
                    Err(e) => why = Some(e),
                }
            }
            if let Some(e) = why.filter(|_| !self.trouble) {
                self.trouble = true;
                self.ui.say(&format!(
                    "Связи с сервером нет ({e}). Пробую снова, окно не закрывайте."
                ));
                let detail = format!("Пробую снова. Причина: {e}");
                self.ui.status("Связи с сервером нет", &detail, true);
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
        let mut hello = match self.host {
            Some(host) => host.hello(String::new()),
            None => Hello {
                user_session: has_user(service::default_user().as_deref()),
                ..runner::hello()
            },
        };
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
                    greeting = link.decision(&self.stop)?;
                }
            }
        }
    }

    fn show(&mut self, code: &str, expires_in_s: u64) {
        let code = log::clean(code, 16);
        let was_trouble = std::mem::take(&mut self.trouble);
        let is_same = self.code.as_ref() == Some(&code);
        if is_same && !self.ui.is_window() {
            if was_trouble {
                self.ui.say("Связь восстановлена, код прежний.");
            }
            return;
        }
        let minutes = expires_in_s.div_ceil(60).min(24 * 60);
        self.ui.code(&code, &sysinfo::hostname(), minutes);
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

    fn key(&self, service: bool) -> io::Result<Option<[u8; 32]>> {
        Ok(self.broken(service)?.map(|k| k.key))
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
