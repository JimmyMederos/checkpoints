use std::io::Write;

use super::{adopt, fs, Sandbox};
use crate::registry::git_exclude::BEFORE_APPEND;

#[test]
fn git_exclude_keeps_an_append_from_another_writer() {
    let sb = Sandbox::new("git-exclude-concurrent");
    let tree = sb.tree("tree");
    crate::git::run(&tree, &["init", "--quiet", "--template="])
        .unwrap_or_else(|err| panic!("{}", err.reason()));
    let path = tree.join(".git/info/exclude");
    fs::create_dir(path.parent().unwrap()).unwrap();
    fs::write(&path, b"existing rule\n").unwrap();

    let concurrent_path = path.clone();
    BEFORE_APPEND.with(|hook| {
        hook.set(Some(Box::new(move || {
            fs::OpenOptions::new()
                .append(true)
                .open(concurrent_path)
                .unwrap()
                .write_all(b"concurrent rule\n")
                .unwrap();
        })));
    });

    assert_eq!(adopt(&sb.registry(), &tree).git_excluded, Some(true));
    assert_eq!(
        fs::read(&path).unwrap(),
        b"existing rule\nconcurrent rule\n.checkpoint-workspace\n"
    );
}
