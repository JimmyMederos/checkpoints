//! The `ckpt help options` page.

pub(super) const OPTIONS_PAGE: &str = "\
ckpt options accepted by every command that opens a store

  --store <dir>         the store. Default: the nearest .checkpoints found by
                        walking up from here, stopping at a filesystem
                        boundary and above your home directory.
  --json                print exactly one JSON document on stdout, for every
                        outcome, success or refusal (see docs/CLI.md).
  --lock-timeout <secs> how long a command that writes waits for another
                        writer to finish (default 30; 0 = do not wait; also
                        CKPT_LOCK_TIMEOUT, the flag wins).
  --project <id>        refuse unless the store belongs to this project.
  --help                print help for the command instead of running it.

Exit codes: 0 ok, 1 refused (nothing was changed), 2 usage error, 3 cannot
tell (verify, prove, ws status: something could not be read, or verify met a
store, head, or record with an unsupported schema), 4 store busy
(another writer held the lock for the whole --lock-timeout; nothing was
changed, run it again).";
