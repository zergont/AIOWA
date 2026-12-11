//! Фоновая очередь списков вложений (`docs/attachment-lists.md`): что вложено в письмо — имя, тип и
//! размер файла — база узнаёт вместе с текстом письма, а текст загружен только у недавних писем и
//! у тех, что открывали. Пока окно открыто, очередь сама спрашивает у сервера списки вложений
//! остальных писем — одним лёгким запросом, без текста и получателей, — и оператор поиска
//! `вложение:` (по виду и по части имени файла) и слова из имён файлов работают по всему ящику.
//!
//! Очередь идёт от новых писем к старым порциями: порция, пауза втрое дольше самой порции,
//! следующая. Положение прохода лежит в базе (`Engine::attachment_lists_step`), после перезапуска
//! она продолжает с того же места. Работает в сессии окна и сама на сервер не входит: нет сессии
//! или идёт синхронизация — ждёт. Дойдя до конца, засыпает и раз в неделю проходит ящик снова — за
//! это время могли появиться письма вне окна загрузки текста.
//!
//! Паузы — из-за бюджета нагрузки на сервере (`Engine::attachment_lists_wait`: своя пауза
//! очереди или пауза счёта нагрузки транспорта, если она дольше): он общий на
//! все сессии пользователя, и поток запросов без пауз через полчаса кончается отказом всем им.
//! Если сервер всё же отказал по бюджету, очередь молчит не меньше получаса.
//!
//! Файлы вложений очередь не скачивает и текст писем не трогает. Письма в журнал не попадают —
//! только счётчики и месяц, до которого очередь дошла.

use crate::sync::SyncState;
use crate::{now_ms, AppState};
use aiowa_sync::{attachment_lists_due, attachment_lists_rest, AttachmentListsStep, Engine, SyncError};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{info, warn};

/// Пауза перед первой порцией: сначала окно запускается и синхронизируется.
const START_DELAY: Duration = Duration::from_secs(90);
/// Писем в порции: четыре запроса по 25, две–четыре секунды.
const PORTION: usize = 100;
/// Проход дошёл до конца и начинается сначала.
const NEXT_PASS: Duration = Duration::from_secs(3);
/// Идёт синхронизация, сессии с сервером нет или первая синхронизация ещё не прошла.
const WAIT: Duration = Duration::from_secs(60);
/// После отказа соединения или базы.
const AFTER_ERROR: Duration = Duration::from_secs(5 * 60);
/// Работа закончена: как часто проверять, не пора ли пройти ящик снова.
const IDLE: Duration = Duration::from_secs(3600);
/// Через сколько после конца работы пройти ящик снова.
const REPASS: Duration = Duration::from_secs(7 * 24 * 3600);
/// Раз во сколько порций писать ход в журнал.
const LOG_EVERY: usize = 10;

/// Счётчики с начала работы очереди в этом запуске окна (для журнала).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Tally {
    pub(crate) portions: usize,
    pub(crate) letters: usize,
    pub(crate) lists: usize,
    pub(crate) attachments: usize,
    pub(crate) gone: usize,
    pub(crate) empty: usize,
    pub(crate) failed: usize,
}

impl Tally {
    pub(crate) fn add(&mut self, step: &AttachmentListsStep) {
        if step.taken > 0 {
            self.portions += 1;
        }
        self.letters += step.taken;
        self.lists += step.stored;
        self.attachments += step.attachments;
        self.gone += step.gone;
        self.empty += step.empty;
        self.failed += step.failed;
    }
}

/// Месяц письма для журнала: `2019-05`.
pub(crate) fn month(ms: Option<i64>) -> String {
    ms.and_then(|ms| jiff::Timestamp::from_millisecond(ms).ok()).map(|t| t.strftime("%Y-%m").to_string()).unwrap_or_default()
}

