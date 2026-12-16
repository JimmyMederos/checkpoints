//! Who owns an entry, and whether that is this user (B4): the Windows form
//! of "`st_uid` is my uid".
//!
//! An entry created by an elevated administrator is owned by the
//! Administrators group, not by the user (the default owner of an elevated
//! token), and the same person later runs unelevated, with Administrators in
//! the token as a deny-only group (UAC). Both are that person's entries. So
//! an owner is mine when it is the token's user, or when it is
//! Administrators and the token holds that group, enabled or deny-only. A
//! token that does not hold Administrators at all (a standard account) owns
//! only what its user owns.
//!
//! Owners read as SID strings (`S-1-5-21-...`), compared exactly.
//!
//! What this cannot tell (docs/HAZARDS.md W33): an entry Administrators own
//! is every administrator's alike. On a machine with several administrator
//! accounts, what one of them made elevated is "mine" to each of the
//! others; and a restricted or sandboxed token that still lists
//! Administrators, deny-only, counts it as its own too. Windows records
//! nothing that says which administrator made it.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::os::windows::io::AsRawHandle;
use std::ptr;
use std::sync::Mutex;

use windows_sys::Win32::Foundation::{CloseHandle, LocalFree, HANDLE};
use windows_sys::Win32::Security::Authorization::{GetSecurityInfo, SE_FILE_OBJECT};
use windows_sys::Win32::Security::{
    GetTokenInformation, TokenGroups, TokenUser, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
    PSID, SID_AND_ATTRIBUTES, TOKEN_INFORMATION_CLASS, TOKEN_QUERY, TOKEN_USER,
};
use windows_sys::Win32::Storage::FileSystem::READ_CONTROL;
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

use super::acl::sid_from;
use super::{nt_open_reparse, nt_open_self, Reparse, WinDir, FILE_OPEN};

/// `BUILTIN\Administrators`.
pub(super) const ADMINISTRATORS: &str = "S-1-5-32-544";
/// `SE_GROUP_ENABLED`.
const GROUP_ENABLED: u32 = 0x4;
/// `SE_GROUP_USE_FOR_DENY_ONLY`.
const GROUP_DENY_ONLY: u32 = 0x10;

impl WinDir {
    /// The owner SID of this directory itself.
    pub fn owner_sid(&self) -> io::Result<String> {
        let file = nt_open_self(self.raw(), READ_CONTROL, 0)?;
        owner_of(&file)
    }

    /// The owner SID of the entry `name` itself (a link is not followed).
    pub fn entry_owner_sid(&self, name: &OsStr) -> io::Result<String> {
        let file = nt_open_reparse(
            self.raw(),
            name,
            READ_CONTROL,
            FILE_OPEN,
            0,
            Reparse::OpenTheLink,
        )?;
        owner_of(&file)
    }
}

/// The owner SID in the security descriptor of the open `file` (which holds
/// `READ_CONTROL`).
pub(super) fn owner_of(file: &File) -> io::Result<String> {
    let mut owner: PSID = ptr::null_mut();
    let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
    // Safety: the handle is live with READ_CONTROL; `owner` points into
    // `descriptor`, which is freed below with LocalFree.
    let status = unsafe {
        GetSecurityInfo(
            file.as_raw_handle() as HANDLE,
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut owner,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
            &mut descriptor,
        )
    };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    let answer = sid_from(owner);
    // Safety: allocated by GetSecurityInfo; `owner` is not used after this.
    unsafe { LocalFree(descriptor.cast()) };
    answer
}

/// Whether each owner met in a tree is this user, asked once for each.
#[derive(Debug, Default)]
pub(super) struct Owners(Mutex<BTreeMap<String, bool>>);

impl Owners {
    /// The owner of the open `file` (which holds `READ_CONTROL`) when that is
    /// another account.
    pub(super) fn foreign(&self, file: &File) -> io::Result<Option<String>> {
        let owner = owner_of(file)?;
        let mut known = super::pool::lock(&self.0);
        let mine = match known.get(&owner) {
            Some(mine) => *mine,
            None => {
                let mine = owner_is_mine(&owner)?;
                known.insert(owner.clone(), mine);
                mine
            }
        };
        Ok((!mine).then_some(owner))
    }
}

