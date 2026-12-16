//! The folders this Windows has registered as kept by a sync client (D9).
//!
//! A sync root cannot always be seen from the folder itself: the cloud files
//! filter answers only where it is attached, a fully downloaded folder
//! carries no cloud attribute, a reparse tag is hidden from a process that
//! has not asked to see placeholders, and OneDrive with Files On-Demand off
//! marks nothing at all. So the registry is read too:
//!
//! - every Cloud Files sync root, as its provider registered it:
//!   `SOFTWARE\Microsoft\Windows\CurrentVersion\Explorer\SyncRootManager\
//!   <id>\UserSyncRoots`, one value per user (named by SID) whose data is
//!   the root's path, under `HKEY_LOCAL_MACHINE` and, where a provider put it
//!   there, `HKEY_CURRENT_USER`;
//! - OneDrive's own records for this user, which it keeps whether or not
//!   Files On-Demand is on: each account's folder
//!   (`HKEY_CURRENT_USER\Software\Microsoft\OneDrive\Accounts\<account>\UserFolder`),
//!   each library a business account syncs beside it (SharePoint and Teams
//!   libraries, `...\<account>\ScopeIdToMountPointPathCache`, one value per
//!   library whose data is its folder), and each sync engine's folder
//!   (`HKEY_CURRENT_USER\Software\SyncEngines\Providers\OneDrive\<scope>\MountPoint`).
//!   These layouts are OneDrive's, not documented by Microsoft: they are
//!   read as community tools read them, not measured here (no account on
//!   the test machine).
//!
//! Every user's Cloud Files roots count, not only this user's: a folder
//! another user syncs is still synced. A path stored to be expanded
//! (`REG_EXPAND_SZ`, `%USERPROFILE%\...`) means what it means in its own
//! user's environment, and only this process's user's can be expanded here:
//! another user's such path is skipped (it lies in that user's profile,
//! which this user cannot normally write a workspace into). A key or value
//! that is not there is no root; any other failure to read is "cannot
//! tell", and the caller refuses.

use std::io;
use std::path::PathBuf;
use std::ptr;

use windows_sys::Win32::Foundation::{
    ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_NO_MORE_ITEMS, ERROR_SUCCESS,
    ERROR_UNSUPPORTED_TYPE, WIN32_ERROR,
};
use windows_sys::Win32::System::Environment::ExpandEnvironmentStringsW;
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegEnumKeyExW, RegEnumValueW, RegGetValueW, RegOpenKeyExW, HKEY,
    HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WOW64_64KEY, REG_EXPAND_SZ, REG_SZ,
    RRF_NOEXPAND, RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_SZ,
};

const SYNC_ROOT_MANAGER: &str =
    r"SOFTWARE\Microsoft\Windows\CurrentVersion\Explorer\SyncRootManager";
const ONEDRIVE_ACCOUNTS: &str = r"Software\Microsoft\OneDrive\Accounts";
const ONEDRIVE_ENGINES: &str = r"Software\SyncEngines\Providers\OneDrive";
/// How often a value that grows while it is read is read again before the
/// answer is "cannot tell".
const READ_TRIES: usize = 8;

/// A registered root, and what registered it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SyncRoot {
    pub path: PathBuf,
    /// The sync root's registered id (`OneDrive!S-1-5-...!Personal`), or
    /// which OneDrive record named it.
    pub by: String,
}

/// Every registered sync root with an absolute path.
pub(super) fn registered_sync_roots() -> io::Result<Vec<SyncRoot>> {
    let me = super::owner::current_user()?;
    let mut roots = Vec::new();
    let mut push = |path: String, by: String| {
        roots.push(SyncRoot {
            path: PathBuf::from(path),
            by,
        })
    };
    for (hive, ours) in [(HKEY_LOCAL_MACHINE, false), (HKEY_CURRENT_USER, true)] {
        let Some(manager) = Key::open(hive, SYNC_ROOT_MANAGER)? else {
            continue;
        };
        for id in manager.subkeys()? {
            let Some(users) = Key::open(manager.0, &format!(r"{id}\UserSyncRoots"))? else {
                continue;
            };
            for (user, value) in users.strings()? {
                let mine = ours || user.eq_ignore_ascii_case(&me);
                if let Some(path) = value.resolved(mine)? {
                    push(path, id.clone());
                }
            }
        }
    }
    if let Some(accounts) = Key::open(HKEY_CURRENT_USER, ONEDRIVE_ACCOUNTS)? {
        for account in accounts.subkeys()? {
            let Some(key) = Key::open(accounts.0, &account)? else {
                continue;
            };
            if let Some(folder) = key.string("UserFolder")? {
                push(folder, format!("OneDrive account {account}"));
            }
            if let Some(cache) = Key::open(key.0, "ScopeIdToMountPointPathCache")? {
                for (scope, value) in cache.strings()? {
                    if let Some(path) = value.resolved(true)? {
                        push(path, format!("OneDrive account {account}, library {scope}"));
                    }
                }
            }
        }
    }
    if let Some(engines) = Key::open(HKEY_CURRENT_USER, ONEDRIVE_ENGINES)? {
        for scope in engines.subkeys()? {
            let Some(key) = Key::open(engines.0, &scope)? else {
                continue;
            };
            if let Some(folder) = key.string("MountPoint")? {
                push(folder, format!("OneDrive sync engine {scope}"));
            }
        }
    }
    // An empty or relative path names no folder (and would match every one).
    roots.retain(|root| root.path.is_absolute());
    Ok(roots)
}

