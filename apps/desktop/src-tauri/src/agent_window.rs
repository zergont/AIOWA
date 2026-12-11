//! Агент в приложении с окном (`docs/agent-design.md` § 12, шаг А3): служба, команды окна «Агент»
//! и события хода.
//!
//! Ход живёт в процессе программы, а не в окне: `agent_ask` запускает его фоновой задачей и сразу
//! возвращает номер разговора. Окно узнаёт о ходе по событиям `agent-event` и перечитывает ленту
//! из базы агента (`aiowa_agent::transcript`): в событиях нет ничего, чего нет в базе, кроме
//! бегущего текста ответа. Поэтому окно, открытое посреди хода, показывает то же, что показало бы,
//! простояв открытым всё время, а закрытие окна ход не обрывает.
//!
//! Инструменты агента работают на базе и сеансе самого окна (`mcp::Core` поверх `AppState` и
//! `SyncState`): отдельного входа на сервер нет.
//!
//! Настройки — в `sync_state` учётной записи: `agent.enabled`, `agent.drafts`, `agent.profile`
//! (подключение из вкладки «ИИ»), `agent.effort`. Агент выключен, пока его не включат, и модель
//! ему назначают явно: какая модель читает почту, решает владелец ящика.

use crate::agent::{effort, MailTools, DRAFTS_KEY, ENABLED_KEY, INSTRUCTIONS_KEY};
use crate::ai::{key_get, AiConfig, AiState};
use crate::mcp::Core;
use crate::sync::SyncState;
use crate::{err, AppState, CmdResult};
use aiowa_agent::transcript::{self, Item};
use aiowa_agent::{Agent, AgentConfig, ConversationRow, Db, Event, GatewayModel, Observer, TurnEnd};
use aiowa_ai::{Cancel, Effort, Gateway, Place, PrivacyMode, Profile};
use aiowa_core::AccountId;
use aiowa_store::Store;
use secrecy::SecretString;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tauri::{AppHandle, Emitter, Manager, State};
use tracing::{info, warn};

/// Подключение к модели (ключ профиля из вкладки «ИИ») и глубина рассуждений.
const PROFILE_KEY: &str = "agent.profile";
const EFFORT_KEY: &str = "agent.effort";
/// Событие хода окну «Агент».
const EVENT: &str = "agent-event";
/// Настройки агента изменились: главное окно показывает или прячет кнопку, окно «Агент» — строку
/// о модели.
const SETTINGS_EVENT: &str = "agent-settings-changed";
/// Начало имени окна «Агент» (`child_windows.rs`).
pub(crate) const WINDOW_PREFIX: &str = "agent-";
/// Предел длины просьбы и инструкций, символов.
const REQUEST_CHARS: usize = 20_000;
const INSTRUCTIONS_CHARS: usize = 8_000;
const TITLE_CHARS: usize = 80;
/// Чем окно продолжает прерванный ход.
const CONTINUE: &str = "Продолжи с того места, где работа прервалась.";

// --- служба ------------------------------------------------------------------------------------

/// Состояние агента в процессе с окном: база агента, инструменты почты и идущие ходы.
#[derive(Default)]
pub(crate) struct AgentService {
    db: Mutex<Option<Arc<Db>>>,
    core: Mutex<Option<Arc<Core>>>,
    gateway: Mutex<Option<Arc<Gateway>>>,
    /// Ходы этого процесса: разговор → отмена.
    turns: Mutex<HashMap<i64, Cancel>>,
}

fn locked<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

fn db_path(store: &Store) -> std::path::PathBuf {
    store.path().with_file_name("agent.db")
}

impl AgentService {
    /// База агента рядом с базой почты; создаётся при первом обращении окна «Агент».
    fn db(&self, state: &AppState) -> CmdResult<Arc<Db>> {
        let mut slot = locked(&self.db);
        if let Some(db) = slot.as_ref() {
            return Ok(db.clone());
        }
        let path = db_path(&state.store);
        let db = Arc::new(Db::open(&path).map_err(|e| format!("Не удалось открыть базу агента ({}): {e}", path.display()))?);
        *slot = Some(db.clone());
        Ok(db)
    }

