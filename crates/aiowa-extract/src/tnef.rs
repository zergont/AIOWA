//! `winmail.dat` (TNEF, docs/obkatka.md п. 53, этап 4). Outlook, отправляя письмо в своём формате
//! (RTF) адресату вне Exchange, кладёт настоящее тело письма и его вложения в один файл
//! `winmail.dat`. Внутри — те же свойства Outlook, что и в `.msg` (MS-OXTNEF), поэтому письмо из
//! него собирается тем же кодом (`mapi`).

use crate::codepage;
use crate::mapi::{self, Attached, Payload, Props, Value};
use crate::message::ParsedMessage;
use crate::msg::OLE_MAGIC;

/// Начало файла TNEF.
pub const TNEF_MAGIC: [u8; 4] = [0x78, 0x9F, 0x3E, 0x22];

const MAX_PROPS: u32 = 10_000;
const MAX_ATTACHMENTS: usize = 500;
const MAX_DEPTH: usize = 8;

struct Reader<'a> {
    data: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let out = self.data.get(self.at..self.at.checked_add(n)?)?;
        self.at += n;
        Some(out)
    }

    fn u8(&mut self) -> Option<u8> {
        self.take(1).map(|b| b[0])
    }

    fn u16(&mut self) -> Option<u16> {
        self.take(2).map(|b| u16::from_le_bytes([b[0], b[1]]))
    }

    fn u32(&mut self) -> Option<u32> {
        self.take(4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    /// Значение переменной длины: длина, данные и добивка до четырёх байт.
    fn counted(&mut self) -> Option<&'a [u8]> {
        let len = self.u32()? as usize;
        let data = self.take(len)?;
        self.take((4 - len % 4) % 4)?;
        Some(data)
    }
}

/// Список свойств (MS-OXTNEF 2.1.3.4). Второе значение — данные вложения лежат объектом (письмо
/// или встроенный документ), а не байтами файла.
fn props(r: &mut Reader<'_>, into: &mut Props) -> Option<bool> {
    let mut object = false;
    for _ in 0..r.u32()?.min(MAX_PROPS) {
        let (kind, id) = (r.u16()?, r.u16()?);
        // Именованное свойство: набор и имя (номером или строкой).
        if id >= 0x8000 {
            r.take(16)?;
            if r.u32()? == 0 {
                r.u32()?;
            } else {
                r.counted()?;
            }
        }
        let (base, multi) = (kind & 0x0FFF, kind & 0x1000 != 0);
        let variable = matches!(base, 0x001E | 0x001F | 0x0102 | 0x000D);
        let count = if multi || variable { r.u32()? } else { 1 };
        for n in 0..count {
            let value = match base {
                0x0001 => None,
                0x0002 | 0x000B => {
                    let v = r.u16()?;
                    r.take(2)?;
                    Some(Value::Long(i32::from(v)))
                }
                0x0003 | 0x000A => Some(Value::Long(r.u32()? as i32)),
                0x0004 => r.take(4).map(|_| None)?,
                0x0005 | 0x0006 | 0x0007 | 0x0014 => r.take(8).map(|_| None)?,
                0x0040 => {
                    let b = r.take(8)?;
                    Some(Value::Time(i64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])))
                }
                0x0048 => r.take(16).map(|_| None)?,
                0x001F => Some(Value::Wide(codepage::utf16le(r.counted()?))),
                0x001E => Some(Value::Narrow(r.counted()?.to_vec())),
                0x0102 => Some(Value::Bytes(r.counted()?.to_vec())),
                // Объект: сначала 16 байт — что это за объект, дальше он сам.
                0x000D => {
                    let data = r.counted()?;
                    object |= id == mapi::ATTACH_DATA;
                    Some(Value::Bytes(data.get(16..).unwrap_or_default().to_vec()))
                }
                _ => return None,
            };
            if let (0, false, false, Some(value)) = (n, multi, id >= 0x8000, value) {
                into.set(id, value);
            }
        }
    }
    Some(object)
}

