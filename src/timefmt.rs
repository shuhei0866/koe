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

use jiff::{tz::TimeZone, Timestamp, ZonedDateTime};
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
}
