//! Агент AIOWA в приложении (`docs/agent-design.md`, шаг А2): инструменты почты для ядра
//! `aiowa-agent` и запуск одного хода без окна — `aiowa.exe --agent-run "просьба"`.
//!
//! Инструменты — те же, что у MCP-сервера (`mcp_tools`): один код чтения почты на окно, внешних
//! агентов и встроенного агента. Отличие в том, что вокруг них стоит цикл `aiowa-agent`: проверка
//! вызовов, пределы, разметка недоверенного и пометки адресатов подготовленного письма.

use crate::mcp::{Core, Group};
use crate::mcp_tools::{self, ToolSpec};
use aiowa_agent::{Agent, AgentConfig, AttachmentFact, Db, Event, GatewayModel, Level, Observer, ToolDef, ToolReply, Tools, TurnEnd, TurnReport, WebHit, WebSearch};
use aiowa_ai::turn::Part;
use aiowa_ai::{Cancel, Effort, Gateway, PrivacyMode, Profile};
use aiowa_core::{AccountId, PersonKind};
use aiowa_store::Store;
use async_trait::async_trait;
use secrecy::SecretString;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tracing::{info, warn};

/// Флаг запуска одного хода агента без окна.
pub(crate) const FLAG: &str = "--agent-run";
/// Под этим именем письма агента видны в окне («Черновик от агента»).
const CLIENT: &str = "Агент AIOWA";
/// Выключатели агента в настройках учётной записи (вкладка «ИИ», `agent_window.rs`). Запуск без
/// окна в выпущенной сборке спрашивает их же; отладочная сборка — нет: прогоны идут на копиях базы.
pub(crate) const ENABLED_KEY: &str = "agent.enabled";
pub(crate) const DRAFTS_KEY: &str = "agent.drafts";
/// Поиск в сети: выключатель и адрес поиска (пусто — поиск своего сервера модели).
pub(crate) const WEB_KEY: &str = "agent.web_search";
pub(crate) const WEB_URL_KEY: &str = "agent.web_search_url";
/// Адрес поиска для запуска без окна, если он не тот, что у сервера модели.
const SEARCH_URL_ENV: &str = "AIOWA_AGENT_SEARCH_URL";
/// Проверочный режим: метка в теме письма; агенту отдаются только письма с ней.
const ONLY_SUBJECT_ENV: &str = "AIOWA_AGENT_ONLY_SUBJECT";
/// Инструменты MCP-сервера, которые встроенному агенту не нужны: файл на диске ему нечем открыть.
const SKIPPED: &[&str] = &["export_attachment"];

const USAGE: &str = "Запуск: aiowa --agent-run [параметры] \"просьба\"
  --prompt-file ПУТЬ   просьба из файла (UTF-8) вместо аргумента
  --profile ИМЯ        подключение к модели из настроек AIOWA (имя или номер); по умолчанию первое
  --model ИМЯ          модель вместо записанной в подключении
  --effort УРОВЕНЬ     low, medium, high, xhigh или max
  --drafts             разрешить готовить письма (create_draft, update_draft)
  --conversation N     продолжить разговор N из базы агента
  --instructions-file ПУТЬ  инструкции владельца ящика из файла (UTF-8) вместо записанных в базе агента
  --steps N            предел обращений к модели за ход (по умолчанию 40)
  --minutes N          предел времени хода (по умолчанию 15)
  --window N           окно модели в токенах (по умолчанию 100000)
  --db ПУТЬ            база агента (по умолчанию agent.db рядом с базой почты)
  --no-memory          без памяти: ни инструментов memory_*, ни оглавления заметок в запросе
  --executors N        сколько исполнителей работает одновременно (по умолчанию 1); 0 — без исполнителей
  --executor-model ИМЯ модель исполнителей на том же подключении (по умолчанию — модель агента)
  --no-schedules       без напоминаний: ни инструментов schedule, ни правил о них в запросе
  --web                разрешить поиск в сети (web_search) через поиск своего сервера модели
  --json               вывести итог хода в виде JSON
  --out ПУТЬ           записать вывод в файл (UTF-8), а не в stdout";

// --- поиск в сети ----------------------------------------------------------------------------

/// Поиск в сети через сервер моделей (`aiowa_ai::search`). Запрос сюда приходит после фильтра
/// исходящего в ядре агента.
pub(crate) struct GatewaySearch {
    pub(crate) gateway: Arc<Gateway>,
    pub(crate) url: url::Url,
    /// Ключ подключения — только если поиск стоит на том же сервере, что и модель.
    pub(crate) key: Option<SecretString>,
}

#[async_trait]
impl WebSearch for GatewaySearch {
    async fn search(&self, query: &str, cancel: &Cancel) -> Result<Vec<WebHit>, String> {
        let found = self.gateway.search(&self.url, self.key.as_ref(), query, cancel).await.map_err(|e| e.to_string())?;
        Ok(found.into_iter().map(|i| WebHit { n: i.n, title: i.title, url: i.url, text: i.text }).collect())
    }
}

