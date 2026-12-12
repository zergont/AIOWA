//! Лента разговора для окна (`docs/agent-design.md` § 12): просьбы, ответы, шаги и письма.
//!
//! Собирается из того, что ход записал в базу, — сообщений, сохранённых результатов и журнала, —
//! поэтому окно, открытое посреди хода или после перезапуска программы, показывает то же, что
//! показало бы, простояв открытым всё время. Служебные строки AIOWA для модели (`note`) в ленту не
//! идут. Текст результатов инструментов в ленту тоже не идёт: это письма, и окну они не нужны.

use crate::db::{ConversationState, Db, DbResult, JournalRow};
use crate::guard::Mark;
use crate::labels;
use crate::memory::MemoryChange;
use crate::schedule::ScheduleChange;
use aiowa_ai::turn::{Part, TurnMessage};
use serde::Serialize;
use serde_json::Value;
use std::collections::{HashMap, VecDeque};

/// Начало текста результата у вызова, который не выполнялся: ход отменён, вышло время, ход оборван.
pub(crate) const NOT_RUN: &str = "Вызов не выполнен:";
/// Сколько символов объяснения показывать у отклонённого или невыполненного вызова.
const NOTE_CHARS: usize = 300;

/// Письмо, подготовленное или поправленное шагом.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DraftNote {
    pub draft_id: String,
    /// `create_draft` или `update_draft`.
    pub tool: String,
    /// Пометки на момент шага.
    pub marks: Vec<Mark>,
    /// Что читалось в разговоре до этого шага.
    pub sources: Vec<Value>,
    /// Ответ инструмента: тема, адресаты, вложения.
    pub letter: Value,
    /// Текст письма, каким его дал агент в этом вызове (без подписи и цитаты); у правки, не
    /// менявшей текст, его нет.
    pub body: Option<String>,
}

/// Работа исполнителя, запущенного шагом `spawn_agent` (§ 10).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ChildRun {
    /// Разговор исполнителя в базе агента.
    pub conversation: i64,
    /// `running` — работает; `done` — ход закончен (чем — в `end`); `interrupted` — оборван вместе
    /// с программой.
    pub state: &'static str,
    /// Чем кончился ход исполнителя: код, как у хода агента.
    pub end: Option<String>,
    pub model: Option<String>,
    /// Обращений к модели: сделано (у законченного хода) или идёт по счёту.
    pub model_calls: u64,
    pub ms: Option<u64>,
    /// Вызовы инструментов исполнителя, по порядку.
    pub steps: Vec<Step>,
}

/// Вызов инструмента в ответе модели.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Step {
    pub call_id: String,
    pub tool: String,
    /// Подпись составлена кодом по аргументам вызова.
    pub label: String,
    /// `pending` — результата ещё нет; `ok`; `error` — инструмент ответил отказом; `rejected` —
    /// вызов отклонён до выполнения (нет такого инструмента, неверные аргументы); `skipped` — не
    /// выполнялся (отмена, время, обрыв хода).
    pub state: &'static str,
    /// Объяснение у `rejected` и `skipped`: его написал код.
    pub note: Option<String>,
    pub chars: Option<i64>,
    pub images: Option<i64>,
    pub ms: Option<u64>,
    pub draft: Option<DraftNote>,
    /// Запись в память, сделанная шагом: какая заметка и какая версия получилась.
    pub memory: Option<MemoryChange>,
    /// Напоминание, поставленное или отменённое шагом.
    pub schedule: Option<ScheduleChange>,
    /// Работа исполнителя, если шаг его запустил.
    pub child: Option<ChildRun>,
    /// Письмо, беседа или вложение, которое читает шаг.
    pub target: Option<labels::Target>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Item {
    /// Просьба пользователя.
    User { id: i64, text: String, at_ms: Option<i64> },
    /// Ответ модели: текст и вызовы инструментов.
    Assistant { id: i64, text: String, steps: Vec<Step> },
    /// Итог хода по журналу. У хода, оборванного вместе с программой, его нет.
    TurnEnd { end: String, steps: u64, tool_calls: u64, ms: u64, model: Option<String>, input_tokens: Option<u64>, error: Option<String> },
}

