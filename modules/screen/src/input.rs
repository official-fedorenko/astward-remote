//! Мышь и клавиатура через `SendInput`.

use crate::{
    badge, desktop, keys,
    types::{Button, Desktop},
};
use homectl_module_sdk::Fail;
use std::{thread, time::Duration};
use windows::Win32::UI::{
    Input::KeyboardAndMouse::{
        GetAsyncKeyState, MapVirtualKeyW, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE,
        KEYBDINPUT, KEYBD_EVENT_FLAGS, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE,
        MAPVK_VK_TO_VSC, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN,
        MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE,
        MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL,
        MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT, MOUSE_EVENT_FLAGS, VIRTUAL_KEY,
    },
    WindowsAndMessaging::{
        GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_SWAPBUTTON, SM_XVIRTUALSCREEN,
        SM_YVIRTUALSCREEN,
    },
};

/// Метка нашего ввода: по ней кнопка «Остановить» отличает его от настоящего.
pub const MARK: usize = 0x4843;

const ENTER: u16 = 0x0d;
const TAB: u16 = 0x09;

/// `Drop` отпускает всё нажатое.
pub struct Injector {
    keys: Vec<u16>,
    buttons: Vec<Button>,
    /// Куда поставлен курсор: `GetCursorPos` сразу после отправки отдаёт прежнее место.
    at: Option<(i32, i32)>,
}

impl Injector {
    pub fn new() -> Self {
        Self {
            keys: Vec::new(),
            buttons: Vec::new(),
            at: None,
        }
    }

    pub fn move_to(&mut self, x: i32, y: i32) -> Result<(), Fail> {
        let target = (x, y);
        // SAFETY: без указателей.
        let metric = |i| i64::from(unsafe { GetSystemMetrics(i) });
        // Вверх: с обычным округлением курсор часто встаёт на точку раньше.
        let at = |v: i32, from: i64, size: i64| {
            let size = size.max(1);
            (((i64::from(v) - from) * 65536 + size - 1) / size) as i32
        };
        let x = at(x, metric(SM_XVIRTUALSCREEN), metric(SM_CXVIRTUALSCREEN));
        let y = at(y, metric(SM_YVIRTUALSCREEN), metric(SM_CYVIRTUALSCREEN));
        let flags = MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK;
        send(&[mouse(x, y, 0, flags)])?;
        self.at = Some(target);
        Ok(())
    }

    pub fn button(&mut self, button: Button, down: bool) -> Result<(), Fail> {
        if down {
            self.uncover();
        }
        press(button, down)?;
        if down {
            self.buttons.retain(|b| *b != button);
            self.buttons.push(button);
        } else if !still_down(button_code(button)) {
            self.buttons.retain(|b| *b != button);
        }
        Ok(())
    }

    /// 120: один щелчок; плюс: вниз и вправо.
    pub fn wheel(&mut self, dx: i32, dy: i32) -> Result<(), Fail> {
        self.uncover();
        let mut all = Vec::new();
        if dy != 0 {
            all.push(mouse(0, 0, dy.wrapping_neg(), MOUSEEVENTF_WHEEL));
        }
        if dx != 0 {
            all.push(mouse(0, 0, dx, MOUSEEVENTF_HWHEEL));
        }
        send(&all)
    }

    /// Код вне разрешённого списка: `bad_args`.
    pub fn key(&mut self, vk: u16, down: bool) -> Result<(), Fail> {
        if !keys::allowed(vk) {
            return Err(Fail::bad_args("клавишу с таким кодом нажать нельзя"));
        }
        send(&[key(vk, down)])?;
        if down {
            self.keys.retain(|k| *k != vk);
            self.keys.push(vk);
        } else if !still_down(vk) {
            self.keys.retain(|k| *k != vk);
        }
        Ok(())
    }

    /// `\n` нажимает Enter, `\t` — Tab, прочие управляющие знаки: `bad_args`.
    pub fn text(&mut self, text: &str) -> Result<(), Fail> {
        let mut all = Vec::new();
        for c in text.chars() {
            match c {
                '\n' => all.extend([key(ENTER, true), key(ENTER, false)]),
                '\t' => all.extend([key(TAB, true), key(TAB, false)]),
                // Перевод строки из Windows: Enter уже даст `\n`.
                '\r' => {}
                c if c.is_control() => {
                    return Err(Fail::bad_args("управляющий знак в тексте"));
                }
                c => {
                    for unit in c.encode_utf16(&mut [0; 2]) {
                        let up = KEYEVENTF_UNICODE | KEYEVENTF_KEYUP;
                        all.push(keyboard(0, *unit, KEYEVENTF_UNICODE));
                        all.push(keyboard(0, *unit, up));
                    }
                }
            }
        }
        send(&all)
    }

