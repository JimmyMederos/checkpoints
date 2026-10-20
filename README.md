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
cargo build --release -p checkpoint-cli      # binary: target/release/checkpoint-rs
cargo test --workspace
```

## Quick tour

```sh
checkpoint-rs init --project my-app
checkpoint-rs save --files --root .
checkpoint-rs heads
checkpoint-rs diff --detail hunks           # what changed since the save
checkpoint-rs restore-files --dry-run       # ALWAYS FIRST: the measured delete set
checkpoint-rs restore-files --yes           # rescues the current tree, then restores
checkpoint-rs verify                        # INTACT / DAMAGED / CANNOT TELL
checkpoint-rs prove                         # rehearses a real restore into scratch
```

Run `checkpoint-rs --help` for every verb.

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
| `checkpoint-verbs` | load, take, rescue composition |
| `checkpoint-restore` | restore facade |
| `checkpoint-cli` | the `checkpoint-rs` binary |
| `checkpoint-salvage` | independent store scan and reconstruction |
| `checkpoint-recover` | engine-independent file recovery |
| `checkpoint-conformance` | golden fixture stores and conformance tests |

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
