//! Раздел «Люди» → «Организация»: загрузка людей адресного списка и их фото.
//!
//! Работа идёт шагами (`OrgSync::step`): один шаг — один небольшой кусок, после которого
//! вызывающий делает паузу (`pause_after`). Что делает шаг, решает состояние базы `org.db`:
//!
//! 1. перечень адресных списков устарел или его нет — спросить сервер (`GetPeopleFilters`);
//! 2. выбранный список не пройден или пройден давно — взять очередную страницу его людей
//!    (`FindPeople` без строки поиска), в конце прохода убрать выбывших;
//! 3. у других списков неизвестно число записей — спросить его у нескольких (страница из одной
//!    записи): по нему пользователь выбирает, какой список считать организацией;
//! 4. есть люди, чьё фото не спрашивали или спрашивали давно, — спросить фото у нескольких
//!    (`GetUserPhoto` в самом большом размере: сервер отдаёт фото не крупнее загруженного);
//! 5. каталог на диске отстал — переписать `catalog.json`;
//! 6. иначе делать нечего.
//!
//! Положение хранит база, поэтому после перезапуска работа продолжается с того же места. Сам
//! модуль пауз не делает и на сервер не входит: это дело очереди окна или консольной команды.
//! Люди — персональные данные: в журнал идут только счётчики.

use crate::{Result, SyncError};
use aiowa_store::org::{keys, ListPage, OrgList, OrgPerson, OrgStore, PhotoDue, PhotoFile, PhotoState};
use aiowa_store::StoreError;
use aiowa_transport::{async_trait, image_kind, image_size, AddressList, MailTransport, PeoplePage, TransportError, PHOTO_SIDES};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tracing::{debug, info, warn};

/// Человек на странице списка. Сервер отдаёт и больше, но страница должна успевать за секунду.
pub const PAGE: usize = 200;
/// Фото в одном шаге.
pub const PHOTO_PORTION: usize = 20;
/// Списков в одном шаге, у которых спрашивается число записей.
pub const TOTALS_PORTION: usize = 12;
/// Сторона, в которой спрашивается фото: самая большая. Фото меньшего размера сервер отдаёт как
/// есть (снято 20.12.2026: на запрос 648 приходят 648, 360 и 240 пикселей — у кого какое).
pub const PHOTO_SIDE: u32 = PHOTO_SIDES[0];
/// Длинная сторона уменьшенной копии для списка.
pub const THUMB_SIDE: u32 = 96;
/// Фото не больше этого идёт в список как есть, без уменьшения.
const THUMB_AS_IS_BYTES: usize = 6 * 1024;
/// Фото не больше этого идёт в список как есть, когда уменьшить его нечем или не вышло: лучше
/// тяжёлая картинка в списке, чем инициалы у человека с фото.
const THUMB_FALLBACK_BYTES: usize = 64 * 1024;

const DAY_MS: i64 = 24 * 3600 * 1000;
/// Как часто перечитывать перечень адресных списков.
pub const LISTS_TTL_MS: i64 = 7 * DAY_MS;
/// Как часто проходить выбранный список заново: за это время приходят и уходят люди.
pub const REPASS_MS: i64 = 7 * DAY_MS;
/// Как часто перечитывать фото, которое есть: его могли сменить.
pub const PHOTO_PRESENT_TTL_MS: i64 = 30 * DAY_MS;
/// Как часто спрашивать снова тех, у кого фото не было: новым сотрудникам его добавляют позже.
pub const PHOTO_ABSENT_TTL_MS: i64 = 7 * DAY_MS;
/// Через сколько повторить запрос, на который сервер не ответил.
pub const PHOTO_RETRY_MS: i64 = DAY_MS;
/// Проход, который принёс меньше половины прежнего состава, выбывших не убирает: скорее сервер
/// оборвал выдачу, чем половина организации уволилась. Маленьких списков правило не касается.
const PRUNE_GUARD_MIN: i64 = 20;
/// Столько записей в одном списке не бывает: проход дальше не идёт.
const MAX_LIST: i64 = 200_000;

/// Пауза после шага, который обращался к серверу и шёл `worked`: втрое дольше самого шага, от
/// трёх секунд до минуты — как у очереди списков вложений (`attachment_lists_pause`): учётная
/// запись делит бюджет нагрузки сервера со всеми своими программами.
pub fn pause_after(worked: Duration) -> Duration {
    crate::attachment_lists_pause(worked)
}

/// Уменьшение картинки для списка: JPEG со стороной не больше `THUMB_SIDE` или `None`, если
/// уменьшить нечем. Вызывается в блокирующем потоке.
pub type ThumbFn = Arc<dyn Fn(&[u8]) -> Option<Vec<u8>> + Send + Sync>;

/// Откуда берутся люди организации: три запроса транспорта. Отдельная черта — чтобы проверять
/// загрузку на маленьком фейке, а не на всём `MailTransport`.
#[async_trait]
pub trait OrgSource: Send + Sync {
    async fn address_lists(&self) -> aiowa_transport::Result<Vec<AddressList>>;
    async fn address_list_page(&self, list_id: &str, offset: usize, max: usize) -> aiowa_transport::Result<PeoplePage>;
    async fn user_photo(&self, email: &str, side: u32) -> aiowa_transport::Result<Option<Vec<u8>>>;
    /// Сколько транспорт просит подождать фоновую работу (`MailTransport::load_pause`).
    fn load_pause(&self) -> Duration {
        Duration::ZERO
    }
}

