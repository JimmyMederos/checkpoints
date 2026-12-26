//! `store.json` schema: integrity stamping, and a strict decode that
//! tolerates (but never consults) the retired `settings.chunking` block.
//!
//! Recognize well-formed future versions before applying the supported
//! versions' integrity and schema checks. Store ownership
//! (`store/foreign-store`) is a separate call because the expected
//! project/root ids come from the caller, not the file.

use std::path::Path;

use crate::canonical::{hash_canonical, omit};
use crate::error::{refusal, CheckpointError};
use crate::parse::parse_json;
use crate::records::schema_version_major;
use crate::value::{JsonObject, JsonValue};

pub const STORE_FILE: &str = "store.json";
/// New stores and explicit upgrades use this schema. Older binaries must
/// refuse a store before encountering a split file list or undoing a head
/// with automatic saves they cannot recognize (H219).
pub const STORE_SCHEMA_VERSION: &str = "3.0";
/// Store schema majors this engine can open.
pub const SUPPORTED_STORE_MAJORS: [i64; 3] = [1, 2, 3];
/// The first store schema major that may contain pack files.
pub const STORE_PACKS_MAJOR: i64 = 2;
/// First schema covering split file lists and automatic worktree saves.
const STORE_PROTECTION_MAJOR: i64 = 3;

/// How many rescue heads (`rescue: true`, unpromoted, not current) GC keeps
/// before it closes the oldest. Overridable by `store.json`
/// `retention.max_rescue_heads`.
pub const DEFAULT_MAX_RESCUE_HEADS: u64 = 8;

/// Upper sanity bound for `retention.max_rescue_heads` (a typo guard, not a
/// policy: anything this large is "unbounded" in practice).
pub const MAX_RESCUE_HEADS_CEILING: u64 = 1_000_000;

/// How many days GC keeps the rescue of a reclaimed workspace (a head that
/// carries a `workspace` field and `rescue: true`) before it closes the head.
/// Overridable by `store.json` `retention.workspace_rescue_days`. These heads
/// are retained per workspace by age and are never counted against
/// [`DEFAULT_MAX_RESCUE_HEADS`].
pub const DEFAULT_WORKSPACE_RESCUE_DAYS: u64 = 30;

/// Upper sanity bound for `retention.workspace_rescue_days` (a typo guard).
pub const MAX_WORKSPACE_RESCUE_DAYS_CEILING: u64 = 36_500;

/// How many days GC keeps the saves of a worktree that Git has no more.
/// Overridable by `store.json` `retention.removed_worktree_days`, a number of days
/// or [`NEVER`].
pub const DEFAULT_REMOVED_WORKTREE_DAYS: u64 = 90;
pub const REMOVED_WORKTREE_DAYS: &str = "removed_worktree_days";
pub const NEVER: &str = "never";

/// The writeConfig stamp: `integrity = hashCanonical(config − ["integrity"])`.
/// Pure — no I/O. The returned object carries `integrity` last, matching
/// an object spread (canonicalization sorts keys, so this is observable only
/// through iteration).
///
/// HONEST LIMIT: this is an UNKEYED hash. It
/// detects bit rot and an edit made without recomputing; it does not resist
/// someone who can write to the store.
pub fn stamp_config(config: &JsonObject) -> Result<JsonObject, CheckpointError> {
    let mut stamped = omit(config, &["integrity"]);
    let integrity = hash_canonical(&JsonValue::Object(stamped.clone()))?;
    stamped.set("integrity", JsonValue::from(integrity));
    Ok(stamped)
}

/// A decoded, integrity-checked store config. Accessors are typed views;
/// the raw object stays available because `loadConfig` deliberately has NO
/// unknown-key check (a retired setting parses and is ignored, never
/// refused — see below).
#[derive(Debug, Clone)]
pub struct StoreConfig {
    value: JsonObject,
}

impl StoreConfig {
    pub fn value(&self) -> &JsonObject {
        &self.value
    }

