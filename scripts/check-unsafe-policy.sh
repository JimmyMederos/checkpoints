#!/usr/bin/env bash
# Keeps docs/FS-THREAT-MODEL.md section 6 honest: every workspace crate except
# checkpoint-fs must carry #![forbid(unsafe_code)] in its lib.rs, and
# checkpoint-fs must carry #![deny(unsafe_code)] with its only scoped allow
# in the Windows backend. The compiler enforces the attributes; this script
# enforces that they are there.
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

# The only allow(unsafe_code) attribute in the workspace is the Windows
# backend of checkpoint-fs.
sites=$(grep -rn --include='*.rs' -E '^\s*#!?\[allow\(unsafe_code\)\]' crates checkpoint-conformance \
    | grep -v '^crates/checkpoint-fs/src/windows_impl\.rs' || true)
if [ -n "$sites" ]; then
    echo "allow(unsafe_code) outside crates/checkpoint-fs/src/windows_impl.rs:"
    echo "$sites"
    fail=1
fi
exit $fail