fn first_text(parts: &[Part]) -> String {
    parts.iter().find_map(|p| if let Part::Text { text } = p { (!text.starts_with("[AIOWA]")).then(|| text.clone()) } else { None }).unwrap_or_default()
}

fn short(text: &str) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= NOTE_CHARS { flat } else { format!("{}…", flat.chars().take(NOTE_CHARS).collect::<String>()) }
}

fn turn_end(rows: &[JournalRow]) -> Option<Item> {
    let end = rows.iter().rev().find(|r| r.kind == "turn_end")?;
    let last_call = rows.iter().rev().find(|r| r.kind == "model_call");
    let num = |v: &Value, key: &str| v.get(key).and_then(Value::as_u64);
    Some(Item::TurnEnd {
        end: end.data.get("end").and_then(Value::as_str).unwrap_or("answer").to_string(),
        steps: num(&end.data, "steps").unwrap_or(0),
        tool_calls: num(&end.data, "tool_calls").unwrap_or(0),
        ms: num(&end.data, "ms").unwrap_or(0),
        model: last_call.and_then(|r| r.data.get("model").and_then(Value::as_str)).map(str::to_string),
        input_tokens: last_call.and_then(|r| num(&r.data, "input_tokens")),
        error: end.data.get("error").and_then(Value::as_str).map(str::to_string),
    })
}

/// Работа исполнителя по его разговору: шаги подряд и итог хода.
fn child_run(db: &Db, conversation: i64) -> DbResult<ChildRun> {
    let mut run = ChildRun { conversation, state: "interrupted", end: None, model: None, model_calls: 0, ms: None, steps: Vec::new() };
    for item in build(db, conversation)? {
        match item {
            Item::Assistant { steps, .. } => run.steps.extend(steps),
            Item::TurnEnd { end, steps, ms, model, .. } => {
                run.state = "done";
                (run.end, run.model, run.model_calls, run.ms) = (Some(end), model, steps, Some(ms));
            }
            Item::User { .. } => {}
        }
    }
    if run.end.is_none()
        && let Some((state, step)) = db.conversation_state(conversation)?
    {
        run.model_calls = step.max(0) as u64;
        if state == ConversationState::Running {
            run.state = "running";
        }
    }
    Ok(run)
}

