//! Ход агента по Messages API Anthropic: `tools`, блоки `tool_use` и `tool_result`, картинки,
//! блоки размышлений.
//!
//! Правила протокола, которые здесь соблюдены:
//! - ответ модели возвращается в следующем запросе теми же блоками, что пришли
//!   ([`super::Native`]): блоки размышлений с подписью принимаются только нетронутыми;
//! - результаты всех вызовов одного ответа идут одним сообщением пользователя;
//! - аргументы вызова в потоке приходят кусками (`input_json_delta`) и без проверки сервером
//!   (`eager_input_streaming`): разбор строгий, негодные аргументы остаются текстом в
//!   [`super::ToolCall::arguments`], а проверку по схеме делает вызывающий;
//! - голова запроса (инструменты, системный промпт, история) кэшируется: `cache_control` на
//!   запросе ставит отметку на последний блок сам;
//! - токены запроса — сумма `input_tokens`, `cache_creation_input_tokens` и
//!   `cache_read_input_tokens`.

use super::{AssistantMessage, DeltaSink, Native, Part, ToolCall, ToolResult, TurnDelta, TurnMessage, TurnOutcome, TurnRequest, TurnStop};
use crate::sse::SseEvent;
use crate::{AiError, Effort, ProviderKind};
use serde_json::{json, Value};

pub fn request_body(model: &str, req: &TurnRequest) -> Value {
    let mut messages: Vec<Value> = Vec::with_capacity(req.messages.len());
    // Результаты вызовов подряд — одним сообщением пользователя.
    let mut results: Vec<Value> = Vec::new();
    for m in &req.messages {
        let (role, blocks) = match m {
            TurnMessage::Tool(r) => {
                results.push(tool_result(r));
                continue;
            }
            TurnMessage::User { parts } => ("user", content_blocks(parts)),
            TurnMessage::Assistant(a) => ("assistant", assistant_blocks(a)),
        };
        // Сообщение без содержимого сервер не принимает: пропускается.
        if blocks.is_empty() {
            continue;
        }
        if !results.is_empty() {
            messages.push(json!({ "role": "user", "content": std::mem::take(&mut results) }));
        }
        messages.push(json!({ "role": role, "content": blocks }));
    }
    if !results.is_empty() {
        messages.push(json!({ "role": "user", "content": results }));
    }

    let mut body = json!({
        "model": model,
        "max_tokens": req.max_tokens,
        "stream": true,
        "cache_control": { "type": "ephemeral" },
        "messages": messages,
    });
    if !req.system.is_empty() {
        body["system"] = json!(req.system);
    }
    if !req.tools.is_empty() {
        let tools: Vec<Value> = req.tools.iter().map(|t| json!({ "name": t.name, "description": t.description, "input_schema": t.schema, "eager_input_streaming": true })).collect();
        body["tools"] = json!(tools);
    }
    if let Some(e) = req.effort {
        body["output_config"] = json!({ "effort": effort_name(e) });
    }
    if req.show_reasoning {
        body["thinking"] = json!({ "type": "adaptive", "display": "summarized" });
    }
    body
}

pub(crate) fn effort_name(e: Effort) -> &'static str {
    match e {
        Effort::Low => "low",
        Effort::Medium => "medium",
        Effort::High => "high",
        Effort::XHigh => "xhigh",
        Effort::Max => "max",
    }
}

fn content_blocks(parts: &[Part]) -> Vec<Value> {
    parts
        .iter()
        .filter_map(|p| match p {
            Part::Text { text } if text.is_empty() => None,
            Part::Text { text } => Some(json!({ "type": "text", "text": text })),
            Part::Image { media_type, data } => Some(json!({ "type": "image", "source": { "type": "base64", "media_type": media_type, "data": data } })),
        })
        .collect()
}

