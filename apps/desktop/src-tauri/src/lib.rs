//! AIOWA desktop: команды Tauri поверх локальной базы. Чтение из SQLite, синхронизация
//! с сервером по кнопке и по таймеру (`sync.rs`): один транспорт OWA на процесс, logoff при выходе.
//! Тело письма и вложения, которых ещё нет локально, догружаются по требованию (`ondemand.rs`).
//!
//! HTML писем очищается ammonia на стороне Rust и показывается во фрейме с sandbox и CSP;
//! удалённые картинки и внешние ресурсы не загружаются. Инлайновые картинки (`src="cid:…"`)
//! подставляются из кэша вложений как `data:`-URI прямо при очистке.
//!
//! Тёмные тона писем (`mail_dark.rs`): после очистки цвета письма заменяются переменными CSS с
//! исходным цветом про запас, тёмная палитра к ним идёт в окно рядом с телом (`dark_colors`), а с
//! ней метка имён переменных (`dark_tag`), своя на каждую сборку письма.
//!
//! Новое письмо, ответ, ответ всем и пересылка — команды композера (`compose.rs`): черновик на
//! сервере, вложения, отправка через тот же транспорт процесса. Автосохранение, открытие и
//! удаление черновиков — там же.
//!
//! Предпросмотр вложений (`preview.rs`): протокол `aiowa-att` отдаёт окну файлы из кэша вложений
//! (картинки, PDF, текст), команда `attachment_preview_url` при необходимости скачивает файл.
//!
//! Календарь (`calendar.rs`): события окна и подробности события из кэша в базе; сервер —
//! когда кэш не покрывает окно, устарел или окно просит обновить.
//!
//! Канал мгновенных уведомлений (`notify.rs`): после первой удачной синхронизации фоновая задача
//! держит поток `PendingNotificationRequest` и по событиям сервера синхронизирует папки, показывает
//! тосты о новых письмах и ведёт счётчик непрочитанных в заголовке окна.
//!
//! Запись в календарь и приглашения (`calendar_write.rs`): создание, правка и удаление события,
//! ответ на приглашение по событию и по письму, сведения о письме-приглашении. Напоминания
//! (`reminders.rs`): планировщик раз в 30 с смотрит кэш событий, шлёт окну событие `reminder`
//! и тост; «закрыть» и «отложить» хранятся в базе.
//!
//! Справочник организации (`directory.rs`): поиск адресатов (кэш справочника в базе, затем
//! `FindPeople` на сервере с кэшем запросов на 10 минут), карточка контакта (`ResolveNames` с
//! полными данными и счётчики переписки по базе) и участники списка рассылки (`ExpandDL`).
//!
//! Учётная запись при старте (`config.rs`): переменные `AIOWA_HOST`/`AIOWA_USER` (режим
//! разработки) → `%APPDATA%\AIOWA\config.json` → режим первого запуска. В нём нет базы и
//! состояний почты: управляется только `SetupState` и состояния без базы, окно показывает мастер
//! (`setup.rs`), команды почты отвечают ошибкой invoke «state not managed». Мастер пишет конфиг и
//! перезапускает процесс — тот поднимается в режиме почты. База учётной записи не открылась —
//! тоже мастер, с текстом ошибки (`app_mode().boot_error`), а не падение на каждом старте.
//! Настройки окна (`settings.rs`) лежат в `sync_state` базы.
//!
//! Обновление приложения (`updates.rs`): проверка `latest.json` релиза GitHub, загрузка установщика
//! с проверкой подписи ключом обновлений и установка. Перед запуском установщика — те же шаги
//! выхода, что в `RunEvent::Exit` (`MailServices::shutdown`): установщик закрывает процесс сам.
//! Одна база на ящик (`mailbox.rs`): после входа ящик сверяется с базой по `MailboxGuid`, мастер
//! находит базу ящика при любой форме логина. Все базы на диске, их размер и удаление лишних —
//! вкладка «Данные» (`data.rs`).

use aiowa_core::{AccountId, BodyType};
use aiowa_store::ui::{ConversationCursor, MessageHead};
use aiowa_store::{AttachmentRow, Store};
use base64::Engine as _;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use tauri::{Emitter, Manager, State};
use tauri_plugin_notification::NotificationExt;
use tracing::{error, info, warn};

mod advice;
mod agent;
mod agent_window;
mod ai;
mod child_windows;
mod calendar;
mod calendar_write;
mod compose;
mod config;
mod data;
mod embedded;
mod directory;
mod external_images;
mod folders;
mod live;
mod folder_view;
mod inline;
mod inline_links;
mod inline_tables;
mod logging;
mod mailbox;
mod mail_dark;
mod navigation;
mod nested;
mod mcp;
mod export;
mod mcp_tools;
mod pages;
mod attlist_queue;
mod ocr_queue;
mod notify;
mod ondemand;
mod org;
mod people;
mod preview;
mod reminders;
mod search;
mod settings;
mod setup;
mod smime_key;
mod staged;
mod storage;
mod sync;
mod updates;
mod window_chrome;
mod write;

/// Лимит одной инлайновой картинки: больше не скачиваем и не подставляем.
pub(crate) const INLINE_IMAGE_MAX_BYTES: u64 = 8 * 1024 * 1024;
/// Лимит суммарных подстановок `data:` в одно письмо.
pub(crate) const INLINE_TOTAL_MAX_BYTES: u64 = 16 * 1024 * 1024;

struct AppState {
    store: Arc<Store>,
    account: AccountId,
    host: String,
    user: String,
}

type CmdResult<T> = std::result::Result<T, String>;

/// Нормализованный Content-ID → `data:`-URI картинки из кэша.
type InlineMap = HashMap<String, String>;

fn err<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

/// Закрытие окна при несохранённом письме. Пока окно держит флаг (`window_close_guard`: в его
/// композере есть правки или идёт отправка), крестик и Alt+F4 окно не закрывают, а шлют ему событие
/// `close-requested`; окно спрашивает пользователя и закрывает через `window_close_confirmed`.
/// Без флага окно закрывается как обычно — если фронтенд не поднялся, окно не «залипает». Флаг у
/// каждого окна свой (главное, окно письма и окно черновика, п. 32): главное окно, закрываясь,
/// сначала отправляет вопрос окну с несохранённым письмом (`on_window_event`).
#[derive(Default)]
struct CloseState {
    guarded: std::sync::Mutex<HashSet<String>>,
}

impl CloseState {
    fn guarded(&self) -> std::sync::MutexGuard<'_, HashSet<String>> {
        self.guarded.lock().unwrap_or_else(|p| p.into_inner())
    }
}

#[tauri::command]
fn window_close_guard(enabled: bool, window: tauri::WebviewWindow, st: State<'_, CloseState>) {
    let label = window.label().to_string();
    if enabled {
        st.guarded().insert(label);
    } else {
        st.guarded().remove(&label);
    }
}

