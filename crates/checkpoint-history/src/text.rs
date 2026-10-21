//! Text ordering and timestamp parsing — the ECMA-262 string behaviors the
//! format relies on, none of which are Rust defaults: UTF-16
//! code-unit ordering, `localeCompare` (ICU root) for the few user-visible
//! orderings, and strict-ISO timestamp parsing. Crate-private: these are
//! ECMAScript-semantics shims, not public API. Each helper names the
//! ECMAScript construct it implements.

// ---------------------------------------------------------------------------
// Ordering
// ---------------------------------------------------------------------------

/// ECMAScript `String.prototype.slice(0, n)` — the first `n` UTF-16 code units.
/// Ids and prefixes in scope are ASCII, but filenames on disk are arbitrary;
/// slicing by BYTE index could split a UTF-8 sequence and panic where
/// ECMAScript would not. A slice that splits a surrogate pair decodes lossy (Rust
/// strings cannot hold lone surrogates); that path is unreachable for any
/// id the store itself minted.
pub(crate) fn utf16_prefix(s: &str, n: usize) -> String {
    let units: Vec<u16> = s.encode_utf16().take(n).collect();
    String::from_utf16_lossy(&units)
}

/// ECMAScript `Array.prototype.sort` default comparison: UTF-16 code-unit order.
/// (NOT byte order — they diverge for astral characters; see the format
/// crate's canonical key sort. Ids/head names in scope are ASCII, where the
/// two agree, but the comparator is spelled correctly anyway.)
pub(crate) fn utf16_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}

/// `String.prototype.localeCompare` with the ECMAScript default (ICU root) locale,
/// EXACT for the legal head-name alphabet `[A-Za-z0-9._/-]`.
///
/// The collation is pinned against node v24's ICU in the oracle tests (the
/// heads-list and a random-string battery). Measured primary order:
/// `_` < `-` < `.` < `/` < digits < letters; letters fold case at the
/// primary level and break the tie at the tertiary level, lowercase first
/// (`"a" < "A"`). So `"a_b" < "a-b" < "aa"` — punctuation BEFORE letters,
/// which plain code-point order gets wrong.
///
/// SCOPE: characters outside that alphabet are illegal in head names (the
/// `head/bad-name` rule) and unreachable on any store the engine wrote;
/// they fall back to a deterministic code-point ranking ordered after the
/// alphabet (ambiguity register #1/#8 note stands for that fallback only).
pub(crate) fn locale_compare_ascii(a: &str, b: &str) -> std::cmp::Ordering {
    fn primary(c: char) -> u32 {
        match c {
            // The ICU-root order for the head-name alphabet, pinned by oracle.
            '_' => 0,
            '-' => 1,
            '.' => 2,
            '/' => 3,
            '0'..='9' => 4 + c as u32 - '0' as u32,
            // Letters fold to one primary weight per letter, case-blind.
            'a'..='z' => 14 + c as u32 - 'a' as u32,
            'A'..='Z' => 14 + c as u32 - 'A' as u32,
            // Out-of-alphabet fallback: deterministic, ordered AFTER the
            // alphabet. NOT ICU-faithful — unreachable for legal head names.
            _ if c.is_ascii() => 0x100 + c as u32,
            _ => 0x1_0000 + c as u32,
        }
    }
    fn tertiary(c: char) -> u32 {
        match c {
            // DUCET tertiary: lowercase (0x02) before uppercase (0x08).
            'a'..='z' => 2,
            'A'..='Z' => 8,
            _ => 2,
        }
    }
    let pa: Vec<u32> = a.chars().map(primary).collect();
    let pb: Vec<u32> = b.chars().map(primary).collect();
    match pa.cmp(&pb) {
        std::cmp::Ordering::Equal => {}
        order => return order,
    }
    let ta: Vec<u32> = a.chars().map(tertiary).collect();
    let tb: Vec<u32> = b.chars().map(tertiary).collect();
    ta.cmp(&tb)
}

// ---------------------------------------------------------------------------
// Strict ISO-8601 timestamps (the pinned Date.parse divergence)
// ---------------------------------------------------------------------------

