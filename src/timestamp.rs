//! Timestamp parsing and rendering shared by review metadata and S3 history.

use jiff::Timestamp;
use jiff::tz::TimeZone;

/// Parses an RFC 3339 instant, which must carry a UTC offset.
///
/// The parser itself also reads other ISO 8601 and RFC 9557 forms, such as
/// basic dates, omitted seconds, hour-only offsets and time zone annotations.
/// The shape check keeps the accepted grammar to RFC 3339.
pub(crate) fn parse_rfc3339(value: &str) -> Option<Timestamp> {
    if !has_rfc3339_shape(value) {
        return None;
    }
    value.parse().ok()
}

fn has_rfc3339_shape(value: &str) -> bool {
    let bytes = value.as_bytes();
    let separators = bytes.len() >= 20
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && matches!(bytes[10], b'T' | b't' | b' ')
        && bytes[13] == b':'
        && bytes[16] == b':';
    if !separators {
        return false;
    }
    let zulu = matches!(bytes[bytes.len() - 1], b'Z' | b'z');
    let numeric_offset = bytes.len() >= 25
        && matches!(bytes[bytes.len() - 6], b'+' | b'-')
        && bytes[bytes.len() - 3] == b':';
    zulu || numeric_offset
}

/// Whether an RFC 3339 expiration has passed, or `None` when it is invalid.
///
/// The last day of year 9999 lies outside the representable instants, yet
/// credential helpers use it to mean "never expires", so a well-formed
/// year-9999 value that only fails for its range has not passed.
pub(crate) fn rfc3339_has_passed(value: &str) -> Option<bool> {
    if let Some(instant) = parse_rfc3339(value) {
        return Some(instant <= Timestamp::now());
    }
    let never = has_rfc3339_shape(value)
        && value.starts_with("9999-")
        && value[..19].parse::<jiff::civil::DateTime>().is_ok();
    never.then_some(false)
}

/// The current local time as a task timestamp, `YYYYMMDD-HHMMSS`.
///
/// A `TZ` value that names no time zone falls back to the system's
/// configured zone, and only then to UTC.
pub(crate) fn local_task_timestamp() -> String {
    let zone = TimeZone::try_system()
        .or_else(|_| TimeZone::try_system_with_tz_env(None))
        .unwrap_or(TimeZone::UTC);
    Timestamp::now()
        .to_zoned_datetime(zone)
        .strftime("%Y%m%d-%H%M%S")
        .to_string()
}

pub(crate) fn is_rfc3339(value: &str) -> bool {
    parse_rfc3339(value).is_some()
}

/// Renders an instant in UTC as Python's `datetime.isoformat` does: whole
/// seconds, six fractional digits only for nonzero microseconds, and a
/// `+00:00` offset. Published receipts compare these bytes exactly.
pub(crate) fn utc_isoformat(instant: Timestamp) -> String {
    let date = instant.to_zoned_datetime(TimeZone::UTC).datetime();
    let mut result = date.strftime("%Y-%m-%dT%H:%M:%S").to_string();
    let micros = date.subsec_nanosecond() / 1_000;
    if micros != 0 {
        result.push_str(&format!(".{micros:06}"));
    }
    result.push_str("+00:00");
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc3339_requires_a_complete_instant_with_an_offset() {
        for valid in [
            "2026-07-12T12:00:00Z",
            "2026-07-12T12:00:00+00:00",
            "2026-07-12T20:00:00.123456+08:00",
            "2026-07-12 12:00:00Z",
            "2026-07-12t12:00:00z",
            "2026-07-12T12:00:00.123456789-07:00",
        ] {
            assert!(is_rfc3339(valid), "{valid}");
        }
        for invalid in [
            "",
            "2026-07-12",
            "2026-07-12T12:00:00",
            "2026-13-12T12:00:00Z",
            "2026-07-12T25:00:00Z",
            "not a timestamp",
            "2026-07-12T12:00Z",
            "20260712T120000Z",
            "2026-07-12T12:00:00+08",
            "2026-07-12T12:00:00+0800",
            "2026-07-12T12:00:00+08:00[Asia/Shanghai]",
            "2026-07-12T12:00:00Z[UTC]",
            "2026-02-30T12:00:00Z",
        ] {
            assert!(!is_rfc3339(invalid), "{invalid}");
        }
    }

    #[test]
    fn expiration_accepts_a_never_expiring_sentinel() {
        assert_eq!(rfc3339_has_passed("2000-01-01T00:00:00Z"), Some(true));
        assert_eq!(rfc3339_has_passed("9999-01-01T00:00:00Z"), Some(false));
        assert_eq!(rfc3339_has_passed("9999-12-31T23:59:59Z"), Some(false));
        assert_eq!(rfc3339_has_passed("9999-12-31T23:59:59+00:00"), Some(false));
        assert_eq!(rfc3339_has_passed("9999-13-31T23:59:59Z"), None);
        assert_eq!(rfc3339_has_passed("9999-12-31"), None);
        assert_eq!(rfc3339_has_passed("never"), None);
    }

    #[test]
    fn local_task_timestamp_is_a_valid_task_timestamp() {
        let timestamp = local_task_timestamp();
        assert!(
            crate::manifest::validate_task_timestamp(&timestamp).is_ok(),
            "{timestamp}"
        );
    }

    #[test]
    fn utc_isoformat_matches_the_historical_receipt_bytes() {
        let render = |value: &str| utc_isoformat(parse_rfc3339(value).unwrap());
        assert_eq!(render("2026-07-12T12:00:00Z"), "2026-07-12T12:00:00+00:00");
        assert_eq!(
            render("2026-07-12T20:00:00+08:00"),
            "2026-07-12T12:00:00+00:00"
        );
        assert_eq!(
            render("2026-07-12T12:00:00.5Z"),
            "2026-07-12T12:00:00.500000+00:00"
        );
        assert_eq!(
            render("2026-07-12T12:00:00.000001999Z"),
            "2026-07-12T12:00:00.000001+00:00"
        );
        // Sub-microsecond precision alone renders as whole seconds.
        assert_eq!(
            render("2026-07-12T12:00:00.000000999Z"),
            "2026-07-12T12:00:00+00:00"
        );
    }
}
