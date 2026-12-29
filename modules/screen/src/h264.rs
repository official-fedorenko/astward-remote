//! Кодер H.264 через Media Foundation: аппаратный или программный Microsoft.
//!
//! Живёт в отдельном потоке (`video.rs`) и вправе зависнуть: чужой драйвер ждут там, а не здесь.
//! В Windows N этих библиотек нет, поэтому функции берутся из них во время работы: попади они
//! в таблицу импорта, модуль там не запустился бы вовсе.

use crate::video::{Coder, Setup};
use std::{ffi::c_void, mem::transmute, sync::OnceLock};
use windows::{
    core::{s, w, Error, Interface, Result, GUID, HRESULT},
    Win32::{
        Foundation::{E_FAIL, E_NOTIMPL},
        Media::MediaFoundation::*,
        System::{
            Com::{
                CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_INPROC_SERVER,
                COINIT_MULTITHREADED,
            },
            LibraryLoader::{GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32},
            Variant::VARIANT,
        },
    },
};

/// Программный кодер Microsoft. По названию вида, а не из общего списка: туда попадают и
/// кодеры, которые принесли посторонние программы.
const SOFTWARE: GUID = GUID::from_u128(0x6ca50344_051a_4ded_9779_a43305165e35);
/// Входные буферы ходят по кругу: выдав кадр, кодер мог ещё не отпустить его исходник.
const BUFFERS: usize = 4;

type Create = unsafe extern "system" fn(*mut *mut c_void) -> HRESULT;
type Buffer = unsafe extern "system" fn(u32, *mut *mut c_void) -> HRESULT;
type List = unsafe extern "system" fn(
    GUID,
    MFT_ENUM_FLAG,
    *const MFT_REGISTER_TYPE_INFO,
    *const MFT_REGISTER_TYPE_INFO,
    *mut *mut Option<IMFActivate>,
    *mut u32,
) -> HRESULT;

struct Library {
    media_type: Create,
    sample: Create,
    buffer: Buffer,
    list: List,
}

