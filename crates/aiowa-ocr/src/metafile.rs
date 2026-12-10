//! Картинки EMF и WMF (docs/obkatka.md п. 53, этап 4): таблица или диаграмма, вставленная из
//! Excel или Word «как рисунок», и превью встроенных объектов. Это не точки, а запись команд
//! рисования; декодеры картинок Windows её не читают. Здесь запись проигрывается средствами GDI на
//! белый лист, и дальше с ним работают как с обычной картинкой (BMP в памяти).

use std::ffi::c_void;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteEnhMetaFile, DeleteObject, FillRect, GdiFlush, GetEnhMetaFileHeader, GetStockObject, PlayEnhMetaFile, SelectObject, SetEnhMetaFileBits, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS,
    ENHMETAHEADER, HBRUSH, HDC, HENHMETAFILE, HGDIOBJ, WHITE_BRUSH,
};
use windows::Win32::System::DataExchange::{SetWinMetaFileBits, METAFILEPICT};

/// Разрешение, в котором рисуется запись, точек на дюйм: как у страницы PDF для распознавания.
const DPI: f64 = 300.0;
/// Мелкая запись (значок) рисуется не мельче этого по длинной стороне, пикселей.
const MIN_SIDE: f64 = 600.0;
/// Режим «свой масштаб по обеим осям» — единственный, в котором у WMF задаётся размер.
const MM_ANISOTROPIC: i32 = 8;

struct Emf(HENHMETAFILE);

impl Drop for Emf {
    fn drop(&mut self) {
        // SAFETY: запись создана здесь же и больше нигде не используется.
        unsafe {
            let _ = DeleteEnhMetaFile(Some(self.0));
        }
    }
}

struct Canvas {
    dc: HDC,
    bitmap: HGDIOBJ,
    previous: HGDIOBJ,
}

impl Drop for Canvas {
    fn drop(&mut self) {
        // SAFETY: контекст и картинка созданы здесь же; сначала картинка снимается с контекста.
        unsafe {
            SelectObject(self.dc, self.previous);
            let _ = DeleteObject(self.bitmap);
            let _ = DeleteDC(self.dc);
        }
    }
}

/// Запись в виде EMF: WMF переводится в него, размер берётся из заголовка «размещаемого» WMF.
fn load(bytes: &[u8]) -> Option<Emf> {
    // SAFETY: функции читают только переданный срез и возвращают свой объект или пустой указатель.
    let handle = unsafe {
        if crate::is_emf(bytes) {
            SetEnhMetaFileBits(bytes)
        } else if bytes.starts_with(&crate::WMF_PLACEABLE) && bytes.len() > 22 {
            let at = |i: usize| i32::from(i16::from_le_bytes([bytes[i], bytes[i + 1]]));
            let inch = i32::from(u16::from_le_bytes([bytes[14], bytes[15]])).max(1);
            // Размер — в сотых долях миллиметра.
            let picture = METAFILEPICT { mm: MM_ANISOTROPIC, xExt: (at(10) - at(6)).abs() * 2540 / inch, yExt: (at(12) - at(8)).abs() * 2540 / inch, ..Default::default() };
            SetWinMetaFileBits(&bytes[22..], None, Some(&picture))
        } else {
            SetWinMetaFileBits(bytes, None, None)
        }
    };
    (!handle.is_invalid()).then_some(Emf(handle))
}

/// Картинка BMP (24 бита) из строк BGRA сверху вниз.
fn bmp(pixels: &[u8], width: usize, height: usize) -> Vec<u8> {
    let row = (width * 3).div_ceil(4) * 4;
    let mut out = Vec::with_capacity(54 + row * height);
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&((54 + row * height) as u32).to_le_bytes());
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(&54u32.to_le_bytes());
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(width as i32).to_le_bytes());
    out.extend_from_slice(&(height as i32).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&24u16.to_le_bytes());
    out.extend_from_slice(&[0; 24]);
    // В файле строки идут снизу вверх и добиты до четырёх байт.
    for y in (0..height).rev() {
        let line = &pixels[y * width * 4..(y + 1) * width * 4];
        for px in line.as_chunks::<4>().0 {
            out.extend_from_slice(&px[..3]);
        }
        out.resize(out.len() + row - width * 3, 0);
    }
    out
}

