//! Письма Outlook `.msg` (docs/obkatka.md п. 53, этап 4). Файл — составной документ OLE: свойства
//! письма лежат потоками `__substg1.0_<свойство><тип>` и общим потоком коротких значений, адресаты и
//! вложения — хранилищами `__recip_version1.0_#N` и `__attach_version1.0_#N` (MS-OXMSG). Разбор
//! приводит письмо к тому же виду, что и `.eml` (`ParsedMessage`): шапка, тело, вложения.
//!
//! Письмо, вложенное в такое письмо, отдельным файлом не лежит: оно собирается в `.eml`
//! (`mime_out`). Встроенный объект (книга Excel, документ Word) отдаётся файлом, если он в объекте
//! есть целиком (`ole`), иначе — картинкой-превью.

use crate::codepage;
use crate::mapi::{self, Attached, Payload, Props, Value};
use crate::message::ParsedMessage;
use crate::ole::{self, read_stream, Cf};
use cfb::CompoundFile;
use std::io::Cursor;

/// Начало составного файла OLE.
pub const OLE_MAGIC: [u8; 8] = [0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1];

const MAX_ATTACHMENTS: usize = 500;
const MAX_RECIPIENTS: usize = 2000;
/// Письмо в письме в письме: глубже разбор не идёт.
const MAX_DEPTH: usize = 8;

/// Свойства из хранилища `dir`: короткие значения — из общего потока, строки и данные — из своих
/// потоков. `header` — длина заголовка общего потока: 32 у письма-файла, 24 у вложенного письма,
/// 8 у адресата и вложения.
fn props(cf: &mut Cf<'_>, dir: &str, header: usize) -> Option<Props> {
    let mut out = Props::default();
    let fixed = read_stream(cf, &format!("{dir}/__properties_version1.0"))?;
    for e in fixed.get(header..).unwrap_or_default().as_chunks::<16>().0 {
        let (kind, id) = (u16::from_le_bytes([e[0], e[1]]), u16::from_le_bytes([e[2], e[3]]));
        match kind {
            0x0003 => out.set(id, Value::Long(i32::from_le_bytes([e[8], e[9], e[10], e[11]]))),
            0x0040 => out.set(id, Value::Time(i64::from_le_bytes([e[8], e[9], e[10], e[11], e[12], e[13], e[14], e[15]]))),
            _ => {}
        }
    }
    let streams: Vec<String> = cf.read_storage(if dir.is_empty() { "/" } else { dir }).ok()?.filter(|e| e.is_stream() && e.name().starts_with("__substg1.0_") && e.name().len() == 20).map(|e| e.name().to_string()).collect();
    for name in streams {
        let (Ok(id), Ok(kind)) = (u16::from_str_radix(&name[12..16], 16), u16::from_str_radix(&name[16..20], 16)) else { continue };
        if !matches!(kind, 0x001E | 0x001F | 0x0102) {
            continue;
        }
        let Some(data) = read_stream(cf, &format!("{dir}/{name}")) else { continue };
        out.set(
            id,
            match kind {
                0x001F => Value::Wide(codepage::utf16le(&data)),
                0x001E => Value::Narrow(data),
                _ => Value::Bytes(data),
            },
        );
    }
    Some(out)
}

/// Хранилища письма `dir` с именами, начинающимися на `prefix`, по порядку номеров.
fn children(cf: &Cf<'_>, dir: &str, prefix: &str) -> Vec<String> {
    let Ok(entries) = cf.read_storage(if dir.is_empty() { "/" } else { dir }) else { return Vec::new() };
    let mut names: Vec<String> = entries.filter(|e| e.is_storage() && e.name().starts_with(prefix)).map(|e| e.name().to_string()).collect();
    names.sort();
    names
}

/// Письмо из хранилища `dir` (пустая строка — сам файл).
fn message(cf: &mut Cf<'_>, dir: &str, header: usize, depth: usize) -> Option<ParsedMessage> {
    if depth > MAX_DEPTH {
        return None;
    }
    let own = props(cf, dir, header)?;
    let recipients: Vec<Props> = children(cf, dir, "__recip_version1.0_#").into_iter().take(MAX_RECIPIENTS).filter_map(|name| props(cf, &format!("{dir}/{name}"), 8)).collect();
    let mut attached = Vec::new();
    for name in children(cf, dir, "__attach_version1.0_#").into_iter().take(MAX_ATTACHMENTS) {
        let at = format!("{dir}/{name}");
        let Some(props) = props(cf, &at, 8) else { continue };
        let object = format!("{at}/__substg1.0_{:04X}000D", mapi::ATTACH_DATA);
        let payload = match props.long(mapi::ATTACH_METHOD) {
            Some(mapi::METHOD_LETTER) if cf.is_storage(&object) => match message(cf, &object, 24, depth + 1) {
                Some(inner) => Payload::Letter(inner),
                None => continue,
            },
            Some(mapi::METHOD_OBJECT) if cf.is_storage(&object) => Payload::Object(ole::extract(cf, &object)),
            _ => Payload::Data,
        };
        attached.push(Attached { props, payload });
    }
    Some(mapi::letter(&own, &recipients, attached))
}