/// Strict-ISO `Date.parse`, returning epoch milliseconds.
///
/// RULING (ambiguity register #24 — "fail closed"): V8's `Date.parse` accepts
/// far more than ISO-8601 (`"March 3"`, `"2026/08/01"`, RFC-2822, ...), and
/// the full set is implementation-defined. This port accepts ONLY the
/// ECMA-262 Date Time String Format subset that is deterministic without a
/// timezone database:
///
/// - `YYYY`, `YYYY-MM`, `YYYY-MM-DD` — date-only forms are UTC midnight;
/// - `YYYY-MM-DDTHH:mm`, `...THH:mm:ss`, `...THH:mm:ss.sss` — date-time forms
///   REQUIRE an explicit zone (`Z` or `±HH:mm`). The spec default for a
///   zone-less date-time is LOCAL time, which a deterministic port cannot
///   resolve, so zone-less date-times parse as `None` (= undated = shown /
///   kept — every ambiguity in the engine resolves toward showing/keeping).
///
/// Everything V8 would parse leniently beyond this (`"March 3"`, slashes,
/// lowercase `t`/`z`, 1–2 digit fractions, out-of-range fields that roll
/// over) is `None` here. Divergence affects only hand-edited/foreign stores;
/// every timestamp this engine writes is `toISOString()` output, which is
/// squarely inside the strict grammar.
pub(crate) fn parse_iso_ms(text: &str) -> Option<f64> {
    let bytes = text.as_bytes();
    // Date part: YYYY, YYYY-MM or YYYY-MM-DD.
    let year = digits(bytes, 0, 4)?;
    let mut pos = 4;
    let mut month = 1u32;
    let mut day = 1u32;
    if bytes.get(pos) == Some(&b'-') {
        month = digits(bytes, pos + 1, 2)? as u32;
        pos += 3;
        if bytes.get(pos) == Some(&b'-') {
            day = digits(bytes, pos + 1, 2)? as u32;
            pos += 3;
        }
    }
    if !(1..=12).contains(&month) || day < 1 || day > days_in_month(year, month) {
        return None;
    }

    let mut ms = days_from_civil(year, month, day) * 86_400_000;

    if pos == bytes.len() {
        // Date-only: interpreted as UTC (ECMA-262).
        return Some(ms as f64);
    }
    if bytes[pos] != b'T' {
        return None;
    }
    pos += 1;
    let hour = digits(bytes, pos, 2)?;
    pos += 2;
    if bytes.get(pos) != Some(&b':') {
        return None;
    }
    let minute = digits(bytes, pos + 1, 2)?;
    pos += 3;
    let mut second = 0u32;
    let mut millis = 0i64;
    if bytes.get(pos) == Some(&b':') {
        second = digits(bytes, pos + 1, 2)? as u32;
        pos += 3;
        if bytes.get(pos) == Some(&b'.') {
            // Exactly three fraction digits (the specified form).
            millis = digits(bytes, pos + 1, 3)?;
            pos += 4;
        }
    }
    if hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    ms += hour * 3_600_000 + minute * 60_000 + i64::from(second) * 1_000 + millis;

    // Zone: required for date-time forms (zone-less means LOCAL, which this
    // port refuses to guess — see the header).
    match bytes.get(pos) {
        Some(b'Z') if pos + 1 == bytes.len() => Some(ms as f64),
        Some(sign @ (b'+' | b'-')) => {
            let off_h = digits(bytes, pos + 1, 2)?;
            if bytes.get(pos + 3) != Some(&b':') {
                return None;
            }
            let off_m = digits(bytes, pos + 4, 2)?;
            if pos + 6 != bytes.len() || off_h > 23 || off_m > 59 {
                return None;
            }
            let offset = (off_h * 60 + off_m) * 60_000;
            Some((ms - if *sign == b'+' { offset } else { -offset }) as f64)
        }
        _ => None,
    }
}

