//! Письмо обратно в MIME (docs/obkatka.md п. 53, этап 4). Письмо, вложенное в файл Outlook
//! (`.msg`) или в `winmail.dat`, отдельным файлом не лежит: оно собирается из разобранных полей в
//! обычное `.eml`, и дальше с ним работает всё, что умеет читать вложенные письма.

use crate::message::{MessageAttachment, MessagePerson, ParsedMessage};
use base64::prelude::*;

/// Слово заголовка в UTF-8 (RFC 2047), порциями: длинное слово не каждый разбор поймёт.
fn encoded(text: &str) -> String {
    if text.bytes().all(|b| b.is_ascii_graphic() || b == b' ') && !text.contains(['"', '\\', '=', '?']) {
        return text.to_string();
    }
    let mut words = Vec::new();
    let mut chunk = String::new();
    for c in text.chars() {
        if chunk.len() + c.len_utf8() > 42 {
            words.push(format!("=?UTF-8?B?{}?=", BASE64_STANDARD.encode(&chunk)));
            chunk.clear();
        }
        chunk.push(c);
    }
    if !chunk.is_empty() {
        words.push(format!("=?UTF-8?B?{}?=", BASE64_STANDARD.encode(&chunk)));
    }
    words.join("\r\n ")
}

fn people(list: &[MessagePerson]) -> String {
    list.iter()
        .filter_map(|p| match (p.name.as_deref().map(str::trim).filter(|n| !n.is_empty()), p.email.as_deref().map(str::trim).filter(|e| !e.is_empty())) {
            (Some(n), Some(e)) => Some(format!("{} <{e}>", encoded(n))),
            (None, Some(e)) => Some(format!("<{e}>")),
            // Адреса нет (отправитель из адресной книги Exchange): остаётся имя.
            (Some(n), None) => Some(format!("{} <>", encoded(n))),
            (None, None) => None,
        })
        .collect::<Vec<_>>()
        .join(",\r\n ")
}

/// Дата заголовка (RFC 5322) по времени в мс эпохи, UTC.
fn date(ms: i64) -> String {
    const DAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let secs = ms.div_euclid(1000);
    let (days, rest) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    let (y, m, d) = crate::civil::from_days(days);
    format!("{}, {d:02} {} {y} {:02}:{:02}:{:02} +0000", DAYS[days.rem_euclid(7) as usize], MONTHS[(m - 1) as usize], rest / 3600, rest % 3600 / 60, rest % 60)
}

fn base64_lines(out: &mut Vec<u8>, bytes: &[u8]) {
    for line in BASE64_STANDARD.encode(bytes).as_bytes().chunks(76) {
        out.extend_from_slice(line);
        out.extend_from_slice(b"\r\n");
    }
}

fn part(out: &mut Vec<u8>, boundary: &str, headers: &[String], bytes: &[u8]) {
    out.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    for h in headers {
        out.extend_from_slice(h.as_bytes());
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b"Content-Transfer-Encoding: base64\r\n\r\n");
    base64_lines(out, bytes);
}

fn attachment(out: &mut Vec<u8>, boundary: &str, a: &MessageAttachment) {
    let name = a.name.as_deref().map(str::trim).filter(|n| !n.is_empty());
    // Вложенное письмо идёт файлом `.eml`: так его содержимое не разбирают раньше времени.
    let declared = a.content_type.as_deref().map(str::trim).filter(|t| !t.is_empty() && !t.eq_ignore_ascii_case("message/rfc822") && t.bytes().all(|b| b.is_ascii_graphic())).unwrap_or("application/octet-stream");
    let mut headers = vec![match name {
        Some(n) => format!("Content-Type: {declared};\r\n name=\"{}\"", encoded(n)),
        None => format!("Content-Type: {declared}"),
    }];
    let disposition = if a.inline { "inline" } else { "attachment" };
    headers.push(match name {
        Some(n) => format!("Content-Disposition: {disposition};\r\n filename=\"{}\"", encoded(n)),
        None => format!("Content-Disposition: {disposition}"),
    });
    if let Some(cid) = a.content_id.as_deref().map(str::trim).filter(|c| !c.is_empty() && c.bytes().all(|b| b.is_ascii_graphic() && b != b'<' && b != b'>')) {
        headers.push(format!("Content-ID: <{cid}>"));
    }
    part(out, boundary, &headers, &a.bytes);
}

