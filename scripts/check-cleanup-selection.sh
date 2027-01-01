#!/usr/bin/env bash
# Exercise approval even where other users' processes make a host-wide
# scan incomplete. Run serially so unrelated Git processes cannot race it.
set -euo pipefail
if (( $# )); then
  exec bwrap --unshare-all --new-session --die-with-parent --clearenv \
    --setenv PATH /usr/bin:/bin --setenv HOME /tmp/home --setenv TMPDIR /tmp \
    --setenv LANG C.UTF-8 --setenv CKPT_TEST_REQUIRE_SELECTION 1 \
    --proc /proc --dev /dev --tmpfs /tmp --dir /tmp/home --chdir /tmp \
    --ro-bind /usr /usr --ro-bind /bin /bin --ro-bind /lib /lib --ro-bind /lib64 /lib64 \
    --ro-bind "$CARGO_TARGET_DIR" "$CARGO_TARGET_DIR" -- "$@"
fi

# Cargo passes the compiled test executable and its arguments to this runner.
CARGO_TARGET_DIR=$(realpath -m "${CARGO_TARGET_DIR:-target}")
export CARGO_TARGET_DIR
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER=scripts/check-cleanup-selection.sh
cargo test --locked -p checkpoint-cli --test cleanup --test build_reclaim -- \
  recommend:: dependencies:: a_second_binary last_member_that_cannot_save_space --test-threads=1
