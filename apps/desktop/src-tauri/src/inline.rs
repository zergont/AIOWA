//! Встроенное содержимое письма для агента (MCP, docs/obkatka.md п. 53): картинки, которые стоят в
//! тексте письма, — такими же вложениями с `attachment_id`, как файлы, и с меткой на своём месте в
//! тексте. До этого агент получал текст и файлы, а фотографию, вставленную в письмо, не видел.
//!
//! - **`cid:`** — картинка лежит вложением письма с признаком «встроено», HTML письма ссылается на
//!   неё по Content-ID. В список она идёт с `inline: true`.
//! - **`data:`** — картинка зашита в HTML целиком. Она вынимается в кэш вложений
//!   (`Store::save_embedded_image`) и получает свой `attachment_id`; дальше с ней работают те же
//!   инструменты, что с любым вложением. Так же — картинка, адрес которой сервер спрятал в
//!   `blockedimagesrc` (отправитель не из доверенных): окно такую не показывает, агенту она видна.
//! - **Логотип подписи** — картинка мельче `SIGNATURE_IMAGE_BYTES` или того же размера, что стоит в
//!   тексте письма этого отправителя в другой беседе (`Store::repeated_inline_sizes`): в списке
//!   помечена `signature: true`, метки в тексте у неё нет.
//! - **Картинки цитируемой переписки** — почтовые программы перекладывают их в каждый ответ, но
//!   текст ответа (UniqueBody) на них не ссылается. Окно их не показывает; агенту они не
//!   перечисляются, только считаются: они есть у исходных писем беседы.
//!
//! Тот же отбор, только на SQL, — у поиска `вложение:картинка` (`inline_photo_sql` в хранилище).

use crate::{image_mime, normalize_cid, referenced_cids, INLINE_IMAGE_MAX_BYTES};
use aiowa_ai::mailtext::strip_hidden_html;
use aiowa_core::AccountId;
use aiowa_store::{AttachmentRow, Store, SIGNATURE_IMAGE_BYTES};
use base64::Engine as _;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use tracing::warn;

/// Сколько картинок `data:` вынимается из одного письма.
const EMBEDDED_PER_MESSAGE: usize = 30;

/// Вид вложения для агента: `image`, `message` (вложенное письмо) или `file`.
pub(crate) fn kind_of(name: Option<&str>, content_type: Option<&str>) -> &'static str {
    let declared = content_type.map(|c| c.split(';').next().unwrap_or(c).trim().to_ascii_lowercase()).unwrap_or_default();
    let ext = name.and_then(|n| n.rsplit_once('.')).map(|(_, e)| e.trim().to_ascii_lowercase()).unwrap_or_default();
    // Имя решает, только когда тип общий или неизвестен.
    let generic = declared.is_empty() || declared == "application/octet-stream" || declared == "*/*";
    if declared.starts_with("image/") || (generic && matches!(ext.as_str(), "jpg" | "jpeg" | "jpe" | "png" | "gif" | "bmp" | "tif" | "tiff" | "webp" | "heic")) {
        "image"
    } else if declared == crate::embedded::MESSAGE_RFC822 || matches!(ext.as_str(), "eml" | "msg") {
        "message"
    } else {
        "file"
    }
}

/// Вложение письма, как его видит агент.
#[derive(Debug, Clone)]
pub(crate) struct Listed {
    pub row: AttachmentRow,
    pub kind: &'static str,
    /// Стоит в тексте письма (картинка по `cid:` или `data:`), а не приложено файлом.
    pub inline: bool,
    /// Логотип или значок подписи.
    pub signature: bool,
    /// Картинка цитируемой переписки: текст этого письма на неё не ссылается.
    pub quoted: bool,
}

