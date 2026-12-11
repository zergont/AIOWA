//! Учёт нагрузки на сервер со стороны клиента (docs/attachment-lists.md, «Бюджет нагрузки на
//! сервере»).
//!
//! Сервер Exchange считает учётной записи время, которое он тратит на её запросы, и возвращает его
//! медленнее, чем идут часы. Поток запросов без пауз через полчаса кончается отказом «превышает
//! бюджет регулирования» — всем сессиям пользователя сразу: окну, агенту, браузерной OWA. Саму
//! политику клиент прочитать не может, поэтому ведёт свой счёт тем же способом, с запасом:
//!
//! - запас — восемь минут работы сервера; пока он есть, запросы идут подряд, и обычная
//!   синхронизация пауз не видит вовсе;
//! - возврат — секунда запаса за три секунды часов (сервер по замеру возвращает секунду за две);
//! - запас кончился — фоновая работа ждёт между пачками (`pause`), то есть занимает сервер треть
//!   времени. Действия человека (открыть письмо, отправить) не ждут никогда, но в счёт идут;
//! - сервер всё же отказал (`refused`) — до конца названного им срока запросы на сервер не уходят
//!   вовсе (`closed`): он откажет всем, а полчаса после этого запас возвращается вдвое медленнее.
//!
//! Счёт живёт в процессе и у каждого процесса свой: окно и сервер агента друг друга не видят.

use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Запас: столько секунд работы сервера можно потратить подряд.
const CAPACITY_S: f64 = 480.0;
/// Возврат запаса, секунд за секунду часов.
const REFILL: f64 = 1.0 / 3.0;
/// Возврат после отказа сервера по бюджету.
const CAREFUL_REFILL: f64 = 1.0 / 6.0;
/// Сколько после отказа запас возвращается медленнее.
const CAREFUL_FOR: Duration = Duration::from_secs(30 * 60);
/// Сервер не сказал, сколько ждать, или сказал «ноль».
const MIN_REST: Duration = Duration::from_secs(60);
/// Одна пауза фоновой работы — не дольше: дальше она спросит снова.
const MAX_PAUSE: Duration = Duration::from_secs(5 * 60);

#[derive(Debug)]
struct State {
    /// Запас в секундах работы сервера; в минусе — долг.
    balance: f64,
    /// На какой момент посчитан `balance`.
    at: Instant,
    /// Сервер отказал по бюджету: до этого момента запросы не уходят.
    closed_until: Option<Instant>,
    /// До этого момента запас возвращается медленнее.
    careful_until: Option<Instant>,
}

impl State {
    /// Вернуть запас за время, прошедшее с прошлого счёта.
    fn settle(&mut self, now: Instant) {
        if now <= self.at {
            return;
        }
        let mut from = self.at;
        let mut gained = 0.0;
        if let Some(careful) = self.careful_until {
            if from < careful {
                let end = careful.min(now);
                gained += end.duration_since(from).as_secs_f64() * CAREFUL_REFILL;
                from = end;
            }
            if now >= careful {
                self.careful_until = None;
            }
        }
        gained += now.duration_since(from).as_secs_f64() * REFILL;
        self.balance = (self.balance + gained).min(CAPACITY_S);
        self.at = now;
    }

    fn closed(&mut self, now: Instant) -> Option<Duration> {
        match self.closed_until {
            Some(until) if until > now => Some(until.duration_since(now)),
            Some(_) => {
                self.closed_until = None;
                None
            }
            None => None,
        }
    }
}

/// Счёт нагрузки одного соединения с сервером. Делится всеми копиями транспорта процесса.
#[derive(Debug)]
pub struct LoadMeter {
    state: Mutex<State>,
}

impl Default for LoadMeter {
    fn default() -> Self {
        Self::new()
    }
}

impl LoadMeter {
    pub fn new() -> Self {
        Self::starting_at(Instant::now())
    }

