//! Движок синхронизации: транспорт → хранилище.
//!
//! Порядок: иерархия папок → свежие письма папок, которые ещё ни разу не синхронизировались
//! (последняя страница по дате, `FindItem`) → элементы выбранных папок (метаданные, пачками до
//! 512) → тела за окно `body_days` (пачками `GetItem`) → вложения тех же писем (по одному,
//! с извлечением текста) → вытеснение кэша вложений по квоте. Состояние синхронизации
//! пишется в одной транзакции с изменениями пачки, поэтому прерванный запуск продолжается
//! с места остановки без потерь и без дублей. О каждой записи в базу (дерево, свежая страница,
//! пачка с изменениями) движок сообщает событием: окно показывает данные по ходу прогона.

use aiowa_core::{AccountId, FolderChange, FolderId, FolderRef, ItemChange, ItemId, SyncState};
use aiowa_extract::Extraction;
use aiowa_store::{AttachmentListCursor, AttachmentText, AttachmentTodo, Store, StoreError, SyncFolder, FETCH_FAILED};
use aiowa_transport::{ItemFetchShape, ItemResult, MailTransport, TransportError};
use jiff::{SignedDuration, Timestamp};
use std::collections::HashSet;
use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tracing::{debug, info, warn};

pub mod org;

#[derive(Debug, thiserror::Error)]
pub enum SyncError {
    #[error(transparent)]
    Transport(#[from] TransportError),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("папка {0} не найдена в иерархии")]
    FolderNotFound(String),
    #[error("папка {0} не почтовая: письма в ней не синхронизируются")]
    NotMailFolder(String),
    #[error("папка {0}: сервер {1} раз подряд вернул пустую выдачу без признака конца")]
    StuckFolder(String, u32),
    #[error("отменено пользователем")]
    Cancelled,
}

pub type Result<T> = std::result::Result<T, SyncError>;

/// Какие папки синхронизировать.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FolderSelection {
    /// Все почтовые папки (`IPF.Note*`) кроме служебных и их подпапок: входящие,
    /// отправленные, затем остальные по убыванию числа писем.
    AllMail,
    /// Явный список: известные имена (`inbox`, `sentitems`) или отображаемые имена. Не почтовая
    /// папка — ошибка `NotMailFolder`.
    Named(Vec<String>),
    /// Явный список по первичным ключам папок в локальной базе (кнопка на папке в окне,
    /// уведомление об изменении папки). Не почтовые папки пропускаются.
    Ids(Vec<i64>),
}

/// Настройки запуска.
#[derive(Debug, Clone)]
pub struct SyncOptions {
    pub folders: FolderSelection,
    /// Окно загрузки тел и вложений в днях; `None` = все.
    pub body_days: Option<u32>,
    /// Загружать ли тела.
    pub fetch_bodies: bool,
    /// Загружать ли вложения (только у писем в окне, не инлайновые, до лимита размера).
    pub fetch_attachments: bool,
    /// Лимит размера одного вложения, байт.
    pub max_attachment_bytes: u64,
    /// Квота кэша файлов вложений на диске, байт; лишнее вытесняется по давности обращения.
    pub attachment_cache_bytes: u64,
    /// Предел извлечённого текста одного вложения, символов.
    pub attachment_text_chars: usize,
    /// Размер пачки `SyncFolderItems` (сервер ограничивает 512).
    pub page_size: u32,
    /// Размер выборки элементов без тел за один шаг.
    pub body_batch: usize,
    /// Ограничение числа пачек `SyncFolderItems` на папку (0 = без ограничения). Для проб.
    pub max_pages: u32,
    /// Контрольная точка WAL каждые N пачек.
    pub checkpoint_every: usize,
    /// Свежие письма первыми: у папки без состояния синхронизации до полной выгрузки берётся
    /// последняя страница из стольких писем по дате получения (0 = не брать).
    pub recent_first: u32,
}

impl Default for SyncOptions {
    fn default() -> Self {
        Self {
            folders: FolderSelection::AllMail,
            body_days: Some(90),
            fetch_bodies: true,
            fetch_attachments: true,
            max_attachment_bytes: 25 * 1024 * 1024,
            attachment_cache_bytes: 2 * 1024 * 1024 * 1024,
            attachment_text_chars: aiowa_extract::DEFAULT_MAX_CHARS,
            page_size: 512,
            body_batch: 25,
            max_pages: 0,
            checkpoint_every: 20,
            recent_first: 100,
        }
    }
}

/// Итог запуска.
#[derive(Debug, Default, Clone)]
pub struct SyncReport {
    pub folders_in_hierarchy: usize,
    pub folders_synced: usize,
    pub pages: usize,
    pub items_created: usize,
    pub items_updated: usize,
    pub items_deleted: usize,
    pub read_flags: usize,
    pub bodies_fetched: usize,
    pub bodies_failed: usize,
    pub bodies_gone: usize,
    pub attachments_fetched: usize,
    pub attachments_failed: usize,
    pub attachments_bytes: u64,
    pub attachments_with_text: usize,
    pub cache_files_evicted: usize,
    pub cache_bytes_evicted: u64,
    /// Писем свежих страниц (`FindItem`) у папок, синхронизируемых впервые.
    pub recent_items: usize,
    /// Писем свежих страниц, которых полная выгрузка не прислала (на сервере их уже нет):
    /// помечены удалёнными, входят и в `items_deleted`.
    pub recent_vanished: usize,
    pub elapsed: Duration,
}

/// Итог загрузки тела одного письма по требованию (`Engine::fetch_body`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BodyFetchOutcome {
    /// Тело сохранено, `body_state = 1`.
    Stored,
    /// Письма на сервере больше нет (`ErrorItemNotFound`); локально помечено удалённым.
    Gone,
    /// Сервер отказал по этому письму; локально `body_state = 2`.
    Failed { code: String, message: String },
}

/// Ключи `sync_state` фоновой очереди списков вложений (docs/attachment-lists.md): положение
/// прохода (`AttachmentListCursor::encode`, пусто — проход начнётся с самых новых писем), сколько
/// списков записано за текущий проход и когда очередь закончила работу (мс).
pub const ATTACHMENT_LISTS_CURSOR_KEY: &str = "attlist.cursor";
pub const ATTACHMENT_LISTS_PROGRESS_KEY: &str = "attlist.pass_stored";
pub const ATTACHMENT_LISTS_DONE_KEY: &str = "attlist.done_at";

/// Итог одной порции очереди списков вложений (`Engine::attachment_lists_step`), только счётчики.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AttachmentListsStep {
    /// Писем взято из очереди. 0 — проход дошёл до конца (см. `finished`).
    pub taken: usize,
    /// Писем, список которых записан, и вложений в этих списках.
    pub stored: usize,
    pub attachments: usize,
    /// Писем уже нет на сервере: помечены удалёнными.
    pub gone: usize,
    /// Сервер вернул пустой список / отказал по письму: письмо остаётся без списка.
    pub empty: usize,
    pub failed: usize,
    /// Дата самого старого письма порции, мс (для журнала).
    pub reached: Option<i64>,
    /// Очередь закончила работу: писем без списка, которые сервер отдаёт, не осталось.
    pub finished: bool,
}

/// Пора ли очереди списков вложений работать: она ещё не заканчивала, проход идёт или с конца
/// прошлой работы прошло больше `repass` (за это время могли появиться письма вне окна текста).
pub fn attachment_lists_due(store: &Store, account: AccountId, now_ms: i64, repass: Duration) -> Result<bool> {
    let done_at = store.get_state(account, ATTACHMENT_LISTS_DONE_KEY)?.and_then(|v| v.trim().parse::<i64>().ok());
    Ok(done_at.is_none_or(|at| now_ms.saturating_sub(at) > repass.as_millis() as i64))
}

