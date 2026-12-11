//! Команды окна «по требованию»: тело письма с инлайновыми картинками, открытие и сохранение
//! вложений, внешние ссылки.
//!
//! Сеть — только через транспорт процесса (`SyncState::transport`): входов здесь нет, лимит
//! сессий на ящик мал. Каждый сетевой шаг ограничен таймаутом; ошибка мёртвой сессии сбрасывает
//! транспорт через `SyncState::invalidate_on`. Диск, диалог и ShellExecute выполняются в
//! блокирующем потоке. Тексты ошибок — фиксированные фразы для пользователя, без ответов сервера.

use crate::sync::SyncState;
use crate::{build_message, err, AppState, CmdResult, MessageDto, INLINE_IMAGE_MAX_BYTES};
use aiowa_store::{AttachmentRow, Store, FETCH_FAILED};
use aiowa_sync::{BodyFetchOutcome, Engine, SyncError, SyncOptions};
use aiowa_transport::TransportError;
use std::collections::HashMap;
use std::hash::Hash;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;
use tauri::{AppHandle, Manager, State};
use tracing::{info, warn};

/// Таймаут загрузки тела письма и каждой инлайновой картинки.
const BODY_TIMEOUT: Duration = Duration::from_secs(60);
/// Таймаут скачивания вложения по клику.
const ATTACHMENT_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// Лимит вложения, скачиваемого по клику (не меньше лимита синхронизации из настроек).
const ATTACHMENT_MAX_BYTES: u64 = 200 * 1024 * 1024;

/// Расширения, которые системное приложение не откроет, а выполнит (или откроет без защищённого
/// просмотра): исполняемые файлы, скрипты, установщики, ярлыки, образы дисков. Такие вложения
/// можно только сохранить — решение о запуске пользователь принимает сам, уже с меткой зоны.
const UNSAFE_EXTENSIONS: &[&str] = &[
    "exe", "com", "scr", "pif", "bat", "cmd", "ps1", "psm1", "psd1", "ps1xml", "js", "jse", "vbs", "vbe", "vb", "wsf", "wsh", "ws", "wsc", "hta", "msi", "msp", "mst", "lnk",
    "url", "reg", "cpl", "jar", "jnlp", "iso", "img", "vhd", "vhdx", "application", "appx", "appxbundle", "msix", "msixbundle", "appinstaller", "gadget", "inf",
    "scf", "sct", "shb", "shs", "chm", "diagcab", "py", "pyw", "dll", "sys", "drv", "ocx", "msc", "xbap", "settingcontent-ms", "library-ms", "searchconnector-ms",
    "website", "desktop",
];

/// Состояние команд по требованию: замки по письму и по вложению. Повторный вызов по тому же
/// ключу (двойной клик, второй эффект карточки) ждёт первый и видит готовый результат,
/// а не идёт в сеть ещё раз.
#[derive(Default)]
pub(crate) struct OnDemand {
    items: KeyedLocks,
    attachments: KeyedLocks,
}

/// Асинхронные замки по ключу; записи живут, пока замком кто-то пользуется. Ключ — число
/// (письмо, вложение, событие календаря) или кортеж (окно календаря).
pub(crate) struct KeyedLocks<K = i64>(Mutex<HashMap<K, Weak<tokio::sync::Mutex<()>>>>);

impl<K> Default for KeyedLocks<K> {
    fn default() -> Self {
        Self(Mutex::new(HashMap::new()))
    }
}

impl<K: Eq + Hash> KeyedLocks<K> {
    pub(crate) fn get(&self, key: K) -> Arc<tokio::sync::Mutex<()>> {
        let mut g = self.0.lock().unwrap_or_else(|p| p.into_inner());
        g.retain(|_, w| w.strong_count() > 0);
        if let Some(existing) = g.get(&key).and_then(Weak::upgrade) {
            return existing;
        }
        let fresh = Arc::new(tokio::sync::Mutex::new(()));
        g.insert(key, Arc::downgrade(&fresh));
        fresh
    }
}

/// Код отказа сервера «ключ изменений устарел»: у `ReferenceItemId` ответа и пересылки, у
/// `UpdateItem` без `AlwaysOverwrite`.
pub(crate) const STALE_OBJECT: &str = "ErrorStaleObject";

