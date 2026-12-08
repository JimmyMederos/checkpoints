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

#[test]
fn the_node_order_is_total_across_mixed_ts_types() {
    use super::model::{compare_nodes, Node};
    use std::cmp::Ordering;
    let stamps = [
        JsonValue::from("2026-01-02"),
        JsonValue::from("2026-01-01"),
        JsonValue::Int(5),
        JsonValue::Int(7),
        JsonValue::Bool(true),
        JsonValue::Array(Vec::new()),
        // Equal in value to Int(7) but another type: ranked, never "equal".
        JsonValue::ApiNumber(checkpoint_format::ApiNumber::finite(7.0).unwrap()),
        JsonValue::Null,
        JsonValue::from(""),
    ];
    let nodes: Vec<Node> = stamps
        .iter()
        .enumerate()
        .map(|(i, ts)| {
            let mut node = Node::pruned_placeholder(JsonValue::from(format!("{i:064x}").as_str()));
            node.ts = ts.clone();
            node
        })
        .collect();
    for a in &nodes {
        assert_eq!(compare_nodes(a, a), Ordering::Equal);
        for b in &nodes {
            assert_eq!(
                compare_nodes(a, b),
                compare_nodes(b, a).reverse(),
                "{:?} vs {:?}",
                a.ts,
                b.ts
            );
            for c in &nodes {
                if compare_nodes(a, b) == Ordering::Less && compare_nodes(b, c) == Ordering::Less {
                    assert_eq!(
                        compare_nodes(a, c),
                        Ordering::Less,
                        "{:?} {:?} {:?}",
                        a.ts,
                        b.ts,
                        c.ts
                    );
                }
            }
        }
    }
    let mut sorted: Vec<&Node> = nodes.iter().collect();
    sorted.sort_by(|a, b| compare_nodes(a, b));
    let order: Vec<&JsonValue> = sorted.iter().map(|n| &n.ts).collect();
    assert_eq!(order[..4], [&stamps[3], &stamps[2], &stamps[0], &stamps[1]]);
}
