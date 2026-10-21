/// Format signed Unix epoch milliseconds like ECMAScript
/// `new Date(epoch_ms).toISOString()` for the four-digit years the engine
/// writes: UTC, three fractional digits, and `Z`.
pub fn iso_ms_utc(epoch_ms: i64) -> String {
    let seconds = epoch_ms.div_euclid(1000);
    let millis = epoch_ms.rem_euclid(1000) as u32;
    iso_utc_parts(seconds, millis)
}

/// Format a Unix second plus its nonnegative millisecond fraction. Kept
/// separate so `SystemTime` callers retain their wider seconds representation
/// instead of narrowing the whole duration to `i64` milliseconds.
pub fn iso_utc_parts(seconds: i64, millis: u32) -> String {
    let days = seconds.div_euclid(86_400);
    let second_of_day = seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{millis:03}Z",
        second_of_day / 3600,
        (second_of_day % 3600) / 60,
        second_of_day % 60
    )
}

/// The inverse of [`iso_ms_utc`] for exactly the form it writes
/// (`YYYY-MM-DDTHH:MM:SS.mmmZ`, four-digit year): epoch milliseconds, or
/// `None` for anything else. Strict on purpose: a timestamp that does not
/// parse is never guessed at.
pub fn parse_iso_ms_utc(text: &str) -> Option<i64> {
    let b = text.as_bytes();
    if b.len() != 24 {
        return None;
    }
    for (index, want) in [
        (4, b'-'),
        (7, b'-'),
        (10, b'T'),
        (13, b':'),
        (16, b':'),
        (19, b'.'),
        (23, b'Z'),
    ] {
        if b[index] != want {
            return None;
        }
    }
    let num = |from: usize, to: usize| -> Option<i64> {
        let digits = &b[from..to];
        if digits.iter().all(u8::is_ascii_digit) {
            std::str::from_utf8(digits).ok()?.parse().ok()
        } else {
            None
        }
    };
    let (year, month, day) = (num(0, 4)?, num(5, 7)?, num(8, 10)?);
    let (hour, minute, second, millis) = (num(11, 13)?, num(14, 16)?, num(17, 19)?, num(20, 23)?);
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 59
    {
        return None;
    }
    let days = days_from_civil(year, month, day);
    // Reject day-of-month overflow (Feb 31): the round trip must agree.
    let parsed = ((days * 24 + hour) * 60 + minute) * 60 + second;
    let parsed = parsed * 1000 + millis;
    (iso_ms_utc(parsed) == text).then_some(parsed)
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year.rem_euclid(400);
    let mp = (month + 9) % 12;
    let day_of_year = (153 * mp + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let mp = (5 * day_of_year + 2) / 153;
    let day = (day_of_year - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if month <= 2 { year + 1 } else { year }, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signed_milliseconds_preserve_floor_and_remainder() {
        assert_eq!(iso_ms_utc(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(iso_ms_utc(-1), "1969-12-31T23:59:59.999Z");
        assert_eq!(iso_ms_utc(-86_400_001), "1969-12-30T23:59:59.999Z");
        assert_eq!(iso_ms_utc(951_782_400_007), "2000-02-29T00:00:00.007Z");
        assert_eq!(iso_utc_parts(951_782_400, 7), iso_ms_utc(951_782_400_007));
    }

    #[test]
    fn parsing_inverts_formatting_and_refuses_everything_else() {
        for ms in [0, -1, 951_782_400_007, 4_102_444_800_000, 1_791_000_000_123] {
            assert_eq!(parse_iso_ms_utc(&iso_ms_utc(ms)), Some(ms));
        }
        for bad in [
            "",
            "2026-10-20",
            "2026-10-20T00:00:00Z",
            "2026-10-20T00:00:00.000+00:00",
            "2026-02-31T00:00:00.000Z",
            "2026-13-01T00:00:00.000Z",
            "2026-10-20T24:00:00.000Z",
            "2026-10-20t00:00:00.000Z",
        ] {
            assert_eq!(parse_iso_ms_utc(bad), None, "{bad}");
        }
    }
}
