//! Recovery instructions for blocked restore intents.

use super::{RestoreIntent, RestorePhase, RestoreTarget, RESTORE_INTENT_FILE};
use crate::restore_command::{
    recorded_root_for_advice, render, with_control_store, Destination, RestoreCommand, Root,
};
use std::path::Path;

/// How to resolve an interrupted restore in the CLI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resolution {
    Continue,
    Abort,
}

impl Resolution {
    pub fn flag(self) -> &'static str {
        match self {
            Self::Continue => "--continue",
            Self::Abort => "--abort",
        }
    }

    pub fn command(self, verb: &str) -> String {
        self.render(verb, &[], false).plain()
    }

    /// The record supplies the ref, selection, and destination.
    pub fn confirmed_command(self, verb: &str) -> String {
        self.render(verb, &["--yes"], false).plain()
    }

    pub fn render(self, verb: &str, flags: &[&str], accept_different_root: bool) -> RestoreCommand {
        self.render_target(verb, None, flags, accept_different_root)
    }

    pub fn checkpoint(self, intent: &RestoreIntent) -> Option<&str> {
        match self {
            Self::Continue => intent.lineage.as_ref().map(|lineage| {
                let target = &lineage.target;
                if target.target_ref.is_empty() {
                    target.target_id.as_str()
                } else {
                    target.target_ref.as_str()
                }
            }),
            Self::Abort if intent.rescue_ref != crate::NOTHING_TO_RESCUE => {
                Some(intent.rescue_ref.as_str())
            }
            Self::Abort => None,
        }
    }

    pub fn render_for(
        self,
        verb: &str,
        intent: &RestoreIntent,
        flags: &[&str],
        accept_different_root: bool,
    ) -> RestoreCommand {
        self.render_target(verb, self.checkpoint(intent), flags, accept_different_root)
    }

    fn render_target(
        self,
        verb: &str,
        reference: Option<&str>,
        flags: &[&str],
        accept_different_root: bool,
    ) -> RestoreCommand {
        render(
            verb,
            reference,
            Some(self.flag()),
            flags,
            Destination {
                accept_different_root,
                ..Destination::default()
            },
        )
    }
}

// ---------------------------------------------------------------------------
// What a person is told when an interrupted restore blocks the store.
// ---------------------------------------------------------------------------

/// The text a refusal carries when a restore intent is on disk that was never
/// completed (or cannot be read): what is half done, where the tree as it was
/// is saved, and how to resolve it. One place, so the restore verbs, `ckpt
/// save` and the other guarded verbs say the same true thing.
///
/// A record that carries its [`super::Lineage`] is resolved by the verb that wrote it:
/// `ckpt <verb> --continue` or `ckpt <verb> --abort`. A record without one
/// (written by the original JavaScript engine, or a caller that did not say
/// what the restore was for) cannot be continued or aborted, because nothing
/// would say where to; those get the steps by hand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockedAdvice {
    /// What happened and what is blocked, in full sentences.
    pub what: String,
    /// The steps to take, numbered.
    pub recover: String,
}

const ORIGINAL_RESTORE: &str =
    "Rerun the original load or restore-files verb with its original checkpoint and flags.\n\
    \x20   For an interrupted take, do this on Linux with the original selectors.\n\
    \x20   Use the original absolute --store and --root paths.\n\
    \x20   Preview with --dry-run first, then use --yes to apply the plan";

/// THE WAY OUT BY HAND, for a record that `--continue` and `--abort` cannot act
/// on (the directory it was into was moved, deleted or created again; the
/// store lost what they need; the record has no lineage). It is a step the
/// person takes, never one ckpt takes for them: move the record aside, keep
/// it, with the exact path, and the heads that hold what (so nothing is lost
/// by doing so). Every refusal that can strand a record says this, in these
/// words, so there is one procedure to learn and to document.
pub fn release_record_by_hand(prior: &RestoreIntent, control_dir: &std::path::Path) -> String {
    with_control_store(control_dir, || release_record(prior, control_dir, false))
}

