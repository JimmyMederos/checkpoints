use std::path::Path;

use checkpoint_format::{JsonValue, RecordId};

use checkpoint_reconcile::announce::DEFAULT_DELETE_THRESHOLDS;
use checkpoint_reconcile::execute::ExecuteArgs;
use checkpoint_reconcile::LiveTreeAuthority;
use checkpoint_reconcile::{RescueRef, RescueSink};

use super::common::StoreFixture;

pub(super) const THRESHOLDS: checkpoint_reconcile::announce::DeleteThresholds =
    DEFAULT_DELETE_THRESHOLDS;

pub(super) fn authority(root: &Path) -> LiveTreeAuthority {
    let rooted = checkpoint_fs::PlatformRootedDir::open(root).unwrap();
    LiveTreeAuthority::from_rooted(rooted, root).unwrap()
}

pub(super) fn sha(bytes: &[u8]) -> String {
    use sha2::Digest;
    let mut h = sha2::Sha256::new();
    sha2::Digest::update(&mut h, bytes);
    format!("{:x}", sha2::Digest::finalize(h))
}

pub(super) struct FakeRescue;
impl RescueSink for FakeRescue {
    fn capture(&self, root: &Path) -> Result<RescueRef, checkpoint_format::CheckpointError> {
        Ok(RescueRef {
            ref_: "g4-conf-rescue@cafe".to_string(),
            head: Some("g4-conf-rescue".to_string()),
            id: None,
            digests: Some(checkpoint_reconcile::RescueDigests::scan(root)?),
        })
    }
}

pub(super) fn args(control: &Path) -> ExecuteArgs<'static> {
    ExecuteArgs {
        control_dir: control.to_path_buf(),
        control: None,
        dry_run: false,
    }
}

/// Store CAS blob by layout shape (objects/<hh>/<hash>) — read back through
/// the REAL BlobReader the executor consumes.
#[cfg_attr(windows, allow(dead_code))] // its one caller is not built on Windows
pub(super) fn put_blob(store: &Path, bytes: &[u8]) -> String {
    let hash = sha(bytes);
    let shard = checkpoint_format::layout(store)
        .objects_dir
        .join(&hash[..2]);
    std::fs::create_dir_all(&shard).unwrap();
    std::fs::write(shard.join(&hash), bytes).unwrap();
    hash
}

/// A saved record's FILES-lane payload, read back through the store's own
/// read model (same doors `checkpoint_verbs::plan` reads through).
pub(super) fn files_payload(fixture: &StoreFixture, record_id: &str) -> JsonValue {
    use checkpoint_history::lanes::{read_manifest, LaneRegistryReader, FILES_LANE};
    let reader = checkpoint_history::store::StoreReader::new(&fixture.store_root);
    let resolved = reader.resolve(Some(record_id)).unwrap();
    let id = RecordId::new(&resolved.id).unwrap();
    let record = reader.records.read(&id).unwrap();
    read_manifest(
        &reader.blobs,
        &LaneRegistryReader::engine_lanes(),
        &record,
        FILES_LANE,
    )
    .unwrap()
}