    /// База агента, если она уже заведена. Пометки спрашивают у любого письма агента, и создавать
    /// базу ради такого вопроса незачем: у того, кто агентом не пользуется, её не будет вовсе.
    fn db_if_exists(&self, state: &AppState) -> CmdResult<Option<Arc<Db>>> {
        if locked(&self.db).is_none() && !db_path(&state.store).exists() {
            return Ok(None);
        }
        self.db(state).map(Some)
    }

    fn core(&self, state: &AppState, sync: &Arc<SyncState>) -> Arc<Core> {
        locked(&self.core).get_or_insert_with(|| Arc::new(Core::new(AppState { store: state.store.clone(), account: state.account, host: state.host.clone(), user: state.user.clone() }, sync.clone()))).clone()
    }

    fn gateway(&self, state: &AppState) -> CmdResult<Arc<Gateway>> {
        let mut slot = locked(&self.gateway);
        if let Some(g) = slot.as_ref() {
            return Ok(g.clone());
        }
        let gateway = Arc::new(AiState::new(state.store.clone(), state.account)?.gateway);
        *slot = Some(gateway.clone());
        Ok(gateway)
    }

    fn running(&self, conversation: i64) -> bool {
        locked(&self.turns).contains_key(&conversation)
    }
}

// --- настройки ---------------------------------------------------------------------------------

/// Настройки агента, как они записаны.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct AgentSettingsDto {
    enabled: bool,
    /// Агенту разрешено готовить письма.
    drafts: bool,
    /// Подключение из вкладки «ИИ»; `None` — не назначено.
    profile: Option<String>,
    /// `low`, `medium`, `high`, `xhigh`, `max`; `None` — как решит сервер модели.
    effort: Option<String>,
}

/// Изменение настроек; `null` у подключения и глубины — снять.
#[derive(Debug, Deserialize, Default)]
pub(crate) struct AgentSettingsPatch {
    enabled: Option<bool>,
    drafts: Option<bool>,
    #[serde(default, deserialize_with = "some")]
    profile: Option<Option<String>>,
    #[serde(default, deserialize_with = "some")]
    effort: Option<Option<String>>,
}

/// `null` в JSON — `Some(None)`, отсутствие поля — `None`.
fn some<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<Option<Option<T>>, D::Error> {
    Option::<T>::deserialize(d).map(Some)
}

fn settings_from(get: impl Fn(&str) -> Option<String>) -> AgentSettingsDto {
    let text = |key: &str| get(key).map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
    AgentSettingsDto { enabled: get(ENABLED_KEY).is_some_and(|v| v == "1"), drafts: get(DRAFTS_KEY).is_some_and(|v| v == "1"), profile: text(PROFILE_KEY), effort: text(EFFORT_KEY).filter(|e| effort(e).is_ok()) }
}

fn settings(store: &Store, account: AccountId) -> AgentSettingsDto {
    settings_from(|key| store.get_state(account, key).ok().flatten())
}

/// С чем агент пойдёт к модели.
struct Ready {
    profile: Profile,
    key: Option<SecretString>,
    mode: PrivacyMode,
    drafts: bool,
    effort: Option<Effort>,
    /// Проверочный режим отладочной сборки: метка в теме, без которой письмо агенту не показывается.
    only: Option<String>,
}

/// Можно ли начать ход; отказ — словами и с местом, где это исправить.
fn readiness(ai: &AiConfig, agent: &AgentSettingsDto) -> Result<Profile, String> {
    if !ai.enabled {
        return Err("ИИ-функции выключены: Настройки → ИИ".into());
    }
    if !agent.enabled {
        return Err("Агент выключен: Настройки → ИИ".into());
    }
    let profile = agent.profile.as_deref().and_then(|id| ai.profile(id).ok()).ok_or_else(|| "Агенту не назначена модель: Настройки → ИИ".to_string())?;
    if !ai.mode.allows(profile.place()) {
        return Err("Модель агента — облачная, а в настройках ИИ разрешены только свои серверы: Настройки → ИИ".into());
    }
    Ok(profile.clone())
}

