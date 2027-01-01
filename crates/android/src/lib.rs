//! Агент для приложения Android (docs/android.md). Всё, кроме `jni`, работает и на компьютере.

pub mod gate;
mod jni;
pub mod live;
pub mod phone;
pub mod report;
mod touch;

use std::sync::{Mutex, MutexGuard};

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}