/// Отказ сервера из-за устаревшего ключа изменений.
pub(crate) fn is_stale_object(e: &TransportError) -> bool {
    matches!(e, TransportError::Server { code, .. } if code == STALE_OBJECT)
}

/// Текст ошибки транспорта для пользователя: фиксированные фразы. Ответ сервера (`Protocol::raw`
/// бывает HTML страницы) и подробности входа в окно не попадают, они остаются в журнале.
pub(crate) fn describe_transport(e: &TransportError) -> String {
    match e {
        TransportError::OverBudget { retry_after } => over_budget_text(*retry_after),
        // Тот же отказ сырым ответом — от транспорта, который его не разбирает.
        TransportError::Protocol { status: 500, .. } if e.over_budget().is_some() => over_budget_text(e.over_budget().unwrap_or_default()),
        TransportError::SessionExpired | TransportError::CsrfRejected => "Сессия истекла, повторите попытку".into(),
        TransportError::SessionLimit => "Сервер занят: исчерпан лимит сессий на ящик, повторите позже".into(),
        TransportError::AuthFailed(_) => "Вход отклонён сервером: проверьте пароль (настройки → «Сменить пароль…»)".into(),
        TransportError::Throttled { .. } => "Сервер занят, повторите позже".into(),
        TransportError::Network(_) => "Нет связи с сервером".into(),
        TransportError::Connect(_) => "Нет связи с сервером: соединение не установилось".into(),
        TransportError::Protocol { status: 0, .. } => "Сервер ответил неожиданно".into(),
        TransportError::Protocol { status, .. } => format!("Сервер ответил неожиданно (HTTP {status})"),
        TransportError::Server { code, .. } if code == STALE_OBJECT => "Письмо на сервере изменилось, повторите попытку".into(),
        TransportError::Server { code, .. } => format!("Сервер отказал: {code}"),
        TransportError::Cancelled => "Отменено".into(),
        TransportError::TooLarge { limit } => format!("Файл больше лимита {} МБ", limit / (1024 * 1024)),
    }
}

/// Отказ сервера по бюджету нагрузки словами — для окна и для агента: учётная запись
/// исчерпала отведённое ей время сервера, и до названного срока запросы к нему не уходят
/// (docs/attachment-lists.md, «Бюджет нагрузки на сервере»). Срок — по часам этого компьютера,
/// с округлением до минуты вверх: «через N минут» на экране устаревает, время — нет.
pub(crate) fn over_budget_text(retry_after: Duration) -> String {
    over_budget_text_at(&jiff::Zoned::now(), retry_after)
}

fn over_budget_text_at(now: &jiff::Zoned, retry_after: Duration) -> String {
    const BASE: &str = "Сервер ограничил нагрузку на учётную запись";
    let secs = i64::try_from(retry_after.as_secs()).unwrap_or(i64::MAX).saturating_add(59);
    match now.checked_add(jiff::SignedDuration::from_secs(secs)) {
        Ok(until) if !retry_after.is_zero() => format!("{BASE}: запросы приостановлены до {}", until.strftime("%H:%M")),
        _ => format!("{BASE}, повторите позже"),
    }
}

fn describe_sync(e: &SyncError) -> String {
    match e {
        SyncError::Transport(t) => describe_transport(t),
        SyncError::Cancelled => "Отменено".into(),
        SyncError::Store(s) => format!("Ошибка локальной базы: {s}"),
        other => other.to_string(),
    }
}

/// Ошибка сетевого шага: при мёртвой сессии сбрасывает транспорт процесса (следующее обращение
/// войдёт заново), возвращает текст для пользователя.
async fn fail(sync: &SyncState, e: SyncError) -> String {
    if let SyncError::Transport(t) = &e {
        sync.invalidate_on(t).await;
    }
    describe_sync(&e)
}

/// Движок на транспорте процесса. Если транспорт уже есть, сети здесь нет; иначе один вход под
/// замком `SyncState` (параллельные вызывающие ждут его, а не входят сами).
async fn engine_for(state: &AppState, sync: &SyncState) -> CmdResult<Engine> {
    let transport = sync.transport().await.map_err(|e| e.to_string())?;
    Ok(Engine::new(Arc::new(transport), state.store.clone(), state.account, Arc::new(AtomicBool::new(false))))
}

pub(crate) fn timed_out(limit: Duration) -> String {
    if limit.as_secs() >= 120 { format!("Сервер не ответил за {} мин, повторите попытку", limit.as_secs() / 60) } else { format!("Сервер не ответил за {} с, повторите попытку", limit.as_secs()) }
}

