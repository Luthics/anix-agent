//! Pure-stdlib UTC RFC 3339 timestamp & civil calendar helpers shared across workspace crates.

use std::time::{SystemTime, UNIX_EPOCH};

/// Current UTC Unix timestamp in whole seconds.
pub fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Format a UTC Unix timestamp (seconds) as RFC 3339 (`YYYY-MM-DDTHH:MM:SSZ`).
pub fn unix_secs_to_rfc3339(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hh = rem / 3600;
    let mm = (rem % 3600) / 60;
    let ss = rem % 60;
    format!("{year:04}-{month:02}-{day:02}T{hh:02}:{mm:02}:{ss:02}Z")
}

/// Format a UTC Unix timestamp (seconds) as ISO-8601 date (`YYYY-MM-DD`).
pub fn unix_secs_to_date(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}")
}

/// Current UTC timestamp formatted as RFC 3339 (`YYYY-MM-DDTHH:MM:SSZ`).
pub fn now_rfc3339() -> String {
    unix_secs_to_rfc3339(now_unix_secs())
}

/// Parse an RFC 3339 timestamp (`"2026-11-30T04:40:46.123Z"` or `"+08:00"`) into Unix seconds.
pub fn parse_rfc3339_unix(ts: &str) -> Option<i64> {
    let s = ts.trim();
    if s.len() < 19 {
        return None;
    }
    let bytes = s.as_bytes();
    if bytes[4] != b'-' || bytes[7] != b'-' || !matches!(bytes[10], b'T' | b't' | b' ') {
        return None;
    }
    if bytes[13] != b':' || bytes[16] != b':' {
        return None;
    }
    let year: i64 = s[0..4].parse().ok()?;
    let month: u32 = s[5..7].parse().ok()?;
    let day: u32 = s[8..10].parse().ok()?;
    let hour: i64 = s[11..13].parse().ok()?;
    let minute: i64 = s[14..16].parse().ok()?;
    let second: i64 = s[17..19].parse().ok()?;
    if !(1..=12).contains(&month)
        || !(1..=days_in_month(year, month)).contains(&day)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&minute)
        || !(0..=60).contains(&second)
    {
        return None;
    }
    let mut rest = &s[19..];
    if let Some(after_dot) = rest.strip_prefix('.') {
        let digits = after_dot.bytes().take_while(u8::is_ascii_digit).count();
        rest = &after_dot[digits..];
    }
    let tz_offset = if rest.is_empty() || rest.eq_ignore_ascii_case("Z") {
        0i64
    } else {
        i64::from(parse_offset_str(rest)?)
    };
    let days = days_from_civil(year, month, day);
    Some(days * 86_400 + hour * 3600 + minute * 60 + second.min(59) - tz_offset)
}

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

fn parse_offset_str(raw: &str) -> Option<i32> {
    let s = raw.trim();
    let (sign, rest) = if let Some(r) = s.strip_prefix('+') {
        (1, r)
    } else {
        let r = s.strip_prefix('-')?;
        (-1, r)
    };
    let (hh, mm): (i32, i32) = if let Some((h, m)) = rest.split_once(':') {
        (h.parse().ok()?, m.parse().ok()?)
    } else if rest.len() == 4 && rest.bytes().all(|b| b.is_ascii_digit()) {
        (rest[..2].parse().ok()?, rest[2..].parse().ok()?)
    } else {
        (rest.parse().ok()?, 0)
    };
    if !(0..=14).contains(&hh) || !(0..=59).contains(&mm) {
        return None;
    }
    Some(sign * (hh * 3600 + mm * 60))
}

/// Howard Hinnant's exact civil-date -> days-since-1970-01-01 conversion.
pub fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = y - i64::from(m <= 2);
    let era = y.div_euclid(400);
    let yoe = (y - era * 400) as u64;
    let m_adj = if m > 2 { m - 3 } else { m + 9 } as u64;
    let doy = (153 * m_adj + 2) / 5 + u64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

/// Howard Hinnant's exact days-since-1970-01-01 -> `(year, month, day)` conversion.
pub fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (y + i64::from(m <= 2), m as u32, d as u32)
}

