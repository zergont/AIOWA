//! База агента `agent.db` (`docs/agent-design.md` § 8): разговоры и сообщения, сохранённые
//! результаты инструментов, пометки подготовленных писем и журнал.
//!
//! Файл лежит рядом с `mail.db`, но схема своя и почтовую не трогает. В базе — содержимое писем:
//! требования к файлу те же, что к `mail.db`.
//!
//! Журнал только дополняется (БТ-4.2): менять строки не даёт триггер, удалить можно лишь строки
//! старше срока хранения (`meta.journal_keep_days`, по умолчанию год).

use aiowa_ai::turn::{Part, TurnMessage};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::Value;
use std::path::Path;
use std::sync::Mutex;

/// Версия схемы `agent.db` (`PRAGMA user_version`).
pub const SCHEMA_VERSION: i64 = 1;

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

#[derive(Debug, thiserror::Error)]
pub enum DbError {
    #[error("база агента: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("база агента: {0}")]
    Json(#[from] serde_json::Error),
    #[error("базу агента создала более новая AIOWA (схема {found}, эта версия знает {expected})")]
    Newer { found: i64, expected: i64 },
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
    fn code(self) -> &'static str {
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

pub struct Db {
    conn: Mutex<Connection>,
}

pub(crate) fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

impl Db {
    /// Открыть базу агента; нет файла — создать. Разговоры, оставшиеся «в работе» от прежнего
    /// запуска, помечаются оборванными (§ 4.3).
    pub fn open(path: &Path) -> DbResult<Self> {
        Self::init(Connection::open(path)?)
    }

    pub fn open_in_memory() -> DbResult<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> DbResult<Self> {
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
        conn.execute("UPDATE conversations SET state = 'interrupted' WHERE state = 'running'", [])?;
        Ok(Self { conn: Mutex::new(conn) })
    }

    fn with<T>(&self, f: impl FnOnce(&Connection) -> DbResult<T>) -> DbResult<T> {
        f(&self.conn.lock().unwrap_or_else(|p| p.into_inner()))
    }

    // --- разговоры ---------------------------------------------------------------------------

    pub fn conversation_new(&self, title: &str) -> DbResult<i64> {
        self.with(|c| {
            let now = now_ms();
            c.execute("INSERT INTO conversations(created_ms, updated_ms, title) VALUES (?1, ?1, ?2)", params![now, title])?;
            Ok(c.last_insert_rowid())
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

    /// Первый результат разговора, в тексте которого встречается строка (без учёта регистра
    /// латиницы — ищутся адреса и имена файлов): номер, инструмент, аргументы и текст.
    pub fn result_find(&self, conversation: i64, needle: &str) -> DbResult<Option<StoredResult>> {
        let needle = needle.to_ascii_lowercase();
        if needle.is_empty() {
            return Ok(None);
        }
        let id = self.with(|c| Ok(c.query_row("SELECT id FROM results WHERE conversation_id = ?1 AND is_error = 0 AND instr(lower(text), ?2) > 0 ORDER BY id LIMIT 1", params![conversation, needle], |r| r.get::<_, i64>(0)).optional()?))?;
        match id {
            Some(id) => self.result_get(conversation, id),
            None => Ok(None),
        }
    }

    /// Удачные вызовы чтения писем, бесед, вложений и событий в разговоре, по порядку: инструмент
    /// и аргументы. Это «что читалось» у подготовленного письма.
    pub fn results_read(&self, conversation: i64) -> DbResult<Vec<(String, String)>> {
        self.with(|c| {
            let mut st = c.prepare("SELECT tool, args FROM results WHERE conversation_id = ?1 AND is_error = 0 AND tool IN ('get_conversation', 'get_message', 'get_attachment', 'get_attachment_pages', 'get_event') ORDER BY id")?;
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

    #[test]
    fn running_conversations_become_interrupted_on_open() {
        let dir = std::env::temp_dir().join(format!("aiowa-agent-db-{}-{}", std::process::id(), now_ms()));
        std::fs::create_dir_all(&dir).expect("папка");
        let path = dir.join("agent.db");
        let c = {
            let db = Db::open(&path).expect("база");
            let c = db.conversation_new("").expect("разговор");
            db.conversation_set(c, ConversationState::Running, 2).expect("в работе");
            c
        };
        let db = Db::open(&path).expect("повторное открытие");
        assert_eq!(db.conversation_state(c).expect("состояние"), Some((ConversationState::Interrupted, 2)));
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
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
