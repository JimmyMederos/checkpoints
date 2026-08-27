//! PUBLIC-SURFACE AUDIT (re-review round 9, finding 3): a MECHANICAL gate
//! that fails when any `pub fn` in this crate's live-chain modules calls a
//! filesystem mutation primitive through `rooted()` — so a future helper can
//! never quietly re-open the bypass that rounds 5–9 kept closing.
//!
//! The audit reads THIS crate's own sources at test time and rejects:
//!   pub fn ...  { ... rooted() . <MUTATING_PRIMITIVE> ... }
//! for every mutation primitive in the list below. Sanctioned holders are
//! enumerated BY NAME — everything else fails. Pure readers (metadata,
//! walk, hash) are not primitives and stay legal anywhere.
#![cfg(test)]

use std::path::Path;

const MUTATION_PRIMITIVES: &[&str] = &[
    "ensure_dir_all",
    "durable_write",
    "durable_write_with_mode",
    "create_symlink",
    "remove_entry",
    "remove_empty_dir",
];

/// Functions ALLOWED to reach mutation primitives through rooted(). Each is
/// either crate-private (`pub(crate)` — invisible downstream) or THE
/// sanctioned public executor path whose callers must present the full
/// ceremony. Everything else in the live-chain modules must be read-only.
const SANCTIONED_FN_NAMES: &[&str] = &[
    // reconcile/src/lib.rs — LiveTreeAuthority impl (pub(crate) mutators)
    "publish_effect",
    "from_rooted",        // identity proof; no tree effect
    "revalidate_binding", // witness re-read
    // execute/* — every phase fn is pub(crate); execute_restore is the ONE
    // public live operation by design.
    "execute_restore",
    "phase_dry_run",
    "preflight_guard",
    "build_announcement",
    "admit",
    "verify_consent",
    "no_confirmation_error",
    "phase_rescue",
    "mint_or_carry_intent",
    "phase_delete_pass",
    "phase_write_pass",
    "phase_husk_pass",
    "finalize_intent",
    "confirm_plan",
    // resolve.rs write-side judgement — mutating twin is pub(crate)
    "resolve_for_write",
    "resolve_inner",
    // materialize scratch path — publishes into a witnessed-EMPTY dir only
    "scratch_materialize",
    "scratch_materialize_with_options",
    "apply_effect_internal",
    // describe.rs control-dir bookkeeping (handle over the CONTROL dir, one
    // pinned file; documented capability note in source)
    "record_intent",
    // moved lib tests exercise the private surface from inside the crate
    "authority",
];

#[test]
fn no_public_function_reaches_a_mutation_primitive_unsanctioned() {
    let src_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut offenders: Vec<String> = Vec::new();

    for entry in [
        "lib.rs",
        "write.rs",
        "resolve.rs",
        "describe.rs",
        "announce.rs",
    ] {
        let path = src_root.join(entry);
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("audit: cannot read {}: {e}", path.display()));
        audit_text(
            entry,
            &text,
            MUTATION_PRIMITIVES,
            SANCTIONED_FN_NAMES,
            &mut offenders,
        );
    }
    for phase in std::fs::read_dir(src_root.join("execute")).unwrap() {
        let path = phase.unwrap().path();
        if path.extension().and_then(|e| e.to_str()) != Some("rs") {
            continue;
        }
        let text = std::fs::read_to_string(&path).unwrap();
        audit_text(
            &format!("execute/{}", path.file_name().unwrap().to_string_lossy()),
            &text,
            MUTATION_PRIMITIVES,
            SANCTIONED_FN_NAMES,
            &mut offenders,
        );
    }

    assert!(
        offenders.is_empty(),
        "PUBLIC-SURFACE AUDIT FAILED — these functions reach a mutation \
         primitive through the owned handle but are neither pub(crate) nor \
         on the sanctioned executor list:\n  {}",
        offenders.join("\n  ")
    );
}

