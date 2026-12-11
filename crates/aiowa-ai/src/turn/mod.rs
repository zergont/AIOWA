//! Ход агента (`docs/agent-design.md`, шаг А1): обращение к модели с инструментами и картинками.
//!
//! Рядом с прежним [`Gateway::chat`], который остаётся как был («Совет», разбор запроса):
//! [`Gateway::turn`] принимает разговор из сообщений трёх видов — пользователь, модель, результат
//! инструмента, — описания инструментов и отдаёт ответ модели: текст, вызовы инструментов,
//! рассуждения и счётчики токенов вместе с попавшими в кэш. Политика приватности, таймауты, отмена
//! и журнал обращений — те же, что у `chat`.
//!
//! Вызывающий (ядро агента) сам проверяет аргументы вызовов по схемам и сам решает, выполнять ли
//! их: если ответ оборвался ([`TurnStop::MaxTokens`], [`TurnStop::Refusal`]), вызовы в нём могут
//! быть неполными — см. [`TurnOutcome::calls_complete`].

pub mod anthropic;
pub mod openai;

use crate::sse::{SseEvent, SseParser};
use crate::{endpoint, headers, hex, now_ms, race, read_json, status_error, AiError, CallRecord, Cancel, Effort, Gateway, PrivacyMode, Profile, ProviderKind};
use reqwest::header::{HeaderValue, ACCEPT, CONTENT_TYPE};
use secrecy::SecretString;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::time::{Duration, Instant};
use tracing::info;

/// Часть сообщения: текст или картинка.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Part {
    Text { text: String },
    /// `media_type` — `image/png`, `image/jpeg`, `image/webp` или `image/gif`; `data` — base64 без
    /// переводов строк.
    Image { media_type: String, data: String },
}

impl Part {
    pub fn text(text: impl Into<String>) -> Self {
        Part::Text { text: text.into() }
    }

    pub fn image(media_type: impl Into<String>, data: impl Into<String>) -> Self {
        Part::Image { media_type: media_type.into(), data: data.into() }
    }
}

/// Описание инструмента для модели: имя, назначение и схема аргументов (JSON Schema, объект).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub schema: Value,
}

/// Вызов инструмента, как его написала модель.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCall {
    /// Номер вызова от сервера: с ним возвращается результат ([`ToolResult::call_id`]).
    pub id: String,
    pub name: String,
    /// Аргументы текстом, как пришли: модель может написать и не JSON. Разбор — [`ToolCall::args`].
    pub arguments: String,
}

impl ToolCall {
    /// Аргументы как объект JSON. Пустой текст — пустой объект (инструмент без аргументов). Ошибка —
    /// текст для модели: что именно не так.
    pub fn args(&self) -> Result<Map<String, Value>, String> {
        let raw = self.arguments.trim();
        if raw.is_empty() {
            return Ok(Map::new());
        }
        match serde_json::from_str::<Value>(raw) {
            Ok(Value::Object(m)) => Ok(m),
            Ok(_) => Err("аргументы вызова должны быть объектом JSON".into()),
            Err(e) => Err(format!("аргументы вызова — не JSON: {e}")),
        }
    }

    /// Аргументы для повторной отправки в истории: объект, а если модель написала не объект —
    /// пустой (что было не так, модели говорит результат вызова).
    fn args_or_empty(&self) -> Map<String, Value> {
        self.args().unwrap_or_default()
    }
}

/// Ответ модели в том виде, в каком его прислал сервер, — чтобы вернуть в следующем запросе без
/// изменений. Нужен Anthropic: блоки размышлений с подписью принимаются только нетронутыми.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Native {
    pub kind: ProviderKind,
    pub content: Value,
}

/// Сообщение модели: текст, вызовы инструментов, рассуждения.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct AssistantMessage {
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub calls: Vec<ToolCall>,
    /// Рассуждения, если сервер прислал их отдельно. В историю запроса не возвращаются (кроме
    /// блоков [`AssistantMessage::native`]); для журнала и «Показать ход мысли».
    #[serde(default)]
    pub reasoning: String,
    #[serde(default)]
    pub native: Option<Native>,
}

