//! A plain `ws reclaim` and a `ws run` session (D3): refused while the
//! session runs (`ws/session-active`), and while whether it ended cannot be
//! told (`ws/cannot-tell`, exit 3). The command of a `ws run` cannot reclaim
//! its own workspace; it must exit first.

use super::*;

fn blockers(sb: &Sandbox, name: &str) -> (i32, Vec<String>) {
    let out = sb.ckpt(&["ws", "reclaim", name, "--dry-run", "--json"]);
    let doc = json(&out);
    let codes = get(&doc, &["blockers"])
        .as_array()
        .unwrap()
        .iter()
        .map(|b| text(b, &["code"]).to_string())
        .collect();
    (out.code, codes)
}

/// The run, told to stop and waited for when the test is done with it,
/// failed or not, before the sandbox goes.
struct Reaped {
    child: std::process::Child,
    stop: std::path::PathBuf,
}

impl Drop for Reaped {
    fn drop(&mut self) {
        let _ = std::fs::write(&self.stop, "");
        let _ = self.child.wait();
    }
}

#[test]
fn a_plain_reclaim_is_refused_while_a_ws_run_session_runs() {
    if !user_systemd("reclaim-live-run") {
        return;
    }
    let sb = Sandbox::new("ws-run-reclaim");
    let tree = sb.tree("w1");
    let id = sb.adopt(&tree);
    let stop = sb.0.join("stop");
    let script = format!(
        "while [ ! -e {} ]; do sleep 0.1; done",
        ws_sandbox::sh_quote(stop.to_str().unwrap())
    );
    let mut run = Reaped {
        child: sb
            .command(&["ws", "run", "w1", "--", "sh", "-c", &script])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap(),
        stop: stop.clone(),
    };
    wait_until("the session to be recorded", || {
        session_of(&sb, &id).is_some()
    });

    let (code, codes) = blockers(&sb, "w1");
    assert!(
        codes.contains(&"ws/session-active".to_string()),
        "{codes:?}"
    );
    assert_eq!(code, 1, "{codes:?}");
    let out = sb.ckpt(&["ws", "reclaim", "w1", "--yes"]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    let said = format!("{}{}", out.stdout, out.stderr);
    assert!(said.contains("ws/session-active"), "{said}");
    assert!(tree.join("src/lib.rs").exists(), "the tree is left alone");

    std::fs::write(&stop, "").unwrap();
    assert!(run.child.wait().unwrap().success());
    assert_eq!(session_of(&sb, &id), None);
    let (_, codes) = blockers(&sb, "w1");
    assert!(
        !codes.iter().any(|c| c.starts_with("ws/session")),
        "{codes:?}"
    );
}

/// A session Linux cannot judge (here one that `ckpt ws run` recorded on
/// Windows, schema 3): refused as cannot tell, exit 3, never deleted.
#[test]
fn a_plain_reclaim_is_refused_when_a_session_cannot_be_told_ended() {
    let sb = Sandbox::new("ws-run-reclaim-unknown");
    let tree = sb.tree("w1");
    let id = sb.adopt(&tree);
    let path = sb.store().join("workspaces").join(format!("{id}.json"));
    let JsonValue::Object(mut fields) = sb.record(&id) else {
        panic!("a record that is not an object");
    };
    fields.set("schema", JsonValue::Int(3));
    fields.set(
        "session",
        checkpoint_format::parse_json(
            r#"{"unit":"job:0123456789ab","started_at":"2026-12-17T00:00:00.000Z","runner":"4242:133000000000000000","boot":"8a1c2b3d-0000-4000-8000-0123456789ab/1330","keep":false}"#,
        )
        .unwrap(),
    );
    let mut bytes = checkpoint_format::canonical_bytes(&fields.into()).unwrap();
    bytes.push(b'\n');
    std::fs::write(&path, bytes).unwrap();

    let (code, codes) = blockers(&sb, "w1");
    assert_eq!(codes, ["ws/cannot-tell"]);
    assert_eq!(code, 3);
    let out = sb.ckpt(&["ws", "reclaim", "w1", "--yes"]);
    assert_eq!(out.code, 3, "{}{}", out.stdout, out.stderr);
    let said = format!("{}{}", out.stdout, out.stderr);
    assert!(said.contains("[ws/cannot-tell]"), "{said}");
    assert!(tree.join("src/lib.rs").exists(), "the tree is left alone");
    assert_eq!(session_of(&sb, &id).as_deref(), Some("job:0123456789ab"));
}

/// `--wait` is for Windows: refused here as a usage error.
#[test]
fn ws_run_wait_is_refused_off_windows() {
    let sb = Sandbox::new("ws-run-wait");
    let tree = sb.tree("w1");
    let id = sb.adopt(&tree);
    let out = sb.ckpt(&["ws", "run", "w1", "--wait", "--", "true"]);
    assert_eq!(out.code, 2, "{}{}", out.stdout, out.stderr);
    assert!(out.stderr.contains("cli/usage"), "{}", out.stderr);
    assert_eq!(session_of(&sb, &id), None);
}

/// Re-check of 99e087ee, finding 1, on Linux: the ended session the plan
/// judged is cleared in the update that moves the record on, so a reclaimed
/// record keeps no session.
#[test]
fn a_plain_reclaim_clears_the_ended_session_it_judged() {
    if !user_systemd("reclaim-ended-session") {
        return;
    }
    let sb = Sandbox::new("ws-run-reclaim-ended");
    let tree = sb.tree("w1");
    let id = sb.adopt(&tree);
    let path = sb.store().join("workspaces").join(format!("{id}.json"));
    let JsonValue::Object(mut fields) = sb.record(&id) else {
        panic!("a record that is not an object");
    };
    // Its runner gone (pid 1 started at another time), its scope never made.
    let session = format!(
        r#"{{"unit":"ckpt-ws-{id}-000000000000.scope","started_at":"2026-12-17T00:00:00.000Z","runner":"1:1","keep":false}}"#
    );
    fields.set("session", checkpoint_format::parse_json(&session).unwrap());
    let mut bytes = checkpoint_format::canonical_bytes(&fields.into()).unwrap();
    bytes.push(b'\n');
    std::fs::write(&path, bytes).unwrap();
    let (code, codes) = blockers(&sb, "w1");
    assert!(!codes.iter().any(|c| c.contains("session")), "{codes:?}");
    assert_eq!(code, 0, "{codes:?}");

    let out = sb.ckpt(&["ws", "reclaim", "w1", "--yes"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(text(&sb.record(&id), &["state"]), "reclaimed");
    assert_eq!(session_of(&sb, &id), None);
}