/// Пауза очереди списков вложений после порции, которая шла `worked`: втрое дольше самой
/// порции, то есть очередь занимает сервер четверть времени.
///
/// Сервер считает учётной записи время обработки её запросов и возвращает его медленнее, чем
/// идут часы: прогон без пауз 11.12.2026 через 33 минуты получил отказ «превышен бюджет
/// регулирования» с просьбой подождать пять минут (docs/attachment-lists.md). Бюджет общий на
/// все сессии пользователя, поэтому очередь берёт из него заведомо меньше, чем сервер
/// возвращает, а остальное оставляет синхронизации, открытию писем и браузерной OWA.
pub fn attachment_lists_pause(worked: Duration) -> Duration {
    (worked * 3).clamp(Duration::from_secs(3), Duration::from_secs(60))
}

/// Сколько очереди списков вложений молчать после отказа по бюджету нагрузки
/// (`TransportError::over_budget`): не меньше, чем просит сервер, и не меньше получаса. За пять
/// минут, о которых он просит, бюджет только выходит из запрета, и первая же порция вернула бы
/// учётную запись на его границу.
pub fn attachment_lists_rest(asked: Duration) -> Duration {
    asked.max(Duration::from_secs(30 * 60))
}

/// Итог скачивания одного вложения.
#[derive(Debug, Clone)]
pub struct FetchedAttachment {
    pub path: PathBuf,
    pub bytes: usize,
    pub text_chars: usize,
    pub text_state: i64,
}

/// Этап синхронизации.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncStage {
    /// Иерархия папок.
    Hierarchy,
    /// Свежие письма папки, синхронизируемой впервые (`FindItem`, последняя страница по дате).
    Recent,
    /// Метаданные писем папки (`SyncFolderItems`).
    Items,
    /// Тела писем за окно.
    Bodies,
    /// Вложения писем за окно.
    Attachments,
}

/// Событие хода синхронизации. Отправляется движком через колбэк `Engine::on_progress`;
/// подходит для строки состояния: папка, сколько сделано, сколько ожидается.
#[derive(Debug, Clone)]
pub enum SyncEvent {
    /// Начался этап; `folder` = `None` для иерархии.
    Stage { stage: SyncStage, folder: Option<String> },
    /// Продвижение внутри этапа: `done` элементов обработано; `total` известно не всегда
    /// (при инкрементальной выгрузке сервер не сообщает, сколько изменений впереди).
    Progress { stage: SyncStage, folder: Option<String>, done: u64, total: Option<u64> },
    /// Ошибка, не прервавшая синхронизацию (отвергнутая пачка тел, нескачанное вложение).
    Warning { stage: SyncStage, folder: Option<String>, message: String },
    /// Дерево папок записано в базу: `upserts` папок создано или изменено (имена, счётчики),
    /// `deletes` помечено удалёнными. Окну пора перечитать дерево. Отправляется при любых
    /// изменениях дерева, в том числе только удалениях; без изменений — нет.
    FoldersApplied { upserts: usize, deletes: usize },
    /// Письма папки записаны в базу: свежая страница (`recent`) или пачка `SyncFolderItems`, в
    /// которой что-то изменилось (пустые пачки события не дают). `changed` — создано, обновлено,
    /// удалено и пометок прочтения вместе. Окну пора перечитать список этой папки.
    ItemsApplied { folder_pk: i64, folder: String, changed: usize, recent: bool },
}

/// Приёмник событий хода. Вызывается из асинхронного контекста, должен быть быстрым.
pub type ProgressFn = Arc<dyn Fn(&SyncEvent) + Send + Sync>;

/// Пауза ради бюджета нагрузки спит такими кусками: между ними проверяется остановка.
const PACE_SLICE: Duration = Duration::from_millis(500);

pub struct Engine {
    transport: Arc<dyn MailTransport>,
    store: Arc<Store>,
    account: AccountId,
    cancel: Arc<AtomicBool>,
    progress: Option<ProgressFn>,
    /// В этом запуске уже была пауза ради бюджета нагрузки: в журнал о ней пишется один раз.
    paced: AtomicBool,
}

impl Engine {
    pub fn new(transport: Arc<dyn MailTransport>, store: Arc<Store>, account: AccountId, cancel: Arc<AtomicBool>) -> Self {
        Self { transport, store, account, cancel, progress: None, paced: AtomicBool::new(false) }
    }

    /// Подписка на события хода. Один приёмник; повторный вызов заменяет предыдущий.
    pub fn on_progress(mut self, f: ProgressFn) -> Self {
        self.progress = Some(f);
        self
    }

    fn emit(&self, event: SyncEvent) {
        if let Some(p) = &self.progress {
            p(&event);
        }
    }

    fn check_cancel(&self) -> Result<()> {
        if self.cancel.load(Ordering::Relaxed) { Err(SyncError::Cancelled) } else { Ok(()) }
    }

    /// Пауза фоновой очереди списков вложений после порции, занявшей `worked`: своя, втрое
    /// дольше порции (`attachment_lists_pause`), или дольше — если счёт нагрузки транспорта в
    /// долгу после другой работы в этом же процессе (синхронизация, загрузка текста писем).
    pub fn attachment_lists_wait(&self, worked: Duration) -> Duration {
        attachment_lists_pause(worked).max(self.transport.load_pause())
    }

    /// Сколько транспорт просит подождать фоновую работу прямо сейчас (`MailTransport::load_pause`).
    pub fn load_pause(&self) -> Duration {
        self.transport.load_pause()
    }

    /// Пауза перед следующей пачкой запросов длинного потока: первая выгрузка папки, текст
    /// писем, вложения. Учётной записи на сервере отведён бюджет нагрузки,
    /// общий на все её сессии; транспорт ведёт ему счёт (`MailTransport::load_pause`) и, когда
    /// запас кончился, просит подождать — иначе через полчаса запросов подряд сервер откажет
    /// всем: окну, агенту, браузерной OWA. Обычная синхронизация до пауз не доходит: они
    /// начинаются после минут работы без перерыва. Остановка синхронизации паузу прерывает.
    async fn pace(&self, what: &str) -> Result<()> {
        let mut left = self.transport.load_pause();
        if left.is_zero() {
            return Ok(());
        }
        if self.paced.swap(true, Ordering::Relaxed) {
            debug!(what, pause_ms = left.as_millis() as u64, "пауза ради бюджета нагрузки на сервере");
        } else {
            info!(what, pause_s = left.as_secs(), "запросов подряд было много: дальше с паузами, чтобы сервер не ограничил учётную запись");
        }
        while !left.is_zero() {
            self.check_cancel()?;
            let step = left.min(PACE_SLICE);
            tokio::time::sleep(step).await;
            left -= step;
        }
        self.check_cancel()
    }

    /// Папки по выбору пользователя, в порядке синхронизации.
    pub fn plan_folders(&self, selection: &FolderSelection) -> Result<Vec<SyncFolder>> {
        plan_folders(&self.store, self.account, selection)
    }

    pub async fn run(&self, opts: &SyncOptions) -> Result<SyncReport> {
        let started = std::time::Instant::now();
        let mut report = SyncReport { folders_in_hierarchy: self.sync_hierarchy().await?, ..Default::default() };
        let plan = self.plan_folders(&opts.folders)?;
        info!(folders = plan.len(), names = %plan.iter().map(|f| f.name.as_str()).collect::<Vec<_>>().join(", "), "папки к синхронизации");

        // Свежие письма первыми: последние страницы всех впервые синхронизируемых папок (в порядке
        // плана, «Входящие» первыми) — до полных выгрузок, которые на большом ящике идут десятки минут.
        if opts.recent_first > 0 {
            for f in &plan {
                self.check_cancel()?;
                self.fetch_recent(f, opts.recent_first, &mut report).await?;
            }
        }

        for f in &plan {
            self.check_cancel()?;
            self.sync_items(f, opts, &mut report).await?;
            report.folders_synced += 1;
        }

        let since = opts.body_days.map(|days| Timestamp::now() - SignedDuration::from_hours(24 * i64::from(days)));
        if opts.fetch_bodies {
            for f in &plan {
                self.check_cancel()?;
                self.fetch_bodies(f, since, opts, &mut report).await?;
            }
        }
        if opts.fetch_attachments {
            for f in &plan {
                self.check_cancel()?;
                self.fetch_attachments(f, since, opts, &mut report).await?;
            }
            self.recognize_message_attachments(opts.attachment_text_chars).await?;
            self.reread_letter_attachments(opts.attachment_text_chars).await?;
            let evicted = self.store.evict_attachment_cache(opts.attachment_cache_bytes)?;
            report.cache_files_evicted = evicted.files_removed;
            report.cache_bytes_evicted = evicted.bytes_freed;
            if evicted.files_removed > 0 {
                info!(files = evicted.files_removed, mb = evicted.bytes_freed / 1_048_576, left_mb = evicted.bytes_left / 1_048_576, "кэш вложений ужат до квоты");
            }
        }

        self.store.checkpoint()?;
        report.elapsed = started.elapsed();
        Ok(report)
    }