/// Дата старого вида: год, месяц, день, час, минута, секунда — в отрезках, как у остальных дат.
fn old_date(data: &[u8]) -> Option<Value> {
    let part = |i: usize| data.get(i * 2..i * 2 + 2).map(|b| i64::from(u16::from_le_bytes([b[0], b[1]])));
    let (y, m, d, h, min, s) = (part(0)?, part(1)?, part(2)?, part(3)?, part(4)?, part(5)?);
    if !(1601..=9999).contains(&y) || !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    let seconds = crate::civil::to_days(y, m, d) * 86_400 + h * 3600 + min * 60 + s;
    Some(Value::Time((seconds + 11_644_473_600) * 10_000_000))
}

struct Part {
    props: Props,
    object: bool,
}

fn parse(bytes: &[u8], depth: usize) -> Option<ParsedMessage> {
    if !bytes.starts_with(&TNEF_MAGIC) || depth > MAX_DEPTH {
        return None;
    }
    let mut r = Reader { data: bytes, at: 6 };
    let mut own = Props::default();
    let mut recipients: Vec<Props> = Vec::new();
    let mut parts: Vec<Part> = Vec::new();
    // Файл, оборванный на середине, отдаёт то, что успел.
    while let Some(level) = r.u8() {
        let (Some(id), Some(len)) = (r.u32(), r.u32()) else { break };
        let Some(data) = r.take(len as usize) else { break };
        r.take(2);
        let attribute = id & 0xFFFF;
        match level {
            1 => match attribute {
                0x9003 => {
                    props(&mut Reader { data, at: 0 }, &mut own);
                }
                0x9004 => {
                    // Таблица адресатов: число строк, у каждой — свой список свойств, они идут подряд.
                    let mut rows = Reader { data, at: 0 };
                    for _ in 0..rows.u32().unwrap_or(0).min(MAX_PROPS) {
                        let mut row = Props::default();
                        if props(&mut rows, &mut row).is_none() {
                            break;
                        }
                        recipients.push(row);
                    }
                }
                0x8004 => own.set_default(mapi::SUBJECT, Value::Narrow(data.to_vec())),
                0x800C => own.set_default(mapi::BODY, Value::Narrow(data.to_vec())),
                0x8005 => {
                    if let Some(when) = old_date(data) {
                        own.set_default(mapi::SUBMIT_TIME, when);
                    }
                }
                0x9007 => {
                    if let Some(cp) = data.get(..4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]])).filter(|&cp| cp > 0) {
                        own.set_default(mapi::MESSAGE_CODEPAGE, Value::Long(cp as i32));
                    }
                }
                _ => {}
            },
            2 => {
                // Вложение начинается со своего описания; без него — с первого же свойства.
                if attribute == 0x9002 || parts.is_empty() {
                    if parts.len() >= MAX_ATTACHMENTS {
                        break;
                    }
                    parts.push(Part { props: Props::default(), object: false });
                }
                let Some(part) = parts.last_mut() else { break };
                match attribute {
                    0x800F => part.props.set_default(mapi::ATTACH_DATA, Value::Bytes(data.to_vec())),
                    0x8010 => part.props.set_default(mapi::ATTACH_FILENAME, Value::Narrow(data.to_vec())),
                    0x8011 => part.props.set_default(mapi::ATTACH_RENDERING, Value::Bytes(data.to_vec())),
                    0x9005 => part.object |= props(&mut Reader { data, at: 0 }, &mut part.props).unwrap_or(false),
                    _ => {}
                }
            }
            _ => break,
        }
    }
    let attached = parts
        .into_iter()
        .filter_map(|part| {
            let payload = match part.props.bytes(mapi::ATTACH_DATA) {
                Some(inner) if part.object && inner.starts_with(&TNEF_MAGIC) => Payload::Letter(parse(inner, depth + 1)?),
                Some(inner) if part.object && inner.starts_with(&OLE_MAGIC) => Payload::Object(crate::ole::extract_from_bytes(inner)),
                _ => Payload::Data,
            };
            Some(Attached { props: part.props, payload })
        })
        .collect();
    Some(mapi::letter(&own, &recipients, attached))
}

/// Разобрать `winmail.dat`; `None` — это не TNEF.
pub fn parse_tnef(bytes: &[u8]) -> Option<ParsedMessage> {
    parse(bytes, 0)
}

