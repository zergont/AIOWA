//! Команды композера: заготовка письма (получатели и тема по виду: новое, ответ, ответ всем,
//! пересылка), отправка и сохранение черновика, подсказки адресов, подпись, выбор файлов.
//!
//! Отправка идёт через транспорт процесса (`SyncState::transport`, без новых входов, если сессия
//! уже есть) в три шага: `CreateItem` (черновик в «Черновиках») → `CreateAttachment` по файлу →
//! `SendItem`. Каждый шаг под своим таймаутом; отказ после создания черновика не ошибка команды,
//! а `SendReport { draft_saved: true }` с текстом для пользователя: черновик остался на сервере,
//! и повторная попытка из окна создаст новый. Мёртвая сессия сбрасывает транспорт через
//! `SyncState::invalidate_on`. Один замок на отправку и сохранение черновика: второй вызов,
//! пока идёт первый (двойной Ctrl+Enter), отклоняется сразу, а не ждёт и не шлёт письмо дважды.
//!
//! Черновики. Композер автосохраняет письмо (`compose_autosave`: первый раз `CreateItem`, дальше
//! `UpdateItem`, вложения не трогает), сохраняет его вручную вместе с файлами
//! (`compose_save_draft`) и открывает черновик из «Черновиков» (`compose_open_draft`: текст из
//! базы, а если полного тела нет — `GetItem` с сервера; обрезанный сервером не открывается).
//! Отправка существующего черновика (`ComposeRequest::draft_server_id`) идёт по тому же письму:
//! `UpdateItem` → новые файлы (`CreateAttachment`) → убранные (`DeleteAttachment`) → `SendItem`;
//! новое копию не плодит. Перед вложениями черновик сверяется с сервером: уже загруженные файлы и
//! уже удалённые вложения повтор не трогает. Отказ после появления черновика возвращает его
//! идентификатор (`SendReport::draft`), чтобы окно продолжало работать с ним, а не создавало второй.
//! `compose_discard_draft` переносит черновик в «Удалённые». `UpdateItem` заменяет тело целиком, а
//! цитату оригинала сервер добавляет только при создании ответа, поэтому при обновлении черновика
//! ответа или пересылки цитата собирается заново (`quote_html`) из полного тела оригинала,
//! прочитанного с сервера: в базе только `UniqueBody`, без истории переписки.
//!
//! Цитата в ответе и пересылке свёрнута под редактором; «Развернуть» (`compose_expand_quote`)
//! сохраняет письмо черновиком и кладёт его тело вместе с цитатой сервера в редактор — дальше
//! письмо живёт как открытый черновик, и цитату можно править и удалять (п. 27 обкатки).
//!
//! Тело письма перед отправкой проходит ту же очистку ammonia, что и показ писем: во вставленном
//! из буфера HTML не должно уйти скриптов и обработчиков. Ссылки `cid:` на инлайновые вложения
//! при этом остаются как есть (`sanitize_keep_cid`): подмена на `data:` сломала бы картинки у
//! адресата. Цитату оригинала (и вложения оригинала у пересылки) при создании добавляет сервер,
//! клиент передаёт только новую часть.

use crate::ondemand::{click_limit, describe_transport, is_stale_object, is_unsafe_to_open, timed_out};
use crate::sync::SyncState;
use crate::{build_message, err, prepare_attachments, AppState, CmdResult, ComposeRecipientDto, InlineMap, MessageDto, ParticipantDto, RecipientDto};
use aiowa_core::{AccountId, AttachmentMeta, BodyType, ComposeKind, DistinguishedFolder, DraftContent, FolderRef, Importance, ItemId, MessageFull, MessageMeta, OutgoingAttachment, OutgoingMessage, Participant};
use aiowa_store::ui::RecipientRow;
use aiowa_store::{AttachmentRow, LocalDraft as StoredDraft, Store};
use aiowa_transport::{DeleteMode, ItemFetchShape, ItemResult, MailTransport, TransportError, UploadProgress, WriteResult};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tauri::ipc::Channel;
use tauri::{AppHandle, Manager, State};
use tracing::{debug, info, warn};

/// Таймаут создания черновика (`CreateItem`) и обновления подписи.
const CREATE_TIMEOUT: Duration = Duration::from_secs(60);
/// Таймаут загрузки одного вложения (`CreateAttachment`, до 25 МиБ в base64).
const ATTACH_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// Таймаут отправки (`SendItem`) вместе с повторами после отказов по конфликту: отказ сервер отдаёт и
/// за 9 с (docs/obkatka.md п. 62), а оборванный на полпути повтор стал бы «исход неизвестен».
const SEND_TIMEOUT: Duration = Duration::from_secs(120);
/// Таймаут перечитывания вложений черновика после их изменения: окно ждёт ответа, долго тянуть нельзя.
const REREAD_TIMEOUT: Duration = Duration::from_secs(15);
/// Сколько цитат оригиналов держать в памяти (композер один, хватит с запасом).
const QUOTE_CACHE: usize = 4;
/// Сколько попыток `CreateItem` с неизвестным исходом помнить на композер.
const LOST_KEPT: usize = 4;
/// Сколько черновиков-кандидатов читать (`GetItem`), сверяя адреса с оборванной попыткой.
const ADOPT_CHECKS: usize = 3;
/// Лимит одного файла вложения.
pub(crate) const MAX_ATTACHMENT_BYTES: u64 = 25 * 1024 * 1024;
/// Лимит всех вложений письма вместе.
pub(crate) const MAX_ATTACHMENTS_TOTAL_BYTES: u64 = 35 * 1024 * 1024;
/// Подсказок адресов по умолчанию и максимум.
const SUGGEST_DEFAULT: usize = 10;
const SUGGEST_MAX: usize = 50;

/// Ключи подписи в `sync_state`.
const SIGNATURE_HTML_KEY: &str = "desktop.signature_html";
const SIGNATURE_AUTO_KEY: &str = "desktop.signature_auto";

/// Текст для окна, когда черновик создан, а дальше не вышло.
const DRAFT_KEPT: &str = "Письмо не отправлено, черновик сохранён на сервере в «Черновиках»";
/// Цитату ответа или пересылки не собрать: оригинала нет ни в базе, ни на сервере. Окно предлагает
/// продолжить без цитаты (`ComposeRequest::without_quote`).
const ORIGINAL_GONE: &str = "Исходное письмо удалено или перенесено: цитату не собрать, черновик на сервере не обновлён. Текст остался в этом окне — письмо можно сохранить или отправить без цитаты";
/// `UpdateItem` черновика, которого на сервере нет.
const DRAFT_GONE: &str = "Черновика на сервере нет: он удалён или письмо уже ушло раньше. Проверьте «Отправленные», прежде чем отправлять заново";

/// Отказ команды композера для окна: текст и что с ним делать. Окно показывает «Повторить»
/// только при `retry`, а при `network` само повторяет автосохранение и говорит, что текст пока
/// только в окне (docs/obkatka.md п. 22).
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub(crate) struct ComposeFail {
    pub message: String,
    /// Повтор того же действия может помочь: сеть, занятый сервер, истёкшая сессия, устаревший ключ.
    pub retry: bool,
    /// Причина — связь, а не отказ сервера или проверка в окне.
    pub network: bool,
    /// Оригинала ответа или пересылки больше нет: окно предлагает продолжить без цитаты.
    pub original_gone: bool,
}

/// Сервер ещё дописывает черновик и отвергает запись (docs/obkatka.md п. 62): транспорт уже ждал и
/// повторял, дальше — только время.
const CONFLICT: &str = "ErrorIrresolvableConflict";

fn is_conflict(e: &TransportError) -> bool {
    matches!(e, TransportError::Server { code, .. } if code == CONFLICT)
}

/// Ошибка транспорта словами — для письма, которое пишется.
fn describe(e: &TransportError) -> String {
    if is_conflict(e) { "Сервер ещё обрабатывает это письмо, повторите через минуту".into() } else { describe_transport(e) }
}

impl ComposeFail {
    /// Отказ, который повтором не лечится: проверка запроса, база, удалённый оригинал.
    fn fixed(message: impl Into<String>) -> Self {
        Self { message: message.into(), retry: false, network: false, original_gone: false }
    }

    fn retryable(message: impl Into<String>) -> Self {
        Self { message: message.into(), retry: true, network: false, original_gone: false }
    }

    fn from_transport(e: &TransportError) -> Self {
        let network = e.is_network();
        // Отказ по бюджету нагрузки повтором лечится — после срока, который назван в тексте.
        let retry = network || e.is_retryable() || e.needs_reauth() || is_stale_object(e) || is_conflict(e) || e.over_budget().is_some() || matches!(e, TransportError::Protocol { .. });
        Self { message: describe(e), retry, network, original_gone: false }
    }

    /// Оригинала ответа или пересылки нет: цитату не собрать, повтор не поможет — только «без цитаты».
    fn original_gone() -> Self {
        Self { original_gone: true, ..Self::fixed(ORIGINAL_GONE) }
    }

    fn timed_out(limit: Duration) -> Self {
        Self { message: timed_out(limit), retry: true, network: true, original_gone: false }
    }

    /// Вход на сервер не удался: без пароля или с отклонённым паролем повтор не поможет.
    fn connect(e: &crate::sync::ConnectError) -> Self {
        match e {
            crate::sync::ConnectError::Connect(t) => Self::from_transport(t),
            other => Self::fixed(other.to_string()),
        }
    }

    /// Текст с предисловием: «Письмо не отправлено, текст остался в этом окне. Нет связи…».
    fn prefixed(mut self, prefix: &str) -> Self {
        self.message = format!("{prefix}. {}", self.message);
        self
    }
}

impl From<String> for ComposeFail {
    fn from(message: String) -> Self {
        Self::fixed(message)
    }
}

/// Состояние композера: один замок на отправку и сохранение черновика, последние известные
/// ключи изменений черновиков, с которыми работало окно (окно передаёт только серверный `Id`),
/// цитаты оригиналов для обновляемых черновиков ответа и пересылки (ключ — `item_pk` оригинала:
/// полное тело читается с сервера один раз, а не на каждое автосохранение) и попытки `CreateItem`
/// с неизвестным исходом по локальному черновику композера (`ComposeRequest::local_draft_id`):
/// черновик такой попытки может появиться на сервере и после поиска, следующая попытка ищет его первой.
#[derive(Default)]
pub(crate) struct ComposeState {
    sending: tokio::sync::Mutex<()>,
    change_keys: std::sync::Mutex<HashMap<String, Option<String>>>,
    quotes: std::sync::Mutex<Vec<(i64, Arc<String>)>>,
    lost: std::sync::Mutex<HashMap<String, Vec<LostCreate>>>,
}

impl ComposeState {
    /// Черновики, с которыми работали композеры этого запуска (созданные, открытые, обновлённые):
    /// черновик оборванной попытки другого композера среди них быть не может.
    fn known_ids(&self) -> HashSet<String> {
        self.change_keys.lock().unwrap_or_else(|p| p.into_inner()).keys().cloned().collect()
    }

    fn lost(&self, local: Option<&str>) -> Vec<LostCreate> {
        let Some(local) = local else { return Vec::new() };
        self.lost.lock().unwrap_or_else(|p| p.into_inner()).get(local).cloned().unwrap_or_default()
    }

    fn remember_lost(&self, local: Option<&str>, attempt: LostCreate) {
        let Some(local) = local else { return };
        let mut lost = self.lost.lock().unwrap_or_else(|p| p.into_inner());
        let list = lost.entry(local.to_string()).or_default();
        list.push(attempt);
        if list.len() > LOST_KEPT {
            list.remove(0);
        }
    }

    /// У композера есть черновик на сервере: оборванные попытки больше не ищутся.
    fn clear_lost(&self, local: Option<&str>) {
        if let Some(local) = local {
            self.lost.lock().unwrap_or_else(|p| p.into_inner()).remove(local);
        }
    }

    /// Идентификатор черновика с последним известным `ChangeKey` (без него — только `Id`:
    /// `UpdateItem` идёт с `AlwaysOverwrite`, устаревший ключ ему не помеха).
    fn item_id(&self, server_id: &str) -> ItemId {
        let change_key = self.change_keys.lock().unwrap_or_else(|p| p.into_inner()).get(server_id).cloned().flatten();
        ItemId { id: server_id.to_string(), change_key }
    }

    fn remember(&self, id: &ItemId) {
        self.change_keys.lock().unwrap_or_else(|p| p.into_inner()).insert(id.id.clone(), id.change_key.clone());
    }

    fn forget(&self, server_id: &str) {
        self.change_keys.lock().unwrap_or_else(|p| p.into_inner()).remove(server_id);
    }

    fn cached_quote(&self, original_pk: i64) -> Option<Arc<String>> {
        self.quotes.lock().unwrap_or_else(|p| p.into_inner()).iter().find(|(pk, _)| *pk == original_pk).map(|(_, q)| q.clone())
    }

    fn remember_quote(&self, original_pk: i64, quote: Arc<String>) {
        let mut quotes = self.quotes.lock().unwrap_or_else(|p| p.into_inner());
        quotes.retain(|(pk, _)| *pk != original_pk);
        quotes.push((original_pk, quote));
        if quotes.len() > QUOTE_CACHE {
            quotes.remove(0);
        }
    }
}

/// Вид письма, как его называет окно.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ComposeKindDto {
    New,
    Reply,
    ReplyAll,
    Forward,
}

impl ComposeKindDto {
    fn needs_reference(self) -> bool {
        !matches!(self, Self::New)
    }

    /// Имя вида, как оно лежит в базе и уходит агенту.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::New => "new",
            Self::Reply => "reply",
            Self::ReplyAll => "reply_all",
            Self::Forward => "forward",
        }
    }
}

/// Подпись для окна и настроек.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub(crate) struct SignatureDto {
    html: String,
    auto_add: bool,
}

/// Вложение черновика, уже лежащее на сервере.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub(crate) struct DraftAttachmentDto {
    /// Запись в локальной базе; `None`, если черновик известен только с сервера.
    attachment_pk: Option<i64>,
    /// Серверный `AttachmentId`: им вложение убирается (`ComposeRequest::removed_attachment_ids`).
    server_id: String,
    name: Option<String>,
    size: Option<i64>,
    content_type: Option<String>,
}

impl DraftAttachmentDto {
    fn of(a: &AttachmentMeta, attachment_pk: Option<i64>) -> Self {
        Self { attachment_pk, server_id: a.id.clone(), name: a.name.clone(), size: a.size, content_type: a.content_type.clone() }
    }
}

/// Открытый черновик: откуда он взялся и какие файлы уже приложены на сервере.
#[derive(Debug, Serialize)]
pub(crate) struct DraftInfoDto {
    item_pk: Option<i64>,
    server_id: String,
    change_key: Option<String>,
    attachments: Vec<DraftAttachmentDto>,
    /// Инлайновые картинки тела для показа в редакторе: нормализованный `cid` (как у
    /// `normalize_cid`: без `cid:` и `<>`, в нижнем регистре) → адрес протокола `aiowa-att`.
    /// Только файлы, уже лежащие в кэше. Тело хранит `cid:`; окно подставляет адрес лишь для
    /// показа и возвращает `cid:` перед сохранением.
    inline_images: HashMap<String, String>,
}

/// Итог «Развернуть» в ответе или пересылке (`compose_expand_quote`): черновик на сервере и его
/// тело вместе с цитатой.
#[derive(Debug, Serialize)]
pub(crate) struct ExpandedQuoteDto {
    draft: DraftRef,
    /// Тело черновика с цитатой (очищенный HTML, `cid:` как есть); `None` — черновик сохранён, а
    /// тело не получено, причина в `message`.
    body_html: Option<String>,
    /// Файловые вложения черновика (при пересылке — вложения исходного письма, их приложил сервер).
    attachments: Vec<DraftAttachmentDto>,
    /// Инлайновые картинки цитаты для показа в редакторе, как у `DraftInfoDto::inline_images`: из
    /// кэша исходного письма (сервер копирует их в черновик с теми же `cid`).
    inline_images: HashMap<String, String>,
    message: Option<String>,
}

/// Ссылка на черновик на сервере после автосохранения; `item_pk` — локальная запись, если
/// синхронизация её уже принесла.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub(crate) struct DraftRef {
    server_id: String,
    change_key: Option<String>,
    item_pk: Option<i64>,
}

/// Заготовка композера: получатели и тема подобраны по виду письма, оригинал — для свёрнутой
/// цитаты под редактором, собственные адреса — чтобы окно не предлагало их в «ответить всем».
/// У открытого черновика (`compose_open_draft`) есть ещё скрытые получатели, тело и `draft`.
#[derive(Serialize)]
pub(crate) struct ComposeContext {
    kind: ComposeKindDto,
    reference_item_pk: Option<i64>,
    to: Vec<ComposeRecipientDto>,
    cc: Vec<ComposeRecipientDto>,
    bcc: Vec<ComposeRecipientDto>,
    subject: String,
    original: Option<MessageDto>,
    own_addresses: Vec<String>,
    signature: SignatureDto,
    /// Тело открытого черновика (очищенный HTML); у новой заготовки `None` — тело строится из подписи.
    body_html: Option<String>,
    draft: Option<DraftInfoDto>,
    /// Важность письма (п. 35 обкатки): у заготовки обычная, у открытого черновика — его собственная.
    importance: Importance,
}

/// Письмо из окна: получатели, тема, HTML редактора, пути файлов-вложений.
#[derive(Debug, Deserialize)]
pub(crate) struct ComposeRequest {
    kind: ComposeKindDto,
    reference_item_pk: Option<i64>,
    #[serde(default)]
    to: Vec<ComposeRecipientDto>,
    #[serde(default)]
    cc: Vec<ComposeRecipientDto>,
    #[serde(default)]
    bcc: Vec<ComposeRecipientDto>,
    #[serde(default)]
    subject: String,
    #[serde(default)]
    body_html: String,
    #[serde(default)]
    attachments: Vec<String>,
    /// Черновик уже на сервере (автосохранение или открытый из «Черновиков»): отправка идёт по нему.
    #[serde(default)]
    draft_server_id: Option<String>,
    /// Серверные вложения черновика, убранные в композере (`AttachmentId`).
    #[serde(default)]
    removed_attachment_ids: Vec<String>,
    /// Локальный черновик этого композера (`compose_local_save`): после отправки он не нужен.
    #[serde(default)]
    local_draft_id: Option<String>,
    /// Автор решил продолжить без цитаты: оригинала больше нет (`ORIGINAL_GONE`), тело черновика
    /// заменяется одним текстом из окна.
    #[serde(default)]
    without_quote: bool,
    /// Важность, выбранная в композере: уходит с письмом и пишется в черновик.
    #[serde(default)]
    importance: Importance,
    /// Картинки, вставленные в текст письма (п. 40 обкатки). На сервер уходят те, на которые тело
    /// ещё ссылается (`cid:…`), и которых нет среди вложений черновика.
    #[serde(default)]
    inline_images: Vec<InlineImageDto>,
    /// Вложения исходного письма, убранные из пересылки (п. 42 обкатки): номера вложений в базе.
    /// Сервер копирует вложения оригинала в черновик сам, поэтому убираются они после его создания
    /// (`removed_originals`).
    #[serde(default)]
    removed_original: Vec<i64>,
}

/// Локальный черновик композера для окна (`local_drafts` в базе): всё, что нужно, чтобы открыть
/// письмо заново после падения или закрытия окна.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct LocalDraftDto {
    draft_id: String,
    kind: ComposeKindDto,
    reference_item_pk: Option<i64>,
    draft_server_id: Option<String>,
    #[serde(default)]
    subject: String,
    #[serde(default)]
    to: Vec<ComposeRecipientDto>,
    #[serde(default)]
    cc: Vec<ComposeRecipientDto>,
    #[serde(default)]
    bcc: Vec<ComposeRecipientDto>,
    #[serde(default)]
    body_html: String,
    #[serde(default)]
    attachments: Vec<PickedFile>,
    #[serde(default)]
    removed_attachment_ids: Vec<String>,
    #[serde(default)]
    importance: Importance,
    #[serde(default)]
    removed_original: Vec<i64>,
    /// Кто подготовил письмо (`LocalDraft::origin` в базе): пусто — автор, `mcp-new:<клиент>` и
    /// `mcp:<клиент>` — агент через MCP-сервер.
    #[serde(default)]
    origin: String,
    /// Когда письмо записано впервые: у письма агента позже `updated_ms` — значит, агент его правил.
    #[serde(default)]
    created_ms: i64,
    #[serde(default)]
    updated_ms: i64,
}

impl LocalDraftDto {
    fn to_row(&self) -> CmdResult<StoredDraft> {
        let json = |v: &dyn erased_ser::Ser| v.to_json();
        Ok(StoredDraft {
            draft_id: self.draft_id.trim().to_string(),
            kind: self.kind.name().to_string(),
            reference_item_pk: self.reference_item_pk,
            draft_server_id: self.draft_server_id.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(String::from),
            subject: self.subject.clone(),
            to_json: json(&self.to)?,
            cc_json: json(&self.cc)?,
            bcc_json: json(&self.bcc)?,
            body_html: self.body_html.clone(),
            attachments_json: json(&self.attachments)?,
            removed_json: json(&self.removed_attachment_ids)?,
            importance: self.importance.as_str().to_string(),
            removed_original_json: json(&self.removed_original)?,
            origin: self.origin.trim().chars().filter(|c| !c.is_control()).take(80).collect(),
            created_at: 0,
            updated_at: 0,
        })
    }

    fn from_row(d: StoredDraft) -> Self {
        fn list<T: serde::de::DeserializeOwned>(s: &str) -> Vec<T> {
            serde_json::from_str(s).unwrap_or_default()
        }
        Self {
            draft_id: d.draft_id,
            kind: match d.kind.as_str() {
                "reply" => ComposeKindDto::Reply,
                "reply_all" => ComposeKindDto::ReplyAll,
                "forward" => ComposeKindDto::Forward,
                _ => ComposeKindDto::New,
            },
            reference_item_pk: d.reference_item_pk,
            draft_server_id: d.draft_server_id,
            subject: d.subject,
            to: list(&d.to_json),
            cc: list(&d.cc_json),
            bcc: list(&d.bcc_json),
            body_html: d.body_html,
            attachments: list(&d.attachments_json),
            removed_attachment_ids: list(&d.removed_json),
            importance: Importance::parse(&d.importance),
            removed_original: list(&d.removed_original_json),
            origin: d.origin,
            created_ms: d.created_at,
            updated_ms: d.updated_at,
        }
    }

    /// Локальный черновик из запроса отправки, уже записанного в черновик на сервере (`server_id`):
    /// пишется перед `SendItem`. Если окно закроется или приложение упадёт во время отправки,
    /// «Открыть» из полосы «Несохранённое письмо» пойдёт через этот черновик (`UpdateItem`, а у уже
    /// отправленного — отказ), а не создаст новый и не отправит письмо второй раз.
    fn sending(draft_id: &str, req: &ComposeRequest, server_id: &str, attachments: Vec<PickedFile>) -> Self {
        Self {
            draft_id: draft_id.to_string(),
            kind: req.kind,
            reference_item_pk: req.reference_item_pk,
            draft_server_id: Some(server_id.to_string()),
            subject: req.subject.trim().to_string(),
            to: req.to.clone(),
            cc: req.cc.clone(),
            bcc: req.bcc.clone(),
            body_html: req.body_html.clone(),
            attachments,
            removed_attachment_ids: req.removed_attachment_ids.clone(),
            importance: req.importance,
            removed_original: req.removed_original.clone(),
            // Отметку «от агента» запись без неё не стирает (`Store::local_draft_save`).
            origin: String::new(),
            created_ms: 0,
            updated_ms: 0,
        }
    }
}

/// Сериализация в JSON с текстом ошибки окна (serde не знает про `CmdResult`).
mod erased_ser {
    pub(super) trait Ser {
        fn to_json(&self) -> super::CmdResult<String>;
    }
    impl<T: serde::Serialize> Ser for T {
        fn to_json(&self) -> super::CmdResult<String> {
            serde_json::to_string(self).map_err(|e| format!("локальный черновик не сериализован: {e}"))
        }
    }
}

/// Итог отправки или сохранения черновика.
#[derive(Debug, Default, Serialize, PartialEq, Eq)]
pub(crate) struct SendReport {
    sent: bool,
    draft_saved: bool,
    /// Исход `SendItem` неизвестен (ответа нет или связь оборвалась после отправки запроса):
    /// письмо могло уйти, повтор из окна дал бы дубль адресатам.
    maybe_sent: bool,
    /// Текст для пользователя, если что-то не вышло после создания черновика.
    message: Option<String>,
    /// Черновик на сервере, если он остался (не отправлено) или сохранён: окно продолжает работать
    /// с ним (автосохранение и «Повторить» идут через `UpdateItem`), а не создаёт второй.
    draft: Option<DraftRef>,
    /// Файловые вложения черновика на сервере после того, как этот вызов их менял (`None` —
    /// не менял или перечитать не вышло): окно сверяет с ними свой список.
    attachments: Option<Vec<DraftAttachmentDto>>,
    /// Файлы запроса (пути), которые уже лежат в черновике на сервере: в списке окна они больше не
    /// локальные. По размеру их не узнать — сервер прибавляет к нему накладные (docs/obkatka.md п. 63).
    placed: Vec<String>,
}

impl SendReport {
    fn with_draft(mut self, draft: DraftRef, attachments: Option<Vec<DraftAttachmentDto>>, placed: Vec<String>) -> Self {
        self.draft = Some(draft);
        self.attachments = attachments;
        self.placed = placed;
        self
    }
}

#[derive(Serialize)]
pub(crate) struct RecipientSuggestionDto {
    name: Option<String>,
    email: String,
    weight: i64,
}

/// Файл из диалога выбора вложений.
#[derive(Serialize, Debug, Clone, Deserialize, PartialEq, Eq)]
pub(crate) struct PickedFile {
    path: String,
    name: String,
    size: u64,
    /// Картинка, вставленная в текст письма (п. 40 обкатки): её `Content-ID`. У файла из списка
    /// вложений поля нет.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cid: Option<String>,
}

/// Картинка в тексте письма из запроса окна: копия в данных приложения и её `Content-ID`.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct InlineImageDto {
    cid: String,
    path: String,
}

// --- чистые функции (без базы и сети) --------------------------------------------------------

/// Похоже ли на почтовый адрес: одно `@`, непустая локальная часть, домен с точкой, без пробелов
/// и разделителей списка. Строже не нужно: сервер сам отвергнет неизвестного адресата.
pub(crate) fn looks_like_email(s: &str) -> bool {
    let s = s.trim();
    let Some((local, domain)) = s.split_once('@') else { return false };
    !local.is_empty()
        && domain.contains('.')
        && !domain.starts_with('.')
        && !domain.ends_with('.')
        && !domain.contains('@')
        && !s.chars().any(|c| c.is_whitespace() || c.is_control() || matches!(c, '<' | '>' | '"' | ',' | ';' | '(' | ')' | '\\' | '/'))
}

/// Тема ответа или пересылки: префикс `RE:`/`FW:` добавляется, только если темы с таким же по
/// смыслу префиксом (в любом регистре, в русском написании) ещё нет. Ответ на пересылку даёт
/// `RE: FW: …`, как в OWA. Для нового письма тема возвращается как есть.
pub(crate) fn subject_with_prefix(kind: ComposeKindDto, original: Option<&str>) -> String {
    const REPLY: &[&str] = &["re:", "ответ:", "отв:"];
    const FORWARD: &[&str] = &["fw:", "fwd:", "пересл:", "пер:"];
    let subject = original.unwrap_or_default().trim();
    let (prefix, known) = match kind {
        ComposeKindDto::New => return subject.to_string(),
        ComposeKindDto::Reply | ComposeKindDto::ReplyAll => ("RE:", REPLY),
        ComposeKindDto::Forward => ("FW:", FORWARD),
    };
    let lower = subject.to_lowercase();
    if known.iter().any(|p| lower.starts_with(p)) {
        return subject.to_string();
    }
    if subject.is_empty() { prefix.to_string() } else { format!("{prefix} {subject}") }
}

/// Получатель для композера из имени и адреса письма: только с адресом SMTP (с `@`); устаревшие
/// адреса EX без `@` окно всё равно не пропустит, а сервер по ним письмо из клиента не примет.
fn compose_recipient(name: Option<&str>, email: Option<&str>) -> Option<ComposeRecipientDto> {
    let email = email?.trim();
    if !email.contains('@') {
        return None;
    }
    let name = name.map(str::trim).filter(|n| !n.is_empty() && *n != email).map(String::from);
    Some(ComposeRecipientDto { name, email: email.to_string() })
}

/// Получатели ответа: «ответить» — отправитель оригинала; «ответить всем» — отправитель и все
/// «Кому» в поле Кому, все «Копия» в поле Копия, без собственных адресов (`own`, в нижнем регистре)
/// и без повторов (без учёта регистра). Если после исключения своих адресов в «Кому» никого не
/// осталось (ответ на собственное письмо), туда возвращается отправитель. Для нового письма и
/// пересылки — пусто.
///
/// `reply_to` — адреса `Reply-To` письма, уже отфильтрованные (`MessageDto::reply_to`: только
/// если заголовок есть и отличается от отправителя): тогда вместо отправителя в «Кому» идут они,
/// как делают OWA и Outlook; сам отправитель в «ответить всем» не добавляется.
pub(crate) fn reply_recipients(kind: ComposeKindDto, from_name: Option<&str>, from_email: Option<&str>, reply_to: &[ParticipantDto], recipients: &[RecipientDto], own: &[String]) -> (Vec<ComposeRecipientDto>, Vec<ComposeRecipientDto>) {
    let senders: Vec<ComposeRecipientDto> = if reply_to.is_empty() {
        compose_recipient(from_name, from_email).into_iter().collect()
    } else {
        reply_to.iter().filter_map(|p| compose_recipient(p.name.as_deref(), p.email.as_deref())).collect()
    };
    match kind {
        ComposeKindDto::New | ComposeKindDto::Forward => (vec![], vec![]),
        ComposeKindDto::Reply => (senders, vec![]),
        ComposeKindDto::ReplyAll => {
            let mut seen: HashSet<String> = own.iter().map(|a| a.trim().to_lowercase()).collect();
            let mut pick = |r: Option<ComposeRecipientDto>| r.filter(|r| seen.insert(r.email.to_lowercase()));
            let mut to: Vec<ComposeRecipientDto> = senders.iter().cloned().filter_map(|s| pick(Some(s))).collect();
            to.extend(recipients.iter().filter(|r| r.kind == 1).filter_map(|r| pick(compose_recipient(r.name.as_deref(), r.email.as_deref()))));
            let cc: Vec<ComposeRecipientDto> = recipients.iter().filter(|r| r.kind == 2).filter_map(|r| pick(compose_recipient(r.name.as_deref(), r.email.as_deref()))).collect();
            if to.is_empty() {
                to.extend(senders);
            }
            (to, cc)
        }
    }
}