/// Пользователь подтвердил закрытие: снять флаг и закрыть окно (через обычный `CloseRequested`,
/// чтобы у главного окна сработал `RunEvent::Exit` с logoff).
#[tauri::command]
fn window_close_confirmed(window: tauri::WebviewWindow, st: State<'_, CloseState>) -> CmdResult<()> {
    st.guarded().remove(window.label());
    window.close().map_err(err)
}

/// Текущее время в миллисекундах эпохи.
pub(crate) fn now_ms() -> i64 {
    Timestamp::now().as_millisecond()
}

fn ms(t: Option<Timestamp>) -> Option<i64> {
    t.map(|t| t.as_millisecond())
}

#[derive(Serialize)]
struct AccountDto {
    host: String,
    user: String,
    db_path: String,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct FolderDto {
    folder_pk: i64,
    parent_pk: Option<i64>,
    name: String,
    distinguished: Option<String>,
    total: i64,
    unread: i64,
    is_mail: bool,
}

/// DTO папок из строк базы: родитель ищется по идентификатору сервера среди тех же строк
/// (корень ящика `msgfolderroot` в базе не хранится, поэтому у папок верхнего уровня `parent_pk = None`).
pub(crate) fn folder_dtos(list: &[(i64, aiowa_core::Folder)]) -> Vec<FolderDto> {
    let by_server: HashMap<&str, i64> = list.iter().map(|(pk, f)| (f.id.id.as_str(), *pk)).collect();
    list.iter()
        .map(|(pk, f)| FolderDto {
            folder_pk: *pk,
            parent_pk: f.parent_id.as_ref().and_then(|p| by_server.get(p.id.as_str()).copied()),
            name: f.display_name.clone(),
            distinguished: f.distinguished.clone(),
            total: f.total_count,
            unread: f.unread_count,
            is_mail: f.is_mail(),
        })
        .collect()
}

#[derive(Serialize)]
struct ConversationDto {
    conversation_pk: i64,
    topic: Option<String>,
    participants: Vec<String>,
    item_count: i64,
    unread_count: i64,
    total_count: i64,
    /// Время самого свежего элемента беседы в папке, мс, и курсор следующей страницы; 0 — у элементов
    /// беседы нет дат (контакты, заметки): окно такую дату не показывает, но листает дальше по числу.
    last_received_ms: i64,
    has_attachments: bool,
    /// В беседе (в любой папке) есть письмо с флагом «к исполнению».
    has_flagged: bool,
    /// Начало текста самого свежего письма беседы в этой папке (третья строка списка).
    preview: Option<String>,
    /// Последнее действие с самым свежим письмом беседы в папке: 102 ответ, 103 ответ всем, 104 пересылка.
    last_verb: Option<i64>,
    /// Вид самого свежего элемента беседы в папке: mail, draft, contact, appointment, task, note, other.
    kind: &'static str,
}

#[derive(Serialize)]
struct RecipientDto {
    kind: i64,
    name: Option<String>,
    email: Option<String>,
}

/// Участник без вида получателя: адрес `Reply-To` письма.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct ParticipantDto {
    pub(crate) name: Option<String>,
    pub(crate) email: Option<String>,
}

/// Получатель исходящего письма (композер): без вида, адрес обязателен. В обе стороны — в
/// заготовке `compose_context` и в запросе `compose_send`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ComposeRecipientDto {
    pub(crate) name: Option<String>,
    pub(crate) email: String,
}

#[derive(Serialize)]
pub(crate) struct AttachmentDto {
    attachment_pk: i64,
    name: Option<String>,
    content_type: Option<String>,
    size: Option<i64>,
    is_inline: bool,
    /// Файл вложения есть в кэше на диске (открытие и сохранение не потребуют сети).
    cached: bool,
    content_id: Option<String>,
}

#[derive(Serialize)]
pub(crate) struct MessageDto {
    item_pk: i64,
    folder_pk: i64,
    folder_name: Option<String>,
    subject: Option<String>,
    from_name: Option<String>,
    from_email: Option<String>,
    display_to: Option<String>,
    received_ms: Option<i64>,
    sent_ms: Option<i64>,
    is_read: bool,
    /// Флаг «к исполнению» поставлен.
    is_flagged: bool,
    is_draft: bool,
    has_attachments: bool,
    importance: Option<String>,
    preview: Option<String>,
    /// Последнее действие с письмом (102 ответ, 103 ответ всем, 104 пересылка) и когда (мс UTC).
    last_verb: Option<i64>,
    last_verb_ms: Option<i64>,
    body_state: i64,
    /// Очищенный HTML тела без цитируемой истории; `None`, если тело не загружено. Цвета письма в
    /// нём — `var(--aiowa-<метка>-dN, исходный)` (`mail_dark.rs`): только для показа и печати, на
    /// сервер такой HTML не уходит.
    body_html: Option<String>,
    /// Тёмная палитра к переменным `body_html` (N-й цвет — `--aiowa-<метка>-dN`); `None` без тела.
    dark_colors: Option<Vec<String>>,
    /// Метка имён переменных `body_html`: 16 шестнадцатеричных цифр, новая на каждую сборку письма,
    /// чтобы письмо не могло объявить переменную палитры само; `None` без тела.
    dark_tag: Option<String>,
    body_is_text: bool,
    is_truncated: bool,
    recipients: Vec<RecipientDto>,
    attachments: Vec<AttachmentDto>,
    /// Класс элемента Exchange (`IPM.Note`, приглашение `IPM.Schedule.Meeting.Request`, отмена
    /// `…Canceled`, ответ участника `…Resp.Pos`/`Neg`/`Tent`): по нему окно узнаёт письмо о встрече.
    item_class: Option<String>,
    /// Адреса `Reply-To`, если заголовок есть и отличается от отправителя: ответ уходит сюда, а
    /// карточка показывает «Ответ на: …». Пусто, если заголовка нет или он совпадает с `From`.
    pub(crate) reply_to: Vec<ParticipantDto>,
}

/// Ключ состояния письма для `conversation_key`: по нему окно решает, перечитывать ли беседу.
#[derive(Serialize)]
struct MessageKeyDto {
    item_pk: i64,
    body_state: i64,
    is_read: bool,
    /// Вложений с файлом в кэше по базе (без проверки диска).
    cached: i64,
    is_flagged: bool,
}