    fn str_field(&self, key: &str) -> Option<&str> {
        self.value.get(key).and_then(JsonValue::as_str)
    }

    pub fn schema_version(&self) -> Option<&str> {
        self.str_field("schema_version")
    }

    /// Whether this store's schema allows pack files to be written.
    pub fn allows_packs(&self) -> bool {
        self.major_at_least(STORE_PACKS_MAJOR)
    }

    /// Writers targeting an older schema must keep using inline file lists.
    /// Readers accept both codecs, including on pre-release 2.x stores.
    pub fn allows_files_v2(&self) -> bool {
        self.major_at_least(STORE_PROTECTION_MAJOR)
    }

    /// All writers opening this schema must recognize automatic saves (H219).
    pub fn allows_protection(&self) -> bool {
        self.major_at_least(STORE_PROTECTION_MAJOR)
    }

    fn major_at_least(&self, minimum: i64) -> bool {
        self.value
            .get("schema_version")
            .and_then(schema_version_major)
            .is_some_and(|m| m >= minimum)
    }

    pub fn project_id(&self) -> Option<&str> {
        self.str_field("project_id")
    }

    pub fn root_id(&self) -> Option<&str> {
        self.str_field("root_id")
    }

    pub fn integrity(&self) -> Option<&str> {
        self.str_field("integrity")
    }

    /// The `settings` block, whatever it contains — including a retired
    /// `chunking` block, which NOTHING in this engine consults.
    pub fn settings(&self) -> Option<&JsonObject> {
        self.value.get("settings").and_then(JsonValue::as_object)
    }

    /// The rescue-head bound GC applies: `retention.max_rescue_heads` when
    /// the config carries it, else [`DEFAULT_MAX_RESCUE_HEADS`]. The whole
    /// `retention` block is optional, so every config minted before it
    /// existed stays valid (and its integrity hash untouched). A block that
    /// IS present but malformed refuses `store/config-bad-retention`: GC
    /// deletes names, and a guessed bound (a string read as 0) is exactly
    /// how a destructive pass closes the wrong heads.
    pub fn max_rescue_heads(&self, root: &str) -> Result<u64, CheckpointError> {
        self.retention(root, "max_rescue_heads", MAX_RESCUE_HEADS_CEILING, "")
            .map(|n| n.flatten().unwrap_or(DEFAULT_MAX_RESCUE_HEADS))
    }

    /// The age, in days, after which GC closes the rescue head of a
    /// reclaimed workspace: `retention.workspace_rescue_days` when present,
    /// else [`DEFAULT_WORKSPACE_RESCUE_DAYS`]. Malformed refuses
    /// `store/config-bad-retention`, for the same reason `max_rescue_heads`
    /// does: a guessed age is how a destructive pass closes the wrong heads.
    pub fn workspace_rescue_days(&self, root: &str) -> Result<u64, CheckpointError> {
        let ceiling = MAX_WORKSPACE_RESCUE_DAYS_CEILING;
        self.retention(root, "workspace_rescue_days", ceiling, "")
            .map(|n| n.flatten().unwrap_or(DEFAULT_WORKSPACE_RESCUE_DAYS))
    }

    /// How many days after Git was seen to have a worktree no more GC lets go of its
    /// saves: `retention.removed_worktree_days`, else [`DEFAULT_REMOVED_WORKTREE_DAYS`].
    /// `None`: it is "never". Malformed refuses, as the others do.
    pub fn removed_worktree_days(&self, root: &str) -> Result<Option<u64>, CheckpointError> {
        let ceiling = MAX_WORKSPACE_RESCUE_DAYS_CEILING;
        self.retention(root, REMOVED_WORKTREE_DAYS, ceiling, NEVER)
            .map(|n| n.unwrap_or(Some(DEFAULT_REMOVED_WORKTREE_DAYS)))
    }