/// Готовность к ходу. В отладочной сборке действует проверочный запуск, как у хода без окна
/// (`agent.rs`): подключение из `AIOWA_AGENT_PROFILE` вместо назначенного и метка
/// `AIOWA_AGENT_ONLY_SUBJECT`, без которой письмо агенту не показывается, — окно на копии
/// настоящего ящика проверяется своей моделью и только на проверочных письмах. В выпуске этого нет.
fn ready(store: &Store, account: AccountId) -> Result<Ready, String> {
    let (ai, agent) = (AiConfig::load(store, account), settings(store, account));
    let effort = agent.effort.as_deref().and_then(|e| effort(e).ok());
    let (from_env, only) = if cfg!(debug_assertions) { (crate::agent::env_profile()?, crate::agent::only_subject()) } else { (None, None) };
    let (profile, key) = match from_env {
        Some(found) => {
            if !agent.enabled {
                return Err("Агент выключен: Настройки → ИИ".into());
            }
            found
        }
        None => {
            let profile = readiness(&ai, &agent)?;
            let key = key_get(&profile.id);
            (profile, key)
        }
    };
    Ok(Ready { key, profile, mode: ai.mode, drafts: agent.drafts, effort, only })
}

/// Что окну «Агент» нужно знать до первой просьбы: готов ли агент и какая модель будет работать.
#[derive(Debug, Serialize)]
pub(crate) struct AgentStatusDto {
    ready: bool,
    /// Почему не готов.
    problem: Option<String>,
    profile_name: Option<String>,
    model: Option<String>,
    place: Option<Place>,
    drafts: bool,
    effort: Option<String>,
}

#[tauri::command(async)]
pub(crate) fn agent_settings(state: State<'_, AppState>) -> CmdResult<AgentSettingsDto> {
    Ok(settings(&state.store, state.account))
}

#[tauri::command(async)]
pub(crate) fn agent_settings_set(patch: AgentSettingsPatch, app: AppHandle, state: State<'_, AppState>) -> CmdResult<AgentSettingsDto> {
    let (store, account) = (&state.store, state.account);
    let flag = |key: &str, value: Option<bool>| match value {
        Some(v) => store.set_state(account, key, Some(if v { "1" } else { "0" })).map_err(err),
        None => Ok(()),
    };
    if let Some(Some(id)) = &patch.profile {
        AiConfig::load(store, account).profile(id)?;
    }
    if let Some(Some(level)) = &patch.effort {
        effort(level).map_err(|_| "Неизвестная глубина рассуждений".to_string())?;
    }
    flag(ENABLED_KEY, patch.enabled)?;
    flag(DRAFTS_KEY, patch.drafts)?;
    if let Some(profile) = &patch.profile {
        store.set_state(account, PROFILE_KEY, profile.as_deref()).map_err(err)?;
    }
    if let Some(level) = &patch.effort {
        store.set_state(account, EFFORT_KEY, level.as_deref()).map_err(err)?;
    }
    let now = settings(store, account);
    info!(enabled = now.enabled, drafts = now.drafts, model_set = now.profile.is_some(), effort = ?now.effort, "настройки агента изменены");
    let _ = app.emit(SETTINGS_EVENT, ());
    Ok(now)
}

#[tauri::command(async)]
pub(crate) fn agent_status(state: State<'_, AppState>) -> CmdResult<AgentStatusDto> {
    let (ai, agent) = (AiConfig::load(&state.store, state.account), settings(&state.store, state.account));
    let checked = ready(&state.store, state.account);
    // Модель показывается и тогда, когда агент не готов по другой причине: она назначена.
    let assigned = agent.profile.as_deref().and_then(|id| ai.profile(id).ok());
    let profile = checked.as_ref().ok().map(|r| &r.profile).or(assigned);
    Ok(AgentStatusDto {
        ready: checked.is_ok(),
        problem: checked.as_ref().err().cloned(),
        profile_name: profile.map(|p| p.name.clone()),
        model: profile.map(|p| p.model.clone()),
        place: profile.map(Profile::place),
        drafts: agent.drafts,
        effort: agent.effort,
    })
}

// --- разговоры ---------------------------------------------------------------------------------

#[derive(Debug, Serialize)]
pub(crate) struct ConversationDto {
    id: i64,
    title: String,
    /// `idle`, `running` или `interrupted`.
    state: &'static str,
    /// Шаг, на котором ход идёт или прерван.
    step: i64,
    created_ms: i64,
    updated_ms: i64,
}

