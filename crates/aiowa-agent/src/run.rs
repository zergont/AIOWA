//! Цикл агента (`docs/agent-design.md` § 4): обращения к модели, проверка и выполнение вызовов,
//! пределы хода, запись каждого шага в базу до следующего обращения к модели.

use crate::context::{self, Context, Entry, ResultRef};
use crate::db::{ConversationState, Db};
use crate::guard::{self, DraftCheck};
use crate::memory::{self, MemoryChange, NoteKind};
use crate::schedule::{self, ScheduleChange, Started};
use crate::web::{self, WebSearch};
use crate::{labels, prompt, schema, spawn, untrusted, AgentConfig, AgentError, Event, Level, Model, Observer, ToolDef, ToolReply, Tools, TurnEnd, TurnReport};
use aiowa_ai::turn::{AssistantMessage, Part, ToolCall, ToolResult, ToolSpec, TurnDelta, TurnMessage, TurnOutcome, TurnRequest, TurnStop};
use aiowa_ai::{AiError, Cancel};
use jiff::Zoned;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{info, warn};

/// Свой инструмент агента: чтение сохранённого результата по частям (§ 7).
pub(crate) const READ_RESULT: &str = "read_result";
/// Сколько раз за ход ответ модели может оборваться на пределе длины.
const TRUNCATIONS_MAX: usize = 2;

fn read_result_def() -> ToolDef {
    ToolDef {
        name: READ_RESULT.into(),
        description: "Дочитать результат прежнего вызова, который пришёл не целиком или был свёрнут: result_id — номер из id=\"rN\" блока untrusted или из пометки [AIOWA]; offset — с какого символа читать (по умолчанию с начала). Читает только сохранённое в этом разговоре; почту заново не запрашивает.".into(),
        schema: json!({
            "type": "object",
            "properties": {
                "result_id": { "type": "integer", "minimum": 1, "description": "Номер сохранённого результата" },
                "offset": { "type": "integer", "minimum": 0, "description": "С какого символа читать; по умолчанию 0" },
                "max_chars": { "type": "integer", "minimum": 500, "description": "Сколько символов вернуть; по умолчанию и самое большее — предел одного результата" }
            },
            "required": ["result_id"]
        }),
        level: Level::Read,
    }
}

/// Вызов после проверки: отклонён (с текстом для модели) или готов к выполнению.
enum Checked {
    Rejected { text: String, why: &'static str },
    Ready { def: usize, args: Map<String, Value> },
}

/// Что вызов своего инструмента сделал помимо ответа модели: запись в память, напоминание, отказ
/// по правилу защиты (причина для журнала и текст для окна).
#[derive(Default)]
struct Own {
    memory: Option<MemoryChange>,
    schedule: Option<ScheduleChange>,
    denied: Option<(&'static str, String)>,
}

/// События хода исполнителя для наблюдателя координатора.
struct Nested {
    parent: Arc<dyn Observer>,
    call_id: String,
}

impl Observer for Nested {
    fn event(&self, event: Event) {
        self.parent.event(Event::Child { call_id: self.call_id.clone(), event: Box::new(event) });
    }
}

/// Ход исполнителя. Не `async fn`: это тот же `Agent::ask`, и без явного типа будущее хода
/// содержало бы само себя.
fn run_child(child: Agent, conversation: i64, task: String, cancel: Cancel) -> Pin<Box<dyn Future<Output = Result<TurnReport, AgentError>> + Send>> {
    Box::pin(async move { child.ask(conversation, &task, &cancel).await })
}

pub struct Agent {
    model: Arc<dyn Model>,
    tools: Arc<dyn Tools>,
    observer: Arc<dyn Observer>,
    db: Arc<Db>,
    cfg: AgentConfig,
    defs: Vec<ToolDef>,
    clock: Arc<dyn Fn() -> String + Send + Sync>,
    /// Модель исполнителей (назначение «Исполнитель»); `None` — та же, что у агента.
    executor_model: Option<Arc<dyn Model>>,
    /// Этот агент — исполнитель: у него свой системный промпт и набор «только чтение».
    executor: bool,
    /// Поиск в сети; `None` — инструмента `web_search` нет.
    web: Option<Arc<dyn WebSearch>>,
    /// Часы для сроков напоминаний.
    now: Arc<dyn Fn() -> Zoned + Send + Sync>,
}

impl Agent {
    pub fn new(model: Arc<dyn Model>, tools: Arc<dyn Tools>, observer: Arc<dyn Observer>, db: Arc<Db>, cfg: AgentConfig) -> Self {
        // Свои инструменты агента чужим набором не подменяются.
        let mut defs: Vec<ToolDef> = tools.defs().into_iter().filter(|d| d.name != READ_RESULT && !memory::is_tool(&d.name) && !spawn::is_tool(&d.name) && !schedule::is_tool(&d.name) && !web::is_tool(&d.name)).collect();
        defs.push(read_result_def());
        if cfg.memory {
            defs.extend(memory::defs());
        }
        if cfg.schedules {
            defs.extend(schedule::defs());
        }
        if cfg.executors > 0 {
            let def = spawn::def(&defs);
            defs.push(def);
        }
        Self { model, tools, observer, db, cfg, defs, clock: Arc::new(prompt::clock), executor_model: None, executor: false, web: None, now: Arc::new(Zoned::now) }
    }

