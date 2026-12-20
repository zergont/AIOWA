//! База раздела «Люди» → «Организация»: файл `org.db` рядом с `mail.db`.
//!
//! В ней — адресные списки сервера, люди выбранного списка (имя, должность, адрес, телефоны) и
//! сведения об их фото. Сами фото в размере, который отдал сервер, лежат файлами в папке
//! `org/photos` рядом с базой, уменьшенные копии для списка — в базе. Почты здесь нет: каталог
//! людей может читать и другая программа («секретарь»), не открывая почтовую базу.
//!
//! Файл свой, а не таблицы в `mail.db`: схема почтовой базы выпущена и меняется только новой
//! версией, а этот раздел от писем не зависит. Версия схемы — своя (`PRAGMA user_version`).
//!
//! Всё содержимое — персональные данные: в журналы идут только счётчики.

use crate::text::norm_lower;
use crate::{Result, StoreError};
use aiowa_core::{DirectoryPerson, PersonKind};
use rusqlite::{params, Connection, OptionalExtension};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Версия схемы `org.db`.
pub const SCHEMA_VERSION: i64 = 1;

/// Имя файла базы рядом с `mail.db`.
pub const DB_FILE: &str = "org.db";
/// Папка каталога рядом с базой: фото и `catalog.json`.
pub const DIR: &str = "org";

/// Ключи таблицы `state`.
pub mod keys {
    /// Очередь загрузки выключена пользователем (`"0"`); нет ключа — включена.
    pub const ENABLED: &str = "enabled";
    /// Идентификатор выбранного адресного списка.
    pub const LIST: &str = "list";
    /// Когда перечень адресных списков последний раз пришёл с сервера, мс.
    pub const LISTS_AT: &str = "lists_at";
    /// Сторона квадрата, в которой сервер отдаёт фото (самая большая из принятых им).
    pub const PHOTO_SIDE: &str = "photo_side";
    /// Каталог на диске отстал от базы (`"1"`): его пора переписать.
    pub const CATALOG_DIRTY: &str = "catalog_dirty";
    /// Когда `catalog.json` последний раз записан, мс.
    pub const CATALOG_AT: &str = "catalog_at";
}

const SCHEMA_V1: &str = "
CREATE TABLE state (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
) WITHOUT ROWID;

-- Адресные списки сервера в его порядке.
CREATE TABLE lists (
    list_id     TEXT PRIMARY KEY,
    name        TEXT NOT NULL,
    priority    INTEGER NOT NULL,
    position    INTEGER NOT NULL,
    -- Сколько записей в списке по словам сервера (с записями без адреса, которых в базе нет);
    -- NULL — не спрашивали, -1 — спросили, сервер числа не назвал.
    total       INTEGER,
    -- Номер идущего или последнего прохода по списку.
    pass        INTEGER NOT NULL DEFAULT 0,
    -- С какого смещения продолжать идущий проход; NULL — проход не идёт.
    next_offset INTEGER,
    -- Когда закончился последний полный проход.
    listed_at   INTEGER
) WITHOUT ROWID;

CREATE TABLE people (
    person_pk      INTEGER PRIMARY KEY AUTOINCREMENT,
    -- Адрес SMTP в нижнем регистре.
    email          TEXT NOT NULL UNIQUE,
    name           TEXT,
    kind           TEXT NOT NULL,
    title          TEXT,
    department     TEXT,
    company        TEXT,
    office         TEXT,
    business_phone TEXT,
    mobile_phone   TEXT,
    -- Текст для поиска: имя, должность, отдел, компания, офис и адрес в нижнем регистре, ё → е.
    search         TEXT NOT NULL DEFAULT '',
    -- Когда запись последний раз пришла с сервера.
    seen_at        INTEGER NOT NULL,
    -- 0 — фото не спрашивали, 1 — есть, 2 — у человека фото нет.
    photo_state    INTEGER NOT NULL DEFAULT 0,
    -- Имя файла в папке фото.
    photo_file     TEXT,
    photo_width    INTEGER,
    photo_height   INTEGER,
    photo_bytes    INTEGER,
    -- Когда фото последний раз спрашивали у сервера (удачно или нет).
    photo_at       INTEGER,
    -- Сколько раз подряд сервер не ответил на запрос фото.
    photo_fails    INTEGER NOT NULL DEFAULT 0,
    -- Уменьшенная копия фото для списка (JPEG).
    thumb          BLOB
);

-- Кто в каком списке. Проход по списку ставит записям свой номер; записи с прежним номером в
-- конце прохода убираются: этих людей в списке больше нет.
CREATE TABLE members (
    list_id   TEXT NOT NULL REFERENCES lists(list_id) ON DELETE CASCADE,
    person_pk INTEGER NOT NULL REFERENCES people(person_pk) ON DELETE CASCADE,
    position  INTEGER NOT NULL,
    pass      INTEGER NOT NULL,
    PRIMARY KEY (list_id, person_pk)
) WITHOUT ROWID;
CREATE INDEX members_position ON members(list_id, position);
";

/// Адресный список, как он лежит в базе.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrgList {
    pub id: String,
    pub name: String,
    pub priority: i64,
    /// Сколько записей в списке по словам сервера; `None` — не спрашивали или сервер числа не
    /// назвал.
    pub total: Option<i64>,
    /// Сколько человек списка лежит в базе.
    pub loaded: i64,
    /// Номер идущего или последнего прохода.
    pub pass: i64,
    /// Смещение, с которого продолжать идущий проход; `None` — проход не идёт.
    pub next_offset: Option<i64>,
    /// Когда закончился последний полный проход, мс.
    pub listed_at: Option<i64>,
}

