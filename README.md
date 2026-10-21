# Checkpoints

Content-addressed save points for a whole project directory: **immutable
records, movable heads, typed lanes.**

Checkpoints is not a git replacement and not a git companion. Git is for the
code you publish. Checkpoints is for the *project*: the code, plus the internal
docs, reports, plans and notes that belong to the work but should never land in
a public repository. Take a save point of the whole tree, travel back to any
one, fork a line, or pull a few files out of another line — and every
destructive step states its consequence and rescues your current tree first.

## Status

Pre-release. The engine, CLI and recovery tools are implemented and tested on
Linux; Windows has a rooted-filesystem backend with partial execution evidence;
macOS is not yet supported (it refuses with a typed error). The on-disk format
is `v1` and may evolve before a first release.

## Build

```sh
cargo build --release -p checkpoint-cli      # binary: target/release/ckpt
cargo test --workspace
```

## Where to keep a store

A store must be on a local filesystem: its lock is an OS file lock
(`flock` / `LockFileEx`), which network filesystems do not honour reliably.
See `docs/CLI.md`.

## Quick tour

```sh
ckpt init --project my-app
ckpt save --files --root .         # writes nothing if the tree matches the head
ckpt heads
ckpt diff --detail hunks           # what changed since the save
ckpt ws status                     # what is valuable here, and is it saved
ckpt ws adopt ../agent-tree        # register a worktree or clone (writes only a marker)
ckpt ws list                       # every registered workspace; vanished ones show MISSING
ckpt restore-files --dry-run       # ALWAYS FIRST: the measured delete set
ckpt restore-files --yes           # rescues the current tree, then restores
ckpt verify                        # INTACT / DAMAGED / CANNOT TELL
ckpt prove                         # rehearses a real restore into scratch
```

Run `ckpt --help` for every verb. Exit codes, `--json` output and the
refusal envelope are specified in [`docs/CLI.md`](docs/CLI.md).

## Principles

- **Rescue before destroy.** `load`, `overwrite`, `take` and `restore-files`
  capture the current tree onto its own head before the first write or unlink.
- **Consequence first.** Destructive verbs print what they will delete or
  overwrite, in bytes and paths, and refuse without `--yes`. `--dry-run` touches
  nothing.
- **Three answers, never two.** `verify` and `prove` report intact, damaged, or
  cannot-tell; an unread object is never reported as fine.
- **Manifest authority stops at what you typed.** A whole-tree restore makes
  the tree match the checkpoint; `take` only ever writes the paths you named.
- **Rooted filesystem authority.** All effects are handle-relative and never
  follow links out of the project root.
- **Independent recovery.** `checkpoint-recover` rebuilds files from a store
  without the engine.

## Layout

| Crate | Role |
|---|---|
| `checkpoint-format` | canonical bytes, ids, schemas, refusal taxonomy |
| `checkpoint-fs` | rooted, no-follow, bounded filesystem authority |
| `checkpoint-cas` | verified content-addressed reads |
| `checkpoint-history` | records, heads, journal, graph, reachability, lanes |
| `checkpoint-capture` | FILES / STATE capture, ignore rules |
| `checkpoint-reconcile` | the shared tree planner and restore executor |
| `checkpoint-integrity` | verify, prove, sealed ENV envelopes |
| `checkpoint-store` | the single write authority: save, heads, journal, lock, GC |
| `checkpoint-diff` | checkpoint and tree diffs |
| `checkpoint-workspace` | content classes, git facts, `ws status`, the workspace registry (`ws adopt`, `ws list`), the starter `.ckptignore` |
| `checkpoint-verbs` | load, take, rescue composition |
| `checkpoint-restore` | restore facade |
| `checkpoint-cli` | the `ckpt` binary |
| `checkpoint-salvage` | independent store scan and reconstruction |
| `checkpoint-recover` | engine-independent file recovery |
| `checkpoint-conformance` | golden fixture stores and conformance tests |

Safety case: [`docs/HAZARDS.md`](docs/HAZARDS.md) lists every known way a command
could lose data, what prevents it, and the test that proves it.

Design references: [`docs/FS-THREAT-MODEL.md`](docs/FS-THREAT-MODEL.md),
[`docs/VALID-V1-STORE.md`](docs/VALID-V1-STORE.md),
[`docs/DEPENDENCY_POLICY.md`](docs/DEPENDENCY_POLICY.md).

## History

This engine began as a Rust rebuild of an earlier JavaScript implementation and
was certified against it as a byte-compatible oracle. That implementation is
retired; this repository is now the product. Tests that ran differentially
against the old engine are marked `#[ignore]` and only run when
`CHECKPOINT_JS_ORACLE` points at a copy of it.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT) at your option.
