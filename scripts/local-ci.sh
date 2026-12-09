#!/usr/bin/env bash
# Run the CI checks on machines you control, for when GitHub's hosted runners
# are unavailable. It mirrors .github/workflows/ci.yml; when the two differ,
# ci.yml is the reference and this script is the one to fix.
#
#   scripts/local-ci.sh [--skip-linux] [--skip-windows] [--skip-macos]
#                       [--comment PR]
#
# Run it from the checkout to test. It checks the commit checked out there,
# and the working tree must be clean, so every result names one exact commit.
# The Windows part runs at the same time as the others. The parts:
#
#   linux    fmt, clippy, the unsafe-code policy, the file-size ratchet, and
#            the Linux test job: cargo test --workspace on a tmpfs scratch,
#            the reference workbench and rehearsal tests, and the checks that
#            nothing printed SKIPPED and that the privileged tests ran and
#            passed. It needs passwordless sudo (the real-mount tests, and to
#            mount the tmpfs), strace, btrfs-progs, dosfstools, e2fsprogs,
#            python3, node, and a user systemd.
#   windows  clippy and cargo test --workspace on a Windows machine over ssh
#            (CKPT_CI_WINDOWS_SSH, an ssh destination). The machine fetches
#            the commit from the remote `origin` points at, so push it first.
#            It works in CKPT_CI_WINDOWS_DIR (default ckpt-local-ci, under the
#            ssh user's home), a clone it creates and reuses.
#   macos    clippy for aarch64-apple-darwin. That only compiles; the macOS
#            tests need a Mac and still wait for hosted CI.
#
# Optional:
#   CKPT_CI_LOCK            a lock file; every cargo call runs under
#                           `flock -s -o` on it, for machines shared with
#                           other heavy jobs.
#   CKPT_CI_KNOWN_FAILURES  a file of test names (one per line, # comments)
#                           that fail on this machine for reasons outside the
#                           change, such as a crash handler that makes the
#                           holder scan answer "cannot tell". They are
#                           reported as known, never hidden, and they do not
#                           fail the run. They excuse only the test targets
#                           they fail in: a build error, or another target
#                           that fails (a harness = false target, a crash),
#                           still fails it.
#
# The summary goes to target/local-ci/<commit>/summary.md, with every log
# next to it. --comment PR posts the summary on that pull request with gh.
set -uo pipefail
cd "$(git rev-parse --show-toplevel)" || exit 2

linux=1 windows=1 macos=1 comment=
while [ $# -gt 0 ]; do
    case "$1" in
        --skip-linux) linux=0 ;;
        --skip-windows) windows=0 ;;
        --skip-macos) macos=0 ;;
        --comment) comment="${2:?--comment needs a pull request number}"; shift ;;
        *) echo "usage: $0 [--skip-linux] [--skip-windows] [--skip-macos] [--comment PR]" >&2; exit 2 ;;
    esac
    shift
done

if [ -n "$(git status --porcelain --untracked-files=normal)" ]; then
    echo "local-ci: the working tree has changes; commit or stash them so the result names one commit" >&2
    exit 2
fi
sha=$(git rev-parse HEAD)
out="target/local-ci/$sha"
# Not emptied first: a run of one part (--skip-...) keeps the logs of the
# others. Each run writes its own summary.md.
mkdir -p "$out"
results=()

cargo_() {
    if [ -n "${CKPT_CI_LOCK:-}" ]; then
        flock -s -o "$CKPT_CI_LOCK" cargo "$@"
    else
        cargo "$@"
    fi
}

# step NAME LOG COMMAND...: run COMMAND, log its output, record the outcome.
step() {
    local name="$1" log="$2"
    shift 2
    echo "== $name"
    if "$@" >"$out/$log" 2>&1; then
        results+=("| $name | pass | |")
    else
        results+=("| $name | **FAIL** | \`$log\` |")
        tail -n 30 "$out/$log"
    fi
}

known_failures() {
    [ -n "${CKPT_CI_KNOWN_FAILURES:-}" ] || return 0
    sed -e 's/#.*//' -e 's/[[:space:]]*$//' "$CKPT_CI_KNOWN_FAILURES" | grep -v '^$' || true
}

