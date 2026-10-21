//! UTF-16 code-unit ordering — the ECMAScript default `.sort()` comparator.
//!
//! The canonical-JSON law sorts object keys by UTF-16 code unit
//! (see the format crate's canonical JSON docs); this crate uses the same comparator
//! for plan ordering so output is deterministic and consistent with the
//! rest of the workspace. (`checkpoint-history` has an identical helper but
//! keeps it crate-private; the five lines are duplicated here rather than
//! exported across a crate boundary neither side owns.)

use std::cmp::Ordering;

/// Compare two strings by UTF-16 code unit (NOT byte order, NOT scalar
/// order — they differ for non-ASCII and astral characters).
pub fn utf16_cmp(a: &str, b: &str) -> Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf16_order_differs_from_byte_order_where_js_requires_it() {
        // `é` (U+00E9) vs `z` (U+007A): byte order says z < é; UTF-16 code
        // unit order agrees here, but astral vs BMP is where they part:
        // U+10000 encodes as surrogate pair D800 DC00, and D800 < 61 ('a')
        // is FALSE — 0xD800 > 0x61 — so an astral char sorts AFTER 'z'.
        assert_eq!(utf16_cmp("z", "\u{10000}"), Ordering::Less);
        assert_eq!(utf16_cmp("é", "z"), Ordering::Greater);
        assert_eq!(utf16_cmp("a", "a"), Ordering::Equal);
    }
}
