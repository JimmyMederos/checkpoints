//! ENV lane capture (Gate 2 Wave 2) — Rust port of the frozen
//! `src/env-lane.mjs` capture flow (:40–42, :124–170) plus the CLI's key
//! material law (`bin/checkpoint.mjs:142–177`, :653–656).
//!
//! Sealing goes ONLY through `checkpoint_integrity`'s envelope (the audited
//! crates path per R-4); plaintext values never persist anywhere — tests
//! grep whole store trees for canaries.

use checkpoint_format::error::refusal;
use checkpoint_format::{CheckpointError, JsonObject, JsonValue};
use checkpoint_integrity::envelope::{seal_value, KeyProvider};
use zeroize::Zeroizing;

// ---------------------------------------------------------------------------
// Providers
// ---------------------------------------------------------------------------

/// One raw environment entry before policy exclusions.
///
/// REVISION 6 hardening: the VALUE is owned inside `Zeroizing` (wiped on
/// drop) and `Debug` is REDACTED — a canary must never reach a log line,
/// panic diagnostic, or test failure message through formatting.
#[derive(Clone)]
pub struct RawEnvEntry {
    pub name: String,
    pub value: Zeroizing<String>,
}

impl std::fmt::Debug for RawEnvEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RawEnvEntry")
            .field("name", &self.name)
            .field("value", &"[REDACTED]")
            .finish()
    }
}

impl RawEnvEntry {
    pub fn new(name: impl Into<String>, value: impl Into<String>) -> Self {
        RawEnvEntry {
            name: name.into(),
            value: Zeroizing::new(value.into()),
        }
    }
}

/// One provider's declaration for this capture (port of the JS provider
/// objects). An UNAVAILABLE source renders honestly as
/// `{available:false, note, entries:[]}` — never as empty success
/// (`env-providers-windows.mjs:46–49` doctrine).
pub struct EnvProviderSpec {
    /// Provider identifier, e.g. `"process"` (sorted by this).
    pub id: String,
    /// Authority scope string; bound into every envelope's HKDF info AND AAD.
    pub scope: String,
    pub writable: bool,
    pub available: bool,
    pub note: Option<String>,
    pub entries: Vec<RawEnvEntry>,
}

impl EnvProviderSpec {
    /// The process-environment provider (`scope: "process"`). Reads the live
    /// environment at capture time.
    ///
    /// REVISION 7: iterates `vars_os`, because `std::env::vars` PANICS on
    /// Unix when any entry carries non-UTF-8 bytes — the hostile-input
    /// standard demands a typed, deterministic refusal, never a process
    /// panic. An entry whose name or value cannot be represented as a string
    /// refuses the capture outright (`env/entry-not-unicode`, Rust-only
    /// typed addition): sealing needs UTF-8 text, silently skipping would
    /// mint a capture narrower than the caller believes (state-lane
    /// doctrine), and diagnostics carry only a LOSSY spelling so raw bytes
    /// can never enter receipts or store data.
    pub fn process() -> Result<Self, CheckpointError> {
        let mut entries = Vec::new();
        for raw in std::env::vars_os() {
            let (raw_name, raw_value) = raw;
            let converted = (raw_name.clone().into_string(), raw_value.into_string());
            let (name, value) = match converted {
                (Ok(name), Ok(value)) => (name, value),
                (bad_name, _) => {
                    // Diagnostics carry a LOSSY spelling of the offending
                    // name; raw bytes can never reach a String.
                    let shown: String = match bad_name {
                        Ok(good) => good,
                        Err(os) => os.to_string_lossy().into_owned(),
                    };
                    return Err(refusal(
                        "env/entry-not-unicode",
                        format!(
                            "a process environment entry is not valid Unicode and cannot be \
                             sealed or honestly skipped: {shown}"
                        ),
                        JsonObject::from([("name_lossy", JsonValue::from(shown.as_ref()))]),
                    ));
                }
            };
            entries.push(RawEnvEntry {
                name,
                value: Zeroizing::new(value),
            });
        }
        Ok(EnvProviderSpec {
            id: "process".to_string(),
            scope: "process".to_string(),
            writable: true,
            available: true,
            note: None,
            entries,
        })
    }