    /// Иерархия папок с сохранённым состоянием; при недействительном состоянии — заново.
    /// Открыт отдельно от `run`: окно зовёт его после операций с папками (создание,
    /// переименование, удаление), когда письма перечитывать не нужно. Возвращает число upsert-ов.
    pub async fn sync_hierarchy(&self) -> Result<usize> {
        self.emit(SyncEvent::Stage { stage: SyncStage::Hierarchy, folder: None });
        let mut state = self.store.get_state(self.account, "hierarchy")?.map(SyncState);
        let mut reset_once = false;
        let mut total = 0usize;
        let mut deletes = 0usize;
        let mut rounds = 0u32;
        loop {
            self.check_cancel()?;
            let transport = self.transport.clone();
            let st = state.clone();
            let result = with_retry("SyncFolderHierarchy", || {
                let t = transport.clone();
                let st = st.clone();
                async move { t.sync_folder_hierarchy(st.as_ref()).await }
            })
            .await;
            let changes = match result {
                Ok(c) => c,
                Err(SyncError::Transport(e)) if e.invalidates_sync_state() && !reset_once => {
                    warn!("состояние иерархии недействительно, полная выгрузка");
                    reset_once = true;
                    state = None;
                    continue;
                }
                Err(e) => return Err(e),
            };
            total += self.store.apply_hierarchy_batch(self.account, &changes.changes, &changes.state)?;
            deletes += changes.changes.iter().filter(|c| matches!(c, FolderChange::Delete(_))).count();
            rounds += 1;
            let done = changes.includes_last || changes.changes.is_empty() || rounds >= 50;
            state = Some(changes.state);
            if done {
                break;
            }
        }
        info!(folders = total, deleted = deletes, "иерархия папок синхронизирована");
        self.emit(SyncEvent::Progress { stage: SyncStage::Hierarchy, folder: None, done: total as u64, total: Some(total as u64) });
        // Удаление папки на сервере (без upsert-ов) тоже меняет дерево в окне.
        if total > 0 || deletes > 0 {
            self.emit(SyncEvent::FoldersApplied { upserts: total, deletes });
        }
        self.drop_orphan_items()?;
        Ok(total)
    }

    /// Один раз после обновления: `reread_letter_attachments`. Работа блокирующая — в свой поток.
    async fn reread_letter_attachments(&self, max_chars: usize) -> Result<()> {
        let (store, account) = (self.store.clone(), self.account);
        let done = tokio::task::spawn_blocking(move || reread_letter_attachments(&store, account, max_chars))
            .await
            .map_err(|e| SyncError::Store(StoreError::Other(format!("чтение скачанных писем прервано: {e}"))))??;
        if let Some(Reread { checked, reread, .. }) = done {
            info!(checked, reread, "письма и календари среди скачанных раньше вложений прочитаны заново");
        }
        Ok(())
    }

    /// Вложенные письма, скачанные до docs/obkatka.md п. 30 (имя-тема без `.eml`, тип
    /// `application/octet-stream`, текста нет): один раз после обновления файлы кэша общего типа
    /// без текста проверяются по содержимому, и письма получают тип, имя `.eml` и текст в поиске.
    /// Дальше вложенные письма приходят уже с типом (`ItemAttachment`), и проход не нужен.
    async fn recognize_message_attachments(&self, max_chars: usize) -> Result<()> {
        const DONE_KEY: &str = "eml_recognized.v1";
        if self.store.get_state(self.account, DONE_KEY)?.is_some() {
            return Ok(());
        }
        let candidates = self.store.generic_attachments_without_text(self.account)?;
        let checked = candidates.len();
        let found = tokio::task::spawn_blocking(move || {
            candidates
                .into_iter()
                .filter_map(|(pk, name, path)| {
                    use std::io::Read as _;
                    let mut head = Vec::with_capacity(16 * 1024);
                    std::fs::File::open(&path).and_then(|f| f.take(16 * 1024).read_to_end(&mut head)).ok()?;
                    if !aiowa_extract::looks_like_message(&head) {
                        return None;
                    }
                    let bytes = std::fs::read(&path).ok()?;
                    let text = match aiowa_extract::extract_text(name.as_deref(), Some("message/rfc822"), &bytes, max_chars) {
                        Extraction::Text(t) => AttachmentText::Extracted(t),
                        Extraction::Unsupported => AttachmentText::Unsupported,
                        Extraction::Failed(e) => AttachmentText::Failed(e),
                    };
                    Some((pk, text))
                })
                .collect::<Vec<_>>()
        })
        .await
        .map_err(|e| SyncError::Store(StoreError::Other(format!("проверка скачанных вложений прервана: {e}"))))?;
        let messages = found.len();
        for (pk, text) in found {
            self.store.mark_message_attachment(pk, text)?;
        }
        info!(checked, messages, "вложенные письма среди скачанных раньше вложений");
        self.store.set_state(self.account, DONE_KEY, Some("1"))?;
        Ok(())
    }

    /// Живые письма папок, уже помеченных удалёнными (docs/obkatka.md п. 28), — удалёнными; окну —
    /// какие папки перечитать. Запрос дешёвый (папок с `deleted = 1` мало), поэтому — каждый раз
    /// после иерархии.
    fn drop_orphan_items(&self) -> Result<()> {
        let (folders, stats) = self.store.drop_items_of_deleted_folders(self.account)?;
        if stats.items > 0 {
            warn!(folders = folders.len(), items = stats.items, "письма уже удалённых папок сняты из базы");
            for folder_pk in folders {
                self.emit(SyncEvent::ItemsApplied { folder_pk, folder: String::new(), changed: 0, recent: false });
            }
        }
        Ok(())
    }