/// Ключ сопоставления `src="cid:…"` с `Content-ID` вложения: без схемы `cid:`, URL-декодирован,
/// без угловых скобок и пробелов по краям, в нижнем регистре. На нашем сервере Content-ID приходит
/// без скобок (`image001.jpg@01DD5D86.89427E20`), а в теле стоит `src="cid:image001.jpg@…"`,
/// но у других отправителей бывают `<…>` и кодирование.
pub(crate) fn normalize_cid(raw: &str) -> String {
    let s = raw.trim();
    let s = if s.get(..4).is_some_and(|p| p.eq_ignore_ascii_case("cid:")) { &s[4..] } else { s };
    let decoded = percent_encoding::percent_decode_str(s).decode_utf8_lossy();
    decoded.trim().trim_start_matches('<').trim_end_matches('>').trim().to_lowercase()
}

/// MIME-тип картинки для `data:`-URI: из записи вложения, а если он неизвестен — по сигнатуре файла.
/// Не картинка → `None` (в тело письма подставляются только изображения).
pub(crate) fn image_mime(content_type: Option<&str>, bytes: &[u8]) -> Option<String> {
    if let Some(ct) = content_type {
        let ct = ct.split(';').next().unwrap_or(ct).trim().to_ascii_lowercase();
        if ct.starts_with("image/") {
            return Some(ct);
        }
        return None;
    }
    let sniffed = if bytes.starts_with(b"\x89PNG") {
        "image/png"
    } else if bytes.starts_with(b"\xFF\xD8\xFF") {
        "image/jpeg"
    } else if bytes.starts_with(b"GIF8") {
        "image/gif"
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        "image/webp"
    } else if bytes.starts_with(b"BM") {
        "image/bmp"
    } else {
        return None;
    };
    Some(sniffed.to_string())
}

/// Content-ID, на которые ссылается HTML (`src="cid:…"`, `url(cid:…)`), в нормализованном виде.
/// Нужно, чтобы не читать и не кодировать картинки, которых в показываемом тексте нет: у ответов
/// Outlook картинки цитируемой истории перевложены в каждое письмо, а в UniqueBody их нет.
pub(crate) fn referenced_cids(html: &str) -> HashSet<String> {
    let mut out = HashSet::new();
    // Только ASCII приводится к нижнему регистру, поэтому байтовые смещения совпадают с исходником.
    let lower = html.to_ascii_lowercase();
    let mut from = 0;
    while let Some(pos) = lower[from..].find("cid:") {
        let start = from + pos + 4;
        let rest = &html[start..];
        let end = rest.find(|c: char| matches!(c, '"' | '\'' | ')' | '>' | '<') || c.is_whitespace()).unwrap_or(rest.len());
        let key = normalize_cid(&rest[..end]);
        if !key.is_empty() {
            out.insert(key);
        }
        from = start + end;
    }
    out
}