fn conversation_dto(row: ConversationRow) -> ConversationDto {
    ConversationDto { id: row.id, title: row.title, state: row.state.code(), step: row.step, created_ms: row.created_ms, updated_ms: row.updated_ms }
}

/// Подпись к письму, беседе или вложению, на которое смотрит шаг: по ней шаг узнаётся в списке.
#[derive(Debug, Serialize, PartialEq, Eq)]
struct Hint {
    title: String,
    from: Option<String>,
    at_ms: Option<i64>,
}

/// Состояние подготовленного письма: `waiting` — ждёт владельца, `opened` — он его открыл (агент
/// его больше не правит), `gone` — отправлено, сохранено в «Черновики» или удалено.
fn draft_state(store: &Store, draft_id: &str) -> &'static str {
    match store.local_draft(draft_id) {
        Ok(Some(d)) if d.origin.starts_with(aiowa_store::ORIGIN_AGENT_NEW) => "waiting",
        Ok(Some(_)) => "opened",
        _ => "gone",
    }
}

fn hint(store: &Store, account: AccountId, kind: &str, id: i64) -> Option<Hint> {
    let of_head = |h: aiowa_store::ui::MessageHead| Hint { title: h.subject.unwrap_or_default(), from: h.from_name.or(h.from_email), at_ms: h.received_at.or(h.sent_at).map(|t| t.as_millisecond()) };
    match kind {
        "message" => store.item_conversation(account, id).ok().and_then(|_| store.message_head(id).ok().flatten()).map(of_head),
        "conversation" => store.conversation_messages(account, id).ok()?.into_iter().next_back().map(of_head),
        "attachment" => store.attachment_of_account(account, id).ok().flatten().map(|a| Hint { title: a.name.unwrap_or_else(|| "вложение".into()), from: None, at_ms: None }),
        _ => None,
    }
}

/// Разговор для окна: лента, подписи к предметам шагов и состояние подготовленных писем.
#[derive(Debug, Serialize)]
pub(crate) struct ConversationView {
    conversation: ConversationDto,
    items: Vec<Item>,
    /// Ключ — `вид:номер` (`message:7`).
    hints: HashMap<String, Hint>,
    /// Письмо → `waiting`, `opened` или `gone`.
    drafts: HashMap<String, &'static str>,
    /// Ход этого разговора идёт в этой программе: его можно остановить.
    stoppable: bool,
}

#[tauri::command(async)]
pub(crate) fn agent_conversations(state: State<'_, AppState>, service: State<'_, Arc<AgentService>>) -> CmdResult<Vec<ConversationDto>> {
    Ok(service.db(&state)?.conversations().map_err(err)?.into_iter().map(conversation_dto).collect())
}

#[tauri::command(async)]
pub(crate) fn agent_conversation(id: i64, state: State<'_, AppState>, service: State<'_, Arc<AgentService>>) -> CmdResult<ConversationView> {
    let db = service.db(&state)?;
    db.recover().map_err(err)?;
    let row = db.conversation(id).map_err(err)?.ok_or_else(|| "Разговора больше нет".to_string())?;
    let items = transcript::build(&db, id).map_err(err)?;
    let (mut hints, mut drafts) = (HashMap::new(), HashMap::new());
    for step in items.iter().flat_map(|i| if let Item::Assistant { steps, .. } = i { steps.as_slice() } else { &[] }) {
        if let Some(t) = step.target {
            let key = format!("{}:{}", t.kind, t.id);
            if !hints.contains_key(&key)
                && let Some(h) = hint(&state.store, state.account, t.kind, t.id)
            {
                hints.insert(key, h);
            }
        }
        if let Some(d) = &step.draft {
            drafts.entry(d.draft_id.clone()).or_insert_with(|| draft_state(&state.store, &d.draft_id));
        }
    }
    Ok(ConversationView { conversation: conversation_dto(row), items, hints, drafts, stoppable: service.running(id) })
}

#[tauri::command(async)]
pub(crate) fn agent_conversation_rename(id: i64, title: String, state: State<'_, AppState>, service: State<'_, Arc<AgentService>>) -> CmdResult<()> {
    let title: String = title.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(TITLE_CHARS).collect();
    if title.is_empty() {
        return Err("Название не может быть пустым".into());
    }
    if service.db(&state)?.conversation_rename(id, &title).map_err(err)? { Ok(()) } else { Err("Разговора больше нет".into()) }
}

