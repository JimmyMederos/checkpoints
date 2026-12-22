use checkpoint_format::JsonValue;

use super::support::{initialize, run, run_paused, tree_bytes, TempDir};

#[cfg(unix)]
#[path = "load_edges/store_advice.rs"]
mod store_advice;

#[test]
fn load_keeps_the_root_it_planned_through_when_the_path_is_replaced_before_preview() {
    let temp = TempDir::new("load-initial-root-swap");
    initialize(&temp.0);
    let root = temp.0.join("work");
    let original = temp.0.join("original");
    std::fs::write(root.join("one.txt"), b"working bytes").unwrap();
    let before = tree_bytes(&temp.0.join(".checkpoints"));
    let out = run_paused(
        &temp.0,
        "load:files-planned-before-preview",
        &[
            "load",
            "main",
            "--root",
            "./work",
            "--yes",
            "--confirm-unusual",
        ],
        || {
            std::fs::rename(&root, &original).unwrap();
            std::fs::create_dir(&root).unwrap();
            // A replacement with the same bytes can satisfy plan checks.
            std::fs::write(root.join("one.txt"), b"working bytes").unwrap();
        },
    );
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(
        out.stderr.contains("restore/root-identity-changed"),
        "{}",
        out.stderr
    );
    for dir in [root, original] {
        assert_eq!(
            std::fs::read(dir.join("one.txt")).unwrap(),
            b"working bytes"
        );
    }
    assert_eq!(tree_bytes(&temp.0.join(".checkpoints")), before);
}

#[test]
fn swapping_the_root_after_the_rescue_binding_check_captures_no_replacement_rescue() {
    let temp = TempDir::new("rescue-root-swap");
    initialize(&temp.0);
    let root = temp.0.join("work");
    let original = temp.0.join("original");
    let store = temp.0.join(".checkpoints");
    std::fs::write(root.join("one.txt"), b"working bytes").unwrap();
    let heads = tree_bytes(&store.join("heads"));
    let out = run_paused(
        &temp.0,
        "restore:root-checked-before-rescue",
        &[
            "load",
            "main",
            "--root",
            "./work",
            "--yes",
            "--confirm-unusual",
        ],
        || {
            std::fs::rename(&root, &original).unwrap();
            std::fs::create_dir(&root).unwrap();
            std::fs::write(root.join("one.txt"), b"replacement bytes").unwrap();
        },
    );
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(
        out.stderr.contains("restore/root-identity-changed"),
        "{}",
        out.stderr
    );
    assert_eq!(
        std::fs::read(root.join("one.txt")).unwrap(),
        b"replacement bytes"
    );
    assert_eq!(
        std::fs::read(original.join("one.txt")).unwrap(),
        b"working bytes"
    );
    assert_eq!(tree_bytes(&store.join("heads")), heads);
    assert!(!store.join("restore/restore-intent.json").exists());
    let replacement =
        checkpoint_format::ContentHash::new(checkpoint_format::sha256_hex(b"replacement bytes"))
            .unwrap();
    let publisher = checkpoint_store::Publisher::open(&store).unwrap();
    assert!(publisher
        .blob_reader()
        .unwrap()
        .read_bytes(&replacement)
        .is_err());
}

fn recover(out: &super::support::Outcome) -> String {
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    let envelope = checkpoint_format::parse_json(&out.stdout).unwrap();
    let details = envelope
        .as_object()
        .unwrap()
        .get("details")
        .unwrap()
        .as_object()
        .unwrap();
    details
        .get("recover")
        .and_then(JsonValue::as_str)
        .unwrap()
        .to_string()
}

