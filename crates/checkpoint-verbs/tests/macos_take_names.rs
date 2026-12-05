//! Native APFS selector and store-backed rescue checks.
#![cfg(target_os = "macos")]

mod common;

use std::fs;
use std::path::Path;

use checkpoint_cas::BlobReader;
use checkpoint_format::{sha256_hex, RecordId};
use checkpoint_history::lanes::{read_manifest, LaneRegistryReader, FILES_LANE};
use checkpoint_history::records::RecordStoreReader;
use checkpoint_reconcile::announce::DEFAULT_DELETE_THRESHOLDS;
use checkpoint_verbs::take::{take_files, TakeOutcome};
use common::{
    capture_files, head_checkpoint_id, name_head, open_store, read_head, set_current, write_file,
    StoreFixture, TempDir,
};

fn take(
    store: &StoreFixture,
    root: &Path,
    selector: &str,
    dry_run: bool,
) -> Result<TakeOutcome, checkpoint_format::CheckpointError> {
    take_files(
        &store.publisher,
        "main",
        Some(root),
        &[selector],
        !dry_run,
        true,
        false,
        dry_run,
        DEFAULT_DELETE_THRESHOLDS,
    )
}

#[test]
fn the_store_rescue_captures_listed_paths_even_when_ignored() {
    let base = TempDir::new("mac-alias-rescue");
    let store = open_store(&base.0);
    let root = base.0.join("target");

    write_file(&root.join("probe"), b"case probe");
    let folds = root.join("PROBE").is_file();
    fs::remove_file(root.join("probe")).unwrap();
    let (saved, live) = if folds {
        ("src", "SRC")
    } else {
        ("Café", "Cafe\u{301}")
    };
    let entry = format!("{saved}/a");
    let live_entry = format!("{live}/a");
    write_file(&root.join(&entry), b"from checkpoint");
    write_file(
        &root.join(".ckptignore"),
        format!("/{live}/*\n/{live}\n").as_bytes(),
    );
    write_file(&root.join("another-file"), b"another rescue entry");
    let record = capture_files(&store, &root);
    name_head(&store, "main", &record);
    set_current(&store, "main");

    fs::rename(root.join(saved), root.join("temporary")).unwrap();
    fs::rename(root.join("temporary"), root.join(live)).unwrap();
    assert!(fs::read_dir(&root)
        .unwrap()
        .any(|item| item.unwrap().file_name() == live));
    write_file(&root.join(&live_entry), b"old working bytes");
    write_file(
        &root.join(live).join("ignored-sibling"),
        b"leave out of rescue",
    );
    let preview = take(&store, &root, &entry, true).unwrap();
    assert_eq!(preview.taking, [entry.as_str()]);

    let outcome = take(&store, &root, &entry, false).unwrap();
    assert_eq!(
        fs::read(root.join(&live_entry)).unwrap(),
        b"from checkpoint"
    );
    let head = read_head(&store, &outcome.rescue_head.unwrap());
    let id = RecordId::new(&head_checkpoint_id(&head)).unwrap();
    let record = RecordStoreReader::new(&store.publisher.paths().records_dir)
        .read(&id)
        .unwrap();
    let blobs = BlobReader::new(store.publisher.paths());
    let payload = read_manifest(
        &blobs,
        &LaneRegistryReader::engine_lanes(),
        &record,
        FILES_LANE,
    )
    .unwrap();
    let manifest = checkpoint_reconcile::TreeManifest::from_payload(&payload).unwrap();
    let entries = manifest.entries();
    assert!(entries.iter().any(|entry| match entry {
        checkpoint_reconcile::ManifestEntry::File { path, hash, .. } => {
            path == &live_entry
                && hash.as_deref() == Some(sha256_hex(b"old working bytes").as_str())
        }
        _ => false,
    }));
    assert!(manifest.contains("another-file"));
    assert!(!manifest.contains(&format!("{live}/ignored-sibling")));
    assert_eq!(
        manifest.ignore_patterns(),
        [format!("/{live}/*"), format!("/{live}")]
    );
}

#[test]
fn absolute_selectors_accept_only_a_prefix_that_opens_the_held_root() {
    let base = TempDir::new("mac-absolute-selector");
    let store = open_store(&base.0);
    let root = base.0.join("Café");
    write_file(&root.join("selected"), b"from checkpoint");
    let record = capture_files(&store, &root);
    name_head(&store, "main", &record);
    set_current(&store, "main");
    fs::remove_file(root.join("selected")).unwrap();

    let canonical_alias = base.0.join("Cafe\u{301}/selected");
    let preview = take(&store, &root, canonical_alias.to_str().unwrap(), true).unwrap();
    assert_eq!(preview.taking, ["selected"]);

    let upper = base.0.join("CAFÉ");
    let selector = upper.join("selected");
    if upper.is_dir() {
        let preview = take(&store, &root, selector.to_str().unwrap(), true).unwrap();
        assert_eq!(preview.taking, ["selected"]);
    } else {
        fs::create_dir(&upper).unwrap();
        let refused = take(&store, &root, selector.to_str().unwrap(), true).unwrap_err();
        assert_eq!(refused.code, "take/path-outside-root");
    }
    assert!(!root.join("selected").exists());
    assert!(common::rescue_heads(&store, "take").is_empty());
}