    /// `retention.<key>`: `None` where it is not set, `Some(None)` where it is the
    /// word `never` (empty: there is no such word for this key).
    fn retention(
        &self,
        root: &str,
        key: &str,
        ceiling: u64,
        never: &str,
    ) -> Result<Option<Option<u64>>, CheckpointError> {
        let bad = |why: &str, found: &JsonValue| {
            let or = if never.is_empty() {
                String::new()
            } else {
                format!(", or \"{never}\"")
            };
            refusal(
                "store/config-bad-retention",
                format!(
                    "store config at {} has an invalid retention.{key}: {why}",
                    Path::new(root).join(STORE_FILE).to_string_lossy()
                ),
                JsonObject::from([
                    ("root", JsonValue::from(root)),
                    ("found", found.clone()),
                    (
                        "expected",
                        JsonValue::from(format!("an integer from 1 to {ceiling}{or}")),
                    ),
                ]),
            )
        };
        let Some(retention) = self.value.get("retention") else {
            return Ok(None);
        };
        let Some(retention) = retention.as_object() else {
            return Err(bad("retention must be an object", retention));
        };
        match retention.get(key) {
            None => Ok(None),
            Some(JsonValue::Int(n)) if (1..=ceiling as i64).contains(n) => {
                Ok(Some(Some(*n as u64)))
            }
            Some(word) if !never.is_empty() && word.as_str() == Some(never) => Ok(Some(None)),
            Some(other) => Err(bad("not an integer in range", other)),
        }
    }
}

/// Strict store-config decode (minus the ENOENT branch —
/// absent-vs-unreadable is a store-lane distinction). `root` is the store
/// root path, used only in refusal messages and details.
///
/// - Well-formed future schema → `store/unknown-schema-major`.
/// - Otherwise a mismatched `integrity` string produces
///   `store/config-tampered`. An absent or non-string integrity is unchecked.
/// - Unparseable, non-object or invalid-version configs → `store/config-unreadable`.
/// - A retired `settings.chunking` block parses and is IGNORED, never
///   refused. There is deliberately no unknown-key check; adding one would
///   brick every store minted before 2026-08-09.
pub fn decode_config(text: &str, root: &str) -> Result<StoreConfig, CheckpointError> {
    let store_file = Path::new(root).join(STORE_FILE);
    let store_file = store_file.to_string_lossy();
    let value = parse_json(text).map_err(|error| {
        refusal(
            "store/config-unreadable",
            format!(
                "store config at {store_file} is not valid JSON (truncated or corrupt): {}",
                error.message
            ),
            JsonObject::from([
                ("root", JsonValue::from(root)),
                ("cause", JsonValue::from(error.message)),
            ]),
        )
    })?;

    // JSON that is not an object (`[1,2]`, `7`) is a damaged config, not a
    // store of an unknown schema.
    let Some(object) = value.into_object() else {
        return Err(refusal(
            "store/config-unreadable",
            format!("store config at {store_file} is not a JSON object (truncated or corrupt)"),
            JsonObject::from([
                ("root", JsonValue::from(root)),
                ("cause", JsonValue::from("not a JSON object")),
            ]),
        ));
    };

    let found_version = object.get("schema_version");
    let major = found_version.and_then(schema_version_major);
    if major.is_some_and(|major| major > STORE_PROTECTION_MAJOR) {
        let found_display = found_version
            .and_then(JsonValue::as_str)
            .unwrap_or_default();
        return Err(refusal(
            "store/unknown-schema-major",
            format!(
                "store at {root} is schema {found_display}; this version of ckpt speaks {STORE_SCHEMA_VERSION}"
            ),
            JsonObject::from([
                ("root", JsonValue::from(root)),
                ("found", found_version.cloned().unwrap_or(JsonValue::Null)),
                ("speaks", JsonValue::from(STORE_SCHEMA_VERSION)),
            ]),
        ));
    }

    // The only store file that is neither a content address nor a name
    // carries its own hash for exactly that reason.
    if let Some(claimed) = object.get("integrity").and_then(JsonValue::as_str) {
        let actual = hash_canonical(&JsonValue::Object(omit(&object, &["integrity"])))?;
        if actual != claimed {
            return Err(refusal(
                "store/config-tampered",
                format!("store config at {store_file} does not match its integrity hash"),
                JsonObject::from([
                    ("root", JsonValue::from(root)),
                    ("claimed", JsonValue::from(claimed)),
                    ("actual", JsonValue::from(actual)),
                ]),
            ));
        }
    }

    if !major.is_some_and(|major| SUPPORTED_STORE_MAJORS.contains(&major)) {
        return Err(refusal(
            "store/config-unreadable",
            format!("store config at {store_file} has a missing or invalid schema_version"),
            JsonObject::from([
                ("root", JsonValue::from(root)),
                ("found", found_version.cloned().unwrap_or(JsonValue::Null)),
            ]),
        ));
    }

    Ok(StoreConfig { value: object })
}

