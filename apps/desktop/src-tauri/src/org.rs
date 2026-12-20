//! Раздел «Люди» → «Организация»: люди адресного списка сервера с фото.
//!
//! Пока окно открыто, фоновая очередь сама загружает с сервера перечень адресных списков, людей
//! выбранного списка (имя, должность, компания, офис, телефоны) и их фото в самом большом
//! размере, какой отдаёт сервер. Всё ложится в свою базу `org.db` рядом с почтовой и в папку
//! `org`: фото файлами и `catalog.json` — каталог «ФИО, должность, фото» для других программ.
//! Вкладка читает только базу: сервер по щелчкам в ней не спрашивается.
//!
//! Очередь идёт шагами (`aiowa_sync::org`): шаг, пауза втрое дольше шага, следующий — из-за
//! бюджета нагрузки на сервере, общего на все программы пользователя. Работает в сессии окна и
//! сама на сервер не входит: нет сессии или идёт синхронизация — ждёт. Раз в неделю проходит
//! список снова: приходят и уходят люди, добавляются фото. Отказ по бюджету — молчит не меньше
//! получаса.
//!
//! Люди — персональные данные: в журнал идут только счётчики.

use crate::directory::photo_data_url;
use crate::sync::SyncState;
use crate::{err, now_ms, AppState, CmdResult};
use aiowa_store::org::keys;
use aiowa_store::{OrgPerson, OrgStore, PhotoState};
use aiowa_sync::org::{choose_list, current_list, pause_after, OrgStep, OrgSync, ThumbFn, THUMB_SIDE};
use aiowa_sync::{attachment_lists_rest, SyncError};
use serde::Serialize;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Manager, State};
use tracing::{info, warn};

/// Событие окну: в базе раздела что-то изменилось (страница людей, порция фото, выбор списка).
pub(crate) const ORG_CHANGED: &str = "org-changed";

/// Пауза перед первым шагом: сначала окно запускается и синхронизируется.
const START_DELAY: Duration = Duration::from_secs(40);
/// Идёт синхронизация, сессии с сервером нет или первая синхронизация ещё не прошла.
const WAIT: Duration = Duration::from_secs(30);
/// После отказа соединения или базы.
const AFTER_ERROR: Duration = Duration::from_secs(5 * 60);
/// Делать нечего или загрузка выключена: как часто проверять, не пора ли пройти список снова.
const IDLE: Duration = Duration::from_secs(3600);
/// После шага без обращения к серверу (запись каталога).
const SHORT: Duration = Duration::from_millis(200);
/// Качество уменьшенной копии фото для списка.
const THUMB_QUALITY: u8 = 85;
/// Людей в одном ответе вкладке: больше в организации не бывает, а список рисуется целиком.
const PEOPLE_LIMIT: usize = 20_000;
/// Адресов в одном запросе уменьшенных копий.
const THUMBS_LIMIT: usize = 300;

/// Чем занята очередь (для строки состояния вкладки).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Activity {
    /// Очередь ещё не дошла до первого шага.
    #[default]
    Starting,
    /// Ждёт синхронизации почты или входа на сервер.
    Waiting,
    /// Идёт загрузка: списки, люди, фото.
    Working,
    /// Всё загружено.
    Idle,
    /// Сервер ограничил нагрузку: молчим до срока.
    Resting { until_ms: i64 },
    /// Сервер или база не ответили: повтор позже.
    Failed,
    /// Загрузка выключена пользователем.
    Off,
}

impl Activity {
    fn code(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Waiting => "waiting",
            Self::Working => "working",
            Self::Idle => "idle",
            Self::Resting { .. } => "resting",
            Self::Failed => "failed",
            Self::Off => "off",
        }
    }
}

