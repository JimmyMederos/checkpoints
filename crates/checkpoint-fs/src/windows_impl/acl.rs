//! Who else can rename entries of a directory: the Windows form of "owned
//! by another user, or writable by everyone without the sticky bit".
//!
//! Renaming or deleting an entry needs `DELETE` on the entry or
//! `FILE_DELETE_CHILD` on its directory; `WRITE_DAC` and `WRITE_OWNER` (and
//! ownership) let a principal give itself either. So a directory is shared
//! when its owner is anyone but the current user, Administrators, SYSTEM or
//! TrustedInstaller, or an allow entry gives one of those rights to anyone
//! else. Entries that apply only to what is created below (inherit-only)
//! count too: the new tree is created below and inherits them. CREATOR OWNER
//! and OWNER RIGHTS stand for the owner and are trusted as grantees.
//!
//! Inherited `Modify` (Authenticated Users on a secondary drive's root, and
//! on folders made at the root of C:) gives `DELETE` on the entries made
//! below, not `FILE_DELETE_CHILD` on the directory, and is not refused here:
//! it is the default on most machines. A new tree inherits it (HAZARDS W28).
//!
//! The access list is read by a parser over its bytes that refuses anything
//! malformed (`InvalidData`, which `ws new` refuses as unsafe): an entry or a
//! SID past the end of its list is never read, and never taken as "safe".

use std::fmt::Write as _;
use std::fs::OpenOptions;
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::ptr;

use windows_sys::Win32::Foundation::{CloseHandle, LocalFree, HANDLE};
use windows_sys::Win32::Security::Authorization::{GetSecurityInfo, SE_FILE_OBJECT};
use windows_sys::Win32::Security::{
    GetLengthSid, GetTokenInformation, IsValidSid, TokenUser, ACL, DACL_SECURITY_INFORMATION,
    OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, TOKEN_QUERY, TOKEN_USER,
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

/// SYSTEM, Administrators, TrustedInstaller: with the current user, the only
/// owners a parent may have.
const TRUSTED_OWNERS: [&str; 3] = [
    "S-1-5-18",
    "S-1-5-32-544",
    "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464",
];
/// CREATOR OWNER and OWNER RIGHTS: as grantees they stand for the owner
/// (of the new entry, or of this one), so they are trusted as grantees only.
const OWNER_PLACEHOLDERS: [&str; 2] = ["S-1-3-0", "S-1-3-4"];

fn malformed(what: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("malformed security descriptor: {what}"),
    )
}

/// The string form (`S-1-5-32-544`) of the SID at the start of `bytes`, as
/// `ConvertSidToStringSidW` writes it. `InvalidData` when the SID is not
/// revision 1 or does not fit in `bytes`.
fn parse_sid(bytes: &[u8]) -> io::Result<String> {
    let (Some(&revision), Some(&count)) = (bytes.first(), bytes.get(1)) else {
        return Err(malformed("a SID shorter than its header"));
    };
    if revision != 1 || count > 15 {
        return Err(malformed("a SID of an unknown revision or size"));
    }
    let sid = bytes
        .get(..8 + 4 * usize::from(count))
        .ok_or_else(|| malformed("a SID past the end of its entry"))?;
    let authority = sid[2..8]
        .iter()
        .fold(0u64, |acc, &byte| (acc << 8) | u64::from(byte));
    let mut out = if authority < 1 << 32 {
        format!("S-1-{authority}")
    } else {
        format!("S-1-0x{authority:012X}")
    };
    for sub in sid[8..].as_chunks::<4>().0 {
        let _ = write!(out, "-{}", u32::from_le_bytes(*sub));
    }
    Ok(out)
}

/// The SID a system call handed back, validated and parsed.
fn sid_from(sid: PSID) -> io::Result<String> {
    // Safety: `sid` is null or points at a SID the caller keeps alive;
    // IsValidSid reads only its header and sub-authorities.
    if sid.is_null() || unsafe { IsValidSid(sid) } == 0 {
        return Err(malformed("an invalid SID"));
    }
    // Safety: a valid SID (above) is `GetLengthSid` bytes long.
    let bytes = unsafe {
        std::slice::from_raw_parts(sid.cast::<u8>().cast_const(), GetLengthSid(sid) as usize)
    };
    parse_sid(bytes)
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
    sid_from(user.User.Sid)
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
    let answer = (|| {
        let owner = sid_from(owner)?;
        let dacl = if dacl.is_null() {
            None
        } else {
            // Safety: a non-null DACL from GetSecurityInfo is a whole ACL of
            // `AclSize` bytes inside `descriptor`, alive until it is freed.
            let size = usize::from(unsafe { (*dacl).AclSize });
            Some(unsafe { std::slice::from_raw_parts(dacl.cast::<u8>().cast_const(), size) })
        };
        verdict(&owner, dacl, &me)
    })();
    // Safety: allocated by GetSecurityInfo; the borrows above are done.
    unsafe { LocalFree(descriptor.cast()) };
    answer
}