/// Вложения письма для показа: `cached` проверяется по диску (исчезнувший файл забывается в базе),
/// а инлайновые картинки из кэша, на которые ссылается тело (`wanted`), собираются в карту для
/// подстановки вместо `cid:`. `wanted = None` — тела в HTML нет, подставлять некуда. Сети нет.
pub(crate) fn prepare_attachments(store: &Store, item_pk: i64, wanted: Option<&HashSet<String>>) -> CmdResult<(Vec<AttachmentRow>, InlineMap)> {
    let mut rows = store.attachments_of_item(item_pk).map_err(err)?;
    let mut map = InlineMap::new();
    let mut total: u64 = 0;
    for a in rows.iter_mut() {
        let Some(path) = a.local_path.clone() else { continue };
        if !path.is_file() {
            a.local_path = None;
            if let Err(e) = store.forget_attachment_file(a.attachment_pk) {
                warn!(attachment_pk = a.attachment_pk, error = %e, "не удалось забыть исчезнувший файл кэша");
            }
            continue;
        }
        let Some(wanted) = wanted else { continue };
        if !a.is_inline {
            continue;
        }
        let Some(cid) = a.content_id.as_deref() else { continue };
        let key = normalize_cid(cid);
        if key.is_empty() || !wanted.contains(&key) || map.contains_key(&key) {
            continue;
        }
        let len = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(u64::MAX);
        if len > INLINE_IMAGE_MAX_BYTES || total.saturating_add(len) > INLINE_TOTAL_MAX_BYTES {
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else { continue };
        let Some(mime) = image_mime(a.content_type.as_deref(), &bytes) else { continue };
        total += bytes.len() as u64;
        map.insert(key, format!("data:{mime};base64,{}", base64::engine::general_purpose::STANDARD.encode(&bytes)));
    }
    Ok((rows, map))
}

/// Очистка HTML письма. Инлайновые стили разрешены: без них деловая почта нечитаема,
/// а внешние ресурсы из CSS всё равно блокирует CSP фрейма. `src="cid:…"` у картинок
/// заменяется на `data:` из карты; несопоставленные `cid:` теряют атрибут `src`.
pub(crate) fn sanitize_html(html: &str, inline: &Arc<InlineMap>) -> String {
    clean_html(html, Some(inline.clone()))
}

/// Очистка HTML, который уходит на сервер (тело письма, цитата, черновик для редактора): та же
/// ammonia, но `src="cid:…"` остаётся как есть — это ссылки на инлайновые вложения письма на
/// сервере, и подмена на `data:` (или потеря `src`) сломала бы картинки у адресата.
pub(crate) fn sanitize_keep_cid(html: &str) -> String {
    clean_html(html, None)
}

/// `inline = None` — `cid:` не подставляются и не снимаются.
fn clean_html(html: &str, inline: Option<Arc<InlineMap>>) -> String {
    let mut b = ammonia::Builder::default();
    b.add_generic_attributes(["style", "width", "height", "align", "valign", "bgcolor", "border", "cellpadding", "cellspacing", "color", "face", "size"])
        .add_tags(["font", "center", "u", "s", "strike", "tt", "big", "small", "caption", "colgroup", "col", "thead", "tbody", "tfoot", "span", "div", "img", "table", "tr", "td", "th", "hr"])
        .link_rel(Some("noopener noreferrer"))
        .url_schemes(["http", "https", "mailto", "cid", "data"].into_iter().collect());
    b.attribute_filter(move |element, attribute, value| {
        let is_cid = value.trim_start().get(..4).is_some_and(|p| p.eq_ignore_ascii_case("cid:"));
        if element == "img"
            && attribute == "src"
            && is_cid
            && let Some(map) = &inline
        {
            return map.get(&normalize_cid(value)).map(|uri| Cow::Owned(uri.clone()));
        }
        Some(Cow::Borrowed(value))
    });
    b.clean(html).to_string()
}

fn text_to_html(text: &str) -> String {
    let escaped = text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    format!("<pre style=\"white-space:pre-wrap;font:inherit;margin:0\">{escaped}</pre>")
}

/// Собирает DTO письма из заголовка, тела и вложений (без сети). Читает файлы кэша и кодирует
/// картинки, поэтому вызывается из блокирующего потока, не из обработчика IPC.
pub(crate) fn build_message(store: &Store, h: MessageHead) -> CmdResult<MessageDto> {
    let body = store.message_body(h.item_pk).map_err(err)?;
    let wanted = match &body {
        Some(b) if b.body_type == BodyType::Html => b.unique.as_deref().or(b.full.as_deref()).map(referenced_cids),
        _ => None,
    };
    let (attachments, inline) = prepare_attachments(store, h.item_pk, wanted.as_ref())?;
    let inline = Arc::new(inline);
    let (body_html, body_is_text, is_truncated) = match body {
        Some(b) => {
            let raw = b.unique.or(b.full);
            match (raw, b.body_type) {
                (Some(html), BodyType::Html) => (Some(sanitize_html(&html, &inline)), false, b.is_truncated),
                (Some(text), BodyType::Text) => (Some(text_to_html(&text)), true, b.is_truncated),
                (None, _) => (b.text.as_deref().map(text_to_html), true, b.is_truncated),
            }
        }
        None => (None, false, false),
    };
    // Тёмные тона: цвета письма — переменными, палитра и метка их имён отдельно (одна копия тела
    // на оба режима).
    let (body_html, dark_colors, dark_tag) = match body_html.map(|h| mail_dark::darken(&h)) {
        Some(d) => (Some(d.html), Some(d.colors), Some(d.tag)),
        None => (None, None, None),
    };
    let recipients = store.recipients(h.item_pk).map_err(err)?.into_iter().map(|r| RecipientDto { kind: r.kind, name: r.name, email: r.email }).collect();
    let attachments = attachments
        .into_iter()
        .map(|a| AttachmentDto { attachment_pk: a.attachment_pk, name: a.name, content_type: a.content_type, size: a.size, is_inline: a.is_inline, cached: a.local_path.is_some(), content_id: a.content_id })
        .collect();
    let reply_to = effective_reply_to(h.from_name.as_deref(), h.from_email.as_deref(), &h.reply_to);
    Ok(MessageDto {
        item_pk: h.item_pk,
        folder_pk: h.folder_pk,
        folder_name: h.folder_name,
        subject: h.subject,
        from_name: h.from_name,
        from_email: h.from_email,
        display_to: h.display_to,
        received_ms: ms(h.received_at),
        sent_ms: ms(h.sent_at),
        is_read: h.is_read,
        is_flagged: h.is_flagged,
        is_draft: h.is_draft,
        has_attachments: h.has_attachments,
        importance: h.importance,
        preview: h.preview,
        body_state: h.body_state,
        body_html,
        dark_colors,
        dark_tag,
        body_is_text,
        is_truncated,
        recipients,
        attachments,
        item_class: h.item_class,
        reply_to,
        last_verb: h.last_verb,
        last_verb_ms: ms(h.last_verb_at),
    })
}

/// Адреса `Reply-To` для показа и ответа: только если заголовок есть и хотя бы один адрес в нём
/// отличается от отправителя (`aiowa_core::effective_reply_to`); иначе пусто — отвечать отправителю.
pub(crate) fn effective_reply_to(from_name: Option<&str>, from_email: Option<&str>, reply_to: &[aiowa_core::Participant]) -> Vec<ParticipantDto> {
    let from = from_email.map(|e| aiowa_core::Participant { name: from_name.map(String::from), email: Some(e.to_string()), routing_type: None });
    aiowa_core::effective_reply_to(from.as_ref(), reply_to).into_iter().map(|p| ParticipantDto { name: p.name, email: p.email }).collect()
}

#[tauri::command]
fn account_info(state: State<'_, AppState>) -> AccountDto {
    AccountDto { host: state.host.clone(), user: state.user.clone(), db_path: state.store.path().display().to_string() }
}

// Дерево, список, ключ беседы и поиск окно читает и во время синхронизации (живое окно): не в главном
// потоке, иначе ожидание базы, пока движок пишет пачку, замораживало бы окно.
#[tauri::command(async)]
fn folders(state: State<'_, AppState>) -> CmdResult<Vec<FolderDto>> {
    let list = state.store.list_folders(state.account).map_err(err)?;
    Ok(folder_dtos(&list))
}

#[tauri::command(async)]
fn conversations(state: State<'_, AppState>, folder_pk: i64, after_ms: Option<i64>, after_pk: Option<i64>, limit: Option<usize>) -> CmdResult<Vec<ConversationDto>> {
    let cursor = match (after_ms, after_pk) {
        (Some(last_received_at), Some(conversation_pk)) => Some(ConversationCursor { last_received_at, conversation_pk }),
        _ => None,
    };
    // Свои адреса — чтобы строка «Входящих» называла собеседников, а не владельца ящика (п. 49).
    let own = compose::own_addresses_of(&state.store, state.account, &state.user).unwrap_or_default();
    let rows = state.store.conversations_page_for(state.account, folder_pk, cursor, limit.unwrap_or(100).clamp(1, 500), &own).map_err(err)?;
    Ok(rows
        .into_iter()
        .map(|r| ConversationDto {
            conversation_pk: r.conversation_pk,
            topic: r.topic,
            participants: r.participants,
            item_count: r.item_count,
            unread_count: r.unread_count,
            total_count: r.total_count,
            last_received_ms: r.order_ms,
            has_attachments: r.has_attachments,
            has_flagged: r.has_flagged,
            preview: r.preview,
            last_verb: r.last_verb,
            kind: r.kind.as_str(),
        })
        .collect())
}

/// Письма беседы из локальной базы, без сети: тела, которых нет, приходят с `body_html = null`
/// и догружаются командой `message_fetch`; инлайновые картинки подставляются только из кэша.
/// Чтение файлов кэша и base64 идут в блокирующем потоке: синхронная команда выполнялась бы
/// в потоке окна и замораживала бы его на длинных беседах с картинками.
#[tauri::command]
async fn conversation(state: State<'_, AppState>, conversation_pk: i64) -> CmdResult<Vec<MessageDto>> {
    let store = state.store.clone();
    let account = state.account;
    tauri::async_runtime::spawn_blocking(move || {
        let heads = store.conversation_messages(account, conversation_pk).map_err(err)?;
        heads.into_iter().map(|h| build_message(&store, h)).collect::<CmdResult<Vec<_>>>()
    })
    .await
    .map_err(err)?
}

/// Дешёвый ключ беседы (один запрос без тел и файлов): окно сравнивает его с открытой беседой
/// после синхронизации и перечитывает письма только при реальных изменениях.
#[tauri::command(async)]
fn conversation_key(state: State<'_, AppState>, conversation_pk: i64) -> CmdResult<Vec<MessageKeyDto>> {
    let keys = state.store.conversation_keys(state.account, conversation_pk).map_err(err)?;
    Ok(keys.into_iter().map(|k| MessageKeyDto { item_pk: k.item_pk, body_state: k.body_state, is_read: k.is_read, cached: k.cached, is_flagged: k.is_flagged }).collect())
}

/// Состояния почты, которым нужна база: есть только в режиме почты.
struct MailParts {
    state: AppState,
    sync: Arc<sync::SyncState>,
    notify: Arc<notify::NotifyState>,
    reminders: Arc<reminders::RemindersState>,
    ai: ai::AiState,
}

/// Фоновые службы почты для запуска в `setup` и остановки при выходе.
#[derive(Clone)]
struct MailServices {
    sync: Arc<sync::SyncState>,
    notify: Arc<notify::NotifyState>,
    reminders: Arc<reminders::RemindersState>,
}

impl MailServices {
    /// Штатный выход служб почты. Сессия на сервере одна на процесс: закрыть канал уведомлений,
    /// отправить на сервер отложенные действия (окно отмены ещё не истекло), остановить
    /// синхронизацию и выйти из сессии, иначе сервер накапливает сессии до MapiExceptionSessionLimit.
    /// Блокирует: вызывается с главного потока (`RunEvent::Exit`) или из блокирующего потока перед
    /// запуском установщика обновления (`updates.rs`), который закрывает процесс без `RunEvent::Exit`.
    /// Повторный вызов ничего не делает: каждая служба уже остановлена.
    ///
    /// Правило: новые шаги выхода добавлять только сюда, а не в обработчик `RunEvent::Exit` и не
    /// в `updates.rs`. Иначе при установке обновления они молча пропустятся: процесс там
    /// завершается без `RunEvent::Exit`, и выполняется только этот метод.
    fn shutdown(&self, app: &tauri::AppHandle) {
        self.reminders.shutdown();
        self.notify.shutdown();
        // Ходы агента останавливаются до выхода с сервера: новых запросов они уже не начнут.
        if let Some(agent) = app.try_state::<Arc<agent_window::AgentService>>() {
            agent_window::shutdown(&agent);
        }
        staged::commit_all_blocking(app);
        self.sync.shutdown();
    }
}

/// Открывает базу учётной записи и строит состояния почты. Блок мастера (`initial`) применяется
/// к базе здесь, до первого чтения настроек. Ошибка — текст для окна: процесс не падает, а
/// стартует мастером с этим текстом (иначе негодный путь в конфиге ронял бы каждый запуск).
fn open_mail(boot: &config::MailBoot, config_dir: &Path) -> Result<MailParts, String> {
    let store = Arc::new(Store::open(&boot.db_path).map_err(|e| format!("Не удалось открыть локальную базу {}: {e}", boot.db_path.display()))?);
    // Логин в базе мог быть записан в другой форме того же ящика (`sokolov@northwind` вместо `sokolov`).
    let account = store.resolve_account(&boot.host, &boot.user).map_err(|e| format!("Не удалось прочитать учётную запись в базе {}: {e}", boot.db_path.display()))?;
    if let Some(initial) = boot.initial {
        settings::apply_initial(&store, account, config_dir, initial);
    }
    let sync = Arc::new(sync::SyncState::new(store.clone(), account, boot.host.clone(), boot.user.clone()));
    let notify = Arc::new(notify::NotifyState::new(store.clone(), account, sync.clone()));
    let reminders = Arc::new(reminders::RemindersState::new(store.clone(), account));
    let ai = ai::AiState::new(store.clone(), account)?;
    index_previews_in_background(store.clone());
    Ok(MailParts { state: AppState { store, account, host: boot.host.clone(), user: boot.user.clone() }, sync, notify, reminders, ai })
}

/// Доиндексация начала текста писем после обновления до схемы 15 (`Store::index_previews`): в
/// фоне, короткими пачками с паузами, чтобы окно и синхронизация не ждали базу. Прерванная
/// закрытием программы продолжится со следующего запуска; когда всё сделано — один пустой запрос.
fn index_previews_in_background(store: Arc<Store>) {
    const BATCH: usize = 200;
    let spawned = std::thread::Builder::new().name("index-previews".into()).spawn(move || {
        // Сначала — запуск окна и первая синхронизация.
        std::thread::sleep(std::time::Duration::from_secs(5));
        let started = std::time::Instant::now();
        let mut total = 0usize;
        loop {
            match store.index_previews(BATCH) {
                Ok(0) => break,
                Ok(n) => total += n,
                Err(e) => {
                    warn!(error = %e, done = total, "доиндексация начала текста писем остановлена");
                    return;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(30));
        }
        if total > 0 {
            info!(items = total, elapsed_s = started.elapsed().as_secs_f32(), "начало текста писем доиндексировано для поиска");
        }
    });
    if let Err(e) = spawned {
        warn!(error = %e, "поток доиндексации начала текста писем не запущен");
    }
}

/// Выключает браузерные клавиши WebView2 в главном окне (`AreBrowserAcceleratorKeysEnabled`):
/// F5 и Ctrl+R (перезагрузка), Ctrl+F и F3 (поиск по странице), Ctrl+P (печать окна), F12 и
/// Ctrl+Shift+C (DevTools). Обработчики окна гасят F5 и Ctrl+R сами, но пока фокус внутри
/// PDF-предпросмотра (рамка с чужого источника `aiowa-att.localhost`), их keydown окно не видит, и
/// браузер перезагружал бы окно вместе с набранным письмом.
///
/// Клавиши страницы это не отнимает. По документации WebView2 настройка выключает действия
/// браузера по клавишам, а не сами события: правка и перемещение по тексту (Ctrl+C/V/X/A/Z,
/// Home/End) остаются, событие хоста `AcceleratorKeyPressed` приходит для всех клавиш. Действие
/// браузера выполняется после страницы, если та не сделала `preventDefault` (так окно и сейчас
/// гасит F5 и Ctrl+R из JS); без него keydown приходит в JS как прежде. Поэтому Ctrl+R «ответить»,
/// Ctrl+P «печать письма» (`window.print()` печатной рамки, а не клавиша браузера), Ctrl+K и
/// Ctrl+N работают. Масштаб Ctrl+плюс/минус выключен и без этого (`zoomHotkeysEnabled` = false).
///
/// Вызывается из `setup` сразу после создания окна, в том же проходе главного потока: хост ещё не
/// получил `NavigationStarting` первой загрузки, а изменения настроек до этого события WebView2
/// применяет к этой же загрузке (после — только со следующей). В старых сборках WebView2 без
/// `ICoreWebView2Settings3` интерфейса нет; это и любая другая ошибка уходят в журнал, окно
/// работает с клавишами браузера.
#[cfg(windows)]
fn disable_browser_accelerator_keys(app: &tauri::AppHandle) {
    use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2Settings3;
    use windows::core::Interface as _;

    let Some(window) = app.get_webview_window("main") else {
        warn!("главного окна нет: браузерные клавиши WebView2 не выключены");
        return;
    };
    // Замыкание выполняется в главном потоке, где живёт контроллер WebView2.
    let sent = window.with_webview(|wv| {
        // SAFETY: вызовы COM на живом контроллере окна в его потоке; результаты проверяются.
        let res = unsafe { wv.controller().CoreWebView2().and_then(|w| w.Settings()).and_then(|s| s.cast::<ICoreWebView2Settings3>()).and_then(|s| s.SetAreBrowserAcceleratorKeysEnabled(false)) };
        match res {
            Ok(()) => info!("браузерные клавиши WebView2 выключены"),
            Err(e) => warn!(error = %e, "не удалось выключить браузерные клавиши WebView2"),
        }
    });
    if let Err(e) = sent {
        warn!(error = %e, "не удалось выключить браузерные клавиши WebView2: окно недоступно");
    }
}

pub fn run() {
    // Режим MCP-сервера для внешних агентов (`mcp.rs`): без окна и без Tauri, до журнала в stdout
    // и до замка единственного экземпляра — окно AIOWA может быть открыто одновременно.
    if std::env::args().skip(1).any(|a| a == mcp::FLAG) {
        mcp::run_stdio();
        return;
    }
    // Один ход встроенного агента без окна (`agent.rs`): так же, до журнала в stdout и до замка.
    if std::env::args().skip(1).any(|a| a == agent::FLAG) {
        std::process::exit(agent::run_cli());
    }
    let log_dir = logging::init(logging::Console::Stdout);
    info!(version = env!("CARGO_PKG_VERSION"), logs = ?log_dir, "AIOWA запущен");
    let config_dir = config::config_dir();
    let env = config::EnvAccount::from_env();
    // В режиме разработки (обе переменные заданы) конфиг не читается: файл не трогаем.
    let cfg = if env.host.is_some() && env.user.is_some() { None } else { config::load(&config_dir) };
    let (setup_state, mail) = match config::resolve(&env, cfg.as_ref()) {
        config::Boot::Mail(boot) => {
            info!(host = %boot.host, user = %boot.user, db = %boot.db_path.display(), dev_env = boot.dev_env, "старт в режиме почты");
            match open_mail(&boot, &config_dir) {
                Ok(parts) => (setup::SetupState::mail(&boot, config_dir), Some(parts)),
                Err(e) => {
                    error!(error = %e, "база не открылась: старт мастера с текстом ошибки");
                    (setup::SetupState::boot_failed(&boot, config_dir, e), None)
                }
            }
        }
        config::Boot::Setup => {
            info!(config = %config::config_path(&config_dir).display(), "учётная запись не настроена: старт мастера первого запуска");
            (setup::SetupState::first_run(config_dir), None)
        }
    };

    let mut builder = tauri::Builder::default()
        // Первым плагином: второй запуск (ярлык, повторный клик) не открывает окно и сессию OWA
        // заново, а поднимает уже открытое окно и выходит. Блокировка снимается на штатном выходе
        // (RunEvent::Exit) — до того, как перезапуск после мастера запустит процесс снова.
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            info!("повторный запуск: поднимаю уже открытое окно");
            if let Some(w) = app.get_webview_window("main") {
                let _ = w.unminimize();
                let _ = w.show();
                let _ = w.set_focus();
            }
        }))
        // Окно не уходит со страницы приложения: внешние адреса открываются в браузере.
        .plugin(navigation::guard())
        // Тосты Windows о новых письмах и напоминаниях показывает Rust; команд плагина окно не зовёт.
        // Щелчок по тосту ловит обработчик из `setup` (`notify::on_toast_action`).
        .plugin(tauri_plugin_notification::init())
        // Обновление приложения: окно зовёт команды `updates_*` (`updates.rs`), не команды плагина.
        .plugin(tauri_plugin_updater::Builder::new().build())
        // Предпросмотр вложений: файл и база читаются не в потоке окна. Отдаются только файлы кэша
        // вложений текущей учётной записи по числовому ключу (`preview::serve`). В режиме первого
        // запуска базы нет — 503.
        .register_asynchronous_uri_scheme_protocol(preview::SCHEME, |ctx, request, responder| {
            let app = ctx.app_handle().clone();
            let method = request.method().clone();
            let path = request.uri().path().to_string();
            let origin = request.headers().get(tauri::http::header::ORIGIN).and_then(|v| v.to_str().ok()).map(str::to_owned);
            tauri::async_runtime::spawn_blocking(move || {
                let response = match app.try_state::<AppState>() {
                    Some(state) => {
                        let dev = if tauri::is_dev() { app.config().build.dev_url.as_ref().map(|u| u.origin().ascii_serialization()) } else { None };
                        preview::serve(&state.store, state.account, &method, &path, preview::allowed_origin(origin.as_deref(), dev.as_deref()))
                    }
                    None => preview::unavailable(),
                };
                responder.respond(response);
            });
        })
        .manage(setup_state)
        // Состояния без базы — в обоих режимах (обработчик закрытия окна читает `CloseState`).
        .manage(ondemand::OnDemand::default())
        .manage(write::WriteState::default())
        .manage(external_images::ExternalImagesState::default())
        .manage(staged::StagedState::default())
        .manage(compose::ComposeState::default())
        .manage(calendar::CalendarState::default())
        .manage(calendar_write::CalendarWriteState::default())
        .manage(directory::DirectoryState::default())
        .manage(org::OrgState::default())
        .manage(updates::UpdatesState::default())
        .manage(Arc::new(agent_window::AgentService::default()))
        .manage(CloseState::default());
    let services = match mail {
        Some(parts) => {
            let services = MailServices { sync: parts.sync.clone(), notify: parts.notify.clone(), reminders: parts.reminders.clone() };
            builder = builder.manage(parts.state).manage(parts.sync).manage(parts.notify).manage(parts.reminders).manage(parts.ai);
            // Шаги выхода перед установщиком обновления (`updates.rs`) берут службы отсюда.
            builder = builder.manage(services.clone());
            Some(services)
        }
        None => None,
    };

    let app = builder
        // Окно из конфигурации к этому моменту уже создано: заголовок «AIOWA (N)» и значок
        // непрочитанных выставляются по базе сразу, не дожидаясь первой удачной синхронизации.
        // Планировщик напоминаний стартует здесь же: он читает только кэш, сети ему не нужно.
        // Браузерные клавиши WebView2 выключаются здесь же, до первой загрузки страницы окна.
        .setup({
            let services = services.clone();
            move |app| {
                #[cfg(windows)]
                disable_browser_accelerator_keys(app.handle());
                // Щелчок по тосту поднимает окно и открывает письмо или событие. Обработчик — до
                // первого тоста: тост, показанный без него, о щелчке не сообщит.
                {
                    let handle = app.handle().clone();
                    if let Err(e) = app.notification().on_action(move |p| notify::on_toast_action(&handle, p)) {
                        warn!(error = %e, "обработчик щелчка по тосту не подключён");
                    }
                }
                if let Some(s) = &services {
                    s.notify.refresh_unread(app.handle());
                    s.reminders.start(app.handle().clone());
                    // Фоновая проверка обновлений: через минуту и раз в сутки, если не выключена.
                    updates::start(app.handle().clone());
                    // Письмо, подготовленное агентом через MCP-сервер, появляется в окне само.
                    mcp::watch_agent_drafts(app.handle().clone());
                    // Сканы во вложениях недавних писем распознаются заранее: их находит поиск.
                    ocr_queue::start(app.handle().clone());
                    // Списки вложений писем без загруженного текста: поиск по вложениям по всему ящику.
                    attlist_queue::start(app.handle().clone());
                    // Раздел «Люди» → «Организация»: люди адресного списка и их фото.
                    org::start(app.handle().clone());
                    // Напоминания агента: часы смотрят на сроки, пока программа открыта.
                    agent_window::schedules::start(app.handle().clone());
                }
                Ok(())
            }
        })
        .on_window_event(|w, ev| {
            let label = w.label().to_string();
            let main = label == "main";
            match ev {
                tauri::WindowEvent::CloseRequested { api, .. } => {
                    let guarded: Vec<String> = w.state::<CloseState>().guarded().iter().cloned().collect();
                    // Несохранённое письмо в этом окне: окно спрашивает само.
                    let ask = if guarded.contains(&label) {
                        Some(label.clone())
                    } else if main {
                        // Главное окно закрывает и остальные: сначала вопрос окну черновика или
                        // письма с несохранённым письмом (оно выходит вперёд); AIOWA закроется
                        // следующим нажатием, когда там решат.
                        guarded.into_iter().find(|l| l != "main")
                    } else {
                        None
                    };
                    match ask {
                        Some(target) => {
                            api.prevent_close();
                            if let Some(other) = w.app_handle().get_webview_window(&target) {
                                let _ = other.unminimize();
                                let _ = other.set_focus();
                            }
                            if let Err(e) = w.app_handle().emit_to(target.as_str(), "close-requested", ()) {
                                warn!(error = %e, "не удалось отправить событие close-requested");
                            }
                        }
                        None => child_windows::remember_geometry(w),
                    }
                }
                tauri::WindowEvent::Destroyed => {
                    w.state::<CloseState>().guarded().remove(&label);
                    // Без главного окна приложение не нужно: остальные окна закрываются с ним, и
                    // последний закрытый даёт обычный выход (`RunEvent::Exit`, logoff). Их размер
                    // и место запоминаются, как при обычном закрытии.
                    if main {
                        for (other_label, other) in w.app_handle().webview_windows() {
                            if other_label != "main" {
                                child_windows::remember_geometry(&other.as_ref().window());
                                let _ = other.destroy();
                            }
                        }
                    } else if child_windows::is_compose_window(&label) {
                        // Окно черновика закрылось: его письмо (если осталось локальным черновиком)
                        // главное окно снова предлагает открыть.
                        let _ = w.app_handle().emit_to("main", "local-drafts-changed", ());
                    }
                }
                _ => {}
            }
        })
        .invoke_handler(tauri::generate_handler![
            account_info,
            folders,
            conversations,
            conversation,
            conversation_key,
            search::search,
            search::search_ai_status,
            search::search_refine,
            search::search_refine_cancel,
            search::search_digest_preview,
            search::search_digest,
            search::search_digest_cancel,
            sync::sync_start,
            sync::sync_status,
            sync::sync_cancel,
            ondemand::message_fetch,
            ondemand::attachment_open,
            ondemand::attachment_save_as,
            ondemand::reveal_saved,
            preview::attachment_preview_url,
            embedded::attachment_message,
            embedded::attachment_message_part,
            embedded::attachment_part_window,
            embedded::part_attachments,
            child_windows::attachment_window,
            child_windows::message_window,
            child_windows::compose_window,
            child_windows::item_attachments,
            child_windows::agent_window,
            child_windows::help_window,
            agent_window::agent_settings,
            agent_window::agent_settings_set,
            agent_window::agent_status,
            agent_window::agent_conversations,
            agent_window::agent_conversation,
            agent_window::agent_conversation_rename,
            agent_window::agent_conversation_delete,
            agent_window::agent_ask,
            agent_window::agent_continue,
            agent_window::agent_cancel,
            agent_window::agent_instructions,
            agent_window::agent_instructions_set,
            agent_window::agent_memory_list,
            agent_window::agent_memory_note,
            agent_window::agent_memory_save,
            agent_window::agent_memory_delete,
            agent_window::agent_memory_restore,
            agent_window::agent_memory_undo,
            agent_window::agent_memory_export,
            agent_window::agent_memory_import,
            agent_window::agent_draft_marks,
            agent_window::agent_draft_decision,
            agent_window::agent_open_target,
            agent_window::schedules::agent_schedules,
            agent_window::schedules::agent_schedule_save,
            agent_window::schedules::agent_schedule_cancel,
            agent_window::schedules::agent_schedule_restore,
            agent_window::schedules::agent_schedule_delete,
            agent_window::schedules::agent_schedule_run,
            ondemand::open_external,
            write::items_mark_read,
            write::items_set_flag,
            write::items_move,
            write::items_delete,
            write::conversation_item_pks,
            staged::items_stage,
            staged::items_undo,
            staged::items_commit,
            folders::folder_create,
            folders::folder_rename,
            folders::folder_delete,
            folders::folder_move,
            folders::folder_empty,
            storage::storage_info,
            compose::compose_context,
            compose::compose_send,
            compose::compose_save_draft,
            compose::compose_open_draft,
            compose::compose_autosave,
            compose::compose_expand_quote,
            compose::compose_discard_draft,
            compose::compose_local_save,
            compose::compose_local_drop,
            compose::compose_local_list,
            compose::compose_local_get,
            compose::compose_local_claim,
            ai::ai_settings,
            ai::ai_settings_set,
            ai::ai_profile_save,
            ai::ai_profile_delete,
            ai::ai_profile_test,
            ai::ai_journal,
            advice::ai_advice_status,
            advice::ai_advice_preview,
            advice::ai_advice,
            advice::ai_advice_cancel,
            compose::compose_draft_attachments,
            compose::recipients_suggest,
            compose::signature_get,
            compose::signature_set,
            compose::signature_import_owa,
            compose::attachments_pick,
            compose::attachment_drop,
            compose::attachment_dropped_read,
            compose::compose_file_open,
            compose::compose_attachment_open,
            compose::attachment_to_compose,
            directory::directory_search,
            directory::contact_card,
            directory::contact_photos,
            directory::contact_photo,
            people::contacts_list,
            people::contact_personal,
            people::contacts_status,
            people::contact_save,
            people::contact_delete,
            directory::directory_expand,
            directory::directory_capabilities,
            calendar::calendar_events,
            calendar::calendar_event_details,
            calendar_write::calendar_create,
            calendar_write::calendar_update,
            calendar_write::calendar_delete,
            calendar_write::calendar_respond,
            calendar_write::meeting_info,
            calendar_write::meeting_respond,
            reminders::reminders_pending,
            reminders::reminder_dismiss,
            reminders::reminder_snooze,
            notify::notify_status,
            notify::notify_set_toasts,
            mcp::mcp_settings,
            mcp::mcp_settings_set,
            mcp::mcp_export_dir_set,
            mcp::mcp_export_dir_pick,
            mcp::mcp_export_reveal,
            notify::mail_item_pk,
            window_close_guard,
            window_close_confirmed,
            window_chrome::window_snap_layouts,
            setup::app_mode,
            setup::setup_test_login,
            setup::setup_save,
            settings::settings_get,
            settings::settings_set,
            settings::settings_change_password,
            settings::settings_trust_image_sender,
            external_images::external_images,
            settings::settings_forget_account,
            settings::settings_open_data_dir,
            org::org_status,
            org::org_people,
            org::org_thumbs,
            org::org_photo,
            org::org_set_enabled,
            org::org_set_list,
            org::org_open_folder,
            // обновление приложения (updates.rs)
            updates::updates_status,
            updates::updates_check,
            updates::updates_set_auto,
            updates::updates_install,
            // Одна база на ящик, раздел «Данные» (data.rs, mailbox.rs).
            data::data_stores,
            data::data_usage,
            data::data_store_open_dir,
            data::data_store_delete,
            // Свёрнутые ветки дерева папок (folder_view.rs).
            folder_view::folders_collapsed_get,
            folder_view::folders_collapsed_set
        ])
        .build(tauri::generate_context!())
        .expect("ошибка запуска приложения");
    app.run(move |app, event| {
        // Сессия на сервере одна на процесс: при выходе остановить службы почты и выйти из сессии
        // (`MailServices::shutdown`). В режиме первого запуска останавливать нечего. Перезапуск
        // после мастера и «Забыть учётную запись» идёт через этот же выход
        // (`AppHandle::request_restart`); установка обновления — нет, она зовёт те же шаги сама.
        // Новые шаги выхода — только в `MailServices::shutdown`, не сюда: здесь их пропустит
        // установка обновления (процесс завершается без `RunEvent::Exit`).
        if let tauri::RunEvent::Exit = event
            && let Some(s) = &services
        {
            s.shutdown(app);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizer_keeps_layout_and_drops_scripts() {
        let html = r##"<div style="color:red"><script>alert(1)</script><a href="javascript:x" onclick="y">ссылка</a><img src="https://t.example/p.gif"><table><tr><td bgcolor="#eee">ячейка</td></tr></table></div>"##;
        let out = sanitize_html(html, &Arc::new(InlineMap::new()));
        assert!(!out.contains("script"));
        assert!(!out.contains("onclick"));
        assert!(!out.contains("javascript:"));
        assert!(out.contains("style=\"color:red\""));
        assert!(out.contains("bgcolor"));
        assert!(out.contains("<img"));
    }

    #[test]
    fn cid_normalization_is_tolerant() {
        assert_eq!(normalize_cid("image001.jpg@01DD5D86.89427E20"), "image001.jpg@01dd5d86.89427e20");
        assert_eq!(normalize_cid("cid:Image001.jpg@01DD5D86.89427E20"), "image001.jpg@01dd5d86.89427e20");
        assert_eq!(normalize_cid("CID:<image001.jpg@01DD5D86.89427E20>"), "image001.jpg@01dd5d86.89427e20");
        assert_eq!(normalize_cid("cid:%3Cimage001.jpg%4001DD5D86.89427E20%3E"), "image001.jpg@01dd5d86.89427e20");
        assert_eq!(normalize_cid(" <4b41b9e6-0a9e-427f-a922-e45e31ac31a0> "), "4b41b9e6-0a9e-427f-a922-e45e31ac31a0");
        assert_eq!(normalize_cid("cid:"), "");
    }

    #[test]
    fn sanitizer_inlines_known_cids_and_drops_unknown() {
        let mut map = InlineMap::new();
        map.insert("image001.jpg@01dd5d86.89427e20".to_string(), "data:image/jpeg;base64,/9j/".to_string());
        let html = r#"<p><img src="cid:Image001.jpg@01DD5D86.89427E20" width="10"><img src="CID:%3Cimage001.jpg@01DD5D86.89427E20%3E"><img src="cid:nope@x" alt="нет"><img src="https://t.example/p.gif"></p>"#;
        let out = sanitize_html(html, &Arc::new(map));
        assert_eq!(out.matches("src=\"data:image/jpeg;base64,/9j/\"").count(), 2, "{out}");
        assert!(!out.contains("cid:"), "{out}");
        assert!(out.contains("alt=\"нет\""), "картинка без источника остаётся, но без src: {out}");
        assert!(out.contains("https://t.example/p.gif"));
    }

    #[test]
    fn referenced_cids_are_collected_from_html() {
        let html = r#"<p><img src="cid:Image001.jpg@01DD5D86.89427E20"><img src='CID:%3Cimage002.png%3E'><div style="background:url(cid:bg@x)">
        <img src="https://t.example/p.gif"><img src="cid:"></div>"#;
        let got = referenced_cids(html);
        let want: HashSet<String> = ["image001.jpg@01dd5d86.89427e20", "image002.png", "bg@x"].into_iter().map(String::from).collect();
        assert_eq!(got, want);
        assert!(referenced_cids("<p>без картинок</p>").is_empty());
        assert!(referenced_cids("<img src=\"cid:я@кириллица\">").contains("я@кириллица"), "не-ASCII не ломает смещения");
    }

    #[test]
    fn image_mime_from_type_or_signature() {
        assert_eq!(image_mime(Some("image/PNG; charset=binary"), b""), Some("image/png".into()));
        assert_eq!(image_mime(Some("application/pdf"), b"\x89PNG"), None, "не картинка по типу — не подставляем");
        assert_eq!(image_mime(None, b"\x89PNG\r\n"), Some("image/png".into()));
        assert_eq!(image_mime(None, b"\xFF\xD8\xFF\xE0"), Some("image/jpeg".into()));
        assert_eq!(image_mime(None, b"GIF89a"), Some("image/gif".into()));
        assert_eq!(image_mime(None, b"RIFF\0\0\0\0WEBPVP8 "), Some("image/webp".into()));
        assert_eq!(image_mime(None, b"%PDF-1.4"), None);
    }
}
