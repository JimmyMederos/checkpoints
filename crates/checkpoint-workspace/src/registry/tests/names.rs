use std::path::Path;

use super::{adopt, Sandbox};
use crate::registry::{AdoptRequest, MARKER_FILE};

#[test]
fn names_are_derived_numbered_or_refused() {
    let sb = Sandbox::new("names");
    let a = sb.tree("one/repo");
    let b = sb.tree("two/repo");
    let c = sb.tree("three/repo");
    let reg = sb.registry();
    assert_eq!(adopt(&reg, &a).record.name, "repo");
    assert_eq!(adopt(&reg, &b).record.name, "repo-2");
    let named = |tree: &Path, name| {
        reg.adopt(AdoptRequest {
            tree,
            name: Some(name),
            project_id: None,
        })
    };
    assert_eq!(named(&c, "repo").unwrap_err().code, "ws/name-taken");
    // No command could name one that reads as a flag.
    for bad in ["a/b", "--foo", "-m", "--"] {
        assert_eq!(named(&c, bad).unwrap_err().code, "ws/bad-name", "{bad}");
    }
    for (folder, name) in [
        ("--foo", "foo"),
        ("-m", "m"),
        ("--", "workspace"),
        ("-x", "-x"),
    ] {
        assert_eq!(adopt(&reg, &sb.tree(folder)).record.name, name);
    }
    assert_eq!(named(&c, "mine").unwrap().record.name, "mine");
    // A refusal wrote nothing into the tree it refused.
    let d = sb.tree("four/repo");
    assert_eq!(named(&d, "mine").unwrap_err().code, "ws/name-taken");
    assert!(!d.join(MARKER_FILE).exists());
}

/// Windows PowerShell 5.1 does not pass a double quote on, so there no command
/// could name such a workspace.
#[test]
fn a_name_with_a_double_quote_is_refused_on_windows_only() {
    let sb = Sandbox::new("quoted");
    let tree = sb.tree("alpha");
    let answer = sb.registry().adopt(AdoptRequest {
        tree: &tree,
        name: Some("a\"b"),
        project_id: None,
    });
    match answer {
        Ok(done) => assert!(cfg!(not(windows)) && done.record.name == "a\"b"),
        Err(err) => assert!(cfg!(windows) && err.code == "ws/bad-name", "{err:?}"),
    }
}
