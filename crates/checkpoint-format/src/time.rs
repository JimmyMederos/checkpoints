/// Format signed Unix epoch milliseconds like JavaScript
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
}
