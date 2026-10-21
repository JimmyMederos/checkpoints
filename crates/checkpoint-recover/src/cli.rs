//! CLI front end: the script's Map-based argument parse, `path.resolve`
//! semantics, and the exit-code contract (0 reconstructed / listed, 1
//! something did not, 2 bad usage).
//!
//! The parse mirrors `recover.mjs:50-58` exactly: every `--key` consumes the
//! next argv element as its value UNLESS that element is itself `--`-shaped
//! (or absent), in which case the value is the string `"true"`. A repeated
//! key overwrites (Map.set). Non-`--` argv elements are ignored. Unknown
//! keys are stored and never read — tolerated, exactly like the script.

use std::path::{Component, Path, PathBuf};

use checkpoint_fs::budget::BudgetPolicy;
use checkpoint_fs::ByteBudget;

use crate::recover::{self, Outcome};
use crate::store::{self, StoreRoot};
use crate::RecoverError;

/// The parsed argv, kept as an insertion-ordered string map — all the
/// script's `args.get(...)` calls read through this.
#[derive(Debug, Clone, Default)]
pub struct Args {
    map: Vec<(String, String)>,
}

impl Args {
    pub fn get(&self, key: &str) -> Option<&str> {
        self.map
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    /// `args.get("store") ?? ".checkpoints"` — including the literal `"true"`
    /// a value-less `--store` produces (the script resolves that as a path;
    /// parity, not a typo).
    pub fn store_raw(&self) -> &str {
        self.get("store").unwrap_or(".checkpoints")
    }

    /// `args.get("ref")` — `""` is falsy in JS and handled by the caller's
    /// usage check; a value-less `--ref` yields `"true"` and is looked up as
    /// a reference literally.
    pub fn reference(&self) -> Option<&str> {
        self.get("ref")
    }

    /// `args.get("out") && args.get("out") !== "true" ? … : null` — a
    /// value-less or empty `--out` means NO output directory.
    pub fn out_raw(&self) -> Option<&str> {
        match self.get("out") {
            Some(value) if !value.is_empty() && value != "true" => Some(value),
            _ => None,
        }
    }

    /// `args.get("verify-only") === "true"`.
    pub fn verify_only(&self) -> bool {
        self.get("verify-only") == Some("true")
    }

    /// `args.get("allow-privileged-modes") === "true"` — the separately
    /// armed CL-17 override: manifest setuid/setgid bits are applied
    /// verbatim instead of stripped. The script tolerates unknown keys, so
    /// a JS run treats the flag as inert.
    pub fn allow_privileged_modes(&self) -> bool {
        self.get("allow-privileged-modes") == Some("true")
    }

    /// `args.get("list") === "true"`.
    pub fn list(&self) -> bool {
        self.get("list") == Some("true")
    }
}

/// The Map-based parse (`recover.mjs:50-58`).
pub fn parse_args(argv: &[String]) -> Args {
    let mut args = Args::default();
    let mut index = 0;
    while index < argv.len() {
        let arg = &argv[index];
        if let Some(key) = arg.strip_prefix("--") {
            let next = argv.get(index + 1);
            let value = match next {
                None => "true".to_string(),
                Some(next) if next.starts_with("--") => "true".to_string(),
                Some(next) => {
                    index += 1;
                    next.clone()
                }
            };
            // Map.set: a repeated key replaces the value.
            if let Some(entry) = args.map.iter_mut().find(|(k, _)| *k == key) {
                entry.1 = value;
            } else {
                args.map.push((key.to_string(), value));
            }
        }
        index += 1;
    }
    args
}

/// POSIX `path.resolve`: join relative input onto `cwd`, then normalize
/// lexically — `.` removed, `..` resolved by popping, duplicate separators
/// and trailing slashes gone, `/..` clamping at the root. The receipt's `out`
/// member is byte-compared against Node's rendering of this, so the
/// normalization (not just the join) is part of the contract.
pub fn resolve_path(cwd: &Path, input: &str) -> PathBuf {
    let joined = if Path::new(input).is_absolute() {
        PathBuf::from(input)
    } else {
        cwd.join(input)
    };
    let mut resolved = PathBuf::new();
    let mut rooted = false;
    for component in joined.components() {
        match component {
            Component::Prefix(prefix) => resolved.push(prefix.as_os_str()),
            Component::RootDir => {
                resolved.push(component.as_os_str());
                rooted = true;
            }
            Component::CurDir => {}
            Component::ParentDir => {
                if !resolved.pop() && !rooted {
                    resolved.push("..");
                }
            }
            Component::Normal(part) => resolved.push(part),
        }
    }
    resolved
}

/// The process entry point against the real cwd.
pub fn run(argv: &[String]) -> i32 {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
    run_from(argv, &cwd)
}

/// The operator budget policy (F-6, mirroring checkpoint-salvage): the
/// `CHECKPOINT_RS_BUDGET_OVERRIDES` environment supplies the base, and
/// `--budget role=bytes` raises named roles on top (a comma-list is one
/// value; a REPEATED `--budget` keeps the last, the parser's Map.set
/// discipline). A malformed spec — env or flag — is a loud typed refusal
/// (exit 2, usage class), never a silently ignored operator instruction.
/// The script tolerates and ignores unknown keys, so a JS run treats
/// `--budget` as inert — parity on the shared flags is untouched.
fn budget_policy(args: &Args) -> Result<BudgetPolicy, RecoverError> {
    let mut policy = BudgetPolicy::from_env().map_err(|err| RecoverError::new(err.to_string()))?;
    if let Some(spec) = args.get("budget") {
        let parsed = BudgetPolicy::parse(spec).map_err(|err| RecoverError::new(err.to_string()))?;
        for role in ByteBudget::POLICY_ROLES {
            if let Some(bytes) = parsed.override_for(role) {
                policy = policy.with_override(role, bytes);
            }
        }
    }
    Ok(policy)
}

/// The entry point with an explicit cwd (tests; `run` otherwise).
pub fn run_from(argv: &[String], cwd: &Path) -> i32 {
    let args = parse_args(argv);
    let store = resolve_path(cwd, args.store_raw());

    let policy = match budget_policy(&args) {
        Ok(policy) => policy,
        Err(err) => {
            eprintln!("{}", err.message);
            return 2;
        }
    };

    if args.list() {
        return match StoreRoot::open(&store).and_then(|root| root.list_records(&policy)) {
            Ok(rows) => {
                print!("{}", store::render_list(&rows));
                0
            }
            Err(err) => fail(&err),
        };
    }

    // `if (!ref)` — absent AND empty are both usage errors, exit 2.
    let reference = match args.reference() {
        Some(reference) if !reference.is_empty() => reference,
        _ => {
            eprintln!("need --ref <short-serial|id>   (or --list to see what is in the store)");
            return 2;
        }
    };

    let out = args.out_raw().map(|out| resolve_path(cwd, out));
    // Source/output relationship, usage class (CL-19): the cheap
    // string-level refusal, computed over SPELLING-INDEPENDENT paths (F1)
    // so a symlink-aliased `--out` or `--store` cannot slip it. `out` may
    // not exist yet (lazy acquisition); `canonical_spelling` canonicalizes
    // the deepest existing ancestor and appends the remainder lexically.
    // `recover` revalidates by ACQUIRED HANDLE IDENTITY before any effect
    // (aliases and swaps the strings cannot see); this layer is the early,
    // exit-2 answer.
    if let Some(out) = &out {
        let out = recover::canonical_spelling(out);
        let store = recover::canonical_spelling(&store);
        if out == store {
            eprintln!(
                "recover/out-is-store: the output directory {} IS the source store",
                out.display()
            );
            return 2;
        }
        if out.starts_with(&store) {
            eprintln!(
                "recover/out-inside-store: the output directory {} is inside the source store {}",
                out.display(),
                store.display()
            );
            return 2;
        }
    }
    match recover::recover(
        &store,
        reference,
        out.as_deref(),
        args.verify_only(),
        &policy,
        args.allow_privileged_modes(),
    ) {
        Ok(Outcome {
            receipt_json,
            exit_code,
            ..
        }) => {
            // The receipt plus one trailing newline.
            println!("{receipt_json}");
            // Without an output directory nothing is written. Say so on
            // stderr, where it cannot be mistaken for part of the receipt.
            if out.is_none() {
                eprintln!(
                    "dry run: nothing written, pass --out <dir> to recover the files into it"
                );
            }
            exit_code
        }
        Err(err) => fail(&err),
    }
}

/// The script's thrown-error path: message on stderr, exit 1. (Node also
/// prints a stack trace; the contract — and the JS test battery — matches on
/// the message text and the exit code, not the trace.)
fn fail(err: &RecoverError) -> i32 {
    eprintln!("{}", err.message);
    1
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn value_less_flags_are_the_string_true() {
        let args = parse_args(&argv(&["--list", "--verify-only"]));
        assert_eq!(args.get("list"), Some("true"));
        assert!(args.list());
        assert!(args.verify_only());
        assert!(args.out_raw().is_none());
    }

    #[test]
    fn a_flag_followed_by_a_flag_means_true() {
        let args = parse_args(&argv(&["--ref", "--store", "/s"]));
        assert_eq!(args.get("ref"), Some("true"));
        assert_eq!(args.get("store"), Some("/s"));
    }

    #[test]
    fn unknown_and_positional_args_are_tolerated() {
        let args = parse_args(&argv(&["stray", "--frobnicate", "x", "--ref", "ab"]));
        assert_eq!(args.get("frobnicate"), Some("x"));
        assert_eq!(args.reference(), Some("ab"));
    }

    #[test]
    fn a_repeated_key_overwrites_like_map_set() {
        let args = parse_args(&argv(&["--ref", "aa", "--ref", "bb"]));
        assert_eq!(args.reference(), Some("bb"));
    }

    #[test]
    fn out_value_less_or_empty_means_no_output() {
        assert!(parse_args(&argv(&["--out"])).out_raw().is_none());
        assert!(parse_args(&argv(&["--out", ""])).out_raw().is_none());
        assert_eq!(
            parse_args(&argv(&["--out", "rebuilt"])).out_raw(),
            Some("rebuilt")
        );
    }

    #[test]
    fn verify_only_with_a_non_true_value_is_false() {
        // `--verify-only false` — the script's === "true" discipline.
        let args = parse_args(&argv(&["--verify-only", "false"]));
        assert!(!args.verify_only());
        let args = parse_args(&argv(&["--verify-only", "true"]));
        assert!(args.verify_only());
    }

    #[test]
    fn store_defaults_to_dot_checkpoints() {
        assert_eq!(parse_args(&argv(&[])).store_raw(), ".checkpoints");
        // Parity oddity: a value-less --store resolves the literal "true".
        assert_eq!(parse_args(&argv(&["--store"])).store_raw(), "true");
    }

    #[test]
    fn resolve_path_normalizes_like_path_resolve() {
        let cwd = Path::new("/a/b");
        assert_eq!(resolve_path(cwd, "c"), PathBuf::from("/a/b/c"));
        assert_eq!(resolve_path(cwd, "../c"), PathBuf::from("/a/c"));
        assert_eq!(resolve_path(cwd, "./c/"), PathBuf::from("/a/b/c"));
        assert_eq!(resolve_path(cwd, "/x//y"), PathBuf::from("/x/y"));
        assert_eq!(resolve_path(cwd, "/.."), PathBuf::from("/"));
        assert_eq!(resolve_path(cwd, ""), PathBuf::from("/a/b"));
        assert_eq!(resolve_path(Path::new("/"), ".."), PathBuf::from("/"));
    }
}
