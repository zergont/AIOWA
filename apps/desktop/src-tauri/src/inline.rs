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

use crate::inline_links::{self, CloudLink, ExternalImage};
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

/// Вид вложения для агента: `image`, `message` (вложенное письмо: `.eml`, `.msg`), `calendar`
/// (`.ics`), `audio`, `video`, `ole` (превью встроенного объекта, файл которого вынуть не удалось),
/// контейнеры `tnef` (`winmail.dat`) и `smime` (`smime.p7m`) или `file`.
pub(crate) fn kind_of(name: Option<&str>, content_type: Option<&str>) -> &'static str {
    // Превью встроенного объекта помечено в типе (`aiowa_extract::OLE_PREVIEW_TYPE`).
    if content_type.is_some_and(|c| c.contains("x-aiowa-ole=1")) {
        return "ole";
    }
    let declared = content_type.map(|c| c.split(';').next().unwrap_or(c).trim().to_ascii_lowercase()).unwrap_or_default();
    let ext = name.and_then(|n| n.rsplit_once('.')).map(|(_, e)| e.trim().to_ascii_lowercase()).unwrap_or_default();
    // Имя решает, только когда тип общий или неизвестен.
    let generic = declared.is_empty() || declared == "application/octet-stream" || declared == "*/*";
    if declared.starts_with("image/") || (generic && matches!(ext.as_str(), "jpg" | "jpeg" | "jpe" | "png" | "gif" | "bmp" | "tif" | "tiff" | "webp" | "heic" | "emf" | "wmf")) {
        "image"
    } else if declared == crate::embedded::MESSAGE_RFC822 || declared == "application/vnd.ms-outlook" || matches!(ext.as_str(), "eml" | "msg") {
        "message"
    } else if matches!(declared.as_str(), "application/ms-tnef" | "application/vnd.ms-tnef") || name.is_some_and(|n| n.trim().eq_ignore_ascii_case("winmail.dat")) {
        "tnef"
    } else if matches!(declared.as_str(), "application/pkcs7-mime" | "application/x-pkcs7-mime" | "multipart/signed") || ext == "p7m" {
        "smime"
    } else if matches!(declared.as_str(), "text/calendar" | "application/ics") || (matches!(ext.as_str(), "ics" | "vcs") && (generic || declared == "text/plain")) {
        "calendar"
    } else if declared.starts_with("audio/") || declared == "application/ogg" || (generic && matches!(ext.as_str(), "mp3" | "wav" | "m4a" | "ogg" | "oga" | "opus" | "flac" | "aac" | "amr" | "wma")) {
        "audio"
    } else if declared.starts_with("video/") || (generic && matches!(ext.as_str(), "mp4" | "m4v" | "mov" | "avi" | "mkv" | "webm" | "3gp" | "wmv")) {
        "video"
    } else {
        "file"
    }
}

/// Контейнер: вложение, в котором лежит само письмо, — `winmail.dat` и `smime.p7m`. Агенту вместо
/// него идёт его содержимое.
pub(crate) fn is_container(kind: &str) -> bool {
    matches!(kind, "tnef" | "smime")
}

/// Вложение читается как письмо: вложенное письмо или контейнер.
pub(crate) fn is_letter(kind: &str) -> bool {
    kind == "message" || is_container(kind)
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
    /// Внешние картинки (не больше `inline_links::LISTED`) и сколько их в письме всего.
    pub external_images: Vec<ExternalImage>,
    pub external_total: usize,
    /// Ссылки на файлы в облаках и сколько их в письме всего.
    pub cloud_links: Vec<CloudLink>,
    pub cloud_total: usize,
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Options {
    /// Перечислить и картинки цитируемой переписки.
    pub with_quoted: bool,
    /// Ставить метки в тексте и у логотипов подписи.
    pub signature_marks: bool,
    /// Не вынимать картинки `data:` во вложения: текст — не самого письма, а вложенного в него
    /// (`crate::nested`), и строка вложения досталась бы не тому письму.
    pub keep_data_images: bool,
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

/// Тег HTML: где стоит и как называется.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Tag<'a> {
    pub start: usize,
    pub end: usize,
    /// Тег целиком, от `<` до `>`.
    pub raw: &'a str,
    /// Имя, как оно написано в письме.
    pub name: &'a str,
    pub closing: bool,
}

impl<'a> Tag<'a> {
    pub(crate) fn is(&self, name: &str) -> bool {
        self.name.eq_ignore_ascii_case(name)
    }

    pub(crate) fn opens(&self, name: &str) -> bool {
        !self.closing && self.is(name)
    }

    pub(crate) fn closes(&self, name: &str) -> bool {
        self.closing && self.is(name)
    }

    /// Значение атрибута открывающего тега.
    pub(crate) fn attr(&self, name: &str) -> Option<&'a str> {
        if self.closing { None } else { attribute(self.raw, name) }
    }
}

