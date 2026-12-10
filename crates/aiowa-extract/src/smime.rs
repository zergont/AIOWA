//! Письма S/MIME (docs/obkatka.md п. 53, этап 4). Подписанное письмо бывает двух видов: подпись
//! рядом с письмом (`multipart/signed` — читается как обычное письмо) и письмо внутри подписи
//! (`application/pkcs7-mime`, файл `smime.p7m`). Здесь — второй вид: из конверта CMS достаётся
//! содержимое; подпись не проверяется. Зашифрованное письмо только узнаётся: расшифровать его может
//! тот, у кого есть ключ (`letter::Decrypt`).

use base64::prelude::*;
use std::borrow::Cow;

const SIGNED_DATA: &[u8] = &[0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x07, 0x02];
const ENVELOPED_DATA: &[u8] = &[0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x07, 0x03];
const AUTH_ENVELOPED_DATA: &[u8] = &[0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x09, 0x10, 0x01, 0x17];

/// Глубже этого вложенность значений не разбирается.
const MAX_NESTING: usize = 32;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Cms {
    /// Подписанное: содержимое — письмо в MIME.
    Signed(Vec<u8>),
    /// Зашифрованное.
    Enveloped,
}

/// Значение BER: метка, содержимое и то, что идёт за ним. Длина бывает и «до признака конца».
fn tlv(data: &[u8], nesting: usize) -> Option<(u8, &[u8], &[u8])> {
    let (&tag, &first) = (data.first()?, data.get(1)?);
    if nesting > MAX_NESTING || tag & 0x1F == 0x1F {
        return None;
    }
    match first {
        0..0x80 => {
            let end = 2 + usize::from(first);
            Some((tag, data.get(2..end)?, &data[end..]))
        }
        0x80 => {
            let mut at = 2;
            loop {
                let rest = data.get(at..)?;
                if rest.starts_with(&[0, 0]) {
                    return Some((tag, &data[2..at], &data[at + 2..]));
                }
                let (_, _, after) = tlv(rest, nesting + 1)?;
                at = data.len() - after.len();
            }
        }
        _ => {
            let n = usize::from(first & 0x7F);
            if n > 4 {
                return None;
            }
            let len = data.get(2..2 + n)?.iter().fold(0usize, |len, &b| len << 8 | usize::from(b));
            let end = (2 + n).checked_add(len)?;
            Some((tag, data.get(2 + n..end)?, &data[end..]))
        }
    }
}

/// Строка байтов: целая или сложенная из кусков.
fn octets(tag: u8, body: &[u8], out: &mut Vec<u8>, nesting: usize) -> Option<()> {
    if tag & 0x20 == 0 {
        out.extend_from_slice(body);
        return Some(());
    }
    let mut rest = body;
    while !rest.is_empty() {
        let (tag, body, after) = tlv(rest, nesting)?;
        octets(tag, body, out, nesting + 1)?;
        rest = after;
    }
    Some(())
}

/// Конверт в двоичном виде: он бывает записан и текстом (base64, с рамкой PEM или без).
pub(crate) fn binary(bytes: &[u8]) -> Option<Cow<'_, [u8]>> {
    if bytes.first() == Some(&0x30) {
        return Some(Cow::Borrowed(bytes));
    }
    let head = &bytes[..bytes.len().min(64)];
    let base64 = |b: &u8| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'\r' | b'\n');
    if !(head.starts_with(b"-----BEGIN") || (head.starts_with(b"MI") && head.iter().all(base64))) {
        return None;
    }
    let text = std::str::from_utf8(bytes).ok()?;
    let body: String = text.lines().filter(|l| !l.starts_with("-----")).flat_map(str::chars).filter(|c| !c.is_whitespace()).collect();
    BASE64_STANDARD.decode(body).ok().filter(|b| b.first() == Some(&0x30)).map(Cow::Owned)
}

/// Конверт CMS: содержимое подписанного или признак зашифрованного. `None` — это не конверт или
/// подпись без содержимого (лежит рядом с письмом).
pub(crate) fn open(bytes: &[u8]) -> Option<Cms> {
    let der = binary(bytes)?;
    let expect = |want: u8, data| tlv(data, 0).filter(|(tag, _, _)| *tag == want).map(|(_, body, rest)| (body, rest));
    let (info, _) = expect(0x30, &der)?;
    let (kind, rest) = expect(0x06, info)?;
    if kind == ENVELOPED_DATA || kind == AUTH_ENVELOPED_DATA {
        return Some(Cms::Enveloped);
    }
    if kind != SIGNED_DATA {
        return None;
    }
    // SignedData: версия, алгоритмы, содержимое (тип и сами байты), дальше — сертификаты и подписи.
    let (content, _) = expect(0xA0, rest)?;
    let (signed, _) = expect(0x30, content)?;
    let (_, rest) = expect(0x02, signed)?;
    let (_, rest) = expect(0x31, rest)?;
    let (encapsulated, _) = expect(0x30, rest)?;
    let (_, rest) = expect(0x06, encapsulated)?;
    let (wrapped, _) = expect(0xA0, rest)?;
    let (tag, body, _) = tlv(wrapped, 0)?;
    if tag & 0x1F != 0x04 {
        return None;
    }
    let mut out = Vec::new();
    octets(tag, body, &mut out, 0)?;
    Some(Cms::Signed(out))
}