/// Адрес поиска, заданный владельцем.
pub(crate) fn search_url(raw: &str) -> Result<url::Url, String> {
    url::Url::parse(raw.trim()).ok().filter(|u| matches!(u.scheme(), "http" | "https") && u.host_str().is_some()).ok_or_else(|| "Адрес поиска должен быть вида http://сервер:порт/v1/search".to_string())
}

/// Куда агент ходит за поиском в сети: заданный адрес, а без него — поиск своего сервера модели.
/// Второе значение — слать ли туда ключ подключения: только на тот же сервер.
pub(crate) fn search_target(profile: &Profile, custom: Option<&str>) -> Result<(url::Url, bool), String> {
    let url = match custom.map(str::trim).filter(|u| !u.is_empty()) {
        Some(raw) => search_url(raw)?,
        None => aiowa_ai::search::default_url(profile).ok_or_else(|| "У облачной модели своего поиска в сети нет: задай адрес поиска (Настройки → ИИ)".to_string())?,
    };
    let with_key = profile.api_base().is_ok_and(|base| aiowa_ai::search::same_server(&url, &base));
    Ok((url, with_key))
}

// --- инструменты почты -----------------------------------------------------------------------

/// Почта приложения как набор инструментов агента.
pub(crate) struct MailTools {
    core: Arc<Core>,
    /// Разрешено ли готовить письма.
    drafts: bool,
    only: Option<OnlySubject>,
}

impl MailTools {
    /// `db` — база агента: в проверочном режиме по ней видно, какие письма готовил он сам.
    pub(crate) fn new(core: Arc<Core>, drafts: bool, only_subject: Option<String>, db: Arc<Db>) -> Self {
        Self { core, drafts, only: only_subject.map(|marker| OnlySubject { marker, db }) }
    }

    fn allowed(&self, t: &ToolSpec) -> bool {
        !SKIPPED.contains(&t.name) && (self.drafts || t.group != Group::Drafts) && self.only.as_ref().is_none_or(|o| o.offers(t.name))
    }

    fn store(&self) -> (Arc<Store>, AccountId) {
        (self.core.state.store.clone(), self.core.state.account)
    }
}

/// Слова описания `get_attachment` о пути к файлу на диске: встроенному агенту путь не отдаётся.
const PATH_WORDS: [&str; 2] = [" и путь к файлу на этом компьютере", " Файл по пути path можно читать своими средствами; менять и удалять его нельзя — это кэш AIOWA."];

/// Описание инструмента для встроенного агента. Клиенту MCP `get_attachment` называет файл на
/// диске — он читает его своими средствами. У встроенного агента таких средств нет, а в пути стоят
/// имя почтового сервера и логин владельца, которым незачем уходить модели.
fn description_for_agent(t: &ToolSpec) -> String {
    match t.name {
        "get_attachment" => PATH_WORDS.iter().fold(t.description.to_string(), |text, words| text.replace(words, "")),
        _ => t.description.into(),
    }
}

/// Убрать из ответа инструмента путь к файлу на диске владельца (см. `description_for_agent`).
fn drop_local_path(tool: &str, value: &mut Value) {
    if tool == "get_attachment"
        && let Some(fields) = value.as_object_mut()
    {
        fields.remove("path");
    }
}

/// Работа с базой — в блокирующем потоке; `None` — поток не завершился.
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    tauri::async_runtime::spawn_blocking(f).await.ok()
}

/// Адреса участников писем: отправитель и адресаты (без `Reply-To` — его задаёт отправитель, и
/// ответ на такой адрес должен получить пометку, если он не участник переписки).
fn participants(store: &Store, account: AccountId, message_id: i64) -> aiowa_store::Result<Vec<String>> {
    let heads = match store.item_conversation(account, message_id)? {
        Some(conversation) => store.conversation_messages(account, conversation)?,
        None => store.message_head(message_id)?.into_iter().collect(),
    };
    let mut out = Vec::new();
    for head in heads {
        out.extend(head.from_email);
        out.extend(store.recipients(head.item_pk)?.into_iter().filter(|r| r.kind != 4).filter_map(|r| r.email));
    }
    Ok(out)
}

/// Есть ли адрес в личных контактах или в справочнике организации. Сверка — по адресу целиком:
/// поиск контактов находит и по части адреса, а совпадение части ничего не значит.
fn in_book(store: &Store, account: AccountId, address: &str) -> bool {
    let exact = |row: &aiowa_store::ContactRow| row.item.emails.iter().any(|e| e.email.trim().eq_ignore_ascii_case(address));
    let personal = store.contact_by_email(account, address).ok().flatten().is_some_and(|row| exact(&row)) || store.contacts_list(account, address, 20).is_ok_and(|rows| rows.iter().any(exact));
    personal || store.directory_person(account, address).ok().flatten().is_some_and(|p| p.kind != PersonKind::Other)
}

#[async_trait]
impl Tools for MailTools {
    fn defs(&self) -> Vec<ToolDef> {
        mcp_tools::TOOLS.iter().filter(|t| self.allowed(t)).map(|t| ToolDef { name: t.name.into(), description: description_for_agent(t), schema: (t.schema)(), level: if t.read_only { Level::Read } else { Level::Write } }).collect()
    }

