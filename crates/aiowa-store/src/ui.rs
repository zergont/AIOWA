//! Запросы только на чтение для интерфейса: страницы бесед, письма беседы, тело, получатели.
//! Пагинация keyset: `(last_received_at, conversation_pk)` строго убывают, OFFSET не используется.

use crate::{decompress, ms_ts, ConversationRow, Result, Store, FOLDER_SUBTREE_SQL, HAS_FLAGGED_SQL};
use aiowa_core::{AccountId, BodyType, ItemKind, Participant, RecipientKind};
use jiff::Timestamp;
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::HashMap;

/// Заголовок письма для области чтения.
#[derive(Debug, Clone)]
pub struct MessageHead {
    pub item_pk: i64,
    pub folder_pk: i64,
    pub folder_name: Option<String>,
    pub subject: Option<String>,
    pub from_name: Option<String>,
    pub from_email: Option<String>,
    pub display_to: Option<String>,
    pub received_at: Option<Timestamp>,
    pub sent_at: Option<Timestamp>,
    pub is_read: bool,
    pub is_draft: bool,
    pub has_attachments: bool,
    pub importance: Option<String>,
    pub preview: Option<String>,
    /// 0 тела нет, 1 есть, 2 загрузка не удалась.
    pub body_state: i64,
    /// Флаг «к исполнению» поставлен (`FlagStatus = Flagged`).
    pub is_flagged: bool,
    /// Класс письма: `IPM.Note`, приглашение `IPM.Schedule.Meeting.Request`, отмена
    /// `…Canceled`, ответ участника `…Resp.Pos`/`Neg`/`Tent`.
    pub item_class: Option<String>,
    /// Адреса `Reply-To` письма (`recipients.kind = 4`), как прислал сервер; пусто без заголовка
    /// или пока тело не загружено. Что из них ставить в «Кому» ответа — `aiowa_core::effective_reply_to`.
    pub reply_to: Vec<Participant>,
    /// Последнее действие с письмом: код `PR_LAST_VERB_EXECUTED` (102 ответ, 103 ответ всем,
    /// 104 пересылка) и когда; `None` — не было или сервер не отдал.
    pub last_verb: Option<i64>,
    pub last_verb_at: Option<Timestamp>,
}

/// Тело письма для показа.
#[derive(Debug, Clone)]
pub struct BodyView {
    pub body_type: BodyType,
    /// Текст без цитируемой истории (UniqueBody), как пришёл с сервера, без очистки.
    pub unique: Option<String>,
    /// Полное тело, если загружалось.
    pub full: Option<String>,
    pub text: Option<String>,
    pub is_truncated: bool,
}

#[derive(Debug, Clone)]
pub struct RecipientRow {
    /// 1 to, 2 cc, 3 bcc, 4 Reply-To (`RecipientKind`).
    pub kind: i64,
    pub name: Option<String>,
    pub email: Option<String>,
}

/// Курсор страницы: последняя строка предыдущей страницы.
#[derive(Debug, Clone, Copy)]
pub struct ConversationCursor {
    pub last_received_at: i64,
    pub conversation_pk: i64,
}

/// Письма беседы. `+i.account_id` (унарный плюс) не даёт планировщику взять индекс по учётной
/// записи: статистики в базе нет, и без подсказки он выбирал `items_from_lower (account_id=?)` —
/// перебор всех писем ящика на каждое открытие беседы (0,4 с на 155 тыс. писем в отладочной
/// сборке) вместо `items_conv_folder`. План закреплён тестом `conversation_queries_use_conversation_index`.
fn conversation_messages_sql() -> String {
    format!(
        "{HEAD_SELECT} WHERE i.conversation_pk = ?1 AND +i.account_id = ?2 AND i.deleted = 0
         ORDER BY COALESCE(i.received_at, i.sent_at) DESC, i.item_pk DESC"
    )
}

/// Ключи писем беседы — в том же порядке и с той же подсказкой планировщику: окно зовёт их после
/// каждого события синхронизации.
const CONVERSATION_KEYS_SQL: &str = "SELECT i.item_pk, i.body_state, i.is_read,
        (SELECT COUNT(*) FROM attachments a WHERE a.item_pk = i.item_pk AND a.local_path IS NOT NULL),
        i.flag_status = 'Flagged'
 FROM items i
 WHERE i.conversation_pk = ?1 AND +i.account_id = ?2 AND i.deleted = 0
 ORDER BY COALESCE(i.received_at, i.sent_at) DESC, i.item_pk DESC";

impl ConversationRow {
    /// Курсор страницы, следующей за этой строкой: по числу из базы, у беседы без даты — 0.
    pub fn cursor(&self) -> ConversationCursor {
        ConversationCursor { last_received_at: self.order_ms, conversation_pk: self.conversation_pk }
    }
}

/// Ключ состояния письма в беседе: по нему окно решает, перечитывать ли беседу целиком
/// после синхронизации. Дёшево: один запрос без тел, вложений и файлов.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageKey {
    pub item_pk: i64,
    pub body_state: i64,
    pub is_read: bool,
    /// Вложений с файлом в кэше (по базе, без проверки диска).
    pub cached: i64,
    pub is_flagged: bool,
}

/// Выборка заголовка письма в порядке, который разбирает `head_row`.
const HEAD_SELECT: &str = "SELECT i.item_pk, i.folder_pk, f.display_name, i.subject, i.from_name, i.from_email, i.display_to, i.received_at, i.sent_at,
        i.is_read, i.is_draft, i.has_attachments, i.importance, i.preview, i.body_state, i.flag_status = 'Flagged', i.item_class, i.last_verb, i.last_verb_at
 FROM items i LEFT JOIN folders f ON f.folder_pk = i.folder_pk";

fn head_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<MessageHead> {
    Ok(MessageHead {
        item_pk: r.get(0)?,
        folder_pk: r.get(1)?,
        folder_name: r.get(2)?,
        subject: r.get(3)?,
        from_name: r.get(4)?,
        from_email: r.get(5)?,
        display_to: r.get(6)?,
        received_at: ms_ts(r.get(7)?),
        sent_at: ms_ts(r.get(8)?),
        is_read: r.get::<_, i64>(9)? != 0,
        is_draft: r.get::<_, i64>(10)? != 0,
        has_attachments: r.get::<_, i64>(11)? != 0,
        importance: r.get(12)?,
        preview: r.get(13)?,
        body_state: r.get(14)?,
        is_flagged: r.get::<_, Option<i64>>(15)?.unwrap_or(0) != 0,
        item_class: r.get(16)?,
        reply_to: Vec::new(),
        last_verb: r.get(17)?,
        last_verb_at: ms_ts(r.get(18)?),
    })
}

