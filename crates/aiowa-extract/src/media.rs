//! Длительность звука и видео по заголовкам файла (docs/obkatka.md п. 53, этап 4): голосовые
//! сообщения и ролики во вложениях. Файл не декодируется — читаются только служебные поля:
//! MP4/M4A/MOV/3GP, WAV, AVI, MP3, OGG (Vorbis, Opus), FLAC, WebM/MKV.

use std::io::{Read, Seek, SeekFrom};

/// Сколько читается с начала файла, где длительность ищется в заголовке.
const HEAD: usize = 1024 * 1024;

fn be32(b: &[u8], at: usize) -> Option<u64> {
    b.get(at..at + 4).map(|v| u64::from(u32::from_be_bytes([v[0], v[1], v[2], v[3]])))
}

fn be64(b: &[u8], at: usize) -> Option<u64> {
    b.get(at..at + 8).map(|v| u64::from_be_bytes([v[0], v[1], v[2], v[3], v[4], v[5], v[6], v[7]]))
}

fn le32(b: &[u8], at: usize) -> Option<u64> {
    b.get(at..at + 4).map(|v| u64::from(u32::from_le_bytes([v[0], v[1], v[2], v[3]])))
}

fn read_at<R: Read + Seek>(r: &mut R, at: u64, len: usize) -> Option<Vec<u8>> {
    r.seek(SeekFrom::Start(at)).ok()?;
    let mut buf = Vec::new();
    r.take(len as u64).read_to_end(&mut buf).ok()?;
    Some(buf)
}

fn ms(units: u64, per_second: u64) -> Option<u64> {
    (per_second > 0).then(|| (u128::from(units) * 1000 / u128::from(per_second)) as u64)
}

/// Ящики MP4 в промежутке `[at, end)`: имя, начало содержимого, конец.
fn boxes<R: Read + Seek>(r: &mut R, mut at: u64, end: u64) -> Vec<([u8; 4], u64, u64)> {
    let mut out = Vec::new();
    while at + 8 <= end && out.len() < 10_000 {
        let Some(head) = read_at(r, at, 16).filter(|h| h.len() >= 8) else { break };
        let (size, body) = match be32(&head, 0) {
            Some(1) => (be64(&head, 8).unwrap_or(0), at + 16),
            Some(0) => (end - at, at + 8),
            Some(n) => (n, at + 8),
            None => break,
        };
        if size < body - at || at + size > end {
            break;
        }
        out.push(([head[4], head[5], head[6], head[7]], body, at + size));
        at += size;
    }
    out
}

fn mp4<R: Read + Seek>(r: &mut R, len: u64) -> Option<u64> {
    let (_, moov, moov_end) = boxes(r, 0, len).into_iter().find(|(name, _, _)| name == b"moov")?;
    let inside = boxes(r, moov, moov_end);
    let (_, at, end) = *inside.iter().find(|(name, _, _)| name == b"mvhd")?;
    let head = read_at(r, at, (end - at).min(40) as usize)?;
    let (scale, units) = if head.first() == Some(&1) { (be32(&head, 20)?, be64(&head, 24)?) } else { (be32(&head, 12)?, be32(&head, 16)?) };
    if units > 0 && units != u64::from(u32::MAX) && units != u64::MAX {
        return ms(units, scale);
    }
    // Запись кусками: общая длительность лежит отдельно.
    let (_, mvex, mvex_end) = *inside.iter().find(|(name, _, _)| name == b"mvex")?;
    let (_, at, end) = boxes(r, mvex, mvex_end).into_iter().find(|(name, _, _)| name == b"mehd")?;
    let head = read_at(r, at, (end - at).min(12) as usize)?;
    let units = if head.first() == Some(&1) { be64(&head, 4)? } else { be32(&head, 4)? };
    ms(units, scale).filter(|d| *d > 0)
}