    /// Дать агенту поиск в сети: в наборе появляется `web_search` с фильтром исходящего.
    pub fn with_web_search(mut self, search: Arc<dyn WebSearch>) -> Self {
        if !self.defs.iter().any(|d| web::is_tool(&d.name)) {
            self.defs.push(web::def());
        }
        self.web = Some(search);
        self
    }

    /// Свои часы для сроков напоминаний и для строки «Сейчас …» (для проверок).
    pub fn with_now(mut self, now: impl Fn() -> Zoned + Send + Sync + 'static) -> Self {
        let now: Arc<dyn Fn() -> Zoned + Send + Sync> = Arc::new(now);
        let for_clock = now.clone();
        self.clock = Arc::new(move || prompt::clock_at(&for_clock()));
        self.now = now;
        self
    }

    /// Модель для исполнителей вместо модели агента.
    pub fn with_executor_model(mut self, model: Arc<dyn Model>) -> Self {
        self.executor_model = Some(model);
        self
    }

    /// Исполнитель для вызова `spawn_agent`: свой набор (только чтение), своя модель и пределы,
    /// ни памяти, ни инструкций владельца, ни права запускать исполнителей.
    fn child(&self, call_id: &str, args: &Map<String, Value>, left: Duration) -> Agent {
        let cfg = AgentConfig {
            max_steps: self.cfg.executor_steps,
            max_duration: self.cfg.executor_duration.min(left),
            window_tokens: self.cfg.executor_window_tokens,
            instructions: String::new(),
            memory: false,
            executors: 0,
            schedules: false,
            feature: "агент: исполнитель",
            ..self.cfg.clone()
        };
        Agent {
            model: self.executor_model.clone().unwrap_or_else(|| self.model.clone()),
            tools: self.tools.clone(),
            observer: Arc::new(Nested { parent: self.observer.clone(), call_id: call_id.to_string() }),
            db: self.db.clone(),
            cfg,
            defs: spawn::child_defs(&self.defs, args),
            clock: self.clock.clone(),
            executor_model: None,
            executor: true,
            web: None,
            now: self.now.clone(),
        }
    }

    /// Свои часы вместо часов компьютера (для проверок).
    pub fn with_clock(mut self, clock: impl Fn() -> String + Send + Sync + 'static) -> Self {
        self.clock = Arc::new(clock);
        self
    }

    pub fn db(&self) -> &Arc<Db> {
        &self.db
    }

    pub fn conversation_new(&self, title: &str) -> Result<i64, AgentError> {
        Ok(self.db.conversation_new(title)?)
    }

    fn specs(&self) -> Vec<ToolSpec> {
        self.defs.iter().map(|d| ToolSpec { name: d.name.clone(), description: d.description.clone(), schema: d.schema.clone() }).collect()
    }

    fn emit(&self, event: Event) {
        self.observer.event(event);
    }

    fn journal(&self, conversation: i64, kind: &str, data: Value) {
        if let Err(e) = self.db.journal_add(Some(conversation), kind, &data) {
            warn!(error = %e, kind, "журнал агента: строка не записана");
        }
    }

    /// Один ход: просьба пользователя → ответ. Разговор продолжается с того, что есть в базе.
    pub async fn ask(&self, conversation: i64, text: &str, cancel: &Cancel) -> Result<TurnReport, AgentError> {
        self.ask_noted(conversation, text, None, cancel).await
    }

    /// Ход по напоминанию (§ 11): задача напоминания — просьба, к ней строка программы о том, что
    /// владельца рядом нет, к какому письму относится напоминание и на сколько оно опоздало.
    pub async fn ask_scheduled(&self, conversation: i64, started: &Started, cancel: &Cancel) -> Result<TurnReport, AgentError> {
        let note = schedule::run_note(started, (self.now)().time_zone());
        self.ask_noted(conversation, &started.schedule.task, Some(&note), cancel).await
    }

    async fn ask_noted(&self, conversation: i64, text: &str, note: Option<&str>, cancel: &Cancel) -> Result<TurnReport, AgentError> {
        let text = text.trim();
        if text.is_empty() {
            return Err(AgentError::EmptyRequest);
        }
        if self.db.conversation_state(conversation)?.is_none() {
            return Err(AgentError::NoConversation(conversation));
        }
        // Замок хода: разговор занят и для этого процесса, и для соседнего, пока ход не закончен.
        let Some(_turn) = self.db.turn_begin(conversation)? else { return Err(AgentError::Busy) };
        let mut report = TurnReport { conversation, answer: String::new(), end: TurnEnd::Answer, steps: 0, tool_calls: 0, rejected_calls: 0, input_tokens: None, cached_tokens: None, output_tokens: 0, drafts: Vec::new(), executor_runs: 0, web_searches: 0, duration_ms: 0 };
        match self.ask_locked(conversation, text, note, cancel, &mut report).await {
            Ok(()) => Ok(report),
            Err(e) => {
                // Сбой базы посреди хода: разговор остаётся оборванным, а не «в работе».
                let _ = self.db.conversation_set(conversation, ConversationState::Interrupted, report.steps);
                Err(e)
            }
        }
    }