/// Разобрать письмо Outlook; `None` — это не файл `.msg`.
pub fn parse_msg(bytes: &[u8]) -> Option<ParsedMessage> {
    if !bytes.starts_with(&OLE_MAGIC) {
        return None;
    }
    let mut cf = CompoundFile::open(Cursor::new(bytes)).ok()?;
    if !cf.is_stream("/__properties_version1.0") {
        return None;
    }
    message(&mut cf, "", 32, 0)
}

#[cfg(any(test, feature = "samples"))]
#[allow(dead_code, unused_imports)]
pub(crate) mod tests {
    use super::*;
    use crate::mapi::*;
    use crate::message::MessagePerson;
    use crate::ole::tests::{compound, docx};

    fn wide(s: &str) -> Vec<u8> {
        s.encode_utf16().flat_map(u16::to_le_bytes).collect()
    }

    /// Поток коротких значений: заголовок нужной длины и записи по 16 байт.
    fn props(header: usize, values: &[(u16, u16, u64)]) -> Vec<u8> {
        let mut out = vec![0u8; header];
        for (id, kind, value) in values {
            out.extend_from_slice(&kind.to_le_bytes());
            out.extend_from_slice(&id.to_le_bytes());
            out.extend_from_slice(&6u32.to_le_bytes());
            out.extend_from_slice(&value.to_le_bytes());
        }
        out
    }

    fn filetime(ms: i64) -> u64 {
        ((ms + 11_644_473_600_000) * 10_000) as u64
    }