/// Результат вызова инструмента.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolResult {
    pub call_id: String,
    /// Имя инструмента — для подписи картинок у серверов, где они идут отдельным сообщением.
    pub name: String,
    pub parts: Vec<Part>,
    /// Вызов не удался: текст результата — объяснение для модели.
    #[serde(default)]
    pub is_error: bool,
}

impl ToolResult {
    pub fn text(call: &ToolCall, text: impl Into<String>) -> Self {
        Self { call_id: call.id.clone(), name: call.name.clone(), parts: vec![Part::text(text)], is_error: false }
    }

    pub fn error(call: &ToolCall, text: impl Into<String>) -> Self {
        Self { call_id: call.id.clone(), name: call.name.clone(), parts: vec![Part::text(text)], is_error: true }
    }
}

/// Сообщение разговора.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "role", rename_all = "snake_case")]
pub enum TurnMessage {
    User { parts: Vec<Part> },
    Assistant(AssistantMessage),
    /// Результаты вызовов идут сразу за сообщением модели, все подряд, в порядке вызовов.
    Tool(ToolResult),
}

impl TurnMessage {
    pub fn user(text: impl Into<String>) -> Self {
        TurnMessage::User { parts: vec![Part::text(text)] }
    }
}

/// Запрос хода.
#[derive(Debug, Clone)]
pub struct TurnRequest {
    /// Функция для журнала обращений: «агент», «исполнитель».
    pub feature: &'static str,
    pub system: String,
    pub tools: Vec<ToolSpec>,
    pub messages: Vec<TurnMessage>,
    /// Предел длины ответа. Рассуждения модели в него входят: при глубоких рассуждениях нужен
    /// запас (замер 11.12.2026: на xhigh ответ в 4000 токенов обрывался).
    pub max_tokens: u32,
    /// Глубина рассуждений: у Anthropic — `output_config.effort`, у OpenAI-совместимых —
    /// `reasoning_effort`. `None` — поле не передаётся (решает сервер или дополнительные поля
    /// профиля).
    pub effort: Option<Effort>,
    /// Просить у Anthropic читаемое изложение размышлений (`thinking.display: summarized`).
    /// Старые модели (до Claude 4.6) этого поля не принимают — для них выключить.
    pub show_reasoning: bool,
}

/// Чем закончился ответ.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnStop {
    /// Модель закончила сама, вызовов нет.
    End,
    /// Модель ждёт результатов вызовов.
    ToolUse,
    /// Упёрлась в предел длины ответа: вызовы могут быть оборваны.
    MaxTokens,
    /// Отказ (фильтры провайдера): вызовы не выполнять.
    Refusal,
    Other(String),
}

impl TurnStop {
    fn code(&self) -> &str {
        match self {
            TurnStop::End | TurnStop::ToolUse => "ok",
            TurnStop::MaxTokens => "max_tokens",
            TurnStop::Refusal => "refusal",
            TurnStop::Other(_) => "other",
        }
    }
}

/// Ответ модели на ход.
#[derive(Debug, Clone, PartialEq)]
pub struct TurnOutcome {
    /// Сообщение модели: его же класть в историю следующего запроса.
    pub message: AssistantMessage,
    pub stop: TurnStop,
    /// Все токены запроса, вместе с попавшими в кэш.
    pub input_tokens: Option<u64>,
    /// Сколько токенов запроса сервер взял из кэша (если он это называет).
    pub cached_tokens: Option<u64>,
    /// Токены ответа, вместе с рассуждениями.
    pub output_tokens: Option<u64>,
    /// Сколько из них ушло на рассуждения (если сервер это называет).
    pub reasoning_tokens: Option<u64>,
    /// Модель, которую назвал сервер.
    pub model: Option<String>,
}

impl TurnOutcome {
    /// Вызовы пришли целиком и их можно выполнять: ответ не оборван пределом длины и не отказ.
    pub fn calls_complete(&self) -> bool {
        matches!(self.stop, TurnStop::End | TurnStop::ToolUse)
    }
}