#[cfg(any(test, feature = "samples"))]
#[allow(dead_code, unused_imports)]
pub(crate) mod tests {
    use super::*;

    fn der(tag: u8, body: &[u8]) -> Vec<u8> {
        let mut out = vec![tag];
        match body.len() {
            n if n < 0x80 => out.push(n as u8),
            n if n < 0x100 => out.extend_from_slice(&[0x81, n as u8]),
            n => out.extend_from_slice(&[0x82, (n >> 8) as u8, n as u8]),
        }
        out.extend_from_slice(body);
        out
    }

    fn oid(body: &[u8]) -> Vec<u8> {
        der(0x06, body)
    }

    const DATA: &[u8] = &[0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x07, 0x01];

    /// Подписанный конверт вокруг `content`, без настоящей подписи: разбору она не нужна.
    pub(crate) fn signed(content: &[u8]) -> Vec<u8> {
        let encapsulated = der(0x30, &[oid(DATA), der(0xA0, &der(0x04, content))].concat());
        let body = der(0x30, &[der(0x02, &[1]), der(0x31, &[]), encapsulated, der(0x31, &[])].concat());
        der(0x30, &[oid(SIGNED_DATA), der(0xA0, &body)].concat())
    }

    pub(crate) fn enveloped() -> Vec<u8> {
        der(0x30, &[oid(ENVELOPED_DATA), der(0xA0, &der(0x30, &[der(0x02, &[0]), der(0x31, &[])].concat()))].concat())
    }

    #[test]
    fn content_comes_out_of_the_envelope() {
        let letter = "Content-Type: text/plain; charset=utf-8\r\n\r\nПодписанный текст длиннее ста двадцати семи байт, чтобы длина записывалась в два байта, а не в один.\r\n".as_bytes();
        assert_eq!(open(&signed(letter)), Some(Cms::Signed(letter.to_vec())));
        // Тот же конверт текстом: с рамкой и без неё.
        let text = BASE64_STANDARD.encode(signed(letter));
        let lines = text.as_bytes().chunks(64).map(|c| std::str::from_utf8(c).unwrap()).collect::<Vec<_>>().join("\r\n");
        assert_eq!(open(lines.as_bytes()), Some(Cms::Signed(letter.to_vec())));
        assert_eq!(open(format!("-----BEGIN PKCS7-----\n{lines}\n-----END PKCS7-----\n").as_bytes()), Some(Cms::Signed(letter.to_vec())));
        // Потоковая запись: длины «до признака конца», содержимое кусками.
        let chunks = [vec![0x24, 0x80], der(0x04, &letter[..10]), der(0x04, &letter[10..]), vec![0, 0]].concat();
        let streamed = [
            vec![0x30, 0x80],
            oid(SIGNED_DATA),
            vec![0xA0, 0x80, 0x30, 0x80],
            der(0x02, &[1]),
            der(0x31, &[]),
            vec![0x30, 0x80],
            oid(DATA),
            vec![0xA0, 0x80],
            chunks,
            vec![0, 0, 0, 0],
            der(0x31, &[]),
            vec![0, 0, 0, 0, 0, 0],
        ]
        .concat();
        assert_eq!(open(&streamed), Some(Cms::Signed(letter.to_vec())));
        assert_eq!(open(&enveloped()), Some(Cms::Enveloped));
        // Подпись без содержимого, оборванный конверт, не конверт.
        let detached = der(0x30, &[oid(SIGNED_DATA), der(0xA0, &der(0x30, &[der(0x02, &[1]), der(0x31, &[]), der(0x30, &oid(DATA))].concat()))].concat());
        assert_eq!(open(&detached), None);
        let whole = signed(letter);
        assert_eq!(open(&whole[..whole.len() - 20]), None);
        assert_eq!(open(b"MIME-Version: 1.0\r\nFrom: a@b\r\n\r\ntext"), None);
        assert_eq!(open(&[0x30, 0x80, 0x30, 0x80, 0x30, 0x80]), None);
    }
}