impl Library {
    /// `None`: Media Foundation в этой Windows нет.
    fn get() -> Option<&'static Self> {
        static LIBRARY: OnceLock<Option<Library>> = OnceLock::new();
        LIBRARY.get_or_init(Self::load).as_ref()
    }

    fn load() -> Option<Self> {
        type Startup = unsafe extern "system" fn(u32, u32) -> HRESULT;
        type Found = unsafe extern "system" fn() -> isize;
        // SAFETY: виды функций взяты из mfapi.h; библиотека не выгружается никогда.
        unsafe {
            let dll = LoadLibraryExW(w!("mfplat.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32).ok()?;
            let find = |name| GetProcAddress(dll, name);
            let startup = transmute::<Found, Startup>(find(s!("MFStartup"))?);
            let library = Self {
                media_type: transmute::<Found, Create>(find(s!("MFCreateMediaType"))?),
                sample: transmute::<Found, Create>(find(s!("MFCreateSample"))?),
                buffer: transmute::<Found, Buffer>(find(s!("MFCreateMemoryBuffer"))?),
                list: transmute::<Found, List>(find(s!("MFTEnumEx"))?),
            };
            startup(MF_VERSION, MFSTARTUP_LITE).ok().ok()?;
            Some(library)
        }
    }

    unsafe fn make<T: Interface>(&self, create: Create) -> Result<T> {
        let mut p = std::ptr::null_mut();
        // SAFETY: функция создаёт объект вида `T`, ссылка переходит к нам.
        unsafe {
            create(&mut p).ok()?;
            if p.is_null() {
                return Err(E_FAIL.into());
            }
            Ok(T::from_raw(p))
        }
    }

    /// Вид потока: размер, частота и цвета, какие даёт `convert.rs`.
    fn media_type(&self, setup: &Setup, kind: &GUID) -> Result<IMFMediaType> {
        let two = |high: u32, low: u32| u64::from(high) << 32 | u64::from(low);
        // SAFETY: вид объекта верный, дальше обычные COM-вызовы.
        unsafe {
            let t: IMFMediaType = self.make(self.media_type)?;
            t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            t.SetGUID(&MF_MT_SUBTYPE, kind)?;
            t.SetUINT64(&MF_MT_FRAME_SIZE, two(setup.width, setup.height))?;
            t.SetUINT64(&MF_MT_FRAME_RATE, two(setup.fps, 1))?;
            t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, two(1, 1))?;
            for (name, value) in [
                (&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0),
                (&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0),
                (&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0),
                (&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0),
                (&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0),
            ] {
                t.SetUINT32(name, value as u32)?;
            }
            Ok(t)
        }
    }

    fn sample(&self) -> Result<IMFSample> {
        // SAFETY: вид объекта верный.
        unsafe { self.make(self.sample) }
    }

    fn buffer(&self, size: u32) -> Result<IMFMediaBuffer> {
        let mut p = std::ptr::null_mut();
        // SAFETY: то же.
        unsafe {
            (self.buffer)(size, &mut p).ok()?;
            Ok(IMFMediaBuffer::from_raw(p))
        }
    }

    /// Аппаратные кодеры, лучшие первыми. Среди них бывают и те, для которых нет видеокарты.
    fn hardware(&self) -> Vec<IMFActivate> {
        let to = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_H264,
        };
        let (mut all, mut count) = (std::ptr::null_mut(), 0);
        // SAFETY: система отдаёт массив из `count` ссылок, владеть ими и массивом нам.
        unsafe {
            let flags = MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER;
            let category = MFT_CATEGORY_VIDEO_ENCODER;
            let done = (self.list)(category, flags, std::ptr::null(), &to, &mut all, &mut count);
            if done.is_err() || all.is_null() {
                return Vec::new();
            }
            let found = (0..count as usize).filter_map(|i| std::ptr::read(all.add(i)));
            let found = found.collect();
            CoTaskMemFree(Some(all.cast()));
            found
        }
    }
}

type Opened = std::result::Result<Box<dyn Coder>, String>;

/// Кодер с этим номером: сначала аппаратные, последним программный. `None`: больше нет.
pub fn open(index: usize, setup: &Setup) -> Option<Opened> {
    let library = Library::get()?;
    // SAFETY: без указателей. Поток свой, другого вида COM в нём нет.
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let mut hardware = library.hardware();
    if index > hardware.len() {
        return None;
    }
    let from = (index < hardware.len()).then(|| hardware.swap_remove(index));
    let made = Encoder::new(library, from.clone(), setup);
    if let (Err(_), Some(from)) = (&made, &from) {
        // SAFETY: без указателей. Созданный наполовину кодер занял бы место в видеокарте.
        let _ = unsafe { from.ShutdownObject() };
    }
    Some(match made {
        Ok(e) => Ok(Box::new(e)),
        Err(e) => Err(e.to_string()),
    })
}

/// Наибольший кадр, байт: без предела смена картинки заняла бы 350 КБ и на полсекунды забила
/// канал. Битрейт здесь на полную частоту, настоящая обычно вдвое ниже.
fn buffer(rate: u32) -> u32 {
    (rate / 128).clamp(40_000, 250_000)
}

struct Encoder {
    library: &'static Library,
    transform: IMFTransform,
    api: Option<ICodecAPI>,
    from: Option<IMFActivate>,
    /// Есть у аппаратных: они сами говорят, когда дать кадр и когда забрать.
    events: Option<IMFMediaEventGenerator>,
    needs: u32,
    /// Память под сжатый кадр выделяет сам кодер.
    provides: bool,
    output: u32,
    buffers: [Option<IMFMediaBuffer>; BUFFERS],
    count: usize,
    duration: i64,
    rate: u32,
}