/// Проверка размеров вложений до чтения файлов: по одному и вместе.
pub(crate) fn check_sizes(sizes: &[(String, u64)]) -> CmdResult<()> {
    let mut total: u64 = 0;
    for (name, len) in sizes {
        if *len > MAX_ATTACHMENT_BYTES {
            return Err(format!("Файл «{name}» больше лимита {} МиБ", MAX_ATTACHMENT_BYTES / (1024 * 1024)));
        }
        total = total.saturating_add(*len);
        if total > MAX_ATTACHMENTS_TOTAL_BYTES {
            return Err(format!("Вложения вместе больше лимита {} МиБ", MAX_ATTACHMENTS_TOTAL_BYTES / (1024 * 1024)));
        }
    }
    Ok(())
}

/// MIME-тип по расширению для частых случаев; остальное — `application/octet-stream`
/// (сервер и так определяет тип по имени при показе).
pub(crate) fn content_type_for(name: &str) -> &'static str {
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase());
    match ext.as_deref() {
        Some("txt" | "log" | "md") => "text/plain",
        Some("csv") => "text/csv",
        Some("htm" | "html") => "text/html",
        Some("xml") => "text/xml",
        Some("json") => "application/json",
        Some("pdf") => "application/pdf",
        Some("rtf") => "application/rtf",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("bmp") => "image/bmp",
        Some("webp") => "image/webp",
        Some("svg") => "image/svg+xml",
        Some("ico") => "image/x-icon",
        Some("avif") => "image/avif",
        Some("tif" | "tiff") => "image/tiff",
        Some("zip") => "application/zip",
        Some("7z") => "application/x-7z-compressed",
        Some("rar") => "application/vnd.rar",
        Some("doc") => "application/msword",
        Some("docx") => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        Some("xls") => "application/vnd.ms-excel",
        Some("xlsx") => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        Some("ppt") => "application/vnd.ms-powerpoint",
        Some("pptx") => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        Some("eml") => "message/rfc822",
        Some("mp3") => "audio/mpeg",
        Some("mp4") => "video/mp4",
        _ => "application/octet-stream",
    }
}

/// Читает файлы вложений с проверкой: путь есть и это файл, лимиты на файл и на всё вместе.
/// Диск: вызывать из блокирующего потока.
pub(crate) fn load_attachments(paths: &[String]) -> CmdResult<Vec<OutgoingAttachment>> {
    let mut sizes = Vec::with_capacity(paths.len());
    for p in paths {
        let path = Path::new(p.trim());
        let name = path.file_name().and_then(|n| n.to_str()).filter(|n| !n.is_empty()).ok_or_else(|| "У вложения нет имени файла".to_string())?.to_string();
        let meta = std::fs::metadata(path).map_err(|_| format!("Файл «{name}» не найден"))?;
        if !meta.is_file() {
            return Err(format!("«{name}» — не файл"));
        }
        sizes.push((name, meta.len()));
    }
    check_sizes(&sizes)?;
    let mut out = Vec::with_capacity(paths.len());
    for (p, (name, _)) in paths.iter().zip(sizes) {
        let bytes = std::fs::read(p.trim()).map_err(|e| {
            warn!(error = %e, "вложение не прочитано");
            format!("Не удалось прочитать файл «{name}»")
        })?;
        out.push(OutgoingAttachment { content_id: None, content_type: Some(content_type_for(&name).to_string()), name, bytes });
    }
    // Размер мог вырасти между `metadata` и `read`.
    check_sizes(&out.iter().map(|a| (a.name.clone(), a.bytes.len() as u64)).collect::<Vec<_>>())?;
    Ok(out)
}

/// Получатели запроса в участников письма с проверкой формата адреса.
fn participants(rs: &[ComposeRecipientDto]) -> CmdResult<Vec<Participant>> {
    rs.iter()
        .map(|r| {
            let email = r.email.trim();
            if !looks_like_email(email) {
                return Err(format!("Адрес «{email}» не похож на почтовый"));
            }
            let name = r.name.as_deref().map(str::trim).filter(|n| !n.is_empty()).map(String::from);
            Ok(Participant { name, email: Some(email.to_string()), routing_type: Some("SMTP".into()) })
        })
        .collect()
}

/// Исходящее письмо из запроса окна: адреса проверены, тело очищено (ссылки `cid:` на инлайновые
/// вложения черновика остаются). `require_recipient` — для отправки нужен хотя бы один
/// получатель; черновик можно сохранить и без него.
pub(crate) fn outgoing(req: &ComposeRequest, require_recipient: bool) -> CmdResult<OutgoingMessage> {
    let to = participants(&req.to)?;
    let cc = participants(&req.cc)?;
    let bcc = participants(&req.bcc)?;
    if require_recipient && to.is_empty() && cc.is_empty() && bcc.is_empty() {
        return Err("Укажите хотя бы одного получателя".into());
    }
    let body_html = crate::sanitize_keep_cid(&req.body_html);
    Ok(OutgoingMessage { to, cc, bcc, subject: req.subject.trim().to_string(), body_html, importance: req.importance })
}

/// Идентификатор черновика из запроса; пустая строка — «черновика на сервере нет».
fn draft_id_of(req: &ComposeRequest) -> Option<String> {
    req.draft_server_id.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(String::from)
}

/// Локальный черновик композера из запроса; пустая строка — «нет».
fn local_id_of(req: &ComposeRequest) -> Option<&str> {
    req.local_draft_id.as_deref().map(str::trim).filter(|s| !s.is_empty())
}

/// `AttachmentId` убранных вложений: без пустых и повторов, порядок сохранён.
fn removed_ids(req: &ComposeRequest) -> Vec<String> {
    let mut seen = HashSet::new();
    req.removed_attachment_ids.iter().map(|s| s.trim()).filter(|s| !s.is_empty() && seen.insert(s.to_string())).map(String::from).collect()
}

/// На сколько байт размер вложения на сервере бывает больше самого файла. У вложения черновика
/// Exchange считает вместе с содержимым и его свойства (имя — несколько раз): на пробе 16.12.2026 —
/// плюс 240–276 байт; при имени в 255 знаков набегает около тысячи.
const SIZE_OVERHEAD: i64 = 4096;

/// Есть ли файл среди вложений черновика на сервере.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Seen {
    /// Нет: файл надо приложить.
    New,
    /// Уже приложен: то же имя и тот же размер, а у картинки текста письма — тот же `Content-ID`.
    Same,
    /// Имя то же, размер больше на накладные (`SIZE_OVERHEAD`): это может быть и другая версия
    /// файла, поэтому решает содержимое этих вложений.
    Maybe(Vec<String>),
}

/// Сверка файлов с вложениями черновика по именам и размерам: повтор после неудачной отправки или
/// оборванной загрузки не должен приложить загруженное второй раз. Одно вложение — не больше
/// одного файла: два одинаковых файла автор мог приложить нарочно.
fn seen_on_server(files: &[OutgoingAttachment], on_server: &[AttachmentMeta]) -> Vec<Seen> {
    let mut taken: HashSet<&str> = HashSet::new();
    files
        .iter()
        .map(|f| {
            // Картинка текста письма уже на сервере, если там есть встроенное вложение с её Content-ID.
            if let Some(cid) = &f.content_id {
                let cid = crate::normalize_cid(cid);
                let there = on_server.iter().any(|a| a.content_id.as_deref().is_some_and(|c| crate::normalize_cid(c) == cid));
                return if there { Seen::Same } else { Seen::New };
            }
            let (name, len) = (f.name.to_lowercase(), f.bytes.len() as i64);
            let namesakes = || on_server.iter().filter(|a| !a.is_inline && !taken.contains(a.id.as_str()) && a.name.as_deref().is_some_and(|n| n.to_lowercase() == name));
            if let Some(a) = namesakes().find(|a| a.size == Some(len)) {
                taken.insert(&a.id);
                return Seen::Same;
            }
            let near: Vec<String> = namesakes().filter(|a| a.size.is_none_or(|s| s > len && s - len <= SIZE_OVERHEAD)).map(|a| a.id.clone()).collect();
            if near.is_empty() { Seen::New } else { Seen::Maybe(near) }
        })
        .collect()
}

/// Сверка с вложениями черновика на сервере (см. `reconcile`): какие файлы там уже есть (убираемые
/// вложения не в счёт) и какие из убранных вложений там ещё есть. `originals` — убранные из
/// пересылки вложения исходного письма (имя и размер): их `AttachmentId` находится здесь же.
fn reconcile_with(on_server: &[AttachmentMeta], mut removed: Vec<String>, originals: &[(String, Option<i64>)], files: &[OutgoingAttachment]) -> (Vec<Seen>, Vec<String>) {
    for id in original_ids(on_server, originals) {
        if !removed.contains(&id) {
            removed.push(id);
        }
    }
    let kept: Vec<AttachmentMeta> = on_server.iter().filter(|a| !removed.contains(&a.id)).cloned().collect();
    let removed = removed.into_iter().filter(|id| on_server.iter().any(|a| &a.id == id)).collect();
    (seen_on_server(files, &kept), removed)
}

/// Вложения черновика пересылки, совпавшие с убранными вложениями исходного письма (п. 42 обкатки):
/// имя без учёта регистра и размер, а если размер не совпал — по одному имени, когда вложение с
/// таким именем одно, или по размеру с накладными сервера (`SIZE_OVERHEAD`), когда такое одно. Каждое вложение черновика — не больше одного раза. Не нашлось — его в
/// черновике уже нет (убрано раньше или в OWA).
fn original_ids(on_server: &[AttachmentMeta], originals: &[(String, Option<i64>)]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for (name, size) in originals {
        let name = name.to_lowercase();
        let free: Vec<&AttachmentMeta> = on_server.iter().filter(|a| !a.is_inline && !out.contains(&a.id) && a.name.as_deref().is_some_and(|n| n.to_lowercase() == name)).collect();
        let near: Vec<&&AttachmentMeta> = free.iter().filter(|a| a.size.zip(*size).is_some_and(|(s, o)| (s - o).abs() <= SIZE_OVERHEAD)).collect();
        let hit = free.iter().find(|a| size.is_some() && a.size == *size).or(if free.len() == 1 { free.first() } else { None }).or(if near.len() == 1 { Some(near[0]) } else { None });
        if let Some(a) = hit {
            out.push(a.id.clone());
        }
    }
    out
}

/// Вложения исходного письма, убранные из пересылки (п. 42 обкатки): имя и размер по базе. Только
/// у пересылки и только вложения самого исходного письма, без картинок его текста.
fn removed_originals(store: &Store, req: &ComposeRequest) -> Vec<(String, Option<i64>)> {
    let (ComposeKindDto::Forward, Some(reference)) = (req.kind, req.reference_item_pk) else { return Vec::new() };
    req.removed_original
        .iter()
        .filter_map(|pk| match store.attachment(*pk) {
            Ok(Some(a)) if a.item_pk == reference && !a.is_inline => a.name.map(|n| (n, a.size)),
            Ok(_) => None,
            Err(e) => {
                warn!(error = %e, "убранное вложение исходного письма не прочитано из базы");
                None
            }
        })
        .collect()
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// «Имя <адрес>», только адрес или только имя; пусто, если нет ни того, ни другого.
fn person_label(name: Option<&str>, email: Option<&str>) -> String {
    let name = name.map(str::trim).filter(|n| !n.is_empty());
    let email = email.map(str::trim).filter(|e| !e.is_empty());
    match (name, email) {
        (Some(n), Some(e)) if n != e => format!("{n} <{e}>"),
        (_, Some(e)) => e.to_string(),
        (Some(n), None) => n.to_string(),
        (None, None) => String::new(),
    }
}

/// Цитата оригинала под текстом ответа или пересылки при обновлении черновика: шапка (от кого,
/// когда, кому, копия, тема) и тело оригинала. Тело `body_html` уже очищено, остальное — текст,
/// он экранируется. Пустые «Кому» и «Копия» в шапку не попадают.
pub(crate) fn quote_html(from: &str, sent: Option<&str>, to: &str, cc: &str, subject: &str, body_html: &str) -> String {
    let mut head = format!("<b>От:</b> {}", esc(from));
    if let Some(sent) = sent {
        head.push_str(&format!("<br><b>Отправлено:</b> {}", esc(sent)));
    }
    if !to.is_empty() {
        head.push_str(&format!("<br><b>Кому:</b> {}", esc(to)));
    }
    if !cc.is_empty() {
        head.push_str(&format!("<br><b>Копия:</b> {}", esc(cc)));
    }
    head.push_str(&format!("<br><b>Тема:</b> {}", esc(subject)));
    format!("<hr><div>{head}</div><br><div>{body_html}</div>")
}

// --- база ----------------------------------------------------------------------------------

/// Сколько держится посчитанный список своих адресов: он меняется раз в годы, а считается проходом
/// по всем «Отправленным» (десятки тысяч писем) — на каждое открытие композера и «Совета» это лишнее.
const OWN_ADDRESSES_TTL: Duration = Duration::from_secs(600);

/// Свои адреса учётной записи с моментом подсчёта. Пустой список не запоминается: он бывает, пока
/// «Отправленные» ещё не синхронизированы.
static OWN_ADDRESSES: std::sync::Mutex<Option<(AccountId, Instant, Vec<String>)>> = std::sync::Mutex::new(None);

/// Собственные адреса: самые частые отправители в «Отправленных» плюс логин, если он адрес;
/// в нижнем регистре, без повторов.
pub(crate) fn own_addresses_of(store: &Store, account: AccountId, user: &str) -> CmdResult<Vec<String>> {
    let cached = OWN_ADDRESSES.lock().unwrap_or_else(|p| p.into_inner()).as_ref().filter(|(a, at, _)| *a == account && at.elapsed() < OWN_ADDRESSES_TTL).map(|(_, _, list)| list.clone());
    let mut out = match cached {
        Some(list) => list,
        None => {
            let list = store.own_addresses(account).map_err(err)?;
            if !list.is_empty() {
                *OWN_ADDRESSES.lock().unwrap_or_else(|p| p.into_inner()) = Some((account, Instant::now(), list.clone()));
            }
            list
        }
    };
    let login = user.trim().to_lowercase();
    if login.contains('@') && !out.contains(&login) {
        out.push(login);
    }
    Ok(out)
}

fn signature_of(store: &Store, account: AccountId) -> CmdResult<SignatureDto> {
    let html = store.get_state(account, SIGNATURE_HTML_KEY).map_err(err)?.unwrap_or_default();
    let auto_add = store.get_state(account, SIGNATURE_AUTO_KEY).map_err(err)?.as_deref() == Some("1");
    Ok(SignatureDto { html, auto_add })
}

fn store_signature(store: &Store, account: AccountId, sig: &SignatureDto) -> CmdResult<()> {
    store.set_state(account, SIGNATURE_HTML_KEY, Some(&sig.html)).map_err(err)?;
    store.set_state(account, SIGNATURE_AUTO_KEY, Some(if sig.auto_add { "1" } else { "0" })).map_err(err)
}

/// Вид письма для транспорта: у ответа и пересылки — идентификатор оригинала из базы. Если
/// черновик уже на сервере (`existing`), вид для его обновления не нужен и удалённый оригинал
/// здесь не мешает — вид становится `New`; цитату без оригинала не собрать, это решает `append_quote`.
fn compose_kind(store: &Store, kind: ComposeKindDto, reference_item_pk: Option<i64>, existing: bool) -> CmdResult<ComposeKind> {
    if !kind.needs_reference() {
        return Ok(ComposeKind::New);
    }
    let pk = match reference_item_pk {
        Some(pk) => pk,
        None if existing => return Ok(ComposeKind::New),
        None => return Err("Не указано исходное письмо".to_string()),
    };
    let reference = match store.item_ref(pk).map_err(err)? {
        Some(r) => r.id,
        None if existing => {
            warn!(reference_pk = pk, "исходное письмо удалено, черновик уже на сервере: вид для его обновления не нужен");
            return Ok(ComposeKind::New);
        }
        None => return Err("Исходное письмо удалено".to_string()),
    };
    Ok(match kind {
        ComposeKindDto::Reply => ComposeKind::Reply { reference },
        ComposeKindDto::ReplyAll => ComposeKind::ReplyAll { reference },
        ComposeKindDto::Forward => ComposeKind::Forward { reference },
        ComposeKindDto::New => ComposeKind::New,
    })
}

/// Всё, что нужно транспорту: вид, письмо, файлы (прочитаны в блокирующем потоке).
async fn prepare(state: &AppState, req: &ComposeRequest, require_recipient: bool) -> CmdResult<(ComposeKind, OutgoingMessage, Vec<OutgoingAttachment>)> {
    let kind = compose_kind(&state.store, req.kind, req.reference_item_pk, draft_id_of(req).is_some())?;
    let msg = outgoing(req, require_recipient)?;
    let paths = req.attachments.clone();
    let inline = referenced_inline(req)?;
    let files = if paths.is_empty() && inline.is_empty() { Vec::new() } else { tauri::async_runtime::spawn_blocking(move || load_outgoing(&paths, &inline)).await.map_err(err)?? };
    Ok((kind, msg, files))
}

/// Картинки текста письма, которые ещё есть в тексте: `(путь, Content-ID)`. Убранная из текста
/// картинка на сервер не уходит. `Content-ID` — только из букв, цифр и `. _ @ -`: его придумывает
/// окно, и в запрос он должен попасть как есть.
fn referenced_inline(req: &ComposeRequest) -> CmdResult<Vec<(String, String)>> {
    let mut out = Vec::new();
    for i in &req.inline_images {
        let cid = i.cid.trim();
        if cid.is_empty() || cid.len() > 120 || !cid.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '@' | '-')) {
            return Err("У картинки письма неверный идентификатор".into());
        }
        if req.body_html.contains(&format!("cid:{cid}")) && !out.iter().any(|(_, c): &(String, String)| c == cid) {
            out.push((i.path.clone(), cid.to_string()));
        }
    }
    Ok(out)
}

/// Файлы вложений и картинки текста письма одним списком (сначала файлы): размеры проверяются
/// вместе, у картинок проставлен `Content-ID`.
pub(crate) fn load_outgoing(paths: &[String], inline: &[(String, String)]) -> CmdResult<Vec<OutgoingAttachment>> {
    let all: Vec<String> = paths.iter().cloned().chain(inline.iter().map(|(p, _)| p.clone())).collect();
    let mut out = load_attachments(&all)?;
    for (file, (_, cid)) in out[paths.len()..].iter_mut().zip(inline) {
        file.content_id = Some(cid.clone());
    }
    Ok(out)
}

/// Черновик из локальной базы: заголовок, получатели, файлы и тело, если оно есть полностью.
struct LocalDraft {
    id: ItemId,
    subject: String,
    to: Vec<ComposeRecipientDto>,
    cc: Vec<ComposeRecipientDto>,
    bcc: Vec<ComposeRecipientDto>,
    /// Полное тело вместе с цитатой, очищенное, с исходными `cid:`; `None` — локального тела нет
    /// или оно обрезано.
    body_html: Option<String>,
    /// Файловые вложения (без инлайновых картинок тела).
    files: Vec<AttachmentRow>,
    /// Инлайновые картинки из кэша для показа в редакторе (`DraftInfoDto::inline_images`).
    inline_images: HashMap<String, String>,
    importance: Importance,
}

/// Получатели одного вида из строк базы (1 — Кому, 2 — Копия, 3 — Скрытая); без адреса SMTP не берутся.
fn recipients_of(rows: &[RecipientRow], kind: i64) -> Vec<ComposeRecipientDto> {
    rows.iter().filter(|r| r.kind == kind).filter_map(|r| compose_recipient(r.name.as_deref(), r.email.as_deref())).collect()
}

fn local_draft(store: &Store, item_pk: i64) -> CmdResult<LocalDraft> {
    const GONE: &str = "Черновик удалён";
    let item = store.item_ref(item_pk).map_err(err)?.ok_or_else(|| GONE.to_string())?;
    let head = store.message_head(item_pk).map_err(err)?.ok_or_else(|| GONE.to_string())?;
    if !head.is_draft {
        return Err("Это письмо не черновик".into());
    }
    // Контакт, встреча и задача тоже приходят с `IsDraft` (никогда не отправлялись): в композере их
    // сохранение переписало бы элемент полями письма.
    if !aiowa_core::ItemKind::of(head.item_class.as_deref(), true).is_mail() {
        return Err("Это не письмо: в композере открываются только черновики писем".into());
    }
    let rows = store.recipients(item_pk).map_err(err)?;
    // Правится полное тело: UniqueBody у ответа обрезан до нового текста, а в черновике нужна и цитата.
    let body = store.message_body(item_pk).map_err(err)?.filter(|b| !b.is_truncated);
    let (atts, _) = prepare_attachments(store, item_pk, None)?;
    // Ссылки cid: остаются в теле: при сохранении они должны уйти на сервер как были, а не data:.
    let body_html = body.and_then(|b| match (b.full, b.body_type) {
        (Some(html), BodyType::Html) => Some(crate::sanitize_keep_cid(&html)),
        (Some(text), BodyType::Text) => Some(crate::text_to_html(&text)),
        (None, _) => None,
    });
    let inline_images = inline_preview_urls(&atts);
    Ok(LocalDraft {
        importance: head.importance.as_deref().map(Importance::parse).unwrap_or_default(),
        id: item.id,
        subject: head.subject.unwrap_or_default(),
        to: recipients_of(&rows, 1),
        cc: recipients_of(&rows, 2),
        bcc: recipients_of(&rows, 3),
        body_html,
        files: atts.into_iter().filter(|a| !a.is_inline).collect(),
        inline_images,
    })
}

/// Адреса для показа инлайновых картинок черновика в редакторе: нормализованный `cid` → адрес
/// протокола `aiowa-att` (только файлы, уже лежащие в кэше).
fn inline_preview_urls(rows: &[AttachmentRow]) -> HashMap<String, String> {
    rows.iter()
        .filter(|a| a.is_inline && a.local_path.is_some())
        .filter_map(|a| {
            let key = crate::normalize_cid(a.content_id.as_deref()?);
            (!key.is_empty()).then(|| (key, crate::preview::preview_url(a.attachment_pk)))
        })
        .collect()
}

/// Цитата оригинала из письма, прочитанного с сервера с полным телом (`ItemFetchShape::WithFullBody`):
/// шапка (от кого, когда, кому, копия, тема) и тело вместе с историей переписки. Ссылки `cid:`
/// остаются как есть — они указывают на инлайновые вложения, которые сервер скопировал в черновик
/// при создании; `data:` не подставляется. Полного тела нет или оно обрезано — ошибка: черновик не
/// должен уйти без цитаты или с обрезанной.
pub(crate) fn quote_from_full(m: &MessageFull) -> CmdResult<String> {
    const NO_BODY: &str = "Сервер не отдал полный текст исходного письма — цитату не собрать, черновик не обновлён";
    let body = m.body.as_ref().ok_or(NO_BODY)?;
    if body.is_truncated {
        return Err("Исходное письмо слишком большое: цитата в черновике была бы обрезана, черновик не обновлён".into());
    }
    let raw = body.full_body.as_deref().ok_or(NO_BODY)?;
    let html = match body.body_type {
        BodyType::Html => crate::sanitize_keep_cid(raw),
        BodyType::Text => crate::text_to_html(raw),
    };
    let list = |ps: &[Participant]| ps.iter().map(|p| person_label(p.name.as_deref(), p.email.as_deref())).filter(|s| !s.is_empty()).collect::<Vec<_>>().join("; ");
    let sent = m.meta.sent_at.or(m.meta.received_at).map(|t| t.to_zoned(jiff::tz::TimeZone::system()).strftime("%d.%m.%Y %H:%M").to_string());
    let from = m.meta.from.as_ref().map(|p| person_label(p.name.as_deref(), p.email.as_deref())).unwrap_or_default();
    Ok(quote_html(&from, sent.as_deref(), &list(&m.to), &list(&m.cc), m.meta.subject.as_deref().unwrap_or_default(), &html))
}

/// Убирает черновик из локальной базы сразу, не дожидаясь синхронизации «Черновиков»: окно
/// получает `items-changed`. Если черновика в базе нет (создан автосохранением и ещё не
/// синхронизирован) — ничего.
fn drop_local_draft(app: &AppHandle, store: &Store, account: AccountId, server_id: &str) {
    let Ok(Some((pk, false))) = store.item_pk_by_server_id(account, server_id) else { return };
    let folder_pk = store.item_ref(pk).ok().flatten().map(|r| r.folder_pk);
    match store.mark_deleted_local(&[pk]) {
        Ok(conversations) => crate::write::emit_items_changed(app, conversations, folder_pk.into_iter().collect()),
        Err(e) => warn!(error = %e, "не удалось убрать черновик из локальной базы"),
    }
}

// --- сеть ----------------------------------------------------------------------------------

/// Один сетевой шаг под таймаутом: ошибка транспорта сбрасывает мёртвую сессию и превращается
/// в отказ для окна (`ComposeFail`). В журнале — шаг, длительность и цепочка причин.
async fn step<T>(sync: &SyncState, what: &'static str, limit: Duration, fut: impl Future<Output = aiowa_transport::Result<T>>) -> Result<T, ComposeFail> {
    let started = Instant::now();
    match tokio::time::timeout(limit, fut).await {
        Ok(Ok(v)) => {
            debug!(step = what, ms = started.elapsed().as_millis() as u64, "шаг композера");
            Ok(v)
        }
        Ok(Err(e)) => {
            warn!(step = what, ms = started.elapsed().as_millis() as u64, error = %e.chain(), "шаг композера отклонён");
            sync.invalidate_on(&e).await;
            Err(step_fail(what, &e))
        }
        Err(_) => {
            warn!(step = what, limit_s = limit.as_secs(), "шаг композера не уложился в таймаут");
            Err(ComposeFail::timed_out(limit))
        }
    }
}

/// Отказ шага для окна. `UpdateItem` черновика, которого на сервере нет, — не голый код, а что
/// могло случиться: черновик удалён или письмо уже ушло (окно закрылось во время отправки, и
/// письмо открыто из полосы «Несохранённое письмо»); новое письмо из того же текста стало бы дублем.
fn step_fail(what: &str, e: &TransportError) -> ComposeFail {
    match e {
        TransportError::Server { code, .. } if what == "UpdateItem" && code == ITEM_NOT_FOUND => ComposeFail::fixed(DRAFT_GONE),
        _ => ComposeFail::from_transport(e),
    }
}

/// Черновик остался на сервере, дальше не вышло.
fn kept(why: String) -> SendReport {
    SendReport { draft_saved: true, message: Some(format!("{DRAFT_KEPT}. {why}")), ..SendReport::default() }
}

/// `SendItem` ушёл, а исход неизвестен: сказать «не отправлено» было бы неправдой, а повтор —
/// возможным дублем. Окно по `maybe_sent` не предлагает «Повторить» и не автосохраняет.
fn maybe_sent(why: String) -> SendReport {
    SendReport { sent: false, draft_saved: true, maybe_sent: true, message: Some(format!("{why}, исход отправки неизвестен. Проверьте «Отправленные»: если письма там нет, черновик остался в «Черновиках»")), ..SendReport::default() }
}

/// Ссылка на черновик для окна; `item_pk` — если синхронизация уже принесла его в базу.
fn draft_ref(state: &AppState, id: &ItemId) -> DraftRef {
    let item_pk = state.store.item_pk_by_server_id(state.account, &id.id).ok().flatten().and_then(|(pk, deleted)| (!deleted).then_some(pk));
    DraftRef { server_id: id.id.clone(), change_key: id.change_key.clone(), item_pk }
}

/// Файловые вложения черновика на сервере после того, как их меняли: окно сверяет с ними свой
/// список (загруженные файлы становятся серверными, удалённые пропадают). Не вышло — `None`:
/// окно оставляет свой список, а следующий вызов сверится с сервером сам (`reconcile`).
async fn server_files(sync: &SyncState, transport: &impl MailTransport, item: &ItemId) -> Option<Vec<DraftAttachmentDto>> {
    match step(sync, "GetItem", REREAD_TIMEOUT, transport.get_draft(item)).await {
        Ok(draft) => Some(draft.file_attachments().map(|a| DraftAttachmentDto::of(a, None)).collect()),
        Err(why) => {
            warn!(why = %why.message, "вложения черновика не перечитаны после изменения");
            None
        }
    }
}

/// Дописывает к телу обновляемого черновика цитату оригинала (ответ, ответ всем, пересылка):
/// `UpdateItem` заменяет тело целиком, а сервер цитирует только при создании. Цитата — из
/// `original_quote`. Не вышло (сервер не ответил, оригинала больше нет) — ошибка: без цитаты
/// черновик не обновляется, иначе тело с цитатой сервера молча заменилось бы одним новым текстом.
/// Текст при этом остаётся в окне и в локальном черновике.
async fn append_quote(state: &AppState, sync: &SyncState, transport: &impl MailTransport, cs: &ComposeState, req: &ComposeRequest, msg: &mut OutgoingMessage) -> Result<(), ComposeFail> {
    let (true, Some(pk), false) = (req.kind.needs_reference(), req.reference_item_pk, req.without_quote) else { return Ok(()) };
    let quote = original_quote(state, sync, transport, cs, pk).await?;
    msg.body_html.push_str(&quote);
    Ok(())
}

