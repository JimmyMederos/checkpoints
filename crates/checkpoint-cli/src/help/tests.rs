use super::*;
use crate::args::{BOOLEAN_FLAGS, TAKES_VALUE};
use std::collections::BTreeSet;

fn names_in(left: &str) -> Vec<String> {
    flag_names(left)
}

fn topic(name: &str) -> Vec<String> {
    name.split(' ').map(str::to_string).collect()
}

/// The dispatcher's command names, read from its source.
fn dispatched() -> BTreeSet<String> {
    let lib = include_str!("../lib.rs");
    let start = lib.find("match parsed.command.as_str() {").unwrap();
    let end = lib[start..].find("other => Err(unknown_command(").unwrap() + start;
    let mut names = BTreeSet::new();
    for line in lib[start..end].lines() {
        let line = line.trim_start();
        if let Some(rest) = line.strip_prefix('"') {
            if let Some(name) = rest.split('"').next() {
                if rest[name.len()..].starts_with("\" =>") {
                    names.insert(name.to_string());
                }
            }
        }
    }
    let ws = include_str!("../ws_verbs.rs");
    for line in ws.lines() {
        if let Some(rest) = line.trim_start().strip_prefix("Some(\"") {
            if let Some(name) = rest.split('"').next() {
                names.insert(format!("ws {name}"));
            }
        }
    }
    names.remove("ws");
    names
}

#[test]
fn every_command_the_dispatcher_runs_has_a_page_and_no_page_is_orphaned() {
    let have: BTreeSet<String> = VERBS.iter().map(|verb| verb.name.to_string()).collect();
    assert_eq!(have, dispatched());
}

#[test]
fn every_page_renders_and_names_every_flag_in_its_table() {
    for verb in VERBS {
        let text = help_text(&topic(verb.name)).unwrap();
        assert!(
            text.starts_with(&format!("ckpt {} - ", verb.name)),
            "{}",
            verb.name
        );
        assert!(text.contains("Usage:"), "{}", verb.name);
        for (left, description) in verb.flags {
            assert!(text.contains(left), "{}: {left}", verb.name);
            assert!(!description.is_empty());
        }
        for flag in COMMON_FLAGS {
            let expected = flags_of(verb.name).unwrap().iter().any(|f| f == flag);
            assert_eq!(
                text.contains(&format!("--{flag}")),
                expected,
                "{}: {flag}",
                verb.name
            );
        }
        assert!(!verb.examples.is_empty(), "{} has no example", verb.name);
        assert!(verb.about.len() > 20, "{}", verb.name);
    }
}

#[test]
fn the_tables_and_the_allow_lists_name_exactly_the_same_flags() {
    let mut documented: BTreeSet<String> = COMMON_FLAGS.iter().map(|f| f.to_string()).collect();
    documented.insert("help".to_string());
    for verb in VERBS {
        for (left, _) in verb.flags {
            documented.extend(names_in(left));
        }
    }
    let allowed: BTreeSet<String> = TAKES_VALUE
        .iter()
        .chain(BOOLEAN_FLAGS.iter())
        .map(|f| f.to_string())
        .collect();
    let undocumented: Vec<_> = allowed.difference(&documented).collect();
    let phantom: Vec<_> = documented.difference(&allowed).collect();
    assert!(
        undocumented.is_empty(),
        "accepted but in no page: {undocumented:?}"
    );
    assert!(
        phantom.is_empty(),
        "documented but not accepted: {phantom:?}"
    );
}

/// Flags a command's own source reads.
fn flags_read(source: &str) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    for marker in ["flag(\"", "flag_bool(\""] {
        let mut rest = source;
        while let Some(at) = rest.find(marker) {
            rest = &rest[at + marker.len()..];
            if let Some(end) = rest.find('"') {
                found.insert(rest[..end].to_string());
            }
        }
    }
    found
}