    /// Сверка дерева папок с сервером (docs/obkatka.md п. 28): полная выгрузка иерархии без
    /// состояния ложится поверх базы (имена, родители, счётчики — как на сервере; состояние иерархии
    /// — новое), а папки, которых в ней нет, снимаются из базы вместе с письмами
    /// (`Store::drop_folders_not_on_server`). Так уходят «призраки»: папки, удалённые на сервере
    /// так, что синхронизация иерархии об этом не сообщила (§ 5u протокола), — их не удалить из
    /// окна (сервер отвечает «папки нет»), и инкрементальная синхронизация их не увидит.
    ///
    /// Осторожность: выгрузка оборвалась на полпути, в ней нет «Входящих» из базы (другой формат
    /// идентификаторов) или снимать пришлось бы больше трёх папок и больше четверти своих —
    /// ничего не снимается, причина в журнале. Возвращает число снятых папок.
    pub async fn reconcile_hierarchy(&self) -> Result<usize> {
        const MAX_ROUNDS: u32 = 50;
        self.emit(SyncEvent::Stage { stage: SyncStage::Hierarchy, folder: None });
        let mut state: Option<SyncState> = None;
        let mut all: Vec<FolderChange> = Vec::new();
        let mut complete = false;
        for _ in 0..MAX_ROUNDS {
            self.check_cancel()?;
            let transport = self.transport.clone();
            let st = state.clone();
            let changes = with_retry("SyncFolderHierarchy", || {
                let t = transport.clone();
                let st = st.clone();
                async move { t.sync_folder_hierarchy(st.as_ref()).await }
            })
            .await?;
            let done = changes.includes_last || changes.changes.is_empty();
            all.extend(changes.changes);
            state = Some(changes.state);
            if done {
                complete = true;
                break;
            }
        }
        let Some(state) = state.filter(|_| complete) else {
            warn!(rounds = MAX_ROUNDS, "сверка дерева: выгрузка иерархии не закончилась, папки не сверены");
            return Ok(0);
        };
        let server_ids: HashSet<String> = all
            .iter()
            .filter_map(|c| match c {
                FolderChange::Create(f) | FolderChange::Update(f) => Some(f.id.id.clone()),
                FolderChange::Delete(_) => None,
            })
            .collect();
        let inbox_known = match self.store.folder_by_distinguished(self.account, "inbox")? {
            Some((_, sid)) => server_ids.contains(&sid),
            None => false,
        };
        if !inbox_known {
            warn!(server = server_ids.len(), "сверка дерева: «Входящих» из базы нет в выгрузке иерархии, папки не сверены");
            return Ok(0);
        }
        let own = self.store.list_folders(self.account)?.into_iter().filter(|(_, f)| f.distinguished.is_none()).collect::<Vec<_>>();
        let missing = own.iter().filter(|(_, f)| !server_ids.contains(&f.id.id)).count();
        if missing > 3 && missing * 4 > own.len() {
            warn!(missing, own = own.len(), "сверка дерева: на сервере нет слишком многих папок базы, папки не сверены");
            return Ok(0);
        }
        let upserts = self.store.apply_hierarchy_batch(self.account, &all, &state)?;
        let (dropped, stats) = self.store.drop_folders_not_on_server(self.account, &server_ids)?;
        info!(server = server_ids.len(), upserts, dropped = dropped.len(), items = stats.items, "дерево папок сверено с сервером");
        if upserts > 0 || !dropped.is_empty() {
            self.emit(SyncEvent::FoldersApplied { upserts, deletes: dropped.len() });
        }
        // Открытый в окне список снятой папки перечитывается, как у `folder_gone`.
        if stats.items > 0 {
            for &folder_pk in &dropped {
                self.emit(SyncEvent::ItemsApplied { folder_pk, folder: String::new(), changed: 0, recent: false });
            }
        }
        self.drop_orphan_items()?;
        Ok(dropped.len())
    }

    /// Последняя страница писем папки, которую ещё ни разу не синхронизировали (нет состояния
    /// `SyncFolderItems`): `FindItem` по дате получения по убыванию, письма — в базу как обычные
    /// заголовки, без состояния папки. Полная выгрузка потом присылает те же письма `Create`-ами
    /// с теми же идентификаторами, и они ложатся поверх (upsert по идентификатору: без дублей,
    /// тело, вложения и место в индексе сохраняются, флаги — как на сервере в момент выгрузки).
    ///
    /// Идентификаторы страницы запоминаются в `sync_state` (`recent_pending.<папка>`): письмо,
    /// которого полная выгрузка так и не прислала, к её концу сверяется с сервером и, если его там
    /// уже нет (удалено или перенесено, пока шла выгрузка), помечается удалённым (`drop_vanished`).
    /// Прерванный запуск продолжает с тем же списком. Отказ сервера синхронизацию не останавливает:
    /// папка просто выгружается обычным порядком.
    async fn fetch_recent(&self, folder: &SyncFolder, max: u32, report: &mut SyncReport) -> Result<()> {
        let folder_pk = folder.folder_pk;
        let name = folder.name.as_str();
        if folder.total_count == 0 || self.store.folder_sync_state(folder_pk)?.is_some() || !self.load_pending(folder_pk)?.is_empty() {
            return Ok(());
        }
        self.emit(SyncEvent::Stage { stage: SyncStage::Recent, folder: Some(name.to_string()) });
        let folder_ref = FolderRef::Id(FolderId { id: folder.server_id.clone(), change_key: None });
        let started = std::time::Instant::now();
        let metas = match self.transport.find_recent_items(&folder_ref, max).await {
            Ok(m) => m,
            Err(e) => {
                warn!(folder = name, error = %e, "свежие письма не получены, папка выгружается обычным порядком");
                return Ok(());
            }
        };
        if metas.is_empty() {
            return Ok(());
        }
        // Сначала список, потом письма: запуск, прерванный между ними, оставит лишь лишние
        // идентификаторы (их пометка удалёнными ничего не найдёт), а не письма без учёта.
        let pending: HashSet<String> = metas.iter().map(|m| m.item_id.id.clone()).collect();
        self.save_pending(folder_pk, &pending)?;
        let changes: Vec<ItemChange> = metas.into_iter().map(ItemChange::Create).collect();
        let stats = self.store.apply_item_changes(self.account, folder_pk, &changes)?;
        report.recent_items += changes.len();
        report.items_created += stats.created;
        report.items_updated += stats.updated;
        let n = changes.len() as u64;
        self.emit(SyncEvent::Progress { stage: SyncStage::Recent, folder: Some(name.to_string()), done: n, total: Some(n) });
        self.emit(SyncEvent::ItemsApplied { folder_pk, folder: name.to_string(), changed: changes.len(), recent: true });
        info!(folder = name, items = changes.len(), created = stats.created, updated = stats.updated, ms = started.elapsed().as_millis() as u64, "свежие письма папки записаны");
        Ok(())
    }

    fn pending_key(folder_pk: i64) -> String {
        format!("recent_pending.{folder_pk}")
    }

    /// Идентификаторы свежей страницы папки, которых полная выгрузка ещё не прислала.
    fn load_pending(&self, folder_pk: i64) -> Result<HashSet<String>> {
        Ok(self.store.get_state(self.account, &Self::pending_key(folder_pk))?.map(|v| v.lines().filter(|l| !l.is_empty()).map(String::from).collect()).unwrap_or_default())
    }

    /// Пустой список хранится пустой строкой (`get_state` не читает NULL).
    fn save_pending(&self, folder_pk: i64, ids: &HashSet<String>) -> Result<()> {
        let value = ids.iter().map(String::as_str).collect::<Vec<_>>().join("\n");
        Ok(self.store.set_state(self.account, &Self::pending_key(folder_pk), Some(&value))?)
    }

    /// Конец выгрузки папки: снять с учёта свежую страницу (`drop_vanished`) и сообщить окну,
    /// если что-то пропало.
    async fn finish_recent(&self, folder: &SyncFolder, pending: &mut HashSet<String>, report: &mut SyncReport) -> Result<()> {
        let n = self.drop_vanished(folder, pending).await?;
        if n > 0 {
            report.recent_vanished += n;
            report.items_deleted += n;
            self.emit(SyncEvent::ItemsApplied { folder_pk: folder.folder_pk, folder: folder.name.clone(), changed: n, recent: false });
        }
        Ok(())
    }