/// Состояние раздела: открытая база и то, чем занята очередь.
#[derive(Default)]
pub(crate) struct OrgState {
    store: Mutex<Option<Arc<OrgStore>>>,
    activity: Mutex<Activity>,
    /// Будит очередь раньше срока: вкладку открыли, список выбрали, загрузку включили.
    wake: tokio::sync::Notify,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    // Внутри только открытая база и метка занятия: отравленный мьютекс не страшен.
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl OrgState {
    /// База раздела: открывается при первом обращении, файл — рядом с почтовой базой.
    fn store(&self, state: &AppState) -> CmdResult<Arc<OrgStore>> {
        let mut slot = lock(&self.store);
        if let Some(store) = slot.as_ref() {
            return Ok(store.clone());
        }
        let path = OrgStore::path_beside(state.store.path());
        let store = Arc::new(OrgStore::open(&path).map_err(|e| format!("Не удалось открыть базу раздела «Организация»: {e}"))?);
        *slot = Some(store.clone());
        Ok(store)
    }

    fn set_activity(&self, activity: Activity) {
        *lock(&self.activity) = activity;
    }

    fn activity(&self) -> Activity {
        *lock(&self.activity)
    }
}

fn enabled(store: &OrgStore) -> bool {
    !matches!(store.get_state(keys::ENABLED), Ok(Some(v)) if v == "0")
}

/// Уменьшение фото для списка средствами Windows; не получилось — у человека в списке инициалы.
fn thumb_fn() -> ThumbFn {
    Arc::new(|bytes: &[u8]| {
        let pictures = aiowa_ocr::Pictures::open(aiowa_ocr::SourceKind::Image, bytes).ok()?;
        pictures.jpeg(1, 96, THUMB_SIDE, THUMB_QUALITY).ok().map(|p| p.jpeg)
    })
}

fn changed(app: &AppHandle) {
    if let Err(e) = app.emit(ORG_CHANGED, ()) {
        warn!(error = %e, "не удалось отправить событие org-changed");
    }
}

/// Один шаг очереди; возвращает, сколько ждать до следующего.
async fn turn(app: &AppHandle, state: &AppState, sync: &SyncState, org: &OrgState) -> Duration {
    let store = match org.store(state) {
        Ok(store) => store,
        Err(e) => {
            warn!(error = %e, "организация: база раздела не открылась");
            org.set_activity(Activity::Failed);
            return AFTER_ERROR;
        }
    };
    if !enabled(&store) {
        org.set_activity(Activity::Off);
        return IDLE;
    }
    // Очередь работает на готовой сессии окна и после синхронизации почты: сама на сервер не
    // входит и прогону не мешает.
    let status = sync.status();
    if status.running || status.last_ok_ms.is_none() {
        org.set_activity(Activity::Waiting);
        return WAIT;
    }
    let Some(transport) = sync.current_transport() else {
        org.set_activity(Activity::Waiting);
        return WAIT;
    };
    let work = OrgSync::new(Arc::new(transport), store).with_thumbs(thumb_fn());
    let started = Instant::now();
    match work.step(now_ms()).await {
        Ok(OrgStep::Idle) => {
            org.set_activity(Activity::Idle);
            changed(app);
            IDLE
        }
        Ok(step) => {
            org.set_activity(Activity::Working);
            match &step {
                OrgStep::Lists { lists } => info!(lists, "организация: адресные списки получены"),
                OrgStep::People { loaded, total, finished: true, left, .. } => info!(people = loaded, ?total, left, "организация: список людей пройден"),
                OrgStep::Catalog { people, with_photo } => info!(people, with_photo, "организация: каталог записан"),
                _ => {}
            }
            changed(app);
            if step.used_server() {
                pause_after(started.elapsed()).max(work.load_pause())
            } else {
                SHORT
            }
        }
        Err(SyncError::Transport(e)) if e.over_budget().is_some() => {
            // Бюджет нагрузки учётной записи исчерпан — очередью или другой работой пользователя.
            // Сессия жива, повторять нечего: очередь надолго замолкает, положение сохранено.
            let rest = attachment_lists_rest(e.over_budget().unwrap_or_default());
            warn!(asked_s = e.over_budget().unwrap_or_default().as_secs(), rest_min = rest.as_secs() / 60, "организация: сервер ограничил нагрузку учётной записи, очередь отдыхает");
            org.set_activity(Activity::Resting { until_ms: now_ms() + rest.as_millis() as i64 });
            changed(app);
            rest
        }
        Err(SyncError::Transport(e)) => {
            // Мёртвая сессия сбрасывается: синхронизация войдёт заново, очередь подождёт.
            sync.invalidate_on(&e).await;
            warn!(kind = crate::directory::error_kind(&e), "организация: сервер недоступен, очередь ждёт");
            org.set_activity(Activity::Failed);
            changed(app);
            AFTER_ERROR
        }
        Err(e) => {
            warn!(error = %e, "организация: шаг не записан, очередь ждёт");
            org.set_activity(Activity::Failed);
            changed(app);
            AFTER_ERROR
        }
    }
}

/// Запустить очередь вместе с окном.
pub(crate) fn start(app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        let mut pause = START_DELAY;
        loop {
            // Ждём срока или толчка от вкладки (её открыли, выбрали список, включили загрузку).
            match app.try_state::<OrgState>() {
                Some(org) => {
                    tokio::select! {
                        _ = tokio::time::sleep(pause) => {}
                        _ = org.wake.notified() => {}
                    }
                }
                None => tokio::time::sleep(pause).await,
            }
            pause = match (app.try_state::<AppState>(), app.try_state::<Arc<SyncState>>(), app.try_state::<OrgState>()) {
                (Some(state), Some(sync), Some(org)) => turn(&app, &state, &sync, &org).await,
                _ => WAIT,
            };
        }
    });
}

