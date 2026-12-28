//! Подпись манифестов. Запускается только на основном ПК, где лежит ключ.

mod keyfile;
mod private;
mod prompt;

use base64::{engine::general_purpose::STANDARD, Engine};
use homectl_manifest::{embedded_key, public_key, sha256_hex, sign, verify_signature_with};
use homectl_manifest::{Component, Manifest, MAX_BINARY, MAX_MANIFEST};
use std::{
    collections::HashMap,
    fs::{self, File},
    io::{Read, Write},
    path::Path,
    process::ExitCode,
};

const USAGE: &str = "\
homectl-sign keygen --out ФАЙЛ [--no-passphrase]
homectl-sign pubkey --key ФАЙЛ
homectl-sign sign --key ФАЙЛ --binary ФАЙЛ --template ФАЙЛ --version X.Y.Z --target ТРОЙКА --out КАТАЛОГ
homectl-sign verify --manifest ФАЙЛ --signature ФАЙЛ --binary ФАЙЛ --component agent|module --name ИМЯ [--pubkey BASE64]

Пароль ключа спрашивается в консоли; если stdin не консоль, берётся его первая строка.
--no-passphrase хранит ключ открытым, только для тестов.
pubkey печатает значение для HOMECTL_SIGN_PUBKEY.
verify без --pubkey берёт ключ, вшитый при сборке.";

type Res<T> = Result<T, String>;

fn main() -> ExitCode {
    let args: Vec<String> = match std::env::args_os()
        .skip(1)
        .map(|a| a.into_string())
        .collect()
    {
        Ok(a) => a,
        Err(_) => return fail("аргумент не в UTF-8"),
    };
    match run(&args) {
        Ok(text) => {
            println!("{text}");
            ExitCode::SUCCESS
        }
        Err(e) => fail(&e),
    }
}

fn fail(e: &str) -> ExitCode {
    eprintln!("{e}");
    ExitCode::FAILURE
}

fn run(args: &[String]) -> Res<String> {
    let command = args.first().ok_or(USAGE)?.as_str();
    let (required, optional): (&[&str], &[&str]) = match command {
        "keygen" => (&["--out"], &[]),
        "pubkey" => (&["--key"], &[]),
        "sign" => (
            &[
                "--key",
                "--binary",
                "--template",
                "--version",
                "--target",
                "--out",
            ],
            &[],
        ),
        "verify" => (
            &[
                "--manifest",
                "--signature",
                "--binary",
                "--component",
                "--name",
            ],
            &["--pubkey"],
        ),
        _ => return Err(USAGE.into()),
    };
    let mut o: HashMap<&str, &str> = HashMap::new();
    let mut rest = args[1..].to_vec();
    let before = rest.len();
    if command == "keygen" {
        rest.retain(|a| a != "--no-passphrase");
    }
    let open_key = rest.len() != before;
    for pair in rest.chunks(2) {
        let [name, value] = pair else {
            return Err(format!("нет значения у {}\n\n{USAGE}", pair[0]));
        };
        if !required.contains(&name.as_str()) && !optional.contains(&name.as_str()) {
            return Err(format!("лишний аргумент {name}\n\n{USAGE}"));
        }
        if o.insert(name, value).is_some() {
            return Err(format!("{name} указан дважды"));
        }
    }
    if let Some(name) = required.iter().find(|n| !o.contains_key(**n)) {
        return Err(format!("нужен {name}\n\n{USAGE}"));
    }
    match command {
        "keygen" => keygen(o["--out"], open_key),
        "pubkey" => Ok(STANDARD.encode(public_key(&read_key(o["--key"])?))),
        "sign" => sign_binary(&o),
        _ => verify(&o),
    }
}