    /// Полная выгрузка папки дошла до конца: письма свежей страницы, которых она так и не
    /// прислала, скорее всего удалены или перенесены на сервере за время выгрузки (у перенесённого
    /// письма новый идентификатор, старый сервер больше не знает). Проверяются только письма, которые
    /// всё ещё лежат в этой папке (перенесённое из окна живёт в другой), и удалёнными помечаются только
    /// те, по которым сервер ответил `ErrorItemNotFound`: отсутствие в выгрузке само по себе не довод
    /// (список пишется после пачки, и прерванный между ними запуск оставил бы в нём уже присланные
    /// письма). Сервер не ответил — список остаётся до следующей синхронизации. Возвращает, сколько помечено.
    async fn drop_vanished(&self, folder: &SyncFolder, pending: &mut HashSet<String>) -> Result<usize> {
        if pending.is_empty() {
            return Ok(0);
        }
        let mut candidates: Vec<ItemId> = Vec::new();
        for id in pending.iter() {
            if let Some((pk, false)) = self.store.item_pk_by_server_id(self.account, id)?
                && self.store.item_ref(pk)?.is_some_and(|r| r.folder_pk == folder.folder_pk)
            {
                candidates.push(ItemId { id: id.clone(), change_key: None });
            }
        }
        let mut vanished: Vec<ItemId> = Vec::new();
        if !candidates.is_empty() {
            let transport = self.transport.clone();
            let ids = candidates.clone();
            let checked = with_retry("GetItem", || {
                let t = transport.clone();
                let ids = ids.clone();
                async move { t.get_items(&ids, ItemFetchShape::Meta).await }
            })
            .await;
            match checked {
                Ok(results) => vanished.extend(results.into_iter().filter_map(|r| match r {
                    ItemResult::Failed { id, code, .. } if code == "ErrorItemNotFound" => Some(id),
                    _ => None,
                })),
                Err(SyncError::Transport(e)) => {
                    warn!(folder = folder.name.as_str(), candidates = candidates.len(), error = %e, "письма свежей страницы не проверены, повтор при следующей синхронизации");
                    return Ok(0);
                }
                Err(e) => return Err(e),
            }
        }
        let n = if vanished.is_empty() { 0 } else { self.store.mark_items_deleted(self.account, &vanished)? };
        pending.clear();
        self.save_pending(folder.folder_pk, pending)?;
        info!(folder = folder.name.as_str(), checked = candidates.len(), vanished = n, "свежая страница сверена с полной выгрузкой");
        Ok(n)
    }

    /// Папки нет на сервере, а синхронизация иерархии об этом не сообщила (docs/protocol-owa-json.md
    /// § 5u): папка снимается из базы вместе с подпапками и письмами, остальные синхронизируются
    /// дальше. Служебная папка так не снимается — ошибка уходит наверх, как раньше.
    fn folder_gone(&self, folder: &SyncFolder, e: TransportError) -> Result<()> {
        match self.store.delete_folder_local(folder.folder_pk, None) {
            Ok(stats) => {
                warn!(folder = folder.name.as_str(), folders = stats.folders, items = stats.items, "папки нет на сервере: снята из базы вместе с подпапками");
                self.emit(SyncEvent::FoldersApplied { upserts: 0, deletes: stats.folders });
                if stats.items > 0 {
                    self.emit(SyncEvent::ItemsApplied { folder_pk: folder.folder_pk, folder: folder.name.clone(), changed: stats.items, recent: false });
                }
                Ok(())
            }
            Err(_) => Err(SyncError::Transport(e)),
        }
    }

    async fn sync_items(&self, folder: &SyncFolder, opts: &SyncOptions, report: &mut SyncReport) -> Result<()> {
        let folder_pk = folder.folder_pk;
        let name = folder.name.as_str();
        let folder_ref = FolderRef::Id(FolderId { id: folder.server_id.clone(), change_key: None });
        let mut state = self.store.folder_sync_state(folder_pk)?;
        // При полной выгрузке ожидаемый объём известен из счётчика папки; при инкрементальной — нет.
        let expected = if state.is_none() { Some(folder.total_count.max(0) as u64) } else { None };
        let mut processed = 0u64;
        // Свежая страница, которую полная выгрузка ещё не подтвердила (`fetch_recent`).
        let mut pending = self.load_pending(folder_pk)?;
        self.emit(SyncEvent::Stage { stage: SyncStage::Items, folder: Some(name.to_string()) });
        let mut reset_once = false;
        let mut pages = 0u32;
        let mut empty_streak = 0u32;
        let mut same_state_streak = 0u32;
        let started = std::time::Instant::now();
        loop {
            self.check_cancel()?;
            if opts.max_pages > 0 && pages >= opts.max_pages {
                info!(folder = name, pages, "достигнут предел пачек, папка синхронизирована частично");
                break;
            }
            self.pace("SyncFolderItems").await?;
            let transport = self.transport.clone();
            let fr = folder_ref.clone();
            let st = state.clone();
            let page = opts.page_size;
            let result = with_retry("SyncFolderItems", || {
                let t = transport.clone();
                let fr = fr.clone();
                let st = st.clone();
                async move { t.sync_folder_items(&fr, st.as_ref(), page, true).await }
            })
            .await;
            let changes = match result {
                Ok(c) => c,
                Err(SyncError::Transport(e)) if e.invalidates_sync_state() && !reset_once => {
                    warn!(folder = name, "состояние папки недействительно, синхронизация заново");
                    reset_once = true;
                    state = None;
                    self.store.set_folder_sync_state(folder_pk, None, false)?;
                    continue;
                }
                Err(SyncError::Transport(e)) if e.folder_missing() => return self.folder_gone(folder, e),
                Err(e) => return Err(e),
            };
            pages += 1;
            report.pages += 1;
            // Предохранители от зацикливания: пустые выдачи без признака конца и неизменное состояние.
            if changes.changes.is_empty() {
                empty_streak += 1;
            } else {
                empty_streak = 0;
            }
            if state.as_ref() == Some(&changes.state) {
                same_state_streak += 1;
            } else {
                same_state_streak = 0;
            }
            let stats = self.store.apply_item_batch(self.account, folder_pk, &changes.changes, &changes.state, changes.includes_last)?;
            report.items_created += stats.created;
            report.items_updated += stats.updated;
            report.items_deleted += stats.deleted;
            report.read_flags += stats.read_flags;
            state = Some(changes.state);
            processed += changes.changes.len() as u64;
            self.emit(SyncEvent::Progress { stage: SyncStage::Items, folder: Some(name.to_string()), done: processed, total: expected });
            info!(folder = name, page = pages, changes = changes.changes.len(), created = stats.created, updated = stats.updated, deleted = stats.deleted, read_flags = stats.read_flags, elapsed_s = started.elapsed().as_secs(), "пачка применена");
            let changed = stats.created + stats.updated + stats.deleted + stats.read_flags;
            if changed > 0 {
                self.emit(SyncEvent::ItemsApplied { folder_pk, folder: name.to_string(), changed, recent: false });
            }
            if !pending.is_empty() {
                let before = pending.len();
                for ch in &changes.changes {
                    let id = match ch {
                        ItemChange::Create(m) | ItemChange::Update(m) => &m.item_id.id,
                        ItemChange::Delete(id) | ItemChange::ReadFlag { item_id: id, .. } => &id.id,
                    };
                    pending.remove(id);
                }
                if pending.len() != before {
                    self.save_pending(folder_pk, &pending)?;
                }
            }
            if (pages as usize).is_multiple_of(opts.checkpoint_every) {
                self.store.checkpoint()?;
            }
            if changes.includes_last {
                self.finish_recent(folder, &mut pending, report).await?;
                break;
            }
            if empty_streak >= 3 || same_state_streak >= 3 {
                if empty_streak >= 3 {
                    // Пустая выдача трижды подряд: сервер больше ничего не отдаёт, считаем папку завершённой.
                    self.store.set_folder_sync_state(folder_pk, state.as_ref(), true)?;
                    self.finish_recent(folder, &mut pending, report).await?;
                    break;
                }
                return Err(SyncError::StuckFolder(name.to_string(), same_state_streak));
            }
        }
        Ok(())
    }

