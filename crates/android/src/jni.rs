//! Мост с Java. Строки ходят массивами байтов: в JNI свой, «изменённый» UTF-8.
//!
//! Нужны четыре функции из таблицы JNI. Её порядок закреплён спецификацией, поэтому крейта
//! `jni` с десятком зависимостей здесь нет.

use crate::phone::{App, Info};
use homectl_agent::{log, state::Data};
use serde::de::DeserializeOwned;
use std::{
    ffi::c_void,
    io,
    path::Path,
    sync::{Arc, Mutex, Once},
    time::Duration,
};

/// `JNIEnv *`: указатель на указатель на таблицу функций.
type Env = *mut *const *const c_void;
type Object = *mut c_void;

const GET_ARRAY_LENGTH: usize = 171;
const NEW_BYTE_ARRAY: usize = 176;
const GET_BYTE_ARRAY_REGION: usize = 200;
const SET_BYTE_ARRAY_REGION: usize = 208;

const MAX_INPUT: usize = 256 * 1024;
/// Снимок экрана.
const MAX_BLOB: usize = 2 * 1024 * 1024;

static APP: Mutex<Option<Arc<App>>> = Mutex::new(None);

/// Байты массива; `None`: его нет или он слишком большой.
///
/// # Safety
/// `env` от JVM для этого потока, `array` это `byte[]` или null.
unsafe fn read(env: Env, array: Object) -> Option<Vec<u8>> {
    read_up_to(env, array, MAX_INPUT)
}

/// # Safety
/// Как у `read`.
unsafe fn read_up_to(env: Env, array: Object, max: usize) -> Option<Vec<u8>> {
    type Length = unsafe extern "system" fn(Env, Object) -> i32;
    type Region = unsafe extern "system" fn(Env, Object, i32, i32, *mut u8);
    if array.is_null() {
        return None;
    }
    let length: Length = std::mem::transmute(*(*env).add(GET_ARRAY_LENGTH));
    let region: Region = std::mem::transmute(*(*env).add(GET_BYTE_ARRAY_REGION));
    let n = length(env, array);
    let mut bytes = vec![0; usize::try_from(n).ok().filter(|n| *n <= max)?];
    region(env, array, 0, n, bytes.as_mut_ptr());
    Some(bytes)
}

/// Новый `byte[]`; null, если у Java нет памяти.
///
/// # Safety
/// `env` от JVM для этого потока.
unsafe fn write(env: Env, text: &str) -> Object {
    type New = unsafe extern "system" fn(Env, i32) -> Object;
    type Region = unsafe extern "system" fn(Env, Object, i32, i32, *const u8);
    let new: New = std::mem::transmute(*(*env).add(NEW_BYTE_ARRAY));
    let region: Region = std::mem::transmute(*(*env).add(SET_BYTE_ARRAY_REGION));
    let n = text.len() as i32;
    let array = new(env, n);
    if !array.is_null() {
        region(env, array, 0, n, text.as_ptr());
    }
    array
}

