//! ECMAScript scalar and calendar semantics.

use checkpoint_format::value::JsonValue;

pub(super) fn field<'a>(value: &'a JsonValue, key: &str) -> Option<&'a JsonValue> {
    value.as_object().and_then(|object| object.get(key))
}

/// ECMAScript truthiness (`Boolean(x)`).
pub(super) fn truthy(value: &JsonValue) -> bool {
    match value {
        JsonValue::Null => false,
        JsonValue::Bool(b) => *b,
        JsonValue::Int(n) => *n != 0,
        JsonValue::ApiNumber(n) => n.get() != 0.0,
        JsonValue::Str(s) => !s.is_empty(),
        JsonValue::Array(_) | JsonValue::Object(_) => true,
    }
}

/// ECMAScript `===` for the values this gate compares (primitives compare by value;
/// arrays/objects are reference-distinct across parses, hence never equal).
pub(super) fn strict_eq(a: &JsonValue, b: &JsonValue) -> bool {
    match (a, b) {
        (JsonValue::Null, JsonValue::Null) => true,
        (JsonValue::Bool(x), JsonValue::Bool(y)) => x == y,
        (JsonValue::Int(x), JsonValue::Int(y)) => x == y,
        (JsonValue::Int(x), JsonValue::ApiNumber(y)) => (*x as f64) == y.get(),
        (JsonValue::ApiNumber(x), JsonValue::Int(y)) => x.get() == (*y as f64),
        (JsonValue::ApiNumber(x), JsonValue::ApiNumber(y)) => x == y,
        (JsonValue::Str(x), JsonValue::Str(y)) => x == y,
        _ => false,
    }
}

/// UTF-16 code-unit order (the ECMAScript default string comparator).
pub(super) fn utf16_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}

/// `new Date(x).getTime()` for the strict ISO-8601 form the corpus pins
/// (`YYYY-MM-DDTHH:MM:SS.sssZ`). Anything else is NaN, which `JSON.stringify`
/// renders as `null` — the caller maps `None` to `JsonValue::Null`.
pub(super) fn iso_ms(value: &JsonValue) -> Option<f64> {
    let text = value.as_str()?;
    // Strict subset: exactly the fixed-width shape the corpus mints.
    if text.len() != 24 || !text.ends_with('Z') {
        return None;
    }
    let bytes = text.as_bytes();
    if !(bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes[10] == b'T'
        && bytes[13] == b':'
        && bytes[16] == b':'
        && bytes[19] == b'.')
    {
        return None;
    }
    let take = |range: std::ops::Range<usize>| -> Option<i64> {
        let part = text.get(range)?;
        if part.bytes().any(|b| !b.is_ascii_digit()) {
            return None;
        }
        part.parse().ok()
    };
    let year = take(0..4)?;
    let month = take(5..7)?;
    let day = take(8..10)?;
    let hour = take(11..13)?;
    let minute = take(14..16)?;
    let second = take(17..19)?;
    let millis = take(20..23)?;
    let days = days_since_epoch(year, month, day)?;
    Some((((days * 24 + hour) * 60 + minute) * 60 + second) as f64 * 1000.0 + millis as f64)
}

/// Days since 1970-01-01 (proleptic Gregorian, the ECMA-262 calendar).
pub(super) fn days_since_epoch(year: i64, month: i64, day: i64) -> Option<i64> {
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    // Howard Hinnant's days-from-civil algorithm.
    let adjusted_year = if month <= 2 { year - 1 } else { year };
    let era = adjusted_year.div_euclid(400);
    let year_of_era = adjusted_year.rem_euclid(400);
    let month_prime = if month > 2 { month - 3 } else { month + 9 };
    let day_of_year = (153 * month_prime + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    Some(era * 146097 + day_of_era - 719468)
}

#[cfg(test)]
mod tests {
    use checkpoint_format::{ApiNumber, JsonValue};

    use super::strict_eq;

    #[test]
    fn strict_equality_treats_both_numeric_representations_as_js_numbers() {
        let one = JsonValue::ApiNumber(ApiNumber::finite(1.0).unwrap());
        assert!(strict_eq(&JsonValue::Int(1), &one));
        assert!(strict_eq(&one, &JsonValue::Int(1)));

        let rounded = JsonValue::ApiNumber(ApiNumber::from_u64(9_007_199_254_740_993));
        assert!(strict_eq(&JsonValue::Int(9_007_199_254_740_993), &rounded));
        assert!(strict_eq(&rounded, &JsonValue::Int(9_007_199_254_740_993)));
    }
}
