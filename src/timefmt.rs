//! Timestamp spellings that koe writes to files other programs and people read.
//!
//! The history export, `history.jsonl` and the meeting Markdown frontmatter all carry RFC 3339
//! timestamps. These helpers keep the spelling koe has always produced, so changing the time
//! library does not change those files:
//!
//! - The fractional second is left out when it is zero. Otherwise it has 3, 6 or 9 digits.
//! - JSON writes UTC with a `Z` suffix and CSV writes it as `+00:00`.
//! - A local time keeps its numeric offset (`+09:00`) and gets no `[Asia/Tokyo]` suffix.
//!
//! The meeting list sorts the `started_at` text itself, so keeping the spelling also keeps old
//! and new files in the same order.
//!
//! The history screen is the one place that shows an instant to a person. It shows local time,
//! and reads the days typed into its date filter as local days ([`display`] and [`day_bound`]).
//! Both take the time zone as an argument, so tests do not depend on the machine they run on.

use jiff::{civil::Date, tz::TimeZone, Timestamp, ZonedDateTime};
use serde::{Deserialize, Deserializer, Serializer};

/// The strftime directive for the fractional second, including its leading dot.
fn fraction(subsec_nanosecond: i32) -> &'static str {
    match subsec_nanosecond {
        0 => "",
        n if n % 1_000_000 == 0 => "%.3f",
        n if n % 1_000 == 0 => "%.6f",
        _ => "%.9f",
    }
}

/// Formats `zdt` as RFC 3339 with its own numeric offset, e.g. `2026-11-29T14:00:12+09:00`.
pub fn rfc3339(zdt: &ZonedDateTime) -> String {
    let format = format!("%Y-%m-%dT%H:%M:%S{}%:z", fraction(zdt.subsec_nanosecond()));
    zdt.strftime(&format).to_string()
}

/// Formats an instant as RFC 3339 in UTC with a `+00:00` offset.
pub fn rfc3339_utc(timestamp: Timestamp) -> String {
    rfc3339(&timestamp.to_zoned_datetime(TimeZone::UTC))
}

/// Formats an instant as RFC 3339 in UTC with a `Z` suffix.
fn rfc3339_zulu(timestamp: Timestamp) -> String {
    let zdt = timestamp.to_zoned_datetime(TimeZone::UTC);
    let format = format!("%Y-%m-%dT%H:%M:%S{}Z", fraction(zdt.subsec_nanosecond()));
    zdt.strftime(&format).to_string()
}

/// Formats an instant for the history screen: the date and time in `tz`, to the second,
/// e.g. `2026-12-16 23:13:50`.
pub fn display(timestamp: Timestamp, tz: &TimeZone) -> String {
    timestamp
        .to_zoned_datetime(tz.clone())
        .strftime("%Y-%m-%d %H:%M:%S")
        .to_string()
}

/// Reads a day typed as `YYYY-MM-DD` in the history date filter as a day in `tz`.
///
/// It returns the first instant of that day, or its last instant when `end_of_day` is true, so
/// the range between the two holds exactly the entries that [`display`] shows under that date.
/// Empty or invalid input gives `None`.
pub fn day_bound(input: &str, end_of_day: bool, tz: &TimeZone) -> Option<Timestamp> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    let date = Date::strptime("%Y-%m-%d", trimmed).ok()?;
    if !end_of_day {
        return Some(date.to_zoned_datetime(tz.clone()).ok()?.timestamp());
    }
    // One nanosecond before the next day starts. A fixed 23:59:59 would drop the fraction of the
    // last second, and on a 25-hour day (a daylight saving change at midnight) the last hour.
    let next_start = date
        .tomorrow()
        .ok()?
        .to_zoned_datetime(tz.clone())
        .ok()?
        .timestamp();
    Timestamp::new(next_start.as_second() - 1, 999_999_999).ok()
}

/// serde adapter for a UTC [`Timestamp`], used as `#[serde(with = "crate::timefmt::utc_z")]`.
///
/// It writes the spelling above and reads any RFC 3339 string.
pub mod utc_z {
    use super::*;