#[cfg(any(test, feature = "samples"))]
#[allow(dead_code, unused_imports)]
pub(crate) mod tests {
    use super::*;
    use crate::message::MessagePerson;

    fn wide(s: &str) -> Vec<u8> {
        s.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect()
    }

    fn padded(mut data: Vec<u8>) -> Vec<u8> {
        let len = data.len() as u32;
        data.resize(data.len().div_ceil(4) * 4, 0);
        [len.to_le_bytes().to_vec(), data].concat()
    }

    /// Свойство переменной длины: тип, номер, число значений, длина, данные с добивкой.
    fn var(kind: u16, id: u16, data: Vec<u8>) -> Vec<u8> {
        [kind.to_le_bytes().to_vec(), id.to_le_bytes().to_vec(), 1u32.to_le_bytes().to_vec(), padded(data)].concat()
    }

    fn long(id: u16, value: u32) -> Vec<u8> {
        [3u16.to_le_bytes().to_vec(), id.to_le_bytes().to_vec(), value.to_le_bytes().to_vec()].concat()
    }

    fn list(items: &[Vec<u8>]) -> Vec<u8> {
        [(items.len() as u32).to_le_bytes().to_vec(), items.concat()].concat()
    }

    fn attribute(level: u8, id: u32, data: &[u8]) -> Vec<u8> {
        let sum = data.iter().fold(0u16, |a, &b| a.wrapping_add(u16::from(b)));
        [vec![level], id.to_le_bytes().to_vec(), (data.len() as u32).to_le_bytes().to_vec(), data.to_vec(), sum.to_le_bytes().to_vec()].concat()
    }

    fn stream(attributes: &[Vec<u8>]) -> Vec<u8> {
        [TNEF_MAGIC.to_vec(), vec![1, 0], attributes.concat()].concat()
    }

    /// `winmail.dat`: тело в RTF, файл, письмо внутри (со своим файлом) и встроенный документ.
    pub(crate) fn sample_tnef() -> Vec<u8> {
        let rtf = "{\\rtf1\\ansi\\ansicpg1251\\pard \\'cf\\'f0\\'ee\\'f2\\'ee\\'ea\\'ee\\'eb \\'e8\\'f1\\'ef\\'fb\\'f2\\'e0\\'ed\\'e8\\'e9\\par}";
        let mut packed = Vec::new();
        packed.extend_from_slice(&(12 + rtf.len() as u32).to_le_bytes());
        packed.extend_from_slice(&(rtf.len() as u32).to_le_bytes());
        packed.extend_from_slice(b"MELA");
        packed.extend_from_slice(&[0; 4]);
        packed.extend_from_slice(rtf.as_bytes());
        let inner = stream(&[
            attribute(1, 0x0006_9003, &list(&[var(0x001F, mapi::SUBJECT, wide("Акт осмотра")), var(0x001F, mapi::BODY, wide("Текст письма внутри"))])),
            attribute(2, 0x0006_9002, &[0; 14]),
            attribute(2, 0x0001_8010, b"act.txt\0"),
            attribute(2, 0x0006_800F, "Осмотр ячейки выполнен".as_bytes()),
        ]);
        let iid_message = [0x07, 0x03, 0x02, 0, 0, 0, 0, 0, 0xC0, 0, 0, 0, 0, 0, 0, 0x46];
        let iid_storage = [0x0B, 0, 0, 0, 0, 0, 0, 0, 0xC0, 0, 0, 0, 0, 0, 0, 0x46];
        let object = crate::ole::tests::compound(&[("/Package", &crate::ole::tests::docx())]);
        let recipients = [
            1u32.to_le_bytes().to_vec(),
            list(&[long(mapi::RECIPIENT_TYPE, 1), var(0x001F, mapi::DISPLAY_NAME, wide("Анна Смирнова")), var(0x001E, mapi::SMTP_ADDRESS, b"anna@northwind.example\0".to_vec())]),
        ]
        .concat();
        stream(&[
            attribute(1, 0x0008_9006, &0x0001_0000u32.to_le_bytes()),
            attribute(1, 0x0006_9007, &[0xE3, 0x04, 0, 0, 0, 0, 0, 0]),
            attribute(1, 0x0001_8004, &codepage::encoding(1251).encode("Протокол испытаний\0").0),
            attribute(1, 0x0003_8005, &[2026u16, 11, 19, 14, 16, 29, 4].iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<u8>>()),
            attribute(
                1,
                0x0006_9003,
                &list(&[
                    var(0x001F, mapi::SENDER_NAME, wide("Пётр Соколов")),
                    var(0x001E, mapi::SENDER_SMTP, b"sokolov@northwind.example\0".to_vec()),
                    // Именованное свойство с именем-строкой и многозначное — пропускаются.
                    [0x001Fu16.to_le_bytes().to_vec(), 0x8001u16.to_le_bytes().to_vec(), vec![0; 16], 1u32.to_le_bytes().to_vec(), padded(wide("Keywords")), 1u32.to_le_bytes().to_vec(), padded(wide("x"))].concat(),
                    [0x1003u16.to_le_bytes().to_vec(), 0x6000u16.to_le_bytes().to_vec(), 2u32.to_le_bytes().to_vec(), 7u32.to_le_bytes().to_vec(), 8u32.to_le_bytes().to_vec()].concat(),
                    var(0x0102, mapi::RTF_COMPRESSED, packed),
                ]),
            ),
            attribute(1, 0x0006_9004, &recipients),
            // Файл: старые поля и длинное имя в свойствах.
            attribute(2, 0x0006_9002, &[0; 14]),
            attribute(2, 0x0001_8010, b"PROTOC~1.TXT\0"),
            attribute(2, 0x0006_800F, "Трансформатор Т-1: норма".as_bytes()),
            attribute(2, 0x0006_9005, &list(&[var(0x001F, mapi::ATTACH_LONG_FILENAME, wide("протокол.txt"))])),
            // Письмо внутри.
            attribute(2, 0x0006_9002, &[0; 14]),
            attribute(2, 0x0006_9005, &list(&[long(mapi::ATTACH_METHOD, 5), var(0x000D, mapi::ATTACH_DATA, [iid_message.to_vec(), inner].concat())])),
            // Встроенный документ Word.
            attribute(2, 0x0006_9002, &[0; 14]),
            attribute(2, 0x0006_9005, &list(&[long(mapi::ATTACH_METHOD, 6), var(0x001F, mapi::DISPLAY_NAME, wide("Смета")), var(0x000D, mapi::ATTACH_DATA, [iid_storage.to_vec(), object].concat())])),
        ])
    }

