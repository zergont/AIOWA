//! Проверка аргументов вызова по схеме инструмента (ФТ-1.3) — для того подмножества JSON Schema,
//! которым описаны инструменты AIOWA: типы, обязательные поля, перечисления, границы чисел,
//! массивы, вложенные объекты.
//!
//! Очевидные промахи модели исправляются молча: число строкой (`"12"`), логическое строкой
//! (`"true"`), целое с нулевой дробью (`12.0`), одна строка там, где нужен список строк. Всё
//! остальное — ошибка текстом для модели: какой параметр и что с ним не так. Неизвестный параметр —
//! тоже ошибка: молча пропущенный фильтр дал бы неверный результат без объяснения.

use serde_json::{Map, Value};

/// Проверить аргументы по схеме и вернуть их с исправленными типами. Ошибки — все сразу.
pub fn check(schema: &Value, args: &Map<String, Value>) -> Result<Map<String, Value>, Vec<String>> {
    let mut errors = Vec::new();
    let fixed = object(schema, args, "", &mut errors);
    if errors.is_empty() { Ok(fixed) } else { Err(errors) }
}

/// Ошибки одной строкой для результата вызова.
pub fn explain(tool: &str, errors: &[String]) -> String {
    format!("Вызов {tool} не выполнен — неверные аргументы: {}. Исправь и повтори вызов.", errors.join("; "))
}

fn path(prefix: &str, key: &str) -> String {
    if prefix.is_empty() { key.to_string() } else { format!("{prefix}.{key}") }
}

fn object(schema: &Value, args: &Map<String, Value>, prefix: &str, errors: &mut Vec<String>) -> Map<String, Value> {
    let empty = Map::new();
    let props = schema.get("properties").and_then(Value::as_object).unwrap_or(&empty);
    let open = schema.get("additionalProperties").is_some_and(|v| v.as_bool() == Some(true) || v.is_object());
    let mut out = Map::new();
    for (key, value) in args {
        match props.get(key) {
            // `null` у необязательного параметра — то же, что его отсутствие.
            Some(_) if value.is_null() => {}
            Some(prop) => {
                if let Some(v) = value_of(prop, value, &path(prefix, key), errors) {
                    out.insert(key.clone(), v);
                }
            }
            None if open => {
                out.insert(key.clone(), value.clone());
            }
            None => {
                let known: Vec<&str> = props.keys().map(String::as_str).collect();
                let list = if known.is_empty() { "у инструмента нет параметров".to_string() } else { format!("есть: {}", known.join(", ")) };
                errors.push(format!("неизвестный параметр {} ({list})", path(prefix, key)));
            }
        }
    }
    for name in schema.get("required").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
        if !out.contains_key(name) {
            errors.push(format!("нет обязательного параметра {}", path(prefix, name)));
        }
    }
    out
}

fn type_name(schema: &Value) -> &str {
    schema.get("type").and_then(Value::as_str).unwrap_or("")
}

fn shown(v: &Value) -> String {
    let s = v.to_string();
    if s.chars().count() > 60 { format!("{}…", s.chars().take(60).collect::<String>()) } else { s }
}

fn value_of(schema: &Value, value: &Value, at: &str, errors: &mut Vec<String>) -> Option<Value> {
    let fixed = match type_name(schema) {
        "string" => match value {
            Value::String(_) => value.clone(),
            Value::Number(n) => Value::String(n.to_string()),
            _ => return fail(errors, at, "нужна строка", value),
        },
        "integer" => match integer(value) {
            Some(n) => Value::from(n),
            None => return fail(errors, at, "нужно целое число", value),
        },
        "number" => match value {
            Value::Number(_) => value.clone(),
            Value::String(s) => match s.trim().replace(',', ".").parse::<f64>().ok().and_then(serde_json::Number::from_f64) {
                Some(n) => Value::Number(n),
                None => return fail(errors, at, "нужно число", value),
            },
            _ => return fail(errors, at, "нужно число", value),
        },
        "boolean" => match value {
            Value::Bool(_) => value.clone(),
            Value::String(s) if s.trim().eq_ignore_ascii_case("true") => Value::Bool(true),
            Value::String(s) if s.trim().eq_ignore_ascii_case("false") => Value::Bool(false),
            _ => return fail(errors, at, "нужно true или false", value),
        },
        "array" => {
            let items = schema.get("items");
            let list: Vec<Value> = match value {
                Value::Array(a) => a.clone(),
                // Одно значение вместо списка из одного значения.
                Value::String(_) | Value::Number(_) if items.is_some() => vec![value.clone()],
                _ => return fail(errors, at, "нужен список", value),
            };
            let before = errors.len();
            let fixed: Vec<Value> = match items {
                Some(item) => list.iter().enumerate().filter_map(|(i, v)| value_of(item, v, &format!("{at}[{i}]"), errors)).collect(),
                None => list,
            };
            if errors.len() > before {
                return None;
            }
            Value::Array(fixed)
        }
        "object" => match value {
            Value::Object(m) => {
                let before = errors.len();
                let fixed = object(schema, m, at, errors);
                if errors.len() > before {
                    return None;
                }
                Value::Object(fixed)
            }
            _ => return fail(errors, at, "нужен объект", value),
        },
        _ => value.clone(),
    };
    if let Some(allowed) = schema.get("enum").and_then(Value::as_array)
        && !allowed.contains(&fixed)
    {
        let list: Vec<String> = allowed.iter().map(|v| v.as_str().map(String::from).unwrap_or_else(|| v.to_string())).collect();
        errors.push(format!("параметр {at}: допустимо одно из {} — получено {}", list.join(", "), shown(value)));
        return None;
    }
    if let Some(n) = fixed.as_f64() {
        let (min, max) = (schema.get("minimum").and_then(Value::as_f64), schema.get("maximum").and_then(Value::as_f64));
        if min.is_some_and(|m| n < m) || max.is_some_and(|m| n > m) {
            let range = match (min, max) {
                (Some(a), Some(b)) => format!("от {a} до {b}"),
                (Some(a), None) => format!("не меньше {a}"),
                (None, Some(b)) => format!("не больше {b}"),
                (None, None) => String::new(),
            };
            errors.push(format!("параметр {at}: допустимо {range} — получено {}", shown(value)));
            return None;
        }
    }
    Some(fixed)
}

