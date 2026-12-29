//! Сжатие картинок через WIC, встроенный в Windows.

use crate::{
    capture::failed,
    types::{Image, Rect},
};
use homectl_module_sdk::Fail;
use windows::{
    core::{w, Error, GUID, PCWSTR, PWSTR},
    Win32::{
        Graphics::Imaging::{
            CLSID_WICImagingFactory, GUID_ContainerFormatJpeg, GUID_ContainerFormatPng,
            GUID_WICPixelFormat24bppBGR, IWICImagingFactory, WICBitmapEncoderNoCache,
            WICJpegYCrCbSubsampling420, WICJpegYCrCbSubsampling444,
        },
        System::{
            Com::{
                CoCreateInstance, CoInitializeEx, StructuredStorage::CreateStreamOnHGlobal,
                StructuredStorage::PROPBAG2, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
                STATFLAG_NONAME, STATSTG, STREAM_SEEK_SET,
            },
            Variant::VARIANT,
        },
    },
};

/// С этого качества цвет не прореживается: мелкий цветной текст остаётся чётким.
const FULL_COLOUR: u8 = 80;

pub fn jpeg(image: &Image, quality: u8) -> Result<Vec<u8>, Fail> {
    part(image, whole(image), quality)
}

pub fn png(image: &Image) -> Result<Vec<u8>, Fail> {
    encode(image, whole(image), None)
}

/// JPEG одной области; она целиком внутри картинки.
pub fn part(image: &Image, area: Rect, quality: u8) -> Result<Vec<u8>, Fail> {
    encode(image, area, Some(quality))
}

fn whole(image: &Image) -> Rect {
    Rect {
        x: 0,
        y: 0,
        width: image.width,
        height: image.height,
    }
}

thread_local! {
    static FACTORY: Result<IWICImagingFactory, Error> = {
        // SAFETY: без указателей. Поток мог включить COM сам и иначе: WIC работает и так.
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)
        }
    };
}

fn encode(image: &Image, area: Rect, quality: Option<u8>) -> Result<Vec<u8>, Fail> {
    // Кодеру JPEG нужны три байта на точку.
    let mut bgr = Vec::with_capacity(area.width as usize * area.height as usize * 3);
    let line = image.width as usize * 4;
    let columns = area.x as usize * 4..(area.x as usize + area.width as usize) * 4;
    let rows = image.bgra.chunks_exact(line.max(1));
    for row in rows.skip(area.y as usize).take(area.height as usize) {
        let row = row.get(columns.clone()).unwrap_or_default();
        bgr.extend(
            row.as_chunks::<4>()
                .0
                .iter()
                .flat_map(|p| [p[0], p[1], p[2]]),
        );
    }
    if bgr.is_empty() || bgr.len() != area.width as usize * area.height as usize * 3 {
        return Err(Fail::internal("область снимка"));
    }
    FACTORY
        .with(|f| write(f.as_ref().map_err(Clone::clone)?, &bgr, area, quality))
        .map_err(|e| failed("WIC", &e))
}