impl Encoder {
    fn new(library: &'static Library, from: Option<IMFActivate>, setup: &Setup) -> Result<Self> {
        // SAFETY: COM-вызовы с указателями на локальные переменные.
        unsafe {
            let transform: IMFTransform = match &from {
                Some(a) => a.ActivateObject()?,
                None => CoCreateInstance(&SOFTWARE, None, CLSCTX_INPROC_SERVER)?,
            };
            let hard = from.is_some();
            if hard {
                transform
                    .GetAttributes()?
                    .SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
            }
            let api: Option<ICodecAPI> = transform.cast().ok();
            // Не каждый кодер принимает всё; негодный отсеет проба.
            let set = |name: &GUID, value: VARIANT| {
                if let Some(api) = &api {
                    let _ = api.SetValue(name, &value);
                }
            };
            let cbr = eAVEncCommonRateControlMode_CBR.0 as u32;
            set(&CODECAPI_AVEncCommonRateControlMode, cbr.into());
            set(&CODECAPI_AVEncCommonMeanBitRate, setup.rate.into());
            set(&CODECAPI_AVEncCommonBufferSize, buffer(setup.rate).into());
            set(&CODECAPI_AVLowLatencyMode, true.into());
            set(&CODECAPI_AVEncMPVDefaultBPictureCount, 0u32.into());
            // Ключевые только по запросу.
            set(&CODECAPI_AVEncMPVGOPSize, 0x7fff_ffffu32.into());
            set(&CODECAPI_AVEncVideoMaxNumRefFrame, 1u32.into());
            let constrained = eAVEncH264VProfile_ConstrainedBase.0 as u32;
            let baseline = eAVEncH264VProfile_Base.0 as u32;
            let level = Some(u32::from(setup.level));
            let mut chosen = Err(Error::from(E_FAIL));
            for (profile, level) in [
                (constrained, level),
                (constrained, None),
                (baseline, level),
                (baseline, None),
            ] {
                let t = library.media_type(setup, &MFVideoFormat_H264)?;
                t.SetUINT32(&MF_MT_AVG_BITRATE, setup.rate)?;
                t.SetUINT32(&MF_MT_MPEG2_PROFILE, profile)?;
                if let Some(level) = level {
                    t.SetUINT32(&MF_MT_MPEG2_LEVEL, level)?;
                }
                chosen = transform.SetOutputType(0, &t, 0);
                if chosen.is_ok() {
                    break;
                }
            }
            chosen?;
            let t = library.media_type(setup, &MFVideoFormat_NV12)?;
            transform.SetInputType(0, &t, 0)?;
            let info = transform.GetOutputStreamInfo(0)?;
            let own =
                MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok(Self {
                library,
                events: hard.then(|| transform.cast()).transpose()?,
                transform,
                api,
                from,
                needs: 0,
                provides: info.dwFlags & own as u32 != 0,
                output: info.cbSize.max(setup.width * setup.height * 3 / 2 + 1024),
                buffers: Default::default(),
                count: 0,
                duration: 10_000_000 / i64::from(setup.fps.max(1)),
                rate: setup.rate,
            })
        }
    }

    fn set(&self, name: &GUID, value: VARIANT) -> Result<()> {
        let api = self.api.as_ref().ok_or(Error::from(E_NOTIMPL))?;
        // SAFETY: указатели на живые переменные.
        unsafe { api.SetValue(name, &value) }
    }

    fn give(&mut self, nv12: &[u8]) -> Result<()> {
        let slot = &mut self.buffers[self.count % BUFFERS];
        if slot.is_none() {
            *slot = Some(self.library.buffer(nv12.len() as u32)?);
        }
        let buffer = slot.as_ref().ok_or(Error::from(E_FAIL))?;
        // SAFETY: буфер не короче `nv12`: размер картинки у кодера один на всю жизнь.
        unsafe {
            let (mut to, mut size) = (std::ptr::null_mut(), 0);
            buffer.Lock(&mut to, Some(&mut size), None)?;
            let len = nv12.len().min(size as usize);
            std::ptr::copy_nonoverlapping(nv12.as_ptr(), to, len);
            buffer.Unlock()?;
            buffer.SetCurrentLength(len as u32)?;
            let sample = self.library.sample()?;
            sample.AddBuffer(buffer)?;
            // Время ровное, а не настоящее: после долгого покоя кодер счёл бы, что накопил
            // право на огромный кадр.
            sample.SetSampleTime(self.count as i64 * self.duration)?;
            sample.SetSampleDuration(self.duration)?;
            self.count += 1;
            self.transform.ProcessInput(0, &sample, 0)
        }
    }