struct FromTransport(Arc<dyn MailTransport>);

#[async_trait]
impl OrgSource for FromTransport {
    async fn address_lists(&self) -> aiowa_transport::Result<Vec<AddressList>> {
        self.0.address_lists().await
    }
    async fn address_list_page(&self, list_id: &str, offset: usize, max: usize) -> aiowa_transport::Result<PeoplePage> {
        self.0.address_list_page(list_id, offset, max).await
    }
    async fn user_photo(&self, email: &str, side: u32) -> aiowa_transport::Result<Option<Vec<u8>>> {
        self.0.user_photo(email, side).await
    }
    fn load_pause(&self) -> Duration {
        self.0.load_pause()
    }
}

/// Что сделал шаг.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OrgStep {
    /// Перечень адресных списков обновлён.
    Lists { lists: usize },
    /// Страница людей списка.
    People {
        /// Записей в ответе сервера.
        taken: usize,
        /// Сколько человек списка теперь в базе.
        loaded: i64,
        /// Сколько записей в списке по словам сервера.
        total: Option<i64>,
        /// Проход закончен.
        finished: bool,
        /// Сколько человек выбыло из списка (в конце прохода).
        left: usize,
    },
    /// У нескольких списков спрошено число записей.
    Totals { asked: usize },
    /// Порция фото.
    Photos {
        asked: usize,
        /// Фото записано файлом.
        stored: usize,
        /// Сервер ответил, что фото нет.
        absent: usize,
        /// Сервер не ответил по человеку: повтор позже.
        failed: usize,
    },
    /// Файл каталога переписан.
    Catalog { people: usize, with_photo: usize },
    /// Делать нечего.
    Idle,
}

impl OrgStep {
    /// Шаг обращался к серверу: после него нужна пауза ради бюджета нагрузки.
    pub fn used_server(&self) -> bool {
        matches!(self, Self::Lists { .. } | Self::People { .. } | Self::Totals { .. } | Self::Photos { .. })
    }
}

/// Список, с которого начинать, пока пользователь не выбрал свой: «Все пользователи», иначе
/// глобальный список адресов, иначе первый.
pub fn default_list(lists: &[OrgList]) -> Option<&OrgList> {
    lists.iter().find(|l| l.priority == AddressList::ALL_USERS).or_else(|| lists.iter().find(|l| l.priority == AddressList::GLOBAL)).or(lists.first())
}

/// Имя файла фото человека: номер записи и расширение по виду картинки.
pub fn photo_file_name(pk: i64, bytes: &[u8]) -> String {
    let ext = match image_kind(bytes) {
        Some("png") => "png",
        Some("bmp") => "bmp",
        _ => "jpg",
    };
    format!("{pk:06}.{ext}")
}

/// Записать файл целиком: сначала рядом под временным именем, потом переименовать — читатель
/// (другая программа) не увидит половину файла.
fn write_whole(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)
}

fn io_error(e: std::io::Error) -> SyncError {
    SyncError::Store(StoreError::Io(e))
}

/// Строка JSON в кавычках.
fn json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn json_opt(s: Option<&str>) -> String {
    s.map(json_str).unwrap_or_else(|| "null".into())
}

/// Текст `catalog.json`: люди списка в его порядке. Фото — путь к файлу относительно папки
/// каталога, `null` — фото нет или оно ещё не загружено.
pub fn catalog_json(list_name: &str, made_at: &str, people: &[OrgPerson]) -> String {
    let mut out = String::new();
    out.push_str(&format!("{{\n  \"version\": 1,\n  \"made_at\": {},\n  \"list\": {},\n  \"people\": [", json_str(made_at), json_str(list_name)));
    for (i, p) in people.iter().enumerate() {
        let photo = p.photo_file.as_deref().filter(|_| p.photo == PhotoState::Present).map(|f| format!("photos/{f}"));
        let num = |n: Option<i64>| n.filter(|_| photo.is_some()).map(|n| n.to_string()).unwrap_or_else(|| "null".into());
        out.push_str(if i == 0 { "\n" } else { ",\n" });
        out.push_str(&format!(
            "    {{ \"id\": {}, \"name\": {}, \"title\": {}, \"department\": {}, \"company\": {}, \"office\": {}, \"email\": {}, \"photo\": {}, \"photo_width\": {}, \"photo_height\": {} }}",
            p.pk,
            json_opt(p.name.as_deref()),
            json_opt(p.title.as_deref()),
            json_opt(p.department.as_deref()),
            json_opt(p.company.as_deref()),
            json_opt(p.office.as_deref()),
            json_str(&p.email),
            json_opt(photo.as_deref()),
            num(p.photo_width),
            num(p.photo_height),
        ));
    }
    out.push_str(if people.is_empty() { "]\n}\n" } else { "\n  ]\n}\n" });
    out
}

/// Загрузка людей организации: транспорт → база `org.db` и папка фото.
pub struct OrgSync {
    source: Arc<dyn OrgSource>,
    store: Arc<OrgStore>,
    thumb: Option<ThumbFn>,
    page: usize,
}