linux_tests() {
    local status=0
    # A passing test's stdout is otherwise discarded, and the SKIPPED lines
    # are printed by passing tests.
    RUST_TEST_NOCAPTURE=1 CKPT_GITREAD_CORPORA="$PWD/$out/no-corpora" \
        cargo_ test --locked --workspace --no-fail-fast >"$out/test.log" 2>&1 || status=$?
    # Only Cargo's test/build failure exit can carry a completed failure
    # summary. An interrupted command must fail even after a known test failed.
    if [ "$status" -ne 0 ] && [ "$status" -ne 101 ]; then
        return 1
    fi
    sed -E 's/\x1b\[[0-9;]*m//g' "$out/test.log" >"$out/test.plain.log"
    grep -E '^test .* \.\.\. FAILED$' "$out/test.plain.log" \
        | sed -E 's/^test (.*) \.\.\. FAILED$/\1/' | sort -u >"$out/failed.txt"
    known_failures >"$out/known.txt"
    # grep -f with an empty pattern file matches nothing, as wanted here.
    grep -xF -f "$out/known.txt" "$out/failed.txt" >"$out/known-failures.txt" || true
    grep -vxF -f "$out/known.txt" "$out/failed.txt" >"$out/unexpected-failures.txt" || true
    cat "$out/unexpected-failures.txt"
    if [ "$status" -ne 0 ]; then
        scripts/check-test-log.sh failed-targets "$out/test.plain.log" \
            | sed 's/^/Failed Cargo target /' || return 1
    fi
    if [ "$status" -ne 0 ] && [ -s "$out/unexpected-failures.txt" ]; then
        return 1
    fi
    if [ "$status" -ne 0 ] && ! [ -s "$out/known-failures.txt" ]; then
        return 1 # cargo failed with no failing test listed: a build error
    fi
    if [ "$status" -ne 0 ]; then
        # Known failures excuse only the targets they fail in (#75). A build
        # error, or a target that failed without naming a failing test (a
        # harness = false target, a crash), still fails the run.
        if grep -qE '^error(\[E[0-9]+\])?: could not compile|^error\[E[0-9]+\]' "$out/test.plain.log"; then
            echo "a build error, beside the known failures"
            return 1
        fi
        local failed_targets known_targets
        failed_targets=$(scripts/check-test-log.sh failed-target-count "$out/test.plain.log")
        known_targets=$(awk '
            FNR == NR { known[$0] = 1; next }
            /^ *(Running|Doc-tests) / { target = $0 }
            /^test .* \.\.\. FAILED$/ {
                name = $0; sub(/^test /, "", name); sub(/ \.\.\. FAILED$/, "", name)
                if (name in known && !(target in marked)) { marked[target] = 1; count++ }
            }
            END { print count + 0 }
        ' "$out/known.txt" "$out/test.plain.log")
        if [ -z "$failed_targets" ] || [ "$failed_targets" -gt "$known_targets" ]; then
            echo "cargo reported ${failed_targets:-an unknown number of} failed target(s), only $known_targets of them with a known failure"
            return 1
        fi
    fi
    return 0
}

no_skips_and_privileged_ran() {
    scripts/check-test-log.sh no-skips "$out/test.plain.log" || return 1
    local t
    for t in \
        a_real_same_device_bind_mount_is_found_by_every_layer_but_the_device \
        a_same_device_bind_mount_in_the_tree_is_refused_and_nothing_outside_is_touched \
        a_mount_that_appears_before_restore_unlinks_is_never_followed
    do
        grep -Eq "^test .*${t} \.\.\. ok" "$out/test.plain.log" \
            || { echo "${t} did not run and pass"; return 1; }
    done
}

reference_views() {
    CKPT_REFERENCE_CKPT="$PWD/target/debug/ckpt" \
    CKPT_REFERENCE_RECOVER="$PWD/target/debug/checkpoint-recover" \
        sh -c "python3 -I -m unittest discover -s scripts/reference_gui/tests -p 'test_server.py' -v \
            && node --test scripts/reference_gui/tests/test_lifecycle.cjs"
}

rehearsal() {
    cargo_ build --locked --release -p checkpoint-cli -p checkpoint-recover --bins || return 1
    CKPT_REAL_BIN="$PWD/target/release/ckpt" \
    RECOVER_REAL_BIN="$PWD/target/release/checkpoint-recover" \
    REAL_SOURCE_SHA="$sha" \
        sh -c "python3 -I -m unittest discover -s scripts/real_workflows -p 'test_rehearse.py' -v \
            && python3 -I -m unittest discover -s scripts/real_workflows -p 'test_summarize.py' -v"
}

dist_seam_guard() {
    cargo_ build --locked --profile dist -p checkpoint-cli --bin ckpt || return 1
    scripts/check-dist-no-test-seams.sh "${CARGO_TARGET_DIR:-target}/dist/ckpt"
}

linux_setup() {
    local uid
    local holder_scan="${CKPT_HOLDER_SCAN:-/usr/local/libexec/ckpt-holder-scan}"
    sudo -n true || { echo "passwordless sudo is required"; return 1; }
    if ! [ -x "$holder_scan" ] || ! /usr/bin/sudo -n -l -- "$holder_scan" --help >/dev/null; then
        echo "Install the holder-scan helper before running the Linux tests. See docs/CLI.md."
        return 1
    fi
    for tool in strace mkfs.btrfs mkfs.vfat mkfs.ext4 python3 node; do
        command -v "$tool" >/dev/null || { echo "missing: $tool"; return 1; }
    done
    if [ "$(findmnt -no FSTYPE /tmp/ckpt-tests 2>/dev/null)" != tmpfs ]; then
        sudo mkdir -p /tmp/ckpt-tests
        sudo mount -t tmpfs -o size=10G,mode=1777 tmpfs /tmp/ckpt-tests || return 1
    fi
    uid=$(id -u)
    export XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/run/user/$uid}"
    export DBUS_SESSION_BUS_ADDRESS="${DBUS_SESSION_BUS_ADDRESS:-unix:path=/run/user/$uid/bus}"
    systemd-run --user --wait --quiet true || { echo "no usable user systemd"; return 1; }
}

