//! What a checkout of one commit consists of: resolving a revision to a
//! commit, the commit's tree as `(path, mode, blob id)` rows, and the blobs.
//!
//! The reader for `ckpt ws new`, which imports a commit's tree into a
//! checkpoint store instead of running `git checkout`. Everything here keeps
//! the crate's guarantees: read-only, nothing executed, every object
//! verified against its id, every refusal typed. Revisions are deliberately
//! narrow (a full object id, `HEAD`, a full ref name, or a short name under
//! git's own lookup order); anything else (`HEAD~2`, an abbreviated id, a
//! pseudo-ref such as `FETCH_HEAD`) is [`Reason::Unsupported`], so the caller
//! asks git instead of getting a guess.

use crate::error::{ct, CannotTell, Reason, Result};
use crate::hash::Oid;
use crate::objects::walk_tree;
use crate::odb::Kind;
use crate::refs::valid_refname;
use crate::repo::GitRepo;

/// How many annotated tags one revision may be wrapped in before it reaches
/// a commit (git itself has no fixed limit; a chain longer than this is
/// refused, never followed forever).
const MAX_TAG_DEPTH: usize = 64;

/// One non-directory entry of a commit's tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeRow {
    /// The full path, `/`-separated, exactly as stored (bytes: git paths are
    /// not required to be UTF-8).
    pub path: Vec<u8>,
    /// The git mode: `0o100644`, `0o100755`, `0o120000` (symlink) or
    /// `0o160000` (gitlink). Other modes are refused while the tree is read.
    pub mode: u32,
    pub oid: Oid,
}

/// git's mode for a regular file.
pub const MODE_FILE: u32 = crate::objects::MODE_FILE;
/// git's mode for an executable file.
pub const MODE_EXEC: u32 = crate::objects::MODE_EXEC;
/// git's mode for a symbolic link (the blob is the link target).
pub const MODE_LINK: u32 = crate::objects::MODE_LINK;
/// git's mode for a gitlink (a submodule commit; no blob).
pub const MODE_GITLINK: u32 = crate::objects::MODE_GITLINK;

fn unsupported(what: impl Into<String>) -> CannotTell {
    CannotTell::new(Reason::Unsupported, what.into())
}

