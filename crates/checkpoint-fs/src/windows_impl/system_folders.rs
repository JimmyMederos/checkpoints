//! Windows's own folders, which no workspace may be, hold or (most of them)
//! lie in: a reclaim would delete a part of the system.
//!
//! They are read from where Windows itself keeps them, not from the
//! environment, which a shell can change: below
//! `HKEY_LOCAL_MACHINE\SOFTWARE\Microsoft`, `Windows NT\CurrentVersion`
//! (`SystemRoot`), `Windows\CurrentVersion` (`ProgramFilesDir` and its 32-bit
//! twin) and `Windows NT\CurrentVersion\ProfileList` (`ProgramData`, `Public`,
//! `ProfilesDirectory`, and the profile of the user of this process's token,
//! the value that `GetUserProfileDirectoryW` answers with).

use std::io;
use std::path::{Path, PathBuf};

use windows_sys::Win32::System::Registry::HKEY_LOCAL_MACHINE;

use super::sync_roots::Key;

const CURRENT_VERSION: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion";
const NT_VERSION: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion";
const PROFILE_LIST: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\ProfileList";

/// Windows's own folders, as it names them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemFolders {
    /// The Windows folder, Program Files (both), ProgramData and the public
    /// profile: nothing in them is one user's to delete.
    pub closed: Vec<PathBuf>,
    /// The folder of all profiles. What is below it can be a user's.
    pub profiles: Option<PathBuf>,
    /// The profile of the user this process runs as.
    pub profile: Option<PathBuf>,
}

/// Windows's own folders. An error: they cannot be told.
pub fn system_folders() -> io::Result<SystemFolders> {
    let windows = windows_folder()?;
    let mut closed = vec![windows.clone()];
    let mut profiles_folder = None;
    if let Some(key) = Key::open(HKEY_LOCAL_MACHINE, CURRENT_VERSION)? {
        for (name, value) in key.strings()? {
            if name.to_ascii_lowercase().starts_with("programfilesdir") {
                closed.push(expanded(&value.text, &windows));
            }
        }
    }
    let Some(profiles) = Key::open(HKEY_LOCAL_MACHINE, PROFILE_LIST)? else {
        return Err(io::Error::other("Windows's list of profiles is not there"));
    };
    for (name, value) in profiles.strings()? {
        let folder = expanded(&value.text, &windows);
        match name.to_ascii_lowercase().as_str() {
            "programdata" | "public" => closed.push(folder),
            "profilesdirectory" => profiles_folder = Some(folder),
            _ => {}
        }
    }
    let me = super::owner::current_user()?;
    let mut profile = None;
    if let Some(key) = Key::open(HKEY_LOCAL_MACHINE, &format!(r"{PROFILE_LIST}\{me}"))? {
        let values = key.strings()?;
        let mut paths = values
            .iter()
            .filter(|(name, _)| name.eq_ignore_ascii_case("ProfileImagePath"));
        profile = paths
            .next()
            .map(|(_, value)| expanded(&value.text, &windows));
    }
    closed.retain(|path| path.is_absolute());
    Ok(SystemFolders {
        closed,
        profiles: profiles_folder.filter(|path| path.is_absolute()),
        profile: profile.filter(|path| path.is_absolute()),
    })
}

fn windows_folder() -> io::Result<PathBuf> {
    let values = match Key::open(HKEY_LOCAL_MACHINE, NT_VERSION)? {
        Some(key) => key.strings()?,
        None => Vec::new(),
    };
    let mut named = values
        .into_iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("SystemRoot"))
        .map(|(_, value)| PathBuf::from(value.text));
    named
        .find(|path| path.is_absolute())
        .ok_or_else(|| io::Error::other("Windows does not say where its own folder is"))
}

/// `text` with the two variables these values use: the Windows folder, and its
/// drive. Not from the environment.
fn expanded(text: &str, windows: &Path) -> PathBuf {
    let whole = windows.to_string_lossy();
    let drive = whole.get(..2).unwrap_or_default();
    for (variable, value) in [("%SystemDrive%", drive), ("%SystemRoot%", &whole)] {
        let start = text.get(..variable.len());
        if start.is_some_and(|start| start.eq_ignore_ascii_case(variable)) {
            return PathBuf::from(format!("{value}{}", &text[variable.len()..]));
        }
    }
    PathBuf::from(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_says_where_its_own_folders_are() {
        let found = system_folders().unwrap();
        eprintln!("{found:?}");
        let has = |list: &[PathBuf], var: &str| {
            let path = std::env::var_os(var).unwrap_or_else(|| panic!("{var}"));
            let here = |at: &PathBuf| crate::ntfs::same_path(at, Path::new(&path));
            assert!(list.iter().any(here), "{var}: {list:?}");
        };
        for var in [
            "SystemRoot",
            "ProgramFiles",
            "ProgramFiles(x86)",
            "ProgramData",
            "PUBLIC",
        ] {
            has(&found.closed, var);
        }
        let profiles = found.profiles.expect("the folder of the profiles");
        assert!(found.closed.iter().any(|at| at.starts_with(&profiles)));
        assert!(found.profile.expect("a profile").is_absolute());
    }

    #[test]
    fn only_windows_own_variables_are_filled_in() {
        let windows = Path::new(r"D:\Win");
        let of = |text| expanded(text, windows);
        assert_eq!(of(r"%SystemDrive%\Users"), Path::new(r"D:\Users"));
        assert_eq!(of(r"%systemroot%\x"), Path::new(r"D:\Win\x"));
        assert_eq!(of(r"C:\ProgramData"), Path::new(r"C:\ProgramData"));
        assert!(!of(r"%OTHER%\x").is_absolute());
    }
}