/// Инлайновые картинки письма, которых нет в кэше: есть Content-ID, тип `image/*` или
/// неизвестен, файла на диске нет, размер в лимите, прошлая попытка не кончилась отказом сервера.
fn pending_inline(store: &Store, item_pk: i64) -> CmdResult<Vec<AttachmentRow>> {
    let rows = store.attachments_of_item(item_pk).map_err(err)?;
    Ok(rows
        .into_iter()
        .filter(|a| {
            a.is_inline
                && a.content_id.is_some()
                && (a.content_type.is_none() || a.is_image())
                && a.text_state != FETCH_FAILED
                && !a.size.is_some_and(|s| s as u64 > INLINE_IMAGE_MAX_BYTES)
                && !a.local_path.as_deref().is_some_and(Path::is_file)
        })
        .collect())
}

/// Расширение имени вложения (как оно ляжет на диск) в нижнем регистре.
fn extension_of(name: &str) -> Option<String> {
    let safe = aiowa_store::safe_file_name(name);
    let (_, ext) = safe.rsplit_once('.')?;
    let ext = ext.trim().to_ascii_lowercase();
    (!ext.is_empty()).then_some(ext)
}

/// Открывать системным приложением небезопасно: файл будет выполнен, а не показан.
pub(crate) fn is_unsafe_to_open(name: Option<&str>) -> bool {
    name.and_then(extension_of).is_some_and(|ext| UNSAFE_EXTENSIONS.contains(&ext.as_str()))
}

/// Лимит вложения по клику: не меньше лимита синхронизации из настроек.
pub(crate) fn click_limit(store: &Store, account: aiowa_core::AccountId) -> u64 {
    ATTACHMENT_MAX_BYTES.max(crate::settings::Prefs::load(store, account).max_attachment_bytes())
}

/// Путь к файлу вложения в кэше: скачивает, если файла нет (один раз на вложение, повторный клик
/// ждёт), и отмечает обращение для вытеснения по давности.
pub(crate) async fn ensure_cached(state: &AppState, sync: &SyncState, od: &OnDemand, attachment_pk: i64) -> CmdResult<PathBuf> {
    let lock = od.attachments.get(attachment_pk);
    let _busy = lock.lock().await;
    let store = &state.store;
    // Пока ждали замок, файл мог появиться.
    let row = store.attachment(attachment_pk).map_err(err)?.ok_or_else(|| "Вложение не найдено".to_string())?;
    let path = match row.local_path.clone().filter(|p| p.is_file()) {
        Some(p) => p,
        // Картинка, вынутая из текста письма: на сервере её нет, она достаётся из текста заново.
        None if row.is_embedded() => {
            let (store, row) = (store.clone(), row.clone());
            tauri::async_runtime::spawn_blocking(move || crate::inline::restore_embedded(&store, &row)).await.map_err(err)??
        }
        // Вложение вложенного письма: на сервере его нет, оно достаётся из файла письма-родителя.
        None if row.is_nested() => crate::nested::restore(state, sync, od, &row).await?,
        None => {
            let limit = click_limit(store, state.account);
            if row.size.is_some_and(|s| s as u64 > limit) {
                return Err(format!("Файл больше лимита {} МБ", limit / (1024 * 1024)));
            }
            let engine = engine_for(state, sync).await?;
            let text_chars = SyncOptions::default().attachment_text_chars;
            match tokio::time::timeout(ATTACHMENT_TIMEOUT, engine.fetch_one_attachment(&row.todo(), limit, text_chars)).await {
                Err(_) => return Err(timed_out(ATTACHMENT_TIMEOUT)),
                Ok(Err(e)) => return Err(fail(sync, e).await),
                Ok(Ok(f)) => {
                    info!(attachment_pk, bytes = f.bytes, text_chars = f.text_chars, "вложение скачано по требованию");
                    f.path
                }
            }
        }
    };
    if let Err(e) = store.touch_attachment(attachment_pk) {
        warn!(attachment_pk, error = %e, "не удалось отметить обращение к вложению");
    }
    Ok(path)
}

// --- команды Tauri -----------------------------------------------------------