fn release_record(prior: &RestoreIntent, control_dir: &Path, legacy_steps: bool) -> String {
    let intent_file = control_dir.join(RESTORE_INTENT_FILE);
    let kept = control_dir.join(format!("{RESTORE_INTENT_FILE}.kept"));
    let scope = prior
        .lineage
        .as_ref()
        .and_then(|lineage| lineage.target.scope.as_ref());
    let tree = if scope.is_some() {
        "the selected paths as they were"
    } else {
        "the tree as it was"
    };
    let mut heads: Vec<String> = Vec::new();
    if prior.rescue_ref == crate::NOTHING_TO_RESCUE {
        heads.push(if scope.is_some() {
            "the selected paths held nothing when the restore began, so there is no rescue checkpoint".to_string()
        } else {
            "the directory held nothing when the restore began, so no head holds its starting state".to_string()
        });
    } else {
        heads.push(format!(
            "{} holds {tree} before the restore began",
            head_words(prior.rescue_head.as_deref(), &prior.rescue_ref)
        ));
    }
    if let Some(lineage) = &prior.lineage {
        for (index, note) in lineage.later_rescues.iter().enumerate() {
            heads.push(format!(
                "{} holds {tree} when pass {} of `--continue`/`--abort` began \
                 (edits made since the stop included)",
                head_words(note.rescue_head.as_deref(), &note.rescue_ref),
                index + 2
            ));
        }
        heads.push(format!(
            "the restore was moving to {}",
            target_words(&lineage.target)
        ));
    }
    let (move_step, consistency_step) = if legacy_steps {
        ("(3)", "(4)")
    } else {
        ("1.", "2.")
    };
    let move_aside = format!(
        "By hand, nothing is deleted:\n\
         \x20 {move_step} rename {}\n\
         \x20    to {} (move it aside and keep it). That clears the block.",
        intent_file.display(),
        kept.display(),
    );
    if cfg!(target_os = "macos")
        && prior
            .lineage
            .as_ref()
            .is_some_and(|lineage| lineage.target.verb == super::VERB_TAKE)
    {
        return format!("{move_aside}\n  What is saved: {}.", heads.join(".\n    "));
    }
    // The command that makes the tree consistent again, spelled out. The
    // directory is, by the time anyone reads this, not where the restore began
    // (that is why the way out is by hand), so the by-hand restore needs
    // `--accept-different-root` as well as `--confirm-unusual`.
    let began_in = recorded_root_for_advice(&prior.root);
    let manual = |reference| {
        let flags: &[&str] = if scope.is_some() {
            &["--dry-run"]
        } else {
            &["--yes", "--confirm-unusual"]
        };
        render(
            "restore-files",
            Some(reference),
            None,
            flags,
            Destination {
                root: Some(Root::Template("<where the directory is now>")),
                accept_different_root: true,
                ..Destination::default()
            },
        )
    };
    let consistent = if prior.rescue_ref == crate::NOTHING_TO_RESCUE {
        match &prior.lineage {
            // The full id, never what the person typed: that may have been
            // nothing (the default head), and a head may have moved since.
            Some(lineage) => {
                let command = manual(&lineage.target.target_id);
                let instruction = command.describe(str::to_owned);
                if scope.is_some() {
                    format!(
                        "the selected paths held nothing before the restore began. To finish, \
                         preview the checkpoint at the directory's current absolute path. Confirm \
                         the selection before replacing --dry-run with --yes:\n      {instruction}"
                    )
                } else {
                    format!(
                    "the directory held nothing before the restore began, so there is no earlier \
                         tree to go back to. To finish the restore, supply the current absolute \
                         path with --root:\n      {instruction}"
                    )
                }
            }
            None => "the directory held nothing before the restore began, so there is no earlier \
                     tree to go back to; empty it, or run the restore again"
                .to_string(),
        }
    } else {
        let back = prior
            .lineage
            .as_ref()
            .filter(|_| scope.is_some())
            .and_then(|lineage| lineage.rescue_id.as_deref())
            .or(prior.rescue_head.as_deref())
            .filter(|h| !h.is_empty())
            .unwrap_or(&prior.rescue_ref);
        let command = manual(back);
        let instruction = command.describe(str::to_owned);
        let started = began_in.map_or_else(
            || "Verify the original destination independently before using the rescue.".to_owned(),
            |path| format!("It began in {path}."),
        );
        if scope.is_some() {
            format!("The rescue covers only the selected paths.\n    {started}\n    Preview using the directory's current absolute path. Confirm the selection before replacing --dry-run with --yes:\n      {instruction}")
        } else {
            format!("This puts the tree back as it was before the restore began.\n    {started}\n    Use the directory's current absolute path for --root:\n      {instruction}")
        }
    };
    format!(
        "{move_aside}\n\
         \x20 {consistency_step} BEWARE: the directory may be HALF RESTORED.\n\
         \x20    Once the record is aside, nothing stops a save from recording that mixture.\n\
         \x20    Make it consistent FIRST. {consistent}\n\
         \x20 What is saved: {}.",
        heads.join(".\n    ")
    )
}