/// Один шаг очереди; возвращает, сколько ждать до следующего.
async fn turn(state: &AppState, sync: &SyncState, tally: &mut Tally) -> Duration {
    match attachment_lists_due(&state.store, state.account, now_ms(), REPASS) {
        Ok(true) => {}
        Ok(false) => return IDLE,
        Err(e) => {
            warn!(error = %e, "списки вложений: состояние очереди не прочитано");
            return AFTER_ERROR;
        }
    }
    // Очередь работает на готовой сессии окна и после синхронизации: сама на сервер не входит и
    // прогону не мешает (первая синхронизация ещё и приносит письма, которые очередь бы пропустила).
    let status = sync.status();
    if status.running || status.last_ok_ms.is_none() {
        return WAIT;
    }
    let Some(transport) = sync.current_transport() else { return WAIT };
    let engine = Engine::new(Arc::new(transport), state.store.clone(), state.account, Arc::new(AtomicBool::new(false)));
    let started = Instant::now();
    match engine.attachment_lists_step(PORTION).await {
        Ok(step) => {
            tally.add(&step);
            if step.finished {
                info!(letters = tally.letters, lists = tally.lists, attachments = tally.attachments, gone = tally.gone, empty = tally.empty, failed = tally.failed, "списки вложений: писем без списка не осталось");
                *tally = Tally::default();
                return IDLE;
            }
            if step.taken == 0 {
                // Проход дошёл до конца и принёс новые списки: следующий шаг начнёт его сначала.
                return NEXT_PASS;
            }
            if tally.portions.is_multiple_of(LOG_EVERY) {
                info!(letters = tally.letters, lists = tally.lists, attachments = tally.attachments, gone = tally.gone, empty = tally.empty, failed = tally.failed, reached = %month(step.reached), "списки вложений: ход");
            }
            engine.attachment_lists_wait(started.elapsed())
        }
        Err(SyncError::Transport(e)) if e.over_budget().is_some() => {
            // Бюджет нагрузки учётной записи исчерпан — очередью или другой работой пользователя.
            // Сессия жива, повторять нечего: очередь надолго замолкает, положение сохранено.
            let rest = attachment_lists_rest(e.over_budget().unwrap_or_default());
            warn!(asked_s = e.over_budget().unwrap_or_default().as_secs(), rest_min = rest.as_secs() / 60, letters = tally.letters, "списки вложений: сервер ограничил нагрузку учётной записи, очередь отдыхает");
            rest
        }
        Err(SyncError::Transport(e)) => {
            // Мёртвая сессия сбрасывается: синхронизация войдёт заново, очередь подождёт.
            sync.invalidate_on(&e).await;
            warn!(error = %e, "списки вложений: сервер недоступен, очередь ждёт");
            AFTER_ERROR
        }
        Err(e) => {
            warn!(error = %e, "списки вложений: порция не записана, очередь ждёт");
            AFTER_ERROR
        }
    }
}

/// Запустить очередь вместе с окном.
pub(crate) fn start(app: tauri::AppHandle) {
    use tauri::Manager;
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(START_DELAY).await;
        let mut tally = Tally::default();
        loop {
            let pause = match (app.try_state::<AppState>(), app.try_state::<Arc<SyncState>>()) {
                (Some(state), Some(sync)) => turn(&state, &sync, &mut tally).await,
                _ => WAIT,
            };
            tokio::time::sleep(pause).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tally_counts_portions_and_letters() {
        let mut tally = Tally::default();
        tally.add(&AttachmentListsStep { taken: 100, stored: 96, attachments: 210, gone: 1, empty: 2, failed: 1, reached: Some(0), finished: false });
        tally.add(&AttachmentListsStep { taken: 40, stored: 40, attachments: 55, ..AttachmentListsStep::default() });
        // Конец прохода порцией не считается.
        tally.add(&AttachmentListsStep { finished: true, ..AttachmentListsStep::default() });
        assert_eq!(tally, Tally { portions: 2, letters: 140, lists: 136, attachments: 265, gone: 1, empty: 2, failed: 1 });
    }

    #[test]
    fn month_for_the_log() {
        assert_eq!(month(Some(1_557_000_000_000)), "2019-05");
        assert_eq!(month(None), "");
    }
}
