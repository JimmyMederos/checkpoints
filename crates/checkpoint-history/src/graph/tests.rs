#![cfg(test)]

use checkpoint_format::JsonValue;

use crate::records::RecordStoreReader;

use super::divergence;

#[test]
fn identical_ids_diverge_by_zero() {
    // The a===b fast path never touches the store.
    let dir = std::env::temp_dir().join(format!(
        "ckpt-graph-test-{}-{}",
        std::process::id(),
        "identical"
    ));
    let records = RecordStoreReader::new(&dir);
    let id = "a".repeat(64);
    let d = divergence(&records, &id, &id, None).unwrap();
    assert_eq!(d.base, Some(JsonValue::from(id.as_str())));
    assert_eq!((d.ahead, d.behind, d.complete), (0, 0, true));
}
