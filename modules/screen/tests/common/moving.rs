//! Своё окно с бегущим текстом для проверок захвата. Фокус не берёт, закрывается само.

use std::{
    sync::{
        atomic::{AtomicBool, AtomicU32, Ordering},
        Arc,
    },
    thread::JoinHandle,
    time::Duration,
};
use windows::{
    core::w,
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM},
        Graphics::Gdi::{
            FillRect, GetDC, GetStockObject, ReleaseDC, TextOutW, HBRUSH, WHITE_BRUSH,
        },
        System::LibraryLoader::GetModuleHandleW,
        UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, PeekMessageW,
            RegisterClassW, ShowWindow, MSG, PM_REMOVE, SW_SHOWNOACTIVATE, WNDCLASSW,
            WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
        },
    },
};

pub const PLACE: (i32, i32, i32, i32) = (60, 120, 900, 600);

pub struct Moving {
    /// Пользуется только проверка точности.
    #[allow(dead_code)]
    pub still: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Moving {
    pub fn show() -> Self {
        let (still, stop) = (Arc::new(AtomicBool::new(false)), Arc::default());
        let (s, q) = (still.clone(), Arc::clone(&stop));
        let thread = Some(std::thread::spawn(move || window(&s, &q)));
        std::thread::sleep(Duration::from_millis(300));
        Self {
            still,
            stop,
            thread,
        }
    }
}

impl Drop for Moving {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.thread.take().unwrap().join();
    }
}

unsafe extern "system" fn procedure(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    // SAFETY: обычная передача сообщения дальше.
    unsafe { DefWindowProcW(h, m, w, l) }
}

fn window(still: &AtomicBool, stop: &AtomicBool) {
    static COUNT: AtomicU32 = AtomicU32::new(0);
    // SAFETY: окно создаётся, рисуется и закрывается в одном потоке.
    unsafe {
        let module = GetModuleHandleW(None).unwrap();
        let class = WNDCLASSW {
            lpfnWndProc: Some(procedure),
            hInstance: module.into(),
            lpszClassName: w!("homectl-test-moving"),
            ..Default::default()
        };
        RegisterClassW(&class);
        let (x, y, width, height) = PLACE;
        let h = CreateWindowExW(
            WS_EX_NOACTIVATE | WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            class.lpszClassName,
            w!("Astward Remote: проверка захвата"),
            WS_POPUP,
            x,
            y,
            width,
            height,
            None,
            None,
            Some(module.into()),
            None,
        )
        .unwrap();
        let _ = ShowWindow(h, SW_SHOWNOACTIVATE);
        while !stop.load(Ordering::Relaxed) {
            let mut m = MSG::default();
            while PeekMessageW(&mut m, None, 0, 0, PM_REMOVE).as_bool() {
                DispatchMessageW(&m);
            }
            if !still.load(Ordering::Relaxed) {
                let n = COUNT.fetch_add(1, Ordering::Relaxed) as i32;
                let dc = GetDC(Some(h));
                let all = RECT {
                    left: 0,
                    top: 0,
                    right: width,
                    bottom: height,
                };
                FillRect(dc, &all, HBRUSH(GetStockObject(WHITE_BRUSH).0));
                for i in 0..height / 18 {
                    let line = format!("Проверка захвата, строка {:05}  {}", n + i, (n + i) * 37);
                    let line: Vec<u16> = line.encode_utf16().collect();
                    let _ = TextOutW(dc, 8, i * 18, &line);
                }
                ReleaseDC(Some(h), dc);
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        let _ = DestroyWindow(h);
    }
}