    /// Письмо Outlook со всем, что разбирается: адресаты, HTML в кодовой странице, файл, картинка
    /// текста, вложенное письмо со своим файлом, встроенный документ и объект без файла.
    pub(crate) fn sample_msg() -> Vec<u8> {
        let html = codepage::encoding(1251).encode("<html><body><p>Добрый день!</p><img src=\"cid:pic@x\"><table><tr><td>Насос</td><td>2</td></tr><tr><td>Клапан</td><td>5</td></tr></table></body></html>").0.into_owned();
        let top = props(32, &[(SUBMIT_TIME, 0x0040, filetime(1_795_097_789_000)), (INTERNET_CPID, 0x0003, 1251), (MESSAGE_CODEPAGE, 0x0003, 1251)]);
        let inner_text = wide("Текст вложенного письма");
        let object = docx();
        let entries: Vec<(String, Vec<u8>)> = vec![
            ("/__properties_version1.0".into(), top),
            ("/__substg1.0_0037001F".into(), wide("Заявка на оборудование")),
            ("/__substg1.0_0C1A001F".into(), wide("Пётр Соколов")),
            ("/__substg1.0_0C1F001F".into(), wide("/O=NORTHWIND/OU=EXCHANGE/CN=RECIPIENTS/CN=SOKOLOV")),
            ("/__substg1.0_5D01001F".into(), wide("sokolov@northwind.example")),
            ("/__substg1.0_10130102".into(), html),
            ("/__substg1.0_1000001F".into(), wide("Добрый день!")),
            // Адресаты: «Кому» с адресом SMTP, «Копия» с адресом в поле адреса, скрытая копия.
            ("/__recip_version1.0_#00000000/__properties_version1.0".into(), props(8, &[(RECIPIENT_TYPE, 0x0003, 1)])),
            ("/__recip_version1.0_#00000000/__substg1.0_3001001F".into(), wide("Анна Смирнова")),
            ("/__recip_version1.0_#00000000/__substg1.0_39FE001F".into(), wide("anna@northwind.example")),
            ("/__recip_version1.0_#00000001/__properties_version1.0".into(), props(8, &[(RECIPIENT_TYPE, 0x0003, 2)])),
            ("/__recip_version1.0_#00000001/__substg1.0_3001001E".into(), codepage::encoding(1251).encode("Олег").0.into_owned()),
            ("/__recip_version1.0_#00000001/__substg1.0_3003001F".into(), wide("oleg@northwind.example")),
            ("/__recip_version1.0_#00000002/__properties_version1.0".into(), props(8, &[(RECIPIENT_TYPE, 0x0003, 3)])),
            ("/__recip_version1.0_#00000002/__substg1.0_3003001F".into(), wide("hidden@northwind.example")),
            // Картинка текста.
            ("/__attach_version1.0_#00000000/__properties_version1.0".into(), props(8, &[(ATTACH_METHOD, 0x0003, 1)])),
            ("/__attach_version1.0_#00000000/__substg1.0_3707001F".into(), wide("image001.png")),
            ("/__attach_version1.0_#00000000/__substg1.0_370E001F".into(), wide("image/png")),
            ("/__attach_version1.0_#00000000/__substg1.0_3712001F".into(), wide("pic@x")),
            ("/__attach_version1.0_#00000000/__substg1.0_37010102".into(), vec![0x89, b'P', b'N', b'G', 1, 2, 3]),
            // Файл.
            ("/__attach_version1.0_#00000001/__properties_version1.0".into(), props(8, &[(ATTACH_METHOD, 0x0003, 1)])),
            ("/__attach_version1.0_#00000001/__substg1.0_3704001F".into(), wide("SPECIF~1.TXT")),
            ("/__attach_version1.0_#00000001/__substg1.0_3707001F".into(), wide("спецификация.txt")),
            ("/__attach_version1.0_#00000001/__substg1.0_37010102".into(), "Насос центробежный — 2 шт.".as_bytes().to_vec()),
            // Вложенное письмо со своим файлом.
            ("/__attach_version1.0_#00000002/__properties_version1.0".into(), props(8, &[(ATTACH_METHOD, 0x0003, 5)])),
            ("/__attach_version1.0_#00000002/__substg1.0_3001001F".into(), wide("Переписка с поставщиком")),
            ("/__attach_version1.0_#00000002/__substg1.0_3701000D/__properties_version1.0".into(), props(24, &[(DELIVERY_TIME, 0x0040, filetime(1_790_000_000_000))])),
            ("/__attach_version1.0_#00000002/__substg1.0_3701000D/__substg1.0_0037001F".into(), wide("Ответ поставщика")),
            ("/__attach_version1.0_#00000002/__substg1.0_3701000D/__substg1.0_0C1A001F".into(), wide("Поставщик")),
            ("/__attach_version1.0_#00000002/__substg1.0_3701000D/__substg1.0_007D001F".into(), wide("Received: by mail\r\nFrom: \"Supplier\" <sales@supplier.example>\r\nSubject: x")),
            ("/__attach_version1.0_#00000002/__substg1.0_3701000D/__substg1.0_1000001F".into(), inner_text),
            ("/__attach_version1.0_#00000002/__substg1.0_3701000D/__attach_version1.0_#00000000/__properties_version1.0".into(), props(8, &[(ATTACH_METHOD, 0x0003, 1)])),
            ("/__attach_version1.0_#00000002/__substg1.0_3701000D/__attach_version1.0_#00000000/__substg1.0_3707001F".into(), wide("прайс.txt")),
            ("/__attach_version1.0_#00000002/__substg1.0_3701000D/__attach_version1.0_#00000000/__substg1.0_37010102".into(), "Клапан обратный — 1500".as_bytes().to_vec()),
            // Встроенный документ Word.
            ("/__attach_version1.0_#00000003/__properties_version1.0".into(), props(8, &[(ATTACH_METHOD, 0x0003, 6)])),
            ("/__attach_version1.0_#00000003/__substg1.0_3001001F".into(), wide("Документ Microsoft Word")),
            ("/__attach_version1.0_#00000003/__substg1.0_3701000D/Package".into(), object),
            // Объект без файла внутри: остаётся превью.
            ("/__attach_version1.0_#00000004/__properties_version1.0".into(), props(8, &[(ATTACH_METHOD, 0x0003, 6)])),
            ("/__attach_version1.0_#00000004/__substg1.0_3001001F".into(), wide("Формула")),
            ("/__attach_version1.0_#00000004/__substg1.0_37090102".into(), vec![0xD7, 0xCD, 0xC6, 0x9A, 0, 0]),
            ("/__attach_version1.0_#00000004/__substg1.0_3701000D/Equation Native".into(), b"x".to_vec()),
        ];
        let borrowed: Vec<(&str, &[u8])> = entries.iter().map(|(p, d)| (p.as_str(), d.as_slice())).collect();
        compound(&borrowed)
    }

