//! Дни от начала эпохи и дата по календарю — без часовых поясов: даты в шапке собираемого письма и
//! в файлах календаря.

/// Дата (год, месяц, день) по числу дней от 1 января 1970 года.
pub(crate) fn from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

/// Число дней от 1 января 1970 года до даты.
pub(crate) fn to_days(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// День недели: 0 — понедельник.
pub(crate) fn weekday(days: i64) -> i64 {
    (days + 3).rem_euclid(7)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn days_and_dates() {
        assert_eq!((from_days(0), to_days(1970, 1, 1), weekday(0)), ((1970, 1, 1), 0, 3));
        assert_eq!((from_days(20_776), to_days(2026, 11, 19), weekday(20_776)), ((2026, 11, 19), 20_776, 3));
        assert_eq!((from_days(to_days(2024, 2, 29)), from_days(to_days(1601, 1, 1))), ((2024, 2, 29), (1601, 1, 1)));
        assert_eq!(weekday(to_days(2026, 12, 14)), 0);
    }
}
