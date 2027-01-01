//! Archive a bounded subset of the largest ordinary artifacts under automatically
//! detected roots. No custom exclusions, whole directory removals or link traversal.
use super::*;
use checkpoint_format::Sha256;

pub fn valid_path(rel: &str, size: u64, mode: u32) -> bool {
    (1 << 20..=MAX).contains(&size)
        && mode <= 0o777
        && mode & 0o402 == 0o400
        && rel.len() <= 1024
        && rel.contains('/')
        && rel.split('/').count() <= 32
        && checkpoint_fs::validate_rel_path(rel).is_ok()
        && rel.split('/').all(|part| {
            !crate::observe::is_metadata_name(part)
                && !part.eq_ignore_ascii_case(".checkpoints")
                && !crate::observe::is_aside_name(part)
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-+@".contains(&b))
        })
}

pub fn member_name(source: &str) -> String {
    format!("{}.gz", sha256_hex(source.as_bytes()))
}

// Limit discovery to native binaries, object archives, Rust compiler metadata
// and WebAssembly. Headers alone never permit removing a file.
pub(super) fn header(bytes: &[u8]) -> bool {
    executable(bytes)
        || bytes.starts_with(b"!<arch>\n")
        || bytes.starts_with(b"\0asm\x01\0\0\0")
        || bytes.starts_with(b"rust\0\0\0")
}

/// While walking an excluded root, a package installation anywhere inside
/// disqualifies the entire root. Detection stops at the outermost marker,
/// so even a Cache Directory tag can hide an environment further down.
#[derive(Default)]
pub(in crate::inventory) struct Advice {
    pub(in crate::inventory) scope: Scope,
    held: bool,
    // Keep this root's top 32 separate until even the last directory has
    // been checked. A late veto must never evict an earlier root's files.
    pending: Vec<Binary>,
}

#[derive(Clone, Copy, Default)]
pub(in crate::inventory) struct Scope {
    installed: bool,
    script_output: bool,
}

impl Advice {
    pub(in crate::inventory) fn candidates(&mut self) -> Option<&mut Vec<Binary>> {
        (!self.held && !self.scope.script_output).then_some(&mut self.pending)
    }

    // Excluded roots are disjoint. The depth-first walk closes one before
    // it can enter the next, so only one pending list is ever needed.
    pub(in crate::inventory) fn finish_root(&mut self, files: &mut Vec<Binary>) {
        if self.held {
            self.pending.clear();
            self.held = false;
        } else if !self.pending.is_empty() {
            files.append(&mut self.pending);
            keep_largest(files);
        }
    }

    pub(in crate::inventory) fn enter<'a>(
        &mut self,
        prefix: &str,
        names: impl Iterator<Item = &'a str>,
        exclude: Option<usize>,
        facts: &mut Facts,
    ) {
        if self.held || self.scope.script_output {
            return;
        }
        let mut parts = prefix.trim_end_matches('/').rsplit('/');
        let directory = parts.next().unwrap_or("");
        // Cargo may consider a build script up to date after one of its
        // outputs disappears. Leave OUT_DIR and everything below it intact.
        // Support both build/<unit>/out and build/<package>/<hash>/out,
        // even inside another tool's build root (e.g. CMake).
        if directory == "out" && parts.skip(1).take(2).any(|part| part == "build") {
            self.scope.script_output = true;
            facts.archive_review_required = true;
            return;
        }
        let environment = |name: &str| {
            matches!(
                name,
                "node_modules"
                    | ".pnpm"
                    | ".yarn"
                    | "vendor"
                    | ".venv"
                    | "venv"
                    | "site-packages"
                    | "dist-packages"
                    | "__pypackages__"
                    | "conda-meta"
                    | "vcpkg_installed"
                    | "_deps"
                    | "third_party"
                    | "third-party"
                    | "3rdparty"
                    | "external"
                    | "externals"
                    | ".conan"
                    | ".conan2"
                    | ".nuget"
            )
        };
        self.scope.installed |= environment(directory)
            || names.into_iter().any(|name| {
                name == "pyvenv.cfg"
                    || (exclude.is_some()
                        && (environment(name)
                            || name == "package.json"
                            // CMake ExternalProject records completion outside
                            // the installed libraries. Removing one may not
                            // cause a subsequent build to reinstall it.
                            || name.ends_with("-prefix")
                            || name.ends_with("-stamp")
                            || name.ends_with(".node")
                            || name.ends_with(".dist-info")))
            });
        let Some(i) = exclude else { return };
        let root = &facts.excluded[i];
        // Generic caches and installed runtime layouts need individual review.
        // The custom Cargo route has its own whole-directory checks.
        let build = match root.source.as_str() {
            "cachedir-tag" => root.path.rsplit('/').next() == Some("target"),
            "cmake" | "dotnet-obj" | "tree" | "project" => true,
            _ => false,
        };
        if self.scope.installed || !build {
            self.held = true;
            facts.archive_review_required = true;
        }
    }
}

