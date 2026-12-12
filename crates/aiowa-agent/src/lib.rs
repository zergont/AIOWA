//! Агент AIOWA (`docs/agent-design.md`, шаг А2): ядро без окна и без Tauri.
//!
//! Просьба пользователя → запрос к модели с описаниями инструментов → модель отвечает текстом или
//! вызовами → код проверяет каждый вызов и выполняет → результаты возвращаются модели → повтор до
//! ответа без вызовов. С почтой и окном крейт связан тремя трейтами: [`Model`] (сервер модели),
//! [`Tools`] (инструменты почты и сведения для проверки писем) и [`Observer`] (события хода).
//! Поэтому он проверяется на подставной модели и подставных инструментах, без сети и без базы
//! почты.
//!
//! Что делает код, а не модель: набор инструментов ([`ToolDef`]; чего в нём нет, вызвать нельзя),
//! проверка аргументов ([`schema`]), пределы хода, разметка недоверенных данных ([`untrusted`]),
//! пометки подготовленных писем ([`guard`]), размер контекста ([`context`]), журнал ([`db`]),
//! источник каждой записи в память ([`memory`]) и набор «только чтение» у исполнителей ([`spawn`]).

pub mod context;
pub mod db;
pub mod guard;
pub mod labels;
pub mod memory;
pub mod prompt;
mod run;
pub mod schedule;
pub mod schema;
pub mod spawn;
pub mod transcript;
pub mod untrusted;
pub mod web;

pub use context::Compressed;
pub use db::{ConversationRow, ConversationState, Db, DbError};
pub use guard::{AttachmentFact, DraftCheck, Mark, MarkKind, Origin};
pub use memory::{MemoryChange, Note, NoteKind, NoteVersion};
pub use run::Agent;
pub use schedule::{Schedule, ScheduleChange};
pub use web::{WebHit, WebSearch};

use aiowa_ai::turn::{DeltaSink, Part, TurnOutcome, TurnRequest};
use aiowa_ai::{AiError, Cancel, Effort, Gateway, PrivacyMode, Profile};
use async_trait::async_trait;
use secrecy::SecretString;
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;

/// Уровень инструмента (БТ-2.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    /// Чтение: выполняется сразу, несколько вызовов — одновременно.
    Read,
    /// Запись у себя (письмо агента): выполняется сразу, по одному, в порядке модели.
    Write,
    /// Действие наружу (запрос в сеть): по одному, после фильтра исходящего; исполнителям не даётся.
    Outward,
}

impl Level {
    pub fn code(self) -> &'static str {
        match self {
            Level::Read => "read",
            Level::Write => "write",
            Level::Outward => "outward",
        }
    }
}

/// Инструмент в наборе агента.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolDef {
    pub name: String,
    pub description: String,
    /// Схема аргументов (JSON Schema, объект).
    pub schema: Value,
    pub level: Level,
}

/// Ответ инструмента.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ToolReply {
    /// Данные (у инструментов почты — JSON текстом) или текст отказа.
    pub text: String,
    /// Картинки: части [`Part::Image`].
    pub images: Vec<Part>,
    pub is_error: bool,
    /// Код исхода для журнала: `ok`, `invalid`, `not_found`, `denied`, `error`.
    pub outcome: String,
    /// Пояснение программы к данным: идёт модели после результата, вне недоверенного блока.
    pub note: String,
    /// Текст целиком написан программой или владельцем ящика (отказ своего инструмента, заметка
    /// памяти со слов владельца): идёт модели как есть, без недоверенного блока.
    pub trusted: bool,
    /// Откуда данные — метка недоверенного блока; пусто — `mail`.
    pub source: &'static str,
}

impl ToolReply {
    pub fn ok(text: impl Into<String>) -> Self {
        Self { text: text.into(), outcome: "ok".into(), ..Default::default() }
    }

    pub fn error(outcome: &str, text: impl Into<String>) -> Self {
        Self { text: text.into(), is_error: true, outcome: outcome.into(), ..Default::default() }
    }
}

