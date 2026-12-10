//! Файлы календаря `.ics` (`text/calendar`, docs/obkatka.md п. 53, этап 4): события с темой,
//! временем, местом, организатором и участниками (RFC 5545). Время события приводится к моменту,
//! если оно записано в UTC или его пояс описан в самом файле (`VTIMEZONE` — так пишет Outlook, чьи
//! имена поясов в общих списках не значатся); иначе остаётся время по часам и имя пояса.

use crate::civil;
use crate::message::MessagePerson;

const MAX_EVENTS: usize = 200;
const MAX_ATTENDEES: usize = 500;

/// Время по календарю и часам, без пояса.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CivilTime {
    pub year: i64,
    pub month: i64,
    pub day: i64,
    pub hour: i64,
    pub minute: i64,
    pub second: i64,
}

impl CivilTime {
    /// Мс эпохи, как если бы это было время UTC.
    pub fn as_utc_ms(&self) -> i64 {
        (civil::to_days(self.year, self.month, self.day) * 86_400 + self.hour * 3600 + self.minute * 60 + self.second) * 1000
    }

    fn of_utc_ms(ms: i64) -> Self {
        let secs = ms.div_euclid(1000);
        let (year, month, day) = civil::from_days(secs.div_euclid(86_400));
        let rest = secs.rem_euclid(86_400);
        Self { year, month, day, hour: rest / 3600, minute: rest % 3600 / 60, second: rest % 60 }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CalendarTime {
    /// Время, как оно записано в файле: по поясу `tzid`, а у времени в UTC — по UTC.
    pub local: CivilTime,
    /// Событие на весь день: время суток не задано.
    pub all_day: bool,
    /// Момент, мс эпохи: известен, когда время записано в UTC или пояс описан в файле.
    pub utc_ms: Option<i64>,
    /// Имя пояса из файла.
    pub tzid: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CalendarAttendee {
    pub person: MessagePerson,
    pub optional: bool,
    /// Ответ участника: `ACCEPTED`, `DECLINED`, `TENTATIVE`, `NEEDS-ACTION`.
    pub status: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CalendarEvent {
    pub uid: Option<String>,
    pub summary: Option<String>,
    pub location: Option<String>,
    pub description: Option<String>,
    pub start: Option<CalendarTime>,
    /// Конец; у события на весь день — день после последнего.
    pub end: Option<CalendarTime>,
    pub organizer: Option<MessagePerson>,
    pub attendees: Vec<CalendarAttendee>,
    /// Правило повторения, как в файле (`FREQ=WEEKLY;BYDAY=MO`).
    pub recurrence: Option<String>,
    /// `CONFIRMED`, `TENTATIVE`, `CANCELLED`.
    pub status: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Calendar {
    /// Что это за файл: `REQUEST` — приглашение, `CANCEL` — отмена, `REPLY` — ответ участника,
    /// `PUBLISH` или пусто — просто события.
    pub method: Option<String>,
    pub events: Vec<CalendarEvent>,
}

struct Line {
    name: String,
    params: Vec<(String, String)>,
    value: String,
}

impl Line {
    fn param(&self, key: &str) -> Option<&str> {
        self.params.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }
}

/// Позиции знака `sep` вне кавычек.
fn split_outside_quotes(s: &str, sep: char) -> Vec<&str> {
    let mut parts = Vec::new();
    let (mut start, mut quoted) = (0, false);
    for (i, c) in s.char_indices() {
        if c == '"' {
            quoted = !quoted;
        } else if c == sep && !quoted {
            parts.push(&s[start..i]);
            start = i + c.len_utf8();
        }
    }
    parts.push(&s[start..]);
    parts
}

fn content_lines(text: &str) -> Vec<Line> {
    // Длинная строка продолжается на следующей, начатой с пробела.
    let mut unfolded: Vec<String> = Vec::new();
    for raw in text.split('\n') {
        let raw = raw.strip_suffix('\r').unwrap_or(raw);
        match (raw.strip_prefix([' ', '\t']), unfolded.last_mut()) {
            (Some(rest), Some(last)) => last.push_str(rest),
            _ => unfolded.push(raw.to_string()),
        }
    }
    unfolded
        .iter()
        .filter_map(|line| {
            let mut quoted = false;
            let colon = line.char_indices().find(|&(_, c)| {
                quoted ^= c == '"';
                c == ':' && !quoted
            })?;
            let (head, value) = (&line[..colon.0], &line[colon.0 + 1..]);
            let mut parts = split_outside_quotes(head, ';').into_iter();
            let name = parts.next()?.trim().to_ascii_uppercase();
            let params = parts.filter_map(|p| p.split_once('=')).map(|(k, v)| (k.trim().to_ascii_uppercase(), v.trim().trim_matches('"').to_string())).collect();
            Some(Line { name, params, value: value.to_string() })
        })
        .collect()
}

fn unescape(value: &str) -> Option<String> {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        match (c, c == '\\') {
            (_, true) => match chars.next() {
                Some('n' | 'N') => out.push('\n'),
                Some(other) => out.push(other),
                None => {}
            },
            _ => out.push(c),
        }
    }
    Some(out.trim().to_string()).filter(|t| !t.is_empty())
}

fn digits(s: &str, at: usize, len: usize) -> Option<i64> {
    s.get(at..at + len).filter(|d| d.bytes().all(|b| b.is_ascii_digit()))?.parse().ok()
}

/// `20261214`, `20261214T100000`, `20261214T100000Z`: время и признаки «весь день» и «UTC».
fn civil_time(value: &str) -> Option<(CivilTime, bool, bool)> {
    let v = value.trim();
    let (year, month, day) = (digits(v, 0, 4)?, digits(v, 4, 2)?, digits(v, 6, 2)?);
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    if v.len() == 8 {
        return Some((CivilTime { year, month, day, hour: 0, minute: 0, second: 0 }, true, false));
    }
    if v.as_bytes().get(8) != Some(&b'T') {
        return None;
    }
    let (hour, minute, second) = (digits(v, 9, 2)?, digits(v, 11, 2)?, digits(v, 13, 2).unwrap_or(0));
    Some((CivilTime { year, month, day, hour, minute, second }, false, v.ends_with(['Z', 'z'])))
}

fn calendar_time(line: &Line) -> Option<CalendarTime> {
    let (local, date_only, utc) = civil_time(&line.value)?;
    let all_day = date_only || line.param("VALUE").is_some_and(|v| v.eq_ignore_ascii_case("DATE"));
    Some(CalendarTime { local, all_day, utc_ms: utc.then(|| local.as_utc_ms()), tzid: line.param("TZID").map(str::to_string).filter(|t| !t.is_empty() && !utc) })
}

/// Длительность `P1DT2H30M`, секунд.
fn duration_seconds(value: &str) -> Option<i64> {
    let v = value.trim().trim_start_matches('+');
    let rest = v.strip_prefix('P')?;
    let (mut total, mut number, mut in_time) = (0i64, String::new(), false);
    for c in rest.chars() {
        match c {
            'T' => in_time = true,
            '0'..='9' => number.push(c),
            unit => {
                let n: i64 = std::mem::take(&mut number).parse().ok()?;
                total += n * match (unit, in_time) {
                    ('W', false) => 604_800,
                    ('D', false) => 86_400,
                    ('H', true) => 3600,
                    ('M', true) => 60,
                    ('S', true) => 1,
                    _ => return None,
                };
            }
        }
    }
    Some(total)
}

fn person(line: &Line) -> MessagePerson {
    let value = line.value.trim();
    let address = if value.len() >= 7 && value[..7].eq_ignore_ascii_case("mailto:") { &value[7..] } else { value };
    let email = Some(address.trim().to_string()).filter(|a| a.contains('@') && !a.contains(char::is_whitespace));
    let name = line.param("CN").map(|n| n.trim().to_string()).filter(|n| !n.is_empty() && Some(n) != email.as_ref());
    MessagePerson { name, email }
}

/// Половина описания пояса: с какого времени действует смещение и как это время повторяется.
struct Observance {
    standard: bool,
    /// Смещение от UTC, секунд.
    offset: i64,
    start: Option<CivilTime>,
    /// Ежегодно: месяц, какой по счёту день недели (−1 — последний), день недели (0 — понедельник).
    rule: Option<(i64, i64, i64)>,
}

struct Zone {
    id: String,
    observances: Vec<Observance>,
}

/// `+0300`, `-0500`, `+053000`.
fn utc_offset(value: &str) -> Option<i64> {
    let v = value.trim();
    let sign = match v.as_bytes().first()? {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    Some(sign * (digits(v, 1, 2)? * 3600 + digits(v, 3, 2)? * 60 + digits(v, 5, 2).unwrap_or(0)))
}

/// `FREQ=YEARLY;BYMONTH=10;BYDAY=-1SU` — так записаны переходы на летнее и зимнее время.
fn yearly_rule(value: &str) -> Option<(i64, i64, i64)> {
    let field = |key: &str| value.split(';').filter_map(|p| p.split_once('=')).find(|(k, _)| k.trim().eq_ignore_ascii_case(key)).map(|(_, v)| v.trim().to_ascii_uppercase());
    if field("FREQ")? != "YEARLY" {
        return None;
    }
    let month: i64 = field("BYMONTH")?.parse().ok().filter(|m| (1..=12).contains(m))?;
    let by_day = field("BYDAY")?;
    let (nth, day) = by_day.split_at(by_day.len().checked_sub(2)?);
    let weekday = ["MO", "TU", "WE", "TH", "FR", "SA", "SU"].iter().position(|d| *d == day)? as i64;
    let nth: i64 = nth.parse().ok().filter(|n| (1..=5).contains(n) || *n == -1)?;
    Some((month, nth, weekday))
}

impl Observance {
    /// Когда смещение начинает действовать в году `year`: мс по местным часам.
    fn begins(&self, year: i64) -> Option<i64> {
        let start = self.start?;
        let Some((month, nth, weekday)) = self.rule else { return Some(start.as_utc_ms()) };
        if year < start.year {
            return None;
        }
        let day = if nth > 0 {
            let first = civil::to_days(year, month, 1);
            first + (weekday - civil::weekday(first)).rem_euclid(7) + 7 * (nth - 1)
        } else {
            let last = if month == 12 { civil::to_days(year + 1, 1, 1) } else { civil::to_days(year, month + 1, 1) } - 1;
            last - (civil::weekday(last) - weekday).rem_euclid(7)
        };
        Some((day * 86_400 + start.hour * 3600 + start.minute * 60 + start.second) * 1000)
    }
}

impl Zone {
    /// Смещение от UTC, секунд, в местное время `local`.
    fn offset_at(&self, local: &CivilTime) -> Option<i64> {
        let at = local.as_utc_ms();
        let began = self.observances.iter().flat_map(|o| [local.year - 1, local.year].into_iter().filter_map(|y| o.begins(y).map(|t| (t, o.offset)))).filter(|(t, _)| *t <= at).max_by_key(|(t, _)| *t);
        // Раньше всех описанных переходов — зимнее время.
        began.map(|(_, offset)| offset).or_else(|| self.observances.iter().find(|o| o.standard).or(self.observances.first()).map(|o| o.offset))
    }
}

/// Разобрать файл календаря; `None` — это не календарь.
pub fn parse_calendar(bytes: &[u8]) -> Option<Calendar> {
    let text = crate::plain_text(bytes);
    let lines = content_lines(&text);
    if !lines.iter().any(|l| l.name == "BEGIN" && l.value.trim().eq_ignore_ascii_case("VCALENDAR")) {
        return None;
    }
    let mut calendar = Calendar::default();
    let mut zones: Vec<Zone> = Vec::new();
    let mut stack: Vec<String> = Vec::new();
    let mut event = CalendarEvent::default();
    let mut duration: Option<i64> = None;
    for line in &lines {
        let value = line.value.trim();
        match line.name.as_str() {
            "BEGIN" => {
                let component = value.to_ascii_uppercase();
                match component.as_str() {
                    "VEVENT" => (event, duration) = (CalendarEvent::default(), None),
                    "VTIMEZONE" => zones.push(Zone { id: String::new(), observances: Vec::new() }),
                    "STANDARD" | "DAYLIGHT" => {
                        if let Some(zone) = zones.last_mut() {
                            zone.observances.push(Observance { standard: component == "STANDARD", offset: 0, start: None, rule: None });
                        }
                    }
                    _ => {}
                }
                stack.push(component);
                continue;
            }
            "END" => {
                if stack.pop().as_deref() == Some("VEVENT") && calendar.events.len() < MAX_EVENTS {
                    let mut done = std::mem::take(&mut event);
                    // Конец не записан, записана длительность.
                    if let (None, Some(start), Some(seconds)) = (&done.end, &done.start, duration) {
                        done.end = Some(CalendarTime { local: CivilTime::of_utc_ms(start.local.as_utc_ms() + seconds * 1000), utc_ms: start.utc_ms.map(|ms| ms + seconds * 1000), ..start.clone() });
                    }
                    calendar.events.push(done);
                }
                continue;
            }
            _ => {}
        }
        // Свойства вложенных частей (напоминание внутри события) к событию не относятся.
        match (stack.last().map(String::as_str), line.name.as_str()) {
            (Some("VCALENDAR"), "METHOD") => calendar.method = Some(value.to_ascii_uppercase()).filter(|m| !m.is_empty()),
            (Some("VTIMEZONE"), "TZID") => {
                if let Some(zone) = zones.last_mut() {
                    zone.id = value.to_string();
                }
            }
            (Some("STANDARD" | "DAYLIGHT"), name) => {
                if let Some(o) = zones.last_mut().and_then(|z| z.observances.last_mut()) {
                    match name {
                        "TZOFFSETTO" => o.offset = utc_offset(value).unwrap_or(0),
                        "DTSTART" => o.start = civil_time(value).map(|(t, _, _)| t),
                        "RRULE" => o.rule = yearly_rule(value),
                        _ => {}
                    }
                }
            }
            (Some("VEVENT"), name) => match name {
                "UID" => event.uid = unescape(value),
                "SUMMARY" => event.summary = unescape(value),
                "LOCATION" => event.location = unescape(value),
                "DESCRIPTION" => event.description = unescape(value),
                "DTSTART" => event.start = calendar_time(line),
                "DTEND" => event.end = calendar_time(line),
                "DURATION" => duration = duration_seconds(value),
                "RRULE" => event.recurrence = Some(value.to_string()).filter(|r| !r.is_empty()),
                "STATUS" => event.status = Some(value.to_ascii_uppercase()).filter(|s| !s.is_empty()),
                "ORGANIZER" => event.organizer = Some(person(line)).filter(|p| p.name.is_some() || p.email.is_some()),
                "ATTENDEE" if event.attendees.len() < MAX_ATTENDEES => {
                    let person = person(line);
                    if person.name.is_some() || person.email.is_some() {
                        event.attendees.push(CalendarAttendee { person, optional: line.param("ROLE").is_some_and(|r| r.eq_ignore_ascii_case("OPT-PARTICIPANT")), status: line.param("PARTSTAT").map(str::to_ascii_uppercase) });
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }
    // Пояса бывают описаны и после событий, поэтому моменты считаются в конце.
    for time in calendar.events.iter_mut().flat_map(|e| [e.start.as_mut(), e.end.as_mut()]).flatten() {
        if time.utc_ms.is_some() || time.all_day {
            continue;
        }
        let Some(zone) = time.tzid.as_deref().and_then(|id| zones.iter().find(|z| z.id.eq_ignore_ascii_case(id))) else { continue };
        time.utc_ms = zone.offset_at(&time.local).map(|offset| time.local.as_utc_ms() - offset * 1000);
    }
    Some(calendar)
}

fn who(p: &MessagePerson) -> String {
    match (p.name.as_deref(), p.email.as_deref()) {
        (Some(n), Some(e)) => format!("{n} <{e}>"),
        (Some(n), None) => n.to_string(),
        (None, Some(e)) => e.to_string(),
        (None, None) => String::new(),
    }
}

/// Время события словами, как оно записано в файле: «2026-12-14 10:00–11:00 (пояс)».
pub fn when_text(start: &CalendarTime, end: Option<&CalendarTime>) -> String {
    let date = |t: &CivilTime| format!("{:04}-{:02}-{:02}", t.year, t.month, t.day);
    let time = |t: &CivilTime| format!("{:02}:{:02}", t.hour, t.minute);
    let zone = match (&start.tzid, start.utc_ms.is_some() && start.tzid.is_none() && !start.all_day) {
        (Some(id), _) => format!(" ({id})"),
        (None, true) => " (UTC)".to_string(),
        _ => String::new(),
    };
    if start.all_day {
        // Конец у события на весь день — день после последнего.
        let last = end.map(|e| CivilTime::of_utc_ms(e.local.as_utc_ms() - 86_400_000)).filter(|l| l.as_utc_ms() > start.local.as_utc_ms());
        return match last {
            Some(last) => format!("{} – {} (весь день)", date(&start.local), date(&last)),
            None => format!("{} (весь день)", date(&start.local)),
        };
    }
    match end {
        Some(e) if date(&e.local) == date(&start.local) => format!("{} {}–{}{zone}", date(&start.local), time(&start.local), time(&e.local)),
        Some(e) => format!("{} {} – {} {}{zone}", date(&start.local), time(&start.local), date(&e.local), time(&e.local)),
        None => format!("{} {}{zone}", date(&start.local), time(&start.local)),
    }
}

/// События календаря текстом — для поиска и чтения.
pub fn calendar_text(calendar: &Calendar) -> String {
    let mut out = String::new();
    for event in &calendar.events {
        if !out.is_empty() {
            out.push('\n');
        }
        let cancelled = calendar.method.as_deref() == Some("CANCEL") || event.status.as_deref() == Some("CANCELLED");
        let mut line = |label: &str, value: String| {
            if !value.trim().is_empty() {
                out.push_str(label);
                out.push_str(value.trim());
                out.push('\n');
            }
        };
        line(if cancelled { "Отменённая встреча: " } else { "Встреча: " }, event.summary.clone().unwrap_or_default());
        line("Когда: ", event.start.as_ref().map(|s| when_text(s, event.end.as_ref())).unwrap_or_default());
        line("Где: ", event.location.clone().unwrap_or_default());
        line("Организатор: ", event.organizer.as_ref().map(who).unwrap_or_default());
        line("Участники: ", event.attendees.iter().map(|a| who(&a.person)).filter(|w| !w.is_empty()).collect::<Vec<_>>().join(", "));
        line("Повторяется: ", event.recurrence.clone().unwrap_or_default());
        line("", event.description.clone().unwrap_or_default());
    }
    out
}

#[cfg(any(test, feature = "samples"))]
#[allow(dead_code, unused_imports)]
pub(crate) mod tests {
    use super::*;

    /// Приглашение, как его пишет Outlook: пояс под своим именем с правилами перехода.
    pub(crate) const INVITE: &str = concat!(
        "BEGIN:VCALENDAR\r\nPRODID:-//Microsoft Corporation//Outlook 16.0 MIMEDIR//EN\r\nVERSION:2.0\r\nMETHOD:REQUEST\r\n",
        "BEGIN:VTIMEZONE\r\nTZID:W. Europe Standard Time\r\n",
        "BEGIN:STANDARD\r\nDTSTART:16011028T030000\r\nRRULE:FREQ=YEARLY;BYDAY=-1SU;BYMONTH=10\r\nTZOFFSETFROM:+0200\r\nTZOFFSETTO:+0100\r\nEND:STANDARD\r\n",
        "BEGIN:DAYLIGHT\r\nDTSTART:16010325T020000\r\nRRULE:FREQ=YEARLY;BYDAY=-1SU;BYMONTH=3\r\nTZOFFSETFROM:+0100\r\nTZOFFSETTO:+0200\r\nEND:DAYLIGHT\r\n",
        "END:VTIMEZONE\r\n",
        "BEGIN:VEVENT\r\n",
        "ATTENDEE;CN=\"Смирнова, Анна\";ROLE=REQ-PARTICIPANT;PARTSTAT=NEEDS-ACTION;RSVP=TRUE:mailto:anna@northwind.example\r\n",
        "ATTENDEE;CN=Oleg;ROLE=OPT-PARTICIPANT;PARTSTAT=ACCEPTED:MAILTO:oleg@northwind.example\r\n",
        "DESCRIPTION:Повестка:\\n1. Сроки поставки\\; 2. Монтаж\\, наладка\r\n",
        "DTEND;TZID=\"W. Europe Standard Time\":20260714T113000\r\n",
        "DTSTART;TZID=\"W. Europe Standard Time\":20260714T100000\r\n",
        "LOCATION:Переговорная 3\r\n",
        "ORGANIZER;CN=\"Пётр Соколов\":mailto:sokolov@northwind.example\r\n",
        "RRULE:FREQ=WEEKLY;BYDAY=TU\r\n",
        "SUMMARY:Совещание по подстанции \r\n",
        " «Северная»\r\n",
        "UID:040000008200E00074C5B7101A82E008\r\n",
        "BEGIN:VALARM\r\nTRIGGER:-PT15M\r\nACTION:DISPLAY\r\nDESCRIPTION:Reminder\r\nEND:VALARM\r\n",
        "END:VEVENT\r\nEND:VCALENDAR\r\n"
    );

    #[test]
    fn outlook_invitation() {
        let c = parse_calendar(INVITE.as_bytes()).unwrap();
        assert_eq!((c.method.as_deref(), c.events.len()), (Some("REQUEST"), 1));
        let e = &c.events[0];
        assert_eq!(e.summary.as_deref(), Some("Совещание по подстанции «Северная»"), "длинная строка склеена");
        assert_eq!(e.location.as_deref(), Some("Переговорная 3"));
        assert_eq!(e.description.as_deref(), Some("Повестка:\n1. Сроки поставки; 2. Монтаж, наладка"), "описание напоминания к событию не относится");
        assert_eq!(e.organizer, Some(MessagePerson { name: Some("Пётр Соколов".into()), email: Some("sokolov@northwind.example".into()) }));
        assert_eq!(e.attendees.iter().map(|a| (a.person.name.as_deref(), a.person.email.as_deref(), a.optional, a.status.as_deref())).collect::<Vec<_>>(), [
            (Some("Смирнова, Анна"), Some("anna@northwind.example"), false, Some("NEEDS-ACTION")),
            (Some("Oleg"), Some("oleg@northwind.example"), true, Some("ACCEPTED")),
        ]);
        assert_eq!(e.recurrence.as_deref(), Some("FREQ=WEEKLY;BYDAY=TU"));
        // Июль — летнее время (+2): 10:00 по Берлину — это 08:00 UTC.
        let (start, end) = (e.start.as_ref().unwrap(), e.end.as_ref().unwrap());
        assert_eq!((start.local.hour, start.all_day, start.tzid.as_deref()), (10, false, Some("W. Europe Standard Time")));
        assert_eq!(start.utc_ms, Some(CivilTime { year: 2026, month: 7, day: 14, hour: 8, minute: 0, second: 0 }.as_utc_ms()));
        assert_eq!(end.utc_ms.unwrap() - start.utc_ms.unwrap(), 90 * 60 * 1000);
        let text = calendar_text(&c);
        assert!(text.starts_with("Встреча: Совещание по подстанции «Северная»\nКогда: 2026-07-14 10:00–11:30 (W. Europe Standard Time)\nГде: Переговорная 3\nОрганизатор: Пётр Соколов <sokolov@northwind.example>\nУчастники: Смирнова, Анна <anna@northwind.example>, Oleg <oleg@northwind.example>\nПовторяется: FREQ=WEEKLY;BYDAY=TU\nПовестка:"), "{text}");
    }

    #[test]
    fn zone_rules_and_time_forms() {
        let event = |body: &str| {
            let text = format!(
                concat!(
                    "BEGIN:VCALENDAR\nBEGIN:VEVENT\n{}\nEND:VEVENT\n",
                    "BEGIN:VTIMEZONE\nTZID:Berlin\nBEGIN:DAYLIGHT\nDTSTART:19810329T020000\nRRULE:FREQ=YEARLY;BYMONTH=3;BYDAY=-1SU\nTZOFFSETTO:+0200\nEND:DAYLIGHT\n",
                    "BEGIN:STANDARD\nDTSTART:19961027T030000\nRRULE:FREQ=YEARLY;BYMONTH=10;BYDAY=-1SU\nTZOFFSETTO:+0100\nEND:STANDARD\nEND:VTIMEZONE\n",
                    "BEGIN:VTIMEZONE\nTZID:Russian Standard Time\nBEGIN:STANDARD\nDTSTART:16010101T000000\nTZOFFSETFROM:+0300\nTZOFFSETTO:+0300\nEND:STANDARD\nEND:VTIMEZONE\n",
                    "BEGIN:VTIMEZONE\nTZID:US\nBEGIN:STANDARD\nDTSTART:20071104T020000\nRRULE:FREQ=YEARLY;BYMONTH=11;BYDAY=1SU\nTZOFFSETTO:-0500\nEND:STANDARD\n",
                    "BEGIN:DAYLIGHT\nDTSTART:20070311T020000\nRRULE:FREQ=YEARLY;BYMONTH=3;BYDAY=2SU\nTZOFFSETTO:-0400\nEND:DAYLIGHT\nEND:VTIMEZONE\nEND:VCALENDAR\n"
                ),
                body
            );
            parse_calendar(text.as_bytes()).unwrap().events.remove(0)
        };
        let hours = |e: &CalendarEvent| e.start.as_ref().and_then(|s| s.utc_ms.map(|ms| (s.local.as_utc_ms() - ms) / 3_600_000));
        // Пояс описан после события; зима и лето, граница перехода — последнее воскресенье.
        assert_eq!(hours(&event("DTSTART;TZID=Berlin:20260115T090000")), Some(1));
        assert_eq!(hours(&event("DTSTART;TZID=Berlin:20260328T120000")), Some(1), "переход — 29 марта");
        assert_eq!(hours(&event("DTSTART;TZID=Berlin:20260329T120000")), Some(2));
        assert_eq!(hours(&event("DTSTART;TZID=Berlin:20261024T120000")), Some(2));
        assert_eq!(hours(&event("DTSTART;TZID=Berlin:20261025T120000")), Some(1), "переход — 25 октября");
        assert_eq!(hours(&event("DTSTART;TZID=Russian Standard Time:20261214T100000")), Some(3));
        assert_eq!(hours(&event("DTSTART;TZID=US:20260310T100000")), Some(-4), "второе воскресенье марта — 8-е");
        assert_eq!(hours(&event("DTSTART;TZID=US:20261101T100000")), Some(-5), "первое воскресенье ноября — 1-е");
        assert_eq!(hours(&event("DTSTART;TZID=US:20060601T100000")), Some(-5), "раньше описанных переходов — зимнее");
        // UTC, пояс не из файла, время без пояса.
        let utc = event("DTSTART:20261214T070000Z\nDTEND:20261214T080000Z");
        assert_eq!((hours(&utc), utc.start.as_ref().unwrap().tzid.as_deref()), (Some(0), None));
        assert_eq!(when_text(utc.start.as_ref().unwrap(), utc.end.as_ref()), "2026-12-14 07:00–08:00 (UTC)");
        let named = event("DTSTART;TZID=Europe/Moscow:20261214T100000");
        assert_eq!((hours(&named), named.start.as_ref().unwrap().tzid.as_deref()), (None, Some("Europe/Moscow")));
        assert_eq!(hours(&event("DTSTART:20261214T100000")), None);
        // Весь день: один день и несколько; конец через длительность.
        let day = event("DTSTART;VALUE=DATE:20261214\nDTEND;VALUE=DATE:20261215");
        assert_eq!((day.start.as_ref().unwrap().all_day, when_text(day.start.as_ref().unwrap(), day.end.as_ref())), (true, "2026-12-14 (весь день)".to_string()));
        let days = event("DTSTART;VALUE=DATE:20261230\nDTEND;VALUE=DATE:20270102");
        assert_eq!(when_text(days.start.as_ref().unwrap(), days.end.as_ref()), "2026-12-30 – 2027-01-01 (весь день)");
        let long = event("DTSTART;TZID=Berlin:20261231T230000\nDURATION:PT1H30M");
        assert_eq!(when_text(long.start.as_ref().unwrap(), long.end.as_ref()), "2026-12-31 23:00 – 2027-01-01 00:30 (Berlin)");
        assert_eq!(long.end.as_ref().unwrap().utc_ms.unwrap() - long.start.as_ref().unwrap().utc_ms.unwrap(), 5_400_000);
        assert_eq!((duration_seconds("P1W"), duration_seconds("P1DT2H"), duration_seconds("PT15M30S"), duration_seconds("1H")), (Some(604_800), Some(93_600), Some(930), None));
    }

    #[test]
    fn cancellation_and_not_a_calendar() {
        let cancel = "BEGIN:VCALENDAR\nMETHOD:CANCEL\nBEGIN:VEVENT\nSUMMARY:Планёрка\nDTSTART:20261214T070000Z\nSTATUS:CANCELLED\nEND:VEVENT\nEND:VCALENDAR\n";
        let c = parse_calendar(cancel.as_bytes()).unwrap();
        assert_eq!(calendar_text(&c), "Отменённая встреча: Планёрка\nКогда: 2026-12-14 07:00 (UTC)\n");
        // В кодировке Windows и без событий.
        let bytes = crate::codepage::encoding(1251).encode("BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nSUMMARY:Приёмка\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n").0.into_owned();
        assert_eq!(parse_calendar(&bytes).unwrap().events[0].summary.as_deref(), Some("Приёмка"));
        assert!(parse_calendar(b"BEGIN:VCALENDAR\nBEGIN:VTODO\nSUMMARY:x\nEND:VTODO\nEND:VCALENDAR\n").unwrap().events.is_empty());
        assert!(parse_calendar(b"BEGIN:VCARD\nFN:x\nEND:VCARD\n").is_none());
        assert!(parse_calendar(b"just text").is_none());
    }
}