/// Что пришло по ходу ответа (если сервер отдаёт поток; иначе — одним куском в конце).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnDelta<'a> {
    Text(&'a str),
    Reasoning(&'a str),
    /// Модель начала писать вызов инструмента.
    ToolCall { name: &'a str },
}

/// Приёмник кусков ответа.
pub type DeltaSink<'a> = dyn FnMut(TurnDelta<'_>) + Send + 'a;

impl Gateway {
    /// Ход агента: запрос с инструментами, ответ — текст и вызовы. Каждое обращение, дошедшее до
    /// сервера (успех или отказ), попадает в журнал, как у [`Gateway::chat`].
    pub async fn turn(&self, profile: &Profile, key: Option<&SecretString>, mode: PrivacyMode, req: &TurnRequest, on_delta: &mut DeltaSink<'_>, cancel: &Cancel) -> Result<TurnOutcome, AiError> {
        let place = profile.place();
        if !mode.allows(place) {
            return Err(AiError::Policy);
        }
        let model = profile.model.trim();
        if model.is_empty() {
            return Err(AiError::NoModel);
        }
        let base = profile.api_base()?;
        let (url, body) = match profile.kind {
            ProviderKind::Anthropic => (endpoint(&base, "/v1/messages"), anthropic::request_body(model, req)),
            ProviderKind::OpenAi => {
                let cloud = base.host_str().is_some_and(|h| h == "api.openai.com");
                let extra = profile.extra_fields()?;
                (endpoint(&base, "/chat/completions"), openai::request_body(model, req, cloud, extra.as_ref()))
            }
        };
        let bytes = serde_json::to_vec(&body).map_err(|e| AiError::Protocol(e.to_string()))?;
        let sha = hex(&Sha256::digest(&bytes));
        let started = Instant::now();
        let at_ms = now_ms();
        let result = self.turn_stream(profile, key, url, bytes, on_delta, cancel).await;
        let outcome = match &result {
            Ok(o) => o.stop.code().to_string(),
            Err(e) => e.code().to_string(),
        };
        let (input_tokens, output_tokens) = result.as_ref().map(|o| (o.input_tokens, o.output_tokens)).unwrap_or((None, None));
        let calls = result.as_ref().map(|o| o.message.calls.len()).unwrap_or(0);
        let cached = result.as_ref().ok().and_then(|o| o.cached_tokens);
        let record = CallRecord {
            at_ms,
            feature: req.feature.to_string(),
            profile_id: profile.id.clone(),
            host: profile.host(),
            place,
            model: model.to_string(),
            input_tokens,
            output_tokens,
            duration_ms: started.elapsed().as_millis() as u64,
            outcome,
            request_sha256: sha,
        };
        info!(feature = req.feature, place = ?place, outcome = %record.outcome, ms = record.duration_ms, input = ?input_tokens, cached = ?cached, output = ?output_tokens, calls, "ход агента: обращение к модели");
        (self.journal)(record);
        result
    }

    async fn turn_stream(&self, profile: &Profile, key: Option<&SecretString>, url: url::Url, body: Vec<u8>, on_delta: &mut DeltaSink<'_>, cancel: &Cancel) -> Result<TurnOutcome, AiError> {
        let timeout = Duration::from_secs(profile.timeout_s.into());
        let mut h = headers(profile.kind, key)?;
        h.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        h.insert(ACCEPT, HeaderValue::from_static("text/event-stream"));
        let send = self.client.post(url).headers(h).body(body).send();
        let mut resp = race(cancel, timeout, send).await?;
        if !resp.status().is_success() {
            return Err(status_error(resp, profile.kind, cancel).await);
        }
        // Сервер ответил целиком, без потока: всё — одним куском.
        let content_type = resp.headers().get(CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("").to_ascii_lowercase();
        if content_type.starts_with("application/json") {
            let v = read_json(resp, timeout, cancel).await?;
            let out = match profile.kind {
                ProviderKind::Anthropic => anthropic::parse_message(&v)?,
                ProviderKind::OpenAi => openai::parse_completion(&v)?,
            };
            if !out.message.reasoning.is_empty() {
                on_delta(TurnDelta::Reasoning(&out.message.reasoning));
            }
            if !out.message.text.is_empty() {
                on_delta(TurnDelta::Text(&out.message.text));
            }
            for c in &out.message.calls {
                on_delta(TurnDelta::ToolCall { name: &c.name });
            }
            return Ok(out);
        }
        let mut parser = SseParser::new();
        let mut proto = match profile.kind {
            ProviderKind::Anthropic => Proto::Anthropic(Box::default()),
            ProviderKind::OpenAi => Proto::OpenAi(Box::default()),
        };
        'read: loop {
            let chunk = race(cancel, timeout, resp.chunk()).await?;
            let Some(chunk) = chunk else { break };
            for ev in parser.push(&chunk).map_err(AiError::Protocol)? {
                if proto.on_event(&ev, on_delta)? {
                    break 'read;
                }
            }
        }
        for ev in parser.finish() {
            if proto.on_event(&ev, on_delta)? {
                break;
            }
        }
        proto.finish()
    }
}

/// Разбор потока ответа по протоколу подключения.
enum Proto {
    Anthropic(Box<anthropic::Stream>),
    OpenAi(Box<openai::Stream>),
}

impl Proto {
    fn on_event(&mut self, ev: &SseEvent, on_delta: &mut DeltaSink<'_>) -> Result<bool, AiError> {
        match self {
            Proto::Anthropic(s) => s.on_event(ev, on_delta),
            Proto::OpenAi(s) => s.on_event(ev, on_delta),
        }
    }

    fn finish(self) -> Result<TurnOutcome, AiError> {
        match self {
            Proto::Anthropic(s) => s.finish(),
            Proto::OpenAi(s) => s.finish(),
        }
    }
}

/// Тексты частей одним куском (части разделены пустой строкой) и картинки отдельно.
fn split_parts(parts: &[Part]) -> (String, Vec<(&str, &str)>) {
    let mut text = String::new();
    let mut images = Vec::new();
    for p in parts {
        match p {
            Part::Text { text: t } if !t.is_empty() => {
                if !text.is_empty() {
                    text.push_str("\n\n");
                }
                text.push_str(t);
            }
            Part::Text { .. } => {}
            Part::Image { media_type, data } => images.push((media_type.as_str(), data.as_str())),
        }
    }
    (text, images)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn call_arguments_object_empty_and_broken() {
        let call = |a: &str| ToolCall { id: "c1".into(), name: "search_mail".into(), arguments: a.into() };
        assert_eq!(call(r#"{"query":"счёт","limit":5}"#).args().unwrap()["limit"], 5);
        assert!(call("  ").args().unwrap().is_empty(), "инструмент без аргументов");
        assert!(call("[1,2]").args().unwrap_err().contains("объектом"));
        assert!(call(r#"{"query":"сч"#).args().unwrap_err().contains("не JSON"));
        assert!(call("не json").args_or_empty().is_empty());
    }

    #[test]
    fn messages_survive_json_round_trip() {
        let call = ToolCall { id: "toolu_1".into(), name: "get_message".into(), arguments: r#"{"id":7}"#.into() };
        let messages = vec![
            TurnMessage::User { parts: vec![Part::text("Что в письме?"), Part::image("image/png", "AAAA")] },
            TurnMessage::Assistant(AssistantMessage {
                text: "Смотрю".into(),
                calls: vec![call.clone()],
                reasoning: "надо прочитать".into(),
                native: Some(Native { kind: ProviderKind::Anthropic, content: serde_json::json!([{ "type": "thinking", "thinking": "", "signature": "sig" }]) }),
            }),
            TurnMessage::Tool(ToolResult::error(&call, "письмо не найдено")),
        ];
        let text = serde_json::to_string(&messages).unwrap();
        assert!(text.contains(r#""role":"tool""#) && text.contains(r#""kind":"anthropic""#), "{text}");
        let back: Vec<TurnMessage> = serde_json::from_str(&text).unwrap();
        assert_eq!(back, messages);
    }

    #[test]
    fn stop_codes_and_complete_calls() {
        assert_eq!((TurnStop::End.code(), TurnStop::ToolUse.code(), TurnStop::MaxTokens.code()), ("ok", "ok", "max_tokens"));
        let mut out = TurnOutcome { message: AssistantMessage::default(), stop: TurnStop::ToolUse, input_tokens: None, cached_tokens: None, output_tokens: None, reasoning_tokens: None, model: None };
        assert!(out.calls_complete());
        out.stop = TurnStop::MaxTokens;
        assert!(!out.calls_complete(), "оборванный ответ: вызовы не выполнять");
        let parts = [Part::text("а"), Part::text(""), Part::image("image/png", "QQ=="), Part::text("б")];
        let (text, images) = split_parts(&parts);
        assert_eq!((text.as_str(), images), ("а\n\nб", vec![("image/png", "QQ==")]));
    }
}