fn audit_text(
    file: &str,
    text: &str,
    primitives: &[&str],
    sanctioned: &[&str],
    offenders: &mut Vec<String>,
) {
    // Strip comments so doc mentions never trip the scan.
    let stripped = strip_comments(text);
    // Walk top-level-ish fn bodies: name captured from the signature line(s).
    let bytes = stripped.as_bytes();
    let mut i = 0usize;
    while let Some(pos) = stripped[i..].find("fn ") {
        let sig_start = i + pos;
        // Only function ITEMS with a visibility marker before them.
        let line_start = stripped[..sig_start]
            .rfind('\n')
            .map(|p| p + 1)
            .unwrap_or(0);
        let prefix = &stripped[line_start..sig_start];
        // PUBLIC only when the bare `pub` (or pub(crate) does NOT follow):
        // `pub fn` = public; `pub(crate) fn` = crate-private; anything else
        // (no marker, `fn`) = private by Rust default.
        let is_public = prefix.trim_end().ends_with("pub")
            || prefix.contains("pub\n")
            || prefix.contains("pub ")
                && !prefix[prefix.rfind("pub").unwrap()..].contains("(crate)");
        if !is_public {
            i = sig_start + 3;
            continue;
        }
        // Function name = first identifier after `fn `.
        let after_fn = &stripped[sig_start + 3..];
        let name: String = after_fn
            .chars()
            .skip_while(|c| c.is_whitespace())
            .take_while(|c| c.is_alphanumeric() || *c == '_')
            .collect();
        // Body span = next balanced braces from the signature's opening brace.
        let Some(open_rel) = stripped[sig_start..].find('{') else {
            break;
        };
        let open = sig_start + open_rel;
        let mut depth = 0usize;
        let mut close = open;
        while close < bytes.len() {
            match bytes[close] {
                b'{' => depth += 1,
                b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                _ => {}
            }
            close += 1;
        }
        let body = &stripped[open..=close.min(bytes.len() - 1)];

        // Does it touch the authority handle at all?
        let touches_handle = body.contains("rooted(") || body.contains(".rooted()");
        if touches_handle {
            for prim in primitives {
                if body.contains(prim) && !sanctioned.contains(&name.as_str()) {
                    offenders.push(format!(
                        "{file}:{name} -> uses {prim} but is publicly visible \
                         (make it pub(crate) or add to the sanctioned executor list)"
                    ));
                }
            }
        }
        i = close + 1;
    }
}

fn strip_comments(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '/' if chars.peek() == Some(&'/') => {
                for d in chars.by_ref() {
                    if d == '\n' {
                        out.push(d);
                        break;
                    }
                }
            }
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                let mut depth = 1u32;
                while let Some(d) = chars.next() {
                    if d == '*' && chars.peek() == Some(&'/') {
                        chars.next();
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    } else if d == '/' && chars.peek() == Some(&'*') {
                        chars.next();
                        depth += 1;
                    }
                }
            }
            '"' => {
                out.push('"');
                let mut escaped = false;
                for d in chars.by_ref() {
                    out.push(d);
                    if escaped {
                        escaped = false;
                    } else if d == '\\' {
                        escaped = true;
                    } else if d == '"' {
                        break;
                    }
                }
            }
            other => out.push(other),
        }
    }
    out
}

// SELF-CHECK of the auditor itself (the auditor is evidence too):
#[test]
fn auditor_catches_an_offending_public_helper() {
    let text = r#"
pub fn sneaky(authority: &crate::LiveTreeAuthority) {
    authority.rooted().ensure_dir_all("x");
}
"#;
    let mut offenders = Vec::new();
    audit_text(
        "selfcheck",
        text,
        &["ensure_dir_all"],
        &["other_fn"],
        &mut offenders,
    );
    assert_eq!(offenders.len(), 1, "auditor must catch the offender");
    assert!(offenders[0].contains("sneaky"));
}

#[test]
fn auditor_ignores_pubcrate_and_sanctioned_names() {
    let text = r#"
pub(crate) fn fine_but_private(a: &LiveTreeAuthority) {
    a.rooted().ensure_dir_all("x");
}

pub fn sanctioned_executor(p: &Plan) {
    let r = p.authority.rooted();
    r.ensure_dir_all("y");
}
"#;
    let mut offenders = Vec::new();
    audit_text(
        "selfcheck2",
        text,
        &["ensure_dir_all"],
        &["sanctioned_executor"],
        &mut offenders,
    );
    assert!(offenders.is_empty(), "{offenders:?}");
}