#[cfg(unix)]
pub(super) fn run_printed_command(cwd: &std::path::Path, command: &str) -> String {
    let command = command.replacen(
        "ckpt",
        &checkpoint_format::shell_quote(super::support::BIN),
        1,
    );
    let output = std::process::Command::new("sh")
        .args(["-c", &command])
        .current_dir(cwd)
        .env_remove("CHECKPOINT_ENV_KEY")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{command}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[cfg(unix)]
#[test]
fn printed_restore_commands_round_trip_the_same_table_of_targets() {
    use checkpoint_reconcile::describe::{
        interrupted_restore_advice, unreadable_intent_advice, AnnouncedTotals, Lineage, Resolution,
        RestoreIntent, RestorePhase, RestoreTarget,
    };
    use checkpoint_reconcile::restore_command::{
        preview_hint, preview_in_empty_dir, with_invocation, Destination, Root,
    };
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    fn commands(text: &str) -> Vec<&str> {
        text.match_indices("ckpt ")
            .filter_map(|(offset, _)| {
                let prefix = &text[..offset];
                let len = prefix
                    .bytes()
                    .rev()
                    .take_while(|byte| *byte == b'`')
                    .count();
                if len == 0 {
                    return None;
                }
                let delimiter = "`".repeat(len);
                let (command, _) = text[offset..].split_once(&delimiter).unwrap();
                Some(command)
            })
            .collect()
    }

    fn parse_shell(command: &str) -> checkpoint_cli::args::ParsedArgs {
        let output = std::process::Command::new("sh")
            .args(["-c", &format!("set -- {command}\nprintf '%s\\000' \"$@\"")])
            .output()
            .unwrap();
        assert!(output.status.success(), "{command:?}: {output:?}");
        let words = String::from_utf8(output.stdout).unwrap();
        let args: Vec<_> = words
            .trim_end_matches('\0')
            .split('\0')
            .skip(1)
            .map(str::to_string)
            .collect();
        checkpoint_cli::args::parse_args(&args).unwrap()
    }

    let windows_store = r"C:\Users\Taylor's Folder\.checkpoints";
    let quoted = checkpoint_format::shell_quote(windows_store);
    assert_eq!(
        parse_shell(&format!("ckpt load main --store={quoted}")).flag("store"),
        Some(windows_store)
    );

    let paths: &[&[u8]] = &[
        b"has space",
        b"apostrophe's",
        b"double\"quote",
        b"one=equals",
        b"many=a=b",
        b"--dash",
        b"-dash",
        "literal �".as_bytes(),
        b"$HOME",
        b"back`tick",
    ];
    let temp = TempDir::new("restore-command-path-table");
    initialize(&temp.0);
    for bytes in paths {
        let value = OsStr::from_bytes(bytes);
        let valid = value.to_str().unwrap();
        let absolute = checkpoint_fs::lexical_resolve(Path::new(value));
        let absolute = absolute.to_str().unwrap();
        let destination = || Destination {
            root: Some(Root::Explicit(Path::new(value))),
            at: Some("01234567"),
            accept_different_root: true,
        };
        let assert_command = |command: &str, store: &str, root: Option<&str>, verb: &str| {
            let parsed = parse_shell(command);
            assert_eq!(parsed.command, verb, "{command:?}");
            assert_eq!(parsed.flag("store"), Some(store), "{command:?}");
            assert_eq!(parsed.flag("root"), root, "{command:?}");
            assert_eq!(
                parsed.flag_bool("accept-different-root"),
                verb != "heads",
                "{command:?}"
            );
            parsed
        };
        with_invocation(Some(value), true, false, || {
            let workspace_preview = preview_in_empty_dir("rescue-head");
            assert!(assert_command(
                commands(&workspace_preview)[0],
                absolute,
                Some("<empty dir>"),
                "restore-files"
            )
            .flag_bool("dry-run"));
            for verb in ["load", "restore-files"] {
                let hint = preview_hint(verb, Some("main"), None, destination());
                let command = commands(&hint)[0];
                let parsed = assert_command(command, absolute, Some(absolute), verb);
                assert_eq!(parsed.flag("at"), Some("01234567"));
                assert!(parsed.flag_bool("dry-run") && parsed.flag_bool("accept-different-root"));
                for resolution in [Resolution::Continue, Resolution::Abort] {
                    for flags in [&[][..], &["--dry-run"], &["--yes"]] {
                        let command = resolution.render(verb, flags, true);
                        let marked = command.code().unwrap();
                        let parsed = assert_command(commands(&marked)[0], absolute, None, verb);
                        assert!(parsed.flag_bool(&resolution.flag()[2..]));
                        for flag in flags {
                            assert!(parsed.flag_bool(&flag[2..]));
                        }
                    }
                }

                let recorded_root = temp.0.join(value);
                let recorded_root = recorded_root.to_str().unwrap();
                let mut intent = RestoreIntent {
                    phase: RestorePhase::Writing,
                    root: recorded_root.into(),
                    root_id: "1:2".into(),
                    rescue_ref: "pre-load-1206@1234abcd".into(),
                    rescue_head: Some("pre-load-1206".into()),
                    announced: AnnouncedTotals {
                        count: 0,
                        total_bytes: 0,
                        overwrite_count: 0,
                        overwrite_bytes: 0,
                    },
                    confirmed_unusual: false,
                    unusual_reasons: vec![],
                    planned_deletes: vec![],
                    planned_writes: vec![],
                    plan_digest: None,
                    started_at: "2026-12-06T00:00:00.000Z".into(),
                    finished_at: None,
                    lineage: Some(Lineage {
                        target: RestoreTarget {
                            verb: verb.into(),
                            target_id: "1".repeat(64),
                            target_head: Some("main".into()),
                            target_ref: "main".into(),
                            scope: None,
                            resolved_scope: None,
                        },
                        rescue_id: Some("2".repeat(64)),
                        later_rescues: vec![],
                        attempt: 1,
                        durability_unconfirmed: false,
                        durability_dirs: None,
                        resolved_planned_paths: false,
                        current_ignore: Default::default(),
                    }),
                };
                let store = temp.0.join("stores").join(value).join(".checkpoints");
                let control = store.join("restore");
                let store = store.to_str().unwrap();
                let typed = interrupted_restore_advice(&intent, &control).recover;
                let typed_commands = commands(&typed);
                assert_eq!(typed_commands.len(), 5, "{typed}");
                for command in &typed_commands[..4] {
                    assert_command(command, store, None, verb);
                }
                assert_command(
                    typed_commands[4],
                    store,
                    Some("<where the directory is now>"),
                    "restore-files",
                );

                intent.lineage = None;
                let legacy = interrupted_restore_advice(&intent, &control).recover;
                let legacy_commands = commands(&legacy);
                assert_command(
                    legacy_commands[0],
                    store,
                    Some("<where the directory is now>"),
                    "restore-files",
                );
                if recorded_root.contains('�') {
                    assert_eq!(legacy_commands.len(), 1, "{legacy}");
                    assert!(legacy.contains("verifying the original destination independently"));
                } else {
                    assert_eq!(legacy_commands.len(), 2, "{legacy}");
                    let parsed =
                        assert_command(legacy_commands[1], store, Some(recorded_root), "load");
                    assert_eq!(parsed.positional, ["pre-load-1206"]);
                    assert!(parsed.flag_bool("dry-run"));
                }

                let unreadable = unreadable_intent_advice("test record", &control).recover;
                let unreadable_commands = commands(&unreadable);
                assert_eq!(unreadable_commands.len(), 1, "{unreadable}");
                assert_command(unreadable_commands[0], store, None, "heads");
            }
        });

        {
            let value = valid;
            let store_dir = format!("./stores/{value}");
            initialize(&temp.0.join(&store_dir));
            let store = format!("{store_dir}/.checkpoints");
            std::fs::create_dir(temp.0.join(value)).unwrap();
            for verb in ["load", "restore-files"] {
                let hint = recover(&run(
                    &temp.0,
                    &[
                        verb,
                        "main",
                        "--store",
                        &store,
                        &format!("--root={value}"),
                        "--accept-different-root",
                        "--json",
                    ],
                ));
                let command = commands(&hint)[0];
                let parsed = parse_shell(command);
                let cwd = std::fs::canonicalize(&temp.0).unwrap();
                assert_eq!(
                    parsed.flag("store"),
                    checkpoint_fs::lexical_resolve(&cwd.join(&store)).to_str(),
                    "{command:?}"
                );
                assert_eq!(parsed.flag("root"), cwd.join(value).to_str(), "{command:?}");
                assert!(parsed.flag_bool("dry-run") && parsed.flag_bool("accept-different-root"));
                run_printed_command(&temp.0, command);
            }
        }
    }

    let no_command = |output: &str, required: &[&str]| {
        assert!(!output.contains("ckpt "), "{output:?}");
        for word in required {
            assert!(output.contains(word), "missing {word:?} in {output:?}");
        }
    };
    let unsafe_paths: &[&[u8]] = &[
        b"work-\xff",
        b"work\rbackup",
        b"work\nbackup",
        b"work\tbackup",
        b"work\x7fbackup",
        "work\u{0085}backup".as_bytes(),
    ];
    let store_path = temp.0.join(".checkpoints");
    let healthy_store = store_path.to_str().unwrap();
    for bytes in unsafe_paths {
        let value = OsStr::from_bytes(bytes);
        let root = temp.0.join(value);
        let unsafe_store_dir = temp.0.join("stores").join(value);
        let test_on_disk = value.to_str().is_some() || cfg!(target_os = "linux");
        if test_on_disk {
            std::fs::create_dir(&root).unwrap();
        }
        for (verb, name) in [
            ("load", "load verb"),
            ("restore-files", "restore-files verb"),
        ] {
            let hinted = |destination| preview_hint(verb, Some("main"), None, destination);
            let preview_has = |hint: &str, arguments: &[&str]| {
                no_command(hint, &[name, "checkpoint “main”", "--dry-run"]);
                no_command(hint, arguments);
            };
            for (root, instruction) in [
                (
                    Root::Explicit(&root),
                    "original destination's absolute path with --root",
                ),
                (
                    Root::WorkingDirectory(&root),
                    "absolute path of the original working directory with --root",
                ),
            ] {
                preview_has(
                    &hinted(Destination {
                        root: Some(root),
                        ..Destination::default()
                    }),
                    &[instruction],
                );
            }
            with_invocation(Some(value), false, false, || {
                preview_has(
                    &hinted(Destination::default()),
                    &["original store's absolute path with --store"],
                );
                no_command(
                    &preview_in_empty_dir("rescue"),
                    &[
                        "restore-files verb",
                        "checkpoint “rescue”",
                        "--dry-run",
                        "--accept-different-root",
                        "original store's absolute path with --store",
                    ],
                );
                let advice =
                    unreadable_intent_advice("test record", &Path::new(value).join("restore"));
                no_command(
                    &advice.recover,
                    &[
                        "heads verb",
                        "--all",
                        "load verb",
                        "--yes",
                        "original store's absolute path with --store",
                    ],
                );
                for resolution in [Resolution::Continue, Resolution::Abort] {
                    for flags in [&[][..], &["--dry-run"], &["--yes"]] {
                        let suggestion = resolution.render(verb, flags, false);
                        assert!(suggestion.code().is_none());
                        let plain = suggestion.plain();
                        no_command(
                            &plain,
                            &[
                                name,
                                resolution.flag(),
                                "original store's absolute path with --store",
                            ],
                        );
                        no_command(&plain, flags);
                    }
                }
            });

            if !test_on_disk {
                continue;
            }
            let hint = recover(&run(
                &root,
                &[
                    verb,
                    "main",
                    "--store",
                    healthy_store,
                    "--accept-different-root",
                    "--json",
                ],
            ));
            preview_has(
                &hint,
                &[
                    "--accept-different-root",
                    "absolute path of the original working directory with --root",
                    "setting --store to the absolute path",
                ],
            );
            if let Some(root) = root.to_str() {
                let hint = recover(&run(
                    &temp.0,
                    &[
                        verb,
                        "main",
                        "--root",
                        root,
                        "--accept-different-root",
                        "--json",
                    ],
                ));
                preview_has(
                    &hint,
                    &[
                        "--accept-different-root",
                        "original destination's absolute path with --root",
                    ],
                );
                initialize(&unsafe_store_dir);
                let store = unsafe_store_dir.join(".checkpoints");
                let hint = recover(&run(
                    &temp.0,
                    &[
                        verb,
                        "main",
                        "--root",
                        "work",
                        "--store",
                        store.to_str().unwrap(),
                        "--accept-different-root",
                        "--json",
                    ],
                ));
                preview_has(
                    &hint,
                    &[
                        "--accept-different-root",
                        "setting --root to the absolute path",
                    ],
                );
            }
        }
    }
    for (reference, at, selection) in [
        ("main\t", "01234567", "checkpoint you originally selected"),
        ("main", "01234567\r", "original --at selector"),
    ] {
        let hint = preview_hint(
            "load",
            Some(reference),
            None,
            Destination {
                at: Some(at),
                ..Destination::default()
            },
        );
        no_command(&hint, &["load verb", "--dry-run", selection]);
        assert!(!hint.chars().any(char::is_control), "{hint:?}");
    }

    // A real interrupted load, in a store whose path the formatter withholds.
    let unsafe_project = temp.0.join("stores/work\rbackup");
    let unsafe_store = unsafe_project.join(".checkpoints");
    let store = unsafe_store.to_str().unwrap();
    std::fs::write(
        unsafe_project.join("work/one.txt"),
        b"before the interrupted load",
    )
    .unwrap();
    let crashed = super::support::run_crash(
        &unsafe_project.join("work"),
        "restore:mid-write",
        &[
            "load",
            "main",
            "--store",
            store,
            "--yes",
            "--confirm-unusual",
        ],
    );
    assert!(
        crashed.stdout.contains("CRASH-POINT restore:mid-write"),
        "{}{}",
        crashed.stdout,
        crashed.stderr
    );
    let control = unsafe_store.join("restore");
    let checkpoint_reconcile::RestoreInspection::Incomplete(mut intent) =
        checkpoint_reconcile::inspect_intent(&control).unwrap()
    else {
        panic!("the interrupted load must have an intent");
    };
    for (action, mode, selector) in [
        ("--continue", "--dry-run", "main"),
        ("--abort", "--yes", intent.rescue_ref.as_str()),
    ] {
        let out = run(
            &temp.0,
            &[
                "restore-files",
                action,
                mode,
                "--accept-different-root",
                "--store",
                store,
                "--json",
            ],
        );
        assert!(
            out.stdout.contains("restore/wrong-verb-for-record"),
            "{}",
            out.stdout
        );
        let hint = recover(&out);
        no_command(
            &hint,
            &[
                "load verb",
                &format!("checkpoint “{selector}”"),
                action,
                mode,
                "--accept-different-root",
                "original store's absolute path with --store",
            ],
        );
        assert!(!hint.contains("restore-files"), "{hint}");
    }
    intent.lineage = None;
    checkpoint_reconcile::record_intent(&control, &intent).unwrap();
    let legacy = recover(&run(
        &temp.0,
        &["load", "--continue", "--store", store, "--json"],
    ));
    no_command(
        &legacy,
        &[
            &format!(
                "load verb for checkpoint “{}” with --dry-run",
                intent.rescue_head.as_deref().unwrap()
            ),
            "verifying the original destination independently and supplying its absolute path with --root",
            "the original store's absolute path with --store",
        ],
    );
    assert!(!legacy.contains("Stay in the directory"), "{legacy}");
}

fn test_command_cwd(path: &std::path::Path) -> std::path::PathBuf {
    if cfg!(windows) {
        // CreateProcess receives this path. canonicalize adds a verbatim prefix.
        path.to_path_buf()
    } else {
        std::fs::canonicalize(path).unwrap()
    }
}

#[test]
fn restore_confirmation_hints_keep_the_spelled_root_and_its_override() {
    let temp = TempDir::new("restore-confirmation-root");
    initialize(&temp.0);
    let root = "./Work Disk/project=work";
    std::fs::create_dir_all(temp.0.join(root)).unwrap();
    std::fs::write(temp.0.join(root).join("one.txt"), b"working bytes").unwrap();
    let before = tree_bytes(&temp.0);
    let cwd = test_command_cwd(&temp.0);
    let store_arg = checkpoint_format::shell_quote(cwd.join(".checkpoints").to_str().unwrap());
    let root_arg = checkpoint_format::shell_quote(
        checkpoint_fs::lexical_resolve(&cwd.join(root))
            .to_str()
            .unwrap(),
    );

    for (verb, refusal) in [
        ("load", "ceremony/confirmation-required"),
        ("restore-files", "cli/no-confirmation"),
    ] {
        let out = run(
            &temp.0,
            &[
                verb,
                "main",
                "--root",
                root,
                "--accept-different-root",
                "--json",
            ],
        );
        assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
        let envelope = checkpoint_format::parse_json(&out.stdout).unwrap();
        let envelope = envelope.as_object().unwrap();
        assert_eq!(
            envelope.get("code").and_then(JsonValue::as_str),
            Some(refusal)
        );
        let details = envelope.get("details").unwrap().as_object().unwrap();
        let hint = details.get("recover").and_then(JsonValue::as_str).unwrap();
        let command = hint.split('`').nth(1).unwrap();
        assert_eq!(
            command,
            format!("ckpt {verb} main --store={store_arg} --root={root_arg} --accept-different-root --dry-run")
        );
        #[cfg(unix)]
        run_printed_command(&temp.0, command);
        assert_eq!(tree_bytes(&temp.0), before);
    }
}

#[test]
fn restore_hints_replay_the_explicit_store_and_a_root_starting_with_dashes() {
    let temp = TempDir::new("restore-explicit-store");
    initialize(&temp.0);
    let second = temp.0.join("store=other project");
    initialize(&second);
    std::fs::write(second.join("work/selected.txt"), b"only in the second main").unwrap();
    let saved = run(&second, &["save", "--files", "--root=./work"]);
    assert_eq!(saved.code, 0, "{}", saved.stderr);
    std::fs::create_dir(temp.0.join("--dest=work")).unwrap();
    let before = tree_bytes(&temp.0);
    let cwd = test_command_cwd(&temp.0);
    let store_arg = checkpoint_format::shell_quote(
        cwd.join("store=other project")
            .join(".checkpoints")
            .to_str()
            .unwrap(),
    );
    let root_arg = checkpoint_format::shell_quote(cwd.join("--dest=work").to_str().unwrap());
    for verb in ["load", "restore-files"] {
        let hint = recover(&run(
            &temp.0,
            &[
                verb,
                "main",
                "--store",
                "./store=other project/.checkpoints",
                "--root=--dest=work",
                "--accept-different-root",
                "--json",
            ],
        ));
        let command = hint.split('`').nth(1).unwrap();
        assert_eq!(command, format!("ckpt {verb} main --store={store_arg} --root={root_arg} --accept-different-root --dry-run"));
        #[cfg(unix)]
        assert!(run_printed_command(&temp.0, &format!("{command} --json")).contains("selected.txt"));
        assert_eq!(tree_bytes(&temp.0), before);
    }
}

#[test]
fn recovery_hints_keep_the_explicit_store_for_both_actions() {
    for verb in ["load", "restore-files"] {
        for flag in ["--continue", "--abort"] {
            let temp = TempDir::new(&format!("explicit-store-{verb}-recovery"));
            initialize(&temp.0);
            let second = temp.0.join("store=� other project");
            initialize(&second);
            std::fs::write(second.join("work/one.txt"), b"working bytes").unwrap();
            let store = "./store=� other project/.checkpoints";
            let root = "./store=� other project/work";
            let default_before = tree_bytes(&temp.0.join(".checkpoints"));
            let crashed = super::support::run_crash(
                &temp.0,
                "restore:mid-write",
                &[
                    verb,
                    "main",
                    "--store",
                    store,
                    "--root",
                    root,
                    "--yes",
                    "--confirm-unusual",
                ],
            );
            assert!(
                crashed.stdout.contains("CRASH-POINT restore:mid-write"),
                "{}{}",
                crashed.stdout,
                crashed.stderr
            );
            let blocked = recover(&run(
                &temp.0,
                &[
                    verb,
                    "main",
                    "--store",
                    store,
                    "--root",
                    root,
                    "--dry-run",
                    "--json",
                ],
            ));
            let resolved_store = second.join(".checkpoints");
            let command = format!(
                "ckpt {verb} {flag} --store={}",
                checkpoint_format::shell_quote(resolved_store.to_str().unwrap())
            );
            let confirm = format!("{command} --yes");
            assert!(blocked.split('`').any(|part| part == confirm), "{blocked}");
            let hint = recover(&run(&temp.0, &[verb, flag, "--store", store, "--json"]));
            let preview = hint.split('`').nth(1).unwrap();
            assert_eq!(preview, format!("{command} --dry-run"));
            #[cfg(unix)]
            {
                let intent = second.join(".checkpoints/restore/restore-intent.json");
                let before = std::fs::read(&intent).unwrap();
                run_printed_command(&temp.0, preview);
                assert_eq!(std::fs::read(&intent).unwrap(), before);
                let confirm = blocked.split('`').find(|part| *part == confirm).unwrap();
                run_printed_command(&temp.0, confirm);
                assert!(matches!(
                    checkpoint_reconcile::inspect_intent(intent.parent().unwrap()).unwrap(),
                    checkpoint_reconcile::RestoreInspection::Complete(_),
                ));
                let expected = if flag == "--abort" {
                    &b"working bytes"[..]
                } else {
                    &b"saved\n"[..]
                };
                assert_eq!(
                    std::fs::read(second.join("work/one.txt")).unwrap(),
                    expected
                );
            }
            assert_eq!(tree_bytes(&temp.0.join(".checkpoints")), default_before);
        }
    }
}

#[test]
fn load_swapped_root_after_planning_refuses_without_store_or_tree_effects() {
    let temp = TempDir::new("load-root-swap");
    initialize(&temp.0);
    std::fs::write(temp.0.join("work/one.txt"), b"changed\n").unwrap();
    let before_store = tree_bytes(&temp.0.join(".checkpoints"));
    let original = temp.0.join("original");
    let replacement = temp.0.join("work");
    let out = run_paused(
        &temp.0,
        "load:planned-before-confirm",
        &["load", "main", "--root", "./work", "--yes"],
        || {
            std::fs::rename(&replacement, &original).unwrap();
            std::fs::create_dir(&replacement).unwrap();
            std::fs::write(replacement.join("replacement"), b"replacement\n").unwrap();
        },
    );
    assert_eq!(out.code, 1);
    assert!(out.stderr.contains("restore/root-identity-changed"));
    assert_eq!(
        std::fs::read(original.join("one.txt")).unwrap(),
        b"changed\n"
    );
    assert_eq!(
        std::fs::read(replacement.join("replacement")).unwrap(),
        b"replacement\n"
    );
    assert!(!temp
        .0
        .join(".checkpoints/restore/restore-intent.json")
        .exists());
    assert_eq!(tree_bytes(&temp.0.join(".checkpoints")), before_store);
}

#[test]
fn load_source_tip_moved_after_planning_refuses_without_load_effects() {
    let temp = TempDir::new("load-source-race");
    initialize(&temp.0);
    std::fs::write(temp.0.join("work/one.txt"), b"planned-live\n").unwrap();
    let mut after_intervening_store = Vec::new();
    let mut after_intervening_tree = Vec::new();
    let out = run_paused(
        &temp.0,
        "load:planned-before-confirm",
        &["load", "main", "--root", "./work", "--yes"],
        || {
            let save = run(
                &temp.0,
                &[
                    "save",
                    "--files",
                    "--root",
                    "./work",
                    "--store",
                    ".checkpoints",
                ],
            );
            assert_eq!(save.code, 0, "{}", save.stderr);
            after_intervening_store = tree_bytes(&temp.0.join(".checkpoints"));
            after_intervening_tree = tree_bytes(&temp.0.join("work"));
        },
    );
    assert_eq!(out.code, 1);
    assert!(out.stderr.contains("restore/source-tip-moved"));
    assert_eq!(
        tree_bytes(&temp.0.join(".checkpoints")),
        after_intervening_store
    );
    assert_eq!(tree_bytes(&temp.0.join("work")), after_intervening_tree);
}

/// Re-point `main` at a checkpoint that carries FILES + a STATE lane (one
/// floor inside `work/`), built through the library: the binary's own `save`
/// has no state-lane flag. Returns the state manifest's blob path.
fn main_with_state_lane(temp: &std::path::Path) -> std::path::PathBuf {
    use checkpoint_capture::payload::CaptureRequest;
    use checkpoint_format::JsonObject;
    use checkpoint_store::heads::{HeadStore, MoveOptions};
    use checkpoint_store::save::{save_journey, FilesJourneySpec, SaveJourney, StateJourneySpec};
    let store_root = temp.join(".checkpoints");
    let publisher = checkpoint_store::Publisher::open(&store_root).unwrap();
    let floor = temp.join("work/one.txt");
    let floors = JsonValue::Array(vec![JsonValue::Object(JsonObject::from([
        ("name", JsonValue::from("floor")),
        ("path", JsonValue::from(floor.display().to_string())),
    ]))]);
    let clock = || "2026-08-25T12:00:00.000Z".to_string();
    let mut journey = SaveJourney {
        publisher: &publisher,
        project_id: "wave3",
        root_id: "wave3-root",
        producer_app: "checkpoint",
        producer_version: "0.0.0",
        now: &clock,
        files: Some(FilesJourneySpec {
            root_path: temp.join("work"),
            request: CaptureRequest {
                store_root: Some(store_root.clone()),
                ..Default::default()
            },
        }),
        env: None,
        state: Some(StateJourneySpec {
            floors,
            transaction: None,
            read_cursor: None,
        }),
        parent: None,
    };
    let receipt = save_journey(&mut journey).unwrap();
    let id = receipt.save.record.id().as_str().to_string();
    let heads = HeadStore::new(&publisher).with_now_epoch_ms(|| 1_767_225_600_000);
    heads
        .move_head("main", &id, &MoveOptions::default())
        .unwrap();
    let hash = receipt
        .save
        .record
        .lanes()
        .and_then(|lanes| lanes.get("state"))
        .and_then(JsonValue::as_object)
        .and_then(|entry| entry.get("manifest_hash"))
        .and_then(JsonValue::as_str)
        .unwrap()
        .to_string();
    store_root.join("objects").join(&hash[..2]).join(&hash)
}

#[test]
fn restore_files_refuses_when_the_state_manifest_is_corrupt_not_floorless() {
    let temp = TempDir::new("restore-corrupt-state");
    initialize(&temp.0);
    let blob = main_with_state_lane(&temp.0);
    std::fs::write(temp.0.join("work/extra.txt"), b"stray\n").unwrap();

    // Control: the healthy state lane plans (dry-run) fine.
    let ok = run(
        &temp.0,
        &[
            "restore-files",
            "main",
            "--root",
            "./work",
            "--dry-run",
            "--accept-different-root",
            "--confirm-unusual",
        ],
    );
    assert_eq!(ok.code, 0, "{}{}", ok.stdout, ok.stderr);

    std::fs::write(&blob, b"{ not the manifest").unwrap();
    let before = tree_bytes(&temp.0.join("work"));
    let out = run(
        &temp.0,
        &[
            "restore-files",
            "main",
            "--root",
            "./work",
            "--yes",
            "--accept-different-root",
            "--confirm-unusual",
        ],
    );
    assert_ne!(out.code, 0, "must refuse: {}{}", out.stdout, out.stderr);
    assert!(
        !out.stderr.contains("lane/absent"),
        "an unreadable lane is not an absent one: {}",
        out.stderr
    );
    assert_eq!(tree_bytes(&temp.0.join("work")), before, "tree untouched");
}