windows_run() {
    local dest="${CKPT_CI_WINDOWS_SSH:-}" dir="${CKPT_CI_WINDOWS_DIR:-ckpt-local-ci}" url
    [ -n "$dest" ] || { echo "CKPT_CI_WINDOWS_SSH is not set"; return 1; }
    url=$(git remote get-url origin)
    # The script goes over stdin, so nothing in it passes through two layers
    # of shell quoting. Output goes to a file that is read back afterwards.
    ssh -o BatchMode=yes "$dest" powershell -NoProfile -NonInteractive -Command - <<PS
\$ErrorActionPreference = 'Continue'
\$env:PATH = "C:\\Program Files\\Git\\bin;" + \$env:PATH
\$env:CARGO_TERM_COLOR = 'never'
\$dir = Join-Path \$HOME '$dir'
if (-not (Test-Path \$dir)) { git clone -q '$url' \$dir }
Set-Location \$dir
git -c safe.directory=* fetch -q origin '$sha' 2>&1 | Out-Null
if (\$LASTEXITCODE -ne 0) { git -c safe.directory=* fetch -q origin '+refs/pull/*/head:refs/remotes/origin/pr/*' }
git -c safe.directory=* checkout -q --detach '$sha'
if (\$LASTEXITCODE -ne 0) { 'checkout failed' | Out-File local-ci-$sha-clippy.log; 'checkout failed' | Out-File local-ci-$sha-test.log; exit 0 }
cargo clippy --locked --workspace --all-targets -- -D warnings *> local-ci-$sha-clippy.log
"EXIT \$LASTEXITCODE" | Out-File -Append local-ci-$sha-clippy.log
\$env:RUST_TEST_NOCAPTURE = '1'
cargo test --locked --workspace --no-fail-fast *> local-ci-$sha-test.log
"EXIT \$LASTEXITCODE" | Out-File -Append local-ci-$sha-test.log
PS
    ssh -o BatchMode=yes "$dest" "powershell -NoProfile -Command \"Get-Content (Join-Path \$HOME '$dir\\local-ci-$sha-clippy.log')\"" \
        | tr -d '\r' >"$out/windows-clippy.log"
    ssh -o BatchMode=yes "$dest" "powershell -NoProfile -Command \"Get-Content (Join-Path \$HOME '$dir\\local-ci-$sha-test.log')\"" \
        | tr -d '\r' >"$out/windows-test.log"
}