    fn starting_at(now: Instant) -> Self {
        Self { state: Mutex::new(State { balance: CAPACITY_S, at: now, closed_until: None, careful_until: None }) }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        // Внутри только числа: отравленный замок ничего не портит.
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Запрос к серверу занял `worked`.
    pub fn spend(&self, worked: Duration) {
        self.spend_at(Instant::now(), worked);
    }

    fn spend_at(&self, now: Instant, worked: Duration) {
        let mut s = self.lock();
        s.settle(now);
        s.balance -= worked.as_secs_f64();
    }

    /// Сервер отказал по бюджету нагрузки и просит подождать `asked`. Возвращает, сколько запросы
    /// не будут уходить на сервер.
    pub fn refused(&self, asked: Duration) -> Duration {
        self.refused_at(Instant::now(), asked)
    }

    fn refused_at(&self, now: Instant, asked: Duration) -> Duration {
        let rest = asked.max(MIN_REST);
        let mut s = self.lock();
        s.settle(now);
        s.balance = s.balance.min(0.0);
        // Отказ, пришедший вдогонку (параллельный запрос), срок не укорачивает.
        let until = now + rest;
        s.closed_until = Some(s.closed_until.map_or(until, |old| old.max(until)));
        s.careful_until = Some(now + CAREFUL_FOR);
        s.closed(now).unwrap_or(rest)
    }

    /// Сервер отказал по бюджету, и срок ещё не вышел: сколько осталось. Пока так, запросы на
    /// сервер не уходят.
    pub fn closed(&self) -> Option<Duration> {
        self.closed_at(Instant::now())
    }

    fn closed_at(&self, now: Instant) -> Option<Duration> {
        self.lock().closed(now)
    }

    /// Сколько фоновой работе подождать перед следующей пачкой запросов: ноль, пока запас есть.
    pub fn pause(&self) -> Duration {
        self.pause_at(Instant::now())
    }

    fn pause_at(&self, now: Instant) -> Duration {
        let mut s = self.lock();
        s.settle(now);
        let closed = s.closed(now).unwrap_or_default();
        let rate = if s.careful_until.is_some() { CAREFUL_REFILL } else { REFILL };
        let debt = if s.balance < 0.0 { Duration::from_secs_f64(-s.balance / rate) } else { Duration::ZERO };
        closed.max(debt).min(MAX_PAUSE)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: fn(u64) -> Duration = Duration::from_secs;

    #[test]
    fn short_work_is_never_paused() {
        let t0 = Instant::now();
        let m = LoadMeter::starting_at(t0);
        // Обычная синхронизация: десять секунд запросов раз в три минуты, сутки подряд.
        for i in 0..480u64 {
            let now = t0 + S(i * 180);
            assert_eq!(m.pause_at(now), Duration::ZERO, "проход {i}");
            m.spend_at(now + S(10), S(10));
        }
        assert_eq!(m.closed_at(t0 + S(100_000)), None);
    }

    #[test]
    fn long_stream_runs_at_a_third() {
        let t0 = Instant::now();
        let m = LoadMeter::starting_at(t0);
        // Поток пачек по две секунды: сначала подряд, потом с паузами.
        let mut now = t0;
        let mut worked = Duration::ZERO;
        let mut first_pause_at = None;
        while now.duration_since(t0) < S(3 * 3600) {
            let pause = m.pause_at(now);
            if !pause.is_zero() && first_pause_at.is_none() {
                first_pause_at = Some(now.duration_since(t0));
            }
            now += pause;
            now += S(2);
            worked += S(2);
            m.spend_at(now, S(2));
        }
        // Запас 480 с при возврате 1/3 — двенадцать минут работы подряд.
        let first = first_pause_at.expect("поток должен упереться в паузы").as_secs();
        assert!((700..=740).contains(&first), "первая пауза на {first} с");
        // За три часа: двенадцать минут подряд и треть остального времени.
        let share = worked.as_secs_f64() / now.duration_since(t0).as_secs_f64();
        assert!((0.36..=0.40).contains(&share), "доля работы {share:.3}");
    }

    /// Паузы считаются в долях секунды: сверка с точностью до миллисекунды.
    fn near(got: Duration, want: Duration) -> bool {
        got.abs_diff(want) < Duration::from_millis(1)
    }

    #[test]
    fn debt_is_paid_before_the_next_batch() {
        let t0 = Instant::now();
        let m = LoadMeter::starting_at(t0);
        m.spend_at(t0, S(480));
        assert_eq!(m.pause_at(t0), Duration::ZERO, "запас ровно кончился, долга нет");
        m.spend_at(t0, S(10));
        assert!(near(m.pause_at(t0), S(30)), "десять секунд долга возвращаются за тридцать");
        assert!(near(m.pause_at(t0 + S(12)), S(18)));
        assert!(near(m.pause_at(t0 + S(30)), Duration::ZERO));
        // Большой долг — пауза не дольше пяти минут за раз.
        m.spend_at(t0 + S(30), S(1000));
        assert_eq!(m.pause_at(t0 + S(30)), MAX_PAUSE);
        // Запас больше восьми минут не копится.
        let later = t0 + S(100_000);
        m.spend_at(later, S(480));
        assert_eq!(m.pause_at(later), Duration::ZERO);
        m.spend_at(later, S(1));
        assert!(near(m.pause_at(later), S(3)));
    }

    #[test]
    fn refusal_closes_the_door_and_slows_the_refill() {
        let t0 = Instant::now();
        let m = LoadMeter::starting_at(t0);
        assert_eq!(m.closed_at(t0), None);
        // Сервер отказал и просит пять минут; запас, какой бы ни был, считается пустым.
        assert_eq!(m.refused_at(t0, Duration::from_millis(299_564)), Duration::from_millis(299_564));
        // Второй отказ вдогонку (параллельный запрос) срок не укорачивает.
        assert_eq!(m.refused_at(t0 + S(1), S(60)), Duration::from_millis(298_564));
        assert_eq!(m.closed_at(t0 + S(100)), Some(Duration::from_millis(199_564)));
        assert_eq!(m.pause_at(t0 + S(100)), Duration::from_millis(199_564), "фоновая работа ждёт конца срока");
        // Срок вышел: запросы идут, а запас возвращается вдвое медленнее — за 299 с набралось 49,8 с.
        let open = t0 + S(300);
        assert_eq!(m.closed_at(open), None);
        assert_eq!(m.pause_at(open), Duration::ZERO);
        m.spend_at(open, S(60));
        assert!(near(m.pause_at(open), S(61)), "10,2 с долга при возврате 1/6: {:?}", m.pause_at(open));
        // Через полчаса после отказа возврат снова обычный: секунда долга — три секунды.
        let later = t0 + S(100_000);
        m.spend_at(later, S(480));
        m.spend_at(later, S(10));
        assert!(near(m.pause_at(later), S(30)), "{:?}", m.pause_at(later));
    }

    #[test]
    fn refusal_without_a_number_still_rests() {
        let t0 = Instant::now();
        let m = LoadMeter::starting_at(t0);
        assert_eq!(m.refused_at(t0, Duration::ZERO), MIN_REST);
        assert_eq!(m.closed_at(t0 + S(59)), Some(S(1)));
        assert_eq!(m.closed_at(t0 + S(60)), None);
    }
}
