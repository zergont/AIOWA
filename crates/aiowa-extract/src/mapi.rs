//! Свойства писем Outlook (MAPI) и письмо из них (docs/obkatka.md п. 53, этап 4). Файл `.msg` и
//! `winmail.dat` хранят письмо одинаково — набором свойств с номерами: тема, отправитель, тело,
//! у адресата — имя и адрес, у вложения — имя и данные. Разнится только упаковка (`msg`, `tnef`).

use crate::codepage;
use crate::message::{MessageAttachment, MessagePerson, ParsedMessage};
use crate::ole::OleFile;
use std::collections::HashMap;

/// Тип содержимого превью встроенного объекта: по нему объект узнаётся дальше (`kind: ole`).
pub const OLE_PREVIEW_TYPE: &str = "image/x-wmf; x-aiowa-ole=1";

pub(crate) const SUBJECT: u16 = 0x0037;
pub(crate) const SUBMIT_TIME: u16 = 0x0039;
pub(crate) const SENT_REPRESENTING_NAME: u16 = 0x0042;
pub(crate) const SENT_REPRESENTING_EMAIL: u16 = 0x0065;
pub(crate) const TRANSPORT_HEADERS: u16 = 0x007D;
pub(crate) const SENDER_NAME: u16 = 0x0C1A;
pub(crate) const SENDER_EMAIL: u16 = 0x0C1F;
pub(crate) const RECIPIENT_TYPE: u16 = 0x0C15;
pub(crate) const DELIVERY_TIME: u16 = 0x0E06;
pub(crate) const BODY: u16 = 0x1000;
pub(crate) const RTF_COMPRESSED: u16 = 0x1009;
pub(crate) const HTML: u16 = 0x1013;
pub(crate) const DISPLAY_NAME: u16 = 0x3001;
pub(crate) const EMAIL_ADDRESS: u16 = 0x3003;
pub(crate) const ATTACH_DATA: u16 = 0x3701;
pub(crate) const ATTACH_FILENAME: u16 = 0x3704;
pub(crate) const ATTACH_METHOD: u16 = 0x3705;
pub(crate) const ATTACH_LONG_FILENAME: u16 = 0x3707;
pub(crate) const ATTACH_RENDERING: u16 = 0x3709;
pub(crate) const ATTACH_MIME_TAG: u16 = 0x370E;
pub(crate) const ATTACH_CONTENT_ID: u16 = 0x3712;
pub(crate) const SMTP_ADDRESS: u16 = 0x39FE;
pub(crate) const INTERNET_CPID: u16 = 0x3FDE;
pub(crate) const MESSAGE_CODEPAGE: u16 = 0x3FFD;
pub(crate) const SENDER_SMTP: u16 = 0x5D01;
pub(crate) const SENT_REPRESENTING_SMTP: u16 = 0x5D02;

/// Способ вложения: письмо и встроенный объект.
pub(crate) const METHOD_LETTER: i32 = 5;
pub(crate) const METHOD_OBJECT: i32 = 6;

#[derive(Debug, Clone)]
pub(crate) enum Value {
    Long(i32),
    /// 100-наносекундные отрезки с 1601 года.
    Time(i64),
    Wide(String),
    /// Строка в кодовой странице письма.
    Narrow(Vec<u8>),
    Bytes(Vec<u8>),
}

#[derive(Debug, Default)]
pub(crate) struct Props(HashMap<u16, Value>);

impl Props {
    /// Строка в Юникоде главнее той же строки в кодовой странице.
    pub fn set(&mut self, id: u16, value: Value) {
        if matches!(value, Value::Narrow(_)) && matches!(self.0.get(&id), Some(Value::Wide(_))) {
            return;
        }
        self.0.insert(id, value);
    }

    /// Значение из старого поля: только если свойства с таким номером ещё нет.
    pub fn set_default(&mut self, id: u16, value: Value) {
        self.0.entry(id).or_insert(value);
    }