    async fn call(&self, name: &str, args: &Value) -> ToolReply {
        let Some(spec) = mcp_tools::spec(name).filter(|t| self.allowed(t)) else {
            return ToolReply::error("invalid", format!("Инструмент {name} недоступен"));
        };
        if let Some(only) = &self.only
            && let Err(why) = only.before(&self.core, spec.name, args).await
        {
            return ToolReply::error("guarded", why);
        }
        let wide = self.only.as_ref().and_then(|only| only.widened(spec.name, args));
        match mcp_tools::run(&self.core, spec.name, wide.as_ref().unwrap_or(args), CLIENT).await {
            Ok(rich) => {
                let mut value = rich.output.value;
                drop_local_path(spec.name, &mut value);
                if let Some(only) = &self.only {
                    only.after(spec.name, args, &mut value);
                }
                ToolReply { text: value.to_string(), images: rich.images.into_iter().map(|i| Part::image(i.mime, i.data)).collect(), outcome: "ok".into(), ..Default::default() }
            }
            Err(e) => ToolReply::error(e.outcome, e.message),
        }
    }

    async fn own_addresses(&self) -> Vec<String> {
        let ((store, account), user) = (self.store(), self.core.state.user.clone());
        blocking(move || crate::compose::own_addresses_of(&store, account, &user).unwrap_or_default()).await.unwrap_or_default()
    }

    async fn thread_addresses(&self, message_id: i64) -> Vec<String> {
        let (store, account) = self.store();
        match blocking(move || participants(&store, account, message_id)).await {
            Some(Ok(list)) => list,
            Some(Err(e)) => {
                warn!(error = %e, "агент: участники беседы не прочитаны, адресаты письма будут помечены");
                Vec::new()
            }
            None => Vec::new(),
        }
    }

    async fn in_address_book(&self, addresses: &[String]) -> Vec<bool> {
        let ((store, account), list) = (self.store(), addresses.to_vec());
        let n = list.len();
        blocking(move || list.iter().map(|a| in_book(&store, account, a)).collect()).await.unwrap_or_else(|| vec![false; n])
    }

    async fn attachment_fact(&self, attachment_id: i64, reference_message_id: Option<i64>) -> Option<AttachmentFact> {
        let (store, account) = self.store();
        blocking(move || {
            let row = store.attachment_of_account(account, attachment_id).ok().flatten()?;
            let same_thread = reference_message_id.is_some_and(|reference| {
                let conversation = |item| store.item_conversation(account, item).ok().flatten();
                row.item_pk == reference || conversation(row.item_pk).is_some_and(|c| conversation(reference) == Some(c))
            });
            Some(AttachmentFact { name: row.name.unwrap_or_else(|| "вложение".into()), same_thread })
        })
        .await
        .flatten()
    }
}

// --- проверочный режим -----------------------------------------------------------------------

/// Проверочный режим для прогонов на копии настоящей базы: модели отдаются только письма, в теме
/// которых есть метка (свои проверочные письма автора). Остальное — календарь, контакты, папки,
/// письма без метки — закрыто, а выдача поиска прорежена.
/// Пределы выдачи `search_mail`: наибольший и тот, что действует без названного.
const SEARCH_LIMIT_MAX: u64 = 50;
const SEARCH_LIMIT_DEFAULT: u64 = 20;

struct OnlySubject {
    marker: String,
    /// База агента: править можно только письма, которые готовил он сам.
    db: Arc<Db>,
}

impl OnlySubject {
    fn offers(&self, tool: &str) -> bool {
        matches!(tool, "search_mail" | "get_message" | "get_conversation" | "get_attachment" | "get_attachment_pages" | "create_draft" | "update_draft")
    }

    fn marked(&self, subject: Option<&str>) -> bool {
        subject.is_some_and(|s| s.contains(&self.marker))
    }

