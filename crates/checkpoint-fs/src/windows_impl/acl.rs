//! Who else can rename entries of a directory: the Windows form of "owned
//! by another user, or writable by everyone without the sticky bit".
//!
//! Renaming or deleting an entry needs `DELETE` on the entry or
//! `FILE_DELETE_CHILD` on its directory; `WRITE_DAC` and `WRITE_OWNER` (and
//! ownership) let a principal give itself either. So a directory is shared
//! when its owner, or an allow entry that applies to the directory itself,
//! gives one of those to anyone but the current user, Administrators,
//! SYSTEM or TrustedInstaller.
//!
//! Inherited `Modify` (Authenticated Users on a secondary drive's root, and
//! on folders made at the root of C:) gives `DELETE` on the entries made
//! below, not `FILE_DELETE_CHILD` on the directory, and is not refused here:
//! it is the default on most machines. A new tree inherits it (HAZARDS W28).

use std::ffi::c_void;
use std::fs::OpenOptions;
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::ptr;

use windows_sys::Win32::Foundation::{CloseHandle, LocalFree, HANDLE};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, GetSecurityInfo, SE_FILE_OBJECT,
};
use windows_sys::Win32::Security::{
    GetTokenInformation, TokenUser, ACL, DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION,
    PSECURITY_DESCRIPTOR, PSID, TOKEN_QUERY, TOKEN_USER,
};
use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_BACKUP_SEMANTICS, READ_CONTROL};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

use super::SHARE_ALL;

/// `FILE_DELETE_CHILD | WRITE_DAC | WRITE_OWNER | GENERIC_ALL`.
const RENAME_RIGHTS: u32 = 0x40 | 0x0004_0000 | 0x0008_0000 | 0x1000_0000;
const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;
/// The deny types (plain, object, callback, callback object): they only
/// take rights away, so they never make a directory shared.
const DENY_ACE_TYPES: [u8; 4] = [1, 6, 0xA, 0xC];
const INHERIT_ONLY_ACE: u8 = 0x08;

/// SYSTEM, Administrators, TrustedInstaller, and the two placeholders
/// that stand for the owner or creator (checked through the owner).
const TRUSTED: [&str; 5] = [
    "S-1-5-18",
    "S-1-5-32-544",
    "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464",
    "S-1-3-0",
    "S-1-3-4",
];

fn sid_string(sid: PSID) -> io::Result<String> {
    let mut text: *mut u16 = ptr::null_mut();
    // Safety: `sid` points into a security descriptor the caller keeps alive;
    // on success `text` is a NUL-terminated string the system allocated,
    // freed below with LocalFree.
    if unsafe { ConvertSidToStringSidW(sid, &mut text) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // Safety: `text` is NUL-terminated (see above).
    let len = (0..).take_while(|&i| unsafe { *text.add(i) } != 0).count();
    // Safety: `len` units were just read in bounds.
    let out = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(text, len) });
    // Safety: allocated by ConvertSidToStringSidW.
    unsafe { LocalFree(text.cast()) };
    Ok(out)
}

fn current_user() -> io::Result<String> {
    let mut token: HANDLE = ptr::null_mut();
    // Safety: the pseudo-handle of this process; `token` is an out-param.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut buffer = vec![0u64; 64];
    let mut needed = 0u32;
    // Safety: `buffer` is a live, aligned allocation of the size passed.
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            buffer.as_mut_ptr().cast(),
            (buffer.len() * 8) as u32,
            &mut needed,
        )
    };
    let error = io::Error::last_os_error();
    // Safety: `token` was opened above and is closed once.
    unsafe { CloseHandle(token) };
    if ok == 0 {
        return Err(error);
    }
    // Safety: a successful TokenUser query starts the buffer with TOKEN_USER,
    // whose SID points into the same buffer, which is alive for the call.
    let user = unsafe { &*buffer.as_ptr().cast::<TOKEN_USER>() };
    sid_string(user.User.Sid)
}

/// A short name for the principals a shared folder usually names.
fn display(sid: &str) -> String {
    let name = match sid {
        "S-1-1-0" => "Everyone",
        "S-1-5-11" => "Authenticated Users",
        "S-1-5-32-545" => "Users",
        "S-1-5-4" => "INTERACTIVE",
        "S-1-5-7" => "ANONYMOUS LOGON",
        "S-1-5-32-546" => "Guests",
        _ => return sid.to_string(),
    };
    format!("{name} ({sid})")
}

/// How the directory at `path` lets someone other than the current user
/// rename or delete its entries, or `None` when nobody else can.
pub fn directory_shared_with(path: &Path) -> io::Result<Option<String>> {
    let dir = OpenOptions::new()
        .access_mode(READ_CONTROL)
        .share_mode(SHARE_ALL)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    let me = current_user()?;
    let trusted = |sid: &str| sid == me || TRUSTED.contains(&sid);
    let mut owner: PSID = ptr::null_mut();
    let mut dacl: *mut ACL = ptr::null_mut();
    let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
    // Safety: the handle is live with READ_CONTROL; the out-params point
    // into `descriptor`, which is freed below with LocalFree.
    let status = unsafe {
        GetSecurityInfo(
            dir.as_raw_handle() as HANDLE,
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            ptr::null_mut(),
            &mut dacl,
            ptr::null_mut(),
            &mut descriptor,
        )
    };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    let verdict = (|| {
        let owner = sid_string(owner)?;
        if !trusted(&owner) {
            return Ok(Some(format!("owned by {}", display(&owner))));
        }
        if dacl.is_null() {
            return Ok(Some("open to everyone (it has no access list)".to_string()));
        }
        // Safety: a non-null DACL from GetSecurityInfo is a whole ACL of
        // `AclSize` bytes inside `descriptor`.
        let acl = unsafe { &*dacl };
        let bytes =
            unsafe { std::slice::from_raw_parts(dacl.cast::<u8>(), usize::from(acl.AclSize)) };
        let mut at = std::mem::size_of::<ACL>();
        for _ in 0..acl.AceCount {
            let Some(header) = bytes.get(at..at + 4) else {
                break;
            };
            let (kind, flags) = (header[0], header[1]);
            let size = usize::from(u16::from_le_bytes([header[2], header[3]]));
            if size < 8 || at + size > bytes.len() {
                break;
            }
            // Every ACE type keeps its mask right after the header.
            let mask = u32::from_le_bytes(bytes[at + 4..at + 8].try_into().unwrap_or([0; 4]));
            let applies = flags & INHERIT_ONLY_ACE == 0 && mask & RENAME_RIGHTS != 0;
            if applies && kind != ACCESS_ALLOWED_ACE_TYPE && !DENY_ACE_TYPES.contains(&kind) {
                // An allow entry of a kind not read here (object or callback
                // ACEs): it might grant the rights, so the answer is no.
                return Ok(Some(format!(
                    "shared: an access entry of type {kind} that ckpt does not read grants rights to delete or rename entries in it"
                )));
            }
            if applies && kind == ACCESS_ALLOWED_ACE_TYPE {
                // Safety: the SID starts after the mask, inside the ACE.
                let sid = sid_string(unsafe { dacl.cast::<u8>().add(at + 8) } as *mut c_void)?;
                if !trusted(&sid) {
                    return Ok(Some(format!(
                        "shared: {} may delete or rename entries in it, or change who may",
                        display(&sid)
                    )));
                }
            }
            at += size;
        }
        Ok(None)
    })();
    // Safety: allocated by GetSecurityInfo; the borrows above are done.
    unsafe { LocalFree(descriptor.cast()) };
    verdict
}
