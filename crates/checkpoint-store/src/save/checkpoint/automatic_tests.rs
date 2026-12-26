//! Saves by a run of `ckpt protect`: on the workspace's own head, without a
//! journal row, and never taken away by `undo` or `redo`.

use super::*;
use crate::travel::{redo, undo, ApplyReceipt};
use crate::verbs::{delete_head, overwrite_head, OverwriteArgs};

/// With a project's head, `main`, which is the current one.
fn store(label: &str) -> Store {
    let store = Store::new(label);
    let project = CheckpointArgs {
        head: Some("main"),
        ..args()
    };
    checkpoint(&store.publisher(), "project", "root", || FIXED_MS, &project).unwrap();
    store
}

/// An empty list, told from others by its ignore rule, `files`, at `second`.
fn files(files: &str, second: usize) -> CheckpointArgs<'static> {
    let rules = JsonObject::from([
        ("patterns", JsonValue::Array(vec![JsonValue::from(files)])),
        ("source", JsonValue::from("test")),
    ]);
    let list = JsonObject::from([
        ("entries", JsonValue::Array(Vec::new())),
        ("ignore", JsonValue::Object(rules)),
    ]);
    let ts: &str = Box::leak(format!("2026-01-01T00:00:{second:02}.000Z").into_boxed_str());
    CheckpointArgs {
        ts,
        lanes: vec![("files".to_string(), JsonValue::Object(list))],
        ..args()
    }
}

/// Saves in turn, each a second after the one before.
struct Saves<'a>(&'a Store, usize);

impl Saves<'_> {
    fn save(&mut self, automatic: bool, what: &str) -> CheckpointReceipt {
        self.1 += 1;
        let from = self.0.tip();
        let workspace = WorkspaceSave {
            automatic,
            ..by_hand(from.as_deref())
        };
        let (store, args) = (self.0.publisher(), files(what, self.1));
        let now = || FIXED_MS;
        checkpoint_if_changed_and_tag_workspace(&store, "project", "root", now, &args, &workspace)
            .unwrap()
    }

    fn hand(&mut self, what: &str) -> String {
        self.save(false, what).record.id().to_string()
    }

    fn run(&mut self, what: &str) -> String {
        self.save(true, what).record.id().to_string()
    }
}

fn rows(store: &Store) -> usize {
    let journal = std::fs::read_to_string(store.root.join("journal.jsonl"));
    journal.unwrap().lines().count()
}

fn undone(store: &Store) -> ApplyReceipt {
    undo(&store.publisher(), || FIXED_MS, true).unwrap().receipt
}

fn redone(store: &Store) -> ApplyReceipt {
    redo(&store.publisher(), || FIXED_MS).unwrap().receipt
}

/// Where the head would have gone, if it was kept and nothing else was done.
fn kept(receipt: &ApplyReceipt) -> Option<Option<String>> {
    let [step] = &receipt.applied[..] else {
        panic!("{receipt:?}");
    };
    assert_eq!(step.head, HEAD);
    (step.action == "kept").then(|| step.at.clone())
}

fn heads(store: &Store) -> Vec<(String, String)> {
    let reader = checkpoint_history::StoreReader::new(&store.root);
    let all = reader.heads.list().unwrap();
    let text = |head: &JsonValue, key| {
        let head = head.as_object().unwrap();
        head.get(key)
            .and_then(JsonValue::as_str)
            .unwrap()
            .to_owned()
    };
    all.iter()
        .map(|head| (text(head, "name"), text(head, "checkpoint_id")))
        .collect()
}

#[test]
fn the_store_itself_refuses_automatic_saves_on_schema_two() {
    let store = Store::new("auto-old-schema");
    crate::lock::with_lock(&store.root, "fixture", |_| {
        let publisher = store.publisher();
        let config = crate::upgrade::read_config(&store.root, publisher.rooted())?;
        crate::init::write_schema_version(&publisher, &config, "2.0")
    })
    .unwrap();
    let workspace = WorkspaceSave {
        automatic: true,
        ..by_hand(None)
    };
    let err = checkpoint_if_changed_and_tag_workspace(
        &store.publisher(),
        "project",
        "root",
        || FIXED_MS,
        &files("auto", 1),
        &workspace,
    )
    .unwrap_err();
    assert_eq!(err.code, "protect/upgrade-required");
    assert!(store.tip().is_none());
    store.assert_next_claimant();
}