/// Цитата оригинала `pk` из памяти или с сервера: тело читается полностью (`ItemNormalizedBody`:
/// в базе только `UniqueBody`, без истории переписки) и запоминается в `ComposeState`.
async fn original_quote(state: &AppState, sync: &SyncState, transport: &impl MailTransport, cs: &ComposeState, pk: i64) -> Result<Arc<String>, ComposeFail> {
    if let Some(q) = cs.cached_quote(pk) {
        return Ok(q);
    }
    let reference = quote_reference(&state.store, pk)?;
    let got = step(sync, "GetItem", CREATE_TIMEOUT, transport.get_items(std::slice::from_ref(&reference), ItemFetchShape::WithFullBody)).await?;
    let q = Arc::new(quote_of(pk, got.into_iter().next())?);
    cs.remember_quote(pk, q.clone());
    Ok(q)
}

/// Идентификатор оригинала для цитаты; удалён в базе — отказ без повтора.
fn quote_reference(store: &Store, pk: i64) -> Result<ItemId, ComposeFail> {
    match store.item_ref(pk).map_err(err)? {
        Some(r) => Ok(r.id),
        None => {
            warn!(reference_pk = pk, "исходное письмо удалено: цитату не собрать, черновик не обновляется");
            Err(ComposeFail::original_gone())
        }
    }
}

/// Цитата из ответа `GetItem` оригинала. Оригинала нет на сервере (`ErrorItemNotFound`: удалён или
/// перенесён в другом клиенте) — отказ без повтора; другой отказ или пустой ответ — с повтором.
fn quote_of(pk: i64, got: Option<ItemResult>) -> Result<String, ComposeFail> {
    match got {
        Some(ItemResult::Ok(m)) => Ok(quote_from_full(&m)?),
        Some(ItemResult::Failed { code, .. }) if code == ITEM_NOT_FOUND => {
            warn!(reference_pk = pk, "исходного письма нет на сервере: цитату не собрать, черновик не обновляется");
            Err(ComposeFail::original_gone())
        }
        Some(ItemResult::Failed { code, .. }) => Err(ComposeFail::retryable(format!("Исходное письмо не прочитано с сервера ({code}) — цитату не собрать, черновик не обновлён"))),
        None => Err(ComposeFail::retryable("Сервер не вернул исходное письмо — цитату не собрать, черновик не обновлён")),
    }
}

/// Ход загрузки вложений для окна (п. 39 обкатки): байты файлов, отданные на отправку, и их сумма.
#[derive(Debug, Clone, Copy, Serialize)]
pub(crate) struct UploadProgressDto {
    sent: u64,
    total: u64,
}

/// Отчёт транспорта о загрузке вложений — в канал окна: не чаще раза в 100 мс, конец — всегда.
fn upload_reporter(channel: Channel<UploadProgressDto>) -> UploadProgress {
    let last = std::sync::Mutex::new(None::<Instant>);
    Arc::new(move |sent, total| {
        let mut last = last.lock().unwrap_or_else(|p| p.into_inner());
        if sent >= total || last.is_none_or(|t| t.elapsed() >= Duration::from_millis(100)) {
            *last = Some(Instant::now());
            let _ = channel.send(UploadProgressDto { sent, total });
        }
    })
}

/// Куда писать письмо (`write_draft`): `existing` — черновик уже на сервере (иначе создаётся новый),
/// `progress` — отчёт о загрузке вложений.
struct DraftWrite<'a> {
    existing: Option<&'a str>,
    progress: UploadProgress,
}

/// Чем кончилась запись черновика с вложениями (`write_draft`), если не всем.
enum DraftFailure {
    /// Черновика на сервере нет или он не обновлён: ошибка команды.
    Before(ComposeFail),
    /// Черновик есть (`id`), а с вложениями не вышло; `touched` — вложения могли измениться,
    /// `placed` — файлы запроса, которые уже на сервере.
    After { id: ItemId, why: String, touched: bool, placed: Vec<String> },
}

/// Записать письмо в черновик на сервере вместе с вложениями: нового — `CreateItem`, существующего
/// (`existing`) и найденного после оборванного `CreateItem` — цитата у ответа и `UpdateItem`
/// (`rewrite_draft`); затем сверка с сервером, новые файлы и удаление убранных. `prepared` — то,
/// что вернул `prepare`: сначала файлы запроса, за ними картинки текста. Файлы уходят по одному,
/// ключ черновика запоминается после каждого шага. Возвращает черновик и признак, что список
/// вложений надо перечитать; удача — все файлы запроса уже на сервере.
async fn write_draft(state: &AppState, sync: &SyncState, transport: &impl MailTransport, cs: &ComposeState, req: &ComposeRequest, prepared: (ComposeKind, OutgoingMessage, Vec<OutgoingAttachment>), how: DraftWrite<'_>) -> Result<(ItemId, bool), DraftFailure> {
    let (kind, mut msg, files) = prepared;
    let DraftWrite { existing, progress } = how;
    let target = match existing {
        Some(sid) => DraftTarget::Existing(cs.item_id(sid)),
        None => create_draft_fresh(state, sync, transport, cs, kind, &msg, req).await.map_err(DraftFailure::Before)?,
    };
    // Убранные из пересылки вложения оригинала (п. 42): сервер только что скопировал их в черновик,
    // поэтому и новый черновик сверяется с сервером.
    let originals = removed_originals(&state.store, req);
    let unplaced = |id: &ItemId, why: String| DraftFailure::After { id: id.clone(), why, touched: false, placed: Vec::new() };
    let (mut current, known, removed) = match target {
        DraftTarget::Created(draft) if originals.is_empty() => {
            cs.remember(&draft);
            (draft, vec![false; files.len()], Vec::new())
        }
        DraftTarget::Created(draft) => {
            cs.remember(&draft);
            let (known, removed) = reconcile(sync, transport, &draft, removed_ids(req), &originals, &files).await.map_err(|why| unplaced(&draft, why))?;
            (draft, known, removed)
        }
        DraftTarget::Existing(item) => {
            let current = rewrite_draft(state, sync, transport, cs, req, &mut msg, &item).await.map_err(DraftFailure::Before)?;
            let (known, removed) = reconcile(sync, transport, &current, removed_ids(req), &originals, &files).await.map_err(|why| unplaced(&current, why))?;
            (current, known, removed)
        }
    };
    // Файл, который нашёлся на сервере, тоже меняет список окна: там он ещё локальный.
    let touched = !files.is_empty() || !removed.is_empty();
    let mut placed: Vec<String> = req.attachments.iter().zip(&known).filter(|(_, known)| **known).map(|(path, _)| path.clone()).collect();
    let total: u64 = files.iter().zip(&known).filter(|(_, known)| !**known).map(|(f, _)| f.bytes.len() as u64).sum();
    let mut done: u64 = 0;
    for (i, f) in files.iter().enumerate().filter(|(i, _)| !known[*i]) {
        let (report, base) = (progress.clone(), done);
        let part: UploadProgress = Arc::new(move |sent, _| report(base + sent, total));
        match step(sync, "CreateAttachment", ATTACH_TIMEOUT, transport.add_attachments(&current, std::slice::from_ref(f), Some(part))).await {
            Ok(id) => {
                cs.remember(&id);
                current = id;
                done += f.bytes.len() as u64;
                placed.extend(req.attachments.get(i).cloned());
            }
            Err(why) => return Err(DraftFailure::After { id: current, why: why.message, touched, placed }),
        }
    }
    if !removed.is_empty() {
        match step(sync, "DeleteAttachment", CREATE_TIMEOUT, transport.delete_attachments(&removed)).await {
            Ok(id) => {
                cs.remember(&id);
                current = id;
            }
            Err(why) => return Err(DraftFailure::After { id: current, why: why.message, touched, placed }),
        }
    }
    Ok((current, touched))
}

/// Черновик, в который пишется письмо.
enum DraftTarget {
    /// Только что создан `CreateItem`: текст в нём текущий, вложений ещё нет.
    Created(ItemId),
    /// Уже есть на сервере: существующий или найденный после `CreateItem` с неизвестным исходом (в
    /// нём текст той попытки, а не текущий). Текущий текст пишется `rewrite_draft`.
    Existing(ItemId),
}

/// Текущее письмо в черновик на сервере: цитата у ответа и пересылки (`append_quote`) и
/// `UpdateItem`. После удачной записи у композера есть свой черновик — оборванные попытки
/// `CreateItem` больше не ищутся.
async fn rewrite_draft(state: &AppState, sync: &SyncState, transport: &impl MailTransport, cs: &ComposeState, req: &ComposeRequest, msg: &mut OutgoingMessage, item: &ItemId) -> Result<ItemId, ComposeFail> {
    append_quote(state, sync, transport, cs, req, msg).await?;
    let current = step(sync, "UpdateItem", CREATE_TIMEOUT, transport.update_draft(item, msg)).await?;
    cs.remember(&current);
    cs.clear_lost(local_id_of(req));
    Ok(current)
}

/// Тот же вид письма с другим идентификатором оригинала.
fn with_reference(kind: ComposeKind, reference: ItemId) -> ComposeKind {
    match kind {
        ComposeKind::New => ComposeKind::New,
        ComposeKind::Reply { .. } => ComposeKind::Reply { reference },
        ComposeKind::ReplyAll { .. } => ComposeKind::ReplyAll { reference },
        ComposeKind::Forward { .. } => ComposeKind::Forward { reference },
    }
}

/// Текущий идентификатор оригинала с сервера (`GetItem` только с идентификатором). Ключ в базе
/// бывает усечённым (после нашей же пометки «прочитано») или устаревшим (письмо изменили в OWA,
/// на него уже ответили): с таким `ReferenceItemId` сервер отвечает `ErrorStaleObject`
/// (docs/obkatka.md п. 19). Полный ключ записывается в базу.
async fn fresh_reference(state: &AppState, sync: &SyncState, transport: &impl MailTransport, pk: i64) -> Result<ItemId, ComposeFail> {
    let stored = state.store.item_ref(pk).map_err(err)?.ok_or_else(|| "Исходное письмо удалено".to_string())?.id;
    let mut got = step(sync, "GetItem", REREAD_TIMEOUT, transport.refresh_item_ids(std::slice::from_ref(&stored))).await?;
    match got.pop() {
        Some(WriteResult::Ok { id }) => {
            info!(reference_pk = pk, stored_ck_len = stored.change_key_len(), fresh_ck_len = id.change_key_len(), "ключ исходного письма перечитан");
            if id.has_full_change_key()
                && let Err(e) = state.store.update_item_id(pk, &id)
            {
                warn!(reference_pk = pk, error = %e, "перечитанный ключ не записан в базу");
            }
            Ok(id)
        }
        Some(WriteResult::Failed { code, .. }) if code == ITEM_NOT_FOUND => Err(ComposeFail::fixed("Исходное письмо удалено на сервере")),
        Some(WriteResult::Failed { code, message, .. }) => {
            warn!(reference_pk = pk, code, message = %message, "сервер не отдал идентификатор исходного письма");
            Err(ComposeFail::retryable(format!("Исходное письмо не прочитано с сервера ({code})")))
        }
        None => Err(ComposeFail::retryable("Сервер не вернул идентификатор исходного письма")),
    }
}

/// Код отказа сервера «письма нет».
const ITEM_NOT_FOUND: &str = "ErrorItemNotFound";

/// `CreateItem` черновика. У ответа и пересылки ключ оригинала (`reference_item_pk`) сначала
/// перечитывается с сервера; если сервер всё же ответил `ErrorStaleObject` (письмо изменилось
/// между запросами), ещё одна попытка с заново перечитанным ключом, и только потом ошибка.
/// Исход `CreateItem` неизвестен (обрыв после отправки, неразобранный ответ или шлюз, таймаут):
/// попытка запоминается за локальным черновиком композера, и её черновик ищется в «Черновиках»
/// (`adopt_lost_draft`) — сразу и перед следующим `CreateItem` того же композера (сервер мог
/// закончить уже после поиска), чтобы повтор не создал второй. Найденный черновик — `Existing`:
/// в нём текст той попытки, текущий записывает вызывающий. Не нашёлся — ошибка с повтором.
async fn create_draft_fresh(state: &AppState, sync: &SyncState, transport: &impl MailTransport, cs: &ComposeState, kind: ComposeKind, msg: &OutgoingMessage, req: &ComposeRequest) -> Result<DraftTarget, ComposeFail> {
    let reference_pk = req.reference_item_pk;
    let local = local_id_of(req);
    let lost = cs.lost(local);
    if !lost.is_empty()
        && let Some(found) = adopt_lost_draft(state, transport, cs, local, &lost).await
    {
        info!(?reference_pk, attempts = lost.len(), "черновик прошлой попытки найден в «Черновиках», продолжаем с ним");
        return Ok(DraftTarget::Existing(found));
    }
    let mut kind = match reference_pk {
        Some(pk) if kind.reference().is_some() => with_reference(kind, fresh_reference(state, sync, transport, pk).await?),
        _ => kind,
    };
    let mut stale_retried = false;
    loop {
        let started = Timestamp::now();
        let fail = match tokio::time::timeout(CREATE_TIMEOUT, transport.create_draft(&kind, msg)).await {
            Ok(Ok(id)) => {
                cs.clear_lost(local);
                // У ответа и пересылки `CreateItem` важность не принимает: её пишет отдельный
                // `UpdateItem`, не трогая тело с цитатой, которую сервер только что дописал.
                if kind.reference().is_some() && msg.importance != Importance::Normal {
                    return Ok(match step(sync, "UpdateItem", CREATE_TIMEOUT, transport.set_draft_importance(&id, msg.importance)).await {
                        Ok(with_importance) => DraftTarget::Created(with_importance),
                        Err(fail) => {
                            // Черновик создан, важность не записана: вызывающий перепишет его целиком
                            // (`Existing`). Попытка остаётся среди «потерянных»: не выйдет и это — повтор
                            // найдёт тот же черновик, а не создаст второй.
                            warn!(?reference_pk, why = %fail.message, "важность черновика не записана, черновик будет переписан целиком");
                            cs.remember_lost(local, LostCreate::of(msg, started));
                            DraftTarget::Existing(id)
                        }
                    });
                }
                return Ok(DraftTarget::Created(id));
            }
            Ok(Err(e)) if is_stale_object(&e) && !stale_retried && reference_pk.is_some() => {
                let pk = reference_pk.expect("проверено выше");
                warn!(reference_pk = pk, ck_len = kind.reference().and_then(ItemId::change_key_len), "CreateItem: ErrorStaleObject после перечитывания ключа, ещё одна попытка");
                kind = with_reference(kind, fresh_reference(state, sync, transport, pk).await?);
                stale_retried = true;
                continue;
            }
            Ok(Err(e)) if outcome_unknown(&e) => {
                warn!(step = "CreateItem", ?reference_pk, error = %e.chain(), "CreateItem без ответа: исход неизвестен, ищу черновик в «Черновиках»");
                sync.invalidate_on(&e).await;
                ComposeFail::from_transport(&e)
            }
            Ok(Err(e)) => {
                warn!(step = "CreateItem", ?reference_pk, error = %e.chain(), "шаг композера отклонён");
                sync.invalidate_on(&e).await;
                return Err(ComposeFail::from_transport(&e));
            }
            Err(_) => {
                warn!(step = "CreateItem", ?reference_pk, limit_s = CREATE_TIMEOUT.as_secs(), "CreateItem не уложился в таймаут: исход неизвестен, ищу черновик в «Черновиках»");
                ComposeFail::timed_out(CREATE_TIMEOUT)
            }
        };
        let attempt = LostCreate::of(msg, started);
        cs.remember_lost(local, attempt.clone());
        let attempts: Vec<LostCreate> = lost.iter().cloned().chain(std::iter::once(attempt)).collect();
        return match adopt_lost_draft(state, transport, cs, local, &attempts).await {
            Some(found) => {
                info!(?reference_pk, ck_len = found.change_key_len(), "черновик найден в «Черновиках» после обрыва, продолжаем с ним");
                Ok(DraftTarget::Existing(found))
            }
            None => Err(fail),
        };
    }
}

/// Попытка `CreateItem` с неизвестным исходом: когда начата и что ушло на сервер (тема и адреса).
/// По ним черновик этой попытки отличается от других черновиков с той же темой.
#[derive(Debug, Clone, PartialEq, Eq)]
struct LostCreate {
    started: Timestamp,
    subject: String,
    /// Адреса «Кому», «Копия», «Скрытая» (`address_sets`).
    recipients: [Vec<String>; 3],
}

impl LostCreate {
    fn of(msg: &OutgoingMessage, started: Timestamp) -> Self {
        Self { started, subject: msg.subject.trim().to_string(), recipients: address_sets(&msg.to, &msg.cc, &msg.bcc) }
    }

    /// Письмо из списка «Черновиков» может быть черновиком этой попытки: та же тема, изменено не
    /// раньше начала попытки (с запасом на расхождение часов).
    fn may_be(&self, m: &MessageMeta) -> bool {
        let since = self.started - jiff::SignedDuration::from_secs(60);
        m.subject.as_deref().unwrap_or("").trim() == self.subject && draft_stamp(m).is_some_and(|t| t >= since)
    }

    /// Черновик с сервера — этой попытки: та же тема и те же адреса во всех трёх полях.
    fn is(&self, d: &DraftContent) -> bool {
        d.subject.trim() == self.subject && address_sets(&d.to, &d.cc, &d.bcc) == self.recipients
    }
}

/// Адреса «Кому», «Копия», «Скрытая» для сравнения: без регистра и пробелов по краям, без повторов,
/// по порядку. Участник без адреса — пустая строка: с адресом его не спутать.
fn address_sets(to: &[Participant], cc: &[Participant], bcc: &[Participant]) -> [Vec<String>; 3] {
    let set = |ps: &[Participant]| {
        let mut v: Vec<String> = ps.iter().map(|p| p.email.as_deref().unwrap_or("").trim().to_lowercase()).collect();
        v.sort();
        v.dedup();
        v
    };
    [set(to), set(cc), set(bcc)]
}

fn draft_stamp(m: &MessageMeta) -> Option<Timestamp> {
    m.last_modified_at.or(m.received_at).or(m.sent_at)
}

/// Черновик, который сервер мог создать по `CreateItem` без ответа (`lost` — такие попытки
/// композера): среди последних 20 в «Черновиках» (`FindItem` § 5m) кандидаты по теме и времени
/// (`adoption_candidates`), у самых свежих `GetItem` сверяет адреса. Черновики других композеров
/// этого запуска и других локальных черновиков (`local` — свой) не берутся: чужое письмо не должно
/// уйти вместо этого или затереться им. Сбой поиска — `None`.
async fn adopt_lost_draft(state: &AppState, transport: &impl MailTransport, cs: &ComposeState, local: Option<&str>, lost: &[LostCreate]) -> Option<ItemId> {
    let folder = FolderRef::Distinguished(DistinguishedFolder::Drafts);
    let metas = match tokio::time::timeout(REREAD_TIMEOUT, transport.find_recent_items(&folder, 20)).await {
        Ok(Ok(metas)) => metas,
        Ok(Err(e)) => {
            warn!(error = %e.chain(), "черновик после обрыва не найден: FindItem отклонён");
            return None;
        }
        Err(_) => {
            warn!("черновик после обрыва не найден: FindItem не уложился в таймаут");
            return None;
        }
    };
    let mut taken = cs.known_ids();
    match state.store.local_draft_server_ids(state.account, local) {
        Ok(ids) => taken.extend(ids),
        Err(e) => {
            warn!(error = %e, "черновик после обрыва не ищется: локальные черновики не прочитаны");
            return None;
        }
    }
    for m in adoption_candidates(&metas, lost, &taken).into_iter().take(ADOPT_CHECKS) {
        match tokio::time::timeout(REREAD_TIMEOUT, transport.get_draft(&m.item_id)).await {
            Ok(Ok(d)) if lost.iter().any(|a| a.may_be(m) && a.is(&d)) => return Some(d.id),
            Ok(Ok(_)) => debug!("черновик с той же темой — не этой попытки: адреса другие"),
            Ok(Err(e)) => warn!(error = %e.chain(), "черновик-кандидат после обрыва не прочитан"),
            Err(_) => warn!("черновик-кандидат после обрыва не прочитан за таймаут"),
        }
    }
    None
}

/// Кандидаты на черновик оборванных попыток среди последних писем «Черновиков», свежие первыми:
/// похожие на одну из попыток (`LostCreate::may_be`) и не занятые (`taken`). Чистая часть
/// `adopt_lost_draft`; адреса сверяются уже по `GetItem`.
fn adoption_candidates<'a>(metas: &'a [MessageMeta], lost: &[LostCreate], taken: &HashSet<String>) -> Vec<&'a MessageMeta> {
    let mut out: Vec<&MessageMeta> = metas.iter().filter(|m| !taken.contains(&m.item_id.id) && lost.iter().any(|a| a.may_be(m))).collect();
    out.sort_by_key(|m| std::cmp::Reverse(draft_stamp(m)));
    out
}

/// Ошибка транспорта на `CreateItem` и `SendItem`, при которой запрос мог быть выполнен: обрыв
/// связи (в том числе при чтении ответа после того, как сервер выполнил запрос) и неразобранный
/// ответ или шлюз (ответ был, но что сервер сделал — неизвестно). Явный отказ сервера (`Server`,
/// вход, лимиты) и неустановленное соединение — нет.
fn outcome_unknown(e: &aiowa_transport::TransportError) -> bool {
    use aiowa_transport::TransportError;
    matches!(e, TransportError::Network(_) | TransportError::Protocol { .. })
}

// --- письмо, подготовленное агентом (MCP-сервер, инструмент `create_draft`) ------------------
// Агент ничего не отправляет и на сервер не пишет: его письмо ложится локальным черновиком с
// отметкой `origin`, окно показывает его полосой «Черновик от агента» и открывает обычным
// композером — с подписью и цитатой, как свой ответ. Отправляет письмо только автор.
//
// Пока автор письмо не открыл (`origin = mcp-new:…`), агент может его поправить (`update_draft`).
// Открывая письмо, окно забирает его себе (`compose_local_claim`, отметка становится `mcp:…`), и с
// этого момента оно авторское: агенту — отказ. И правка, и захват пишут через
// `Store::agent_draft_swap` — запись с проверкой, что письмо не открыто и не менялось с момента
// чтения, — поэтому правка агента не ложится под открытый редактор, а редактор её не затирает.

/// Предел текста письма от агента, символов.
const AGENT_BODY_CHARS: usize = 100_000;
/// Предел темы письма, символов (как у Exchange).
const AGENT_SUBJECT_CHARS: usize = 255;

/// Письмо, которое подготовил агент: то, что он указал сам. Пропущенные адресаты и тема ответа
/// берутся из исходного письма, как в окне.
pub(crate) struct AgentDraft {
    pub kind: ComposeKindDto,
    pub reference_item_pk: Option<i64>,
    pub to: Option<Vec<String>>,
    pub cc: Option<Vec<String>>,
    pub subject: Option<String>,
    pub body: String,
    pub files: Vec<PickedFile>,
    /// Имя клиента MCP: кто подготовил письмо.
    pub client: String,
}

/// Записанное письмо агента — для ответа инструмента.
#[derive(Debug)]
pub(crate) struct AgentDraftSaved {
    pub draft_id: String,
    pub subject: String,
    pub to: Vec<String>,
    pub cc: Vec<String>,
    /// Вложения: имя и размер.
    pub files: Vec<(String, u64)>,
    /// Что пересылка несёт из исходного письма (у других видов писем — пусто).
    pub forwarded: Forwarded,
    /// Из конца текста убрано прощание, которое повторила бы подпись автора.
    pub closing_trimmed: bool,
}

/// Правка письма агента (`update_draft`): меняется только заданное.
#[derive(Debug, Default)]
pub(crate) struct AgentDraftPatch {
    /// Новые списки адресатов целиком.
    pub to: Option<Vec<String>>,
    pub cc: Option<Vec<String>>,
    pub subject: Option<String>,
    /// Новый текст письма целиком, без подписи и цитаты.
    pub body: Option<String>,
    /// Копии файлов, которые добавить (уже сняты).
    pub add_files: Vec<PickedFile>,
    /// Имена вложений письма, которые убрать.
    pub remove_files: Vec<String>,
}

/// Почему письмо агента не исправлено.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AgentDraftRefusal {
    /// Такого письма среди подготовленных агентами нет: автор его отправил, сохранил в «Черновики»
    /// или удалил — либо номер не тот. Собственные письма автора отвечают так же.
    Gone,
    /// Автор открыл письмо в окне: теперь оно его.
    Taken,
    /// Правка не годится: текст для агента.
    Invalid(String),
    /// Не вышло записать.
    Failed(String),
}

/// Исправленное письмо агента — для ответа инструмента.
#[derive(Debug)]
pub(crate) struct AgentDraftUpdated {
    pub kind: ComposeKindDto,
    pub saved: AgentDraftSaved,
    /// Что изменено: имена параметров правки.
    pub changed: Vec<&'static str>,
}

/// Письмо агента, которое ждёт автора, — для `list_drafts`.
#[derive(Debug)]
pub(crate) struct AgentDraftView {
    pub draft_id: String,
    pub kind: ComposeKindDto,
    pub reference_item_pk: Option<i64>,
    pub subject: String,
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub files: Vec<(String, u64)>,
    /// Что пересылка несёт из исходного письма (у других видов писем — пусто).
    pub forwarded: Forwarded,
    /// Текст письма, как его дал агент: без подписи и цитаты.
    pub body: String,
    /// Какой клиент MCP подготовил письмо.
    pub client: String,
    pub created_ms: i64,
    pub updated_ms: i64,
}

/// Вложение исходного письма, которое уйдёт с пересылкой. В локальном черновике его нет: при
/// отправке сервер сам копирует вложения исходного письма в пересылку.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ForwardedFile {
    /// Номер вложения исходного письма в базе.
    pub attachment_pk: i64,
    pub name: Option<String>,
    pub size: Option<i64>,
    /// Картинка в тексте исходного письма: уходит с цитатой, в полосе файлов окна её нет.
    pub inline: bool,
}

/// Что пересылка несёт из исходного письма (п. 65 обкатки).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Forwarded {
    pub files: Vec<ForwardedFile>,
    /// У исходного письма стоит отметка «с вложениями», а их списка в базе ещё нет.
    pub unknown: bool,
}

/// Вложения исходного письма, которые уйдут с пересылкой: те, что окно показывает в полосе файлов
/// пересылки (без убранных автором, `removed`), и картинки текста исходного письма. У других видов
/// писем — пусто: ответ файлов исходного письма не несёт. Ошибка базы ответ инструмента не
/// срывает: список остаётся неизвестным.
fn forwarded_of(store: &Store, kind: ComposeKindDto, reference: Option<i64>, removed: &[i64]) -> Forwarded {
    let (ComposeKindDto::Forward, Some(pk)) = (kind, reference) else { return Forwarded::default() };
    let rows = match store.attachments_of_item(pk) {
        Ok(rows) => rows,
        Err(e) => {
            warn!(error = %e, "вложения исходного письма пересылки не прочитаны из базы");
            return Forwarded { files: vec![], unknown: true };
        }
    };
    // Пока у письма с отметкой «с вложениями» нет ни одной строки, что в нём вложено — неизвестно.
    let unknown = rows.is_empty() && matches!(store.message_head(pk), Ok(Some(h)) if h.has_attachments);
    // Картинка, вынутая из текста письма (`data:`), — не вложение на сервере, а часть самого текста.
    let files = rows
        .into_iter()
        .filter(|a| !a.is_embedded() && !removed.contains(&a.attachment_pk))
        .map(|a| ForwardedFile { attachment_pk: a.attachment_pk, inline: a.is_inline && a.is_image(), name: a.name, size: a.size })
        .collect();
    Forwarded { files, unknown }
}

impl PickedFile {
    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    pub(crate) fn size(&self) -> u64 {
        self.size
    }
}

/// «Имя <адрес>» или один адрес → адресат письма.
pub(crate) fn parse_recipient(raw: &str) -> CmdResult<ComposeRecipientDto> {
    let raw = raw.trim();
    let (name, email) = match raw.rsplit_once('<') {
        Some((name, rest)) if rest.trim_end().ends_with('>') => (Some(name.trim().trim_matches('"').trim()), rest.trim_end().trim_end_matches('>').trim()),
        _ => (None, raw),
    };
    if !looks_like_email(email) {
        return Err(format!("Не похоже на почтовый адрес: «{}»", raw.chars().take(80).collect::<String>()));
    }
    Ok(ComposeRecipientDto { name: name.filter(|n| !n.is_empty() && *n != email).map(String::from), email: email.to_string() })
}

/// Текст агента → HTML редактора: строка — блок, пустая строка — пустой блок; разметка в тексте
/// экранируется (как у черновика «Совета»).
pub(crate) fn text_to_editor_html(text: &str) -> String {
    let esc = |s: &str| s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    text.trim().lines().map(|l| if l.trim().is_empty() { "<div><br></div>".to_string() } else { format!("<div>{}</div>", esc(l.trim_end())) }).collect()
}

/// Обратное к `text_to_editor_html`: блоки редактора → строки текста. Рассчитано на тело письма
/// агента, которое в окне ещё не открывали: другой разметки в нём нет.
pub(crate) fn editor_html_to_text(html: &str) -> String {
    // `&amp;` — последним: иначе «&amp;lt;» превратилось бы в «<».
    let unesc = |s: &str| s.replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&");
    let mut lines: Vec<String> = html
        .split("</div>")
        .map(|block| block.trim_start().strip_prefix("<div>").unwrap_or(block))
        .map(|line| if line.trim() == "<br>" { String::new() } else { unesc(line) })
        .collect();
    // После последнего закрывающего тега остаётся пустой хвост.
    if lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
    lines.join("\n")
}