    pub fn long(&self, id: u16) -> Option<i32> {
        match self.0.get(&id)? {
            Value::Long(n) => Some(*n),
            _ => None,
        }
    }

    /// Время в мс эпохи.
    pub fn time_ms(&self, id: u16) -> Option<i64> {
        match self.0.get(&id)? {
            Value::Time(ticks) if *ticks > 0 => Some(ticks / 10_000 - 11_644_473_600_000),
            _ => None,
        }
    }

    pub fn text(&self, id: u16, cp: u32) -> Option<String> {
        let text = match self.0.get(&id)? {
            Value::Wide(s) => s.clone(),
            Value::Narrow(b) => codepage::decode(cp, b.split(|&c| c == 0).next().unwrap_or_default()),
            _ => return None,
        };
        Some(text.trim().to_string()).filter(|t| !t.is_empty())
    }

    pub fn bytes(&self, id: u16) -> Option<&[u8]> {
        match self.0.get(&id)? {
            Value::Bytes(b) => Some(b),
            _ => None,
        }
    }

    /// Кодовая страница строк письма; не названа — кириллица Windows.
    pub fn codepage(&self) -> u32 {
        self.code(MESSAGE_CODEPAGE).or(self.code(INTERNET_CPID)).unwrap_or(1251)
    }

    fn code(&self, id: u16) -> Option<u32> {
        self.long(id).and_then(|n| u32::try_from(n).ok()).filter(|&n| n > 0)
    }
}

/// Что лежит в данных вложения.
pub(crate) enum Payload {
    /// Файл — в свойстве данных.
    Data,
    /// Вложенное письмо.
    Letter(ParsedMessage),
    /// Встроенный объект: файл из него, если он там целиком.
    Object(Option<OleFile>),
}

pub(crate) struct Attached {
    pub props: Props,
    pub payload: Payload,
}

fn address(value: Option<String>) -> Option<String> {
    value.filter(|v| v.contains('@') && !v.contains(char::is_whitespace))
}

