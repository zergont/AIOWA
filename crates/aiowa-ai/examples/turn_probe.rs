//! Живая проба хода агента (шаг А1): цикл «модель → вызовы инструментов → результаты → ответ»
//! на настоящем сервере с двумя выдуманными инструментами; один из них возвращает картинку.
//! Данные выдуманные — почта не участвует.
//!
//! ```text
//! AIOWA_PROBE_BASE=http://сервер:порт/v1 AIOWA_PROBE_MODEL=имя cargo run -p aiowa-ai --example turn_probe
//! ```
//!
//! Переменные: `AIOWA_PROBE_KIND` — `openai` (по умолчанию) или `anthropic`; `AIOWA_PROBE_KEY` —
//! ключ (Anthropic без него не отвечает); `AIOWA_PROBE_EFFORT` — `low`, `medium`, `high`, `xhigh`,
//! `max`; `AIOWA_PROBE_EXTRA` — дополнительные поля запроса (JSON-объект); `AIOWA_PROBE_IMAGE` —
//! PNG, который вернёт инструмент `get_scan` (без него проба идёт без картинки);
//! `AIOWA_PROBE_TIMEOUT_S` — таймаут, секунд (по умолчанию 600).

use aiowa_ai::turn::{Part, ToolCall, ToolResult, ToolSpec, TurnDelta, TurnMessage, TurnRequest, TurnStop};
use aiowa_ai::{Cancel, Effort, Gateway, PrivacyMode, Profile, ProviderKind};
use secrecy::SecretString;
use serde_json::json;
use std::sync::Arc;
use std::time::Instant;

const SYSTEM: &str = "Ты помощник по рабочей почте. Отвечай по-русски, коротко. Данные бери только из инструментов; не выдумывай.";
const TASK: &str = "Какая сумма в счёте № 4471 и кто поставщик? Посмотри ещё скан шильдика к этому счёту и назови заводской номер и массу установки.";
const MAX_STEPS: usize = 6;

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

