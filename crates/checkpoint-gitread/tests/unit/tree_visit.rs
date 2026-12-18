use super::*;

struct Fixture(std::path::PathBuf);
impl Fixture {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "gitread-tree-visit-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
    fn object(&self, data: &[u8]) -> Oid {
        let oid = crate::hash::hash_object("tree", data).unwrap();
        let hex = oid.to_hex();
        std::fs::create_dir_all(self.0.join(&hex[..2])).unwrap();
        let mut raw = format!("tree {}\0", data.len()).into_bytes();
        raw.extend(data);
        std::fs::write(
            self.0.join(&hex[..2]).join(&hex[2..]),
            miniz_oxide::deflate::compress_to_vec_zlib(&raw, 6),
        )
        .unwrap();
        oid
    }
    fn odb(&self) -> Odb {
        Odb::new(crate::fsio::Dir::open_root(&self.0).unwrap())
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        checkpoint_testdir::remove_tree(&self.0).unwrap();
    }
}
fn row(mode: &str, name: &str, oid: Oid) -> Vec<u8> {
    let mut bytes = format!("{mode} {name}\0").into_bytes();
    bytes.extend(oid.0);
    bytes
}

#[test]
fn borrowed_visitor_matches_flattened_paths_and_validates_after_last_leaf() {
    let fixture = Fixture::new();
    let child = fixture.object(&row("100644", "x", Oid([1; 20])));
    let empty = fixture.object(b"");
    let mut raw = row("100644", "a-b", Oid([2; 20]));
    raw.extend(row("40000", "a", child));
    raw.extend(row("160000", "z", Oid([3; 20])));
    raw.extend(row("40000", "zzempty", empty));
    let root = fixture.object(&raw);
    let odb = fixture.odb();
    let budget = Budget::new(&crate::Limits::default());
    let flattened = flatten_tree(&odb, &root, &budget, &mut |_, _| false).unwrap();
    let mut visited = Vec::new();
    walk_tree(
        &odb,
        &root,
        &budget,
        &mut |_, _| false,
        &mut |path, mode, oid| {
            visited.push(TreeFile {
                path: path.to_vec(),
                mode,
                oid,
            });
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(&**flattened, visited.as_slice());
    assert_eq!(
        visited
            .iter()
            .map(|e| e.path.as_slice())
            .collect::<Vec<_>>(),
        [b"a-b".as_slice(), b"a/x", b"z"]
    );

    // The final empty subtree produces no leaf to compare, but must be read.
    let hex = empty.to_hex();
    std::fs::remove_file(fixture.0.join(&hex[..2]).join(&hex[2..])).unwrap();
    let mut leaves = 0;
    let error = walk_tree(&odb, &root, &budget, &mut |_, _| false, &mut |_, _, _| {
        leaves += 1;
        Ok(())
    })
    .unwrap_err();
    assert_eq!(leaves, 3, "all preceding leaves must actually be visited");
    assert_eq!(error.reason, Reason::MissingObject);
    let mut omitted_calls = 0;
    let error = walk_tree(&odb, &root, &budget, &mut |_, _| true, &mut |_, _, _| {
        omitted_calls += 1;
        Ok(())
    })
    .unwrap_err();
    assert_eq!(omitted_calls, 0);
    assert_eq!(error.reason, Reason::MissingObject);
}

#[test]
fn malformed_tail_refuses_before_any_visitor_or_child_lookup() {
    let fixture = Fixture::new();
    let mut raw = row("100644", "a", Oid([1; 20]));
    // This child does not exist: eager parent validation must reject the later
    // malformed entry before trying to load this otherwise valid directory.
    raw.extend(row("40000", "b", Oid([2; 20])));
    raw.extend(b"100644 z\0short");
    let root = fixture.object(&raw);
    let odb = fixture.odb();
    for omit in [false, true] {
        let budget = Budget::new(&crate::Limits::default());
        let mut skipped = 0;
        let mut visited = 0;
        let error = walk_tree(
            &odb,
            &root,
            &budget,
            &mut |_, _| {
                skipped += 1;
                omit
            },
            &mut |_, _, _| {
                visited += 1;
                Ok(())
            },
        )
        .unwrap_err();
        assert_eq!(error.reason, Reason::CorruptObject);
        assert_eq!(error.detail, "tree: truncated entry");
        assert_eq!(visited, 0);
        assert_eq!(
            skipped, 0,
            "parent preflight precedes even the skip callback"
        );
    }
}

#[test]
fn cursor_walker_keeps_leaf_count_and_full_path_limits() {
    let fixture = Fixture::new();
    let mut raw = row("100644", "a", Oid([1; 20]));
    raw.extend(row("100644", "b", Oid([2; 20])));
    let root = fixture.object(&raw);
    let odb = fixture.odb();
    let budget = Budget::new(&crate::Limits {
        max_index_entries: 1,
        ..crate::Limits::default()
    });
    let mut visited = 0;
    let error = walk_tree(&odb, &root, &budget, &mut |_, _| false, &mut |_, _, _| {
        visited += 1;
        Ok(())
    })
    .unwrap_err();
    assert_eq!(
        visited, 1,
        "the count guard is reached after one valid leaf"
    );
    assert_eq!(error.reason, Reason::BudgetCount);

    let name = "n".repeat(MAX_PATH);
    let child = fixture.object(&row("100644", "x", Oid([3; 20])));
    let root = fixture.object(&row("40000", &name, child));
    let budget = Budget::new(&crate::Limits::default());
    let mut visited = 0;
    let error = walk_tree(&odb, &root, &budget, &mut |_, _| false, &mut |_, _, _| {
        visited += 1;
        Ok(())
    })
    .unwrap_err();
    assert_eq!(error.reason, Reason::UnsupportedPath);
    assert_eq!(error.detail, "a path longer than 64 KiB");
    assert_eq!(
        visited, 0,
        "the invalid full path never reaches the visitor"
    );
}

#[test]
fn repeated_empty_subtrees_spend_the_directory_budget() {
    let fixture = Fixture::new();
    let mut root = fixture.object(b"");
    // Thirteen objects represent 8,190 directory edges and no leaves.
    for _ in 0..12 {
        let mut raw = row("40000", "a", root);
        raw.extend(row("40000", "b", root));
        root = fixture.object(&raw);
    }
    let odb = fixture.odb();
    let budget = Budget::new(&crate::Limits {
        max_listed: 16,
        ..crate::Limits::default()
    });
    let mut directories = 0;
    let result = walk_tree(
        &odb,
        &root,
        &budget,
        &mut |path, _| {
            directories += usize::from(!path.is_empty());
            false
        },
        &mut |_, _, _| panic!("the fixture has no leaves"),
    );
    assert_eq!(result.unwrap_err().reason, Reason::BudgetCount);
    assert_eq!(directories, 16);

    let error = walk_tree(&odb, &root, &budget, &mut |_, _| true, &mut |_, _, _| {
        panic!("omitted subtrees emit no leaves")
    })
    .unwrap_err();
    assert_eq!(error.reason, Reason::BudgetCount);

    // Exact boundary: 2 subdirectories fit max_listed == 2 and refuse max_listed == 1.
    let empty = fixture.object(b"");
    let mut two_dirs = row("40000", "a", empty);
    two_dirs.extend(row("40000", "b", empty));
    let two_root = fixture.object(&two_dirs);
    let exact = Budget::new(&crate::Limits {
        max_listed: 2,
        ..crate::Limits::default()
    });
    walk_tree(
        &odb,
        &two_root,
        &exact,
        &mut |_, _| false,
        &mut |_, _, _| panic!("no leaves"),
    )
    .unwrap();
    let short = Budget::new(&crate::Limits {
        max_listed: 1,
        ..crate::Limits::default()
    });
    assert_eq!(
        walk_tree(
            &odb,
            &two_root,
            &short,
            &mut |_, _| false,
            &mut |_, _, _| { panic!("no leaves") }
        )
        .unwrap_err()
        .reason,
        Reason::BudgetCount
    );
}

#[test]
fn cursor_walker_accepts_the_depth_boundary_and_refuses_one_more() {
    let fixture = Fixture::new();
    let mut root = fixture.object(b"");
    for _ in 1..MAX_TREE_DEPTH {
        root = fixture.object(&row("40000", "d", root));
    }
    let odb = fixture.odb();
    let budget = Budget::new(&crate::Limits::default());
    let mut visits = 0;
    walk_tree(&odb, &root, &budget, &mut |_, _| false, &mut |_, _, _| {
        visits += 1;
        Ok(())
    })
    .unwrap();
    assert_eq!(
        visits, 0,
        "all entries are directories ending in an empty tree"
    );
    root = fixture.object(&row("40000", "d", root));
    let error = walk_tree(&odb, &root, &budget, &mut |_, _| false, &mut |_, _, _| {
        visits += 1;
        Ok(())
    })
    .unwrap_err();
    assert_eq!(error.reason, Reason::UnsupportedPath);
    assert_eq!(error.detail, "trees nested deeper than 1024");
    assert_eq!(visits, 0);
}