/// Начало текста самого свежего письма беседы `?1` в папке `?2` (см. `fill_previews`). Тот же
/// текст проверяет на план тест: запрос должен идти по индексу `items_conv_folder`.
const PREVIEW_SQL: &str = "SELECT preview, last_verb, item_class, is_draft FROM items WHERE conversation_pk = ?1 AND folder_pk = ?2 AND deleted = 0
 ORDER BY COALESCE(received_at, sent_at) DESC, item_pk DESC LIMIT 1";

/// Дописывает строкам бесед начало текста самого свежего письма беседы в папке `folder_pk`
/// (третья строка списка). Запрос на строку страницы, а не подзапрос в выборке страницы: так он
/// идёт только для отданных строк и по индексу `items_conv_folder` (беседа, папка) читает лишь
/// письма беседы в этой папке. Тот же порядок, что у `last_received_at` в `conversation_folders`.
pub(crate) fn fill_previews(c: &Connection, folder_pk: i64, rows: &mut [ConversationRow]) -> rusqlite::Result<()> {
    let mut st = c.prepare_cached(PREVIEW_SQL)?;
    for row in rows {
        let latest = st
            .query_row(params![row.conversation_pk, folder_pk], |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, Option<i64>>(1)?, r.get::<_, Option<String>>(2)?, r.get::<_, i64>(3)? != 0)))
            .optional()?;
        row.preview = latest.as_ref().and_then(|(p, ..)| p.clone()).filter(|p| !p.trim().is_empty());
        row.last_verb = latest.as_ref().and_then(|(_, v, ..)| *v);
        row.kind = latest.as_ref().map(|(_, _, class, is_draft)| ItemKind::of(class.as_deref(), *is_draft)).unwrap_or(ItemKind::Mail);
    }
    Ok(())
}

/// «Удалённые» ящика `?1`.
const TRASH_ROOT_SQL: &str = "SELECT folder_pk FROM folders WHERE account_id = ?1 AND distinguished = 'deleteditems' AND deleted = 0";

/// Письма беседы `?1` в папках `?2` (JSON-массив номеров).
const TRASHED_SQL: &str = "SELECT COALESCE(SUM(item_count), 0) FROM conversation_folders WHERE conversation_pk = ?1 AND folder_pk IN (SELECT value FROM json_each(?2))";

/// Есть ли вложения и флаги у писем беседы `?1` вне папок `?2`.
const LIVE_MARKS_SQL: &str = "SELECT COALESCE(MAX(has_attachments), 0), COALESCE(MAX(flag_status = 'Flagged'), 0)
 FROM items WHERE conversation_pk = ?1 AND deleted = 0 AND folder_pk NOT IN (SELECT value FROM json_each(?2))";

/// Папки, чьи письма беседы в папке `folder_pk` не показывают (п. 64): «Удалённые» со всеми
/// вложенными. Сама папка — внутри «Удалённых», или их в ящике нет, — показывается всё. Ответ —
/// JSON-массив номеров для `json_each`.
pub(crate) fn hidden_folders(c: &Connection, account: AccountId, folder_pk: i64) -> rusqlite::Result<String> {
    let root: Option<i64> = c.prepare_cached(TRASH_ROOT_SQL)?.query_row(params![account.0], |r| r.get(0)).optional()?;
    let trash: Vec<i64> = match root {
        Some(root) => c.prepare_cached(FOLDER_SUBTREE_SQL)?.query_map(params![account.0, root], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?,
        None => Vec::new(),
    };
    if trash.contains(&folder_pk) {
        return Ok("[]".into());
    }
    Ok(format!("[{}]", trash.iter().map(i64::to_string).collect::<Vec<_>>().join(",")))
}

/// Убирает из строк бесед то, что пришло из скрытых папок `hidden` (`hidden_folders`): число писем,
/// скрепку и флаг. Область чтения этих писем не показывает, и строка не должна их обещать. Счётчики
/// беседы в базе общие на все папки, поэтому поправка — запросом на строку страницы.
pub(crate) fn drop_hidden(c: &Connection, hidden: &str, rows: &mut [ConversationRow]) -> rusqlite::Result<()> {
    if hidden == "[]" {
        return Ok(());
    }
    let mut trashed = c.prepare_cached(TRASHED_SQL)?;
    let mut marks = c.prepare_cached(LIVE_MARKS_SQL)?;
    for row in rows {
        let n: i64 = trashed.query_row(params![row.conversation_pk, hidden], |r| r.get(0))?;
        if n == 0 {
            continue;
        }
        row.total_count -= n;
        if row.has_attachments || row.has_flagged {
            (row.has_attachments, row.has_flagged) = marks.query_row(params![row.conversation_pk, hidden], |r| Ok((r.get::<_, i64>(0)? != 0, r.get::<_, i64>(1)? != 0)))?;
        }
    }
    Ok(())
}

/// Папки своих писем и их вид: письма в них считаются письмами владельца ящика.
const OWN_FOLDERS_SQL: &str = "SELECT folder_pk, distinguished FROM folders WHERE account_id = ?1 AND distinguished IN ('sentitems', 'drafts', 'outbox')";

/// Строки «Кому» писем беседы `?1` в папке `?2`, свежие первыми (см. `fill_participants`). Идёт по
/// индексу `items_conv_folder`, как и `PREVIEW_SQL`; план закреплён тем же тестом.
const ADDRESSEES_SQL: &str = "SELECT display_to FROM items WHERE conversation_pk = ?1 AND folder_pk = ?2 AND deleted = 0
 ORDER BY COALESCE(received_at, sent_at) DESC, item_pk DESC LIMIT ?3";

/// Письма из списка `?1` с тем, что нужно, чтобы назвать адресатов своего письма (`own_addressees`):
/// строка «Кому», имя и адрес отправителя, вид папки. Унарный плюс оставляет чтение по ключу письма.
const OWN_ADDRESSEES_SQL: &str = "SELECT i.item_pk, i.display_to, i.from_name, lower(COALESCE(i.from_email, '')), f.distinguished
   FROM items i LEFT JOIN folders f ON f.folder_pk = i.folder_pk
  WHERE i.item_pk IN (SELECT value FROM json_each(?1)) AND +i.account_id = ?2";

/// Имена из строк «Кому» (с сервера — через точку с запятой), по порядку и без повторов.
fn addressee_names<'a>(lines: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut to: Vec<String> = Vec::new();
    for name in lines.into_iter().flat_map(|line| line.split(';')).map(str::trim).filter(|name| !name.is_empty()) {
        if !to.iter().any(|seen| seen == name) {
            to.push(name.to_string());
        }
    }
    to
}

/// Отправители писем беседы `?1` во всех папках, кроме скрытых `?3` (`hidden_folders`), свежие
/// первыми: имя, адрес в нижнем регистре, папка.
const PEOPLE_SQL: &str = "SELECT COALESCE(from_name, from_email, CASE WHEN is_draft = 1 THEN display_to END), lower(COALESCE(from_email, '')), folder_pk
 FROM items WHERE conversation_pk = ?1 AND deleted = 0 AND folder_pk NOT IN (SELECT value FROM json_each(?3))
 ORDER BY COALESCE(received_at, sent_at) DESC LIMIT ?2";

