use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::Path;

use checkpoint_format::{ContentHash, JsonObject, JsonValue, RecordId};
use checkpoint_restore::announce::{CapturedPaths, ManifestEntry, DEFAULT_DELETE_THRESHOLDS};
use checkpoint_restore::execute::{confirm_plan, execute_restore, ExecuteArgs, RestorePlan};
use checkpoint_restore::rescue::{RescueRef, RescueSink};
use checkpoint_restore::LiveTreeAuthority;

use super::common::{
    capture_files, current_name, epoch_ms, name_head, open_store, read_head, rescue_heads,
    seed_tree, set_current, write_file, FileRow, StoreFixture, TempDir,
};
use super::support::{args, authority, files_payload, put_blob, sha, FakeRescue, THRESHOLDS};

// ---------------------------------------------------------------------------
// ENGINE BOUNDARY: THE ROOT IS NEVER INVENTED (Wave-4 correction). Neither
// composition verb falls back to the process cwd when a root is omitted —
// both refuse with their own typed code. A silent cwd fallback would make
// "where am I?" decide which tree gets destroyed.
//
// FUTURE CLI WIRING (documented, not yet executable): when the Gate-5 CLI
// binary exists, its arg-wiring test belongs HERE too — `checkpoint load
// <name>` with no --root must surface THIS refusal to the user rather than
// defaulting to cwd. The library law below pins everything the CLI can
// inherit; only the argv->Option<&Path> plumbing remains.
#[test]
fn engine_boundary_omitted_root_refuses() {
    // load: a real store whose head carries a files lane; root=None.
    let base = TempDir::new("noroot-load");
    let project = base.0.join("project");
    seed_tree(&project, &[FileRow::File("a.txt", b"alpha")]);
    let store = open_store(&base.0);
    let record = capture_files(&store, &project);
    name_head(&store, "main", &record);
    set_current(&store, "main");

    let err = checkpoint_verbs::load::load_save_file(
        &store.publisher,
        epoch_ms,
        "main",
        None, // <- NO root: never invented from cwd
        None,
        true,  // yes
        true,  // confirm_unusual
        false, // accept_different_root
        false, // dry_run
        THRESHOLDS,
    )
    .unwrap_err();
    assert_eq!(err.code, "load/no-root", "got {}", err.message);

    // take: same law, its own vocabulary.
    let err = checkpoint_verbs::take::take_files(
        &store.publisher,
        "main",
        None, // <- NO root
        &["a.txt"],
        true,  // yes
        true,  // confirm_unusual
        false, // accept_different_root
        false, // dry_run
        THRESHOLDS,
    )
    .unwrap_err();
    assert_eq!(err.code, "take/no-root", "got {}", err.message);
}
