# The `ckpt` command line: exit codes and machine output

This page is the contract for scripts and agents that drive `ckpt`. `ckpt
--help` lists the verbs; this page says what comes back.

## Exit codes

| Code | Meaning | Examples |
|---|---|---|
| 0 | ok | the verb did what it was asked; `verify` INTACT; `prove` PROVED |
| 1 | refused | a typed refusal (`head/missing`, `cli/no-project`, `ws/reclaim-needs-yes`, ...); `verify` DAMAGED; `prove` NOT PROVED |
| 2 | usage error | unknown command, unknown flag, a flag with no value, wrong arguments (`cli/usage`) |
| 3 | cannot tell | `verify`/`prove`/`ws status`/`ws list` could not read something; `ws/cannot-tell` |
| 4 | store busy | `lock/timeout`: another writer held the store lock for the whole `--lock-timeout` (default 30 s; `0` = do not wait; `CKPT_LOCK_TIMEOUT`). Nothing was changed; run the command again. Retryable, unlike 1. |

A usage error (2) touches nothing. A refusal (1) is decided before the first
effect of the verb; the destructive verbs rescue before they delete, and a
reclaim that was interrupted says so and is finished by running it again. Exit
3 means the answer is unknown, not "fine": treat it as a failure to confirm.

The mapping from a refusal code to an exit code lives in one function,
`checkpoint_cli::refusal::exit_code_for`. Codes `cli/usage`,
`cli/flag-missing-value`, `cli/unknown-flag` and `cli/unknown-command` exit 2,
`ws/cannot-tell` exits 3, `lock/timeout` exits 4, every other refusal exits 1.

Every verb that takes the store lock waits for it: it retries with exponential
backoff (10 ms doubling to 500 ms, jittered) until the timeout, then refuses
`lock/timeout`. The message is one sentence naming the holder (pid and host);
`--json` adds `details.owner`, `reason`, `waited_ms`, `timeout_ms` and
`retryable: true`. A holder that died on this host is taken over at once, with
no wait; a holder on another host is never judged dead and is waited out.

## Where the store may live

On a local filesystem. The store lock is an OS lock (`flock` on Unix,
`LockFileEx` on Windows) on `<store>/lock.guard`, and those are unreliable on
network filesystems (NFS, SMB, some FUSE mounts): they may silently fail to
exclude another writer. Keep a store on a local disk; to work on one tree from
several machines, give each machine its own store.

## Usage errors

An unknown command or flag is refused in one short line with a pointer, and
the usage text is not printed:

```
$ ckpt bogus
REFUSED [cli/unknown-command] unknown command: bogus
hint: run `ckpt --help` to list the commands
$ ckpt load main --dryrun --yes
REFUSED [cli/unknown-flag] unknown flag: --dryrun
hint: did you mean --dry-run? (`ckpt --help` lists the flags)
```

A flag no verb reads is refused rather than ignored, so a misspelt
`--dry-run` can never turn a preview into a real run. `ckpt` with no command,
`ckpt help` and `ckpt --help` print the usage and exit 0.

## Plain-text refusals (no `--json`)

One line on stderr, then at most one `hint:` line:

```
REFUSED [head/missing] no head named nope
hint: re-run with --json for the details
```

The structured detail is not printed as text; `--json` carries it. Refusal
lines always go to stderr: `ws/cannot-tell` used to print its `REFUSED` line on
stdout, and now, like every other refusal, prints it on stderr and exits 3. A
refusal that has a loud consequence notice (a ceremony about to overwrite
work) prints it between the two lines.

Verbs that state their consequence before asking for `--yes` print the
measured plan on stdout first, then the refusal: `restore-files` and
`ws reclaim` print their full plan, and `load`, `take`, `overwrite` and `fork`
print the lines a dry run would (`destructive: yes`, `delete: path (N bytes)`,
`overwrite: ...`, `!! UNUSUAL ...`). `undo`/`redo` refusals print the history
to choose from, and `take` refusals the selectors that were not found. Nothing
else is printed on stdout for a refusal.

