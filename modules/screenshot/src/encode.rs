//! Кодирование картинки в памяти.

use crate::Image;
use homectl_module_sdk::Fail;
use jpeg_encoder::{ColorType, Encoder};
use miniz_oxide::deflate::compress_to_vec_zlib;

pub fn jpeg(image: &Image, quality: u8) -> Result<Vec<u8>, Fail> {
    let side = |n: u32| {
        u16::try_from(n).map_err(|_| Fail::bad_args("сторона больше 65535 точек, нужен png"))
    };
    let (width, height) = (side(image.width)?, side(image.height)?);
    let mut out = Vec::new();
    Encoder::new(&mut out, quality)
        .encode(&image.rgb, width, height, ColorType::Rgb)
        .map_err(|e| Fail::internal(format!("jpeg: {e}")))?;
    Ok(out)
}

pub fn png(image: &Image) -> Vec<u8> {
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut header = Vec::with_capacity(13);
    header.extend(image.width.to_be_bytes());
    header.extend(image.height.to_be_bytes());
    // 8 бит на канал, RGB, обычные сжатие и фильтры, без чересстрочности.
    header.extend([8, 2, 0, 0, 0]);
    chunk(&mut out, b"IHDR", &header);
    // Уровень 6: дальше заметно медленнее, а экран почти не уменьшается.
    chunk(&mut out, b"IDAT", &compress_to_vec_zlib(&filter(image), 6));
    chunk(&mut out, b"IEND", &[]);
    out
}

/// Для каждой строки выбирает фильтр (None, Sub, Up) с наименьшей суммой отклонений.
fn filter(image: &Image) -> Vec<u8> {
    let stride = image.width as usize * 3;
    let mut out = Vec::with_capacity(image.rgb.len() + image.height as usize);
    let mut above = vec![0u8; stride];
    let mut tries = [vec![0u8; stride], vec![0u8; stride]];
    let cost = |row: &[u8]| -> u64 {
        row.iter()
            .map(|&b| u64::from((b as i8).unsigned_abs()))
            .sum()
    };
    for row in image.rgb.chunks_exact(stride.max(1)) {
        for i in 0..stride {
            let left = if i < 3 { 0 } else { row[i - 3] };
            tries[0][i] = row[i].wrapping_sub(left);
            tries[1][i] = row[i].wrapping_sub(above[i]);
        }
        let variants = [row, &tries[0], &tries[1]];
        let best = (0..3).min_by_key(|&n| cost(variants[n])).unwrap_or(0);
        out.push(best as u8);
        out.extend_from_slice(variants[best]);
        above.copy_from_slice(row);
    }
    out
}

fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend((data.len() as u32).to_be_bytes());
    let start = out.len();
    out.extend(kind);
    out.extend(data);
    let crc = crc32(&out[start..]);
    out.extend(crc.to_be_bytes());
}

fn crc32(data: &[u8]) -> u32 {
    let mut table = [0u32; 256];
    for (n, slot) in (0u32..).zip(&mut table) {
        *slot = (0..8).fold(n, |c, _| (c >> 1) ^ (0xEDB8_8320 & (c & 1).wrapping_neg()));
    }
    !data.iter().fold(!0u32, |crc, &b| {
        table[usize::from(crc as u8 ^ b)] ^ (crc >> 8)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Плавный переход, ровная заливка и шум: все три фильтра идут в дело.
    fn sample(width: u32, height: u32) -> Image {
        let mut rgb = Vec::new();
        for y in 0..height {
            for x in 0..width {
                rgb.extend(match y * 3 / height.max(1) {
                    0 => [(x * 3) as u8, (y * 5) as u8, 128],
                    1 => [200, 30, 30],
                    _ => [
                        (x * 7919 + y * 104_729) as u8,
                        (x * y * 31) as u8,
                        (x ^ y) as u8,
                    ],
                });
            }
        }
        Image { width, height, rgb }
    }

    #[test]
    fn png_is_lossless() {
        for (w, h) in [(1, 1), (3, 2), (101, 97), (640, 33)] {
            let image = sample(w, h);
            let data = png(&image);
            let mut reader = png::Decoder::new(std::io::Cursor::new(&data))
                .read_info()
                .unwrap();
            let mut buf = vec![0; reader.output_buffer_size().unwrap()];
            let info = reader.next_frame(&mut buf).unwrap();
            assert_eq!((info.width, info.height), (w, h));
            assert_eq!(info.color_type, png::ColorType::Rgb);
            assert!(buf == image.rgb);
            reader.finish().unwrap();
        }
    }

    #[test]
    fn jpeg_is_close() {
        let mut image = sample(120, 90);
        // Без шума: на нём потери велики у любого кодировщика.
        image.rgb.truncate(120 * 60 * 3);
        image.height = 60;
        let good = jpeg(&image, 95).unwrap();
        let mut d = jpeg_decoder::Decoder::new(&good[..]);
        let back = d.decode().unwrap();
        let info = d.info().unwrap();
        assert_eq!((info.width, info.height), (120, 60));
        let sum: u64 = back
            .iter()
            .zip(&image.rgb)
            .map(|(&a, &b)| u64::from(a.abs_diff(b)))
            .sum();
        assert!(sum / (back.len() as u64) < 6, "{sum}");
        assert!(jpeg(&image, 20).unwrap().len() < good.len());
    }

    #[test]
    fn huge_jpeg_side_is_refused() {
        let image = Image {
            width: 70_000,
            height: 1,
            rgb: vec![1; 210_000],
        };
        assert_eq!(jpeg(&image, 80).unwrap_err().code, "bad_args");
    }
}