/// Parse a human-friendly duration string (`500ms`, `30s`, `5m`, `2h`, `1d`, or bare seconds)
/// into whole positive seconds (sub-second `ms` values round up to whole seconds).
pub fn parse_duration_secs(raw: &str) -> Result<u64, String> {
    let s = raw.trim().to_ascii_lowercase();
    if s.is_empty() {
        return Err("duration must not be empty".to_owned());
    }
    let (num_part, mult) = if let Some(n) = s.strip_suffix("ms") {
        let ms: u64 = n
            .trim()
            .parse()
            .map_err(|_| format!("invalid duration `{raw}`"))?;
        return Ok(ms.saturating_add(999) / 1000);
    } else if let Some(n) = s.strip_suffix('s') {
        (n, 1u64)
    } else if let Some(n) = s.strip_suffix('m') {
        (n, 60u64)
    } else if let Some(n) = s.strip_suffix('h') {
        (n, 3600u64)
    } else if let Some(n) = s.strip_suffix('d') {
        (n, 86_400u64)
    } else {
        (s.as_str(), 1u64)
    };
    let val: u64 = num_part
        .trim()
        .parse()
        .map_err(|_| format!("invalid duration `{raw}` (examples: `30s`, `5m`, `2h`, `1d`)"))?;
    val.checked_mul(mult)
        .filter(|&v| v > 0)
        .ok_or_else(|| format!("duration `{raw}` must be positive and bounded"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_duration_secs_handles_units_and_rejects_invalid() {
        assert_eq!(parse_duration_secs("30").unwrap(), 30);
        assert_eq!(parse_duration_secs("30s").unwrap(), 30);
        assert_eq!(parse_duration_secs("5m").unwrap(), 300);
        assert_eq!(parse_duration_secs("2h").unwrap(), 7200);
        assert_eq!(parse_duration_secs("1d").unwrap(), 86_400);
        assert_eq!(parse_duration_secs("1500ms").unwrap(), 2);
        assert!(parse_duration_secs("0s").is_err());
        assert!(parse_duration_secs("").is_err());
        assert!(parse_duration_secs("abc").is_err());
    }

    #[test]
    fn rfc3339_roundtrip_and_timezone_offsets() {
        assert_eq!(parse_rfc3339_unix("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(unix_secs_to_rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(unix_secs_to_date(0), "1970-01-01");

        let utc = parse_rfc3339_unix("2026-12-15T00:00:00Z").unwrap();
        assert_eq!(parse_rfc3339_unix("2026-12-15T08:00:00+08:00"), Some(utc));
        assert_eq!(
            parse_rfc3339_unix("2026-12-15T08:00:00.987+0800"),
            Some(utc)
        );
        assert_eq!(parse_rfc3339_unix("2026-12-14T19:00:00-05:00"), Some(utc));
        assert_eq!(unix_secs_to_rfc3339(utc), "2026-12-15T00:00:00Z");
        assert_eq!(unix_secs_to_date(utc), "2026-12-15");
    }

    #[test]
    fn rfc3339_validates_leap_years_and_rejects_malformed() {
        assert!(parse_rfc3339_unix("2024-02-29T12:00:00Z").is_some());
        assert!(parse_rfc3339_unix("2025-02-29T12:00:00Z").is_none());
        assert!(parse_rfc3339_unix("2026-04-31T00:00:00Z").is_none());
        assert!(parse_rfc3339_unix("2026-12-15T23:59:60Z").is_some()); // leap second clamped
        assert!(parse_rfc3339_unix("2026-12-15T24:00:00Z").is_none());
        assert!(parse_rfc3339_unix("2026-12-15T00:00:00+25:00").is_none());
        assert!(parse_rfc3339_unix("not-a-timestamp").is_none());
        assert!(parse_rfc3339_unix("").is_none());
    }

    #[test]
    fn civil_calendar_roundtrips_pre_epoch_and_century_boundaries() {
        for (y, m, d) in [
            (1969, 12, 31),
            (1970, 1, 1),
            (2000, 2, 29),
            (2024, 2, 29),
            (2100, 3, 1),
        ] {
            let days = days_from_civil(y, m, d);
            assert_eq!(civil_from_days(days), (y, m, d));
        }
    }
}
