//! Поиск собранной программы для тестов с настоящими процессами. Подключается через `#[path]`.

use std::{
    fs,
    path::PathBuf,
    sync::OnceLock,
    time::{Duration, SystemTime},
};

/// `CARGO_BIN_EXE_*` не годится: при сборке из WSL там путь Linux, а тест для Windows
/// работает на самой Windows. Поэтому программа ищется в каталогах над тестом.
pub fn program(name: &str) -> PathBuf {
    static FOUND: OnceLock<PathBuf> = OnceLock::new();
    let find = || {
        let file = format!("{name}{}", std::env::consts::EXE_SUFFIX);
        let test = std::env::current_exe().unwrap();
        let mut all = test.ancestors().skip(1).map(|dir| dir.join(&file));
        let path = all.find(|p| p.is_file()).expect("программа не собрана");
        if cfg!(windows) {
            local_copy(path, name)
        } else {
            path
        }
    };
    FOUND.get_or_init(find).clone()
}

/// Каждый запуск с `\\wsl.localhost` в Windows занимает 5 секунд, с диска миллисекунды.
fn local_copy(from: PathBuf, name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join("homectl-test-bin");
    fs::create_dir_all(&dir).unwrap();
    let age = |m: &fs::Metadata| SystemTime::now().duration_since(m.modified().ok()?).ok();
    for old in fs::read_dir(&dir).unwrap().flatten() {
        let old_age = old.metadata().ok().and_then(|m| age(&m));
        if old_age.is_some_and(|a| a > Duration::from_secs(3600)) {
            let _ = fs::remove_file(old.path());
        }
    }
    let to = dir.join(format!("{name}-{}.exe", std::process::id()));
    // Запись, а не copy: иначе останется время исходника, и уборка выше удалит свежий файл.
    fs::write(&to, fs::read(from).unwrap()).unwrap();
    to
}