fn keygen(out: &str, open_key: bool) -> Res<String> {
    let path = Path::new(out);
    // До ввода пароля, чтобы не спрашивать зря; от гонки защищает create_new.
    if path.symlink_metadata().is_ok() {
        return Err(format!("{out}: уже существует"));
    }
    let password = if open_key {
        None
    } else {
        Some(prompt::new_password()?)
    };
    let mut secret = [0u8; 32];
    getrandom::fill(&mut secret).map_err(|e| format!("нет случайных чисел: {e}"))?;
    let text = keyfile::encode(&secret, password.as_deref(), keyfile::COST)?;
    private::create(path)
        .and_then(|mut f| f.write_all(text.as_bytes()).and_then(|()| f.sync_all()))
        .map_err(|e| format!("{out}: {e}"))?;
    Ok(STANDARD.encode(public_key(&secret)))
}

fn read_limited(path: &str, limit: u64) -> Res<Vec<u8>> {
    let mut data = Vec::new();
    File::open(path)
        .and_then(|f| f.take(limit + 1).read_to_end(&mut data))
        .map_err(|e| format!("{path}: {e}"))?;
    if data.len() as u64 > limit {
        return Err(format!("{path}: больше {limit} байт"));
    }
    Ok(data)
}

fn read_key(path: &str) -> Res<[u8; 32]> {
    let text = read_limited(path, 1024)?;
    keyfile::decode(&text, prompt::password).map_err(|e| format!("{path}: {e}"))
}

fn sign_binary(o: &HashMap<&str, &str>) -> Res<String> {
    let secret = read_key(o["--key"])?;
    let binary = read_limited(o["--binary"], MAX_BINARY)?;
    let template = read_limited(o["--template"], MAX_MANIFEST as u64)?;
    let mut json: serde_json::Map<String, serde_json::Value> =
        serde_json::from_slice(&template).map_err(|e| format!("{}: {e}", o["--template"]))?;
    json.insert("version".into(), o["--version"].into());
    json.insert("target".into(), o["--target"].into());
    json.insert("size".into(), binary.len().into());
    json.insert("sha256".into(), sha256_hex(&binary).into());
    let manifest = serde_json::to_vec(&json).map_err(|e| e.to_string())?;
    // Подписать можно только то, что агент и сервер потом примут.
    let parsed = Manifest::parse(&manifest).map_err(|e| e.to_string())?;
    let signature = sign(&secret, &manifest);
    verify_signature_with(&public_key(&secret), &manifest, &signature)
        .map_err(|e| e.to_string())?;

    let dir = Path::new(o["--out"]);
    let write = |name: &str, data: &[u8]| {
        let path = dir.join(name);
        fs::write(&path, data).map_err(|e| format!("{}: {e}", path.display()))
    };
    fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    write("manifest.json", &manifest)?;
    write("manifest.sig", signature.as_bytes())?;
    Ok(format!(
        "{} {} {} {}",
        parsed.name, parsed.version, parsed.target, parsed.sha256
    ))
}

fn verify(o: &HashMap<&str, &str>) -> Res<String> {
    let key = match o.get("--pubkey") {
        Some(k) => STANDARD
            .decode(k)
            .ok()
            .and_then(|k| k.try_into().ok())
            .ok_or("--pubkey: нужен base64 от 32 байт")?,
        None => embedded_key().ok_or("в сборке нет ключа, укажите --pubkey")?,
    };
    let manifest = read_limited(o["--manifest"], MAX_MANIFEST as u64)?;
    let signature = read_limited(o["--signature"], 128)?;
    let signature = std::str::from_utf8(&signature).map_err(|e| e.to_string())?;
    let component = match o["--component"] {
        "agent" => Component::Agent,
        "module" => Component::Module,
        _ => return Err("--component: agent или module".into()),
    };
    let m = Manifest::open_with(&key, &manifest, signature, component, o["--name"])
        .map_err(|e| e.to_string())?;
    let binary = File::open(o["--binary"]).map_err(|e| format!("{}: {e}", o["--binary"]))?;
    m.check_binary(binary).map_err(|e| e.to_string())?;
    Ok(format!("верно: {} {} {}", m.name, m.version, m.target))
}