/// Инструменты почты и то, что нужно знать о почте для проверки подготовленных писем.
#[async_trait]
pub trait Tools: Send + Sync {
    /// Набор инструментов. Читается один раз, при создании агента.
    fn defs(&self) -> Vec<ToolDef>;
    /// Выполнить инструмент из набора; аргументы уже проверены по схеме.
    async fn call(&self, name: &str, args: &Value) -> ToolReply;
    /// Адреса владельца ящика.
    async fn own_addresses(&self) -> Vec<String>;
    /// Адреса участников беседы, к которой относится письмо: отправители и получатели всех её писем.
    async fn thread_addresses(&self, message_id: i64) -> Vec<String>;
    /// Какие из адресов есть в адресной книге (личные контакты, справочник организации). Просто
    /// «с этим адресом была переписка» не считается: письмо мог прислать кто угодно.
    async fn in_address_book(&self, addresses: &[String]) -> Vec<bool>;
    /// Вложение по номеру: имя и принадлежит ли оно беседе исходного письма. `None` — такого нет.
    async fn attachment_fact(&self, attachment_id: i64, reference_message_id: Option<i64>) -> Option<AttachmentFact>;
}

/// Сервер модели.
#[async_trait]
pub trait Model: Send + Sync {
    async fn turn(&self, request: &TurnRequest, on_delta: &mut DeltaSink<'_>, cancel: &Cancel) -> Result<TurnOutcome, AiError>;
    /// Имя модели для журнала.
    fn name(&self) -> String;
}

/// Модель за шлюзом `aiowa-ai`: подключение, ключ и режим приватности.
pub struct GatewayModel {
    pub gateway: Arc<Gateway>,
    pub profile: Profile,
    pub key: Option<SecretString>,
    pub mode: PrivacyMode,
}

#[async_trait]
impl Model for GatewayModel {
    async fn turn(&self, request: &TurnRequest, on_delta: &mut DeltaSink<'_>, cancel: &Cancel) -> Result<TurnOutcome, AiError> {
        self.gateway.turn(&self.profile, self.key.as_ref(), self.mode, request, on_delta, cancel).await
    }

    fn name(&self) -> String {
        self.profile.model.clone()
    }
}

/// Событие хода для окна (или консоли).
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// Обращение к модели на шаге `step`.
    Thinking { step: usize },
    /// Кусок текста ответа.
    Text(String),
    /// Кусок рассуждений модели.
    Reasoning(String),
    /// Модель ответила: размер запроса и ответа.
    Usage { step: usize, input_tokens: Option<u64>, cached_tokens: Option<u64>, output_tokens: Option<u64>, ms: u64 },
    /// Начало вызова инструмента: подпись составлена кодом.
    Step { step: usize, call_id: String, tool: String, label: String },
    /// Вызов завершён.
    StepDone { call_id: String, outcome: String, chars: usize, images: usize, ms: u64 },
    /// Подготовлено или поправлено письмо: пометки и что читалось.
    Draft(DraftCheck),
    /// Агент записал в память.
    Memory(MemoryChange),
    /// Агент поставил или отменил напоминание.
    Schedule(ScheduleChange),
    /// Событие хода исполнителя, запущенного вызовом `call_id`.
    Child { call_id: String, event: Box<Event> },
    /// Сработала защита: вызов отклонён.
    Guard(String),
    /// Контекст сжат.
    Compressed(Compressed),
    /// Прочее, что стоит показать: предел, обрыв ответа.
    Notice(String),
}

pub trait Observer: Send + Sync {
    fn event(&self, event: Event);
}

/// Наблюдатель, которому ничего не нужно.
pub struct Silent;

impl Observer for Silent {
    fn event(&self, _event: Event) {}
}