/// Удалить разговор из списка. Журнал агента и записи о его письмах остаются.
#[tauri::command(async)]
pub(crate) fn agent_conversation_delete(id: i64, state: State<'_, AppState>, service: State<'_, Arc<AgentService>>) -> CmdResult<()> {
    if service.db(&state)?.conversation_delete(id).map_err(err)? { Ok(()) } else { Err("В разговоре идёт ход: сначала останови его".into()) }
}

// --- ход ---------------------------------------------------------------------------------------

/// Что произошло в ходе: для окна «Агент».
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Happened {
    TurnStart,
    /// Обращение к модели на шаге `step`.
    Thinking { step: usize },
    /// Кусок текста ответа (сервер с потоком) или весь ответ разом.
    Text { text: String },
    Reasoning { text: String },
    Usage { step: usize, input_tokens: Option<u64>, output_tokens: Option<u64>, ms: u64 },
    /// Вызов инструмента начат или завершён, письмо подготовлено: лента в базе изменилась.
    Changed,
    Guard { text: String },
    Notice { text: String },
    TurnEnd { end: &'static str, error: Option<String> },
    /// Ход не начался.
    Failed { error: String },
}

#[derive(Debug, Clone, Serialize)]
struct AgentEvent {
    conversation: i64,
    #[serde(flatten)]
    happened: Happened,
}

fn happened(event: Event) -> Happened {
    match event {
        Event::Thinking { step } => Happened::Thinking { step },
        Event::Text(text) => Happened::Text { text },
        Event::Reasoning(text) => Happened::Reasoning { text },
        Event::Usage { step, input_tokens, output_tokens, ms, .. } => Happened::Usage { step, input_tokens, output_tokens, ms },
        Event::Step { .. } | Event::StepDone { .. } | Event::Draft(_) => Happened::Changed,
        Event::Guard(text) => Happened::Guard { text },
        Event::Compressed(c) => Happened::Notice { text: format!("Разговор длинный: старые результаты свёрнуты ({} → {} тыс. токенов)", c.before_tokens / 1000, c.after_tokens / 1000) },
        Event::Notice(text) => Happened::Notice { text },
    }
}

fn emit(app: &AppHandle, conversation: i64, happened: Happened) {
    let event = AgentEvent { conversation, happened };
    for label in app.webview_windows().into_keys().filter(|l| l.starts_with(WINDOW_PREFIX)) {
        let _ = app.emit_to(label.as_str(), EVENT, &event);
    }
}

struct ToWindow {
    app: AppHandle,
    conversation: i64,
}

impl Observer for ToWindow {
    fn event(&self, event: Event) {
        // Письмо готово: полоса «Черновик от агента» главного окна узнаёт сразу, а не через опрос.
        if matches!(event, Event::Draft(_)) {
            let _ = self.app.emit_to("main", "local-drafts-changed", ());
        }
        emit(&self.app, self.conversation, happened(event));
    }
}

fn one_line(text: &str, max: usize) -> String {
    let line = text.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or_default();
    let flat = line.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max { flat } else { format!("{}…", flat.chars().take(max - 1).collect::<String>()) }
}

/// Начать ход: `conversation` — продолжить разговор, без него — новый. Возвращает номер разговора
/// сразу; ход идёт фоновой задачей и о себе сообщает событиями.
#[tauri::command]
pub(crate) async fn agent_ask(conversation: Option<i64>, text: String, app: AppHandle, state: State<'_, AppState>, sync: State<'_, Arc<SyncState>>, service: State<'_, Arc<AgentService>>) -> CmdResult<i64> {
    let text = text.trim().to_string();
    if text.is_empty() {
        return Err("Напиши просьбу".into());
    }
    if text.chars().count() > REQUEST_CHARS {
        return Err(format!("Просьба длиннее {REQUEST_CHARS} символов: сократи её"));
    }
    let Ready { profile, key, mode, drafts, effort, only } = ready(&state.store, state.account)?;
    let db = service.db(&state)?;
    let conversation = match conversation {
        Some(id) => {
            db.conversation(id).map_err(err)?.ok_or_else(|| "Разговора больше нет".to_string())?;
            if db.turn_alive(id) {
                return Err("В этом разговоре уже идёт ход".into());
            }
            id
        }
        None => db.conversation_new(&one_line(&text, TITLE_CHARS)).map_err(err)?,
    };
    let cfg = AgentConfig { effort, instructions: db.meta_get(INSTRUCTIONS_KEY).ok().flatten().unwrap_or_default(), ..AgentConfig::default() };
    let (model_name, place) = (profile.model.clone(), profile.place());
    let model = Arc::new(GatewayModel { gateway: service.gateway(&state)?, profile, key, mode });
    let tools = Arc::new(MailTools::new(service.core(&state, &sync), drafts, only.clone(), db.clone()));
    let agent = Agent::new(model, tools, Arc::new(ToWindow { app: app.clone(), conversation }), db, cfg);
    let cancel = Cancel::new();
    locked(&service.turns).insert(conversation, cancel.clone());
    info!(conversation, model = %model_name, ?place, drafts, guarded = only.is_some(), "агент: ход начат из окна");
    let service = service.inner().clone();
    tauri::async_runtime::spawn(async move {
        emit(&app, conversation, Happened::TurnStart);
        if let Some(marker) = &only {
            emit(&app, conversation, Happened::Notice { text: format!("Проверочный режим: агенту доступны только письма с меткой «{marker}» в теме.") });
        }
        let result = agent.ask(conversation, &text, &cancel).await;
        locked(&service.turns).remove(&conversation);
        match result {
            Ok(report) => {
                info!(conversation, end = report.end.code(), steps = report.steps, tool_calls = report.tool_calls, rejected = report.rejected_calls, drafts = report.drafts.len(), ms = report.duration_ms, "агент: ход окончен");
                let error = if let TurnEnd::ModelError(e) = &report.end { Some(e.clone()) } else { None };
                emit(&app, conversation, Happened::TurnEnd { end: report.end.code(), error });
            }
            Err(e) => {
                warn!(conversation, error = %e, "агент: ход не начался");
                emit(&app, conversation, Happened::Failed { error: e.to_string() });
            }
        }
    });
    Ok(conversation)
}

/// Продолжить прерванный ход: та же просьба «продолжи», что написал бы владелец.
#[tauri::command]
pub(crate) async fn agent_continue(conversation: i64, app: AppHandle, state: State<'_, AppState>, sync: State<'_, Arc<SyncState>>, service: State<'_, Arc<AgentService>>) -> CmdResult<i64> {
    agent_ask(Some(conversation), CONTINUE.into(), app, state, sync, service).await
}

/// Остановить ход. Начатая подготовка письма доводится до конца; ход кончается «остановлен».
#[tauri::command(async)]
pub(crate) fn agent_cancel(conversation: i64, service: State<'_, Arc<AgentService>>) -> CmdResult<()> {
    match locked(&service.turns).get(&conversation) {
        Some(cancel) => {
            cancel.cancel();
            info!(conversation, "агент: ход остановлен из окна");
            Ok(())
        }
        None => Err("Этот ход идёт не в этом окне AIOWA: остановить его отсюда нельзя".into()),
    }
}

/// Остановить все ходы: программа закрывается.
pub(crate) fn shutdown(service: &AgentService) {
    for cancel in locked(&service.turns).values() {
        cancel.cancel();
    }
}

// --- инструкции --------------------------------------------------------------------------------

#[tauri::command(async)]
pub(crate) fn agent_instructions(state: State<'_, AppState>, service: State<'_, Arc<AgentService>>) -> CmdResult<String> {
    Ok(service.db(&state)?.meta_get(INSTRUCTIONS_KEY).map_err(err)?.unwrap_or_default())
}

/// Инструкции владельца ящика: идут модели в каждом запросе после системного промпта.
#[tauri::command(async)]
pub(crate) fn agent_instructions_set(text: String, state: State<'_, AppState>, service: State<'_, Arc<AgentService>>) -> CmdResult<()> {
    let text = text.trim();
    if text.chars().count() > INSTRUCTIONS_CHARS {
        return Err(format!("Инструкции длиннее {INSTRUCTIONS_CHARS} символов: сократи их"));
    }
    let db = service.db(&state)?;
    db.meta_set(INSTRUCTIONS_KEY, text).map_err(err)?;
    db.journal_add(None, "instructions_set", &json!({ "chars": text.chars().count() })).map_err(err)?;
    info!(chars = text.chars().count(), "инструкции агента изменены");
    Ok(())
}

// --- письма агента: пометки и ответ владельца ---------------------------------------------------

/// Пометки подготовленного письма для полосы «Черновик от агента» и окна письма.
#[derive(Debug, Serialize)]
pub(crate) struct DraftMarksDto {
    conversation: i64,
    marks: Value,
    sources: Value,
}

/// Пометки письма `draft_id`; `None` — письмо готовил не встроенный агент или пометок у него нет.
#[tauri::command(async)]
pub(crate) fn agent_draft_marks(draft_id: String, state: State<'_, AppState>, service: State<'_, Arc<AgentService>>) -> CmdResult<Option<DraftMarksDto>> {
    let Some(db) = service.db_if_exists(&state)? else { return Ok(None) };
    Ok(db.draft_get(draft_id.trim()).map_err(err)?.filter(|d| d.marks.as_array().is_some_and(|m| !m.is_empty())).map(|d| DraftMarksDto { conversation: d.conversation_id, marks: d.marks, sources: d.sources }))
}

/// Что владелец ответил на вопрос окна письма при отправке: `remove_and_send` — убрал помеченное
/// и отправил, `send_as_is` — отправил как есть, `back` — вернулся к письму. Пишется в журнал агента.
#[tauri::command(async)]
pub(crate) fn agent_draft_decision(draft_id: String, decision: String, values: Vec<String>, state: State<'_, AppState>, service: State<'_, Arc<AgentService>>) -> CmdResult<()> {
    if !["remove_and_send", "send_as_is", "back"].contains(&decision.as_str()) {
        return Err("Неизвестный ответ".into());
    }
    let Some(db) = service.db_if_exists(&state)? else { return Ok(()) };
    let Some(draft) = db.draft_get(draft_id.trim()).map_err(err)? else { return Ok(()) };
    db.journal_add(Some(draft.conversation_id), "draft_decision", &json!({ "draft_id": draft.draft_id, "decision": decision, "values": values })).map_err(err)?;
    info!(conversation = draft.conversation_id, %decision, marked = values.len(), "агент: ответ владельца на вопрос о помеченном письме");
    Ok(())
}

/// Открыть то, на что смотрел шаг: письмо или беседу — окном беседы, вложение — окном просмотра.
#[tauri::command]
pub(crate) async fn agent_open_target(kind: String, id: i64, app: AppHandle, state: State<'_, AppState>) -> CmdResult<()> {
    match kind.as_str() {
        "message" | "conversation" => {
            let conversation = if kind == "message" { state.store.item_conversation(state.account, id).map_err(err)?.ok_or_else(|| "Письма уже нет в базе".to_string())? } else { id };
            let title = state.store.conversation_messages(state.account, conversation).map_err(err)?.into_iter().next_back().ok_or_else(|| "Беседы уже нет в базе".to_string())?.subject;
            crate::child_windows::message_window(conversation, title, app, state).await
        }
        "attachment" => {
            let row = state.store.attachment_of_account(state.account, id).map_err(err)?.ok_or_else(|| "Вложения уже нет в базе".to_string())?;
            crate::child_windows::attachment_window(row.item_pk, id, app, state).await
        }
        _ => Err("Неизвестный вид ссылки".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aiowa_ai::ProviderKind;

    fn profile(id: &str, base: &str) -> Profile {
        serde_json::from_value(json!({ "id": id, "name": format!("Подключение {id}"), "kind": ProviderKind::OpenAi, "base_url": base, "model": "q27-5090" })).expect("подключение")
    }

    fn ai(enabled: bool, mode: PrivacyMode) -> AiConfig {
        AiConfig { enabled, mode, profiles: vec![profile("own", "http://192.168.0.10:4000"), profile("cloud", "https://api.example.com")], advice: None, parse: None }
    }

    fn agent(enabled: bool, profile: Option<&str>) -> AgentSettingsDto {
        AgentSettingsDto { enabled, drafts: false, profile: profile.map(str::to_string), effort: None }
    }

    #[test]
    fn agent_is_off_until_switched_on_and_given_a_model() {
        let any = ai(true, PrivacyMode::Any);
        assert_eq!(readiness(&ai(false, PrivacyMode::Any), &agent(true, Some("own"))).unwrap_err(), "ИИ-функции выключены: Настройки → ИИ");
        assert_eq!(readiness(&any, &agent(false, Some("own"))).unwrap_err(), "Агент выключен: Настройки → ИИ");
        assert_eq!(readiness(&any, &agent(true, None)).unwrap_err(), "Агенту не назначена модель: Настройки → ИИ");
        // Подключение удалили после назначения — модель не назначена.
        assert_eq!(readiness(&any, &agent(true, Some("gone"))).unwrap_err(), "Агенту не назначена модель: Настройки → ИИ");
        assert_eq!(readiness(&any, &agent(true, Some("own"))).expect("готов").id, "own");
        assert_eq!(readiness(&any, &agent(true, Some("cloud"))).expect("облако разрешено").id, "cloud");
        // «Только свои серверы»: облачная модель агенту не достанется.
        let own_only = ai(true, PrivacyMode::OwnOnly);
        assert!(readiness(&own_only, &agent(true, Some("cloud"))).unwrap_err().starts_with("Модель агента — облачная"));
        assert!(readiness(&own_only, &agent(true, Some("own"))).is_ok());
    }

    #[test]
    fn settings_are_read_from_state() {
        let stored = |pairs: &'static [(&'static str, &'static str)]| move |key: &str| pairs.iter().find(|(k, _)| *k == key).map(|(_, v)| v.to_string());
        assert_eq!(settings_from(stored(&[])), AgentSettingsDto { enabled: false, drafts: false, profile: None, effort: None });
        let on = settings_from(stored(&[("agent.enabled", "1"), ("agent.drafts", "1"), ("agent.profile", " p1 "), ("agent.effort", "xhigh")]));
        assert_eq!(on, AgentSettingsDto { enabled: true, drafts: true, profile: Some("p1".into()), effort: Some("xhigh".into()) });
        // Мусор в глубине рассуждений — как не задано; «0» — выключено.
        let odd = settings_from(stored(&[("agent.enabled", "0"), ("agent.effort", "огромная"), ("agent.profile", "")]));
        assert_eq!(odd, AgentSettingsDto { enabled: false, drafts: false, profile: None, effort: None });
    }

    #[test]
    fn patch_tells_null_from_absent() {
        let p: AgentSettingsPatch = serde_json::from_value(json!({ "enabled": true, "profile": null })).expect("изменение");
        assert_eq!((p.enabled, p.drafts, p.profile, p.effort), (Some(true), None, Some(None), None));
        let p: AgentSettingsPatch = serde_json::from_value(json!({ "effort": "high", "profile": "p1" })).expect("изменение");
        assert_eq!((p.profile, p.effort), (Some(Some("p1".into())), Some(Some("high".into()))));
    }

    #[test]
    fn events_for_the_window_carry_no_mail() {
        // Шаги и письма окно читает из базы агента: событие только говорит, что лента изменилась.
        let step = happened(Event::Step { step: 1, call_id: "c1".into(), tool: "search_mail".into(), label: "Ищу письма: счёт".into() });
        assert_eq!(step, Happened::Changed);
        assert_eq!(serde_json::to_value(AgentEvent { conversation: 3, happened: step }).expect("JSON"), json!({ "conversation": 3, "type": "changed" }));
        let end = AgentEvent { conversation: 3, happened: Happened::TurnEnd { end: "answer", error: None } };
        assert_eq!(serde_json::to_value(end).expect("JSON"), json!({ "conversation": 3, "type": "turn_end", "end": "answer", "error": null }));
        assert_eq!(happened(Event::Text("Счёт".into())), Happened::Text { text: "Счёт".into() });
    }

    #[test]
    fn title_is_the_first_line_of_the_request() {
        assert_eq!(one_line("\n  Найди   счёт\nи ответь", 80), "Найди счёт");
        assert_eq!(one_line(&"я".repeat(200), 80).chars().count(), 80);
        assert_eq!(one_line("   ", 80), "");
    }
}