#[derive(Debug, Serialize)]
pub(crate) struct OrgListDto {
    id: String,
    name: String,
    /// Группа сортировки сервера: 1000 — глобальный список, 1002 — все пользователи, 1010 — прочие.
    group: i64,
    /// Сколько записей в списке по словам сервера (известно после загрузки списка).
    total: Option<i64>,
    /// Сколько человек списка загружено.
    loaded: i64,
}

#[derive(Debug, Serialize)]
pub(crate) struct OrgStatusDto {
    enabled: bool,
    lists: Vec<OrgListDto>,
    /// Выбранный список.
    list_id: Option<String>,
    people: i64,
    with_photo: i64,
    no_photo: i64,
    /// Фото ещё не спрашивали.
    pending: i64,
    /// Сколько записей в выбранном списке по словам сервера.
    total: Option<i64>,
    /// Идёт проход по списку (люди ещё загружаются).
    listing: bool,
    /// Когда список последний раз пройден целиком.
    listed_at: Option<i64>,
    /// Чем занята очередь: starting, waiting, working, idle, resting, failed, off.
    activity: &'static str,
    /// До какого времени очередь молчит после отказа сервера по нагрузке.
    rest_until_ms: Option<i64>,
    /// Когда записан `catalog.json`.
    catalog_at: Option<i64>,
}

#[derive(Debug, Serialize)]
pub(crate) struct OrgPersonDto {
    email: String,
    name: Option<String>,
    kind: &'static str,
    title: Option<String>,
    department: Option<String>,
    company: Option<String>,
    office: Option<String>,
    business_phone: Option<String>,
    mobile_phone: Option<String>,
    /// `present` — фото есть, `absent` — у человека фото нет, `unknown` — ещё не спрашивали.
    photo: &'static str,
    photo_width: Option<i64>,
    photo_height: Option<i64>,
    has_thumb: bool,
}

impl From<OrgPerson> for OrgPersonDto {
    fn from(p: OrgPerson) -> Self {
        Self {
            email: p.email,
            name: p.name,
            kind: p.kind.key(),
            title: p.title,
            department: p.department,
            company: p.company,
            office: p.office,
            business_phone: p.business_phone,
            mobile_phone: p.mobile_phone,
            photo: match p.photo {
                PhotoState::Present => "present",
                PhotoState::Absent => "absent",
                PhotoState::Unknown => "unknown",
            },
            photo_width: p.photo_width,
            photo_height: p.photo_height,
            has_thumb: p.has_thumb,
        }
    }
}

#[derive(Debug, Serialize)]
pub(crate) struct OrgPeopleDto {
    /// Сколько человек списка подходит под запрос.
    total: i64,
    people: Vec<OrgPersonDto>,
}

fn status_of(store: &OrgStore, activity: Activity) -> CmdResult<OrgStatusDto> {
    let db = |e: aiowa_store::StoreError| format!("Ошибка базы раздела «Организация»: {e}");
    let lists = store.lists().map_err(db)?;
    let current = current_list(store).map_err(|e| format!("Ошибка базы раздела «Организация»: {e}"))?;
    let counts = match &current {
        Some(l) => store.counts(&l.id).map_err(db)?,
        None => Default::default(),
    };
    let on = enabled(store);
    Ok(OrgStatusDto {
        enabled: on,
        lists: lists.into_iter().map(|l| OrgListDto { id: l.id, name: l.name, group: l.priority, total: l.total, loaded: l.loaded }).collect(),
        list_id: current.as_ref().map(|l| l.id.clone()),
        people: counts.people,
        with_photo: counts.with_photo,
        no_photo: counts.no_photo,
        pending: counts.pending,
        total: current.as_ref().and_then(|l| l.total),
        listing: current.as_ref().is_some_and(|l| l.next_offset.is_some() || l.listed_at.is_none()),
        listed_at: current.as_ref().and_then(|l| l.listed_at),
        activity: if on { activity.code() } else { Activity::Off.code() },
        rest_until_ms: match activity {
            Activity::Resting { until_ms } => Some(until_ms),
            _ => None,
        },
        catalog_at: store.state_number(keys::CATALOG_AT).map_err(db)?,
    })
}