/// Запись EMF или WMF, нарисованная на белом листе: BMP, длинная сторона не больше `max_side`.
/// `None` — это не запись или нарисовать её не удалось.
pub(crate) fn to_bmp(bytes: &[u8], max_side: u32) -> Option<Vec<u8>> {
    let emf = load(bytes)?;
    let mut header = ENHMETAHEADER::default();
    // SAFETY: заголовок — своя структура нужного размера.
    if unsafe { GetEnhMetaFileHeader(emf.0, size_of::<ENHMETAHEADER>() as u32, Some(&mut header)) } == 0 {
        return None;
    }
    // Размер листа — в сотых долях миллиметра; не задан — по границам рисунка в точках устройства.
    let (frame, bounds) = (header.rclFrame, header.rclBounds);
    let (mut w, mut h) = (f64::from((frame.right - frame.left).abs()) / 2540.0 * DPI, f64::from((frame.bottom - frame.top).abs()) / 2540.0 * DPI);
    if w < 1.0 || h < 1.0 {
        (w, h) = (f64::from((bounds.right - bounds.left).abs() + 1), f64::from((bounds.bottom - bounds.top).abs() + 1));
    }
    let long = w.max(h).max(1.0);
    let k = long.clamp(MIN_SIDE.min(f64::from(max_side)), f64::from(max_side.max(1))) / long;
    let (width, height) = (((w * k).round() as i32).clamp(1, 20_000), ((h * k).round() as i32).clamp(1, 20_000));

    let info = BITMAPINFO { bmiHeader: BITMAPINFOHEADER { biSize: size_of::<BITMAPINFOHEADER>() as u32, biWidth: width, biHeight: -height, biPlanes: 1, biBitCount: 32, ..Default::default() }, ..Default::default() };
    let mut bits: *mut c_void = std::ptr::null_mut();
    // SAFETY: контекст и картинка в памяти создаются и освобождаются здесь (`Canvas`); точки
    // читаются из памяти картинки, пока она жива, и ровно в её размере.
    unsafe {
        let dc = CreateCompatibleDC(None);
        if dc.is_invalid() {
            return None;
        }
        let Ok(bitmap) = CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0) else {
            let _ = DeleteDC(dc);
            return None;
        };
        let bitmap = HGDIOBJ::from(bitmap);
        let canvas = Canvas { dc, bitmap, previous: SelectObject(dc, bitmap) };
        if bits.is_null() {
            return None;
        }
        let sheet = RECT { left: 0, top: 0, right: width, bottom: height };
        FillRect(canvas.dc, &sheet, HBRUSH(GetStockObject(WHITE_BRUSH).0));
        let played = PlayEnhMetaFile(canvas.dc, emf.0, &sheet).as_bool();
        let _ = GdiFlush();
        let pixels = std::slice::from_raw_parts(bits as *const u8, width as usize * height as usize * 4);
        // Запись с неизвестной командой рисуется не до конца; пустой лист — не картинка.
        if !played && pixels.as_chunks::<4>().0.iter().all(|px| px[..3] == [0xFF; 3]) {
            return None;
        }
        Some(bmp(pixels, width as usize, height as usize))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use windows::Win32::Graphics::Gdi::{CloseEnhMetaFile, CreateEnhMetaFileW, GetEnhMetaFileBits, Rectangle};

    /// Запись EMF с чёрным прямоугольником на листе 40×20 мм.
    pub(crate) fn sample_emf() -> Vec<u8> {
        // SAFETY: запись создаётся в памяти, пишется в свой буфер и удаляется.
        unsafe {
            let frame = RECT { left: 0, top: 0, right: 4000, bottom: 2000 };
            let dc = CreateEnhMetaFileW(None, windows::core::PCWSTR::null(), Some(&frame), windows::core::PCWSTR::null());
            let _ = Rectangle(dc, 10, 10, 60, 40);
            let emf = CloseEnhMetaFile(dc);
            let mut bytes = vec![0u8; GetEnhMetaFileBits(emf, None) as usize];
            GetEnhMetaFileBits(emf, Some(&mut bytes));
            let _ = DeleteEnhMetaFile(Some(emf));
            bytes
        }
    }

    #[test]
    fn emf_is_drawn_on_a_white_sheet() {
        let emf = sample_emf();
        assert!(crate::is_metafile(&emf));
        let picture = to_bmp(&emf, 2000).expect("запись рисуется");
        assert_eq!(&picture[..2], b"BM");
        let (width, height) = (i32::from_le_bytes(picture[18..22].try_into().unwrap()), i32::from_le_bytes(picture[22..26].try_into().unwrap()));
        assert_eq!((width, height), (600, 300), "лист 40×20 мм: мелкая запись растянута до 600 по длинной стороне");
        assert_eq!(picture.len(), 54 + 600 * 300 * 3);
        // На листе есть и белое, и не белое.
        let body = &picture[54..];
        assert!(body.as_chunks::<3>().0.contains(&[0xFF; 3]) && body.as_chunks::<3>().0.iter().any(|px| *px != [0xFF; 3]));
        // Большая сторона режется до предела; мусор и пустые байты — не запись.
        let small = to_bmp(&emf, 200).unwrap();
        assert_eq!(i32::from_le_bytes(small[18..22].try_into().unwrap()), 200);
        assert!(to_bmp(b"not a metafile at all, really", 1000).is_none());
        assert!(to_bmp(&[], 1000).is_none());
    }
}
