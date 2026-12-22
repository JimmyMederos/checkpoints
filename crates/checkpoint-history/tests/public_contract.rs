//! Executable graph API, data-shape, and protocol-code snapshot.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use checkpoint_format::records::CheckpointRecord;
use checkpoint_format::JsonValue;
use checkpoint_history::error::Error;
use checkpoint_history::graph::{
    divergence, find_fork_point, read_graph, Divergence, ForkRelationship, GraphDetail, NodeState,
    Rung, CORRECTION_LIMIT, DEFAULT_GRAPH_BUDGET_BYTES, DIVERGENCE_LIMIT, FORK_WALK_LIMIT,
    GRAPH_READ_CONCURRENCY,
};
use checkpoint_history::heads::HeadStoreReader;
use checkpoint_history::records::RecordStoreReader;
use checkpoint_history::StoreReader;

#[test]
fn capture_provenance_owner_paths_compile() {
    let _: fn(&StoreReader, &CheckpointRecord) -> Result<JsonValue, Error> =
        checkpoint_history::capture_provenance;
}

#[test]
fn retained_store_authority_constructor_is_frozen() {
    fn open(
        root: &Path,
        authority: &checkpoint_fs::PlatformRootedDir,
    ) -> Result<StoreReader, checkpoint_format::CheckpointError> {
        StoreReader::from_authority(root, authority)
    }
    let _: fn(
        &Path,
        &checkpoint_fs::PlatformRootedDir,
    ) -> Result<StoreReader, checkpoint_format::CheckpointError> = open;
}

#[test]
fn retained_store_authority_rejects_a_mismatched_logical_root() {
    let base = checkpoint_testdir::TestDir::adopt(
        std::env::temp_dir().join(format!("history-authority-contract-{}", std::process::id())),
    );
    let one = base.join("one");
    let two = base.join("two");
    fs::create_dir_all(&one).unwrap();
    fs::create_dir_all(&two).unwrap();
    let authority = checkpoint_fs::PlatformRootedDir::open(&one).unwrap();
    let error = match StoreReader::from_authority(&two, &authority) {
        Ok(_) => panic!("mismatched authority must refuse"),
        Err(error) => error,
    };
    assert_eq!(error.code, "fs/root-identity-changed");
}

#[test]
fn head_storage_owner_paths_compile() {
    let _: fn(&StoreReader) -> Result<Vec<checkpoint_history::HeadStorage>, Error> =
        checkpoint_history::head_storage;
}

#[test]
fn frozen_graph_surface_signatures_and_shapes_compile() {
    let _: fn(&RecordStoreReader, &HeadStoreReader, f64, &str, u64) -> Result<JsonValue, Error> =
        read_graph;
    let _: fn(&RecordStoreReader, &str, &str, Option<u64>) -> Result<JsonValue, Error> =
        find_fork_point;
    let _: fn(&RecordStoreReader, &str, &str, Option<usize>) -> Result<Divergence, Error> =
        divergence;
    let _: fn(&str) -> Result<GraphDetail, Error> = GraphDetail::parse;

    assert_eq!(GraphDetail::ALL, [GraphDetail::Full, GraphDetail::Lines]);
    assert_eq!(GraphDetail::Full.as_str(), "full");
    assert_eq!(GraphDetail::Lines.as_str(), "lines");
    assert_eq!(NodeState::Present.as_str(), "present");
    assert_eq!(NodeState::Pruned.as_str(), "pruned");
    assert_eq!(Rung::Full.as_str(), "full");
    assert_eq!(Rung::Trimmed.as_str(), "trimmed");
    assert_eq!(Rung::Lines.as_str(), "lines");
    assert_eq!(ForkRelationship::Same.as_str(), "same");
    assert_eq!(ForkRelationship::Ancestor.as_str(), "ancestor");
    assert_eq!(ForkRelationship::Descendant.as_str(), "descendant");
    assert_eq!(ForkRelationship::Parted.as_str(), "parted");
    assert_eq!(ForkRelationship::Unrelated.as_str(), "unrelated");
    assert_eq!(ForkRelationship::CannotTell.as_str(), "cannot-tell");

    let divergence = Divergence {
        base: None,
        ahead: 0,
        behind: 0,
        complete: true,
    };
    let _: Option<JsonValue> = divergence.base;
    let _: usize = divergence.ahead;
    let _: usize = divergence.behind;
    let _: bool = divergence.complete;

    assert_eq!(DEFAULT_GRAPH_BUDGET_BYTES, 64 * 1024);
    assert_eq!(GRAPH_READ_CONCURRENCY, 32);
    assert_eq!(FORK_WALK_LIMIT, 50_000);
    assert_eq!(DIVERGENCE_LIMIT, 1_000);
    assert_eq!(CORRECTION_LIMIT, 8);

    #[allow(unused_imports)]
    use checkpoint_history::{
        divergence as root_divergence, find_fork_point as root_find_fork_point,
        read_graph as root_read_graph, Divergence as RootDivergence,
        ForkRelationship as RootForkRelationship, GraphDetail as RootGraphDetail,
        NodeState as RootNodeState, Rung as RootRung,
    };
}