impl OrgSync {
    pub fn new(transport: Arc<dyn MailTransport>, store: Arc<OrgStore>) -> Self {
        Self::with_source(Arc::new(FromTransport(transport)), store)
    }

    pub fn with_source(source: Arc<dyn OrgSource>, store: Arc<OrgStore>) -> Self {
        Self { source, store, thumb: None, page: PAGE }
    }

    /// Чем уменьшать фото для списка. Без этого в список идут сами фото (до 64 КБ каждое).
    pub fn with_thumbs(mut self, thumb: ThumbFn) -> Self {
        self.thumb = Some(thumb);
        self
    }

    /// Размер страницы списка (по умолчанию `PAGE`).
    pub fn with_page_size(mut self, page: usize) -> Self {
        self.page = page.max(1);
        self
    }

    /// Сколько транспорт просит подождать фоновую работу прямо сейчас.
    pub fn load_pause(&self) -> Duration {
        self.source.load_pause()
    }

    /// Выбранный список: тот, что выбрал пользователь, а если его нет среди списков сервера —
    /// список по умолчанию (`default_list`), и выбор запоминается.
    pub fn current_list(&self) -> Result<Option<OrgList>> {
        current_list(&self.store)
    }

    /// Один шаг работы (см. описание модуля). `now_ms` — текущее время.
    pub async fn step(&self, now_ms: i64) -> Result<OrgStep> {
        let lists_at = self.store.state_number(keys::LISTS_AT)?;
        if lists_at.is_none_or(|at| now_ms.saturating_sub(at) > LISTS_TTL_MS) {
            return self.lists_step(now_ms).await;
        }
        let Some(list) = self.current_list()? else { return Ok(OrgStep::Idle) };
        if list.next_offset.is_some() || list.listed_at.is_none_or(|at| now_ms.saturating_sub(at) > REPASS_MS) {
            return self.people_step(&list, now_ms).await;
        }
        let unknown = self.store.lists_without_total(TOTALS_PORTION)?;
        if !unknown.is_empty() {
            return self.totals_step(unknown).await;
        }
        let due = PhotoDue { present_before: now_ms - PHOTO_PRESENT_TTL_MS, absent_before: now_ms - PHOTO_ABSENT_TTL_MS, failed_before: now_ms - PHOTO_RETRY_MS };
        let queue = self.store.photo_queue(&list.id, PHOTO_PORTION, &due)?;
        if !queue.is_empty() {
            return self.photos_step(queue, now_ms).await;
        }
        if self.store.get_state(keys::CATALOG_DIRTY)?.as_deref() == Some("1") {
            return self.write_catalog(&list, now_ms).await;
        }
        Ok(OrgStep::Idle)
    }

    async fn lists_step(&self, now_ms: i64) -> Result<OrgStep> {
        let lists = self.source.address_lists().await?;
        if lists.is_empty() && !self.store.lists()?.is_empty() {
            // Пустой ответ при непустой базе — скорее сбой, чем исчезновение всех списков:
            // прежние остаются, вопрос повторится в свой срок.
            warn!("организация: сервер не назвал ни одного адресного списка, прежние оставлены");
            self.store.set_state(keys::LISTS_AT, Some(&now_ms.to_string()))?;
            return Ok(OrgStep::Lists { lists: 0 });
        }
        let rows: Vec<(String, String, i64)> = lists.into_iter().map(|l| (l.id, l.name, l.priority)).collect();
        let orphans = self.store.replace_lists(&rows, now_ms)?;
        self.remove_photos(orphans).await;
        info!(lists = rows.len(), "организация: перечень адресных списков обновлён");
        Ok(OrgStep::Lists { lists: rows.len() })
    }

    async fn people_step(&self, list: &OrgList, now_ms: i64) -> Result<OrgStep> {
        let (pass, offset) = match list.next_offset {
            Some(offset) => (list.pass, offset),
            None => (self.store.begin_pass(&list.id)?, 0),
        };
        let page = self.source.address_list_page(&list.id, offset as usize, self.page).await?;
        let total = page.total.map(|t| t as i64);
        let fresh = self.store.store_page(&list.id, pass, &ListPage { offset, people: &page.people, entries: page.entries, total }, now_ms)?;
        let next = offset + page.entries as i64;
        // Страница с людьми, из которых ни одного нового для прохода: сервер отдаёт пройденное
        // (не принял смещение) — дальше идти некуда.
        let repeated = fresh == 0 && page.people.iter().any(|p| p.email_key().is_some());
        if repeated {
            warn!(offset, entries = page.entries, "организация: сервер повторил уже пройденную страницу списка, проход закончен");
        }
        let finished = page.entries == 0 || repeated || total.is_some_and(|t| next >= t) || next >= MAX_LIST;
        let seen = self.store.pass_seen(&list.id, pass)?;
        if !finished {
            debug!(offset, entries = page.entries, seen, ?total, "организация: страница списка");
            return Ok(OrgStep::People { taken: page.entries, loaded: list.loaded.max(seen), total, finished: false, left: 0 });
        }
        if list.loaded >= PRUNE_GUARD_MIN && seen * 2 < list.loaded {
            warn!(seen, before = list.loaded, "организация: проход принёс меньше половины прежнего состава списка, выбывшие не убраны");
            self.store.abandon_pass(&list.id, now_ms)?;
            return Ok(OrgStep::People { taken: page.entries, loaded: list.loaded.max(seen), total, finished: true, left: 0 });
        }
        let end = self.store.finish_pass(&list.id, pass, now_ms)?;
        self.remove_photos(end.orphan_files).await;
        info!(people = end.members, left = end.left, ?total, "организация: список пройден");
        Ok(OrgStep::People { taken: page.entries, loaded: end.members, total, finished: true, left: end.left })
    }