fn write(
    factory: &IWICImagingFactory,
    bgr: &[u8],
    area: Rect,
    quality: Option<u8>,
) -> Result<Vec<u8>, Error> {
    let kind: *const GUID = match quality {
        Some(_) => &GUID_ContainerFormatJpeg,
        None => &GUID_ContainerFormatPng,
    };
    // SAFETY: COM-вызовы; указатели живут дольше вызовов, размер буфера проверен в `encode`.
    unsafe {
        let stream = CreateStreamOnHGlobal(Default::default(), true)?;
        let encoder = factory.CreateEncoder(kind, std::ptr::null())?;
        encoder.Initialize(&stream, WICBitmapEncoderNoCache)?;
        let (mut frame, mut options) = (None, None);
        encoder.CreateNewFrame(&mut frame, &mut options)?;
        let frame = frame.ok_or_else(Error::empty)?;
        if let (Some(q), Some(bag)) = (quality, &options) {
            let set = |name: PCWSTR, value: VARIANT| {
                let option = PROPBAG2 {
                    pstrName: PWSTR(name.as_ptr().cast_mut()),
                    ..Default::default()
                };
                bag.Write(1, &option, &value)
            };
            set(w!("ImageQuality"), VARIANT::from(f32::from(q) / 100.0))?;
            let colour = match q >= FULL_COLOUR {
                true => WICJpegYCrCbSubsampling444,
                false => WICJpegYCrCbSubsampling420,
            };
            set(w!("JpegYCrCbSubsampling"), VARIANT::from(colour.0 as u8))?;
        }
        frame.Initialize(options.as_ref())?;
        frame.SetSize(area.width, area.height)?;
        let mut format = GUID_WICPixelFormat24bppBGR;
        frame.SetPixelFormat(&mut format)?;
        frame.WritePixels(area.height, area.width * 3, bgr)?;
        frame.Commit()?;
        encoder.Commit()?;
        let mut info = STATSTG::default();
        stream.Stat(&mut info, STATFLAG_NONAME)?;
        stream.Seek(0, STREAM_SEEK_SET, None)?;
        let mut out = vec![0; info.cbSize as usize];
        let mut read = 0;
        stream
            .Read(out.as_mut_ptr().cast(), out.len() as u32, Some(&mut read))
            .ok()?;
        out.truncate(read as usize);
        Ok(out)
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn decode(jpeg: &[u8]) -> Image {
        use windows::Win32::Graphics::Imaging::*;
        FACTORY.with(|f| {
            // SAFETY: COM-вызовы, размеры буферов верные.
            unsafe {
                let f = f.as_ref().unwrap();
                let stream = f.CreateStream().unwrap();
                stream.InitializeFromMemory(jpeg).unwrap();
                let all = WICDecodeMetadataCacheOnDemand;
                let d = f.CreateDecoderFromStream(&stream, std::ptr::null(), all);
                let frame = d.unwrap().GetFrame(0).unwrap();
                let bgra = WICConvertBitmapSource(&GUID_WICPixelFormat32bppBGRA, &frame).unwrap();
                let (mut width, mut height) = (0, 0);
                bgra.GetSize(&mut width, &mut height).unwrap();
                let mut out = vec![0; (width * height * 4) as usize];
                bgra.CopyPixels(std::ptr::null(), width * 4, &mut out)
                    .unwrap();
                Image {
                    width,
                    height,
                    bgra: out,
                }
            }
        })
    }

    fn image() -> Image {
        let line = |y: u32| (0..64u32).flat_map(move |x| [(x * 4) as u8, (y * 4) as u8, 128, 0]);
        Image {
            width: 64,
            height: 48,
            bgra: (0..48).flat_map(line).collect(),
        }
    }

    /// Стороны из заголовка SOF0 и признак полного цвета.
    fn sides(jpeg: &[u8]) -> (u16, u16, bool) {
        let at = jpeg.windows(2).position(|w| w == [0xff, 0xc0]).unwrap();
        let two = |i: usize| u16::from_be_bytes([jpeg[at + i], jpeg[at + i + 1]]);
        (two(7), two(5), jpeg[at + 11] == 0x11)
    }

    #[test]
    fn formats() {
        let i = image();
        let j = jpeg(&i, 60).unwrap();
        assert_eq!(
            (&j[..3], sides(&j)),
            (&[0xff, 0xd8, 0xff][..], (64, 48, false))
        );
        assert_eq!(sides(&jpeg(&i, 90).unwrap()), (64, 48, true));
        let area = Rect {
            x: 60,
            y: 40,
            width: 4,
            height: 8,
        };
        assert_eq!(sides(&part(&i, area, 60).unwrap()), (4, 8, false));
        assert_eq!(png(&i).unwrap()[..8], *b"\x89PNG\r\n\x1a\n");
        // Из другого потока тоже.
        let other = std::thread::spawn(|| jpeg(&image(), 60).unwrap());
        assert_eq!(other.join().unwrap(), j);
    }

    #[test]
    fn outside_is_refused() {
        let area = Rect {
            x: 60,
            y: 40,
            width: 5,
            height: 8,
        };
        assert!(part(&image(), area, 60).is_err());
    }
}