/// Блоки сообщения модели: свои же, если ответ пришёл от Anthropic; иначе (разговор начат на
/// другом сервере) — собранные из текста и вызовов.
fn assistant_blocks(a: &AssistantMessage) -> Vec<Value> {
    if let Some(Native { kind: ProviderKind::Anthropic, content }) = &a.native
        && let Some(blocks) = content.as_array()
        && !blocks.is_empty()
    {
        return blocks.clone();
    }
    let mut blocks = Vec::with_capacity(a.calls.len() + 1);
    if !a.text.is_empty() {
        blocks.push(json!({ "type": "text", "text": a.text }));
    }
    for c in &a.calls {
        blocks.push(json!({ "type": "tool_use", "id": call_id(&c.id), "name": c.name, "input": c.args_or_empty() }));
    }
    blocks
}

/// Номер вызова: у Anthropic — латиница, цифры, `_` и `-`. Номера других серверов приводятся к
/// этому виду одинаково в вызове и в результате.
fn call_id(id: &str) -> String {
    let s: String = id.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' }).collect();
    if s.is_empty() { "call".into() } else { s }
}

fn tool_result(r: &ToolResult) -> Value {
    let blocks = content_blocks(&r.parts);
    let content = match blocks.as_slice() {
        [] => json!("(пустой результат)"),
        [only] if only["type"] == "text" => only["text"].clone(),
        _ => json!(blocks),
    };
    let mut v = json!({ "type": "tool_result", "tool_use_id": call_id(&r.call_id), "content": content });
    if r.is_error {
        v["is_error"] = json!(true);
    }
    v
}

fn stop_reason(s: &str) -> TurnStop {
    match s {
        "end_turn" | "stop_sequence" => TurnStop::End,
        "tool_use" => TurnStop::ToolUse,
        "max_tokens" | "model_context_window_exceeded" => TurnStop::MaxTokens,
        "refusal" => TurnStop::Refusal,
        other => TurnStop::Other(other.to_string()),
    }
}

#[derive(Debug, Default)]
struct Usage {
    fresh: Option<u64>,
    cache_write: Option<u64>,
    cache_read: Option<u64>,
    output: Option<u64>,
}

impl Usage {
    fn read(&mut self, u: &Value) {
        if let Some(n) = u["input_tokens"].as_u64() {
            self.fresh = Some(n);
        }
        if let Some(n) = u["cache_creation_input_tokens"].as_u64() {
            self.cache_write = Some(n);
        }
        if let Some(n) = u["cache_read_input_tokens"].as_u64() {
            self.cache_read = Some(n);
        }
        if let Some(n) = u["output_tokens"].as_u64() {
            self.output = Some(n);
        }
    }

    /// Все токены запроса: свежие, записанные в кэш и взятые из него.
    fn input(&self) -> Option<u64> {
        if self.fresh.is_none() && self.cache_write.is_none() && self.cache_read.is_none() {
            return None;
        }
        Some(self.fresh.unwrap_or(0) + self.cache_write.unwrap_or(0) + self.cache_read.unwrap_or(0))
    }
}

/// Сообщение модели из блоков ответа: текст, рассуждения, вызовы; сами блоки — в `native`.
/// `raw_inputs` — текст аргументов вызова по номеру блока, если он пришёл потоком.
fn message_from_blocks(blocks: Vec<Value>, raw_inputs: &[Option<String>]) -> AssistantMessage {
    let mut text = String::new();
    let mut reasoning = String::new();
    let mut calls = Vec::new();
    for (i, b) in blocks.iter().enumerate() {
        match b["type"].as_str() {
            Some("text") => text.push_str(b["text"].as_str().unwrap_or("")),
            Some("thinking") => {
                let t = b["thinking"].as_str().unwrap_or("");
                if !t.is_empty() {
                    if !reasoning.is_empty() {
                        reasoning.push_str("\n\n");
                    }
                    reasoning.push_str(t);
                }
            }
            Some("tool_use") => {
                let arguments = raw_inputs.get(i).cloned().flatten().unwrap_or_else(|| b["input"].to_string());
                calls.push(ToolCall { id: b["id"].as_str().unwrap_or("").to_string(), name: b["name"].as_str().unwrap_or("").to_string(), arguments });
            }
            _ => {}
        }
    }
    AssistantMessage { text, calls, reasoning, native: Some(Native { kind: ProviderKind::Anthropic, content: Value::Array(blocks) }) }
}