/// Состояние раздела: списки, выбранный список, счётчики, занятие очереди. Сервер не спрашивается.
/// Пока ничего не загружено, вызов будит очередь: вкладку открыли — ждать срока незачем.
#[tauri::command]
pub(crate) async fn org_status(state: State<'_, AppState>, org: State<'_, OrgState>) -> CmdResult<OrgStatusDto> {
    let store = org.store(&state)?;
    let activity = org.activity();
    let status = tauri::async_runtime::spawn_blocking(move || status_of(&store, activity)).await.map_err(err)??;
    if status.enabled && status.lists.is_empty() && activity == Activity::Starting {
        org.wake.notify_one();
    }
    Ok(status)
}

/// Люди выбранного списка в порядке сервера (по имени). `query` — слова поиска по имени,
/// должности, компании, офису и адресу; `with_photo` — только те, у кого есть фото.
#[tauri::command]
pub(crate) async fn org_people(query: String, with_photo: bool, state: State<'_, AppState>, org: State<'_, OrgState>) -> CmdResult<OrgPeopleDto> {
    let store = org.store(&state)?;
    tauri::async_runtime::spawn_blocking(move || {
        let db = |e: aiowa_store::StoreError| format!("Ошибка базы раздела «Организация»: {e}");
        let Some(list) = current_list(&store).map_err(|e| format!("Ошибка базы раздела «Организация»: {e}"))? else {
            return Ok(OrgPeopleDto { total: 0, people: Vec::new() });
        };
        let total = store.people_count(&list.id, &query, with_photo).map_err(db)?;
        let people = store.people(&list.id, &query, with_photo, 0, PEOPLE_LIMIT).map_err(db)?;
        Ok(OrgPeopleDto { total, people: people.into_iter().map(OrgPersonDto::from).collect() })
    })
    .await
    .map_err(err)?
}

/// Уменьшенные копии фото по адресам: адрес (в нижнем регистре) → `data:`-адрес. В ответе только
/// те, у кого копия есть. Длинный список окно шлёт частями.
#[tauri::command]
pub(crate) async fn org_thumbs(emails: Vec<String>, state: State<'_, AppState>, org: State<'_, OrgState>) -> CmdResult<HashMap<String, String>> {
    let store = org.store(&state)?;
    tauri::async_runtime::spawn_blocking(move || {
        let emails: Vec<String> = emails.into_iter().take(THUMBS_LIMIT).collect();
        let found = store.thumbs(&emails).map_err(|e| format!("Ошибка базы раздела «Организация»: {e}"))?;
        Ok(found.into_iter().map(|(k, b)| (k, photo_data_url(&b))).collect())
    })
    .await
    .map_err(err)?
}

/// Фото человека в полном размере, как отдал сервер: `data:`-адрес; `None` — фото нет, оно ещё
/// не загружено или файл пропал с диска.
#[tauri::command]
pub(crate) async fn org_photo(email: String, state: State<'_, AppState>, org: State<'_, OrgState>) -> CmdResult<Option<String>> {
    let store = org.store(&state)?;
    tauri::async_runtime::spawn_blocking(move || {
        let person = store.person(&email).map_err(|e| format!("Ошибка базы раздела «Организация»: {e}"))?;
        let Some(file) = person.filter(|p| p.photo == PhotoState::Present).and_then(|p| p.photo_file) else { return Ok(None) };
        // Имя из базы — только имя файла в папке фото.
        if std::path::Path::new(&file).file_name().is_none_or(|n| n != file.as_str()) {
            return Ok(None);
        }
        Ok(std::fs::read(store.photos_dir().join(&file)).ok().map(|bytes| photo_data_url(&bytes)))
    })
    .await
    .map_err(err)?
}

/// Включить или выключить фоновую загрузку. Загруженное остаётся на месте.
#[tauri::command]
pub(crate) async fn org_set_enabled(enabled: bool, app: AppHandle, state: State<'_, AppState>, org: State<'_, OrgState>) -> CmdResult<()> {
    let store = org.store(&state)?;
    tauri::async_runtime::spawn_blocking(move || store.set_state(keys::ENABLED, (!enabled).then_some("0"))).await.map_err(err)?.map_err(|e| format!("Ошибка базы раздела «Организация»: {e}"))?;
    info!(enabled, "организация: фоновая загрузка переключена");
    org.set_activity(if enabled { Activity::Starting } else { Activity::Off });
    org.wake.notify_one();
    changed(&app);
    Ok(())
}

