//! Trusted holder-scan helper path resolution (Linux).
//!
//! Resolves the configured `ckpt-holder-scan` path component by component from
//! `/`, checking every traversed directory and followed symlink before handing
//! the fully resolved path to `sudo`.

#[cfg(target_os = "linux")]
use std::path::Path;
use std::path::PathBuf;

/// Where `ckpt-holder-scan` (crates/checkpoint-holder-scan) is installed
/// unless `CKPT_HOLDER_SCAN` names another path.
pub const HOLDER_SCAN_PATH: &str = "/usr/local/libexec/ckpt-holder-scan";

/// The configured holder-scan helper, if it is safe to hand to sudo: an
/// absolute path whose file name is `ckpt-holder-scan`, resolved component by
/// component from `/` (capped at 40 symlink hops) with every traversed
/// directory owned by root and writable by neither group nor others, every
/// followed symlink owned by root, and the resolved final `ckpt-holder-scan`
/// a regular file owned by root that neither group nor others can write. A
/// helper the user could replace would be a way to run anything as root, and
/// any other root-owned program (a shell, an interpreter) handed pids as
/// arguments would do something else entirely, so one that fails these checks
/// is not used and the scan stays cannot tell. Returns the fully resolved
/// path so `sudo` does not re-resolve symlinks after the check.
#[cfg(target_os = "linux")]
pub(super) fn trusted_helper() -> Result<PathBuf, String> {
    trusted_helper_at(configured_helper())
}

/// `CKPT_HOLDER_SCAN` when set, otherwise [`HOLDER_SCAN_PATH`].
pub(super) fn configured_helper() -> PathBuf {
    std::env::var_os("CKPT_HOLDER_SCAN")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(HOLDER_SCAN_PATH))
}

/// The helper path that setup instructions and the sudoers rule should name:
/// the path `sudo` will be handed. Once the configured helper passes the
/// trust check that is its fully resolved path; before it is installed, the
/// configured path as written.
pub fn holder_scan_rule_path() -> PathBuf {
    #[cfg(target_os = "linux")]
    if let Ok(resolved) = trusted_helper() {
        return resolved;
    }
    configured_helper()
}

/// Linux `MAXSYMLINKS` / `SYMLOOP_MAX` hop budget during helper resolution.
#[cfg(target_os = "linux")]
const MAX_HELPER_SYMLINK_HOPS: usize = 40;

#[cfg(target_os = "linux")]
fn real_owner_and_mode(_path: &Path, meta: &std::fs::Metadata) -> (u32, u32) {
    use std::os::unix::fs::MetadataExt;
    (meta.uid(), meta.mode())
}

#[cfg(target_os = "linux")]
fn is_root_owned(uid: u32) -> bool {
    uid == 0
}

#[cfg(target_os = "linux")]
fn is_root_owned_and_protected(uid: u32, mode: u32) -> bool {
    is_root_owned(uid) && mode & 0o022 == 0
}

#[cfg(target_os = "linux")]
fn holder_scan_metadata(path: &Path) -> Result<std::fs::Metadata, String> {
    std::fs::symlink_metadata(path)
        .map_err(|err| format!("cannot inspect holder-scan path {}: {err}", path.display()))
}

#[cfg(target_os = "linux")]
enum PathStep {
    Root,
    CurDir,
    ParentDir,
    Normal(std::ffi::OsString),
}

#[cfg(target_os = "linux")]
fn path_steps(path: &Path) -> Result<Vec<PathStep>, String> {
    let mut steps = Vec::new();
    for component in path.components() {
        match component {
            std::path::Component::RootDir => steps.push(PathStep::Root),
            std::path::Component::CurDir => steps.push(PathStep::CurDir),
            std::path::Component::ParentDir => steps.push(PathStep::ParentDir),
            std::path::Component::Normal(part) => {
                steps.push(PathStep::Normal(part.to_os_string()));
            }
            std::path::Component::Prefix(_) => {
                return Err(format!("unsupported path prefix in {}", path.display()));
            }
        }
    }
    Ok(steps)
}