    async fn ask_locked(&self, conversation: i64, text: &str, note: Option<&str>, cancel: &Cancel, report: &mut TurnReport) -> Result<(), AgentError> {
        let started = Instant::now();
        // Оглавление памяти читается один раз: начало запроса не меняется до конца хода.
        let index = if self.cfg.memory { Some(memory::index(&self.db.notes()?)) } else { None };
        let system = if self.executor {
            prompt::executor().to_string()
        } else {
            prompt::system(&prompt::Sections { instructions: &self.cfg.instructions, memory_index: index.as_deref(), executors: self.cfg.executors > 0, schedules: self.cfg.schedules, web_search: self.web.is_some() })
        };
        let specs = self.specs();
        let fixed_chars = system.chars().count() + specs.iter().map(|s| s.name.len() + s.description.chars().count() + s.schema.to_string().chars().count()).sum::<usize>();
        let mut ctx = Context::load(fixed_chars, self.db.messages(conversation)?, &self.db, conversation)?;
        // Строки программы идут после просьбы отдельными частями: словами владельца они не считаются.
        let mut parts = vec![Part::text(text)];
        parts.extend(note.map(Part::text));
        parts.push(Part::text(prompt::clock_note(&(self.clock)())));
        self.push(&mut ctx, conversation, "user", TurnMessage::User { parts }, None)?;
        self.journal(conversation, "user_request", json!({ "text": text, "note": note }));

        let (end, answer, written) = self.turn(&mut ctx, conversation, &system, &specs, started, cancel, report).await?;
        // Объяснение, которое написал код, а не модель, тоже ложится в разговор: модель должна
        // видеть, что пользователю уже сказано.
        if !written {
            self.push(&mut ctx, conversation, "assistant", TurnMessage::Assistant(AssistantMessage { text: answer.clone(), ..Default::default() }), None)?;
        }
        let state = match end {
            TurnEnd::Cancelled | TurnEnd::TimeLimit | TurnEnd::ModelError(_) => ConversationState::Interrupted,
            _ => ConversationState::Idle,
        };
        report.duration_ms = started.elapsed().as_millis() as u64;
        report.answer = answer;
        report.end = end;
        // Чем кончился ход, пишется раньше, чем разговор освобождается: окно, перечитав разговор,
        // уже видит итог.
        self.journal(conversation, "turn_end", json!({ "end": report.end.code(), "steps": report.steps, "tool_calls": report.tool_calls, "rejected_calls": report.rejected_calls, "ms": report.duration_ms, "error": if let TurnEnd::ModelError(e) = &report.end { Some(e.as_str()) } else { None } }));
        self.db.conversation_set(conversation, state, report.steps)?;
        info!(conversation, end = report.end.code(), steps = report.steps, tool_calls = report.tool_calls, rejected = report.rejected_calls, ms = report.duration_ms, "агент: ход завершён");
        Ok(())
    }

    fn push(&self, ctx: &mut Context, conversation: i64, role: &str, message: TurnMessage, result: Option<ResultRef>) -> Result<(), AgentError> {
        let db_id = self.db.message_add(conversation, role, &message, result.as_ref().map(|r| r.id))?;
        ctx.entries.push(Entry { db_id, message, result, collapsed: false });
        Ok(())
    }

