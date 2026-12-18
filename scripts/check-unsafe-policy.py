"""Check the workspace's unsafe-code exceptions across Rust tokens."""

from pathlib import Path
import re
import sys


MACOS = "crates/checkpoint-fs/src/std_impl/apfs_case.rs"
MACOS_MOUNTS = "crates/checkpoint-fs/src/mounts/darwin.rs"
WINDOWS = "crates/checkpoint-fs/src/windows_impl.rs"
UNSAFE_COUNTS = {
    MACOS: 1,
    MACOS_MOUNTS: 1,
    WINDOWS: 8,
    "crates/checkpoint-fs/src/windows_impl/acl.rs": 6,
    "crates/checkpoint-fs/src/windows_impl/crossing.rs": 8,
    "crates/checkpoint-fs/src/windows_impl/disposition.rs": 3,
    "crates/checkpoint-fs/src/windows_impl/facts.rs": 3,
    "crates/checkpoint-fs/src/windows_impl/handle_path.rs": 1,
    "crates/checkpoint-fs/src/windows_impl/holders/ask.rs": 2,
    "crates/checkpoint-fs/src/windows_impl/holders/processes.rs": 5,
    "crates/checkpoint-fs/src/windows_impl/identity.rs": 2,
    "crates/checkpoint-fs/src/windows_impl/job.rs": 7,
    "crates/checkpoint-fs/src/windows_impl/open.rs": 3,
    "crates/checkpoint-fs/src/windows_impl/owner.rs": 9,
    "crates/checkpoint-fs/src/windows_impl/private_dir.rs": 7,
    "crates/checkpoint-fs/src/windows_impl/process.rs": 5,
    "crates/checkpoint-fs/src/windows_impl/replace.rs": 1,
    "crates/checkpoint-fs/src/windows_impl/root.rs": 1,
    "crates/checkpoint-fs/src/windows_impl/sync_roots.rs": 6,
    "crates/checkpoint-fs/src/windows_impl/volume.rs": 7,
    "crates/checkpoint-fs/src/windows_impl/wait_limit.rs": 3,
    "crates/checkpoint-fs/src/windows_impl/workspace.rs": 6,
    "crates/checkpoint-fs/tests/support/holder.rs": 10,
    "crates/checkpoint-fs/tests/windows_leg/sharing.rs": 2,
    "crates/checkpoint-fs/tests/windows_placeholders.rs": 2,
    "crates/checkpoint-capture/tests/ignore_alloc.rs": 5,
    "crates/checkpoint-cli/tests/cli/file_verbs/last_look.rs": 3,
    "crates/checkpoint-cli/tests/mapped_capture.rs": 5,
    "crates/checkpoint-cli/tests/ws_reclaim_safety.rs": 3,
    "crates/checkpoint-cli/tests/ws_run_windows.rs": 3,
    "crates/checkpoint-cli/tests/ws_run_windows/pty.rs": 3,
    "crates/checkpoint-diff/tests/large_file_memory.rs": 5,
    "crates/checkpoint-format/examples/parser_resources.rs": 5,
    "crates/checkpoint-store/tests/save_journey.rs": 1,
    "crates/checkpoint-workspace/tests/windows_workspace_removal.rs": 3,
}

# This guard errs toward rejecting code. Adjust the source or the allowlist
# when a false rejection occurs. Match literals before identifiers and keep
# an opaque token for each literal so it cannot join tokens on either side.
LEXEME = re.compile(
    r'''
    (?P<block>/\*) | (?P<line>//[^\n]*)
    | (?P<raw>(?:br|cr|r)(?P<fence>\#*)")
    | (?P<literal>
          (?:b|c)?"(?:[^"\\]|\\[\s\S])*"
        | b?'(?:[^'\\\n]|\\(?:u\{[0-9a-fA-F_]+\}|x[0-9a-fA-F]{2}|[^\n]))'
      )
    | r\#\w+ | '\w+ | \w+ | [^\s]
    ''',
    re.VERBOSE,
)
BLOCK_EDGE = re.compile(r"/\*|\*/")
# Shebang detection skips Rust whitespace and ordinary comments. Doc
# comments are significant when deciding whether a `[` begins an attribute.
SHEBANG_TRIVIA = re.compile(
    r"[ \t\n\r\v\f\u0085\u200e\u200f\u2028\u2029]+"
    r"|//(?!!|/(?!/))[^\n]*"
    r"|(?P<block>/\*(?!!|\*(?![*/])))"
)


