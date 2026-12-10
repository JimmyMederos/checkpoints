use std::fs;
use std::process::Command;

use super::{git, git_available, Project, Registered, BIN};

#[test]
fn both_status_modes_suppress_inherited_and_configured_git_traces() {
    if !git_available() {
        return;
    }
    let registered = Registered::new("status-git-traces");
    let tree = registered.tree.path();
    git(tree, &["init", "-q"]);

    let settings = Project::new("trace-settings");
    let output = Project::new("trace-output");
    let config = settings.path().join(".gitconfig");
    let configured =
        ["normalTarget", "eventTarget", "perfTarget"].map(|target| output.path().join(target));
    for (target, path) in ["normalTarget", "eventTarget", "perfTarget"]
        .into_iter()
        .zip(&configured)
    {
        git(
            tree,
            &[
                "config",
                "--file",
                config.to_str().unwrap(),
                &format!("trace2.{target}"),
                path.to_str().unwrap(),
            ],
        );
    }
    let inherited = [
        "GIT_TRACE",
        "GIT_TRACE2",
        "GIT_TRACE2_EVENT",
        "GIT_TRACE2_PERF",
        "GIT_TRACE_PACKET",
        "GIT_TRACE_PERFORMANCE",
        "GIT_TRACE_SETUP",
    ]
    .map(|var| (var, output.path().join(var)));

    let run = |mut command: Command, inherit_traces: bool| {
        for (name, _) in std::env::vars_os() {
            if name.as_encoded_bytes().starts_with(b"GIT_TRACE")
                || name.as_encoded_bytes().starts_with(b"GIT_CONFIG")
            {
                command.env_remove(name);
            }
        }
        command
            .env("HOME", settings.path())
            .env("XDG_CONFIG_HOME", settings.path())
            .env_remove("CHECKPOINT_ENV_KEY");
        if inherit_traces {
            command.envs(inherited.iter().map(|(var, path)| (var, path)));
        }
        let out = command.output().unwrap();
        assert!(out.status.success(), "{command:?}: {out:?}");
    };

    for inherit_traces in [true, false] {
        let mut control = Command::new("git");
        control.current_dir(tree).args(["status", "--porcelain"]);
        run(control, inherit_traces);
        if inherit_traces {
            assert!(inherited[0].1.is_file(), "Git did not trace to GIT_TRACE");
        } else {
            assert!(
                configured.iter().all(|path| path.is_file()),
                "Git did not use global Trace2 targets"
            );
        }
        for entry in fs::read_dir(output.path()).unwrap() {
            fs::remove_file(entry.unwrap().path()).unwrap();
        }

        let mut direct = Command::new(BIN);
        direct.current_dir(tree).args(["ws", "status", "--json"]);
        let mut listed = Command::new(BIN);
        listed
            .current_dir(registered.project.path())
            .args(["ws", "list", "--status", "--json"]);
        for command in [direct, listed] {
            run(command, inherit_traces);
            let unexpected: Vec<_> = fs::read_dir(output.path())
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect();
            assert!(
                unexpected.is_empty(),
                "status created trace files: {unexpected:?}"
            );
        }
    }
}