    /// Шаги хода. Возвращает исход, ответ пользователю и признак «ответ уже лежит в разговоре
    /// сообщением модели».
    #[allow(clippy::too_many_arguments)]
    async fn turn(&self, ctx: &mut Context, conversation: i64, system: &str, specs: &[ToolSpec], started: Instant, cancel: &Cancel, report: &mut TurnReport) -> Result<(TurnEnd, String, bool), AgentError> {
        let mut streak: HashMap<String, usize> = HashMap::new();
        // Срок хода для инструментов: зависший вызов чтения не должен держать ход дольше предела.
        let deadline = tokio::time::Instant::from_std(started.checked_add(self.cfg.max_duration).unwrap_or_else(|| started + std::time::Duration::from_secs(86_400)));
        let mut truncations = 0;
        let mut last_text = String::new();
        loop {
            if cancel.is_cancelled() {
                return Ok((TurnEnd::Cancelled, "Остановлено: ход отменён. Разговор можно продолжить.".into(), false));
            }
            let Some(left) = self.cfg.max_duration.checked_sub(started.elapsed()).filter(|d| !d.is_zero()) else {
                return Ok((TurnEnd::TimeLimit, self.time_limit_text(&last_text), false));
            };
            let wrap_up = report.steps >= self.cfg.max_steps;
            if wrap_up {
                // Предел шагов: ещё одно обращение — за ответом по тому, что уже найдено.
                let note = format!("[AIOWA] Достигнут предел шагов за один ход ({}). Больше инструменты не вызывай. Ответь пользователю по тому, что уже найдено: что удалось, что нет и на чём ты остановился.", self.cfg.max_steps);
                self.emit(Event::Notice(format!("Предел шагов ({}): агент подводит итог", self.cfg.max_steps)));
                self.push(ctx, conversation, "note", TurnMessage::user(note), None)?;
            }
            report.steps += 1;
            let step = report.steps;
            self.db.conversation_set(conversation, ConversationState::Running, step)?;
            if let Some(done) = ctx.compress(self.cfg.window_tokens, self.cfg.compress_at, self.cfg.compress_to, &self.db)? {
                self.journal(conversation, "compress", json!({ "step": step, "before_tokens": done.before_tokens, "after_tokens": done.after_tokens, "images_dropped": done.images_dropped, "results_collapsed": done.results_collapsed }));
                self.emit(Event::Compressed(done));
            }
            self.emit(Event::Thinking { step });
            let request = TurnRequest { feature: self.cfg.feature, system: system.to_string(), tools: specs.to_vec(), messages: ctx.messages(), max_tokens: self.cfg.max_answer_tokens, effort: self.cfg.effort, show_reasoning: self.cfg.show_reasoning };
            let asked = Instant::now();
            let observer = self.observer.clone();
            let mut sink = move |d: TurnDelta<'_>| match d {
                TurnDelta::Text(t) => observer.event(Event::Text(t.to_string())),
                TurnDelta::Reasoning(t) => observer.event(Event::Reasoning(t.to_string())),
                TurnDelta::ToolCall { .. } => {}
            };
            let answered = tokio::select! {
                r = tokio::time::timeout(left, self.model.turn(&request, &mut sink, cancel)) => r,
                _ = cancel.cancelled() => Ok(Err(AiError::Cancelled)),
            };
            let outcome: TurnOutcome = match answered {
                Err(_) => return Ok((TurnEnd::TimeLimit, self.time_limit_text(&last_text), false)),
                Ok(Err(AiError::Cancelled)) => return Ok((TurnEnd::Cancelled, "Остановлено: ход отменён. Разговор можно продолжить.".into(), false)),
                Ok(Err(e)) => {
                    self.journal(conversation, "model_error", json!({ "step": step, "model": self.model.name(), "code": e.code(), "ms": asked.elapsed().as_millis() as u64 }));
                    return Ok((TurnEnd::ModelError(e.to_string()), format!("Не удалось получить ответ модели: {e}. Разговор можно продолжить."), false));
                }
                Ok(Ok(o)) => o,
            };
            let ms = asked.elapsed().as_millis() as u64;
            if let Some(n) = outcome.input_tokens {
                ctx.learn(n);
            }
            report.input_tokens = outcome.input_tokens.or(report.input_tokens);
            report.cached_tokens = outcome.cached_tokens.or(report.cached_tokens);
            report.output_tokens += outcome.output_tokens.unwrap_or(0);
            self.emit(Event::Usage { step, input_tokens: outcome.input_tokens, cached_tokens: outcome.cached_tokens, output_tokens: outcome.output_tokens, ms });
            self.journal(
                conversation,
                "model_call",
                json!({
                    "step": step, "model": outcome.model.clone().unwrap_or_else(|| self.model.name()), "prompt_version": prompt::VERSION, "memory": self.cfg.memory, "executors": self.cfg.executors, "executor": self.executor, "schedules": self.cfg.schedules && !self.executor, "web_search": self.web.is_some(),
                    "input_tokens": outcome.input_tokens, "cached_tokens": outcome.cached_tokens, "output_tokens": outcome.output_tokens, "reasoning_tokens": outcome.reasoning_tokens,
                    "stop": format!("{:?}", outcome.stop), "calls": outcome.message.calls.len(), "ms": ms, "reasoning": outcome.message.reasoning,
                }),
            );
            let complete = outcome.calls_complete();
            let (stop, mut message) = (outcome.stop, outcome.message);
            if !message.text.trim().is_empty() {
                last_text = message.text.clone();
            }

            if stop == TurnStop::Refusal {
                let text = if message.text.trim().is_empty() { "Модель отказалась отвечать на этот запрос.".to_string() } else { message.text };
                return Ok((TurnEnd::Refusal, text, false));
            }
            if wrap_up {
                // Итог на пределе шагов: вызовы, если модель их всё же написала, не выполняются.
                let text = if message.text.trim().is_empty() { format!("Остановился на пределе шагов ({}), ответа составить не успел. Разговор можно продолжить.", self.cfg.max_steps) } else { message.text };
                return Ok((TurnEnd::StepLimit, text, false));
            }
            if !complete && !message.calls.is_empty() {
                // Ответ оборвался: вызовы могут быть неполными, их выполнять нельзя.
                truncations += 1;
                self.emit(Event::Notice("Ответ модели оборвался на пределе длины: вызовы не выполнены".into()));
                self.journal(conversation, "guard", json!({ "step": step, "why": "truncated_calls", "calls": message.calls.len() }));
                if truncations >= TRUNCATIONS_MAX {
                    return Ok((TurnEnd::Truncated, "Ответ модели несколько раз оборвался на пределе длины, вызовы инструментов выполнить не удалось. Попробуйте разбить просьбу на части.".into(), false));
                }
                message.calls.clear();
                message.native = None;
                if message.text.trim().is_empty() {
                    message.text = "(ответ оборвался)".into();
                }
                self.push(ctx, conversation, "assistant", TurnMessage::Assistant(message), None)?;
                self.push(ctx, conversation, "note", TurnMessage::user("[AIOWA] Твой ответ оборвался на пределе длины, вызовы инструментов из него не выполнены. Повтори короче: меньше вызовов за раз."), None)?;
                continue;
            }
            if message.calls.is_empty() {
                let cut = !complete;
                let mut text = message.text.clone();
                if text.trim().is_empty() {
                    text = "Модель не дала ответа. Попробуйте переформулировать просьбу.".into();
                    message.text = text.clone();
                    message.native = None;
                }
                self.push(ctx, conversation, "assistant", TurnMessage::Assistant(message), None)?;
                if cut {
                    self.emit(Event::Notice("Ответ модели оборвался на пределе длины".into()));
                    return Ok((TurnEnd::Truncated, format!("{text}\n\n(Ответ оборвался на пределе длины.)"), true));
                }
                return Ok((TurnEnd::Answer, text, true));
            }

            let calls = message.calls.clone();
            self.push(ctx, conversation, "assistant", TurnMessage::Assistant(message), None)?;
            let failed = self.run_calls(ctx, conversation, step, &calls, &mut streak, cancel, deadline, report).await?;
            if let Some((tool, error)) = failed {
                return Ok((TurnEnd::RepeatedErrors, format!("Не получилось вызвать инструмент {tool}: модель {} раза подряд передала неверные аргументы ({error}). Попробуйте переформулировать просьбу.", self.cfg.invalid_streak), false));
            }
        }
    }