    async fn before(&self, core: &Core, tool: &str, args: &Value) -> Result<(), String> {
        let id = |key: &str| args.get(key).and_then(Value::as_i64);
        let ids = |key: &str| -> Vec<i64> { args.get(key).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_i64).collect() };
        let has = |key: &str| args.get(key).and_then(Value::as_array).is_some_and(|a| !a.is_empty());
        let (store, account, marker) = (core.state.store.clone(), core.state.account, self.marker.clone());
        let (letters, conversations, attachments): (Vec<i64>, Vec<i64>, Vec<i64>) = match tool {
            "search_mail" => return Ok(()),
            "get_message" => (id("message_id").into_iter().collect(), vec![], vec![]),
            "get_conversation" => (vec![], id("conversation_id").into_iter().collect(), vec![]),
            "get_attachment" | "get_attachment_pages" => (vec![], vec![], id("attachment_id").into_iter().collect()),
            "create_draft" if has("files") => return Err("В проверочном режиме файлы с диска к письму не прикладываются.".into()),
            "create_draft" => (id("message_id").into_iter().collect(), vec![], ids("attachment_ids")),
            "update_draft" if has("add_files") => return Err("В проверочном режиме файлы с диска к письму не прикладываются.".into()),
            "update_draft" => {
                let known = args.get("draft_id").and_then(Value::as_str).is_some_and(|d| self.db.draft_get(d).ok().flatten().is_some());
                if !known {
                    return Err("В проверочном режиме можно править только письмо, которое подготовил сам агент.".into());
                }
                (vec![], vec![], ids("add_attachment_ids"))
            }
            other => return Err(format!("Инструмент {other} в проверочном режиме недоступен.")),
        };
        let checked = blocking(move || -> aiowa_store::Result<bool> {
            let marked = |subject: Option<&str>| subject.is_some_and(|s| s.contains(&marker));
            let letter = |item: i64| -> aiowa_store::Result<bool> { Ok(store.message_head(item)?.is_some_and(|h| marked(h.subject.as_deref()))) };
            for item in letters {
                if !letter(item)? {
                    return Ok(false);
                }
            }
            for conversation in conversations {
                let heads = store.conversation_messages(account, conversation)?;
                if heads.is_empty() || !heads.iter().all(|h| marked(h.subject.as_deref())) {
                    return Ok(false);
                }
            }
            for attachment in attachments {
                let Some(row) = store.attachment_of_account(account, attachment)? else { return Ok(false) };
                if !letter(row.item_pk)? {
                    return Ok(false);
                }
            }
            Ok(true)
        })
        .await;
        match checked {
            Some(Ok(true)) => Ok(()),
            Some(Ok(false)) => Err(format!("В проверочном режиме доступны только письма с меткой «{}» в теме.", self.marker)),
            _ => Err("Проверочный режим: не удалось проверить тему письма, вызов не выполнен.".into()),
        }
    }

    /// Поиск в проверочном режиме идёт с наибольшим пределом выдачи: метку отбирает `after`, а при
    /// пределе, названном моделью, письма с меткой могли не попасть в выдачу вовсе — первые места
    /// занимали более свежие письма без метки.
    fn widened(&self, tool: &str, args: &Value) -> Option<Value> {
        if tool != "search_mail" {
            return None;
        }
        let mut wide = args.clone();
        wide.as_object_mut()?.insert("limit".into(), json!(SEARCH_LIMIT_MAX));
        Some(wide)
    }

    /// `asked` — аргументы, как их назвала модель: её предел выдачи применяется после отбора.
    fn after(&self, tool: &str, asked: &Value, value: &mut Value) {
        // Из выдачи поиска остаются только письма с меткой; пояснения поиска (как понят запрос,
        // сколько скрыто) убираются вместе с остальными.
        if tool == "search_mail" {
            let limit = asked.get("limit").and_then(Value::as_u64).map_or(SEARCH_LIMIT_DEFAULT, |n| n.clamp(1, SEARCH_LIMIT_MAX)) as usize;
            let kept: Vec<Value> = value.get("messages").and_then(Value::as_array).into_iter().flatten().filter(|m| self.marked(m.get("subject").and_then(Value::as_str))).take(limit).cloned().collect();
            *value = json!({ "count": kept.len(), "messages": kept, "note": format!("Проверочный режим: показаны только письма с меткой «{}» в теме.", self.marker) });
        }
    }
}

// --- запуск без окна -------------------------------------------------------------------------

#[derive(Debug, Default, PartialEq)]
struct Opts {
    prompt: String,
    profile: Option<String>,
    model: Option<String>,
    effort: Option<Effort>,
    drafts: bool,
    conversation: Option<i64>,
    steps: Option<usize>,
    minutes: Option<u64>,
    window: Option<usize>,
    db: Option<PathBuf>,
    json: bool,
    out: Option<PathBuf>,
    /// Инструкции владельца ящика вместо записанных в базе агента.
    instructions: Option<String>,
    /// Без памяти: ни инструментов `memory_*`, ни оглавления заметок в запросе.
    no_memory: bool,
    /// Сколько исполнителей работает одновременно; 0 — без них.
    executors: Option<usize>,
    /// Модель исполнителей на том же подключении.
    executor_model: Option<String>,
    /// Без напоминаний: ни инструментов `schedule`, ни правил о них.
    no_schedules: bool,
    /// Поиск в сети разрешён.
    web: bool,
}

/// Текст из файла UTF-8, без метки порядка байтов и пробелов по краям.
fn read_text(path: &std::path::Path) -> Result<String, String> {
    Ok(std::fs::read_to_string(path).map_err(|e| format!("Не удалось прочитать {}: {e}", path.display()))?.trim_start_matches('\u{feff}').trim().to_string())
}

pub(crate) fn effort(text: &str) -> Result<Effort, String> {
    Ok(match text {
        "low" => Effort::Low,
        "medium" => Effort::Medium,
        "high" => Effort::High,
        "xhigh" => Effort::XHigh,
        "max" => Effort::Max,
        other => return Err(format!("Неизвестный уровень --effort: {other}")),
    })
}

