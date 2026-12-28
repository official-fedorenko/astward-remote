//! Захват через X11. У Wayland общего способа без участия пользователя нет.

use crate::{Display, Image};
use homectl_module_sdk::Fail;
use x11rb::{
    connection::{Connection, RequestConnection},
    errors::ReplyError,
    protocol::{
        randr::{self, ConnectionExt as _},
        xproto::{ConnectionExt as _, ImageFormat, ImageOrder, Screen as Root, Visualtype},
        ErrorKind,
    },
    rust_connection::RustConnection,
};

/// Ответ сервера с картинкой приходит целиком, поэтому большой экран читается полосами.
const STRIP_BYTES: usize = 4 * 1024 * 1024;

pub struct Screen {
    conn: RustConnection,
    root: Root,
}

fn no_display(text: impl Into<String>) -> Fail {
    Fail::new("no_display", text)
}

fn failed(e: impl std::fmt::Display) -> Fail {
    Fail::internal(format!("X11: {e}"))
}

impl Screen {
    pub fn open() -> Result<Self, Fail> {
        let set = |name| std::env::var_os(name).is_some_and(|v| !v.is_empty());
        let session = std::env::var("XDG_SESSION_TYPE").unwrap_or_default();
        if set("WAYLAND_DISPLAY") || session == "wayland" {
            return Err(wayland());
        }
        if !set("DISPLAY") {
            return Err(no_display(
                "графического экрана нет: переменная DISPLAY не задана",
            ));
        }
        let screen = Self::connect()?;
        // Окружение могло не сказать о Wayland, но XWayland отдал бы чёрный корень.
        let xwayland = screen.conn.extension_information("XWAYLAND");
        if xwayland.map_err(failed)?.is_some() {
            return Err(wayland());
        }
        Ok(screen)
    }

    fn connect() -> Result<Self, Fail> {
        let (conn, number) = x11rb::connect(None)
            .map_err(|e| no_display(format!("нет связи с сервером X11: {e}")))?;
        let root = conn.setup().roots.get(number).cloned();
        let root = root.ok_or_else(|| no_display("у сервера X11 нет экрана"))?;
        Ok(Self { conn, root })
    }

    pub fn displays(&self) -> Result<Vec<Display>, Fail> {
        // Мониторы по отдельности умеет RandR 1.5; без него весь экран считается одним.
        let monitors = || -> Option<Vec<Display>> {
            let c = &self.conn;
            c.extension_information(randr::X11_EXTENSION_NAME).ok()??;
            let v = c.randr_query_version(1, 5).ok()?.reply().ok()?;
            if (v.major_version, v.minor_version) < (1, 5) {
                return None;
            }
            let found = c.randr_get_monitors(self.root.root, true).ok()?.reply();
            let all = found.ok()?.monitors.into_iter().map(|m| Display {
                name: self.atom(m.name),
                x: m.x.into(),
                y: m.y.into(),
                width: m.width.into(),
                height: m.height.into(),
                primary: m.primary,
            });
            Some(all.filter_map(|d| self.clip(d)).collect())
        };
        match monitors() {
            Some(all) if !all.is_empty() => Ok(all),
            _ => Ok(vec![Display {
                name: String::new(),
                x: 0,
                y: 0,
                width: self.root.width_in_pixels.into(),
                height: self.root.height_in_pixels.into(),
                primary: true,
            }]),
        }
    }

    fn atom(&self, atom: u32) -> String {
        let reply = self.conn.get_atom_name(atom).ok().map(|c| c.reply());
        match reply {
            Some(Ok(r)) => String::from_utf8_lossy(&r.name).chars().take(64).collect(),
            _ => String::new(),
        }
    }

    /// За пределами корневого окна GetImage отвечает ошибкой.
    fn clip(&self, d: Display) -> Option<Display> {
        let cut = |pos: i32, len: u32, max: u16| {
            let end = (i64::from(pos) + i64::from(len)).min(max.into());
            let start = i64::from(pos.max(0));
            (end > start).then(|| (start as i32, (end - start) as u32))
        };
        let (x, width) = cut(d.x, d.width, self.root.width_in_pixels)?;
        let (y, height) = cut(d.y, d.height, self.root.height_in_pixels)?;
        Some(Display {
            x,
            y,
            width,
            height,
            ..d
        })
    }

    pub fn grab(&self, area: &Display) -> Result<Image, Fail> {
        self.grab_from(self.root.root, area)
    }

