//! Where a workspace may be: no root of a volume, no home, nothing of the
//! system's, of ckpt's own, or around the store.

use super::*;

/// The root of a volume is everything on it, whatever leads to it: a drive, a
/// folder a volume is mounted in, or a `subst` drive of either.
pub(super) fn not_a_volume(tree: &Path) -> Result<(), CheckpointError> {
    let shown = tree.display();
    match checkpoint_fs::windows_is_volume_root(tree) {
        Ok(false) => Ok(()),
        Ok(true) => Err(no(
            "ws/adopt-drive-root",
            tree,
            format!("{shown} is the root of a volume, with everything on it"),
        )),
        Err(err) => {
            // A network share is no volume to ask, which this says better.
            checkpoint_fs::windows_no_bind_link_on_the_way(tree)?;
            Err(no(
                "ws/cannot-tell",
                tree,
                format!("whether {shown} is the root of a volume cannot be told ({err})"),
            ))
        }
    }
}

/// [`checkpoint_fs::windows_system_folders`], asked once.
pub(super) fn system_folders(tree: &Path) -> Result<SystemFolders, CheckpointError> {
    checkpoint_fs::windows_system_folders().map_err(|err| {
        no(
            "ws/cannot-tell",
            tree,
            format!(
                "which folders are Windows's own cannot be told ({err}), so {} cannot be shown \
                 not to be one",
                tree.display()
            ),
        )
    })
}

/// `path` as it is written, and where it leads.
fn both(path: &Path) -> impl Iterator<Item = PathBuf> {
    [Some(path.to_path_buf()), real_path(path).ok()]
        .into_iter()
        .flatten()
}

/// The folders that hold a home, an installation or ckpt's own state.
pub(super) fn a_place_for_a_workspace(
    tree: &Path,
    store: &Path,
    system: &SystemFolders,
) -> Result<(), CheckpointError> {
    let shown = tree.display();
    if matches!(
        tree.components().next(),
        Some(Component::Prefix(prefix)) if prefix.kind().is_verbatim()
    ) {
        return Err(no(
            "ws/path-invalid",
            tree,
            format!(
                "{shown} can be written only in that form, which Git and most programs do not \
                 take; rename the folder"
            ),
        ));
    }
    if tree.parent().is_none() {
        return Err(no(
            "ws/adopt-drive-root",
            tree,
            format!("{shown} is the root of a drive, with everything on it"),
        ));
    }
    let homes = homes(system.profile.as_deref());
    if homes.is_empty() {
        return Err(no(
            "ws/cannot-tell",
            tree,
            format!(
                "your home folder cannot be told (USERPROFILE is not set), so {shown} cannot be \
                 shown not to be it"
            ),
        ));
    }
    if let Some(home) = homes.iter().find(|home| path_within(home, tree)) {
        return Err(no(
            "ws/adopt-home",
            tree,
            if same_path(home, tree) {
                format!("{shown} is your home folder")
            } else {
                format!("{shown} holds your home folder {}", home.display())
            },
        ));
    }
    not_the_systems(tree, system)?;
    let of_ckpt = tree.components().find_map(|part| match part {
        Component::Normal(name) => name.to_str().filter(|name| {
            name.get(..6)
                .is_some_and(|start| start.eq_ignore_ascii_case(".ckpt-"))
        }),
        _ => None,
    });
    if let Some(name) = of_ckpt {
        return Err(no(
            "ws/adopt-ckpt-folder",
            tree,
            format!("{shown} is in {name}, where ckpt keeps trees it is moving or deleting"),
        ));
    }
    if path_within(store, tree) {
        return Err(no(
            "ws/store-inside-tree",
            tree,
            format!(
                "the checkpoint store {} is inside {shown}: a reclaim would delete it with the \
                 workspace it is to save",
                store.display()
            ),
        ));
    }
    Ok(())
}

/// Nothing that Windows keeps for itself, or that holds it.
fn not_the_systems(tree: &Path, system: &SystemFolders) -> Result<(), CheckpointError> {
    let shown = tree.display();
    let no_place = |what: String| Err(no("ws/adopt-system-folder", tree, what));
    for folder in system.closed.iter().flat_map(|path| both(path)) {
        if path_within(tree, &folder) {
            return no_place(format!(
                "{shown} is in {}, which belongs to Windows and the programs on this computer",
                folder.display()
            ));
        }
        if path_within(&folder, tree) {
            return no_place(format!("{shown} holds {}", folder.display()));
        }
    }
    for profiles in system.profiles.iter().flat_map(|path| both(path)) {
        if path_within(&profiles, tree) {
            return no_place(format!(
                "{shown} holds the home folders of the users of this computer ({})",
                profiles.display()
            ));
        }
    }
    Ok(())
}