/// The checkpoint a restore was moving to, as a person reads it: the name they
/// typed when there was one, and the id.
fn target_words(target: &RestoreTarget) -> String {
    let short: String = target.target_id.chars().take(8).collect();
    let named = if target.target_ref.is_empty() {
        target.target_head.as_deref().unwrap_or("")
    } else {
        target.target_ref.as_str()
    };
    if named.is_empty() || named == target.target_id {
        format!("checkpoint {short}")
    } else {
        format!("\"{named}\" (checkpoint {short})")
    }
}

fn head_words(head: Option<&str>, checkpoint: &str) -> String {
    match head {
        Some(head) if !head.is_empty() => format!("head \"{head}\" (checkpoint {checkpoint})"),
        _ => format!("checkpoint {checkpoint} (no head names it)"),
    }
}

/// Advice for a readable intent that never reached `complete`. `control_dir`
/// is the store's `restore` directory (where `restore-intent.json` lives).
pub fn interrupted_restore_advice(
    prior: &RestoreIntent,
    control_dir: &std::path::Path,
) -> BlockedAdvice {
    with_control_store(control_dir, || {
        interrupted_in_store(prior, control_dir, true)
    })
}

/// Advice used by history commands, with copyable commands for this platform only.
pub fn interrupted_restore_advice_for_history(
    prior: &RestoreIntent,
    control_dir: &Path,
) -> BlockedAdvice {
    with_control_store(control_dir, || {
        interrupted_in_store(prior, control_dir, false)
    })
}

