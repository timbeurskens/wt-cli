//! Time formatting on top of [`jiff`].

use jiff::Timestamp;
use jiff::tz::TimeZone;

const MINUTE: i64 = 60;
const HOUR: i64 = 60 * MINUTE;
const DAY: i64 = 24 * HOUR;
const WEEK: i64 = 7 * DAY;
const MONTH: i64 = 30 * DAY;
const YEAR: i64 = 365 * DAY;

/// Current unix time in seconds (`jiff::Timestamp::now()`).
pub fn now() -> i64 {
    Timestamp::now().as_second()
}

/// Compact single-unit relative age of `then` as seen at `now`:
/// `<60s` → "now", then "5m", "3h", "2d", "3w", "4mo", "2y" (floor of
/// each unit: 60s, 60m, 24h, 7d, 30d, 365d). Future timestamps → "now".
pub fn relative(now: i64, then: i64) -> String {
    let age = now.saturating_sub(then);
    let (unit, suffix) = match age {
        i64::MIN..MINUTE => return "now".to_owned(),
        MINUTE..HOUR => (MINUTE, "m"),
        HOUR..DAY => (HOUR, "h"),
        DAY..WEEK => (DAY, "d"),
        WEEK..MONTH => (WEEK, "w"),
        MONTH..YEAR => (MONTH, "mo"),
        YEAR.. => (YEAR, "y"),
    };
    format!("{}{suffix}", age / unit)
}

/// Compact duration of `secs` seconds, e.g. `45s`, `3m 12s`, `1h 5m 3s`
/// (jiff's friendly format); negative values count as zero.
pub fn duration(secs: i64) -> String {
    format!("{:#}", jiff::SignedDuration::from_secs(secs.max(0)))
}

/// Calendar date `YYYY-MM-DD` of a unix timestamp in the system time zone
/// (via `jiff`); falls back to UTC if the zone is unavailable, and to `"?"`
/// for out-of-range timestamps.
pub fn date(ts: i64) -> String {
    let tz = TimeZone::try_system().unwrap_or(TimeZone::UTC);
    date_in(ts, &tz)
}

/// [`date`] in an explicit time zone.
pub fn date_in(ts: i64, tz: &TimeZone) -> String {
    Timestamp::from_second(ts)
        .map_or_else(|_| "?".to_owned(), |t| tz.to_datetime(t).date().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_700_000_000;

    fn ago(secs: i64) -> String {
        relative(NOW, NOW - secs)
    }

    #[test]
    fn now_is_plausible() {
        assert!(now() > NOW);
    }

    #[test]
    fn durations() {
        assert_eq!(duration(0), "0s");
        assert_eq!(duration(45), "45s");
        assert_eq!(duration(192), "3m 12s");
        assert_eq!(duration(3903), "1h 5m 3s");
        assert_eq!(duration(-5), "0s");
    }

    #[test]
    fn seconds_are_now() {
        assert_eq!(ago(0), "now");
        assert_eq!(ago(59), "now");
    }

    #[test]
    fn unit_boundaries() {
        let cases = [
            (60, "1m"),
            (HOUR - 1, "59m"),
            (HOUR, "1h"),
            (DAY - 1, "23h"),
            (DAY, "1d"),
            (WEEK - 1, "6d"),
            (WEEK, "1w"),
            (MONTH - 1, "4w"),
            (MONTH, "1mo"),
            (YEAR - 1, "12mo"),
            (YEAR, "1y"),
            (10 * YEAR + 5, "10y"),
        ];
        for (secs, want) in cases {
            assert_eq!(ago(secs), want, "{secs}s");
        }
    }

    #[test]
    fn future_is_now() {
        assert_eq!(relative(NOW, NOW + 1), "now");
        assert_eq!(relative(NOW, NOW + 10 * YEAR), "now");
    }

    #[test]
    fn extreme_values_do_not_overflow() {
        assert_eq!(relative(i64::MIN, i64::MAX), "now");
        assert!(relative(i64::MAX, i64::MIN).ends_with('y'));
    }

    #[test]
    fn date_of_known_timestamps_in_utc() {
        let utc = TimeZone::UTC;
        assert_eq!(date_in(0, &utc), "1970-01-01");
        assert_eq!(date_in(NOW, &utc), "2023-11-14");
        assert_eq!(date_in(951_782_400, &utc), "2000-02-29");
        assert_eq!(date_in(-1, &utc), "1969-12-31");
    }

    #[test]
    fn date_respects_zone() {
        // 2023-11-14T22:13:20Z is already the 15th at UTC+5.
        let plus5 = TimeZone::fixed(jiff::tz::offset(5));
        assert_eq!(date_in(NOW, &plus5), "2023-11-15");
    }

    #[test]
    fn out_of_range_is_question_mark() {
        assert_eq!(date_in(i64::MAX, &TimeZone::UTC), "?");
        assert_eq!(date(i64::MIN), "?");
    }

    #[test]
    fn system_date_has_iso_shape() {
        let d = date(NOW);
        assert_eq!(d.len(), 10, "{d}");
        assert!(d.starts_with("2023-11-1"), "{d}");
    }
}
