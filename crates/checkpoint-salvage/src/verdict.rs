//! The three-state honesty vocabulary every recovery answer is built from.
//!
//! present / absent / unreadable are distinct facts everywhere
//! (`INTERFACES.md` §"CAS laws"; `VALID-V1-STORE.md` §7). Uncertainty is
//! never collapsed into damaged or intact. This module is the one place that
//! classifies a [`CheckpointError`] into a recovery [`State`], mirroring
//! `classifyError` in `verify-verb.mjs`: the closed OS-code set is
//! cannot-tell, everything else is a statement about the bytes.

use checkpoint_format::{CheckpointError, ErrorKind, JsonObject, JsonValue};

/// The closed cannot-tell OS-code set (`CANNOT_TELL_CODES`,
/// `verify-verb.mjs:125`; `INTERFACES.md` §"Verify / prove verdict
/// vocabulary"). Format-locked.
pub const CANNOT_TELL_CODES: [&str; 10] = [
    "EPERM",
    "EACCES",
    "EBUSY",
    "EMFILE",
    "ENFILE",
    "EAGAIN",
    "EIO",
    "ETIMEDOUT",
    "EISDIR",
    "UNKNOWN",
];

/// What one store member turned out to be. `Authentic` is stronger than
/// `Intact`: the member carries an identity we re-derived and matched
/// (records, blobs, config). `Intact` means parsed and well-formed where no
/// identity hash exists (heads, current-head, journal rows).
#[derive(Debug, Clone, PartialEq)]
pub enum State {
    /// Bytes re-derived their identity: record id + integrity, blob content
    /// address, config integrity hash.
    Authentic,
    /// Parsed and well-formed; the member carries no hash to verify.
    Intact,
    /// Not on disk. An answer, never an error (`VALID-V1-STORE.md` §7.1:
    /// ENOENT is ABSENT).
    Absent,
    /// A statement about the bytes: parse failure, hash mismatch, torn
    /// interior journal line, unknown schema major.
    Damaged { code: String, detail: String },
    /// A statement about access: the check could not be run. Cannot-tell.
    Unreadable { code: String, detail: String },
}

impl State {
    /// The machine word this state renders as in the report.
    pub fn label(&self) -> &'static str {
        match self {
            State::Authentic => "authentic",
            State::Intact => "intact",
            State::Absent => "absent",
            State::Damaged { .. } => "damaged",
            State::Unreadable { .. } => "unreadable",
        }
    }

    pub fn is_damaged(&self) -> bool {
        matches!(self, State::Damaged { .. })
    }

    pub fn is_unreadable(&self) -> bool {
        matches!(self, State::Unreadable { .. })
    }

    /// Worst-first ordering, matching `VERIFY_STATES` in `verify-verb.mjs:113`:
    /// damaged outranks cannot-tell, which outranks a clean answer. Absent
    /// ranks below clean: a store of absent lazy members is a valid store.
    fn rank(&self) -> u8 {
        match self {
            State::Damaged { .. } => 4,
            State::Unreadable { .. } => 3,
            State::Authentic | State::Intact => 2,
            State::Absent => 1,
        }
    }

    /// `worst()` from `verify-verb.mjs` over an iterator of states.
    pub fn worst<'a>(states: impl IntoIterator<Item = &'a State>) -> Option<State> {
        states.into_iter().max_by_key(|state| state.rank()).cloned()
    }

    /// The structured detail for the report JSON.
    pub fn to_json(&self) -> JsonValue {
        let mut row = JsonObject::new();
        row.set("state", JsonValue::from(self.label()));
        match self {
            State::Damaged { code, detail } | State::Unreadable { code, detail } => {
                row.set("code", JsonValue::from(code.clone()));
                row.set("detail", JsonValue::from(detail.clone()));
            }
            _ => {}
        }
        JsonValue::Object(row)
    }
}

/// The store-wide verdict vocabulary: the same words the verify verb answers
/// with (`intact | damaged | cannot-tell`; `retired` is a sweep-receipt
/// verdict this tool never issues — recovery does not adjudicate GC
/// receipts).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Intact,
    Damaged,
    CannotTell,
}

impl Verdict {
    pub fn label(self) -> &'static str {
        match self {
            Verdict::Intact => "intact",
            Verdict::Damaged => "damaged",
            Verdict::CannotTell => "cannot-tell",
        }
    }

    /// Fold one member state into a running verdict (worst wins).
    pub fn fold(&mut self, state: &State) {
        let next = match state {
            State::Damaged { .. } => Verdict::Damaged,
            State::Unreadable { .. } => Verdict::CannotTell,
            _ => return,
        };
        // verify-verb.mjs VERIFY_STATES order: damaged before cannot-tell.
        if matches!(
            (&*self, next),
            (Verdict::Intact, _) | (Verdict::CannotTell, Verdict::Damaged)
        ) {
            *self = next;
        }
    }
}