/// Что известно о фото человека.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PhotoState {
    /// Сервер ещё не спрашивали.
    Unknown,
    /// Фото лежит файлом.
    Present,
    /// Сервер ответил, что фото у человека нет.
    Absent,
}

impl PhotoState {
    fn from_db(n: i64) -> Self {
        match n {
            1 => Self::Present,
            2 => Self::Absent,
            _ => Self::Unknown,
        }
    }
}

/// Человек организации.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrgPerson {
    pub pk: i64,
    pub email: String,
    pub name: Option<String>,
    pub kind: PersonKind,
    pub title: Option<String>,
    pub department: Option<String>,
    pub company: Option<String>,
    pub office: Option<String>,
    pub business_phone: Option<String>,
    pub mobile_phone: Option<String>,
    pub photo: PhotoState,
    /// Имя файла фото в папке `OrgStore::photos_dir`.
    pub photo_file: Option<String>,
    pub photo_width: Option<i64>,
    pub photo_height: Option<i64>,
    pub photo_bytes: Option<i64>,
    /// Есть ли уменьшенная копия для списка.
    pub has_thumb: bool,
}

/// Фото, записанное файлом: что о нём запомнить.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhotoFile<'a> {
    pub file: &'a str,
    pub width: u32,
    pub height: u32,
    pub bytes: usize,
    /// Уменьшенная копия для списка.
    pub thumb: Option<&'a [u8]>,
}

/// Страница адресного списка, пришедшая с сервера.
#[derive(Debug, Clone, Copy)]
pub struct ListPage<'a> {
    /// Смещение первой записи страницы в списке.
    pub offset: i64,
    /// Разобранные записи в порядке сервера.
    pub people: &'a [DirectoryPerson],
    /// Сколько записей было в ответе, вместе с неразобранными.
    pub entries: usize,
    /// Сколько записей в списке всего, если сервер назвал.
    pub total: Option<i64>,
}

/// Сроки, раньше которых ответ о фото считается устаревшим (время в мс): спросить снова пора
/// того, кого спрашивали до срока его случая.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PhotoDue {
    /// Фото есть: его могли сменить.
    pub present_before: i64,
    /// Фото не было: его могли добавить.
    pub absent_before: i64,
    /// Сервер не ответил.
    pub failed_before: i64,
}

/// У кого фото спрашивается: у людей, но не у списков рассылки и переговорных.
const ASKABLE: &str = "p.kind NOT IN ('list', 'room')";

/// Счётчики по списку.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct OrgCounts {
    pub people: i64,
    pub with_photo: i64,
    pub no_photo: i64,
    /// Фото ещё не спрашивали (из тех, у кого оно спрашивается).
    pub pending: i64,
}

/// Итог прохода по списку.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PassEnd {
    /// Сколько человек в списке после прохода.
    pub members: i64,
    /// Сколько человек из списка выбыло.
    pub left: usize,
    /// Файлы фото людей, которых больше нет ни в одном списке: их запись удалена, файл уберёт
    /// вызывающий.
    pub orphan_files: Vec<String>,
}

const PERSON_COLUMNS: &str = "p.person_pk, p.email, p.name, p.kind, p.title, p.department, p.company, p.office, p.business_phone, p.mobile_phone,
     p.photo_state, p.photo_file, p.photo_width, p.photo_height, p.photo_bytes, p.thumb IS NOT NULL";

fn person_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<OrgPerson> {
    Ok(OrgPerson {
        pk: r.get(0)?,
        email: r.get(1)?,
        name: r.get(2)?,
        kind: PersonKind::from_key(&r.get::<_, String>(3)?),
        title: r.get(4)?,
        department: r.get(5)?,
        company: r.get(6)?,
        office: r.get(7)?,
        business_phone: r.get(8)?,
        mobile_phone: r.get(9)?,
        photo: PhotoState::from_db(r.get(10)?),
        photo_file: r.get(11)?,
        photo_width: r.get(12)?,
        photo_height: r.get(13)?,
        photo_bytes: r.get(14)?,
        has_thumb: r.get(15)?,
    })
}

/// Текст для поиска по человеку.
fn search_text(p: &DirectoryPerson, email: &str) -> String {
    let parts = [p.display_name.as_deref(), p.title.as_deref(), p.department.as_deref(), p.company.as_deref(), p.office.as_deref(), Some(email)];
    norm_lower(&parts.into_iter().flatten().collect::<Vec<_>>().join(" "))
}

