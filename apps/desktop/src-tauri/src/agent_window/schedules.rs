//! Напоминания агента в программе с окном (`docs/agent-design.md` § 11, шаг А6): часы, запуск хода
//! в срок, уведомление и команды раздела «Напоминания».
//!
//! Часы — фоновая задача процесса с окном: раз в [`POLL`] она спрашивает базу агента, у каких
//! напоминаний настал срок, и запускает их по одному. Срок занимается в базе до запуска
//! (`schedule::begin_run`), поэтому напоминание не сработает дважды, а оборванный запуск не
//! повторится при каждом старте программы. Пока программа закрыта, напоминания ждут: пропущенное
//! срабатывает после запуска один раз, и агенту сказано, на сколько оно опоздало.
//!
//! Ход по напоминанию — обычный ход агента в новом разговоре: его шаги и ответ лежат в базе агента,
//! окно «Агент» показывает разговор в общем списке, а владелец узнаёт об итоге уведомлением Windows.
//! Если агент к сроку не готов (выключен, модель не назначена), срок не занимается: напоминание
//! сработает, когда агент будет готов, — с пометкой об опоздании.

use super::{build_agent, emit, hint, locked, one_line, ready, AgentService, Happened, Hint, WINDOW_PREFIX};
use crate::notify::{post_toast, ToastOpen};
use crate::sync::SyncState;
use crate::{err, AppState, CmdResult};
use aiowa_agent::schedule::{self, Run, Schedule, Spec, Started, When, LATE_MS};
use aiowa_agent::{Agent, Db, TurnEnd};
use aiowa_ai::Cancel;
use jiff::Zoned;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;
use tauri::{AppHandle, Emitter, Manager, State};
use tracing::{info, warn};

/// Напоминания изменились: раздел «Напоминания» и строки «Поставил напоминание» перечитываются.
const EVENT: &str = "agent-schedules-changed";
/// Как часто часы смотрят на сроки.
const POLL: Duration = Duration::from_secs(20);
/// Сколько часы ждут после запуска программы: окну и первой синхронизации — сначала.
const START_DELAY: Duration = Duration::from_secs(15);
/// Сколько знаков задачи показывает уведомление.
const TOAST_CHARS: usize = 140;

pub(super) fn changed(app: &AppHandle) {
    for label in app.webview_windows().into_keys().filter(|l| l.starts_with(WINDOW_PREFIX)) {
        let _ = app.emit_to(label.as_str(), EVENT, ());
    }
}

fn now_ms() -> i64 {
    Zoned::now().timestamp().as_millisecond()
}

// --- часы --------------------------------------------------------------------------------------

/// Запустить часы напоминаний. У того, кто агентом не пользуется, базы агента нет — часы молчат.
pub(crate) fn start(app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(START_DELAY).await;
        let mut first = true;
        loop {
            tick(&app, first).await;
            first = false;
            tokio::time::sleep(POLL).await;
        }
    });
}

/// Напоминания, срок которых настал. При первом обходе запуски, не дожившие до конца в прошлый раз,
/// отмечаются оборванными.
fn due(app: &AppHandle, first: bool) -> Vec<i64> {
    let (Some(state), Some(service)) = (app.try_state::<AppState>(), app.try_state::<Arc<AgentService>>()) else { return Vec::new() };
    let Ok(Some(db)) = service.db_if_exists(&state) else { return Vec::new() };
    if first {
        match schedule::recover(&db) {
            Ok(0) => {}
            Ok(n) => {
                info!(runs = n, "напоминания агента: запуски прошлого раза отмечены оборванными");
                changed(app);
            }
            Err(e) => warn!(error = %e, "напоминания агента: база не читается"),
        }
    }
    schedule::due(&db, now_ms()).unwrap_or_else(|e| {
        warn!(error = %e, "напоминания агента: сроки не читаются");
        Vec::new()
    })
}

async fn tick(app: &AppHandle, first: bool) {
    for id in due(app, first) {
        match begin(app, id, false) {
            Ok(Some(going)) => going.go().await,
            Ok(None) => {}
            Err(problem) => {
                // Агент не готов: срок не занят, напоминание подождёт. Владельцу — одно уведомление.
                not_ready(app, &problem);
                return;
            }
        }
    }
}