fn wav(head: &[u8], len: u64) -> Option<u64> {
    let (mut at, mut byte_rate) = (12usize, 0u64);
    while let (Some(name), Some(size)) = (head.get(at..at + 4), le32(head, at + 4)) {
        match name {
            b"fmt " => byte_rate = le32(head, at + 16)?,
            // Размер данных у записи «на лету» не проставлен: тогда — до конца файла.
            b"data" => {
                let rest = len.saturating_sub(at as u64 + 8);
                return ms(if size == 0 || size > rest { rest } else { size }, byte_rate);
            }
            _ => {}
        }
        at = at.checked_add(8 + size as usize + (size as usize & 1))?;
    }
    None
}

fn avi(head: &[u8]) -> Option<u64> {
    let at = head.windows(4).position(|w| w == b"avih")? + 8;
    let (frame_us, frames) = (le32(head, at)?, le32(head, at + 16)?);
    Some(frame_us * frames / 1000).filter(|d| *d > 0)
}

fn flac(head: &[u8]) -> Option<u64> {
    // Первый блок — описание потока: частота (20 бит) и число отсчётов (36 бит).
    let info = head.get(8..8 + 18)?;
    let rate = (u64::from(info[10]) << 12) | (u64::from(info[11]) << 4) | (u64::from(info[12]) >> 4);
    let samples = ((u64::from(info[13]) & 0x0F) << 32) | be32(info, 14)?;
    ms(samples, rate).filter(|d| *d > 0)
}

fn ogg<R: Read + Seek>(r: &mut R, head: &[u8], len: u64) -> Option<u64> {
    // Частота — в первом пакете потока; число отсчётов — в последней странице файла.
    let (rate, skip) = if let Some(at) = head.windows(7).position(|w| w == b"\x01vorbis") {
        (le32(head, at + 12)?, 0)
    } else {
        let at = head.windows(8).position(|w| w == b"OpusHead")?;
        (48_000, u64::from(u16::from_le_bytes([*head.get(at + 10)?, *head.get(at + 11)?])))
    };
    let tail_len = len.min(128 * 1024);
    let tail = read_at(r, len - tail_len, tail_len as usize)?;
    let page = tail.windows(4).rposition(|w| w == b"OggS")?;
    let granule = u64::from_le_bytes(tail.get(page + 6..page + 14)?.try_into().ok()?);
    if granule == u64::MAX {
        return None;
    }
    ms(granule.saturating_sub(skip), rate).filter(|d| *d > 0)
}

/// Число переменной длины EBML: значение и сколько байт заняло. У номера элемента служебный бит
/// длины остаётся в значении.
fn vint(b: &[u8], at: usize, keep_marker: bool) -> Option<(u64, usize)> {
    let first = *b.get(at)?;
    let len = first.leading_zeros() as usize + 1;
    if len > 8 {
        return None;
    }
    let mut value = if keep_marker { u64::from(first) } else { u64::from(first) & (0xFF >> len) };
    for &next in b.get(at + 1..at + len)? {
        value = value << 8 | u64::from(next);
    }
    Some((value, len))
}

