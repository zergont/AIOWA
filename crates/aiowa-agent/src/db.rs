//! База агента `agent.db` (`docs/agent-design.md` § 8): разговоры и сообщения, сохранённые
//! результаты инструментов, пометки подготовленных писем, журнал, память (заметки с версиями —
//! работа с ними в модуле `memory`) и напоминания (модуль `schedule`).
//!
//! Файл лежит рядом с `mail.db`, но схема своя и почтовую не трогает. В базе — содержимое писем:
//! требования к файлу те же, что к `mail.db`.
//!
//! Журнал только дополняется (БТ-4.2): менять строки не даёт триггер, удалить можно лишь строки
//! старше срока хранения (`meta.journal_keep_days`, по умолчанию год).

use aiowa_ai::turn::{Part, TurnMessage};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::Value;
use std::collections::HashSet;
use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Версия схемы `agent.db` (`PRAGMA user_version`).
pub const SCHEMA_VERSION: i64 = 4;

const SCHEMA_V1: &str = "
CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT NOT NULL) WITHOUT ROWID;
INSERT INTO meta(key, value) VALUES ('journal_keep_days', '365');

CREATE TABLE conversations(
    id INTEGER PRIMARY KEY,
    created_ms INTEGER NOT NULL,
    updated_ms INTEGER NOT NULL,
    title TEXT NOT NULL DEFAULT '',
    -- idle — ждёт пользователя; running — идёт ход; interrupted — ход оборван (отмена, закрытие, сбой)
    state TEXT NOT NULL DEFAULT 'idle',
    step INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE messages(
    id INTEGER PRIMARY KEY,
    conversation_id INTEGER NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
    created_ms INTEGER NOT NULL,
    -- user, assistant, tool; note — служебное сообщение AIOWA модели (идёт как сообщение пользователя)
    role TEXT NOT NULL,
    -- сообщение в том виде, в каком оно уходит модели (JSON `TurnMessage`)
    body TEXT NOT NULL,
    result_id INTEGER,
    collapsed INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX messages_conversation ON messages(conversation_id, id);

CREATE TABLE results(
    id INTEGER PRIMARY KEY,
    conversation_id INTEGER NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
    created_ms INTEGER NOT NULL,
    tool TEXT NOT NULL,
    args TEXT NOT NULL,
    text TEXT NOT NULL,
    images TEXT NOT NULL DEFAULT '[]',
    is_error INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX results_conversation ON results(conversation_id, id);

CREATE TABLE drafts(
    draft_id TEXT PRIMARY KEY,
    conversation_id INTEGER NOT NULL,
    reference_message_id INTEGER,
    created_ms INTEGER NOT NULL,
    updated_ms INTEGER NOT NULL,
    marks TEXT NOT NULL DEFAULT '[]',
    sources TEXT NOT NULL DEFAULT '[]'
) WITHOUT ROWID;

CREATE TABLE journal(
    id INTEGER PRIMARY KEY,
    at_ms INTEGER NOT NULL,
    conversation_id INTEGER,
    kind TEXT NOT NULL,
    data TEXT NOT NULL
);
CREATE INDEX journal_conversation ON journal(conversation_id, id);
CREATE TRIGGER journal_no_update BEFORE UPDATE ON journal
BEGIN SELECT RAISE(ABORT, 'журнал агента только дополняется'); END;
CREATE TRIGGER journal_keep BEFORE DELETE ON journal
WHEN OLD.at_ms > (CAST(strftime('%s', 'now') AS INTEGER)
    - COALESCE((SELECT CAST(value AS INTEGER) FROM meta WHERE key = 'journal_keep_days'), 365) * 86400) * 1000
BEGIN SELECT RAISE(ABORT, 'строки журнала агента удаляются только после срока хранения'); END;
";

/// Схема 2 (шаг А4): память агента. Заметка — документ Markdown; каждое изменение — новая версия,
/// прежние остаются в `note_versions`.
const SCHEMA_V2: &str = "
CREATE TABLE notes(
    id INTEGER PRIMARY KEY,
    -- название, как его видит владелец; key — оно же, приведённое для сравнения
    name TEXT NOT NULL,
    key TEXT NOT NULL UNIQUE,
    -- одна строка для оглавления
    description TEXT NOT NULL DEFAULT '',
    body TEXT NOT NULL,
    -- owner — со слов владельца или его рукой; mail — сведения из писем (модели подаются недоверенными)
    kind TEXT NOT NULL,
    version INTEGER NOT NULL,
    created_ms INTEGER NOT NULL,
    updated_ms INTEGER NOT NULL,
    -- убрана: история версий остаётся, запись под тем же названием её возвращает
    deleted INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE note_versions(
    note_id INTEGER NOT NULL REFERENCES notes(id) ON DELETE CASCADE,
    version INTEGER NOT NULL,
    at_ms INTEGER NOT NULL,
    -- agent — инструмент агента; owner — правка в окне или загрузка из файла
    author TEXT NOT NULL,
    -- write, append, replace, edit, restore, undo, delete, import
    op TEXT NOT NULL,
    name TEXT NOT NULL,
    description TEXT NOT NULL,
    body TEXT NOT NULL,
    kind TEXT NOT NULL,
    deleted INTEGER NOT NULL DEFAULT 0,
    -- источник записи (JSON): со слов владельца с цитатой, письмо с номером, правка в окне, файл
    source TEXT NOT NULL DEFAULT '{}',
    PRIMARY KEY(note_id, version)
) WITHOUT ROWID;
";

/// Схема 3 (шаг А5): разговор исполнителя — дочерний у разговора, чей шаг его запустил. В списке
/// разговоров его нет; удаляется вместе с родителем.
const SCHEMA_V3: &str = "
ALTER TABLE conversations ADD COLUMN parent INTEGER REFERENCES conversations(id) ON DELETE CASCADE;
CREATE INDEX conversations_parent ON conversations(parent) WHERE parent IS NOT NULL;
";

/// Схема 4 (шаг А6): напоминания и их запуски. Разговор, начатый напоминанием, помнит его номер.
const SCHEMA_V4: &str = "
CREATE TABLE schedules(
    -- номер не достаётся другому напоминанию после удаления: по нему о напоминании говорят с владельцем
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    created_ms INTEGER NOT NULL,
    updated_ms INTEGER NOT NULL,
    -- agent — поставил агент по просьбе владельца; owner — владелец в окне
    author TEXT NOT NULL,
    -- разговор, в котором поставлено (у поставленных в окне его нет)
    conversation_id INTEGER,
    -- задача: что агент сделает, когда напоминание сработает
    task TEXT NOT NULL,
    -- письмо, к которому относится напоминание
    message_id INTEGER,
    -- once — разовое (at_ms); repeat — по дням недели: time_min — минуты от полуночи по часам
    -- компьютера, days — биты дней с понедельника
    kind TEXT NOT NULL,
    at_ms INTEGER,
    time_min INTEGER,
    days INTEGER,
    -- active — ждёт срока; done — разовое сработало; cancelled — отменено
    state TEXT NOT NULL DEFAULT 'active',
    -- ближайший срок; NULL — больше не сработает
    next_ms INTEGER
);
CREATE INDEX schedules_next ON schedules(next_ms) WHERE state = 'active';

CREATE TABLE schedule_runs(
    id INTEGER PRIMARY KEY,
    schedule_id INTEGER NOT NULL REFERENCES schedules(id) ON DELETE CASCADE,
    -- срок, к которому относится запуск, и когда запуск начался на самом деле
    due_ms INTEGER NOT NULL,
    started_ms INTEGER NOT NULL,
    finished_ms INTEGER,
    -- сколько сроков пропущено до этого запуска (программа была закрыта)
    missed INTEGER NOT NULL DEFAULT 0,
    conversation_id INTEGER,
    -- чем кончился ход: код, как у хода агента; not_ready — агент был не готов; пусто — запуск оборван
    outcome TEXT
);
CREATE INDEX schedule_runs_schedule ON schedule_runs(schedule_id, id);

ALTER TABLE conversations ADD COLUMN schedule INTEGER;
";

/// Переходы схемы после первой: номер версии и что выполнить.
const MIGRATIONS: &[(i64, &str)] = &[(2, SCHEMA_V2), (3, SCHEMA_V3), (4, SCHEMA_V4)];

/// Разговор и разговоры его исполнителей: условие для `conversation_id` с параметром `?1`.
const FAMILY: &str = "(conversation_id = ?1 OR conversation_id IN (SELECT id FROM conversations WHERE parent = ?1))";

#[derive(Debug, thiserror::Error)]
pub enum DbError {
    #[error("база агента: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("база агента: {0}")]
    Json(#[from] serde_json::Error),
    #[error("базу агента создала более новая AIOWA (схема {found}, эта версия знает {expected})")]
    Newer { found: i64, expected: i64 },
    #[error("база агента: замок хода: {0}")]
    Lock(std::io::Error),
}

pub type DbResult<T> = Result<T, DbError>;

/// Состояние разговора.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConversationState {
    Idle,
    Running,
    Interrupted,
}

impl ConversationState {
    pub fn code(self) -> &'static str {
        match self {
            ConversationState::Idle => "idle",
            ConversationState::Running => "running",
            ConversationState::Interrupted => "interrupted",
        }
    }

    fn parse(s: &str) -> Self {
        match s {
            "running" => ConversationState::Running,
            "interrupted" => ConversationState::Interrupted,
            _ => ConversationState::Idle,
        }
    }
}

/// Сообщение разговора из базы.
#[derive(Debug, Clone, PartialEq)]
pub struct StoredMessage {
    pub id: i64,
    pub role: String,
    pub message: TurnMessage,
    pub result_id: Option<i64>,
    pub collapsed: bool,
}

/// Сохранённый результат инструмента целиком.
#[derive(Debug, Clone, PartialEq)]
pub struct StoredResult {
    pub id: i64,
    pub tool: String,
    pub args: String,
    pub text: String,
    pub images: Vec<Part>,
    pub is_error: bool,
}

/// Сохранённый результат без текста — для ленты окна.
#[derive(Debug, Clone, PartialEq)]
pub struct ResultBrief {
    pub id: i64,
    pub tool: String,
    pub is_error: bool,
    /// Длина текста результата, символов.
    pub chars: i64,
    /// Сколько картинок сохранено с результатом.
    pub images: i64,
    /// Текст — только у инструментов, для которых его просили.
    pub text: Option<String>,
}

/// Запись о письме, подготовленном агентом.
#[derive(Debug, Clone, PartialEq)]
pub struct StoredDraft {
    pub draft_id: String,
    pub conversation_id: i64,
    pub reference_message_id: Option<i64>,
    pub marks: Value,
    pub sources: Value,
}

/// Строка журнала.
#[derive(Debug, Clone, PartialEq)]
pub struct JournalRow {
    pub id: i64,
    pub at_ms: i64,
    pub kind: String,
    pub data: Value,
}

/// Разговор в списке окна.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConversationRow {
    pub id: i64,
    pub title: String,
    pub state: ConversationState,
    /// Шаг, на котором идёт или оборвался ход.
    pub step: i64,
    pub created_ms: i64,
    pub updated_ms: i64,
    /// Напоминание, которое начало этот разговор (ход без владельца).
    pub schedule: Option<i64>,
}

pub struct Db {
    conn: Mutex<Connection>,
    /// Каталог замков идущих ходов рядом с файлом базы; у базы в памяти его нет.
    locks: Option<PathBuf>,
    /// Ходы, идущие в этом процессе.
    held: Arc<Mutex<HashSet<i64>>>,
}

/// Идущий ход: пока значение живо, разговор занят — и для этого процесса, и для соседнего
/// (окно и запуск `--agent-run` работают с одной базой). Замок — файл, запертый средствами
/// системы: если процесс упал, система отпирает его сама, и разговор перестаёт считаться идущим.
pub struct TurnGuard {
    conversation: i64,
    held: Arc<Mutex<HashSet<i64>>>,
    _file: Option<File>,
}

impl Drop for TurnGuard {
    fn drop(&mut self) {
        self.held.lock().unwrap_or_else(|p| p.into_inner()).remove(&self.conversation);
    }
}

pub(crate) fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

impl Db {
    /// Открыть базу агента; нет файла — создать. Разговоры, оставшиеся «в работе» от запуска,
    /// которого уже нет, помечаются оборванными (§ 4.3); ход, идущий в соседнем процессе, не
    /// трогается.
    pub fn open(path: &Path) -> DbResult<Self> {
        let mut locks = path.as_os_str().to_owned();
        locks.push(".locks");
        Self::init(Connection::open(path)?, Some(PathBuf::from(locks)))
    }

    pub fn open_in_memory() -> DbResult<Self> {
        Self::init(Connection::open_in_memory()?, None)
    }

    fn init(conn: Connection, locks: Option<PathBuf>) -> DbResult<Self> {
        conn.busy_timeout(std::time::Duration::from_secs(10))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        let found: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if found > SCHEMA_VERSION {
            return Err(DbError::Newer { found, expected: SCHEMA_VERSION });
        }
        if found < 1 {
            conn.execute_batch(&format!("BEGIN;{SCHEMA_V1}PRAGMA user_version = 1;COMMIT;"))?;
        }
        for (version, sql) in MIGRATIONS.iter().filter(|(v, _)| found < *v) {
            // Базу мог успеть обновить сосед (окно и запуск без окна открывают её одновременно).
            conn.execute_batch("BEGIN IMMEDIATE")?;
            let now: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
            let done = if now < *version { conn.execute_batch(&format!("{sql}PRAGMA user_version = {version};")) } else { Ok(()) };
            match done {
                Ok(()) => conn.execute_batch("COMMIT")?,
                Err(e) => {
                    let _ = conn.execute_batch("ROLLBACK");
                    return Err(e.into());
                }
            }
        }
        let db = Self { conn: Mutex::new(conn), locks, held: Arc::new(Mutex::new(HashSet::new())) };
        db.recover()?;
        Ok(db)
    }

    fn lock_path(&self, conversation: i64) -> Option<PathBuf> {
        self.locks.as_ref().map(|dir| dir.join(format!("{conversation}.lock")))
    }

    /// Идёт ли ход разговора — в этом процессе или в соседнем.
    pub fn turn_alive(&self, conversation: i64) -> bool {
        if self.held.lock().unwrap_or_else(|p| p.into_inner()).contains(&conversation) {
            return true;
        }
        let Some(path) = self.lock_path(conversation) else { return false };
        match OpenOptions::new().read(true).write(true).open(&path) {
            // Файл заперт соседним процессом — ход идёт. Запереть удалось — хозяина нет.
            Ok(file) => matches!(file.try_lock(), Err(TryLockError::WouldBlock)),
            Err(_) => false,
        }
    }

    /// Разговоры «в работе», чей ход уже никто не ведёт, — в оборванные. Сколько таких нашлось.
    pub fn recover(&self) -> DbResult<usize> {
        let running: Vec<i64> = self.with(|c| {
            let mut st = c.prepare("SELECT id FROM conversations WHERE state = 'running'")?;
            let rows = st.query_map([], |r| r.get(0))?;
            Ok(rows.collect::<rusqlite::Result<Vec<i64>>>()?)
        })?;
        let dead: Vec<i64> = running.into_iter().filter(|id| !self.turn_alive(*id)).collect();
        for id in &dead {
            self.with(|c| Ok(c.execute("UPDATE conversations SET state = 'interrupted', updated_ms = ?2 WHERE id = ?1 AND state = 'running'", params![id, now_ms()])?))?;
            if let Some(path) = self.lock_path(*id) {
                let _ = std::fs::remove_file(path);
            }
        }
        Ok(dead.len())
    }

    /// Начать ход: `None` — разговор занят (ход идёт здесь или в соседнем процессе). Разговор
    /// становится «в работе»; конечное состояние ставит тот, кто ведёт ход (`conversation_set`).
    pub fn turn_begin(&self, conversation: i64) -> DbResult<Option<TurnGuard>> {
        {
            let mut held = self.held.lock().unwrap_or_else(|p| p.into_inner());
            if !held.insert(conversation) {
                return Ok(None);
            }
        }
        let mut guard = TurnGuard { conversation, held: self.held.clone(), _file: None };
        if let Some(path) = self.lock_path(conversation) {
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir).map_err(DbError::Lock)?;
            }
            let file = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(&path).map_err(DbError::Lock)?;
            match file.try_lock() {
                Ok(()) => guard._file = Some(file),
                Err(TryLockError::WouldBlock) => return Ok(None),
                Err(TryLockError::Error(e)) => return Err(DbError::Lock(e)),
            }
        }
        self.conversation_set(conversation, ConversationState::Running, 0)?;
        Ok(Some(guard))
    }

    pub(crate) fn with<T>(&self, f: impl FnOnce(&Connection) -> DbResult<T>) -> DbResult<T> {
        f(&self.conn.lock().unwrap_or_else(|p| p.into_inner()))
    }

    /// Несколько действий одной пишущей транзакцией: прочитанное в ней не изменит ни другой поток,
    /// ни соседний процесс, пока она не закончена. Отказ — откат.
    pub(crate) fn tx<T>(&self, f: impl FnOnce(&Connection) -> DbResult<T>) -> DbResult<T> {
        self.with(|c| {
            c.execute_batch("BEGIN IMMEDIATE")?;
            match f(c) {
                Ok(v) => {
                    c.execute_batch("COMMIT")?;
                    Ok(v)
                }
                Err(e) => {
                    let _ = c.execute_batch("ROLLBACK");
                    Err(e)
                }
            }
        })
    }

    // --- разговоры ---------------------------------------------------------------------------

    pub fn conversation_new(&self, title: &str) -> DbResult<i64> {
        self.with(|c| {
            let now = now_ms();
            c.execute("INSERT INTO conversations(created_ms, updated_ms, title) VALUES (?1, ?1, ?2)", params![now, title])?;
            Ok(c.last_insert_rowid())
        })
    }

    /// Разговор исполнителя: дочерний у `parent`. В список разговоров не попадает.
    pub fn conversation_child(&self, parent: i64, title: &str) -> DbResult<i64> {
        self.with(|c| {
            let now = now_ms();
            c.execute("INSERT INTO conversations(created_ms, updated_ms, title, parent) VALUES (?1, ?1, ?2, ?3)", params![now, title, parent])?;
            Ok(c.last_insert_rowid())
        })
    }

    /// Разговор, начатый напоминанием: ход в нём идёт без владельца.
    pub fn conversation_scheduled(&self, title: &str, schedule: i64) -> DbResult<i64> {
        self.with(|c| {
            let now = now_ms();
            c.execute("INSERT INTO conversations(created_ms, updated_ms, title, schedule) VALUES (?1, ?1, ?2, ?3)", params![now, title, schedule])?;
            Ok(c.last_insert_rowid())
        })
    }

    /// Разговоры исполнителей, запущенных из разговора, по порядку.
    pub fn conversation_children(&self, parent: i64) -> DbResult<Vec<i64>> {
        self.with(|c| {
            let mut st = c.prepare("SELECT id FROM conversations WHERE parent = ?1 ORDER BY id")?;
            let rows = st.query_map([parent], |r| r.get(0))?;
            Ok(rows.collect::<rusqlite::Result<Vec<i64>>>()?)
        })
    }

    pub fn conversation_state(&self, id: i64) -> DbResult<Option<(ConversationState, i64)>> {
        self.with(|c| Ok(c.query_row("SELECT state, step FROM conversations WHERE id = ?1", [id], |r| Ok((ConversationState::parse(&r.get::<_, String>(0)?), r.get(1)?))).optional()?))
    }

    pub fn conversation_set(&self, id: i64, state: ConversationState, step: usize) -> DbResult<()> {
        self.with(|c| {
            c.execute("UPDATE conversations SET state = ?2, step = ?3, updated_ms = ?4 WHERE id = ?1", params![id, state.code(), step as i64, now_ms()])?;
            Ok(())
        })
    }

    /// Разговоры владельца, свежие первыми (разговоров исполнителей здесь нет). Заодно замечает
    /// ходы, оборванные вместе со своим процессом.
    pub fn conversations(&self) -> DbResult<Vec<ConversationRow>> {
        self.recover()?;
        self.with(|c| {
            let mut st = c.prepare("SELECT id, title, state, step, created_ms, updated_ms, schedule FROM conversations WHERE parent IS NULL ORDER BY updated_ms DESC, id DESC")?;
            let rows = st.query_map([], |r| Ok(ConversationRow { id: r.get(0)?, title: r.get(1)?, state: ConversationState::parse(&r.get::<_, String>(2)?), step: r.get(3)?, created_ms: r.get(4)?, updated_ms: r.get(5)?, schedule: r.get(6)? }))?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    pub fn conversation(&self, id: i64) -> DbResult<Option<ConversationRow>> {
        Ok(self.conversations()?.into_iter().find(|c| c.id == id))
    }

    pub fn conversation_rename(&self, id: i64, title: &str) -> DbResult<bool> {
        self.with(|c| Ok(c.execute("UPDATE conversations SET title = ?2 WHERE id = ?1", params![id, title])? > 0))
    }

    /// Удалить разговор с сообщениями и сохранёнными результатами. Идущий ход не удаляется
    /// (`false`). Журнал и пометки подготовленных писем остаются: журнал только дополняется, а
    /// пометка нужна письму до отправки.
    pub fn conversation_delete(&self, id: i64) -> DbResult<bool> {
        if self.turn_alive(id) {
            return Ok(false);
        }
        self.with(|c| Ok(c.execute("DELETE FROM conversations WHERE id = ?1", [id])? > 0))
    }

    // --- настройки агента в его базе ---------------------------------------------------------

    pub fn meta_get(&self, key: &str) -> DbResult<Option<String>> {
        self.with(|c| Ok(c.query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0)).optional()?))
    }

    pub fn meta_set(&self, key: &str, value: &str) -> DbResult<()> {
        self.with(|c| {
            c.execute("INSERT INTO meta(key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value", params![key, value])?;
            Ok(())
        })
    }

    // --- сообщения ---------------------------------------------------------------------------

    pub fn message_add(&self, conversation: i64, role: &str, message: &TurnMessage, result_id: Option<i64>) -> DbResult<i64> {
        let body = serde_json::to_string(message)?;
        self.with(|c| {
            c.execute("INSERT INTO messages(conversation_id, created_ms, role, body, result_id) VALUES (?1, ?2, ?3, ?4, ?5)", params![conversation, now_ms(), role, body, result_id])?;
            Ok(c.last_insert_rowid())
        })
    }

    /// Заменить сообщение его свёрнутым видом (полный результат остаётся в `results`).
    pub fn message_collapse(&self, id: i64, message: &TurnMessage) -> DbResult<()> {
        let body = serde_json::to_string(message)?;
        self.with(|c| {
            c.execute("UPDATE messages SET body = ?2, collapsed = 1 WHERE id = ?1", params![id, body])?;
            Ok(())
        })
    }

    pub fn messages(&self, conversation: i64) -> DbResult<Vec<StoredMessage>> {
        self.with(|c| {
            let mut st = c.prepare("SELECT id, role, body, result_id, collapsed FROM messages WHERE conversation_id = ?1 ORDER BY id")?;
            let rows = st.query_map([conversation], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, Option<i64>>(3)?, r.get::<_, i64>(4)?)))?;
            let mut out = Vec::new();
            for row in rows {
                let (id, role, body, result_id, collapsed) = row?;
                out.push(StoredMessage { id, role, message: serde_json::from_str(&body)?, result_id, collapsed: collapsed != 0 });
            }
            Ok(out)
        })
    }

    /// Сообщения разговора для ленты окна: у результатов инструментов, сохранённых целиком в
    /// `results`, — только номер вызова, без текста и картинок. Лента перечитывается на каждом шаге
    /// хода, а в сообщениях лежат страницы вложений картинками.
    pub fn messages_light(&self, conversation: i64) -> DbResult<Vec<StoredMessage>> {
        self.with(|c| {
            let mut st = c.prepare(
                "SELECT id, role, result_id, collapsed,
                        CASE WHEN role = 'tool' AND result_id IS NOT NULL
                             THEN json_object('role', 'tool', 'call_id', json_extract(body, '$.call_id'), 'name', json_extract(body, '$.name'), 'parts', json_array())
                             ELSE body END
                 FROM messages WHERE conversation_id = ?1 ORDER BY id",
            )?;
            let rows = st.query_map([conversation], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<i64>>(2)?, r.get::<_, i64>(3)?, r.get::<_, String>(4)?)))?;
            let mut out = Vec::new();
            for row in rows {
                let (id, role, result_id, collapsed, body) = row?;
                out.push(StoredMessage { id, role, message: serde_json::from_str(&body)?, result_id, collapsed: collapsed != 0 });
            }
            Ok(out)
        })
    }

    // --- результаты инструментов -------------------------------------------------------------

    pub fn result_add(&self, conversation: i64, tool: &str, args: &str, text: &str, images: &[Part], is_error: bool) -> DbResult<i64> {
        let images = serde_json::to_string(images)?;
        self.with(|c| {
            c.execute("INSERT INTO results(conversation_id, created_ms, tool, args, text, images, is_error) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)", params![conversation, now_ms(), tool, args, text, images, is_error as i64])?;
            Ok(c.last_insert_rowid())
        })
    }

    /// Результат этого разговора по номеру.
    pub fn result_get(&self, conversation: i64, id: i64) -> DbResult<Option<StoredResult>> {
        self.with(|c| {
            let row = c
                .query_row("SELECT id, tool, args, text, images, is_error FROM results WHERE conversation_id = ?1 AND id = ?2", params![conversation, id], |r| {
                    Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?, r.get::<_, String>(4)?, r.get::<_, i64>(5)?))
                })
                .optional()?;
            Ok(match row {
                Some((id, tool, args, text, images, is_error)) => Some(StoredResult { id, tool, args, text, images: serde_json::from_str(&images)?, is_error: is_error != 0 }),
                None => None,
            })
        })
    }

    /// Первый результат разговора или его исполнителей, в тексте которого встречается строка (без
    /// учёта регистра латиницы — ищутся адреса и имена файлов): номер, инструмент, аргументы и
    /// текст. Итог исполнителя (`spawn_agent`) — пересказ: раньше него ищется то, что читалось само.
    pub fn result_find(&self, conversation: i64, needle: &str) -> DbResult<Option<StoredResult>> {
        let needle = needle.to_ascii_lowercase();
        if needle.is_empty() {
            return Ok(None);
        }
        let found = self.with(|c| {
            Ok(c.query_row(&format!("SELECT conversation_id, id FROM results WHERE {FAMILY} AND is_error = 0 AND instr(lower(text), ?2) > 0 ORDER BY tool = 'spawn_agent', id LIMIT 1"), params![conversation, needle], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))
                .optional()?)
        })?;
        match found {
            Some((owner, id)) => self.result_get(owner, id),
            None => Ok(None),
        }
    }

    /// Читалось ли письмо в разговоре или его исполнителями: есть ли удачный результат инструмента
    /// почты, где оно названо номером (`"message_id": N` в ответе поиска, письма или беседы). Результаты самой
    /// памяти не в счёт: заметка не может подтвердить собственный источник.
    pub fn result_mentions_message(&self, conversation: i64, message_id: i64) -> DbResult<bool> {
        const KEY: &str = "\"message_id\"";
        let number = message_id.to_string();
        self.with(|c| {
            let mut st = c.prepare(&format!("SELECT text FROM results WHERE {FAMILY} AND is_error = 0 AND tool NOT LIKE 'memory_%' AND tool <> 'spawn_agent' AND instr(text, ?2) > 0 ORDER BY id"))?;
            let rows = st.query_map(params![conversation, KEY], |r| r.get::<_, String>(0))?;
            for text in rows {
                let text = text?;
                for (at, _) in text.match_indices(KEY) {
                    let Some(value) = text[at + KEY.len()..].trim_start().strip_prefix(':') else { continue };
                    // Номер 12 не должен находиться в номере 123.
                    if value.trim_start().strip_prefix(number.as_str()).is_some_and(|rest| !rest.starts_with(|ch: char| ch.is_ascii_digit())) {
                        return Ok(true);
                    }
                }
            }
            Ok(false)
        })
    }

    /// Удачные вызовы чтения писем, бесед, вложений и событий в разговоре и у его исполнителей, по
    /// порядку: инструмент и аргументы. Это «что читалось» у подготовленного письма.
    pub fn results_read(&self, conversation: i64) -> DbResult<Vec<(String, String)>> {
        self.with(|c| {
            let mut st = c.prepare(&format!("SELECT tool, args FROM results WHERE {FAMILY} AND is_error = 0 AND tool IN ('get_conversation', 'get_message', 'get_attachment', 'get_attachment_pages', 'get_event') ORDER BY id"))?;
            let rows = st.query_map([conversation], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
            let mut out: Vec<(String, String)> = Vec::new();
            for row in rows {
                let row = row?;
                if !out.contains(&row) {
                    out.push(row);
                }
            }
            Ok(out)
        })
    }

    /// Тексты всего, что прочитано из почты в разговоре и у его исполнителей: результаты
    /// инструментов почты, итоги исполнителей, заметки памяти. Выдачи поиска в сети здесь нет.
    /// По этим текстам фильтр исходящего ищет дословные отрывки в запросе в сеть (§ 6, п. 8).
    pub fn results_texts(&self, conversation: i64) -> DbResult<Vec<String>> {
        self.with(|c| {
            let mut st = c.prepare(&format!("SELECT text FROM results WHERE {FAMILY} AND is_error = 0 AND tool NOT IN ('web_search', 'read_result') ORDER BY id"))?;
            let rows = st.query_map([conversation], |r| r.get::<_, String>(0))?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// Сведения о сохранённых результатах разговора. Текст отдаётся только у инструментов из
    /// `with_text`: остальным окну хватает размера.
    pub fn results_brief(&self, conversation: i64, with_text: &[&str]) -> DbResult<Vec<ResultBrief>> {
        self.with(|c| {
            let mut st = c.prepare("SELECT id, tool, is_error, length(text), json_array_length(images), text FROM results WHERE conversation_id = ?1 ORDER BY id")?;
            let rows = st.query_map([conversation], |r| {
                let tool: String = r.get(1)?;
                let text = if with_text.contains(&tool.as_str()) { Some(r.get::<_, String>(5)?) } else { None };
                Ok(ResultBrief { id: r.get(0)?, tool, is_error: r.get::<_, i64>(2)? != 0, chars: r.get(3)?, images: r.get::<_, Option<i64>>(4)?.unwrap_or(0), text })
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    // --- письма агента -----------------------------------------------------------------------

    pub fn draft_put(&self, draft: &StoredDraft) -> DbResult<()> {
        self.with(|c| {
            let now = now_ms();
            c.execute(
                "INSERT INTO drafts(draft_id, conversation_id, reference_message_id, created_ms, updated_ms, marks, sources) VALUES (?1, ?2, ?3, ?4, ?4, ?5, ?6)
                 ON CONFLICT(draft_id) DO UPDATE SET marks = excluded.marks, sources = excluded.sources, updated_ms = excluded.updated_ms",
                params![draft.draft_id, draft.conversation_id, draft.reference_message_id, now, draft.marks.to_string(), draft.sources.to_string()],
            )?;
            Ok(())
        })
    }

    pub fn draft_get(&self, draft_id: &str) -> DbResult<Option<StoredDraft>> {
        self.with(|c| {
            let row = c
                .query_row("SELECT draft_id, conversation_id, reference_message_id, marks, sources FROM drafts WHERE draft_id = ?1", [draft_id], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, Option<i64>>(2)?, r.get::<_, String>(3)?, r.get::<_, String>(4)?))
                })
                .optional()?;
            Ok(match row {
                Some((draft_id, conversation_id, reference_message_id, marks, sources)) => Some(StoredDraft { draft_id, conversation_id, reference_message_id, marks: serde_json::from_str(&marks)?, sources: serde_json::from_str(&sources)? }),
                None => None,
            })
        })
    }

    // --- журнал ------------------------------------------------------------------------------

    pub fn journal_add(&self, conversation: Option<i64>, kind: &str, data: &Value) -> DbResult<()> {
        self.with(|c| {
            c.execute("INSERT INTO journal(at_ms, conversation_id, kind, data) VALUES (?1, ?2, ?3, ?4)", params![now_ms(), conversation, kind, data.to_string()])?;
            Ok(())
        })
    }

    pub fn journal(&self, conversation: i64) -> DbResult<Vec<JournalRow>> {
        self.with(|c| {
            let mut st = c.prepare("SELECT id, at_ms, kind, data FROM journal WHERE conversation_id = ?1 ORDER BY id")?;
            let rows = st.query_map([conversation], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?)))?;
            let mut out = Vec::new();
            for row in rows {
                let (id, at_ms, kind, data) = row?;
                out.push(JournalRow { id, at_ms, kind, data: serde_json::from_str(&data)? });
            }
            Ok(out)
        })
    }

    /// Убрать строки журнала старше срока хранения; сколько убрано.
    pub fn journal_sweep(&self) -> DbResult<usize> {
        self.with(|c| {
            let days: i64 = c.query_row("SELECT CAST(value AS INTEGER) FROM meta WHERE key = 'journal_keep_days'", [], |r| r.get(0)).optional()?.unwrap_or(365);
            Ok(c.execute("DELETE FROM journal WHERE at_ms <= ?1", [now_ms() - days.max(1) * 86_400_000 - 1000])?)
        })
    }

    #[cfg(test)]
    pub(crate) fn raw<T>(&self, f: impl FnOnce(&Connection) -> rusqlite::Result<T>) -> rusqlite::Result<T> {
        f(&self.conn.lock().unwrap_or_else(|p| p.into_inner()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn conversation_round_trip() {
        let db = Db::open_in_memory().expect("база");
        let c = db.conversation_new("проба").expect("разговор");
        assert_eq!(db.conversation_state(c).expect("состояние"), Some((ConversationState::Idle, 0)));
        db.conversation_set(c, ConversationState::Running, 3).expect("запись");
        assert_eq!(db.conversation_state(c).expect("состояние"), Some((ConversationState::Running, 3)));
        let r = db.result_add(c, "get_message", "{\"message_id\":5}", "Письмо от IVANOV@Example.com", &[Part::image("image/png", "AAAA")], false).expect("результат");
        let m = db.message_add(c, "tool", &TurnMessage::user("полный текст"), Some(r)).expect("сообщение");
        db.message_collapse(m, &TurnMessage::user("свёрнуто")).expect("свёртка");
        let stored = db.messages(c).expect("сообщения");
        assert_eq!(stored.len(), 1);
        assert_eq!((stored[0].message.clone(), stored[0].result_id, stored[0].collapsed), (TurnMessage::user("свёрнуто"), Some(r), true));
        let found = db.result_find(c, "ivanov@example.com").expect("поиск").expect("найден");
        assert_eq!((found.id, found.tool.as_str(), found.images.len()), (r, "get_message", 1));
        assert_eq!(db.result_find(c, "petrov@example.com").expect("поиск"), None);
        assert_eq!(db.result_get(c + 1, r).expect("чужой разговор"), None);
    }

    #[test]
    fn version_1_base_gets_memory_tables_and_keeps_its_data() {
        let (dir, path) = temp_db("v1");
        let c = {
            let db = Db::open(&path).expect("база");
            let c = db.conversation_new("старый разговор").expect("разговор");
            db.journal_add(Some(c), "user_request", &json!({ "text": "проба" })).expect("журнал");
            // Вернуть базе вид версии 1: ни памяти, ни разговоров исполнителей, ни напоминаний в ней не было.
            db.raw(|conn| conn.execute_batch("DROP TABLE schedule_runs; DROP INDEX schedules_next; DROP TABLE schedules; ALTER TABLE conversations DROP COLUMN schedule; DROP TABLE note_versions; DROP TABLE notes; DROP INDEX conversations_parent; ALTER TABLE conversations DROP COLUMN parent; PRAGMA user_version = 1;")).expect("откат схемы");
            c
        };
        let db = Db::open(&path).expect("обновление");
        assert_eq!(db.raw(|conn| conn.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))).expect("версия"), SCHEMA_VERSION);
        assert_eq!(db.conversation(c).expect("разговор").map(|row| row.title), Some("старый разговор".to_string()));
        assert_eq!(db.journal(c).expect("журнал").len(), 1);
        assert!(db.notes().expect("память").is_empty());
        // Прежний разговор — разговор владельца: у него появился исполнитель, и в списке его нет.
        let child = db.conversation_child(c, "исполнитель").expect("дочерний разговор");
        assert_eq!(db.conversation_children(c).expect("исполнители"), vec![child]);
        assert_eq!(db.conversations().expect("список").iter().map(|row| row.id).collect::<Vec<_>>(), vec![c]);
        // И напоминания: разговор, начатый напоминанием, помнит его номер.
        assert!(crate::schedule::list(&db).expect("напоминания").is_empty());
        let by_schedule = db.conversation_scheduled("по напоминанию", 7).expect("разговор напоминания");
        assert_eq!(db.conversation(by_schedule).expect("разговор").and_then(|row| row.schedule), Some(7));
        assert_eq!(db.conversation(c).expect("разговор").and_then(|row| row.schedule), None);
        // Повторное открытие ничего не ломает; база новее программы не открывается.
        drop(db);
        let db = Db::open(&path).expect("повторное открытие");
        db.raw(|conn| conn.execute_batch("PRAGMA user_version = 99;")).expect("чужая версия");
        drop(db);
        assert!(matches!(Db::open(&path), Err(DbError::Newer { found: 99, .. })));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn executor_reads_belong_to_the_parent_conversation() {
        let db = Db::open_in_memory().expect("база");
        let (parent, other) = (db.conversation_new("разговор").expect("разговор"), db.conversation_new("чужой").expect("разговор"));
        let child = db.conversation_child(parent, "исполнитель").expect("дочерний");
        db.result_add(parent, "spawn_agent", "{}", "Итог: счёт прислал ivanov@example.com, письмо 7 (\"message_id\": 7).", &[], false).expect("итог");
        let read = db.result_add(child, "get_message", "{\"message_id\":7}", "{\"message_id\": 7, \"from\": \"ivanov@example.com\"}", &[], false).expect("чтение");
        // Откуда адрес: письмо, прочитанное исполнителем, а не пересказ в его итоге.
        let found = db.result_find(parent, "ivanov@example.com").expect("поиск").expect("найден");
        assert_eq!((found.id, found.tool.as_str()), (read, "get_message"));
        assert_eq!(db.results_read(parent).expect("что читалось"), vec![("get_message".to_string(), "{\"message_id\":7}".to_string())]);
        assert!(db.result_mentions_message(parent, 7).expect("читалось"));
        // Чужой разговор исполнителя не видит; итог исполнителя сам письма не подтверждает.
        assert_eq!(db.result_find(other, "ivanov@example.com").expect("поиск"), None);
        assert!(db.results_read(other).expect("что читалось").is_empty());
        let lone = db.conversation_new("без исполнителя").expect("разговор");
        db.result_add(lone, "spawn_agent", "{}", "{\"message_id\": 9}", &[], false).expect("итог");
        assert!(!db.result_mentions_message(lone, 9).expect("не читалось"));
        // Разговор исполнителя уходит вместе с родительским.
        assert!(db.conversation_delete(parent).expect("удаление"));
        assert_eq!(db.conversation_state(child).expect("состояние"), None);
    }

    #[test]
    fn letter_counts_as_read_only_when_a_mail_tool_named_it() {
        let db = Db::open_in_memory().expect("база");
        let c = db.conversation_new("").expect("разговор");
        db.result_add(c, "search_mail", "{}", "{\"count\":1,\"messages\":[{\"message_id\":123,\"subject\":\"Счёт\"}]}", &[], false).expect("результат");
        db.result_add(c, "get_message", "{}", "{\n  \"message_id\" : 7,\n  \"text\": \"см. message_id 55\"\n}", &[], false).expect("результат");
        db.result_add(c, "get_message", "{}", "{\"message_id\":40}", &[], true).expect("отказ");
        db.result_add(c, "memory_read", "{}", "Заметка: \"message_id\":77", &[], false).expect("память");
        let read = |id: i64| db.result_mentions_message(c, id).expect("поиск");
        assert!(read(123) && read(7));
        // Часть номера, номер из текста письма, из отказа, из заметки памяти и из чужого разговора — не в счёт.
        assert!(!read(12) && !read(23) && !read(1234) && !read(55) && !read(40) && !read(77));
        assert!(!db.result_mentions_message(c + 1, 123).expect("поиск"));
    }

    #[test]
    fn journal_is_append_only() {
        let db = Db::open_in_memory().expect("база");
        let c = db.conversation_new("").expect("разговор");
        db.journal_add(Some(c), "tool_call", &json!({ "name": "search_mail" })).expect("строка");
        assert!(db.raw(|c| c.execute("UPDATE journal SET kind = 'x'", [])).is_err(), "менять строки нельзя");
        assert!(db.raw(|c| c.execute("DELETE FROM journal", [])).is_err(), "свежие строки не удаляются");
        assert_eq!(db.journal_sweep().expect("уборка"), 0);
        // Строка старше срока хранения удаляется.
        db.raw(|conn| conn.execute("INSERT INTO journal(at_ms, conversation_id, kind, data) VALUES (1000, ?1, 'old', '{}')", [c])).expect("старая строка");
        assert_eq!(db.journal_sweep().expect("уборка"), 1);
        let rows = db.journal(c).expect("журнал");
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].kind.as_str(), &rows[0].data), ("tool_call", &json!({ "name": "search_mail" })));
    }

    fn temp_db(tag: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("aiowa-agent-db-{tag}-{}-{}", std::process::id(), now_ms()));
        std::fs::create_dir_all(&dir).expect("папка");
        let path = dir.join("agent.db");
        (dir, path)
    }

    #[test]
    fn abandoned_turn_becomes_interrupted_on_open() {
        let (dir, path) = temp_db("dead");
        let c = {
            let db = Db::open(&path).expect("база");
            let c = db.conversation_new("").expect("разговор");
            let turn = db.turn_begin(c).expect("замок").expect("свободен");
            db.conversation_set(c, ConversationState::Running, 2).expect("в работе");
            // Процесс «упал»: замок отпущен, а состояние осталось «в работе».
            drop(turn);
            c
        };
        let db = Db::open(&path).expect("повторное открытие");
        assert_eq!(db.conversation_state(c).expect("состояние"), Some((ConversationState::Interrupted, 2)));
        assert!(db.turn_begin(c).expect("замок").is_some(), "оборванный разговор можно продолжить");
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn turn_of_a_neighbour_is_left_alone() {
        let (dir, path) = temp_db("alive");
        // Два подключения к одному файлу — как окно и запуск без окна.
        let window = Db::open(&path).expect("окно");
        let c = window.conversation_new("").expect("разговор");
        let turn = window.turn_begin(c).expect("замок").expect("свободен");
        window.conversation_set(c, ConversationState::Running, 4).expect("шаг");

        let cli = Db::open(&path).expect("сосед");
        assert_eq!(cli.conversation_state(c).expect("состояние"), Some((ConversationState::Running, 4)), "открытие базы соседом ход не обрывает");
        assert!(cli.turn_begin(c).expect("замок").is_none(), "сосед не начнёт ход в занятом разговоре");
        assert!(window.turn_begin(c).expect("замок").is_none(), "и сам хозяин — второй ход тоже");
        assert!(!cli.conversation_delete(c).expect("удаление"), "идущий разговор не удаляется");
        assert_eq!(cli.conversations().expect("список")[0].state, ConversationState::Running);

        // Ход закончен: хозяин ставит состояние и отпускает замок — разговор свободен для обоих.
        window.conversation_set(c, ConversationState::Idle, 4).expect("итог");
        drop(turn);
        let again = cli.turn_begin(c).expect("замок").expect("свободен");
        drop(again);
        // Хозяин исчез, не поставив итог: сосед замечает это при чтении списка.
        assert_eq!(cli.conversations().expect("список")[0].state, ConversationState::Interrupted);
        drop((window, cli));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn conversations_are_listed_renamed_and_deleted() {
        let db = Db::open_in_memory().expect("база");
        let a = db.conversation_new("первый").expect("разговор");
        let b = db.conversation_new("второй").expect("разговор");
        db.message_add(a, "user", &TurnMessage::user("привет"), None).expect("сообщение");
        db.result_add(a, "search_mail", "{}", "текст", &[], false).expect("результат");
        db.journal_add(Some(a), "user_request", &json!({})).expect("журнал");
        db.draft_put(&StoredDraft { draft_id: "d".into(), conversation_id: a, reference_message_id: None, marks: json!([]), sources: json!([]) }).expect("письмо");
        db.raw(|c| c.execute("UPDATE conversations SET updated_ms = updated_ms + 5 WHERE id = ?1", [b])).expect("время");
        let list = db.conversations().expect("список");
        assert_eq!(list.iter().map(|c| (c.id, c.title.as_str())).collect::<Vec<_>>(), [(b, "второй"), (a, "первый")], "свежие первыми");
        assert!(db.conversation_rename(a, "счета").expect("имя"));
        assert_eq!(db.conversation(a).expect("строка").map(|c| c.title), Some("счета".to_string()));
        assert!(!db.conversation_rename(99, "нет").expect("имя"));

        // В памяти замков нет, но ход этого же процесса виден: разговор занят.
        let turn = db.turn_begin(a).expect("замок").expect("свободен");
        assert!(!db.conversation_delete(a).expect("удаление"));
        db.conversation_set(a, ConversationState::Idle, 1).expect("итог");
        drop(turn);
        assert!(db.conversation_delete(a).expect("удаление"));
        assert!(db.messages(a).expect("сообщения").is_empty() && db.result_get(a, 1).expect("результат").is_none(), "сообщения и результаты ушли вместе с разговором");
        assert_eq!(db.journal(a).expect("журнал").len(), 1, "журнал остаётся");
        assert!(db.draft_get("d").expect("письмо").is_some(), "пометки письма остаются до отправки");
    }

    #[test]
    fn settings_live_in_meta() {
        let db = Db::open_in_memory().expect("база");
        assert_eq!(db.meta_get("instructions").expect("чтение"), None);
        db.meta_set("instructions", "Отвечай коротко").expect("запись");
        db.meta_set("instructions", "Отвечай по делу").expect("правка");
        assert_eq!(db.meta_get("instructions").expect("чтение").as_deref(), Some("Отвечай по делу"));
    }

    #[test]
    fn drafts_are_updated_in_place() {
        let db = Db::open_in_memory().expect("база");
        let mut d = StoredDraft { draft_id: "d1".into(), conversation_id: 1, reference_message_id: Some(9), marks: json!([]), sources: json!(["get_message 9"]) };
        db.draft_put(&d).expect("запись");
        d.marks = json!([{ "kind": "new_address", "value": "x@example.com" }]);
        db.draft_put(&d).expect("правка");
        assert_eq!(db.draft_get("d1").expect("чтение"), Some(d));
        assert_eq!(db.draft_get("d2").expect("чтение"), None);
    }
}