/// Тело письма — с сервера, если его ещё не загружали (для «Совета»: беседа целиком, без картинок).
/// `Ok(false)` — тела не будет: сервер его уже не отдавал раньше, письмо удалено или сервер отказал;
/// тогда у письма остаётся начало текста из списка.
pub(crate) async fn ensure_body(state: &AppState, sync: &SyncState, od: &OnDemand, item_pk: i64) -> CmdResult<bool> {
    let lock = od.items.get(item_pk);
    let _busy = lock.lock().await;
    let Some(item) = state.store.item_ref(item_pk).map_err(err)? else { return Ok(false) };
    match item.body_state {
        1 => return Ok(true),
        2 => return Ok(false),
        _ => {}
    }
    let eng = engine_for(state, sync).await?;
    match tokio::time::timeout(BODY_TIMEOUT, eng.fetch_body(&item.id, item.folder_pk)).await {
        Err(_) => Err(timed_out(BODY_TIMEOUT)),
        Ok(Err(e)) => Err(fail(sync, e).await),
        Ok(Ok(BodyFetchOutcome::Stored)) => Ok(true),
        Ok(Ok(_)) => Ok(false),
    }
}

/// Тело письма и его инлайновые картинки: догружаются с сервера, если их нет локально, затем
/// возвращается свежий DTO с `data:` вместо `cid:`. Если всё уже есть — сети нет.
#[tauri::command]
pub(crate) async fn message_fetch(item_pk: i64, state: State<'_, AppState>, sync: State<'_, Arc<SyncState>>, od: State<'_, OnDemand>) -> CmdResult<MessageDto> {
    let lock = od.items.get(item_pk);
    let _busy = lock.lock().await;
    let store = state.store.clone();
    let item = store.item_ref(item_pk).map_err(err)?.ok_or_else(|| "Письмо удалено".to_string())?;
    let mut engine: Option<Engine> = None;

    // Тело: нет (0) или прошлый отказ сервера (2) — пользователь просит ещё раз.
    if item.body_state != 1 {
        let eng = engine_for(&state, &sync).await?;
        match tokio::time::timeout(BODY_TIMEOUT, eng.fetch_body(&item.id, item.folder_pk)).await {
            Err(_) => return Err(timed_out(BODY_TIMEOUT)),
            Ok(Err(e)) => return Err(fail(&sync, e).await),
            Ok(Ok(BodyFetchOutcome::Gone)) => return Err("Письмо удалено на сервере".into()),
            Ok(Ok(BodyFetchOutcome::Failed { code, .. })) => warn!(item_pk, code, "сервер не отдал тело письма, записан отказ"),
            Ok(Ok(BodyFetchOutcome::Stored)) => {}
        }
        engine = Some(eng);
    }

    // Инлайновые картинки без файла в кэше — по одной, с лимитом на файл.
    let pending = pending_inline(&store, item_pk)?;
    if !pending.is_empty() {
        let eng = match engine {
            Some(e) => e,
            None => engine_for(&state, &sync).await?,
        };
        let text_chars = SyncOptions::default().attachment_text_chars;
        for a in pending {
            match tokio::time::timeout(BODY_TIMEOUT, eng.fetch_one_attachment(&a.todo(), INLINE_IMAGE_MAX_BYTES, text_chars)).await {
                Err(_) => return Err(timed_out(BODY_TIMEOUT)),
                Ok(Ok(_)) => {}
                // Отказ по этому вложению (сервер, размер, не файловое вложение) запоминаем, чтобы не
                // просить его при каждом раскрытии; письмо показываем без этой картинки.
                Ok(Err(SyncError::Transport(e))) if e.is_item_failure() || matches!(e, TransportError::TooLarge { .. }) || (matches!(e, TransportError::Protocol { .. }) && !e.is_retryable() && e.over_budget().is_none()) => {
                    warn!(attachment_pk = a.attachment_pk, error = %e, "инлайновая картинка не скачана");
                    if let Err(e) = store.mark_attachment_failed(a.attachment_pk, FETCH_FAILED) {
                        warn!(attachment_pk = a.attachment_pk, error = %e, "не удалось пометить вложение");
                    }
                }
                Ok(Err(e)) => return Err(fail(&sync, e).await),
            }
        }
    }

    // DTO: чтение файлов кэша и base64 — в блокирующем потоке.
    tauri::async_runtime::spawn_blocking(move || {
        let head = store.message_head(item_pk).map_err(err)?.ok_or_else(|| "Письмо удалено на сервере".to_string())?;
        build_message(&store, head)
    })
    .await
    .map_err(err)?
}

