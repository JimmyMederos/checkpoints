use super::*;

fn meta(device: Option<u64>, inode: Option<u128>) -> EntryMeta {
    EntryMeta {
        kind: EntryKind::File,
        len: 0,
        mode: None,
        special: None,
        facts: Some(StatFacts {
            mtime_ns: 0,
            ctime_ns: None,
            birth_ns: None,
            inode,
            device,
            st_mode: None,
        }),
    }
}

/// A placeholder identity (inode 0 on a FUSE or network volume, an
/// all-zero FILE_ID_INFO) would make every entry look like every other:
/// it is "not proven", never an identity.
#[test]
fn an_all_zero_identity_is_not_proven() {
    assert_eq!(meta(Some(7), Some(0)).proven_entry_id(), None);
    assert_eq!(meta(None, Some(9)).proven_entry_id(), None);
    assert_eq!(meta(Some(7), None).proven_entry_id(), None);
    let proven = meta(Some(7), Some(9)).proven_entry_id().unwrap();
    assert_eq!(meta(Some(7), Some(9)).proven_entry_id(), Some(proven));
    assert_ne!(meta(Some(8), Some(9)).proven_entry_id(), Some(proven));
    let zero = FileId(PublicationIdentity {
        volume: 7,
        file_id: [0; 16],
    });
    assert_eq!(
        proven_entry_id(zero).unwrap_err().kind(),
        io::ErrorKind::Unsupported
    );
    assert_eq!(proven_entry_id(proven).unwrap(), proven);
}