    /// `None`: кодер ждёт следующего кадра.
    fn take(&mut self) -> Result<Option<Vec<u8>>> {
        // SAFETY: содержимое структуры освобождается здесь же, данные копируются до `Unlock`.
        unsafe {
            loop {
                let mut out = [MFT_OUTPUT_DATA_BUFFER::default()];
                if !self.provides {
                    let sample = self.library.sample()?;
                    sample.AddBuffer(&self.library.buffer(self.output)?)?;
                    out[0].pSample = std::mem::ManuallyDrop::new(Some(sample));
                }
                let done = self.transform.ProcessOutput(0, &mut out, &mut 0);
                let sample = std::mem::ManuallyDrop::take(&mut out[0].pSample);
                drop(std::mem::ManuallyDrop::take(&mut out[0].pEvents));
                match done {
                    Ok(()) => {}
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(None),
                    Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                        let t = self.transform.GetOutputAvailableType(0, 0)?;
                        self.transform.SetOutputType(0, &t, 0)?;
                        // Аппаратный сам скажет, когда продолжить.
                        if self.events.is_some() {
                            return Ok(None);
                        }
                        continue;
                    }
                    Err(e) => return Err(e),
                }
                let buffer = sample
                    .ok_or(Error::from(E_FAIL))?
                    .ConvertToContiguousBuffer()?;
                let (mut from, mut len) = (std::ptr::null_mut(), 0);
                buffer.Lock(&mut from, None, Some(&mut len))?;
                let bytes = std::slice::from_raw_parts(from, len as usize).to_vec();
                buffer.Unlock()?;
                return Ok(Some(bytes));
            }
        }
    }

    /// Ждёт событий, пока не придёт `want`.
    fn wait(&mut self, want: MF_EVENT_TYPE) -> Result<()> {
        let Some(events) = self.events.clone() else {
            return Ok(());
        };
        loop {
            if want == METransformNeedInput && self.needs > 0 {
                self.needs -= 1;
                return Ok(());
            }
            // SAFETY: без указателей. Ждёт сколько угодно: за временем следит другой поток.
            let kind = unsafe {
                let e = events.GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0))?;
                e.GetStatus()?.ok()?;
                MF_EVENT_TYPE(e.GetType()? as i32)
            };
            if kind == METransformNeedInput {
                self.needs += 1;
            } else if kind == want {
                return Ok(());
            }
        }
    }

    fn encode(&mut self, nv12: &[u8], key: bool, rate: u32) -> Result<Vec<u8>> {
        if rate != self.rate {
            // Не принял новый битрейт: работает с прежним, лишнее сдержит частота кадров.
            let _ = self.set(&CODECAPI_AVEncCommonMeanBitRate, rate.into());
            let _ = self.set(&CODECAPI_AVEncCommonBufferSize, buffer(rate).into());
            self.rate = rate;
        }
        self.wait(METransformNeedInput)?;
        if key {
            self.set(&CODECAPI_AVEncVideoForceKeyFrame, 1u32.into())?;
        }
        self.give(nv12)?;
        loop {
            self.wait(METransformHaveOutput)?;
            match self.take()? {
                Some(bytes) => return Ok(bytes),
                // Программный обязан выдать кадр сразу: иначе это задержка на кадр.
                None if self.events.is_none() => return Err(MF_E_TRANSFORM_NEED_MORE_INPUT.into()),
                None => {}
            }
        }
    }
}

