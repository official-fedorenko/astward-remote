//! Захват через DXGI Desktop Duplication: система сама называет изменившиеся места.

use crate::{
    capture::rect,
    gdi::opaque,
    tiles::differ,
    types::{Image, Rect},
};
use windows::{
    core::{Error, Interface},
    Win32::{
        Foundation::{E_ACCESSDENIED, HMODULE, RECT},
        Graphics::{
            Direct3D::D3D_DRIVER_TYPE_UNKNOWN,
            Direct3D11::{
                D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_BOX,
                D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAPPED_SUBRESOURCE,
                D3D11_MAP_READ, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
            },
            Dxgi::{
                Common::{
                    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_MODE_ROTATION_IDENTITY,
                    DXGI_MODE_ROTATION_UNSPECIFIED, DXGI_SAMPLE_DESC,
                },
                CreateDXGIFactory1, IDXGIFactory1, IDXGIOutput1, IDXGIOutputDuplication,
                DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_MORE_DATA, DXGI_ERROR_SESSION_DISCONNECTED,
                DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO, DXGI_OUTDUPL_MOVE_RECT,
            },
        },
    },
};

/// Больше прямоугольников за кадр не разбираем: дешевле считать, что изменилось всё.
const MAX_RECTS: usize = 1024;

pub enum Refused {
    /// Стол занят или меняется режим: стоит повторить.
    Now,
    /// Этот монитор так не снять.
    Never,
}

pub struct Duplicate {
    dup: IDXGIOutputDuplication,
    context: ID3D11DeviceContext,
    staging: ID3D11Texture2D,
    width: u32,
    height: u32,
    fresh: bool,
}

impl Duplicate {
    pub fn open(monitor: Rect) -> Result<Self, Refused> {
        let output = find(monitor).ok_or(Refused::Never)?;
        Self::on(&output, monitor).map_err(|e| {
            let passing = [
                E_ACCESSDENIED,
                DXGI_ERROR_ACCESS_LOST,
                DXGI_ERROR_SESSION_DISCONNECTED,
            ];
            match e {
                Some(e) if passing.contains(&e.code()) => Refused::Now,
                _ => Refused::Never,
            }
        })
    }

    /// `None`: создалось, но кадры не того вида.
    fn on(output: &Output, monitor: Rect) -> Result<Self, Option<Error>> {
        let dup;
        // SAFETY: COM-вызовы с указателями на локальные переменные.
        unsafe {
            dup = output.output.DuplicateOutput(&output.device)?;
            let desc = dup.GetDesc();
            let straight = [DXGI_MODE_ROTATION_IDENTITY, DXGI_MODE_ROTATION_UNSPECIFIED];
            // Повёрнутый монитор DXGI отдаёт неповёрнутым.
            if !straight.contains(&desc.Rotation)
                || desc.ModeDesc.Format != DXGI_FORMAT_B8G8R8A8_UNORM
                || (desc.ModeDesc.Width, desc.ModeDesc.Height) != (monitor.width, monitor.height)
            {
                return Err(None);
            }
            let texture = D3D11_TEXTURE2D_DESC {
                Width: monitor.width,
                Height: monitor.height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_STAGING,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                ..Default::default()
            };
            let mut staging = None;
            let made = output
                .device
                .CreateTexture2D(&texture, None, Some(&mut staging));
            made?;
            Ok(Self {
                dup,
                context: output.context.clone(),
                staging: staging.ok_or(None)?,
                width: monitor.width,
                height: monitor.height,
                fresh: true,
            })
        }
    }

    /// Дописывает изменения в `screen` и называет их места. Ошибка: создавать заново.
    pub fn next(&mut self, wait_ms: u32, screen: &mut Image) -> Result<Vec<Rect>, Error> {
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource = None;
        // SAFETY: указатели на локальные переменные; полученный кадр возвращается ниже.
        unsafe {
            match self.dup.AcquireNextFrame(wait_ms, &mut info, &mut resource) {
                Ok(()) => {}
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(Vec::new()),
                Err(e) => return Err(e),
            }
            // Ноль: сдвинулся только курсор.
            let changed = match resource {
                Some(r) if info.LastPresentTime != 0 => {
                    r.cast().and_then(|t| self.copy(&t, screen))
                }
                _ => Ok(Vec::new()),
            };
            let released = self.dup.ReleaseFrame();
            let changed = changed?;
            released.map(|()| changed)
        }
    }