/// Выбрать адресный список: дальше загружается и показывается он.
#[tauri::command]
pub(crate) async fn org_set_list(list_id: String, app: AppHandle, state: State<'_, AppState>, org: State<'_, OrgState>) -> CmdResult<()> {
    let store = org.store(&state)?;
    let found = tauri::async_runtime::spawn_blocking(move || choose_list(&store, &list_id)).await.map_err(err)?.map_err(|e| format!("Ошибка базы раздела «Организация»: {e}"))?;
    if !found {
        return Err("Такого списка на сервере больше нет".into());
    }
    info!("организация: выбран другой адресный список");
    org.wake.notify_one();
    changed(&app);
    Ok(())
}

/// Открыть в Проводнике папку каталога: фото и `catalog.json` (только её).
#[tauri::command]
pub(crate) async fn org_open_folder(state: State<'_, AppState>, org: State<'_, OrgState>) -> CmdResult<()> {
    let dir = org.store(&state)?.dir().to_path_buf();
    tauri::async_runtime::spawn_blocking(move || {
        std::fs::create_dir_all(&dir)?;
        open::that_detached(&dir)
    })
    .await
    .map_err(err)?
    .map_err(|e| {
        warn!(error = %e, "Проводник не открыл папку каталога");
        "Не удалось открыть папку каталога".to_string()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use aiowa_core::{DirectoryPerson, PersonKind};
    use aiowa_store::{ListPage, PhotoFile};

    fn store() -> OrgStore {
        let s = OrgStore::open_in_memory("org").unwrap();
        s.replace_lists(&[("gal".into(), "Глобальный список".into(), 1000), ("users".into(), "Все пользователи".into(), 1002)], 10).unwrap();
        s
    }

    #[test]
    fn status_reports_the_chosen_list_its_counts_and_the_activity() {
        let s = store();
        // Ничего не загружено: список выбран по умолчанию, проход ещё впереди.
        let st = status_of(&s, Activity::Starting).unwrap();
        assert_eq!((st.enabled, st.list_id.as_deref(), st.people, st.listing, st.activity), (true, Some("users"), 0, true, "starting"));
        assert_eq!(st.lists.iter().map(|l| (l.id.as_str(), l.group)).collect::<Vec<_>>(), [("gal", 1000), ("users", 1002)]);

        let pass = s.begin_pass("users").unwrap();
        let people: Vec<DirectoryPerson> = (1..=3).map(|i| DirectoryPerson { display_name: Some(format!("Человек {i}")), email: Some(format!("p{i}@northwind.example")), kind: PersonKind::Mailbox, ..Default::default() }).collect();
        s.store_page("users", pass, &ListPage { offset: 0, people: &people, entries: 3, total: Some(3) }, 100).unwrap();
        s.finish_pass("users", pass, 101).unwrap();
        s.set_photo(1, Some(&PhotoFile { file: "000001.jpg", width: 648, height: 648, bytes: 10, thumb: None }), 110).unwrap();
        s.set_photo(2, None, 111).unwrap();
        let st = status_of(&s, Activity::Resting { until_ms: 5_000 }).unwrap();
        assert_eq!((st.people, st.with_photo, st.no_photo, st.pending, st.total, st.listing, st.listed_at), (3, 1, 1, 1, Some(3), false, Some(101)));
        assert_eq!((st.activity, st.rest_until_ms), ("resting", Some(5_000)));

        // Выключено: что бы ни делала очередь до этого, вкладка видит «выключено».
        s.set_state(keys::ENABLED, Some("0")).unwrap();
        let st = status_of(&s, Activity::Working).unwrap();
        assert_eq!((st.enabled, st.activity, st.people), (false, "off", 3));
    }

    #[test]
    fn person_dto_names_the_photo_state() {
        let s = store();
        let pass = s.begin_pass("users").unwrap();
        let person = DirectoryPerson { display_name: Some("Соколов Пётр".into()), email: Some("Sokolov@northwind.example".into()), kind: PersonKind::Mailbox, title: Some("Директор".into()), ..Default::default() };
        s.store_page("users", pass, &ListPage { offset: 0, people: &[person], entries: 1, total: None }, 100).unwrap();
        let dto = OrgPersonDto::from(s.person("sokolov@northwind.example").unwrap().unwrap());
        assert_eq!((dto.email.as_str(), dto.kind, dto.photo, dto.has_thumb), ("sokolov@northwind.example", "mailbox", "unknown", false));
        s.set_photo(1, Some(&PhotoFile { file: "000001.jpg", width: 360, height: 360, bytes: 10, thumb: Some(&[1]) }), 110).unwrap();
        let dto = OrgPersonDto::from(s.person("sokolov@northwind.example").unwrap().unwrap());
        assert_eq!((dto.photo, dto.photo_width, dto.has_thumb), ("present", Some(360), true));
    }
}