    fn time_limit_text(&self, last_text: &str) -> String {
        let limit = format!("Остановлено: вышло время хода ({} мин). Разговор можно продолжить.", self.cfg.max_duration.as_secs().div_ceil(60));
        if last_text.trim().is_empty() { limit } else { format!("{}\n\n{limit}", last_text.trim()) }
    }

    /// Проверить вызов до выполнения: инструмент из набора, аргументы — объект по схеме.
    fn check(&self, call: &ToolCall) -> Checked {
        let Some(def) = self.defs.iter().position(|d| d.name == call.name) else {
            let names: Vec<&str> = self.defs.iter().map(|d| d.name.as_str()).collect();
            return Checked::Rejected { text: format!("Инструмента {} нет. Доступны только: {}.", call.name, names.join(", ")), why: "unknown_tool" };
        };
        let args = match call.args() {
            Ok(args) => args,
            Err(e) => return Checked::Rejected { text: format!("Вызов {} не выполнен — {e}. Повтори вызов с аргументами в виде объекта JSON.", call.name), why: "invalid_json" },
        };
        match schema::check(&self.defs[def].schema, &args) {
            Ok(args) => Checked::Ready { def, args },
            Err(errors) => Checked::Rejected { text: schema::explain(&call.name, &errors), why: "invalid_args" },
        }
    }