    /// An explicitly unavailable provider (e.g. shell/registry scopes off-
    /// platform): honest absence WITH the reason.
    pub fn unavailable(id: &str, scope: &str, note: &str) -> Self {
        EnvProviderSpec {
            id: id.to_string(),
            scope: scope.to_string(),
            writable: false,
            available: false,
            note: Some(note.to_string()),
            entries: Vec::new(),
        }
    }
}

// ---------------------------------------------------------------------------
// Capture inputs
// ---------------------------------------------------------------------------

/// Everything the ENV capture needs. `key_provider` is required BY TYPE:
/// the JS's "--env without a key" refusal lives one layer up, in the save
/// journey, which owns the user-facing sentence verbatim.
pub struct EnvCaptureSpec<'a> {
    pub key_provider: &'a dyn KeyProvider,
    pub key_id: JsonValue,
    pub key_version: JsonValue,
    /// Bound into every envelope (HKDF info AND AAD); required non-empty.
    pub capture_id: String,
    pub captured_at: String,
    /// Policy names — matched case-insensitively after trimming
    /// (`normalizeEntryName`, env-lane.mjs:40–42).
    pub exclude_names: Vec<String>,
    /// Forbidden VALUES — exact match, typically the key material itself
    /// (bin/checkpoint.mjs:157–160 collects both trimmed and untrimmed).
    /// Owned copies zeroize on drop (REVISION 6).
    pub exclude_values: Vec<Zeroizing<String>>,
    pub providers: Vec<EnvProviderSpec>,
}

// ---------------------------------------------------------------------------
// Capture
// ---------------------------------------------------------------------------

/// `normalizeEntryName` (:40–42): trim + lowercase.
fn utf16_cmp_local(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let mut ai = a.encode_utf16();
    let mut bi = b.encode_utf16();
    loop {
        match (ai.next(), bi.next()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(x), Some(y)) => match x.cmp(&y) {
                Ordering::Equal => continue,
                other => return other,
            },
        }
    }
}

fn normalize_entry_name(name: &str) -> String {
    name.trim().to_lowercase()
}