/// Скачать вложение при необходимости и открыть системным приложением (ShellExecute, глагол
/// по умолчанию). Исполняемые типы не открываются — только «Сохранить как». Вложенное письмо
/// (п. 30, в том числе узнанное по содержимому) системе не отдаётся: `true` — окно покажет его само.
#[tauri::command]
pub(crate) async fn attachment_open(attachment_pk: i64, state: State<'_, AppState>, sync: State<'_, Arc<SyncState>>, od: State<'_, OnDemand>) -> CmdResult<bool> {
    let row = state.store.attachment(attachment_pk).map_err(err)?.ok_or_else(|| "Вложение не найдено".to_string())?;
    if is_unsafe_to_open(row.name.as_deref()) {
        return Err("Файлы такого типа открывать небезопасно — используйте «Сохранить как…»".into());
    }
    let path = ensure_cached(&state, &sync, &od, attachment_pk).await?;
    let (name, declared, file) = (row.name.clone(), row.content_type.clone(), path.clone());
    if tauri::async_runtime::spawn_blocking(move || crate::embedded::is_message_file(name.as_deref(), declared.as_deref(), &file)).await.map_err(err)? {
        return Ok(true);
    }
    tauri::async_runtime::spawn_blocking(move || open::that_detached(&path)).await.map_err(err)?.map_err(|e| {
        warn!(attachment_pk, error = %e, "системное приложение не открыло файл");
        "Не удалось открыть файл системным приложением".to_string()
    })?;
    Ok(false)
}

/// Скачать при необходимости и сохранить копию туда, куда укажет пользователь. `None` — отмена.
/// Путь берётся только из ответа диалога; копия получает метку зоны «Интернет», как файл кэша.
#[tauri::command]
pub(crate) async fn attachment_save_as(attachment_pk: i64, app: AppHandle, state: State<'_, AppState>, sync: State<'_, Arc<SyncState>>, od: State<'_, OnDemand>) -> CmdResult<Option<String>> {
    let row = state.store.attachment(attachment_pk).map_err(err)?.ok_or_else(|| "Вложение не найдено".to_string())?;
    let cached = ensure_cached(&state, &sync, &od, attachment_pk).await?;
    let mut suggested = aiowa_store::safe_file_name(row.name.as_deref().unwrap_or("вложение"));
    // Вложенное письмо, скачанное до п. 30 (имя-тема без `.eml`), сохраняется файлом `.eml`.
    let (name, declared, file) = (row.name.clone(), row.content_type.clone(), cached.clone());
    if !suggested.to_ascii_lowercase().ends_with(".eml") && tauri::async_runtime::spawn_blocking(move || crate::embedded::is_message_file(name.as_deref(), declared.as_deref(), &file)).await.map_err(err)? {
        suggested.push_str(".eml");
    }
    let mut dialog = rfd::AsyncFileDialog::new().set_title("Сохранить вложение").set_file_name(&suggested);
    if let Some(dir) = dirs::download_dir() {
        dialog = dialog.set_directory(dir);
    }
    if let Some(window) = app.get_webview_window("main") {
        dialog = dialog.set_parent(&window);
    }
    let Some(chosen) = dialog.save_file().await else { return Ok(None) };
    let target = chosen.path().to_path_buf();
    let copied = tauri::async_runtime::spawn_blocking(move || -> std::io::Result<PathBuf> {
        std::fs::copy(&cached, &target)?;
        if let Err(e) = aiowa_store::mark_from_internet(&target) {
            warn!(error = %e, "не удалось поставить метку Zone.Identifier на сохранённый файл");
        }
        Ok(target)
    })
    .await
    .map_err(err)?;
    match copied {
        Ok(p) => {
            remember_saved(&p);
            Ok(Some(p.display().to_string()))
        }
        Err(e) => {
            warn!(attachment_pk, error = %e, "не удалось сохранить вложение");
            Err("Не удалось записать файл: проверьте путь и права доступа".into())
        }
    }
}

// --- «Показать в папке» для сохранённого файла (п. 44 обкатки) --------------------------------

/// Сколько последних путей «Сохранить как…» помнить.
const SAVED_KEEP: usize = 32;