/// Production code only: drop the `#[cfg(test)]` module.
fn production(source: &str) -> &str {
    source.split("#[cfg(test)]").next().unwrap_or(source)
}

#[test]
fn every_flag_a_commands_source_reads_is_on_that_commands_page() {
    // (source text, the commands that live in it)
    let sources: Vec<(&str, &[&str])> = vec![
        (include_str!("../mutations.rs"), &["init", "save"]),
        (include_str!("../restore_files_verb.rs"), &["restore-files"]),
        (include_str!("../materialize_verb.rs"), &["materialize"]),
        (
            include_str!("../file_verbs/resolve.rs"),
            &["load", "take", "restore-files"],
        ),
        (include_str!("../head_verbs/fork.rs"), &["fork"]),
        (include_str!("../head_verbs/delete.rs"), &["delete"]),
        (include_str!("../head_verbs/overwrite.rs"), &["overwrite"]),
        (include_str!("../file_verbs/load.rs"), &["load"]),
        (include_str!("../file_verbs/take.rs"), &["take"]),
        (include_str!("../diff_verb/command.rs"), &["diff"]),
        (include_str!("../upgrade_verb.rs"), &["upgrade"]),
        (include_str!("../gc_verb.rs"), &["gc"]),
        (
            include_str!("../report_verbs/size_report.rs"),
            &["size-report"],
        ),
        (include_str!("../travel_verbs/undo.rs"), &["undo"]),
        (
            include_str!("../ws_reclaim_verbs.rs"),
            &["ws save", "ws reclaim"],
        ),
        (include_str!("../ws_stale_verbs.rs"), &["ws reclaim"]),
        #[cfg(target_os = "linux")]
        (include_str!("../ws_stale_verbs/purge.rs"), &["ws reclaim"]),
        (include_str!("../ws_stale_verbs/run.rs"), &["ws run"]),
        (
            include_str!("../ws_registry_verbs.rs"),
            &["ws adopt", "ws list", "ws path", "ws release", "ws verify"],
        ),
        (include_str!("../ws_forget_verb.rs"), &["ws forget"]),
        (include_str!("../ws_restore_verbs.rs"), &["ws restore"]),
        (include_str!("../ws_new_verb.rs"), &["ws new"]),
        (include_str!("../ws_verbs.rs"), &["ws status"]),
        (include_str!("../protect_verb.rs"), &["protect"]),
        (include_str!("../cleanup.rs"), &["cleanup"]),
        (include_str!("../cleanup/agent.rs"), &["agent"]),
        (include_str!("../cleanup/builds.rs"), &["builds"]),
        (include_str!("../projects.rs"), &["projects"]),
        (
            include_str!("../lib.rs"),
            &[
                "heads",
                "log",
                "journal",
                "show",
                "graph",
                "verify",
                "prove",
                "ids",
                "reachability",
                "cleanup",
                // Dispatch also scopes the original restore arguments for hints.
                "load",
                "take",
                "restore-files",
            ],
        ),
    ];
    let global: BTreeSet<&str> = COMMON_FLAGS.iter().copied().chain(["help"]).collect();
    for (source, verbs) in sources {
        let mut page_flags = BTreeSet::new();
        for name in verbs {
            let verb = lookup(name).unwrap_or_else(|| panic!("no page for {name}"));
            for (left, _) in verb.flags {
                page_flags.extend(names_in(left));
            }
        }
        for flag in flags_read(production(source)) {
            assert!(
                global.contains(flag.as_str()) || page_flags.contains(&flag),
                "{verbs:?} read --{flag} but no page of theirs documents it"
            );
        }
    }
}