/// Capture and seal the ENV lane payload (`captureEnv`, :124–170):
/// exclusion BEFORE sealing, then per-entry `sealValue`, then sorting.
pub fn capture_env(spec: &EnvCaptureSpec<'_>) -> Result<JsonValue, CheckpointError> {
    if spec.capture_id.is_empty() {
        return Err(refusal(
            "env/bad-payload",
            "the ENV lane encodes sealed provider entries bound to a capture id",
            JsonObject::from([("reason", JsonValue::from("missing capture_id"))]),
        ));
    }
    let capture_id = JsonValue::from(spec.capture_id.as_str());

    let excluded_names: Vec<String> = spec
        .exclude_names
        .iter()
        .map(|n| normalize_entry_name(n))
        .collect();
    let forbidden: Vec<&str> = spec.exclude_values.iter().map(|s| s.as_str()).collect();

    let mut providers: Vec<JsonValue> = Vec::new();
    for provider in &spec.providers {
        if !provider.available {
            // An unavailable source is never rendered as empty success.
            providers.push(JsonValue::Object(JsonObject::from([
                ("available", JsonValue::Bool(false)),
                ("entries", JsonValue::Array(vec![])),
                ("excluded", JsonValue::Array(vec![])),
                (
                    "note",
                    match &provider.note {
                        Some(note) => JsonValue::from(note.as_str()),
                        None => JsonValue::Null,
                    },
                ),
                ("provider", JsonValue::from(provider.id.as_str())),
                ("scope", JsonValue::from(provider.scope.as_str())),
                ("writable", JsonValue::Bool(provider.writable)),
            ])));
            continue;
        }

        let mut sealed_rows: Vec<(String, JsonValue)> = Vec::new();
        let mut skipped_rows: Vec<(String, JsonValue)> = Vec::new();

        for entry in &provider.entries {
            let normalized = normalize_entry_name(&entry.name);
            if excluded_names.contains(&normalized) {
                skipped_rows.push((
                    entry.name.clone(),
                    JsonValue::Object(JsonObject::from([
                        ("name", JsonValue::from(entry.name.as_str())),
                        ("reason", JsonValue::from("excluded-by-policy")),
                    ])),
                ));
                continue;
            }
            // Value-based exclusion: the KEY MATERIAL itself must never be
            // sealed under another name (bin:135 forbiddenValues).
            if forbidden.contains(&entry.value.as_str()) {
                // Zeroizing derefs to str
                skipped_rows.push((
                    entry.name.clone(),
                    JsonValue::Object(JsonObject::from([
                        ("name", JsonValue::from(entry.name.as_str())),
                        ("reason", JsonValue::from("excluded-by-value")),
                    ])),
                ));
                continue;
            }
            let envelope = seal_value(
                spec.key_provider,
                &spec.key_id,
                &spec.key_version,
                &JsonValue::from(entry.name.as_str()),
                &JsonValue::from(provider.scope.as_str()),
                Some(&capture_id),
                entry.value.as_str(),
            )?;
            sealed_rows.push((
                entry.name.clone(),
                JsonValue::Object(JsonObject::from([
                    ("envelope", envelope),
                    ("name", JsonValue::from(entry.name.as_str())),
                ])),
            ));
        }

        // Sort entries and skipped by name (:156–157); UTF-16 order pin.
        sealed_rows.sort_by(|a, b| utf16_cmp_local(&a.0, &b.0));
        skipped_rows.sort_by(|a, b| utf16_cmp_local(&a.0, &b.0));

        providers.push(JsonValue::Object(JsonObject::from([
            ("available", JsonValue::Bool(true)),
            (
                "entries",
                JsonValue::Array(sealed_rows.into_iter().map(|(_, v)| v).collect()),
            ),
            (
                "excluded",
                JsonValue::Array(skipped_rows.into_iter().map(|(_, v)| v).collect()),
            ),
            (
                "note",
                match &provider.note {
                    Some(note) => JsonValue::from(note.as_str()),
                    None => JsonValue::Null,
                },
            ),
            ("provider", JsonValue::from(provider.id.as_str())),
            ("scope", JsonValue::from(provider.scope.as_str())),
            ("writable", JsonValue::Bool(provider.writable)),
        ])));
    }

    // Providers sorted by id (:168).
    providers.sort_by(|a, b| {
        let ka = a
            .as_object()
            .and_then(|o| o.get("provider"))
            .and_then(JsonValue::as_str)
            .unwrap_or("");
        let kb = b
            .as_object()
            .and_then(|o| o.get("provider"))
            .and_then(JsonValue::as_str)
            .unwrap_or("");
        utf16_cmp_local(ka, kb)
    });

    Ok(JsonValue::Object(JsonObject::from([
        ("capture_id", capture_id),
        ("captured_at", JsonValue::from(spec.captured_at.as_str())),
        ("providers", JsonValue::Array(providers)),
    ])))
}

/// The save-journey's parity gate: requesting ENV without key material
/// refuses with the JS CLI's own sentence, verbatim
/// (bin/checkpoint.mjs:653–656).
pub fn no_env_key_refusal() -> CheckpointError {
    refusal(
        "cli/no-env-key",
        "--env needs a key: pass --key-file <path> or set CHECKPOINT_ENV_KEY. \
         Refusing rather than capturing secrets in the clear.",
        JsonObject::new(),
    )
}
