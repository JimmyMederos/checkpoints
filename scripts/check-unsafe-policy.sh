#!/usr/bin/env bash
# Keeps docs/FS-THREAT-MODEL.md section 6 honest: every workspace crate except
# checkpoint-fs must carry #![forbid(unsafe_code)] in its lib.rs, and
# checkpoint-fs must carry #![deny(unsafe_code)] with scoped exceptions for
# the Windows backend and one macOS APFS query. The compiler enforces the
# attributes; this script checks their placement.
set -euo pipefail
cd "$(dirname "$0")/.."

fail=0
for lib in crates/*/src/lib.rs checkpoint-conformance/src/lib.rs; do
    crate=$(basename "$(dirname "$(dirname "$lib")")")
    if [ "$crate" = "checkpoint-fs" ]; then
        grep -q '^#!\[deny(unsafe_code)\]' "$lib" \
            || { echo "$lib: missing #![deny(unsafe_code)]"; fail=1; }
    else
        grep -q '^#!\[forbid(unsafe_code)\]' "$lib" \
            || { echo "$lib: missing #![forbid(unsafe_code)]"; fail=1; }
    fi
done

# The macOS exception is scoped to the fpathconf statement in
# StdDir::apfs_name_policy. The Windows exception covers its backend module.
macos_site=crates/checkpoint-fs/src/std_impl/apfs_case.rs
sites=$(grep -rH --include='*.rs' -E '^[[:space:]]*#!?\[.*(allow|expect)[[:space:]]*\([^)]*\bunsafe_code\b' crates checkpoint-conformance \
    | LC_ALL=C sort || true)
expected=$(cat <<EOF
$macos_site:        #[allow(unsafe_code)]
crates/checkpoint-fs/src/windows_impl.rs:#![allow(unsafe_code)]
EOF
)
if [ "$sites" != "$expected" ]; then
    echo "Unsafe exceptions must be limited to StdDir::apfs_name_policy and the Windows backend"
    printf '%s\n' "$sites"
    fail=1
fi
site=$(grep -A3 -xF '        #[allow(unsafe_code)]' "$macos_site" | tr -d '[:space:]' || true)
if [[ "$site" != '#[allow(unsafe_code)]letcase_sensitive=unsafe{libc::fpathconf(self.file.as_raw_fd(),libc::_PC_CASE_SENSITIVE)}==1;'* ]]; then
    echo "$macos_site: the unsafe exception must apply to the held fpathconf call"
    fail=1
fi
exit $fail
