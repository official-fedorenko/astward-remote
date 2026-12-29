use super::*;

const SECRET: [u8; 32] = [7; 32];
const BINARY: &[u8] = b"binary body";

fn text() -> String {
    format!(
        r#"{{"component":"module","name":"files","version":"0.1.0","api":1,
 "target":"x86_64-pc-windows-msvc","size":{},"sha256":"{}","title":"Файлы","future":[1],
 "actions":[{{"name":"list","args":[{{"name":"path","type":"string","required":true}}]}},
  {{"name":"stat","dangerous":false,"input":null,"channel":"dedicated"}}]}}"#,
        BINARY.len(),
        sha256_hex(BINARY)
    )
}

fn parse(s: &str) -> Result<Manifest, Error> {
    Manifest::parse(s.as_bytes())
}

#[test]
fn defaults_and_unknown_fields() {
    let mut m = parse(&text()).unwrap();
    assert!(m.action("list").unwrap().dangerous);
    assert!(!m.action("stat").unwrap().dangerous);
    assert_eq!(m.action("stat").unwrap().channel, Channel::Dedicated);
    assert!(m.action("list").unwrap().args[0].required);
    m.mark_unsigned();
    assert!(m.action("stat").unwrap().dangerous);
}

#[test]
fn live_and_secret() {
    let with = |live: &str, arg: &str| {
        let t = text()
            .replacen("\"name\":\"stat\"", &format!("\"name\":\"stat\"{live}"), 1)
            .replacen("\"required\":true", &format!("\"required\":true{arg}"), 1);
        parse(&t)
    };
    let live = r#","interactive":true,"live":"later""#;
    let m = with(live, r#","secret":true,"show":["do","to_x"]"#).unwrap();
    let arg = &m.action("list").unwrap().args[0];
    assert!(arg.secret && arg.show == ["do", "to_x"]);
    assert_eq!(m.action("stat").unwrap().live.as_deref(), Some("later"));
    let plain = serde_json::to_string(&with("", "").unwrap()).unwrap();
    for new in ["live", "secret", "show"] {
        assert!(!plain.contains(new), "{new}");
    }
    assert!(with(r#","live":"screen""#, "").is_err(), "не интерактивное");
    assert!(with(r#","interactive":true,"live":"a\nb""#, "").is_err());
    assert!(with("", r#","show":["do"]"#).is_err(), "show без secret");
    assert!(with("", r#","secret":true,"show":["a b"]"#).is_err());
    let many = format!(
        ",\"secret\":true,\"show\":[{}]",
        vec!["\"a\""; 65].join(",")
    );
    assert!(with("", &many).is_err());
}

#[test]
fn rejects_bad_fields() {
    let t = text();
    let hash = sha256_hex(BINARY);
    for (from, to) in [
        ("\"files\"", "\"core\""),
        ("\"files\"", "\"../x\""),
        ("\"files\"", "\"Files\""),
        ("\"files\"", "\"nul\""),
        ("\"files\"", "\"a_b\""),
        ("\"files\"", "\"com1\""),
        ("\"files\"", "\"\""),
        ("0.1.0", "0.1"),
        ("\"api\":1", "\"api\":0"),
        ("\"api\":1,", ""),
        ("x86_64-pc-windows-msvc", "windows"),
        ("\"size\":11", "\"size\":0"),
        ("\"size\":11", "\"size\":99999999999"),
        ("\"size\":11", "\"size\":-1"),
        (hash.as_str(), hash.to_uppercase().as_str()),
        (hash.as_str(), "ab"),
        ("\"stat\"", "\"list\""),
        ("\"type\":\"string\"", "\"type\":\"float\""),
        ("Файлы", "a\\u0000b"),
        ("\"name\":\"files\"", "\"name\":\"files\",\"name\":\"x\""),
        ("\"component\":\"module\"", "\"component\":\"agent\""),
    ] {
        assert!(t.contains(from), "{from}");
        assert!(parse(&t.replacen(from, to, 1)).is_err(), "{from} -> {to}");
    }
    assert!(parse(&format!("{t}{}", " ".repeat(MAX_MANIFEST))).is_err());
    assert!(parse(&"[".repeat(20_000)).is_err());
}

#[test]
fn newer_api_is_reported() {
    let t = text()
        .replace("\"api\":1", "\"api\":2")
        .replace("\"type\":\"string\"", "\"type\":\"new\"");
    assert_eq!(parse(&t), Err(Error::ApiTooNew(2)));
}

#[test]
fn agent_manifest() {
    let t = format!(
        r#"{{"component":"agent","name":"agent","version":"0.2.0","target":"x86_64-unknown-linux-musl","size":1,"sha256":"{}"}}"#,
        "0".repeat(64)
    );
    assert_eq!(parse(&t).unwrap().component, Component::Agent);
    assert!(parse(&t.replace("\"name\":\"agent\"", "\"name\":\"files\"")).is_err());
}

#[test]
fn versions() {
    let ordered = [
        "0.9.9",
        "1.0.0-alpha",
        "1.0.0-alpha.1",
        "1.0.0-alpha.beta",
        "1.0.0-beta.2",
        "1.0.0-beta.11",
        "1.0.0-beta.99999999999999999999999",
        "1.0.0-rc.1",
        "1.0.0",
        "1.0.10",
        "1.2.0",
        "10.0.0",
    ]
    .map(|s| s.parse::<Version>().unwrap());
    assert!(ordered.windows(2).all(|w| w[0] < w[1]));
    let v = |s: &str| s.parse::<Version>();
    assert_eq!(v("1.0.0+a").unwrap(), v("1.0.0+b").unwrap());
    assert_eq!(v("1.0.0-a-b+x.01").unwrap().to_string(), "1.0.0-a-b+x.01");
    for bad in [
        "",
        "1",
        "1.2",
        "1.2.3.4",
        "01.2.3",
        "1.2.3-",
        "1.2.3-01",
        "1.2.3+",
        "v1.2.3",
        "1.+2.3",
        " 1.2.3",
        "1.2.3-a..b",
        "99999999999999999999.0.0",
    ] {
        assert!(v(bad).is_err(), "{bad}");
    }
}

#[test]
fn targets() {
    let same = |a, b| target_matches(a, b);
    assert!(same("x86_64-pc-windows-msvc", "x86_64-pc-windows-gnu"));
    assert!(same(
        "x86_64-unknown-linux-musl",
        "x86_64-unknown-linux-gnu"
    ));
    assert!(same(
        "armv7-unknown-linux-musleabihf",
        "armv7-unknown-linux-gnueabihf"
    ));
    assert!(!same("x86_64-pc-windows-msvc", "x86_64-unknown-linux-gnu"));
    assert!(!same("aarch64-pc-windows-msvc", "x86_64-pc-windows-msvc"));
    assert!(!same("aarch64-linux-android", "aarch64-unknown-linux-gnu"));
    assert!(!same(
        "x86_64-unknown-linux-gnux32",
        "x86_64-unknown-linux-gnu"
    ));
    assert!(!same("", ""));
    assert!(same(host_target(), host_target()));
}

#[test]
fn signature_is_strict_and_over_exact_bytes() {
    let t = text();
    let key = public_key(&SECRET);
    let sig = sign(&SECRET, t.as_bytes());
    let check = |m: &str, s: &str| verify_signature_with(&key, m.as_bytes(), s);
    assert_eq!(check(&t, &sig), Ok(()));
    assert_eq!(check(&t, &format!("{sig}\r\n")), Ok(()));
    // Тот же JSON с лишним пробелом: уже другой документ.
    assert_eq!(check(&format!("{t} "), &sig), Err(Error::BadSignature));
    assert_eq!(
        check(&t.replace("0.1.0", "0.1.1"), &sig),
        Err(Error::BadSignature)
    );
    for i in 0..sig.len() - 2 {
        let mut s = sig.clone().into_bytes();
        s[i] = if s[i] == b'A' { b'B' } else { b'A' };
        assert!(check(&t, std::str::from_utf8(&s).unwrap()).is_err(), "{i}");
    }
    assert!(check(&t, "").is_err());
    let other = public_key(&[8; 32]);
    assert!(verify_signature_with(&other, t.as_bytes(), &sig).is_err());
}

#[test]
fn signature_needs_prefix() {
    use base64::{engine::general_purpose::STANDARD, Engine};
    use ed25519_dalek::Signer;
    let raw = ed25519_dalek::SigningKey::from_bytes(&SECRET).sign(text().as_bytes());
    let sig = STANDARD.encode(raw.to_bytes());
    assert!(verify_signature_with(&public_key(&SECRET), text().as_bytes(), &sig).is_err());
}

#[test]
fn weak_key_is_rejected() {
    use base64::{engine::general_purpose::STANDARD, Engine};
    // Ключ и R: единица группы, S = 0. Обычная проверка приняла бы это для любого текста.
    let mut key = [0u8; 32];
    key[0] = 1;
    let mut sig = [0u8; 64];
    sig[0] = 1;
    assert!(verify_signature_with(&key, b"anything", &STANDARD.encode(sig)).is_err());
}

#[test]
fn embedded_key_matches_build() {
    let sig = sign(&SECRET, text().as_bytes());
    let got = verify_signature(text().as_bytes(), &sig);
    match embedded_key() {
        None => assert_eq!(got, Err(Error::NoKey)),
        Some(_) => assert_eq!(got, Err(Error::BadSignature)),
    }
}

#[test]
fn binary_check() {
    let m = parse(&text()).unwrap();
    assert_eq!(m.check_binary(BINARY), Ok(()));
    assert_eq!(m.check_binary(&b"Binary body"[..]), Err(Error::WrongHash));
    assert_eq!(m.check_binary(&b"binary bod"[..]), Err(Error::WrongSize));
    assert_eq!(m.check_binary(&b"binary body!"[..]), Err(Error::WrongSize));
    assert_eq!(m.check_binary(std::io::repeat(0)), Err(Error::WrongSize));
}

#[test]
fn open_checks_identity() {
    let t = text();
    let key = public_key(&SECRET);
    let sig = sign(&SECRET, t.as_bytes());
    let open = |c, n| Manifest::open_with(&key, t.as_bytes(), &sig, c, n);
    assert!(open(Component::Module, "files").is_ok());
    assert_eq!(open(Component::Module, "exec"), Err(Error::WrongIdentity));
    assert_eq!(open(Component::Agent, "files"), Err(Error::WrongIdentity));
    assert_eq!(open(Component::Agent, "agent"), Err(Error::WrongIdentity));
    assert!(Manifest::open(t.as_bytes(), &sig, Component::Module, "files").is_err());
}