/// Дописывает строкам бесед участников (первая строка списка): имена отправителей писем беседы во
/// всех папках, кроме скрытых `hidden` (`hidden_folders`), свежие первыми, без повторов; на беседу
/// читается не больше `per_row` писем.
///
/// В папке чужих писем владелец ящика в список не входит (п. 49): во «Входящих» ищут, от кого
/// письмо, а после своего ответа первым вставало своё имя. Свой ответ там отмечен стрелкой. Своими
/// считаются письма из «Отправленных», «Черновиков» и «Исходящих», письма с адреса из `own` и
/// письма под тем же именем, что у своих в этой беседе. Если кроме владельца в беседе никого нет
/// (письмо самому себе), остаётся он.
///
/// В «Отправленных» и «Исходящих» строка называет адресатов (п. 54): там ищут, кому писали, а все
/// письма — свои. Берутся строки «Кому» писем беседы в этой папке, свежие первыми, без повторов и
/// без самого владельца; письмо только себе называет его. Если строки «Кому» у писем нет — те, кто
/// писал в беседе, как во «Входящих». В «Черновиках» список прежний, с владельцем.
pub(crate) fn fill_participants(c: &Connection, account: AccountId, folder_pk: i64, hidden: &str, own: &[String], per_row: usize, rows: &mut [ConversationRow]) -> rusqlite::Result<()> {
    let own_folders: Vec<(i64, String)> = c.prepare_cached(OWN_FOLDERS_SQL)?.query_map(params![account.0], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
    let here = own_folders.iter().find(|(pk, _)| *pk == folder_pk).map(|(_, kind)| kind.as_str());
    let keep_owner = here == Some("drafts");
    let to_whom = matches!(here, Some("sentitems" | "outbox"));
    let mut people = c.prepare_cached(PEOPLE_SQL)?;
    let mut addressees = c.prepare_cached(ADDRESSEES_SQL)?;
    for row in rows {
        let senders: Vec<(String, String, i64)> = people
            .query_map(params![row.conversation_pk, per_row as i64, hidden], |r| Ok((r.get::<_, Option<String>>(0)?.unwrap_or_default(), r.get::<_, String>(1)?, r.get::<_, i64>(2)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let is_own = |email: &str, folder: i64| own_folders.iter().any(|(pk, _)| *pk == folder) || (!email.is_empty() && own.iter().any(|a| a == email));
        let own_names: Vec<&str> = senders.iter().filter(|(_, email, folder)| is_own(email, *folder)).map(|(name, ..)| name.as_str()).collect();
        let (mut all, mut others): (Vec<String>, Vec<String>) = (Vec::new(), Vec::new());
        for (name, ..) in senders.iter().filter(|(name, ..)| !name.is_empty()) {
            if !all.contains(name) {
                all.push(name.clone());
                if !own_names.contains(&name.as_str()) {
                    others.push(name.clone());
                }
            }
        }
        row.participants = if to_whom {
            let lines: Vec<Option<String>> = addressees.query_map(params![row.conversation_pk, folder_pk, per_row as i64], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
            let to = addressee_names(lines.iter().flatten().map(String::as_str));
            let named: Vec<String> = to.iter().filter(|name| !own_names.contains(&name.as_str())).cloned().collect();
            match (named.is_empty(), to.is_empty(), others.is_empty()) {
                (false, ..) => named,
                (true, false, _) => to,
                (true, true, false) => others,
                (true, true, true) => all,
            }
        } else if keep_owner || others.is_empty() {
            all
        } else {
            others
        };
    }
    Ok(())
}

/// Дописывает заголовкам адреса `Reply-To` из `recipients` (kind 4) отдельным запросом на письмо:
/// заголовков в беседе десятки, строк Reply-To почти никогда нет.
fn fill_reply_to(c: &Connection, heads: &mut [MessageHead]) -> rusqlite::Result<()> {
    let mut st = c.prepare_cached("SELECT name, email FROM recipients WHERE item_pk = ?1 AND kind = ?2 ORDER BY position")?;
    for h in heads {
        h.reply_to = st
            .query_map(params![h.item_pk, RecipientKind::ReplyTo.as_i64()], |r| Ok(Participant { name: r.get(0)?, email: r.get(1)?, routing_type: None }))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
    }
    Ok(())
}

impl Store {
    /// Страница бесед папки, свежие первыми; `after` — курсор предыдущей страницы.
    pub fn conversations_page(&self, account: AccountId, folder_pk: i64, after: Option<ConversationCursor>, limit: usize) -> Result<Vec<ConversationRow>> {
        self.conversations_page_for(account, folder_pk, after, limit, &[])
    }

    /// То же, но со своими адресами владельца ящика (`own`, в нижнем регистре): по ним его письма
    /// узнаются и вне «Отправленных» — см. `fill_participants`.
    pub fn conversations_page_for(&self, account: AccountId, folder_pk: i64, after: Option<ConversationCursor>, limit: usize, own: &[String]) -> Result<Vec<ConversationRow>> {
        self.with_conn(|c| {
            let mut st = c.prepare_cached(&format!(
                "SELECT c.conversation_pk, c.topic, cf.item_count, cf.unread_count, c.item_count, cf.last_received_at, c.has_attachments, {HAS_FLAGGED_SQL}
                 FROM conversation_folders cf JOIN conversations c ON c.conversation_pk = cf.conversation_pk
                 WHERE cf.folder_pk = ?1 AND c.account_id = ?2
                   AND (?3 IS NULL OR cf.last_received_at < ?3 OR (cf.last_received_at = ?3 AND cf.conversation_pk < ?4))
                 ORDER BY cf.last_received_at DESC, cf.conversation_pk DESC LIMIT ?5"
            ))?;
            let mut rows: Vec<ConversationRow> = st
                .query_map(params![folder_pk, account.0, after.map(|a| a.last_received_at), after.map(|a| a.conversation_pk).unwrap_or(i64::MAX), limit as i64], |r| {
                    let order_ms = r.get::<_, Option<i64>>(5)?.unwrap_or(0);
                    Ok(ConversationRow {
                        conversation_pk: r.get(0)?,
                        topic: r.get(1)?,
                        participants: Vec::new(),
                        item_count: r.get(2)?,
                        unread_count: r.get(3)?,
                        total_count: r.get(4)?,
                        // Нулевое время (у элементов беседы нет дат) прячется при показе, а курсор
                        // страниц остаётся числом (`order_ms`): иначе листание встало бы на такой строке.
                        last_received_at: ms_ts(Some(order_ms)).filter(|t| t.as_millisecond() > 0),
                        order_ms,
                        has_attachments: r.get::<_, i64>(6)? != 0,
                        has_flagged: r.get::<_, i64>(7)? != 0,
                        preview: None,
                        last_verb: None,
                        kind: ItemKind::Mail,
                    })
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            let hidden = hidden_folders(c, account, folder_pk)?;
            drop_hidden(c, &hidden, &mut rows)?;
            fill_previews(c, folder_pk, &mut rows)?;
            fill_participants(c, account, folder_pk, &hidden, own, 30, &mut rows)?;
            Ok(rows)
        })
    }

    /// Адресаты своих писем из списка `item_pks` (п. 54): строка выдачи поиска называет их вместо
    /// владельца ящика. Своё письмо — из «Отправленных», «Исходящих» или «Черновиков» либо с адреса
    /// из `own` (в нижнем регистре). Имена — из строки «Кому», без повторов и без самого отправителя;
    /// письмо только себе называет его. Чужих писем и писем без строки «Кому» в ответе нет.
    pub fn own_addressees(&self, account: AccountId, item_pks: &[i64], own: &[String]) -> Result<HashMap<i64, Vec<String>>> {
        if item_pks.is_empty() {
            return Ok(HashMap::new());
        }
        let list = format!("[{}]", item_pks.iter().map(i64::to_string).collect::<Vec<_>>().join(","));
        self.with_conn(|c| {
            type Row = (i64, Option<String>, Option<String>, String, Option<String>);
            let rows: Vec<Row> = c.prepare_cached(OWN_ADDRESSEES_SQL)?.query_map(params![list, account.0], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?.collect::<rusqlite::Result<_>>()?;
            let mut out = HashMap::new();
            for (item_pk, display_to, from_name, from_email, folder_kind) in rows {
                let mine = matches!(folder_kind.as_deref(), Some("sentitems" | "outbox" | "drafts")) || (!from_email.is_empty() && own.contains(&from_email));
                if !mine {
                    continue;
                }
                let to = addressee_names(display_to.as_deref());
                let named: Vec<String> = to.iter().filter(|name| from_name.as_deref() != Some(name.as_str())).cloned().collect();
                let shown = if named.is_empty() { to } else { named };
                if !shown.is_empty() {
                    out.insert(item_pk, shown);
                }
            }
            Ok(out)
        })
    }

    /// Письма беседы во всех папках, новые первыми (как в OWA: свежий ответ сверху).
    /// Запрос — `conversation_messages_sql`: по индексу беседы, а не перебором ящика. Письма из
    /// «Удалённых» — тоже: скрывает их область чтения (п. 64), она же может их показать.
    pub fn conversation_messages(&self, account: AccountId, conversation_pk: i64) -> Result<Vec<MessageHead>> {
        self.with_conn(|c| {
            let mut st = c.prepare_cached(&conversation_messages_sql())?;
            let rows = st.query_map(params![conversation_pk, account.0], head_row)?;
            let mut heads = rows.collect::<std::result::Result<Vec<_>, _>>()?;
            fill_reply_to(c, &mut heads)?;
            Ok(heads)
        })
    }

    /// Ключи писем беседы в том же порядке, что `conversation_messages`.
    pub fn conversation_keys(&self, account: AccountId, conversation_pk: i64) -> Result<Vec<MessageKey>> {
        self.with_conn(|c| {
            let mut st = c.prepare_cached(CONVERSATION_KEYS_SQL)?;
            let rows = st.query_map(params![conversation_pk, account.0], |r| {
                Ok(MessageKey { item_pk: r.get(0)?, body_state: r.get(1)?, is_read: r.get::<_, i64>(2)? != 0, cached: r.get(3)?, is_flagged: r.get::<_, Option<i64>>(4)?.unwrap_or(0) != 0 })
            })?;
            Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
        })
    }

    /// Заголовок одного не удалённого письма (для области чтения после загрузки тела).
    pub fn message_head(&self, item_pk: i64) -> Result<Option<MessageHead>> {
        self.with_conn(|c| {
            let mut st = c.prepare_cached(&format!("{HEAD_SELECT} WHERE i.item_pk = ?1 AND i.deleted = 0"))?;
            let mut head = st.query_row(params![item_pk], head_row).optional()?;
            if let Some(h) = head.as_mut() {
                fill_reply_to(c, std::slice::from_mut(h))?;
            }
            Ok(head)
        })
    }

    /// Тело письма, если загружено.
    pub fn message_body(&self, item_pk: i64) -> Result<Option<BodyView>> {
        self.with_conn(|c| {
            let row = c
                .query_row("SELECT body_type, unique_body, full_body, unique_text, is_truncated FROM bodies WHERE item_pk = ?1", params![item_pk], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, Option<Vec<u8>>>(1)?, r.get::<_, Option<Vec<u8>>>(2)?, r.get::<_, Option<String>>(3)?, r.get::<_, i64>(4)?))
                })
                .optional()?;
            let Some((body_type, unique, full, text, truncated)) = row else { return Ok(None) };
            Ok(Some(BodyView {
                body_type: BodyType::parse(&body_type),
                unique: unique.as_deref().map(decompress).transpose()?,
                full: full.as_deref().map(decompress).transpose()?,
                text,
                is_truncated: truncated != 0,
            }))
        })
    }

    pub fn recipients(&self, item_pk: i64) -> Result<Vec<RecipientRow>> {
        self.with_conn(|c| {
            let mut st = c.prepare_cached("SELECT kind, name, email FROM recipients WHERE item_pk = ?1 ORDER BY kind, position")?;
            let rows = st.query_map(params![item_pk], |r| Ok(RecipientRow { kind: r.get(0)?, name: r.get(1)?, email: r.get(2)? }))?;
            Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
        })
    }

    /// Беседа, к которой относится не удалённое письмо учётной записи; `None` — письма нет или
    /// оно вне бесед.
    pub fn item_conversation(&self, account: AccountId, item_pk: i64) -> Result<Option<i64>> {
        self.with_conn(|c| Ok(c.query_row("SELECT conversation_pk FROM items WHERE item_pk = ?1 AND account_id = ?2 AND deleted = 0", params![item_pk, account.0], |r| r.get::<_, Option<i64>>(0)).optional()?.flatten()))
    }

    /// Папка, в которой лежит письмо (для беседы, собранной из нескольких папок).
    pub fn folder_name(&self, folder_pk: i64) -> Result<Option<String>> {
        self.with_conn(|c| Ok(c.query_row("SELECT display_name FROM folders WHERE folder_pk = ?1", params![folder_pk], |r| r.get(0)).optional()?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aiowa_core::{ConversationId, Folder, FolderId, Importance, ItemChange, ItemId, MessageMeta};

    fn tmp_store(tag: &str) -> Store {
        let dir = std::env::temp_dir().join(format!("aiowa-store-test-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        Store::open(dir.join("mail.db")).unwrap()
    }

    fn folder(name: &str, dist: Option<&str>) -> Folder {
        Folder {
            id: FolderId { id: format!("F-{name}"), change_key: Some("ck".into()) },
            parent_id: None,
            display_name: name.to_string(),
            distinguished: dist.map(String::from),
            folder_class: Some("IPF.Note".into()),
            total_count: 0,
            unread_count: 0,
            child_folder_count: 0,
        }
    }

    fn meta(id: &str, received: &str, conv: &str, preview: Option<&str>) -> MessageMeta {
        MessageMeta {
            item_id: ItemId { id: id.to_string(), change_key: Some("c".into()) },
            parent_folder_id: None,
            conversation_id: Some(ConversationId(conv.to_string())),
            internet_message_id: Some(format!("<{id}@x>")),
            item_class: Some("IPM.Note".into()),
            subject: Some("Договор".into()),
            from: None,
            sender: None,
            display_to: None,
            received_at: Some(received.parse().unwrap()),
            sent_at: None,
            last_modified_at: None,
            is_read: false,
            is_draft: false,
            has_attachments: false,
            importance: Importance::Normal,
            flag: Default::default(),
            size: Some(100),
            preview: preview.map(String::from),
            last_verb: None,
            last_verb_at: None,
        }
    }

    #[test]
    fn conversation_rows_carry_preview_of_latest_message_in_folder() {
        let s = tmp_store("preview");
        let acc = s.account("h", "u").unwrap();
        s.upsert_folders(acc, &[folder("Входящие", Some("inbox")), folder("Отправленные", Some("sentitems"))]).unwrap();
        let (inbox, _) = s.folder_by_distinguished(acc, "inbox").unwrap().unwrap();
        let (sent, _) = s.folder_by_distinguished(acc, "sentitems").unwrap().unwrap();
        s.apply_item_changes(
            acc,
            inbox,
            &[
                ItemChange::Create(meta("A", "2026-10-01T10:00:00Z", "c1", Some("Первое письмо"))),
                ItemChange::Create(meta("B", "2026-10-02T10:00:00Z", "c1", Some("Ответ Анны"))),
                ItemChange::Create(meta("E", "2026-09-01T10:00:00Z", "c2", Some("   "))),
                ItemChange::Create(meta("N", "2026-08-01T10:00:00Z", "c3", None)),
            ],
        )
        .unwrap();
        // Самое свежее письмо беседы — в «Отправленных»: на строку «Входящих» оно не влияет.
        s.apply_item_changes(acc, sent, &[ItemChange::Create(meta("S", "2026-10-03T10:00:00Z", "c1", Some("Мой ответ")))]).unwrap();

        let page = s.conversations_page(acc, inbox, None, 10).unwrap();
        let previews: Vec<Option<&str>> = page.iter().map(|c| c.preview.as_deref()).collect();
        assert_eq!(previews, vec![Some("Ответ Анны"), None, None], "свежее письмо папки; пробелы и NULL — без начала текста");
        assert_eq!(s.list_conversations(acc, inbox, 10).unwrap()[0].preview.as_deref(), Some("Ответ Анны"), "и в выдаче без курсора");
        assert_eq!(s.conversations_page(acc, sent, None, 10).unwrap()[0].preview.as_deref(), Some("Мой ответ"));

        // Следующая страница по курсору тоже с началом текста.
        let first = &page[0];
        let cursor = ConversationCursor { last_received_at: first.last_received_at.unwrap().as_millisecond(), conversation_pk: first.conversation_pk };
        let next = s.conversations_page(acc, inbox, Some(cursor), 1).unwrap();
        assert_eq!(next.len(), 1);
        assert_eq!(next[0].preview, None);

        // Свежее письмо удалено: строка показывает начало предыдущего.
        let b: i64 = s.debug_query("SELECT item_pk FROM items WHERE server_id = 'B'").unwrap()[1].parse().unwrap();
        s.mark_deleted_local(&[b]).unwrap();
        assert_eq!(s.conversations_page(acc, inbox, None, 10).unwrap()[0].preview.as_deref(), Some("Первое письмо"));
    }

    #[test]
    fn inbox_rows_name_the_correspondents_not_the_owner() {
        let s = tmp_store("participants");
        let acc = s.account("h", "u").unwrap();
        s.upsert_folders(acc, &[folder("Входящие", Some("inbox")), folder("Отправленные", Some("sentitems")), folder("Архив", None)]).unwrap();
        let (inbox, _) = s.folder_by_distinguished(acc, "inbox").unwrap().unwrap();
        let (sent, _) = s.folder_by_distinguished(acc, "sentitems").unwrap().unwrap();
        let archive = s.resolve_folder(acc, "архив").unwrap().unwrap().folder_pk;
        let from = |id: &str, at: &str, conv: &str, name: &str, email: &str| {
            let mut m = meta(id, at, conv, None);
            m.from = Some(Participant { name: Some(name.into()), email: Some(email.into()), routing_type: None });
            ItemChange::Create(m)
        };
        // c1: письмо Анны, ответ Бориса и мой ответ последним (в «Отправленных»).
        // c2: письмо самому себе. c3: в архиве письмо Веры и моё, перенесённое туда из «Отправленных».
        s.apply_item_changes(acc, inbox, &[from("A", "2026-10-01T10:00:00Z", "c1", "Анна", "anna@y.ru"), from("B", "2026-10-02T10:00:00Z", "c1", "Борис", "boris@y.ru"), from("M", "2026-09-01T10:00:00Z", "c2", "Я Сам", "me@x.ru")]).unwrap();
        s.apply_item_changes(acc, sent, &[from("S", "2026-10-03T10:00:00Z", "c1", "Я Сам", "me@x.ru")]).unwrap();
        s.apply_item_changes(acc, archive, &[from("V", "2026-08-01T10:00:00Z", "c3", "Вера", "vera@y.ru"), from("W", "2026-08-02T10:00:00Z", "c3", "Я Сам", "ME@x.ru")]).unwrap();
        let names = |folder: i64, own: &[String]| s.conversations_page_for(acc, folder, None, 10, own).unwrap().into_iter().map(|c| c.participants.join(", ")).collect::<Vec<_>>();

        // «Входящие»: после своего ответа строка по-прежнему называет тех, кто писал; письмо себе — себя.
        assert_eq!(names(inbox, &[]), ["Борис, Анна", "Я Сам"]);
        assert_eq!(s.list_conversations(acc, inbox, 10).unwrap()[0].participants, ["Борис", "Анна"], "и в выдаче без курсора");
        // «Отправленные»: у ответа нет строки «Кому» — строка называет тех, кто писал в беседе, без владельца.
        assert_eq!(names(sent, &[]), ["Борис, Анна"]);
        // Своё письмо вне «Отправленных» узнаётся по адресу, без учёта регистра; без адреса — нет.
        assert_eq!(names(archive, &["me@x.ru".to_string()]), ["Вера"]);
        assert_eq!(names(archive, &[]), ["Я Сам, Вера"]);
        // Удалили оба чужих письма беседы: во «Входящих» её больше нет, а в «Отправленных» остался владелец.
        let gone: Vec<i64> = ["A", "B"].iter().map(|id| s.debug_query(&format!("SELECT item_pk FROM items WHERE server_id = '{id}'")).unwrap()[1].parse().unwrap()).collect();
        s.mark_deleted_local(&gone).unwrap();
        assert_eq!(names(sent, &[]), ["Я Сам"]);
    }

    #[test]
    fn sent_rows_name_the_addressees_not_the_owner() {
        let s = tmp_store("addressees");
        let acc = s.account("h", "u").unwrap();
        s.upsert_folders(acc, &[folder("Входящие", Some("inbox")), folder("Отправленные", Some("sentitems")), folder("Исходящие", Some("outbox")), folder("Черновики", Some("drafts"))]).unwrap();
        let (inbox, _) = s.folder_by_distinguished(acc, "inbox").unwrap().unwrap();
        let (sent, _) = s.folder_by_distinguished(acc, "sentitems").unwrap().unwrap();
        let (outbox, _) = s.folder_by_distinguished(acc, "outbox").unwrap().unwrap();
        let (drafts, _) = s.folder_by_distinguished(acc, "drafts").unwrap().unwrap();
        let person = |name: &str, email: &str| Some(Participant { name: Some(name.into()), email: Some(email.into()), routing_type: None });
        let mine = |id: &str, at: &str, conv: &str, to: Option<&str>| {
            let mut m = meta(id, at, conv, None);
            m.from = person("Я Сам", "me@x.ru");
            m.display_to = to.map(String::from);
            ItemChange::Create(m)
        };
        let mut anna = meta("A", "2026-10-01T10:00:00Z", "c1", None);
        anna.from = person("Анна", "anna@y.ru");
        s.apply_item_changes(acc, inbox, &[ItemChange::Create(anna)]).unwrap();
        s.apply_item_changes(
            acc,
            sent,
            &[
                // c1: ответ Анне с Борисом в «Кому». c2: два своих письма одной беседы разным людям.
                mine("S1", "2026-10-06T10:00:00Z", "c1", Some("Анна; Борис")),
                mine("S2", "2026-10-04T10:00:00Z", "c2", Some("Глеб")),
                mine("S3", "2026-10-05T10:00:00Z", "c2", Some("Дарья;  Глеб ; ")),
                // c3: себе и Вере. c4: только себе. c5: без строки «Кому», в беседе никого больше.
                mine("S4", "2026-10-03T10:00:00Z", "c3", Some("Я Сам; Вера")),
                mine("S5", "2026-10-02T10:00:00Z", "c4", Some("Я Сам")),
                mine("S6", "2026-10-01T10:00:00Z", "c5", None),
            ],
        )
        .unwrap();
        s.apply_item_changes(acc, outbox, &[mine("O1", "2026-10-07T10:00:00Z", "c6", Some("Егор"))]).unwrap();
        let mut draft = meta("D1", "2026-10-08T10:00:00Z", "c7", None);
        draft.from = person("Я Сам", "me@x.ru");
        draft.display_to = Some("Жанна".into());
        draft.is_draft = true;
        s.apply_item_changes(acc, drafts, &[ItemChange::Create(draft)]).unwrap();
        let names = |folder: i64| s.conversations_page_for(acc, folder, None, 10, &[]).unwrap().into_iter().map(|c| c.participants.join(", ")).collect::<Vec<_>>();

        assert_eq!(names(sent), ["Анна, Борис", "Дарья, Глеб", "Вера", "Я Сам", "Я Сам"], "адресаты, свежие первыми; себя — только если больше некого");
        assert_eq!(s.list_conversations(acc, sent, 10).unwrap()[0].participants, ["Анна", "Борис"], "и в выдаче без курсора");
        assert_eq!(names(outbox), ["Егор"]);
        assert_eq!(names(drafts), ["Я Сам"], "в «Черновиках» список прежний");
        assert_eq!(names(inbox), ["Анна"], "«Входящие» по-прежнему называют тех, кто писал");
    }

    #[test]
    fn own_addressees_name_who_the_letter_was_for() {
        let s = tmp_store("own-addressees");
        let acc = s.account("h", "u").unwrap();
        s.upsert_folders(acc, &[folder("Входящие", Some("inbox")), folder("Отправленные", Some("sentitems")), folder("Черновики", Some("drafts")), folder("Архив", None)]).unwrap();
        let (inbox, _) = s.folder_by_distinguished(acc, "inbox").unwrap().unwrap();
        let (sent, _) = s.folder_by_distinguished(acc, "sentitems").unwrap().unwrap();
        let (drafts, _) = s.folder_by_distinguished(acc, "drafts").unwrap().unwrap();
        let archive = s.resolve_folder(acc, "архив").unwrap().unwrap().folder_pk;
        let letter = |id: &str, name: &str, email: &str, to: Option<&str>| {
            let mut m = meta(id, "2026-10-01T10:00:00Z", &format!("c-{id}"), None);
            m.from = Some(Participant { name: Some(name.into()), email: Some(email.into()), routing_type: None });
            m.display_to = to.map(String::from);
            ItemChange::Create(m)
        };
        s.apply_item_changes(acc, inbox, &[letter("IN", "Анна", "anna@y.ru", Some("Я Сам"))]).unwrap();
        s.apply_item_changes(acc, sent, &[letter("S1", "Я Сам", "me@x.ru", Some("Анна; Я Сам; Борис")), letter("S2", "Я Сам", "me@x.ru", Some("Я Сам")), letter("S3", "Я Сам", "me@x.ru", None)]).unwrap();
        s.apply_item_changes(acc, drafts, &[letter("D1", "Я Сам", "me@x.ru", Some("Вера"))]).unwrap();
        // Своё письмо, перенесённое в архив, и чужое письмо там же.
        s.apply_item_changes(acc, archive, &[letter("A1", "Я Сам", "ME@x.ru", Some("Глеб")), letter("A2", "Дарья", "d@y.ru", Some("Я Сам"))]).unwrap();
        let pk = |id: &str| -> i64 { s.debug_query(&format!("SELECT item_pk FROM items WHERE server_id = '{id}'")).unwrap()[1].parse().unwrap() };
        let all: Vec<i64> = ["IN", "S1", "S2", "S3", "D1", "A1", "A2"].iter().map(|id| pk(id)).collect();

        let got = s.own_addressees(acc, &all, &["me@x.ru".to_string()]).unwrap();
        assert_eq!(got.get(&pk("S1")).unwrap(), &["Анна", "Борис"], "адресаты без самого отправителя");
        assert_eq!(got.get(&pk("S2")).unwrap(), &["Я Сам"], "письмо только себе");
        assert_eq!(got.get(&pk("D1")).unwrap(), &["Вера"], "черновик");
        assert_eq!(got.get(&pk("A1")).unwrap(), &["Глеб"], "своё письмо вне своих папок узнаётся по адресу");
        assert_eq!(got.len(), 4, "чужие письма и письмо без строки «Кому» не названы: {got:?}");
        // Без своих адресов письмо в архиве своим не считается.
        assert!(!s.own_addressees(acc, &all, &[]).unwrap().contains_key(&pk("A1")));
        assert!(s.own_addressees(acc, &[], &[]).unwrap().is_empty());

        // Письма читаются по ключу, а не перебором ящика.
        let plan = s
            .with_conn(|c| {
                let mut st = c.prepare(&format!("EXPLAIN QUERY PLAN {OWN_ADDRESSEES_SQL}"))?;
                let rows = st.query_map(params!["[1,2]", 1], |r| r.get::<_, String>("detail"))?;
                Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
            })
            .unwrap()
            .join("\n");
        assert!(plan.contains("SEARCH i USING INTEGER PRIMARY KEY"), "{plan}");
    }

    /// Живая проверка на КОПИИ настоящей базы (п. 49): кого называют строки «Входящих». Без
    /// переменных окружения тест ничего не делает. Печатаются только счётчики — ни имён, ни тем.
    /// `AIOWA_LIVE_DB` — копия `mail.db` в каталоге `live-copy`, `AIOWA_LIVE_HOST` и
    /// `AIOWA_LIVE_USER` — учётная запись.
    #[test]
    #[ignore = "живая проверка на копии базы, запускается вручную"]
    fn live_copy_participants() {
        let var = |name: &str| std::env::var(name).ok().filter(|v| !v.trim().is_empty());
        let (Some(db), Some(host), Some(user)) = (var("AIOWA_LIVE_DB"), var("AIOWA_LIVE_HOST"), var("AIOWA_LIVE_USER")) else {
            eprintln!("нужны AIOWA_LIVE_DB, AIOWA_LIVE_HOST и AIOWA_LIVE_USER");
            return;
        };
        assert!(db.replace('\\', "/").contains("/live-copy/"), "только копия базы в каталоге live-copy");
        let s = Store::open(&db).unwrap();
        let acc = s.account(&host, &user).unwrap();
        let own = s.own_addresses(acc).unwrap();
        // Имя владельца — самое частое имя отправителя в «Отправленных».
        let owner = s.own_display_name(acc).unwrap().unwrap_or_default();
        println!("своих адресов: {}, имя владельца найдено: {}", own.len(), !owner.is_empty());
        for kind in ["inbox", "archive", "deleteditems", "sentitems", "outbox", "drafts"] {
            let Some((folder, _)) = s.folder_by_distinguished(acc, kind).unwrap() else { continue };
            let started = std::time::Instant::now();
            let rows = s.conversations_page_for(acc, folder, None, 300, &own).unwrap();
            let ms = started.elapsed().as_millis();
            let answered = rows.iter().filter(|c| c.total_count > c.item_count).count();
            let with_owner = rows.iter().filter(|c| c.participants.contains(&owner)).count();
            let owner_alone = rows.iter().filter(|c| c.participants.len() == 1 && c.participants[0] == owner).count();
            let empty = rows.iter().filter(|c| c.participants.is_empty()).count();
            println!("{kind}: строк {}, из них с письмами в других папках {answered}; с именем владельца {with_owner}, из них только он {owner_alone}; без имён {empty}; {ms} мс", rows.len());
        }
        // Выдача поиска (п. 54): у скольких своих писем строка назовёт адресатов.
        for query in ["папка:отправленные", "папка:входящие"] {
            let hits = s.search(acc, query, 200).unwrap();
            let pks: Vec<i64> = hits.iter().map(|h| h.item_pk).collect();
            let started = std::time::Instant::now();
            let to = s.own_addressees(acc, &pks, &own).unwrap();
            let ms = started.elapsed().as_millis();
            let from_owner = hits.iter().filter(|h| h.from_name.as_deref() == Some(owner.as_str())).count();
            let names_owner = to.values().filter(|names| names.contains(&owner)).count();
            println!("поиск «{query}»: писем {}, от владельца {from_owner}, с адресатами {}, из них владелец среди адресатов {names_owner}; {ms} мс", hits.len(), to.len());
        }
    }

    #[test]
    fn undated_conversations_page_to_the_end_of_folder() {
        let s = tmp_store("undated-paging");
        let acc = s.account("h", "u").unwrap();
        s.upsert_folders(acc, &[folder("Удалённые", Some("deleteditems"))]).unwrap();
        let (deleted, _) = s.folder_by_distinguished(acc, "deleteditems").unwrap().unwrap();
        // Удалённые контакты: ни времени получения, ни отправки — у беседы в папке время 0.
        let undated = |id: &str| MessageMeta { item_class: Some("IPM.Contact".into()), received_at: None, ..meta(id, "2026-10-01T10:00:00Z", &format!("c-{id}"), None) };
        s.apply_item_changes(
            acc,
            deleted,
            &[
                ItemChange::Create(meta("A", "2026-10-02T10:00:00Z", "c-A", None)),
                ItemChange::Create(meta("B", "2026-10-01T10:00:00Z", "c-B", None)),
                ItemChange::Create(undated("K1")),
                ItemChange::Create(undated("K2")),
                ItemChange::Create(undated("K3")),
            ],
        )
        .unwrap();

        // Страницы по две строки: вторая кончается на беседе без даты, а листание идёт дальше.
        let mut seen: Vec<(i64, bool, i64)> = Vec::new();
        let mut after = None;
        loop {
            let page = s.conversations_page(acc, deleted, after, 2).unwrap();
            seen.extend(page.iter().map(|c| (c.conversation_pk, c.last_received_at.is_some(), c.order_ms)));
            match page.last() {
                Some(last) if page.len() == 2 => after = Some(last.cursor()),
                _ => break,
            }
        }
        assert_eq!(seen.len(), 5, "все беседы папки: {seen:?}");
        let mut pks: Vec<i64> = seen.iter().map(|r| r.0).collect();
        pks.sort_unstable();
        pks.dedup();
        assert_eq!(pks.len(), 5, "без повторов: {seen:?}");
        assert!(seen[..2].iter().all(|&(_, dated, ms)| dated && ms > 0), "{seen:?}");
        assert!(seen[2..].iter().all(|&(_, dated, ms)| !dated && ms == 0), "без даты — в конце, дата для показа пуста: {seen:?}");
        assert!(s.list_conversations(acc, deleted, 10).unwrap()[4].last_received_at.is_none(), "и в выдаче без курсора");
    }

    #[test]
    fn preview_query_uses_conversation_folder_index() {
        let s = tmp_store("preview-plan");
        // План того самого запроса, что идёт в `fill_previews` (с параметрами, как там).
        let plan = s
            .with_conn(|c| {
                let mut st = c.prepare(&format!("EXPLAIN QUERY PLAN {PREVIEW_SQL}"))?;
                let rows = st.query_map(params![1, 2], |r| r.get::<_, String>("detail"))?;
                Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
            })
            .unwrap()
            .join("\n");
        assert!(plan.contains("items_conv_folder"), "{plan}");
        // Строки «Кому» для «Отправленных» читаются так же: только письма беседы в папке.
        let plan = s
            .with_conn(|c| {
                let mut st = c.prepare(&format!("EXPLAIN QUERY PLAN {ADDRESSEES_SQL}"))?;
                let rows = st.query_map(params![1, 2, 30], |r| r.get::<_, String>("detail"))?;
                Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
            })
            .unwrap()
            .join("\n");
        assert!(plan.contains("items_conv_folder"), "{plan}");
    }

    #[test]
    fn conversation_queries_use_conversation_index() {
        let s = tmp_store("conversation-plan");
        for sql in [conversation_messages_sql(), CONVERSATION_KEYS_SQL.to_string()] {
            let plan = s
                .with_conn(|c| {
                    let mut st = c.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
                    let rows = st.query_map(params![1, 1], |r| r.get::<_, String>("detail"))?;
                    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
                })
                .unwrap()
                .join("\n");
            assert!(plan.contains("items_conv_folder (conversation_pk=?)"), "беседа читается по своему индексу, а не перебором ящика: {plan}");
        }
        // Запросы на каждую строку страницы списка: участники и поправка на «Удалённые» (п. 64).
        for (sql, lookup) in [(PEOPLE_SQL, "items_conv_folder (conversation_pk=?"), (LIVE_MARKS_SQL, "items_conv_folder (conversation_pk=?"), (TRASHED_SQL, "SEARCH conversation_folders USING PRIMARY KEY (conversation_pk=?")] {
            let plan = s
                .with_conn(|c| {
                    let mut st = c.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
                    let args: Vec<rusqlite::types::Value> = (0..st.parameter_count()).map(|i| if i == 0 { 1.into() } else { "[2,3]".to_string().into() }).collect();
                    let rows = st.query_map(rusqlite::params_from_iter(args), |r| r.get::<_, String>("detail"))?;
                    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
                })
                .unwrap()
                .join("\n");
            assert!(plan.contains(lookup), "строка списка считается по индексу беседы: {plan}");
        }
    }

    /// Письма из «Удалённых» в строке беседы других папок не считаются (п. 64): ни числом, ни скрепкой,
    /// ни флагом, ни отправителем. В самих «Удалённых» и вложенных в них папках строка прежняя.
    #[test]
    fn trashed_messages_do_not_count_in_other_folders() {
        let s = tmp_store("trash-rows");
        let acc = s.account("h", "u").unwrap();
        let old = Folder { parent_id: Some(FolderId { id: "F-Удалённые".into(), change_key: None }), ..folder("Старый проект", None) };
        s.upsert_folders(acc, &[folder("Входящие", Some("inbox")), folder("Удалённые", Some("deleteditems")), old]).unwrap();
        let pk_of = |name: &str| s.list_folders(acc).unwrap().into_iter().find(|(_, f)| f.display_name == name).unwrap().0;
        let (inbox, trash, nested) = (pk_of("Входящие"), pk_of("Удалённые"), pk_of("Старый проект"));
        let mail = |id: &str, at: &str, from: &str| MessageMeta { from: Some(Participant { name: Some(from.into()), email: Some(format!("{id}@x.ru")), routing_type: None }), ..meta(id, at, "c1", None) };
        let put = |folder_pk: i64, m: MessageMeta| s.apply_item_changes(acc, folder_pk, &[ItemChange::Create(m)]).unwrap();
        put(inbox, mail("A", "2026-12-10T10:00:00Z", "Анна"));
        put(inbox, mail("B", "2026-12-11T10:00:00Z", "Борис"));
        put(trash, MessageMeta { has_attachments: true, ..mail("C", "2026-12-12T10:00:00Z", "Вера") });
        put(nested, mail("D", "2026-12-13T10:00:00Z", "Глеб"));
        let trashed = s.item_pk_by_server_id(acc, "C").unwrap().unwrap().0;
        s.set_flag_local(&[trashed], true).unwrap();

        let row = |folder_pk: i64| s.conversations_page(acc, folder_pk, None, 10).unwrap().remove(0);
        let r = row(inbox);
        assert_eq!((r.item_count, r.total_count, r.has_attachments, r.has_flagged), (2, 2, false, false));
        assert_eq!(r.participants, vec!["Борис", "Анна"]);
        let listed = s.list_conversations(acc, inbox, 10).unwrap().remove(0);
        assert_eq!((listed.total_count, listed.participants), (2, vec!["Борис".to_string(), "Анна".into()]));
        for folder_pk in [trash, nested] {
            let r = row(folder_pk);
            assert_eq!((r.item_count, r.total_count, r.has_attachments, r.has_flagged), (1, 4, true, true));
            assert_eq!(r.participants, vec!["Глеб", "Вера", "Борис", "Анна"]);
        }
        // Скрепка и флаг живого письма остаются, даже когда такие же есть у удалённого.
        put(inbox, MessageMeta { has_attachments: true, ..mail("E", "2026-12-09T10:00:00Z", "Анна") });
        let live = s.item_pk_by_server_id(acc, "E").unwrap().unwrap().0;
        s.set_flag_local(&[live], true).unwrap();
        let r = row(inbox);
        assert_eq!((r.total_count, r.has_attachments, r.has_flagged), (3, true, true));
        // Область чтения получает все письма беседы и сама решает, какие показать.
        assert_eq!(s.conversation_messages(acc, r.conversation_pk).unwrap().len(), 5);
        // Найденное поиском письмо называет свою папку.
        assert!(s.search(acc, "договор", 10).unwrap().iter().any(|h| h.item_pk == trashed && h.folder_pk == trash));
    }

    #[test]
    fn search_hits_carry_preview() {
        let s = tmp_store("preview-search");
        let acc = s.account("h", "u").unwrap();
        s.upsert_folders(acc, &[folder("Входящие", Some("inbox"))]).unwrap();
        let (inbox, _) = s.folder_by_distinguished(acc, "inbox").unwrap().unwrap();
        s.apply_item_changes(acc, inbox, &[ItemChange::Create(meta("A", "2026-10-01T10:00:00Z", "c1", Some("Начало письма")))]).unwrap();
        // Полнотекстовый поиск по теме: тела нет, фрагмент пуст — строка покажет начало текста.
        let hits = s.search(acc, "договор", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].preview.as_deref(), Some("Начало письма"));
        // Поиск только операторами (без текста) — тоже.
        let hits = s.search(acc, "папка:входящие", 10).unwrap();
        assert_eq!(hits[0].preview.as_deref(), Some("Начало письма"));
    }
}