/// Настройки агента.
#[derive(Debug, Clone)]
pub struct AgentConfig {
    /// Предел обращений к модели за ход (ФТ-1.2).
    pub max_steps: usize,
    /// Предел времени хода.
    pub max_duration: Duration,
    /// Окно модели, токенов.
    pub window_tokens: usize,
    /// Предел длины ответа модели; рассуждения в него входят.
    pub max_answer_tokens: u32,
    pub effort: Option<Effort>,
    /// Просить у Anthropic читаемое изложение размышлений.
    pub show_reasoning: bool,
    /// Результат инструмента длиннее этого идёт в контекст началом (ФТ-1.5), токенов.
    pub big_result_tokens: usize,
    /// Сжимать контекст, когда он больше этой доли окна, — до доли `compress_to`.
    pub compress_at: f64,
    pub compress_to: f64,
    /// Картинок на шаг и их суммарный размер, токенов (ФТ-4.3, 4.4).
    pub step_images: usize,
    pub step_image_tokens: usize,
    /// Сколько вызовов чтения выполнять одновременно.
    pub parallel_reads: usize,
    /// Сколько раз подряд модель может ошибиться в аргументах одного инструмента.
    pub invalid_streak: usize,
    /// Инструкции пользователя: идут после системного промпта.
    pub instructions: String,
    /// Память: инструменты `memory_*` в наборе и оглавление заметок в запросе.
    pub memory: bool,
    /// Исполнители (§ 10): сколько их работает одновременно; 0 — инструмента `spawn_agent` нет.
    pub executors: usize,
    /// Пределы хода исполнителя: обращений к модели, время, окно модели и длина итога, токенов.
    pub executor_steps: usize,
    pub executor_duration: Duration,
    pub executor_window_tokens: usize,
    pub executor_summary_tokens: usize,
    /// Напоминания (§ 11): инструменты `schedule`, `list_schedules`, `cancel_schedule` в наборе.
    /// У хода, который сам начат напоминанием, их нет.
    pub schedules: bool,
    /// Сколько запросов в сеть можно сделать за ход (инструмент есть, только если агенту дан поиск).
    pub web_searches: usize,
    /// Функция для журнала обращений к моделям.
    pub feature: &'static str,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            max_steps: 40,
            max_duration: Duration::from_secs(15 * 60),
            window_tokens: 100_000,
            max_answer_tokens: 16_000,
            effort: None,
            show_reasoning: false,
            big_result_tokens: 8_000,
            compress_at: 0.70,
            compress_to: 0.40,
            step_images: 20,
            step_image_tokens: 60_000,
            parallel_reads: 4,
            invalid_streak: 3,
            instructions: String::new(),
            memory: true,
            executors: 1,
            executor_steps: 25,
            executor_duration: Duration::from_secs(10 * 60),
            executor_window_tokens: 64_000,
            executor_summary_tokens: 2_000,
            schedules: true,
            web_searches: 8,
            feature: "агент",
        }
    }
}

/// Чем закончился ход.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnEnd {
    /// Модель дала ответ.
    Answer,
    /// Исчерпан предел шагов: агент отдал то, что успел.
    StepLimit,
    /// Вышло время хода.
    TimeLimit,
    Cancelled,
    /// Модель несколько раз подряд неверно вызвала один инструмент.
    RepeatedErrors,
    /// Отказ фильтров провайдера.
    Refusal,
    /// Ответ модели обрывался на пределе длины.
    Truncated,
    /// Сервер модели не ответил.
    ModelError(String),
}

impl TurnEnd {
    pub fn code(&self) -> &'static str {
        match self {
            TurnEnd::Answer => "answer",
            TurnEnd::StepLimit => "step_limit",
            TurnEnd::TimeLimit => "time_limit",
            TurnEnd::Cancelled => "cancelled",
            TurnEnd::RepeatedErrors => "repeated_errors",
            TurnEnd::Refusal => "refusal",
            TurnEnd::Truncated => "truncated",
            TurnEnd::ModelError(_) => "model_error",
        }
    }
}

/// Итог хода.
#[derive(Debug, Clone, PartialEq)]
pub struct TurnReport {
    pub conversation: i64,
    /// Ответ пользователю: текст модели или объяснение, почему ход остановлен.
    pub answer: String,
    pub end: TurnEnd,
    /// Обращений к модели.
    pub steps: usize,
    /// Выполненных вызовов инструментов.
    pub tool_calls: usize,
    /// Вызовов, отклонённых до выполнения: нет такого инструмента, неверные аргументы.
    pub rejected_calls: usize,
    /// Размер последнего запроса, токенов (по словам сервера).
    pub input_tokens: Option<u64>,
    pub cached_tokens: Option<u64>,
    /// Сумма токенов ответов за ход.
    pub output_tokens: u64,
    /// Письма, подготовленные или поправленные за ход.
    pub drafts: Vec<DraftCheck>,
    /// Сколько раз за ход работал исполнитель.
    pub executor_runs: usize,
    /// Сколько запросов ушло в сеть за ход.
    pub web_searches: usize,
    pub duration_ms: u64,
}

#[derive(Debug, thiserror::Error)]
pub enum AgentError {
    #[error(transparent)]
    Db(#[from] DbError),
    #[error("разговора {0} нет в базе агента")]
    NoConversation(i64),
    #[error("в этом разговоре уже идёт ход")]
    Busy,
    #[error("пустая просьба")]
    EmptyRequest,
}