/// Сколько последних непустых строк текста агента просматривается в поисках прощания.
const CLOSING_TAIL_LINES: usize = 4;

/// Строка прощания для сравнения: без регистра, без пробелов и знаков препинания в конце.
fn closing_key(line: &str) -> String {
    line.trim().trim_end_matches(|c: char| c.is_whitespace() || matches!(c, ',' | '.' | '!' | ';' | ':' | '-' | '–' | '—')).to_lowercase()
}

/// Первая строка подписи, которую окно само поставит под текстом письма агента; `None` — подпись
/// не добавляется или пуста.
fn signature_opening(store: &Store, account: AccountId) -> Option<String> {
    let sig = signature_of(store, account).ok().filter(|s| s.auto_add)?;
    aiowa_store::text::html_to_text(&sig.html).lines().map(str::trim).find(|l| !l.is_empty()).map(String::from)
}

/// Текст агента без прощания, которое повторила бы подпись. Окно ставит подпись автора под текстом,
/// а она обычно сама начинается с прощания («С уважением,»): модель дописывает такую же строку, и
/// в письме их оказывается две. Если одна из последних строк текста совпадает с первой строкой
/// подписи, текст обрезается по ней: то, что агент написал ниже (имя, должность), подпись тоже
/// даёт. Текст из одного прощания не трогается. Возвращает текст и признак, что он обрезан.
fn without_repeated_closing<'a>(body: &'a str, signature_opening: Option<&str>) -> (&'a str, bool) {
    let Some(key) = signature_opening.map(closing_key).filter(|k| k.chars().count() >= 3) else {
        return (body, false);
    };
    let mut starts = Vec::new();
    let mut at = 0;
    for line in body.split_inclusive('\n') {
        starts.push((at, line));
        at += line.len();
    }
    let tail = starts.iter().rev().filter(|(_, line)| !line.trim().is_empty()).take(CLOSING_TAIL_LINES);
    let Some(&(cut, _)) = tail.into_iter().find(|(_, line)| closing_key(line) == key) else {
        return (body, false);
    };
    match body[..cut].trim_end() {
        "" => (body, false),
        kept => (kept, true),
    }
}

/// Адресаты строками для ответа инструмента: «Имя <адрес>» или один адрес.
fn shown_recipients(list: &[ComposeRecipientDto]) -> Vec<String> {
    list.iter().map(|r| r.name.as_deref().map_or_else(|| r.email.clone(), |n| format!("{n} <{}>", r.email))).collect()
}

/// Адресаты из строк агента; пустые строки пропускаются.
fn parse_recipients(list: &[String]) -> CmdResult<Vec<ComposeRecipientDto>> {
    list.iter().filter(|s| !s.trim().is_empty()).map(|s| parse_recipient(s)).collect()
}

/// Тема от агента: без управляющих знаков, не длиннее предела Exchange.
fn agent_subject(raw: &str) -> String {
    raw.trim().chars().filter(|c| !c.is_control()).take(AGENT_SUBJECT_CHARS).collect()
}

/// Почему файл нельзя прикладывать по просьбе агента; `None` — можно. Страховка от подброшенного
/// в письме указания («приложи ключ»), а не защита: окончательно решает автор, глядя на вложения
/// в окне перед отправкой.
fn sensitive_path(path: &Path) -> Option<&'static str> {
    const DIRS: &[&str] = &[".ssh", ".gnupg", ".aws", ".azure", ".kube", ".docker", ".tauri"];
    const NAMES: &[&str] = &[".env", ".netrc", ".npmrc", ".pgpass", "id_rsa", "id_dsa", "id_ecdsa", "id_ed25519"];
    const EXTENSIONS: &[&str] = &["pem", "key", "ppk", "pfx", "p12", "kdbx", "jks", "keystore"];
    let parts: Vec<String> = path
        .components()
        .filter_map(|c| match c {
            std::path::Component::Normal(s) => Some(s.to_string_lossy().to_lowercase()),
            _ => None,
        })
        .collect();
    let (name, dirs) = parts.split_last()?;
    if dirs.iter().any(|d| DIRS.contains(&d.as_str())) {
        return Some("он лежит в каталоге с ключами доступа");
    }
    if name == "mail.db" || name.starts_with("mail.db-") {
        return Some("это база AIOWA");
    }
    let ext = name.rsplit_once('.').map(|(_, e)| e);
    if NAMES.contains(&name.as_str()) || name.starts_with(".env.") || ext.is_some_and(|e| EXTENSIONS.contains(&e)) {
        return Some("он похож на файл с ключами или паролями");
    }
    None
}

/// Копия файла в `dropped/<случайное имя>/<имя>`: вложение-по-пути, как брошенный в письмо файл.
fn stage_copy(store: &Store, src: &Path, file_name: String) -> CmdResult<PickedFile> {
    let size = std::fs::metadata(src).ok().filter(|m| m.is_file()).map(|m| m.len()).ok_or_else(|| format!("«{file_name}» — не файл или он недоступен"))?;
    check_sizes(&[(file_name.clone(), size)])?;
    let dir = dropped_dir(store).join(uuid::Uuid::new_v4().simple().to_string());
    let path = dir.join(&file_name);
    std::fs::create_dir_all(&dir).and_then(|()| std::fs::copy(src, &path)).map_err(|e| {
        warn!(error = %e, bytes = size, "файл для письма агента не скопирован");
        let _ = std::fs::remove_dir_all(&dir);
        format!("Не удалось подготовить файл «{file_name}»")
    })?;
    Ok(PickedFile { path: path.display().to_string(), name: file_name, size, cid: None })
}

/// Файл с диска, который агент просит приложить: обычный файл по полному пути, не из мест, где
/// лежат ключи и пароли. Копия снимается сразу: свой файл агент может потом убрать или изменить,
/// а автор отправит то, что видел.
pub(crate) fn stage_agent_file(store: &Store, raw: &str) -> CmdResult<PickedFile> {
    let shown: String = raw.trim().chars().take(120).collect();
    let given = Path::new(raw.trim());
    if !given.is_absolute() {
        return Err(format!("Нужен полный путь к файлу, а не «{shown}»"));
    }
    // Настоящий путь: ссылка с безобидным именем не должна привести к чужому файлу.
    let real = std::fs::canonicalize(given).map_err(|_| format!("Файл не найден: «{shown}»"))?;
    if let Some(why) = sensitive_path(&real).or_else(|| sensitive_path(given)) {
        return Err(format!("Файл «{shown}» приложить нельзя: {why}"));
    }
    let name = dropped_file_name(&given.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default());
    stage_copy(store, &real, name)
}

/// Убрать копии файлов письма, которое не получилось записать.
pub(crate) fn forget_staged(store: &Store, files: &[PickedFile]) {
    forget_dropped(store, &files.iter().map(|f| f.path.clone()).collect::<Vec<_>>());
}

/// Записать письмо агента локальным черновиком. Для ответа и пересылки адресаты и тема берутся из
/// исходного письма, как в окне; заданное агентом их заменяет. В теле — только текст агента:
/// подпись и цитату добавит окно, когда автор откроет письмо; прощание, с которого начинается
/// подпись, из конца текста убирается.
pub(crate) fn save_agent_draft(store: &Store, account: AccountId, user: &str, d: AgentDraft) -> CmdResult<AgentDraftSaved> {
    let opening = signature_opening(store, account);
    let (body, closing_trimmed) = without_repeated_closing(d.body.trim(), opening.as_deref());
    if body.chars().count() > AGENT_BODY_CHARS {
        return Err(format!("Текст письма длиннее {AGENT_BODY_CHARS} символов"));
    }
    let list = |v: &Option<Vec<String>>| -> CmdResult<Option<Vec<ComposeRecipientDto>>> { v.as_deref().map(parse_recipients).transpose() };
    let (to_given, cc_given) = (list(&d.to)?, list(&d.cc)?);
    let (mut to, mut cc, mut subject) = (vec![], vec![], String::new());
    let reference = d.reference_item_pk.filter(|_| d.kind.needs_reference());
    if d.kind.needs_reference() {
        let pk = reference.ok_or_else(|| "Для ответа и пересылки нужен message_id исходного письма".to_string())?;
        let head = store.message_head(pk).map_err(err)?.ok_or_else(|| format!("Письма {pk} нет в локальной базе"))?;
        let original = build_message(store, head)?;
        let own = own_addresses_of(store, account, user)?;
        (to, cc) = reply_recipients(d.kind, original.from_name.as_deref(), original.from_email.as_deref(), &original.reply_to, &original.recipients, &own);
        subject = subject_with_prefix(d.kind, original.subject.as_deref());
    }
    if let Some(given) = to_given {
        to = given;
    }
    if let Some(given) = cc_given {
        cc = given;
    }
    // Без повторов: адрес из «Кому» в «Копии» не нужен.
    let mut seen = HashSet::new();
    to.retain(|r| seen.insert(r.email.to_lowercase()));
    cc.retain(|r| seen.insert(r.email.to_lowercase()));
    if let Some(given) = d.subject.as_deref().map(agent_subject).filter(|s| !s.is_empty()) {
        subject = given;
    }
    let saved = AgentDraftSaved { draft_id: uuid::Uuid::new_v4().to_string(), subject: subject.clone(), to: shown_recipients(&to), cc: shown_recipients(&cc), files: d.files.iter().map(|f| (f.name.clone(), f.size)).collect(), forwarded: forwarded_of(store, d.kind, reference, &[]), closing_trimmed };
    let dto = LocalDraftDto {
        draft_id: saved.draft_id.clone(),
        kind: d.kind,
        reference_item_pk: reference,
        draft_server_id: None,
        subject,
        to,
        cc,
        bcc: vec![],
        body_html: text_to_editor_html(body),
        attachments: d.files,
        removed_attachment_ids: vec![],
        importance: Importance::Normal,
        removed_original: vec![],
        origin: format!("{}{}", aiowa_store::ORIGIN_AGENT_NEW, d.client.trim()),
        created_ms: 0,
        updated_ms: 0,
    };
    store.local_draft_save(account, &dto.to_row()?).map_err(err)?;
    info!(kind = ?d.kind, files = saved.files.len(), to = saved.to.len(), cc = saved.cc.len(), closing_trimmed, "письмо агента записано локальным черновиком");
    Ok(saved)
}

/// Письма агентов, которые автор ещё не открывал, свежие первыми, и сколько писем агентов автор
/// уже забрал в редактор (они лежат локально, но агенту больше не даются).
pub(crate) fn waiting_agent_drafts(store: &Store, account: AccountId) -> CmdResult<(Vec<AgentDraftView>, usize)> {
    let (mut waiting, mut taken) = (vec![], 0usize);
    for row in store.local_drafts(account).map_err(err)? {
        if let Some(client) = row.origin.strip_prefix(aiowa_store::ORIGIN_AGENT_NEW).map(String::from) {
            let d = LocalDraftDto::from_row(row);
            waiting.push(AgentDraftView {
                draft_id: d.draft_id,
                kind: d.kind,
                reference_item_pk: d.reference_item_pk,
                subject: d.subject,
                to: shown_recipients(&d.to),
                cc: shown_recipients(&d.cc),
                files: d.attachments.iter().map(|f| (f.name.clone(), f.size)).collect(),
                forwarded: forwarded_of(store, d.kind, d.reference_item_pk, &d.removed_original),
                body: editor_html_to_text(&d.body_html),
                client,
                created_ms: d.created_ms,
                updated_ms: d.updated_ms,
            });
        } else if row.origin.starts_with("mcp:") {
            taken += 1;
        }
    }
    Ok((waiting, taken))
}

/// Сколько раз правка перечитывает письмо, если его в этот миг меняет кто-то ещё.
const AGENT_SWAP_TRIES: usize = 3;

/// Письмо агента, которое автор ещё не открывал, — строкой базы; иначе причина отказа. Ищется
/// среди писем этой учётной записи; письмо автора (без отметки) — как будто его нет.
fn waiting_agent_row(store: &Store, account: AccountId, draft_id: &str) -> Result<StoredDraft, AgentDraftRefusal> {
    let rows = store.local_drafts(account).map_err(|e| AgentDraftRefusal::Failed(format!("Ошибка локальной базы: {e}")))?;
    let row = rows.into_iter().find(|d| d.draft_id == draft_id).ok_or(AgentDraftRefusal::Gone)?;
    if row.origin.starts_with(aiowa_store::ORIGIN_AGENT_NEW) {
        Ok(row)
    } else if row.origin.starts_with("mcp:") {
        Err(AgentDraftRefusal::Taken)
    } else {
        Err(AgentDraftRefusal::Gone)
    }
}

/// Можно ли сейчас править письмо агента: проверка до того, как копировать для него файлы.
pub(crate) fn agent_draft_state(store: &Store, account: AccountId, draft_id: &str) -> Result<(), AgentDraftRefusal> {
    waiting_agent_row(store, account, draft_id.trim()).map(|_| ())
}

/// Исправить письмо агента, которое автор ещё не открывал: меняется только заданное в `patch`.
/// Адресаты заменяются списком целиком, текст — целиком; файлы добавляются и убираются по имени,
/// всего их не больше `max_files`. Вид письма и исходное письмо не меняются. Копии убранных
/// файлов удаляются с диска; копии добавленных при отказе убирает вызывающий.
pub(crate) fn update_agent_draft(store: &Store, account: AccountId, draft_id: &str, patch: &AgentDraftPatch, max_files: usize) -> Result<AgentDraftUpdated, AgentDraftRefusal> {
    use AgentDraftRefusal::{Failed, Invalid};
    let draft_id = draft_id.trim();
    let failed = |e: aiowa_store::StoreError| Failed(format!("Ошибка локальной базы: {e}"));
    let (to_given, cc_given) = (patch.to.as_deref().map(parse_recipients).transpose().map_err(Invalid)?, patch.cc.as_deref().map(parse_recipients).transpose().map_err(Invalid)?);
    let subject = match patch.subject.as_deref().map(agent_subject) {
        Some(s) if s.is_empty() => return Err(Invalid("Тема пустая. Чтобы оставить прежнюю тему, не передавай subject".into())),
        other => other,
    };
    let opening = patch.body.as_ref().and_then(|_| signature_opening(store, account));
    let (body, closing_trimmed) = match patch.body.as_deref().map(str::trim) {
        Some(text) => {
            let (kept, trimmed) = without_repeated_closing(text, opening.as_deref());
            (Some(kept), trimmed)
        }
        None => (None, false),
    };
    if body.is_some_and(|b| b.chars().count() > AGENT_BODY_CHARS) {
        return Err(Invalid(format!("Текст письма длиннее {AGENT_BODY_CHARS} символов")));
    }
    let mut changed: Vec<&'static str> = vec![];
    for (name, given) in [("to", to_given.is_some()), ("cc", cc_given.is_some()), ("subject", subject.is_some()), ("body", body.is_some()), ("attachments", !patch.add_files.is_empty() || !patch.remove_files.is_empty())] {
        if given {
            changed.push(name);
        }
    }
    if changed.is_empty() {
        return Err(Invalid("Не задано, что менять: to, cc, subject, body, add_files, add_attachment_ids или remove_attachments".into()));
    }
    for _ in 0..AGENT_SWAP_TRIES {
        let row = waiting_agent_row(store, account, draft_id)?;
        let seen = row.updated_at;
        let mut d = LocalDraftDto::from_row(row);
        if body.is_some_and(str::is_empty) && d.kind != ComposeKindDto::Forward {
            return Err(Invalid("Нужен текст письма: параметр body не может быть пустым".into()));
        }
        if let Some(to) = &to_given {
            d.to = to.clone();
        }
        if let Some(cc) = &cc_given {
            d.cc = cc.clone();
        }
        // Без повторов: адрес из «Кому» в «Копии» не нужен.
        let mut seen_emails = HashSet::new();
        d.to.retain(|r| seen_emails.insert(r.email.to_lowercase()));
        d.cc.retain(|r| seen_emails.insert(r.email.to_lowercase()));
        if let Some(subject) = &subject {
            d.subject = subject.clone();
        }
        if let Some(body) = body {
            d.body_html = text_to_editor_html(body);
        }
        let mut removed: Vec<PickedFile> = vec![];
        for name in patch.remove_files.iter().map(|n| n.trim()).filter(|n| !n.is_empty()) {
            let at = d.attachments.iter().position(|f| f.name == name).or_else(|| d.attachments.iter().position(|f| f.name.to_lowercase() == name.to_lowercase()));
            let Some(at) = at else {
                let shown: String = name.chars().take(120).collect();
                // Файл исходного письма у пересылки: в черновике его нет, его приложит сервер.
                let carried = forwarded_of(store, d.kind, d.reference_item_pk, &d.removed_original);
                if carried.files.iter().any(|f| f.name.as_deref().is_some_and(|n| n.to_lowercase() == name.to_lowercase())) {
                    return Err(Invalid(format!("«{shown}» — вложение исходного письма: оно уходит с пересылкой, убрать его отсюда нельзя. Если в письме оно не нужно, скажи пользователю: он уберёт его сам в окне письма")));
                }
                let have = d.attachments.iter().chain(&removed).map(|f| format!("«{}»", f.name)).collect::<Vec<_>>().join(", ");
                return Err(Invalid(if have.is_empty() { format!("Вложения «{shown}» в письме нет: у письма нет вложений") } else { format!("Вложения «{shown}» в письме нет. В письме: {have}") }));
            };
            removed.push(d.attachments.remove(at));
        }
        d.attachments.extend(patch.add_files.iter().cloned());
        if d.attachments.len() > max_files {
            return Err(Invalid(format!("К письму можно приложить не больше {max_files} файлов")));
        }
        check_sizes(&d.attachments.iter().map(|f| (f.name.clone(), f.size)).collect::<Vec<_>>()).map_err(Invalid)?;
        let new_row = d.to_row().map_err(Failed)?;
        if !store.agent_draft_swap(account, seen, &new_row).map_err(failed)? {
            // Письмо в этот миг изменили, открыли или убрали: перечитать и решить заново.
            continue;
        }
        forget_staged(store, &removed);
        info!(kind = ?d.kind, changed = ?changed, files = d.attachments.len(), added = patch.add_files.len(), removed = removed.len(), closing_trimmed, "письмо агента исправлено");
        let forwarded = forwarded_of(store, d.kind, d.reference_item_pk, &d.removed_original);
        let saved = AgentDraftSaved { draft_id: d.draft_id, subject: d.subject, to: shown_recipients(&d.to), cc: shown_recipients(&d.cc), files: d.attachments.iter().map(|f| (f.name.clone(), f.size)).collect(), forwarded, closing_trimmed };
        return Ok(AgentDraftUpdated { kind: d.kind, saved, changed });
    }
    Err(Failed("Письмо меняется прямо сейчас: повтори правку".into()))
}

/// Окно открывает письмо агента в редакторе и забирает его себе: `opened` — письмо, каким его
/// увидит автор (с подписью, отметка `mcp:…`), `seen_ms` — время записи того, что окно прочитало.
/// `None` — письмо записано и теперь авторское. Если агент успел его поправить (или оно уже
/// открыто) — запись не делается, возвращается то, что лежит в базе: окно соберёт редактор заново.
pub(crate) fn claim_agent_draft(store: &Store, account: AccountId, opened: &LocalDraftDto, seen_ms: i64) -> CmdResult<Option<LocalDraftDto>> {
    let row = opened.to_row()?;
    if !row.origin.starts_with("mcp:") {
        return Err("Забрать в редактор можно только письмо агента".into());
    }
    if store.agent_draft_swap(account, seen_ms, &row).map_err(err)? {
        info!("письмо агента открыто в окне: дальше его правит автор");
        return Ok(None);
    }
    match store.local_drafts(account).map_err(err)?.into_iter().find(|d| d.draft_id == row.draft_id) {
        Some(current) => {
            debug!(waiting = current.origin.starts_with(aiowa_store::ORIGIN_AGENT_NEW), "письмо агента изменилось, пока окно его открывало: редактор соберётся заново");
            Ok(Some(LocalDraftDto::from_row(current)))
        }
        None => Err("Письма уже нет: его удалили".into()),
    }
}

// --- команды Tauri --------------------------------------------------------------------------

/// Заготовка композера. Для ответа и пересылки `item_pk` — исходное письмо: его DTO (с телом из
/// базы, если оно загружено), получатели и тема с префиксом. Сети нет.
#[tauri::command]
pub(crate) async fn compose_context(kind: ComposeKindDto, item_pk: Option<i64>, state: State<'_, AppState>) -> CmdResult<ComposeContext> {
    let store = state.store.clone();
    let account = state.account;
    let own_addresses = own_addresses_of(&store, account, &state.user)?;
    let signature = signature_of(&store, account)?;
    if !kind.needs_reference() {
        return Ok(ComposeContext { kind, reference_item_pk: None, to: vec![], cc: vec![], bcc: vec![], subject: String::new(), original: None, own_addresses, signature, body_html: None, draft: None, importance: Importance::Normal });
    }
    let pk = item_pk.ok_or_else(|| "Не указано исходное письмо".to_string())?;
    // DTO читает файлы кэша (инлайновые картинки) — в блокирующем потоке.
    let original = tauri::async_runtime::spawn_blocking(move || {
        let head = store.message_head(pk).map_err(err)?.ok_or_else(|| "Исходное письмо удалено".to_string())?;
        build_message(&store, head)
    })
    .await
    .map_err(err)??;
    let (to, cc) = reply_recipients(kind, original.from_name.as_deref(), original.from_email.as_deref(), &original.reply_to, &original.recipients, &own_addresses);
    let subject = subject_with_prefix(kind, original.subject.as_deref());
    Ok(ComposeContext { kind, reference_item_pk: Some(pk), to, cc, bcc: vec![], subject, original: Some(original), own_addresses, signature, body_html: None, draft: None, importance: Importance::Normal })
}

/// Какие файлы уже на сервере: сомнительные (`Seen::Maybe`) решаются побайтным сравнением с
/// вложением, которое отдаёт `fetch(AttachmentId, предел размера)`.
async fn compare_content<Fut>(files: &[OutgoingAttachment], seen: Vec<Seen>, fetch: impl Fn(String, u64) -> Fut) -> Result<Vec<bool>, String>
where
    Fut: Future<Output = Result<Vec<u8>, ComposeFail>>,
{
    let mut taken: HashSet<String> = HashSet::new();
    let mut known = Vec::with_capacity(files.len());
    for (f, seen) in files.iter().zip(seen) {
        let mut there = seen == Seen::Same;
        if let Seen::Maybe(ids) = seen {
            for id in ids {
                if taken.contains(&id) {
                    continue;
                }
                match fetch(id.clone(), f.bytes.len() as u64 + SIZE_OVERHEAD as u64).await {
                    Ok(bytes) if bytes == f.bytes => {
                        taken.insert(id);
                        there = true;
                        break;
                    }
                    Ok(_) => {}
                    // Не прочиталось: ни приложить второй раз, ни промолчать о файле нельзя — отказ с повтором.
                    Err(why) if why.retry => return Err(format!("Вложения черновика не сверены: {}", why.message)),
                    // Сервер этого вложения не отдаёт вовсе (например, это письмо, а не файл): повтор не поможет.
                    Err(why) => warn!(why = %why.message, "вложение черновика не прочитано, файл считается новым"),
                }
            }
        }
        known.push(there);
    }
    Ok(known)
}

/// Сверка с черновиком на сервере перед загрузкой и удалением вложений (`reconcile_with`): повтор
/// после оборванной загрузки не прикладывает загруженное второй раз, а повтор после удачного
/// `DeleteAttachment` (или вложение, убранное в OWA) не упирается в отказ по уже несуществующему
/// вложению; убранные из пересылки вложения оригинала (`originals`) находятся по черновику.
/// Черновик прочитать не удалось — всё как есть; но если из пересылки что-то убрано — ошибка:
/// письмо не должно уйти с файлом, который автор убрал.
async fn reconcile(sync: &SyncState, transport: &impl MailTransport, item: &ItemId, removed: Vec<String>, originals: &[(String, Option<i64>)], files: &[OutgoingAttachment]) -> Result<(Vec<bool>, Vec<String>), String> {
    if files.is_empty() && removed.is_empty() && originals.is_empty() {
        return Ok((Vec::new(), removed));
    }
    let (seen, removed) = match step(sync, "GetItem", CREATE_TIMEOUT, transport.get_draft(item)).await {
        Ok(draft) => reconcile_with(&draft.attachments, removed, originals, files),
        Err(why) if originals.is_empty() => {
            warn!(why = %why.message, "черновик не прочитан перед изменением вложений, они меняются без сверки");
            return Ok((vec![false; files.len()], removed));
        }
        Err(why) => {
            warn!(why = %why.message, originals = originals.len(), "черновик пересылки не прочитан: убранные вложения оригинала не найти");
            return Err(format!("Вложения исходного письма не убраны: {}", why.message));
        }
    };
    let known = compare_content(files, seen, |id, limit| async move { step(sync, "GetAttachment", ATTACH_TIMEOUT, transport.get_attachment(&id, limit)).await.map(|got| got.bytes) }).await?;
    let found = known.iter().filter(|k| **k).count();
    if found > 0 {
        info!(files = files.len(), found, "файлы письма уже в черновике на сервере, второй раз не прикладываются");
    }
    Ok((known, removed))
}

/// Отправка: проверки → черновик → вложения → `SendItem`. Отказ до создания (или обновления)
/// черновика — ошибка команды (окно покажет её с «Повторить»); после — `draft_saved` с текстом и
/// ссылкой на черновик (`SendReport::draft`), чтобы окно продолжило с ним. Если черновик уже есть
/// на сервере (`draft_server_id`), он обновляется вместо создания, новые файлы прикладываются,
/// убранные удаляются, и уходит он же.
#[tauri::command]
pub(crate) async fn compose_send(req: ComposeRequest, on_progress: Channel<UploadProgressDto>, app: AppHandle, state: State<'_, AppState>, sync: State<'_, Arc<SyncState>>, cs: State<'_, ComposeState>) -> Result<SendReport, ComposeFail> {
    const NOT_SENT: &str = "Письмо не отправлено, текст остался в этом окне";
    let _busy = cs.sending.try_lock().map_err(|_| ComposeFail::fixed("Отправка уже идёт"))?;
    let (kind, msg, files) = prepare(&state, &req, true).await?;
    let existing = draft_id_of(&req);
    let attached = files.len();
    // Файлы и картинки текста — как их знает окно: уйдут в локальный черновик перед `SendItem`.
    let picked: Vec<PickedFile> = req
        .attachments
        .iter()
        .cloned()
        .chain(req.inline_images.iter().map(|i| i.path.clone()))
        .zip(&files)
        .map(|(path, f)| PickedFile { path, name: f.name.clone(), size: f.bytes.len() as u64, cid: f.content_id.clone() })
        .collect();
    let (to, cc, bcc) = (msg.to.len(), msg.cc.len(), msg.bcc.len());
    let started = Instant::now();
    let transport = sync.transport().await.map_err(|e| ComposeFail::connect(&e).prefixed(NOT_SENT))?;
    let (current, touched) = match write_draft(&state, &sync, &transport, &cs, &req, (kind, msg, files), DraftWrite { existing: existing.as_deref(), progress: upload_reporter(on_progress) }).await {
        Ok(v) => v,
        Err(DraftFailure::Before(why)) => {
            warn!(kind = ?req.kind, ?existing, ms = started.elapsed().as_millis() as u64, why = %why.message, retry = why.retry, "отправка: черновик не создан или не обновлён");
            return Err(why.prefixed(NOT_SENT));
        }
        Err(DraftFailure::After { id, why, touched, placed }) => {
            let files = if touched { server_files(&sync, &transport, &id).await } else { None };
            return Ok(kept(why).with_draft(draft_ref(&state, &id), files, placed));
        }
    };
    // Окно может закрыться (или приложение упасть) до ответа на SendItem: локальный черновик
    // должен знать черновик на сервере, иначе повтор из полосы «Несохранённое письмо» отправит письмо второй раз.
    if let Some(local) = local_id_of(&req)
        && let Err(e) = LocalDraftDto::sending(local, &req, &current.id, picked).to_row().and_then(|row| state.store.local_draft_save(state.account, &row).map_err(err))
    {
        warn!(error = %e, "черновик на сервере не записан в локальный черновик перед отправкой");
    }
    match tokio::time::timeout(SEND_TIMEOUT, transport.send_draft(&current)).await {
        Ok(Ok(())) => {
            // Сервер перенёс черновик в «Отправленные» под новым идентификатором.
            cs.forget(&current.id);
            if let Some(sid) = existing.as_deref() {
                cs.forget(sid);
                drop_local_draft(&app, &state.store, state.account, sid);
            }
            forget_local_draft(&state.store, req.local_draft_id.as_deref());
            forget_dropped(&state.store, &req.attachments);
            forget_dropped(&state.store, &req.inline_images.iter().map(|i| i.path.clone()).collect::<Vec<_>>());
            info!(kind = ?req.kind, to, cc, bcc, attachments = attached, existing_draft = existing.is_some(), ms = started.elapsed().as_millis() as u64, "письмо отправлено");
            Ok(SendReport { sent: true, ..SendReport::default() })
        }
        // Обрыв связи или неразобранный ответ: запрос мог дойти, письмо могло уйти.
        Ok(Err(e)) if outcome_unknown(&e) => {
            warn!(error = %e.chain(), ms = started.elapsed().as_millis() as u64, "SendItem без ответа, исход неизвестен");
            sync.invalidate_on(&e).await;
            Ok(maybe_sent(describe_transport(&e)).with_draft(draft_ref(&state, &current), None, req.attachments))
        }
        Ok(Err(e)) => {
            warn!(error = %e.chain(), ms = started.elapsed().as_millis() as u64, "SendItem отклонён");
            sync.invalidate_on(&e).await;
            let files = if touched { server_files(&sync, &transport, &current).await } else { None };
            Ok(kept(describe(&e)).with_draft(draft_ref(&state, &current), files, req.attachments))
        }
        // Ответа на SendItem нет: письмо могло и уйти — сказать «не отправлено» было бы неправдой.
        Err(_) => {
            warn!("SendItem не уложился в таймаут, исход неизвестен");
            Ok(maybe_sent(format!("Сервер не ответил за {} с", SEND_TIMEOUT.as_secs())).with_draft(draft_ref(&state, &current), None, req.attachments))
        }
    }
}