/// Parse exactly `n` ASCII digits at `pos` as an integer.
fn digits(bytes: &[u8], pos: usize, n: usize) -> Option<i64> {
    let slice = bytes.get(pos..pos + n)?;
    let mut value: i64 = 0;
    for byte in slice {
        if !byte.is_ascii_digit() {
            return None;
        }
        value = value * 10 + i64::from(byte - b'0');
    }
    Some(value)
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// Days since 1970-01-01 for a proleptic-Gregorian civil date
/// (Howard Hinnant's `days_from_civil`).
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let yoe = year - era * 400; // [0, 399]
    let mp = (i64::from(month) + 9) % 12; // [0, 11], Mar=0
    let doy = (153 * mp + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf16_order_is_code_unit_order() {
        // An astral char's LEAD SURROGATE (0xD83D) sorts before BMP U+E000 —
        // the opposite of byte/code-point order.
        assert_eq!(
            utf16_cmp("\u{e000}", "\u{1f600}"),
            std::cmp::Ordering::Greater
        );
        assert_eq!(utf16_cmp("a", "b"), std::cmp::Ordering::Less);
        assert_eq!(utf16_cmp("ab", "a"), std::cmp::Ordering::Greater);
        assert_eq!(utf16_cmp("", ""), std::cmp::Ordering::Equal);
    }

    #[test]
    fn locale_compare_ascii_ladder() {
        use std::cmp::Ordering::*;
        // The ICU-root ladder for the head-name alphabet (node-pinned):
        // _ < - < . < / < digits < letters (case-folded), lowercase first.
        assert_eq!(locale_compare_ascii("a", "A"), Less); // tertiary: lowercase first
        assert_eq!(locale_compare_ascii("A", "b"), Less);
        assert_eq!(locale_compare_ascii("a-b", "ab"), Less); // '-' < 'b'
        assert_eq!(locale_compare_ascii("a_b", "a-b"), Less); // '_' < '-'
        assert_eq!(locale_compare_ascii("a_b", "ab"), Less); // punctuation < letters
        assert_eq!(locale_compare_ascii("9z", "a"), Less); // digits before letters
        assert_eq!(locale_compare_ascii("_", "0"), Less); // punctuation before digits
        assert_eq!(locale_compare_ascii("0", "a"), Less);
        assert_eq!(locale_compare_ascii("main", "main"), Equal);
        assert_eq!(locale_compare_ascii("aa", "a"), Greater);
    }

    #[test]
    fn strict_iso_parse_table() {
        // Date-only forms are UTC midnight.
        assert_eq!(parse_iso_ms("1970-01-01"), Some(0.0));
        assert_eq!(parse_iso_ms("1970-01-02"), Some(86_400_000.0));
        assert_eq!(parse_iso_ms("1970"), Some(0.0));
        assert_eq!(parse_iso_ms("1970-02"), Some(31.0 * 86_400_000.0));
        // Full date-time with Z.
        assert_eq!(parse_iso_ms("1970-01-01T00:00:00.000Z"), Some(0.0));
        assert_eq!(parse_iso_ms("1970-01-01T01:00:00.000Z"), Some(3_600_000.0));
        assert_eq!(parse_iso_ms("1970-01-01T00:00:01.500Z"), Some(1_500.0));
        // Offsets.
        assert_eq!(parse_iso_ms("1970-01-01T01:00:00+01:00"), Some(0.0));
        assert_eq!(parse_iso_ms("1970-01-01T00:00:00-01:30"), Some(5_400_000.0));
        // HH:mm-only time form.
        assert_eq!(parse_iso_ms("1970-01-01T02:30Z"), Some(9_000_000.0));
        // Register #24 fail-closed: zone-less date-times are undated.
        assert_eq!(parse_iso_ms("2026-08-19T12:00:00"), None);
        assert_eq!(parse_iso_ms("2026-08-19T12:00"), None);
        // Lenient-V8 forms are undated here.
        assert_eq!(parse_iso_ms("March 3"), None);
        assert_eq!(parse_iso_ms("2026/08/01"), None);
        assert_eq!(parse_iso_ms("2026-08-19t12:00:00z"), None);
        // Out-of-range fields refuse rather than rolling over.
        assert_eq!(parse_iso_ms("2026-13-01"), None);
        assert_eq!(parse_iso_ms("2026-02-29"), None); // 2026 is not a leap year
        assert_eq!(parse_iso_ms("2024-02-29"), Some(1_709_164_800_000.0));
        assert_eq!(parse_iso_ms("2026-08-19T24:00:00Z"), None);
        assert_eq!(parse_iso_ms(""), None);
        assert_eq!(parse_iso_ms("202"), None);
    }

    #[test]
    fn utf16_prefix_counts_code_units() {
        assert_eq!(utf16_prefix("abcdef", 2), "ab");
        // An astral char is TWO code units: prefix of 1 is impossible to
        // render, so it rounds to the whole char; prefix of 3 covers it + 1.
        assert_eq!(utf16_prefix("\u{1f600}ab", 2), "\u{1f600}");
        assert_eq!(utf16_prefix("\u{1f600}ab", 3), "\u{1f600}a");
    }
}