## `--json`

With `--json`, stdout holds **exactly one JSON document and nothing else**,
for every outcome of every verb, success or refusal. Human text goes to
stderr. The exit code is still set as above.

**Success** documents keep the shape each verb has always had (several are
arrays, and the shapes are pinned by the conformance corpus). They do not carry
an `ok` key; the exit code is the success signal. `ckpt help --json` prints
`{"usage": "..."}`.

**Refusal** is one envelope:

```json
{
  "ok": false,
  "code": "head/missing",
  "message": "no head named nope",
  "exit": 1,
  "details": { "name": "nope" }
}
```

- `ok` is `false` and is present on envelopes only.
- `code` is the stable refusal code; branch on this, not on `message`.
- `exit` equals the process exit code.
- `details` is the refusal's whole structured detail (never truncated), `{}`
  when there is none.
- When a verb had already produced its document before it refused (a
  `ws reclaim` plan awaiting `--yes`), that document is `details.document`.

Verdict verbs whose answer is the document itself (`verify`, `prove`,
`ws status`, `ws list`, `ws reclaim --dry-run`) print that document with exit
1 or 3 when the verdict is not a clean yes, and the envelope only when they
refuse outright. Read `exit` and the document's own `state`/`verdict` field.

A script can therefore do:

```sh
out=$(ckpt load main --yes --json 2>/dev/null); rc=$?
case $rc in
  0) ;;                                 # $out is the success document
  1|2|3) code=$(printf %s "$out" | jq -r '.code // empty') ;;
esac
```

## Which `.ckptignore` a workspace uses

`ws status`, `ws save`, `ws reclaim` and `ws list --status` all resolve the
policy the same way, once per operation, and print it:

```
policy: /work/app/.ckptignore (inherited from project)
```

1. the tree's own `.ckptignore`, if the file exists (an empty file means
   "ignore nothing");
2. else the project's `.ckptignore`, at the project root. The store does not
   record a path, so the root is the parent of a store named `.checkpoints`
   (what `ckpt init` creates), confirmed against the store: the project's
   current head must have been saved from that very directory. A store with
   no saved project, or one copied beside some other file, does not lend it;
   `policy: none (...)` says why;
3. else none, and a warning when the tree holds toolchain output (a
   `Cargo.toml` and a `target/`, a `package.json` and `node_modules/`, ...)
   that would be saved as project data.

An ignore file that exists but cannot be read is never an empty policy:
`ws status` reports cannot tell (exit 3) and `ws save`/`ws reclaim` refuse.
In `--json` documents the same facts are the `policy` object (`source`,
`file`, `inherited`, `hash`, `note`, `warning`); the registry's `policy_hash`
is the hash of the effective file. A reclaim refuses (`ws/policy-changed`) if
the policy differs from the one its plan showed, or, when resumed, from the one
recorded when it began.

## Root identity

A checkpoint records `root_id`, and `restore-files`, `load`, `take` and the
workspace policy inheritance above refuse a directory whose identity differs
(`files/root-mismatch`; `--accept-different-root` overrides it for a restore).
The identity is `r2-` plus 32 hex characters of sha256 over the canonical
path as the filesystem reports it, with no case folding: a false "same root"
must be impossible, while a false "different root" only costs the flag.
Case-insensitivity belongs to a volume, not an OS, so nothing is folded by OS.
On Windows `canonicalize` returns the on-disk casing, so case variants of one
directory agree; on macOS a variant spelling may get a different identity,
which is the safe direction (not run on either platform).

Stores written by earlier versions carry a legacy 32-hex identity that
lowercased the path, and so also named every case-variant sibling. It never
equals a current identity: a restore into any directory needs
`--accept-different-root`, and a project whose current head carries one lends
no `.ckptignore` ("saved by an older version, save the project again") until
the next save records the current identity.