/// Файлы, которые приложение само сохранило по «Сохранить как…» (путь из ответа диалога): только
/// их `reveal_saved` показывает в Проводнике, а не любой путь, присланный окном.
static SAVED: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// Запомнить путь, сохранённый «Сохранить как…» (вложение письма или вложение вложенного письма).
pub(crate) fn remember_saved(path: &Path) {
    let mut saved = SAVED.lock().unwrap_or_else(|p| p.into_inner());
    saved.retain(|p| p != path);
    saved.push(path.to_path_buf());
    let excess = saved.len().saturating_sub(SAVED_KEEP);
    saved.drain(..excess);
}

fn was_saved(path: &Path) -> bool {
    SAVED.lock().unwrap_or_else(|p| p.into_inner()).iter().any(|p| p == path)
}

/// Показать в Проводнике файл, только что сохранённый «Сохранить как…»: папка открывается с
/// выделенным файлом. Файла уже нет — открывается его папка; нет и папки — ошибка.
#[tauri::command]
pub(crate) async fn reveal_saved(path: String) -> CmdResult<()> {
    let target = PathBuf::from(path.trim());
    if !was_saved(&target) {
        return Err("Этот файл сохраняла не AIOWA — показать его нельзя".into());
    }
    tauri::async_runtime::spawn_blocking(move || reveal_in_explorer(&target)).await.map_err(err)?
}

pub(crate) fn reveal_in_explorer(target: &Path) -> CmdResult<()> {
    #[cfg(windows)]
    if target.is_file() {
        use std::os::windows::process::CommandExt as _;
        // `/select,"путь"` Проводник разбирает сам: аргумент уходит как есть, без кавычек вокруг
        // всего (их ставил бы `arg`); кавычек в пути Windows не допускает.
        match std::process::Command::new("explorer.exe").raw_arg(format!("/select,\"{}\"", target.display())).spawn() {
            Ok(_) => return Ok(()),
            Err(e) => warn!(error = %e, "Проводник не открылся с выделенным файлом, открываю папку"),
        }
    }
    let dir = target.parent().filter(|d| d.is_dir()).ok_or_else(|| "Папки с этим файлом уже нет".to_string())?;
    open::that_detached(dir).map_err(|e| {
        warn!(error = %e, "папка сохранённого файла не открылась");
        "Не удалось открыть папку".to_string()
    })
}