/// Ответ целиком (без потока).
pub fn parse_message(v: &Value) -> Result<TurnOutcome, AiError> {
    let blocks = v["content"].as_array().ok_or_else(|| AiError::Protocol("в ответе нет content".into()))?.clone();
    let mut usage = Usage::default();
    usage.read(&v["usage"]);
    let message = message_from_blocks(blocks, &[]);
    let stop = v["stop_reason"].as_str().map(stop_reason).unwrap_or(if message.calls.is_empty() { TurnStop::End } else { TurnStop::ToolUse });
    Ok(TurnOutcome { message, stop, input_tokens: usage.input(), cached_tokens: usage.cache_read, output_tokens: usage.output, reasoning_tokens: None, model: v["model"].as_str().map(str::to_string) })
}

/// Блоков в одном ответе самое большее (защита памяти от негодного `index`).
const MAX_BLOCKS: usize = 512;

/// Состояние разбора одного ответа в потоке: блоки собираются в том виде, в каком их надо
/// вернуть серверу.
#[derive(Debug, Default)]
pub struct Stream {
    blocks: Vec<Value>,
    /// Текст аргументов вызова по номеру блока.
    inputs: Vec<Option<String>>,
    model: Option<String>,
    stop: Option<TurnStop>,
    usage: Usage,
    done: bool,
}

impl Stream {
    /// Событие потока. `Ok(true)` — ответ закончен.
    pub fn on_event(&mut self, ev: &SseEvent, on_delta: &mut DeltaSink<'_>) -> Result<bool, AiError> {
        let kind = ev.event.as_deref().unwrap_or("");
        if kind == "ping" {
            return Ok(false);
        }
        let v: Value = serde_json::from_str(&ev.data).map_err(|_| AiError::Protocol("непонятный кусок потока Anthropic".into()))?;
        let kind = if kind.is_empty() { v["type"].as_str().unwrap_or("") } else { kind };
        match kind {
            "message_start" => {
                let m = &v["message"];
                self.model = m["model"].as_str().map(str::to_string);
                self.usage.read(&m["usage"]);
            }
            "content_block_start" => {
                let Some(i) = self.slot(&v) else { return Ok(false) };
                let block = v["content_block"].clone();
                if block["type"] == "tool_use" {
                    self.inputs[i] = Some(String::new());
                    if let Some(name) = block["name"].as_str() {
                        on_delta(TurnDelta::ToolCall { name });
                    }
                }
                self.blocks[i] = block;
            }
            "content_block_delta" => {
                let Some(i) = self.slot(&v) else { return Ok(false) };
                let d = &v["delta"];
                match d["type"].as_str() {
                    Some("text_delta") => {
                        if let Some(t) = d["text"].as_str() {
                            append(&mut self.blocks[i], "text", t);
                            on_delta(TurnDelta::Text(t));
                        }
                    }
                    Some("thinking_delta") => {
                        if let Some(t) = d["thinking"].as_str() {
                            append(&mut self.blocks[i], "thinking", t);
                            if !t.is_empty() {
                                on_delta(TurnDelta::Reasoning(t));
                            }
                        }
                    }
                    Some("signature_delta") => {
                        if let Some(s) = d["signature"].as_str() {
                            append(&mut self.blocks[i], "signature", s);
                        }
                    }
                    Some("input_json_delta") => {
                        if let Some(p) = d["partial_json"].as_str() {
                            self.inputs[i].get_or_insert_with(String::new).push_str(p);
                        }
                    }
                    _ => {}
                }
            }
            "message_delta" => {
                if let Some(s) = v["delta"]["stop_reason"].as_str() {
                    self.stop = Some(stop_reason(s));
                }
                self.usage.read(&v["usage"]);
            }
            "message_stop" => {
                self.done = true;
                return Ok(true);
            }
            "error" => return Err(stream_error(&v["error"])),
            _ => {}
        }
        Ok(false)
    }

    /// Место блока по `index` события.
    fn slot(&mut self, v: &Value) -> Option<usize> {
        let i = v["index"].as_u64()? as usize;
        if i >= MAX_BLOCKS {
            return None;
        }
        if self.blocks.len() <= i {
            self.blocks.resize(i + 1, Value::Null);
            self.inputs.resize(i + 1, None);
        }
        Some(i)
    }

