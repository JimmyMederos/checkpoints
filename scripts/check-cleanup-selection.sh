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
log=$(mktemp)
trap 'rm -f "$log"' EXIT
cargo test --locked -p checkpoint-cli --test cleanup --test build_reclaim -- \
  recommend:: dependencies:: a_second_binary last_member_that_cannot_save_space --test-threads=1 --format pretty | tee "$log"
# Cargo exits successfully when a filter no longer matches any tests.
for test in \
  last_member_that_cannot_save_space_keeps_all_originals \
  a_second_binary_that_would_not_save_space_keeps_both_originals \
  recommend::detected_artifacts_leave_no_partial_archive_when_a_later_member_fails \
  dependencies::approval_rechecks_dependencies_and_only_archives_the_independent_build \
  recommend::a_changed_sharing_cost_invalidates_json_and_terminal_approvals \
  recommend::incompressible_tree_is_identified_without_losing_other_priced_choices \
  recommend::device_and_exact_subset_bind_approval_to_the_reviewed_actions
do
  grep -Fqx "test $test ... ok" "$log" || { echo "Missing required test $test" >&2; exit 1; }
done