windows_ok() { tail -n 3 "$out/$1" | grep -qx 'EXIT 0'; }

if [ "$windows" = 1 ]; then
    windows_run >"$out/windows-ssh.log" 2>&1 &
    windows_pid=$!
fi
if [ "$linux" = 1 ]; then
    step "fmt" fmt.log cargo_ fmt --all --check
    step "clippy (linux)" clippy-linux.log cargo_ clippy --locked --workspace --all-targets -- -D warnings
    step "unsafe-code policy" unsafe.log scripts/check-unsafe-policy.sh
    step "file-size ratchet" file-size.log scripts/check-file-size.sh
    step "linux test setup" linux-setup.log linux_setup
    export XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}"
    export DBUS_SESSION_BUS_ADDRESS="${DBUS_SESSION_BUS_ADDRESS:-unix:path=$XDG_RUNTIME_DIR/bus}"
    step "test (linux): cargo test --workspace" linux-test-run.log linux_tests
    step "test (linux): no SKIPPED, privileged tests ran" skips.log no_skips_and_privileged_ran
    step "test (linux): reference workbench views" reference.log reference_views
    step "test (linux): rehearsal controls" rehearsal.log rehearsal
    step "test (linux): dist binary has no test seams" dist-seams.log dist_seam_guard
fi
if [ "$macos" = 1 ]; then
    step "clippy (macos, compile only)" clippy-macos.log \
        cargo_ clippy --locked --workspace --all-targets --target aarch64-apple-darwin -- -D warnings
fi
if [ "$windows" = 1 ]; then
    echo "== windows (waiting for clippy and cargo test over ssh)"
    wait "$windows_pid"
    for part in clippy test; do
        if windows_ok "windows-$part.log"; then
            results+=("| $part (windows) | pass | |")
        else
            results+=("| $part (windows) | **FAIL** | \`windows-$part.log\` |")
            tail -n 30 "$out/windows-$part.log"
        fi
    done
    step "test (windows): no skips" windows-skips.log scripts/check-test-log.sh no-skips "$out/windows-test.log"
fi

{
    echo "### Local CI for \`$sha\`"
    echo
    echo "Run with \`scripts/local-ci.sh\` on machines the maintainer controls, because GitHub's hosted runners were unavailable."
    echo
    echo "| check | result | log |"
    echo "|---|---|---|"
    printf '%s\n' "${results[@]}"
    if [ -s "$out/known-failures.txt" ]; then
        echo
        echo "Known failures on this machine, unrelated to the change (listed in \`CKPT_CI_KNOWN_FAILURES\`):"
        echo
        sed 's/^/- `/; s/$/`/' "$out/known-failures.txt"
    fi
    if [ "$linux" = 1 ] && [ -s "$out/failed.txt" ] \
        && [ "$(head -c 1 /proc/sys/kernel/core_pattern 2>/dev/null)" = "|" ]; then
        echo
        echo "This machine pipes core dumps to a helper (\`$(cut -d' ' -f1 /proc/sys/kernel/core_pattern)\`)."
        echo "A test process that aborts starts that helper as root, and a holder scan running at that moment"
        echo "cannot inspect it and answers \`ws/cannot-tell\`. \`ckpt\`'s crash points die by SIGKILL for this"
        echo "reason; if a holder-scan test failed here with \`ws/cannot-tell\`, look for another abort."
    fi
    if [ "$macos" = 1 ]; then
        echo
        echo "macOS was compiled, not tested: its tests still need hosted CI."
    fi
} >"$out/summary.md"

echo
cat "$out/summary.md"
failed=0
printf '%s\n' "${results[@]}" | grep -q 'FAIL' && failed=1
if [ -n "$comment" ]; then
    gh pr comment "$comment" --body-file "$out/summary.md"
fi
exit "$failed"