    /// Выполнить вызовы одного ответа модели и положить результаты в разговор — все, в порядке
    /// вызовов. Возвращает инструмент и ошибку, если модель слишком много раз подряд ошиблась в
    /// его аргументах.
    #[allow(clippy::too_many_arguments)]
    async fn run_calls(&self, ctx: &mut Context, conversation: i64, step: usize, calls: &[ToolCall], streak: &mut HashMap<String, usize>, cancel: &Cancel, deadline: tokio::time::Instant, report: &mut TurnReport) -> Result<Option<(String, String)>, AgentError> {
        let checked: Vec<Checked> = calls.iter().map(|c| self.check(c)).collect();
        let mut failed = None;
        for (call, check) in calls.iter().zip(&checked) {
            match check {
                Checked::Rejected { text, why } => {
                    report.rejected_calls += 1;
                    self.emit(Event::Guard(format!("Вызов {} отклонён: {}", call.name, why)));
                    self.journal(conversation, "guard", json!({ "step": step, "why": why, "tool": call.name, "arguments": call.arguments, "text": text }));
                    if *why != "unknown_tool" {
                        let n = streak.entry(call.name.clone()).or_insert(0);
                        *n += 1;
                        if *n >= self.cfg.invalid_streak && failed.is_none() {
                            failed = Some((call.name.clone(), text.clone()));
                        }
                    }
                }
                Checked::Ready { args, .. } => {
                    streak.remove(&call.name);
                    self.emit(Event::Step { step, call_id: call.id.clone(), tool: call.name.clone(), label: labels::label(&call.name, args) });
                }
            }
        }

        // Выполнение: подряд идущие вызовы чтения — одновременно, пишущие — по одному; исполнители —
        // одновременно столько, сколько разрешено настройкой.
        let mut replies: Vec<Option<(ToolReply, u64)>> = (0..calls.len()).map(|_| None).collect();
        // Что вызов своего инструмента сделал помимо ответа: запись в память, напоминание, отказ защиты.
        let mut own: Vec<Own> = (0..calls.len()).map(|_| Own::default()).collect();
        let mut i = 0;
        while i < calls.len() {
            let Checked::Ready { def, .. } = &checked[i] else {
                i += 1;
                continue;
            };
            let mut batch = vec![i];
            let reads = self.defs[*def].level == Level::Read;
            let spawns = spawn::is_tool(&calls[i].name);
            let most = if reads {
                self.cfg.parallel_reads.max(1)
            } else if spawns {
                self.cfg.executors.max(1)
            } else {
                1
            };
            while batch.len() < most {
                let next = batch[batch.len() - 1] + 1;
                match checked.get(next) {
                    Some(Checked::Ready { def, .. }) if (reads && self.defs[*def].level == Level::Read) || (spawns && spawn::is_tool(&calls[next].name)) => batch.push(next),
                    _ => break,
                }
            }
            i = batch[batch.len() - 1] + 1;
            if cancel.is_cancelled() || tokio::time::Instant::now() >= deadline {
                continue;
            }
            let mut set = tokio::task::JoinSet::new();
            for &n in &batch {
                let Checked::Ready { args, .. } = &checked[n] else { continue };
                if memory::is_tool(&calls[n].name) {
                    let t = Instant::now();
                    let done = memory::call(&memory::Asked { db: &self.db, conversation, user_text: &user_text(ctx) }, &calls[n].name, args);
                    own[n] = Own { memory: done.change, schedule: None, denied: done.guard.map(|why| ("memory_source", why)) };
                    replies[n] = Some((done.reply, t.elapsed().as_millis() as u64));
                    continue;
                }
                if schedule::is_tool(&calls[n].name) {
                    let t = Instant::now();
                    let done = schedule::call(&schedule::Asked { db: &self.db, conversation, owner_text: &self.owner_words(ctx), said: &user_text(ctx), now: &(self.now)() }, &calls[n].name, args);
                    own[n] = Own { memory: None, schedule: done.change, denied: done.guard.map(|why| ("schedule_source", why)) };
                    replies[n] = Some((done.reply, t.elapsed().as_millis() as u64));
                    continue;
                }
                if web::is_tool(&calls[n].name) {
                    // Запрос в сеть: сначала фильтр исходящего и предел на ход, потом сам поиск.
                    let t = Instant::now();
                    let query = args.get("query").and_then(Value::as_str).unwrap_or_default();
                    let Some(search) = self.web.clone() else {
                        replies[n] = Some((ToolReply { trusted: true, ..ToolReply::error("error", "[AIOWA] Поиск в сети не подключён.") }, 0));
                        continue;
                    };
                    if report.web_searches >= self.cfg.web_searches {
                        own[n].denied = Some(("web_limit", "предел запросов в сеть за ход".into()));
                        replies[n] = Some((web::over_limit(self.cfg.web_searches), 0));
                        continue;
                    }
                    match web::check(query, &self.owner_words(ctx), &self.db.results_texts(conversation)?) {
                        Err(blocked) => {
                            replies[n] = Some((web::refusal(&blocked), t.elapsed().as_millis() as u64));
                            own[n].denied = Some(("web_filter", blocked.why.into()));
                        }
                        Ok(query) => {
                            report.web_searches += 1;
                            // В журнале — ровно то, что ушло наружу.
                            self.journal(conversation, "web_query", json!({ "step": step, "query": query }));
                            info!(conversation, chars = query.chars().count(), "агент: запрос в сеть");
                            let cancel = cancel.clone();
                            set.spawn(async move {
                                let found = tokio::select! {
                                    found = search.search(&query, &cancel) => found,
                                    _ = cancel.cancelled() => Err("ход отменён".to_string()),
                                    _ = tokio::time::sleep_until(deadline) => Err("вышло время хода".to_string()),
                                };
                                (n, web::reply(&query, found), t.elapsed().as_millis() as u64)
                            });
                        }
                    }
                    continue;
                }
                if spawn::is_tool(&calls[n].name) {
                    // Исполнитель: дочерний разговор и свой ход. Отмена у него та же, что у хода, а
                    // времени — не больше, чем осталось ходу.
                    let t = Instant::now();
                    let left = deadline.saturating_duration_since(tokio::time::Instant::now());
                    let child_conversation = self.db.conversation_child(conversation, &spawn::title(args))?;
                    let child = self.child(&calls[n].id, args, left);
                    self.journal(conversation, "spawn", json!({ "step": step, "call_id": calls[n].id, "child": child_conversation, "model": child.model.name(), "tools": child.defs.iter().map(|d| d.name.as_str()).collect::<Vec<_>>() }));
                    report.executor_runs += 1;
                    let (task, cancel) = (spawn::task_text(args), cancel.clone());
                    set.spawn(async move { (n, spawn::reply(run_child(child, child_conversation, task, cancel).await), t.elapsed().as_millis() as u64) });
                    continue;
                }
                let (name, args) = (calls[n].name.clone(), Value::Object(args.clone()));
                if name == READ_RESULT {
                    let t = Instant::now();
                    replies[n] = Some((self.read_result(ctx, conversation, &args), t.elapsed().as_millis() as u64));
                    continue;
                }
                let tools = self.tools.clone();
                set.spawn(async move {
                    let t = Instant::now();
                    (n, tools.call(&name, &args).await, t.elapsed().as_millis() as u64)
                });
            }
            loop {
                // Чтение можно бросить на полпути — по отмене или когда вышло время хода. Запись
                // доводится до конца: иначе письмо окажется подготовленным, а агент об этом не узнает.
                // Исполнителя тоже ждём: отмену и срок он видит сам и заканчивает свой ход записью в базу.
                let joined = if reads {
                    tokio::select! {
                        j = set.join_next() => j,
                        _ = cancel.cancelled() => {
                            set.abort_all();
                            None
                        }
                        _ = tokio::time::sleep_until(deadline) => {
                            set.abort_all();
                            None
                        }
                    }
                } else {
                    set.join_next().await
                };
                match joined {
                    None => break,
                    Some(Ok((n, reply, ms))) => replies[n] = Some((reply, ms)),
                    Some(Err(e)) => warn!(error = %e, "агент: задача инструмента не завершилась"),
                }
            }
        }

        // Результаты — в разговор, в порядке вызовов.
        let (mut step_images, mut step_image_tokens) = (0usize, 0usize);
        for (n, (call, check)) in calls.iter().zip(checked).enumerate() {
            let (args, level) = match check {
                Checked::Rejected { text, .. } => {
                    self.push(ctx, conversation, "tool", TurnMessage::Tool(ToolResult::error(call, text)), None)?;
                    continue;
                }
                Checked::Ready { def, args } => (args, self.defs[def].level),
            };
            let Some((reply, ms)) = replies[n].take() else {
                let (text, outcome) = if cancel.is_cancelled() {
                    ("Вызов не выполнен: ход отменён.", "cancelled")
                } else if tokio::time::Instant::now() >= deadline {
                    ("Вызов не выполнен: вышло время хода.", "timeout")
                } else {
                    ("Вызов не выполнен: внутренняя ошибка AIOWA.", "error")
                };
                self.journal(conversation, "tool_call", json!({ "step": step, "tool": call.name, "level": level.code(), "outcome": outcome }));
                self.emit(Event::StepDone { call_id: call.id.clone(), outcome: outcome.into(), chars: 0, images: 0, ms: 0 });
                self.push(ctx, conversation, "tool", TurnMessage::Tool(ToolResult::error(call, text)), None)?;
                continue;
            };
            report.tool_calls += 1;
            let ToolReply { text, images, is_error, outcome, note, trusted, source } = reply;
            let source = if source.is_empty() { "mail" } else { source };
            let mut trailer = note;
            let mut draft_check: Option<DraftCheck> = None;
            // Картинки: предел на шаг (ФТ-4.3, 4.4).
            let offered = images.len();
            let mut kept = Vec::new();
            for image in images {
                let Part::Image { data, .. } = &image else { continue };
                let tokens = context::image_tokens(data);
                if step_images < self.cfg.step_images && step_image_tokens + tokens <= self.cfg.step_image_tokens {
                    step_images += 1;
                    step_image_tokens += tokens;
                    kept.push(image);
                }
            }
            if kept.len() < offered {
                trailer.push_str(&format!("\n[AIOWA] Картинок за один шаг больше предела: показано {} из {offered}. Остальные запроси отдельным вызовом.", kept.len()));
            }
            // Письмо агента: пометки адресатов и вложений.
            if !is_error && matches!(call.name.as_str(), "create_draft" | "update_draft") {
                let checked = match serde_json::from_str::<Value>(&text) {
                    Ok(json) => guard::check_draft(self.tools.as_ref(), &self.db, conversation, &call.name, &args, &json, &self.owner_words(ctx)).await?,
                    Err(_) => None,
                };
                match checked {
                    Some(check) => {
                        trailer.push_str(&guard::marks_note(&check.marks));
                        draft_check = Some(check);
                    }
                    // Инструмент ответил успехом, а письма в ответе не видно: сверить нечего, но и
                    // молчать нельзя — иначе непроверенное письмо выглядело бы проверенным.
                    None => {
                        self.journal(conversation, "guard", json!({ "step": step, "why": "draft_unchecked", "tool": call.name }));
                        self.emit(Event::Guard(format!("Письмо после {} не проверено: в ответе инструмента нет его номера", call.name)));
                        trailer.push_str("\n[AIOWA] Адресатов и вложения этого письма проверить не удалось. Скажи об этом пользователю: пусть сам посмотрит их перед отправкой.");
                    }
                }
            }
            let args_text = Value::Object(args).to_string();
            let chars = text.chars().count();
            let result_id = self.db.result_add(conversation, &call.name, &args_text, &text, &kept, is_error)?;
            // Сведения о письме — с номером результата: по нему окно находит их у своего шага.
            if let Some(check) = draft_check {
                self.note_draft(conversation, step, &call.name, result_id, &check);
                report.drafts.push(check);
            }
            // Свои инструменты: запись в память и напоминание — в журнал (по ним окно показывает строку
            // с «Отменить»), отказ по правилу защиты — как сработавшая защита.
            let Own { memory: change, schedule: scheduled, denied } = std::mem::take(&mut own[n]);
            if let Some((code, why)) = denied {
                self.journal(conversation, "guard", json!({ "step": step, "why": code, "tool": call.name, "text": why }));
                self.emit(Event::Guard(match code {
                    "memory_source" => format!("Запись в память не сделана: {why}"),
                    "schedule_source" => format!("Напоминания: {why}"),
                    _ => format!("Запрос в сеть не отправлен: {why}"),
                }));
            }
            if let Some(change) = scheduled {
                let mut data = serde_json::to_value(&change).unwrap_or_default();
                if let Some(map) = data.as_object_mut() {
                    map.insert("step".into(), json!(step));
                    map.insert("tool".into(), json!(call.name));
                    map.insert("result_id".into(), json!(result_id));
                }
                self.journal(conversation, "schedule", data);
                info!(conversation, schedule = change.schedule_id, op = %change.op, "агент: напоминание");
                self.emit(Event::Schedule(change));
            }
            if let Some(change) = change {
                let mut data = serde_json::to_value(&change).unwrap_or_default();
                if let Some(map) = data.as_object_mut() {
                    map.insert("step".into(), json!(step));
                    map.insert("tool".into(), json!(call.name));
                    map.insert("result_id".into(), json!(result_id));
                }
                self.journal(conversation, "memory", data);
                info!(conversation, note = change.note_id, version = change.version, op = %change.op, "агент: запись в память");
                self.emit(Event::Memory(change));
            }
            let mut shown = if trusted {
                // Текст написан программой (отказ своего инструмента) или владельцем (его заметка).
                text
            } else if is_error {
                // В тексте отказа инструмента почты могут оказаться чужие слова (имя файла, ответ
                // сервера), поэтому он тоже данные.
                format!("[AIOWA] Инструмент ответил отказом:\n{}", untrusted::wrap(source, result_id, &text))
            } else {
                // Итог исполнителя короче обычного результата: за тем его и звали.
                let most = if spawn::is_tool(&call.name) { self.cfg.executor_summary_tokens } else { self.cfg.big_result_tokens };
                match context::fit(&text, ctx.chars_of_tokens(most)) {
                    Some((head, total)) => {
                        let read = head.chars().count();
                        trailer.push_str(&format!("\n[AIOWA] Результат длиннее предела: показано {read} из {total} символов. Продолжение — read_result с result_id={result_id} и offset={read}."));
                        untrusted::wrap(source, result_id, &head)
                    }
                    None => untrusted::wrap(source, result_id, &text),
                }
            };
            shown.push_str(&trailer);
            let mut parts = vec![Part::text(shown)];
            let images = kept.len();
            parts.extend(kept);
            self.journal(conversation, "tool_call", json!({ "step": step, "tool": call.name, "level": level.code(), "arguments": serde_json::from_str::<Value>(&args_text).unwrap_or(Value::Null), "outcome": outcome, "chars": chars, "images": images, "ms": ms, "result_id": result_id }));
            self.emit(Event::StepDone { call_id: call.id.clone(), outcome, chars, images, ms });
            let message = TurnMessage::Tool(ToolResult { call_id: call.id.clone(), name: call.name.clone(), parts, is_error });
            self.push(ctx, conversation, "tool", message, Some(ResultRef { id: result_id, tool: call.name.clone(), args: args_text }))?;
        }
        Ok(failed)
    }

