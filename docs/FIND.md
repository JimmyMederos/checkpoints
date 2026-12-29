# Find an earlier file on Linux

From the checkout root, search for a complete filename or an exact relative
path. The search is case sensitive. By default it reads saved names without
opening file contents.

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

## Inspect or recover just one file

Use the `--pick` command printed beside a match. For example, replace
`FIRST` and `SECOND` with the full selection IDs from the same search.

```sh
ckpt find parser.rs --all --pick FIRST
ckpt find parser.rs --all --pick FIRST --against SECOND
ckpt find parser.rs --all --pick FIRST --into "$HOME/recovered-parser"
```

Preview and comparison can reveal sensitive file contents. They are read-only.
The first command shows up to 8 KiB of text. The second compares the two
saved versions from first to second, with up to 200 rows of line changes.
Binary files and files over 256 KiB get a hash and size instead of text.
The `equal` field compares verified contents even when no line diff fits.

The third command copies just that file at its saved relative path under a
**new private directory**. For example, a match for `src/parser.rs` becomes
`$HOME/recovered-parser/src/parser.rs`. Use an existing trusted parent
outside the original project, worktree and account history. Recovery also
excludes the physical location of a symlinked state directory. Avoid symlinks
and `..` components. The copy has mode 0600, even for executables. Recovery
checks the written bytes and refuses to replace an existing destination.

Each command searches again and verifies the selected bytes. The ID binds
the source, saved path and content hash, independent of display order and
`--limit`. Keep the same query and search scope. If the save disappears or
the bytes fail verification, nothing is published. The original files, Git
index and other versions stay untouched.

## Recover a whole save

The separate `materialize`, `action recover` and `cleanup recover` commands
copy the **whole selected save** to a new directory. Change the destination
for the next copy. A split rescue match names only one part. Inspect all
parts with `ckpt ws list` before relying on it. Executables from an archive
still need your trust before you run them.

## For tools

Read `matches[].preview_argv` and `matches[].recovery_argv` as arguments,
never shell text. Append `--into NEW_DIR` to the preview array for single-file
recovery. Append `--against` and a second `matches[].pick` to compare.
The recovery array still requests the entire save.

Results with timestamps are newest first. Archives have no capture timestamp
and follow dated results. The default limit is 25, the maximum is 200.
`total` counts all observed matches before the display limit. Exit 3 and
`incomplete` signal missing evidence, busy or damaged histories, or a search
budget reached (2,048 records, two million entries, 256 action histories).
A partial result can miss newer saves. Narrow the scope and inspect `issues`.
A zero count only covers the sources searched. Files that were never saved
cannot be recovered through this command.

For `--pick`, success means the requested version or pair was verified.
A partial search elsewhere is reported separately with `search_incomplete`
and `issues`. A successful copy exits zero even in that case. Inspect
`preview_state` or `hunks_state` for display limits. Treat JSON contents as
untrusted data, including control characters.