fn not_ready(app: &AppHandle, problem: &str) {
    let Some(service) = app.try_state::<Arc<AgentService>>() else { return };
    if service.schedule_warned.swap(true, Ordering::SeqCst) {
        return;
    }
    warn!("напоминание агента ждёт: агент не готов к ходу");
    // Раздел «Напоминания» покажет у него «срок настал».
    changed(app);
    if let Err(e) = post_toast(app, "Напоминание агента ждёт".into(), format!("{problem}. Напоминание сработает, когда агент будет готов."), None) {
        warn!(error = %e, "уведомление о напоминании не показано");
    }
}

/// Начатый запуск: срок занят, разговор заведён, агент собран.
struct Going {
    app: AppHandle,
    agent: Agent,
    started: Started,
    conversation: i64,
    cancel: Cancel,
    db: Arc<Db>,
    service: Arc<AgentService>,
    only: Option<String>,
}

/// Занять срок и собрать ход. `Ok(None)` — срок не настал или его уже занял другой; `Err` — агент
/// не готов (срок при этом не занят) или запуск не удалось начать.
fn begin(app: &AppHandle, id: i64, manual: bool) -> Result<Option<Going>, String> {
    let state = app.try_state::<AppState>().ok_or_else(|| "Почта ещё не открыта".to_string())?;
    let sync = app.try_state::<Arc<SyncState>>().ok_or_else(|| "Почта ещё не открыта".to_string())?;
    let service = app.state::<Arc<AgentService>>();
    let ready = ready(&state.store, state.account)?;
    let db = service.db(&state)?;
    let now = Zoned::now();
    let started = if manual { schedule::begin_manual(&db, id, &now) } else { schedule::begin_run(&db, id, &now) }.map_err(err)?;
    let Some(started) = started else { return Ok(None) };
    service.schedule_warned.store(false, Ordering::SeqCst);
    // Срок уже занят: что бы ни сломалось дальше, запуск получает исход, а не висит «идущим».
    let failed = |e: String| {
        let _ = schedule::finish_run(&db, started.run_id, "failed");
        warn!(schedule = id, "напоминание агента: запуск не начался");
        e
    };
    let conversation = db.conversation_scheduled(&schedule::title(&started.schedule), id).map_err(|e| failed(err(e)))?;
    schedule::run_attach(&db, started.run_id, conversation).map_err(|e| failed(err(e)))?;
    let only = ready.only.clone();
    let agent = build_agent(app, &state, &sync, &service, ready, conversation, true).map_err(failed)?;
    let cancel = Cancel::new();
    locked(&service.turns).insert(conversation, cancel.clone());
    info!(schedule = id, run = started.run_id, conversation, manual, late_ms = started.late_ms, missed = started.missed, "напоминание агента: запуск");
    Ok(Some(Going { app: app.clone(), agent, started, conversation, cancel, db: db.clone(), service: service.inner().clone(), only }))
}

impl Going {
    /// Провести ход, записать исход и сказать владельцу.
    async fn go(self) {
        let Going { app, agent, started, conversation, cancel, db, service, only } = self;
        changed(&app);
        emit(&app, conversation, Happened::TurnStart);
        if let Some(marker) = &only {
            emit(&app, conversation, Happened::Notice { text: format!("Проверочный режим: агенту доступны только письма с меткой «{marker}» в теме.") });
        }
        let result = agent.ask_scheduled(conversation, &started, &cancel).await;
        locked(&service.turns).remove(&conversation);
        let (outcome, done) = match &result {
            Ok(report) => {
                info!(conversation, schedule = started.schedule.id, end = report.end.code(), steps = report.steps, tool_calls = report.tool_calls, rejected = report.rejected_calls, drafts = report.drafts.len(), ms = report.duration_ms, "напоминание агента: ход окончен");
                let error = if let TurnEnd::ModelError(e) = &report.end { Some(e.clone()) } else { None };
                emit(&app, conversation, Happened::TurnEnd { end: report.end.code(), error });
                (report.end.code(), matches!(report.end, TurnEnd::Answer))
            }
            Err(e) => {
                warn!(conversation, schedule = started.schedule.id, error = %e, "напоминание агента: ход не начался");
                emit(&app, conversation, Happened::Failed { error: e.to_string() });
                ("failed", false)
            }
        };
        if let Err(e) = schedule::finish_run(&db, started.run_id, outcome) {
            warn!(error = %e, "напоминание агента: исход запуска не записан");
        }
        changed(&app);
        let (title, body) = toast(&started, done);
        if let Err(e) = post_toast(&app, title, body, Some(ToastOpen::Agent { conversation })) {
            warn!(error = %e, "уведомление о напоминании не показано");
        }
    }
}