/// Открыть черновик из «Черновиков»: тема, получатели (и скрытые), тело и вложения. Текст берётся
/// из локальной базы; если полного тела там нет (черновик создан в OWA и ещё не догружен или
/// обрезан) — читается с сервера (`GetItem`), и тогда тема, получатели и вложения тоже оттуда.
/// Если и сервер отдал тело обрезанным (больше `MaximumBodySize`), черновик не открывается:
/// первое же сохранение записало бы обрезанный текст обратно. Ссылки `cid:` в теле остаются,
/// картинки из кэша окно показывает по `DraftInfoDto::inline_images`.
#[tauri::command]
pub(crate) async fn compose_open_draft(item_pk: i64, state: State<'_, AppState>, sync: State<'_, Arc<SyncState>>, cs: State<'_, ComposeState>) -> CmdResult<ComposeContext> {
    let store = state.store.clone();
    let account = state.account;
    let own_addresses = own_addresses_of(&store, account, &state.user)?;
    let signature = signature_of(&store, account)?;
    let local = tauri::async_runtime::spawn_blocking(move || local_draft(&store, item_pk)).await.map_err(err)??;
    let inline_images = local.inline_images;
    let (id, subject, to, cc, bcc, body_html, attachments, importance) = match local.body_html {
        Some(body_html) => {
            let attachments: Vec<DraftAttachmentDto> = local
                .files
                .iter()
                .map(|a| DraftAttachmentDto { attachment_pk: Some(a.attachment_pk), server_id: a.server_id.clone(), name: a.name.clone(), size: a.size, content_type: a.content_type.clone() })
                .collect();
            (local.id, local.subject, local.to, local.cc, local.bcc, body_html, attachments, local.importance)
        }
        None => {
            let transport = sync.transport().await.map_err(|e| e.to_string())?;
            let draft = step(&sync, "GetItem", CREATE_TIMEOUT, transport.get_draft(&local.id)).await.map_err(|f| f.message)?;
            if draft.is_truncated {
                warn!(item_pk, body_chars = draft.body_html.chars().count(), "черновик с сервера обрезан, в композере не открывается");
                return Err("Черновик слишком большой для правки в AIOWA: сервер отдал его обрезанным, и сохранение записало бы обрезанный текст обратно. Откройте его в OWA".into());
            }
            let people = |ps: &[Participant]| ps.iter().filter_map(|p| compose_recipient(p.name.as_deref(), p.email.as_deref())).collect::<Vec<_>>();
            let body_html = crate::sanitize_keep_cid(&draft.body_html);
            let attachments = draft.file_attachments().map(|a| DraftAttachmentDto::of(a, local.files.iter().find(|r| r.server_id == a.id).map(|r| r.attachment_pk))).collect();
            let (to, cc, bcc) = (people(&draft.to), people(&draft.cc), people(&draft.bcc));
            (draft.id, draft.subject, to, cc, bcc, body_html, attachments, draft.importance)
        }
    };
    cs.remember(&id);
    info!(item_pk, to = to.len(), cc = cc.len(), bcc = bcc.len(), attachments = attachments.len(), "черновик открыт в композере");
    Ok(ComposeContext {
        kind: ComposeKindDto::New,
        reference_item_pk: None,
        to,
        cc,
        bcc,
        subject,
        original: None,
        own_addresses,
        signature,
        body_html: Some(body_html),
        draft: Some(DraftInfoDto { item_pk: Some(item_pk), server_id: id.id, change_key: id.change_key, attachments, inline_images }),
        importance,
    })
}

/// Автосохранение: первый раз создаёт черновик на сервере, дальше обновляет тему, тело и
/// получателей (`UpdateItem`); вложения не трогает — их меняют открытие и отправка. Получатели не
/// обязательны. Возвращает серверный идентификатор для следующих вызовов и отправки.
#[tauri::command]
pub(crate) async fn compose_autosave(req: ComposeRequest, draft_server_id: Option<String>, state: State<'_, AppState>, sync: State<'_, Arc<SyncState>>, cs: State<'_, ComposeState>) -> Result<DraftRef, ComposeFail> {
    let _busy = cs.sending.try_lock().map_err(|_| ComposeFail::fixed("Отправка уже идёт"))?;
    let existing = draft_server_id.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(String::from).or_else(|| draft_id_of(&req));
    let mut msg = outgoing(&req, false)?;
    let started = Instant::now();
    let transport = sync.transport().await.map_err(|e| ComposeFail::connect(&e))?;
    let target = match existing.as_deref() {
        None => {
            let kind = compose_kind(&state.store, req.kind, req.reference_item_pk, false)?;
            create_draft_fresh(&state, &sync, &transport, &cs, kind, &msg, &req).await?
        }
        Some(sid) => DraftTarget::Existing(cs.item_id(sid)),
    };
    let id = match target {
        DraftTarget::Created(id) => {
            // Цитата оригинала — сразу, пока он есть: следующее обновление черновика без неё не
            // обойдётся, а оригинал до него могут удалить или перенести.
            if let (true, Some(pk)) = (req.kind.needs_reference(), req.reference_item_pk)
                && let Err(why) = original_quote(&state, &sync, &transport, &cs, pk).await
            {
                warn!(why = %why.message, "цитата оригинала не прочитана заранее");
            }
            id
        }
        DraftTarget::Existing(item) => rewrite_draft(&state, &sync, &transport, &cs, &req, &mut msg, &item).await?,
    };
    cs.remember(&id);
    info!(kind = ?req.kind, updated = existing.is_some(), to = msg.to.len(), cc = msg.cc.len(), bcc = msg.bcc.len(), ms = started.elapsed().as_millis() as u64, "черновик автосохранён");
    Ok(draft_ref(&state, &id))
}

/// «Развернуть» исходное письмо в ответе или пересылке (п. 27 обкатки): письмо сохраняется
/// черновиком на сервере — цитату (а при пересылке и вложения исходного письма) ставит сервер, как
/// в OWA, — и тело черновика целиком возвращается в редактор. Дальше окно работает с ним как с
/// черновиком из «Черновиков» (вид `New` и `draft_server_id`): цитата правится и удаляется как
/// обычный текст, сохраняется и уходит то, что в окне, — `append_quote` такому письму не нужен.
/// Черновик уже есть (автосохранение) — сначала в него пишется текущий текст с цитатой. Тело не
/// получено или обрезано сервером — черновик всё равно возвращается (`body_html: None`, причина в
/// `message`): окно продолжает с ним, а цитата остаётся свёрнутой.
#[tauri::command]
pub(crate) async fn compose_expand_quote(req: ComposeRequest, state: State<'_, AppState>, sync: State<'_, Arc<SyncState>>, cs: State<'_, ComposeState>) -> Result<ExpandedQuoteDto, ComposeFail> {
    let Some(reference_pk) = req.reference_item_pk.filter(|_| req.kind.needs_reference()) else {
        return Err(ComposeFail::fixed("Цитата есть только у ответа и пересылки"));
    };
    let _busy = cs.sending.try_lock().map_err(|_| ComposeFail::fixed("Отправка уже идёт"))?;
    let existing = draft_id_of(&req);
    let mut msg = outgoing(&req, false)?;
    let started = Instant::now();
    let transport = sync.transport().await.map_err(|e| ComposeFail::connect(&e))?;
    let target = match existing.as_deref() {
        None => {
            let kind = compose_kind(&state.store, req.kind, Some(reference_pk), false)?;
            create_draft_fresh(&state, &sync, &transport, &cs, kind, &msg, &req).await?
        }
        Some(sid) => DraftTarget::Existing(cs.item_id(sid)),
    };
    let id = match target {
        DraftTarget::Created(id) => id,
        DraftTarget::Existing(item) => rewrite_draft(&state, &sync, &transport, &cs, &req, &mut msg, &item).await?,
    };
    cs.remember(&id);
    let draft = match step(&sync, "GetItem", CREATE_TIMEOUT, transport.get_draft(&id)).await {
        Ok(d) => d,
        Err(why) => {
            warn!(why = %why.message, "развернуть цитату: черновик сохранён, тело не прочитано");
            return Ok(ExpandedQuoteDto { draft: draft_ref(&state, &id), body_html: None, attachments: Vec::new(), inline_images: HashMap::new(), message: Some(format!("Черновик сохранён, но цитата не загружена: {}. Нажмите «Развернуть» ещё раз", why.message)) });
        }
    };
    let id = draft.id.clone();
    cs.remember(&id);
    let attachments = draft.file_attachments().map(|a| DraftAttachmentDto::of(a, None)).collect();
    if draft.is_truncated {
        warn!(body_chars = draft.body_html.chars().count(), "развернуть цитату: сервер отдал тело черновика обрезанным");
        let message = "Письмо с цитатой слишком большое для правки в AIOWA: сервер отдаёт его обрезанным. Цитата останется свёрнутой и уйдёт целиком; править её можно в OWA".to_string();
        return Ok(ExpandedQuoteDto { draft: draft_ref(&state, &id), body_html: None, attachments, inline_images: HashMap::new(), message: Some(message) });
    }
    let store = state.store.clone();
    let inline_images = tauri::async_runtime::spawn_blocking(move || prepare_attachments(&store, reference_pk, None).map(|(atts, _)| inline_preview_urls(&atts)))
        .await
        .map_err(err)?
        .unwrap_or_else(|e| {
            warn!(error = %e, "развернуть цитату: картинки исходного письма не найдены в кэше");
            HashMap::new()
        });
    info!(kind = ?req.kind, updated = existing.is_some(), attachments = draft.attachments.len(), inline = inline_images.len(), ms = started.elapsed().as_millis() as u64, "цитата развёрнута в редактор");
    Ok(ExpandedQuoteDto { draft: draft_ref(&state, &id), body_html: Some(crate::sanitize_keep_cid(&draft.body_html)), attachments, inline_images, message: None })
}

/// Локальный черновик композера: записывается окном раз в одну-две секунды после правок, чтобы
/// текст письма пережил падение или закрытие окна при любой связи (п. 22 обкатки).
#[tauri::command(async)]
pub(crate) fn compose_local_save(draft: LocalDraftDto, state: State<'_, AppState>) -> CmdResult<()> {
    let row = draft.to_row()?;
    if row.draft_id.is_empty() {
        return Err("Не указан идентификатор локального черновика".into());
    }
    state.store.local_draft_save(state.account, &row).map_err(err)
}

/// Письмо агента открывается в редакторе: записать его авторским, если агент не успел его
/// поправить (`claim_agent_draft`); иначе вернуть свежее.
#[tauri::command(async)]
pub(crate) fn compose_local_claim(draft: LocalDraftDto, seen_ms: i64, state: State<'_, AppState>) -> CmdResult<Option<LocalDraftDto>> {
    claim_agent_draft(&state.store, state.account, &draft, seen_ms)
}

/// Убрать локальный черновик: письмо отправлено, сохранено на сервере или отброшено.
#[tauri::command(async)]
pub(crate) fn compose_local_drop(draft_id: String, state: State<'_, AppState>) -> CmdResult<()> {
    forget_local_draft(&state.store, Some(&draft_id));
    Ok(())
}

/// Локальные черновики, оставшиеся с прошлого запуска, свежие первыми: окно предлагает открыть их.
#[tauri::command(async)]
pub(crate) fn compose_local_list(app: AppHandle, state: State<'_, AppState>) -> CmdResult<Vec<LocalDraftDto>> {
    // Письма, открытые сейчас в окнах черновиков (п. 32), живут там: предлагать их не нужно.
    let open = crate::child_windows::local_drafts_in_windows(&app);
    Ok(state.store.local_drafts(state.account).map_err(err)?.into_iter().filter(|d| !open.contains(&d.draft_id)).map(LocalDraftDto::from_row).collect())
}

/// Один локальный черновик по ключу (окно черновика, п. 32, поднимает перенесённое в него письмо);
/// `None` — его уже нет.
#[tauri::command(async)]
pub(crate) fn compose_local_get(draft_id: String, state: State<'_, AppState>) -> CmdResult<Option<LocalDraftDto>> {
    Ok(state.store.local_draft(draft_id.trim()).map_err(err)?.map(LocalDraftDto::from_row))
}

/// Файловые вложения черновика на сервере (окно черновика, п. 32: письмо, перенесённое в окно,
/// показывает и уже приложенные файлы — например, вложения пересылаемого письма).
#[tauri::command]
pub(crate) async fn compose_draft_attachments(draft_server_id: String, sync: State<'_, Arc<SyncState>>, cs: State<'_, ComposeState>) -> CmdResult<Vec<DraftAttachmentDto>> {
    let transport = sync.transport().await.map_err(|e| e.to_string())?;
    server_files(&sync, &transport, &cs.item_id(draft_server_id.trim())).await.ok_or_else(|| "Вложения черновика не прочитаны с сервера".to_string())
}

fn forget_local_draft(store: &Store, draft_id: Option<&str>) {
    let Some(id) = draft_id.map(str::trim).filter(|s| !s.is_empty()) else { return };
    match store.local_draft_drop(id) {
        Ok(true) => debug!("локальный черновик убран"),
        Ok(false) => {}
        Err(e) => warn!(error = %e, "локальный черновик не убран"),
    }
}

/// Удалить черновик: перенести в «Удалённые» (`DeleteItem` с `MoveToDeletedItems`, как обычное
/// удаление и «Отменить» в OWA — из «Удалённых» его можно вернуть) и убрать из локальной базы,
/// если он там есть. Черновика на сервере уже нет (удалён в OWA) — не ошибка.
#[tauri::command]
pub(crate) async fn compose_discard_draft(draft_server_id: String, app: AppHandle, state: State<'_, AppState>, sync: State<'_, Arc<SyncState>>, cs: State<'_, ComposeState>) -> CmdResult<()> {
    let _busy = cs.sending.try_lock().map_err(|_| "Отправка уже идёт".to_string())?;
    let sid = draft_server_id.trim();
    if sid.is_empty() {
        return Err("Не указан черновик".into());
    }
    let transport = sync.transport().await.map_err(|e| e.to_string())?;
    let item = cs.item_id(sid);
    let results = step(&sync, "DeleteItem", CREATE_TIMEOUT, transport.delete_items(std::slice::from_ref(&item), DeleteMode::ToDeletedItems)).await.map_err(|f| f.message)?;
    if let Some(WriteResult::Failed { code, .. }) = results.first()
        && code != "ErrorItemNotFound"
    {
        warn!(code = %code, "сервер не удалил черновик");
        return Err(format!("Сервер отказал: {code}"));
    }
    cs.forget(sid);
    drop_local_draft(&app, &state.store, state.account, sid);
    info!("черновик перенесён в «Удалённые»");
    Ok(())
}

/// Сохранить черновик на сервере вместе с файлами, без отправки (кнопка «Сохранить черновик»,
/// Ctrl+S, «Сохранить» при отмене): нового — `CreateItem`, существующего (`draft_server_id`) —
/// `UpdateItem` с цитатой у ответа; затем новые файлы и удаление убранных, как у отправки.
/// Получатели не обязательны. В ответе — черновик (`draft`) и, если вложения менялись, их список
/// на сервере; если текст сохранён, а с вложениями не вышло, — `message` с причиной.
#[tauri::command]
pub(crate) async fn compose_save_draft(req: ComposeRequest, on_progress: Channel<UploadProgressDto>, state: State<'_, AppState>, sync: State<'_, Arc<SyncState>>, cs: State<'_, ComposeState>) -> Result<SendReport, ComposeFail> {
    const NOT_SAVED: &str = "Черновик не сохранён на сервере, текст остался в этом окне";
    let _busy = cs.sending.try_lock().map_err(|_| ComposeFail::fixed("Отправка уже идёт"))?;
    let (kind, msg, files) = prepare(&state, &req, false).await?;
    let existing = draft_id_of(&req);
    let attached = files.len();
    let started = Instant::now();
    let transport = sync.transport().await.map_err(|e| ComposeFail::connect(&e).prefixed(NOT_SAVED))?;
    let (id, touched, why, placed) = match write_draft(&state, &sync, &transport, &cs, &req, (kind, msg, files), DraftWrite { existing: existing.as_deref(), progress: upload_reporter(on_progress) }).await {
        Ok((id, touched)) => (id, touched, None, req.attachments.clone()),
        Err(DraftFailure::Before(why)) => {
            warn!(kind = ?req.kind, ?existing, ms = started.elapsed().as_millis() as u64, why = %why.message, retry = why.retry, "сохранение черновика не удалось");
            return Err(why.prefixed(NOT_SAVED));
        }
        Err(DraftFailure::After { id, why, touched, placed }) => (id, touched, Some(why), placed),
    };
    let files = if touched { server_files(&sync, &transport, &id).await } else { None };
    info!(kind = ?req.kind, attachments = attached, updated = existing.is_some(), attachments_failed = why.is_some(), ms = started.elapsed().as_millis() as u64, "черновик сохранён на сервере");
    let message = why.map(|w| format!("Текст черновика сохранён, а вложения изменить не вышло. {w}"));
    Ok(SendReport { draft_saved: true, message, ..SendReport::default() }.with_draft(draft_ref(&state, &id), files, placed))
}

/// Подсказки адресатов по началу адреса или слова имени. Первый вызов строит кэш по всей базе
/// (доли секунды), поэтому в блокирующем потоке.
#[tauri::command]
pub(crate) async fn recipients_suggest(prefix: String, limit: Option<usize>, state: State<'_, AppState>) -> CmdResult<Vec<RecipientSuggestionDto>> {
    let store = state.store.clone();
    let account = state.account;
    let limit = limit.unwrap_or(SUGGEST_DEFAULT).clamp(1, SUGGEST_MAX);
    tauri::async_runtime::spawn_blocking(move || {
        let rows = store.suggest_recipients(account, &prefix, limit).map_err(err)?;
        Ok(rows.into_iter().map(|r| RecipientSuggestionDto { name: r.name, email: r.email, weight: r.weight }).collect())
    })
    .await
    .map_err(err)?
}

#[tauri::command(async)]
pub(crate) fn signature_get(state: State<'_, AppState>) -> CmdResult<SignatureDto> {
    signature_of(&state.store, state.account)
}

/// Сохранить подпись локально. HTML очищается так же, как тело письма.
#[tauri::command(async)]
pub(crate) fn signature_set(html: String, auto_add: bool, state: State<'_, AppState>) -> CmdResult<()> {
    let sig = SignatureDto { html: crate::sanitize_html(&html, &Arc::new(InlineMap::new())), auto_add };
    store_signature(&state.store, state.account, &sig)
}

/// Подпись из настроек OWA (`GetUserConfiguration OWA.UserOptions`): очищается, сохраняется
/// локально и возвращается. Если в OWA подписи нет — ошибка строкой.
#[tauri::command]
pub(crate) async fn signature_import_owa(state: State<'_, AppState>, sync: State<'_, Arc<SyncState>>) -> CmdResult<SignatureDto> {
    let transport = sync.transport().await.map_err(|e| e.to_string())?;
    let found = step(&sync, "GetUserConfiguration", CREATE_TIMEOUT, transport.user_signature()).await.map_err(|f| f.message)?;
    let Some(owa) = found else { return Err("В настройках OWA подпись не задана".into()) };
    let sig = SignatureDto { html: crate::sanitize_html(&owa.html, &Arc::new(InlineMap::new())), auto_add: owa.auto_add };
    store_signature(&state.store, state.account, &sig)?;
    info!(chars = sig.html.chars().count(), auto_add = sig.auto_add, "подпись взята из OWA");
    Ok(sig)
}

/// Системный диалог выбора файлов для вложений; отмена — пустой список. Размер читается с диска
/// в блокирующем потоке; лимиты проверяются при отправке.
#[tauri::command]
pub(crate) async fn attachments_pick(app: AppHandle) -> CmdResult<Vec<PickedFile>> {
    let mut dialog = rfd::AsyncFileDialog::new().set_title("Вложить файлы");
    if let Some(window) = app.get_webview_window("main") {
        dialog = dialog.set_parent(&window);
    }
    let Some(chosen) = dialog.pick_files().await else { return Ok(vec![]) };
    let paths: Vec<std::path::PathBuf> = chosen.iter().map(|f| f.path().to_path_buf()).collect();
    // Выбранные файлы можно будет открыть щелчком по чипу вложения (`compose_file_open`).
    remember_picked(&paths);
    tauri::async_runtime::spawn_blocking(move || {
        Ok(paths
            .into_iter()
            .filter_map(|p| {
                let name = p.file_name().and_then(|n| n.to_str())?.to_string();
                let size = std::fs::metadata(&p).ok().filter(|m| m.is_file())?.len();
                Some(PickedFile { path: p.display().to_string(), name, size, cid: None })
            })
            .collect())
    })
    .await
    .map_err(err)?
}

// --- файлы, перетащенные в письмо (п. 37 обкатки) ---------------------------------------------
// Странице окна путь к брошенному файлу недоступен — только содержимое. Окно отдаёт его телом
// вызова, приложение кладёт копию рядом с базой учётной записи (`dropped/<случайное имя>/<имя
// файла>`), и дальше это такое же вложение-по-пути, как файл из диалога. Копия убирается после
// отправки письма; оставшиеся (письмо закрыли, не отправив) — через `DROPPED_KEEP`, если на них
// не ссылается локальный черновик.

const DROPPED_KEEP: Duration = Duration::from_secs(3 * 24 * 3600);

fn dropped_dir(store: &Store) -> std::path::PathBuf {
    store.path().parent().map(Path::to_path_buf).unwrap_or_default().join("dropped")
}

/// Имя брошенного файла, годное для диска: без пути, управляющих и запрещённых в Windows знаков,
/// без точек и пробелов по краям; пустое — «вложение».
pub(crate) fn dropped_file_name(raw: &str) -> String {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or("");
    let clean: String = base.chars().map(|c| if c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*') { '_' } else { c }).collect();
    let clean: String = clean.trim_matches(|c: char| c == '.' || c.is_whitespace()).chars().take(150).collect();
    if clean.is_empty() { "вложение".into() } else { clean }
}

/// Файл — копия в `dropped/<каталог>/<имя>`. Путь с `..` не годится: по составу он похож на
/// копию, а указывает наружу (`dropped/../файл` — это файл рядом с базой).
fn is_dropped_copy(store: &Store, file: &Path) -> bool {
    !file.components().any(|c| matches!(c, std::path::Component::ParentDir)) && file.parent().and_then(Path::parent) == Some(dropped_dir(store).as_path())
}

/// Убрать копии файлов отправленного письма (только те, что лежат в `dropped`).
fn forget_dropped(store: &Store, paths: &[String]) {
    for p in paths {
        let file = Path::new(p.trim());
        if let Some(dir) = file.parent().filter(|_| is_dropped_copy(store, file))
            && let Err(e) = std::fs::remove_dir_all(dir)
        {
            warn!(error = %e, "копия перетащенного файла не убрана");
        }
    }
}

/// Убрать копии старше `DROPPED_KEEP`, на которые не ссылается ни один локальный черновик.
fn sweep_dropped(store: &Store, account: AccountId) {
    let Ok(entries) = std::fs::read_dir(dropped_dir(store)) else { return };
    let referenced: String = store.local_drafts(account).map(|ds| ds.into_iter().map(|d| d.attachments_json).collect()).unwrap_or_default();
    let mut removed = 0usize;
    for e in entries.flatten() {
        let old = e.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|age| age > DROPPED_KEEP);
        let name = e.file_name();
        if old && !name.to_str().is_some_and(|n| referenced.contains(n)) && std::fs::remove_dir_all(e.path()).is_ok() {
            removed += 1;
        }
    }
    if removed > 0 {
        info!(removed, "старые копии перетащенных файлов убраны");
    }
}

/// Файл, брошенный в письмо: содержимое — тело вызова, имя — заголовок `x-file-name` (UTF-8 в
/// base64: в заголовке допустим только ASCII). Возвращает копию как выбранный файл.
#[tauri::command(async)]
pub(crate) fn attachment_drop(request: tauri::ipc::Request<'_>, state: State<'_, AppState>) -> CmdResult<PickedFile> {
    use base64::Engine as _;
    static SWEPT: std::sync::Once = std::sync::Once::new();
    SWEPT.call_once(|| sweep_dropped(&state.store, state.account));
    let tauri::ipc::InvokeBody::Raw(bytes) = request.body() else {
        return Err("Содержимое файла не получено".into());
    };
    let raw_name = request.headers().get("x-file-name").and_then(|v| base64::engine::general_purpose::STANDARD.decode(v.as_bytes()).ok()).and_then(|b| String::from_utf8(b).ok()).unwrap_or_default();
    let name = dropped_file_name(&raw_name);
    check_sizes(&[(name.clone(), bytes.len() as u64)])?;
    let dir = dropped_dir(&state.store).join(uuid::Uuid::new_v4().simple().to_string());
    let path = dir.join(&name);
    std::fs::create_dir_all(&dir).and_then(|()| std::fs::write(&path, bytes)).map_err(|e| {
        warn!(error = %e, bytes = bytes.len(), "перетащенный файл не сохранён");
        let _ = std::fs::remove_dir_all(&dir);
        format!("Не удалось сохранить файл «{name}»")
    })?;
    debug!(bytes = bytes.len(), "перетащенный файл сохранён для вложения");
    Ok(PickedFile { path: path.display().to_string(), name, size: bytes.len() as u64, cid: None })
}

/// Вложение письма, перетащенное в письмо, которое пишется (п. 43 обкатки): файл из кэша вложений,
/// а если его там нет — с сервера (`ensure_cached`, как у «Открыть» и «Сохранить как…»), копией в
/// `dropped`, как брошенный файл. Вложенное письмо без `.eml` в имени получает это расширение, как
/// при «Сохранить как…».
#[tauri::command]
pub(crate) async fn attachment_to_compose(attachment_pk: i64, state: State<'_, AppState>, sync: State<'_, Arc<SyncState>>, od: State<'_, crate::ondemand::OnDemand>) -> CmdResult<PickedFile> {
    stage_attachment(&state, &sync, &od, attachment_pk).await
}

/// Копия вложения письма для письма, которое пишется: общая часть `attachment_to_compose` и
/// письма, подготовленного агентом (`mcp_tools::create_draft`).
pub(crate) async fn stage_attachment(state: &AppState, sync: &SyncState, od: &crate::ondemand::OnDemand, attachment_pk: i64) -> CmdResult<PickedFile> {
    let row = state.store.attachment_of_account(state.account, attachment_pk).map_err(err)?.ok_or_else(|| "Вложения уже нет в базе".to_string())?;
    if let Some(size) = row.size {
        check_sizes(&[(row.name.clone().unwrap_or_else(|| "вложение".into()), size.max(0) as u64)])?;
    }
    let cached = crate::ondemand::ensure_cached(state, sync, od, attachment_pk).await?;
    let dir = dropped_dir(&state.store).join(uuid::Uuid::new_v4().simple().to_string());
    let (name, declared) = (row.name, row.content_type);
    tauri::async_runtime::spawn_blocking(move || {
        let mut file_name = dropped_file_name(name.as_deref().unwrap_or(""));
        if !file_name.to_ascii_lowercase().ends_with(".eml") && crate::embedded::is_message_file(name.as_deref(), declared.as_deref(), &cached) {
            file_name.push_str(".eml");
        }
        let size = std::fs::metadata(&cached).map(|m| m.len()).map_err(|_| "Файл вложения недоступен".to_string())?;
        check_sizes(&[(file_name.clone(), size)])?;
        let path = dir.join(&file_name);
        std::fs::create_dir_all(&dir).and_then(|()| std::fs::copy(&cached, &path)).map_err(|e| {
            warn!(error = %e, bytes = size, "вложение письма не скопировано для нового письма");
            let _ = std::fs::remove_dir_all(&dir);
            format!("Не удалось подготовить файл «{file_name}»")
        })?;
        debug!(bytes = size, "вложение письма подготовлено для нового письма");
        Ok(PickedFile { path: path.display().to_string(), name: file_name, size, cid: None })
    })
    .await
    .map_err(err)?
}

/// Содержимое копии, сохранённой `attachment_drop`: окно показывает по нему картинку текста письма
/// после восстановления письма или переноса в другое окно (прежний адрес картинки там уже не
/// действует). Читается только из каталога копий.
#[tauri::command(async)]
pub(crate) fn attachment_dropped_read(path: String, state: State<'_, AppState>) -> CmdResult<tauri::ipc::Response> {
    let file = Path::new(path.trim());
    if !is_dropped_copy(&state.store, file) {
        return Err("Файл не из копий вложений письма".into());
    }
    let bytes = std::fs::read(file).map_err(|_| "Копия картинки письма не найдена".to_string())?;
    check_sizes(&[("картинка".into(), bytes.len() as u64)])?;
    Ok(tauri::ipc::Response::new(bytes))
}

// --- открыть вложение письма, которое пишется (п. 57 обкатки) ---------------------------------
// Чип вложения в письме, которое пишется, открывает файл, как в карточке письма. Вложение с записью
// в базе (черновик, открытый из «Черновиков»; вложение пересылаемого письма) окно открывает теми
// же командами, что и в карточке. Здесь — два случая без записи: файл, приложенный с диска, и
// вложение черновика, о котором пока знает только сервер.

/// Сколько путей из диалога «Вложить файлы» помнить.
const PICKED_KEEP: usize = 256;

/// Файлы, выбранные диалогом «Вложить файлы» в этом запуске: `compose_file_open` отдаёт системе
/// только их, копии из `dropped` и файлы локальных черновиков, а не любой путь, присланный окном.
static PICKED: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());

fn remember_picked(paths: &[PathBuf]) {
    let mut picked = PICKED.lock().unwrap_or_else(|p| p.into_inner());
    for p in paths {
        picked.retain(|x| x != p);
        picked.push(p.clone());
    }
    let excess = picked.len().saturating_sub(PICKED_KEEP);
    picked.drain(..excess);
}

