//! The texts of the verbs that travel between heads.

pub(super) const UNDO_ABOUT: &str = "\
Reverses the last command that created, moved or deleted a head (one step:
a safety net, not history navigation). Undoing twice in a row refuses and
shows `ckpt journal` so you choose deliberately; --escalate undoes anyway.
A command the journal marks (not reversible) cannot be undone.

FILES ARE NOT CHANGED: undo moves heads only. After the undo of a `load` the
directory still holds what the load wrote. undo prints the `ckpt restore-files`
command for the copy that load made of the files first, or says why there is
none. The command shows its plan, and acts with --yes added; it does not move
the current head.";

pub(super) const REDO_ABOUT: &str = "\
Re-applies the entry the last `ckpt undo` reversed. Like undo, it moves
heads only and changes no files.";
