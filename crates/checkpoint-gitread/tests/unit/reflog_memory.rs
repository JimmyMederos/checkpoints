use super::*;
use crate::budget::Limits;

fn line(old: char, new: char, ident: &str, msg: &str) -> String {
    format!(
        "{} {} {ident}\t{msg}\n",
        old.to_string().repeat(40),
        new.to_string().repeat(40)
    )
}

#[test]
fn parses_git_lines() {
    let b = Budget::new(&Limits::default());
    let text = format!(
        "{}{}",
        line(
            '0',
            'a',
            "A U Thor <a@b.c> 1700000000 +0200",
            "commit (initial): x"
        ),
        line('a', 'b', "A U Thor <a@b.c> 1700000100 -0700", "")
    );
    let v = parse_reflog("HEAD", text.as_bytes(), &b).unwrap();
    assert_eq!(v.len(), 2);
    assert_eq!(v[0].time, 1_700_000_000);
    assert_eq!(v[0].message, "commit (initial): x");
    assert_eq!(v[1].tz, "-0700");
    assert_eq!(v[1].message, "");
}

#[test]
fn retained_lines_admit_exact_payload_and_release_after_last_cross_thread_alias() {
    fn send_sync<T: Send + Sync>() {}
    send_sync::<Retained<Vec<ReflogEntry>>>();
    let text = line('0', 'a', "A <a@b> 1 +0000", "message");
    let cost =
        (4 * std::mem::size_of::<ReflogEntry>() + "A <a@b>".len() + 5 + "message".len()) as u64;
    let small = Budget::new(&Limits {
        memory: cost - 1,
        ..Limits::default()
    });
    assert_eq!(
        parse_reflog("HEAD", text.as_bytes(), &small)
            .unwrap_err()
            .reason,
        Reason::BudgetMemory
    );
    assert_eq!(
        small.live(),
        0,
        "failed output must release every partial admission"
    );
    let call = Budget::new(&Limits {
        memory: 2 * cost,
        ..Limits::default()
    });
    let observer = Budget::with_account(&call.limits, call.account());
    let first = parse_reflog("HEAD", text.as_bytes(), &call).unwrap();
    let alias = first.clone();
    let second = parse_reflog("HEAD", text.as_bytes(), &call).unwrap();
    assert_eq!(observer.live(), 2 * cost);
    assert_eq!(
        parse_reflog("HEAD", text.as_bytes(), &call)
            .unwrap_err()
            .reason,
        Reason::BudgetMemory
    );
    assert_eq!(
        observer.live(),
        2 * cost,
        "a refused third answer cannot detach earlier charges"
    );
    drop(second);
    let replacement = parse_reflog("HEAD", text.as_bytes(), &call).unwrap();
    drop(replacement);
    drop(first);
    drop(call);
    assert_eq!(observer.live(), cost);
    std::thread::spawn(move || {
        assert_eq!(alias[0].message, "message");
        drop(alias);
    })
    .join()
    .unwrap();
    assert_eq!(observer.live(), 0);
}

#[test]
fn lossy_reflog_fields_keep_existing_replacement_semantics_and_exact_charges() {
    let who = b"A \xff\xf0\x9f <a@b>";
    let message = b"x\xff\xed\xa0\x80\xf0\x9f";
    let mut bytes = format!("{} {} ", "0".repeat(40), "a".repeat(40)).into_bytes();
    bytes.extend(who);
    bytes.extend(b" 1 +0000\t");
    bytes.extend(message);
    bytes.push(b'\n');
    let expected_who = String::from_utf8_lossy(who);
    let expected_message = String::from_utf8_lossy(message);
    let cost =
        (4 * std::mem::size_of::<ReflogEntry>() + expected_who.len() + 5 + expected_message.len())
            as u64;
    let budget = Budget::new(&Limits {
        memory: cost,
        ..Limits::default()
    });
    let answer = parse_reflog("HEAD", &bytes, &budget).unwrap();
    assert_eq!(answer[0].who, expected_who);
    assert_eq!(answer[0].message, expected_message);
    assert_eq!(budget.live(), cost);
    drop(answer);
    assert_eq!(budget.live(), 0);
}

#[test]
fn listed_names_retain_output_only_and_release_all_traversal_storage() {
    struct Fixture(std::path::PathBuf);
    impl Drop for Fixture {
        fn drop(&mut self) {
            checkpoint_testdir::remove_tree(&self.0).unwrap();
        }
    }
    std::fs::create_dir_all(std::env::temp_dir()).unwrap();
    let root = std::env::temp_dir().join(format!(
        "gitread-reflog-names-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir(&root).unwrap();
    let fixture = Fixture(root);
    std::fs::create_dir_all(fixture.0.join("logs/refs/heads")).unwrap();
    std::fs::create_dir_all(fixture.0.join("logs/refs/tags")).unwrap();
    std::fs::write(fixture.0.join("logs/refs/heads/a"), []).unwrap();
    std::fs::write(fixture.0.join("logs/refs/tags/v"), []).unwrap();
    std::fs::write(fixture.0.join("logs/refs/tags/ignored.lock"), []).unwrap();
    let dir = Dir::open_root(&fixture.0).unwrap();
    let budget = Budget::new(&Limits::default());
    let cost =
        (4 * std::mem::size_of::<String>() + "refs/heads/a".len() + "refs/tags/v".len()) as u64;
    for _ in 0..3 {
        let answer = reflog_names(&dir, &budget).unwrap();
        assert_eq!(&**answer, ["refs/heads/a", "refs/tags/v"]);
        assert_eq!(
            budget.live(),
            cost,
            "temporary prefix and traversal arrays must release"
        );
        drop(answer);
        assert_eq!(budget.live(), 0);
    }
}

#[test]
fn refuses_malformed_lines() {
    let b = Budget::new(&Limits::default());
    let good = line('0', 'a', "A <a@b> 1 +0000", "m");
    for bad in [
        "short\n".to_string(),
        good.replace("+0000", "+00"),
        good.replace(" 1 ", " x "),
        good.replace("<a@b>", "a b"),
        good.replacen('0', "g", 1),
        good[..60].to_string(),
    ] {
        assert!(parse_reflog("t", bad.as_bytes(), &b).is_err(), "{bad:?}");
    }
    assert!(parse_reflog("t", b"", &b).unwrap().is_empty());
}
