# Find an earlier file on Linux

From the checkout root, search for a complete filename or an exact relative
path. The search is case sensitive. It reads saved names, never file contents.

```sh
ckpt find parser.rs
ckpt find src/parser.rs --root /original/checkout --json
ckpt find parser.rs --all --limit 50
```

The default search includes action receipts for that checkout, its local
`.checkpoints` store, and the primary Git checkout's store and output archives.
The project store includes saves from removed worktrees and workspace rescues.
Use `--root` with the original absolute path to look up actions after a checkout
disappears. Use `--all` to search registered projects and all private action
histories on this account, including those from unregistered folders. Keep
results private. Names and paths can reveal what you worked on.

Each match names a save containing a regular file, even if an action left
that file unchanged. Compare hashes to distinguish versions. A match does
not prove the action changed that file or that the underlying bytes are still
available. No new index, lock file or background service is installed.

Review a match before using its recovery command. Each command copies the
**whole selected save** to a new directory. Change the destination for the
next copy. The existing recovery tools check the bytes and refuse to replace
an existing directory. A split rescue match names only one part. Inspect
all parts with `ckpt ws list` before relying on it. Executables from an
archive still need your trust before you run them.

For tools, read `matches[].recovery_argv` as arguments, never shell text.
Results with timestamps are newest first. Archives have no capture timestamp
and follow dated results. The default limit is 25, the maximum is 200.
`total` counts all observed matches before the display limit. Exit 3 and
`incomplete` signal missing evidence, busy or damaged histories, or a search
budget reached (2,048 records, two million entries, 256 action histories).
A partial result can miss newer saves. Narrow the scope and inspect `issues`.
A zero count only covers the sources searched. Files that were never saved
cannot be recovered through this command.
