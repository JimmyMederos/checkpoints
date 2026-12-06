//! ENV-only restore orchestration.

use checkpoint_format::heads::assert_tip_unmoved;
use checkpoint_format::{CheckpointError, JsonObject, JsonValue, RecordId};
use checkpoint_history::capture_provenance;
use checkpoint_history::lanes::{plan_restore, read_manifest, PlanApply, PlanRestore, ENV_LANE};
use checkpoint_history::store::{Resolution, StoreReader};
use checkpoint_integrity::envelope::{open_all, KeyProvider, SealedEntry};

fn flatten(error: checkpoint_history::error::Error) -> CheckpointError {
    error.into_checkpoint("restore env store read")
}

/// One live ENV provider available to restore.
pub trait EnvRestoreProvider {
    /// Provider name, such as `process`.
    fn name(&self) -> &str;
    /// The one authority scope this adapter accepts.
    fn scope(&self) -> &str;
    /// Whether this adapter can apply a patch on this machine.
    fn can_write(&self) -> bool;
    /// Apply one completely pre-opened patch.
    fn apply(&self, patch: &JsonObject, scope: &str) -> Result<EnvApplyOutcome, CheckpointError>;
}

/// A provider's application receipt.
#[derive(Debug, Clone, PartialEq)]
pub struct EnvApplyOutcome {
    /// Number of names the provider applied.
    pub applied: i64,
    /// Applied values. Presentation must redact these.
    pub patch: JsonObject,
    /// Optional provider note.
    pub note: Option<String>,
}

/// Inputs to one ENV restore decision.
pub struct EnvRestoreRequest<'a> {
    /// Composite checkpoint reference; absent selects current/default.
    pub reference: Option<&'a str>,
    /// Optional lane selection exactly as parsed by the CLI.
    pub lanes: Option<&'a [String]>,
    /// Optional trimmed scope selection.
    pub scopes: Option<&'a [String]>,
    /// Available live providers.
    pub providers: &'a [&'a dyn EnvRestoreProvider],
    /// Key provider for a real selected restore.
    pub key_provider: Option<&'a dyn KeyProvider>,
    /// Descriptor-only preview: do not read the manifest or open values.
    pub dry_run: bool,
}

/// Typed ENV restore outcome used by both machine and human presentation.
pub struct EnvRestoreOutcome {
    /// The single head-first resolution used by planning and application.
    pub from: Resolution,
    /// Verified immutable checkpoint record selected by `from`.
    pub record: checkpoint_format::records::CheckpointRecord,
    /// History-owned ENV capture provenance or null.
    pub capture: JsonValue,
    /// Full lane plan, including excluded lanes and notices.
    pub plan: PlanRestore,
    /// Full plan notice rows, including capture provenance notices.
    pub notices: Vec<JsonValue>,
    /// ENV rows this command would apply.
    pub would_apply: Vec<PlanApply>,
    /// Other restorable rows deferred to their owning verbs.
    pub deferred: Vec<JsonValue>,
    /// Provider application receipts; patches remain secret until CLI redaction.
    pub applied: Vec<JsonValue>,
    /// Selected rows whose scope/provider is report-only.
    pub reported: Vec<JsonValue>,
    /// Unselected or unavailable provider rows.
    pub skipped: Vec<JsonValue>,
    /// True only when the real apply branch ran.
    pub executed: bool,
}

fn selected(scopes: Option<&[String]>, scope: &str) -> bool {
    scopes.is_none_or(|rows| rows.iter().any(|row| row == scope))
}

fn summary(row: &JsonValue) -> Result<(String, String, Vec<JsonValue>), CheckpointError> {
    let object = row
        .as_object()
        .expect("history decoder validated provider row");
    let provider = object
        .get("provider")
        .unwrap()
        .as_str()
        .expect("validated")
        .to_string();
    let scope = object
        .get("scope")
        .unwrap()
        .as_str()
        .expect("validated")
        .to_string();
    let entries = object
        .get("entries")
        .unwrap()
        .as_array()
        .expect("validated")
        .to_vec();
    Ok((provider, scope, entries))
}