/// Теги HTML по порядку. Комментарии (в них Outlook держит запасную разметку той же картинки или
/// таблицы) и содержимое `<style>` и `<script>` пропускаются.
pub(crate) fn tags(html: &str) -> Vec<Tag<'_>> {
    let bytes = html.as_bytes();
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
        if !bytes.get(at + 1).is_some_and(|c| c.is_ascii_alphabetic() || matches!(c, b'/' | b'!' | b'?')) {
            i = at + 1;
            continue;
        }
        let Some(end) = tag_end(html, at) else { break };
        i = end;
        let raw = &html[at..end];
        let closing = bytes[at + 1] == b'/';
        let name_start = if closing { 2 } else { 1 };
        let name_len = raw.as_bytes()[name_start..].iter().take_while(|c| c.is_ascii_alphanumeric() || matches!(c, b':' | b'-')).count();
        let name = &raw[name_start..name_start + name_len];
        if name.is_empty() {
            // `<!doctype>`, `<?xml>`.
            continue;
        }
        out.push(Tag { start: at, end, raw, name, closing });
        if !closing && (name.eq_ignore_ascii_case("style") || name.eq_ignore_ascii_case("script")) {
            // Внутри — не разметка: до закрывающего тега.
            let close = format!("</{name}");
            let close = close.as_bytes();
            i = (end..=bytes.len().saturating_sub(close.len())).find(|&p| bytes[p..p + close.len()].eq_ignore_ascii_case(close)).unwrap_or(html.len());
        }
    }
    out
}

/// Значение атрибута `name` тега (без кавычек). Разделители — ASCII, поэтому срезы строки
/// приходятся на границы символов.
pub(crate) fn attribute<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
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

/// Теги `<img>` с атрибутом `src`, по порядку.
///
/// Сервер прячет адрес картинки недоверенного отправителя в атрибут `blockedimagesrc` — и ссылку
/// наружу, и картинку, зашитую в текст `data:`-ссылкой. Зашитая картинка никуда не обращается: она
/// читается и из такого атрибута. Ссылки наружу остаются заблокированными (тег без `src` в список
/// не идёт; агенту их перечисляет `inline_links::external_images`).
fn image_tags<'a>(tags: &[Tag<'a>]) -> Vec<ImageTag<'a>> {
    let mut out = Vec::new();
    for tag in tags.iter().filter(|t| t.opens("img")) {
        let blocked = || tag.attr("blockedimagesrc").map(str::trim).filter(|v| has_scheme(v, "data:"));
        if let Some(src) = tag.attr("src").map(str::trim).filter(|v| !v.is_empty()).or_else(blocked).or(tag.attr("src")) {
            out.push(ImageTag { start: tag.start, end: tag.end, src: src.trim() });
        }
    }
    out
}

/// Значение атрибута, как его прочёл бы браузер: ссылки на символы (`&#43;`, `&#x2B;`, `&amp;`)
/// раскрыты. Сервер, очищая HTML, пишет так знак «+» — он есть почти в каждой картинке `data:`.
pub(crate) fn unescape(value: &str) -> Cow<'_, str> {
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