impl Coder for Encoder {
    fn encode(
        &mut self,
        nv12: &[u8],
        key: bool,
        rate: u32,
    ) -> std::result::Result<Vec<u8>, String> {
        self.encode(nv12, key, rate).map_err(|e| e.to_string())
    }
    fn hardware(&self) -> bool {
        self.events.is_some()
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY: COM-вызовы без указателей; ошибки уже ничего не меняют.
        unsafe {
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            if let Some(from) = &self.from {
                let _ = from.ShutdownObject();
            }
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::{avc::Tidy, convert::Nv12, types::Image};

    /// Только программный.
    pub fn software(index: usize, setup: &Setup) -> Option<Opened> {
        let library = Library::get()?;
        // SAFETY: без указателей.
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let made = Encoder::new(library, None, setup).map_err(|e| e.to_string());
        (index == 0).then(|| made.map(|e| Box::new(e) as Box<dyn Coder>))
    }

    /// Декодер Microsoft: смотрит на поток так же строго, как браузер.
    pub struct Decoder {
        transform: IMFTransform,
        width: u32,
        height: u32,
        coded: (usize, usize),
        count: i64,
    }

    impl Decoder {
        pub fn new(width: u32, height: u32) -> Self {
            const CLASS: GUID = GUID::from_u128(0x62ce7e72_4c71_4d20_b15d_452831a87d9d);
            let library = Library::get().unwrap();
            // SAFETY: COM-вызовы с указателями на локальные переменные.
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                let transform: IMFTransform =
                    CoCreateInstance(&CLASS, None, CLSCTX_INPROC_SERVER).unwrap();
                let quick = transform.GetAttributes().unwrap();
                quick.SetUINT32(&CODECAPI_AVLowLatencyMode, 1).unwrap();
                let t: IMFMediaType = library.make(library.media_type).unwrap();
                t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).unwrap();
                t.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264).unwrap();
                transform.SetInputType(0, &t, 0).unwrap();
                let mut d = Self {
                    transform,
                    width,
                    height,
                    coded: (0, 0),
                    count: 0,
                };
                d.choose();
                d
            }
        }

        fn choose(&mut self) {
            // SAFETY: то же.
            unsafe {
                for i in 0.. {
                    let t = self.transform.GetOutputAvailableType(0, i).unwrap();
                    if t.GetGUID(&MF_MT_SUBTYPE).unwrap() == MFVideoFormat_NV12 {
                        self.transform.SetOutputType(0, &t, 0).unwrap();
                        let size = t.GetUINT64(&MF_MT_FRAME_SIZE).unwrap();
                        self.coded = ((size >> 32) as usize, size as u32 as usize);
                        return;
                    }
                }
            }
        }

