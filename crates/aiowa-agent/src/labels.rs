//! Подписи шагов для окна (`docs/agent-design.md` § 4.2): их составляет код по вызову
//! инструмента, а не модель, — так список шагов не врёт и ничего не стоит.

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
        other => format!("Вызываю {other}"),
    }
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
        let long = label("search_mail", &args(json!({ "query": "я".repeat(200) })));
        assert_eq!(long.chars().count(), "Ищу письма: ".chars().count() + 81);
    }
}
