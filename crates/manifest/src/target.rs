/// Тройка, под которую собран этот бинарник.
pub fn host_target() -> &'static str {
    env!("HOMECTL_TARGET")
}

/// Архитектура, ОС и ABI с плавающей точкой (`eabihf` у 32-битных ARM).
fn family(target: &str) -> Option<(&str, &str, &str)> {
    let mut parts = target.split('-');
    let arch = parts.next()?;
    let rest: Vec<&str> = parts.collect();
    let (os, env) = match rest.as_slice() {
        [_, os, env] => (*os, *env),
        // Android пишется без производителя или с ним, но ОС у него не `linux`.
        ["linux", env] => ("linux", *env),
        _ => return None,
    };
    if env.starts_with("android") {
        return Some((arch, "android", env.trim_start_matches("android")));
    }
    let abi = match os {
        "windows" => env
            .strip_prefix("msvc")
            .or_else(|| env.strip_prefix("gnullvm"))
            .or_else(|| env.strip_prefix("gnu"))?,
        "linux" => env
            .strip_prefix("musl")
            .or_else(|| env.strip_prefix("gnu"))?,
        _ => return None,
    };
    Some((arch, os, abi))
}

pub(crate) fn valid(target: &str) -> bool {
    target.len() <= 64
        && target
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        && !target.starts_with('-')
        && family(target).is_some()
}

/// Сборки `-msvc` и `-gnu`, `-musl` и `-gnu` взаимозаменяемы: сравниваются архитектура и ОС.
pub fn target_matches(target: &str, host: &str) -> bool {
    matches!((family(target), family(host)), (Some(a), Some(b)) if a == b)
}