/// Письмо для агента: текст с метками картинок и вложения.
#[derive(Debug, Clone, Default)]
pub(crate) struct Reading {
    pub text: String,
    pub listed: Vec<Listed>,
    /// Картинок цитируемой переписки, которые в `listed` не вошли.
    pub quoted_hidden: usize,
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Options {
    /// Перечислить и картинки цитируемой переписки.
    pub with_quoted: bool,
    /// Ставить метки в тексте и у логотипов подписи.
    pub signature_marks: bool,
}

/// Размеры картинок, повторяющиеся у отправителя, — на один вызов инструмента: в беседе несколько
/// писем одного человека, а запрос один.
#[derive(Default)]
pub(crate) struct Signatures {
    by_sender: HashMap<String, HashSet<i64>>,
}

impl Signatures {
    fn repeated(&mut self, store: &Store, account: AccountId, from_email: Option<&str>) -> &HashSet<i64> {
        let key = from_email.map(|e| e.trim().to_lowercase()).unwrap_or_default();
        self.by_sender.entry(key).or_insert_with_key(|sender| {
            if sender.is_empty() {
                return HashSet::new();
            }
            store.repeated_inline_sizes(account, sender, SIGNATURE_IMAGE_BYTES).unwrap_or_else(|e| {
                warn!(error = %e, "повторы картинок отправителя не посчитаны");
                HashSet::new()
            })
        })
    }
}

/// Тег `<img>` в HTML: его место и значение `src`.
struct ImageTag<'a> {
    start: usize,
    end: usize,
    src: &'a str,
}

/// Конец тега (позиция после `>`) с учётом кавычек в атрибутах.
fn tag_end(html: &str, start: usize) -> Option<usize> {
    let bytes = html.as_bytes();
    let mut quote: Option<u8> = None;
    let mut j = start + 1;
    while j < bytes.len() {
        let b = bytes[j];
        match quote {
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None if b == b'"' || b == b'\'' => quote = Some(b),
            None if b == b'>' => return Some(j + 1),
            None => {}
        }
        j += 1;
    }
    None
}

/// Значение атрибута `name` тега (без кавычек). Разделители — ASCII, поэтому срезы строки
/// приходятся на границы символов.
fn attribute<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let b = tag.as_bytes();
    let space = |c: u8| c.is_ascii_whitespace();
    // Имя тега.
    let mut i = 1;
    while i < b.len() && !space(b[i]) && b[i] != b'>' && b[i] != b'/' {
        i += 1;
    }
    loop {
        while i < b.len() && (space(b[i]) || b[i] == b'/') {
            i += 1;
        }
        if i >= b.len() || b[i] == b'>' {
            return None;
        }
        let name_start = i;
        // Знак «=» в начале — часть имени: так его разбирают браузеры.
        if b[i] == b'=' {
            i += 1;
        }
        while i < b.len() && !space(b[i]) && b[i] != b'=' && b[i] != b'>' {
            i += 1;
        }
        let found = &tag[name_start..i];
        while i < b.len() && space(b[i]) {
            i += 1;
        }
        let mut value = "";
        if i < b.len() && b[i] == b'=' {
            i += 1;
            while i < b.len() && space(b[i]) {
                i += 1;
            }
            if i < b.len() && (b[i] == b'"' || b[i] == b'\'') {
                let quote = b[i];
                i += 1;
                let value_start = i;
                while i < b.len() && b[i] != quote {
                    i += 1;
                }
                value = &tag[value_start..i];
                i = (i + 1).min(b.len());
            } else {
                let value_start = i;
                while i < b.len() && !space(b[i]) && b[i] != b'>' {
                    i += 1;
                }
                value = &tag[value_start..i];
            }
        }
        if found.eq_ignore_ascii_case(name) {
            return Some(value);
        }
    }
}

/// Теги `<img>` с атрибутом `src`, по порядку. Комментарии (в них Outlook держит запасную разметку
/// той же картинки) пропускаются.
///
/// Сервер прячет адрес картинки недоверенного отправителя в атрибут `blockedimagesrc` — и ссылку
/// наружу, и картинку, зашитую в текст `data:`-ссылкой. Зашитая картинка никуда не обращается: она
/// читается и из такого атрибута. Ссылки наружу остаются заблокированными (тег без `src` в список
/// не идёт).
fn image_tags(html: &str) -> Vec<ImageTag<'_>> {
    let mut out = Vec::new();
    let mut i = 0;
    while let Some(off) = html[i..].find('<') {
        let at = i + off;
        let rest = &html[at..];
        if rest.starts_with("<!--") {
            i = rest.find("-->").map_or(html.len(), |p| at + p + 3);
            continue;
        }
        // Знак «<» перед пробелом или цифрой — текст («a < b»), а не начало тега.
        if !rest.as_bytes().get(1).is_some_and(|c| c.is_ascii_alphabetic() || matches!(c, b'/' | b'!' | b'?')) {
            i = at + 1;
            continue;
        }
        let Some(end) = tag_end(html, at) else { break };
        let tag = &html[at..end];
        let is_img = tag.get(1..4).is_some_and(|n| n.eq_ignore_ascii_case("img")) && tag.as_bytes().get(4).is_some_and(|c| c.is_ascii_whitespace() || *c == b'/' || *c == b'>');
        if is_img {
            let blocked = || attribute(tag, "blockedimagesrc").map(str::trim).filter(|v| has_scheme(v, "data:"));
            if let Some(src) = attribute(tag, "src").map(str::trim).filter(|v| !v.is_empty()).or_else(blocked).or(attribute(tag, "src")) {
                out.push(ImageTag { start: at, end, src: src.trim() });
            }
        }
        i = end;
    }
    out
}