fn interrupted_in_store(
    prior: &RestoreIntent,
    control_dir: &Path,
    show_linux_example: bool,
) -> BlockedAdvice {
    let root = recorded_root_for_advice(&prior.root);
    let destination = root.unwrap_or("the original destination whose spelling must be verified");
    let nothing_saved = prior.rescue_ref == crate::NOTHING_TO_RESCUE;
    let scoped = prior
        .lineage
        .as_ref()
        .is_some_and(|lineage| lineage.target.scope.is_some());
    let rescue_sentence = if nothing_saved {
        let area = if scoped {
            "The selected paths"
        } else {
            "That directory"
        };
        format!("{area} held nothing to rescue when the restore began, so there is no rescue head to go back to")
    } else {
        let saved = if scoped {
            "The selected paths as they were before that restore began are saved"
        } else {
            "The tree as it was before that restore began is saved"
        };
        match &prior.rescue_head {
            Some(head) if !head.is_empty() => format!(
                "{saved} on head \"{head}\" (checkpoint {})",
                prior.rescue_ref
            ),
            _ => format!("{saved} as checkpoint {}", prior.rescue_ref),
        }
    };
    let progress = match prior.phase {
        RestorePhase::Rescued => "It had saved the tree and not yet changed any file in it",
        _ => {
            "It was part way through: some files there are now the checkpoint's, some are still \
              the earlier ones"
        }
    };
    let verb = prior
        .lineage
        .as_ref()
        .map_or("restore", |lineage| lineage.target.verb.as_str());
    // Short lines, most important first (HAZARDS H135: this was one line of
    // some 400 words). Only that directory is frozen for saving: a save of
    // another directory, beside it, runs.
    let what = format!(
        "an earlier {verb} into {destination} was interrupted (phase \"{}\", started {}; it meant to \
         write {} file(s) and delete {}).\n\
         {progress}. {rescue_sentence}.\n\
         Until it is resolved it blocks every restore from this store, a save of that \
         directory (or of one inside or around it), and fork, overwrite, delete, undo and redo. \
         A running restore holds the restore guard and is refused as running; this one is not \
         running",
        prior.phase.as_str(),
        prior.started_at,
        prior.planned_writes.len(),
        prior.planned_deletes.len(),
    );
    let go_on = if nothing_saved {
        format!("{ORIGINAL_RESTORE}.")
    } else {
        match &prior.rescue_head {
            Some(head) if !head.is_empty() => {
                let command = render(
                    "load",
                    Some(head),
                    None,
                    &["--dry-run"],
                    Destination {
                        root: Some(Root::Recorded(Path::new(root.unwrap_or(&prior.root)))),
                        ..Destination::default()
                    },
                );
                command.describe(|code| format!(
                    "Rerun the restore to save the tree as it is now on a new rescue head.\n\
                     \x20   Or preview the rescue with --dry-run and check its selection before applying it.\n\
                     \x20   Replace --dry-run with --yes after checking the plan. Add --confirm-unusual if it asks.\n\
                     \x20   {code}"
                ))
            }
            _ => format!(
                "{ORIGINAL_RESTORE}. This first saves the tree as it is now on a new rescue head."
            ),
        }
    };
    const CAUSES: &str = "That run's refusal named the file.\n\
        \x20   On Windows, clear a read-only attribute or close the program that holds the file open.\n\
        \x20   On Linux, check write permissions for the file and its directory.";
    let recover = match &prior.lineage {
        Some(_) if cfg!(target_os = "macos") && verb == super::VERB_TAKE && !show_linux_example => {
            format!(
                "On Linux, use the take verb with --continue and the original absolute store path.\n{}",
                release_record(prior, control_dir, false),
            )
        }
        Some(_) if cfg!(target_os = "macos") && verb == super::VERB_TAKE => {
            let command = Resolution::Continue.render_for(verb, prior, &[], false);
            let instruction = command
                .describe(|code| format!("you can finish the interrupted take with:\n  {code}"));
            format!(
                "On Linux, {instruction}\n{}",
                release_record(prior, control_dir, false),
            )
        }
        Some(lineage) => {
            let finish = Resolution::Continue.render_for(verb, prior, &["--dry-run"], false);
            let undo = Resolution::Abort.render_for(verb, prior, &["--dry-run"], false);
            let finish_confirmed = Resolution::Continue.render_for(verb, prior, &["--yes"], false);
            let undo_confirmed = Resolution::Abort.render_for(verb, prior, &["--yes"], false);
            let scope_words = match &lineage.target.scope {
                Some(paths) => format!("the {} selected path(s)", paths.len()),
                None => "the tree".to_string(),
            };
            let back = if nothing_saved && verb == super::VERB_TAKE {
                "ends the interrupted take and leaves the files it created".to_string()
            } else if nothing_saved && scoped {
                "rescues and removes the files the restore planned to write within the selection"
                    .to_string()
            } else if nothing_saved {
                format!(
                    "takes {scope_words} back to empty (the directory held nothing when the \
                     restore began; what the restore wrote is saved on a new rescue head, then \
                     removed)"
                )
            } else {
                format!(
                    "puts {scope_words} back as it was before the restore began (checkpoint {})",
                    prior.rescue_ref
                )
            };
            let commands = [
                finish.code(),
                finish_confirmed.code(),
                undo.code(),
                undo_confirmed.code(),
            ];
            let instructions = if let [Some(finish), Some(confirmed), Some(undo), Some(undo_confirmed)] =
                commands
            {
                format!(
                    "\n  finish it: preview the move to {}.\n\
                     \x20   {finish}\n\
                     \x20 Apply the move:\n\
                     \x20   {confirmed}\n\
                     \x20 undo it: preview what would change.\n\
                     \x20   {undo}\n\
                     \x20 Apply the undo. It {back}.\n\
                     \x20   {undo_confirmed}",
                    target_words(&lineage.target),
                )
            } else {
                format!(
                    "{}\n  {}\n  {}\n  {}",
                    finish.describe(str::to_owned),
                    finish_confirmed.describe(str::to_owned),
                    undo.describe(str::to_owned),
                    undo_confirmed.describe(str::to_owned)
                )
            };
            format!(
                "{instructions}\n\
                 \x20 Either action plans from the files as they are now.\n\
                 \x20 It first saves what it would replace or delete on a new rescue head.\n\
                 \x20 Add --confirm-unusual if asked and --accept-different-root if the first run needed it.\n\
                 \x20 If it stops again, run either action again.\n\
                 \x20 If it stopped on a file it could not change, fix that first. {CAUSES}\n\
                 \x20 Do not save there until one has finished.\n\
                 \x20 If the directory is gone or was moved, neither can act. {}",
                release_record(prior, control_dir, false),
            )
        }
        None => format!(
            "this record was written without the facts `--continue` and `--abort` need (which \
             checkpoint it was moving to), so they cannot act on it; by hand:\n\
             \x20 (1) Find out why it stopped and fix it. {CAUSES}\n\
             \x20 (2) Look at the tree.\n\
             {}\n\
             \x20 (5) {go_on}\n\
             \x20 Do not save until step 4 is complete",
            release_record(prior, control_dir, true),
        ),
    };
    BlockedAdvice { what, recover }
}