/// A string value as stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Stored {
    pub(super) text: String,
    /// `REG_EXPAND_SZ`: `%NAME%` stands for that user's variable.
    expand: bool,
}

impl Stored {
    /// The path, expanded when it is this user's (`mine`); `None` for
    /// another user's path that would need that user's environment.
    fn resolved(&self, mine: bool) -> io::Result<Option<String>> {
        if !self.expand || !self.text.contains('%') {
            Ok(Some(self.text.clone()))
        } else if mine {
            expand_env(&self.text).map(Some)
        } else {
            Ok(None)
        }
    }
}

/// `text` with this process's environment variables expanded, as Windows
/// expands them (`ExpandEnvironmentStringsW`).
fn expand_env(text: &str) -> io::Result<String> {
    let source = wide(text);
    let mut out = vec![0u16; source.len() + 64];
    for _ in 0..READ_TRIES {
        // SAFETY: `source` is NUL-terminated; `out` holds `out.len()`
        // characters, the size passed.
        let needed = unsafe {
            ExpandEnvironmentStringsW(source.as_ptr(), out.as_mut_ptr(), out.len() as u32)
        } as usize;
        if needed == 0 {
            return Err(io::Error::last_os_error());
        }
        if needed <= out.len() {
            return Ok(String::from_utf16_lossy(&out[..needed - 1]));
        }
        out = vec![0u16; needed];
    }
    Err(grew())
}