def block_comment_end(source, cursor):
    depth = 1
    for edge in BLOCK_EDGE.finditer(source, cursor):
        depth += 1 if edge.group() == "/*" else -1
        if depth == 0:
            return edge.end()
    return None


def strip_shebang(source):
    if not source.startswith("#!"):
        return source
    cursor = 2
    while match := SHEBANG_TRIVIA.match(source, cursor):
        cursor = match.end()
        if match.group("block"):
            cursor = block_comment_end(source, cursor)
            if cursor is None:
                break
    if cursor is not None and source.startswith("[", cursor):
        return source
    return source.partition("\n")[2]


def tokens(source):
    source = strip_shebang(source.removeprefix("\ufeff").replace("\r\n", "\n"))
    cursor = 0
    while match := LEXEME.search(source, cursor):
        cursor = match.end()
        if match.group("block"):
            cursor = block_comment_end(source, cursor)
            if cursor is None:
                raise ValueError("unterminated Rust block comment")
        elif match.group("raw"):
            close = '"' + match.group("fence")
            end = source.find(close, cursor)
            if end == -1:
                raise ValueError("unterminated Rust raw string")
            cursor = end + len(close)
            yield "<literal>"
        elif match.group("literal"):
            yield "<literal>"
        elif not match.group("line"):
            yield match.group()


MACOS_STATEMENT = """
    let case_sensitive =
        unsafe { libc::fpathconf(self.file.as_raw_fd(), libc::_PC_CASE_SENSITIVE) };
"""
MACOS_MOUNTS_STATEMENT = """
    let rows = unsafe {
        let count = libc::getfsstat(rows.as_mut_ptr(), capacity_bytes, libc::MNT_NOWAIT);
        if count < 0 {
            return Err(io::Error::last_os_error());
        }
        let count = count as usize;
        if count >= MAX_MOUNTS {
            return Err(io::Error::other("Darwin mount census filled its buffer"));
        }
        rows.set_len(count);
        rows
    };
"""
ALLOWED = {
    MACOS: list(tokens("#[allow(unsafe_code)]" + MACOS_STATEMENT)),
    MACOS_MOUNTS: list(tokens("#[allow(unsafe_code)]" + MACOS_MOUNTS_STATEMENT)),
    WINDOWS: list(tokens("#![allow(unsafe_code)]")),
}


def preamble_attributes(code):
    """The crate-level inner attributes (`#![...]`) that open a source file,
    before its first item. Comments are already gone from `code`."""
    index = 0
    while code[index:index + 3] == ["#", "!", "["]:
        depth = 0
        for end in range(index + 2, len(code)):
            depth += {"[": 1, "]": -1}.get(code[end], 0)
            if depth == 0:
                break
        else:
            return
        yield code[index:end + 1]
        index = end + 1


def check_source(path, code):
    expected_count = UNSAFE_COUNTS.get(path, 0)
    count = code.count("unsafe")
    if count != expected_count:
        yield f"{path}: found {count} unsafe uses, expected {expected_count}"

    allowed = ALLOWED.get(path)
    found = 0
    for index, token in enumerate(code):
        if token not in ("unsafe_code", "r#unsafe_code"):
            continue
        # Denials may appear in any scope. Every other use of the lint
        # name must be part of the precisely approved override.
        if (
            code[index - 3:index] in (["[", "deny", "("], ["[", "forbid", "("])
            and code[index + 1:index + 3] == [")", "]"]
        ):
            continue
        if allowed is not None:
            start = index - allowed.index("unsafe_code")
            if start >= 0 and code[start:start + len(allowed)] == allowed:
                found += 1
                continue
        yield f"{path}: unsafe_code lint override outside the approved exception"
    if allowed is not None and found != 1:
        yield f"{path}: expected one approved unsafe_code exception, found {found}"