/// Слова запроса как образцы `LIKE` (каждое слово должно встретиться): в нижнем регистре, ё → е,
/// знаки `%`, `_` и `\` экранированы.
fn like_patterns(query: &str) -> Vec<String> {
    norm_lower(query).split_whitespace().map(|w| format!("%{}%", w.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_"))).collect()
}

/// Хранилище раздела «Организация». Соединение одно, под мьютексом.
pub struct OrgStore {
    dir: PathBuf,
    conn: Mutex<Connection>,
}

impl OrgStore {
    /// Путь базы раздела для почтовой базы `mail_db`: файл `org.db` в той же папке.
    pub fn path_beside(mail_db: &Path) -> PathBuf {
        mail_db.parent().unwrap_or_else(|| Path::new(".")).join(DB_FILE)
    }

    /// Открыть базу; нет файла — создать. Папка каталога (`org`) — рядом с файлом базы.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(parent)?;
        Self::init(Connection::open(path)?, parent.join(DIR))
    }

    /// База в памяти (тесты); `dir` — папка каталога.
    pub fn open_in_memory(dir: impl Into<PathBuf>) -> Result<Self> {
        Self::init(Connection::open_in_memory()?, dir.into())
    }

    fn init(conn: Connection, dir: PathBuf) -> Result<Self> {
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        let found: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if found > SCHEMA_VERSION {
            return Err(StoreError::SchemaMismatch { found, expected: SCHEMA_VERSION });
        }
        if found < 1 {
            conn.execute_batch(&format!("BEGIN IMMEDIATE;{SCHEMA_V1}PRAGMA user_version = 1;COMMIT;"))?;
        }
        Ok(Self { dir, conn: Mutex::new(conn) })
    }

    fn with_conn<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        f(&conn)
    }

    /// Одна транзакция: либо всё, либо ничего.
    fn in_tx<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        self.with_conn(|conn| {
            conn.execute_batch("BEGIN IMMEDIATE")?;
            match f(conn) {
                Ok(v) => {
                    conn.execute_batch("COMMIT")?;
                    Ok(v)
                }
                Err(e) => {
                    let _ = conn.execute_batch("ROLLBACK");
                    Err(e)
                }
            }
        })
    }

    /// Папка каталога: `catalog.json` и фото.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Папка файлов фото.
    pub fn photos_dir(&self) -> PathBuf {
        self.dir.join("photos")
    }

    /// Файл каталога для других программ.
    pub fn catalog_path(&self) -> PathBuf {
        self.dir.join("catalog.json")
    }

    // --- состояние ---------------------------------------------------------------------------

    pub fn get_state(&self, key: &str) -> Result<Option<String>> {
        self.with_conn(|c| Ok(c.query_row("SELECT value FROM state WHERE key = ?1", [key], |r| r.get(0)).optional()?))
    }

    /// Записать значение; `None` — убрать ключ.
    pub fn set_state(&self, key: &str, value: Option<&str>) -> Result<()> {
        self.with_conn(|c| {
            match value {
                Some(v) => c.execute("INSERT INTO state (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value", params![key, v])?,
                None => c.execute("DELETE FROM state WHERE key = ?1", [key])?,
            };
            Ok(())
        })
    }

    /// Число из состояния.
    pub fn state_number(&self, key: &str) -> Result<Option<i64>> {
        Ok(self.get_state(key)?.and_then(|v| v.trim().parse().ok()))
    }

    // --- адресные списки ----------------------------------------------------------------------

    /// Перечень списков с сервера `(идентификатор, имя, группа сортировки)` в его порядке: новые
    /// заводятся, у прежних обновляются имя и место, пропавшие с сервера удаляются вместе с
    /// составом. Число записей у всех списков забывается: его спросят заново
    /// (`lists_without_total`). Возвращает файлы фото людей, которые после этого не числятся ни в
    /// одном списке.
    pub fn replace_lists(&self, lists: &[(String, String, i64)], now_ms: i64) -> Result<Vec<String>> {
        let orphans = self.in_tx(|c| {
            c.execute_batch("CREATE TEMP TABLE IF NOT EXISTS seen_lists (list_id TEXT PRIMARY KEY) WITHOUT ROWID; DELETE FROM seen_lists;")?;
            {
                let mut put = c.prepare(
                    "INSERT INTO lists (list_id, name, priority, position) VALUES (?1, ?2, ?3, ?4)
                     ON CONFLICT(list_id) DO UPDATE SET name = excluded.name, priority = excluded.priority, position = excluded.position, total = NULL",
                )?;
                let mut seen = c.prepare("INSERT OR IGNORE INTO seen_lists (list_id) VALUES (?1)")?;
                for (i, (id, name, priority)) in lists.iter().enumerate() {
                    put.execute(params![id, name, priority, i as i64])?;
                    seen.execute([id])?;
                }
            }
            c.execute("DELETE FROM lists WHERE list_id NOT IN (SELECT list_id FROM seen_lists)", [])?;
            c.execute("INSERT INTO state (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value", params![keys::LISTS_AT, now_ms.to_string()])?;
            Self::drop_orphans(c)
        })?;
        Ok(orphans)
    }

    /// Списки в порядке сервера.
    pub fn lists(&self) -> Result<Vec<OrgList>> {
        self.with_conn(|c| {
            let mut st = c.prepare(
                "SELECT l.list_id, l.name, l.priority, l.total, (SELECT COUNT(*) FROM members m WHERE m.list_id = l.list_id), l.pass, l.next_offset, l.listed_at
                   FROM lists l ORDER BY l.position",
            )?;
            let rows = st.query_map([], |r| {
                Ok(OrgList { id: r.get(0)?, name: r.get(1)?, priority: r.get(2)?, total: r.get::<_, Option<i64>>(3)?.filter(|t| *t >= 0), loaded: r.get(4)?, pass: r.get(5)?, next_offset: r.get(6)?, listed_at: r.get(7)? })
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    pub fn list(&self, list_id: &str) -> Result<Option<OrgList>> {
        Ok(self.lists()?.into_iter().find(|l| l.id == list_id))
    }

    /// Списки, у которых число записей ещё не спрашивали, в порядке сервера, не больше `limit`.
    pub fn lists_without_total(&self, limit: usize) -> Result<Vec<String>> {
        self.with_conn(|c| {
            let mut st = c.prepare("SELECT list_id FROM lists WHERE total IS NULL ORDER BY position LIMIT ?1")?;
            let rows = st.query_map([limit as i64], |r| r.get(0))?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// Число записей списка по словам сервера; `None` — сервер его не назвал (больше не спрашиваем
    /// до следующего обновления перечня).
    pub fn set_list_total(&self, list_id: &str, total: Option<i64>) -> Result<()> {
        self.with_conn(|c| {
            c.execute("UPDATE lists SET total = ?2 WHERE list_id = ?1", params![list_id, total.unwrap_or(-1)])?;
            Ok(())
        })
    }

    /// Начать проход по списку с начала: новый номер прохода, смещение ноль. Возвращает номер.
    pub fn begin_pass(&self, list_id: &str) -> Result<i64> {
        self.with_conn(|c| {
            c.execute("UPDATE lists SET pass = pass + 1, next_offset = 0 WHERE list_id = ?1", [list_id])?;
            Ok(c.query_row("SELECT pass FROM lists WHERE list_id = ?1", [list_id], |r| r.get(0))?)
        })
    }

    /// Страница списка: люди ложатся в базу (поля — как пришли с сервера, сведения о фото не
    /// трогаются), в состав списка — с номером прохода `pass` и местом «смещение страницы + номер
    /// в ней»; смещение прохода сдвигается на число записей ответа. Записи без адреса SMTP
    /// пропускаются.
    /// Возвращает, сколько человек страница добавила к этому проходу: ноль на непустой странице
    /// значит, что сервер отдаёт уже пройденное.
    pub fn store_page(&self, list_id: &str, pass: i64, page: &ListPage<'_>, now_ms: i64) -> Result<usize> {
        let ListPage { offset, people, entries, total } = *page;
        self.in_tx(|c| {
            let mut fresh = 0;
            {
                let mut put = c.prepare(
                    "INSERT INTO people (email, name, kind, title, department, company, office, business_phone, mobile_phone, search, seen_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
                     ON CONFLICT(email) DO UPDATE SET name = excluded.name, kind = excluded.kind, title = excluded.title, department = excluded.department, company = excluded.company,
                        office = excluded.office, business_phone = excluded.business_phone, mobile_phone = excluded.mobile_phone, search = excluded.search, seen_at = excluded.seen_at
                     RETURNING person_pk",
                )?;
                let mut was = c.prepare("SELECT pass FROM members WHERE list_id = ?1 AND person_pk = ?2")?;
                let mut join = c.prepare(
                    "INSERT INTO members (list_id, person_pk, position, pass) VALUES (?1, ?2, ?3, ?4)
                     ON CONFLICT(list_id, person_pk) DO UPDATE SET position = excluded.position, pass = excluded.pass",
                )?;
                for (i, p) in people.iter().enumerate() {
                    let Some(email) = p.email_key() else { continue };
                    let pk: i64 = put.query_row(
                        params![email, p.display_name, p.kind.key(), p.title, p.department, p.company, p.office, p.business_phone, p.mobile_phone, search_text(p, &email), now_ms],
                        |r| r.get(0),
                    )?;
                    let before: Option<i64> = was.query_row(params![list_id, pk], |r| r.get(0)).optional()?;
                    if before != Some(pass) {
                        fresh += 1;
                        join.execute(params![list_id, pk, offset + i as i64, pass])?;
                    }
                }
            }
            c.execute("UPDATE lists SET next_offset = ?2, total = COALESCE(?3, total) WHERE list_id = ?1", params![list_id, offset + entries as i64, total])?;
            Ok(fresh)
        })
    }

    /// Закончить проход: из состава списка убираются те, кого проход `pass` не встретил, записи
    /// людей без списков удаляются. Каталог помечается отставшим.
    pub fn finish_pass(&self, list_id: &str, pass: i64, now_ms: i64) -> Result<PassEnd> {
        self.in_tx(|c| {
            let left = c.execute("DELETE FROM members WHERE list_id = ?1 AND pass <> ?2", params![list_id, pass])?;
            let members: i64 = c.query_row("SELECT COUNT(*) FROM members WHERE list_id = ?1", [list_id], |r| r.get(0))?;
            // Сервер числа записей не назвал — им считается число людей, которых принёс проход.
            c.execute("UPDATE lists SET next_offset = NULL, listed_at = ?2, total = CASE WHEN total IS NULL OR total < 0 THEN ?3 ELSE total END WHERE list_id = ?1", params![list_id, now_ms, members])?;
            c.execute("INSERT INTO state (key, value) VALUES (?1, '1') ON CONFLICT(key) DO UPDATE SET value = '1'", [keys::CATALOG_DIRTY])?;
            Ok(PassEnd { members, left, orphan_files: Self::drop_orphans(c)? })
        })
    }

    /// Сколько человек списка встретил проход `pass`.
    pub fn pass_seen(&self, list_id: &str, pass: i64) -> Result<i64> {
        self.with_conn(|c| Ok(c.query_row("SELECT COUNT(*) FROM members WHERE list_id = ?1 AND pass = ?2", params![list_id, pass], |r| r.get(0))?))
    }

    /// Закончить проход, никого не убирая из списка: выдача сервера выглядит оборванной. Следующий
    /// проход — в свой срок.
    pub fn abandon_pass(&self, list_id: &str, now_ms: i64) -> Result<()> {
        self.in_tx(|c| {
            c.execute("UPDATE lists SET next_offset = NULL, listed_at = ?2 WHERE list_id = ?1", params![list_id, now_ms])?;
            c.execute("INSERT INTO state (key, value) VALUES (?1, '1') ON CONFLICT(key) DO UPDATE SET value = '1'", [keys::CATALOG_DIRTY])?;
            Ok(())
        })
    }

    /// Удалить людей, которые не числятся ни в одном списке; возвращает имена их файлов фото.
    fn drop_orphans(c: &Connection) -> Result<Vec<String>> {
        let files: Vec<String> = {
            let mut st = c.prepare("SELECT photo_file FROM people WHERE photo_file IS NOT NULL AND person_pk NOT IN (SELECT person_pk FROM members)")?;
            st.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?
        };
        c.execute("DELETE FROM people WHERE person_pk NOT IN (SELECT person_pk FROM members)", [])?;
        Ok(files)
    }

    // --- фото ---------------------------------------------------------------------------------

    /// Кого из списка пора спросить о фото, не больше `limit`: сначала те, кого не спрашивали
    /// (по порядку списка), затем те, чей ответ устарел (давние первыми; сроки — `due`). У
    /// списков рассылки и переговорных фото не спрашивается.
    pub fn photo_queue(&self, list_id: &str, limit: usize, due: &PhotoDue) -> Result<Vec<(i64, String)>> {
        self.with_conn(|c| {
            let mut st = c.prepare(&format!(
                "SELECT p.person_pk, p.email FROM members m JOIN people p ON p.person_pk = m.person_pk
                  WHERE m.list_id = ?1 AND {ASKABLE}
                    AND (p.photo_at IS NULL
                         OR (p.photo_fails > 0 AND p.photo_at < ?4)
                         OR (p.photo_fails = 0 AND p.photo_state = 1 AND p.photo_at < ?2)
                         OR (p.photo_fails = 0 AND p.photo_state <> 1 AND p.photo_at < ?3))
                  ORDER BY p.photo_at IS NOT NULL, p.photo_at, m.position
                  LIMIT ?5"
            ))?;
            let rows = st.query_map(params![list_id, due.present_before, due.absent_before, due.failed_before, limit as i64], |r| Ok((r.get(0)?, r.get(1)?)))?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// Ответ сервера о фото: `Some` — файл записан, `None` — фото у человека нет. Возвращает имя
    /// прежнего файла, если оно другое (его уберёт вызывающий).
    pub fn set_photo(&self, pk: i64, photo: Option<&PhotoFile<'_>>, now_ms: i64) -> Result<Option<String>> {
        self.in_tx(|c| {
            let old: Option<String> = c.query_row("SELECT photo_file FROM people WHERE person_pk = ?1", [pk], |r| r.get(0)).optional()?.flatten();
            match photo {
                Some(f) => c.execute(
                    "UPDATE people SET photo_state = 1, photo_file = ?2, photo_width = ?3, photo_height = ?4, photo_bytes = ?5, thumb = ?6, photo_at = ?7, photo_fails = 0 WHERE person_pk = ?1",
                    params![pk, f.file, f.width, f.height, f.bytes as i64, f.thumb, now_ms],
                )?,
                None => c.execute(
                    "UPDATE people SET photo_state = 2, photo_file = NULL, photo_width = NULL, photo_height = NULL, photo_bytes = NULL, thumb = NULL, photo_at = ?2, photo_fails = 0 WHERE person_pk = ?1",
                    params![pk, now_ms],
                )?,
            };
            c.execute("INSERT INTO state (key, value) VALUES (?1, '1') ON CONFLICT(key) DO UPDATE SET value = '1'", [keys::CATALOG_DIRTY])?;
            Ok(old.filter(|o| photo.is_none_or(|f| f.file != o)))
        })
    }

    /// Сервер не ответил на запрос фото: прежнее фото остаётся, повтор — позже.
    pub fn photo_failed(&self, pk: i64, now_ms: i64) -> Result<()> {
        self.with_conn(|c| {
            c.execute("UPDATE people SET photo_at = ?2, photo_fails = photo_fails + 1 WHERE person_pk = ?1", params![pk, now_ms])?;
            Ok(())
        })
    }

    /// Уменьшенные копии фото по адресам: только те, что есть.
    pub fn thumbs(&self, emails: &[String]) -> Result<Vec<(String, Vec<u8>)>> {
        self.with_conn(|c| {
            let mut st = c.prepare("SELECT thumb FROM people WHERE email = ?1 AND thumb IS NOT NULL")?;
            let mut out = Vec::new();
            for e in emails {
                let key = e.trim().to_lowercase();
                if let Some(bytes) = st.query_row([&key], |r| r.get::<_, Vec<u8>>(0)).optional()? {
                    out.push((key, bytes));
                }
            }
            Ok(out)
        })
    }

    // --- чтение -------------------------------------------------------------------------------

    pub fn person(&self, email: &str) -> Result<Option<OrgPerson>> {
        let key = email.trim().to_lowercase();
        self.with_conn(|c| Ok(c.query_row(&format!("SELECT {PERSON_COLUMNS} FROM people p WHERE p.email = ?1"), [&key], person_row).optional()?))
    }

    /// Люди списка в порядке сервера, со смещения `offset`, не больше `limit`. `query` — слова
    /// поиска (каждое должно встретиться в имени, должности, отделе, компании, офисе или адресе);
    /// `with_photo_only` — только те, у кого есть фото.
    pub fn people(&self, list_id: &str, query: &str, with_photo_only: bool, offset: usize, limit: usize) -> Result<Vec<OrgPerson>> {
        let patterns = like_patterns(query);
        let mut sql = format!("SELECT {PERSON_COLUMNS} FROM members m JOIN people p ON p.person_pk = m.person_pk WHERE m.list_id = ?1");
        Self::filter_sql(&mut sql, patterns.len(), with_photo_only);
        sql.push_str(&format!(" ORDER BY m.position LIMIT {limit} OFFSET {offset}"));
        self.with_conn(|c| {
            let mut st = c.prepare(&sql)?;
            let args: Vec<&dyn rusqlite::ToSql> = std::iter::once(&list_id as &dyn rusqlite::ToSql).chain(patterns.iter().map(|p| p as &dyn rusqlite::ToSql)).collect();
            let rows = st.query_map(args.as_slice(), person_row)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// Сколько человек списка подходит под запрос.
    pub fn people_count(&self, list_id: &str, query: &str, with_photo_only: bool) -> Result<i64> {
        let patterns = like_patterns(query);
        let mut sql = "SELECT COUNT(*) FROM members m JOIN people p ON p.person_pk = m.person_pk WHERE m.list_id = ?1".to_string();
        Self::filter_sql(&mut sql, patterns.len(), with_photo_only);
        self.with_conn(|c| {
            let args: Vec<&dyn rusqlite::ToSql> = std::iter::once(&list_id as &dyn rusqlite::ToSql).chain(patterns.iter().map(|p| p as &dyn rusqlite::ToSql)).collect();
            Ok(c.query_row(&sql, args.as_slice(), |r| r.get(0))?)
        })
    }

    fn filter_sql(sql: &mut String, words: usize, with_photo_only: bool) {
        for i in 0..words {
            sql.push_str(&format!(" AND p.search LIKE ?{} ESCAPE '\\'", i + 2));
        }
        if with_photo_only {
            sql.push_str(" AND p.photo_state = 1");
        }
    }

    /// Счётчики по списку.
    pub fn counts(&self, list_id: &str) -> Result<OrgCounts> {
        self.with_conn(|c| {
            Ok(c.query_row(
                &format!(
                    "SELECT COUNT(*), COALESCE(SUM(p.photo_state = 1), 0), COALESCE(SUM(p.photo_state = 2), 0), COALESCE(SUM(p.photo_state = 0 AND {ASKABLE}), 0)
                       FROM members m JOIN people p ON p.person_pk = m.person_pk WHERE m.list_id = ?1"
                ),
                [list_id],
                |r| Ok(OrgCounts { people: r.get(0)?, with_photo: r.get(1)?, no_photo: r.get(2)?, pending: r.get(3)? }),
            )?)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn person(name: &str, email: &str, title: Option<&str>) -> DirectoryPerson {
        DirectoryPerson { display_name: Some(name.into()), email: Some(email.into()), kind: PersonKind::Mailbox, title: title.map(String::from), ..DirectoryPerson::default() }
    }

    fn store() -> OrgStore {
        let s = OrgStore::open_in_memory("org").unwrap();
        s.replace_lists(&[("all".into(), "Все пользователи".into(), 1002), ("dept".into(), "Отдел".into(), 1010)], 10).unwrap();
        s
    }

    #[test]
    fn lists_keep_server_order_and_drop_the_gone() {
        let s = store();
        let ids: Vec<String> = s.lists().unwrap().into_iter().map(|l| l.id).collect();
        assert_eq!(ids, ["all", "dept"]);
        assert_eq!(s.state_number(keys::LISTS_AT).unwrap(), Some(10));

        let pass = s.begin_pass("dept").unwrap();
        s.store_page("dept", pass, &ListPage { offset: 0, people: &[person("Соколов Пётр", "sokolov@northwind.example", None)], entries: 1, total: Some(1) }, 20).unwrap();
        s.finish_pass("dept", pass, 21).unwrap();
        s.set_photo(1, Some(&PhotoFile { file: "000001.jpg", width: 648, height: 648, bytes: 1000, thumb: None }), 22).unwrap();

        // Список пропал с сервера: его состава нет, человек без списков удалён, файл — на уборку.
        let orphans = s.replace_lists(&[("new".into(), "Новый".into(), 1010), ("all".into(), "Все".into(), 1002)], 30).unwrap();
        assert_eq!(orphans, ["000001.jpg"]);
        let lists = s.lists().unwrap();
        assert_eq!(lists.iter().map(|l| (l.id.as_str(), l.name.as_str())).collect::<Vec<_>>(), [("new", "Новый"), ("all", "Все")]);
        assert!(s.person("sokolov@northwind.example").unwrap().is_none());
    }

    #[test]
    fn a_pass_fills_the_list_and_removes_those_who_left() {
        let s = store();
        let first = s.begin_pass("all").unwrap();
        let page = [person("Андреев Иван", "andreev@northwind.example", Some("Инженер")), person("Без адреса", "", None), person("Соколов Пётр", "Sokolov@Northwind.example", Some("Директор"))];
        assert_eq!(s.store_page("all", first, &ListPage { offset: 0, people: &page, entries: 3, total: Some(3) }, 100).unwrap(), 2);
        let list = s.list("all").unwrap().unwrap();
        assert_eq!((list.total, list.loaded, list.next_offset, list.listed_at), (Some(3), 2, Some(3), None));
        // Та же страница ещё раз (сервер не сдвинул смещение) — новых записей в проходе нет.
        assert_eq!(s.store_page("all", first, &ListPage { offset: 3, people: &page, entries: 3, total: Some(3) }, 101).unwrap(), 0);
        let end = s.finish_pass("all", first, 102).unwrap();
        assert_eq!((end.members, end.left), (2, 0));
        assert_eq!(s.list("all").unwrap().unwrap().next_offset, None);

        s.set_photo(2, Some(&PhotoFile { file: "000002.jpg", width: 96, height: 96, bytes: 2000, thumb: Some(&[1, 2, 3]) }), 110).unwrap();

        // Второй проход: Соколова в списке больше нет, у Андреева новая должность.
        let second = s.begin_pass("all").unwrap();
        assert_eq!(second, first + 1);
        s.store_page("all", second, &ListPage { offset: 0, people: &[person("Андреев Иван", "andreev@northwind.example", Some("Главный инженер"))], entries: 1, total: Some(1) }, 200).unwrap();
        let end = s.finish_pass("all", second, 201).unwrap();
        assert_eq!((end.members, end.left, end.orphan_files), (1, 1, vec!["000002.jpg".to_string()]));
        let left = s.people("all", "", false, 0, 10).unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].title.as_deref(), Some("Главный инженер"));
        assert_eq!(s.state_number(keys::CATALOG_DIRTY).unwrap(), Some(1));
    }

    #[test]
    fn a_new_page_keeps_what_is_known_about_the_photo() {
        let s = store();
        let pass = s.begin_pass("all").unwrap();
        s.store_page("all", pass, &ListPage { offset: 0, people: &[person("Соколов Пётр", "sokolov@northwind.example", None)], entries: 1, total: None }, 100).unwrap();
        s.finish_pass("all", pass, 101).unwrap();
        s.set_photo(1, Some(&PhotoFile { file: "000001.jpg", width: 648, height: 648, bytes: 50_000, thumb: Some(&[9, 9]) }), 110).unwrap();

        let pass = s.begin_pass("all").unwrap();
        s.store_page("all", pass, &ListPage { offset: 0, people: &[person("Соколов Пётр Иванович", "sokolov@northwind.example", Some("Директор"))], entries: 1, total: None }, 200).unwrap();
        s.finish_pass("all", pass, 201).unwrap();
        let p = s.person("SOKOLOV@northwind.example ").unwrap().unwrap();
        assert_eq!((p.name.as_deref(), p.photo, p.photo_file.as_deref(), p.photo_width, p.has_thumb), (Some("Соколов Пётр Иванович"), PhotoState::Present, Some("000001.jpg"), Some(648), true));
        assert_eq!(s.thumbs(&["Sokolov@northwind.example".into(), "nobody@northwind.example".into()]).unwrap(), [("sokolov@northwind.example".to_string(), vec![9, 9])]);
    }

    #[test]
    fn photo_queue_takes_the_unasked_first_then_the_stale_each_by_its_own_term() {
        let s = store();
        let pass = s.begin_pass("all").unwrap();
        let mut page: Vec<DirectoryPerson> = (1..=4).map(|i| person(&format!("Человек {i}"), &format!("p{i}@northwind.example"), None)).collect();
        // Список рассылки в адресном списке: фото у него не спрашивается.
        page.push(DirectoryPerson { kind: PersonKind::DistributionList, ..person("Все инженеры", "engineers@northwind.example", None) });
        s.store_page("all", pass, &ListPage { offset: 0, people: &page, entries: 5, total: None }, 100).unwrap();
        s.finish_pass("all", pass, 101).unwrap();
        let queue = |present_before: i64, absent_before: i64, failed_before: i64| -> Vec<i64> {
            s.photo_queue("all", 10, &PhotoDue { present_before, absent_before, failed_before }).unwrap().into_iter().map(|(pk, _)| pk).collect()
        };
        assert_eq!(queue(0, 0, 0), [1, 2, 3, 4]);
        assert_eq!(s.photo_queue("all", 2, &PhotoDue::default()).unwrap().len(), 2);

        s.set_photo(1, Some(&PhotoFile { file: "000001.jpg", width: 96, height: 96, bytes: 10, thumb: None }), 1000).unwrap();
        s.set_photo(2, None, 2000).unwrap();
        s.photo_failed(3, 3000).unwrap();
        // Ответы свежи, сбойный ждёт своего срока: в очереди только тот, кого не спрашивали.
        assert_eq!(queue(500, 500, 2500), [4]);
        // Вышел срок повтора сбойного.
        assert_eq!(queue(500, 500, 3500), [4, 3]);
        // Вышел срок у того, чьё фото есть; у того, чьего фото нет, — свой срок.
        assert_eq!(queue(1500, 500, 2500), [4, 1]);
        assert_eq!(queue(500, 2500, 2500), [4, 2]);
        // Устарело всё: после неспрошенного — давние первыми.
        assert_eq!(queue(1500, 2500, 3500), [4, 1, 2, 3]);

        assert_eq!(s.counts("all").unwrap(), OrgCounts { people: 5, with_photo: 1, no_photo: 1, pending: 2 });
        // Фото пропало на сервере: файл — на уборку, человек остаётся.
        assert_eq!(s.set_photo(1, None, 4000).unwrap().as_deref(), Some("000001.jpg"));
        assert_eq!(s.person("p1@northwind.example").unwrap().unwrap().photo, PhotoState::Absent);
        // Сбойному ответили: счётчик сбоев сброшен, срок повтора его больше не касается.
        assert_eq!(s.set_photo(3, Some(&PhotoFile { file: "000003.jpg", width: 64, height: 64, bytes: 5, thumb: None }), 5000).unwrap(), None);
        assert_eq!(queue(0, 0, 9000), [4]);
    }

    #[test]
    fn list_totals_are_asked_once_and_forgotten_with_a_new_list_of_lists() {
        let s = store();
        assert_eq!(s.lists_without_total(10).unwrap(), ["all", "dept"]);
        assert_eq!(s.lists_without_total(1).unwrap(), ["all"]);
        s.set_list_total("all", Some(429)).unwrap();
        // Сервер числа не назвал: список больше не спрашивается, числа у него нет.
        s.set_list_total("dept", None).unwrap();
        assert!(s.lists_without_total(10).unwrap().is_empty());
        let totals: Vec<Option<i64>> = s.lists().unwrap().into_iter().map(|l| l.total).collect();
        assert_eq!(totals, [Some(429), None]);

        // Проход по списку без числа от сервера: числом становится состав.
        let pass = s.begin_pass("dept").unwrap();
        s.store_page("dept", pass, &ListPage { offset: 0, people: &[person("Соколов Пётр", "sokolov@northwind.example", None)], entries: 1, total: None }, 20).unwrap();
        s.finish_pass("dept", pass, 21).unwrap();
        assert_eq!(s.list("dept").unwrap().unwrap().total, Some(1));

        // Перечень списков пришёл заново: числа спросят снова.
        s.replace_lists(&[("all".into(), "Все пользователи".into(), 1002), ("dept".into(), "Отдел".into(), 1010)], 30).unwrap();
        assert_eq!(s.lists_without_total(10).unwrap(), ["all", "dept"]);
    }

    #[test]
    fn an_abandoned_pass_keeps_everyone() {
        let s = store();
        let pass = s.begin_pass("all").unwrap();
        let page: Vec<DirectoryPerson> = (1..=3).map(|i| person(&format!("Человек {i}"), &format!("p{i}@northwind.example"), None)).collect();
        s.store_page("all", pass, &ListPage { offset: 0, people: &page, entries: 3, total: Some(3) }, 100).unwrap();
        s.finish_pass("all", pass, 101).unwrap();
        s.set_state(keys::CATALOG_DIRTY, None).unwrap();

        let pass = s.begin_pass("all").unwrap();
        s.store_page("all", pass, &ListPage { offset: 0, people: &page[..1], entries: 1, total: Some(3) }, 200).unwrap();
        assert_eq!(s.pass_seen("all", pass).unwrap(), 1);
        s.abandon_pass("all", 201).unwrap();
        let list = s.list("all").unwrap().unwrap();
        assert_eq!((list.loaded, list.next_offset, list.listed_at), (3, None, Some(201)));
        assert_eq!(s.state_number(keys::CATALOG_DIRTY).unwrap(), Some(1));
    }

    #[test]
    fn search_ignores_case_and_matches_every_word() {
        let s = store();
        let pass = s.begin_pass("all").unwrap();
        let page = [
            person("Соколов Пётр", "sokolov@northwind.example", Some("Директор по развитию")),
            person("Соколова Анна", "anna@northwind.example", Some("Бухгалтер")),
            person("100%_ный", "odd@northwind.example", None),
        ];
        s.store_page("all", pass, &ListPage { offset: 0, people: &page, entries: 3, total: None }, 100).unwrap();
        s.finish_pass("all", pass, 101).unwrap();
        s.set_photo(2, Some(&PhotoFile { file: "000002.jpg", width: 96, height: 96, bytes: 10, thumb: None }), 110).unwrap();
        let names = |q: &str, photo: bool| -> Vec<String> { s.people("all", q, photo, 0, 10).unwrap().into_iter().filter_map(|p| p.name).collect() };
        assert_eq!(names("СОКОЛОВ", false), ["Соколов Пётр", "Соколова Анна"]);
        assert_eq!(names("петр директор", false), ["Соколов Пётр"]);
        assert_eq!(names("anna@", false), ["Соколова Анна"]);
        assert_eq!(names("соколов", true), ["Соколова Анна"]);
        assert_eq!(names("%", false), ["100%_ный"]);
        assert_eq!(names("_", false), ["100%_ный"]);
        assert_eq!(s.people_count("all", "соколов", false).unwrap(), 2);
        assert_eq!(s.people("all", "", false, 1, 1).unwrap()[0].email, "anna@northwind.example");
        assert_eq!(s.people("dept", "", false, 0, 10).unwrap().len(), 0);
    }

    #[test]
    fn a_newer_schema_is_refused() {
        let dir = std::env::temp_dir().join(format!("aiowa-org-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(DB_FILE);
        let _ = std::fs::remove_file(&path);
        {
            let s = OrgStore::open(&path).unwrap();
            assert_eq!(s.dir(), dir.join(DIR));
            s.with_conn(|c| Ok(c.execute_batch("PRAGMA user_version = 99;")?)).unwrap();
        }
        assert!(matches!(OrgStore::open(&path), Err(StoreError::SchemaMismatch { found: 99, expected: SCHEMA_VERSION })));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