    pub fn serialize<S: Serializer>(
        timestamp: &Timestamp,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&rfc3339_zulu(*timestamp))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Timestamp, D::Error> {
        Timestamp::deserialize(deserializer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Serialize;

    fn ts(s: &str) -> Timestamp {
        s.parse().unwrap()
    }

    /// Instant, then its UTC spelling for CSV (`+00:00`) and for JSON (`Z`).
    const FRACTION_CASES: [(&str, &str, &str); 7] = [
        (
            "2026-12-16T12:34:56Z",
            "2026-12-16T12:34:56+00:00",
            "2026-12-16T12:34:56Z",
        ),
        (
            "2026-12-16T12:34:56.5Z",
            "2026-12-16T12:34:56.500+00:00",
            "2026-12-16T12:34:56.500Z",
        ),
        (
            "2026-12-16T12:34:56.120Z",
            "2026-12-16T12:34:56.120+00:00",
            "2026-12-16T12:34:56.120Z",
        ),
        (
            "2026-12-16T12:34:56.0005Z",
            "2026-12-16T12:34:56.000500+00:00",
            "2026-12-16T12:34:56.000500Z",
        ),
        (
            "2026-12-16T12:34:56.789012Z",
            "2026-12-16T12:34:56.789012+00:00",
            "2026-12-16T12:34:56.789012Z",
        ),
        (
            "2026-12-16T12:34:56.000000001Z",
            "2026-12-16T12:34:56.000000001+00:00",
            "2026-12-16T12:34:56.000000001Z",
        ),
        (
            "2026-12-16T12:34:56.789012345Z",
            "2026-12-16T12:34:56.789012345+00:00",
            "2026-12-16T12:34:56.789012345Z",
        ),
    ];

    #[test]
    fn test_rfc3339_utc_uses_numeric_offset_and_0_3_6_or_9_digits() {
        for (input, csv, _) in FRACTION_CASES {
            assert_eq!(rfc3339_utc(ts(input)), csv, "input {input}");
        }
    }

    #[test]
    fn test_rfc3339_zulu_uses_z_and_0_3_6_or_9_digits() {
        for (input, _, json) in FRACTION_CASES {
            assert_eq!(rfc3339_zulu(ts(input)), json, "input {input}");
        }
    }

    #[test]
    fn test_rfc3339_keeps_the_numeric_offset_of_the_value() {
        let instant = ts("2026-11-29T05:00:12Z");
        for (seconds, expected) in [
            (9 * 3600, "2026-11-29T14:00:12+09:00"),
            (-(3 * 3600 + 30 * 60), "2026-11-29T01:30:12-03:30"),
            (5 * 3600 + 45 * 60, "2026-11-29T10:45:12+05:45"),
            (0, "2026-11-29T05:00:12+00:00"),
        ] {
            let offset = jiff::tz::Offset::from_seconds(seconds).unwrap();
            let zdt = instant.to_zoned_datetime(TimeZone::fixed(offset));
            assert_eq!(rfc3339(&zdt), expected);
        }
    }

    #[test]
    fn test_rfc3339_has_no_time_zone_name_suffix() {
        let zdt = ts("2026-11-29T05:00:12.25Z").in_tz("Asia/Tokyo").unwrap();
        assert_eq!(rfc3339(&zdt), "2026-11-29T14:00:12.250+09:00");
    }

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Wrapper {
        #[serde(with = "utc_z")]
        at: Timestamp,
    }

    #[test]
    fn test_utc_z_roundtrips_the_json_spelling_byte_for_byte() {
        for (input, _, json) in FRACTION_CASES {
            let line = format!(r#"{{"at":"{json}"}}"#);
            let parsed: Wrapper = serde_json::from_str(&line).unwrap();
            assert_eq!(parsed.at, ts(input), "input {input}");
            assert_eq!(serde_json::to_string(&parsed).unwrap(), line);
        }
    }

    #[test]
    fn test_utc_z_reads_other_rfc3339_spellings() {
        for line in [
            r#"{"at":"2026-12-16T12:34:56.5Z"}"#,
            r#"{"at":"2026-12-16T12:34:56.5+00:00"}"#,
            r#"{"at":"2026-12-16T21:34:56.500+09:00"}"#,
        ] {
            let parsed: Wrapper = serde_json::from_str(line).unwrap();
            assert_eq!(parsed.at, ts("2026-12-16T12:34:56.5Z"), "line {line}");
        }
    }

    fn zone(hours: i8) -> TimeZone {
        TimeZone::fixed(jiff::tz::offset(hours))
    }

    /// A zone whose daylight saving time starts and ends at midnight, as Brazil's used to.
    /// 2026-11-01 skips 00:00-01:00 (a 23-hour day) and 2027-02-20 repeats 23:00-24:00 (25 hours).
    fn midnight_dst_zone() -> TimeZone {
        TimeZone::posix("<-03>3<-02>,M11.1.0/0,M2.3.0/0").unwrap()
    }

    #[test]
    fn test_display_shows_the_time_in_the_given_zone_to_the_second() {
        let instant = ts("2026-12-16T14:13:50.789Z");
        assert_eq!(display(instant, &TimeZone::UTC), "2026-12-16 14:13:50");
        assert_eq!(display(instant, &zone(9)), "2026-12-16 23:13:50");
        assert_eq!(display(instant, &zone(-5)), "2026-12-16 09:13:50");
        // The date moves with the zone, not only the hour.
        assert_eq!(
            display(ts("2026-12-16T15:30:00Z"), &zone(9)),
            "2026-12-17 00:30:00"
        );
    }

    #[test]
    fn test_day_bound_reads_the_day_in_the_given_zone() {
        assert_eq!(
            day_bound("2026-12-16", false, &zone(9)),
            Some(ts("2026-12-15T15:00:00Z"))
        );
        assert_eq!(
            day_bound("2026-12-16", true, &zone(9)),
            Some(ts("2026-12-16T14:59:59.999999999Z"))
        );
        assert_eq!(
            day_bound("2026-12-16", false, &TimeZone::UTC),
            Some(ts("2026-12-16T00:00:00Z"))
        );
        assert_eq!(
            day_bound("2026-12-16", true, &TimeZone::UTC),
            Some(ts("2026-12-16T23:59:59.999999999Z"))
        );
    }

    #[test]
    fn test_day_bound_ignores_surrounding_whitespace_and_accepts_unpadded_dates() {
        assert_eq!(
            day_bound("  2026-12-16\t", false, &TimeZone::UTC),
            Some(ts("2026-12-16T00:00:00Z"))
        );
        assert_eq!(
            day_bound("2026-1-5", false, &TimeZone::UTC),
            Some(ts("2026-01-05T00:00:00Z"))
        );
    }

    #[test]
    fn test_day_bound_selects_the_entries_whose_shown_date_is_that_day() {
        let tokyo = zone(9);
        let from = day_bound("2026-12-16", false, &tokyo).unwrap();
        let to = day_bound("2026-12-16", true, &tokyo).unwrap();
        for (instant, on_the_16th) in [
            ("2026-12-15T14:59:59.999999999Z", false), // 23:59:59 on the 15th in Japan
            ("2026-12-15T15:00:00Z", true),            // 00:00:00 on the 16th
            ("2026-12-16T03:00:00Z", true),            // noon
            ("2026-12-16T14:59:59.999999999Z", true),  // the last instant of the 16th
            ("2026-12-16T15:00:00Z", false),           // 00:00:00 on the 17th
        ] {
            let instant = ts(instant);
            assert_eq!(
                from <= instant && instant <= to,
                on_the_16th,
                "instant {instant}"
            );
            assert_eq!(
                display(instant, &tokyo).starts_with("2026-12-16"),
                on_the_16th,
                "instant {instant}"
            );
        }
    }

    #[test]
    fn test_day_bound_follows_days_that_are_23_or_25_hours_long() {
        let tz = midnight_dst_zone();
        // 2026-11-01 has no 00:00-01:00, so the day starts at the transition.
        assert_eq!(
            day_bound("2026-11-01", false, &tz),
            Some(ts("2026-11-01T03:00:00Z"))
        );
        assert_eq!(
            day_bound("2026-11-01", true, &tz),
            Some(ts("2026-11-02T01:59:59.999999999Z"))
        );
        // 2027-02-20 has 23:00-24:00 twice, and its last instant is after the second pass.
        assert_eq!(
            day_bound("2027-02-20", false, &tz),
            Some(ts("2027-02-20T02:00:00Z"))
        );
        assert_eq!(
            day_bound("2027-02-20", true, &tz),
            Some(ts("2027-02-21T02:59:59.999999999Z"))
        );
    }

    #[test]
    fn test_day_bound_leaves_no_gap_or_overlap_between_consecutive_days() {
        let tz = midnight_dst_zone();
        for (day, next_day) in [
            ("2026-10-31", "2026-11-01"),
            ("2026-11-01", "2026-11-02"),
            ("2027-02-20", "2027-02-21"),
            ("2026-12-16", "2026-12-17"),
        ] {
            let last = day_bound(day, true, &tz).unwrap();
            let next_first = day_bound(next_day, false, &tz).unwrap();
            assert_eq!(last.as_second() + 1, next_first.as_second(), "{day}");
            assert_eq!(last.subsec_nanosecond(), 999_999_999, "{day}");
        }
    }

    #[test]
    fn test_day_bound_rejects_empty_and_invalid_input() {
        for input in [
            "",
            "   ",
            "2026-02-30",
            "2026-13-01",
            "2026/12/16",
            "2026-12-16 10:00",
            "tomorrow",
        ] {
            for end_of_day in [false, true] {
                assert_eq!(
                    day_bound(input, end_of_day, &TimeZone::UTC),
                    None,
                    "input {input:?}"
                );
            }
        }
    }
}