/// Уведомление об итоге: задача словами владельца, без текста ответа — он в окне «Агент».
fn toast(started: &Started, done: bool) -> (String, String) {
    let mut body = one_line(&started.schedule.task, TOAST_CHARS);
    if !done {
        body.push_str("\nХод не дошёл до ответа: открой разговор в окне «Агент».");
    } else if !started.manual && started.late_ms >= LATE_MS {
        body.push_str(&format!("\nС опозданием на {}: AIOWA была закрыта или занята.", schedule::late_text(started.late_ms)));
    }
    ((if done { "Агент выполнил напоминание" } else { "Агент не выполнил напоминание" }).to_string(), body)
}

// --- раздел «Напоминания» ----------------------------------------------------------------------

/// Напоминание в списке раздела.
#[derive(Debug, Serialize)]
pub(crate) struct ScheduleDto {
    #[serde(flatten)]
    schedule: Schedule,
    /// Когда срабатывает, словами.
    when_text: String,
    /// Срок настал, а запуска ещё не было: агент не готов или занят.
    overdue: bool,
    last_run: Option<Run>,
    /// Письмо, к которому относится напоминание, если оно ещё есть в базе.
    letter: Option<Hint>,
}

fn dto(state: &AppState, schedule: Schedule, last_run: Option<Run>, now: &Zoned) -> ScheduleDto {
    ScheduleDto {
        when_text: schedule::when_text(&schedule.when, now.time_zone()),
        overdue: schedule.state == "active" && schedule.next_ms.is_some_and(|next| next <= now.timestamp().as_millisecond()),
        letter: schedule.message_id.and_then(|id| hint(&state.store, state.account, "message", id)),
        last_run,
        schedule,
    }
}

/// Что владелец записал в форме напоминания.
#[derive(Debug, Deserialize)]
pub(crate) struct ScheduleForm {
    /// Без номера — новое напоминание.
    id: Option<i64>,
    task: String,
    when: When,
}

/// Правка владельца: строка журнала агента и событие окнам.
fn owner_changed(app: &AppHandle, db: &Db, op: &str, id: i64) {
    if let Err(e) = db.journal_add(None, "schedule_owner", &json!({ "op": op, "schedule_id": id })) {
        warn!(error = %e, "журнал агента: правка напоминания не записана");
    }
    info!(schedule = id, op, "напоминания агента: правка владельца");
    changed(app);
}

fn sentence(text: String) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => text,
    }
}

#[tauri::command(async)]
pub(crate) fn agent_schedules(state: State<'_, AppState>, service: State<'_, Arc<AgentService>>) -> CmdResult<Vec<ScheduleDto>> {
    let Some(db) = service.db_if_exists(&state)? else { return Ok(Vec::new()) };
    let now = Zoned::now();
    let mut last = schedule::last_runs(&db).map_err(err)?;
    Ok(schedule::list(&db).map_err(err)?.into_iter().map(|s| {
        let run = last.remove(&s.id);
        dto(&state, s, run, &now)
    }).collect())
}

/// Поставить напоминание или поправить его. Задачу пишет сам владелец, поэтому правило «слова
/// владельца» здесь проверять нечем и незачем.
#[tauri::command(async)]
pub(crate) fn agent_schedule_save(form: ScheduleForm, app: AppHandle, state: State<'_, AppState>, service: State<'_, Arc<AgentService>>) -> CmdResult<ScheduleDto> {
    let db = service.db(&state)?;
    let now = Zoned::now();
    let spec = Spec { task: form.task, message_id: None, when: form.when };
    let saved = match form.id {
        Some(id) => schedule::update(&db, id, spec, &now),
        None => schedule::create(&db, spec, "owner", None, &now),
    }
    .map_err(err)?
    .map_err(sentence)?;
    owner_changed(&app, &db, if form.id.is_some() { "update" } else { "create" }, saved.id);
    let run = schedule::last_runs(&db).map_err(err)?.remove(&saved.id);
    Ok(dto(&state, saved, run, &now))
}

