"""Check the workspace's unsafe-code exceptions across Rust tokens."""

from pathlib import Path
import re
import sys


MACOS = "crates/checkpoint-fs/src/std_impl/apfs_case.rs"
WINDOWS = "crates/checkpoint-fs/src/windows_impl.rs"
UNSAFE_COUNTS = {
    MACOS: 1,
    WINDOWS: 29,
    "crates/checkpoint-fs/src/windows_impl/handle_path.rs": 1,
    "crates/checkpoint-fs/tests/windows_leg/sharing.rs": 2,
    "crates/checkpoint-capture/tests/ignore_alloc.rs": 5,
    "crates/checkpoint-cli/tests/cli/file_verbs/last_look.rs": 3,
    "crates/checkpoint-cli/tests/mapped_capture.rs": 5,
    "crates/checkpoint-cli/tests/ws_reclaim_safety.rs": 3,
    "crates/checkpoint-diff/tests/large_file_memory.rs": 5,
    "crates/checkpoint-format/examples/parser_resources.rs": 5,
    "crates/checkpoint-store/tests/save_journey.rs": 1,
}

# Match literals before identifiers. Preserve an opaque token for each literal
# so a string cannot join tokens on either side. Rust block comments nest.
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


def tokens(source):
    cursor = 0
    while match := LEXEME.search(source, cursor):
        cursor = match.end()
        if match.group("block"):
            depth = 1
            for edge in BLOCK_EDGE.finditer(source, cursor):
                depth += 1 if edge.group() == "/*" else -1
                if depth == 0:
                    cursor = edge.end()
                    break
            else:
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
        unsafe { libc::fpathconf(self.file.as_raw_fd(), libc::_PC_CASE_SENSITIVE) } == 1;
"""
ALLOWED = {
    MACOS: list(tokens("#[allow(unsafe_code)]" + MACOS_STATEMENT)),
    WINDOWS: list(tokens("#![allow(unsafe_code)]")),
}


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
    for directory in ("crates", "checkpoint-conformance"):
        for source in sorted((root / directory).rglob("*.rs")):
            path = source.relative_to(root).as_posix()
            seen.add(path)
            code = list(tokens(source.read_text(encoding="utf-8")))
            failures.extend(check_source(path, code))
            if path == "checkpoint-conformance/src/lib.rs" or re.fullmatch(
                r"crates/[^/]+/src/lib\.rs", path
            ):
                lint = "deny" if path == "crates/checkpoint-fs/src/lib.rs" else "forbid"
                required = list(tokens(f"#![{lint}(unsafe_code)]"))
                if not any(
                    code[i:i + len(required)] == required
                    for i, token in enumerate(code)
                    if token == "#"
                ):
                    failures.append(f"{path}: missing #![{lint}(unsafe_code)]")
    for path in sorted(UNSAFE_COUNTS.keys() - seen):
        failures.append(f"{path}: unsafe allowlist entry names a missing file")
    for failure in failures:
        print(failure, file=sys.stderr)
    return bool(failures)


if __name__ == "__main__":
    sys.exit(main())