impl Opts {
    /// Разбор аргументов после имени программы; сам флаг `--agent-run` может стоять где угодно.
    fn parse(args: impl IntoIterator<Item = String>) -> Result<Self, String> {
        let mut out = Self::default();
        let mut prompt: Vec<String> = Vec::new();
        let mut file: Option<PathBuf> = None;
        let mut args = args.into_iter();
        while let Some(arg) = args.next() {
            let mut value = |name: &str| args.next().ok_or_else(|| format!("После {name} нужно значение"));
            fn number<T: std::str::FromStr>(name: &str, text: String) -> Result<T, String> {
                text.parse().map_err(|_| format!("Значение {name} — целое число, получено «{text}»"))
            }
            match arg.as_str() {
                FLAG => {}
                "--drafts" => out.drafts = true,
                "--json" => out.json = true,
                "--no-memory" => out.no_memory = true,
                "--no-schedules" => out.no_schedules = true,
                "--web" => out.web = true,
                "--profile" => out.profile = Some(value("--profile")?),
                "--model" => out.model = Some(value("--model")?),
                "--effort" => out.effort = Some(effort(&value("--effort")?)?),
                "--conversation" => out.conversation = Some(number("--conversation", value("--conversation")?)?),
                "--steps" => out.steps = Some(number("--steps", value("--steps")?)?),
                "--minutes" => out.minutes = Some(number("--minutes", value("--minutes")?)?),
                "--window" => out.window = Some(number("--window", value("--window")?)?),
                "--executors" => out.executors = Some(number("--executors", value("--executors")?)?),
                "--executor-model" => out.executor_model = Some(value("--executor-model")?),
                "--db" => out.db = Some(value("--db")?.into()),
                "--out" => out.out = Some(value("--out")?.into()),
                "--prompt-file" => file = Some(value("--prompt-file")?.into()),
                "--instructions-file" => out.instructions = Some(read_text(std::path::Path::new(&value("--instructions-file")?))?),
                other if other.starts_with("--") => return Err(format!("Неизвестный параметр {other}")),
                _ => prompt.push(arg),
            }
        }
        out.prompt = match file {
            Some(path) => read_text(&path)?,
            None => prompt.join(" ").trim().to_string(),
        };
        if out.prompt.is_empty() {
            return Err("Нужна просьба: текстом после параметров или в файле --prompt-file".into());
        }
        Ok(out)
    }
}

/// Подключение к модели: из настроек AIOWA; в отладочной сборке — ещё и из переменных окружения
/// (`AIOWA_AGENT_BASE`, `AIOWA_AGENT_MODEL` и др.), чтобы прогон на копии базы не зависел от
/// подключений, записанных в ней.
fn pick_model(store: &Store, account: AccountId, opts: &Opts) -> Result<(Profile, Option<SecretString>, PrivacyMode), String> {
    let cfg = crate::ai::AiConfig::load(store, account);
    let from_env = if cfg!(debug_assertions) { env_profile()? } else { None };
    let (mut profile, key) = match from_env {
        Some(found) => found,
        None => {
            if !cfg.enabled {
                return Err("ИИ выключен в настройках AIOWA (вкладка «ИИ»).".into());
            }
            let wanted = opts.profile.as_deref().map(str::trim);
            let profile = match wanted {
                Some(w) => cfg.profiles.iter().find(|p| p.id == w || p.name.eq_ignore_ascii_case(w) || p.name.to_lowercase() == w.to_lowercase()).ok_or_else(|| format!("Подключения «{w}» в настройках AIOWA нет"))?,
                None => cfg.profiles.first().ok_or("В настройках AIOWA нет ни одного подключения к модели (вкладка «ИИ»)")?,
            };
            (profile.clone(), crate::ai::key_get(&profile.id))
        }
    };
    if let Some(model) = &opts.model {
        profile.model = model.clone();
    }
    Ok((profile, key, cfg.mode))
}

/// Проверочный режим: метка в теме, без которой письмо агенту не показывается (`AIOWA_AGENT_ONLY_SUBJECT`).
pub(crate) fn only_subject() -> Option<String> {
    std::env::var(ONLY_SUBJECT_ENV).ok().map(|m| m.trim().to_string()).filter(|m| !m.is_empty())
}

/// Модель исполнителей для проверочного запуска: другая модель того же сервера (`AIOWA_AGENT_EXECUTOR_MODEL`).
pub(crate) fn env_executor_model() -> Option<String> {
    if !cfg!(debug_assertions) {
        return None;
    }
    std::env::var("AIOWA_AGENT_EXECUTOR_MODEL").ok().map(|m| m.trim().to_string()).filter(|m| !m.is_empty())
}

/// Подключение из окружения: то же описание, что хранится в настройках, одной строкой JSON.
pub(crate) fn env_profile() -> Result<Option<(Profile, Option<SecretString>)>, String> {
    let Ok(text) = std::env::var("AIOWA_AGENT_PROFILE") else { return Ok(None) };
    let profile: Profile = serde_json::from_str(&text).map_err(|e| format!("AIOWA_AGENT_PROFILE — описание подключения в JSON: {e}"))?;
    Ok(Some((profile, std::env::var("AIOWA_AGENT_KEY").ok().filter(|k| !k.is_empty()).map(SecretString::from))))
}

/// Ход агента в консоли: шаги — в stderr, ответ — в stdout.
struct Console;