/// Открыть ссылку из письма во внешнем приложении. Схема проверяется по разобранному URL
/// (не по префиксу строки): `file:`, `javascript:`, UNC и голые пути отклоняются.
#[tauri::command]
pub(crate) async fn open_external(url: String) -> CmdResult<()> {
    let parsed = url::Url::parse(url.trim()).map_err(|_| "Ссылка не распознана".to_string())?;
    if !matches!(parsed.scheme(), "http" | "https" | "mailto") {
        return Err("Можно открывать только ссылки http, https и mailto".into());
    }
    let target = parsed.to_string();
    tauri::async_runtime::spawn_blocking(move || open::that_detached(&target)).await.map_err(err)?.map_err(|e| {
        warn!(error = %e, "системное приложение не открыло ссылку");
        "Не удалось открыть ссылку в системном приложении".to_string()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Отказ по бюджету нагрузки — понятная фраза со сроком по часам компьютера, без текста
    /// протокола: и своим видом ошибки, и сырым ответом сервера.
    #[test]
    fn over_budget_is_described_with_the_clock_time() {
        let now: jiff::Zoned = "2026-12-11T15:10:20+03:00[Europe/Moscow]".parse().unwrap();
        let text = |secs: u64| over_budget_text_at(&now, Duration::from_secs(secs));
        assert_eq!(text(300), "Сервер ограничил нагрузку на учётную запись: запросы приостановлены до 15:16");
        assert_eq!(text(40), "Сервер ограничил нагрузку на учётную запись: запросы приостановлены до 15:11", "до минуты — вверх");
        assert_eq!(text(9 * 3600), "Сервер ограничил нагрузку на учётную запись: запросы приостановлены до 00:11");
        assert_eq!(text(0), "Сервер ограничил нагрузку на учётную запись, повторите позже");

        let typed = describe_transport(&TransportError::OverBudget { retry_after: Duration::from_secs(300) });
        assert!(typed.starts_with("Сервер ограничил нагрузку на учётную запись: запросы приостановлены до "), "{typed}");
        let raw = "Эта операция превышает бюджет регулирования для части политики \"LocalTime\"; значение политики: 0, тип бюджета: \"Owa\". Рекомендуемое время возврата: 299564 мс.";
        let untyped = describe_transport(&TransportError::Protocol { op: "GetItem".into(), status: 500, raw: raw.into() });
        assert!(untyped.starts_with("Сервер ограничил нагрузку на учётную запись: запросы приостановлены до "), "{untyped}");
        for text in [&typed, &untyped] {
            assert!(!text.contains("бюджет") && !text.contains("LocalTime") && !text.contains("мс"), "текст протокола в окно не идёт: {text}");
        }
        // Обычный HTTP 500 — как раньше.
        assert_eq!(describe_transport(&TransportError::Protocol { op: "GetItem".into(), status: 500, raw: "сбой".into() }), "Сервер ответил неожиданно (HTTP 500)");
        assert_eq!(describe_sync(&SyncError::Transport(TransportError::OverBudget { retry_after: Duration::ZERO })), "Сервер ограничил нагрузку на учётную запись, повторите позже");
    }

    #[test]
    fn only_recently_saved_paths_can_be_revealed() {
        let path = |i: usize| PathBuf::from(format!("C:/aiowa-test-saved/{i}.txt"));
        assert!(!was_saved(&path(0)));
        for i in 0..SAVED_KEEP + 8 {
            remember_saved(&path(i));
        }
        // Помнятся последние SAVED_KEEP; повторное сохранение того же пути не плодит копий.
        assert!(!was_saved(&path(7)) && was_saved(&path(8)) && was_saved(&path(SAVED_KEEP + 7)));
        remember_saved(&path(8));
        assert_eq!(SAVED.lock().unwrap().iter().filter(|p| **p == path(8)).count(), 1);
    }

    #[test]
    fn unsafe_extensions_are_blocked_case_insensitively() {
        assert!(is_unsafe_to_open(Some("Счёт.pdf.exe")));
        assert!(is_unsafe_to_open(Some("script.JS")));
        assert!(is_unsafe_to_open(Some("ярлык.lnk")));
        assert!(is_unsafe_to_open(Some("setup.MSI ")), "хвостовые пробелы и точки убирает safe_file_name");
        assert!(is_unsafe_to_open(Some("run.bat.")));
        assert!(!is_unsafe_to_open(Some("отчёт.pdf")));
        assert!(!is_unsafe_to_open(Some("фото.JPG")));
        assert!(!is_unsafe_to_open(Some("без расширения")));
        assert!(!is_unsafe_to_open(None));
    }

    #[test]
    fn transport_errors_have_fixed_user_texts() {
        let raw = "<html>секретный ответ сервера</html>";
        let p = describe_transport(&TransportError::Protocol { op: "GetItem".into(), status: 500, raw: raw.into() });
        assert!(!p.contains("секретный") && p.contains("500"), "{p}");
        let a = describe_transport(&TransportError::AuthFailed("reason=2 и прочие детали".into()));
        assert!(!a.contains("reason") && a.contains("пароль"), "{a}");
        assert_eq!(describe_transport(&TransportError::TooLarge { limit: 200 * 1024 * 1024 }), "Файл больше лимита 200 МБ");
        assert_eq!(describe_transport(&TransportError::SessionExpired), "Сессия истекла, повторите попытку");
        assert_eq!(describe_transport(&TransportError::Network(Box::new(std::io::Error::other("x")))), "Нет связи с сервером");
        assert_eq!(describe_transport(&TransportError::Connect(Box::new(std::io::Error::other("x")))), "Нет связи с сервером: соединение не установилось");
    }

    #[test]
    fn external_links_allow_only_web_and_mail_schemes() {
        let ok = |u: &str| url::Url::parse(u).is_ok_and(|p| matches!(p.scheme(), "http" | "https" | "mailto"));
        assert!(ok("https://example.org/path?q=1"));
        assert!(ok("HTTP://example.org"));
        assert!(ok("mailto:someone@example.org"));
        assert!(!ok("file:///C:/Windows/System32/calc.exe"));
        assert!(!ok("javascript:alert(1)"));
        assert!(!ok(r"\\server\share\run.exe"));
        assert!(!ok("C:\\Windows\\notepad.exe"));
        assert!(!ok("example.org"));
    }
}