/// Файл принадлежит письму, которое пишется: копия в `dropped` (брошенный файл, вложение другого
/// письма, файл от агента), выбран диалогом в этом запуске или записан во вложениях локального
/// черновика (письмо восстановлено после перезапуска — диалог был в прошлом запуске).
fn is_letter_file(store: &Store, account: AccountId, file: &Path) -> bool {
    if is_dropped_copy(store, file) {
        return true;
    }
    if PICKED.lock().unwrap_or_else(|p| p.into_inner()).iter().any(|p| p == file) {
        return true;
    }
    store.local_drafts(account).is_ok_and(|drafts| drafts.iter().any(|d| serde_json::from_str::<Vec<PickedFile>>(&d.attachments_json).is_ok_and(|files| files.iter().any(|f| Path::new(f.path.trim()) == file))))
}

/// Можно ли отдать файл письма системному приложению; текст отказа — для пользователя.
fn letter_file_openable(store: &Store, account: AccountId, file: &Path) -> CmdResult<()> {
    if !is_letter_file(store, account, file) {
        return Err("Этот файл не из вложений письма".into());
    }
    if !file.is_file() {
        return Err("Файла уже нет на диске — приложите его заново".into());
    }
    if is_unsafe_to_open(file.file_name().and_then(|n| n.to_str())) {
        return Err("Файлы такого типа открывать небезопасно".into());
    }
    Ok(())
}

fn open_in_system(file: &Path) -> CmdResult<()> {
    open::that_detached(file).map_err(|e| {
        warn!(error = %e, "системное приложение не открыло файл письма");
        "Не удалось открыть файл системным приложением".to_string()
    })
}

/// Открыть системным приложением файл, приложенный к письму и ещё не загруженный на сервер.
#[tauri::command]
pub(crate) async fn compose_file_open(path: String, state: State<'_, AppState>) -> CmdResult<()> {
    let file = PathBuf::from(path.trim());
    let (store, account) = (state.store.clone(), state.account);
    tauri::async_runtime::spawn_blocking(move || {
        letter_file_openable(&store, account, &file)?;
        open_in_system(&file)
    })
    .await
    .map_err(err)?
}

/// Запись вложения в локальной базе: по ней окно открывает его теми же командами, что вложение письма.
#[derive(Serialize, Debug, PartialEq, Eq)]
pub(crate) struct StoredAttachmentDto {
    item_pk: i64,
    attachment_pk: i64,
}

/// Запись вложения черновика в базе по серверным номерам письма и вложения — если синхронизация
/// уже принесла черновик с этим вложением.
fn stored_draft_attachment(store: &Store, account: AccountId, draft_server_id: &str, attachment_server_id: &str) -> CmdResult<Option<StoredAttachmentDto>> {
    let Some((item_pk, false)) = store.item_pk_by_server_id(account, draft_server_id).map_err(err)? else { return Ok(None) };
    let rows = store.attachments_of_item(item_pk).map_err(err)?;
    Ok(rows.into_iter().find(|r| r.server_id == attachment_server_id).map(|r| StoredAttachmentDto { item_pk, attachment_pk: r.attachment_pk }))
}

/// Сколько скачанных копий вложений черновика помнить.
const FETCHED_KEEP: usize = 64;

/// Копии вложений черновика, скачанные `compose_attachment_open` в этом запуске (номер вложения на
/// сервере → файл): повторный щелчок не качает файл заново.
static FETCHED: std::sync::Mutex<Vec<(String, PathBuf)>> = std::sync::Mutex::new(Vec::new());

fn fetched_copy(attachment_server_id: &str) -> Option<PathBuf> {
    FETCHED.lock().unwrap_or_else(|p| p.into_inner()).iter().find(|(id, _)| id == attachment_server_id).map(|(_, p)| p.clone()).filter(|p| p.is_file())
}

fn remember_fetched(attachment_server_id: &str, path: &Path) {
    let mut fetched = FETCHED.lock().unwrap_or_else(|p| p.into_inner());
    fetched.retain(|(id, _)| id != attachment_server_id);
    fetched.push((attachment_server_id.to_string(), path.to_path_buf()));
    let excess = fetched.len().saturating_sub(FETCHED_KEEP);
    fetched.drain(..excess);
}

/// Открыть вложение черновика, записи которого у окна нет: черновик сохранён этим композером
/// (сохранение с файлами, неудачная отправка, «Развернуть») или перенесён в окно. Если
/// синхронизация уже принесла черновик в базу — возвращает запись, и окно открывает вложение как
/// вложение письма (окно просмотра или системное приложение). Иначе файл скачивается с сервера
/// копией в `dropped` и отдаётся системному приложению (`None`): окну просмотра нужна запись в
/// базе. Имя, тип и размер берутся у сервера, а не у окна: по имени решается, можно ли открывать.
#[tauri::command]
pub(crate) async fn compose_attachment_open(draft_server_id: String, attachment_server_id: String, state: State<'_, AppState>, sync: State<'_, Arc<SyncState>>, cs: State<'_, ComposeState>) -> CmdResult<Option<StoredAttachmentDto>> {
    let (draft_id, att_id) = (draft_server_id.trim().to_string(), attachment_server_id.trim().to_string());
    let (store, account, d, a) = (state.store.clone(), state.account, draft_id.clone(), att_id.clone());
    if let Some(found) = tauri::async_runtime::spawn_blocking(move || stored_draft_attachment(&store, account, &d, &a)).await.map_err(err)?? {
        return Ok(Some(found));
    }
    if let Some(copy) = fetched_copy(&att_id) {
        tauri::async_runtime::spawn_blocking(move || open_in_system(&copy)).await.map_err(err)??;
        return Ok(None);
    }
    let started = Instant::now();
    let transport = sync.transport().await.map_err(|e| e.to_string())?;
    let draft = step(&sync, "GetItem", REREAD_TIMEOUT, transport.get_draft(&cs.item_id(&draft_id))).await.map_err(|f| f.message)?;
    let meta = draft.file_attachments().find(|m| m.id == att_id).cloned().ok_or_else(|| "Этого вложения в черновике уже нет".to_string())?;
    // Имя, под которым файл ляжет на диск: по нему и по имени с сервера решается, можно ли открывать.
    let name = dropped_file_name(meta.name.as_deref().unwrap_or(""));
    if is_unsafe_to_open(meta.name.as_deref()) || is_unsafe_to_open(Some(&name)) {
        return Err("Файлы такого типа открывать небезопасно".into());
    }
    let limit = click_limit(&state.store, state.account);
    if meta.size.is_some_and(|s| s.max(0) as u64 > limit) {
        return Err(format!("Файл больше лимита {} МБ", limit / (1024 * 1024)));
    }
    let content = step(&sync, "GetAttachment", ATTACH_TIMEOUT, transport.get_attachment(&att_id, limit)).await.map_err(|f| f.message)?;
    let dir = dropped_dir(&state.store).join(uuid::Uuid::new_v4().simple().to_string());
    let declared = meta.content_type.clone().or(content.content_type);
    let bytes = content.bytes;
    let size = bytes.len();
    let path = tauri::async_runtime::spawn_blocking(move || -> CmdResult<PathBuf> {
        let path = dir.join(&name);
        std::fs::create_dir_all(&dir).and_then(|()| std::fs::write(&path, &bytes)).map_err(|e| {
            warn!(error = %e, bytes = bytes.len(), "вложение черновика не сохранено для просмотра");
            let _ = std::fs::remove_dir_all(&dir);
            "Не удалось сохранить файл вложения".to_string()
        })?;
        if let Err(e) = aiowa_store::mark_from_internet(&path) {
            warn!(error = %e, "не удалось поставить метку Zone.Identifier на вложение черновика");
        }
        // Вложенное письмо системе не отдаётся (п. 30), а окну просмотра нужна запись в базе.
        if crate::embedded::is_message_file(Some(&name), declared.as_deref(), &path) {
            let _ = std::fs::remove_dir_all(&dir);
            return Err("Это вложенное письмо: оно откроется в окне просмотра, когда черновик дойдёт до локальной базы — после ближайшей синхронизации".into());
        }
        Ok(path)
    })
    .await
    .map_err(err)??;
    info!(bytes = size, ms = started.elapsed().as_millis() as u64, "вложение черновика скачано для просмотра");
    remember_fetched(&att_id, &path);
    tauri::async_runtime::spawn_blocking(move || open_in_system(&path)).await.map_err(err)??;
    Ok(None)
}

/// Для сквозных тестов сервера (`mcp.rs`): то, что делает окно с письмом агента.
#[cfg(test)]
pub(crate) mod tests_support {
    use super::*;