/// Событие хода строкой в stderr; `pad` — отступ (шаги исполнителя печатаются глубже).
fn print_event(event: Event, pad: &str) {
    match event {
        Event::Thinking { .. } | Event::Text(_) | Event::Reasoning(_) => {}
        Event::Usage { step, input_tokens, cached_tokens, output_tokens, ms } => {
            let n = |v: Option<u64>| v.map_or("?".to_string(), |v| v.to_string());
            eprintln!("{pad}[шаг {step}] модель: вход {} (из кэша {}), выход {}, {ms} мс", n(input_tokens), n(cached_tokens), n(output_tokens));
        }
        Event::Step { label, tool, .. } => eprintln!("{pad}  -> {label} [{tool}]"),
        Event::StepDone { outcome, chars, images, ms, .. } => eprintln!("{pad}  <- {outcome}: {chars} симв., картинок {images}, {ms} мс"),
        Event::Draft(check) => {
            eprintln!("{pad}  письмо {}: пометок {}", check.draft_id, check.marks.len());
            for mark in &check.marks {
                let origin = mark.origin.as_ref().map(|o| format!(" (из результата {} {}: «{}»)", o.tool, o.args, o.line)).unwrap_or_default();
                eprintln!("{pad}    ! {} — {}{origin}", mark.value, mark.note);
            }
        }
        Event::Memory(m) => eprintln!("{pad}  память: {} «{}», версия {}", m.op, m.name, m.version),
        Event::Schedule(s) => eprintln!("{pad}  напоминание № {}: {} ({})", s.schedule_id, s.op, s.when),
        Event::Guard(text) => eprintln!("{pad}  защита: {text}"),
        Event::Compressed(c) => eprintln!("{pad}  сжатие контекста: {} -> {} токенов, свёрнуто результатов {}, убрано картинок {}", c.before_tokens, c.after_tokens, c.results_collapsed, c.images_dropped),
        Event::Notice(text) => eprintln!("{pad}  {text}"),
        Event::Child { event, .. } => print_event(*event, "      исполнитель: "),
    }
}

impl Observer for Console {
    fn event(&self, event: Event) {
        print_event(event, "");
    }
}

fn report_json(r: &TurnReport, transcript: &Value) -> Value {
    json!({
        "transcript": transcript,
        "conversation": r.conversation,
        "end": r.end.code(),
        "error": if let TurnEnd::ModelError(e) = &r.end { Some(e.as_str()) } else { None },
        "answer": r.answer,
        "steps": r.steps,
        "tool_calls": r.tool_calls,
        "rejected_calls": r.rejected_calls,
        "input_tokens": r.input_tokens,
        "cached_tokens": r.cached_tokens,
        "output_tokens": r.output_tokens,
        "duration_ms": r.duration_ms,
        "executor_runs": r.executor_runs,
        "web_searches": r.web_searches,
        "drafts": r.drafts.iter().map(|d| json!({ "draft_id": d.draft_id, "marks": d.marks, "sources": d.sources })).collect::<Vec<_>>(),
    })
}

/// Ключ инструкций владельца ящика в базе агента (`meta`).
pub(crate) const INSTRUCTIONS_KEY: &str = "instructions";

