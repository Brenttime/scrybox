//! Timestamp helpers: `new Date(ms).toISOString()` parity and the
//! priceHelpers.parseSqliteUtc port (fixed civil-calendar math, no chrono).

/// `new Date(ms).toISOString()` — UTC, ms precision: YYYY-MM-DDTHH:MM:SS.sssZ
/// (civil-from-days algorithm; no calendar dependency needed for a fixed
/// proleptic-Gregorian conversion).
pub(crate) fn iso_utc_ms(ms: i64) -> String {
    let days = ms.div_euclid(86_400_000);
    let rem = ms.rem_euclid(86_400_000);
    let (hour, rem) = (rem / 3_600_000, rem % 3_600_000);
    let (minute, rem) = (rem / 60_000, rem % 60_000);
    let (sec, milli) = (rem / 1000, rem % 1000);
    // Days since 1970-01-01 → y-m-d (Howard Hinnant's civil algorithm).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { year + 1 } else { year };
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{sec:02}.{milli:03}Z")
}

/// `priceHelpers.parseSqliteUtc`, ported for the formats SQLite produces. The
/// /stats body itself never runs `added_at` through it (rows go out raw — see
/// stats.js line 252, the map only applies applyProxyRarity + resolveCardPrice),
/// but /stats/history/networth do and the unit tests pin the semantics:
/// falsy → invalid date; Z / ±HH:MM suffix → absolute instant; bare
/// 'YYYY-MM-DD HH:MM:SS' → UTC (the function itself appends 'Z', so it is TZ
/// independent — the container is TZ=UTC anyway).
pub fn parse_sqlite_utc(s: &str) -> Option<f64> {
    if s.is_empty() {
        return None; // new Date(NaN)
    }
    let ends_tz = s.ends_with('Z')
        || (s.len() >= 6 && {
            let t = &s[s.len() - 6..];
            matches!(t.as_bytes()[0], b'+' | b'-') && t.as_bytes()[3] == b':'
        });
    if ends_tz {
        // new Date(str) on an ISO string with an explicit zone.
        return chrono_free_parse_iso(s);
    }
    // new Date(str.replace(' ', 'T') + 'Z'): naive → UTC.
    let replaced = s.replacen(' ', "T", 1);
    chrono_free_parse_iso(&format!("{replaced}Z"))
}

/// Minimal ISO-8601 parser for the shapes above: YYYY-MM-DDTHH:MM:SS(.sss)?Z
/// or with a ±HH:MM suffix. Returns epoch ms as f64, None on NaN (JS's
/// Invalid Date). Deliberately strict like `new Date()` on these inputs.
fn chrono_free_parse_iso(s: &str) -> Option<f64> {
    let (body, offset_ms) = if let Some(stripped) = s.strip_suffix('Z') {
        (stripped, 0i64)
    } else if s.len() >= 6
        && matches!(s.as_bytes()[s.len() - 6], b'+' | b'-')
        && s.as_bytes()[s.len() - 3] == b':'
    {
        let (b, tz) = s.split_at(s.len() - 6);
        let sign: i64 = if tz.as_bytes()[0] == b'-' { -1 } else { 1 };
        let hh: i64 = tz[1..3].parse().ok()?;
        let mm: i64 = tz[4..6].parse().ok()?;
        (b, sign * (hh * 3_600_000 + mm * 60_000))
    } else {
        return None;
    };
    let bytes = body.as_bytes();
    if bytes.len() < 19
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || bytes[10] != b'T'
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }
    let num = |a: usize, b: usize| body[a..b].parse::<i64>().ok();
    let (y, mo, d) = (num(0, 4)?, num(5, 7)?, num(8, 10)?);
    let (h, mi, se) = (num(11, 13)?, num(14, 16)?, num(17, 19)?);
    // Out-of-range fields make `new Date()` Invalid (NaN) — reject likewise.
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || se > 59 {
        return None;
    }
    let mut milli = 0i64;
    if bytes.len() > 19 {
        if bytes[19] != b'.' {
            return None;
        }
        let digits: String = body[20..]
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        if digits.is_empty() || digits.len() + 20 != body.len() {
            return None;
        }
        milli = digits.parse::<i64>().ok()?;
        match digits.len() {
            1 => milli *= 100,
            2 => milli *= 10,
            3 => {}
            _ => {
                // new Date keeps sub-ms digits in the ms field as a fraction;
                // this route's data never has them.
                milli += digits[3..].parse::<f64>().ok()? as i64
                    / 10f64.powi((digits.len() - 3) as i32 - 1).max(1.0) as i64;
            }
        }
    }
    // days from civil (inverse of iso_utc_ms' algorithm).
    let y0 = if mo <= 2 { y - 1 } else { y };
    let era = if y0 >= 0 { y0 } else { y0 - 399 } / 400;
    let yoe = y0 - era * 400;
    let mp = if mo > 2 { mo - 3 } else { mo + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(
        days as f64 * 86_400_000.0
            + (h * 3_600_000 + mi * 60_000 + se * 1000 + milli - offset_ms) as f64,
    )
}

#[cfg(test)]
mod time_tests {
    use super::*;

    #[test]
    fn parse_sqlite_utc_formats() {
        // Z-suffixed ISO (the toISOString shape).
        assert_eq!(
            parse_sqlite_utc("2026-01-01T00:00:00.000Z"),
            Some(1_767_225_600_000.0)
        );
        // SQLite space-separated naive → treated as UTC (parseSqliteUtc
        // appends 'Z' itself, so container TZ is irrelevant).
        assert_eq!(
            parse_sqlite_utc("2026-01-01 00:00:00"),
            Some(1_767_225_600_000.0)
        );
        // Fractional seconds + offset suffix.
        assert_eq!(
            parse_sqlite_utc("2026-01-01T01:00:00.000+01:00"),
            Some(1_767_225_600_000.0)
        );
        assert_eq!(
            parse_sqlite_utc("2026-01-01T00:00:00.500Z"),
            Some(1_767_225_600_500.0)
        );
        // Falsy → invalid date (new Date(NaN)).
        assert_eq!(parse_sqlite_utc(""), None);
        // Garbage → invalid date.
        assert_eq!(parse_sqlite_utc("not a date"), None);
        assert_eq!(parse_sqlite_utc("2026-13-45T99:99:99Z"), None);
    }

    #[test]
    fn iso_utc_ms_round_trips_todate_isostring() {
        assert_eq!(iso_utc_ms(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(iso_utc_ms(1_767_225_600_000), "2026-01-01T00:00:00.000Z");
        assert_eq!(iso_utc_ms(1_767_225_600_123), "2026-01-01T00:00:00.123Z");
        // Leap-day and pre-epoch (Node: new Date(-1).toISOString()).
        assert_eq!(iso_utc_ms(1_709_172_000_000), "2024-02-29T02:00:00.000Z");
        assert_eq!(iso_utc_ms(-1), "1969-12-31T23:59:59.999Z");
        // Fixed offset sanity (new Date(Date.now() - 7*864e5) shape).
        assert_eq!(iso_utc_ms(951_782_400_000), "2000-02-29T00:00:00.000Z");
    }
}
