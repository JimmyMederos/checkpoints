use std::path::Path;

use checkpoint_cas::BlobReader;
use checkpoint_format::{layout, CheckpointError};
use checkpoint_fs::PlatformRootedDir;

#[test]
fn retained_blob_authority_constructor_is_frozen() {
    fn open(root: &Path, authority: &PlatformRootedDir) -> Result<BlobReader, CheckpointError> {
        BlobReader::from_authority(&layout(root), authority)
    }
    let _: fn(&Path, &PlatformRootedDir) -> Result<BlobReader, CheckpointError> = open;
}

#[test]
fn retained_blob_authority_rejects_a_mismatched_layout_root() {
    let base = checkpoint_testdir::TestDir::adopt(
        std::env::temp_dir().join(format!("cas-authority-contract-{}", std::process::id())),
    );
    let one = base.join("one");
    let two = base.join("two");
    std::fs::create_dir_all(&one).unwrap();
    std::fs::create_dir_all(&two).unwrap();
    let authority = PlatformRootedDir::open(&one).unwrap();
    let error = BlobReader::from_authority(&layout(&two), &authority).unwrap_err();
    assert_eq!(error.code, "fs/root-identity-changed");
}