    pub fn finish(mut self) -> Result<TurnOutcome, AiError> {
        if !self.done && self.stop.is_none() {
            return Err(AiError::Network("Соединение оборвалось посреди ответа модели".into()));
        }
        // Аргументы вызовов: в блок, который вернётся серверу, идёт объект; негодные — пустым
        // объектом, а их текст остаётся у вызова, чтобы модель получила ошибку разбора.
        for (block, raw) in self.blocks.iter_mut().zip(&self.inputs) {
            if block["type"] == "tool_use"
                && let Some(raw) = raw
            {
                let parsed = if raw.trim().is_empty() { Some(json!({})) } else { serde_json::from_str::<Value>(raw).ok().filter(Value::is_object) };
                block["input"] = parsed.unwrap_or_else(|| json!({}));
            }
        }
        // Пропуски в нумерации блоков (сервер так не делает) не должны попасть в историю; тексты
        // аргументов остаются при своих блоках.
        let mut blocks = Vec::with_capacity(self.blocks.len());
        let mut inputs = Vec::with_capacity(self.blocks.len());
        for (b, raw) in self.blocks.into_iter().zip(self.inputs) {
            if b.is_object() {
                blocks.push(b);
                // Пустой текст аргументов — вызов без аргументов.
                inputs.push(raw.map(|r| if r.trim().is_empty() { "{}".to_string() } else { r }));
            }
        }
        let message = message_from_blocks(blocks, &inputs);
        let stop = self.stop.unwrap_or(if message.calls.is_empty() { TurnStop::End } else { TurnStop::ToolUse });
        Ok(TurnOutcome { message, stop, input_tokens: self.usage.input(), cached_tokens: self.usage.cache_read, output_tokens: self.usage.output, reasoning_tokens: None, model: self.model })
    }
}

/// Дописать кусок в строковое поле блока. Кусок без начала блока (сервер или прокси пропустил
/// `content_block_start`) начинает блок сам: текст — `text`, размышления — `thinking`.
fn append(block: &mut Value, field: &str, piece: &str) {
    if !block.is_object() {
        *block = match field {
            "text" => json!({ "type": "text", "text": "" }),
            "thinking" => json!({ "type": "thinking", "thinking": "" }),
            _ => return,
        };
    }
    let mut s = block[field].as_str().unwrap_or("").to_string();
    s.push_str(piece);
    block[field] = Value::String(s);
}

