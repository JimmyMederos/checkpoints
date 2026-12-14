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
//! - each OneDrive account's folder,
//!   `HKEY_CURRENT_USER\Software\Microsoft\OneDrive\Accounts\<account>\UserFolder`,
//!   which OneDrive records whether or not Files On-Demand is on.
//!
//! Every user's roots count, not only this user's: a folder another user
//! syncs is still synced. A key that is not there is no root; any other
//! failure to read is "cannot tell", and the caller refuses.

use std::io;
use std::path::PathBuf;
use std::ptr;

use windows_sys::Win32::Foundation::{
    ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_NO_MORE_ITEMS, ERROR_SUCCESS, WIN32_ERROR,
};
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegEnumKeyExW, RegEnumValueW, RegOpenKeyExW, HKEY, HKEY_CURRENT_USER,
    HKEY_LOCAL_MACHINE, KEY_READ, KEY_WOW64_64KEY, REG_EXPAND_SZ, REG_SZ,
};

const SYNC_ROOT_MANAGER: &str =
    r"SOFTWARE\Microsoft\Windows\CurrentVersion\Explorer\SyncRootManager";
const ONEDRIVE_ACCOUNTS: &str = r"Software\Microsoft\OneDrive\Accounts";

/// A registered root, and what registered it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SyncRoot {
    pub path: PathBuf,
    /// The sync root's registered id (`OneDrive!S-1-5-...!Personal`), or
    /// `OneDrive account <name>`.
    pub by: String,
}

/// Every registered sync root with an absolute path.
pub(super) fn registered_sync_roots() -> io::Result<Vec<SyncRoot>> {
    let mut roots = Vec::new();
    for hive in [HKEY_LOCAL_MACHINE, HKEY_CURRENT_USER] {
        let Some(manager) = Key::open(hive, SYNC_ROOT_MANAGER)? else {
            continue;
        };
        for id in manager.subkeys()? {
            let Some(users) = Key::open(manager.0, &format!(r"{id}\UserSyncRoots"))? else {
                continue;
            };
            for (_user, path) in users.strings()? {
                roots.push(SyncRoot {
                    path: PathBuf::from(path),
                    by: id.clone(),
                });
            }
        }
    }
    if let Some(accounts) = Key::open(HKEY_CURRENT_USER, ONEDRIVE_ACCOUNTS)? {
        for account in accounts.subkeys()? {
            let Some(key) = Key::open(accounts.0, &account)? else {
                continue;
            };
            for (name, path) in key.strings()? {
                if name.eq_ignore_ascii_case("UserFolder") {
                    roots.push(SyncRoot {
                        path: PathBuf::from(path),
                        by: format!("OneDrive account {account}"),
                    });
                }
            }
        }
    }
    // An empty or relative path names no folder (and would match every one).
    roots.retain(|root| root.path.is_absolute());
    Ok(roots)
}

/// `text` with each `%NAME%` replaced by that variable, as Windows expands
/// a `REG_EXPAND_SZ` (a name it does not know stays as written).
fn expand(text: &str, var: impl Fn(&str) -> Option<String>) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        match after.find('%') {
            Some(end) => match var(&after[..end]).filter(|_| end > 0) {
                Some(value) => {
                    out.push_str(&value);
                    rest = &after[end + 1..];
                }
                None => {
                    out.push('%');
                    rest = after;
                }
            },
            None => {
                out.push('%');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

fn failed(status: WIN32_ERROR) -> io::Error {
    io::Error::from_raw_os_error(status as i32)
}

/// An open registry key, closed on drop.
struct Key(HKEY);

impl Key {
    /// `sub` under `parent`, for reading; `None` when it is not there.
    fn open(parent: HKEY, sub: &str) -> io::Result<Option<Key>> {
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

    /// Each string value, as (name, data).
    fn strings(&self) -> io::Result<Vec<(String, String)>> {
        let mut out = Vec::new();
        // A value name is at most 16,383 characters.
        let mut name = vec![0u16; 16_384];
        let mut data = vec![0u16; 1024];
        let mut index = 0;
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
                // what it needs. Read this value again.
                ERROR_MORE_DATA => {
                    data.resize((size as usize).div_ceil(2) + 1, 0);
                    continue;
                }
                ERROR_NO_MORE_ITEMS => break,
                other => return Err(failed(other)),
            }
            index += 1;
            if kind == REG_SZ || kind == REG_EXPAND_SZ {
                let units = &data[..(size as usize / 2).min(data.len())];
                let end = units.iter().position(|u| *u == 0).unwrap_or(units.len());
                let text = String::from_utf16_lossy(&units[..end]);
                out.push((
                    String::from_utf16_lossy(&name[..name_len as usize]),
                    if kind == REG_EXPAND_SZ {
                        expand(&text, |name| std::env::var(name).ok())
                    } else {
                        text
                    },
                ));
            }
        }
        Ok(out)
    }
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
        let var = |name: &str| (name == "USERPROFILE").then(|| r"C:\Users\me".to_string());
        assert_eq!(
            expand(r"%USERPROFILE%\OneDrive", var),
            r"C:\Users\me\OneDrive"
        );
        assert_eq!(expand(r"C:\plain", var), r"C:\plain");
        assert_eq!(expand(r"%NOPE%\x", var), r"%NOPE%\x");
        assert_eq!(expand(r"100%", var), r"100%");
        assert_eq!(expand(r"%%USERPROFILE%", var), r"%C:\Users\me");
    }

    /// The registry reads on this machine: no root, or roots with a path.
    #[test]
    fn the_registered_roots_are_read() {
        let roots = registered_sync_roots().unwrap();
        eprintln!("registered sync roots: {roots:?}");
        assert!(roots.iter().all(|root| root.path.is_absolute()));
    }
}