fn grew() -> io::Error {
    io::Error::other("a registry value kept growing while it was read")
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

fn failed(status: WIN32_ERROR) -> io::Error {
    io::Error::from_raw_os_error(status as i32)
}

/// An open registry key, closed on drop.
pub(super) struct Key(HKEY);

impl Key {
    /// `sub` under `parent`, for reading; `None` when it is not there.
    pub(super) fn open(parent: HKEY, sub: &str) -> io::Result<Option<Key>> {
        let name = wide(sub);
        let mut key: HKEY = ptr::null_mut();
        // SAFETY: `name` is NUL-terminated UTF-16; `key` receives the handle,
        // which `Key` closes.
        let status = unsafe {
            RegOpenKeyExW(
                parent,
                name.as_ptr(),
                0,
                KEY_READ | KEY_WOW64_64KEY,
                &mut key,
            )
        };
        match status {
            ERROR_SUCCESS => Ok(Some(Key(key))),
            ERROR_FILE_NOT_FOUND => Ok(None),
            other => Err(failed(other)),
        }
    }

    /// The names of the subkeys.
    fn subkeys(&self) -> io::Result<Vec<String>> {
        let mut out = Vec::new();
        // A key name is at most 255 characters.
        let mut name = [0u16; 256];
        for index in 0.. {
            let mut len = name.len() as u32;
            // SAFETY: `name` holds `len` characters; the optional outputs
            // are null.
            let status = unsafe {
                RegEnumKeyExW(
                    self.0,
                    index,
                    name.as_mut_ptr(),
                    &mut len,
                    ptr::null(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                )
            };
            match status {
                ERROR_SUCCESS => out.push(String::from_utf16_lossy(&name[..len as usize])),
                ERROR_NO_MORE_ITEMS => break,
                other => return Err(failed(other)),
            }
        }
        Ok(out)
    }

    /// Each string value, as (name, value).
    pub(super) fn strings(&self) -> io::Result<Vec<(String, Stored)>> {
        let mut out = Vec::new();
        // A value name is at most 16,383 characters.
        let mut name = vec![0u16; 16_384];
        let mut data = vec![0u16; 1024];
        let mut index = 0;
        let mut tries = 0;
        loop {
            let mut name_len = name.len() as u32;
            let mut kind = 0u32;
            let mut size = (data.len() * 2) as u32;
            // SAFETY: `name` holds `name_len` characters and `data` holds
            // `size` bytes; the reserved argument is null.
            let status = unsafe {
                RegEnumValueW(
                    self.0,
                    index,
                    name.as_mut_ptr(),
                    &mut name_len,
                    ptr::null(),
                    &mut kind,
                    data.as_mut_ptr().cast(),
                    &mut size,
                )
            };
            match status {
                ERROR_SUCCESS => {}
                // The data did not fit (the name always does): `size` is
                // what it needs. Read this value again, into more room each
                // time and only so often.
                ERROR_MORE_DATA => {
                    let needed = (size as usize).div_ceil(2) + 1;
                    tries += 1;
                    if needed <= data.len() || tries >= READ_TRIES {
                        return Err(grew());
                    }
                    data.resize(needed, 0);
                    continue;
                }
                ERROR_NO_MORE_ITEMS => break,
                other => return Err(failed(other)),
            }
            index += 1;
            tries = 0;
            if kind == REG_SZ || kind == REG_EXPAND_SZ {
                out.push((
                    String::from_utf16_lossy(&name[..name_len as usize]),
                    Stored {
                        text: text_of(&data[..(size as usize / 2).min(data.len())]),
                        expand: kind == REG_EXPAND_SZ,
                    },
                ));
            }
        }
        Ok(out)
    }

    /// The string value `name`, expanded as this user's; `None` when there
    /// is none, or it is not a string.
    fn string(&self, name: &str) -> io::Result<Option<String>> {
        let value = wide(name);
        let mut data = vec![0u16; 512];
        for _ in 0..READ_TRIES {
            let mut kind = 0u32;
            let mut size = (data.len() * 2) as u32;
            // SAFETY: `value` is NUL-terminated; `data` holds `size` bytes.
            let status = unsafe {
                RegGetValueW(
                    self.0,
                    ptr::null(),
                    value.as_ptr(),
                    RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ | RRF_NOEXPAND,
                    &mut kind,
                    data.as_mut_ptr().cast(),
                    &mut size,
                )
            };
            match status {
                ERROR_SUCCESS => {
                    return Stored {
                        text: text_of(&data[..(size as usize / 2).min(data.len())]),
                        expand: kind == REG_EXPAND_SZ,
                    }
                    .resolved(true);
                }
                ERROR_FILE_NOT_FOUND | ERROR_UNSUPPORTED_TYPE => return Ok(None),
                ERROR_MORE_DATA => {
                    let needed = (size as usize).div_ceil(2) + 1;
                    if needed <= data.len() {
                        return Err(grew());
                    }
                    data = vec![0u16; needed];
                }
                other => return Err(failed(other)),
            }
        }
        Err(grew())
    }
}

/// The text of a string value, up to its first NUL.
fn text_of(units: &[u16]) -> String {
    let end = units.iter().position(|u| *u == 0).unwrap_or(units.len());
    String::from_utf16_lossy(&units[..end])
}

impl Drop for Key {
    fn drop(&mut self) {
        // SAFETY: `self.0` was opened by `RegOpenKeyExW` and is closed once.
        unsafe {
            RegCloseKey(self.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn variables_are_expanded_as_windows_expands_them() {
        let root = std::env::var("SystemRoot").unwrap();
        assert_eq!(expand_env(r"%SystemRoot%\x").unwrap(), format!(r"{root}\x"));
        assert_eq!(
            expand_env(r"%CKPT_NO_SUCH_VARIABLE%\x").unwrap(),
            r"%CKPT_NO_SUCH_VARIABLE%\x"
        );
        assert_eq!(expand_env("").unwrap(), "");
        let long = "a".repeat(5000) + "%SystemRoot%";
        assert_eq!(expand_env(&long).unwrap(), "a".repeat(5000) + &root);
    }

    /// Only this user's paths are expanded; another user's that would need
    /// their environment is skipped, and a plain one is taken as written.
    #[test]
    fn another_users_path_is_expanded_only_when_it_needs_nothing() {
        let stored = |text: &str, expand| Stored {
            text: text.into(),
            expand,
        };
        let root = std::env::var("SystemRoot").unwrap();
        let theirs = stored(r"%SystemRoot%\x", true);
        assert_eq!(theirs.resolved(false).unwrap(), None);
        assert_eq!(theirs.resolved(true).unwrap(), Some(format!(r"{root}\x")));
        let plain = stored(r"C:\Users\them\OneDrive", true);
        assert_eq!(plain.resolved(false).unwrap(), Some(plain.text.clone()));
        let literal = stored(r"C:\100%\x", false);
        assert_eq!(literal.resolved(false).unwrap(), Some(literal.text.clone()));
    }

    /// The registry reads on this machine: no root, or roots with a path.
    #[test]
    fn the_registered_roots_are_read() {
        let roots = registered_sync_roots().unwrap();
        eprintln!("registered sync roots: {roots:?}");
        assert!(roots.iter().all(|root| root.path.is_absolute()));
    }
}
