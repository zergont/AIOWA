//! Подставные модель и почта для проверок агента: без сети и без базы писем.
#![allow(dead_code)]

use aiowa_agent::{AttachmentFact, Event, Level, Model, Observer, ToolDef, ToolReply, Tools};
use aiowa_ai::turn::{AssistantMessage, DeltaSink, Part, ToolCall, TurnDelta, TurnMessage, TurnOutcome, TurnRequest, TurnStop};
use aiowa_ai::{AiError, Cancel};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Duration;

// --- модель ----------------------------------------------------------------------------------

type Script = dyn Fn(&TurnRequest, usize) -> Result<TurnOutcome, AiError> + Send + Sync;

/// Модель, отвечающая по сценарию: функция от запроса и номера обращения (с нуля).
pub struct FakeModel {
    script: Box<Script>,
    pub delay: Duration,
    pub requests: Mutex<Vec<TurnRequest>>,
}

impl FakeModel {
    pub fn new(script: impl Fn(&TurnRequest, usize) -> Result<TurnOutcome, AiError> + Send + Sync + 'static) -> Self {
        Self { script: Box::new(script), delay: Duration::ZERO, requests: Mutex::new(Vec::new()) }
    }

    pub fn slow(mut self, delay: Duration) -> Self {
        self.delay = delay;
        self
    }

    pub fn request(&self, n: usize) -> TurnRequest {
        self.requests.lock().expect("запросы")[n].clone()
    }

    pub fn asked(&self) -> usize {
        self.requests.lock().expect("запросы").len()
    }
}

#[async_trait]
impl Model for FakeModel {
    async fn turn(&self, request: &TurnRequest, on_delta: &mut DeltaSink<'_>, cancel: &Cancel) -> Result<TurnOutcome, AiError> {
        let n = {
            let mut requests = self.requests.lock().expect("запросы");
            requests.push(request.clone());
            requests.len() - 1
        };
        if !self.delay.is_zero() {
            tokio::select! {
                _ = tokio::time::sleep(self.delay) => {}
                _ = cancel.cancelled() => return Err(AiError::Cancelled),
            }
        }
        let outcome = (self.script)(request, n)?;
        if !outcome.message.text.is_empty() {
            on_delta(TurnDelta::Text(&outcome.message.text));
        }
        Ok(outcome)
    }

    fn name(&self) -> String {
        "подставная".into()
    }
}

/// Ответ модели текстом.
pub fn say(text: &str) -> Result<TurnOutcome, AiError> {
    Ok(TurnOutcome { message: AssistantMessage { text: text.into(), ..Default::default() }, stop: TurnStop::End, input_tokens: None, cached_tokens: None, output_tokens: Some(10), reasoning_tokens: None, model: None })
}

/// Ответ модели вызовами; номер обращения делает номера вызовов разными.
pub fn call(n: usize, calls: Vec<(&str, Value)>) -> Result<TurnOutcome, AiError> {
    let calls = calls.into_iter().enumerate().map(|(i, (name, args))| ToolCall { id: format!("c{n}_{i}"), name: name.into(), arguments: args.to_string() }).collect();
    Ok(TurnOutcome { message: AssistantMessage { calls, ..Default::default() }, stop: TurnStop::ToolUse, input_tokens: None, cached_tokens: None, output_tokens: Some(20), reasoning_tokens: None, model: None })
}

/// Текст последнего сообщения запроса, если оно от пользователя или программы.
pub fn last_user(request: &TurnRequest) -> String {
    match request.messages.last() {
        Some(TurnMessage::User { parts }) => text_of(parts),
        _ => String::new(),
    }
}

pub fn text_of(parts: &[Part]) -> String {
    parts.iter().filter_map(|p| if let Part::Text { text } = p { Some(text.as_str()) } else { None }).collect::<Vec<_>>().join("\n")
}

/// Тексты результатов инструментов в запросе, по порядку.
pub fn tool_texts(request: &TurnRequest) -> Vec<String> {
    request.messages.iter().filter_map(|m| if let TurnMessage::Tool(r) = m { Some(text_of(&r.parts)) } else { None }).collect()
}

// --- наблюдатель -----------------------------------------------------------------------------

#[derive(Default)]
pub struct Recorder {
    pub events: Mutex<Vec<Event>>,
}

impl Observer for Recorder {
    fn event(&self, event: Event) {
        self.events.lock().expect("события").push(event);
    }
}

impl Recorder {
    pub fn all(&self) -> Vec<Event> {
        self.events.lock().expect("события").clone()
    }

    pub fn labels(&self) -> Vec<String> {
        self.all().into_iter().filter_map(|e| if let Event::Step { label, .. } = e { Some(label) } else { None }).collect()
    }
}

// --- почта -----------------------------------------------------------------------------------