    /// Число записей в списках `lists`: страница из одной записи, сервер называет общее число.
    async fn totals_step(&self, lists: Vec<String>) -> Result<OrgStep> {
        let asked = lists.len();
        for id in lists {
            let total = match self.source.address_list_page(&id, 0, 1).await {
                // Число не названо: у пустого списка это ноль, у непустого — неизвестно.
                Ok(page) => page.total.map(|t| t as i64).or((page.entries == 0).then_some(0)),
                // Отказ по самому списку: числа не будет, спрашивать снова незачем.
                Err(TransportError::Server { code, .. }) => {
                    debug!(code, "организация: сервер не назвал число записей списка");
                    None
                }
                Err(TransportError::Protocol { status, .. }) if status != 0 => {
                    debug!(status, "организация: сервер не назвал число записей списка");
                    None
                }
                Err(e) => return Err(e.into()),
            };
            self.store.set_list_total(&id, total)?;
        }
        debug!(asked, "организация: число записей в списках");
        Ok(OrgStep::Totals { asked })
    }

    async fn photos_step(&self, queue: Vec<(i64, String)>, now_ms: i64) -> Result<OrgStep> {
        let (mut stored, mut absent, mut failed) = (0, 0, 0);
        let asked = queue.len();
        for (pk, email) in queue {
            match self.source.user_photo(&email, PHOTO_SIDE).await {
                Ok(Some(bytes)) => match self.keep_photo(pk, bytes, now_ms).await {
                    Ok(()) => stored += 1,
                    Err(e) => {
                        warn!(error = %e, "организация: фото не записано");
                        self.store.photo_failed(pk, now_ms)?;
                        failed += 1;
                    }
                },
                Ok(None) => {
                    let old = self.store.set_photo(pk, None, now_ms)?;
                    self.remove_photos(old.into_iter().collect()).await;
                    absent += 1;
                }
                // Отказ по самому запросу — по этому человеку; повтор через день.
                Err(TransportError::Protocol { status, .. }) if status != 0 => {
                    debug!(status, "организация: сервер не отдал фото человека");
                    self.store.photo_failed(pk, now_ms)?;
                    failed += 1;
                }
                // Сеть, сессия, бюджет нагрузки: дело не в человеке — шаг прерывается, спрошенные
                // уже записаны, остальные остаются в очереди.
                Err(e) => {
                    debug!(stored, absent, failed, "организация: порция фото прервана");
                    return Err(e.into());
                }
            }
        }
        debug!(asked, stored, absent, failed, "организация: порция фото");
        Ok(OrgStep::Photos { asked, stored, absent, failed })
    }

    /// Фото — файлом в папку, сведения и уменьшенная копия — в базу.
    async fn keep_photo(&self, pk: i64, bytes: Vec<u8>, now_ms: i64) -> Result<()> {
        let Some((width, height)) = image_size(&bytes) else {
            return Err(SyncError::Store(StoreError::Other(format!("у картинки не читается размер, {} байт", bytes.len()))));
        };
        let dir = self.store.photos_dir();
        let file = photo_file_name(pk, &bytes);
        let (path, thumb_fn) = (dir.join(&file), self.thumb.clone());
        let size = bytes.len();
        let thumb = tokio::task::spawn_blocking(move || -> std::io::Result<Option<Vec<u8>>> {
            std::fs::create_dir_all(&dir)?;
            write_whole(&path, &bytes)?;
            let small = if bytes.len() <= THUMB_AS_IS_BYTES { None } else { thumb_fn.and_then(|f| f(&bytes)) };
            Ok(small.or_else(|| (bytes.len() <= THUMB_FALLBACK_BYTES).then_some(bytes)))
        })
        .await
        .map_err(|e| io_error(std::io::Error::other(e)))?
        .map_err(io_error)?;
        let old = self.store.set_photo(pk, Some(&PhotoFile { file: &file, width, height, bytes: size, thumb: thumb.as_deref() }), now_ms)?;
        self.remove_photos(old.into_iter().collect()).await;
        Ok(())
    }

    /// Убрать файлы фото из папки; не убралось — не беда, запись о них уже удалена.
    async fn remove_photos(&self, files: Vec<String>) {
        if files.is_empty() {
            return;
        }
        let dir = self.store.photos_dir();
        let _ = tokio::task::spawn_blocking(move || {
            for f in files {
                // Имя из базы — только имя файла: путь наружу папки не собрать.
                if Path::new(&f).file_name().is_some_and(|n| n == f.as_str()) {
                    let _ = std::fs::remove_file(dir.join(&f));
                }
            }
        })
        .await;
    }