/// The bytes `GetTokenInformation` answers for `class`, 8-aligned.
fn token_info(token: HANDLE, class: TOKEN_INFORMATION_CLASS) -> io::Result<Vec<u64>> {
    let mut buffer = vec![0u64; 64];
    loop {
        let mut needed = 0u32;
        // Safety: `buffer` is a live, aligned allocation of the size passed.
        let ok = unsafe {
            GetTokenInformation(
                token,
                class,
                buffer.as_mut_ptr().cast(),
                (buffer.len() * 8) as u32,
                &mut needed,
            )
        };
        if ok != 0 {
            return Ok(buffer);
        }
        let error = io::Error::last_os_error();
        // ERROR_INSUFFICIENT_BUFFER: grow to what it asked for, once more.
        if error.raw_os_error() == Some(122) && needed as usize > buffer.len() * 8 {
            buffer = vec![0u64; (needed as usize).div_ceil(8)];
            continue;
        }
        return Err(error);
    }
}

/// The user SID of `token`.
pub(super) fn token_user(token: HANDLE) -> io::Result<String> {
    let buffer = token_info(token, TokenUser)?;
    // Safety: a successful TokenUser query starts the buffer with TOKEN_USER,
    // whose SID points into the same buffer, alive for the call.
    let user = unsafe { &*buffer.as_ptr().cast::<TOKEN_USER>() };
    sid_from(user.User.Sid)
}

/// Every group of `token`: its SID and attribute bits.
fn token_groups(token: HANDLE) -> io::Result<Vec<(String, u32)>> {
    let buffer = token_info(token, TokenGroups)?;
    let bytes = buffer.len() * 8;
    // TOKEN_GROUPS: a u32 count, then (after padding) the SID_AND_ATTRIBUTES
    // array, whose SIDs point into the same buffer.
    let count = buffer[0] as u32 as usize;
    let first = std::mem::offset_of!(windows_sys::Win32::Security::TOKEN_GROUPS, Groups);
    let size = std::mem::size_of::<SID_AND_ATTRIBUTES>();
    let end = count.checked_mul(size).and_then(|n| n.checked_add(first));
    if !end.is_some_and(|end| end <= bytes) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "a token group list longer than its buffer",
        ));
    }
    (0..count)
        .map(|at| {
            // Safety: entry `at` lies inside the buffer (checked above) and
            // the buffer is 8-aligned, as SID_AND_ATTRIBUTES needs.
            let group = unsafe {
                &*buffer
                    .as_ptr()
                    .cast::<u8>()
                    .add(first + at * size)
                    .cast::<SID_AND_ATTRIBUTES>()
            };
            Ok((sid_from(group.Sid)?, group.Attributes))
        })
        .collect()
}

/// This process's own token, closed on drop.
struct ProcessToken(HANDLE);

impl ProcessToken {
    fn open() -> io::Result<ProcessToken> {
        let mut token: HANDLE = ptr::null_mut();
        // Safety: the pseudo-handle of this process; `token` is an out-param.
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(ProcessToken(token))
    }
}

impl Drop for ProcessToken {
    fn drop(&mut self) {
        // Safety: opened by `open` and closed once, here.
        unsafe { CloseHandle(self.0) };
    }
}

/// The user SID of this process.
pub(super) fn current_user() -> io::Result<String> {
    token_user(ProcessToken::open()?.0)
}

/// Is `owner` this process's user, as the module comment says?
pub fn owner_is_mine(owner: &str) -> io::Result<bool> {
    owner_is_mine_for(ProcessToken::open()?.0, owner)
}

/// [`owner_is_mine`] for the user of `token`.
pub(super) fn owner_is_mine_for(token: HANDLE, owner: &str) -> io::Result<bool> {
    let user = token_user(token)?;
    if owner == user {
        return Ok(true);
    }
    if owner != ADMINISTRATORS {
        return Ok(false);
    }
    Ok(decide(owner, &user, &token_groups(token)?))
}