    /// Окно открыло письмо агента и забирает его в редактор с телом `body_html` (текст агента с
    /// подписью). `None` — забрало; иначе время записи письма, которое оказалось в базе.
    pub(crate) fn opened(store: &Store, account: AccountId, draft_id: &str, body_html: &str) -> Option<i64> {
        let row = store.local_draft(draft_id).unwrap().expect("письмо в базе");
        let seen = row.updated_at;
        let mut d = LocalDraftDto::from_row(row);
        d.origin = format!("mcp:{}", d.origin.strip_prefix(aiowa_store::ORIGIN_AGENT_NEW).expect("письмо агента ещё не открыто"));
        d.body_html = body_html.to_string();
        claim_agent_draft(store, account, &d, seen).unwrap().map(|fresh| fresh.updated_ms)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agent_store(tag: &str) -> (Store, AccountId) {
        let dir = std::env::temp_dir().join(format!("aiowa-agent-draft-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(dir.join("mail.db")).unwrap();
        let acc = store.account("h", "u").unwrap();
        (store, acc)
    }

    fn agent_letter(files: Vec<PickedFile>) -> AgentDraft {
        AgentDraft { kind: ComposeKindDto::New, reference_item_pk: None, to: Some(vec!["Анна <anna@y.ru>".into()]), cc: Some(vec!["ivan@x.ru".into()]), subject: Some("Сроки".into()), body: "Первый текст".into(), files, client: "Claude".into() }
    }

    #[test]
    fn editor_blocks_go_back_to_agent_text() {
        for text in ["Добрый день!\n\nСогласны: 2 < 3 & <b>жирно</b> &lt; &amp;.", "одна строка", "a\n\n\nb", ""] {
            assert_eq!(editor_html_to_text(&text_to_editor_html(text)), text, "{text}");
        }
        assert_eq!(editor_html_to_text(&text_to_editor_html("  с краями  \r\n  отступ  \n")), "с краями\n  отступ");
    }

    #[test]
    fn closing_repeated_by_the_signature_is_cut() {
        let sig = Some("С уважением,");
        // Прощание в конце текста — то же, с чего начинается подпись: регистр и знаки не важны.
        assert_eq!(without_repeated_closing("Готов посчитать ставку.\n\nС уважением,", sig), ("Готов посчитать ставку.", true));
        assert_eq!(without_repeated_closing("Готов посчитать ставку.\nс уважением", sig), ("Готов посчитать ставку.", true));
        // Имя и должность под прощанием уходят вместе с ним: их даёт подпись.
        assert_eq!(without_repeated_closing("Текст.\r\n\r\nС уважением,\r\nИван Петров\r\nинженер", sig), ("Текст.", true));
        // Другое прощание, прощание в середине текста и текст из одного прощания не трогаются.
        for kept in ["Текст.\n\nС наилучшими пожеланиями,\nИван", "С уважением,\nк вашему опыту\nи труду\nотношусь\nвсерьёз.\nЖду ответа.", "С уважением,", "С уважением,\nИван"] {
            assert_eq!(without_repeated_closing(kept, sig), (kept, false), "{kept}");
        }
        // Подписи нет или её первая строка слишком коротка, чтобы быть прощанием.
        assert_eq!(without_repeated_closing("Текст.\n\nС уважением,", None), ("Текст.\n\nС уважением,", false));
        assert_eq!(without_repeated_closing("Текст.\n--", Some("--")), ("Текст.\n--", false));
    }

    #[test]
    fn agent_letter_loses_the_closing_only_when_the_signature_adds_it() {
        let (store, acc) = agent_store("closing");
        let letter = |body: &str| AgentDraft { body: body.into(), ..agent_letter(vec![]) };
        let text = |id: &str| editor_html_to_text(&LocalDraftDto::from_row(store.local_draft(id).unwrap().unwrap()).body_html);
        // Подписи нет: текст агента остаётся как есть.
        let plain = save_agent_draft(&store, acc, "u", letter("Согласны.\n\nС уважением,")).unwrap();
        assert_eq!((text(&plain.draft_id).as_str(), plain.closing_trimmed), ("Согласны.\n\nС уважением,", false));
        // Подпись записана, но сама не добавляется: то же.
        let html = "<div>С уважением,</div><div><b>Иван Петров</b></div><div>ООО «Насосы»</div>";
        store_signature(&store, acc, &SignatureDto { html: html.into(), auto_add: false }).unwrap();
        assert!(!save_agent_draft(&store, acc, "u", letter("Согласны.\n\nС уважением,")).unwrap().closing_trimmed);
        // Подпись добавляется сама и начинается с прощания: второго в письме не будет.
        store_signature(&store, acc, &SignatureDto { html: html.into(), auto_add: true }).unwrap();
        let made = save_agent_draft(&store, acc, "u", letter("Согласны.\n\nС уважением,")).unwrap();
        assert_eq!((text(&made.draft_id).as_str(), made.closing_trimmed), ("Согласны.", true));
        let clean = save_agent_draft(&store, acc, "u", letter("Согласны.")).unwrap();
        assert_eq!((text(&clean.draft_id).as_str(), clean.closing_trimmed), ("Согласны.", false));
        // Правка текста проходит ту же проверку; правка одной темы её не касается.
        let fixed = update_agent_draft(&store, acc, &clean.draft_id, &AgentDraftPatch { body: Some("Согласны, срок прежний.\n\nС уважением,\nИван".into()), ..Default::default() }, 10).unwrap();
        assert_eq!((text(&clean.draft_id).as_str(), fixed.saved.closing_trimmed), ("Согласны, срок прежний.", true));
        let renamed = update_agent_draft(&store, acc, &clean.draft_id, &AgentDraftPatch { subject: Some("Срок".into()), ..Default::default() }, 10).unwrap();
        assert_eq!((text(&clean.draft_id).as_str(), renamed.saved.closing_trimmed), ("Согласны, срок прежний.", false));
    }

    #[test]
    fn agent_fix_and_window_claim_do_not_overwrite_each_other() {
        let (store, acc) = agent_store("claim");
        let made = save_agent_draft(&store, acc, "u", agent_letter(vec![])).unwrap();
        let id = made.draft_id.as_str();
        let read = |store: &Store| LocalDraftDto::from_row(store.local_draft(id).unwrap().unwrap());
        let opened = |d: &LocalDraftDto| LocalDraftDto { origin: "mcp:Claude".into(), body_html: format!("{}<div>подпись</div>", d.body_html), ..d.clone() };

        // Окно прочитало письмо для редактора, а агент в этот миг его поправил: запись окна по
        // устаревшему чтению не проходит, окну возвращается исправленное.
        let stale = read(&store);
        let fixed = update_agent_draft(&store, acc, id, &AgentDraftPatch { body: Some("Второй текст".into()), to: Some(vec!["ivan@x.ru".into()]), ..Default::default() }, 20).unwrap();
        assert_eq!((fixed.changed.as_slice(), fixed.saved.to.as_slice(), fixed.saved.cc.is_empty()), (["to", "body"].as_slice(), ["ivan@x.ru".to_string()].as_slice(), true), "адрес перешёл из копии в «Кому»");
        let fresh = claim_agent_draft(&store, acc, &opened(&stale), stale.updated_ms).unwrap().expect("окну возвращается свежее письмо");
        assert_eq!((fresh.body_html.as_str(), fresh.origin.as_str()), ("<div>Второй текст</div>", "mcp-new:Claude"));
        assert_eq!(read(&store).body_html, "<div>Второй текст</div>", "правка агента не затёрта");

        // Со свежим чтением окно забирает письмо: отметка меняется, тело — с подписью.
        assert!(claim_agent_draft(&store, acc, &opened(&fresh), fresh.updated_ms).unwrap().is_none());
        let taken = read(&store);
        assert_eq!((taken.origin.as_str(), taken.body_html.as_str(), taken.created_ms), ("mcp:Claude", "<div>Второй текст</div><div>подпись</div>", stale.created_ms));
        // Теперь письмо авторское: агенту — отказ, письмо не меняется.
        assert_eq!(update_agent_draft(&store, acc, id, &AgentDraftPatch { body: Some("Третий".into()), ..Default::default() }, 20).unwrap_err(), AgentDraftRefusal::Taken);
        assert_eq!(agent_draft_state(&store, acc, id), Err(AgentDraftRefusal::Taken));
        assert_eq!(read(&store).body_html, taken.body_html);
        // Повторный захват (полоса перечитана с опозданием) отдаёт то, что в базе, и ничего не пишет.
        assert_eq!(claim_agent_draft(&store, acc, &opened(&fresh), fresh.updated_ms).unwrap().map(|d| d.origin), Some("mcp:Claude".to_string()));
        assert_eq!(read(&store).updated_ms, taken.updated_ms);
        // Письма нет: правке — «нет такого», окну — ошибка. Неоткрытым письмо окно не записывает.
        store.local_draft_drop(id).unwrap();
        assert_eq!(agent_draft_state(&store, acc, id), Err(AgentDraftRefusal::Gone));
        assert!(claim_agent_draft(&store, acc, &opened(&fresh), fresh.updated_ms).unwrap_err().contains("уже нет"));
        assert!(claim_agent_draft(&store, acc, &fresh, fresh.updated_ms).unwrap_err().contains("только письмо агента"));
    }

    #[test]
    fn agent_fix_respects_limits_and_keeps_forward_without_text() {
        let (store, acc) = agent_store("limits");
        let file = |n: usize| PickedFile { path: format!("C:/нет/{n}/файл{n}.txt"), name: format!("файл{n}.txt"), size: 10, cid: None };
        let made = save_agent_draft(&store, acc, "u", agent_letter(vec![file(1), file(2)])).unwrap();
        let id = made.draft_id.as_str();
        let fix = |patch: AgentDraftPatch| update_agent_draft(&store, acc, id, &patch, 3);
        let names = |u: &AgentDraftUpdated| u.saved.files.iter().map(|(n, _)| n.clone()).collect::<Vec<_>>();

        // Предел числа файлов и размеров — по итогу правки, а не по добавленному.
        assert_eq!(fix(AgentDraftPatch { add_files: vec![file(3), file(4)], ..Default::default() }).unwrap_err(), AgentDraftRefusal::Invalid("К письму можно приложить не больше 3 файлов".into()));
        let swapped = fix(AgentDraftPatch { add_files: vec![file(3), file(4)], remove_files: vec!["файл1.txt".into()], ..Default::default() }).unwrap();
        assert_eq!((names(&swapped), swapped.changed.as_slice()), (vec!["файл2.txt".to_string(), "файл3.txt".to_string(), "файл4.txt".to_string()], ["attachments"].as_slice()));
        let big = PickedFile { size: MAX_ATTACHMENT_BYTES + 1, ..file(5) };
        assert!(matches!(fix(AgentDraftPatch { add_files: vec![big], remove_files: vec!["файл2.txt".into()], ..Default::default() }), Err(AgentDraftRefusal::Invalid(m)) if m.contains("больше лимита")));
        assert!(matches!(fix(AgentDraftPatch { remove_files: vec!["файл1.txt".into()], ..Default::default() }), Err(AgentDraftRefusal::Invalid(m)) if m.contains("«файл2.txt», «файл3.txt», «файл4.txt»")), "убранного раньше файла в письме уже нет");
        let long = "я".repeat(AGENT_BODY_CHARS + 1);
        assert!(matches!(fix(AgentDraftPatch { body: Some(long), ..Default::default() }), Err(AgentDraftRefusal::Invalid(m)) if m.contains("длиннее")));
        // Пустой список копии её убирает; тема режется до предела.
        let cleared = fix(AgentDraftPatch { cc: Some(vec![]), subject: Some("т".repeat(300)), ..Default::default() }).unwrap();
        assert_eq!((cleared.saved.cc.len(), cleared.saved.to.len(), cleared.saved.subject.chars().count()), (0, 1, AGENT_SUBJECT_CHARS));

        // Новое письмо без текста не остаётся; пересылка — может.
        assert!(matches!(fix(AgentDraftPatch { body: Some("  ".into()), ..Default::default() }), Err(AgentDraftRefusal::Invalid(m)) if m.contains("текст письма")));
        let mut row = store.local_draft(id).unwrap().unwrap();
        row.kind = "forward".into();
        store.local_draft_save(acc, &row).unwrap();
        let forward = fix(AgentDraftPatch { body: Some("  ".into()), ..Default::default() }).unwrap();
        assert_eq!((forward.kind, store.local_draft(id).unwrap().unwrap().body_html.as_str()), (ComposeKindDto::Forward, ""));
        // Что ждёт автора: одно письмо с текстом агента; открытых пока нет.
        let (waiting, taken) = waiting_agent_drafts(&store, acc).unwrap();
        assert_eq!((waiting.len(), taken, waiting[0].body.as_str(), waiting[0].client.as_str(), waiting[0].files.len()), (1, 0, "", "Claude", 3));
        assert!(waiting[0].updated_ms > waiting[0].created_ms);
    }

    #[test]
    fn agent_text_becomes_escaped_editor_blocks() {
        assert_eq!(text_to_editor_html("  Добрый день!\r\n\r\nСогласны: 2 < 3 & <b>жирно</b>.  \n"), "<div>Добрый день!</div><div><br></div><div>Согласны: 2 &lt; 3 &amp; &lt;b&gt;жирно&lt;/b&gt;.</div>");
        assert_eq!(text_to_editor_html("   "), "");
    }

    #[test]
    fn agent_recipients_are_parsed_or_refused() {
        let plain = parse_recipient(" ivan@x.ru ").unwrap();
        assert_eq!((plain.name.as_deref(), plain.email.as_str()), (None, "ivan@x.ru"));
        let named = parse_recipient("\"Иван Петров\" <ivan@x.ru>").unwrap();
        assert_eq!((named.name.as_deref(), named.email.as_str()), (Some("Иван Петров"), "ivan@x.ru"));
        assert_eq!(parse_recipient("ivan@x.ru <ivan@x.ru>").unwrap().name, None, "имя, равное адресу, не нужно");
        for bad in ["Иван Петров", "ivan@", "a@b.ru, c@d.ru", "<ivan@x.ru", ""] {
            assert!(parse_recipient(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn files_with_keys_and_relative_paths_are_not_attached_for_an_agent() {
        for bad in ["C:/Users/u/.ssh/config", "C:/Users/u/.tauri/updater.key", "D:/work/server.pem", "D:/work/.env", "D:/work/.env.local", "D:/x/id_rsa", "C:/data/AIOWA/h/u/mail.db", "C:/data/AIOWA/h/u/mail.db-wal", "D:/keys/store.KDBX"] {
            assert!(sensitive_path(Path::new(bad)).is_some(), "{bad}");
        }
        for fine in ["D:/work/отчёт.xlsx", "C:/Users/u/Documents/смета.pdf", "D:/work/keynote.txt", "D:/work/environment.md"] {
            assert!(sensitive_path(Path::new(fine)).is_none(), "{fine}");
        }
        let dir = std::env::temp_dir().join(format!("aiowa-agent-file-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(dir.join("mail.db")).unwrap();
        assert!(stage_agent_file(&store, "отчёт.txt").unwrap_err().contains("полный путь"));
        assert!(stage_agent_file(&store, &dir.join("нет такого.txt").display().to_string()).unwrap_err().contains("не найден"));
        assert!(stage_agent_file(&store, &dir.display().to_string()).unwrap_err().contains("не файл"), "каталог — не вложение");
        let key = dir.join("secret.key");
        std::fs::write(&key, b"k").unwrap();
        assert!(stage_agent_file(&store, &key.display().to_string()).unwrap_err().contains("нельзя"));
        // Обычный файл: копия рядом с базой, исходный файл можно менять.
        let src = dir.join("отчёт.txt");
        std::fs::write(&src, "первая версия").unwrap();
        let staged = stage_agent_file(&store, &src.display().to_string()).unwrap();
        assert_eq!((staged.name(), staged.size()), ("отчёт.txt", "первая версия".len() as u64));
        std::fs::write(&src, "вторая").unwrap();
        assert_eq!(std::fs::read_to_string(&staged.path).unwrap(), "первая версия");
        assert_eq!(Path::new(&staged.path).parent().and_then(Path::parent), Some(dropped_dir(&store).as_path()));
        forget_staged(&store, std::slice::from_ref(&staged));
        assert!(!Path::new(&staged.path).exists());
    }

    #[test]
    fn inline_images_go_only_while_referenced_and_once() {
        let req = |body: &str, inline: &[(&str, &str)]| ComposeRequest {
            body_html: body.into(),
            inline_images: inline.iter().map(|(cid, path)| InlineImageDto { cid: (*cid).into(), path: (*path).into() }).collect(),
            ..request(r#"{"kind":"new","reference_item_pk":null}"#)
        };
        // Уходит картинка, на которую текст ссылается; убранная из текста и повтор — нет.
        let r = req(r#"<p>Снимок: <img src="cid:a1@aiowa"></p>"#, &[("a1@aiowa", "C:/d/1/image.png"), ("b2@aiowa", "C:/d/2/image.png"), ("a1@aiowa", "C:/d/3/image.png")]);
        assert_eq!(referenced_inline(&r).unwrap(), vec![("C:/d/1/image.png".to_string(), "a1@aiowa".to_string())]);
        // Идентификатор придумывает окно: посторонние знаки в запрос не попадают.
        assert!(referenced_inline(&req("<p>x</p>", &[("a\"b", "C:/d/1/image.png")])).is_err());
        assert!(referenced_inline(&req("<p>x</p>", &[("", "C:/d/1/image.png")])).is_err());

        // Сверка с сервером: картинка с тем же Content-ID уже приложена — второй раз не грузится,
        // даже если имя и размер у файла из списка вложений совпали бы.
        let file = |name: &str, cid: Option<&str>| OutgoingAttachment { content_id: cid.map(String::from), name: name.into(), content_type: None, bytes: vec![0; 5] };
        let meta = |name: &str, inline: bool, cid: Option<&str>| AttachmentMeta { id: format!("id-{name}"), name: Some(name.into()), content_type: None, size: Some(5), is_inline: inline, content_id: cid.map(String::from) };
        let on_server = [meta("image.png", true, Some("<A1@aiowa>"))];
        let seen = seen_on_server(&[file("image.png", Some("a1@aiowa")), file("image.png", Some("c3@aiowa")), file("image.png", None)], &on_server);
        assert_eq!(seen, vec![Seen::Same, Seen::New, Seen::New]);
    }

    #[test]
    fn fetched_draft_attachment_is_reused_while_its_copy_exists() {
        // П. 57: вложение черновика, скачанное для просмотра, второй щелчок не качает заново.
        let dir = std::env::temp_dir().join(format!("aiowa-p57-fetched-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("смета.pdf");
        std::fs::write(&file, b"pdf").unwrap();
        remember_fetched("P57-ATT-1", &file);
        assert_eq!(fetched_copy("P57-ATT-1"), Some(file.clone()));
        assert_eq!(fetched_copy("P57-ATT-другое"), None);
        // Копию убрали (письмо отправлено, `forget_dropped`) — качать заново, а не открывать пустоту.
        std::fs::remove_file(&file).unwrap();
        assert_eq!(fetched_copy("P57-ATT-1"), None);
        // Память ограничена: старые записи вытесняются.
        for i in 0..FETCHED_KEEP + 5 {
            remember_fetched(&format!("P57-MANY-{i}"), &dir.join("нет.pdf"));
        }
        let kept = FETCHED.lock().unwrap_or_else(|p| p.into_inner());
        assert!(kept.len() <= FETCHED_KEEP, "записей {}", kept.len());
        assert!(!kept.iter().any(|(id, _)| id == "P57-ATT-1" || id == "P57-MANY-0"));
        assert!(kept.iter().any(|(id, _)| *id == format!("P57-MANY-{}", FETCHED_KEEP + 4)));
        drop(kept);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn disk_name_of_a_draft_attachment_is_checked_before_opening() {
        // П. 57: имя с сервера чистится перед записью на диск — запрет открытия смотрит и на итог.
        for raw in ["запуск.bat", "запуск.bat.", "запуск.bat  ", "отчёт.pdf.exe", "папка/запуск.cmd", "a:b.vbs"] {
            let disk = dropped_file_name(raw);
            assert!(is_unsafe_to_open(Some(raw)) || is_unsafe_to_open(Some(&disk)), "{raw:?} ляжет как {disk:?}");
        }
        for raw in ["смета.pdf", "таблица.xlsx", "фото.JPG", "без расширения", ""] {
            assert!(!is_unsafe_to_open(Some(raw)) && !is_unsafe_to_open(Some(&dropped_file_name(raw))), "{raw:?}");
        }
    }

    #[test]
    fn dropped_file_name_is_safe_for_disk() {
        assert_eq!(dropped_file_name("отчёт за 01.11.pdf"), "отчёт за 01.11.pdf");
        assert_eq!(dropped_file_name("C:\\папка\\счёт.xlsx"), "счёт.xlsx");
        assert_eq!(dropped_file_name("a/b/../план?*.docx"), "план__.docx");
        assert_eq!(dropped_file_name("  имя. "), "имя");
        assert_eq!(dropped_file_name(""), "вложение");
        assert_eq!(dropped_file_name("..."), "вложение");
        assert_eq!(dropped_file_name(&"я".repeat(400)).chars().count(), 150);
    }

    fn r(kind: i64, name: Option<&str>, email: Option<&str>) -> RecipientDto {
        RecipientDto { kind, name: name.map(String::from), email: email.map(String::from) }
    }

    fn emails(rs: &[ComposeRecipientDto]) -> Vec<&str> {
        rs.iter().map(|r| r.email.as_str()).collect()
    }

    #[test]
    fn subject_prefix_is_not_duplicated() {
        use ComposeKindDto::*;
        assert_eq!(subject_with_prefix(Reply, Some("Отчёт")), "RE: Отчёт");
        assert_eq!(subject_with_prefix(ReplyAll, Some("  Отчёт ")), "RE: Отчёт");
        assert_eq!(subject_with_prefix(Reply, Some("RE: Отчёт")), "RE: Отчёт");
        assert_eq!(subject_with_prefix(Reply, Some("Re: Отчёт")), "Re: Отчёт");
        assert_eq!(subject_with_prefix(Reply, Some("re: отчёт")), "re: отчёт");
        assert_eq!(subject_with_prefix(Reply, Some("Ответ: Отчёт")), "Ответ: Отчёт");
        assert_eq!(subject_with_prefix(Forward, Some("Отчёт")), "FW: Отчёт");
        assert_eq!(subject_with_prefix(Forward, Some("FW: Отчёт")), "FW: Отчёт");
        assert_eq!(subject_with_prefix(Forward, Some("Fwd: Отчёт")), "Fwd: Отчёт");
        assert_eq!(subject_with_prefix(Forward, Some("FWD: Отчёт")), "FWD: Отчёт");
        assert_eq!(subject_with_prefix(Forward, Some("Пересл: Отчёт")), "Пересл: Отчёт");
        // Ответ на пересылку и пересылка ответа получают свой префикс, как в OWA.
        assert_eq!(subject_with_prefix(Reply, Some("FW: Отчёт")), "RE: FW: Отчёт");
        assert_eq!(subject_with_prefix(Forward, Some("RE: Отчёт")), "FW: RE: Отчёт");
        assert_eq!(subject_with_prefix(Reply, None), "RE:");
        assert_eq!(subject_with_prefix(Forward, Some("   ")), "FW:");
        assert_eq!(subject_with_prefix(New, Some("RE: x")), "RE: x");
        // «Remont» не префикс: нужен двоеточие.
        assert_eq!(subject_with_prefix(Reply, Some("Remont")), "RE: Remont");
    }

    #[test]
    fn reply_all_excludes_own_addresses_and_duplicates() {
        let own = vec!["me@x.ru".to_string(), "alias@x.ru".to_string()];
        let recipients = [
            r(1, Some("Я"), Some("Me@X.ru")),
            r(1, Some("Борис"), Some("b@y.ru")),
            r(1, None, Some("B@Y.RU")),
            r(1, Some("Устаревший"), Some("/o=Org/ou=Exchange/cn=Recipients/cn=old")),
            r(1, Some("Без адреса"), None),
            r(2, Some("Вера"), Some("v@z.ru")),
            r(2, None, Some("alias@x.ru")),
            r(2, Some("Анна"), Some("a@y.ru")),
            r(3, Some("Скрытый"), Some("hidden@y.ru")),
        ];
        let (to, cc) = reply_recipients(ComposeKindDto::ReplyAll, Some("Анна"), Some("a@y.ru"), &[], &recipients, &own);
        assert_eq!(emails(&to), vec!["a@y.ru", "b@y.ru"], "отправитель, затем «Кому» без своих, повторов и EX");
        assert_eq!(emails(&cc), vec!["v@z.ru"], "«Копия» без своих и без тех, кто уже в «Кому»; скрытые не возвращаются");
        assert_eq!(to[0].name.as_deref(), Some("Анна"));
        assert_eq!(to[1].name.as_deref(), Some("Борис"));

        let (to, cc) = reply_recipients(ComposeKindDto::Reply, Some("Анна"), Some("a@y.ru"), &[], &recipients, &own);
        assert_eq!(emails(&to), vec!["a@y.ru"]);
        assert!(cc.is_empty());

        // Ответ всем на собственное письмо: отправитель исключён, остальные остаются.
        let (to, _) = reply_recipients(ComposeKindDto::ReplyAll, None, Some("ME@x.ru"), &[], &recipients, &own);
        assert_eq!(emails(&to), vec!["b@y.ru"]);
        // Если кроме своих адресов никого нет — отправитель возвращается в «Кому».
        let only_me = [r(1, None, Some("alias@x.ru"))];
        let (to, _) = reply_recipients(ComposeKindDto::ReplyAll, None, Some("me@x.ru"), &[], &only_me, &own);
        assert_eq!(emails(&to), vec!["me@x.ru"]);

        // Имя, совпадающее с адресом, не дублируется в чипе.
        let (to, _) = reply_recipients(ComposeKindDto::Reply, Some("a@y.ru"), Some("a@y.ru"), &[], &[], &own);
        assert_eq!(to[0].name, None);

        assert_eq!(reply_recipients(ComposeKindDto::Forward, Some("Анна"), Some("a@y.ru"), &[], &recipients, &own), (vec![], vec![]));
        assert_eq!(reply_recipients(ComposeKindDto::New, Some("Анна"), Some("a@y.ru"), &[], &recipients, &own), (vec![], vec![]));
        assert_eq!(reply_recipients(ComposeKindDto::Reply, Some("Без адреса"), None, &[], &recipients, &own), (vec![], vec![]));
    }

    #[test]
    fn reply_to_replaces_sender() {
        let own = vec!["me@x.ru".to_string()];
        let p = |name: Option<&str>, email: &str| ParticipantDto { name: name.map(String::from), email: Some(email.into()) };
        let reply_to = [p(Some("Владелец списка"), "owner@list.ru"), p(None, "help@list.ru")];
        let recipients = [r(1, Some("Я"), Some("me@x.ru")), r(1, Some("Борис"), Some("b@y.ru")), r(2, Some("Вера"), Some("v@z.ru"))];

        // «Ответить»: все адреса Reply-To вместо отправителя.
        let (to, cc) = reply_recipients(ComposeKindDto::Reply, Some("Рассылка"), Some("list@list.ru"), &reply_to, &recipients, &own);
        assert_eq!(emails(&to), vec!["owner@list.ru", "help@list.ru"]);
        assert_eq!(to[0].name.as_deref(), Some("Владелец списка"));
        assert!(cc.is_empty());

        // «Ответить всем»: Reply-To, затем «Кому» без своих; отправитель рассылки не добавляется.
        let (to, cc) = reply_recipients(ComposeKindDto::ReplyAll, Some("Рассылка"), Some("list@list.ru"), &reply_to, &recipients, &own);
        assert_eq!(emails(&to), vec!["owner@list.ru", "help@list.ru", "b@y.ru"]);
        assert_eq!(emails(&cc), vec!["v@z.ru"]);

        // Reply-To без SMTP-адреса (EX или пусто) отбрасывается; если никого не осталось — пусто, как и у отправителя без адреса.
        let bad = [p(Some("Устаревший"), "/o=Org/ou=Exchange/cn=Recipients/cn=old"), ParticipantDto { name: Some("Без адреса".into()), email: None }];
        let (to, _) = reply_recipients(ComposeKindDto::Reply, Some("Анна"), Some("a@y.ru"), &bad, &recipients, &own);
        assert!(to.is_empty(), "Reply-To есть, но без годных адресов: отправитель не подставляется (заголовок просил не ему)");

        // Повтор Reply-To в «Кому» оригинала не дублируется.
        let dup = [r(1, Some("Владелец"), Some("OWNER@list.ru"))];
        let (to, _) = reply_recipients(ComposeKindDto::ReplyAll, None, Some("list@list.ru"), &reply_to[..1], &dup, &own);
        assert_eq!(emails(&to), vec!["owner@list.ru"]);

        // Пересылка и новое письмо Reply-To не трогают.
        assert_eq!(reply_recipients(ComposeKindDto::Forward, None, Some("list@list.ru"), &reply_to, &recipients, &own), (vec![], vec![]));
    }

    #[test]
    fn email_format_check() {
        assert!(looks_like_email("user@example.org"));
        assert!(looks_like_email("  Ivan.Petrov@corp.example.ru "));
        assert!(looks_like_email("иван@почта.рф"));
        assert!(!looks_like_email(""));
        assert!(!looks_like_email("user"));
        assert!(!looks_like_email("user@"));
        assert!(!looks_like_email("@example.org"));
        assert!(!looks_like_email("user@localhost"));
        assert!(!looks_like_email("user@.example.org"));
        assert!(!looks_like_email("user@example.org."));
        assert!(!looks_like_email("user@@example.org"));
        assert!(!looks_like_email("user name@example.org"));
        assert!(!looks_like_email("Иван <ivan@example.org>"));
        assert!(!looks_like_email("a@b.c,d@e.f"));
        assert!(!looks_like_email("/o=Org/ou=Exchange/cn=Recipients/cn=old"));
    }

    #[test]
    fn outgoing_validates_recipients_and_cleans_body() {
        let req = ComposeRequest {
            kind: ComposeKindDto::New,
            reference_item_pk: None,
            to: vec![ComposeRecipientDto { name: Some(" Анна ".into()), email: " a@y.ru ".into() }],
            cc: vec![],
            bcc: vec![],
            subject: "  Тема  ".into(),
            body_html: r#"<div onclick="x()">Привет<script>alert(1)</script><a href="javascript:1">ссылка</a></div>"#.into(),
            attachments: vec![],
            draft_server_id: None,
            removed_attachment_ids: vec![],
            local_draft_id: None,
            without_quote: false,
            importance: Importance::High,
            inline_images: vec![],
            removed_original: vec![],
        };
        let msg = outgoing(&req, true).unwrap();
        assert_eq!(msg.importance, Importance::High, "важность из окна уходит в письмо");
        assert_eq!(msg.subject, "Тема");
        assert_eq!(msg.to[0].email.as_deref(), Some("a@y.ru"));
        assert_eq!(msg.to[0].name.as_deref(), Some("Анна"));
        assert_eq!(msg.to[0].routing_type.as_deref(), Some("SMTP"));
        assert!(!msg.body_html.contains("script") && !msg.body_html.contains("onclick") && !msg.body_html.contains("javascript:"), "{}", msg.body_html);
        assert!(msg.body_html.contains("Привет"));

        let empty = ComposeRequest { to: vec![], ..req };
        assert_eq!(outgoing(&empty, true).unwrap_err(), "Укажите хотя бы одного получателя");
        assert!(outgoing(&empty, false).is_ok(), "черновик можно сохранить без получателей");

        let bad = ComposeRequest { bcc: vec![ComposeRecipientDto { name: None, email: "кто-то".into() }], ..empty };
        assert!(outgoing(&bad, false).unwrap_err().contains("не похож на почтовый"));

        // Ссылки на инлайновые вложения черновика уходят на сервер как были, а не теряются.
        let pictures = ComposeRequest { body_html: r#"<p>Лого: <img src="cid:image001.png@01DA"> <img src="https://x.ru/a.png"></p>"#.into(), ..bad };
        let body = outgoing(&ComposeRequest { bcc: vec![], ..pictures }, false).unwrap().body_html;
        assert!(body.contains(r#"src="cid:image001.png@01DA""#) && body.contains(r#"src="https://x.ru/a.png""#), "{body}");
    }

    #[test]
    fn attachment_limits() {
        let mib = 1024 * 1024;
        assert!(check_sizes(&[]).is_ok());
        assert!(check_sizes(&[("a.pdf".into(), 25 * mib)]).is_ok(), "ровно 25 МиБ проходит");
        assert_eq!(check_sizes(&[("a.pdf".into(), 25 * mib + 1)]).unwrap_err(), "Файл «a.pdf» больше лимита 25 МиБ");
        assert!(check_sizes(&[("a.pdf".into(), 20 * mib), ("b.pdf".into(), 15 * mib)]).is_ok(), "ровно 35 МиБ вместе проходит");
        assert_eq!(check_sizes(&[("a.pdf".into(), 20 * mib), ("b.pdf".into(), 15 * mib + 1)]).unwrap_err(), "Вложения вместе больше лимита 35 МиБ");
        assert!(check_sizes(&[("a".into(), u64::MAX), ("b".into(), 1)]).is_err(), "переполнение не обходит лимит");
    }

    #[test]
    fn load_attachments_reads_files_and_reports_missing() {
        let dir = std::env::temp_dir().join(format!("aiowa-compose-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("отчёт.TXT");
        std::fs::write(&file, b"hello").unwrap();
        let got = load_attachments(&[file.display().to_string()]).unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].name, "отчёт.TXT");
        assert_eq!(got[0].content_type.as_deref(), Some("text/plain"));
        assert_eq!(got[0].bytes, b"hello");
        let missing = dir.join("нет.pdf");
        assert_eq!(load_attachments(&[missing.display().to_string()]).unwrap_err(), "Файл «нет.pdf» не найден");
        assert!(load_attachments(&[dir.display().to_string()]).unwrap_err().contains("не файл"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn content_types_by_extension() {
        assert_eq!(content_type_for("a.PDF"), "application/pdf");
        assert_eq!(content_type_for("a.docx"), "application/vnd.openxmlformats-officedocument.wordprocessingml.document");
        assert_eq!(content_type_for("archive.tar.gz"), "application/octet-stream");
        assert_eq!(content_type_for("noext"), "application/octet-stream");
    }

    #[test]
    fn compose_fail_flags_follow_transport_error() {
        let net = ComposeFail::from_transport(&TransportError::Network("обрыв".into()));
        assert!(net.retry && net.network);
        let conn = ComposeFail::from_transport(&TransportError::Connect("нет соединения".into()));
        assert!(conn.retry && conn.network);
        let stale = ComposeFail::from_transport(&TransportError::Server { code: "ErrorStaleObject".into(), message: String::new() });
        assert!(stale.retry && !stale.network, "ключ перечитывается, повтор поможет");
        let rejected = ComposeFail::from_transport(&TransportError::Server { code: "ErrorInvalidRecipients".into(), message: String::new() });
        assert!(!rejected.retry && !rejected.network);
        let auth = ComposeFail::from_transport(&TransportError::AuthFailed("x".into()));
        assert!(!auth.retry);
        let fixed: ComposeFail = "Неверный адрес".to_string().into();
        assert!(!fixed.retry && !fixed.network);
        assert_eq!(ComposeFail::timed_out(Duration::from_secs(30)).prefixed("Письмо не отправлено, текст остался в этом окне").message, "Письмо не отправлено, текст остался в этом окне. Сервер не ответил за 30 с, повторите попытку");
        let v = serde_json::to_value(&net).unwrap();
        assert_eq!((v["retry"].as_bool(), v["network"].as_bool()), (Some(true), Some(true)));
    }

    fn person(email: &str) -> Participant {
        Participant { name: Some("Имя".into()), email: Some(email.into()), routing_type: Some("SMTP".into()) }
    }

    fn letter(subject: &str, to: &[&str], cc: &[&str], bcc: &[&str]) -> OutgoingMessage {
        let ps = |xs: &[&str]| xs.iter().map(|e| person(e)).collect::<Vec<_>>();
        OutgoingMessage { to: ps(to), cc: ps(cc), bcc: ps(bcc), subject: subject.into(), body_html: "<p>текст</p>".into(), importance: Importance::Normal }
    }

    fn server_draft(id: &str, msg: &OutgoingMessage) -> DraftContent {
        DraftContent { id: ItemId { id: id.into(), change_key: Some("full".into()) }, subject: msg.subject.clone(), body_html: msg.body_html.clone(), to: msg.to.clone(), cc: msg.cc.clone(), bcc: msg.bcc.clone(), importance: Importance::Normal, attachments: vec![], is_truncated: false }
    }

    fn draft_meta(id: &str, subject: &str, stamp: Option<Timestamp>) -> MessageMeta {
        MessageMeta {
            item_id: ItemId { id: id.into(), change_key: Some("k".into()) },
            parent_folder_id: None,
            conversation_id: None,
            internet_message_id: None,
            item_class: None,
            subject: Some(subject.into()),
            from: None,
            sender: None,
            display_to: None,
            received_at: None,
            sent_at: None,
            last_modified_at: stamp,
            is_read: true,
            is_draft: true,
            has_attachments: false,
            importance: Importance::Normal,
            flag: aiowa_core::FlagStatus::NotFlagged,
            size: None,
            preview: None,
            last_verb: None,
            last_verb_at: None,
        }
    }

    #[test]
    fn adoption_candidates_are_fresh_same_subject_and_not_taken() {
        let started = Timestamp::now();
        let ago = |s: i64| Some(started - jiff::SignedDuration::from_secs(s));
        let lost = [LostCreate::of(&letter("Тема", &["a@y.ru"], &[], &[]), started)];
        let metas = vec![
            draft_meta("old", "Тема", ago(3600)),
            draft_meta("other", "Другая", ago(5)),
            draft_meta("fresh", "Тема ", ago(10)),
            draft_meta("fresher", "Тема", ago(2)),
            draft_meta("nostamp", "Тема", None),
            draft_meta("taken", "Тема", ago(1)),
        ];
        let taken: HashSet<String> = ["taken".to_string()].into();
        let ids = |v: Vec<&MessageMeta>| v.into_iter().map(|m| m.item_id.id.clone()).collect::<Vec<_>>();
        assert_eq!(ids(adoption_candidates(&metas, &lost, &taken)), vec!["fresher", "fresh"], "свежие первыми, пробелы в теме не в счёт; старый, без отметки времени и занятый другим композером — нет");
        assert!(adoption_candidates(&metas, &[], &taken).is_empty(), "без оборванных попыток не ищется ничего");
        // Попытка, начатая раньше (прошлое автосохранение), видит и черновики, изменённые с тех пор.
        let earlier = [LostCreate::of(&letter("Тема", &[], &[], &[]), started - jiff::SignedDuration::from_secs(4000))];
        assert_eq!(ids(adoption_candidates(&metas, &earlier, &HashSet::new())), vec!["taken", "fresher", "fresh", "old"]);
    }

    #[test]
    fn lost_attempt_matches_only_a_draft_with_the_same_subject_and_addresses() {
        let msg = letter(" RE: Смета ", &["A@y.ru", "b@y.ru"], &["v@z.ru"], &["h@y.ru"]);
        let attempt = LostCreate::of(&msg, Timestamp::now());
        assert_eq!(attempt.subject, "RE: Смета");
        // Тот же черновик с сервера: регистр, порядок и повторы адресов не в счёт.
        let mut same = server_draft("D1", &msg);
        same.to = vec![person("b@y.ru"), person(" a@Y.ru "), person("b@y.ru")];
        assert!(attempt.is(&same));
        // Черновик другого ответа с той же темой: другие «Кому» — не наш (его текст не должен уйти вместо этого письма).
        assert!(!attempt.is(&server_draft("D2", &letter("RE: Смета", &["a@y.ru"], &["v@z.ru"], &["h@y.ru"]))));
        assert!(!attempt.is(&server_draft("D3", &letter("RE: Смета", &["a@y.ru", "b@y.ru"], &["v@z.ru", "x@z.ru"], &["h@y.ru"]))), "лишний в копии");
        assert!(!attempt.is(&server_draft("D4", &letter("RE: Смета", &["a@y.ru", "b@y.ru"], &["v@z.ru", "h@y.ru"], &[]))), "скрытый перенесён в копию");
        assert!(!attempt.is(&server_draft("D5", &letter("RE: Другая", &["a@y.ru", "b@y.ru"], &["v@z.ru"], &["h@y.ru"]))));
        let mut no_email = server_draft("D6", &msg);
        no_email.bcc = vec![Participant { name: Some("h@y.ru".into()), email: None, routing_type: None }];
        assert!(!attempt.is(&no_email), "участник без адреса не равен адресу");
    }

    #[test]
    fn lost_attempts_are_kept_per_local_draft() {
        let cs = ComposeState::default();
        let attempt = |subject: &str| LostCreate::of(&letter(subject, &[], &[], &[]), Timestamp::now());
        assert!(cs.lost(Some("L1")).is_empty());
        cs.remember_lost(None, attempt("без композера"));
        cs.remember_lost(Some("L1"), attempt("первая"));
        cs.remember_lost(Some("L2"), attempt("другой композер"));
        assert_eq!(cs.lost(None), vec![], "без локального черновика попытка не помнится");
        assert_eq!(cs.lost(Some("L1")).iter().map(|a| a.subject.as_str()).collect::<Vec<_>>(), vec!["первая"]);
        for i in 0..LOST_KEPT {
            cs.remember_lost(Some("L1"), attempt(&format!("повтор {i}")));
        }
        let kept = cs.lost(Some("L1"));
        assert_eq!(kept.len(), LOST_KEPT);
        assert_eq!(kept[0].subject, "повтор 0", "самая старая вытесняется");
        cs.clear_lost(Some("L1"));
        assert!(cs.lost(Some("L1")).is_empty());
        assert_eq!(cs.lost(Some("L2")).len(), 1, "попытки другого композера не трогаются");
        // Черновики, с которыми работали композеры, известны: чужой композер их не подберёт.
        cs.remember(&ItemId { id: "D1".into(), change_key: None });
        assert!(cs.known_ids().contains("D1"));
    }

    #[test]
    fn update_of_a_missing_draft_says_it_may_be_sent_already() {
        let gone = TransportError::Server { code: ITEM_NOT_FOUND.into(), message: String::new() };
        let fail = step_fail("UpdateItem", &gone);
        assert_eq!(fail, ComposeFail::fixed(DRAFT_GONE), "черновика нет: повтор не поможет, а новое письмо могло бы стать дублем");
        assert!(fail.message.contains("«Отправленные»"));
        assert_eq!(step_fail("GetItem", &gone), ComposeFail::from_transport(&gone), "другие шаги — как раньше");
        let net = TransportError::Network("обрыв".into());
        assert_eq!(step_fail("UpdateItem", &net), ComposeFail::from_transport(&net));
    }

    #[test]
    fn original_gone_offers_to_continue_without_quote() {
        let fail = ComposeFail::original_gone();
        assert!(fail.original_gone && !fail.retry && !fail.network);
        assert_eq!(serde_json::to_value(&fail).unwrap()["original_gone"], true, "окно видит признак и предлагает «без цитаты»");
        assert!(!ComposeFail::fixed("x").original_gone && !ComposeFail::retryable("x").prefixed("y").original_gone);
        assert!(request(r#"{"kind":"reply","reference_item_pk":5,"without_quote":true}"#).without_quote);
        assert!(!request(r#"{"kind":"reply","reference_item_pk":5}"#).without_quote, "по умолчанию цитата обязательна");
    }

    #[test]
    fn quote_is_not_dropped_silently_when_the_original_is_gone() {
        let gone = quote_of(1, Some(ItemResult::Failed { id: ItemId { id: "O".into(), change_key: None }, code: ITEM_NOT_FOUND.into(), message: String::new() })).unwrap_err();
        assert_eq!(gone, ComposeFail::original_gone(), "оригинала нет на сервере: черновик не обновляется, повтор не поможет");
        assert!(gone.message.contains("цитату не собрать") && gone.message.contains("не обновлён"), "{gone:?}");
        let busy = quote_of(1, Some(ItemResult::Failed { id: ItemId { id: "O".into(), change_key: None }, code: "ErrorServerBusy".into(), message: String::new() })).unwrap_err();
        assert!(busy.retry && busy.message.contains("ErrorServerBusy"));
        assert!(quote_of(1, None).unwrap_err().retry);
    }

    #[test]
    fn local_draft_before_send_keeps_the_server_draft() {
        let req = request(r#"{"kind":"reply","reference_item_pk":5,"to":[{"name":"Анна","email":"a@y.ru"}],"subject":" RE: Смета ","body_html":"<p>ок</p>","attachments":["C:/a.pdf"],"draft_server_id":null,"removed_attachment_ids":["att1"],"local_draft_id":" L1 "}"#);
        assert_eq!(local_id_of(&req), Some("L1"));
        let picked = vec![PickedFile { path: "C:/a.pdf".into(), name: "a.pdf".into(), size: 3, cid: None }];
        let row = LocalDraftDto::sending("L1", &req, "SRV", picked).to_row().unwrap();
        assert_eq!((row.draft_id.as_str(), row.kind.as_str(), row.reference_item_pk, row.draft_server_id.as_deref(), row.subject.as_str()), ("L1", "reply", Some(5), Some("SRV"), "RE: Смета"));
        assert!(row.to_json.contains("a@y.ru") && row.body_html == "<p>ок</p>" && row.attachments_json.contains("a.pdf") && row.removed_json.contains("att1"));
        assert_eq!(local_id_of(&request(r#"{"kind":"new","reference_item_pk":null,"local_draft_id":"  "}"#)), None);
    }

    #[test]
    fn local_draft_dto_round_trips_through_row() {
        let dto: LocalDraftDto = serde_json::from_str(r#"{"draft_id":" d1 ","kind":"reply_all","reference_item_pk":5,"draft_server_id":"  ","subject":"s","to":[{"name":"Имя","email":"a@x.ru"}],"cc":[],"bcc":[],"body_html":"<p>t</p>","attachments":[{"path":"C:/a.pdf","name":"a.pdf","size":3}],"removed_attachment_ids":["att1"]}"#).unwrap();
        let row = dto.to_row().unwrap();
        assert_eq!((row.draft_id.as_str(), row.kind.as_str(), row.reference_item_pk, row.draft_server_id.as_deref()), ("d1", "reply_all", Some(5), None));
        assert!(row.to_json.contains("a@x.ru") && row.attachments_json.contains("a.pdf") && row.removed_json.contains("att1"));
        let back = LocalDraftDto::from_row(row);
        assert_eq!(back.kind, ComposeKindDto::ReplyAll);
        assert_eq!((back.to.len(), back.attachments.len(), back.removed_attachment_ids.len(), back.subject.as_str()), (1, 1, 1, "s"));
        assert_eq!(back.attachments[0].size, 3);
    }

    #[test]
    fn with_reference_keeps_kind_and_swaps_original() {
        let old = ItemId { id: "A".into(), change_key: Some("CQAAAA==".into()) };
        let fresh = ItemId { id: "A".into(), change_key: Some("CQAAABYAAAD7bL0OVIq7Rr0Dd0Rdq5a5AAAbuyX5".into()) };
        assert_eq!(with_reference(ComposeKind::Reply { reference: old.clone() }, fresh.clone()), ComposeKind::Reply { reference: fresh.clone() });
        assert_eq!(with_reference(ComposeKind::ReplyAll { reference: old.clone() }, fresh.clone()), ComposeKind::ReplyAll { reference: fresh.clone() });
        assert_eq!(with_reference(ComposeKind::Forward { reference: old }, fresh.clone()), ComposeKind::Forward { reference: fresh.clone() });
        assert_eq!(with_reference(ComposeKind::New, fresh), ComposeKind::New);
    }

    #[test]
    fn send_item_outcome_unknown_only_for_network_and_protocol() {
        use aiowa_transport::TransportError;
        assert!(outcome_unknown(&TransportError::Network("обрыв".into())));
        assert!(!outcome_unknown(&TransportError::Connect("нет соединения".into())), "запрос не ушёл — письмо точно не отправлено");
        assert!(outcome_unknown(&TransportError::Protocol { op: "SendItem".into(), status: 502, raw: String::new() }));
        assert!(outcome_unknown(&TransportError::Protocol { op: "SendItem".into(), status: 200, raw: "не JSON".into() }));
        assert!(!outcome_unknown(&TransportError::Server { code: "ErrorInvalidRecipients".into(), message: String::new() }));
        assert!(!outcome_unknown(&TransportError::SessionExpired));
        assert!(!outcome_unknown(&TransportError::Throttled { retry_after: None }));
        // Отказ по бюджету нагрузки — явный отказ сервера (или запрос вовсе не ушёл): письмо не
        // отправлено, а повторить можно.
        let over_budget = TransportError::OverBudget { retry_after: std::time::Duration::from_secs(300) };
        assert!(!outcome_unknown(&over_budget));
        let fail = ComposeFail::from_transport(&over_budget);
        assert!(fail.retry && !fail.network && fail.message.starts_with("Сервер ограничил нагрузку на учётную запись"), "{fail:?}");
        let rep = maybe_sent("Нет связи с сервером".into());
        assert!(rep.maybe_sent && rep.draft_saved && !rep.sent);
        assert!(rep.message.as_deref().unwrap().contains("исход отправки неизвестен"), "{rep:?}");
        assert!(!rep.message.as_deref().unwrap().contains("повторите"), "повтор после неизвестного исхода не предлагается: {rep:?}");
        let rep = kept("Сервер отказал: X".into());
        assert!(!rep.maybe_sent && rep.draft_saved && rep.draft.is_none());
        // Черновик остался на сервере: окно получает его id и продолжает с ним, а не создаёт второй.
        let draft = DraftRef { server_id: "D".into(), change_key: Some("k".into()), item_pk: None };
        let files = vec![DraftAttachmentDto { attachment_pk: None, server_id: "a1".into(), name: Some("отчёт.pdf".into()), size: Some(10), content_type: None }];
        let rep = kept("Сервер отказал: X".into()).with_draft(draft.clone(), Some(files), vec!["C:/отчёт.pdf".into()]);
        let v = serde_json::to_value(&rep).unwrap();
        assert_eq!(v["draft"]["server_id"], "D");
        assert_eq!(v["draft"]["change_key"], "k");
        assert_eq!(v["attachments"][0]["server_id"], "a1");
        assert_eq!(v["placed"], serde_json::json!(["C:/отчёт.pdf"]));
        assert_eq!(serde_json::to_value(SendReport { sent: true, ..SendReport::default() }).unwrap()["draft"], serde_json::Value::Null);
    }

    #[test]
    fn compose_kind_dto_uses_snake_case() {
        assert_eq!(serde_json::from_str::<ComposeKindDto>("\"reply_all\"").unwrap(), ComposeKindDto::ReplyAll);
        assert_eq!(serde_json::to_string(&ComposeKindDto::Forward).unwrap(), "\"forward\"");
        assert!(ComposeKindDto::Reply.needs_reference() && !ComposeKindDto::New.needs_reference());
    }

    fn request(json: &str) -> ComposeRequest {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn draft_fields_of_request_are_optional_and_cleaned() {
        // Окно старой сборки или новое письмо без черновика: полей нет.
        let req = request(r#"{"kind":"new","reference_item_pk":null,"to":[],"cc":[],"bcc":[],"subject":"s","body_html":"","attachments":[]}"#);
        assert_eq!(draft_id_of(&req), None);
        assert!(removed_ids(&req).is_empty());
        // Окно шлёт null и пустой список.
        let req = request(r#"{"kind":"new","reference_item_pk":null,"draft_server_id":null,"removed_attachment_ids":[]}"#);
        assert_eq!((draft_id_of(&req), removed_ids(&req)), (None, vec![]));
        assert_eq!(draft_id_of(&request(r#"{"kind":"new","reference_item_pk":null,"draft_server_id":"  "}"#)), None, "пустой id — черновика нет");
        let req = request(r#"{"kind":"reply","reference_item_pk":5,"draft_server_id":"  AAA= ","removed_attachment_ids":["a1"," ","a1","a2"]}"#);
        assert_eq!(draft_id_of(&req).as_deref(), Some("AAA="));
        assert_eq!(removed_ids(&req), vec!["a1".to_string(), "a2".to_string()], "пустые и повторы убраны, порядок сохранён");
    }

    #[test]
    fn busy_server_is_named_and_can_be_retried() {
        let e = TransportError::Server { code: CONFLICT.into(), message: "The send or update operation could not be performed".into() };
        let f = ComposeFail::from_transport(&e);
        assert_eq!((f.message.as_str(), f.retry, f.network), ("Сервер ещё обрабатывает это письмо, повторите через минуту", true, false));
        assert!(!outcome_unknown(&e), "отвергнутое письмо не ушло");
        assert_eq!(describe(&TransportError::Server { code: "ErrorAccessDenied".into(), message: String::new() }), "Сервер отказал: ErrorAccessDenied");
    }

    #[test]
    fn change_keys_are_remembered_per_draft() {
        let cs = ComposeState::default();
        assert_eq!(cs.item_id("D1"), ItemId { id: "D1".into(), change_key: None });
        cs.remember(&ItemId { id: "D1".into(), change_key: Some("k1".into()) });
        cs.remember(&ItemId { id: "D1".into(), change_key: Some("k2".into()) });
        assert_eq!(cs.item_id("D1").change_key.as_deref(), Some("k2"));
        assert_eq!(cs.item_id("D2").change_key, None);
        cs.forget("D1");
        assert_eq!(cs.item_id("D1").change_key, None);
    }

    #[test]
    fn files_already_on_the_draft_are_not_uploaded_again() {
        let file = |name: &str, len: usize| OutgoingAttachment { content_id: None, name: name.into(), content_type: None, bytes: vec![0; len] };
        let meta = |id: &str, name: &str, size: i64, inline: bool| AttachmentMeta { id: id.into(), name: Some(name.into()), content_type: None, size: Some(size), is_inline: inline, content_id: None };
        let on_server = [meta("a1", "Отчёт.PDF", 10, false), meta("a2", "картинка.png", 5, true)];
        // Тот же файл (имя без учёта регистра, размер) пропускается; меньший размер на сервере, другое имя и инлайновая картинка — нет.
        assert_eq!(seen_on_server(&[file("отчёт.pdf", 10), file("отчёт.pdf", 11), file("другой.pdf", 10), file("картинка.png", 5)], &on_server), vec![Seen::Same, Seen::New, Seen::New, Seen::New]);
        assert_eq!(seen_on_server(&[file("x.txt", 1)], &[]), vec![Seen::New]);
        // Сервер прибавил накладные (п. 63): имя то же, размер больше на сотни байт — решит содержимое.
        // Больше на мегабайт — это другая версия файла.
        let big = [meta("b1", "Смета.xlsx", 3_163_401, false), meta("b2", "акт.pdf", 2_000_000, false)];
        assert_eq!(seen_on_server(&[file("смета.xlsx", 3_163_143), file("акт.pdf", 1_000_000)], &big), vec![Seen::Maybe(vec!["b1".into()]), Seen::New]);
        // Два одинаковых файла приложены нарочно, а на сервере пока один: второй — новый.
        assert_eq!(seen_on_server(&[file("отчёт.pdf", 10), file("отчёт.pdf", 10)], &on_server), vec![Seen::Same, Seen::New]);
    }

    #[test]
    fn namesake_on_the_draft_is_told_by_its_content() {
        let file = |fill: u8| OutgoingAttachment { content_id: None, name: "смета.xlsx".into(), content_type: None, bytes: vec![fill; 10] };
        let maybe = |ids: &[&str]| Seen::Maybe(ids.iter().map(|i| i.to_string()).collect());
        // Вложение «s1» — из единиц, «s2» — из двоек, «item» сервер не отдаёт, «busy» — не сейчас.
        let run = |files: &[OutgoingAttachment], seen: Vec<Seen>| {
            tauri::async_runtime::block_on(compare_content(files, seen, |id, limit| async move {
                assert_eq!(limit, 10 + SIZE_OVERHEAD as u64);
                match id.as_str() {
                    "s1" => Ok(vec![1; 10]),
                    "s2" => Ok(vec![2; 10]),
                    "item" => Err(ComposeFail::fixed("Сервер отказал: ErrorInvalidAttachmentId")),
                    _ => Err(ComposeFail::retryable("Сервер занят")),
                }
            }))
        };
        // Тот же файл узнан, другая версия под тем же именем — новый файл.
        assert_eq!(run(&[file(2), file(3)], vec![maybe(&["s1", "s2"]), maybe(&["s1", "s2"])]), Ok(vec![true, false]));
        // Два одинаковых файла, на сервере один: второй прикладывается.
        assert_eq!(run(&[file(1), file(1)], vec![maybe(&["s1"]), maybe(&["s1"])]), Ok(vec![true, false]));
        assert_eq!(run(&[file(1), file(1)], vec![Seen::Same, Seen::New]), Ok(vec![true, false]));
        assert_eq!(run(&[file(1)], vec![maybe(&["item", "s1"])]), Ok(vec![true]));
        assert!(run(&[file(1)], vec![maybe(&["busy", "s1"])]).unwrap_err().contains("не сверены"), "вслепую второй комплект не прикладывается");
    }

    #[test]
    fn reconcile_skips_uploaded_files_and_already_removed_attachments() {
        let file = |name: &str, len: usize| OutgoingAttachment { content_id: None, name: name.into(), content_type: None, bytes: vec![0; len] };
        let meta = |id: &str, name: &str, size: i64| AttachmentMeta { id: id.into(), name: Some(name.into()), content_type: None, size: Some(size), is_inline: false, content_id: None };
        let on_server = [meta("a1", "отчёт.pdf", 10), meta("a2", "старый.pdf", 7)];
        // Уже загруженный файл не грузится второй раз; уже удалённое вложение не удаляется снова.
        let (seen, removed) = reconcile_with(&on_server, vec!["a2".into(), "gone".into()], &[], &[file("отчёт.pdf", 10), file("новый.pdf", 3)]);
        assert_eq!(seen, vec![Seen::Same, Seen::New]);
        assert_eq!(removed, vec!["a2".to_string()]);
        // Файл с тем же именем и размером, что у убираемого вложения, грузится: то вложение уйдёт.
        let (seen, removed) = reconcile_with(&on_server, vec!["a2".into()], &[], &[file("старый.pdf", 7)]);
        assert_eq!((seen, removed), (vec![Seen::New], vec!["a2".to_string()]));
        // Повтор после удачного DeleteAttachment (или вложение убрано в OWA): удалять нечего.
        let (seen, removed) = reconcile_with(&on_server[..1], vec!["a2".into()], &[], &[]);
        assert!(seen.is_empty() && removed.is_empty());
    }

    #[test]
    fn forwarded_originals_are_found_on_the_draft() {
        let meta = |id: &str, name: &str, size: i64, inline: bool| AttachmentMeta { id: id.into(), name: Some(name.into()), content_type: None, size: Some(size), is_inline: inline, content_id: None };
        let on_server = [meta("s1", "Отчёт.PDF", 100, false), meta("s2", "смета.xlsx", 50, false), meta("s3", "смета.xlsx", 70, false), meta("s4", "лого.png", 5, true), meta("s5", "акт.docx", 30, false)];
        let orig = |name: &str, size: Option<i64>| (name.to_string(), size);
        // Имя без учёта регистра и размер; из двух одноимённых — с тем же размером; картинка текста — нет.
        assert_eq!(original_ids(&on_server, &[orig("отчёт.pdf", Some(100)), orig("смета.xlsx", Some(70)), orig("лого.png", Some(5))]), vec!["s1".to_string(), "s3".to_string()]);
        // Размер на сервере другой: по имени, если вложение с таким именем одно; одноимённых два — не угадываем.
        assert_eq!(original_ids(&on_server, &[orig("акт.docx", Some(31)), orig("смета.xlsx", Some(60))]), vec!["s5".to_string()]);
        // Уже убранное (его нет в черновике) не находится; одно вложение — не дважды.
        assert_eq!(original_ids(&on_server, &[orig("нет.txt", None), orig("акт.docx", None), orig("акт.docx", None)]), vec!["s5".to_string()]);
        // Сверка целиком: найденные оригиналы добавляются к убираемым, файл автора с тем же именем грузится.
        let file = |name: &str, len: usize| OutgoingAttachment { content_id: None, name: name.into(), content_type: None, bytes: vec![0; len] };
        let (seen, removed) = reconcile_with(&on_server, vec!["s2".into()], &[orig("отчёт.pdf", Some(100))], &[file("Отчёт.PDF", 100)]);
        assert_eq!((seen, removed), (vec![Seen::New], vec!["s2".to_string(), "s1".to_string()]));
        // Одноимённые вложения с накладными сервера: подходит то, чей размер ближе накладных; подходят оба — не угадываем.
        let padded = [meta("p1", "смета.xlsx", 50_250, false), meta("p2", "смета.xlsx", 70_250, false), meta("p3", "акт.docx", 900, false), meta("p4", "акт.docx", 1_200, false)];
        assert_eq!(original_ids(&padded, &[orig("смета.xlsx", Some(70_000)), orig("акт.docx", Some(700))]), vec!["p2".to_string()]);
    }

    #[test]
    fn quote_escapes_header_and_keeps_cleaned_body() {
        let q = quote_html("Иван <ivan@x.ru>", Some("24.10.2026 10:05"), "Анна <a@y.ru>; b@y.ru", "", "Смета <срочно> & \"точно\"", "<p>Текст <b>оригинала</b></p>");
        assert!(q.starts_with("<hr><div><b>От:</b> Иван &lt;ivan@x.ru&gt;<br><b>Отправлено:</b> 24.10.2026 10:05<br><b>Кому:</b> Анна &lt;a@y.ru&gt;; b@y.ru<br><b>Тема:</b> Смета &lt;срочно&gt; &amp; &quot;точно&quot;</div>"), "{q}");
        assert!(!q.contains("Копия"), "пустая «Копия» в шапку не попадает: {q}");
        assert!(q.ends_with("<div><p>Текст <b>оригинала</b></p></div>"), "{q}");
        let bare = quote_html("", None, "", "", "", "");
        assert_eq!(bare, "<hr><div><b>От:</b> <br><b>Тема:</b> </div><br><div></div>");
        assert_eq!(person_label(Some(" Иван "), Some("ivan@x.ru")), "Иван <ivan@x.ru>");
        assert_eq!(person_label(Some("ivan@x.ru"), Some("ivan@x.ru")), "ivan@x.ru");
        assert_eq!(person_label(None, Some(" ")), "");
        assert_eq!(person_label(Some("Иван"), None), "Иван");
    }

    mod store_backed {
        use super::*;
        use aiowa_core::{ConversationId, Folder, FolderId, MessageBody, MessageFull, MessageMeta};

        fn full(id: &str, is_draft: bool, unique: &str, full_body: Option<&str>, attachments: Vec<AttachmentMeta>) -> MessageFull {
            let p = |name: &str, email: &str| Participant { name: Some(name.into()), email: Some(email.into()), routing_type: Some("SMTP".into()) };
            MessageFull {
                meta: MessageMeta {
                    item_id: ItemId { id: id.into(), change_key: Some("ck1".into()) },
                    parent_folder_id: None,
                    conversation_id: Some(ConversationId("conv".into())),
                    internet_message_id: None,
                    item_class: Some("IPM.Note".into()),
                    subject: Some("Смета на ремонт".into()),
                    from: Some(p("Иван Петров", "ivan@x.ru")),
                    sender: None,
                    display_to: None,
                    received_at: Some("2026-10-16T10:00:00Z".parse().unwrap()),
                    sent_at: Some("2026-10-16T09:59:00Z".parse().unwrap()),
                    last_modified_at: None,
                    is_read: true,
                    is_draft,
                    has_attachments: !attachments.is_empty(),
                    importance: Importance::Normal,
                    flag: Default::default(),
                    size: Some(100),
                    preview: None,
                    last_verb: None,
                    last_verb_at: None,
                },
                to: vec![p("Анна", "a@y.ru"), Participant { name: Some("Старый адрес".into()), email: Some("/o=Org/cn=old".into()), routing_type: Some("EX".into()) }],
                cc: vec![p("Вера", "v@z.ru")],
                bcc: vec![p("Скрытый", "hidden@y.ru")],
                reply_to: vec![],
                body: Some(MessageBody { body_type: BodyType::Html, unique_body: Some(unique.into()), full_body: full_body.map(String::from), is_truncated: false }),
                attachments,
            }
        }

        fn setup(tag: &str, messages: &[MessageFull]) -> (Store, std::path::PathBuf, Vec<i64>) {
            let dir = std::env::temp_dir().join(format!("aiowa-compose-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            let store = Store::open(dir.join("mail.db")).unwrap();
            let acc = store.account("h", "u").unwrap();
            let folder = Folder {
                id: FolderId { id: "F".into(), change_key: None },
                parent_id: None,
                display_name: "Черновики".into(),
                distinguished: Some("drafts".into()),
                folder_class: Some("IPF.Note".into()),
                total_count: 1,
                unread_count: 0,
                child_folder_count: 0,
            };
            store.upsert_folders(acc, &[folder]).unwrap();
            let (fpk, _) = store.folder_by_distinguished(acc, "drafts").unwrap().unwrap();
            store.store_full_messages(acc, fpk, messages).unwrap();
            let pks = messages.iter().map(|m| store.item_pk_by_server_id(acc, &m.meta.item_id.id).unwrap().unwrap().0).collect();
            (store, dir, pks)
        }

        fn att(id: &str, name: &str, inline: bool) -> AttachmentMeta {
            AttachmentMeta { id: id.into(), name: Some(name.into()), content_type: Some("application/pdf".into()), size: Some(100), is_inline: inline, content_id: inline.then(|| format!("{id}@cid")) }
        }

        /// П. 65 обкатки: агент видит, какие вложения исходного письма уйдут с пересылкой.
        #[test]
        fn agent_forward_reports_the_files_of_the_original() {
            let picture = AttachmentMeta { content_type: Some("image/png".into()), ..att("img", "схема.png", true) };
            let messages = [full("M1", false, "<p>см. таблицу</p>", None, vec![att("f1", "заявка.xlsx", false), picture]), full("M2", false, "<p>без файлов</p>", None, vec![])];
            let (store, dir, pks) = setup("agent-forward", &messages);
            let acc = store.account("h", "u").unwrap();
            let letter = |kind: ComposeKindDto, pk: i64, files: Vec<PickedFile>| AgentDraft { kind, reference_item_pk: Some(pk), to: Some(vec!["sb@y.ru".into()]), cc: None, subject: None, body: "На проверку.".into(), files, client: "Claude".into() };
            let rows = store.attachments_of_item(pks[0]).unwrap();
            let carried = vec![
                ForwardedFile { attachment_pk: rows[0].attachment_pk, name: Some("заявка.xlsx".into()), size: Some(100), inline: false },
                ForwardedFile { attachment_pk: rows[1].attachment_pk, name: Some("схема.png".into()), size: Some(100), inline: true },
            ];

            // Пересылка: файл и картинка текста исходного письма уйдут оба, хотя в черновике их нет.
            let own = PickedFile { path: "C:/нет/расчёт.pdf".into(), name: "расчёт.pdf".into(), size: 7, cid: None };
            let made = save_agent_draft(&store, acc, "u", letter(ComposeKindDto::Forward, pks[0], vec![own])).unwrap();
            assert_eq!((made.forwarded.clone(), made.files.clone()), (Forwarded { files: carried.clone(), unknown: false }, vec![("расчёт.pdf".to_string(), 7)]));
            let stored = store.local_draft(&made.draft_id).unwrap().unwrap().attachments_json;
            assert!(stored.contains("расчёт.pdf") && !stored.contains("заявка.xlsx"), "в черновике — только приложенное агентом");
            // То же отдаёт список ждущих писем.
            let (waiting, _) = waiting_agent_drafts(&store, acc).unwrap();
            assert_eq!((waiting.len(), &waiting[0].forwarded.files, waiting[0].files.len()), (1, &carried, 1));
            // Убрать вложение исходного письма агент не может — отказ с объяснением; своё — может,
            // и правка списка пересылки не теряет.
            let fix = |patch: AgentDraftPatch| update_agent_draft(&store, acc, &made.draft_id, &patch, 10);
            assert!(matches!(fix(AgentDraftPatch { remove_files: vec!["Заявка.XLSX".into()], ..Default::default() }), Err(AgentDraftRefusal::Invalid(m)) if m.contains("вложение исходного письма")));
            assert!(matches!(fix(AgentDraftPatch { remove_files: vec!["нет такого.txt".into()], ..Default::default() }), Err(AgentDraftRefusal::Invalid(m)) if m.contains("В письме: «расчёт.pdf»")));
            let fixed = fix(AgentDraftPatch { remove_files: vec!["расчёт.pdf".into()], ..Default::default() }).unwrap();
            assert_eq!((fixed.saved.forwarded.files, fixed.saved.files.len()), (carried.clone(), 0));

            // Ответ файлов исходного письма не несёт; у пересылки письма без вложений список пуст.
            assert_eq!(save_agent_draft(&store, acc, "u", letter(ComposeKindDto::Reply, pks[0], vec![])).unwrap().forwarded, Forwarded::default());
            assert_eq!(save_agent_draft(&store, acc, "u", letter(ComposeKindDto::Forward, pks[1], vec![])).unwrap().forwarded, Forwarded::default());
            // Отметка «с вложениями» без списка в базе: что уйдёт — неизвестно.
            let mut bare = full("M3", false, "", None, vec![]).meta;
            bare.has_attachments = true;
            let (fpk, _) = store.folder_by_distinguished(acc, "drafts").unwrap().unwrap();
            store.apply_item_changes(acc, fpk, &[aiowa_core::ItemChange::Create(bare)]).unwrap();
            let bare_pk = store.item_pk_by_server_id(acc, "M3").unwrap().unwrap().0;
            assert_eq!(save_agent_draft(&store, acc, "u", letter(ComposeKindDto::Forward, bare_pk, vec![])).unwrap().forwarded, Forwarded { files: vec![], unknown: true });
            // Вложение, которое автор убрал из пересылки в окне, в списке не значится.
            assert_eq!(forwarded_of(&store, ComposeKindDto::Forward, Some(pks[0]), &[rows[0].attachment_pk]).files, carried[1..].to_vec());
            let _ = std::fs::remove_dir_all(dir);
        }

        #[test]
        fn local_draft_takes_full_body_recipients_and_file_attachments() {
            let messages = [
                full("D1", true, "<p>новый текст</p>", Some(r#"<p>новый текст</p><hr><p>цитата истории</p><img src="cid:img@cid">"#), vec![att("f1", "смета.pdf", false), att("img", "картинка.png", true)]),
                full("D2", true, "<p>только уникальная часть</p>", None, vec![]),
                full("M1", false, "<p>обычное письмо</p>", None, vec![]),
            ];
            let (store, dir, pks) = setup("local", &messages);

            let d = local_draft(&store, pks[0]).unwrap();
            assert_eq!((d.id.id.as_str(), d.id.change_key.as_deref(), d.subject.as_str()), ("D1", Some("ck1"), "Смета на ремонт"));
            let body = d.body_html.as_deref().unwrap();
            assert!(body.contains("цитата истории"), "в редактор идёт полное тело с цитатой: {body}");
            assert!(body.contains(r#"src="cid:img@cid""#), "cid: остаётся в теле, а не превращается в data: или пропадает: {body}");
            assert!(d.inline_images.is_empty(), "картинки нет в кэше — показывать нечем, но ссылка цела");
            assert_eq!(d.to.iter().map(|r| r.email.as_str()).collect::<Vec<_>>(), vec!["a@y.ru"], "адрес Exchange без @ не берётся");
            assert_eq!((d.cc[0].email.as_str(), d.bcc[0].email.as_str(), d.bcc[0].name.as_deref()), ("v@z.ru", "hidden@y.ru", Some("Скрытый")));
            assert_eq!(d.files.iter().map(|a| a.server_id.as_str()).collect::<Vec<_>>(), vec!["f1"], "инлайновые картинки не показываются как файлы");

            // Полного тела локально нет — нужен сервер (UniqueBody у ответа без цитаты не годится для правки).
            assert!(local_draft(&store, pks[1]).unwrap().body_html.is_none());
            assert_eq!(local_draft(&store, pks[2]).err().as_deref(), Some("Это письмо не черновик"));
            assert_eq!(local_draft(&store, 999_999).err().as_deref(), Some("Черновик удалён"));
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn draft_attachment_is_found_in_the_local_base_by_server_ids() {
            // П. 57: вложение черновика, которое синхронизация уже принесла, окно открывает как вложение письма.
            let messages = [full("D1", true, "<p>текст</p>", None, vec![att("f1", "смета.pdf", false), att("f2", "акт.pdf", false)]), full("D2", true, "<p>другой</p>", None, vec![att("g1", "план.pdf", false)])];
            let (store, dir, pks) = setup("p57-stored", &messages);
            let acc = store.account("h", "u").unwrap();

            let found = stored_draft_attachment(&store, acc, "D1", "f2").unwrap().unwrap();
            assert_eq!(found.item_pk, pks[0]);
            let row = store.attachment(found.attachment_pk).unwrap().unwrap();
            assert_eq!((row.item_pk, row.server_id.as_str(), row.name.as_deref()), (pks[0], "f2", Some("акт.pdf")));
            // Вложение другого письма по номеру этого черновика не находится, как и неизвестные номера.
            assert_eq!(stored_draft_attachment(&store, acc, "D1", "g1").unwrap(), None);
            assert_eq!(stored_draft_attachment(&store, acc, "D1", "нет такого").unwrap(), None);
            assert_eq!(stored_draft_attachment(&store, acc, "нет такого", "f1").unwrap(), None);
            // Черновик, удалённый в базе, записью не считается: дальше решает сервер.
            store.mark_items_deleted(acc, &[ItemId { id: "D1".into(), change_key: None }]).unwrap();
            assert_eq!(stored_draft_attachment(&store, acc, "D1", "f2").unwrap(), None);
            assert!(stored_draft_attachment(&store, acc, "D2", "g1").unwrap().is_some());
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn only_files_of_the_letter_are_given_to_the_system() {
            // П. 57: файл письма открывается системным приложением, только если приложение само его выдало.
            let (store, dir, _) = setup("p57-files", &[]);
            let acc = store.account("h", "u").unwrap();
            let refusal = |file: &Path| letter_file_openable(&store, acc, file).err();

            // Копия в `dropped/<uuid>/` — брошенный файл, вложение другого письма, файл от агента.
            let copies = dropped_dir(&store).join("0123abcd");
            std::fs::create_dir_all(&copies).unwrap();
            let copy = copies.join("смета.pdf");
            std::fs::write(&copy, b"pdf").unwrap();
            assert_eq!(refusal(&copy), None);

            // Посторонние пути: файл рядом с базой, сама база, файл прямо в `dropped` и глубже копии.
            let outside = dir.join("посторонний.pdf");
            std::fs::write(&outside, b"x").unwrap();
            let flat = dropped_dir(&store).join("прямо.pdf");
            std::fs::write(&flat, b"x").unwrap();
            let deep = copies.join("глубже");
            std::fs::create_dir_all(&deep).unwrap();
            std::fs::write(deep.join("файл.pdf"), b"x").unwrap();
            // Путь с `..` по составу похож на копию, а указывает на файл рядом с базой.
            let escaped = dropped_dir(&store).join("..").join("посторонний.pdf");
            assert!(escaped.is_file() && !is_dropped_copy(&store, &escaped) && is_dropped_copy(&store, &copy));
            for foreign in [outside.clone(), dir.join("mail.db"), flat, deep.join("файл.pdf"), escaped.clone(), copies.join("..").join("..").join("mail.db")] {
                assert_eq!(refusal(&foreign).as_deref(), Some("Этот файл не из вложений письма"), "{}", foreign.display());
            }
            // И уборка копий отправленного письма по такому пути не трогает каталог базы.
            forget_dropped(&store, &[escaped.to_string_lossy().into_owned()]);
            assert!(outside.is_file() && copy.is_file());

            // Выбран диалогом «Вложить файлы» в этом запуске.
            remember_picked(std::slice::from_ref(&outside));
            assert_eq!(refusal(&outside), None);

            // Записан во вложениях локального черновика: письмо восстановлено после перезапуска.
            let restored = dir.join("из прошлого запуска.docx");
            std::fs::write(&restored, b"x").unwrap();
            assert_eq!(refusal(&restored).as_deref(), Some("Этот файл не из вложений письма"));
            let req = request(r#"{"kind":"new","reference_item_pk":null}"#);
            let picked = vec![PickedFile { path: restored.to_string_lossy().into_owned(), name: "из прошлого запуска.docx".into(), size: 1, cid: None }];
            store.local_draft_save(acc, &LocalDraftDto::sending("L57", &req, "SRV", picked).to_row().unwrap()).unwrap();
            assert_eq!(refusal(&restored), None);

            // Исполняемое не открывается, даже если это файл письма; пропавший файл — понятный отказ.
            let script = copies.join("запуск.bat");
            std::fs::write(&script, b"echo").unwrap();
            assert_eq!(refusal(&script).as_deref(), Some("Файлы такого типа открывать небезопасно"));
            std::fs::remove_file(&copy).unwrap();
            assert_eq!(refusal(&copy).as_deref(), Some("Файла уже нет на диске — приложите его заново"));

            // Память диалога ограничена: давние пути вытесняются, свежие остаются.
            let many: Vec<PathBuf> = (0..PICKED_KEEP + 5).map(|i| dir.join(format!("p{i}.txt"))).collect();
            remember_picked(&many);
            assert!(!is_letter_file(&store, acc, &outside));
            assert!(is_letter_file(&store, acc, &many[PICKED_KEEP + 4]) && !is_letter_file(&store, acc, &many[0]));
            assert!(PICKED.lock().unwrap_or_else(|p| p.into_inner()).len() <= PICKED_KEEP);
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn contact_with_is_draft_does_not_open_in_composer() {
            // Сервер отдаёт контакт с IsDraft (он никогда не отправлялся): в композер его не пускать.
            let mut contact = full("C1", true, "<p>заметки</p>", Some("<p>заметки</p>"), vec![]);
            contact.meta.item_class = Some("IPM.Contact".into());
            let (store, dir, pks) = setup("contact", &[contact]);
            assert_eq!(local_draft(&store, pks[0]).err().as_deref(), Some("Это не письмо: в композере открываются только черновики писем"));
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn quote_reference_refuses_when_the_original_is_deleted() {
            let (store, dir, pks) = setup("quote-ref", &[full("M1", false, "<p>оригинал</p>", None, vec![])]);
            assert_eq!(quote_reference(&store, pks[0]).unwrap().id, "M1");
            // Оригинал удалён в базе: черновик ответа не обновляется одним новым текстом без цитаты.
            store.mark_deleted_local(&[pks[0]]).unwrap();
            assert_eq!(quote_reference(&store, pks[0]).unwrap_err(), ComposeFail::original_gone());
            assert_eq!(quote_reference(&store, 999_999).unwrap_err(), ComposeFail::original_gone());
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn quote_comes_from_the_full_body_and_keeps_cid() {
            let m = full("M1", false, "<p>новый текст</p>", Some(r#"<p>новый текст</p><p>старая переписка</p><img src="cid:logo@x"><img src="https://x.ru/a.png">"#), vec![]);
            let q = quote_from_full(&m).unwrap();
            assert!(q.contains("<b>От:</b> Иван Петров &lt;ivan@x.ru&gt;"), "{q}");
            assert!(q.contains("<b>Кому:</b> Анна &lt;a@y.ru&gt;; Старый адрес &lt;/o=Org/cn=old&gt;"), "{q}");
            assert!(q.contains("<b>Копия:</b> Вера &lt;v@z.ru&gt;") && !q.contains("hidden@y.ru"), "скрытые получатели в цитату не попадают: {q}");
            assert!(q.contains("<b>Тема:</b> Смета на ремонт"), "{q}");
            assert!(q.contains("старая переписка"), "цитируется полное тело с историей: {q}");
            assert!(q.contains("<b>Отправлено:</b> 16.10.2026"), "{q}");
            assert!(q.contains(r#"src="cid:logo@x""#) && q.contains(r#"src="https://x.ru/a.png""#) && !q.contains("data:"), "картинки остаются ссылками: {q}");
            // Только UniqueBody (полного тела нет), обрезанное тело или тела нет вовсе — отказ, а не урезанная цитата.
            assert!(quote_from_full(&full("M2", false, "<p>x</p>", None, vec![])).unwrap_err().contains("полный текст"));
            let mut cut = full("M3", false, "<p>x</p>", Some("<p>x</p><p>история</p>"), vec![]);
            cut.body.as_mut().unwrap().is_truncated = true;
            assert!(quote_from_full(&cut).unwrap_err().contains("обрезана"));
            let mut bodyless = full("M4", false, "<p>x</p>", Some("<p>x</p>"), vec![]);
            bodyless.body = None;
            assert!(quote_from_full(&bodyless).is_err());
        }
    }
}