pub(in crate::inventory) fn offer(
    files: &mut Vec<Binary>,
    dir: &PlatformRootedDir,
    name: &str,
    rel: &str,
    meta: &Metadata,
) {
    let size = meta.len();
    let allocated = meta.blocks() * 512;
    let mode = meta.mode() & 0o7777;
    if !meta.is_file()
        || meta.nlink() != 1
        || allocated < 1 << 20
        || !valid_path(rel, size, mode)
        || (files.len() == 32 && allocated <= files.last().unwrap().allocated)
    {
        return;
    }
    let mut buf = [0u8; 20];
    let Ok(Some(mut f)) = dir.open_regular_file(name) else {
        return;
    };
    if f.read_exact(&mut buf).is_err() || !header(&buf) {
        return;
    }
    files.push(Binary {
        path: rel.into(),
        size,
        allocated,
        mode,
        device: meta.dev(),
        inode: meta.ino(),
        external: None,
        detected_hash: None,
    });
    keep_largest(files);
}

fn keep_largest(files: &mut Vec<Binary>) {
    files.sort_by_key(|f| std::cmp::Reverse(f.allocated));
    files.truncate(32);
}

pub(in crate::inventory) fn finish(
    tree: &Path,
    root: &PlatformRootedDir,
    facts: &mut Facts,
    digest: &mut Sha256,
) -> Result<(), String> {
    if facts.custom
        || facts.nested
        || facts.staged
        || facts.in_progress.is_some()
        || !facts.unknown.is_empty()
        || facts.untracked_excluded != 0
        || facts.excluded.iter().any(|x| x.source == "auto")
    {
        facts.binaries.clear();
        return Ok(());
    }
    let files = &mut facts.binaries;
    if files.is_empty() {
        return Ok(());
    }
    let mut remaining = 512 << 20;
    files.retain(|f| {
        if f.size <= remaining {
            remaining -= f.size;
            true
        } else {
            false
        }
    });
    let mut args = vec!["check-ignore", "--"];
    args.extend(files.iter().map(|f| f.path.as_str()));
    let ignored = evidence::run(tree, &args)?;
    if ignored
        .split(|&b| b == b'\n')
        .filter(|v| !v.is_empty())
        .ne(files.iter().map(|f| f.path.as_bytes()))
    {
        return Err("Git could not confirm ignored artifact paths".into());
    }
    digest.update(b"ckpt-detected-archive-v2\0");
    for file in files {
        let (meta, hash) = root
            .hash_file_streaming(&file.path, ByteBudget::custom("artifact", file.size))
            .map_err(|e| e.message)?
            .ok_or("artifact disappeared")?;
        if meta.bytes != file.size {
            return Err("artifact changed during preview".into());
        }
        digest.update(file.path.as_bytes());
        digest.update([0]);
        digest.update(hash.as_bytes());
        file.detected_hash = Some(hash);
    }
    Ok(())
}