    /// Наша же кнопка «Остановить» не должна съесть щелчок.
    fn uncover(&self) {
        if let Some((x, y)) = self.at {
            badge::avoid(x, y);
        }
    }

    /// Что отпустить не вышло (впереди UAC или окно администратора), остаётся до следующего
    /// раза: звать можно повторно.
    pub fn release_all(&mut self) {
        self.buttons
            .retain(|b| press(*b, false).is_err() || still_down(button_code(*b)));
        self.keys
            .retain(|k| send(&[key(*k, false)]).is_err() || still_down(*k));
    }
}

impl Drop for Injector {
    fn drop(&mut self) {
        self.release_all();
    }
}

/// Дошло ли отпускание: `SendInput` о запрете для окна администратора не сообщает.
fn still_down(vk: u16) -> bool {
    // При таком окне `GetAsyncKeyState` тоже может отвечать «не нажата».
    if desktop::elevated_window() {
        return true;
    }
    // Состояние мыши обновляется чуть позже отправки.
    for _ in 0..10 {
        // SAFETY: без указателей.
        if unsafe { GetAsyncKeyState(vk.into()) } >= 0 {
            return false;
        }
        thread::sleep(Duration::from_millis(2));
    }
    true
}

/// Кнопки меняет местами сама система, уже после `SendInput`.
fn physical(button: Button) -> Button {
    // SAFETY: без указателей.
    let swapped = unsafe { GetSystemMetrics(SM_SWAPBUTTON) } != 0;
    match button {
        Button::Left if swapped => Button::Right,
        Button::Right if swapped => Button::Left,
        other => other,
    }
}

fn button_code(button: Button) -> u16 {
    match physical(button) {
        Button::Left => 1,
        Button::Right => 2,
        Button::Middle => 4,
        Button::X1 => 5,
        Button::X2 => 6,
    }
}

fn press(button: Button, down: bool) -> Result<(), Fail> {
    let (on, off, data) = match physical(button) {
        Button::Left => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, 0),
        Button::Right => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, 0),
        Button::Middle => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, 0),
        Button::X1 => (MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, 1),
        Button::X2 => (MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, 2),
    };
    send(&[mouse(0, 0, data, if down { on } else { off })])
}

fn key(vk: u16, down: bool) -> INPUT {
    // SAFETY: без указателей.
    let scan = unsafe { MapVirtualKeyW(vk.into(), MAPVK_VK_TO_VSC) } as u16;
    let mut flags = KEYBD_EVENT_FLAGS(0);
    if keys::extended(vk) {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if !down {
        flags |= KEYEVENTF_KEYUP;
    }
    keyboard(vk, scan, flags)
}

fn keyboard(vk: u16, scan: u16, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    let ki = KEYBDINPUT {
        wVk: VIRTUAL_KEY(vk),
        wScan: scan,
        dwFlags: flags,
        time: 0,
        dwExtraInfo: MARK,
    };
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 { ki },
    }
}

fn mouse(dx: i32, dy: i32, data: i32, flags: MOUSE_EVENT_FLAGS) -> INPUT {
    let mi = MOUSEINPUT {
        dx,
        dy,
        mouseData: data as u32,
        dwFlags: flags,
        time: 0,
        dwExtraInfo: MARK,
    };
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 { mi },
    }
}

fn send(all: &[INPUT]) -> Result<(), Fail> {
    if all.is_empty() {
        return Ok(());
    }
    // SAFETY: размер структуры передан верно.
    let sent = unsafe { SendInput(all, size_of::<INPUT>() as i32) };
    if sent as usize == all.len() {
        return Ok(());
    }
    // Стол мог смениться уже после проверки.
    Err(match desktop::state() {
        Desktop::Locked => Fail::new("screen_locked", "экран заблокирован"),
        Desktop::Secure => Fail::new("secure_desktop", "открыт запрос прав администратора"),
        Desktop::Normal => Fail::internal("система не приняла ввод"),
    })
}