/// Ошибка внутри потока (`event: error`): перегрузка — повторить позже, остальное — отказ.
fn stream_error(e: &Value) -> AiError {
    let kind = e["type"].as_str().unwrap_or("");
    let message = e["message"].as_str().unwrap_or("").to_string();
    match kind {
        "overloaded_error" | "rate_limit_error" => AiError::RateLimited { retry_after_s: None },
        "authentication_error" | "permission_error" => AiError::Auth,
        _ => AiError::Server { status: 0, message },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::turn::ToolSpec;

    fn ev(event: &str, data: &str) -> SseEvent {
        SseEvent { event: Some(event.into()), data: data.into() }
    }

    fn request(messages: Vec<TurnMessage>) -> TurnRequest {
        TurnRequest {
            feature: "агент",
            system: "Ты помощник по почте".into(),
            tools: vec![ToolSpec { name: "search_mail".into(), description: "Поиск писем".into(), schema: json!({ "type": "object", "properties": { "query": { "type": "string" } }, "required": ["query"] }) }],
            messages,
            max_tokens: 64000,
            effort: Some(Effort::XHigh),
            show_reasoning: true,
        }
    }

    #[test]
    fn body_returns_native_blocks_untouched_and_groups_results() {
        let native = json!([
            { "type": "thinking", "thinking": "Сначала поиск.", "signature": "EqQBCkYIAxgC" },
            { "type": "text", "text": "Ищу." },
            { "type": "tool_use", "id": "toolu_01", "name": "search_mail", "input": { "query": "счёт" } },
            { "type": "tool_use", "id": "toolu_02", "name": "get_attachment_pages", "input": { "attachment_id": 7 } }
        ]);
        let c1 = ToolCall { id: "toolu_01".into(), name: "search_mail".into(), arguments: r#"{"query":"счёт"}"#.into() };
        let c2 = ToolCall { id: "toolu_02".into(), name: "get_attachment_pages".into(), arguments: r#"{"attachment_id":7}"#.into() };
        let messages = vec![
            TurnMessage::User { parts: vec![Part::text("Что на шильдике?"), Part::image("image/jpeg", "QUJD")] },
            TurnMessage::Assistant(AssistantMessage { text: "Ищу.".into(), calls: vec![c1.clone(), c2.clone()], reasoning: "Сначала поиск.".into(), native: Some(Native { kind: ProviderKind::Anthropic, content: native.clone() }) }),
            TurnMessage::Tool(ToolResult::text(&c1, "найдено 2 письма")),
            TurnMessage::Tool(ToolResult { call_id: c2.id.clone(), name: c2.name.clone(), parts: vec![Part::text("стр. 1"), Part::image("image/png", "UE5H")], is_error: false }),
        ];
        let b = request_body("claude-opus-5-5", &request(messages));
        assert_eq!((b["model"].as_str(), b["stream"].as_bool(), b["max_tokens"].as_u64()), (Some("claude-opus-5-5"), Some(true), Some(64000)));
        assert_eq!(b["system"], "Ты помощник по почте");
        assert_eq!(b["cache_control"], json!({ "type": "ephemeral" }), "голова запроса кэшируется");
        assert_eq!(b["output_config"], json!({ "effort": "xhigh" }));
        assert_eq!(b["thinking"], json!({ "type": "adaptive", "display": "summarized" }));
        assert!(b.get("tool_choice").is_none() && b.get("temperature").is_none());
        assert_eq!(b["tools"][0], json!({ "name": "search_mail", "description": "Поиск писем", "input_schema": { "type": "object", "properties": { "query": { "type": "string" } }, "required": ["query"] }, "eager_input_streaming": true }));
        let m = b["messages"].as_array().unwrap();
        assert_eq!(m.iter().map(|x| x["role"].as_str().unwrap()).collect::<Vec<_>>(), ["user", "assistant", "user"]);
        assert_eq!(m[0]["content"][1], json!({ "type": "image", "source": { "type": "base64", "media_type": "image/jpeg", "data": "QUJD" } }));
        assert_eq!(m[1]["content"], native, "блоки ответа, с размышлениями и подписью, — без изменений");
        assert_eq!(m[2]["content"][0], json!({ "type": "tool_result", "tool_use_id": "toolu_01", "content": "найдено 2 письма" }));
        assert_eq!(
            m[2]["content"][1],
            json!({ "type": "tool_result", "tool_use_id": "toolu_02", "content": [{ "type": "text", "text": "стр. 1" }, { "type": "image", "source": { "type": "base64", "media_type": "image/png", "data": "UE5H" } }] }),
            "оба результата — одним сообщением, картинка внутри результата"
        );
    }

    #[test]
    fn body_builds_blocks_for_foreign_history() {
        // Разговор начат на своём сервере: блоков Anthropic нет, номера вызовов чужого вида.
        let call = ToolCall { id: "call:1/a".into(), name: "get_message".into(), arguments: "не json".into() };
        let messages = vec![
            TurnMessage::user("Прочитай письмо"),
            TurnMessage::Assistant(AssistantMessage { text: "Читаю".into(), calls: vec![call.clone()], reasoning: "думаю".into(), native: None }),
            TurnMessage::Tool(ToolResult::error(&call, "аргументы вызова — не JSON")),
            TurnMessage::Assistant(AssistantMessage::default()),
            TurnMessage::Tool(ToolResult { call_id: "x".into(), name: "y".into(), parts: vec![], is_error: false }),
        ];
        let mut req = request(messages);
        req.effort = Some(Effort::Max);
        req.show_reasoning = false;
        req.tools.clear();
        req.system.clear();
        let b = request_body("claude-haiku-5-5", &req);
        assert_eq!(b["output_config"]["effort"], "max");
        assert!(b.get("thinking").is_none() && b.get("tools").is_none() && b.get("system").is_none());
        let m = b["messages"].as_array().unwrap();
        assert_eq!(m.len(), 3, "пустое сообщение модели пропущено, результаты слиты");
        assert_eq!(m[1]["content"], json!([{ "type": "text", "text": "Читаю" }, { "type": "tool_use", "id": "call_1_a", "name": "get_message", "input": {} }]));
        assert_eq!(m[2]["content"][0], json!({ "type": "tool_result", "tool_use_id": "call_1_a", "content": "аргументы вызова — не JSON", "is_error": true }));
        assert_eq!(m[2]["content"][1]["content"], "(пустой результат)");
    }

    #[test]
    fn stream_thinking_text_and_two_calls() {
        let mut s = Stream::default();
        let mut seen: Vec<String> = Vec::new();
        let mut sink = |d: TurnDelta<'_>| {
            seen.push(match d {
                TurnDelta::Text(t) => format!("т:{t}"),
                TurnDelta::Reasoning(t) => format!("р:{t}"),
                TurnDelta::ToolCall { name } => format!("в:{name}"),
            })
        };
        let events = [
            ev("message_start", r#"{"type":"message_start","message":{"model":"claude-opus-5-5","usage":{"input_tokens":30,"cache_creation_input_tokens":200,"cache_read_input_tokens":9000,"output_tokens":1}}}"#),
            ev("content_block_start", r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}"#),
            ev("content_block_delta", r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"Сначала "}}"#),
            ev("content_block_delta", r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"поиск."}}"#),
            ev("content_block_delta", r#"{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"EqQBCkYIAxgC"}}"#),
            ev("content_block_stop", r#"{"type":"content_block_stop","index":0}"#),
            ev("ping", r#"{"type":"ping"}"#),
            ev("content_block_start", r#"{"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}"#),
            ev("content_block_delta", r#"{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"Ищу."}}"#),
            ev("content_block_stop", r#"{"type":"content_block_stop","index":1}"#),
            ev("content_block_start", r#"{"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"toolu_01","name":"search_mail","input":{}}}"#),
            ev("content_block_delta", r#"{"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{\"query\": \"сч"}}"#),
            ev("content_block_delta", r#"{"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"ёт\"}"}}"#),
            ev("content_block_stop", r#"{"type":"content_block_stop","index":2}"#),
            ev("content_block_start", r#"{"type":"content_block_start","index":3,"content_block":{"type":"tool_use","id":"toolu_02","name":"list_folders","input":{}}}"#),
            ev("content_block_stop", r#"{"type":"content_block_stop","index":3}"#),
            ev("message_delta", r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":85}}"#),
        ];
        for e in &events {
            assert!(!s.on_event(e, &mut sink).unwrap());
        }
        assert!(s.on_event(&ev("message_stop", r#"{"type":"message_stop"}"#), &mut sink).unwrap());
        let out = s.finish().unwrap();
        assert_eq!(seen, ["р:Сначала ", "р:поиск.", "т:Ищу.", "в:search_mail", "в:list_folders"]);
        assert_eq!(out.stop, TurnStop::ToolUse);
        assert_eq!((out.message.text.as_str(), out.message.reasoning.as_str()), ("Ищу.", "Сначала поиск."));
        assert_eq!(out.message.calls[0], ToolCall { id: "toolu_01".into(), name: "search_mail".into(), arguments: r#"{"query": "счёт"}"#.into() });
        assert_eq!(out.message.calls[1].arguments, "{}", "вызов без аргументов");
        assert_eq!((out.input_tokens, out.cached_tokens, out.output_tokens), (Some(9230), Some(9000), Some(85)));
        assert_eq!(out.model.as_deref(), Some("claude-opus-5-5"));
        let native = out.message.native.as_ref().unwrap();
        assert_eq!(native.kind, ProviderKind::Anthropic);
        assert_eq!(
            native.content,
            json!([
                { "type": "thinking", "thinking": "Сначала поиск.", "signature": "EqQBCkYIAxgC" },
                { "type": "text", "text": "Ищу." },
                { "type": "tool_use", "id": "toolu_01", "name": "search_mail", "input": { "query": "счёт" } },
                { "type": "tool_use", "id": "toolu_02", "name": "list_folders", "input": {} }
            ]),
            "блоки собраны так, как их надо вернуть серверу"
        );
        // Следующий запрос возвращает эти блоки как есть.
        let next = request_body("claude-opus-5-5", &request(vec![TurnMessage::user("а"), TurnMessage::Assistant(out.message.clone())]));
        assert_eq!(next["messages"][1]["content"], native.content);
    }

    #[test]
    fn stream_broken_input_cut_answer_and_errors() {
        let mut sink = |_: TurnDelta<'_>| {};
        // Аргументы оборваны пределом длины: текст остаётся у вызова, в блоке — пустой объект.
        let mut s = Stream::default();
        for e in [
            ev("content_block_start", r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_09","name":"create_draft","input":{}}}"#),
            ev("content_block_delta", r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"body\": \"Добрый де"}}"#),
            ev("message_delta", r#"{"type":"message_delta","delta":{"stop_reason":"max_tokens"},"usage":{"output_tokens":64000}}"#),
            ev("message_stop", r#"{"type":"message_stop"}"#),
        ] {
            s.on_event(&e, &mut sink).unwrap();
        }
        let out = s.finish().unwrap();
        assert_eq!(out.stop, TurnStop::MaxTokens);
        assert!(!out.calls_complete(), "оборванный вызов не выполняется");
        assert!(out.message.calls[0].args().is_err());
        assert_eq!(out.message.calls[0].arguments, r#"{"body": "Добрый де"#);
        assert_eq!(out.message.native.unwrap().content[0]["input"], json!({}));

        // Кусок текста без начала блока не теряется.
        let mut s = Stream::default();
        s.on_event(&ev("content_block_delta", r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Гот"}}"#), &mut sink).unwrap();
        s.on_event(&ev("content_block_delta", r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"ов"}}"#), &mut sink).unwrap();
        s.on_event(&ev("message_stop", r#"{"type":"message_stop"}"#), &mut sink).unwrap();
        let out = s.finish().unwrap();
        assert_eq!((out.message.text.as_str(), out.stop), ("Готов", TurnStop::End));
        assert_eq!(out.message.native.unwrap().content, json!([{ "type": "text", "text": "Готов" }]));

        let mut s = Stream::default();
        s.on_event(&ev("message_delta", r#"{"type":"message_delta","delta":{"stop_reason":"refusal"},"usage":{"output_tokens":0}}"#), &mut sink).unwrap();
        assert_eq!(s.finish().unwrap().stop, TurnStop::Refusal);

        let mut s = Stream::default();
        let err = s.on_event(&ev("error", r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#), &mut sink).unwrap_err();
        assert!(matches!(err, AiError::RateLimited { .. }));

        let mut s = Stream::default();
        s.on_event(&ev("content_block_start", r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#), &mut sink).unwrap();
        assert!(matches!(s.finish(), Err(AiError::Network(_))), "без конца ответа — обрыв");
    }

    #[test]
    fn whole_message_without_stream() {
        let v: Value = serde_json::from_str(
            r#"{"model":"claude-opus-5-5","stop_reason":"tool_use","content":[
                {"type":"thinking","thinking":"","signature":"sig"},
                {"type":"redacted_thinking","data":"xxxx"},
                {"type":"tool_use","id":"toolu_05","name":"get_message","input":{"id":41}}],
              "usage":{"input_tokens":12,"cache_read_input_tokens":700,"output_tokens":33}}"#,
        )
        .unwrap();
        let o = parse_message(&v).unwrap();
        assert_eq!(o.stop, TurnStop::ToolUse);
        assert_eq!(o.message.calls[0].args().unwrap()["id"], 41);
        assert_eq!(o.message.reasoning, "", "пустое изложение размышлений — пустая строка");
        assert_eq!((o.input_tokens, o.cached_tokens, o.output_tokens), (Some(712), Some(700), Some(33)));
        assert_eq!(o.message.native.unwrap().content.as_array().unwrap().len(), 3, "незнакомые блоки тоже возвращаются");
        assert!(parse_message(&json!({ "type": "error" })).is_err());
    }
}