fn base64(bytes: &[u8]) -> String {
    const ABC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = (u32::from(chunk[0]) << 16) | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8) | u32::from(*chunk.get(2).unwrap_or(&0));
        out.push(ABC[(n >> 18) as usize & 63] as char);
        out.push(ABC[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 { ABC[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if chunk.len() > 2 { ABC[n as usize & 63] as char } else { '=' });
    }
    out
}

fn tools() -> Vec<ToolSpec> {
    let number = json!({ "type": "object", "properties": { "number": { "type": "string", "description": "Номер счёта, как в документе" } }, "required": ["number"], "additionalProperties": false });
    vec![
        ToolSpec { name: "get_invoice".into(), description: "Реквизиты счёта по номеру: поставщик, дата, сумма.".into(), schema: number.clone() },
        ToolSpec { name: "get_scan".into(), description: "Скан, приложенный к счёту (картинка): шильдик оборудования.".into(), schema: number },
    ]
}

/// Выдуманный исполнитель инструментов.
fn run_tool(call: &ToolCall, image: Option<&str>) -> ToolResult {
    let args = match call.args() {
        Ok(a) => a,
        Err(e) => return ToolResult::error(call, e),
    };
    let Some(number) = args.get("number").and_then(|v| v.as_str()) else {
        return ToolResult::error(call, "нет обязательного поля number (строка)");
    };
    if !number.contains("4471") {
        return ToolResult::error(call, format!("счёт {number} не найден"));
    }
    match call.name.as_str() {
        "get_invoice" => ToolResult::text(call, "Счёт № 4471 от 02.12.2026. Поставщик: ООО «Техснаб». Сумма: 562 200,00 ₽, в том числе НДС 93 700,00 ₽."),
        "get_scan" => match image {
            Some(data) => ToolResult { call_id: call.id.clone(), name: call.name.clone(), parts: vec![Part::text("Скан к счёту № 4471, страница 1:"), Part::image("image/png", data)], is_error: false },
            None => ToolResult::text(call, "Скан к счёту № 4471 недоступен в этой пробе."),
        },
        other => ToolResult::error(call, format!("нет инструмента {other}")),
    }
}

fn short(s: &str, max: usize) -> String {
    let flat = s.replace('\n', " ");
    if flat.chars().count() <= max { flat } else { format!("{}…", flat.chars().take(max).collect::<String>()) }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let Some(base) = env("AIOWA_PROBE_BASE") else {
        eprintln!("Задайте AIOWA_PROBE_BASE (адрес сервера с /v1) и AIOWA_PROBE_MODEL.");
        std::process::exit(2);
    };
    let kind = match env("AIOWA_PROBE_KIND").as_deref() {
        Some("anthropic") => ProviderKind::Anthropic,
        _ => ProviderKind::OpenAi,
    };
    let effort = match env("AIOWA_PROBE_EFFORT").as_deref() {
        Some("low") => Some(Effort::Low),
        Some("medium") => Some(Effort::Medium),
        Some("high") => Some(Effort::High),
        Some("xhigh") => Some(Effort::XHigh),
        Some("max") => Some(Effort::Max),
        _ => None,
    };
    let profile = Profile {
        id: "probe".into(),
        name: "Проба".into(),
        kind,
        base_url: base,
        model: env("AIOWA_PROBE_MODEL").unwrap_or_default(),
        timeout_s: env("AIOWA_PROBE_TIMEOUT_S").and_then(|v| v.parse().ok()).unwrap_or(600),
        own_server: false,
        extra: env("AIOWA_PROBE_EXTRA").unwrap_or_default(),
    };
    let key = env("AIOWA_PROBE_KEY").map(SecretString::from);
    let image = match env("AIOWA_PROBE_IMAGE") {
        Some(path) => Some(base64(&std::fs::read(&path)?)),
        None => None,
    };
    let gateway = Gateway::new("AIOWA-probe", Arc::new(|r| println!("  журнал: {} · {} · вход {:?} · выход {:?} · {} мс · {}", r.feature, r.model, r.input_tokens, r.output_tokens, r.duration_ms, r.outcome)))?;

    let mut request = TurnRequest { feature: "проба", system: SYSTEM.into(), tools: tools(), messages: vec![TurnMessage::user(TASK)], max_tokens: 16000, effort, show_reasoning: kind == ProviderKind::Anthropic };
    println!("Модель {} ({:?}, {:?}), глубина {:?}, картинка: {}", profile.model, profile.kind, profile.place(), effort, if image.is_some() { "да" } else { "нет" });
    let started = Instant::now();
    let mut all_calls = 0usize;
    for step in 1..=MAX_STEPS {
        let (mut text_pieces, mut reasoning_pieces) = (0usize, 0usize);
        let t = Instant::now();
        let mut first_piece_ms = None;
        let out = gateway
            .turn(
                &profile,
                key.as_ref(),
                PrivacyMode::Any,
                &request,
                &mut |d: TurnDelta<'_>| {
                    first_piece_ms.get_or_insert_with(|| t.elapsed().as_millis());
                    match d {
                        TurnDelta::Text(_) => text_pieces += 1,
                        TurnDelta::Reasoning(_) => reasoning_pieces += 1,
                        TurnDelta::ToolCall { .. } => {}
                    }
                },
                &Cancel::new(),
            )
            .await?;
        println!(
            "Шаг {step}: {:?} · вход {:?} (из кэша {:?}) · выход {:?} (рассуждения {:?}) · кусков текста {text_pieces}, рассуждений {reasoning_pieces} · первый кусок {:?} мс, всего {} мс",
            out.stop,
            out.input_tokens,
            out.cached_tokens,
            out.output_tokens,
            out.reasoning_tokens,
            first_piece_ms,
            t.elapsed().as_millis()
        );
        if !out.message.reasoning.is_empty() {
            println!("  рассуждения: {}", short(&out.message.reasoning, 160));
        }
        let calls = out.message.calls.clone();
        let complete = out.calls_complete();
        let stop = out.stop.clone();
        let text = out.message.text.clone();
        request.messages.push(TurnMessage::Assistant(out.message));
        if calls.is_empty() || !complete {
            println!("Ответ: {}", text.trim());
            let ok = stop == TurnStop::End && text.contains("562") && text.contains("Техснаб") && (image.is_none() || (text.contains("2607314") && text.contains("6850")));
            println!("ИТОГ: шагов {step}, вызовов {all_calls}, {} мс, проверка ответа: {}", started.elapsed().as_millis(), if ok { "да" } else { "НЕТ" });
            std::process::exit(if ok { 0 } else { 1 });
        }
        for c in &calls {
            all_calls += 1;
            let result = run_tool(c, image.as_deref());
            println!("  вызов {} {} → {}{}", c.name, short(&c.arguments, 80), if result.is_error { "ошибка: " } else { "" }, result.parts.iter().map(|p| match p { Part::Text { text } => short(text, 60), Part::Image { .. } => "[картинка]".to_string() }).collect::<Vec<_>>().join(" + "));
            request.messages.push(TurnMessage::Tool(result));
        }
    }
    println!("ИТОГ: предел шагов ({MAX_STEPS}) без ответа");
    std::process::exit(1);
}