    async fn fetch_bodies(&self, folder: &SyncFolder, since: Option<Timestamp>, opts: &SyncOptions, report: &mut SyncReport) -> Result<()> {
        let folder_pk = folder.folder_pk;
        let name = folder.name.as_str();
        let pending = self.store.count_items_without_bodies(self.account, folder_pk, since)?;
        if pending == 0 {
            return Ok(());
        }
        info!(folder = name, pending, "загрузка тел");
        self.emit(SyncEvent::Stage { stage: SyncStage::Bodies, folder: Some(name.to_string()) });
        let mut done = 0i64;
        let mut batches = 0usize;
        loop {
            self.check_cancel()?;
            let batch = self.store.items_without_bodies(self.account, folder_pk, since, opts.body_batch)?;
            if batch.is_empty() {
                break;
            }
            let ids: Vec<ItemId> = batch.iter().map(|(_, id)| id.clone()).collect();
            self.pace("GetItem").await?;
            let transport = self.transport.clone();
            let ids_for_call = ids.clone();
            let result = with_retry("GetItem", || {
                let t = transport.clone();
                let ids = ids_for_call.clone();
                async move { t.get_items(&ids, ItemFetchShape::WithUniqueBody).await }
            })
            .await;
            // Помечаем пачку отказом только по ответу сервера об операции; отклонённый вход,
            // истёкшая сессия, сеть и неожиданные HTTP-ответы останавливают запуск, иначе
            // временная беда закрепилась бы в базе как `body_state = 2` навсегда.
            let results = match result {
                Ok(r) => r,
                Err(SyncError::Transport(e)) if e.is_item_failure() => {
                    warn!(folder = name, error = %e, count = ids.len(), "пачка тел отвергнута целиком, помечена как ошибка");
                    self.emit(SyncEvent::Warning { stage: SyncStage::Bodies, folder: Some(name.to_string()), message: format!("пачка тел ({}) отвергнута: {e}", ids.len()) });
                    self.store.mark_body_failed(self.account, &ids)?;
                    report.bodies_failed += ids.len();
                    done += ids.len() as i64;
                    self.emit(SyncEvent::Progress { stage: SyncStage::Bodies, folder: Some(name.to_string()), done: done as u64, total: Some(pending as u64) });
                    continue;
                }
                Err(e) => return Err(e),
            };
            let mut messages = Vec::with_capacity(results.len());
            let mut gone = Vec::new();
            let mut failed = Vec::new();
            for r in results {
                match r {
                    ItemResult::Ok(m) => messages.push(m),
                    ItemResult::Failed { id, code, message } => {
                        if code == "ErrorItemNotFound" {
                            gone.push(id);
                        } else {
                            warn!(folder = name, code, message = %message, "тело не загружено");
                            failed.push(id);
                        }
                    }
                }
            }
            let stored = self.store.store_full_messages(self.account, folder_pk, &messages)?;
            if !gone.is_empty() {
                report.bodies_gone += self.store.mark_items_deleted(self.account, &gone)?;
            }
            if !failed.is_empty() {
                self.store.mark_body_failed(self.account, &failed)?;
                report.bodies_failed += failed.len();
            }
            report.bodies_fetched += stored;
            done += stored as i64 + gone.len() as i64 + failed.len() as i64;
            self.emit(SyncEvent::Progress { stage: SyncStage::Bodies, folder: Some(name.to_string()), done: done as u64, total: Some(pending as u64) });
            batches += 1;
            if batches.is_multiple_of(10) {
                info!(folder = name, done, pending, "тела: прогресс");
            }
            if batches.is_multiple_of(opts.checkpoint_every) {
                self.store.checkpoint()?;
            }
        }
        info!(folder = name, done, "тела загружены");
        Ok(())
    }

    /// Вложения писем папки в окне: по одному, с учётом результата по каждому; неустранимый
    /// отказ по вложению помечается и не останавливает остальные.
    async fn fetch_attachments(&self, folder: &SyncFolder, since: Option<Timestamp>, opts: &SyncOptions, report: &mut SyncReport) -> Result<()> {
        let folder_pk = folder.folder_pk;
        let name = folder.name.as_str();
        let max = i64::try_from(opts.max_attachment_bytes).unwrap_or(i64::MAX);
        let pending = self.store.count_attachments_to_fetch(self.account, folder_pk, since, max)?;
        if pending == 0 {
            return Ok(());
        }
        info!(folder = name, pending, "загрузка вложений");
        self.emit(SyncEvent::Stage { stage: SyncStage::Attachments, folder: Some(name.to_string()) });
        let mut done = 0i64;
        let mut handled = 0u64;
        loop {
            self.check_cancel()?;
            let batch = self.store.attachments_to_fetch(self.account, folder_pk, since, max, 8)?;
            if batch.is_empty() {
                break;
            }
            for todo in &batch {
                self.check_cancel()?;
                self.pace("GetAttachment").await?;
                match self.fetch_one_attachment(todo, opts.max_attachment_bytes, opts.attachment_text_chars).await {
                    Ok(f) => {
                        report.attachments_fetched += 1;
                        report.attachments_bytes += f.bytes as u64;
                        if f.text_state == aiowa_store::TEXT_OK {
                            report.attachments_with_text += 1;
                        }
                        done += 1;
                    }
                    // По вложению поэлементны также слишком большой ответ и неожиданный ответ на запрос
                    // файла (например, не файловое вложение); сессия, вход, сеть и отказ по бюджету
                    // нагрузки (в каком бы виде транспорт его ни отдал) — нет.
                    Err(SyncError::Transport(e)) if e.is_item_failure() || matches!(e, TransportError::TooLarge { .. }) || (matches!(e, TransportError::Protocol { .. }) && !e.is_retryable() && e.over_budget().is_none()) => {
                        // Имя файла — в предупреждении для окна, в журнал только ключ (политика журналов).
                        warn!(folder = name, attachment_pk = todo.attachment_pk, error = %e, "вложение не скачано");
                        self.emit(SyncEvent::Warning { stage: SyncStage::Attachments, folder: Some(name.to_string()), message: format!("вложение «{}» не скачано: {e}", todo.name.as_deref().unwrap_or("?")) });
                        self.store.mark_attachment_failed(todo.attachment_pk, FETCH_FAILED)?;
                        report.attachments_failed += 1;
                    }
                    Err(e) => return Err(e),
                }
                handled += 1;
                self.emit(SyncEvent::Progress { stage: SyncStage::Attachments, folder: Some(name.to_string()), done: handled, total: Some(pending as u64) });
            }
            if done % 40 == 0 {
                info!(folder = name, done, pending, "вложения: прогресс");
            }
        }
        info!(folder = name, done, "вложения загружены");
        Ok(())
    }