/// The ownership check from `loadConfig`: the config's `project_id` and
/// `root_id` must be the ones the caller asked to open.
pub fn assert_store_ownership(
    config: &StoreConfig,
    project_id: &str,
    root_id: &str,
    root: &str,
) -> Result<(), CheckpointError> {
    if config.project_id() != Some(project_id) || config.root_id() != Some(root_id) {
        return Err(refusal(
            "store/foreign-store",
            format!(
                "store at {root} belongs to {}/{}, not {project_id}/{root_id}",
                config.project_id().unwrap_or("null"),
                config.root_id().unwrap_or("null")
            ),
            JsonObject::from([
                ("root", JsonValue::from(root)),
                (
                    "found",
                    JsonValue::Object(JsonObject::from([
                        (
                            "project_id",
                            config
                                .value
                                .get("project_id")
                                .cloned()
                                .unwrap_or(JsonValue::Null),
                        ),
                        (
                            "root_id",
                            config
                                .value
                                .get("root_id")
                                .cloned()
                                .unwrap_or(JsonValue::Null),
                        ),
                    ])),
                ),
                (
                    "wanted",
                    JsonValue::Object(JsonObject::from([
                        ("project_id", JsonValue::from(project_id)),
                        ("root_id", JsonValue::from(root_id)),
                    ])),
                ),
            ]),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::canonical::canonicalize;

    fn config_object() -> JsonObject {
        JsonObject::from([
            ("schema_version", JsonValue::from(STORE_SCHEMA_VERSION)),
            ("project_id", JsonValue::from("proj")),
            ("root_id", JsonValue::from("root")),
            (
                "settings",
                JsonValue::Object(JsonObject::from([(
                    "env_key_kdf",
                    JsonValue::Object(JsonObject::from([
                        ("algorithm", JsonValue::from("scrypt")),
                        ("salt", JsonValue::from("AAAAAAAAAAAAAAAAAAAAAA==")),
                    ])),
                )])),
            ),
        ])
    }

    fn stamped_text(config: &JsonObject) -> String {
        canonicalize(&JsonValue::Object(stamp_config(config).unwrap())).unwrap()
    }

    #[test]
    fn stamp_then_decode_round_trips() {
        let config = decode_config(&stamped_text(&config_object()), "/store").unwrap();
        assert_eq!(config.schema_version(), Some(STORE_SCHEMA_VERSION));
        assert!(config.allows_packs(), "a fresh store may hold packs");
        assert_eq!(config.project_id(), Some("proj"));
        assert_eq!(config.root_id(), Some("root"));
        assert_eq!(config.integrity().unwrap().len(), 64);
    }

    #[test]
    fn tampered_config_refuses() {
        let mut stamped = stamp_config(&config_object()).unwrap();
        stamped.set("project_id", JsonValue::from("edited"));
        let err = decode_config(
            &canonicalize(&JsonValue::Object(stamped)).unwrap(),
            "/store",
        )
        .unwrap_err();
        assert_eq!(err.code, "store/config-tampered");
        assert!(err.detail.contains_key("claimed"));
        assert!(err.detail.contains_key("actual"));
    }

    #[test]
    fn retired_chunking_block_is_tolerated_not_consulted() {
        // Stores minted before 2026-08-09 carry settings.chunking, stamped
        // under the integrity hash. It must parse and be ignored.
        let mut config = config_object();
        config.set(
            "settings",
            JsonValue::Object(JsonObject::from([
                (
                    "chunking",
                    JsonValue::Object(JsonObject::from([
                        ("min", JsonValue::Int(262144)),
                        ("target", JsonValue::Int(1048576)),
                        ("max", JsonValue::Int(8388608)),
                    ])),
                ),
                ("anything_else", JsonValue::from("future keys too")),
            ])),
        );
        let config = decode_config(&stamped_text(&config), "/store").unwrap();
        assert!(config.settings().unwrap().contains_key("chunking"));
    }

    #[test]
    fn retention_is_optional_defaulted_and_validated() {
        let plain = decode_config(&stamped_text(&config_object()), "/store").unwrap();
        assert_eq!(plain.max_rescue_heads("/store").unwrap(), 8);

        let with = |retention: JsonValue| {
            let mut config = config_object();
            config.set("retention", retention);
            decode_config(&stamped_text(&config), "/store").unwrap()
        };
        let limit = |n: JsonValue| {
            with(JsonValue::Object(JsonObject::from([(
                "max_rescue_heads",
                n,
            )])))
        };
        assert_eq!(
            limit(JsonValue::Int(3)).max_rescue_heads("/store").unwrap(),
            3
        );
        // An empty block is the default, not an error.
        assert_eq!(
            with(JsonValue::Object(JsonObject::new()))
                .max_rescue_heads("/store")
                .unwrap(),
            8
        );
        for bad in [
            JsonValue::Int(0),
            JsonValue::Int(-1),
            JsonValue::from("8"),
            JsonValue::Null,
            JsonValue::Bool(true),
        ] {
            let err = limit(bad).max_rescue_heads("/store").unwrap_err();
            assert_eq!(err.code, "store/config-bad-retention");
        }
        let err = with(JsonValue::from("x"))
            .max_rescue_heads("/store")
            .unwrap_err();
        assert_eq!(err.code, "store/config-bad-retention");
    }

    #[test]
    fn workspace_rescue_days_default_to_thirty_and_are_validated() {
        let plain = decode_config(&stamped_text(&config_object()), "/store").unwrap();
        assert_eq!(plain.workspace_rescue_days("/store").unwrap(), 30);

        let days = |n: JsonValue| {
            let mut config = config_object();
            config.set(
                "retention",
                JsonValue::Object(JsonObject::from([("workspace_rescue_days", n)])),
            );
            decode_config(&stamped_text(&config), "/store").unwrap()
        };
        assert_eq!(
            days(JsonValue::Int(7))
                .workspace_rescue_days("/store")
                .unwrap(),
            7
        );
        // The other retention key does not move it, and it does not move that.
        let mut config = config_object();
        config.set(
            "retention",
            JsonValue::Object(JsonObject::from([("max_rescue_heads", JsonValue::Int(2))])),
        );
        let config = decode_config(&stamped_text(&config), "/store").unwrap();
        assert_eq!(config.workspace_rescue_days("/store").unwrap(), 30);
        assert_eq!(config.max_rescue_heads("/store").unwrap(), 2);
        for bad in [
            JsonValue::Int(0),
            JsonValue::Int(-3),
            JsonValue::Int(40_000),
            JsonValue::from("30"),
            JsonValue::Null,
        ] {
            let err = days(bad).workspace_rescue_days("/store").unwrap_err();
            assert_eq!(err.code, "store/config-bad-retention");
        }
    }

    #[test]
    fn removed_worktree_days_default_to_ninety_and_can_be_never() {
        let days = |retention: JsonObject| {
            let mut config = config_object();
            config.set("retention", JsonValue::Object(retention));
            decode_config(&stamped_text(&config), "/store")
                .unwrap()
                .removed_worktree_days("/store")
        };
        let set = |n: JsonValue| days(JsonObject::from([("removed_worktree_days", n)]));
        assert_eq!(days(JsonObject::new()).unwrap(), Some(90));
        assert_eq!(set(JsonValue::Int(1)).unwrap(), Some(1));
        assert_eq!(set(JsonValue::from("never")).unwrap(), None);
        for bad in [
            JsonValue::Int(0),
            JsonValue::Int(36_501),
            JsonValue::from("90"),
            JsonValue::Null,
        ] {
            assert_eq!(set(bad).unwrap_err().code, "store/config-bad-retention");
        }
        // The word is of this key alone.
        let mut config = config_object();
        let never = JsonObject::from([("workspace_rescue_days", JsonValue::from("never"))]);
        config.set("retention", JsonValue::Object(never));
        let config = decode_config(&stamped_text(&config), "/store").unwrap();
        assert!(config.workspace_rescue_days("/store").is_err());
    }

    #[test]
    fn absent_integrity_is_not_checked() {
        // Same as loadConfig: only a string `integrity` triggers the check.
        let text = canonicalize(&JsonValue::Object(config_object())).unwrap();
        assert!(decode_config(&text, "/store").is_ok());
    }

    #[test]
    fn unreadable_config_refuses_with_cause() {
        let err = decode_config("{ torn", "/store").unwrap_err();
        assert_eq!(err.code, "store/config-unreadable");
        // The path is spelled by the platform's own separator.
        let expected = Path::new("/store").join("store.json");
        assert!(err.message.contains(&*expected.to_string_lossy()));
        assert!(err.detail.contains_key("cause"));
    }

    #[test]
    fn store_schema_controls_what_writers_can_publish() {
        for (version, packs, files_v2) in [
            ("1.0", false, false),
            ("1.9", false, false),
            ("2.0", true, false),
            ("2.4", true, false),
            ("3.0", true, true),
            ("3.4", true, true),
        ] {
            let mut config = config_object();
            config.set("schema_version", JsonValue::from(version));
            let decoded = decode_config(&stamped_text(&config), "/store").unwrap();
            assert_eq!(decoded.allows_packs(), packs, "{version}");
            assert_eq!(decoded.allows_files_v2(), files_v2, "{version}");
            assert_eq!(decoded.allows_protection(), files_v2, "{version}");
        }
    }

    #[test]
    fn unknown_schema_major_refuses() {
        let mut config = config_object();
        config.set("schema_version", JsonValue::from("4.0"));
        let err = decode_config(&stamped_text(&config), "/store").unwrap_err();
        assert_eq!(err.code, "store/unknown-schema-major");
        assert_eq!(
            err.detail.get("speaks"),
            Some(&JsonValue::from(STORE_SCHEMA_VERSION))
        );
    }

    #[test]
    fn unknown_major_is_refused_before_its_integrity_is_interpreted() {
        let mut stamped = stamp_config(&config_object()).unwrap();
        stamped.set("schema_version", JsonValue::from("4.0"));
        let error = decode_config(
            &canonicalize(&JsonValue::Object(stamped)).unwrap(),
            "/store",
        )
        .unwrap_err();
        assert_eq!(error.code, "store/unknown-schema-major");
    }

    #[test]
    fn foreign_store_refuses_with_found_and_wanted() {
        let config = decode_config(&stamped_text(&config_object()), "/store").unwrap();
        assert!(assert_store_ownership(&config, "proj", "root", "/store").is_ok());
        let err = assert_store_ownership(&config, "other", "root", "/store").unwrap_err();
        assert_eq!(err.code, "store/foreign-store");
        assert!(err.detail.contains_key("found"));
        assert!(err.detail.contains_key("wanted"));
    }
}
