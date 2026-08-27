//! Byte classification and line splitting.

use super::config::{BINARY_SNIFF_BYTES, CONTENT_BINARY, CONTENT_TEXT};

/// Text or binary, decided from the bytes, with the reason carried. The text
/// arm returns the same decode that proved the body is text.
pub struct Classified {
    pub content: &'static str,
    pub reason: Option<&'static str>,
    pub text: Option<String>,
}

pub fn classify_content(bytes: &[u8]) -> Classified {
    let window = &bytes[..bytes.len().min(BINARY_SNIFF_BYTES)];
    if window.contains(&0) {
        // MUTANT:binary-sniff-ignores-nul
        return Classified {
            content: CONTENT_BINARY,
            reason: Some("a NUL byte in the first bytes of the file"),
            text: None,
        };
    }
    match std::str::from_utf8(bytes) {
        Ok(text) => Classified {
            content: CONTENT_TEXT,
            reason: None,
            text: Some(text.to_string()),
        },
        Err(_) => {
            // A body that is not valid UTF-8 is BINARY for this verb's
            // purposes; decoding non-fatally would produce a screen of U+FFFD
            // and call it a diff. MUTANT:binary-sniff-accepts-invalid-utf8
            Classified {
                content: CONTENT_BINARY,
                reason: Some("not valid UTF-8, so it has no lines to show"),
                text: None,
            }
        }
    }
}

/// Split a decoded body into lines ON "\n" ONLY; a trailing "\r" STAYS IN THE
/// LINE (`splitLines`, text-diff.mjs:156-162). Returns `(lines, final_newline)`.
/// An empty body has no lines and therefore no missing terminator.
pub fn split_lines(text: &str) -> (Vec<String>, bool) {
    if text.is_empty() {
        return (Vec::new(), true);
    }
    let mut lines: Vec<String> = text.split('\n').map(str::to_string).collect();
    let final_newline = lines.last().map(String::is_empty).unwrap_or(false);
    if final_newline {
        lines.pop(); // MUTANT:split-invents-a-trailing-line
    }
    (lines, final_newline)
}
