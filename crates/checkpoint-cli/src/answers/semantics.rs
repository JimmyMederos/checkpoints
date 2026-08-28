//! Small JavaScript scalar and calendar semantics used by answer composers.

pub(super) use checkpoint_format::js::{js_field as field, js_truthy as truthy};

/// UTF-16 code-unit order (the JS default string comparator).
pub(super) fn utf16_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}

// ---- ids (the `records` answer shape; no JS CLI counterpart) -----------------