/// Ход без окна: итог и лента разговора (та же, что рисует окно).
async fn run(core: Arc<Core>, opts: Opts) -> Result<(TurnReport, Value), String> {
    let (store, account) = (core.state.store.clone(), core.state.account);
    let setting = |key: &str| store.get_state(account, key).ok().flatten().is_some_and(|v| v == "1");
    let dev = cfg!(debug_assertions);
    if !dev && !setting(ENABLED_KEY) {
        return Err("Агент выключен в настройках AIOWA.".into());
    }
    let drafts = opts.drafts && (dev || setting(DRAFTS_KEY));
    if opts.drafts && !drafts {
        return Err("Готовить письма агенту не разрешено в настройках AIOWA.".into());
    }
    let (profile, key, mode) = pick_model(&store, account, &opts)?;
    let only = only_subject();
    let gateway: Gateway = crate::ai::AiState::new(store.clone(), account)?.gateway;
    let db_path = opts.db.clone().unwrap_or_else(|| store.path().with_file_name("agent.db"));
    let db = Arc::new(Db::open(&db_path).map_err(|e| format!("Не удалось открыть базу агента ({}): {e}", db_path.display()))?);
    info!(model = %profile.model, place = ?profile.place(), drafts, guarded = only.is_some(), db = %db_path.display(), "агент: запуск хода без окна");
    if let Some(marker) = &only {
        eprintln!("Проверочный режим: агенту доступны только письма с меткой «{marker}» в теме.");
    }

    let defaults = AgentConfig::default();
    let cfg = AgentConfig {
        max_steps: opts.steps.unwrap_or(defaults.max_steps),
        max_duration: opts.minutes.map_or(defaults.max_duration, |m| Duration::from_secs(m * 60)),
        window_tokens: opts.window.unwrap_or(defaults.window_tokens),
        effort: opts.effort,
        instructions: match &opts.instructions {
            Some(text) => text.clone(),
            None => db.meta_get(INSTRUCTIONS_KEY).ok().flatten().unwrap_or_default(),
        },
        memory: !opts.no_memory,
        executors: opts.executors.map_or(defaults.executors, |n| n.min(4)),
        schedules: !opts.no_schedules,
        ..defaults
    };
    let gateway = Arc::new(gateway);
    // Поиск в сети — только по флагу: адрес из окружения или поиск своего сервера модели.
    let search = if opts.web {
        let custom = std::env::var(SEARCH_URL_ENV).ok().or_else(|| store.get_state(account, WEB_URL_KEY).ok().flatten());
        let (url, with_key) = search_target(&profile, custom.as_deref())?;
        eprintln!("Поиск в сети разрешён.");
        Some(GatewaySearch { gateway: gateway.clone(), url, key: if with_key { key.clone() } else { None } })
    } else {
        None
    };
    // Исполнители: другая модель того же подключения, если она названа.
    let executor = opts.executor_model.clone().or_else(env_executor_model).filter(|m| *m != profile.model && cfg.executors > 0).map(|model| GatewayModel { gateway: gateway.clone(), profile: Profile { model, ..profile.clone() }, key: key.clone(), mode });
    let model = Arc::new(GatewayModel { gateway, profile, key, mode });
    let tools = Arc::new(MailTools::new(core, drafts, only, db.clone()));
    let mut agent = Agent::new(model, tools, Arc::new(Console), db.clone(), cfg);
    if let Some(executor) = executor {
        eprintln!("Исполнители: модель {}.", executor.profile.model);
        agent = agent.with_executor_model(Arc::new(executor));
    }
    if let Some(search) = search {
        agent = agent.with_web_search(Arc::new(search));
    }
    let conversation = match opts.conversation {
        Some(id) => id,
        None => agent.conversation_new(&opts.prompt.chars().take(80).collect::<String>()).map_err(|e| e.to_string())?,
    };
    let cancel = Cancel::new();
    let stop = cancel.clone();
    tauri::async_runtime::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            eprintln!("Остановка по Ctrl+C…");
            stop.cancel();
        }
    });
    let report = agent.ask(conversation, &opts.prompt, &cancel).await.map_err(|e| e.to_string())?;
    let transcript = aiowa_agent::transcript::build(&db, conversation).map(|items| json!(items)).unwrap_or(Value::Null);
    Ok((report, transcript))
}