/// Письмо в виде `.eml`: шапка, тело (HTML, а нет его — текст) и вложения.
pub fn to_eml(m: &ParsedMessage) -> Vec<u8> {
    // Все части идут в base64, поэтому граница с «_» и «=» в них встретиться не может.
    let boundary = format!("=_aiowa_{:08x}_{}", m.attachments.iter().map(|a| a.bytes.len()).sum::<usize>(), m.attachments.len());
    let mut out = Vec::new();
    let mut header = |name: &str, value: String| {
        if !value.is_empty() {
            out.extend_from_slice(format!("{name}: {value}\r\n").as_bytes());
        }
    };
    header("From", people(&m.from));
    header("To", people(&m.to));
    header("Cc", people(&m.cc));
    header("Subject", m.subject.as_deref().map(encoded).unwrap_or_default());
    header("Date", m.date_ms.map(date).unwrap_or_default());
    header("MIME-Version", "1.0".into());
    header("Content-Type", format!("multipart/mixed;\r\n boundary=\"{boundary}\""));
    out.extend_from_slice(b"\r\n");
    match (m.html.as_deref().filter(|h| !h.trim().is_empty()), m.text.as_deref()) {
        (Some(html), _) => part(&mut out, &boundary, &["Content-Type: text/html; charset=utf-8".to_string()], html.as_bytes()),
        (None, text) => part(&mut out, &boundary, &["Content-Type: text/plain; charset=utf-8".to_string()], text.unwrap_or_default().as_bytes()),
    }
    for a in &m.attachments {
        attachment(&mut out, &boundary, a);
    }
    out.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse_message;

    #[test]
    fn letter_survives_the_round_trip() {
        let person = |n: &str, e: &str| MessagePerson { name: Some(n.into()), email: Some(e.into()) };
        let m = ParsedMessage {
            subject: Some("Протокол совещания по подстанции «Северная» — длинная тема, которая не помещается в одно слово заголовка".into()),
            from: vec![person("Пётр Соколов", "sokolov@northwind.example")],
            to: vec![person("Анна, отдел снабжения", "anna@northwind.example"), MessagePerson { name: None, email: Some("plain@northwind.example".into()) }],
            cc: vec![person("Oleg", "oleg@northwind.example")],
            date_ms: Some(1_795_097_789_000),
            html: Some("<html><body><p>Здравствуйте!</p><img src=\"cid:pic@x\"></body></html>".into()),
            text: None,
            attachments: vec![
                MessageAttachment { name: Some("схема подключения.pdf".into()), content_type: Some("application/pdf".into()), content_id: None, inline: false, bytes: b"%PDF-1.4 data".to_vec() },
                MessageAttachment { name: Some("image001.png".into()), content_type: Some("image/png".into()), content_id: Some("pic@x".into()), inline: true, bytes: vec![0x89, b'P', b'N', b'G', 1, 2, 3] },
                MessageAttachment { name: Some("Ещё письмо.eml".into()), content_type: Some("message/rfc822".into()), content_id: None, inline: false, bytes: b"Subject: inner\r\nFrom: a@b.example\r\n\r\nbody\r\n".to_vec() },
            ],
        };
        let back = parse_message(&to_eml(&m)).unwrap();
        assert_eq!((back.subject, back.from, back.to, back.cc, back.date_ms), (m.subject, m.from, m.to, m.cc, m.date_ms));
        assert!(back.html.unwrap().contains("Здравствуйте"));
        assert_eq!(back.attachments.len(), 3);
        let by_name = |n: &str| back.attachments.iter().find(|a| a.name.as_deref() == Some(n)).unwrap_or_else(|| panic!("нет {n}: {:?}", back.attachments.iter().map(|a| a.name.clone()).collect::<Vec<_>>()));
        assert_eq!((by_name("схема подключения.pdf").bytes.as_slice(), by_name("схема подключения.pdf").inline), (&b"%PDF-1.4 data"[..], false));
        assert_eq!((by_name("image001.png").content_id.as_deref(), by_name("image001.png").inline, by_name("image001.png").bytes.len()), (Some("pic@x"), true, 7));
        assert!(by_name("Ещё письмо.eml").bytes.starts_with(b"Subject: inner"));
        assert_eq!(date(0), "Thu, 01 Jan 1970 00:00:00 +0000");
        assert_eq!(date(1_795_097_789_000), "Thu, 19 Nov 2026 14:16:29 +0000");
    }

    #[test]
    fn letter_with_plain_text_and_nothing_else() {
        let m = ParsedMessage { text: Some("Просто текст\nвторая строка".into()), ..Default::default() };
        let back = parse_message(&to_eml(&m)).unwrap();
        assert_eq!(back.text.as_deref().map(str::trim), Some("Просто текст\nвторая строка"));
        assert!(back.attachments.is_empty() && back.subject.is_none());
    }
}