/// Лента разговора. Ничего не пишет.
pub fn build(db: &Db, conversation: i64) -> DbResult<Vec<Item>> {
    let messages = db.messages_light(conversation)?;
    let results: HashMap<i64, _> = db.results_brief(conversation, &["create_draft", "update_draft"])?.into_iter().map(|r| (r.id, r)).collect();
    // Журнал по ходам: ход начинается строкой `user_request`.
    let mut turns: Vec<Vec<JournalRow>> = Vec::new();
    for row in db.journal(conversation)? {
        if row.kind == "user_request" || turns.is_empty() {
            turns.push(Vec::new());
        }
        if let Some(turn) = turns.last_mut() {
            turn.push(row);
        }
    }
    let by_result = |kind: &str| -> HashMap<i64, &JournalRow> { turns.iter().flatten().filter(|r| r.kind == kind).filter_map(|r| Some((r.data.get("result_id")?.as_i64()?, r))).collect() };
    let (calls, drafts, memory, schedules) = (by_result("tool_call"), by_result("draft"), by_result("memory"), by_result("schedule"));
    // Исполнители по ходам: номер вызова → разговоры исполнителей, в порядке запуска.
    let mut spawned: Vec<HashMap<&str, VecDeque<i64>>> = turns.iter().map(|_| HashMap::new()).collect();
    for (n, rows) in turns.iter().enumerate() {
        for row in rows.iter().filter(|r| r.kind == "spawn") {
            if let (Some(call), Some(child)) = (row.data.get("call_id").and_then(Value::as_str), row.data.get("child").and_then(Value::as_i64)) {
                spawned[n].entry(call).or_default().push_back(child);
            }
        }
    }

    let mut items: Vec<Item> = Vec::new();
    // Где в ленте лежит вызов: номер сообщения модели и место шага в нём.
    let mut open: HashMap<String, (usize, usize)> = HashMap::new();
    // Текст письма из аргументов вызовов последнего ответа модели, по местам шагов.
    let mut bodies: Vec<Option<String>> = Vec::new();
    let mut turn = 0usize;
    for m in messages {
        match (m.role.as_str(), m.message) {
            ("user", TurnMessage::User { parts }) => {
                if turn > 0
                    && let Some(end) = turns.get(turn - 1).and_then(|rows| turn_end(rows))
                {
                    items.push(end);
                }
                let at_ms = turns.get(turn).and_then(|rows| rows.first()).filter(|r| r.kind == "user_request").map(|r| r.at_ms);
                turn += 1;
                open.clear();
                items.push(Item::User { id: m.id, text: first_text(&parts), at_ms });
            }
            (_, TurnMessage::Assistant(a)) => {
                open.clear();
                let mut steps: Vec<Step> = a
                    .calls
                    .iter()
                    .map(|c| {
                        let args = c.args().unwrap_or_default();
                        Step { call_id: c.id.clone(), tool: c.name.clone(), label: labels::label(&c.name, &args), state: "pending", note: None, chars: None, images: None, ms: None, draft: None, memory: None, schedule: None, child: None, target: labels::target(&c.name, &args) }
                    })
                    .collect();
                for step in steps.iter_mut().filter(|s| crate::spawn::is_tool(&s.tool)) {
                    let child = turn.checked_sub(1).and_then(|n| spawned.get_mut(n)).and_then(|of_turn| of_turn.get_mut(step.call_id.as_str())).and_then(VecDeque::pop_front);
                    if let Some(child) = child {
                        step.child = Some(child_run(db, child)?);
                    }
                }
                bodies = a.calls.iter().map(|c| c.args().ok().and_then(|args| args.get("body").and_then(Value::as_str).map(str::to_string))).collect();
                for (n, step) in steps.iter().enumerate() {
                    // Сервер может повторить номер вызова в одном ответе: результат достаётся первому.
                    open.entry(step.call_id.clone()).or_insert((items.len(), n));
                }
                items.push(Item::Assistant { id: m.id, text: a.text, steps });
            }
            (_, TurnMessage::Tool(r)) => {
                let Some((at, n)) = open.remove(&r.call_id) else { continue };
                let Some(Item::Assistant { steps, .. }) = items.get_mut(at) else { continue };
                let Some(step) = steps.get_mut(n) else { continue };
                match m.result_id.and_then(|id| results.get(&id).map(|brief| (id, brief))) {
                    Some((id, brief)) => {
                        step.state = if brief.is_error { "error" } else { "ok" };
                        step.chars = Some(brief.chars);
                        step.images = Some(brief.images);
                        step.ms = calls.get(&id).and_then(|row| row.data.get("ms").and_then(Value::as_u64));
                        step.memory = memory.get(&id).and_then(|row| serde_json::from_value(row.data.clone()).ok());
                        step.schedule = schedules.get(&id).and_then(|row| serde_json::from_value(row.data.clone()).ok());
                        step.draft = drafts.get(&id).map(|row| DraftNote {
                            draft_id: row.data.get("draft_id").and_then(Value::as_str).unwrap_or_default().to_string(),
                            tool: brief.tool.clone(),
                            marks: row.data.get("marks").cloned().and_then(|v| serde_json::from_value(v).ok()).unwrap_or_default(),
                            sources: row.data.get("sources").and_then(Value::as_array).cloned().unwrap_or_default(),
                            letter: brief.text.as_deref().and_then(|t| serde_json::from_str(t).ok()).unwrap_or(Value::Null),
                            body: bodies.get(n).cloned().flatten(),
                        });
                    }
                    None => {
                        let text = first_text(&r.parts);
                        step.state = if text.starts_with(NOT_RUN) { "skipped" } else { "rejected" };
                        step.note = Some(short(&text));
                    }
                }
            }
            // Служебные строки AIOWA для модели.
            _ => {}
        }
    }
    if turn > 0
        && let Some(end) = turns.get(turn - 1).and_then(|rows| turn_end(rows))
    {
        items.push(end);
    }
    Ok(items)
}
