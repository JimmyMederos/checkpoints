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
  --key-file <path>     key for sealed environment values (or the variable
                        CHECKPOINT_ENV_KEY). One rule for both: exactly 32
                        bytes are the key as they are; otherwise the text,
                        trimmed of surrounding whitespace, is decoded when
                        it is strict base64 (standard alphabet, = padding,
                        nothing else) of exactly 32 bytes; anything else is
                        a passphrase, stretched with scrypt against the
                        store's own salt. A store sealed under an older
                        reading of the same key still opens, with a warning
                        (CHECKPOINT_NO_LEGACY_KEYS=1 turns that off; see
                        docs/CLI.md).
  --help                print help for the command instead of running it.

Exit codes: 0 ok, 1 refused (nothing was changed), 2 usage error, 3 cannot
tell (verify, prove, ws status: something could not be read, or verify met a
store, head, or record with an unsupported schema), 4 store busy
(another writer held the lock for the whole --lock-timeout; nothing was
changed, run it again).";
