use std::io::Write;

use super::{adopt, fs, Sandbox};
use crate::registry::{git_exclude::BEFORE_APPEND, MARKER_FILE};

#[test]
fn git_exclude_keeps_an_append_from_another_writer() {
    let sb = Sandbox::new("git-exclude-concurrent");
    for (name, newline) in [("lf", "\n"), ("crlf", "\r\n")] {
        let tree = sb.tree(name);
        crate::git::run(&tree, &["init", "--quiet", "--template="])
            .unwrap_or_else(|err| panic!("{}", err.reason()));
        let path = tree.join(".git/info/exclude");
        fs::create_dir(path.parent().unwrap()).unwrap();
        fs::write(&path, format!("existing-rule{newline}")).unwrap();

        let concurrent_path = path.clone();
        BEFORE_APPEND.with(|hook| {
            hook.set(Some(Box::new(move || {
                fs::OpenOptions::new()
                    .append(true)
                    .open(concurrent_path)
                    .unwrap()
                    .write_all(b"concurrent-rule")
                    .unwrap();
            })));
        });

        assert_eq!(adopt(&sb.registry(), &tree).git_excluded, Some(true));
        for ignored in ["concurrent-rule", MARKER_FILE] {
            crate::git::run(&tree, &["check-ignore", ignored])
                .unwrap_or_else(|err| panic!("{name}: {ignored}: {}", err.reason()));
        }
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            format!("existing-rule{newline}concurrent-rule{newline}{MARKER_FILE}{newline}")
        );
    }
}