def self_test():
    forbid = list(tokens("#![forbid(unsafe_code)]"))
    assert forbid in list(preamble_attributes(list(tokens(
        "//! doc\n#![doc = \"x\"]\n#![forbid(unsafe_code)]\nfn main() {}"
    ))))
    # A nested inner attribute does not cover the crate.
    assert forbid not in list(preamble_attributes(list(tokens(
        "fn main() {}\nmod inner { #![forbid(unsafe_code)] }"
    ))))
    quoted_shebang = '#!/bin/tool "open\nunsafe fn extra() {}\nconst TEXT: &str = "x";'
    assert list(check_source("src/fixture.rs", list(tokens(quoted_shebang)))) == [
        "src/fixture.rs: found 1 unsafe uses, expected 0"
    ]
    assert list(tokens('#!/bin/tool unsafe\nfn safe() {}')).count("unsafe") == 0
    # A lone CR stays on the shebang line. Only a CRLF pair ends that line.
    quoted_after_cr = '\ufeff#!/bin/tool\r"open\r\nunsafe fn extra() {}\nconst TEXT: &str = "x";'
    assert list(tokens(quoted_after_cr)).count("unsafe") == 1
    assert list(tokens("#! /* nested /* comment */ here */\n[deny(unsafe_code)]")) == list(
        tokens("#![deny(unsafe_code)]")
    )
    doc_shebang = "#!/*!\nunsafe fn extra() {}\n// */\n#[allow(dead_code)] fn safe() {}"
    assert list(tokens(doc_shebang)).count("unsafe") == 1

    multiline_approved = """
        #[
            allow(
                /* a nested /* comment */ before the lint */
                unsafe_code
            )
        ]
    """ + MACOS_STATEMENT
    distractions = """// #[expect(unsafe_code)]
        let raw = br##"/* #[allow(unsafe_code)] unsafe {} */"##;
        let normal = "unsafe fn dummy() {}";
        let character = '\\'';
    """
    assert not list(check_source(MACOS, list(tokens(multiline_approved + distractions))))

    approved = "#[allow(unsafe_code)]" + MACOS_STATEMENT
    bypass = """
        #[
          allow(
            // this layout bypassed the line-based guard
            unsafe_code
          )
        ]
        unsafe { extra_query() };
    """
    failures = list(check_source(MACOS, list(tokens(approved + bypass))))
    assert any("lint override outside" in failure for failure in failures)
    assert list(check_source(MACOS, list(tokens(approved + "unsafe { extra_query() };")))) == [
        f"{MACOS}: found 2 unsafe uses, expected 1"
    ]


def main():
    self_test()
    root = Path(__file__).resolve().parent.parent
    seen = set()
    failures = []
    for directory in ("crates", "checkpoint-conformance", "scripts/perf"):
        for source in sorted((root / directory).rglob("*.rs")):
            path = source.relative_to(root).as_posix()
            seen.add(path)
            code = list(tokens(source.read_bytes().decode("utf-8")))
            failures.extend(check_source(path, code))
            # Require compiler enforcement at the root of every library and
            # binary, including the standalone perf tool.
            if path == "scripts/perf/main.rs" or re.fullmatch(
                r"(crates/[^/]+|checkpoint-conformance)/src/(lib|main|bin/[^/]+)\.rs", path
            ):
                lint = "deny" if path == "crates/checkpoint-fs/src/lib.rs" else "forbid"
                required = list(tokens(f"#![{lint}(unsafe_code)]"))
                if required not in list(preamble_attributes(code)):
                    failures.append(f"{path}: missing #![{lint}(unsafe_code)]")
    for path in sorted(UNSAFE_COUNTS.keys() - seen):
        failures.append(f"{path}: unsafe allowlist entry names a missing file")
    for failure in failures:
        print(failure, file=sys.stderr)
    return bool(failures)


if __name__ == "__main__":
    sys.exit(main())