    fn note_draft(&self, conversation: i64, step: usize, tool: &str, result_id: i64, check: &DraftCheck) {
        self.journal(conversation, "draft", json!({ "step": step, "tool": tool, "result_id": result_id, "draft_id": check.draft_id, "marks": check.marks, "sources": check.sources }));
        if !check.marks.is_empty() {
            info!(conversation, marks = check.marks.len(), "агент: в подготовленном письме есть пометки");
        }
        self.emit(Event::Draft(check.clone()));
    }

    /// Слова владельца для проверки письма: всё, что он написал в разговоре, и его заметки в
    /// памяти. Адрес из заметки со слов владельца назвал он сам — новым он не считается; адрес из
    /// заметки по письмам остаётся чужим.
    fn owner_words(&self, ctx: &Context) -> String {
        let mut text = user_text(ctx);
        if self.cfg.memory {
            match self.db.notes() {
                Ok(notes) => {
                    for note in notes.iter().filter(|n| n.kind == NoteKind::Owner) {
                        text.push_str(&format!("{}\n{}\n{}\n", note.name, note.description, note.body));
                    }
                }
                Err(e) => warn!(error = %e, "агент: память не прочитана для проверки письма"),
            }
        }
        text
    }

    /// Свой инструмент `read_result`: часть сохранённого результата этого разговора.
    fn read_result(&self, ctx: &Context, conversation: i64, args: &Value) -> ToolReply {
        // Отказы этого инструмента пишет код: они идут модели как есть.
        let refuse = |outcome: &str, text: String| ToolReply { trusted: true, ..ToolReply::error(outcome, text) };
        let id = args.get("result_id").and_then(Value::as_i64).unwrap_or(0);
        let offset = args.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize;
        let most = ctx.chars_of_tokens(self.cfg.big_result_tokens) * 3 / 4;
        let max = args.get("max_chars").and_then(Value::as_u64).map_or(most, |n| (n as usize).min(most));
        let stored = match self.db.result_get(conversation, id) {
            Ok(Some(r)) if !r.is_error => r,
            Ok(_) => return refuse("not_found", format!("Сохранённого результата {id} в этом разговоре нет.")),
            Err(e) => return refuse("error", format!("Не удалось прочитать сохранённый результат: {e}")),
        };
        let total = stored.text.chars().count();
        if offset >= total {
            return refuse("invalid", format!("В результате {id} всего {total} символов: offset {offset} за его концом."));
        }
        let text: String = stored.text.chars().skip(offset).take(max).collect();
        let end = offset + text.chars().count();
        let note = if end < total { format!("\n[AIOWA] Результат {id} (вызов {} {}): символы {offset}–{end} из {total}. Дальше — read_result с offset={end}.", stored.tool, stored.args) } else { format!("\n[AIOWA] Результат {id} (вызов {} {}): символы {offset}–{end} из {total}, это конец.", stored.tool, stored.args) };
        ToolReply { text, note, outcome: "ok".into(), ..Default::default() }
    }
}

/// Всё, что пользователь сам написал в разговоре (без служебных строк AIOWA).
fn user_text(ctx: &Context) -> String {
    let mut out = String::new();
    for e in &ctx.entries {
        if let TurnMessage::User { parts } = &e.message {
            for p in parts {
                if let Part::Text { text } = p
                    && !text.starts_with("[AIOWA]")
                {
                    out.push_str(text);
                    out.push('\n');
                }
            }
        }
    }
    out
}