#[test]
fn a_run_writes_no_row_and_a_later_save_misses_none() {
    let store = store("auto-row");
    let before = rows(&store);
    let mut saves = Saves(&store, 0);
    let first = saves.save(true, "one");
    // The head had its mark in its first write, which is what the receipt shows.
    let mark = first.head.get("workspace").and_then(JsonValue::as_str);
    assert_eq!(mark, Some(WORKSPACE));
    let next = saves.save(true, "two");
    let parent = next.record.parents().unwrap()[0].as_str();
    assert_eq!(parent, Some(first.record.id().as_str()));
    let written = store.head();
    for automatic in [true, false] {
        let same = saves.save(automatic, "two");
        assert!(same.unchanged);
        assert_eq!(same.notices, Vec::<JsonObject>::new());
    }
    assert_eq!(store.head(), written);
    assert_eq!(rows(&store), before);
    assert!(!store
        .root
        .join("journal-pending")
        .join(format!("{HEAD}.json"))
        .exists());
    store.assert_next_claimant();
}

#[test]
fn what_was_read_before_another_save_is_not_stored_after_it() {
    let store = store("auto-moved");
    let mut saves = Saves(&store, 0);
    let old = saves.run("one");
    let new = saves.hand("two");
    for (automatic, from) in [
        (true, Some(old.as_str())),
        (false, Some(&old)),
        (true, None),
    ] {
        let workspace = WorkspaceSave {
            automatic,
            ..by_hand(from)
        };
        let (publisher, args) = (store.publisher(), files("one", 30));
        let refused = checkpoint_if_changed_and_tag_workspace(
            &publisher,
            "project",
            "root",
            || FIXED_MS,
            &args,
            &workspace,
        )
        .unwrap_err();
        assert_eq!(refused.code, "head/moved");
        assert!(
            refused.message.contains("run it again"),
            "{}",
            refused.message
        );
        assert_eq!(store.tip().as_ref(), Some(&new));
    }
}

#[test]
fn undo_and_redo_of_a_save_by_hand_leave_the_saves_of_runs() {
    let store = store("auto-undo");
    let mut saves = Saves(&store, 0);
    let first = saves.hand("one");
    let second = saves.hand("two");
    saves.run("three");
    let newest = saves.run("four");
    let before = rows(&store);

    let receipt = undone(&store);
    assert_eq!(kept(&receipt), Some(Some(first)));
    assert_eq!(store.tip().as_ref(), Some(&newest));
    assert_eq!(rows(&store), before + 1, "the next undo goes on from here");
    let receipt = redone(&store);
    assert_eq!(kept(&receipt), Some(Some(second)));
    assert_eq!(store.tip().as_ref(), Some(&newest));
    // The first save of the head: it would have gone.
    undone(&store);
    let receipt = undone(&store);
    assert_eq!(kept(&receipt), Some(None));
    // And before it is what was done in the project.
    let receipt = undone(&store);
    assert_eq!(receipt.applied[0].head, "main");
    assert_eq!(heads(&store), [(HEAD.to_owned(), newest)]);
}

#[test]
fn runs_that_found_nothing_new_leave_undo_and_redo_as_they_were() {
    let store = store("auto-same");
    let mut saves = Saves(&store, 0);
    let first = saves.run("one");
    let second = saves.hand("two");
    saves.run("two");
    assert_eq!(kept(&undone(&store)), None);
    assert_eq!(store.tip(), Some(first));
    assert_eq!(kept(&redone(&store)), None);
    assert_eq!(store.tip(), Some(second));
}

#[test]
fn a_run_after_an_undo_stays_when_that_is_redone() {
    let store = store("auto-redo");
    let mut saves = Saves(&store, 0);
    saves.hand("one");
    let undone_save = saves.hand("two");
    undone(&store);
    let newest = saves.run("three");
    let receipt = redone(&store);
    assert_eq!(kept(&receipt), Some(Some(undone_save.clone())));
    assert_eq!(store.tip(), Some(newest));
    // What the undo took off the head has a name since the run.
    assert!(heads(&store).iter().any(|(_, tip)| *tip == undone_save));
}

/// The rescue that `overwrite` made is the only name of what was overwritten.
#[test]
fn the_rescue_of_an_overwritten_head_stays_with_it() {
    let store = store("auto-overwrite");
    let mut saves = Saves(&store, 0);
    let first = saves.hand("one");
    let overwritten = saves.hand("two");
    let args = OverwriteArgs::new(HEAD, &first, true);
    let publisher = store.publisher();
    overwrite_head(&publisher, || FIXED_MS, &args).unwrap();
    let newest = saves.run("three");
    let before = heads(&store);
    let receipt = undone(&store);
    assert_eq!(kept(&receipt), Some(Some(overwritten.clone())));
    assert_eq!(heads(&store), before);
    assert!(before
        .iter()
        .any(|(name, tip)| name != HEAD && *tip == overwritten));
    assert_eq!(store.tip(), Some(newest));
}

#[test]
fn a_head_that_a_run_made_again_stays_when_its_deletion_is_undone() {
    let store = store("auto-delete");
    let mut saves = Saves(&store, 0);
    let deleted = saves.hand("one");
    delete_head(&store.publisher(), || FIXED_MS, HEAD, true).unwrap();
    let newest = saves.run("two");
    let receipt = undone(&store);
    assert_eq!(kept(&receipt), Some(Some(deleted)));
    assert_eq!(store.tip(), Some(newest));
}