/// Тело HTML из байтов: кодировку называет свойство письма или сам HTML.
fn html_text(bytes: &[u8], cpid: Option<u32>) -> String {
    if let Some(cp) = cpid {
        return codepage::decode(cp, bytes);
    }
    let head = String::from_utf8_lossy(&bytes[..bytes.len().min(2048)]).to_ascii_lowercase();
    let label = head.find("charset=").map(|i| head[i + 8..].trim_start_matches(['"', '\'']).chars().take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_')).collect::<String>());
    match label.and_then(|l| encoding_rs::Encoding::for_label(l.as_bytes())) {
        Some(encoding) => encoding.decode(bytes).0.into_owned(),
        None => crate::plain_text(bytes),
    }
}

/// Отправитель из заголовков транспорта, когда в свойствах письма есть только адрес Exchange.
fn sender_of_headers(headers: &str) -> Option<MessagePerson> {
    let parsed = crate::parse_message(format!("{}\r\n\r\n", headers.trim_end()).as_bytes())?;
    parsed.from.into_iter().next()
}

fn attachment(a: Attached, cp: u32, html: Option<&str>) -> Option<MessageAttachment> {
    let p = &a.props;
    let display = p.text(DISPLAY_NAME, cp);
    let file_name = p.text(ATTACH_LONG_FILENAME, cp).or_else(|| p.text(ATTACH_FILENAME, cp));
    let content_id = p.text(ATTACH_CONTENT_ID, cp).map(|c| c.trim_start_matches('<').trim_end_matches('>').to_string()).filter(|c| !c.is_empty());
    let inline = content_id.as_deref().is_some_and(|cid| html.is_some_and(|h| h.contains(&format!("cid:{cid}"))));
    match a.payload {
        Payload::Letter(inner) => {
            let title = inner.subject.clone().or(display).or(file_name).unwrap_or_else(|| "письмо".into());
            let name = if title.to_lowercase().ends_with(".eml") { title } else { format!("{title}.eml") };
            Some(MessageAttachment { name: Some(name), content_type: Some("message/rfc822".into()), content_id: None, inline: false, bytes: crate::mime_out::to_eml(&inner) })
        }
        // Встроенный объект: файл из него, а нет файла — картинка, которой объект показан в письме.
        Payload::Object(file) => {
            let title = display.or(file_name).unwrap_or_else(|| "объект".into());
            match file {
                Some(file) => {
                    let name = file.name.unwrap_or_else(|| format!("{title}.{}", file.ext));
                    Some(MessageAttachment { name: Some(name), content_type: Some(file.content_type.into()), content_id: None, inline: false, bytes: file.bytes })
                }
                None => {
                    let preview = p.bytes(ATTACH_RENDERING).filter(|b| !b.is_empty())?;
                    Some(MessageAttachment { name: Some(format!("{title}.wmf")), content_type: Some(OLE_PREVIEW_TYPE.into()), content_id, inline, bytes: preview.to_vec() })
                }
            }
        }
        Payload::Data => {
            let bytes = p.bytes(ATTACH_DATA)?.to_vec();
            Some(MessageAttachment { name: file_name.or(display), content_type: p.text(ATTACH_MIME_TAG, cp).map(|t| t.to_ascii_lowercase()), content_id, inline, bytes })
        }
    }
}

/// Письмо из свойств: шапка, тело, адресаты и вложения.
pub(crate) fn letter(props: &Props, recipients: &[Props], attached: Vec<Attached>) -> ParsedMessage {
    let cp = props.codepage();
    let mut from = MessagePerson {
        name: props.text(SENDER_NAME, cp).or_else(|| props.text(SENT_REPRESENTING_NAME, cp)),
        email: [SENDER_SMTP, SENT_REPRESENTING_SMTP, SENDER_EMAIL, SENT_REPRESENTING_EMAIL].into_iter().find_map(|id| address(props.text(id, cp))),
    };
    if from.email.is_none()
        && let Some(sender) = props.text(TRANSPORT_HEADERS, cp).as_deref().and_then(sender_of_headers)
    {
        from = MessagePerson { name: from.name.or(sender.name), email: sender.email };
    }

    let (mut to, mut cc) = (Vec::new(), Vec::new());
    for r in recipients {
        let email = address(r.text(SMTP_ADDRESS, cp)).or_else(|| address(r.text(EMAIL_ADDRESS, cp)));
        let display = r.text(DISPLAY_NAME, cp).filter(|n| Some(n) != email.as_ref());
        let person = MessagePerson { name: display, email };
        match r.long(RECIPIENT_TYPE).unwrap_or(1) {
            1 => to.push(person),
            2 => cc.push(person),
            _ => {}
        }
    }

    // Тело: HTML как есть; нет его — сжатый RTF, в который Outlook заворачивает и HTML; иначе текст.
    let mut html = props.bytes(HTML).map(|b| html_text(b, props.code(INTERNET_CPID))).or_else(|| props.text(HTML, cp)).filter(|h| !h.trim().is_empty());
    let mut text = props.text(BODY, cp);
    if html.is_none()
        && let Some(rtf) = props.bytes(RTF_COMPRESSED).and_then(crate::rtf::decompress)
    {
        html = crate::rtf::to_html(&rtf);
        if html.is_none() && text.is_none() {
            text = Some(crate::rtf::to_text(&rtf)).filter(|t| !t.trim().is_empty());
        }
    }

    let mut attachments: Vec<MessageAttachment> = attached.into_iter().filter_map(|a| attachment(a, cp, html.as_deref())).collect();
    // Как у письма `.eml`: сначала приложенные файлы, потом картинки текста.
    attachments.sort_by_key(|a| a.inline);

    ParsedMessage {
        subject: props.text(SUBJECT, cp),
        from: if from.name.is_some() || from.email.is_some() { vec![from] } else { Vec::new() },
        to,
        cc,
        date_ms: props.time_ms(SUBMIT_TIME).or_else(|| props.time_ms(DELIVERY_TIME)),
        html,
        text,
        attachments,
    }
    .completed()
}