    fn grab_from(&self, drawable: u32, area: &Display) -> Result<Image, Fail> {
        let setup = self.conn.setup();
        let depth = self.root.root_depth;
        let format = setup.pixmap_formats.iter().find(|f| f.depth == depth);
        let format = format.ok_or_else(|| failed("неизвестная глубина цвета"))?;
        let visual = self
            .root
            .allowed_depths
            .iter()
            .flat_map(|d| &d.visuals)
            .find(|v| v.visual_id == self.root.root_visual)
            .ok_or_else(|| failed("нет описания цветов"))?;
        let pixels = Pixels::new(
            visual,
            format.bits_per_pixel,
            setup.image_byte_order == ImageOrder::LSB_FIRST,
        )?;
        let width = area.width as usize;
        let pad = usize::from(format.scanline_pad).max(8);
        let stride = (width * usize::from(format.bits_per_pixel)).div_ceil(pad) * pad / 8;
        let rows = (STRIP_BYTES / stride.max(1)).clamp(1, 4096) as u32;

        let small = |n: i64| i16::try_from(n).map_err(|_| failed("координаты вне экрана"));
        let mut rgb = Vec::with_capacity(width * area.height as usize * 3);
        let mut done = 0;
        while done < area.height {
            let part = rows.min(area.height - done);
            let reply = self
                .conn
                .get_image(
                    ImageFormat::Z_PIXMAP,
                    drawable,
                    small(area.x.into())?,
                    small(i64::from(area.y) + i64::from(done))?,
                    area.width as u16,
                    part as u16,
                    !0,
                )
                .map_err(failed)?
                .reply()
                .map_err(|e| match e {
                    // Так отвечает XWayland, который не признался расширением.
                    ReplyError::X11Error(e) if e.error_kind == ErrorKind::Match => wayland(),
                    e => failed(e),
                })?;
            if reply.data.len() < stride * part as usize {
                return Err(failed("сервер прислал меньше данных, чем обещал"));
            }
            for row in reply.data.chunks_exact(stride).take(part as usize) {
                pixels.convert(row, width, &mut rgb);
            }
            done += part;
        }
        Ok(Image {
            width: area.width,
            height: area.height,
            rgb,
        })
    }
}

fn wayland() -> Fail {
    no_display("сеанс Wayland: снимок без участия пользователя в нём невозможен, нужен сеанс X11")
}

/// Раскладка точки: сколько байт и где лежат каналы.
struct Pixels {
    bytes: usize,
    little: bool,
    masks: [u32; 3],
}

impl Pixels {
    fn new(visual: &Visualtype, bits: u8, little: bool) -> Result<Self, Fail> {
        let masks = [visual.red_mask, visual.green_mask, visual.blue_mask];
        if !matches!(bits, 16 | 24 | 32) || masks.contains(&0) {
            return Err(failed("экран с палитрой не поддерживается"));
        }
        Ok(Self {
            bytes: usize::from(bits / 8),
            little,
            masks,
        })
    }

    fn convert(&self, row: &[u8], width: usize, rgb: &mut Vec<u8>) {
        for p in row.chunks_exact(self.bytes).take(width) {
            let mut value = 0u32;
            for i in 0..self.bytes {
                let b = if self.little {
                    p[self.bytes - 1 - i]
                } else {
                    p[i]
                };
                value = value << 8 | u32::from(b);
            }
            rgb.extend(self.masks.map(|mask| {
                let max = u64::from(mask >> mask.trailing_zeros());
                let v = u64::from((value & mask) >> mask.trailing_zeros());
                (v * 255 / max) as u8
            }));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pixel_layouts() {
        let layout = |bytes, little, masks| Pixels {
            bytes,
            little,
            masks,
        };
        let convert = |p: Pixels, row: &[u8], width| {
            let mut rgb = Vec::new();
            p.convert(row, width, &mut rgb);
            rgb
        };
        let rgb888 = [0xff0000, 0xff00, 0xff];
        // BGRX, одна точка и выравнивание строки.
        let row = [3, 2, 1, 0, 9, 9, 9, 9];
        assert_eq!(convert(layout(4, true, rgb888), &row, 1), [1, 2, 3]);
        assert_eq!(
            convert(layout(4, false, rgb888), &[0, 1, 2, 3], 1),
            [1, 2, 3]
        );
        assert_eq!(convert(layout(3, true, rgb888), &[3, 2, 1], 1), [1, 2, 3]);
        let rgb565 = [0xf800, 0x07e0, 0x001f];
        assert_eq!(
            convert(layout(2, true, rgb565), &[0xff, 0xff, 0x00, 0xf8], 2),
            [255, 255, 255, 255, 0, 0]
        );
    }

    /// Обмен с настоящим сервером, если он есть. Снимается не экран, а картинка,
    /// нарисованная тестом в памяти сервера: заливка и полоса внизу, дальше первой порции.
    #[test]
    fn grab_from_running_server() {
        use x11rb::protocol::xproto::{CreateGCAux, Rectangle};
        let Ok(screen) = Screen::connect() else {
            eprintln!("сервера X11 нет, проверка пропущена");
            return;
        };
        assert!(!screen.displays().unwrap().is_empty());
        let (c, root) = (&screen.conn, &screen.root);
        let (width, height) = (1001u16, 1500u16);
        let pixmap = c.generate_id().unwrap();
        c.create_pixmap(root.root_depth, pixmap, root.root, width, height)
            .unwrap();
        for (color, y) in [(0x0010_2030, 0), (0x00ff_0080, 1400)] {
            let gc = c.generate_id().unwrap();
            c.create_gc(gc, pixmap, &CreateGCAux::new().foreground(color))
                .unwrap();
            let rect = Rectangle {
                x: 0,
                y,
                width,
                height,
            };
            c.poly_fill_rectangle(pixmap, gc, &[rect]).unwrap();
        }
        let area = Display {
            name: String::new(),
            x: 1,
            y: 100,
            width: 1000,
            height: 1400,
            primary: true,
        };
        let image = screen.grab_from(pixmap, &area).unwrap();
        assert_eq!(image.rgb.len(), 1000 * 1400 * 3);
        if root.root_depth >= 24 {
            assert!(image.rgb[..1000 * 1300 * 3]
                .chunks(3)
                .all(|p| p == [0x10, 0x20, 0x30]));
            assert!(image.rgb[1000 * 1300 * 3..]
                .chunks(3)
                .all(|p| p == [0xff, 0, 0x80]));
        }
    }
}
