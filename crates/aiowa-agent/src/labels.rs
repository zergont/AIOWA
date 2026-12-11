//! Подписи шагов для окна (`docs/agent-design.md` § 4.2): их составляет код по вызову
//! инструмента, а не модель, — так список шагов не врёт и ничего не стоит.

use serde::Serialize;
use serde_json::{Map, Value};

fn text<'a>(args: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
}

fn short(s: &str, max: usize) -> String {
    let flat = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max { flat } else { format!("{}…", flat.chars().take(max).collect::<String>()) }
}

/// Подпись шага: что агент сейчас делает.
pub fn label(tool: &str, args: &Map<String, Value>) -> String {
    match tool {
        "search_mail" => match text(args, "query") {
            Some(q) => format!("Ищу письма: {}", short(q, 80)),
            None => "Ищу письма".into(),
        },
        "get_conversation" => "Читаю беседу".into(),
        "get_message" => "Читаю письмо".into(),
        "list_folders" => "Смотрю папки".into(),
        "get_attachment" => "Смотрю вложение".into(),
        "get_attachment_pages" => match args.get("pages").filter(|v| !v.is_null()) {
            Some(Value::String(p)) => format!("Смотрю вложение, стр. {}", short(p, 20)),
            Some(other) => format!("Смотрю вложение, стр. {}", short(&other.to_string(), 20)),
            None => "Смотрю вложение картинками".into(),
        },
        "calendar_events" => match (text(args, "from"), text(args, "to")) {
            (Some(a), Some(b)) => format!("Смотрю календарь: {} — {}", short(a, 20), short(b, 20)),
            (Some(a), None) => format!("Смотрю календарь с {}", short(a, 20)),
            _ => "Смотрю календарь".into(),
        },
        "get_event" => "Читаю событие календаря".into(),
        "find_contacts" => match text(args, "query") {
            Some(q) => format!("Ищу людей: {}", short(q, 60)),
            None => "Ищу людей".into(),
        },
        "create_draft" => "Готовлю письмо".into(),
        "update_draft" => "Правлю подготовленное письмо".into(),
        "list_drafts" => "Смотрю подготовленные письма".into(),
        "read_result" => "Дочитываю результат".into(),
        "memory_list" => "Смотрю память".into(),
        "memory_search" => match text(args, "query") {
            Some(q) => format!("Ищу в памяти: {}", short(q, 60)),
            None => "Ищу в памяти".into(),
        },
        "memory_read" | "memory_write" | "memory_append" | "memory_replace" => {
            let what = match tool {
                "memory_read" => "Читаю заметку",
                "memory_write" => "Записываю в память",
                "memory_append" => "Дополняю заметку",
                _ => "Правлю заметку",
            };
            match text(args, "name") {
                Some(name) if tool == "memory_write" => format!("{what}: «{}»", short(name, 60)),
                Some(name) => format!("{what} «{}»", short(name, 60)),
                None => what.into(),
            }
        }
        "spawn_agent" => match text(args, "task") {
            Some(task) => format!("Поручаю исполнителю: {}", short(task, 100)),
            None => "Поручаю исполнителю".into(),
        },
        "schedule" => match text(args, "task") {
            Some(task) => format!("Ставлю напоминание: {}", short(task, 80)),
            None => "Ставлю напоминание".into(),
        },
        "list_schedules" => "Смотрю напоминания".into(),
        "cancel_schedule" => match args.get("id").and_then(Value::as_i64) {
            Some(id) => format!("Отменяю напоминание № {id}"),
            None => "Отменяю напоминание".into(),
        },
        // Запрос в сеть показывается целиком: владелец видит, что именно ушло наружу.
        "web_search" => match text(args, "query") {
            Some(q) => format!("Ищу в сети: {}", short(q, 200)),
            None => "Ищу в сети".into(),
        },
        other => format!("Вызываю {other}"),
    }
}

/// На что смотрит шаг: по щелчку окно открывает это письмо, беседу или вложение.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Target {
    /// `message`, `conversation` или `attachment`.
    pub kind: &'static str,
    pub id: i64,
}

/// Предмет шага по аргументам вызова; у поиска, календаря и писем агента его нет.
pub fn target(tool: &str, args: &Map<String, Value>) -> Option<Target> {
    let (kind, key) = match tool {
        "get_message" => ("message", "message_id"),
        "get_conversation" => ("conversation", "conversation_id"),
        "get_attachment" | "get_attachment_pages" => ("attachment", "attachment_id"),
        _ => return None,
    };
    args.get(key).and_then(Value::as_i64).filter(|id| *id > 0).map(|id| Target { kind, id })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn args(v: Value) -> Map<String, Value> {
        v.as_object().cloned().unwrap_or_default()
    }

    #[test]
    fn labels_are_made_from_arguments() {
        assert_eq!(label("search_mail", &args(json!({ "query": "  счёт   от:техснаб " }))), "Ищу письма: счёт от:техснаб");
        assert_eq!(label("search_mail", &args(json!({}))), "Ищу письма");
        assert_eq!(label("get_attachment_pages", &args(json!({ "attachment_id": 5, "pages": "2-4" }))), "Смотрю вложение, стр. 2-4");
        assert_eq!(label("calendar_events", &args(json!({ "from": "2026-12-08", "to": "2026-12-09" }))), "Смотрю календарь: 2026-12-08 — 2026-12-09");
        assert_eq!(label("delete_message", &args(json!({}))), "Вызываю delete_message");
        assert_eq!(label("memory_search", &args(json!({ "query": "кто такой Иванов" }))), "Ищу в памяти: кто такой Иванов");
        assert_eq!(label("memory_read", &args(json!({ "name": " Люди и роли " }))), "Читаю заметку «Люди и роли»");
        assert_eq!(label("memory_write", &args(json!({ "name": "Сокращения", "body": "ПТО" }))), "Записываю в память: «Сокращения»");
        assert_eq!(label("memory_append", &args(json!({ "name": "Сокращения" }))), "Дополняю заметку «Сокращения»");
        assert_eq!(label("memory_replace", &args(json!({}))), "Правлю заметку");
        assert_eq!(label("memory_list", &args(json!({}))), "Смотрю память");
        assert_eq!(label("spawn_agent", &args(json!({ "task": "Прочти договор 201\nи найди сумму" }))), "Поручаю исполнителю: Прочти договор 201 и найди сумму");
        let long = label("search_mail", &args(json!({ "query": "я".repeat(200) })));
        assert_eq!(long.chars().count(), "Ищу письма: ".chars().count() + 81);
    }

    #[test]
    fn target_is_taken_from_arguments() {
        assert_eq!(target("get_message", &args(json!({ "message_id": 7 }))), Some(Target { kind: "message", id: 7 }));
        assert_eq!(target("get_conversation", &args(json!({ "conversation_id": 12, "max_chars": 4000 }))), Some(Target { kind: "conversation", id: 12 }));
        assert_eq!(target("get_attachment_pages", &args(json!({ "attachment_id": 5, "pages": "1" }))), Some(Target { kind: "attachment", id: 5 }));
        // Нет номера, номер не число, инструмент без предмета — щёлкать не по чему.
        assert_eq!(target("get_message", &args(json!({ "message_id": "7" }))), None);
        assert_eq!(target("get_message", &args(json!({ "message_id": -1 }))), None);
        assert_eq!(target("search_mail", &args(json!({ "query": "счёт" }))), None);
        assert_eq!(target("create_draft", &args(json!({ "message_id": 7 }))), None);
    }
}