/// Advice for an intent file that exists but cannot be read: it may be the
/// only record of an interrupted restore, so nothing proceeds over it.
pub fn unreadable_intent_advice(reason: &str, control_dir: &std::path::Path) -> BlockedAdvice {
    let intent_file = control_dir.join(RESTORE_INTENT_FILE);
    let list = with_control_store(control_dir, || {
        render("heads", None, None, &["--all"], Destination::default())
            .describe(|code| format!("List all heads:\n    {code}"))
    });
    BlockedAdvice {
        what: format!(
            "the restore record {} exists but cannot be read ({reason}). It may be the only \
             record of a restore that was interrupted, so every restore from this store (load, \
             take, restore-files) and saves refuse until it is looked at",
            intent_file.display()
        ),
        recover: format!(
            "By hand:\n  (1) Identify the rescue head first. {list}\n\
             \x20   Look for pre-load-*, pre-restore-*, or pre-take-* matching the interrupted operation.\n\
             \x20   Match the listed checkpoint serial to the one in that run's rescue message if you have it.\n\
             \x20   If there are several candidates, inspect their checkpoint dates and contents before choosing.\n\
             \x20 (2) Only if you know the destination was empty before this restore, use the no-rescue steps.\n\
             \x20   Preserve any work added since the stop and move this record aside (rename it and keep it):\n\
             \x20   {}\n\
             \x20   {ORIGINAL_RESTORE}.\n\
             \x20   If you cannot identify the rescue and do not know the destination was empty, keep the record.\n\
             \x20   A rescue head missing from the listing may have been moved or deleted.\n\
             \x20 (3) If you identified a rescue head, move the record aside after checking the destination.\n\
             \x20   Preview with the load verb and --dry-run, using that exact head name as the checkpoint argument.\n\
             \x20   Check the paths in the plan before replacing --dry-run with --yes. A partial rescue covers only its recorded selection.\n\
             \x20   Supply the destination's absolute path with --root.\n\
             \x20   Supply the absolute path of the store used in step 1 with --store.",
            intent_file.display(),
        ),
    }
}

#[cfg(test)]
mod by_hand_advice_tests {
    use super::{interrupted_restore_advice, release_record_by_hand};
    use crate::describe::{
        AnnouncedTotals, Lineage, RestoreIntent, RestorePhase, RestoreTarget, VERB_LOAD,
    };

    fn intent(rescue_ref: &str, rescue_head: Option<&str>) -> RestoreIntent {
        let root = if cfg!(windows) {
            r"\\?\C:\data\work"
        } else {
            "/data/work"
        };
        RestoreIntent {
            phase: RestorePhase::Writing,
            root: root.to_owned(),
            root_id: "root-id".to_string(),
            rescue_ref: rescue_ref.to_string(),
            rescue_head: rescue_head.map(str::to_string),
            announced: AnnouncedTotals {
                count: 0,
                total_bytes: 0,
                overwrite_count: 0,
                overwrite_bytes: 0,
            },
            confirmed_unusual: false,
            unusual_reasons: Vec::new(),
            planned_deletes: Vec::new(),
            planned_writes: Vec::new(),
            plan_digest: None,
            started_at: "2026-10-22T00:00:00.000Z".to_string(),
            finished_at: None,
            lineage: Some(Lineage {
                target: RestoreTarget {
                    verb: VERB_LOAD.to_string(),
                    target_id: "1".repeat(64),
                    target_head: Some("main".to_string()),
                    target_ref: "main".to_string(),
                    scope: None,
                    resolved_scope: None,
                },
                rescue_id: None,
                later_rescues: Vec::new(),
                attempt: 1,
                durability_unconfirmed: false,
                durability_dirs: None,
                resolved_planned_paths: false,
                current_ignore: Default::default(),
            }),
        }
    }