    #[test]
    fn winmail_dat_is_unpacked() {
        let m = parse_tnef(&sample_tnef()).unwrap();
        assert_eq!(m.subject.as_deref(), Some("Протокол испытаний"));
        assert_eq!(m.from, [MessagePerson { name: Some("Пётр Соколов".into()), email: Some("sokolov@northwind.example".into()) }]);
        assert_eq!(m.to, [MessagePerson { name: Some("Анна Смирнова".into()), email: Some("anna@northwind.example".into()) }]);
        assert_eq!(m.date_ms, Some(1_795_097_789_000));
        assert_eq!(m.text.as_deref(), Some("Протокол испытаний\n"));
        assert_eq!(m.attachments.iter().map(|a| a.name.as_deref().unwrap()).collect::<Vec<_>>(), ["протокол.txt", "Акт осмотра.eml", "Смета.docx"]);
        assert_eq!(std::str::from_utf8(&m.attachments[0].bytes).unwrap(), "Трансформатор Т-1: норма");
        let inner = crate::parse_message(&m.attachments[1].bytes).unwrap();
        assert_eq!((inner.subject.as_deref(), inner.text.as_deref().map(str::trim), inner.attachments[0].name.as_deref()), (Some("Акт осмотра"), Some("Текст письма внутри"), Some("act.txt")));
        assert!(matches!(crate::extract_text(m.attachments[2].name.as_deref(), None, &m.attachments[2].bytes, 100), crate::Extraction::Text(t) if t == "Смета работ"));
        // Оборванный файл отдаёт то, что успел, а не файл TNEF — ничего.
        let cut = sample_tnef();
        assert_eq!(parse_tnef(&cut[..cut.len() / 2]).unwrap().subject.as_deref(), Some("Протокол испытаний"));
        assert!(parse_tnef(b"From: a@b\r\n\r\n").is_none());
    }
}
