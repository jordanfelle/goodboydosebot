//! Local wall-clock times to UTC instants, DST-aware.

use chrono::{DateTime, Duration, LocalResult, NaiveDate, NaiveTime, TimeZone, Utc};
use chrono_tz::Tz;

/// The UTC instant of `time` on local `date` in `tz`.
/// - Normal time: itself.
/// - Repeated hour (clocks go back): the first occurrence, so a slot fires once.
/// - Skipped hour (clocks go forward): the first valid minute after the gap.
pub fn slot_utc(date: NaiveDate, time: NaiveTime, tz: Tz) -> Option<DateTime<Utc>> {
    let naive = date.and_time(time);
    match tz.from_local_datetime(&naive) {
        LocalResult::Single(dt) => Some(dt.with_timezone(&Utc)),
        LocalResult::Ambiguous(first, _) => Some(first.with_timezone(&Utc)),
        LocalResult::None => {
            let mut n = naive;
            for _ in 0..180 {
                n += Duration::minutes(1);
                if let LocalResult::Single(dt) | LocalResult::Ambiguous(dt, _) =
                    tz.from_local_datetime(&n)
                {
                    return Some(dt.with_timezone(&Utc));
                }
            }
            None
        }
    }
}

/// The first slot instant strictly after `after` for a daily local `time`.
pub fn next_slot_after(time: NaiveTime, tz: Tz, after: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let start = after.with_timezone(&tz).date_naive() - Duration::days(1);
    (0..4)
        .filter_map(|i| slot_utc(start + Duration::days(i), time, tz))
        .find(|s| *s > after)
}

/// Parses "H:MM" / "HH:MM" (24 h).
pub fn parse_hhmm(s: &str) -> Option<NaiveTime> {
    let (h, m) = s.trim().split_once(':')?;
    if h.is_empty() || h.len() > 2 || m.len() != 2 {
        return None;
    }
    NaiveTime::from_hms_opt(h.parse().ok()?, m.parse().ok()?, 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono_tz::{America::New_York, Europe::Amsterdam};

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }
    fn hm(h: u32, m: u32) -> NaiveTime {
        NaiveTime::from_hms_opt(h, m, 0).unwrap()
    }

    #[test]
    fn normal_day() {
        // Amsterdam is UTC+1 in winter.
        let s = slot_utc(d(2026, 1, 10), hm(7, 0), Amsterdam).unwrap();
        assert_eq!(s.to_rfc3339(), "2026-01-10T06:00:00+00:00");
    }

    #[test]
    fn spring_forward_gap_fires_at_first_valid_minute() {
        // 2026-03-08 02:30 does not exist in New York (02:00 -> 03:00).
        let s = slot_utc(d(2026, 3, 8), hm(2, 30), New_York).unwrap();
        assert_eq!(s.to_rfc3339(), "2026-03-08T07:00:00+00:00"); // 03:00 EDT
    }

    #[test]
    fn fall_back_repeated_hour_fires_once_at_first_occurrence() {
        // 2026-11-01 01:30 happens twice in New York; take the EDT one.
        let s = slot_utc(d(2026, 11, 1), hm(1, 30), New_York).unwrap();
        assert_eq!(s.to_rfc3339(), "2026-11-01T05:30:00+00:00");
    }

    #[test]
    fn dst_change_keeps_local_time() {
        // 07:00 in Amsterdam the day before and after the March change is a different UTC hour.
        let before = slot_utc(d(2026, 3, 28), hm(7, 0), Amsterdam).unwrap();
        let after = slot_utc(d(2026, 3, 29), hm(7, 0), Amsterdam).unwrap();
        assert_eq!(before.to_rfc3339(), "2026-03-28T06:00:00+00:00");
        assert_eq!(after.to_rfc3339(), "2026-03-29T05:00:00+00:00");
    }

    #[test]
    fn next_slot_is_strictly_after() {
        let at = slot_utc(d(2026, 1, 10), hm(7, 0), Amsterdam).unwrap();
        let n = next_slot_after(hm(7, 0), Amsterdam, at).unwrap();
        assert_eq!(n.to_rfc3339(), "2026-01-11T06:00:00+00:00");
        let before = at - Duration::seconds(1);
        assert_eq!(next_slot_after(hm(7, 0), Amsterdam, before).unwrap(), at);
    }

    #[test]
    fn parses_times() {
        assert_eq!(parse_hhmm("7:05"), Some(hm(7, 5)));
        assert_eq!(parse_hhmm("07:05"), Some(hm(7, 5)));
        assert_eq!(parse_hhmm("23:59"), Some(hm(23, 59)));
        for bad in ["24:00", "7:5", "7", "ab:cd", "", "7:60", ":30"] {
            assert_eq!(parse_hhmm(bad), None, "{bad}");
        }
    }
}