    /// PR #4 review 2, item 4: the by-hand restore of a moved root needs
    /// `--accept-different-root`, and a tree whose record is moved aside may be
    /// half restored, which `ckpt save` would record.
    #[test]
    fn the_way_out_gives_a_command_that_works_for_a_moved_root_and_warns_of_a_half_tree() {
        let control = std::path::Path::new("/store/restore");
        let said = release_record_by_hand(
            &intent("pre-load-1022@abcd1234", Some("pre-load-1022")),
            control,
        );
        let store = std::path::absolute(control.parent().unwrap()).unwrap();
        let store = checkpoint_format::shell_quote(store.to_str().unwrap());
        assert!(
            said.contains(&format!(
                "ckpt restore-files pre-load-1022 --store={store} --root='<where the directory is now>' \
                 --accept-different-root --yes --confirm-unusual"
            )),
            "{said}"
        );
        assert!(said.contains("HALF RESTORED"), "{said}");
        assert!(said.contains("save from recording that mixture"), "{said}");
        assert!(said.contains("Make it consistent FIRST"), "{said}");
        // It says where the restore began, without the verbatim-path prefix.
        let path = if cfg!(windows) {
            r"C:\data\work"
        } else {
            "/data/work"
        };
        assert!(said.contains(&format!("It began in {path}")), "{said}");
        assert!(!said.contains(r"\?\"), "{said}");

        // No head names the rescue: the reference itself.
        let said = release_record_by_hand(&intent("abcd1234", None), control);
        assert!(
            said.contains(&format!("restore-files abcd1234 --store={store} --root")),
            "{said}"
        );
    }

    /// A directory that held nothing has no earlier tree: the command finishes
    /// the restore instead, still with the flag for a moved root.
    #[test]
    fn the_way_out_of_a_restore_into_an_empty_directory_finishes_it_instead() {
        let control = std::path::Path::new("/store/restore");
        let said = release_record_by_hand(&intent(crate::NOTHING_TO_RESCUE, None), control);
        assert!(
            said.contains("held nothing before the restore began"),
            "{said}"
        );
        // The full id of the target, never what was typed (H135: with no ref
        // typed this spelled `ckpt restore-files ""`).
        let id = "1".repeat(64);
        let store = std::path::absolute(control.parent().unwrap()).unwrap();
        let store = checkpoint_format::shell_quote(store.to_str().unwrap());
        assert!(
            said.contains(&format!(
                "ckpt restore-files {id} --store={store} --root='<where the directory is now>' \
                 --accept-different-root --yes --confirm-unusual"
            )),
            "{said}"
        );
        assert!(said.contains("HALF RESTORED"), "{said}");
        let mut typed_nothing = intent(crate::NOTHING_TO_RESCUE, None);
        if let Some(lineage) = typed_nothing.lineage.as_mut() {
            lineage.target.target_ref = String::new();
            lineage.target.target_head = None;
        }
        let said = release_record_by_hand(&typed_nothing, control);
        assert!(!said.contains("\"\""), "an empty ref: {said}");
        assert!(said.contains("moving to checkpoint 11111111"), "{said}");
        let advice = interrupted_restore_advice(&typed_nothing, control);
        assert!(!advice.recover.contains("\"\""), "{}", advice.recover);
        assert!(
            advice.recover.contains("ckpt load --continue"),
            "{}",
            advice.recover
        );

        let mut bare = intent(crate::NOTHING_TO_RESCUE, None);
        bare.lineage = None;
        let said = release_record_by_hand(&bare, control);
        assert!(
            said.contains("empty it, or run the restore again"),
            "{said}"
        );
    }
}
