//! Общее для захвата и ввода.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Display {
    pub number: u32,
    /// На общем столе, в настоящих точках.
    pub rect: Rect,
    /// Проценты.
    pub scale: u32,
    pub primary: bool,
}

/// Строки подряд, BGRA, без отступов.
pub struct Image {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Button {
    Left,
    Right,
    Middle,
    X1,
    X2,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Desktop {
    Normal,
    Locked,
    Secure,
}
