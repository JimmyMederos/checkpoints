use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use checkpoint_fs::budget::BudgetPolicy;
use checkpoint_recover::recover::recover;

use super::common::{self, put_blob, put_manifest, put_record, record_json, TempDir};
use super::support::ID;

// ---------------------------------------------------------------------------
// The mode is fchmod'd onto the STAGING
// inode BEFORE the publish rename (`durable_write_with_mode`), so the
// write→chmod window — in which a hardlink swap onto the published name
// lands the chmod on a STORE BLOB's inode — does not exist. The drill ports
// the reviewer's attack shape (a 0o444 store blob hardlinked and swept onto
// every mode-carrying entry name across recoveries; they observed
// 0o444→0o640 across 3000 windows pre-fix): the blob's mode AND bytes must
// never change, and every published entry carries its manifest mode.
// ---------------------------------------------------------------------------

#[test]
fn hardlink_swap_onto_published_names_never_rechmods_a_store_blob() {
    const ENTRY_COUNT: u64 = 50;
    const RECOVERIES: u64 = 60;
    let dir = TempDir::new("a-f1-hardlink-swap");
    let store = dir.path().join(".checkpoints");
    let blob_bytes = b"blob bytes the store owns\n";
    let blob = put_blob(&store, blob_bytes);
    let blob_path = store.join("objects").join(&blob[..2]).join(&blob);
    // Read-only store blob: any chmod that lands on its INODE is visible
    // from the store side, whichever name the mode arrived through.
    std::fs::set_permissions(&blob_path, std::fs::Permissions::from_mode(0o444)).unwrap();
    let entries = (0..ENTRY_COUNT)
        .map(|index| {
            format!(
                "{{\"path\":\"sweep/f{index:02}.txt\",\"kind\":\"file\",\"size\":{},\"hash\":\"{blob}\",\"mode\":416}}",
                blob_bytes.len()
            )
        })
        .collect::<Vec<_>>()
        .join(",");
    let manifest = put_manifest(&store, &format!("[{entries}]"));
    put_record(&store, ID, &record_json(&manifest));
    let store_tree = common::tree_snapshot(&store);

    let out = dir.path().join("rebuilt");
    let sweep = out.join("sweep");

    let policy = BudgetPolicy::new();

    // The attacker: continuously swap each published entry name onto a
    // HARDLINK of the store blob (link a staging alias, rename over the
    // entry name — atomic). Any post-rename chmod of the entry name then
    // fchmod's the blob's inode; a pre-publish fchmod cannot be reached
    // because the staging name is random and O_EXCL.
    let stop = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&stop);
    let swaps = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let swaps_c = Arc::clone(&swaps);
    let blob_c = blob_path.clone();
    let sweep_c = sweep.clone();
    let attacker = std::thread::spawn(move || {
        let alias = sweep_c.join(".swap-alias");
        let mut index = 0u64;
        while !flag.load(Ordering::Relaxed) {
            std::fs::remove_file(&alias).ok();
            if std::fs::hard_link(&blob_c, &alias).is_ok() {
                if std::fs::rename(
                    &alias,
                    sweep_c.join(format!("f{:02}.txt", index % ENTRY_COUNT)),
                )
                .is_ok()
                {
                    swaps_c.fetch_add(1, Ordering::Relaxed);
                }
            }
            index += 1;
            std::thread::yield_now();
        }
    });

    for iteration in 0..RECOVERIES {
        let outcome =
            recover(&store, ID, Some(&out), false, &policy, false).expect("recovery runs");
        assert!(
            outcome.exit_code == 0 || outcome.exit_code == 1,
            "exit {}",
            outcome.exit_code
        );
        // Retain each result, and free only its name for a new exclusive
        // recovery. The attacker can only target the current output path.
        std::fs::rename(&out, dir.path().join(format!("parked-{iteration}"))).unwrap();
    }
    stop.store(true, Ordering::Relaxed);
    attacker.join().expect("attacker thread");
    assert!(
        swaps.load(Ordering::Relaxed) > 0,
        "attacker never reached an output entry"
    );

    // Joined: the tree is quiescent for these assertions. The blob's inode
    // kept its 0o444 mode and its bytes across all 50 × 60 swap windows.
    assert_eq!(
        std::fs::metadata(&blob_path).unwrap().permissions().mode() & 0o7777,
        0o444,
        "a chmod landed on the store blob's inode"
    );
    assert_eq!(std::fs::read(&blob_path).unwrap(), blob_bytes);
    assert_eq!(
        common::tree_snapshot(&store),
        store_tree,
        "the source store was mutated"
    );
    // The honest outcome is intact too: one quiesced recovery (no live
    // attacker — the last swap could have landed after the final raced
    // recovery) republishes every entry with its manifest mode (0o640).
    let outcome = recover(&store, ID, Some(&out), false, &policy, false).expect("final recovery");
    assert_eq!(outcome.exit_code, 0, "{:?}", outcome.receipt);
    for index in 0..ENTRY_COUNT {
        let published = sweep.join(format!("f{index:02}.txt"));
        assert_eq!(std::fs::read(&published).unwrap(), blob_bytes);
        assert_eq!(
            std::fs::metadata(&published).unwrap().permissions().mode() & 0o7777,
            0o640,
            "{:?}",
            published
        );
    }
}
