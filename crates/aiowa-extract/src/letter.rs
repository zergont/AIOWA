//! Письмо в любой упаковке (docs/obkatka.md п. 53, этап 4): MIME (`.eml`), файл Outlook (`.msg`),
//! `winmail.dat` и S/MIME (`smime.p7m`). Всё приводится к одному виду — шапка, тело, вложения:
//!
//! - `winmail.dat` среди вложений письма раскрывается: его файлы встают на его место, а тело из
//!   него берётся, если своего у письма нет;
//! - подписанное письмо отдаёт содержимое (подпись не проверяется и вложением не идёт);
//! - зашифрованное расшифровывает тот, кто умеет (`Decrypt`); не вышло — письмо помечено закрытым.

use crate::message::{self, MessageAttachment, ParsedMessage};
use crate::msg::{parse_msg, OLE_MAGIC};
use crate::smime::{self, Cms};
use crate::tnef::{parse_tnef, TNEF_MAGIC};
use mail_parser::MessageParser;

/// Сколько обёрток (подпись в шифровании и подобное) снимается с одного письма.
const MAX_WRAPS: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LetterFormat {
    /// Письмо в MIME: `.eml`, `message/rfc822`, содержимое `smime.p7m`.
    Mime,
    /// Файл Outlook `.msg`.
    Outlook,
    /// `winmail.dat`.
    Tnef,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Letter {
    pub message: ParsedMessage,
    pub format: LetterFormat,
    /// Письмо подписано (S/MIME). Подпись не проверялась.
    pub signed: bool,
    /// Письмо зашифровано (S/MIME).
    pub encrypted: bool,
    /// Зашифровано и не расшифровано: содержимого нет.
    pub locked: bool,
    /// Номера вложений (`message.attachments`), которые читателю не показываются: `winmail.dat`,
    /// уже раскрытый в этот же список, и файл подписи. Из списка они не убираются: номера частей
    /// письма MIME остаются теми же, что даёт `parse_message`, — по ним вложения письма помнит база.
    pub hidden: Vec<usize>,
}

impl Letter {
    /// Вложения письма, которые показываются читателю, со своими номерами.
    pub fn shown(&self) -> impl Iterator<Item = (usize, &MessageAttachment)> {
        self.message.attachments.iter().enumerate().filter(|(index, _)| !self.hidden.contains(index))
    }
}

/// Расшифровать конверт CMS ключом получателя; `None` — ключа нет.
pub type Decrypt<'a> = &'a dyn Fn(&[u8]) -> Option<Vec<u8>>;

/// Расшифровка недоступна.
pub fn no_key(_: &[u8]) -> Option<Vec<u8>> {
    None
}

fn is_tnef(a: &MessageAttachment) -> bool {
    let named = a.name.as_deref().is_some_and(|n| n.trim().eq_ignore_ascii_case("winmail.dat"));
    let typed = a.content_type.as_deref().is_some_and(|t| matches!(t.trim(), "application/ms-tnef" | "application/vnd.ms-tnef"));
    (named || typed) && a.bytes.starts_with(&TNEF_MAGIC)
}

fn is_signature(a: &MessageAttachment) -> bool {
    let typed = a.content_type.as_deref().is_some_and(|t| matches!(t.trim(), "application/pkcs7-signature" | "application/x-pkcs7-signature" | "application/pgp-signature"));
    typed || a.name.as_deref().is_some_and(|n| n.trim().to_ascii_lowercase().ends_with(".p7s"))
}

fn blank(s: &Option<String>) -> bool {
    s.as_deref().is_none_or(|t| t.trim().is_empty())
}

/// `winmail.dat` среди вложений раскрывается: его файлы встают в конец списка, сам он скрывается
/// (номер добавляется в `hidden`), тело берётся из него, если своего у письма нет.
fn unpack_tnef(m: &mut ParsedMessage, hidden: &mut Vec<usize>) {
    for _ in 0..MAX_WRAPS {
        let Some(at) = m.attachments.iter().enumerate().position(|(index, a)| !hidden.contains(&index) && is_tnef(a)) else { return };
        let Some(inner) = parse_tnef(&m.attachments[at].bytes) else { return };
        hidden.push(at);
        // У письма без текста тело HTML не пусто — в нём пустая разметка, поэтому смотрится текст.
        if blank(&m.text) && !blank(&inner.text) {
            m.html = inner.html;
            m.text = inner.text;
        }
        m.attachments.extend(inner.attachments);
    }
}

fn sealed(cms: Cms, blob: &[u8], decrypt: Decrypt<'_>, wraps: usize) -> Option<Letter> {
    match cms {
        Cms::Signed(content) => read(&content, decrypt, wraps + 1).map(|l| Letter { signed: true, ..l }),
        // Расшифровке — двоичный конверт, в каком бы виде (текстом, с рамкой) он ни лежал.
        Cms::Enveloped => match smime::binary(blob).and_then(|der| decrypt(&der)) {
            Some(plain) => read(&plain, decrypt, wraps + 1).map(|l| Letter { encrypted: true, ..l }),
            None => Some(Letter { message: ParsedMessage::default(), format: LetterFormat::Mime, signed: false, encrypted: true, locked: true, hidden: Vec::new() }),
        },
    }
}

fn read(bytes: &[u8], decrypt: Decrypt<'_>, wraps: usize) -> Option<Letter> {
    if wraps > MAX_WRAPS {
        return None;
    }
    let plain = |message, format| Letter { message, format, signed: false, encrypted: false, locked: false, hidden: Vec::new() };
    if bytes.starts_with(&OLE_MAGIC) {
        return parse_msg(bytes).map(|m| plain(m, LetterFormat::Outlook));
    }
    if bytes.starts_with(&TNEF_MAGIC) {
        return parse_tnef(bytes).map(|m| plain(m, LetterFormat::Tnef));
    }
    // Конверт без шапки письма: так `smime.p7m` лежит вложением.
    if let Some(cms) = smime::open(bytes) {
        return sealed(cms, bytes, decrypt, wraps);
    }
    let parsed = MessageParser::default().parse(bytes)?;
    let root = parsed.root_part();
    if root.is_content_type("application", "pkcs7-mime") || root.is_content_type("application", "x-pkcs7-mime") {
        let blob = root.decoded();
        if let Some(cms) = smime::open(&blob) {
            let mut letter = sealed(cms, &blob, decrypt, wraps)?;
            // Шапка лежит снаружи конверта; внутри она бывает повторена, а бывает и нет.
            let outer = message::of_parsed(&parsed);
            let m = &mut letter.message;
            m.subject = m.subject.take().or(outer.subject);
            m.date_ms = m.date_ms.or(outer.date_ms);
            for (inner, outer) in [(&mut m.from, outer.from), (&mut m.to, outer.to), (&mut m.cc, outer.cc)] {
                if inner.is_empty() {
                    *inner = outer;
                }
            }
            return Some(letter);
        }
    }
    let signed = root.is_content_type("multipart", "signed");
    let mut m = message::of_parsed(&parsed);
    let mut hidden: Vec<usize> = if signed { m.attachments.iter().enumerate().filter(|(_, a)| is_signature(a)).map(|(index, _)| index).collect() } else { Vec::new() };
    unpack_tnef(&mut m, &mut hidden);
    Some(Letter { signed, hidden, ..plain(m, LetterFormat::Mime) })
}

/// Прочитать письмо в любой упаковке. `None` — это не письмо.
pub fn read_letter(bytes: &[u8], decrypt: Decrypt<'_>) -> Option<Letter> {
    read(bytes, decrypt, 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::prelude::*;

    fn lines(bytes: &[u8]) -> String {
        BASE64_STANDARD.encode(bytes).as_bytes().chunks(76).map(|c| std::str::from_utf8(c).unwrap()).collect::<Vec<_>>().join("\r\n")
    }

    const INNER: &str = concat!(
        "Content-Type: multipart/mixed; boundary=\"in\"\r\n\r\n",
        "--in\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nSigned body about the feeder\r\n",
        "--in\r\nContent-Type: text/plain; name=\"act.txt\"\r\nContent-Disposition: attachment; filename=\"act.txt\"\r\n\r\nAct of acceptance\r\n",
        "--in--\r\n"
    );

    #[test]
    fn formats_are_told_apart() {
        let outlook = read_letter(&crate::msg::tests::sample_msg(), &no_key).unwrap();
        assert_eq!((outlook.format, outlook.signed, outlook.encrypted, outlook.message.attachments.len()), (LetterFormat::Outlook, false, false, 5));
        let tnef = read_letter(&crate::tnef::tests::sample_tnef(), &no_key).unwrap();
        assert_eq!((tnef.format, tnef.message.attachments.len()), (LetterFormat::Tnef, 3));
        let mime = read_letter(b"From: a@b.example\r\nSubject: Plain\r\n\r\nHello\r\n", &no_key).unwrap();
        assert_eq!((mime.format, mime.signed, mime.message.subject.as_deref()), (LetterFormat::Mime, false, Some("Plain")));
    }

    #[test]
    fn winmail_dat_inside_a_letter_is_replaced_by_its_files() {
        let eml = format!(
            concat!(
                "From: Sokolov <sokolov@northwind.example>\r\nSubject: Outer subject\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"b\"\r\n\r\n",
                "--b\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n\r\n",
                "--b\r\nContent-Type: text/plain; name=\"first.txt\"\r\nContent-Disposition: attachment; filename=\"first.txt\"\r\n\r\nfirst\r\n",
                "--b\r\nContent-Type: application/ms-tnef; name=\"winmail.dat\"\r\nContent-Disposition: attachment; filename=\"winmail.dat\"\r\nContent-Transfer-Encoding: base64\r\n\r\n{}\r\n",
                "--b\r\nContent-Type: text/plain; name=\"last.txt\"\r\nContent-Disposition: attachment; filename=\"last.txt\"\r\n\r\nlast\r\n",
                "--b--\r\n"
            ),
            lines(&crate::tnef::tests::sample_tnef())
        );
        let l = read_letter(eml.as_bytes(), &no_key).unwrap();
        let m = &l.message;
        assert_eq!((l.format, m.subject.as_deref()), (LetterFormat::Mime, Some("Outer subject")), "шапка — от самого письма");
        // Номера частей письма прежние: winmail.dat на своём месте, но скрыт; его файлы — в конце.
        assert_eq!(m.attachments.iter().map(|a| a.name.as_deref().unwrap()).collect::<Vec<_>>(), ["first.txt", "winmail.dat", "last.txt", "протокол.txt", "Акт осмотра.eml", "Смета.docx"]);
        assert_eq!(l.hidden, [1]);
        assert_eq!(l.shown().map(|(index, a)| (index, a.name.as_deref().unwrap())).collect::<Vec<_>>(), [(0, "first.txt"), (2, "last.txt"), (3, "протокол.txt"), (4, "Акт осмотра.eml"), (5, "Смета.docx")]);
        assert_eq!(crate::parse_message(eml.as_bytes()).unwrap().attachments.iter().map(|a| a.name.clone().unwrap()).collect::<Vec<_>>(), ["first.txt", "winmail.dat", "last.txt"], "простой разбор нумерует так же");
        assert_eq!(m.text.as_deref().map(str::trim), Some("Протокол испытаний"), "своего текста у письма нет — он из winmail.dat");
        // Файл с тем же именем, но не TNEF, остаётся как был.
        let fake = "From: a@b.example\r\nSubject: s\r\nMIME-Version: 1.0\r\nContent-Type: application/ms-tnef; name=\"winmail.dat\"\r\nContent-Disposition: attachment; filename=\"winmail.dat\"\r\n\r\nnot tnef\r\n";
        let fake = read_letter(fake.as_bytes(), &no_key).unwrap();
        assert_eq!((fake.message.attachments.len(), fake.hidden.len()), (1, 0));
    }

    #[test]
    fn signed_and_encrypted_letters() {
        // Подпись рядом с письмом: письмо читается как обычное, подпись вложением не идёт.
        let clear = format!(
            concat!(
                "From: a@b.example\r\nSubject: Clear\r\nMIME-Version: 1.0\r\n",
                "Content-Type: multipart/signed; protocol=\"application/pkcs7-signature\"; micalg=sha-256; boundary=\"s\"\r\n\r\n",
                "--s\r\n{}\r\n",
                "--s\r\nContent-Type: application/pkcs7-signature; name=\"smime.p7s\"\r\nContent-Transfer-Encoding: base64\r\nContent-Disposition: attachment; filename=\"smime.p7s\"\r\n\r\nMIIB\r\n",
                "--s--\r\n"
            ),
            INNER
        );
        let l = read_letter(clear.as_bytes(), &no_key).unwrap();
        assert_eq!((l.signed, l.encrypted, l.locked), (true, false, false));
        assert_eq!(l.message.attachments.iter().map(|a| a.name.as_deref().unwrap()).collect::<Vec<_>>(), ["act.txt", "smime.p7s"]);
        assert_eq!(l.shown().map(|(_, a)| a.name.as_deref().unwrap()).collect::<Vec<_>>(), ["act.txt"], "файл подписи скрыт");
        assert!(l.message.text.as_deref().unwrap().contains("Signed body about the feeder"));

        // Письмо внутри подписи: шапка снаружи, содержимое в конверте.
        let envelope = crate::smime::tests::signed(INNER.as_bytes());
        let opaque = format!(
            "From: Sokolov <sokolov@northwind.example>\r\nTo: anna@northwind.example\r\nSubject: Opaque\r\nDate: Thu, 19 Nov 2026 14:16:29 +0000\r\nMIME-Version: 1.0\r\nContent-Type: application/pkcs7-mime; smime-type=signed-data; name=\"smime.p7m\"\r\nContent-Transfer-Encoding: base64\r\nContent-Disposition: attachment; filename=\"smime.p7m\"\r\n\r\n{}\r\n",
            lines(&envelope)
        );
        let l = read_letter(opaque.as_bytes(), &no_key).unwrap();
        assert_eq!((l.signed, l.locked, l.message.subject.as_deref(), l.message.date_ms, l.message.from.len(), l.message.to.len()), (true, false, Some("Opaque"), Some(1_795_097_789_000), 1, 1));
        assert_eq!((l.message.attachments.len(), l.message.attachments[0].name.as_deref()), (1, Some("act.txt")));
        // Конверт без шапки — как вложение `smime.p7m`.
        let bare = read_letter(&envelope, &no_key).unwrap();
        assert_eq!((bare.signed, bare.message.subject.as_deref(), bare.message.attachments.len()), (true, None, 1));

        // Зашифрованное: без ключа — закрыто, с ключом — читается (и подпись внутри снимается).
        let sealed = crate::smime::tests::enveloped();
        let closed = read_letter(&sealed, &no_key).unwrap();
        assert_eq!((closed.encrypted, closed.locked, closed.message), (true, true, ParsedMessage::default()));
        let key = |blob: &[u8]| (blob == sealed.as_slice()).then(|| crate::smime::tests::signed(INNER.as_bytes()));
        let opened = read_letter(&sealed, &key).unwrap();
        assert_eq!((opened.encrypted, opened.locked, opened.signed, opened.message.attachments.len()), (true, false, true, 1));
        // Обёртки без конца не снимаются.
        let endless = |blob: &[u8]| Some(blob.to_vec());
        assert!(read_letter(&sealed, &endless).is_none());
    }

    /// Проверка на настоящих файлах (не в CI):
    /// `cargo test -p aiowa-extract live_letter_files -- --ignored --nocapture`.
    /// `AIOWA_LIVE_LETTERS` — папка с письмами (`.msg`, `.eml`, `winmail.dat`, `smime.p7m`).
    /// Печатаются только вид, признаки, счётчики и размеры: ни тем, ни имён, ни адресов.
    #[test]
    #[ignore]
    fn live_letter_files() {
        let Some(dir) = std::env::var("AIOWA_LIVE_LETTERS").ok().filter(|v| !v.trim().is_empty()) else {
            eprintln!("нужна AIOWA_LIVE_LETTERS");
            return;
        };
        let mut files: Vec<_> = std::fs::read_dir(&dir).expect("папка читается").filter_map(|e| e.ok()).map(|e| e.path()).filter(|p| p.is_file()).collect();
        files.sort();
        for (n, path) in files.iter().enumerate() {
            let bytes = std::fs::read(path).expect("файл читается");
            let ext = path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
            let Some(l) = read_letter(&bytes, &no_key) else {
                eprintln!("{n}: .{ext}, {} байт — не письмо", bytes.len());
                continue;
            };
            let m = &l.message;
            let kinds: Vec<String> = m.attachments.iter().map(|a| format!("{}{}:{}", if a.inline { "inline " } else { "" }, a.content_type.as_deref().unwrap_or("-"), a.bytes.len())).collect();
            eprintln!(
                "{n}: .{ext}, {} байт — {:?}, подписано {}, зашифровано {}, закрыто {}; тема {}, от {}, кому {}, копия {}, дата {}, html {} симв., текст {} симв., вложений {}: {kinds:?}",
                bytes.len(),
                l.format,
                l.signed,
                l.encrypted,
                l.locked,
                m.subject.is_some(),
                m.from.len(),
                m.to.len(),
                m.cc.len(),
                m.date_ms.is_some(),
                m.html.as_deref().map(|h| h.chars().count()).unwrap_or(0),
                m.text.as_deref().map(|t| t.chars().count()).unwrap_or(0),
                m.attachments.len()
            );
            let text = crate::extract_text(path.file_name().and_then(|f| f.to_str()), None, &bytes, crate::DEFAULT_MAX_CHARS);
            eprintln!("   текст для поиска: {}", match text {
                crate::Extraction::Text(t) => format!("{} симв.", t.chars().count()),
                crate::Extraction::Unsupported => "вид не поддержан".into(),
                crate::Extraction::Failed(_) => "ошибка".into(),
            });
        }
    }
}