    /// Одна порция фоновой очереди списков вложений (docs/attachment-lists.md): до `limit` писем
    /// с вложениями, у которых нет ни текста, ни списка, от новых к старым. С сервера приходит
    /// только список (`ItemFetchShape::AttachmentsOnly`); текст письма и `body_state` не трогаются.
    ///
    /// Положение прохода лежит в `sync_state`, поэтому после перезапуска очередь продолжает с того
    /// же места. Дойдя до конца, проход повторяется с начала, пока приносит новые списки (письма
    /// могли прийти, пока он шёл); проход без единого нового списка — конец работы. Письмо, по
    /// которому сервер отказал или вернул пустой список, остаётся без списка до следующего раза.
    /// Отказ по соединению (сеть, сессия, вход) приходит как `Err`, положение не меняется.
    pub async fn attachment_lists_step(&self, limit: usize) -> Result<AttachmentListsStep> {
        self.check_cancel()?;
        let state = |key: &str| self.store.get_state(self.account, key);
        let after = state(ATTACHMENT_LISTS_CURSOR_KEY)?.as_deref().and_then(AttachmentListCursor::decode);
        let pass_stored: u64 = state(ATTACHMENT_LISTS_PROGRESS_KEY)?.and_then(|v| v.trim().parse().ok()).unwrap_or(0);
        let queue = self.store.attachment_list_queue(self.account, after, limit.max(1))?;
        let Some(last) = queue.last().map(|t| t.at) else {
            // Конец прохода. Проход с самого начала ничего не нашёл или прошёл впустую — работа
            // закончена; иначе ещё один проход с начала.
            let finished = after.is_none() || pass_stored == 0;
            self.store.set_state(self.account, ATTACHMENT_LISTS_CURSOR_KEY, Some(""))?;
            self.store.set_state(self.account, ATTACHMENT_LISTS_PROGRESS_KEY, Some("0"))?;
            if finished {
                self.store.set_state(self.account, ATTACHMENT_LISTS_DONE_KEY, Some(&Timestamp::now().as_millisecond().to_string()))?;
            }
            return Ok(AttachmentListsStep { finished, ..AttachmentListsStep::default() });
        };
        let ids: Vec<ItemId> = queue.iter().map(|t| t.id.clone()).collect();
        let mut step = AttachmentListsStep { taken: ids.len(), reached: last.date, ..AttachmentListsStep::default() };
        let transport = self.transport.clone();
        let ids_for_call = ids.clone();
        let result = with_retry("GetItem", || {
            let t = transport.clone();
            let ids = ids_for_call.clone();
            async move { t.get_items(&ids, ItemFetchShape::AttachmentsOnly).await }
        })
        .await;
        match result {
            Ok(results) => {
                let mut lists = Vec::with_capacity(results.len());
                let mut gone = Vec::new();
                step.failed = ids.len().saturating_sub(results.len());
                for (id, r) in ids.iter().zip(results) {
                    match r {
                        ItemResult::Ok(m) if m.attachments.is_empty() => step.empty += 1,
                        ItemResult::Ok(m) => {
                            step.attachments += m.attachments.len();
                            lists.push((id.clone(), m.attachments));
                        }
                        ItemResult::Failed { code, .. } if code == "ErrorItemNotFound" => gone.push(id.clone()),
                        ItemResult::Failed { code, .. } => {
                            warn!(code, "списки вложений: сервер отказал по письму");
                            step.failed += 1;
                        }
                    }
                }
                step.stored = self.store.store_attachment_lists(self.account, &lists)?;
                if !gone.is_empty() {
                    step.gone = self.store.mark_items_deleted(self.account, &gone)?;
                }
            }
            // Отказ сервера по операции целиком — про эти письма, а не про соединение: порция
            // пропускается, иначе очередь встала бы на ней навсегда.
            Err(SyncError::Transport(e)) if e.is_item_failure() => {
                warn!(count = ids.len(), error = %e, "списки вложений: порция отвергнута целиком");
                step.failed = ids.len();
            }
            Err(e) => return Err(e),
        }
        self.store.set_state(self.account, ATTACHMENT_LISTS_CURSOR_KEY, Some(&last.encode()))?;
        if step.stored + step.gone > 0 {
            self.store.set_state(self.account, ATTACHMENT_LISTS_PROGRESS_KEY, Some(&(pass_stored + (step.stored + step.gone) as u64).to_string()))?;
        }
        Ok(step)
    }

    /// Тело одного письма по требованию (открытие в окне): зеркало `fetch_bodies` для одного
    /// идентификатора. Отказ сервера по письму записывается в базу и возвращается как итог;
    /// временные ошибки повторяются, а истёкшая сессия, отклонённый вход, сеть и исчерпанные
    /// повторы приходят как `Err` без записи в базу — вызывающий решает, сбрасывать ли транспорт.
    pub async fn fetch_body(&self, id: &ItemId, folder_pk: i64) -> Result<BodyFetchOutcome> {
        let transport = self.transport.clone();
        let ids = vec![id.clone()];
        let ids_for_call = ids.clone();
        let result = with_retry("GetItem", || {
            let t = transport.clone();
            let ids = ids_for_call.clone();
            async move { t.get_items(&ids, ItemFetchShape::WithUniqueBody).await }
        })
        .await;
        let results = match result {
            Ok(r) => r,
            Err(SyncError::Transport(e)) if e.is_item_failure() => {
                warn!(item = %id.id, error = %e, "тело по требованию: вызов отвергнут, помечено как ошибка");
                self.store.mark_body_failed(self.account, &ids)?;
                let (code, message) = match e {
                    TransportError::Server { code, message } => (code, message),
                    other => ("TransportError".to_string(), other.to_string()),
                };
                return Ok(BodyFetchOutcome::Failed { code, message });
            }
            Err(e) => return Err(e),
        };
        let Some(first) = results.into_iter().next() else {
            self.store.mark_body_failed(self.account, &ids)?;
            return Ok(BodyFetchOutcome::Failed { code: "EmptyResponse".into(), message: "сервер вернул пустой ответ".into() });
        };
        match first {
            ItemResult::Ok(m) => {
                self.store.store_full_messages(self.account, folder_pk, &[m])?;
                Ok(BodyFetchOutcome::Stored)
            }
            ItemResult::Failed { id, code, message } => {
                if code == "ErrorItemNotFound" {
                    self.store.mark_items_deleted(self.account, &[id])?;
                    Ok(BodyFetchOutcome::Gone)
                } else {
                    warn!(item = %id.id, code, message = %message, "тело по требованию не загружено");
                    self.store.mark_body_failed(self.account, &[id])?;
                    Ok(BodyFetchOutcome::Failed { code, message })
                }
            }
        }
    }

    /// Скачивает одно вложение, извлекает текст (в блокирующем потоке) и кладёт в кэш.
    /// Ошибка транспорта возвращается как есть: решение о пометке принимает вызывающий.
    /// Для картинок (`image/*`) извлечение сразу даёт `Unsupported`, то есть почти бесплатно.
    pub async fn fetch_one_attachment(&self, todo: &AttachmentTodo, max_bytes: u64, max_chars: usize) -> Result<FetchedAttachment> {
        let transport = self.transport.clone();
        let id = todo.server_id.clone();
        let content = with_retry("GetFileAttachment", || {
            let t = transport.clone();
            let id = id.clone();
            async move { t.get_attachment(&id, max_bytes).await }
        })
        .await?;
        let content_type = downloaded_type(content.content_type.as_deref(), todo.content_type.as_deref());
        let name = todo.name.clone().or(content.file_name.clone());
        let bytes = content.bytes;
        let (bytes, extraction) = tokio::task::spawn_blocking(move || {
            let e = aiowa_extract::extract_text(name.as_deref(), content_type.as_deref(), &bytes, max_chars);
            (bytes, e)
        })
        .await
        .map_err(|e| SyncError::Store(StoreError::Other(format!("извлечение текста прервано: {e}"))))?;
        let (text, text_state, text_chars) = match extraction {
            Extraction::Text(t) => {
                let n = t.chars().count();
                (AttachmentText::Extracted(t), aiowa_store::TEXT_OK, n)
            }
            Extraction::Unsupported => (AttachmentText::Unsupported, aiowa_store::TEXT_UNSUPPORTED, 0),
            Extraction::Failed(e) => (AttachmentText::Failed(e), aiowa_store::TEXT_FAILED, 0),
        };
        let content_type = downloaded_type(content.content_type.as_deref(), todo.content_type.as_deref());
        let path = self.store.save_attachment(todo, &bytes, content_type.as_deref(), text)?;
        Ok(FetchedAttachment { path, bytes: bytes.len(), text_chars, text_state })
    }
}

/// Тип скачанного вложения: из ответа сервера, но общий `application/octet-stream` не затирает
/// точный тип записи — так `GetFileAttachment` отдаёт и вложенное письмо, у которого в записи
/// `message/rfc822` (docs/obkatka.md п. 30).
fn downloaded_type(got: Option<&str>, known: Option<&str>) -> Option<String> {
    match (got, known) {
        (Some(g), Some(k)) if g.trim().eq_ignore_ascii_case("application/octet-stream") && !k.trim().is_empty() => Some(k.to_string()),
        (g, k) => g.or(k).map(String::from),
    }
}

/// Папки по выбору пользователя. Явный выбор — только почтовые папки (`Folder::is_mail`, как у
/// команды «Синхронизировать папку» в окне): письмами не синхронизируются контакты, календарь и
/// прочее. Иначе синхронизация писем по папке контактов (уведомление об изменении папки, `--folders
/// contacts`) забрала бы новые контакты в письма и сдвинула состояние папки.
/// Итог прохода `reread_letter_attachments`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reread {
    /// Сколько скачанных писем и календарей нашлось.
    pub checked: usize,
    /// У скольких из них появился текст.
    pub reread: usize,
    /// Знаков текста записано.
    pub chars: usize,
}