impl GitRepo {
    /// The commit `rev` names, or `None` when it names nothing.
    ///
    /// Understood: a full 40-hex object id, `HEAD` (and `@`), a full ref name
    /// (`refs/...`), and a short name looked up in git's order (`refs/<n>`,
    /// `refs/tags/<n>`, `refs/heads/<n>`, `refs/remotes/<n>`,
    /// `refs/remotes/<n>/HEAD`). Annotated tags are peeled. A name that
    /// resolves to something that is not a commit refuses
    /// [`Reason::Unsupported`]; so does every
    /// other syntax is [`Reason::Unsupported`] (ask git).
    pub fn resolve_commit(&self, rev: &str) -> Result<Option<Oid>> {
        let b = self.budget();
        self.check_replace(&b)?;
        let named = if rev.len() == 40 && rev.bytes().all(|c| c.is_ascii_hexdigit()) {
            let oid = Oid::from_hex(rev.to_ascii_lowercase().as_bytes())
                .ok_or_else(|| unsupported("an object id that does not parse"))?;
            if !self.odb.has(&oid, &b)? {
                return Ok(None);
            }
            Some(oid)
        } else if rev == "HEAD" || rev == "@" {
            self.refs_store().head(&b)?.oid
        } else if rev.starts_with("refs/") {
            if !valid_refname(rev) {
                return Err(unsupported(format!("{rev:?} is not a ref name")));
            }
            self.lookup_ref(rev, &b)?
        } else {
            if rev.is_empty()
                || rev.starts_with('-')
                || rev
                    .chars()
                    .any(|c| matches!(c, '~' | '^' | ':' | '@' | '{'))
            {
                return Err(unsupported(format!(
                    "{rev:?} is revision syntax this reader does not evaluate"
                )));
            }
            // git's first rule is `$GIT_DIR/<name>` itself: a pseudo-ref
            // (`ORIG_HEAD`, `FETCH_HEAD`, `MERGE_HEAD`, ...) or any file of
            // that name there shadows every branch and tag. This reader does
            // not read those (FETCH_HEAD has its own format): git answers.
            let pseudo = rev
                .bytes()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == b'_')
                && rev.bytes().any(|c| c.is_ascii_uppercase());
            if pseudo
                || !matches!(self.git_dir.meta(rev), Ok(None))
                || !matches!(self.common.meta(rev), Ok(None))
            {
                return Err(unsupported(format!(
                    "{rev:?} names (or may name) a file in the git directory, which git \
                     looks at before any ref"
                )));
            }
            let mut found = None;
            for (prefix, suffix) in [
                ("refs/", ""),
                ("refs/tags/", ""),
                ("refs/heads/", ""),
                ("refs/remotes/", ""),
                ("refs/remotes/", "/HEAD"),
            ] {
                let name = format!("{prefix}{rev}{suffix}");
                if !valid_refname(&name) {
                    return Err(unsupported(format!("{rev:?} is not a ref name")));
                }
                if let Some(oid) = self.lookup_ref(&name, &b)? {
                    found = Some(oid);
                    break;
                }
            }
            if found.is_none() && rev.bytes().all(|c| c.is_ascii_hexdigit()) {
                // An abbreviated object id: git searches every object for
                // the prefix; this reader does not.
                return Err(unsupported(format!(
                    "{rev:?} may be an abbreviated object id"
                )));
            }
            found
        };
        let Some(mut oid) = named else {
            return Ok(None);
        };
        for _ in 0..MAX_TAG_DEPTH {
            b.tick()?;
            let object = self.odb.read(&oid, &b)?;
            match object.kind {
                Kind::Commit => {
                    crate::objects::parse_commit(&object.data, &b)?;
                    return Ok(Some(oid));
                }
                Kind::Tag => {
                    let (target, _) = crate::objects::parse_tag(&object.data)?;
                    oid = target;
                }
                other => {
                    return Err(unsupported(format!(
                        "{rev:?} names a {}, not a commit",
                        other.name()
                    )))
                }
            }
        }
        ct(
            Reason::Cycle,
            format!("{rev:?} is wrapped in more than {MAX_TAG_DEPTH} tags"),
        )
    }

    /// The root tree of `commit` (which must be a commit).
    pub fn commit_tree(&self, commit: &Oid) -> Result<Oid> {
        let b = self.budget();
        let object = self.odb.read(commit, &b)?;
        if object.kind != Kind::Commit {
            return ct(
                Reason::CorruptObject,
                format!("{commit} is a {}, not a commit", object.kind.name()),
            );
        }
        Ok(crate::objects::parse_commit(&object.data, &b)?.tree)
    }

    /// Every non-directory entry of `tree`, in git's index order (byte order
    /// of the full path), each passed to `visit` as it is read. The whole
    /// tree is validated (names, modes, order, nesting) before success is
    /// returned, so a caller must not act on rows until this returns `Ok`.
    pub fn visit_tree(
        &self,
        tree: &Oid,
        visit: &mut dyn FnMut(TreeRow) -> Result<()>,
    ) -> Result<()> {
        let b = self.budget();
        walk_tree(
            &self.odb,
            tree,
            &b,
            &mut |_, _| false,
            &mut |path, mode, oid| {
                visit(TreeRow {
                    path: path.to_vec(),
                    mode,
                    oid,
                })
            },
        )
    }

    /// The bytes of the blob `oid`, verified against the id. A blob larger
    /// than [`crate::Limits::max_object`] refuses [`Reason::BudgetSize`].
    pub fn read_blob(&self, oid: &Oid) -> Result<Vec<u8>> {
        let b = self.budget();
        let object = self.odb.read(oid, &b)?;
        if object.kind != Kind::Blob {
            return ct(
                Reason::CorruptObject,
                format!("{oid} is a {}, not a blob", object.kind.name()),
            );
        }
        Ok(object.data.to_vec())
    }
}