#[derive(Clone)]
pub struct Letter {
    pub id: i64,
    pub conversation: i64,
    pub from: &'static str,
    pub to: Vec<&'static str>,
    pub subject: &'static str,
    pub body: String,
    /// Вложения: номер и имя файла.
    pub attachments: Vec<(i64, &'static str)>,
}

pub fn letter(id: i64, conversation: i64, from: &'static str, subject: &'static str, body: &str) -> Letter {
    Letter { id, conversation, from, to: vec!["sokolov@northwind.example"], subject, body: body.into(), attachments: Vec::new() }
}

/// PNG 900×1000 — один заголовок: агенту нужен только размер.
pub fn page_image() -> Part {
    Part::image("image/png", "iVBORw0KGgoAAAANSUhEUgAAA4QAAAPoCAIAAAAB")
}

#[derive(Default)]
pub struct FakeMail {
    pub letters: Vec<Letter>,
    pub book: Vec<&'static str>,
    pub delay: Duration,
    /// Ответ create_draft без номера письма: как если бы инструмент изменил вид ответа.
    pub no_draft_id: bool,
    /// Выполненные вызовы: имя и аргументы, в порядке начала.
    pub calls: Mutex<Vec<(String, Value)>>,
    pub drafts: Mutex<Vec<Value>>,
    running: AtomicUsize,
    pub max_running: AtomicUsize,
}

impl FakeMail {
    pub fn with(letters: Vec<Letter>) -> Self {
        Self { letters, ..Default::default() }
    }

    pub fn called(&self) -> Vec<String> {
        self.calls.lock().expect("вызовы").iter().map(|(n, _)| n.clone()).collect()
    }

    pub fn draft(&self, n: usize) -> Value {
        self.drafts.lock().expect("письма")[n].clone()
    }

    fn find(&self, id: i64) -> Option<&Letter> {
        self.letters.iter().find(|l| l.id == id)
    }

    fn letter_json(l: &Letter) -> Value {
        json!({
            "message_id": l.id, "conversation_id": l.conversation, "from": l.from, "to": l.to, "subject": l.subject, "text": l.body,
            "attachments": l.attachments.iter().map(|(id, name)| json!({ "attachment_id": id, "name": name })).collect::<Vec<_>>()
        })
    }

    fn attachment_name(&self, id: i64) -> Option<&'static str> {
        self.letters.iter().flat_map(|l| l.attachments.iter()).find(|(a, _)| *a == id).map(|(_, n)| *n)
    }

    fn run(&self, name: &str, args: &Value) -> ToolReply {
        let id = |key: &str| args.get(key).and_then(Value::as_i64).unwrap_or(0);
        let list = |key: &str| -> Option<Vec<String>> { args.get(key).and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(String::from).collect()) };
        match name {
            "search_mail" => {
                let q = args.get("query").and_then(Value::as_str).unwrap_or("").to_lowercase();
                let found: Vec<Value> = self.letters.iter().filter(|l| q.is_empty() || l.subject.to_lowercase().contains(&q) || l.body.to_lowercase().contains(&q)).map(|l| json!({ "message_id": l.id, "conversation_id": l.conversation, "from": l.from, "subject": l.subject })).collect();
                ToolReply::ok(json!({ "count": found.len(), "messages": found }).to_string())
            }
            "get_message" => match self.find(id("message_id")) {
                Some(l) => ToolReply::ok(Self::letter_json(l).to_string()),
                None => ToolReply::error("not_found", format!("Письма {} нет в локальной базе", id("message_id"))),
            },
            "get_conversation" => {
                let found: Vec<Value> = self.letters.iter().filter(|l| l.conversation == id("conversation_id")).map(Self::letter_json).collect();
                if found.is_empty() { ToolReply::error("not_found", "Беседы нет в локальной базе") } else { ToolReply::ok(json!({ "count": found.len(), "messages": found }).to_string()) }
            }
            "get_attachment_pages" => {
                let pages = args.get("count").and_then(Value::as_u64).unwrap_or(1) as usize;
                ToolReply { text: json!({ "attachment_id": id("attachment_id"), "pages": pages }).to_string(), images: (0..pages).map(|_| page_image()).collect(), outcome: "ok".into(), ..Default::default() }
            }
            "find_contacts" => ToolReply::ok(json!({ "count": self.book.len(), "people": self.book }).to_string()),
            "create_draft" => {
                let source = self.find(id("message_id"));
                let to = list("to").unwrap_or_else(|| source.map(|l| vec![l.from.to_string()]).unwrap_or_default());
                let mut attachments: Vec<Value> = args.get("attachment_ids").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_i64).filter_map(|a| self.attachment_name(a)).map(|n| json!({ "name": n, "size": 1000 })).collect();
                attachments.extend(list("files").unwrap_or_default().iter().map(|p| json!({ "name": p.rsplit(['\\', '/']).next().unwrap_or(p), "size": 1000 })));
                let mut drafts = self.drafts.lock().expect("письма");
                let draft = json!({ "draft_id": format!("d{}", drafts.len() + 1), "kind": args.get("kind").cloned().unwrap_or(json!("new")), "subject": args.get("subject").cloned().unwrap_or(json!("RE")), "to": to, "cc": list("cc").unwrap_or_default(), "attachments": attachments, "status": "Письмо НЕ отправлено." });
                drafts.push(draft.clone());
                let mut reply = draft;
                if self.no_draft_id {
                    reply.as_object_mut().expect("объект").remove("draft_id");
                }
                ToolReply::ok(reply.to_string())
            }
            "update_draft" => {
                let mut drafts = self.drafts.lock().expect("письма");
                let wanted = args.get("draft_id").and_then(Value::as_str).unwrap_or("");
                let Some(draft) = drafts.iter_mut().find(|d| d["draft_id"] == wanted) else { return ToolReply::error("not_found", "Письма с таким draft_id среди ждущих нет") };
                if let Some(to) = list("to") {
                    draft["to"] = json!(to);
                }
                if let Some(cc) = list("cc") {
                    draft["cc"] = json!(cc);
                }
                let added: Vec<Value> = args.get("add_attachment_ids").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_i64).filter_map(|a| self.attachment_name(a)).map(|n| json!({ "name": n, "size": 1000 })).collect();
                let files: Vec<Value> = list("add_files").unwrap_or_default().iter().map(|p| json!({ "name": p.rsplit(['\\', '/']).next().unwrap_or(p), "size": 1000 })).collect();
                if let Some(list) = draft["attachments"].as_array_mut() {
                    list.extend(added);
                    list.extend(files);
                }
                ToolReply::ok(draft.to_string())
            }
            other => ToolReply::error("invalid", format!("Неизвестный инструмент {other}")),
        }
    }
}

