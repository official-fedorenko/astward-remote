//! Имена клавиш и виртуальные коды Windows.

const SHIFT: u16 = 0x10;
const CTRL: u16 = 0x11;
const ALT: u16 = 0x12;
const DELETE: u16 = 0x2e;
const WIN: u16 = 0x5b;

const NAMES: [(&str, u16); 22] = [
    ("ctrl", CTRL),
    ("shift", SHIFT),
    ("alt", ALT),
    ("win", WIN),
    ("enter", 0x0d),
    ("esc", 0x1b),
    ("tab", 0x09),
    ("space", 0x20),
    ("backspace", 0x08),
    ("delete", DELETE),
    ("insert", 0x2d),
    ("home", 0x24),
    ("end", 0x23),
    ("pageup", 0x21),
    ("pagedown", 0x22),
    ("up", 0x26),
    ("down", 0x28),
    ("left", 0x25),
    ("right", 0x27),
    ("menu", 0x5d),
    ("printscreen", 0x2c),
    ("capslock", 0x14),
];

fn code(name: &str) -> Option<u16> {
    if let [c @ (b'a'..=b'z' | b'0'..=b'9')] = name.as_bytes() {
        return Some(c.to_ascii_uppercase().into());
    }
    if let Some((_, vk)) = NAMES.iter().find(|(n, _)| *n == name) {
        return Some(*vk);
    }
    (1..=24u16)
        .find(|n| name.strip_prefix('f') == Some(&n.to_string()))
        .map(|n| 0x6f + n)
}

/// Удерживаемые клавиши: `ctrl`, `shift`, `alt` через `+`.
pub fn hold(text: &str) -> Result<Vec<u16>, &'static str> {
    let mut all = Vec::new();
    for name in text.split('+') {
        match code(name) {
            Some(vk @ (CTRL | SHIFT | ALT)) if !all.contains(&vk) => all.push(vk),
            _ => return Err("ctrl, shift, alt через +, без повторов"),
        }
    }
    Ok(all)
}

/// Сочетание вроде `ctrl+shift+s`: коды в порядке нажатия.
pub fn chord(text: &str) -> Result<Vec<u16>, &'static str> {
    let mut all: Vec<u16> = Vec::new();
    let mut names = text.split('+').peekable();
    while let Some(name) = names.next() {
        let vk = code(name).ok_or("незнакомая клавиша")?;
        if all.contains(&vk) {
            return Err("клавиша повторяется");
        }
        if names.peek().is_some() && !matches!(vk, CTRL | SHIFT | ALT | WIN) {
            return Err("перед последней клавишей могут быть только ctrl, shift, alt и win");
        }
        all.push(vk);
    }
    let has = |vk| all.contains(&vk);
    let last = all[all.len() - 1];
    if matches!(last, 0x20 | 0x30..=0x39 | 0x41..=0x5a) && !has(CTRL) && !has(ALT) && !has(WIN) {
        return Err("печатные знаки вводит шаг text");
    }
    if last == DELETE && has(CTRL) && has(ALT) {
        return Err("Ctrl+Alt+Del не поддерживается");
    }
    Ok(all)
}

/// Что можно нажать: ровно то, что шлёт панель (docs/screen.md, раздел 4).
pub fn allowed(vk: u16) -> bool {
    matches!(vk,
        0x08 | 0x09 | 0x0d | 0x10..=0x12 | 0x14 | 0x1b | 0x20..=0x28 | 0x2c..=0x2e | 0x30..=0x39
        | 0x41..=0x5b | 0x5d | 0x70..=0x87 | 0xba..=0xc0 | 0xdb..=0xde)
}

/// Клавиши с приставкой E0: без признака `EXTENDEDKEY` стрелка стала бы цифрой блока NumPad.
pub fn extended(vk: u16) -> bool {
    matches!(vk, 0x21..=0x28 | 0x2c..=0x2e | 0x5b | 0x5d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chords() {
        for (text, want) in [
            ("enter", vec![0x0d]),
            ("ctrl+shift+s", vec![0x11, 0x10, 0x53]),
            ("alt+f4", vec![0x12, 0x73]),
            ("f24", vec![0x87]),
            ("win", vec![0x5b]),
            ("alt+shift", vec![0x12, 0x10]),
            ("win+1", vec![0x5b, 0x31]),
            ("shift+tab", vec![0x10, 0x09]),
            ("ctrl+space", vec![0x11, 0x20]),
        ] {
            assert_eq!(chord(text), Ok(want), "{text}");
        }
        for bad in [
            "",
            "+",
            "ctrl+",
            "a",
            "7",
            "space",
            "shift+a",
            "shift+space",
            "Enter",
            "f0",
            "f25",
            "f01",
            "a+b",
            "enter+a",
            "ctrl+ctrl",
            "ctrl+a+b",
            "ctrl++",
            "я",
            "ctrl+alt+delete",
        ] {
            assert!(chord(bad).is_err(), "{bad}");
        }
        assert_eq!(hold("ctrl+shift"), Ok(vec![0x11, 0x10]));
        for bad in ["", "win", "a", "ctrl+ctrl", "ctrl+"] {
            assert!(hold(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn every_name_can_be_pressed() {
        let one = ('a'..='z').chain('0'..='9').map(String::from);
        let f = (1..=24).map(|n| format!("f{n}"));
        let named = NAMES.iter().map(|(n, _)| n.to_string());
        for name in one.chain(f).chain(named) {
            assert!(allowed(code(&name).unwrap()), "{name}");
        }
        assert!(extended(0x25) && extended(0x24) && extended(0x2e) && !extended(0x0d));
    }

    /// Коды из `VK`, `vkOf` и `SIGNS` в crates/server/panel/screen.js: не меньше и не больше.
    #[test]
    fn everything_the_panel_sends() {
        let mut panel = vec![
            0x08, 0x09, 0x0d, 0x10, 0x11, 0x12, 0x14, 0x1b, 0x20, 0x5b, 0x5d,
        ];
        // Стрелки и соседи, цифры, буквы, F1–F24.
        for range in [
            0x21..=0x28,
            0x2c..=0x2e,
            0x30..=0x39,
            0x41..=0x5a,
            0x70..=0x87,
        ] {
            panel.extend(range);
        }
        // Знаки: ; = , - . / ` [ \ ] '
        panel.extend([
            0xba, 0xbb, 0xbc, 0xbd, 0xbe, 0xbf, 0xc0, 0xdb, 0xdc, 0xdd, 0xde,
        ]);
        panel.sort();
        let ours: Vec<u16> = (0..=u16::MAX).filter(|vk| allowed(*vk)).collect();
        assert_eq!(ours, panel);
        // Нейросети знаки даёт только шаг `text`.
        for sign in ["ctrl+-", "ctrl+/", "ctrl+minus", "ctrl+["] {
            assert!(chord(sign).is_err(), "{sign}");
        }
    }
}