#[test]
fn history_protocol_code_vocabulary_is_exact() {
    let mut files = Vec::new();
    rust_files(&source_root(), &mut files);
    let mut found = BTreeSet::new();
    for file in files {
        let source = fs::read_to_string(file).expect("read source");
        for quoted in source.split('"').skip(1).step_by(2) {
            if protocol_code_shape(quoted) {
                found.insert(quoted.to_string());
            }
        }
    }
    let expected: BTreeSet<String> = [
        "cas/missing-object",
        "cas/object-unreadable",
        "env/bad-manifest",
        "env/bad-scope",
        "env/capture-reused",
        "env/capture-shared-ambiguous-order",
        "env/capture-unreadable",
        "env/evidence-pruned",
        "env/unsupported-codec-version",
        "files/bad-manifest",
        "files/bad-scope",
        "files/empty-scope",
        "files/no-ignore-set",
        "files/scope-escapes-root",
        "fs/budget-exceeded",
        "fs/budget-override-invalid",
        "gc/incomplete-mark",
        "gc/no-horizon-clock",
        "graph/bad-budget",
        "graph/bad-detail",
        "graph/bad-fork-input",
        "graph/fork-walk-limit",
        "graph/no-clock",
        "head/bad-shape",
        "head/missing",
        "head/name-alias",
        "history/no-clock",
        "journal/torn-interior",
        "json/invalid-utf8",
        "json/too-deep",
        "lane/absent",
        "lane/bad-manifest",
        "lane/bad-manifest-codec-version",
        "lane/bad-record-codec-version",
        "lane/codec-too-new",
        "lane/manifest-codec-mismatch",
        "lane/manifest-lane-mismatch",
        "lane/report-only",
        "lane/unknown",
        "lane/unknown-preserved",
        "record/ambiguous-reference",
        "record/bad-id",
        "record/bad-reference",
        "record/misfiled",
        "record/missing",
        "record/unknown-schema-major",
        "state/bad-manifest",
        "store/empty",
        "undo/irreversible",
    ]
    .into_iter()
    .map(str::to_string)
    .collect();
    assert_eq!(found, expected);
}

#[test]
fn graph_cleanup_modules_are_exactly_private() {
    let source = fs::read_to_string(source_root().join("graph.rs")).expect("read graph owner");
    for module in ["budget", "divergence", "fork", "model", "read"] {
        assert!(
            source
                .lines()
                .any(|line| line.trim() == format!("mod {module};")),
            "graph.rs must privately own {module}"
        );
        assert!(
            !source
                .lines()
                .any(|line| line.trim() == format!("pub mod {module};")),
            "graph.rs must not publish {module}"
        );
    }
}

fn protocol_code_shape(value: &str) -> bool {
    let Some((family, code)) = value.split_once('/') else {
        return false;
    };
    matches!(
        family,
        "cas"
            | "env"
            | "files"
            | "fs"
            | "gc"
            | "graph"
            | "head"
            | "history"
            | "journal"
            | "json"
            | "lane"
            | "record"
            | "state"
            | "store"
            | "undo"
    ) && !code.is_empty()
        && code
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

fn source_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("src")
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).expect("read source") {
        let path = entry.expect("entry").path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.file_name().is_some_and(|name| name != "tests.rs")
            && path.extension().is_some_and(|extension| extension == "rs")
        {
            out.push(path);
        }
    }
}