#[test]
fn every_example_runs_a_real_command_with_flags_that_command_accepts() {
    let allowed: BTreeSet<&str> = TAKES_VALUE
        .iter()
        .chain(BOOLEAN_FLAGS.iter())
        .copied()
        .collect();
    for verb in VERBS {
        for example in verb.examples {
            let words: Vec<&str> = example.split_whitespace().collect();
            assert_eq!(words[0], "ckpt", "{example}");
            let command = if words[1] == "ws" {
                format!("ws {}", words[2])
            } else {
                words[1].to_string()
            };
            assert!(
                lookup(&command).is_some(),
                "{example}: no command {command}"
            );
            for word in &words {
                if let Some(flag) = word.strip_prefix("--") {
                    let flag = flag.split('=').next().unwrap_or(flag);
                    if !flag.is_empty() {
                        assert!(allowed.contains(flag), "{example}: unknown flag --{flag}");
                    }
                }
            }
        }
        for line in verb.usage {
            for word in line.split_whitespace() {
                let word = word.trim_matches(|c| c == '[' || c == ']');
                if let Some(flag) = word.strip_prefix("--") {
                    let flag = flag.split('=').next().unwrap_or(flag);
                    if !flag.is_empty() && !flag.starts_with('<') {
                        assert!(
                            allowed.contains(flag),
                            "{}: usage names unknown flag --{flag}",
                            verb.name
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn the_ws_overview_names_every_ws_subcommand_and_every_flag_they_take() {
    let text = help_text(&topic("ws")).unwrap();
    let overview = overview();
    let line = overview
        .lines()
        .find(|line| line.trim_start().starts_with("ws <sub>"))
        .expect("the overview has a ws line");
    for verb in VERBS.iter().filter(|verb| verb.name.starts_with("ws ")) {
        let sub = verb.name.trim_start_matches("ws ");
        assert!(
            text.contains(&format!("ckpt {}", verb.name)),
            "{}",
            verb.name
        );
        assert!(text.contains(verb.summary), "{}", verb.name);
        assert!(line.contains(sub), "the overview's ws line omits {sub}");
        for (left, about) in verb.flags {
            // Listed on the verb's own page only, as refused.
            if cfg!(windows) && *about == "not on Windows yet" {
                continue;
            }
            for flag in names_in(left) {
                // `ws list --stale` is a placeholder that refuses.
                if verb.name == "ws list" && flag == "stale" {
                    continue;
                }
                assert!(
                    text.contains(&format!("--{flag}")),
                    "`ckpt help ws` omits {} --{flag}",
                    verb.name
                );
            }
        }
    }
}

#[test]
fn help_for_an_unknown_command_is_a_usage_refusal() {
    let err = match help_text(&topic("bogus")) {
        Err(err) => err,
        Ok(_) => panic!("unknown topic produced a page"),
    };
    assert_eq!(err.checkpoint().unwrap().code, "cli/unknown-command");
    assert!(help_text(&topic("ws bogus")).is_err());
}

#[test]
fn the_overview_is_short_and_free_of_internal_vocabulary() {
    let text = overview();
    assert!(text.lines().count() <= 45, "{}", text.lines().count());
    for word in [
        "JS",
        "oracle",
        "Gate",
        "conductor",
        "campaign",
        ".mjs",
        "lane C",
        "ceremony",
        "Rust-added",
        "MUTATION",
    ] {
        assert!(!text.contains(word), "overview mentions {word}");
    }
    for verb in VERBS {
        if !verb.name.starts_with("ws ") {
            assert!(text.contains(verb.name), "overview omits {}", verb.name);
        }
    }
}

#[test]
fn no_page_carries_internal_vocabulary() {
    for verb in VERBS {
        let text = help_text(&topic(verb.name)).unwrap();
        for word in [
            "JS ",
            "oracle",
            "Gate ",
            "conductor",
            "campaign",
            ".mjs",
            "lane C",
        ] {
            assert!(!text.contains(word), "{} mentions {word}", verb.name);
        }
    }
}

#[test]
fn setup_holder_scan_help_names_override_env_var() {
    let text = help_text(&topic("ws setup-holder-scan")).unwrap();
    assert!(text.contains("CKPT_HOLDER_SCAN"), "{text}");
    assert!(!text.contains("Checks the default installation"), "{text}");
}