#[cfg(target_os = "linux")]
fn check_trusted_dir(
    dir: &Path,
    requested: &Path,
    owner_and_mode: &impl Fn(&Path, &std::fs::Metadata) -> (u32, u32),
) -> Result<(), String> {
    let meta = std::fs::symlink_metadata(dir).map_err(|err| {
        format!(
            "cannot inspect holder-scan path {} (while resolving {}): {err}",
            dir.display(),
            requested.display()
        )
    })?;
    let (uid, mode) = owner_and_mode(dir, &meta);
    if meta.file_type().is_dir() && is_root_owned_and_protected(uid, mode) {
        Ok(())
    } else {
        Err(format!(
            "holder-scan parent {} (while resolving {}) must be a root-owned directory with no group or other write access",
            dir.display(),
            requested.display()
        ))
    }
}

#[cfg(target_os = "linux")]
fn trusted_helper_at(path: PathBuf) -> Result<PathBuf, String> {
    trusted_helper_with(path, real_owner_and_mode)
}

#[cfg(target_os = "linux")]
fn trusted_helper_with(
    path: PathBuf,
    owner_and_mode: impl Fn(&Path, &std::fs::Metadata) -> (u32, u32),
) -> Result<PathBuf, String> {
    use std::collections::VecDeque;
    use std::os::unix::ffi::OsStrExt;

    let raw = path.as_os_str().as_bytes();
    if !path.is_absolute()
        || raw.ends_with(b"/")
        || raw.ends_with(b"/.")
        || path.file_name() != Some(std::ffi::OsStr::new("ckpt-holder-scan"))
    {
        return Err(format!(
            "holder-scan helper {} must be an absolute path named ckpt-holder-scan",
            path.display()
        ));
    }
    let Some(parent) = path.parent() else {
        return Err(format!(
            "holder-scan helper {} must be an absolute path named ckpt-holder-scan",
            path.display()
        ));
    };

    let mut resolved = PathBuf::from("/");
    check_trusted_dir(&resolved, &path, &owner_and_mode)?;

    let mut remaining: VecDeque<PathStep> = path_steps(parent)?.into();
    let mut hops: usize = 0;

    while let Some(step) = remaining.pop_front() {
        match step {
            PathStep::Root => {
                resolved = PathBuf::from("/");
                check_trusted_dir(&resolved, &path, &owner_and_mode)?;
            }
            PathStep::CurDir => {}
            PathStep::ParentDir => {
                if resolved != Path::new("/") {
                    resolved.pop();
                }
                check_trusted_dir(&resolved, &path, &owner_and_mode)?;
            }
            PathStep::Normal(part) => {
                let candidate = resolved.join(&part);
                let meta = std::fs::symlink_metadata(&candidate).map_err(|err| {
                    format!(
                        "cannot inspect holder-scan path {} (while resolving {}): {err}",
                        candidate.display(),
                        path.display()
                    )
                })?;
                let (uid, mode) = owner_and_mode(&candidate, &meta);
                if meta.file_type().is_symlink() {
                    if !is_root_owned(uid) {
                        return Err(format!(
                            "holder-scan symlink {} (while resolving {}) must be owned by root",
                            candidate.display(),
                            path.display()
                        ));
                    }
                    hops += 1;
                    if hops > MAX_HELPER_SYMLINK_HOPS {
                        return Err(format!(
                            "too many symbolic links at {} (while resolving {})",
                            candidate.display(),
                            path.display()
                        ));
                    }
                    let target = std::fs::read_link(&candidate).map_err(|err| {
                        format!(
                            "cannot read holder-scan symlink {} (while resolving {}): {err}",
                            candidate.display(),
                            path.display()
                        )
                    })?;
                    let target_steps = path_steps(&target)?;
                    for step in target_steps.into_iter().rev() {
                        remaining.push_front(step);
                    }
                } else if meta.file_type().is_dir() && is_root_owned_and_protected(uid, mode) {
                    resolved = candidate;
                } else {
                    return Err(format!(
                        "holder-scan parent {} (while resolving {}) must be a root-owned directory with no group or other write access",
                        candidate.display(),
                        path.display()
                    ));
                }
            }
        }
    }

    let helper = resolved.join("ckpt-holder-scan");
    let meta = holder_scan_metadata(&helper).map_err(|err| {
        if helper == path {
            err
        } else {
            format!("{err} (resolved from {})", path.display())
        }
    })?;
    let (uid, mode) = owner_and_mode(&helper, &meta);
    if meta.file_type().is_file() && is_root_owned_and_protected(uid, mode) {
        Ok(helper)
    } else if helper == path {
        Err(format!(
            "holder-scan helper {} must be a root-owned regular file with no group or other write access",
            helper.display()
        ))
    } else {
        Err(format!(
            "holder-scan helper {} (resolved from {}) must be a root-owned regular file with no group or other write access",
            helper.display(),
            path.display()
        ))
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::activity::tests::scratch;

    fn chmod(path: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    fn mkdir_755(path: &Path) {
        std::fs::create_dir_all(path).unwrap();
        chmod(path, 0o755);
    }

    fn simulated_root(root: &Path) -> impl Fn(&Path, &std::fs::Metadata) -> (u32, u32) + '_ {
        use std::os::unix::fs::MetadataExt;
        move |path, meta| {
            if root.starts_with(path) {
                (0, 0o755)
            } else {
                (0, meta.mode())
            }
        }
    }

    fn simulated_root_except<'a>(
        root: &'a Path,
        non_root: &'a Path,
    ) -> impl Fn(&Path, &std::fs::Metadata) -> (u32, u32) + 'a {
        use std::os::unix::fs::MetadataExt;
        move |path, meta| {
            if root.starts_with(path) {
                (0, 0o755)
            } else if path == non_root {
                (1000, meta.mode())
            } else {
                (0, meta.mode())
            }
        }
    }

    #[test]
    fn only_a_root_owned_ckpt_holder_scan_under_root_owned_directories_is_used() {
        // Root-owned and unwritable all the way up, but not the helper's name:
        // a shell or an interpreter given pids would do something else.
        assert!(trusted_helper_at(PathBuf::from("/etc/passwd")).is_err());
        // The right name in a directory the user owns: replaceable, never used.
        let dir = scratch("helper");
        let own = dir.join("ckpt-holder-scan");
        std::fs::write(&own, b"#!/bin/sh\n").unwrap();
        assert!(trusted_helper_at(own).is_err());
        // A relative path, a missing file and a symlink are never used.
        assert!(trusted_helper_at(PathBuf::from("ckpt-holder-scan")).is_err());
        assert!(trusted_helper_at(dir.join("missing")).is_err());
        let link_dir = dir.join("bin");
        std::fs::create_dir_all(&link_dir).unwrap();
        std::os::unix::fs::symlink("/etc/passwd", link_dir.join("ckpt-holder-scan")).unwrap();
        assert!(trusted_helper_at(link_dir.join("ckpt-holder-scan")).is_err());
        // Installed for real (root-owned, under root-owned directories): used
        // and returned fully resolved.
        let installed = PathBuf::from(HOLDER_SCAN_PATH);
        if std::fs::symlink_metadata(&installed).is_ok() {
            assert_eq!(
                trusted_helper_at(installed.clone()),
                Ok(installed.canonicalize().unwrap())
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn helper_parent_refusal_names_the_directory() {
        let dir = scratch("helper-parent");
        let parent = dir.join("writable");
        mkdir_755(&parent);
        let helper = parent.join("ckpt-holder-scan");
        std::fs::write(&helper, b"#!/bin/sh\n").unwrap();
        chmod(&helper, 0o755);

        // With simulated root ownership everywhere, 0o755 passes, so each
        // refusal below isolates the `mode & 0o022 == 0` check on its own.
        assert_eq!(
            trusted_helper_with(helper.clone(), simulated_root(&dir)),
            Ok(helper.clone())
        );

        for mode in [0o775, 0o757, 0o2775, 0o777] {
            chmod(&parent, mode);
            let why = trusted_helper_with(helper.clone(), simulated_root(&dir)).unwrap_err();
            assert!(
                why.starts_with(&format!("holder-scan parent {} ", parent.display())),
                "mode {mode:o}: {why}"
            );
            assert!(why.contains("no group or other write access"), "{why}");
        }

        // Also isolate the mode bit on the helper file itself.
        chmod(&parent, 0o755);
        for mode in [0o775, 0o757] {
            chmod(&helper, mode);
            let why = trusted_helper_with(helper.clone(), simulated_root(&dir)).unwrap_err();
            assert!(
                why.starts_with(&format!("holder-scan helper {} ", helper.display())),
                "mode {mode:o}: {why}"
            );
            assert!(why.contains("no group or other write access"), "{why}");
        }
        chmod(&helper, 0o755);
        assert_eq!(
            trusted_helper_with(helper.clone(), simulated_root(&dir)),
            Ok(helper)
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn trusted_helper_checks_directories_traversed_through_symlink_chains_and_returns_resolved() {
        let root = scratch("helper-symlinks");
        let safe = root.join("safe");
        let gw = root.join("gw");
        let gw_sub = gw.join("sub");
        let usr = root.join("usr");
        let local = usr.join("local");
        let libexec = local.join("libexec");
        for d in [&safe, &gw, &gw_sub, &usr, &local, &libexec] {
            mkdir_755(d);
        }
        let real_helper = libexec.join("ckpt-holder-scan");
        std::fs::write(&real_helper, b"#!/bin/sh\n").unwrap();
        chmod(&real_helper, 0o755);

        // Shape (a): /safe/link1 -> /gw/link2 -> /usr/local/libexec
        let gw_link2 = gw.join("link2");
        std::os::unix::fs::symlink(&libexec, &gw_link2).unwrap();
        let safe_link1 = safe.join("link1");
        std::os::unix::fs::symlink(&gw_link2, &safe_link1).unwrap();
        let shape_a = safe_link1.join("ckpt-holder-scan");

        // Shape (b): /safe/to_gw -> /gw, plus /gw/link2 -> /usr/local/libexec
        let safe_to_gw = safe.join("to_gw");
        std::os::unix::fs::symlink(&gw, &safe_to_gw).unwrap();
        let shape_b = safe_to_gw.join("link2").join("ckpt-holder-scan");

        // Shape (c): /safe/dotdot -> /gw/sub/../../usr/local/libexec
        let safe_dotdot = safe.join("dotdot");
        std::os::unix::fs::symlink(gw_sub.join("../../usr/local/libexec"), &safe_dotdot).unwrap();
        let shape_c = safe_dotdot.join("ckpt-holder-scan");

        // Extra shape: `..` in the input path after a symlink resolves against
        // the resolved path (`/gw/sub`), not the lexical path (`/safe/to_gw_sub`).
        let safe_to_gw_sub = safe.join("to_gw_sub");
        std::os::unix::fs::symlink(&gw_sub, &safe_to_gw_sub).unwrap();
        let shape_resolved_dotdot = safe_to_gw_sub.join("../../usr/local/libexec/ckpt-holder-scan");

        let shapes = [
            ("a", &shape_a),
            ("b", &shape_b),
            ("c", &shape_c),
            ("resolved-dotdot", &shape_resolved_dotdot),
        ];

        // Positive control: when every traversed directory is root-owned 0o755,
        // every shape succeeds and returns the fully resolved helper path.
        for (label, path) in shapes {
            assert_eq!(
                trusted_helper_with(path.clone(), simulated_root(&root)),
                Ok(real_helper.clone()),
                "shape {label} should return resolved path"
            );
        }

        // Writable `/gw` (group-writable and world-writable): every shape must
        // refuse and name `/gw` as the failing parent.
        for mode in [0o775, 0o777] {
            chmod(&gw, mode);
            for (label, path) in shapes {
                let why = trusted_helper_with(path.clone(), simulated_root(&root)).unwrap_err();
                assert!(
                    why.starts_with(&format!("holder-scan parent {} ", gw.display())),
                    "shape {label} mode {mode:o}: {why}"
                );
            }
        }
        chmod(&gw, 0o755);

        // Non-root-owned `/gw` (even at mode 0o755): every shape must refuse
        // and name `/gw`.
        for (label, path) in shapes {
            let why =
                trusted_helper_with(path.clone(), simulated_root_except(&root, &gw)).unwrap_err();
            assert!(
                why.starts_with(&format!("holder-scan parent {} ", gw.display())),
                "shape {label} non-root /gw: {why}"
            );
        }

        // Shape (c) also traverses `/gw/sub` before `..`: writable `/gw/sub`
        // must be caught and named.
        chmod(&gw_sub, 0o775);
        let why = trusted_helper_with(shape_c.clone(), simulated_root(&root)).unwrap_err();
        assert!(
            why.starts_with(&format!("holder-scan parent {} ", gw_sub.display())),
            "shape c writable /gw/sub: {why}"
        );
        chmod(&gw_sub, 0o755);

        // A non-root-owned symlink along the chain must be refused and named.
        let why = trusted_helper_with(shape_a.clone(), simulated_root_except(&root, &gw_link2))
            .unwrap_err();
        assert!(
            why.starts_with(&format!("holder-scan symlink {} ", gw_link2.display())),
            "non-root symlink: {why}"
        );

        // A symlink at the final component is refused even when root-owned.
        let final_link = safe.join("ckpt-holder-scan");
        std::os::unix::fs::symlink(&real_helper, &final_link).unwrap();
        let why = trusted_helper_with(final_link.clone(), simulated_root(&root)).unwrap_err();
        assert!(
            why.starts_with(&format!("holder-scan helper {} ", final_link.display())),
            "final symlink: {why}"
        );

        // A symlink cycle hits the hop limit and names the link.
        let loop_a = safe.join("loop_a");
        let loop_b = safe.join("loop_b");
        std::os::unix::fs::symlink(&loop_b, &loop_a).unwrap();
        std::os::unix::fs::symlink(&loop_a, &loop_b).unwrap();
        let why = trusted_helper_with(loop_a.join("ckpt-holder-scan"), simulated_root(&root))
            .unwrap_err();
        assert!(why.contains("too many symbolic links"), "{why}");
        assert!(
            why.contains(&loop_a.display().to_string())
                || why.contains(&loop_b.display().to_string()),
            "{why}"
        );

        // Exact symlink hop boundary: 40 hops succeeds, 41 hops fails.
        let mut target = libexec.clone();
        for i in 1..=MAX_HELPER_SYMLINK_HOPS + 1 {
            let link = safe.join(format!("hop_{i}"));
            std::os::unix::fs::symlink(&target, &link).unwrap();
            target = link;
        }
        assert_eq!(
            trusted_helper_with(
                safe.join(format!("hop_{MAX_HELPER_SYMLINK_HOPS}"))
                    .join("ckpt-holder-scan"),
                simulated_root(&root)
            ),
            Ok(real_helper.clone())
        );
        let hop_41 = safe.join(format!("hop_{}", MAX_HELPER_SYMLINK_HOPS + 1));
        let why = trusted_helper_with(hop_41.join("ckpt-holder-scan"), simulated_root(&root))
            .unwrap_err();
        assert!(why.contains("too many symbolic links"), "{why}");

        std::fs::remove_dir_all(&root).unwrap();
    }
}
