mod console;

use homectl_server::{enroll, init, reset_admin, start, Config, Enrolled, KdfParams, Res};
use std::{collections::HashMap, io::Write, path::Path, process::ExitCode, time::Duration};

const USAGE: &str = "\
homectl-server init --data DIR
    создать ключ, базу и администратора (пароль с консоли или из stdin)
homectl-server reset-admin --data DIR
    новый пароль и новый TOTP, все входы в панель закрываются; машины, токены LLM и ключ остаются
homectl-server enroll --data DIR --name ИМЯ [--ttl-h 1..24] [--token-file ФАЙЛ]
    зарегистрировать машину; без --ttl-h токен живёт 15 минут
homectl-server --data DIR [--panel 127.0.0.1:7080] [--agents 127.0.0.1:7081]
    [--public-node-url wss://node.example.com/agent] [--public-panel-url https://panel.example.com]
    [--public-link-windows https://example.com/pc] [--public-link-linux https://example.com/linux]
    [--public-link-android https://example.com/android]
        короткие адреса, с которых прокси переадресует на /get, /get/linux и /get/android панели
    [--android-apk ФАЙЛ]    приложение для Android, его можно заменить без перезапуска
    [--max-file-gb 2] [--quota-gb 8]    предел одного файла и всех входных файлов (столько же на артефакты)";

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

struct Flags(HashMap<String, String>);

impl Flags {
    fn parse(mut args: impl Iterator<Item = String>, known: &[&str]) -> Res<Self> {
        let mut map = HashMap::new();
        while let Some(flag) = args.next() {
            if !known.contains(&flag.as_str()) {
                return Err(format!("незнакомый параметр {flag}\n{USAGE}").into());
            }
            let value = args.next().ok_or_else(|| format!("{flag}: нет значения"))?;
            map.insert(flag, value);
        }
        Ok(Self(map))
    }

    fn need(&self, flag: &str) -> Res<&str> {
        let value = self.0.get(flag).map(String::as_str);
        Ok(value.ok_or_else(|| format!("нужен {flag}\n{USAGE}"))?)
    }
}

fn run() -> Res<()> {
    let mut args = std::env::args().skip(1).peekable();
    match args.peek().map(String::as_str) {
        Some("-h" | "--help") => {
            println!("{USAGE}");
            Ok(())
        }
        Some(command @ ("init" | "reset-admin")) => {
            let set = if command == "init" { init } else { reset_admin };
            let flags = Flags::parse(args.skip(1), &["--data"])?;
            let data = Path::new(flags.need("--data")?);
            let admin = set(data, &console::read_password()?, KdfParams::default())?;
            println!("Секрет TOTP: {}", admin.secret_base32());
            println!("{}", admin.otpauth());
            println!("Больше он показан не будет.");
            Ok(())
        }
        Some("enroll") => cmd_enroll(&Flags::parse(
            args.skip(1),
            &["--data", "--name", "--ttl-h", "--token-file"],
        )?),
        _ => serve(&Flags::parse(
            args,
            &[
                "--data",
                "--panel",
                "--agents",
                "--public-node-url",
                "--public-panel-url",
                "--public-link-windows",
                "--public-link-linux",
                "--public-link-android",
                "--android-apk",
                "--max-file-gb",
                "--quota-gb",
            ],
        )?),
    }
}

fn cmd_enroll(flags: &Flags) -> Res<()> {
    let ttl = match flags.0.get("--ttl-h") {
        None => Duration::from_secs(15 * 60),
        Some(v) => match v.parse::<u64>() {
            Ok(h @ 1..=24) => Duration::from_secs(h * 3600),
            _ => return Err("--ttl-h: от 1 до 24".into()),
        },
    };
    let token = match flags.0.get("--token-file") {
        Some(path) => Some(std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?),
        None => None,
    };
    let token = token.as_deref().map(str::trim);
    match enroll(
        Path::new(flags.need("--data")?),
        flags.need("--name")?,
        ttl,
        token,
    )? {
        Enrolled::Connect { line, loopback } => {
            if loopback {
                let _ = writeln!(
                    std::io::stderr(),
                    "внимание: адрес в строке локальный, она подойдёт только этому компьютеру; \
                     перезапустите сервер с --public-node-url"
                );
            }
            println!("{line}")
        }
        Enrolled::OwnToken { server_key } => {
            println!("Токен принят. Ключ сервера: {server_key}")
        }
    }
    Ok(())
}

fn serve(flags: &Flags) -> Res<()> {
    let mut config = Config::new(flags.need("--data")?);
    if let Some(v) = flags.0.get("--panel") {
        config.panel = v.parse().map_err(|e| format!("--panel: {e}"))?;
    }
    if let Some(v) = flags.0.get("--agents") {
        config.agents = v.parse().map_err(|e| format!("--agents: {e}"))?;
    }
    for (flag, limit) in [
        ("--max-file-gb", &mut config.limits.file),
        ("--quota-gb", &mut config.limits.total),
    ] {
        if let Some(v) = flags.0.get(flag) {
            *limit = match v.parse::<u64>() {
                Ok(gb @ 1..=65536) => gb << 30,
                _ => return Err(format!("{flag}: целое число от 1").into()),
            };
        }
    }
    config.public_node_url = flags.0.get("--public-node-url").cloned();
    config.android_apk = flags.0.get("--android-apk").map(Into::into);
    config.public_panel_url = flags.0.get("--public-panel-url").cloned();
    for system in ["windows", "linux", "android"] {
        if let Some(url) = flags.0.get(&format!("--public-link-{system}")) {
            config.public_links.insert(system.into(), url.clone());
        }
    }
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let server = start(config).await?;
            let _ = writeln!(
                std::io::stderr(),
                "панель {}, агенты {}",
                server.panel_addr,
                server.agents_addr
            );
            stop_signal().await;
            server.stop().await;
            Ok(())
        })
}

async fn stop_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        if let Ok(mut term) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = term.recv() => {}
                _ = tokio::signal::ctrl_c() => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}