/// Plan and, unless preview/empty, apply the ENV lane through one resolved record.
pub fn restore_env(
    store: &StoreReader,
    request: &EnvRestoreRequest<'_>,
) -> Result<EnvRestoreOutcome, CheckpointError> {
    let from = store.resolve(request.reference).map_err(flatten)?;
    let id = RecordId::new(from.id.clone())?;
    let record = store.records.read(&id).map_err(flatten)?;
    let plan = plan_restore(&record, &store.registry, request.lanes).map_err(flatten)?;
    let capture = capture_provenance(store, &record).map_err(flatten)?;
    let mut notices: Vec<JsonValue> = plan
        .notices
        .iter()
        .map(|notice| {
            JsonValue::Object(JsonObject::from([
                ("level", JsonValue::from(notice.level.as_str())),
                ("code", JsonValue::from(notice.code)),
                ("lane", JsonValue::from(notice.lane.as_str())),
                ("message", JsonValue::from(notice.message.as_str())),
            ]))
        })
        .collect();
    notices.extend(
        capture
            .as_object()
            .and_then(|object| object.get("notices"))
            .and_then(JsonValue::as_array)
            .map(<[JsonValue]>::to_vec)
            .unwrap_or_default(),
    );
    let would_apply: Vec<PlanApply> = plan
        .apply
        .iter()
        .filter(|row| row.lane == ENV_LANE)
        .cloned()
        .collect();
    let deferred: Vec<JsonValue> = plan
        .apply
        .iter()
        .filter(|row| row.lane != ENV_LANE)
        .map(|row| {
            JsonValue::Object(JsonObject::from([
                ("lane", JsonValue::from(row.lane.as_str())),
                (
                    "reason",
                    JsonValue::from("`restore` applies the ENV lane only"),
                ),
                (
                    "remedy",
                    if row.lane == "files" {
                        use checkpoint_reconcile::restore_command::{render, Destination, Root};
                        let files = render(
                            "restore-files",
                            Some("<ref>"),
                            None,
                            &["--dry-run"],
                            Destination {
                                root: Some(Root::Template("<dir>")),
                                ..Default::default()
                            },
                        );
                        let load =
                            render("load", Some("<head>"), None, &[], Destination::default());
                        JsonValue::from(match (files.code(), load.code()) {
                            (Some(files), Some(load)) => format!(
                                "{files} or {load}, which restores files as part of loading a save file."
                            ),
                            _ => format!("{} Alternatively, {}", files.plain(), load.plain()),
                        })
                    } else {
                        JsonValue::Null
                    },
                ),
            ]))
        })
        .collect();
    let empty = || EnvRestoreOutcome {
        from: from.clone(),
        record: record.clone(),
        capture: capture.clone(),
        plan: plan.clone(),
        notices: notices.clone(),
        would_apply: would_apply.clone(),
        deferred: deferred.clone(),
        applied: Vec::new(),
        reported: Vec::new(),
        skipped: Vec::new(),
        executed: false,
    };
    if request.dry_run || would_apply.is_empty() {
        return Ok(empty());
    }

    let payload =
        read_manifest(&store.blobs, &store.registry, &record, ENV_LANE).map_err(flatten)?;
    let provider_rows = payload
        .as_object()
        .and_then(|object| object.get("providers"))
        .and_then(JsonValue::as_array)
        .expect("history decoder validated providers");
    let capture_id = payload
        .as_object()
        .and_then(|object| object.get("capture_id"));

    struct ApplyTarget<'a> {
        provider_name: String,
        scope: String,
        entries: Vec<JsonValue>,
        adapter: &'a dyn EnvRestoreProvider,
    }
    let mut targets = Vec::new();
    let mut reported = Vec::new();
    let mut skipped = Vec::new();
    for row in provider_rows {
        let (provider_name, scope, entries) = summary(row)?;
        let base = || {
            JsonObject::from([
                ("provider", JsonValue::from(provider_name.as_str())),
                ("scope", JsonValue::from(scope.as_str())),
                ("entry_count", JsonValue::Int(entries.len() as i64)),
            ])
        };
        if !selected(request.scopes, &scope) {
            let mut value = base();
            value.set("reason", JsonValue::from("scope-not-selected"));
            skipped.push(JsonValue::Object(value));
            continue;
        }
        if matches!(scope.as_str(), "machine" | "toolchain") {
            let mut value = base();
            value.set(
                "reason",
                JsonValue::from(format!("{scope} scope is report-only in v1")),
            );
            value.set(
                "would_change",
                JsonValue::Array(
                    entries
                        .iter()
                        .map(|entry| entry.as_object().unwrap().get("name").unwrap().clone())
                        .collect(),
                ),
            );
            reported.push(JsonValue::Object(value));
            continue;
        }
        let named: Vec<_> = request
            .providers
            .iter()
            .copied()
            .filter(|provider| provider.name() == provider_name)
            .collect();
        let adapter = named
            .iter()
            .rev()
            .copied()
            .find(|provider| provider.scope() == scope);
        let Some(adapter) = adapter else {
            if !named.is_empty() {
                let registered_scopes = named
                    .iter()
                    .map(|provider| JsonValue::from(provider.scope()))
                    .collect();
                return Err(checkpoint_format::error::refusal(
                    "env/provider-scope-mismatch",
                    format!(
                        "provider {provider_name} is registered for {}, not captured scope {scope}",
                        named
                            .iter()
                            .map(|provider| provider.scope())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                    JsonObject::from([
                        ("provider", JsonValue::from(provider_name.as_str())),
                        ("captured_scope", JsonValue::from(scope.as_str())),
                        ("registered_scopes", JsonValue::Array(registered_scopes)),
                    ]),
                ));
            }
            let mut value = base();
            value.set(
                "reason",
                JsonValue::from("no live provider registered for this capture"),
            );
            skipped.push(JsonValue::Object(value));
            continue;
        };
        if !adapter.can_write() {
            let mut value = base();
            value.set(
                "reason",
                JsonValue::from("provider declares itself read-only on this machine"),
            );
            value.set(
                "would_change",
                JsonValue::Array(
                    entries
                        .iter()
                        .map(|entry| entry.as_object().unwrap().get("name").unwrap().clone())
                        .collect(),
                ),
            );
            reported.push(JsonValue::Object(value));
            continue;
        }
        targets.push(ApplyTarget {
            provider_name,
            scope,
            entries,
            adapter,
        });
    }

    let sealed: Vec<SealedEntry> = targets
        .iter()
        .flat_map(|target| {
            target.entries.iter().map(|entry| SealedEntry {
                name: entry.as_object().unwrap().get("name").unwrap().clone(),
                scope: JsonValue::from(target.scope.as_str()),
                envelope: entry.as_object().unwrap().get("envelope").unwrap().clone(),
            })
        })
        .collect();
    let opened = if sealed.is_empty() {
        Vec::new()
    } else {
        let key = request.key_provider.ok_or_else(|| {
            let first = sealed.first().expect("nonempty sealed set");
            checkpoint_format::error::refusal(
                "env/no-key-provider",
                "sealing ENV values requires a KeyProvider with getKey({keyId, keyVersion})",
                JsonObject::from([
                    ("entry", first.name.clone()),
                    ("scope", first.scope.clone()),
                ]),
            )
        })?;
        open_all(key, &sealed, capture_id)?
    };
    let mut values = opened.into_iter();

    // Revalidate the exact source head after every read and before the first
    // provider effect. Raw record references have no mutable tip witness.
    if let Some(head) = from.head.as_deref() {
        let actual = match store.heads.read(head) {
            Ok(value) => value
                .as_object()
                .and_then(|object| object.get("checkpoint_id"))
                .and_then(JsonValue::as_str)
                .map(str::to_string),
            Err(error) if error.code_string() == "head/missing" => None,
            Err(error) => return Err(flatten(error)),
        };
        assert_tip_unmoved(head, Some(from.id.as_str()), actual.as_deref())?;
    }

    let mut applied = Vec::new();
    for target in targets {
        let mut patch = JsonObject::new();
        for _ in &target.entries {
            let row = values.next().expect("one opened value per sealed entry");
            let object = row.as_object().expect("open_all row");
            patch.set(
                object
                    .get("name")
                    .unwrap()
                    .as_str()
                    .expect("validated name"),
                object.get("value").unwrap().clone(),
            );
        }
        let receipt = target.adapter.apply(&patch, &target.scope)?;
        let mut row = JsonObject::from([
            ("provider", JsonValue::from(target.provider_name.as_str())),
            ("scope", JsonValue::from(target.scope.as_str())),
            ("applied", JsonValue::Int(receipt.applied)),
            ("patch", JsonValue::Object(receipt.patch)),
        ]);
        if let Some(note) = receipt.note {
            row.set("note", JsonValue::from(note));
        }
        applied.push(JsonValue::Object(row));
    }

    Ok(EnvRestoreOutcome {
        from,
        record,
        capture,
        plan,
        notices,
        would_apply,
        deferred,
        applied,
        reported,
        skipped,
        executed: true,
    })
}