    unsafe fn copy(
        &mut self,
        from: &ID3D11Texture2D,
        screen: &mut Image,
    ) -> Result<Vec<Rect>, Error> {
        let whole = Rect {
            x: 0,
            y: 0,
            width: self.width,
            height: self.height,
        };
        let first = self.fresh;
        // SAFETY: кадр ещё не возвращён; области обрезаны по размеру обеих текстур.
        unsafe {
            let areas = match first {
                true => vec![whole],
                false => self.changed_rects()?.unwrap_or_else(|| vec![whole]),
            };
            let areas: Vec<Rect> = areas.iter().filter_map(|r| inside(r, whole)).collect();
            for r in &areas {
                let (left, top) = (r.x as u32, r.y as u32);
                let part = D3D11_BOX {
                    left,
                    top,
                    front: 0,
                    right: left + r.width,
                    bottom: top + r.height,
                    back: 1,
                };
                self.context.CopySubresourceRegion(
                    &self.staging,
                    0,
                    left,
                    top,
                    0,
                    from,
                    0,
                    Some(&part),
                );
            }
            if areas.is_empty() {
                return Ok(areas);
            }
            let mut map = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(&self.staging, 0, D3D11_MAP_READ, 0, Some(&mut map))?;
            let mut new = first.then(|| vec![0; screen.bgra.len()]);
            let target = new.as_mut().unwrap_or(&mut screen.bgra);
            let line = self.width as usize * 4;
            for r in &areas {
                let (x, len) = (r.x as usize * 4, r.width as usize * 4);
                for y in r.y as usize..r.y as usize + r.height as usize {
                    let source = map.pData.cast::<u8>().add(y * map.RowPitch as usize + x);
                    let source = std::slice::from_raw_parts(source, len);
                    if let Some(to) = target.get_mut(y * line + x..y * line + x + len) {
                        to.copy_from_slice(source);
                        opaque(to);
                    }
                }
            }
            self.context.Unmap(&self.staging, 0);
            self.fresh = false;
            let Some(new) = new else { return Ok(areas) };
            // Первый кадр приходит целиком, а место почти всё то же, что уже показано.
            let areas = differ(&screen.bgra, &new, self.width, self.height);
            screen.bgra = new;
            Ok(areas)
        }
    }

    /// `None`: изменения не перечислить.
    unsafe fn changed_rects(&self) -> Result<Option<Vec<Rect>>, Error> {
        let mut moved = vec![DXGI_OUTDUPL_MOVE_RECT::default(); MAX_RECTS];
        let mut dirty = vec![RECT::default(); MAX_RECTS];
        let size = |n: usize| (n * MAX_RECTS) as u32;
        let (mut moves, mut rects) = (0, 0);
        // SAFETY: размеры буферов в байтах верны.
        let got = unsafe {
            self.dup
                .GetFrameMoveRects(
                    size(size_of::<DXGI_OUTDUPL_MOVE_RECT>()),
                    moved.as_mut_ptr(),
                    &mut moves,
                )
                .and_then(|()| {
                    self.dup.GetFrameDirtyRects(
                        size(size_of::<RECT>()),
                        dirty.as_mut_ptr(),
                        &mut rects,
                    )
                })
        };
        match got {
            Ok(()) => {}
            Err(e) if e.code() == DXGI_ERROR_MORE_DATA => return Ok(None),
            Err(e) => return Err(e),
        }
        moved.truncate(moves as usize / size_of::<DXGI_OUTDUPL_MOVE_RECT>());
        dirty.truncate(rects as usize / size_of::<RECT>());
        let moved = moved.iter().map(|m| rect(&m.DestinationRect));
        Ok(Some(moved.chain(dirty.iter().map(rect)).collect()))
    }
}

fn inside(r: &Rect, whole: Rect) -> Option<Rect> {
    let cut = |from: i32, len: u32, side: u32| {
        let end = (i64::from(from) + i64::from(len)).clamp(0, side.into()) as i32;
        let from = from.max(0);
        (end > from).then(|| (from, (end - from) as u32))
    };
    let (x, width) = cut(r.x, r.width, whole.width)?;
    let (y, height) = cut(r.y, r.height, whole.height)?;
    Some(Rect {
        x,
        y,
        width,
        height,
    })
}

struct Output {
    output: IDXGIOutput1,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
}

/// Видеокарта, к которой подключён монитор, и он сам.
fn find(monitor: Rect) -> Option<Output> {
    // SAFETY: COM-вызовы с указателями на локальные переменные.
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
        for adapter in (0..).map_while(|i| factory.EnumAdapters1(i).ok()) {
            for output in (0..).map_while(|i| adapter.EnumOutputs(i).ok()) {
                let known = output.GetDesc().ok()?;
                if rect(&known.DesktopCoordinates) != monitor {
                    continue;
                }
                let (mut device, mut context) = (None, None);
                D3D11CreateDevice(
                    &adapter,
                    D3D_DRIVER_TYPE_UNKNOWN,
                    HMODULE::default(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    None,
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut context),
                )
                .ok()?;
                return Some(Output {
                    output: output.cast().ok()?,
                    device: device?,
                    context: context?,
                });
            }
        }
    }
    None
}

