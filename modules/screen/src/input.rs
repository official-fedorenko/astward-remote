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

/// Что нажато и что отпускали, но отпускание не дошло.
struct Held<T> {
    down: Vec<T>,
    owed: Vec<T>,
}

impl<T: Copy + PartialEq> Held<T> {
    fn new() -> Self {
        let (down, owed) = (Vec::new(), Vec::new());
        Self { down, owed }
    }

    fn pressed(&mut self, one: T) {
        self.forget(one);
        self.down.push(one);
    }

    fn released(&mut self, one: T, reached: bool) {
        self.forget(one);
        if !reached {
            self.owed.push(one);
        }
    }

    fn forget(&mut self, one: T) {
        self.down.retain(|d| *d != one);
        self.owed.retain(|d| *d != one);
    }

    fn release_all(&mut self, reached: impl FnMut(&T) -> bool) {
        self.owed.append(&mut self.down);
        self.release_owed(reached);
    }

    fn release_owed(&mut self, mut reached: impl FnMut(&T) -> bool) {
        self.owed.retain(|one| !reached(one));
    }
}

/// `Drop` отпускает всё нажатое.
pub struct Injector {
    keys: Held<u16>,
    buttons: Held<Button>,
    /// Куда поставлен курсор: `GetCursorPos` сразу после отправки отдаёт прежнее место.
    at: Option<(i32, i32)>,
}

impl Injector {
    pub fn new() -> Self {
        Self {
            keys: Held::new(),
            buttons: Held::new(),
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
        let sent = press(button, down);
        if !down {
            let reached = sent.is_ok() && !still_down(button_code(button));
            self.buttons.released(button, reached);
        } else if sent.is_ok() {
            self.buttons.pressed(button);
        }
        sent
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
        let sent = send(&[key(vk, down)]);
        if !down {
            let reached = sent.is_ok() && !still_down(vk);
            self.keys.released(vk, reached);
        } else if sent.is_ok() {
            self.keys.pressed(vk);
        }
        sent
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

    /// Что отпустить не вышло (впереди UAC или окно администратора), помнит `release_owed`.
    pub fn release_all(&mut self) {
        let up = |b: &Button| press(*b, false).is_ok() && !still_down(button_code(*b));
        self.buttons.release_all(up);
        let up = |k: &u16| send(&[key(*k, false)]).is_ok() && !still_down(*k);
        self.keys.release_all(up);
    }

    /// Повторяет только отпускания, которые не дошли: то, что держат сейчас, не трогает.
    pub fn release_owed(&mut self) {
        // Если впереди обычное окно, отпускание дошло. На состояние клавиши не смотрим: её
        // может держать сам хозяин, и отпускать за него без конца нельзя.
        let free = || !desktop::elevated_window();
        if free() {
            self.buttons
                .release_owed(|b| press(*b, false).is_ok() && free());
            self.keys
                .release_owed(|k| send(&[key(*k, false)]).is_ok() && free());
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_lost_releases_are_repeated() {
        let mut held = Held::new();
        let tried = |held: &mut Held<u16>, reached: bool| {
            let mut all = Vec::new();
            held.release_owed(|k| {
                all.push(*k);
                reached
            });
            all
        };
        held.pressed(1);
        held.pressed(2);
        held.pressed(3);
        // Единицу держат, двойка отпущена, отпускание тройки пропало.
        held.released(2, true);
        held.released(3, false);
        assert_eq!(tried(&mut held, false), [3]);
        assert_eq!(tried(&mut held, true), [3]);
        assert!(tried(&mut held, true).is_empty());
        assert_eq!(held.down, [1]);
        // Нажали снова: прежнее отпускание больше не нужно.
        held.released(1, false);
        held.pressed(1);
        assert!(tried(&mut held, true).is_empty());
        // Отпустить всё не вышло: повторяется всё, один раз.
        held.pressed(4);
        held.release_all(|_| false);
        assert!(held.down.is_empty());
        assert_eq!(tried(&mut held, true), [1, 4]);
        assert!(tried(&mut held, true).is_empty());
    }
}