/// The decision itself, from the token's user and groups.
fn decide(owner: &str, user: &str, groups: &[(String, u32)]) -> bool {
    owner == user
        || (owner == ADMINISTRATORS
            && groups.iter().any(|(sid, attributes)| {
                sid == ADMINISTRATORS && attributes & (GROUP_ENABLED | GROUP_DENY_ONLY) != 0
            }))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ME: &str = "S-1-5-21-1-2-3-1001";
    const SYSTEM: &str = "S-1-5-18";

    #[test]
    fn administrators_are_mine_only_when_the_token_holds_the_group() {
        let admin = |attributes| vec![(ADMINISTRATORS.to_string(), attributes)];
        assert!(decide(ME, ME, &[]));
        // Elevated (enabled) and filtered by UAC (deny-only).
        assert!(decide(ADMINISTRATORS, ME, &admin(GROUP_ENABLED | 0x3)));
        assert!(decide(ADMINISTRATORS, ME, &admin(GROUP_DENY_ONLY)));
        // Present but neither enabled nor deny-only, or absent.
        assert!(!decide(ADMINISTRATORS, ME, &admin(0)));
        assert!(!decide(ADMINISTRATORS, ME, &[]));
        // Nobody else, whatever the groups.
        assert!(!decide(SYSTEM, ME, &admin(GROUP_ENABLED)));
        assert!(!decide("S-1-5-21-1-2-3-1002", ME, &admin(GROUP_ENABLED)));
    }

    /// A real standard-user token (Safer NORMALUSER: Administrators
    /// deny-only, as UAC leaves it), made from this process's token. No
    /// account is created and nothing outside the process changes.
    #[test]
    fn a_standard_user_token_still_owns_what_administrators_own() {
        use windows_sys::Win32::Security::AppLocker::{
            SaferCloseLevel, SaferComputeTokenFromLevel, SaferCreateLevel,
            SAFER_LEVELID_NORMALUSER, SAFER_LEVEL_OPEN, SAFER_SCOPEID_USER,
        };
        use windows_sys::Win32::Security::SAFER_LEVEL_HANDLE;
        let mut level: SAFER_LEVEL_HANDLE = ptr::null_mut();
        let mut token: HANDLE = ptr::null_mut();
        // Safety: out-params of the documented calls; both handles are
        // closed below.
        unsafe {
            assert_ne!(
                SaferCreateLevel(
                    SAFER_SCOPEID_USER,
                    SAFER_LEVELID_NORMALUSER,
                    SAFER_LEVEL_OPEN,
                    &mut level,
                    ptr::null_mut()
                ),
                0,
                "{}",
                io::Error::last_os_error()
            );
            assert_ne!(
                SaferComputeTokenFromLevel(level, ptr::null_mut(), &mut token, 0, ptr::null_mut()),
                0,
                "{}",
                io::Error::last_os_error()
            );
            SaferCloseLevel(level);
        }
        let me = current_user().unwrap();
        let groups = token_groups(token).unwrap();
        let admins = groups.iter().find(|(sid, _)| sid == ADMINISTRATORS);
        eprintln!("standard token: Administrators {admins:?}");
        assert_eq!(token_user(token).unwrap(), me);
        assert!(owner_is_mine_for(token, &me).unwrap());
        assert!(!owner_is_mine_for(token, SYSTEM).unwrap());
        // The test process is an administrator's (CI and the test box run
        // elevated): Administrators stays in the token, deny-only.
        match admins {
            Some((_, attributes)) => {
                assert_ne!(attributes & GROUP_DENY_ONLY, 0, "{attributes:#x}");
                assert!(owner_is_mine_for(token, ADMINISTRATORS).unwrap());
            }
            None => eprintln!("SKIP-LOUD: this account is not an administrator"),
        }
        // Safety: the token was made above and is closed once.
        unsafe { CloseHandle(token) };
    }
}