fn matroska(head: &[u8]) -> Option<u64> {
    /// Элементы в срезе `[at, end)`: номер, начало содержимого, его длина (неизвестная — до конца).
    fn elements(b: &[u8], mut at: usize, end: usize) -> Vec<(u64, usize, usize)> {
        let mut out = Vec::new();
        while at < end && out.len() < 10_000 {
            let Some((id, id_len)) = vint(b, at, true) else { break };
            let Some((size, size_len)) = vint(b, at + id_len, false) else { break };
            let body = at + id_len + size_len;
            let unknown = size == (1u64 << (7 * size_len)) - 1;
            let len = if unknown { end.saturating_sub(body) } else { (size as usize).min(end.saturating_sub(body)) };
            out.push((id, body, len));
            at = body + len;
        }
        out
    }
    let end = head.len();
    let (_, segment, segment_len) = elements(head, 0, end).into_iter().find(|(id, _, _)| *id == 0x1853_8067)?;
    let (_, info, info_len) = elements(head, segment, segment + segment_len).into_iter().find(|(id, _, _)| *id == 0x1549_A966)?;
    let (mut scale, mut duration) = (1_000_000f64, None);
    for (id, at, len) in elements(head, info, info + info_len) {
        let data = head.get(at..at + len)?;
        match (id, len) {
            (0x2A_D7B1, 1..=8) => scale = data.iter().fold(0u64, |v, &b| v << 8 | u64::from(b)) as f64,
            (0x4489, 4) => duration = Some(f64::from(f32::from_be_bytes(data.try_into().ok()?))),
            (0x4489, 8) => duration = Some(f64::from_be_bytes(data.try_into().ok()?)),
            _ => {}
        }
    }
    let millis = duration? * scale / 1_000_000.0;
    (millis.is_finite() && millis > 0.0).then_some(millis as u64)
}

fn mp3(head: &[u8], len: u64) -> Option<u64> {
    // Перед звуком бывает блок сведений о записи (ID3v2) своей длины.
    let start = if head.starts_with(b"ID3") {
        let size = head.get(6..10)?.iter().fold(0usize, |v, &b| v << 7 | usize::from(b & 0x7F));
        10 + size
    } else {
        0
    };
    let search = head.get(start..)?;
    let frame = (0..search.len().saturating_sub(4)).find(|&i| {
        let h = &search[i..i + 4];
        h[0] == 0xFF && h[1] & 0xE0 == 0xE0 && (h[1] >> 3) & 3 != 1 && (h[1] >> 1) & 3 != 0 && h[2] >> 4 != 0xF && h[2] >> 4 != 0 && (h[2] >> 2) & 3 != 3
    })?;
    let h = &search[frame..];
    let (version, layer) = ((h[1] >> 3) & 3, (h[1] >> 1) & 3);
    let mpeg1 = version == 3;
    let rate = [44_100u64, 48_000, 32_000][usize::from((h[2] >> 2) & 3)] / if mpeg1 { 1 } else if version == 2 { 2 } else { 4 };
    let bitrate_index = usize::from(h[2] >> 4);
    let kbps: u64 = match (mpeg1, layer) {
        (true, 3) => [0, 32, 64, 96, 128, 160, 192, 224, 256, 288, 320, 352, 384, 416, 448][bitrate_index],
        (true, 2) => [0, 32, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384][bitrate_index],
        (true, _) => [0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320][bitrate_index],
        (false, 3) => [0, 32, 48, 56, 64, 80, 96, 112, 128, 144, 160, 176, 192, 224, 256][bitrate_index],
        (false, _) => [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160][bitrate_index],
    };
    let samples_per_frame: u64 = match (layer, mpeg1) {
        (3, _) => 384,
        (2, _) | (1, true) => 1152,
        _ => 576,
    };
    // Запись с переменным потоком называет число кадров в первом кадре.
    let mono = h[3] >> 6 == 3;
    let side = match (mpeg1, mono) {
        (true, false) => 32,
        (true, true) | (false, false) => 17,
        (false, true) => 9,
    };
    let frames = match h.get(4 + side..4 + side + 4) {
        Some(b"Xing" | b"Info") if be32(h, 4 + side + 4)? & 1 == 1 => be32(h, 4 + side + 8),
        _ if h.get(36..40) == Some(&b"VBRI"[..]) => be32(h, 36 + 14),
        _ => None,
    };
    if let Some(frames) = frames.filter(|f| *f > 0) {
        return ms(frames * samples_per_frame, rate);
    }
    let audio = len.saturating_sub((start + frame) as u64);
    ms(audio * 8, kbps * 1000).filter(|d| *d > 0)
}