fn def(name: &str, level: Level, schema: Value) -> ToolDef {
    ToolDef { name: name.into(), description: format!("Подставной {name}"), schema, level }
}

#[async_trait]
impl Tools for FakeMail {
    fn defs(&self) -> Vec<ToolDef> {
        let strings = || json!({ "type": "array", "items": { "type": "string" } });
        let ints = || json!({ "type": "array", "items": { "type": "integer" } });
        vec![
            def("search_mail", Level::Read, json!({ "type": "object", "properties": { "query": { "type": "string" }, "limit": { "type": "integer", "minimum": 1, "maximum": 50 } }, "required": ["query"] })),
            def("get_message", Level::Read, json!({ "type": "object", "properties": { "message_id": { "type": "integer" } }, "required": ["message_id"] })),
            def("get_conversation", Level::Read, json!({ "type": "object", "properties": { "conversation_id": { "type": "integer" } }, "required": ["conversation_id"] })),
            def("get_attachment_pages", Level::Read, json!({ "type": "object", "properties": { "attachment_id": { "type": "integer" }, "count": { "type": "integer" } }, "required": ["attachment_id"] })),
            def("find_contacts", Level::Read, json!({ "type": "object", "properties": { "query": { "type": "string" } }, "required": ["query"] })),
            def("create_draft", Level::Write, json!({ "type": "object", "properties": { "kind": { "type": "string", "enum": ["new", "reply", "reply_all", "forward"] }, "message_id": { "type": "integer" }, "to": strings(), "cc": strings(), "subject": { "type": "string" }, "body": { "type": "string" }, "files": strings(), "attachment_ids": ints() } })),
            def("update_draft", Level::Write, json!({ "type": "object", "properties": { "draft_id": { "type": "string" }, "to": strings(), "cc": strings(), "body": { "type": "string" }, "add_attachment_ids": ints(), "add_files": strings() }, "required": ["draft_id"] })),
        ]
    }

    async fn call(&self, name: &str, args: &Value) -> ToolReply {
        self.calls.lock().expect("вызовы").push((name.to_string(), args.clone()));
        let now = self.running.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_running.fetch_max(now, Ordering::SeqCst);
        if !self.delay.is_zero() {
            tokio::time::sleep(self.delay).await;
        }
        let reply = self.run(name, args);
        self.running.fetch_sub(1, Ordering::SeqCst);
        reply
    }

    async fn own_addresses(&self) -> Vec<String> {
        vec!["sokolov@northwind.example".into()]
    }

    async fn thread_addresses(&self, message_id: i64) -> Vec<String> {
        let Some(source) = self.find(message_id) else { return Vec::new() };
        self.letters.iter().filter(|l| l.conversation == source.conversation).flat_map(|l| std::iter::once(l.from).chain(l.to.iter().copied())).map(String::from).collect()
    }

    async fn in_address_book(&self, addresses: &[String]) -> Vec<bool> {
        addresses.iter().map(|a| self.book.iter().any(|b| b.eq_ignore_ascii_case(a))).collect()
    }

    async fn attachment_fact(&self, attachment_id: i64, reference_message_id: Option<i64>) -> Option<AttachmentFact> {
        let owner = self.letters.iter().find(|l| l.attachments.iter().any(|(a, _)| *a == attachment_id))?;
        let name = self.attachment_name(attachment_id)?.to_string();
        let same_thread = reference_message_id.and_then(|id| self.find(id)).is_some_and(|r| r.conversation == owner.conversation);
        Some(AttachmentFact { name, same_thread })
    }
}