/// The answer for a directory owned by `owner` with the access list `dacl`
/// (`None`: no list at all, which grants everyone everything), for the user
/// `me`.
fn verdict(owner: &str, dacl: Option<&[u8]>, me: &str) -> io::Result<Option<String>> {
    if owner != me && !TRUSTED_OWNERS.contains(&owner) {
        return Ok(Some(format!("owned by {}", display(owner))));
    }
    let Some(acl) = dacl else {
        return Ok(Some("open to everyone (it has no access list)".to_string()));
    };
    let trusted =
        |sid: &str| sid == me || TRUSTED_OWNERS.contains(&sid) || OWNER_PLACEHOLDERS.contains(&sid);
    // ACL: revision, padding, AclSize (u16), AceCount (u16), padding.
    if acl.len() < 8 {
        return Err(malformed("an access list shorter than its header"));
    }
    let size = usize::from(u16::from_le_bytes([acl[2], acl[3]]));
    let count = u16::from_le_bytes([acl[4], acl[5]]);
    let acl = acl
        .get(..size)
        .filter(|acl| acl.len() >= 8)
        .ok_or_else(|| malformed("an access list longer than the bytes given"))?;
    let mut at = 8;
    for _ in 0..count {
        // ACE: type, flags, AceSize (u16), then the mask for every type.
        let header = acl
            .get(at..at + 4)
            .ok_or_else(|| malformed("an access entry past the end of its list"))?;
        let (kind, ace_size) = (
            header[0],
            usize::from(u16::from_le_bytes([header[2], header[3]])),
        );
        let ace = acl
            .get(at..at + ace_size)
            .filter(|ace| ace.len() >= 8)
            .ok_or_else(|| malformed("an access entry of an impossible size"))?;
        at += ace_size;
        let mask = u32::from_le_bytes([ace[4], ace[5], ace[6], ace[7]]);
        if kind == ACCESS_ALLOWED_ACE_TYPE {
            // Read every allow entry's SID, so a malformed one never passes.
            let sid = parse_sid(&ace[8..])?;
            if mask & RENAME_RIGHTS != 0 && !trusted(&sid) {
                return Ok(Some(format!(
                    "shared: {} may delete or rename entries in it, or change who may",
                    display(&sid)
                )));
            }
        } else if !DENY_ACE_TYPES.contains(&kind) && mask & RENAME_RIGHTS != 0 {
            // An allow entry of a kind not read here (object or callback
            // ACEs): it might grant the rights, so the answer is no.
            return Ok(Some(format!(
                "shared: an access entry of type {kind} that ckpt does not read grants rights to \
                 delete or rename entries in it"
            )));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    const EVERYONE: [u8; 12] = [1, 1, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0];
    const SYSTEM: [u8; 12] = [1, 1, 0, 0, 0, 0, 0, 5, 18, 0, 0, 0];
    const ADMINS: [u8; 16] = [1, 2, 0, 0, 0, 0, 0, 5, 32, 0, 0, 0, 0x20, 2, 0, 0];
    const CREATOR_OWNER: [u8; 12] = [1, 1, 0, 0, 0, 0, 0, 3, 0, 0, 0, 0];
    const ME: &str = "S-1-5-21-1-2-3-1001";
    const FULL: u32 = 0x001f_01ff;
    const GENERIC_ALL: u32 = 0x1000_0000;
    const MODIFY: u32 = 0x0013_01bf;
    const OI_CI_IO: u8 = 0x01 | 0x02 | 0x08;

    fn ace(kind: u8, flags: u8, mask: u32, sid: &[u8]) -> Vec<u8> {
        let size = (8 + sid.len()) as u16;
        let mut out = vec![kind, flags];
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&mask.to_le_bytes());
        out.extend_from_slice(sid);
        out
    }

    fn acl(aces: &[Vec<u8>]) -> Vec<u8> {
        let body: Vec<u8> = aces.concat();
        let mut out = vec![2, 0];
        out.extend_from_slice(&((8 + body.len()) as u16).to_le_bytes());
        out.extend_from_slice(&(aces.len() as u16).to_le_bytes());
        out.extend_from_slice(&[0, 0]);
        out.extend(body);
        out
    }

    fn check(list: &[u8]) -> io::Result<Option<String>> {
        verdict(ME, Some(list), ME)
    }

    #[test]
    fn sids_read_as_their_string_form_and_a_short_one_is_refused() {
        assert_eq!(parse_sid(&EVERYONE).unwrap(), "S-1-1-0");
        assert_eq!(parse_sid(&ADMINS).unwrap(), "S-1-5-32-544");
        // A sub-authority count past the bytes, a header cut short, revision 2.
        assert!(parse_sid(&ADMINS[..12]).is_err());
        assert!(parse_sid(&EVERYONE[..1]).is_err());
        let mut v2 = EVERYONE;
        v2[0] = 2;
        assert!(parse_sid(&v2).is_err());
    }

    #[test]
    fn the_owner_and_a_missing_list_decide_first() {
        let list = acl(&[]);
        assert!(verdict("S-1-1-0", Some(&list), ME)
            .unwrap()
            .unwrap()
            .contains("owned by Everyone"));
        // The placeholders are not owners.
        assert!(verdict("S-1-3-0", Some(&list), ME).unwrap().is_some());
        assert_eq!(verdict("S-1-5-32-544", Some(&list), ME).unwrap(), None);
        assert!(verdict(ME, None, ME)
            .unwrap()
            .unwrap()
            .contains("open to everyone"));
    }

    #[test]
    fn allow_entries_that_give_others_rename_rights_are_shared_inherit_only_too() {
        assert_eq!(check(&acl(&[])).unwrap(), None);
        assert_eq!(
            check(&acl(&[ace(0, 0, FULL, &SYSTEM), ace(0, 0, FULL, &ADMINS)])).unwrap(),
            None
        );
        assert!(check(&acl(&[ace(0, 0, 0x40, &EVERYONE)]))
            .unwrap()
            .unwrap()
            .contains("Everyone"));
        // Inherit-only: the new tree inherits it.
        assert!(check(&acl(&[ace(0, OI_CI_IO, GENERIC_ALL, &EVERYONE)]))
            .unwrap()
            .is_some());
        // CREATOR OWNER becomes the creator; Modify grants none of the rights.
        assert_eq!(
            check(&acl(&[ace(0, OI_CI_IO, GENERIC_ALL, &CREATOR_OWNER)])).unwrap(),
            None
        );
        assert_eq!(
            check(&acl(&[ace(0, OI_CI_IO, MODIFY, &EVERYONE)])).unwrap(),
            None
        );
        // A deny entry only takes rights away.
        assert_eq!(check(&acl(&[ace(1, 0, FULL, &EVERYONE)])).unwrap(), None);
        // Allow types read nowhere here: object (5), callback (9), callback object (11).
        for kind in [5, 9, 11] {
            let how = check(&acl(&[ace(kind, 0, FULL, &EVERYONE)]))
                .unwrap()
                .unwrap();
            assert!(how.contains(&format!("type {kind}")), "{how}");
        }
    }

    #[test]
    fn a_malformed_list_is_an_error_never_safe() {
        let good = ace(0, 0, 0x1, &SYSTEM);
        // Shorter than its header.
        assert!(check(&[2, 0, 8]).is_err());
        // AclSize past the bytes given.
        let mut long = acl(std::slice::from_ref(&good));
        long[2] = 0xff;
        assert!(check(&long).is_err());
        // AceCount says two, the list holds one.
        let mut count = acl(std::slice::from_ref(&good));
        count[4] = 2;
        assert!(check(&count).is_err());
        // An entry whose size runs past the list, and one shorter than 8.
        for size in [0xf0u16, 4] {
            let mut bad = good.clone();
            bad[2..4].copy_from_slice(&size.to_le_bytes());
            assert!(check(&acl(&[bad])).is_err(), "size {size}");
        }
        // An allow entry too short for its SID (16 bytes: header, mask, and
        // a SID claiming more sub-authorities than it has).
        let mut cut = ace(0, 0, 0x1, &ADMINS[..12]);
        cut[2..4].copy_from_slice(&20u16.to_le_bytes());
        assert!(check(&acl(&[cut])).is_err());
    }
}