pub(crate) fn has_scheme(src: &str, scheme: &str) -> bool {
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

pub(crate) fn escape_html(s: &str) -> String {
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
    // Внешние картинки — по письму как оно пришло: маяк «письмо открыто» обычно скрыт.
    let (external_images, external_total) = inline_links::external_images(html);
    let html = strip_hidden_html(html);
    let tags = image_tags(&tags(&html));
    // Вложение каждого тега: картинка по `cid:` или вынутая из `data:`.
    let mut of_tag: Vec<Option<i64>> = vec![None; tags.len()];
    let mut embedded_here: HashSet<i64> = HashSet::new();
    let mut embedded_count = 0;
    for (n, tag) in tags.iter().enumerate() {
        if opts.keep_data_images || !has_scheme(tag.src, "data:") || embedded_count >= EMBEDDED_PER_MESSAGE {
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
    // Таблицы с данными — таблицей, а не строкой склеенных ячеек.
    let text = aiowa_store::text::html_to_text(&crate::inline_tables::to_markdown(&marked));
    let (cloud_links, cloud_total) = inline_links::cloud_links(&html, &text);
    Reading { text, listed, quoted_hidden, external_images, external_total, cloud_links, cloud_total }
}

/// Письмо без HTML (обычный текст или только начало письма из списка): меток нет, вложения — все.
pub(crate) fn read_plain(text: String, rows: Vec<AttachmentRow>) -> Reading {
    let listed = rows.into_iter().filter(|r| !r.is_embedded()).map(|row| Listed { kind: kind_of(row.name.as_deref(), row.content_type.as_deref()), inline: row.is_inline, signature: false, quoted: false, row }).collect();
    let (cloud_links, cloud_total) = inline_links::cloud_links_in_text(&text);
    Reading { text, listed, cloud_links, cloud_total, ..Default::default() }
}

/// Файл картинки, вынутой из текста письма, пропал из кэша (вытеснен по квоте): вынуть её из
/// текста заново. Скачать её неоткуда — на сервере такого вложения нет.
pub(crate) fn restore_embedded(store: &Store, row: &AttachmentRow) -> Result<PathBuf, String> {
    const GONE: &str = "Этой картинки больше нет в тексте письма";
    let key = row.embedded_key().ok_or_else(|| GONE.to_string())?;
    let body = store.message_body(row.item_pk).map_err(|e| format!("Ошибка локальной базы: {e}"))?.ok_or_else(|| GONE.to_string())?;
    let html = body.unique.or(body.full).ok_or_else(|| GONE.to_string())?;
    for tag in image_tags(&tags(&html)) {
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
        // Этап 4: письма Outlook, календарь, звук и видео, контейнеры, встроенные объекты.
        assert_eq!(kind_of(Some("Письмо"), Some("application/vnd.ms-outlook")), "message");
        assert_eq!(kind_of(Some("таблица.EMF"), None), "image");
        assert_eq!(kind_of(Some("WinMail.dat"), Some("application/octet-stream")), "tnef");
        assert_eq!(kind_of(Some("вложение"), Some("application/ms-tnef")), "tnef");
        assert_eq!(kind_of(Some("smime.p7m"), Some("application/pkcs7-mime; smime-type=enveloped-data")), "smime");
        assert_eq!(kind_of(Some("smime.p7m"), Some("multipart/signed")), "smime");
        assert_eq!(kind_of(Some("smime.p7s"), Some("application/pkcs7-signature")), "file", "подпись рядом с письмом — просто файл");
        assert_eq!(kind_of(Some("invite.ics"), Some("text/calendar; method=REQUEST")), "calendar");
        assert_eq!(kind_of(Some("Встреча.ICS"), Some("text/plain")), "calendar");
        assert_eq!(kind_of(Some("встреча.ics"), Some("application/pdf")), "file", "тип важнее имени");
        assert_eq!(kind_of(Some("голосовое.ogg"), Some("application/ogg")), "audio");
        assert_eq!(kind_of(Some("запись"), Some("audio/mpeg")), "audio");
        assert_eq!(kind_of(Some("ролик.MP4"), None), "video");
        assert_eq!(kind_of(Some("ролик.mp4"), Some("video/mp4")), "video");
        assert_eq!(kind_of(Some("Формула.wmf"), Some(aiowa_extract::OLE_PREVIEW_TYPE)), "ole");
        assert!(is_container("tnef") && is_container("smime") && !is_container("message") && is_letter("message") && is_letter("smime") && !is_letter("file"));
    }

    #[test]
    fn image_tags_and_attributes() {
        let html = concat!(
            r#"<p>текст <IMG width=10 alt="a > b" SRC="cid:One@x"> и <img src='data:image/png;base64,AAAA' />"#,
            r#"<!--[if gte vml 1]><img src="cid:в комментарии"><![endif]--><![if !vml]><img border=0 src=cid:two@x><![endif]>"#,
            r#"<image src="cid:не img"><img alt="без src"><imgx src="cid:тоже нет"> <img src = "http://x/y.png">"#
        );
        let sources = |html: &'static str| -> Vec<&'static str> { image_tags(&tags(html)).iter().map(|t| t.src).collect() };
        assert_eq!(sources(html), ["cid:One@x", "data:image/png;base64,AAAA", "cid:two@x", "http://x/y.png"]);
        let tag = image_tags(&tags(html)).into_iter().next().unwrap();
        assert_eq!(&html[tag.start..tag.end], r#"<IMG width=10 alt="a > b" SRC="cid:One@x">"#, "знак > в кавычках тег не обрывает");
        // Битая разметка не роняет разбор.
        assert!(sources("<img src=\"cid:x").is_empty());
        assert_eq!(sources("a < b <img = src=x> <img src>"), ["x", ""]);
        assert_eq!(attribute("<img data-src=\"нет\" src=да>", "src"), Some("да"));
        // Картинка, зашитая в текст, читается и из атрибута, куда сервер прячет адрес; ссылка наружу — нет.
        let blocked = r#"<img blockedImageSrc="data:image/png;base64,AAAA"><img blockedimagesrc="http://x/y.png" alt="a"><img src="" blockedimagesrc="data:image/gif;base64,BBBB">"#;
        assert_eq!(sources(blocked), ["data:image/png;base64,AAAA", "data:image/gif;base64,BBBB"]);
    }

    #[test]
    fn tags_are_scanned_with_names() {
        let html = "<P class=a>Текст <b>жирный</b><br/></p><STYLE>td > p { x: 1 } <img src=a></STYLE><o:p></o:p><!doctype html><?xml v?><script>if (a < b) { '<table>' }</SCRIPT><td colspan=2>";
        let names: Vec<String> = tags(html).iter().map(|t| format!("{}{}", if t.closing { "/" } else { "" }, t.name.to_ascii_lowercase())).collect();
        assert_eq!(names, ["p", "b", "/b", "br", "/p", "style", "/style", "o:p", "/o:p", "script", "/script", "td"], "внутри style и script тегов нет");
        let all = tags(html);
        let cell = all.last().unwrap();
        assert!(cell.opens("TD") && !cell.closes("td") && cell.attr("colspan") == Some("2") && cell.attr("rowspan").is_none());
        assert_eq!(&html[all[0].start..all[0].end], "<P class=a>");
        // Незакрытый style съедает остаток письма, а не роняет разбор.
        assert_eq!(tags("<style>p{}<p>текст").len(), 1);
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

    /// Живой подсчёт на копии настоящей базы: что разбор находит в письмах с загруженным текстом —
    /// таблицы, внешние картинки, облачные ссылки — и сколько на это уходит времени. Печатает
    /// только счётчики и номера писем-примеров; базу не меняет. `AIOWA_LIVE_DB` — копия `mail.db` в
    /// каталоге `live-copy`.
    #[test]
    #[ignore = "живая проверка на копии базы, запускается вручную"]
    fn live_copy_contents() {
        use crate::inline_tables::{leaf_tables, to_markdown, Layout};
        use std::collections::BTreeMap;
        use std::time::{Duration, Instant};
        let Some(db) = std::env::var("AIOWA_LIVE_DB").ok().filter(|v| !v.trim().is_empty()) else {
            eprintln!("нужна AIOWA_LIVE_DB");
            return;
        };
        assert!(db.replace('\\', "/").contains("/live-copy/"), "только копия базы в каталоге live-copy");
        let store = Store::open(&db).unwrap();
        let pks: Vec<i64> = store.debug_query("SELECT b.item_pk FROM bodies b JOIN items i ON i.item_pk = b.item_pk WHERE i.deleted = 0 AND b.unique_body IS NOT NULL ORDER BY b.item_pk").unwrap().iter().filter_map(|l| l.trim().parse().ok()).collect();
        let bucket = |n: usize, edges: &[usize]| edges.iter().find(|e| n <= **e).map_or_else(|| format!(">{}", edges[edges.len() - 1]), |e| format!("<={e}"));
        let (mut letters, mut with_tables, mut with_data, mut data_tables) = (0usize, 0usize, 0usize, 0usize);
        let mut layout: HashMap<Layout, usize> = HashMap::new();
        let (mut rows_of, mut columns_of, mut cell_of): (BTreeMap<String, usize>, BTreeMap<String, usize>, BTreeMap<String, usize>) = Default::default();
        let mut long_of: BTreeMap<String, usize> = BTreeMap::new();
        let mut examples: BTreeMap<&str, Vec<i64>> = BTreeMap::new();
        let mut example = |kind: &'static str, pk: i64| {
            let list = examples.entry(kind).or_default();
            if list.len() < 4 {
                list.push(pk);
            }
        };
        let (mut with_external, mut external, mut pixels, mut with_pixel, mut over_limit) = (0usize, 0usize, 0usize, 0usize, 0usize);
        let (mut with_cloud, mut cloud_named) = (0usize, 0usize);
        let mut services: BTreeMap<&str, usize> = BTreeMap::new();
        let (mut spent, mut slowest, mut largest) = (Duration::ZERO, Duration::ZERO, 0usize);
        for pk in pks {
            let Some(body) = store.message_body(pk).unwrap() else { continue };
            let Some(html) = body.unique.filter(|_| body.body_type == aiowa_core::BodyType::Html) else { continue };
            letters += 1;
            largest = largest.max(html.len());
            let started = Instant::now();
            let visible = strip_hidden_html(&html);
            let leaves = leaf_tables(&visible);
            let text = aiowa_store::text::html_to_text(&to_markdown(&visible));
            let (images, images_total) = inline_links::external_images(&html);
            let (links, _) = inline_links::cloud_links(&visible, &text);
            let took = started.elapsed();
            spent += took;
            slowest = slowest.max(took);
            with_tables += usize::from(!leaves.is_empty());
            let mut data_here = 0;
            for leaf in &leaves {
                if let (Err(Layout::LongCell), Some(shape)) = (&leaf.lines, leaf.shape) {
                    let share = shape.long * 100 / shape.filled.max(1);
                    *long_of.entry(format!("строк {}, столбцов {}, длинных {}, доля {}", bucket(shape.rows, &[2, 5, 20, 100]), bucket(shape.columns, &[2, 4, 8, 20]), bucket(shape.long, &[1, 2, 5, 20]), bucket(share, &[5, 10, 25, 50]))).or_default() += 1;
                }
                match &leaf.lines {
                    Ok(lines) => {
                        data_here += 1;
                        let columns = lines.iter().find(|l| l.starts_with("| ---")).map_or(0, |l| l.matches("---").count());
                        let rows = lines.iter().filter(|l| l.starts_with("| ")).count().saturating_sub(1);
                        let widest = lines.iter().flat_map(|l| l.split(" | ")).map(|c| c.chars().count()).max().unwrap_or(0);
                        *rows_of.entry(bucket(rows, &[2, 5, 20, 100])).or_default() += 1;
                        *columns_of.entry(bucket(columns, &[2, 4, 8, 20])).or_default() += 1;
                        *cell_of.entry(bucket(widest, &[30, 100, 200, 300])).or_default() += 1;
                    }
                    Err(why) => *layout.entry(*why).or_default() += 1,
                }
            }
            data_tables += data_here;
            with_data += usize::from(data_here > 0);
            if data_here > 0 {
                example(if leaves.iter().any(|l| l.lines.is_ok() && l.shape.is_some_and(|s| s.long > 0)) { "таблица с длинной ячейкой" } else { "таблица" }, pk);
            }
            if images_total > images.len() {
                example("картинок больше предела", pk);
            } else if images.iter().any(|i| i.pixel) {
                example("маяк", pk);
            }
            if !links.is_empty() {
                example("облачная ссылка", pk);
            }
            with_external += usize::from(images_total > 0);
            external += images_total;
            over_limit += usize::from(images_total > images.len());
            let tiny = images.iter().filter(|i| i.pixel).count();
            pixels += tiny;
            with_pixel += usize::from(tiny > 0);
            with_cloud += usize::from(!links.is_empty());
            for link in &links {
                *services.entry(link.service).or_default() += 1;
                cloud_named += usize::from(link.name.is_some());
            }
        }
        println!("писем с текстом HTML: {letters}; самое большое тело, байт: {largest}");
        println!("таблицы: писем с таблицами без вложенных {with_tables}; писем с таблицей данных {with_data}, таблиц данных {data_tables}");
        println!("  остались текстом (вёрстка): {:?}", layout.iter().collect::<BTreeMap<_, _>>().into_iter().map(|(k, v)| format!("{k:?}={v}")).collect::<Vec<_>>());
        println!("  строк в таблице данных: {rows_of:?}; столбцов: {columns_of:?}; самая длинная ячейка, знаков: {cell_of:?}");
        for (form, count) in &long_of {
            println!("  длинная ячейка: {form} — {count}");
        }
        println!("внешние картинки: писем {with_external}, адресов {external}; писем с маяком {with_pixel}, маяков {pixels}; писем, где адресов больше предела списка: {over_limit}");
        println!("облачные ссылки: писем {with_cloud}; по сервисам {services:?}; с названием {cloud_named}");
        println!("письма-примеры: {examples:?}");
        // Номера бесед этих писем — для проверки `get_conversation`.
        let listed = examples.values().flatten().map(i64::to_string).collect::<Vec<_>>().join(",");
        let pairs: Vec<String> = store.debug_query(&format!("SELECT item_pk, conversation_pk FROM items WHERE item_pk IN ({listed}) ORDER BY item_pk")).unwrap().iter().skip(1).map(|l| l.trim().replace('\t', ":")).collect();
        println!("письмо:беседа — {}", pairs.join(","));
        println!("время разбора: всего {} мс, самое долгое письмо {} мс", spent.as_millis(), slowest.as_millis());
    }
}
