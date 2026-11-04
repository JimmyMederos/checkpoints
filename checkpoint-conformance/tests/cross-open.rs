//! The ordinary no-Node regression retained from the retired cross-open harness.

use std::process::Command;

fn node_version(node_bin: &str) -> Result<String, String> {
    match Command::new(node_bin).arg("--version").output() {
        Ok(output) if output.status.success() => {
            Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
        }
        _ => Err(format!(
            "node is unavailable (bin: {node_bin:?}) — the JS-opens-Rust cross-open leg \
            is REQUIRED when run and cannot pass without it. \
             An unavailable oracle is never green."
        )),
    }
}

/// The no-Node regression: the EXACT failure path of a required leg, driven
/// with an injected bogus binary. Earlier, this
/// path printed "NOT a green result" and returned Ok — exit 0 on a mandatory
/// leg with no oracle. It must be an Err.
#[test]
fn no_node_is_a_failed_gate_never_a_pass() {
    let err = node_version("/nonexistent-node-binary-for-regression").unwrap_err();
    assert!(err.contains("node is unavailable"), "{err}");
    assert!(err.contains("never green"), "{err}");
}