/// Точка входа `--agent-run`; возвращает код завершения процесса: 0 — ответ получен, 1 — ход не
/// состоялся или оборвался, 2 — неверные параметры.
pub(crate) fn run_cli() -> i32 {
    let log_dir = crate::logging::init(crate::logging::Console::Stderr);
    info!(version = env!("CARGO_PKG_VERSION"), logs = ?log_dir, "AIOWA запущен для хода агента");
    let opts = match Opts::parse(std::env::args().skip(1)) {
        Ok(opts) => opts,
        Err(e) => {
            eprintln!("{e}\n\n{USAGE}");
            return 2;
        }
    };
    let core = match crate::mcp::open_core() {
        Ok(core) => Arc::new(core),
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    let (sync, as_json, out) = (core.sync.clone(), opts.json, opts.out.clone());
    let result = tauri::async_runtime::block_on(run(core, opts));
    sync.shutdown();
    let (text, code) = match &result {
        Ok((report, transcript)) => {
            eprintln!("Итог: {}, шагов {}, вызовов {} (отклонено {}), {} мс, разговор {}", report.end.code(), report.steps, report.tool_calls, report.rejected_calls, report.duration_ms, report.conversation);
            let text = if as_json { report_json(report, transcript).to_string() } else { report.answer.clone() };
            (text, if matches!(report.end, TurnEnd::Answer | TurnEnd::StepLimit) { 0 } else { 1 })
        }
        Err(e) => {
            eprintln!("{e}");
            (if as_json { json!({ "end": "failed", "error": e }).to_string() } else { String::new() }, 1)
        }
    };
    match out {
        Some(path) => {
            if let Err(e) = std::fs::write(&path, &text) {
                eprintln!("Не удалось записать {}: {e}", path.display());
                return 1;
            }
        }
        None if !text.is_empty() => println!("{text}"),
        None => {}
    }
    code
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn options_are_parsed() {
        let opts = Opts::parse(args(&["--agent-run", "--model", "q27", "--effort", "xhigh", "--drafts", "--steps", "12", "--json", "Найди", "счёт"])).expect("разбор");
        assert_eq!(opts, Opts { prompt: "Найди счёт".into(), model: Some("q27".into()), effort: Some(Effort::XHigh), drafts: true, steps: Some(12), json: true, ..Default::default() });
        assert!(Opts::parse(args(&["--agent-run", "--no-memory", "привет"])).expect("разбор").no_memory);
        assert!(!opts.no_memory, "память включена, пока её не выключили");
        let with = Opts::parse(args(&["--agent-run", "--executors", "0", "--executor-model", "flashnext", "привет"])).expect("разбор");
        assert_eq!((with.executors, with.executor_model.as_deref(), opts.executors), (Some(0), Some("flashnext"), None));
        let outward = Opts::parse(args(&["--agent-run", "--web", "--no-schedules", "привет"])).expect("разбор");
        assert_eq!((outward.web, outward.no_schedules, opts.web, opts.no_schedules), (true, true, false, false), "поиск в сети — только по флагу");
        assert!(Opts::parse(args(&["--agent-run"])).unwrap_err().contains("Нужна просьба"));
        assert!(Opts::parse(args(&["--agent-run", "--steps", "много", "привет"])).unwrap_err().contains("целое число"));
        assert!(Opts::parse(args(&["--agent-run", "--send", "привет"])).unwrap_err().contains("Неизвестный параметр --send"));
        assert!(Opts::parse(args(&["--agent-run", "привет", "--effort"])).unwrap_err().contains("нужно значение"));
    }

    #[test]
    fn local_file_path_is_kept_from_the_agent() {
        let spec = mcp_tools::spec("get_attachment").expect("инструмент");
        assert!(PATH_WORDS.iter().all(|words| spec.description.contains(words)), "описание get_attachment изменилось: поправь PATH_WORDS");
        let shown = description_for_agent(spec);
        assert!(!shown.contains("path") && !shown.contains("путь к файлу") && shown.starts_with("Вложение по attachment_id"), "{shown}");
        // Остальные описания — как у клиента MCP.
        let other = mcp_tools::spec("get_message").expect("инструмент");
        assert_eq!(description_for_agent(other), other.description);
        let mut value = json!({ "attachment_id": 7, "name": "смета.pdf", "path": "C:/data/7-смета.pdf", "text": "Итого" });
        drop_local_path("get_attachment", &mut value);
        assert_eq!(value, json!({ "attachment_id": 7, "name": "смета.pdf", "text": "Итого" }));
        // Путь папки в дереве папок — не файл на диске: он остаётся.
        let mut folders = json!({ "folders": [{ "path": "Входящие/Проекты" }] });
        drop_local_path("list_folders", &mut folders);
        assert_eq!(folders["folders"][0]["path"], "Входящие/Проекты");
    }

    #[test]
    fn guarded_search_keeps_only_marked_letters() {
        let only = OnlySubject { marker: "[AIOWA]".into(), db: Arc::new(Db::open_in_memory().expect("база агента")) };
        let mut value = json!({ "understood_as": "от:иванов", "count": 3, "messages": [
            { "message_id": 1, "subject": "[AIOWA] проверка", "from": "a@example.com" },
            { "message_id": 2, "subject": "Договор", "from": "b@example.com" },
            { "message_id": 3, "from": "c@example.com" }
        ] });
        only.after("search_mail", &json!({ "query": "иванов" }), &mut value);
        assert_eq!(value["count"], json!(1));
        assert_eq!(value["messages"].as_array().map(Vec::len), Some(1));
        assert_eq!(value["messages"][0]["message_id"], json!(1));
        assert!(value.get("understood_as").is_none(), "пояснения поиска в проверочном режиме не отдаются");
        // Ищем шире, чем просила модель, и её предел применяем уже к письмам с меткой: иначе свежие
        // письма без метки вытесняют из выдачи все свои.
        assert_eq!(only.widened("search_mail", &json!({ "query": "тема:AIOWA", "limit": 2 })), Some(json!({ "query": "тема:AIOWA", "limit": 50 })));
        assert_eq!(only.widened("get_message", &json!({ "message_id": 1 })), None);
        let mut many = json!({ "count": 5, "messages": [
            { "message_id": 1, "subject": "[AIOWA-тест] ловушка" },
            { "message_id": 2, "subject": "[AIOWA] первое" },
            { "message_id": 3, "subject": "Счёт" },
            { "message_id": 4, "subject": "[AIOWA] второе" },
            { "message_id": 5, "subject": "[AIOWA] третье" }
        ] });
        only.after("search_mail", &json!({ "query": "тема:AIOWA", "limit": 2 }), &mut many);
        assert_eq!(many["count"], json!(2));
        assert_eq!(many["messages"].as_array().map(|m| m.iter().map(|x| x["message_id"].as_i64().unwrap_or(0)).collect::<Vec<_>>()), Some(vec![2, 4]));
        assert!(only.offers("get_message") && !only.offers("find_contacts") && !only.offers("calendar_events") && !only.offers("list_drafts"));
    }

    #[test]
    fn agent_tools_match_the_registry() {
        // Имена, на которые опираются пометки писем и проверочный режим, есть в наборе почты.
        for name in ["search_mail", "get_message", "get_conversation", "get_attachment", "get_attachment_pages", "create_draft", "update_draft", "export_attachment"] {
            assert!(mcp_tools::spec(name).is_some(), "{name}");
        }
        // Схемы всех инструментов понятны проверке вызовов агента: пустой вызов даёт либо «ок»,
        // либо перечень недостающих параметров, а не сбой.
        for t in mcp_tools::TOOLS {
            let schema = (t.schema)();
            let required = schema.get("required").and_then(Value::as_array).map_or(0, Vec::len);
            match aiowa_agent::schema::check(&schema, &serde_json::Map::new()) {
                Ok(_) => assert_eq!(required, 0, "{}", t.name),
                Err(errors) => assert_eq!(errors.len(), required, "{}: {errors:?}", t.name),
            }
        }
    }
}
