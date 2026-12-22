//! `init`, `save` and `ws new` keep the store out of Git's reach, and say what
//! they did about it, or what is left to do (HAZARDS H204).

use std::path::Path;

use checkpoint_format::{shell_quote, JsonObject, JsonValue};
use checkpoint_reconcile::restore_command::fenced;
use checkpoint_workspace::registry::{exclude_store, StoreExclusion};

/// Have Git ignore the store at `store`. Adds to a verb's answer only when
/// there is something to say: a line that was added, once, and what is wrong,
/// each time. The verb's own work is done, and nothing here can fail it.
///
/// ```text
/// "store_exclude": {
///   "added": "/.checkpoints" | null,   // the line put into info/exclude
///   "tracked": true | false,           // Git tracks the store
///   "untrack_command": "git ..." | null,
///   "error": "<why the store is not known to be ignored>" | null
/// }
/// ```
pub(crate) fn keep_from_git(store: &Path, doc: &mut JsonValue, lines: &mut Vec<String>) {
    let done = exclude_store(store);
    if done == StoreExclusion::default() {
        return;
    }
    let untrack = done.tracked.then(|| untrack_command(store));
    if let Some(line) = &done.added {
        lines.push(format!(
            "added {line} to the repository's info/exclude, so that Git leaves the store alone"
        ));
    }
    if let Some(command) = &untrack {
        lines.push(format!(
            "warning: Git tracks files of the store, so commits carry what ckpt saved, secrets \
             included. Run {} and commit; the store stays on disk",
            fenced(command)
        ));
    }
    if let Some(why) = &done.failed {
        lines.push(format!(
            "warning: Git may not ignore the store, and then `git clean -fd` deletes it and \
             `git add -A` stages it: {why}"
        ));
    }
    let text = |value: Option<String>| value.map_or(JsonValue::Null, JsonValue::from);
    if let JsonValue::Object(doc) = doc {
        doc.set(
            "store_exclude",
            JsonValue::Object(JsonObject::from([
                ("added", text(done.added)),
                ("tracked", JsonValue::Bool(done.tracked)),
                ("untrack_command", text(untrack)),
                ("error", text(done.failed)),
            ])),
        );
    }
}

/// What takes the store out of the index and leaves it on disk. `-f`: a file
/// that was staged and has changed since stops `git rm --cached` without it.
fn untrack_command(store: &Path) -> String {
    let dir = store.parent().unwrap_or(store);
    let name = store.file_name().unwrap_or_default().to_string_lossy();
    format!(
        "git -C {} --literal-pathspecs rm -r -f -q --cached -- {}",
        shell_quote(&dir.to_string_lossy()),
        shell_quote(&name)
    )
}
