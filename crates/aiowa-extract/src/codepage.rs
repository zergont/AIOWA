//! Кодовые страницы Windows в письмах Outlook (`.msg`, `winmail.dat`, RTF): строки и тела там лежат
//! в кодировке, названной номером кодовой страницы.

use encoding_rs::Encoding;

/// Кодировка по номеру кодовой страницы; неизвестная — западноевропейская (как считает Windows).
pub(crate) fn encoding(cp: u32) -> &'static Encoding {
    use encoding_rs::*;
    match cp {
        65001 => UTF_8,
        1250 => WINDOWS_1250,
        1251 => WINDOWS_1251,
        1253 => WINDOWS_1253,
        1254 => WINDOWS_1254,
        1255 => WINDOWS_1255,
        1256 => WINDOWS_1256,
        1257 => WINDOWS_1257,
        1258 => WINDOWS_1258,
        874 => WINDOWS_874,
        866 => IBM866,
        20866 => KOI8_R,
        21866 => KOI8_U,
        932 => SHIFT_JIS,
        936 => GBK,
        949 => EUC_KR,
        950 => BIG5,
        28592 => ISO_8859_2,
        28595 => ISO_8859_5,
        28597 => ISO_8859_7,
        28605 => ISO_8859_15,
        10000 => MACINTOSH,
        10007 => X_MAC_CYRILLIC,
        _ => WINDOWS_1252,
    }
}

/// Кодовая страница набора символов шрифта RTF (`\fcharsetN`); `None` — как у документа (набор 0
/// — «ANSI», то есть кодовая страница документа, и 1 — «по умолчанию»).
pub(crate) fn of_charset(charset: i32) -> Option<u32> {
    Some(match charset {
        204 => 1251,
        238 => 1250,
        161 => 1253,
        162 => 1254,
        177 => 1255,
        178 => 1256,
        186 => 1257,
        163 => 1258,
        222 => 874,
        128 => 932,
        134 => 936,
        129 => 949,
        136 => 950,
        77 => 10000,
        _ => return None,
    })
}

pub(crate) fn decode(cp: u32, bytes: &[u8]) -> String {
    encoding(cp).decode_without_bom_handling(bytes).0.into_owned()
}

/// Строка UTF-16LE до первого нуля.
pub(crate) fn utf16le(bytes: &[u8]) -> String {
    let units: Vec<u16> = bytes.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).take_while(|&u| u != 0).collect();
    String::from_utf16_lossy(&units)
}