        /// Кадр на каждый поданный, без ожидания следующего. BGR по BT.709.
        pub fn frame(&mut self, stream: &[u8]) -> Image {
            let library = Library::get().unwrap();
            // SAFETY: то же; буфер не короче данных.
            unsafe {
                let buffer = library.buffer(stream.len() as u32).unwrap();
                let mut to = std::ptr::null_mut();
                buffer.Lock(&mut to, None, None).unwrap();
                std::ptr::copy_nonoverlapping(stream.as_ptr(), to, stream.len());
                buffer.Unlock().unwrap();
                buffer.SetCurrentLength(stream.len() as u32).unwrap();
                let sample = library.sample().unwrap();
                sample.AddBuffer(&buffer).unwrap();
                sample.SetSampleTime(self.count * 166_667).unwrap();
                self.count += 1;
                self.transform.ProcessInput(0, &sample, 0).unwrap();
                loop {
                    let size = self.transform.GetOutputStreamInfo(0).unwrap().cbSize;
                    let sample = library.sample().unwrap();
                    sample.AddBuffer(&library.buffer(size).unwrap()).unwrap();
                    let mut out = [MFT_OUTPUT_DATA_BUFFER {
                        pSample: std::mem::ManuallyDrop::new(Some(sample)),
                        ..Default::default()
                    }];
                    let done = self.transform.ProcessOutput(0, &mut out, &mut 0);
                    let sample = std::mem::ManuallyDrop::take(&mut out[0].pSample).unwrap();
                    match done {
                        Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                            self.choose();
                            continue;
                        }
                        other => other.expect("кадр не выдан сразу"),
                    }
                    let buffer = sample.ConvertToContiguousBuffer().unwrap();
                    let (mut from, mut len) = (std::ptr::null_mut(), 0);
                    buffer.Lock(&mut from, None, Some(&mut len)).unwrap();
                    let image = self.bgra(std::slice::from_raw_parts(from, len as usize));
                    buffer.Unlock().unwrap();
                    return image;
                }
            }
        }

        fn bgra(&self, nv12: &[u8]) -> Image {
            let (line, rows) = self.coded;
            let mut bgra = Vec::with_capacity((self.width * self.height * 4) as usize);
            for y in 0..self.height as usize {
                for x in 0..self.width as usize {
                    let l = (i32::from(nv12[y * line + x]) - 16) * 76_309;
                    let at = (rows + y / 2) * line + x / 2 * 2;
                    let (u, v) = (i32::from(nv12[at]) - 128, i32::from(nv12[at + 1]) - 128);
                    // Доли из 65536.
                    let g = l - 13_975 * u - 34_925 * v;
                    for c in [l + 138_439 * u, g, l + 117_489 * v] {
                        bgra.push(((c + 32_768) >> 16).clamp(0, 255) as u8);
                    }
                    bgra.push(255);
                }
            }
            Image {
                width: self.width,
                height: self.height,
                bgra,
            }
        }
    }

    /// Все кодеры этого компьютера, при нечётных и мелких сторонах тоже.
    #[test]
    fn decoded_equals_source() {
        for (width, height) in [(1920, 1080), (801, 451), (1366, 768), (200, 113)] {
            let point = |i: u32| {
                let (x, y) = (i % width * 8 / width, i / width * 4 / height);
                let c = |bit: u32| if (x + y) >> bit & 1 == 1 { 220 } else { 40 };
                [c(0), c(1), c(2), 255]
            };
            let image = Image {
                width,
                height,
                bgra: (0..width * height).flat_map(point).collect(),
            };
            let mut n = Nv12::new(width, height);
            n.update(&image);
            let setup = Setup {
                width: n.width,
                height: n.height,
                fps: 60,
                level: 42,
                rate: 6_000_000,
            };
            let mut good = 0;
            for i in 0.. {
                let e = match open(i, &setup) {
                    None => break,
                    Some(Err(e)) => {
                        println!("кодер {i}: {e}");
                        continue;
                    }
                    Some(Ok(e)) => e,
                };
                check(e, &setup, &n, &image);
                good += 1;
            }
            assert!(good > 0, "ни одного кодера");
        }
    }

    fn check(mut e: Box<dyn Coder>, setup: &Setup, n: &Nv12, image: &Image) {
        let what = format!("{}x{}, аппаратный {}", n.width, n.height, e.hardware());
        let mut tidy = Tidy::new(setup.width, setup.height);
        let mut d = Decoder::new(image.width, image.height);
        for key in [true, false, false, true, false] {
            let raw = e.encode(&n.bytes, key, setup.rate).expect(&what);
            let frame = tidy.frame(&raw).expect(&what);
            assert_eq!(frame.key, key, "{what}");
            let got = d.frame(&frame.bytes);
            let sum: u64 = got
                .bgra
                .iter()
                .zip(&image.bgra)
                .map(|(a, b)| u64::from(a.abs_diff(*b)))
                .sum();
            let mean = sum as f64 / got.bgra.len() as f64;
            assert!(mean < 5.0, "{what}: среднее отличие {mean}");
        }
        assert!(tidy.level <= setup.level, "{what}: уровень {}", tidy.level);
    }
}