/// Длительность записи, мс; `None` — вид файла не узнан или длительность в нём не записана.
pub fn media_duration_ms<R: Read + Seek>(r: &mut R) -> Option<u64> {
    let len = r.seek(SeekFrom::End(0)).ok()?;
    let head = read_at(r, 0, HEAD)?;
    if head.len() < 12 {
        return None;
    }
    match (&head[..4], &head[4..8], &head[8..12]) {
        (_, b"ftyp" | b"moov" | b"mdat" | b"free" | b"wide" | b"skip", _) => mp4(r, len),
        (b"RIFF", _, b"WAVE") => wav(&head, len),
        (b"RIFF", _, b"AVI ") => avi(&head),
        (b"OggS", _, _) => ogg(r, &head, len),
        (b"fLaC", _, _) => flac(&head),
        ([0x1A, 0x45, 0xDF, 0xA3], _, _) => matroska(&head),
        (start, _, _) if start.starts_with(b"ID3") || (start[0] == 0xFF && start[1] & 0xE0 == 0xE0) => mp3(&head, len),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn duration(bytes: Vec<u8>) -> Option<u64> {
        media_duration_ms(&mut Cursor::new(bytes))
    }

    fn atom(name: &[u8; 4], body: &[u8]) -> Vec<u8> {
        [((body.len() + 8) as u32).to_be_bytes().to_vec(), name.to_vec(), body.to_vec()].concat()
    }

    #[test]
    fn mp4_family() {
        let mvhd = |scale: u32, units: u32| atom(b"mvhd", &[vec![0; 12], scale.to_be_bytes().to_vec(), units.to_be_bytes().to_vec(), vec![0; 80]].concat());
        // Сведения о записи после данных, как пишет телефон.
        let file = [atom(b"ftyp", b"isom\0\0\0\0"), atom(b"mdat", &[7; 5000]), atom(b"moov", &[mvhd(600, 93_300), atom(b"trak", &[0; 40])].concat())].concat();
        assert_eq!(duration(file), Some(155_500));
        // Длинные поля и ящик с 64-битным размером.
        let mvhd64 = atom(b"mvhd", &[vec![1, 0, 0, 0], vec![0; 16], 1000u32.to_be_bytes().to_vec(), 7_200_000u64.to_be_bytes().to_vec(), vec![0; 80]].concat());
        let big = [1u32.to_be_bytes().to_vec(), b"mdat".to_vec(), 24u64.to_be_bytes().to_vec(), vec![0; 8]].concat();
        assert_eq!(duration([atom(b"ftyp", b"M4A \0\0\0\0"), big, atom(b"moov", &mvhd64)].concat()), Some(7_200_000));
        // Запись кусками: длительность в отдельном ящике.
        let mehd = atom(b"mvex", &atom(b"mehd", &[vec![0; 4], 45_000u32.to_be_bytes().to_vec()].concat()));
        assert_eq!(duration([atom(b"ftyp", b"iso5\0\0\0\0"), atom(b"moov", &[mvhd(1000, 0), mehd].concat())].concat()), Some(45_000));
        assert_eq!(duration([atom(b"ftyp", b"isom\0\0\0\0"), atom(b"mdat", &[0; 64])].concat()), None, "сведений о записи нет");
    }

    #[test]
    fn riff_flac_ogg() {
        let wav = |data_size: u32, body: usize| {
            let fmt = [1u16.to_le_bytes().to_vec(), 1u16.to_le_bytes().to_vec(), 8000u32.to_le_bytes().to_vec(), 16_000u32.to_le_bytes().to_vec(), 2u16.to_le_bytes().to_vec(), 16u16.to_le_bytes().to_vec()].concat();
            [b"RIFF".to_vec(), 0u32.to_le_bytes().to_vec(), b"WAVE".to_vec(), b"fmt ".to_vec(), 16u32.to_le_bytes().to_vec(), fmt, b"data".to_vec(), data_size.to_le_bytes().to_vec(), vec![0; body]].concat()
        };
        assert_eq!(duration(wav(48_000, 48_000)), Some(3000));
        assert_eq!(duration(wav(0, 8000)), Some(500), "размер не проставлен — по длине файла");
        let avih = [b"avih".to_vec(), 56u32.to_le_bytes().to_vec(), 40_000u32.to_le_bytes().to_vec(), vec![0; 12], 250u32.to_le_bytes().to_vec(), vec![0; 36]].concat();
        assert_eq!(duration([b"RIFF".to_vec(), vec![0; 4], b"AVI LIST".to_vec(), vec![0; 4], b"hdrl".to_vec(), avih].concat()), Some(10_000));
        // FLAC: 44100 Гц, 441000 отсчётов.
        let info = [vec![0; 10], vec![0x0A, 0xC4, 0x42, 0xF0], 441_000u32.to_be_bytes().to_vec(), vec![0; 16]].concat();
        assert_eq!(duration([b"fLaC".to_vec(), vec![0x80, 0, 0, 34], info].concat()), Some(10_000));
        // OGG: частота в первом пакете, отсчёты — в последней странице.
        let page = |granule: u64, packet: &[u8]| [b"OggS".to_vec(), vec![0, 0], granule.to_le_bytes().to_vec(), vec![0; 12], vec![1, packet.len() as u8], packet.to_vec()].concat();
        let vorbis = [b"\x01vorbis".to_vec(), vec![0; 4], vec![2], 44_100u32.to_le_bytes().to_vec(), vec![0; 14]].concat();
        assert_eq!(duration([page(0, &vorbis), page(100, &[0; 50]), page(220_500, &[0; 50])].concat()), Some(5000));
        let opus = [b"OpusHead".to_vec(), vec![1, 1], 312u16.to_le_bytes().to_vec(), 16_000u32.to_le_bytes().to_vec(), vec![0; 3]].concat();
        assert_eq!(duration([page(0, &opus), page(96_312, &[0; 20])].concat()), Some(2000));
    }

    #[test]
    fn webm_and_mp3() {
        let element = |id: &[u8], body: &[u8]| [id.to_vec(), vec![0x80 | body.len() as u8], body.to_vec()].concat();
        let info = element(&[0x15, 0x49, 0xA9, 0x66], &[element(&[0x2A, 0xD7, 0xB1], &[0x0F, 0x42, 0x40]), element(&[0x44, 0x89], &12_500f64.to_be_bytes())].concat());
        // Сегмент неизвестной длины (потоковая запись), перед сведениями — пустышка.
        let segment = [vec![0x18, 0x53, 0x80, 0x67, 0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF], element(&[0xEC], &[0; 9]), info].concat();
        assert_eq!(duration([element(&[0x1A, 0x45, 0xDF, 0xA3], &[0x42, 0x82, 0x84, b'w', b'e', b'b', b'm']), segment].concat()), Some(12_500));

        // MP3 с постоянным потоком 128 кбит/с: длительность по размеру; перед звуком — ID3.
        let frame = [0xFFu8, 0xFB, 0x90, 0x00];
        let cbr = [b"ID3\x03\0\0".to_vec(), vec![0, 0, 0, 20], vec![0; 20], frame.to_vec(), vec![0; 160_000 - 4]].concat();
        assert_eq!(duration(cbr), Some(10_000));
        // С переменным потоком: число кадров в первом кадре (стерео, MPEG-1: 1152 отсчёта, 44100 Гц).
        let vbr = [frame.to_vec(), vec![0; 32], b"Xing".to_vec(), 1u32.to_be_bytes().to_vec(), 1000u32.to_be_bytes().to_vec(), vec![0; 400]].concat();
        assert_eq!(duration(vbr), Some(26_122));
        assert_eq!(duration(b"%PDF-1.7 not media at all".to_vec()), None);
        assert_eq!(duration(vec![1, 2, 3]), None);
    }
}