/// This user's home folders, by each way Windows tells them: the environment,
/// and the profile of the user this process runs as. Each as it is written and
/// as it resolves.
fn homes(profile: Option<&Path>) -> Vec<PathBuf> {
    let var = |name| std::env::var_os(name).filter(|value| !value.is_empty());
    let mut homes: Vec<PathBuf> = ["USERPROFILE", "HOME"]
        .into_iter()
        .filter_map(var)
        .map(PathBuf::from)
        .collect();
    if let (Some(mut drive), Some(path)) = (var("HOMEDRIVE"), var("HOMEPATH")) {
        drive.push(path);
        homes.push(PathBuf::from(drive));
    }
    homes.extend(std::env::home_dir());
    homes.extend(profile.map(Path::to_path_buf));
    homes.retain(|home| home.is_absolute() && home.parent().is_some());
    homes.iter().flat_map(|home| both(home)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_drive_and_a_home_are_no_workspace_however_they_are_written() {
        let store = Path::new(r"Z:\elsewhere\.checkpoints");
        let system = SystemFolders {
            closed: Vec::new(),
            profiles: None,
            profile: None,
        };
        let code = |tree: &Path| a_place_for_a_workspace(tree, store, &system).map_err(|e| e.code);
        assert_eq!(code(Path::new(r"Z:\")), Err("ws/adopt-drive-root"));
        let home = homes(None).into_iter().next().unwrap();
        let upper = PathBuf::from(home.to_str().unwrap().to_uppercase());
        for at in [home.as_path(), &upper, home.parent().unwrap()] {
            let found = code(at);
            assert!(
                matches!(found, Err("ws/adopt-home" | "ws/adopt-drive-root")),
                "{at:?}: {found:?}"
            );
        }
        assert_eq!(code(&home.join("work").join("tree")), Ok(()));
        assert_eq!(
            code(Path::new(r"Z:\elsewhere")),
            Err("ws/store-inside-tree")
        );
        assert_eq!(code(Path::new(r"\\?\Z:\odd.")), Err("ws/path-invalid"));
        let trash = Path::new(r"Z:\w")
            .join(crate::reclaim::TRASH_DIR)
            .join("0123");
        for at in [&trash, Path::new(r"Z:\w\.CKPT-wsnew-ws-1-2\tree")] {
            assert_eq!(code(at), Err("ws/adopt-ckpt-folder"), "{at:?}");
        }
    }

    /// Asked of the names alone: no test goes near the folders themselves.
    #[test]
    fn what_belongs_to_windows_is_no_workspace() {
        let system = system_folders(Path::new(r"Z:\x")).unwrap();
        let store = Path::new(r"Z:\elsewhere\.checkpoints");
        let code = |tree: &Path| a_place_for_a_workspace(tree, store, &system).map_err(|e| e.code);
        let var = |name: &str| PathBuf::from(std::env::var_os(name).expect(name));
        for name in [
            "SystemRoot",
            "ProgramFiles",
            "ProgramFiles(x86)",
            "ProgramData",
            "PUBLIC",
        ] {
            let folder = var(name);
            let upper = PathBuf::from(folder.to_str().unwrap().to_uppercase());
            for at in [folder.join("deep").join("er"), folder, upper] {
                assert_eq!(code(&at), Err("ws/adopt-system-folder"), "{at:?}");
            }
        }
        let profiles = system.profiles.clone().unwrap();
        // It holds this user's home as a rule, which is said first.
        let found = code(&profiles);
        assert!(
            matches!(found, Err("ws/adopt-system-folder" | "ws/adopt-home")),
            "{found:?}"
        );
        assert_eq!(code(&profiles.join("somebody").join("tree")), Ok(()));
        // One that holds them, on a drive with nothing else of the system's.
        let moved = SystemFolders {
            closed: vec![r"Z:\sys\Windows".into()],
            profiles: Some(r"Z:\people\all".into()),
            profile: Some(r"Z:\people\all\me".into()),
        };
        let code = |tree: &str| {
            a_place_for_a_workspace(Path::new(tree), store, &moved).map_err(|e| e.code)
        };
        assert_eq!(code(r"Z:\SYS"), Err("ws/adopt-system-folder"));
        assert_eq!(code(r"Z:\people\all\ME"), Err("ws/adopt-home"));
        let profiles = not_the_systems(Path::new(r"Z:\people\all"), &moved);
        assert_eq!(profiles.unwrap_err().code, "ws/adopt-system-folder");
        assert_eq!(code(r"Z:\people\all\me\work"), Ok(()));
    }
}