    async fn write_catalog(&self, list: &OrgList, now_ms: i64) -> Result<OrgStep> {
        let people = self.store.people(&list.id, "", false, 0, MAX_LIST as usize)?;
        let with_photo = people.iter().filter(|p| p.photo == PhotoState::Present).count();
        let made_at = jiff::Timestamp::from_millisecond(now_ms).map(|t| t.to_string()).unwrap_or_default();
        let text = catalog_json(&list.name, &made_at, &people);
        let (dir, path) = (self.store.dir().to_path_buf(), self.store.catalog_path());
        tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            std::fs::create_dir_all(&dir)?;
            write_whole(&path, text.as_bytes())
        })
        .await
        .map_err(|e| io_error(std::io::Error::other(e)))?
        .map_err(io_error)?;
        self.store.set_state(keys::CATALOG_DIRTY, None)?;
        self.store.set_state(keys::CATALOG_AT, Some(&now_ms.to_string()))?;
        info!(people = people.len(), with_photo, "организация: каталог записан");
        Ok(OrgStep::Catalog { people: people.len(), with_photo })
    }
}

/// Выбранный список базы `store` (см. `OrgSync::current_list`).
pub fn current_list(store: &OrgStore) -> Result<Option<OrgList>> {
    let lists = store.lists()?;
    let chosen = store.get_state(keys::LIST)?;
    if let Some(l) = chosen.as_deref().and_then(|id| lists.iter().find(|l| l.id == id)) {
        return Ok(Some(l.clone()));
    }
    let Some(l) = default_list(&lists) else { return Ok(None) };
    store.set_state(keys::LIST, Some(&l.id))?;
    Ok(Some(l.clone()))
}