/// Письма и календари, скачанные до docs/obkatka.md п. 53, этап 4: текст файлов Outlook
/// (`.msg`), `winmail.dat`, подписанных писем и календарей `.ics` тогда не извлекался, а текст
/// письма `.eml` не включал текст его файлов. Один раз после обновления такие файлы кэша
/// читаются заново, и письма начинают находиться по тому, что в них лежит. `None` — проход уже
/// был. Сети не нужно; работа блокирующая.
pub fn reread_letter_attachments(store: &Store, account: AccountId, max_chars: usize) -> Result<Option<Reread>> {
    const DONE_KEY: &str = "letters_reread.v1";
    /// Больше этого письмо целиком в память не берётся.
    const MAX_BYTES: u64 = 64 * 1024 * 1024;
    if store.get_state(account, DONE_KEY)?.is_some() {
        return Ok(None);
    }
    let candidates = store.letter_like_attachments(account)?;
    let mut done = Reread { checked: candidates.len(), reread: 0, chars: 0 };
    for a in candidates {
        if std::fs::metadata(&a.path).map(|m| m.len()).unwrap_or(u64::MAX) > MAX_BYTES {
            continue;
        }
        let Ok(bytes) = std::fs::read(&a.path) else { continue };
        if let Extraction::Text(text) = aiowa_extract::extract_text(a.name.as_deref(), a.content_type.as_deref(), &bytes, max_chars)
            && !text.trim().is_empty()
        {
            store.set_attachment_text(a.attachment_pk, &text)?;
            done.reread += 1;
            done.chars += text.chars().count();
        }
    }
    store.set_state(account, DONE_KEY, Some("1"))?;
    Ok(Some(done))
}

fn plan_folders(store: &Store, account: AccountId, selection: &FolderSelection) -> Result<Vec<SyncFolder>> {
    let mail_pks = || -> Result<HashSet<i64>> { Ok(store.list_folders(account)?.into_iter().filter(|(_, f)| f.is_mail()).map(|(pk, _)| pk).collect()) };
    match selection {
        FolderSelection::AllMail => Ok(store.folders_for_sync(account)?),
        FolderSelection::Named(names) => {
            let mail = mail_pks()?;
            let mut out: Vec<SyncFolder> = Vec::new();
            for name in names {
                let f = store.resolve_folder(account, name)?.ok_or_else(|| SyncError::FolderNotFound(name.clone()))?;
                if !mail.contains(&f.folder_pk) {
                    return Err(SyncError::NotMailFolder(f.name));
                }
                if !out.iter().any(|x| x.folder_pk == f.folder_pk) {
                    out.push(f);
                }
            }
            Ok(out)
        }
        FolderSelection::Ids(pks) => {
            let mail = mail_pks()?;
            let mut out: Vec<SyncFolder> = Vec::new();
            for pk in pks {
                let f = store.folder_by_pk(account, *pk)?.ok_or_else(|| SyncError::FolderNotFound(format!("#{pk}")))?;
                if !mail.contains(&f.folder_pk) {
                    info!(folder_pk = pk, "папка не почтовая, письма в ней не синхронизируются");
                    continue;
                }
                if !out.iter().any(|x| x.folder_pk == f.folder_pk) {
                    out.push(f);
                }
            }
            Ok(out)
        }
    }
}

/// Повторы для временных ошибок: троттлинг, сеть, лимит сессий. Истечение сессии
/// транспорт обрабатывает сам (один повторный вход), сюда оно приходит уже как окончательное.
async fn with_retry<T, F, Fut>(op: &str, mut f: F) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = std::result::Result<T, TransportError>>,
{
    let mut attempt = 0u32;
    loop {
        match f().await {
            Ok(v) => return Ok(v),
            Err(e) if e.is_retryable() && attempt < 6 => {
                attempt += 1;
                let delay = match &e {
                    TransportError::Throttled { retry_after: Some(d) } => *d,
                    TransportError::SessionLimit => Duration::from_secs(60),
                    _ => Duration::from_secs(2u64.pow(attempt).min(60)),
                };
                warn!(op, attempt, delay_s = delay.as_secs_f32(), error = %e, "временная ошибка, повтор");
                tokio::time::sleep(delay).await;
            }
            Err(e) => return Err(e.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aiowa_core::Folder;

    /// Проход повторного чтения на копии настоящей базы (не в CI; запускать из терминала
    /// пользователя — файлы кэша вложений песочнице не видны):
    /// `cargo test -p aiowa-sync --lib live_reread_pass -- --ignored --nocapture`.
    /// `AIOWA_LIVE_DB` — копия копии базы в каталоге `live-copy/work`, `AIOWA_LIVE_HOST` и
    /// `AIOWA_LIVE_USER` — учётная запись. Печатаются только счётчики и время.
    #[test]
    #[ignore]
    fn live_reread_pass() {
        let var = |name: &str| std::env::var(name).ok().filter(|v| !v.trim().is_empty());
        let (Some(db), Some(host), Some(user)) = (var("AIOWA_LIVE_DB"), var("AIOWA_LIVE_HOST"), var("AIOWA_LIVE_USER")) else {
            eprintln!("нужны AIOWA_LIVE_DB, AIOWA_LIVE_HOST и AIOWA_LIVE_USER");
            return;
        };
        assert!(db.replace('\\', "/").contains("/live-copy/work/"), "только копия копии базы в каталоге live-copy/work");
        let store = Store::open(&db).unwrap();
        let account = store.resolve_account(&host, &user).unwrap();
        let started = std::time::Instant::now();
        let done = reread_letter_attachments(&store, account, aiowa_extract::DEFAULT_MAX_CHARS).unwrap();
        println!("проход: {done:?}, {} мс", started.elapsed().as_millis());
        let again = reread_letter_attachments(&store, account, aiowa_extract::DEFAULT_MAX_CHARS).unwrap();
        println!("второй проход: {again:?}");
        assert!(again.is_none(), "второй раз проход не делается");
    }

    #[test]
    fn explicit_selection_keeps_only_mail_folders() {
        let path = std::env::temp_dir().join(format!("aiowa-sync-plan-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let store = Store::open(&path).unwrap();
        let account = store.account("h", "l").unwrap();
        let folder = |id: &str, name: &str, dist: &str, class: &str| Folder {
            id: FolderId { id: id.into(), change_key: None },
            parent_id: None,
            display_name: name.into(),
            distinguished: Some(dist.into()),
            folder_class: Some(class.into()),
            total_count: 1,
            unread_count: 0,
            child_folder_count: 0,
        };
        store.upsert_folders(account, &[folder("F-I", "Входящие", "inbox", "IPF.Note"), folder("F-C", "Контакты", "contacts", "IPF.Contact"), folder("F-K", "Календарь", "calendar", "IPF.Appointment")]).unwrap();
        let pk = |id: &str| store.folder_pk(account, id).unwrap().unwrap();
        let names = |v: Vec<SyncFolder>| v.into_iter().map(|f| f.name).collect::<Vec<_>>();

        // Уведомление об изменении папки контактов: письмами она не синхронизируется, прогон не падает.
        let got = plan_folders(&store, account, &FolderSelection::Ids(vec![pk("F-C"), pk("F-I"), pk("F-K")])).unwrap();
        assert_eq!(names(got), ["Входящие"]);
        assert!(plan_folders(&store, account, &FolderSelection::Ids(vec![pk("F-C")])).unwrap().is_empty());

        assert_eq!(names(plan_folders(&store, account, &FolderSelection::Named(vec!["inbox".into()])).unwrap()), ["Входящие"]);
        let r = plan_folders(&store, account, &FolderSelection::Named(vec!["inbox".into(), "contacts".into()]));
        assert!(matches!(r, Err(SyncError::NotMailFolder(ref n)) if n == "Контакты"), "{r:?}");
        assert!(matches!(plan_folders(&store, account, &FolderSelection::Ids(vec![9999])), Err(SyncError::FolderNotFound(_))));
        assert_eq!(names(plan_folders(&store, account, &FolderSelection::AllMail).unwrap()), ["Входящие"]);
        drop(store);
        let _ = std::fs::remove_file(&path);
    }
}