fn current() -> Option<Arc<App>> {
    APP.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

fn app(dir: Option<Vec<u8>>) -> io::Result<Arc<App>> {
    let mut app = APP.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(a) = &*app {
        return Ok(a.clone());
    }
    let dir = String::from_utf8(dir.unwrap_or_default()).unwrap_or_default();
    let dir = Path::new(&dir);
    if !dir.is_absolute() {
        return Err(io::Error::other("неверный каталог приложения"));
    }
    let a = Arc::new(App::open(dir)?);
    log::to_file(Data::log_path(a.dir()));
    // В релизе паника завершает процесс, а stderr на Android никуда не ведёт.
    static HOOK: Once = Once::new();
    HOOK.call_once(|| std::panic::set_hook(Box::new(|p| log!("паника: {p}"))));
    Ok(app.insert(a).clone())
}

/// В ошибке только место: в тексте могли быть данные.
fn parse<T: DeserializeOwned>(json: Option<Vec<u8>>) -> io::Result<T> {
    serde_json::from_slice(&json.unwrap_or_default()).map_err(|e| {
        let text = format!("сведения о телефоне не разобраны, знак {}", e.column());
        io::Error::other(text)
    })
}

/// Пусто или причина отказа.
fn answer(r: io::Result<()>) -> String {
    r.err().map_or(String::new(), |e| {
        log!("{e}");
        e.to_string()
    })
}

#[no_mangle]
unsafe extern "system" fn Java_tech_fedorenko_remote_Native_start(
    env: Env,
    _: Object,
    dir: Object,
    info: Object,
) -> Object {
    let (dir, info) = (read(env, dir), read(env, info));
    let start = || app(dir)?.start(parse::<Info>(info)?);
    write(env, &answer(start()))
}

#[no_mangle]
unsafe extern "system" fn Java_tech_fedorenko_remote_Native_connect(
    env: Env,
    _: Object,
    dir: Object,
    info: Object,
    text: Object,
) -> Object {
    let (dir, info, text) = (read(env, dir), read(env, info), read(env, text));
    let text = String::from_utf8(text.unwrap_or_default()).unwrap_or_default();
    let connect = || app(dir)?.connect(parse::<Info>(info)?, &text);
    write(env, &answer(connect()))
}

/// `1`: началось, `0`: настроек в APK нет, иначе причина отказа.
#[no_mangle]
unsafe extern "system" fn Java_tech_fedorenko_remote_Native_join(
    env: Env,
    _: Object,
    dir: Object,
    info: Object,
    apk: Object,
) -> Object {
    let (dir, info, apk) = (read(env, dir), read(env, info), read(env, apk));
    let apk = String::from_utf8(apk.unwrap_or_default()).unwrap_or_default();
    let join = || app(dir)?.join(parse::<Info>(info)?, Path::new(&apk));
    let text = match join() {
        Ok(started) => u8::from(started).to_string(),
        Err(e) => answer(Err(e)),
    };
    write(env, &text)
}

#[no_mangle]
unsafe extern "system" fn Java_tech_fedorenko_remote_Native_stop(_: Env, _: Object) {
    if let Some(a) = current() {
        a.stop();
    }
}

#[no_mangle]
unsafe extern "system" fn Java_tech_fedorenko_remote_Native_facts(
    env: Env,
    _: Object,
    json: Object,
) {
    let json = read(env, json);
    if let Some(a) = current() {
        match parse(json) {
            Ok(f) => a.facts(f),
            Err(e) => log!("{e}"),
        }
    }
}

#[no_mangle]
unsafe extern "system" fn Java_tech_fedorenko_remote_Native_network(_: Env, _: Object) {
    if let Some(a) = current() {
        a.network();
    }
}

/// Просьба агента к телефону или пусто, если за `ms` её не было.
#[no_mangle]
unsafe extern "system" fn Java_tech_fedorenko_remote_Native_next(
    env: Env,
    _: Object,
    ms: i32,
) -> Object {
    let limit = Duration::from_millis(ms.max(0) as u64);
    let text = match current() {
        Some(a) => a.gate().take(limit),
        None => {
            std::thread::sleep(limit.min(Duration::from_millis(500)));
            None
        }
    };
    write(env, &text.unwrap_or_default())
}

#[no_mangle]
unsafe extern "system" fn Java_tech_fedorenko_remote_Native_reply(
    env: Env,
    _: Object,
    id: i64,
    json: Object,
    blob: Object,
) {
    let json = read(env, json).unwrap_or_default();
    let blob = read_up_to(env, blob, MAX_BLOB).unwrap_or_default();
    if let Some(a) = current() {
        a.gate().put(id as u64, &json, blob);
    }
}

#[no_mangle]
unsafe extern "system" fn Java_tech_fedorenko_remote_Native_state(
    env: Env,
    _: Object,
    dir: Object,
) -> Object {
    let text = match app(read(env, dir)) {
        Ok(a) => a.state().to_string(),
        Err(e) => serde_json::json!({"error": e.to_string()}).to_string(),
    };
    write(env, &text)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Массив «Java» это `Vec<u8>` за указателем.
    unsafe extern "system" fn length(_: Env, a: Object) -> i32 {
        (*a.cast::<Vec<u8>>()).len() as i32
    }
    unsafe extern "system" fn new(_: Env, n: i32) -> Object {
        Box::into_raw(Box::new(vec![0u8; n as usize])).cast()
    }
    unsafe extern "system" fn get(_: Env, a: Object, at: i32, n: i32, to: *mut u8) {
        let a = &(&*a.cast::<Vec<u8>>())[at as usize..][..n as usize];
        std::ptr::copy_nonoverlapping(a.as_ptr(), to, a.len());
    }
    unsafe extern "system" fn set(_: Env, a: Object, at: i32, n: i32, from: *const u8) {
        let a = &mut (&mut *a.cast::<Vec<u8>>())[at as usize..][..n as usize];
        std::ptr::copy_nonoverlapping(from, a.as_mut_ptr(), a.len());
    }

    #[test]
    fn bridge_answers_garbage_with_text() {
        let mut table = vec![std::ptr::null::<c_void>(); 240];
        table[GET_ARRAY_LENGTH] = length as *const c_void;
        table[NEW_BYTE_ARRAY] = new as *const c_void;
        table[GET_BYTE_ARRAY_REGION] = get as *const c_void;
        table[SET_BYTE_ARRAY_REGION] = set as *const c_void;
        let mut functions = table.as_ptr();
        let env: Env = &mut functions;
        let null = std::ptr::null_mut();
        let java = |b: &[u8]| -> Object { Box::into_raw(Box::new(b.to_vec())).cast() };
        let dir = std::env::temp_dir().join(format!("homectl-jni-{}", std::process::id()));
        let path = dir.to_str().unwrap();
        // SAFETY: массивы созданы здесь же, каждый освобождается один раз.
        unsafe {
            let text = |o: Object| String::from_utf8(*Box::from_raw(o.cast::<Vec<u8>>())).unwrap();
            assert_eq!(read(env, null), None);
            assert_eq!(text(write(env, "привет 🙂")), "привет 🙂");
            Java_tech_fedorenko_remote_Native_network(env, null);
            Java_tech_fedorenko_remote_Native_stop(env, null);
            let next = Java_tech_fedorenko_remote_Native_next;
            assert_eq!(text(next(env, null, 1)), "");
            let start = Java_tech_fedorenko_remote_Native_start;
            assert!(text(start(env, null, null, null)).contains("каталог"));
            let bad = java(b"\xff{");
            assert!(text(start(env, null, java(path.as_bytes()), bad)).contains("не разобраны"));
            let r = text(start(env, null, java(path.as_bytes()), java(b"{}")));
            assert!(r.contains("не подключён"), "{r}");
            let secret = java(b"hc1.c2VjcmV0");
            let connect = Java_tech_fedorenko_remote_Native_connect;
            let r = text(connect(
                env,
                null,
                java(path.as_bytes()),
                java(b"{}"),
                secret,
            ));
            assert_eq!(r, "неверная строка подключения");
            let join = Java_tech_fedorenko_remote_Native_join;
            let missing = java(b"/no/such.apk");
            let r = text(join(env, null, java(path.as_bytes()), java(b"{}"), missing));
            assert!(!["", "0", "1"].contains(&r.as_str()), "{r}");
            Java_tech_fedorenko_remote_Native_facts(env, null, java(b"[1"));
            Java_tech_fedorenko_remote_Native_facts(env, null, java(br#"{"battery":300}"#));
            assert_eq!(text(next(env, null, -1)), "");
            let reply = Java_tech_fedorenko_remote_Native_reply;
            reply(env, null, -1, java(b"{"), null);
            let state = Java_tech_fedorenko_remote_Native_state;
            let v: serde_json::Value = serde_json::from_str(&text(state(env, null, null))).unwrap();
            assert_eq!(
                (&v["paired"], &v["running"]),
                (&false.into(), &false.into())
            );
        }
        log::close_file();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