/// `gc` closes the head of a workspace that is gone, without a journal row.
fn closed(store: &Store) {
    let publisher = store.publisher();
    HeadStore::new(&publisher).delete(HEAD).unwrap();
}

fn stays_gone(store: &Store, receipt: &ApplyReceipt, at: Option<&str>) {
    let [step] = &receipt.applied[..] else {
        panic!("{receipt:?}");
    };
    assert_eq!((step.action, step.at.as_deref()), ("absent", at));
    assert_eq!(store.tip(), None);
}

#[test]
fn a_head_that_is_gone_since_is_not_made_again() {
    let store = store("auto-gone");
    let mut saves = Saves(&store, 0);
    let first = saves.hand("one");
    let second = saves.hand("two");
    closed(&store);
    stays_gone(&store, &undone(&store), Some(&first));
    stays_gone(&store, &redone(&store), Some(&second));
}

#[test]
fn redo_of_a_first_save_makes_a_head_again_only_if_undo_deleted_it() {
    let store = store("auto-gone-first");
    let first = Saves(&store, 0).hand("one");
    assert_eq!(kept(&undone(&store)), None);
    assert_eq!(kept(&redone(&store)), None);
    assert_eq!(store.tip().as_ref(), Some(&first));
    closed(&store);
    stays_gone(&store, &undone(&store), None);
    stays_gone(&store, &redone(&store), Some(&first));
}

#[test]
fn redo_does_not_make_a_head_again_that_undo_kept_and_that_is_gone_since() {
    let store = store("auto-kept-gone");
    let mut saves = Saves(&store, 0);
    let first = saves.hand("one");
    saves.run("two");
    assert_eq!(kept(&undone(&store)), Some(None));
    closed(&store);
    stays_gone(&store, &redone(&store), Some(&first));
}

/// `redo` of a first save finds the head that the undo did not delete, or that a run
/// made again: it stays as it is, with its promotion, and `redo` says so.
#[test]
fn redo_of_a_first_save_leaves_a_head_with_newer_saves() {
    for is_gone_between in [false, true] {
        let store = store("auto-first-kept");
        let mut saves = Saves(&store, 0);
        let first = saves.hand("one");
        saves.run("two");
        if is_gone_between {
            closed(&store);
        }
        undone(&store);
        let newest = saves.run("three");
        let publisher = store.publisher();
        HeadStore::new(&publisher).set_promoted(HEAD, true).unwrap();
        assert_eq!(kept(&redone(&store)), Some(Some(first)));
        assert_eq!(store.tip(), Some(newest));
        let reader = checkpoint_history::StoreReader::new(&store.root);
        let head = reader.heads.read(HEAD).unwrap();
        let promoted = head.as_object().unwrap().get("promoted").cloned();
        assert_eq!(promoted, Some(JsonValue::Bool(true)));
    }
}

/// It was the current head then: the pointer stays where it is.
#[test]
fn undo_goes_on_past_a_save_on_a_current_head_that_is_gone() {
    let store = store("auto-gone-current");
    let publisher = store.publisher();
    let heads = HeadStore::new(&publisher);
    let mut saves = Saves(&store, 0);
    let first = saves.hand("one");
    heads.set_current(HEAD).unwrap();
    let second = saves.hand("two");
    heads.set_current("main").unwrap();
    closed(&store);
    stays_gone(&store, &undone(&store), Some(&first));
    stays_gone(&store, &undone(&store), None);
    stays_gone(&store, &redone(&store), Some(&first));
    stays_gone(&store, &redone(&store), Some(&second));
    assert_eq!(heads.current().unwrap().as_deref(), Some("main"));
}

/// An older ckpt moves the head back all the same, and no row has the save of the
/// run: `gc` keeps it for the head that it was on.
#[test]
fn gc_keeps_what_an_older_undo_moved_a_workspaces_head_off() {
    let store = store("auto-older");
    let mut saves = Saves(&store, 0);
    let first = saves.hand("one");
    let newest = saves.run("two");
    let publisher = store.publisher();
    let options = crate::MoveOptions { reason: "undo" };
    let heads = HeadStore::new(&publisher);
    heads.move_head(HEAD, &first, &options).unwrap();
    let is_root = || {
        let reader = checkpoint_history::StoreReader::new(&store.root);
        let found = reader.roots(FIXED_MS as f64).unwrap();
        let checkpoint_history::WalkOutcome::Complete(found) = found else {
            panic!("{found:?}");
        };
        found.roots.iter().any(|root| root.checkpoint_id == newest)
    };
    assert!(is_root());
    // One that is gone already is no reason to refuse.
    let record = store.root.join("records").join(&newest[..2]);
    std::fs::remove_dir_all(record).unwrap();
    assert!(!is_root());
}