/// Второй дубликат одного монитора программе не дадут, поэтому такие тесты идут по одному.
#[cfg(test)]
pub static ONE: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
#[path = "../tests/common/moving.rs"]
mod moving;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture;
    use std::{
        sync::atomic::Ordering,
        time::{Duration, Instant},
    };

    #[test]
    fn cutting() {
        let whole = Rect {
            x: 0,
            y: 0,
            width: 100,
            height: 50,
        };
        let r = |x, y, width, height| Rect {
            x,
            y,
            width,
            height,
        };
        assert_eq!(inside(&r(-5, 40, 20, 20), whole), Some(r(0, 40, 15, 10)));
        assert_eq!(inside(&r(100, 0, 1, 1), whole), None);
        assert_eq!(inside(&r(0, 0, 0, 9), whole), None);
    }

    /// Изменения, собранные по областям, дают то же, что снимок целиком.
    #[test]
    #[ignore = "показывает своё окно на 3 секунды"]
    fn pieces_equal_whole() {
        let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: без указателей.
        let _ = unsafe {
            use windows::Win32::UI::HiDpi::*;
            SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)
        };
        let all = capture::displays().unwrap();
        let monitor = all.iter().find(|d| d.primary).unwrap().rect;
        let moving = moving::Moving::show();
        let mut screen = capture::grab(monitor).unwrap();
        let mut d = Duplicate::open(monitor).unwrap_or_else(|_| panic!("DXGI недоступен"));
        let (mut frames, mut points) = (0, 0u64);
        let mut run = |time: u64, screen: &mut Image| {
            let begin = Instant::now();
            while begin.elapsed() < Duration::from_millis(time) {
                let areas = d.next(20, screen).unwrap();
                frames += u32::from(!areas.is_empty());
                points += areas
                    .iter()
                    .map(|r| u64::from(r.width * r.height))
                    .sum::<u64>();
                std::thread::sleep(Duration::from_millis(30));
            }
        };
        run(2000, &mut screen);
        moving.still.store(true, Ordering::Relaxed);
        run(500, &mut screen);
        let (x, y, width, height) = moving::PLACE;
        let place = Rect {
            x,
            y,
            width: width as u32,
            height: height as u32,
        };
        let want = capture::grab(place).unwrap();
        let line = monitor.width as usize * 4;
        let same = want.bgra.chunks(width as usize * 4).enumerate();
        let wrong = same
            .filter(|(i, row)| {
                let at = (y as usize + i) * line + x as usize * 4;
                screen.bgra[at..at + row.len()] != **row
            })
            .count();
        assert_eq!(wrong, 0, "строк с отличиями");
        let average = points / u64::from(frames.max(1));
        println!("кадров {frames}, в среднем {average} точек");
        assert!(frames > 20);
    }

    /// Полоска скрыта и от DXGI: там, где она стоит, видно то же, что было до неё.
    #[test]
    #[ignore = "показывает полоску на секунду"]
    fn badge_is_hidden() {
        let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
        crate::desktop::prepare().unwrap();
        let all = capture::displays().unwrap();
        let monitor = all.iter().find(|d| d.primary).unwrap().rect;
        let before = capture::grab(monitor).unwrap();
        let mut screen = capture::grab(monitor).unwrap();
        let _badge = crate::badge::Badge::show(false, monitor).unwrap();
        std::thread::sleep(Duration::from_millis(700));
        let mut d = Duplicate::open(monitor).unwrap_or_else(|_| panic!("DXGI недоступен"));
        let begin = Instant::now();
        while d.fresh {
            assert!(begin.elapsed() < Duration::from_secs(5), "экран неподвижен");
            d.next(200, &mut screen).unwrap();
        }
        let (middle, line) = (monitor.width as usize / 2, monitor.width as usize * 4);
        let columns = (middle - 50) * 4..(middle + 50) * 4;
        let changed: usize = (2..18)
            .map(|y| {
                let row = |i: &Image| i.bgra[y * line..][columns.clone()].to_vec();
                let pairs = row(&before).into_iter().zip(row(&screen));
                // Отличие в единицу даёт сама система, смешивая окна заново.
                pairs.filter(|(a, b)| a.abs_diff(*b) > 8).count()
            })
            .sum();
        assert!(changed < 100 * 16, "байт с отличиями: {changed}");
    }
}
