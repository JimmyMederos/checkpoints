#![cfg(feature = "broker-prototype")]

use checkpoint_format::seam::{broker_pin_crash_point, BROKER_PIN_CRASH_POINTS, CRASH_POINTS};
use std::process::Command;

#[test]
fn broker_pin_protocol_child() {
    if std::env::var("CHECKPOINT_BROKER_SEAM_CHILD").as_deref() != Ok("1") {
        return;
    }
    let name = std::env::var("CHECKPOINT_CRASH_AT").unwrap();
    broker_pin_crash_point(&name);
}

fn child(name: &str, armed: bool) -> std::process::Output {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", "broker_pin_protocol_child", "--nocapture"])
        .env("CHECKPOINT_BROKER_SEAM_CHILD", "1")
        .env("CHECKPOINT_CRASH_AT", name)
        .env_remove("CHECKPOINT_ALLOW_CRASH_POINTS");
    if armed {
        command.env("CHECKPOINT_ALLOW_CRASH_POINTS", "1");
    }
    command.output().unwrap()
}

#[test]
fn prototype_registry_is_disjoint_unique_and_unknown_names_still_refuse() {
    let names: std::collections::BTreeSet<_> = BROKER_PIN_CRASH_POINTS.iter().collect();
    assert_eq!(names.len(), BROKER_PIN_CRASH_POINTS.len());
    for name in BROKER_PIN_CRASH_POINTS {
        assert!(!CRASH_POINTS.contains(name));
    }
    let result = std::panic::catch_unwind(|| broker_pin_crash_point("broker-pins:misspelled"));
    let payload = result.expect_err("unknown prototype names must remain a hard error");
    let message = payload.downcast_ref::<String>().unwrap();
    assert_eq!(
        message,
        "unknown broker pin crash point: broker-pins:misspelled"
    );
    assert!(
        std::panic::catch_unwind(|| checkpoint_format::seam::crash_point(
            BROKER_PIN_CRASH_POINTS[0]
        ))
        .is_err(),
        "the production registry must not accept prototype-only points"
    );
}

#[test]
fn each_declared_prototype_point_obeys_armed_and_unarmed_protocol() {
    let mut executed = std::collections::BTreeSet::new();
    for name in BROKER_PIN_CRASH_POINTS {
        let unarmed = child(name, false);
        assert!(
            unarmed.status.success(),
            "{name}: unarmed child must finish"
        );
        assert!(!String::from_utf8_lossy(&unarmed.stdout).contains("CRASH-POINT"));
        let armed = child(name, true);
        assert!(!armed.status.success(), "{name}: armed child must abort");
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            assert_eq!(armed.status.signal(), Some(6), "{name}: expected SIGABRT");
        }
        let stdout = String::from_utf8_lossy(&armed.stdout);
        assert!(
            stdout.trim_end().ends_with(&format!("CRASH-POINT {name}")),
            "{name}: synchronous crash marker must be the final output"
        );
        executed.insert(*name);
    }
    assert_eq!(executed, BROKER_PIN_CRASH_POINTS.iter().copied().collect());
}