fn integer(value: &Value) -> Option<i64> {
    match value {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().filter(|f| f.fract() == 0.0 && f.abs() < 9e15).map(|f| f as i64)),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn fail(errors: &mut Vec<String>, at: &str, need: &str, got: &Value) -> Option<Value> {
    errors.push(format!("параметр {at}: {need} — получено {}", shown(got)));
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn args(v: Value) -> Map<String, Value> {
        v.as_object().cloned().unwrap_or_default()
    }

    fn search() -> Value {
        json!({
            "type": "object",
            "properties": {
                "query": { "type": "string" },
                "limit": { "type": "integer", "minimum": 1, "maximum": 50 },
                "deep": { "type": "boolean" },
                "kind": { "type": "string", "enum": ["new", "reply"] },
                "to": { "type": "array", "items": { "type": "string" } },
                "ids": { "type": "array", "items": { "type": "integer" } }
            },
            "required": ["query"]
        })
    }

    #[test]
    fn valid_arguments_pass_unchanged() {
        let a = args(json!({ "query": "счёт", "limit": 5, "deep": true, "kind": "reply", "to": ["a@example.com"] }));
        assert_eq!(check(&search(), &a), Ok(a));
    }

    #[test]
    fn obvious_slips_are_fixed() {
        let fixed = check(&search(), &args(json!({ "query": 4471, "limit": "5", "deep": "True", "to": "a@example.com", "ids": ["7", 8.0] }))).expect("исправимо");
        assert_eq!(Value::Object(fixed), json!({ "query": "4471", "limit": 5, "deep": true, "to": ["a@example.com"], "ids": [7, 8] }));
    }

    #[test]
    fn null_means_absent() {
        assert_eq!(check(&search(), &args(json!({ "query": "x", "limit": null }))), Ok(args(json!({ "query": "x" }))));
        assert!(check(&search(), &args(json!({ "query": null }))).is_err(), "обязательный параметр null не заменяет");
    }

    #[test]
    fn errors_name_the_parameter() {
        let errors = check(&search(), &args(json!({ "limit": 500, "deep": "да", "kind": "forward", "sender": "x", "ids": [1, "два"] }))).expect_err("ошибки");
        let text = explain("search_mail", &errors);
        for part in ["параметр limit: допустимо от 1 до 50", "параметр deep: нужно true или false", "параметр kind: допустимо одно из new, reply", "неизвестный параметр sender", "параметр ids[1]: нужно целое число", "нет обязательного параметра query"] {
            assert!(text.contains(part), "нет «{part}» в: {text}");
        }
    }

    #[test]
    fn tool_without_parameters_rejects_any() {
        let schema = json!({ "type": "object", "properties": {} });
        assert_eq!(check(&schema, &Map::new()), Ok(Map::new()));
        assert!(check(&schema, &args(json!({ "x": 1 }))).expect_err("лишний")[0].contains("у инструмента нет параметров"));
    }

    #[test]
    fn nested_objects_are_checked() {
        let schema = json!({ "type": "object", "properties": { "filter": { "type": "object", "properties": { "from": { "type": "string" } }, "required": ["from"] } } });
        assert!(check(&schema, &args(json!({ "filter": { "from": "a" } }))).is_ok());
        assert!(check(&schema, &args(json!({ "filter": {} }))).expect_err("нет from")[0].contains("filter.from"));
    }
}
