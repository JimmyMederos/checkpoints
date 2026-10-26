//! Manual fresh linked-worktree fixture driver for the opt-in prototype.
//! It never changes identity/permissions or provisions a running service.

#[cfg(target_os = "linux")]
mod app {
    use std::io::Write;
    use std::path::PathBuf;

    use checkpoint_format::{CheckpointError, JsonObject, JsonValue};
    use checkpoint_fs::broker::{ProtectedRoot, Registration};
    use checkpoint_fs::HandleIdentity;
    use checkpoint_store::broker_pins::BrokerPins;
    use checkpoint_workspace::linked_transaction::{LinkedConfig, LinkedSession};

    fn fail(message: &str) -> CheckpointError {
        checkpoint_format::error::refusal("broker/driver-usage", message, JsonObject::new())
    }

    fn text<'a>(o: &'a JsonObject, key: &str) -> Result<&'a str, CheckpointError> {
        o.get(key)
            .and_then(JsonValue::as_str)
            .ok_or_else(|| fail("missing string in frozen request"))
    }

    fn number(o: &JsonObject, key: &str) -> Result<u64, CheckpointError> {
        o.get(key)
            .and_then(JsonValue::as_int)
            .and_then(|n| u64::try_from(n).ok())
            .ok_or_else(|| fail("invalid number in frozen request"))
    }

    fn identity(o: &JsonObject, key: &str) -> Result<HandleIdentity, CheckpointError> {
        let o = o
            .get(key)
            .and_then(JsonValue::as_object)
            .ok_or_else(|| fail("missing identity"))?;
        Ok(HandleIdentity {
            device: text(o, "device")?
                .parse()
                .map_err(|_| fail("invalid device"))?,
            inode: text(o, "inode")?
                .parse()
                .map_err(|_| fail("invalid inode"))?,
        })
    }

    fn config(path: &str) -> Result<(LinkedConfig, u64), CheckpointError> {
        let metadata =
            std::fs::symlink_metadata(path).map_err(|_| fail("request cannot be inspected"))?;
        if !metadata.is_file() || metadata.len() > 64 * 1024 {
            return Err(fail("request must be a bounded regular file"));
        }
        let bytes = std::fs::read(path).map_err(|_| fail("request cannot be read"))?;
        let value = checkpoint_format::parse_json_bytes(&bytes)?;
        let o = value
            .as_object()
            .ok_or_else(|| fail("request must be an object"))?;
        Ok((
            LinkedConfig {
                store: PathBuf::from(text(o, "store")?),
                workspace: PathBuf::from(text(o, "workspace")?),
                git: PathBuf::from(text(o, "git")?),
                common: PathBuf::from(text(o, "common")?),
                protected: PathBuf::from(text(o, "protected")?),
                store_identity: identity(o, "store_identity")?,
                source_identity: identity(o, "source_identity")?,
                source_parent_identity: identity(o, "source_parent_identity")?,
                git_identity: identity(o, "git_identity")?,
                git_parent_identity: identity(o, "git_parent_identity")?,
                common_identity: identity(o, "common_identity")?,
                protected_identity: identity(o, "protected_identity")?,
                instance_id: text(o, "instance_id")?.into(),
                operation_id: text(o, "operation_id")?.into(),
                project_id: text(o, "project_id")?.into(),
                workspace_id: text(o, "workspace_id")?.into(),
                worktree_id: text(o, "worktree_id")?.into(),
                marker_nonce: text(o, "marker_nonce")?.into(),
                keep_branch: o
                    .get("keep_branch")
                    .and_then(JsonValue::as_bool)
                    .ok_or_else(|| fail("missing keep_branch boolean"))?,
                project_uid: number(o, "project_uid")?
                    .try_into()
                    .map_err(|_| fail("UID out of range"))?,
                trusted_admin_uid: number(o, "trusted_admin_uid")?
                    .try_into()
                    .map_err(|_| fail("UID out of range"))?,
                mount_id: text(o, "mount_id")?
                    .parse()
                    .map_err(|_| fail("invalid mount ID"))?,
            },
            number(o, "now_ms")?,
        ))
    }

    fn emit(value: JsonObject) {
        let encoded = checkpoint_format::canonicalize(&JsonValue::Object(value))
            .expect("bounded driver JSON");
        let mut out = std::io::stdout().lock();
        writeln!(out, "{encoded}").expect("driver stdout");
        out.flush().expect("driver flush");
    }

    fn boundary(name: &str) {
        emit(JsonObject::from([
            ("kind", JsonValue::from("boundary")),
            ("name", JsonValue::from(name)),
        ]));
        if std::env::var("CHECKPOINT_BROKER_PAUSE_AT").as_deref() == Ok(name) {
            // A parent-owned fixture controller releases this one boundary by
            // writing one line or kills its exact child. EOF is a refusal to
            // proceed, not permission to continue a destructive operation.
            let _profile_pause =
                checkpoint_fs::profile::span(checkpoint_fs::profile::Metric::FixturePause);
            let mut line = String::new();
            if std::io::stdin().read_line(&mut line).unwrap_or(0) == 0 || line.trim() != "continue"
            {
                std::process::exit(87);
            }
        }
    }

    fn run(args: &[String]) -> Result<JsonObject, CheckpointError> {
        if args.len() < 2 {
            return Err(fail("expected command and frozen request path"));
        }
        let command = args[0].as_str();
        let (config, now) = config(&args[1])?;
        let authorization = if command == "authorized-finish" {
            if args.len() != 3 {
                return Err(fail(
                    "authorized-finish requires an exact authorization file",
                ));
            }
            let path = &args[2];
            let metadata = std::fs::symlink_metadata(path)
                .map_err(|_| fail("release authorization cannot be inspected"))?;
            if !metadata.is_file() || metadata.len() > 64 * 1024 {
                return Err(fail("release authorization must be a bounded regular file"));
            }
            use std::io::Read;
            let mut bytes = Vec::new();
            std::fs::File::open(path)
                .map_err(|_| fail("release authorization cannot be opened"))?
                .take(64 * 1024 + 1)
                .read_to_end(&mut bytes)
                .map_err(|_| fail("release authorization cannot be read"))?;
            if bytes.len() > 64 * 1024 {
                return Err(fail("release authorization exceeds byte bound"));
            }
            Some(
                checkpoint_format::parse_json_bytes(&bytes)?
                    .into_object()
                    .ok_or_else(|| fail("release authorization must be an object"))?,
            )
        } else {
            if args.len() != 2 {
                return Err(fail("unexpected arguments"));
            }
            None
        };
        if command == "enroll" {
            let _boundary = ProtectedRoot::open(
                &config.store,
                Registration {
                    project_uid: config.project_uid,
                    trusted_admin_uid: config.trusted_admin_uid,
                    mount_id: config.mount_id,
                    protected_identity: config.store_identity,
                    source_identity: config.source_identity,
                },
            )?;
            let initialized = checkpoint_store::init_store_legacy_loose(
                &config.store,
                &config.project_id,
                "broker-fixture/root",
                || now,
            )?;
            if !initialized.created {
                return Err(fail(
                    "enrollment requires a newly initialized empty fixture",
                ));
            }
            BrokerPins::enable_fresh_linked(initialized.store.publisher(), &config.instance_id)?;
            return Ok(JsonObject::from([("enrolled", JsonValue::Bool(true))]));
        }
        // Fixture head removal and real GC share store admission, but do not
        // acquire the transaction executor guard. Both may run while it pauses.
        if matches!(command, "gc" | "remove-heads" | "advance-journal") {
            // GC may run while another transaction executor holds its guard.
            // Only the separately registered B-private store boundary is needed.
            let _boundary = ProtectedRoot::open(
                &config.store,
                Registration {
                    project_uid: config.project_uid,
                    trusted_admin_uid: config.trusted_admin_uid,
                    mount_id: config.mount_id,
                    protected_identity: config.store_identity,
                    source_identity: config.source_identity,
                },
            )?;
            let publisher = checkpoint_store::Publisher::open(&config.store)?;
            BrokerPins::open(&publisher, &config.instance_id)?;
            if command == "advance-journal" {
                return checkpoint_store::with_lock(
                    &config.store,
                    "broker-fixture-history",
                    |_| {
                        let authority = checkpoint_fs::PlatformRootedDir::open(&config.store)?;
                        if authority.identity() != config.store_identity {
                            return Err(fail("fixture store identity changed"));
                        }
                        if config.project_id != "conformance/project" {
                            return Err(fail(
                                "journal aging is restricted to the manual fixture project",
                            ));
                        }
                        let reader = checkpoint_history::StoreReader::new(&config.store);
                        if !reader
                            .heads
                            .list()
                            .map_err(|e| e.into_checkpoint("fixture heads"))?
                            .is_empty()
                        {
                            return Err(fail(
                                "remove fixture heads before advancing offered history",
                            ));
                        }
                        let before = authority
                            .read_file_bounded(
                                "journal.jsonl",
                                checkpoint_fs::ByteBudget::JOURNAL_BYTES,
                            )?
                            .unwrap_or_default();
                        let scan = reader
                            .journal
                            .scan()
                            .map_err(|e| e.into_checkpoint("fixture journal"))?;
                        if scan.torn.is_some()
                            || scan.rows.iter().any(|row| {
                                row.as_object()
                                    .and_then(|object| object.get("kind"))
                                    .and_then(JsonValue::as_str)
                                    != Some("command")
                                    || !matches!(
                                        row.as_object()
                                            .and_then(|object| object.get("command"))
                                            .and_then(JsonValue::as_str),
                                        Some("checkpoint" | "broker-fixture-aging")
                                    )
                            })
                        {
                            return Err(fail(
                                "journal aging requires intact fixture command history only",
                            ));
                        }
                        let last = scan
                            .rows
                            .last()
                            .and_then(|row| row.as_object().and_then(|object| object.get("seq")))
                            .and_then(JsonValue::as_int)
                            .unwrap_or(0);
                        let journal = checkpoint_store::CommandJournal::new(&config.store)
                            .with_now_epoch_ms(move || now);
                        let empty = JsonValue::Object(JsonObject::from([
                            ("heads", JsonValue::Object(JsonObject::new())),
                            ("current", JsonValue::Null),
                        ]));
                        // Explicit fixture input, not a claim of eleven real user
                        // operations. Keep every original row and use the actual
                        // writer to move it beyond the default ten-row offer floor.
                        for offset in 1..=11 {
                            let row = journal.append(&JsonObject::from([
                            ("kind", JsonValue::from("command")),
                            ("command", JsonValue::from("broker-fixture-aging")),
                            ("summary", JsonValue::from("Manual fixture: advance offered history without content roots")),
                            ("inverse", empty.clone()), ("forward", empty.clone()),
                        ]))?;
                            if row
                                .as_object()
                                .and_then(|object| object.get("seq"))
                                .and_then(JsonValue::as_int)
                                != Some(last + offset)
                            {
                                return Err(fail(
                                    "fixture journal sequence did not advance monotonically",
                                ));
                            }
                        }
                        let after = authority
                            .read_file_bounded(
                                "journal.jsonl",
                                checkpoint_fs::ByteBudget::JOURNAL_BYTES,
                            )?
                            .ok_or_else(|| fail("fixture journal vanished"))?;
                        if !after.starts_with(&before) {
                            return Err(fail(
                                "fixture history did not preserve its original bytes",
                            ));
                        }
                        let offered = checkpoint_history::horizon::offered_seqs(&reader.journal)
                            .map_err(|e| e.into_checkpoint("fixture offered history"))?;
                        let future = now
                            .checked_add(180 * 24 * 60 * 60 * 1000)
                            .ok_or_else(|| fail("fixture clock overflow"))?;
                        for row in &scan.rows {
                            if row
                                .as_object()
                                .and_then(|object| object.get("command"))
                                .and_then(JsonValue::as_str)
                                == Some("checkpoint")
                                && checkpoint_history::horizon::classify_journal_entry(
                                    Some(row),
                                    future as f64,
                                    None,
                                    &offered,
                                )
                                .map_err(|e| e.into_checkpoint("fixture horizon"))?
                                    != checkpoint_history::horizon::KeptClass::BeyondHorizon
                            {
                                return Err(fail(
                                    "rescue history is still inside the offered or age floor",
                                ));
                            }
                        }
                        Ok(JsonObject::from([
                            ("appended_rows", JsonValue::Int(11)),
                            ("preserved_prefix", JsonValue::Bool(true)),
                            ("rescue_rows_beyond_horizon", JsonValue::Bool(true)),
                        ]))
                    },
                );
            }
            if command == "remove-heads" {
                return checkpoint_store::with_lock(
                    &config.store,
                    "broker-fixture-remove-heads",
                    |_| {
                        let reader = checkpoint_history::StoreReader::new(&config.store);
                        let mut removed = Vec::new();
                        for head in reader
                            .heads
                            .list()
                            .map_err(|e| e.into_checkpoint("list fixture heads"))?
                        {
                            let name = head
                                .as_object()
                                .and_then(|h| h.get("name"))
                                .and_then(JsonValue::as_str)
                                .ok_or_else(|| fail("invalid fixture head"))?;
                            if !name.starts_with(&format!("broker-{}-", config.operation_id)) {
                                return Err(fail("fixture has an unrelated head"));
                            }
                            checkpoint_store::HeadStore::new(&publisher).delete(name)?;
                            removed.push(JsonValue::from(name));
                        }
                        checkpoint_fs::PlatformRootedDir::open(&config.store)?
                            .sync_directory("heads")?;
                        Ok(JsonObject::from([(
                            "removed_heads",
                            JsonValue::Array(removed),
                        )]))
                    },
                );
            }
            return Ok(
                checkpoint_store::garbage_collect(checkpoint_store::GcRequest {
                    root: config.store,
                    consented: true,
                    project_id: Some(config.project_id),
                })?
                .payload,
            );
        }
        let handover = if matches!(command, "managed-transact" | "managed-capture") {
            let fd = std::env::var("CHECKPOINT_MANAGED_HANDOVER_FD")
                .ok()
                .and_then(|value| value.parse::<u32>().ok())
                .ok_or_else(|| fail("managed command requires supervisor handover channel"))?;
            Some(
                checkpoint_workspace::managed_writer::WriterHandover::read_from_supervisor_pipe(
                    fd, &config,
                )?,
            )
        } else {
            None
        };
        let session = LinkedSession::open(config.clone())?;
        match command {
            "managed-capture" => {
                session.begin_managed(
                    handover.ok_or_else(|| fail("missing managed handover"))?,
                    now,
                    &boundary,
                )?;
                session.preserve(now, &boundary)
            }
            "managed-transact" => {
                session.begin_managed(
                    handover.ok_or_else(|| fail("missing managed handover"))?,
                    now,
                    &boundary,
                )?;
                session.apply(&boundary)
            }
            "begin" => session.begin(now, &boundary),
            "transact" => {
                session.begin(now, &boundary)?;
                session.apply(&boundary)
            }
            "apply" => session.apply(&boundary),
            "resume" => session.resume(&boundary),
            "finish" => session.finish(now, &boundary),
            "authorized-finish" => session.finish_authorized(
                authorization
                    .as_ref()
                    .ok_or_else(|| fail("missing release authorization"))?,
                now,
                &boundary,
            ),
            "retain-worktree-head" => {
                // Dedicated manual-fixture control: exercise the real head
                // writer, never synthesize a retention root by editing JSON.
                if config.project_id != "conformance/project" {
                    return Err(fail("retention control requires manual fixture project"));
                }
                let journal = session.inspect()?;
                let id = text(&journal, "worktree_checkpoint")?;
                checkpoint_store::with_lock(&config.store, "broker-fixture-retain-head", |_| {
                    let publisher = checkpoint_store::Publisher::open(&config.store)?;
                    checkpoint_store::HeadStore::new(&publisher).create(
                        "fixture-kept-worktree",
                        id,
                        &checkpoint_store::heads::CreateOptions::default(),
                    )
                })
            }
            "preserve" => session.preserve(now, &boundary),
            "abandon-before-effects" => session.abandon_before_effects(now, &boundary),
            "status" => session.inspect(),
            _ => Err(fail("unknown command")),
        }
    }

    pub fn main() {
        if std::env::var("CHECKPOINT_BROKER_PROFILE").as_deref() == Ok("1") {
            checkpoint_fs::profile::enable();
        }
        let result = {
            let _profile_command =
                checkpoint_fs::profile::span(checkpoint_fs::profile::Metric::Command);
            run(&std::env::args().skip(1).collect::<Vec<_>>())
        };
        // Diagnostics never authorize effects or replace the ordinary result.
        // A killed/panicking/explicit pause-EOF process has no complete totals.
        if let Some(value) = checkpoint_fs::profile::summary() {
            if let Ok(encoded) = checkpoint_format::canonicalize(&JsonValue::Object(value)) {
                let mut out = std::io::stdout().lock();
                let _ = writeln!(out, "{encoded}");
                let _ = out.flush();
            }
        }
        match result {
            Ok(value) => emit(JsonObject::from([
                ("kind", JsonValue::from("result")),
                ("ok", JsonValue::Bool(true)),
                ("value", JsonValue::Object(value)),
            ])),
            Err(error) => {
                emit(JsonObject::from([
                    ("kind", JsonValue::from("result")),
                    ("ok", JsonValue::Bool(false)),
                    ("code", JsonValue::from(error.code)),
                    ("message", JsonValue::from(error.message)),
                    ("detail", JsonValue::Object(error.detail)),
                ]));
                std::process::exit(1);
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn main() {
    app::main();
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("linked transaction prototype is Linux-only");
    std::process::exit(2);
}