/// Выбрать список `list_id`: дальше загружается и показывается он. Каталог на диске помечается
/// отставшим — его перепишет ближайший шаг. `false` — такого списка в базе нет.
pub fn choose_list(store: &OrgStore, list_id: &str) -> Result<bool> {
    if store.list(list_id)?.is_none() {
        return Ok(false);
    }
    store.set_state(keys::LIST, Some(list_id))?;
    store.set_state(keys::CATALOG_DIRTY, Some("1"))?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use aiowa_core::{DirectoryPerson, PersonKind};
    use std::collections::HashMap;
    use std::sync::Mutex;

    /// JPEG из одного кадра с размером `w`×`h` и хвостом до `len` байт: заголовка хватает, чтобы
    /// прочитать размер.
    fn jpeg(w: u16, h: u16, len: usize) -> Vec<u8> {
        let mut v = vec![0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x11, 0x08];
        v.extend_from_slice(&h.to_be_bytes());
        v.extend_from_slice(&w.to_be_bytes());
        v.resize(len.max(v.len()), 0);
        v
    }

    enum Photo {
        Picture(Vec<u8>),
        /// Сервер отвечает на запрос этого фото ошибкой HTTP.
        Refused(u16),
        /// Сервер отказывает по бюджету нагрузки.
        OverBudget,
    }

    /// Сервер с двумя адресными списками; людей и фото задаёт тест.
    #[derive(Default)]
    struct Fake {
        people: Mutex<HashMap<String, Vec<DirectoryPerson>>>,
        photos: Mutex<HashMap<String, Photo>>,
        /// Не называть общее число записей списка.
        no_total: Mutex<bool>,
        /// Отдавать первую страницу при любом смещении.
        ignore_offset: Mutex<bool>,
        calls: Mutex<Vec<String>>,
    }

    impl Fake {
        fn set_people(&self, list: &str, emails: &[&str]) {
            let people = emails.iter().map(|e| DirectoryPerson { display_name: Some(format!("Человек {e}")), email: Some(format!("{e}@northwind.example")), kind: PersonKind::Mailbox, title: Some("Инженер".into()), ..Default::default() }).collect();
            self.people.lock().unwrap().insert(list.into(), people);
        }
        fn set_photo(&self, email: &str, photo: Photo) {
            self.photos.lock().unwrap().insert(format!("{email}@northwind.example"), photo);
        }
        fn calls(&self, prefix: &str) -> Vec<String> {
            self.calls.lock().unwrap().iter().filter(|c| c.starts_with(prefix)).cloned().collect()
        }
    }

    #[async_trait]
    impl OrgSource for Fake {
        async fn address_lists(&self) -> aiowa_transport::Result<Vec<AddressList>> {
            self.calls.lock().unwrap().push("lists".into());
            Ok(vec![AddressList { id: "gal".into(), name: "Глобальный список".into(), priority: AddressList::GLOBAL }, AddressList { id: "users".into(), name: "Все пользователи".into(), priority: AddressList::ALL_USERS }])
        }
        async fn address_list_page(&self, list_id: &str, offset: usize, max: usize) -> aiowa_transport::Result<PeoplePage> {
            // Страница из одной записи — вопрос о числе записей списка.
            self.calls.lock().unwrap().push(if max == 1 { format!("count:{list_id}") } else { format!("page:{list_id}:{offset}") });
            let all = self.people.lock().unwrap().get(list_id).cloned().unwrap_or_default();
            let from = if *self.ignore_offset.lock().unwrap() { 0 } else { offset.min(all.len()) };
            let people: Vec<DirectoryPerson> = all[from..].iter().take(max).cloned().collect();
            Ok(PeoplePage { entries: people.len(), people, total: (!*self.no_total.lock().unwrap()).then_some(all.len()) })
        }
        async fn user_photo(&self, email: &str, side: u32) -> aiowa_transport::Result<Option<Vec<u8>>> {
            self.calls.lock().unwrap().push(format!("photo:{email}:{side}"));
            match self.photos.lock().unwrap().get(email) {
                Some(Photo::Picture(bytes)) => Ok(Some(bytes.clone())),
                Some(Photo::Refused(status)) => Err(TransportError::Protocol { op: "GetUserPhoto".into(), status: *status, raw: String::new() }),
                Some(Photo::OverBudget) => Err(TransportError::OverBudget { retry_after: Duration::from_secs(300) }),
                None => Ok(None),
            }
        }
    }

    struct Bench {
        fake: Arc<Fake>,
        store: Arc<OrgStore>,
        sync: OrgSync,
        dir: PathBuf,
    }

    impl Drop for Bench {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn bench_with(tag: &str, page: usize, thumb: Option<ThumbFn>) -> Bench {
        let dir = std::env::temp_dir().join(format!("aiowa-org-sync-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let fake = Arc::new(Fake::default());
        let store = Arc::new(OrgStore::open_in_memory(dir.join("org")).unwrap());
        let mut sync = OrgSync::with_source(fake.clone(), store.clone()).with_page_size(page);
        if let Some(thumb) = thumb {
            sync = sync.with_thumbs(thumb);
        }
        Bench { fake, store, sync, dir }
    }

    fn bench(tag: &str, page: usize) -> Bench {
        bench_with(tag, page, None)
    }

    /// Шаги до простоя; возвращает их по порядку (без последнего `Idle`).
    async fn run(b: &Bench, now_ms: i64) -> Vec<OrgStep> {
        let mut steps = Vec::new();
        for _ in 0..200 {
            match b.sync.step(now_ms).await.unwrap() {
                OrgStep::Idle => return steps,
                s => steps.push(s),
            }
        }
        panic!("загрузка не дошла до простоя за 200 шагов");
    }

    #[tokio::test]
    async fn loads_lists_people_photos_and_writes_the_catalog() {
        let thumbs = Arc::new(Mutex::new(0usize));
        let seen = thumbs.clone();
        let b = bench_with(
            "full",
            2,
            Some(Arc::new(move |bytes: &[u8]| {
                *seen.lock().unwrap() += 1;
                Some(bytes[..10].to_vec())
            })),
        );
        b.fake.set_people("users", &["a", "b", "c", "d", "e"]);
        b.fake.set_photo("a", Photo::Picture(jpeg(648, 648, 40_000)));
        b.fake.set_photo("c", Photo::Picture(jpeg(96, 96, 2_000)));
        b.fake.set_photo("d", Photo::Refused(500));

        let steps = run(&b, 1_000).await;
        assert_eq!(
            steps,
            [
                OrgStep::Lists { lists: 2 },
                OrgStep::People { taken: 2, loaded: 2, total: Some(5), finished: false, left: 0 },
                OrgStep::People { taken: 2, loaded: 4, total: Some(5), finished: false, left: 0 },
                OrgStep::People { taken: 1, loaded: 5, total: Some(5), finished: true, left: 0 },
                OrgStep::Totals { asked: 1 },
                OrgStep::Photos { asked: 5, stored: 2, absent: 2, failed: 1 },
                OrgStep::Catalog { people: 5, with_photo: 2 },
            ]
        );
        // Список выбран сам: «Все пользователи», а не глобальный. Страницы шли по смещению.
        assert_eq!(b.fake.calls("page:"), ["page:users:0", "page:users:2", "page:users:4"]);
        // У второго списка спрошено только число записей: он пуст.
        assert_eq!(b.fake.calls("count:"), ["count:gal"]);
        let totals: Vec<(String, Option<i64>)> = b.store.lists().unwrap().into_iter().map(|l| (l.id, l.total)).collect();
        assert_eq!(totals, [("gal".to_string(), Some(0)), ("users".to_string(), Some(5))]);
        // Фото спрашивается в самом большом размере.
        assert!(b.fake.calls("photo:").iter().all(|c| c.ends_with(":648")));

        let a = b.store.person("a@northwind.example").unwrap().unwrap();
        assert_eq!((a.photo, a.photo_file.as_deref(), a.photo_width, a.photo_bytes, a.has_thumb), (PhotoState::Present, Some("000001.jpg"), Some(648), Some(40_000), true));
        assert_eq!(std::fs::read(b.store.photos_dir().join("000001.jpg")).unwrap().len(), 40_000);
        // Крупное фото уменьшено, маленькое пошло в список как есть.
        assert_eq!(*thumbs.lock().unwrap(), 1);
        let small = b.store.thumbs(&["c@northwind.example".into()]).unwrap();
        assert_eq!(small[0].1.len(), 2_000);
        assert_eq!(b.store.person("b@northwind.example").unwrap().unwrap().photo, PhotoState::Absent);
        assert_eq!(b.store.person("d@northwind.example").unwrap().unwrap().photo, PhotoState::Unknown);

        let catalog = std::fs::read_to_string(b.store.catalog_path()).unwrap();
        assert!(catalog.contains("\"list\": \"Все пользователи\""));
        assert!(catalog.contains("\"email\": \"a@northwind.example\", \"photo\": \"photos/000001.jpg\", \"photo_width\": 648"));
        assert!(catalog.contains("\"email\": \"b@northwind.example\", \"photo\": null"));
        assert_eq!(std::fs::read_dir(b.store.dir()).unwrap().count(), 2, "в папке каталога только photos и catalog.json");

        // Всё свежо: следующий шаг ничего не просит у сервера.
        let calls = b.fake.calls("").len();
        assert_eq!(b.sync.step(2_000).await.unwrap(), OrgStep::Idle);
        assert_eq!(b.fake.calls("").len(), calls);
    }

    #[tokio::test]
    async fn the_failed_photo_is_retried_in_a_day() {
        let b = bench("retry", 50);
        b.fake.set_people("users", &["a", "b"]);
        b.fake.set_photo("a", Photo::Refused(500));
        run(&b, 0).await;
        assert_eq!(b.fake.calls("photo:").len(), 2);

        // Через полдня никого спрашивать не пора.
        assert_eq!(b.sync.step(DAY_MS / 2).await.unwrap(), OrgStep::Idle);
        // Через день с небольшим — только того, на чей запрос сервер не ответил.
        b.fake.set_photo("a", Photo::Picture(jpeg(240, 240, 9_000)));
        assert_eq!(b.sync.step(DAY_MS + 1_000).await.unwrap(), OrgStep::Photos { asked: 1, stored: 1, absent: 0, failed: 0 });
        assert_eq!(b.fake.calls("photo:a@").len(), 2);
        assert_eq!(b.fake.calls("photo:b@").len(), 1);
        // Уменьшать фото здесь нечем: в список оно идёт как есть.
        assert_eq!(b.store.thumbs(&["a@northwind.example".into()]).unwrap()[0].1.len(), 9_000);
        assert_eq!(b.sync.step(DAY_MS + 2_000).await.unwrap(), OrgStep::Catalog { people: 2, with_photo: 1 });
    }

    #[tokio::test]
    async fn a_weekly_pass_removes_those_who_left_with_their_photos() {
        let b = bench("repass", 50);
        b.fake.set_people("users", &["a", "b", "c"]);
        b.fake.set_photo("b", Photo::Picture(jpeg(360, 360, 16_000)));
        run(&b, 0).await;
        let file = b.store.photos_dir().join("000002.jpg");
        assert!(file.exists());

        // Через неделю «b» в списке нет, появился «z».
        b.fake.set_people("users", &["a", "c", "z"]);
        let steps = run(&b, REPASS_MS + 1_000).await;
        assert_eq!(steps[0], OrgStep::Lists { lists: 2 });
        assert_eq!(steps[1], OrgStep::People { taken: 3, loaded: 3, total: Some(3), finished: true, left: 1 });
        assert!(b.store.person("b@northwind.example").unwrap().is_none());
        assert!(!file.exists(), "файл фото выбывшего убран");
        // Перечень списков пришёл заново — число записей у остальных спрошено снова.
        assert_eq!(steps[2], OrgStep::Totals { asked: 1 });
        // Спрошены новенький и те, у кого фото не было неделю назад.
        assert_eq!(steps[3], OrgStep::Photos { asked: 3, stored: 0, absent: 3, failed: 0 });
        let names: Vec<String> = b.store.people("users", "", false, 0, 10).unwrap().into_iter().map(|p| p.email).collect();
        assert_eq!(names, ["a@northwind.example", "c@northwind.example", "z@northwind.example"]);
    }

    #[tokio::test]
    async fn a_pass_that_brought_too_few_people_removes_nobody() {
        let b = bench("guard", 50);
        let all: Vec<String> = (0..30).map(|i| format!("p{i:02}")).collect();
        b.fake.set_people("users", &all.iter().map(String::as_str).collect::<Vec<_>>());
        run(&b, 0).await;

        // Сервер отдал три записи вместо тридцати: похоже на обрыв, а не на увольнение.
        b.fake.set_people("users", &["p00", "p01", "p02"]);
        let steps = run(&b, REPASS_MS + 1_000).await;
        assert_eq!(steps[1], OrgStep::People { taken: 3, loaded: 30, total: Some(3), finished: true, left: 0 });
        assert_eq!(b.store.counts("users").unwrap().people, 30);
        // Следующий проход — снова через неделю, а не сразу.
        assert_eq!(b.fake.calls("page:").len(), 2);
    }

    #[tokio::test]
    async fn without_a_total_the_pass_ends_at_an_empty_page_and_a_repeated_page_stops_it() {
        let b = bench("nototal", 2);
        *b.fake.no_total.lock().unwrap() = true;
        b.fake.set_people("users", &["a", "b", "c"]);
        let steps = run(&b, 0).await;
        assert_eq!(b.fake.calls("page:"), ["page:users:0", "page:users:2", "page:users:3"]);
        assert_eq!(steps[3], OrgStep::People { taken: 0, loaded: 3, total: None, finished: true, left: 0 });
        // Числом записей пройденного списка стал его состав; у пустого списка — ноль.
        let totals: Vec<Option<i64>> = b.store.lists().unwrap().into_iter().map(|l| l.total).collect();
        assert_eq!(totals, [Some(0), Some(3)]);

        // Сервер не принял смещение и отдаёт первую страницу снова: проход не зацикливается.
        let b = bench("repeat", 2);
        *b.fake.no_total.lock().unwrap() = true;
        *b.fake.ignore_offset.lock().unwrap() = true;
        b.fake.set_people("users", &["a", "b", "c"]);
        run(&b, 0).await;
        assert_eq!(b.fake.calls("page:"), ["page:users:0", "page:users:2"]);
        assert_eq!(b.store.counts("users").unwrap().people, 2);
    }

    #[tokio::test]
    async fn a_budget_refusal_stops_the_portion_and_keeps_what_was_asked() {
        let b = bench("budget", 50);
        b.fake.set_people("users", &["a", "b", "c"]);
        b.fake.set_photo("a", Photo::Picture(jpeg(240, 240, 8_000)));
        b.fake.set_photo("b", Photo::OverBudget);
        assert_eq!(b.sync.step(0).await.unwrap(), OrgStep::Lists { lists: 2 });
        assert!(matches!(b.sync.step(0).await.unwrap(), OrgStep::People { finished: true, .. }));
        assert_eq!(b.sync.step(0).await.unwrap(), OrgStep::Totals { asked: 1 });
        let err = b.sync.step(0).await.unwrap_err();
        assert!(matches!(err, SyncError::Transport(TransportError::OverBudget { .. })));
        // «a» записан, «b» и «c» остались в очереди: отказ — не про человека.
        assert_eq!(b.store.counts("users").unwrap(), aiowa_store::OrgCounts { people: 3, with_photo: 1, no_photo: 0, pending: 2 });
        assert_eq!(b.fake.calls("photo:").len(), 2);

        b.fake.photos.lock().unwrap().remove("b@northwind.example");
        assert_eq!(b.sync.step(1_000).await.unwrap(), OrgStep::Photos { asked: 2, stored: 0, absent: 2, failed: 0 });
    }

    #[tokio::test]
    async fn another_list_is_loaded_after_the_choice() {
        let b = bench("choice", 50);
        b.fake.set_people("users", &["a", "b"]);
        b.fake.set_people("gal", &["a", "b", "room"]);
        run(&b, 0).await;
        assert_eq!(b.sync.current_list().unwrap().unwrap().id, "users");
        assert!(!choose_list(&b.store, "нет такого").unwrap());

        assert!(choose_list(&b.store, "gal").unwrap());
        let steps = run(&b, 1_000).await;
        assert_eq!(steps[0], OrgStep::People { taken: 3, loaded: 3, total: Some(3), finished: true, left: 0 });
        // Про «a» и «b» ответ свежий: спрошен только новый.
        assert_eq!(steps[1], OrgStep::Photos { asked: 1, stored: 0, absent: 1, failed: 0 });
        assert_eq!(steps[2], OrgStep::Catalog { people: 3, with_photo: 0 });
        assert!(std::fs::read_to_string(b.store.catalog_path()).unwrap().contains("\"list\": \"Глобальный список\""));
    }

    #[test]
    fn catalog_lists_people_with_photo_paths_and_escapes_text() {
        let person = |pk: i64, name: &str, photo: PhotoState, file: Option<&str>| OrgPerson {
            pk,
            email: format!("p{pk}@northwind.example"),
            name: Some(name.into()),
            kind: PersonKind::Mailbox,
            title: Some("Инженер \"1 категории\"".into()),
            department: None,
            company: None,
            office: None,
            business_phone: None,
            mobile_phone: None,
            photo,
            photo_file: file.map(String::from),
            photo_width: Some(648),
            photo_height: Some(648),
            photo_bytes: Some(1),
            has_thumb: false,
        };
        let text = catalog_json("Все\\пользователи", "2026-12-20T10:00:00Z", &[person(1, "Соколов Пётр", PhotoState::Present, Some("000001.jpg")), person(2, "Без\tфото", PhotoState::Absent, None)]);
        assert!(text.contains("\"list\": \"Все\\\\пользователи\""));
        assert!(text.contains("\"title\": \"Инженер \\\"1 категории\\\"\""));
        assert!(text.contains("\"photo\": \"photos/000001.jpg\", \"photo_width\": 648, \"photo_height\": 648"));
        assert!(text.contains("\"name\": \"Без\\tфото\""));
        assert!(text.contains("\"email\": \"p2@northwind.example\", \"photo\": null, \"photo_width\": null, \"photo_height\": null"));
        assert_eq!(catalog_json("", "", &[]), "{\n  \"version\": 1,\n  \"made_at\": \"\",\n  \"list\": \"\",\n  \"people\": []\n}\n");
    }

    #[test]
    fn photo_file_name_follows_the_picture_kind() {
        assert_eq!(photo_file_name(7, &[0xFF, 0xD8, 0xFF, 0xE0]), "000007.jpg");
        assert_eq!(photo_file_name(1234567, &[0x89, b'P', b'N', b'G']), "1234567.png");
    }

    #[test]
    fn default_list_prefers_all_users_then_the_global_list() {
        let list = |id: &str, priority: i64| OrgList { id: id.into(), name: id.into(), priority, total: None, loaded: 0, pass: 0, next_offset: None, listed_at: None };
        let all = [list("gal", AddressList::GLOBAL), list("rooms", 1001), list("users", AddressList::ALL_USERS), list("dept", 1010)];
        assert_eq!(default_list(&all).map(|l| l.id.as_str()), Some("users"));
        assert_eq!(default_list(&all[..2]).map(|l| l.id.as_str()), Some("gal"));
        assert_eq!(default_list(&all[3..]).map(|l| l.id.as_str()), Some("dept"));
        assert!(default_list(&[]).is_none());
    }
}