/// Значение атрибута, как его прочёл бы браузер: ссылки на символы (`&#43;`, `&#x2B;`, `&amp;`)
/// раскрыты. Сервер, очищая HTML, пишет так знак «+» — он есть почти в каждой картинке `data:`.
fn unescape(value: &str) -> Cow<'_, str> {
    if !value.contains('&') {
        return Cow::Borrowed(value);
    }
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        // `;` ищется только рядом: имя ссылки на символ короткое.
        let decoded = rest.as_bytes().iter().take(12).position(|b| *b == b';').and_then(|end| {
            let name = &rest[1..end];
            let ch = match name.strip_prefix('#') {
                Some(number) => match number.strip_prefix(['x', 'X']) {
                    Some(hex) => u32::from_str_radix(hex, 16).ok(),
                    None => number.parse().ok(),
                }
                .and_then(char::from_u32),
                None => match name {
                    "amp" => Some('&'),
                    "quot" => Some('"'),
                    "apos" => Some('\''),
                    "lt" => Some('<'),
                    "gt" => Some('>'),
                    _ => None,
                },
            };
            ch.map(|c| (c, end + 1))
        });
        match decoded {
            Some((c, used)) => {
                out.push(c);
                rest = &rest[used..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    Cow::Owned(out)
}

fn has_scheme(src: &str, scheme: &str) -> bool {
    src.get(..scheme.len()).is_some_and(|p| p.eq_ignore_ascii_case(scheme))
}

/// Расширение имени файла для картинки такого типа.
fn extension_for(mime: &str) -> &'static str {
    match mime {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "image/bmp" => "bmp",
        _ => "img",
    }
}

/// Картинка из `src="data:image/…;base64,…"`: тип по содержимому (не по заявленному в ссылке) и
/// байты. Не картинка, не base64 или больше предела — `None`.
fn decode_data_image(src: &str) -> Option<(String, Vec<u8>)> {
    if !has_scheme(src, "data:") {
        return None;
    }
    let src = unescape(src);
    let (header, payload) = src[5..].split_once(',')?;
    let mut parts = header.split(';').map(str::trim);
    if !parts.next()?.to_ascii_lowercase().starts_with("image/") || !parts.any(|p| p.eq_ignore_ascii_case("base64")) {
        return None;
    }
    if payload.len() as u64 / 4 * 3 > INLINE_IMAGE_MAX_BYTES {
        return None;
    }
    let clean: String = payload.chars().filter(|c| !c.is_whitespace()).collect();
    // Как браузер: дополнение `=` необязательно, лишние биты последнего знака отбрасываются — так
    // выглядит картинка подписи, обрезанная почтовой программой отправителя не по границе.
    let config = base64::engine::GeneralPurposeConfig::new().with_decode_padding_mode(base64::engine::DecodePaddingMode::Indifferent).with_decode_allow_trailing_bits(true);
    let engine = base64::engine::GeneralPurpose::new(&base64::alphabet::STANDARD, config);
    let bytes = engine.decode(clean.as_bytes()).ok()?;
    let mime = image_mime(None, &bytes)?;
    Some((mime, bytes))
}

fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// Метка картинки в тексте письма: по ней агент находит вложение.
fn mark(row: &AttachmentRow) -> String {
    // Имя — в одну строку и без скобок: метка должна читаться целиком.
    let name: String = row.name.as_deref().unwrap_or_default().chars().map(|c| if c.is_control() || c == '[' || c == ']' { ' ' } else { c }).collect();
    format!("[image: {}, attachment_id={}]", Some(name.trim()).filter(|n| !n.is_empty()).unwrap_or("картинка"), row.attachment_pk)
}

fn on_disk(row: &AttachmentRow) -> bool {
    row.local_path.as_deref().is_some_and(Path::is_file)
}

/// Письмо с телом в HTML. `html` — тело как пришло с сервера: скрытые блоки убираются здесь же
/// (картинка в скрытом блоке — не содержание письма). Картинки `data:` при первом чтении
/// записываются в базу и кэш вложений; сбой записи оставляет картинку без метки, чтение письма не
/// срывает. Текст — после `html_to_text`, без чистки невидимых символов.
#[allow(clippy::too_many_arguments)]
pub(crate) fn read_html(store: &Store, account: AccountId, item_pk: i64, from_email: Option<&str>, html: &str, mut rows: Vec<AttachmentRow>, opts: Options, signatures: &mut Signatures) -> Reading {
    let html = strip_hidden_html(html);
    let tags = image_tags(&html);
    // Вложение каждого тега: картинка по `cid:` или вынутая из `data:`.
    let mut of_tag: Vec<Option<i64>> = vec![None; tags.len()];
    let mut embedded_here: HashSet<i64> = HashSet::new();
    let mut embedded_count = 0;
    for (n, tag) in tags.iter().enumerate() {
        if !has_scheme(tag.src, "data:") || embedded_count >= EMBEDDED_PER_MESSAGE {
            continue;
        }
        let Some((mime, bytes)) = decode_data_image(tag.src) else { continue };
        embedded_count += 1;
        let key = aiowa_store::embedded_key(&bytes);
        let known = rows.iter().find(|r| r.embedded_key() == Some(key.as_str()) && on_disk(r)).map(|r| r.attachment_pk);
        let pk = match known {
            Some(pk) => pk,
            None => match store.save_embedded_image(item_pk, &key, &format!("image-{embedded_count}.{}", extension_for(&mime)), &mime, &bytes) {
                Ok(row) => {
                    let pk = row.attachment_pk;
                    rows.retain(|r| r.attachment_pk != pk);
                    rows.push(row);
                    pk
                }
                Err(e) => {
                    warn!(item_pk, error = %e, "картинка из текста письма не записана во вложения");
                    continue;
                }
            },
        };
        of_tag[n] = Some(pk);
        embedded_here.insert(pk);
    }
    rows.sort_by_key(|r| r.attachment_pk);
    let by_cid: HashMap<String, i64> = rows.iter().rev().filter_map(|r| r.content_id.as_deref().map(|c| (normalize_cid(c), r.attachment_pk))).filter(|(key, _)| !key.is_empty()).collect();
    for (n, tag) in tags.iter().enumerate() {
        if has_scheme(tag.src, "cid:") {
            of_tag[n] = by_cid.get(&normalize_cid(&unescape(tag.src))).copied();
        }
    }
    let tagged: HashSet<i64> = of_tag.iter().flatten().copied().collect();
    let referenced = referenced_cids(&html);

    let mut listed = Vec::with_capacity(rows.len());
    let mut quoted_hidden = 0;
    for row in rows {
        let kind = kind_of(row.name.as_deref(), row.content_type.as_deref());
        let in_text = if row.is_embedded() { embedded_here.contains(&row.attachment_pk) } else { tagged.contains(&row.attachment_pk) || row.content_id.as_deref().map(normalize_cid).is_some_and(|key| referenced.contains(&key)) };
        let picture_of_text = kind == "image" && (in_text || row.is_inline);
        let signature = picture_of_text && row.size.is_some_and(|size| size < SIGNATURE_IMAGE_BYTES || signatures.repeated(store, account, from_email).contains(&size));
        if in_text {
            listed.push(Listed { row, kind, inline: true, signature, quoted: false });
        } else if row.is_embedded() {
            // Картинка из прежней редакции текста: в нынешнем тексте её нет.
        } else if picture_of_text {
            if opts.with_quoted {
                listed.push(Listed { row, kind, inline: true, signature, quoted: true });
            } else {
                quoted_hidden += 1;
            }
        } else {
            listed.push(Listed { row, kind, inline: false, signature: false, quoted: false });
        }
    }

    // Текст: на месте картинки — метка, если это не логотип подписи.
    let by_pk: HashMap<i64, &Listed> = listed.iter().map(|l| (l.row.attachment_pk, l)).collect();
    let mut marked = String::with_capacity(html.len().min(1 << 20));
    let mut at = 0;
    for (tag, pk) in tags.iter().zip(&of_tag) {
        marked.push_str(&html[at..tag.start]);
        at = tag.end;
        marked.push(' ');
        if let Some(l) = pk.and_then(|pk| by_pk.get(&pk))
            && l.kind == "image"
            && (!l.signature || opts.signature_marks)
        {
            marked.push_str(&escape_html(&mark(&l.row)));
            marked.push(' ');
        }
    }
    marked.push_str(&html[at..]);
    Reading { text: aiowa_store::text::html_to_text(&marked), listed, quoted_hidden }
}

/// Письмо без HTML (обычный текст или только начало письма из списка): меток нет, вложения — все.
pub(crate) fn read_plain(text: String, rows: Vec<AttachmentRow>) -> Reading {
    let listed = rows.into_iter().filter(|r| !r.is_embedded()).map(|row| Listed { kind: kind_of(row.name.as_deref(), row.content_type.as_deref()), inline: row.is_inline, signature: false, quoted: false, row }).collect();
    Reading { text, listed, quoted_hidden: 0 }
}

/// Файл картинки, вынутой из текста письма, пропал из кэша (вытеснен по квоте): вынуть её из
/// текста заново. Скачать её неоткуда — на сервере такого вложения нет.
pub(crate) fn restore_embedded(store: &Store, row: &AttachmentRow) -> Result<PathBuf, String> {
    const GONE: &str = "Этой картинки больше нет в тексте письма";
    let key = row.embedded_key().ok_or_else(|| GONE.to_string())?;
    let body = store.message_body(row.item_pk).map_err(|e| format!("Ошибка локальной базы: {e}"))?.ok_or_else(|| GONE.to_string())?;
    let html = body.unique.or(body.full).ok_or_else(|| GONE.to_string())?;
    for tag in image_tags(&html) {
        let Some((mime, bytes)) = decode_data_image(tag.src) else { continue };
        if aiowa_store::embedded_key(&bytes) != key {
            continue;
        }
        let saved = store.save_embedded_image(row.item_pk, key, row.name.as_deref().unwrap_or("image"), &mime, &bytes).map_err(|e| format!("Ошибка локальной базы: {e}"))?;
        return saved.local_path.ok_or_else(|| GONE.to_string());
    }
    Err(GONE.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_by_type_and_name() {
        assert_eq!(kind_of(Some("фото.JPG"), None), "image");
        assert_eq!(kind_of(Some("image001.png"), Some("image/png; name=x")), "image");
        assert_eq!(kind_of(Some("без расширения"), Some("IMAGE/GIF")), "image");
        assert_eq!(kind_of(Some("снимок.webp"), Some("application/octet-stream")), "image");
        assert_eq!(kind_of(Some("отчёт.jpg.pdf"), Some("application/pdf")), "file");
        assert_eq!(kind_of(Some("скан.jpg"), Some("application/pdf")), "file", "тип важнее имени");
        assert_eq!(kind_of(Some("Письмо"), Some("message/rfc822")), "message");
        assert_eq!(kind_of(Some("переписка.MSG"), Some("application/octet-stream")), "message");
        assert_eq!(kind_of(Some("смета.xlsx"), None), "file");
        assert_eq!(kind_of(None, None), "file");
    }

    #[test]
    fn image_tags_and_attributes() {
        let html = concat!(
            r#"<p>текст <IMG width=10 alt="a > b" SRC="cid:One@x"> и <img src='data:image/png;base64,AAAA' />"#,
            r#"<!--[if gte vml 1]><img src="cid:в комментарии"><![endif]--><![if !vml]><img border=0 src=cid:two@x><![endif]>"#,
            r#"<image src="cid:не img"><img alt="без src"><imgx src="cid:тоже нет"> <img src = "http://x/y.png">"#
        );
        let found: Vec<&str> = image_tags(html).iter().map(|t| t.src).collect();
        assert_eq!(found, ["cid:One@x", "data:image/png;base64,AAAA", "cid:two@x", "http://x/y.png"]);
        let tag = image_tags(html).into_iter().next().unwrap();
        assert_eq!(&html[tag.start..tag.end], r#"<IMG width=10 alt="a > b" SRC="cid:One@x">"#, "знак > в кавычках тег не обрывает");
        // Битая разметка не роняет разбор.
        assert!(image_tags("<img src=\"cid:x").is_empty());
        assert_eq!(image_tags("a < b <img = src=x> <img src>").iter().map(|t| t.src).collect::<Vec<_>>(), ["x", ""]);
        assert_eq!(attribute("<img data-src=\"нет\" src=да>", "src"), Some("да"));
        // Картинка, зашитая в текст, читается и из атрибута, куда сервер прячет адрес; ссылка наружу — нет.
        let blocked = r#"<img blockedImageSrc="data:image/png;base64,AAAA"><img blockedimagesrc="http://x/y.png" alt="a"><img src="" blockedimagesrc="data:image/gif;base64,BBBB">"#;
        assert_eq!(image_tags(blocked).iter().map(|t| t.src).collect::<Vec<_>>(), ["data:image/png;base64,AAAA", "data:image/gif;base64,BBBB"]);
    }

    /// Самый маленький PNG, какой узнаёт `image_mime`: подпись и нули.
    fn png(len: usize) -> Vec<u8> {
        let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        bytes.resize(len.max(8), 0);
        bytes
    }

    #[test]
    fn data_images_are_decoded_by_content() {
        let b64 = |bytes: &[u8]| base64::engine::general_purpose::STANDARD.encode(bytes);
        let (mime, bytes) = decode_data_image(&format!("data:image/jpeg;base64,{}", b64(&png(40)))).unwrap();
        assert_eq!((mime.as_str(), bytes.len()), ("image/png", 40), "тип — по содержимому, а не по ссылке");
        // Переводы строк и отсутствие дополнения не мешают.
        let ragged = format!("DATA:image/png; charset=x ;BASE64,{}", b64(&png(41)).trim_end_matches('=').as_bytes().chunks(10).map(|c| std::str::from_utf8(c).unwrap()).collect::<Vec<_>>().join("\n"));
        assert_eq!(decode_data_image(&ragged).unwrap().1.len(), 41);
        assert!(decode_data_image(&format!("data:text/html;base64,{}", b64(&png(40)))).is_none(), "не картинка по заявленному типу");
        assert!(decode_data_image(&format!("data:image/png;base64,{}", b64(b"<script>alert(1)</script>"))).is_none(), "не картинка по содержимому");
        assert!(decode_data_image("data:image/svg+xml,%3Csvg%3E").is_none(), "не base64");
        assert!(decode_data_image("cid:x").is_none() && decode_data_image("data:image/png;base64,@@@").is_none());
        // Сервер, очищая HTML, записывает «+» ссылкой на символ: без раскрытия картинка не читается.
        let with_plus: Vec<u8> = png(9).iter().copied().chain([0xFB, 0xEF, 0xBE, 0xFB, 0xEF, 0xBE]).collect();
        let encoded = b64(&with_plus);
        assert!(encoded.contains('+'), "{encoded}");
        let as_server_writes = format!("data:image/png;base64,{}", encoded.replace('+', "&#43;").replace('/', "&#x2F;"));
        assert_eq!(decode_data_image(&as_server_writes).unwrap().1, with_plus);
        assert_eq!(unescape("a&#43;b&amp;c&#x41;&quot;&unknown;&#bad;& d&"), "a+b&cA\"&unknown;&#bad;& d&");
        assert!(matches!(unescape("без ссылок"), Cow::Borrowed(_)));
        // Хвост обрезан не по границе: десять байт без дополнения, в последнем знаке лишние биты.
        let whole = b64(&png(10));
        let cut = format!("data:image/png;base64,{}B", whole.trim_end_matches('=').strip_suffix('A').unwrap());
        assert_eq!(decode_data_image(&cut).unwrap().1, png(10));
    }
}
