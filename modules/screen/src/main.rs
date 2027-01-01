//! Модуль `screen`: живой экран для панели, снимки и шаги для нейросети (docs/screen.md).

// Не на Windows модуль только отвечает `unsupported`, а общие для всех систем части
// собираются ради их тестов.
#![cfg_attr(not(windows), allow(dead_code))]

#[cfg(windows)]
mod assist;
mod avc;
#[cfg(windows)]
mod badge;
#[cfg(windows)]
mod capture;
mod convert;
#[cfg(windows)]
mod cursor;
#[cfg(windows)]
mod desktop;
#[cfg(windows)]
mod dxgi;
mod flow;
#[cfg(windows)]
mod gdi;
mod geometry;
#[cfg(windows)]
mod h264;
#[cfg(windows)]
mod input;
#[cfg(windows)]
mod jpeg;
mod keys;
#[cfg(windows)]
mod live;
mod steps;
mod tiles;
mod video;

use homectl_module_sdk::{run, Done, Fail, Inputs, Out, Task};
// Остальные файлы берут их как `crate::types` и `crate::wire`.
#[allow(unused_imports)]
use screen::{types, wire};

fn main() {
    #[cfg(windows)]
    if std::env::args_os().nth(1).is_some_and(|a| a == "badge") {
        badge::main();
    }
    run(handle)
}

fn handle(task: Task, inputs: Inputs, out: &Out) -> Result<Done, Fail> {
    match task.action.as_str() {
        "info" | "look" | "act" | "wait" | "view" | "control" => perform(task, inputs, out),
        other => Err(Fail::unknown_action(other)),
    }
}

#[cfg(windows)]
fn perform(task: Task, inputs: Inputs, out: &Out) -> Result<Done, Fail> {
    desktop::prepare()?;
    if task.action == "info" {
        return assist::info();
    }
    if desktop::stopped() {
        return Err(stopped_by_user());
    }
    match task.action.as_str() {
        "look" => assist::look(&task, &inputs, out),
        "act" => assist::act(&task, &inputs, out),
        "wait" => assist::wait(&task, &inputs, out),
        action => live::run(&task, inputs, out, action == "control"),
    }
}

#[cfg(windows)]
fn stopped_by_user() -> Fail {
    Fail::new(
        "stopped_by_user",
        "за компьютером нажали «Остановить»: 10 минут экран недоступен",
    )
}

#[cfg(not(windows))]
fn perform(_: Task, _: Inputs, _: &Out) -> Result<Done, Fail> {
    Err(Fail::new("unsupported", "экран доступен только на Windows"))
}
