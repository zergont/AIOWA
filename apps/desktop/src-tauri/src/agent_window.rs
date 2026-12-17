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
//! (подключение из вкладки «ИИ»), `agent.effort`, `agent.executors` и `agent.executor_profile`
//! (сколько исполнителей работает одновременно и какой моделью, § 10). Агент выключен, пока его не
//! включат, и модель ему назначают явно: какая модель читает почту, решает владелец ящика.
//!
//! Память (§ 9, шаг А4) — заметки в базе агента. Раздел «Память» окна читает и правит их командами
//! `agent_memory_*`: правка владельца — такая же новая версия, как запись агента, и с той же
//! проверкой «заметку тем временем не изменили».
//!
//! Напоминания (§ 11, шаг А6) — в модуле `schedules`: часы, запуск хода в срок, уведомление и
//! команды раздела «Напоминания». Поиск в сети (`agent.web_search`, `agent.web_search_url`) агент
//! получает, только когда владелец его включил.

pub(crate) mod schedules;

use crate::agent::{effort, search_target, GatewaySearch, MailTools, DRAFTS_KEY, ENABLED_KEY, INSTRUCTIONS_KEY, WEB_KEY, WEB_URL_KEY};
use crate::ai::{key_get, AiConfig, AiState};
use crate::mcp::Core;
use crate::sync::SyncState;
use crate::{err, AppState, CmdResult};
use aiowa_agent::memory::{self, Draft, Imported, Refusal};
use aiowa_agent::transcript::{self, Item};
use aiowa_agent::{Agent, AgentConfig, ConversationRow, Db, Event, GatewayModel, Note, NoteKind, Observer, TurnEnd};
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
/// Исполнители: сколько работает одновременно (0 — агент обходится без них) и подключение для них
/// (нет — та же модель, что у агента).
const EXECUTORS_KEY: &str = "agent.executors";
const EXECUTOR_PROFILE_KEY: &str = "agent.executor_profile";
const EXECUTORS_MAX: usize = 4;
/// Событие хода окну «Агент».
const EVENT: &str = "agent-event";
/// Настройки агента изменились: главное окно показывает или прячет кнопку, окно «Агент» — строку
/// о модели.
const SETTINGS_EVENT: &str = "agent-settings-changed";
/// Память изменилась: окно «Агент» перечитывает список заметок и строки «Запомнил» в ленте.
const MEMORY_EVENT: &str = "agent-memory-changed";
/// Папка, куда память выгружали в прошлый раз.
const MEMORY_DIR_KEY: &str = "agent.memory_dir";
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
    /// Владельцу уже сказано, что напоминание ждёт готовности агента: второй раз не говорим.
    schedule_warned: std::sync::atomic::AtomicBool,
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
    /// Сколько исполнителей работает одновременно: от 0 (без исполнителей) до 4.
    executors: usize,
    /// Подключение для исполнителей; `None` — та же модель, что у агента.
    executor_profile: Option<String>,
    /// Агенту разрешено искать в сети.
    web_search: bool,
    /// Адрес поиска; `None` — поиск своего сервера модели.
    web_search_url: Option<String>,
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
    executors: Option<usize>,
    #[serde(default, deserialize_with = "some")]
    executor_profile: Option<Option<String>>,
    web_search: Option<bool>,
    #[serde(default, deserialize_with = "some")]
    web_search_url: Option<Option<String>>,
}

/// `null` в JSON — `Some(None)`, отсутствие поля — `None`.
fn some<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<Option<Option<T>>, D::Error> {
    Option::<T>::deserialize(d).map(Some)
}

fn settings_from(get: impl Fn(&str) -> Option<String>) -> AgentSettingsDto {
    let text = |key: &str| get(key).map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
    AgentSettingsDto {
        enabled: get(ENABLED_KEY).is_some_and(|v| v == "1"),
        drafts: get(DRAFTS_KEY).is_some_and(|v| v == "1"),
        profile: text(PROFILE_KEY),
        effort: text(EFFORT_KEY).filter(|e| effort(e).is_ok()),
        // Не задано или мусор — один исполнитель: на одной видеокарте длинные запросы идут по очереди.
        executors: text(EXECUTORS_KEY).and_then(|v| v.parse::<usize>().ok()).map_or(1, |n| n.min(EXECUTORS_MAX)),
        executor_profile: text(EXECUTOR_PROFILE_KEY),
        // Наружу агент не пишет, пока владелец не разрешил.
        web_search: get(WEB_KEY).is_some_and(|v| v == "1"),
        web_search_url: text(WEB_URL_KEY),
    }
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
    /// Сколько исполнителей работает одновременно; 0 — без них.
    executors: usize,
    /// Своя модель исполнителей; `None` — модель агента.
    executor: Option<(Profile, Option<SecretString>)>,
    /// Проверочный режим отладочной сборки: метка в теме, без которой письмо агенту не показывается.
    only: Option<String>,
    /// Поиск в сети: адрес и слать ли туда ключ подключения; `None` — агент в сети не ищет.
    web: Option<(url::Url, bool)>,
}