    #[test]
    fn outlook_letter_is_read_like_eml() {
        let m = parse_msg(&sample_msg()).unwrap();
        let person = |n: &str, e: &str| MessagePerson { name: Some(n.into()), email: Some(e.into()) };
        assert_eq!(m.subject.as_deref(), Some("Заявка на оборудование"));
        assert_eq!(m.from, [person("Пётр Соколов", "sokolov@northwind.example")]);
        assert_eq!(m.to, [person("Анна Смирнова", "anna@northwind.example")]);
        assert_eq!(m.cc, [person("Олег", "oleg@northwind.example")], "скрытая копия в шапку не идёт");
        assert_eq!(m.date_ms, Some(1_795_097_789_000));
        assert!(m.html.as_deref().unwrap().contains("<p>Добрый день!</p>"));
        let names: Vec<_> = m.attachments.iter().map(|a| (a.name.as_deref().unwrap(), a.inline)).collect();
        assert_eq!(names, [("спецификация.txt", false), ("Ответ поставщика.eml", false), ("Документ Microsoft Word.docx", false), ("Формула.wmf", false), ("image001.png", true)]);
        assert_eq!(std::str::from_utf8(&m.attachments[0].bytes).unwrap(), "Насос центробежный — 2 шт.");
        assert_eq!((m.attachments[4].content_id.as_deref(), m.attachments[4].content_type.as_deref()), (Some("pic@x"), Some("image/png")));
        // Вложенное письмо — обычное .eml: отправитель из заголовков транспорта, свой файл.
        let inner = crate::parse_message(&m.attachments[1].bytes).unwrap();
        assert_eq!((inner.subject.as_deref(), inner.date_ms), (Some("Ответ поставщика"), Some(1_790_000_000_000)));
        assert_eq!(inner.from, [person("Поставщик", "sales@supplier.example")]);
        assert_eq!(inner.text.as_deref().map(str::trim), Some("Текст вложенного письма"));
        assert_eq!((inner.attachments.len(), inner.attachments[0].name.as_deref()), (1, Some("прайс.txt")));
        // Встроенный документ — файлом, объект без файла — превью с пометкой.
        assert!(matches!(crate::extract_text(m.attachments[2].name.as_deref(), None, &m.attachments[2].bytes, 100), crate::Extraction::Text(t) if t == "Смета работ"));
        assert_eq!(m.attachments[3].content_type.as_deref(), Some(OLE_PREVIEW_TYPE));
    }

    #[test]
    fn letter_with_rtf_body_only() {
        let wrap = |rtf: &str| {
            let mut out = Vec::new();
            out.extend_from_slice(&(12 + rtf.len() as u32).to_le_bytes());
            out.extend_from_slice(&(rtf.len() as u32).to_le_bytes());
            out.extend_from_slice(b"MELA");
            out.extend_from_slice(&[0; 4]);
            out.extend_from_slice(rtf.as_bytes());
            out
        };
        // Письмо в формате RTF: текст из него; строки — в кодовой странице письма.
        let rich = compound(&[
            ("/__properties_version1.0", &props(32, &[(MESSAGE_CODEPAGE, 0x0003, 1251)])),
            ("/__substg1.0_0037001E", &codepage::encoding(1251).encode("Тема\0").0),
            ("/__substg1.0_10090102", &wrap("{\\rtf1\\ansi\\ansicpg1251\\pard \\'cf\\'f0\\'e8\\'e2\\'e5\\'f2\\par}")),
        ]);
        let m = parse_msg(&rich).unwrap();
        assert_eq!((m.subject.as_deref(), m.text.as_deref()), (Some("Тема"), Some("Привет\n")));
        assert!(m.html.as_deref().is_some_and(|h| h.contains("Привет")), "текст переведён и в HTML, как у .eml");
        assert!(m.from.is_empty() && m.date_ms.is_none());
        // HTML, завёрнутый в RTF.
        let wrapped = compound(&[("/__properties_version1.0", &props(32, &[])), ("/__substg1.0_10090102", &wrap("{\\rtf1\\ansi\\fromhtml1 {\\*\\htmltag1 <p>}Hi{\\*\\htmltag2 </p>}}"))]);
        assert_eq!(parse_msg(&wrapped).unwrap().html.as_deref(), Some("<p>Hi</p>"));
        // Составной файл, но не письмо, и вовсе не составной файл.
        assert!(parse_msg(&compound(&[("/Workbook", b"x")])).is_none());
        assert!(parse_msg(b"From: a@b\r\n\r\ntext").is_none());
    }
}
