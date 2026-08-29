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