/// `classifyError` (`verify-verb.mjs:134`): an fs condition we could not see
/// past is cannot-tell; anything else is a statement about the bytes.
///
/// Rust-side additions that land on the cannot-tell side, each classified
/// against `FS-THREAT-MODEL.md`:
///
/// - `fs/type-mismatch` — a member path that is a symlink, directory, or
///   special file. checkpoint-fs refuses it under no-follow containment
///   (C3); JS would have followed the link. We cannot read it AS the member,
///   so we cannot tell — the same class JS assigns `EISDIR`, which is in the
///   closed set.
/// - `fs/budget-exceeded` — a member larger than a read budget. A budget is
///   a statement about us, not about the bytes (threat model §8 B2). F-6:
///   the classified detail NAMES the operator override path, so a valid
///   historical store over the calibrated default is never a dead end.
pub fn classify_error(error: &CheckpointError) -> State {
    let detail = if error.code == "fs/budget-exceeded" {
        let role = error
            .detail
            .get("role")
            .and_then(JsonValue::as_str)
            .unwrap_or("store-config");
        format!(
            "{}; {}",
            error.message,
            checkpoint_fs::budget::override_hint(role)
        )
    } else {
        error.message.clone()
    };
    match error.kind {
        ErrorKind::Io if CANNOT_TELL_CODES.contains(&error.code) => State::Unreadable {
            code: error.code.to_string(),
            detail,
        },
        ErrorKind::Refusal
            if error.code == "fs/type-mismatch" || error.code == "fs/budget-exceeded" =>
        {
            State::Unreadable {
                code: error.code.to_string(),
                detail,
            }
        }
        _ => State::Damaged {
            code: error.code.to_string(),
            detail,
        },
    }
}

/// Build a `Damaged` state from a typed refusal/integrity error, verbatim.
pub fn damaged(error: &CheckpointError) -> State {
    State::Damaged {
        code: error.code.to_string(),
        detail: error.message.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use checkpoint_format::error::refusal;

    #[test]
    fn io_codes_classify_like_verify() {
        // The fs layer wraps raw OS errors via CheckpointError::io, which
        // stamps the Node errno spelling as the code (Linux errnos).
        for errno in [1, 13, 16, 24, 23, 11, 5, 110, 21] {
            let raw = std::io::Error::from_raw_os_error(errno);
            let err = CheckpointError::io(raw, "m", JsonObject::new());
            assert!(
                classify_error(&err).is_unreadable(),
                "errno {errno} code {}",
                err.code
            );
        }
        // ENOENT never reaches classification (absent is an answer
        // upstream), but if it did it must not read as cannot-tell.
        let raw = std::io::Error::from_raw_os_error(2);
        let err = CheckpointError::io(raw, "m", JsonObject::new());
        assert!(classify_error(&err).is_damaged());
    }

    #[test]
    fn budget_and_type_mismatch_are_cannot_tell() {
        for code in ["fs/budget-exceeded", "fs/type-mismatch"] {
            let err = refusal(
                // CheckpointError codes are &'static str; these two are.
                if code == "fs/budget-exceeded" {
                    "fs/budget-exceeded"
                } else {
                    "fs/type-mismatch"
                },
                "m",
                JsonObject::new(),
            );
            assert!(classify_error(&err).is_unreadable(), "{code}");
        }
    }

    #[test]
    fn hash_mismatch_is_damaged() {
        let err = refusal("record/id-mismatch", "m", JsonObject::new());
        assert!(classify_error(&err).is_damaged());
    }

    #[test]
    fn budget_refusal_detail_names_the_override_path() {
        let err = refusal(
            "fs/budget-exceeded",
            "\"store.json\": 2097152 bytes exceeds the store-config budget of 1048576 bytes",
            JsonObject::from([("role", JsonValue::from("store-config"))]),
        );
        match classify_error(&err) {
            State::Unreadable { detail, .. } => {
                assert!(
                    detail.contains("CHECKPOINT_RS_BUDGET_OVERRIDES"),
                    "{detail}"
                );
                assert!(detail.contains("--budget store-config="), "{detail}");
            }
            other => panic!("budget must stay cannot-tell, got {other:?}"),
        }
    }

    #[test]
    fn worst_orders_damaged_over_cannot_tell() {
        let states = vec![
            State::Absent,
            State::Unreadable {
                code: "EIO".into(),
                detail: "d".into(),
            },
            State::Authentic,
        ];
        assert!(State::worst(&states).unwrap().is_unreadable());
        let states = vec![
            State::Unreadable {
                code: "EIO".into(),
                detail: "d".into(),
            },
            State::Damaged {
                code: "cas/corrupt-object".into(),
                detail: "d".into(),
            },
        ];
        assert!(State::worst(&states).unwrap().is_damaged());
        assert!(State::worst(Vec::<State>::new().iter()).is_none());
    }

    #[test]
    fn verdict_fold_keeps_worst() {
        let mut v = Verdict::Intact;
        v.fold(&State::Absent);
        assert_eq!(v, Verdict::Intact);
        v.fold(&State::Unreadable {
            code: "EIO".into(),
            detail: "d".into(),
        });
        assert_eq!(v, Verdict::CannotTell);
        v.fold(&State::Damaged {
            code: "x/y".into(),
            detail: "d".into(),
        });
        assert_eq!(v, Verdict::Damaged);
        v.fold(&State::Authentic);
        assert_eq!(v, Verdict::Damaged);
    }
}