/// Подключение исполнителей: назначенное, если оно ещё есть (удалили — работает модель агента).
/// Облачное при «только свои серверы» — отказ, а не тихая замена: владелец назначал другую модель.
fn executor_of(ai: &AiConfig, agent: &AgentSettingsDto) -> Result<Option<Profile>, String> {
    let Some(profile) = agent.executor_profile.as_deref().and_then(|id| ai.profile(id).ok()) else { return Ok(None) };
    if agent.executors == 0 || agent.profile.as_deref() == Some(profile.id.as_str()) {
        return Ok(None);
    }
    if !ai.mode.allows(profile.place()) {
        return Err("Модель исполнителя — облачная, а в настройках ИИ разрешены только свои серверы: Настройки → ИИ".into());
    }
    Ok(Some(profile.clone()))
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
    let (profile, key, executor) = match from_env {
        Some((profile, key)) => {
            if !agent.enabled {
                return Err("Агент выключен: Настройки → ИИ".into());
            }
            // Проверочный запуск: исполнитель — другая модель того же сервера, если она названа.
            let executor = crate::agent::env_executor_model().filter(|m| *m != profile.model).map(|model| (Profile { model, ..profile.clone() }, key.clone()));
            (profile, key, executor)
        }
        None => {
            let profile = readiness(&ai, &agent)?;
            let executor = executor_of(&ai, &agent)?.map(|p| {
                let key = key_get(&p.id);
                (p, key)
            });
            let key = key_get(&profile.id);
            (profile, key, executor)
        }
    };
    // Поиск включён, а адреса нет (облачная модель без своего поиска): ход идёт без поиска, о
    // причине говорит строка состояния (`agent_status`).
    let web = if agent.web_search { search_target(&profile, agent.web_search_url.as_deref()).ok() } else { None };
    Ok(Ready { key, profile, mode: ai.mode, drafts: agent.drafts, effort, executors: agent.executors, executor, only, web })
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
    /// Сколько исполнителей работает одновременно; 0 — без них.
    executors: usize,
    /// Модель исполнителей, если она своя.
    executor_model: Option<String>,
    /// Агент ищет в сети: выключатель включён и адрес поиска известен.
    web_search: bool,
    /// Поиск включён, но работать не будет: почему.
    web_search_problem: Option<String>,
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
    if let Some(Some(id)) = &patch.executor_profile {
        AiConfig::load(store, account).profile(id)?;
    }
    if patch.executors.is_some_and(|n| n > EXECUTORS_MAX) {
        return Err(format!("Исполнителей одновременно — не больше {EXECUTORS_MAX}"));
    }
    if let Some(Some(url)) = &patch.web_search_url
        && !url.trim().is_empty()
    {
        crate::agent::search_url(url)?;
    }
    flag(ENABLED_KEY, patch.enabled)?;
    flag(DRAFTS_KEY, patch.drafts)?;
    if let Some(profile) = &patch.profile {
        store.set_state(account, PROFILE_KEY, profile.as_deref()).map_err(err)?;
    }
    if let Some(level) = &patch.effort {
        store.set_state(account, EFFORT_KEY, level.as_deref()).map_err(err)?;
    }
    if let Some(n) = patch.executors {
        store.set_state(account, EXECUTORS_KEY, Some(&n.to_string())).map_err(err)?;
    }
    if let Some(profile) = &patch.executor_profile {
        store.set_state(account, EXECUTOR_PROFILE_KEY, profile.as_deref()).map_err(err)?;
    }
    flag(WEB_KEY, patch.web_search)?;
    if let Some(url) = &patch.web_search_url {
        store.set_state(account, WEB_URL_KEY, url.as_deref().map(str::trim).filter(|u| !u.is_empty())).map_err(err)?;
    }
    let now = settings(store, account);
    info!(enabled = now.enabled, drafts = now.drafts, model_set = now.profile.is_some(), effort = ?now.effort, executors = now.executors, executor_model_set = now.executor_profile.is_some(), web_search = now.web_search, web_search_url_set = now.web_search_url.is_some(), "настройки агента изменены");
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
    let executor_model = match &checked {
        Ok(r) => r.executor.as_ref().map(|(p, _)| p.model.clone()),
        Err(_) => executor_of(&ai, &agent).ok().flatten().map(|p| p.model),
    };
    // Поиск в сети: включён ли и есть ли куда ходить.
    let web = if agent.web_search { profile.map(|p| search_target(p, agent.web_search_url.as_deref()).map(|_| ())) } else { None };
    Ok(AgentStatusDto {
        web_search: matches!(web, Some(Ok(()))),
        web_search_problem: web.and_then(Result::err),
        ready: checked.is_ok(),
        problem: checked.as_ref().err().cloned(),
        profile_name: profile.map(|p| p.name.clone()),
        model: profile.map(|p| p.model.clone()),
        place: profile.map(Profile::place),
        drafts: agent.drafts,
        effort: agent.effort,
        executors: agent.executors,
        executor_model,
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
    /// Напоминание, которое начало этот разговор.
    schedule: Option<i64>,
}

fn conversation_dto(row: ConversationRow) -> ConversationDto {
    ConversationDto { id: row.id, title: row.title, state: row.state.code(), step: row.step, created_ms: row.created_ms, updated_ms: row.updated_ms, schedule: row.schedule }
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
    /// Заметки, в которые писали шаги разговора: какая у них версия сейчас. Запись агента можно
    /// отменить, пока её версия — последняя.
    notes: HashMap<i64, NoteState>,
    /// Напоминания, которые ставили или отменяли шаги разговора: что с ними сейчас — `active`,
    /// `done`, `cancelled`; удалённого здесь нет.
    schedules: HashMap<i64, String>,
    /// Ход этого разговора идёт в этой программе: его можно остановить.
    stoppable: bool,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
struct NoteState {
    name: String,
    version: i64,
    deleted: bool,
    /// Версии, записи которых владелец отменил.
    undone: Vec<i64>,
}

fn note_state(db: &Db, id: i64) -> CmdResult<Option<NoteState>> {
    let Some(note) = db.note(id).map_err(err)? else { return Ok(None) };
    let undone = db.note_versions(id).map_err(err)?.iter().filter(|v| v.op == "undo").filter_map(|v| v.source.get("undone").and_then(Value::as_i64)).collect();
    Ok(Some(NoteState { name: note.name, version: note.version, deleted: note.deleted, undone }))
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
    let (mut hints, mut drafts, mut notes, mut schedules) = (HashMap::new(), HashMap::new(), HashMap::new(), HashMap::new());
    // Шаги разговора и шаги исполнителей, запущенных ими.
    let own = items.iter().flat_map(|i| if let Item::Assistant { steps, .. } = i { steps.as_slice() } else { &[] });
    for step in own.flat_map(|s| std::iter::once(s).chain(s.child.iter().flat_map(|c| c.steps.iter()))) {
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
        if let Some(s) = &step.schedule
            && !schedules.contains_key(&s.schedule_id)
            && let Some(now) = aiowa_agent::schedule::get(&db, s.schedule_id).map_err(err)?
        {
            schedules.insert(s.schedule_id, now.state);
        }
        if let Some(m) = &step.memory {
            if !notes.contains_key(&m.note_id)
                && let Some(now) = note_state(&db, m.note_id)?
            {
                notes.insert(m.note_id, now);
            }
            // Письмо, названное источником записи: по подписи строка «Запомнил» говорит, откуда сведения.
            if let Some(message) = m.source.get("message_id").and_then(Value::as_i64) {
                let key = format!("message:{message}");
                if !hints.contains_key(&key)
                    && let Some(h) = hint(&state.store, state.account, "message", message)
                {
                    hints.insert(key, h);
                }
            }
        }
    }
    Ok(ConversationView { conversation: conversation_dto(row), items, hints, drafts, notes, schedules, stoppable: service.running(id) })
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

/// Что сказать окну о событии хода; `None` — ничего (текст и рассуждения исполнителя окну не нужны:
/// его итог читает агент, а не владелец).
fn happened(event: Event) -> Option<Happened> {
    Some(match event {
        Event::Thinking { step } => Happened::Thinking { step },
        Event::Text(text) => Happened::Text { text },
        Event::Reasoning(text) => Happened::Reasoning { text },
        Event::Usage { step, input_tokens, output_tokens, ms, .. } => Happened::Usage { step, input_tokens, output_tokens, ms },
        Event::Step { .. } | Event::StepDone { .. } | Event::Draft(_) | Event::Memory(_) | Event::Schedule(_) => Happened::Changed,
        Event::Guard(text) => Happened::Guard { text },
        Event::Compressed(c) => Happened::Notice { text: format!("Разговор длинный: старые результаты свёрнуты ({} → {} тыс. токенов)", c.before_tokens / 1000, c.after_tokens / 1000) },
        Event::Notice(text) => Happened::Notice { text },
        // Исполнитель: его шаги окно читает из базы вложенным списком.
        Event::Child { event, .. } => match *event {
            Event::Thinking { .. } | Event::Step { .. } | Event::StepDone { .. } => Happened::Changed,
            Event::Guard(text) => Happened::Guard { text: format!("Исполнитель: {text}") },
            _ => return None,
        },
    })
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
        if matches!(event, Event::Memory(_)) {
            memory_changed(&self.app);
        }
        if matches!(event, Event::Schedule(_)) {
            schedules::changed(&self.app);
        }
        if let Some(happened) = happened(event) {
            emit(&self.app, self.conversation, happened);
        }
    }
}

fn one_line(text: &str, max: usize) -> String {
    let line = text.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or_default();
    let flat = line.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max { flat } else { format!("{}…", flat.chars().take(max - 1).collect::<String>()) }
}

/// Собрать агента для хода в разговоре `conversation`. `scheduled` — ход по напоминанию: новых
/// напоминаний он не ставит, и в журнале обращений к моделям он записан отдельной функцией.
fn build_agent(app: &AppHandle, state: &AppState, sync: &Arc<SyncState>, service: &AgentService, ready: Ready, conversation: i64, scheduled: bool) -> CmdResult<Agent> {
    let Ready { profile, key, mode, drafts, effort, executors, executor, only, web } = ready;
    let db = service.db(state)?;
    let mut cfg = AgentConfig { effort, executors, instructions: db.meta_get(INSTRUCTIONS_KEY).ok().flatten().unwrap_or_default(), schedules: !scheduled, ..AgentConfig::default() };
    if scheduled {
        cfg.feature = "агент: напоминание";
    }
    let (model_name, place) = (profile.model.clone(), profile.place());
    let gateway = service.gateway(state)?;
    let search = web.map(|(url, with_key)| GatewaySearch { gateway: gateway.clone(), url, key: if with_key { key.clone() } else { None } });
    let model = Arc::new(GatewayModel { gateway: gateway.clone(), profile, key, mode });
    let tools = Arc::new(MailTools::new(service.core(state, sync), drafts, only.clone(), db.clone()));
    let executor_name = executor.as_ref().map(|(p, _)| p.model.clone());
    let mut agent = Agent::new(model, tools, Arc::new(ToWindow { app: app.clone(), conversation }), db, cfg);
    if let Some((profile, key)) = executor {
        agent = agent.with_executor_model(Arc::new(GatewayModel { gateway, profile, key, mode }));
    }
    let web_search = search.is_some();
    if let Some(search) = search {
        agent = agent.with_web_search(Arc::new(search));
    }
    info!(conversation, model = %model_name, ?place, drafts, executors, executor_model = ?executor_name, web_search, scheduled, guarded = only.is_some(), "агент: ход начат из окна");
    Ok(agent)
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
    let ready = ready(&state.store, state.account)?;
    let only = ready.only.clone();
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
    let agent = build_agent(&app, &state, &sync, &service, ready, conversation, false)?;
    let cancel = Cancel::new();
    locked(&service.turns).insert(conversation, cancel.clone());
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

// --- память ------------------------------------------------------------------------------------

fn memory_changed(app: &AppHandle) {
    for label in app.webview_windows().into_keys().filter(|l| l.starts_with(WINDOW_PREFIX)) {
        let _ = app.emit_to(label.as_str(), MEMORY_EVENT, ());
    }
}

/// Заметка в списке раздела «Память».
#[derive(Debug, Serialize)]
pub(crate) struct NoteBriefDto {
    id: i64,
    name: String,
    description: String,
    /// `owner` — со слов владельца, `mail` — по письмам.
    kind: NoteKind,
    version: i64,
    updated_ms: i64,
    chars: usize,
}

/// Версия заметки с подписью к письму-источнику.
#[derive(Debug, Serialize)]
struct VersionDto {
    #[serde(flatten)]
    version: aiowa_agent::NoteVersion,
    /// Письмо, названное источником записи, если оно ещё есть в базе.
    letter: Option<Hint>,
}

/// Заметка целиком и её история, свежие версии первыми.
#[derive(Debug, Serialize)]
pub(crate) struct NoteView {
    note: Note,
    versions: Vec<VersionDto>,
}

/// Что владелец записал в форме заметки.
#[derive(Debug, Deserialize)]
pub(crate) struct NoteForm {
    /// Без номера — новая заметка.
    id: Option<i64>,
    name: String,
    #[serde(default)]
    description: String,
    body: String,
    kind: NoteKind,
    /// Версия, которую владелец правил: если заметку тем временем изменил агент, правка не
    /// записывается.
    base_version: Option<i64>,
}

fn refused(refusal: Refusal) -> String {
    let text = refusal.text();
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => text,
    }
}

/// Правка памяти владельцем: строка журнала агента и событие окнам.
fn owner_changed(app: &AppHandle, db: &Db, op: &str, note: &Note) {
    if let Err(e) = db.journal_add(None, "memory_owner", &json!({ "op": op, "note_id": note.id, "version": note.version, "kind": note.kind })) {
        warn!(error = %e, "журнал агента: правка памяти не записана");
    }
    info!(note = note.id, version = note.version, op, "память агента: правка владельца");
    memory_changed(app);
}

#[tauri::command(async)]
pub(crate) fn agent_memory_list(state: State<'_, AppState>, service: State<'_, Arc<AgentService>>) -> CmdResult<Vec<NoteBriefDto>> {
    let notes = service.db(&state)?.notes().map_err(err)?;
    Ok(notes.into_iter().map(|n| NoteBriefDto { id: n.id, chars: n.body.chars().count(), name: n.name, description: n.description, kind: n.kind, version: n.version, updated_ms: n.updated_ms }).collect())
}

#[tauri::command(async)]
pub(crate) fn agent_memory_note(id: i64, state: State<'_, AppState>, service: State<'_, Arc<AgentService>>) -> CmdResult<NoteView> {
    let db = service.db(&state)?;
    let note = db.note(id).map_err(err)?.ok_or_else(|| "Заметки больше нет".to_string())?;
    let versions = db
        .note_versions(id)
        .map_err(err)?
        .into_iter()
        .map(|version| {
            let letter = version.source.get("message_id").and_then(Value::as_i64).and_then(|message| hint(&state.store, state.account, "message", message));
            VersionDto { version, letter }
        })
        .collect();
    Ok(NoteView { note, versions })
}

/// Сохранить заметку из формы: новую или правку существующей.
#[tauri::command(async)]
pub(crate) fn agent_memory_save(form: NoteForm, app: AppHandle, state: State<'_, AppState>, service: State<'_, Arc<AgentService>>) -> CmdResult<Note> {
    let db = service.db(&state)?;
    let draft = Draft { name: form.name, description: form.description, body: form.body, kind: form.kind, deleted: false };
    let note = memory::owner_save(&db, form.id, draft, form.base_version).map_err(err)?.map_err(refused)?;
    owner_changed(&app, &db, "edit", &note);
    Ok(note)
}

/// Убрать заметку из памяти. История версий остаётся в базе.
#[tauri::command(async)]
pub(crate) fn agent_memory_delete(id: i64, app: AppHandle, state: State<'_, AppState>, service: State<'_, Arc<AgentService>>) -> CmdResult<()> {
    let db = service.db(&state)?;
    let note = memory::owner_delete(&db, id).map_err(err)?.map_err(refused)?;
    owner_changed(&app, &db, "delete", &note);
    Ok(())
}

/// Вернуть прежнюю версию заметки: её текст становится новой версией.
#[tauri::command(async)]
pub(crate) fn agent_memory_restore(id: i64, version: i64, app: AppHandle, state: State<'_, AppState>, service: State<'_, Arc<AgentService>>) -> CmdResult<Note> {
    let db = service.db(&state)?;
    let note = memory::owner_restore(&db, id, version).map_err(err)?.map_err(refused)?;
    owner_changed(&app, &db, "restore", &note);
    Ok(note)
}

/// Отменить запись агента (строка «Запомнил» в ленте): заметка возвращается к тому, что было до
/// неё. Работает, пока версия записи — последняя.
#[tauri::command(async)]
pub(crate) fn agent_memory_undo(id: i64, version: i64, app: AppHandle, state: State<'_, AppState>, service: State<'_, Arc<AgentService>>) -> CmdResult<()> {
    let db = service.db(&state)?;
    let note = memory::undo(&db, id, version).map_err(err)?.map_err(|refusal| match refusal {
        Refusal::Conflict(_) => "Заметку с тех пор изменили: отменить эту запись уже нельзя. Прежние версии — в разделе «Память»".to_string(),
        other => refused(other),
    })?;
    owner_changed(&app, &db, "undo", &note);
    Ok(())
}

/// Папка для выгрузки или загрузки: названная или выбранная в системном диалоге. `None` — отмена.
async fn memory_dir(dir: Option<String>, title: &str, app: &AppHandle, state: &AppState) -> Option<std::path::PathBuf> {
    if let Some(dir) = dir.map(|d| d.trim().to_string()).filter(|d| !d.is_empty()) {
        return Some(dir.into());
    }
    let mut dialog = rfd::AsyncFileDialog::new().set_title(title);
    if let Some(last) = state.store.get_state(state.account, MEMORY_DIR_KEY).ok().flatten().filter(|d| std::path::Path::new(d).is_dir()) {
        dialog = dialog.set_directory(last);
    }
    if let Some(window) = app.webview_windows().into_iter().find(|(label, _)| label.starts_with(WINDOW_PREFIX)).map(|(_, w)| w) {
        dialog = dialog.set_parent(&window);
    }
    Some(dialog.pick_folder().await?.path().to_path_buf())
}

/// Итог выгрузки памяти в файлы.
#[derive(Debug, Serialize)]
pub(crate) struct MemoryExportDto {
    dir: String,
    files: usize,
}

/// Выгрузить память в папку файлами `.md`, по одному на заметку. Без `dir` папку выбирает
/// владелец; отмена выбора — `None`.
#[tauri::command]
pub(crate) async fn agent_memory_export(dir: Option<String>, app: AppHandle, state: State<'_, AppState>, service: State<'_, Arc<AgentService>>) -> CmdResult<Option<MemoryExportDto>> {
    let Some(dir) = memory_dir(dir, "Папка для заметок памяти агента", &app, &state).await else { return Ok(None) };
    let db = service.db(&state)?;
    let target = dir.clone();
    let files = tauri::async_runtime::spawn_blocking(move || memory::export_to(&db, &target)).await.map_err(err)??;
    let _ = state.store.set_state(state.account, MEMORY_DIR_KEY, Some(&dir.display().to_string()));
    info!(files, "память агента выгружена в файлы");
    Ok(Some(MemoryExportDto { dir: dir.display().to_string(), files }))
}

/// Загрузить заметки из файлов `.md` папки: файл с названием существующей заметки становится её
/// новой версией. Без `dir` папку выбирает владелец; отмена выбора — `None`.
#[tauri::command]
pub(crate) async fn agent_memory_import(dir: Option<String>, app: AppHandle, state: State<'_, AppState>, service: State<'_, Arc<AgentService>>) -> CmdResult<Option<Imported>> {
    let Some(dir) = memory_dir(dir, "Папка с заметками памяти агента", &app, &state).await else { return Ok(None) };
    let db = service.db(&state)?;
    let (source, base) = (dir.clone(), db.clone());
    let done = tauri::async_runtime::spawn_blocking(move || memory::import_from(&base, &source)).await.map_err(err)??;
    let _ = state.store.set_state(state.account, MEMORY_DIR_KEY, Some(&dir.display().to_string()));
    if let Err(e) = db.journal_add(None, "memory_owner", &json!({ "op": "import", "created": done.created, "updated": done.updated, "same": done.same, "skipped": done.skipped.len() })) {
        warn!(error = %e, "журнал агента: загрузка памяти не записана");
    }
    info!(created = done.created, updated = done.updated, same = done.same, skipped = done.skipped.len(), "память агента загружена из файлов");
    memory_changed(&app);
    Ok(Some(done))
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
            crate::child_windows::message_window(conversation, title, None, app, state).await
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
        AgentSettingsDto { enabled, drafts: false, profile: profile.map(str::to_string), effort: None, executors: 1, executor_profile: None, web_search: false, web_search_url: None }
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
        // Пока ничего не задано, агент выключен, писем не готовит и в сети не ищет.
        assert_eq!(settings_from(stored(&[])), AgentSettingsDto { enabled: false, drafts: false, profile: None, effort: None, executors: 1, executor_profile: None, web_search: false, web_search_url: None });
        let on = settings_from(stored(&[("agent.enabled", "1"), ("agent.drafts", "1"), ("agent.profile", " p1 "), ("agent.effort", "xhigh"), ("agent.executors", "3"), ("agent.executor_profile", "p2"), ("agent.web_search", "1"), ("agent.web_search_url", " http://192.168.0.10:4000/v1/search ")]));
        assert_eq!(on, AgentSettingsDto { enabled: true, drafts: true, profile: Some("p1".into()), effort: Some("xhigh".into()), executors: 3, executor_profile: Some("p2".into()), web_search: true, web_search_url: Some("http://192.168.0.10:4000/v1/search".into()) });
        // Мусор в глубине рассуждений — как не задано; «0» — выключено.
        let odd = settings_from(stored(&[("agent.enabled", "0"), ("agent.effort", "огромная"), ("agent.profile", ""), ("agent.executors", "много")]));
        assert_eq!(odd, AgentSettingsDto { enabled: false, drafts: false, profile: None, effort: None, executors: 1, executor_profile: None, web_search: false, web_search_url: None });
        // Исполнителей — от нуля (агент обходится без них) до четырёх.
        assert_eq!(settings_from(stored(&[("agent.executors", "0")])).executors, 0);
        assert_eq!(settings_from(stored(&[("agent.executors", "12")])).executors, 4);
    }

    #[test]
    fn executor_model_is_its_own_only_when_assigned_and_allowed() {
        let with = |executors: usize, executor: Option<&str>| AgentSettingsDto { executors, executor_profile: executor.map(str::to_string), ..agent(true, Some("own")) };
        let any = ai(true, PrivacyMode::Any);
        assert_eq!(executor_of(&any, &with(1, None)).expect("не назначена"), None);
        assert_eq!(executor_of(&any, &with(1, Some("cloud"))).expect("назначена").map(|p| p.id), Some("cloud".to_string()));
        // То же подключение, что у агента, удалённое подключение, исполнители выключены — модель агента.
        assert_eq!(executor_of(&any, &with(1, Some("own"))).expect("та же"), None);
        assert_eq!(executor_of(&any, &with(1, Some("gone"))).expect("удалена"), None);
        assert_eq!(executor_of(&any, &with(0, Some("cloud"))).expect("выключены"), None);
        // «Только свои серверы»: облачный исполнитель — отказ, а не тихая замена.
        assert!(executor_of(&ai(true, PrivacyMode::OwnOnly), &with(1, Some("cloud"))).unwrap_err().starts_with("Модель исполнителя — облачная"));
    }

    #[test]
    fn patch_tells_null_from_absent() {
        let p: AgentSettingsPatch = serde_json::from_value(json!({ "enabled": true, "profile": null })).expect("изменение");
        assert_eq!((p.enabled, p.drafts, p.profile, p.effort), (Some(true), None, Some(None), None));
        assert_eq!((p.executors, p.executor_profile), (None, None));
        let p: AgentSettingsPatch = serde_json::from_value(json!({ "executors": 2, "executor_profile": null })).expect("изменение");
        assert_eq!((p.executors, p.executor_profile), (Some(2), Some(None)));
        let p: AgentSettingsPatch = serde_json::from_value(json!({ "effort": "high", "profile": "p1" })).expect("изменение");
        assert_eq!((p.profile, p.effort), (Some(Some("p1".into())), Some(Some("high".into()))));
        assert_eq!((p.web_search, p.web_search_url), (None, None));
        let p: AgentSettingsPatch = serde_json::from_value(json!({ "web_search": true, "web_search_url": null })).expect("изменение");
        assert_eq!((p.web_search, p.web_search_url), (Some(true), Some(None)));
    }

    #[test]
    fn web_search_goes_to_the_own_server_unless_told_otherwise() {
        let own = profile("own", "http://192.168.0.10:4000/src/tag/v1");
        // Без адреса — поиск того же сервера, и ключ подключения ему положен.
        assert_eq!(search_target(&own, None).map(|(u, key)| (u.to_string(), key)), Ok(("http://192.168.0.10:4000/v1/search".to_string(), true)));
        assert_eq!(search_target(&own, Some("  ")).map(|(u, _)| u.to_string()), Ok("http://192.168.0.10:4000/v1/search".to_string()));
        // Заданный адрес на другом сервере: ключ подключения туда не уходит.
        assert_eq!(search_target(&own, Some("http://192.168.0.20:8888/v1/search")).map(|(u, key)| (u.to_string(), key)), Ok(("http://192.168.0.20:8888/v1/search".to_string(), false)));
        // У облачной модели своего поиска нет, а непонятный адрес — отказ.
        assert!(search_target(&profile("cloud", "https://api.openai.com/v1"), None).unwrap_err().starts_with("У облачной модели своего поиска в сети нет"));
        assert!(search_target(&own, Some("поиск")).unwrap_err().starts_with("Адрес поиска должен быть вида"));
        assert!(search_target(&own, Some("file:///c:/search")).is_err());
    }

    #[test]
    fn events_for_the_window_carry_no_mail() {
        // Шаги и письма окно читает из базы агента: событие только говорит, что лента изменилась.
        let step = happened(Event::Step { step: 1, call_id: "c1".into(), tool: "search_mail".into(), label: "Ищу письма: счёт".into() });
        assert_eq!(step, Some(Happened::Changed));
        assert_eq!(serde_json::to_value(AgentEvent { conversation: 3, happened: Happened::Changed }).expect("JSON"), json!({ "conversation": 3, "type": "changed" }));
        let end = AgentEvent { conversation: 3, happened: Happened::TurnEnd { end: "answer", error: None } };
        assert_eq!(serde_json::to_value(end).expect("JSON"), json!({ "conversation": 3, "type": "turn_end", "end": "answer", "error": null }));
        assert_eq!(happened(Event::Text("Счёт".into())), Some(Happened::Text { text: "Счёт".into() }));
        // Исполнитель: его шаги — «лента изменилась», а текст его итога до окна не идёт вовсе.
        let nested = |event: Event| happened(Event::Child { call_id: "c1".into(), event: Box::new(event) });
        assert_eq!(nested(Event::Step { step: 1, call_id: "x1".into(), tool: "get_message".into(), label: "Читаю письмо".into() }), Some(Happened::Changed));
        assert_eq!(nested(Event::Text("Сумма договора…".into())), None);
        assert_eq!(nested(Event::Guard("Вызов create_draft отклонён: unknown_tool".into())), Some(Happened::Guard { text: "Исполнитель: Вызов create_draft отклонён: unknown_tool".into() }));
        // Запись в память — тоже «лента изменилась»: строку «Запомнил» окно читает из базы.
        let change = aiowa_agent::MemoryChange { note_id: 1, name: "Правила".into(), version: 2, previous: Some(1), op: "append".into(), kind: NoteKind::Owner, source: json!({ "kind": "owner" }) };
        assert_eq!(happened(Event::Memory(change)), Some(Happened::Changed));
        // Напоминание — так же: строку «Поставил напоминание» окно читает из базы.
        let set = aiowa_agent::ScheduleChange { schedule_id: 1, op: "create".into(), task: "Сводка".into(), when: "по будням в 08:30".into(), next_ms: Some(1) };
        assert_eq!(happened(Event::Schedule(set)), Some(Happened::Changed));
    }

    #[test]
    fn refusal_for_the_owner_is_a_sentence() {
        assert_eq!(refused(Refusal::Invalid("текст заметки пуст".into())), "Текст заметки пуст");
        assert_eq!(refused(Refusal::NameTaken("Правила".into())), "Заметка с названием «Правила» уже есть");
        // Форма окна: вид заметки приходит словом, номера и версии может не быть.
        let form: NoteForm = serde_json::from_value(json!({ "id": null, "name": "Правила", "body": "Сводки — таблицей.", "kind": "mail", "base_version": null })).expect("форма");
        assert_eq!((form.id, form.kind, form.description.as_str(), form.base_version), (None, NoteKind::Mail, "", None));
    }

    #[test]
    fn title_is_the_first_line_of_the_request() {
        assert_eq!(one_line("\n  Найди   счёт\nи ответь", 80), "Найди счёт");
        assert_eq!(one_line(&"я".repeat(200), 80).chars().count(), 80);
        assert_eq!(one_line("   ", 80), "");
    }
}
