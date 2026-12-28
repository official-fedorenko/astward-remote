#![cfg(feature = "cli")]
//! Настоящий homectl-sign: ключ создаётся во временном каталоге и живёт один тест.

#[path = "../../../tools/test_program.rs"]
mod test_program;

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};
use test_program::program;

struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("homectl-подпись-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Dir(dir)
    }
    fn path(&self, name: &str) -> String {
        self.0.join(name).to_str().unwrap().to_owned()
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn run(args: &[&str]) -> Result<String, String> {
    run_with(args, "")
}

fn run_with(args: &[&str], stdin: &str) -> Result<String, String> {
    let mut child = Command::new(program("homectl-sign"))
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Программа может выйти, не читая пароль.
    let _ = child.stdin.take().unwrap().write_all(stdin.as_bytes());
    let out = child.wait_with_output().unwrap();
    let text = |b: Vec<u8>| String::from_utf8(b).unwrap().trim().to_owned();
    if out.status.success() {
        Ok(text(out.stdout))
    } else {
        Err(text(out.stderr))
    }
}

fn flip(path: &str) {
    let mut data = fs::read(path).unwrap();
    let mid = data.len() / 2;
    data[mid] ^= 1;
    fs::write(path, data).unwrap();
}

#[test]
fn keygen_keeps_existing_and_is_private() {
    let d = Dir::new("keygen");
    let key = d.path("под/sign.key");
    let public = run(&["keygen", "--out", &key, "--no-passphrase"]).unwrap();
    assert_eq!(run(&["pubkey", "--key", &key]).unwrap(), public);
    let before = fs::read(&key).unwrap();
    assert!(run(&["keygen", "--out", &key, "--no-passphrase"]).is_err());
    assert_eq!(fs::read(&key).unwrap(), before);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&key).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    #[cfg(windows)]
    {
        // У файла ровно одна запись доступа, без наследования `(I)`.
        let out = Command::new("icacls").arg(&key).output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        assert_eq!(text.matches(":(").count(), 1, "{text}");
        assert!(text.contains(":(F)"), "{text}");
    }
}

#[test]
fn sign_and_verify_detect_any_damage() {
    let d = Dir::new("sign");
    let key = d.path("k");
    let public = run(&["keygen", "--no-passphrase", "--out", &key]).unwrap();
    let binary = d.path("files.exe");
    let template = d.path("шаблон.json");
    let text = include_str!("../../../modules/files/manifest.template.json");
    fs::write(&template, text).unwrap();
    let out = d.path("готово");
    let (manifest, signature) = (
        d.path("готово/manifest.json"),
        d.path("готово/manifest.sig"),
    );
    let reset = || {
        fs::write(&binary, b"some program").unwrap();
        run(&[
            "sign",
            "--key",
            &key,
            "--binary",
            &binary,
            "--template",
            &template,
            "--version",
            "0.1.0",
            "--target",
            "x86_64-pc-windows-gnu",
            "--out",
            &out,
        ])
        .unwrap()
    };
    let verify_as = |public: &str, component: &str, name: &str| {
        run(&[
            "verify",
            "--manifest",
            &manifest,
            "--signature",
            &signature,
            "--binary",
            &binary,
            "--pubkey",
            public,
            "--component",
            component,
            "--name",
            name,
        ])
    };
    let verify = |public: &str| verify_as(public, "module", "files");
    assert!(reset().starts_with("files 0.1.0 x86_64-pc-windows-gnu "));
    verify(&public).unwrap();
    for damaged in [&manifest, &signature, &binary] {
        reset();
        verify(&public).unwrap();
        flip(damaged);
        assert!(verify(&public).is_err(), "{damaged}");
    }
    reset();
    assert!(verify_as(&public, "module", "exec").is_err());
    assert!(verify_as(&public, "agent", "files").is_err());
    let other = run(&["keygen", "--out", &d.path("k2"), "--no-passphrase"]).unwrap();
    assert!(verify(&other).is_err());
}

#[test]
fn passphrase_protects_key() {
    let d = Dir::new("пароль");
    let key = d.path("k");
    // Без пароля и без явного отказа от него ключ не создаётся.
    assert!(run(&["keygen", "--out", &key]).is_err());
    assert!(!Path::new(&key).exists());
    assert!(run_with(&["keygen", "--out", &key], "11 символов\n").is_err());
    assert!(!Path::new(&key).exists());
    let public = run_with(&["keygen", "--out", &key], "длинная тайна\r\n").unwrap();
    assert!(fs::read_to_string(&key)
        .unwrap()
        .starts_with("homectl-key-1:argon2id:65536:3:4:"));
    assert_eq!(
        run_with(&["pubkey", "--key", &key], "длинная тайна\n").unwrap(),
        public
    );
    assert!(run(&["pubkey", "--key", &key]).is_err());
}

#[test]
fn bad_usage() {
    assert!(run(&[]).is_err());
    assert!(run(&["keygen"]).is_err());
    assert!(run(&["keygen", "--out"]).is_err());
    assert!(run(&["pubkey", "--key", "нет такого"]).is_err());
    assert!(run(&["pubkey", "--kye", "x"]).is_err());
}
