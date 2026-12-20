//! Вид и размер картинки по её заголовку — без раскодирования.

/// Вид картинки по сигнатуре: `jpeg`, `png`, `gif`, `bmp`.
pub fn image_kind(bytes: &[u8]) -> Option<&'static str> {
    match bytes {
        [0xFF, 0xD8, 0xFF, ..] => Some("jpeg"),
        [0x89, b'P', b'N', b'G', ..] => Some("png"),
        [b'G', b'I', b'F', b'8', ..] => Some("gif"),
        [b'B', b'M', ..] => Some("bmp"),
        _ => None,
    }
}

/// Размер картинки в пикселях (ширина, высота) по заголовку: JPEG (кадр `SOF`), PNG, GIF и BMP.
/// Сервер отдаёт фото человека не крупнее загруженного, какой бы размер ни просили: настоящий
/// размер узнаётся только так.
pub fn image_size(bytes: &[u8]) -> Option<(u32, u32)> {
    let be16 = |i: usize| bytes.get(i..i + 2).map(|b| u32::from(u16::from_be_bytes([b[0], b[1]])));
    let le16 = |i: usize| bytes.get(i..i + 2).map(|b| u32::from(u16::from_le_bytes([b[0], b[1]])));
    let be32 = |i: usize| bytes.get(i..i + 4).map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]));
    let le32 = |i: usize| bytes.get(i..i + 4).map(|b| i32::from_le_bytes([b[0], b[1], b[2], b[3]]).unsigned_abs());
    match image_kind(bytes)? {
        "png" => Some((be32(16)?, be32(20)?)),
        "gif" => Some((le16(6)?, le16(8)?)),
        "bmp" => Some((le32(18)?, le32(22)?)),
        _ => {
            // JPEG — цепочка сегментов `FF код длина`; размер лежит в кадре SOF0–SOF15, кроме
            // таблиц DHT (C4), JPG (C8) и DAC (CC), у которых те же старшие биты кода.
            let mut i = 2;
            while i + 4 <= bytes.len() {
                if bytes[i] != 0xFF {
                    i += 1;
                    continue;
                }
                let marker = bytes[i + 1];
                match marker {
                    // Заполнитель перед кодом сегмента.
                    0xFF => i += 1,
                    // Сегменты без длины: RST0–RST7, SOI, EOI, TEM.
                    0xD0..=0xD9 | 0x01 => i += 2,
                    0xC0..=0xCF if !matches!(marker, 0xC4 | 0xC8 | 0xCC) => return Some((be16(i + 7)?, be16(i + 5)?)),
                    _ => i += 2 + be16(i + 2)? as usize,
                }
            }
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// JPEG из заголовка JFIF, таблицы и кадра `sof` с размером `w`×`h`.
    fn jpeg(sof: u8, w: u16, h: u16) -> Vec<u8> {
        let mut v = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
        v.extend_from_slice(b"JFIF\0\x01\x01\0\0\x01\0\x01\0\0");
        // Таблица Хаффмана: код C4 похож на кадр, но размера в ней нет.
        v.extend_from_slice(&[0xFF, 0xC4, 0x00, 0x05, 0x00, 0x01, 0x02]);
        v.extend_from_slice(&[0xFF, sof, 0x00, 0x11, 0x08]);
        v.extend_from_slice(&h.to_be_bytes());
        v.extend_from_slice(&w.to_be_bytes());
        v.extend_from_slice(&[0x03, 0x01, 0x22, 0x00, 0x02, 0x11, 0x01, 0x03, 0x11, 0x01]);
        v
    }

    #[test]
    fn jpeg_size_comes_from_the_frame_not_from_tables() {
        assert_eq!(image_size(&jpeg(0xC0, 648, 648)), Some((648, 648)));
        // Прогрессивный JPEG — кадр SOF2.
        assert_eq!(image_size(&jpeg(0xC2, 96, 64)), Some((96, 64)));
        assert_eq!(image_kind(&jpeg(0xC0, 1, 1)), Some("jpeg"));
    }

    #[test]
    fn truncated_or_unknown_files_have_no_size() {
        let full = jpeg(0xC0, 240, 240);
        assert_eq!(image_size(&full[..30]), None);
        assert_eq!(image_size(&[0xFF, 0xD8, 0xFF]), None);
        assert_eq!(image_size(b"not a picture"), None);
        assert_eq!(image_size(&[]), None);
    }

    #[test]
    fn png_gif_and_bmp_sizes() {
        let mut png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 13];
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&300u32.to_be_bytes());
        png.extend_from_slice(&200u32.to_be_bytes());
        assert_eq!(image_size(&png), Some((300, 200)));

        let mut gif = b"GIF89a".to_vec();
        gif.extend_from_slice(&1u16.to_le_bytes());
        gif.extend_from_slice(&2u16.to_le_bytes());
        assert_eq!(image_size(&gif), Some((1, 2)));

        let mut bmp = vec![b'B', b'M'];
        bmp.extend_from_slice(&[0; 16]);
        bmp.extend_from_slice(&64i32.to_le_bytes());
        // Отрицательная высота — строки сверху вниз.
        bmp.extend_from_slice(&(-48i32).to_le_bytes());
        assert_eq!(image_size(&bmp), Some((64, 48)));
    }
}