/// Отменить напоминание: оно остаётся в списке, его можно вернуть.
#[tauri::command(async)]
pub(crate) fn agent_schedule_cancel(id: i64, app: AppHandle, state: State<'_, AppState>, service: State<'_, Arc<AgentService>>) -> CmdResult<()> {
    let db = service.db(&state)?;
    schedule::cancel(&db, id).map_err(err)?.ok_or_else(|| "Это напоминание уже не ждёт срока".to_string())?;
    owner_changed(&app, &db, "cancel", id);
    Ok(())
}

#[tauri::command(async)]
pub(crate) fn agent_schedule_restore(id: i64, app: AppHandle, state: State<'_, AppState>, service: State<'_, Arc<AgentService>>) -> CmdResult<()> {
    let db = service.db(&state)?;
    schedule::restore(&db, id, &Zoned::now()).map_err(err)?.map_err(sentence)?;
    owner_changed(&app, &db, "restore", id);
    Ok(())
}

/// Удалить напоминание вместе с историей запусков. Разговоры запусков остаются в списке.
#[tauri::command(async)]
pub(crate) fn agent_schedule_delete(id: i64, app: AppHandle, state: State<'_, AppState>, service: State<'_, Arc<AgentService>>) -> CmdResult<()> {
    let db = service.db(&state)?;
    if !schedule::delete(&db, id).map_err(err)? {
        return Err("Такого напоминания уже нет".into());
    }
    owner_changed(&app, &db, "delete", id);
    Ok(())
}

/// Запустить напоминание сейчас, не дожидаясь срока: срок и состояние не меняются. Возвращает номер
/// разговора, в котором идёт ход.
#[tauri::command(async)]
pub(crate) fn agent_schedule_run(id: i64, app: AppHandle) -> CmdResult<i64> {
    let going = begin(&app, id, true)?.ok_or_else(|| "Такого напоминания уже нет".to_string())?;
    let conversation = going.conversation;
    tauri::async_runtime::spawn(going.go());
    Ok(conversation)
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::tz::TimeZone;

    fn started(late_ms: i64, manual: bool) -> Started {
        let schedule = Schedule { id: 1, task: "Сводка новой почты\nза день".into(), message_id: None, when: When::Repeat { time_min: 510, days: schedule::WEEKDAYS }, state: "active".into(), next_ms: Some(1), author: "owner".into(), conversation: None, created_ms: 0, updated_ms: 0 };
        Started { run_id: 1, schedule, due_ms: 0, late_ms, missed: 0, manual }
    }

    #[test]
    fn toast_tells_the_task_and_the_delay_but_not_the_answer() {
        assert_eq!(toast(&started(0, false), true), ("Агент выполнил напоминание".to_string(), "Сводка новой почты".to_string()));
        assert_eq!(toast(&started(3 * 3_600_000, false), true).1, "Сводка новой почты\nС опозданием на 3 ч 00 мин: AIOWA была закрыта или занята.");
        // Запуск кнопкой — не опоздание.
        assert_eq!(toast(&started(3 * 3_600_000, true), true).1, "Сводка новой почты");
        let bad = toast(&started(0, false), false);
        assert_eq!((bad.0.as_str(), bad.1.as_str()), ("Агент не выполнил напоминание", "Сводка новой почты\nХод не дошёл до ответа: открой разговор в окне «Агент»."));
    }

    #[test]
    fn form_and_list_speak_the_same_when() {
        let form: ScheduleForm = serde_json::from_value(json!({ "id": null, "task": "Сводка", "when": { "kind": "repeat", "time_min": 510, "days": 31 } })).expect("форма");
        assert_eq!((form.id, form.when), (None, When::Repeat { time_min: 510, days: schedule::WEEKDAYS }));
        let form: ScheduleForm = serde_json::from_value(json!({ "id": 3, "task": "Проверить оплату", "when": { "kind": "once", "at_ms": 1_800_000_000_000i64 } })).expect("форма");
        assert_eq!((form.id, form.when), (Some(3), When::Once { at_ms: 1_800_000_000_000 }));
        // В списке срок лежит рядом с остальными полями напоминания, без вложенности.
        let listed = serde_json::to_value(&started(0, false).schedule).expect("JSON");
        assert_eq!((listed["when"]["kind"].as_str(), listed["when"]["days"].as_i64(), listed["task"].as_str()), (Some("repeat"), Some(31), Some("Сводка новой почты\nза день")));
        assert_eq!(schedule::when_text(&form.when, &TimeZone::UTC), "разово, 2027-01-15 08:00, пятница");
        assert_eq!(sentence("это время уже прошло".into()), "Это время уже прошло");
    }
}
