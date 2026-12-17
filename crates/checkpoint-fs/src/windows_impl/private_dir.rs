//! Private directories (Windows parity DESIGN B5): the Windows form of a
//! directory created with mode 0700. Part of the Windows backend, under its
//! scoped `allow(unsafe_code)`.
//!
//! The directory is created by the same `NtCreateFile` call that gives it its
//! security descriptor, so it is never more open than that, even for an
//! instant:
//!
//! - its owner is the token's USER, not the elevated token's default owner
//!   (Administrators, which every administrator of the machine holds);
//! - its access list is PROTECTED (nothing is inherited from the parent, so
//!   an inherited `Authenticated Users: Modify` gives nobody `DELETE` on what
//!   is made inside: HAZARDS W28) and holds exactly two entries, full control
//!   for the user and for SYSTEM, both inherited by everything below
//!   (object and container inherit).
//!
//! Every reopen reads the owner and the access list back and requires
//! exactly that ([`check`]; when ckpt runs as SYSTEM the two entries are the
//! same account's, so there is one); anything else is `fs/private-dir-changed`, and
//! the caller removes nothing in it.

use std::ffi::OsStr;
use std::io;
use std::ptr;

use windows_sys::Win32::Foundation::{LocalFree, HANDLE};
use windows_sys::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo, SDDL_REVISION_1,
    SE_FILE_OBJECT,
};
use windows_sys::Win32::Security::{
    GetSecurityDescriptorControl, ACL, DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION,
    PSECURITY_DESCRIPTOR, PSID, SE_DACL_PROTECTED,
};
use windows_sys::Win32::Storage::FileSystem::{FILE_LIST_DIRECTORY, READ_CONTROL};

use super::acl::{parse_sid, sid_from};
use super::owner::current_user;
use super::{nt_open_self, WinDir};
use crate::backend::WorkspaceRefusal;
use std::os::windows::io::AsRawHandle;
use windows_sys::Wdk::Storage::FileSystem::{FILE_CREATE, FILE_DIRECTORY_FILE};

/// `SYSTEM`.
const SYSTEM: &str = "S-1-5-18";
/// `FILE_ALL_ACCESS` (SDDL `FA`).
const FULL_CONTROL: u32 = 0x001f_01ff;
/// `OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE`, and nothing else (an
/// explicit entry: not inherited, not inherit-only).
const OI_CI: u8 = 0x01 | 0x02;
/// `INHERITED_ACE`: the entry came from the folder above.
const INHERITED_ACE: u8 = 0x10;
const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;

/// Who a private directory of the user `me` gives full control to, each
/// once: the user and SYSTEM, or only SYSTEM when that is the user.
fn allowed(me: &str) -> Vec<&str> {
    if me == SYSTEM {
        vec![SYSTEM]
    } else {
        vec![me, SYSTEM]
    }
}

/// The descriptor as SDDL, for the user `me`.
fn sddl(me: &str) -> String {
    let entries: String = allowed(me)
        .iter()
        .map(|sid| format!("(A;OICI;FA;;;{sid})"))
        .collect();
    format!("O:{me}D:P{entries}")
}

/// A security descriptor built from SDDL, freed on drop.
struct Descriptor(PSECURITY_DESCRIPTOR);

impl Descriptor {
    fn from_sddl(text: &str) -> io::Result<Descriptor> {
        let wide: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
        let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
        // Safety: `wide` is NUL-terminated and alive for the call; the
        // descriptor is allocated by the call and freed by `Drop`.
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                wide.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Descriptor(descriptor))
    }
}

impl Drop for Descriptor {
    fn drop(&mut self) {
        // Safety: allocated by ConvertStringSecurityDescriptorToSecurityDescriptorW,
        // freed once, here.
        unsafe { LocalFree(self.0.cast()) };
    }
}

/// Create the directory `name` in `dir`, private from its first instant.
/// An existing entry at `name` fails `AlreadyExists` (`FILE_CREATE`).
pub(super) fn create(dir: &WinDir, name: &OsStr) -> io::Result<()> {
    let descriptor = Descriptor::from_sddl(&sddl(&current_user()?))?;
    super::check_component(name)?;
    super::nt_open_unchecked_with(
        dir.raw(),
        name,
        FILE_LIST_DIRECTORY,
        FILE_CREATE,
        FILE_DIRECTORY_FILE,
        super::Reparse::NoFollow,
        super::SHARE_ALL,
        descriptor.0,
    )?;
    Ok(())
}

/// How a directory got its access list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Made {
    /// [`create`] gave it its own.
    Private,
    /// Made in one of those, it has what that passes on, and nothing else.
    Within,
}

/// Is the directory `dir` holds still exactly what [`create`] made?
pub(super) fn check(dir: &WinDir) -> io::Result<()> {
    check_opened(&nt_open_self(dir.raw(), READ_CONTROL, 0)?)
}

impl WinDir {
    /// Does this directory, in a private one, have exactly what that passes
    /// on: an owner that is this user's (an elevated token's default owner,
    /// Administrators, too), and the entries [`create`] gave, inherited and
    /// nothing else? Else `PrivateDirChanged`. Every folder between it and
    /// the private one has to be asked as well.
    pub(crate) fn check_within_private(&self) -> io::Result<()> {
        check_opened_as(&nt_open_self(self.raw(), READ_CONTROL, 0)?, Made::Within)
    }
}

/// [`check`], asked of the handle `file`, which has READ_CONTROL.
pub(super) fn check_opened(file: &std::fs::File) -> io::Result<()> {
    check_opened_as(file, Made::Private)
}

fn check_opened_as(file: &std::fs::File, made: Made) -> io::Result<()> {
    let me = current_user()?;
    let mut owner: PSID = ptr::null_mut();
    let mut dacl: *mut ACL = ptr::null_mut();
    let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
    // Safety: the handle is live with READ_CONTROL; the out-params point into
    // `descriptor`, which is freed below with LocalFree.
    let status = unsafe {
        GetSecurityInfo(
            file.as_raw_handle() as HANDLE,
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
        let mut control = 0u16;
        let mut revision = 0u32;
        // Safety: `descriptor` is the live descriptor GetSecurityInfo returned.
        if unsafe { GetSecurityDescriptorControl(descriptor, &mut control, &mut revision) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let list = if dacl.is_null() {
            None
        } else {
            // Safety: a non-null DACL from GetSecurityInfo is a whole ACL of
            // `AclSize` bytes inside `descriptor`, alive until it is freed.
            let size = usize::from(unsafe { (*dacl).AclSize });
            Some(unsafe { std::slice::from_raw_parts(dacl.cast::<u8>().cast_const(), size) })
        };
        let mine = match made {
            Made::Private => owner == me,
            Made::Within => super::owner::owner_is_mine(&owner)?,
        };
        let protected = control & SE_DACL_PROTECTED != 0;
        verdict_for(made, (&owner, mine), protected, list, &me)
    })();
    // Safety: allocated by GetSecurityInfo; the borrows above are done.
    unsafe { LocalFree(descriptor.cast()) };
    match answer? {
        None => Ok(()),
        Some(why) => Err(WorkspaceRefusal::PrivateDirChanged(why).into_io()),
    }
}

/// What differs from a private directory of the user `me`, or `None`.
#[cfg(test)]
fn verdict(
    owner: &str,
    protected: bool,
    dacl: Option<&[u8]>,
    me: &str,
) -> io::Result<Option<String>> {
    verdict_for(Made::Private, (owner, owner == me), protected, dacl, me)
}

/// Why the directory is not as `made` would have it. `owner`: who owns it, and
/// whether that is this user.
fn verdict_for(
    made: Made,
    (owner, mine): (&str, bool),
    protected: bool,
    dacl: Option<&[u8]>,
    me: &str,
) -> io::Result<Option<String>> {
    if !mine {
        return Ok(Some(format!("it is owned by {owner}, not by {me}")));
    }
    match (made, protected) {
        (Made::Private, false) => {
            let why = "its access list inherits from the folder above it";
            return Ok(Some(why.to_string()));
        }
        (Made::Within, true) => {
            let why = "its access list is its own, not what the folder above it gives";
            return Ok(Some(why.to_string()));
        }
        _ => {}
    }
    let flags = match made {
        Made::Private => OI_CI,
        Made::Within => OI_CI | INHERITED_ACE,
    };
    let Some(acl) = dacl else {
        return Ok(Some("it has no access list (open to everyone)".to_string()));
    };
    let malformed = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "malformed access list".to_string(),
        )
    };
    if acl.len() < 8 {
        return Err(malformed());
    }
    let size = usize::from(u16::from_le_bytes([acl[2], acl[3]]));
    let count = usize::from(u16::from_le_bytes([acl[4], acl[5]]));
    let acl = acl
        .get(..size)
        .filter(|a| a.len() >= 8)
        .ok_or_else(malformed)?;
    let mut want = allowed(me);
    if count != want.len() {
        return Ok(Some(format!(
            "its access list has {count} entries, not the {} ckpt gave it",
            want.len()
        )));
    }
    let mut at = 8;
    for _ in 0..count {
        let header = acl.get(at..at + 4).ok_or_else(malformed)?;
        let ace_size = usize::from(u16::from_le_bytes([header[2], header[3]]));
        let ace = acl
            .get(at..at + ace_size)
            .filter(|ace| ace.len() >= 8)
            .ok_or_else(malformed)?;
        at += ace_size;
        let mask = u32::from_le_bytes([ace[4], ace[5], ace[6], ace[7]]);
        // The type first: only a plain allow entry has its SID at byte 8 (an
        // object entry has flags and GUIDs there).
        if ace[0] != ACCESS_ALLOWED_ACE_TYPE {
            return Ok(Some(format!(
                "its access list has an entry of type {}, which ckpt does not make",
                ace[0]
            )));
        }
        let sid = parse_sid(&ace[8..])?;
        if ace[1] != flags || mask != FULL_CONTROL {
            return Ok(Some(format!(
                "an access entry for {sid} is not the full-control entry ckpt gave it (flags \
                 {:#04x}, rights {mask:#010x})",
                ace[1]
            )));
        }
        match want.iter().position(|w| *w == sid) {
            Some(i) => {
                want.remove(i);
            }
            None => return Ok(Some(format!("it gives access to {sid}"))),
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ME: &str = "S-1-5-21-1-2-3-1001";
    const ME_BYTES: [u8; 28] = [
        1, 5, 0, 0, 0, 0, 0, 5, 21, 0, 0, 0, 1, 0, 0, 0, 2, 0, 0, 0, 3, 0, 0, 0, 0xe9, 3, 0, 0,
    ];
    const SYSTEM_BYTES: [u8; 12] = [1, 1, 0, 0, 0, 0, 0, 5, 18, 0, 0, 0];
    const EVERYONE: [u8; 12] = [1, 1, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0];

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

    #[test]
    fn exactly_the_user_and_system_with_full_control_is_private() {
        assert_eq!(parse_sid(&ME_BYTES).unwrap(), ME);
        let good = acl(&[
            ace(0, OI_CI, FULL_CONTROL, &ME_BYTES),
            ace(0, OI_CI, FULL_CONTROL, &SYSTEM_BYTES),
        ]);
        assert_eq!(verdict(ME, true, Some(&good), ME).unwrap(), None);
        // Order does not matter.
        let swapped = acl(&[
            ace(0, OI_CI, FULL_CONTROL, &SYSTEM_BYTES),
            ace(0, OI_CI, FULL_CONTROL, &ME_BYTES),
        ]);
        assert_eq!(verdict(ME, true, Some(&swapped), ME).unwrap(), None);
    }

    #[test]
    fn anything_else_has_changed() {
        let good = acl(&[
            ace(0, OI_CI, FULL_CONTROL, &ME_BYTES),
            ace(0, OI_CI, FULL_CONTROL, &SYSTEM_BYTES),
        ]);
        // Another owner, an inheriting list, no list.
        assert!(verdict("S-1-5-32-544", true, Some(&good), ME)
            .unwrap()
            .is_some());
        assert!(verdict(ME, false, Some(&good), ME).unwrap().is_some());
        assert!(verdict(ME, true, None, ME).unwrap().is_some());
        // A third entry, a widened one, a missing one, an inherited one.
        for changed in [
            acl(&[
                ace(0, OI_CI, FULL_CONTROL, &ME_BYTES),
                ace(0, OI_CI, FULL_CONTROL, &SYSTEM_BYTES),
                ace(0, OI_CI, 0x0012_0089, &EVERYONE),
            ]),
            acl(&[
                ace(0, OI_CI, FULL_CONTROL, &ME_BYTES),
                ace(0, OI_CI, FULL_CONTROL, &EVERYONE),
            ]),
            acl(&[ace(0, OI_CI, FULL_CONTROL, &ME_BYTES)]),
            acl(&[
                ace(0, OI_CI | 0x10, FULL_CONTROL, &ME_BYTES),
                ace(0, OI_CI, FULL_CONTROL, &SYSTEM_BYTES),
            ]),
            acl(&[
                ace(0, OI_CI, FULL_CONTROL, &ME_BYTES),
                ace(0, OI_CI, FULL_CONTROL, &ME_BYTES),
            ]),
        ] {
            assert!(verdict(ME, true, Some(&changed), ME).unwrap().is_some());
        }
        // An object entry (type 5): its SID is not where a plain entry's is,
        // so it is a change, not a list ckpt cannot read. (Its flags, 3, are
        // where the SID's revision would be, which is 1.)
        let object = acl(&[
            ace(0, OI_CI, FULL_CONTROL, &ME_BYTES),
            ace(
                5,
                OI_CI,
                FULL_CONTROL,
                &[3, 0, 0, 0, 0xff, 0xff, 0xff, 0xff],
            ),
        ]);
        let why = verdict(ME, true, Some(&object), ME).unwrap().unwrap();
        assert!(why.contains("type 5"), "{why}");
        // A list that claims more than its bytes is malformed, never private.
        let mut short = good.clone();
        short[2..4].copy_from_slice(&4096u16.to_le_bytes());
        assert!(verdict(ME, true, Some(&short), ME).is_err());
    }

    /// A folder made in a private one has its entries, inherited, and no
    /// other: it may be owned by Administrators when they are the user's.
    #[test]
    fn within_a_private_folder_its_entries_are_inherited_and_nothing_else() {
        let within = |owner: (&str, bool), protected, list: &[u8]| {
            verdict_for(Made::Within, owner, protected, Some(list), ME).unwrap()
        };
        let inherited = acl(&[
            ace(0, OI_CI | INHERITED_ACE, FULL_CONTROL, &ME_BYTES),
            ace(0, OI_CI | INHERITED_ACE, FULL_CONTROL, &SYSTEM_BYTES),
        ]);
        assert_eq!(within((ME, true), false, &inherited), None);
        assert_eq!(within(("S-1-5-32-544", true), false, &inherited), None);
        assert!(within(("S-1-5-32-544", false), false, &inherited).is_some());
        // Its own list, or one entry of its own beside them.
        assert!(within((ME, true), true, &inherited).is_some());
        let own = acl(&[
            ace(0, OI_CI | INHERITED_ACE, FULL_CONTROL, &ME_BYTES),
            ace(0, OI_CI, FULL_CONTROL, &SYSTEM_BYTES),
        ]);
        assert!(within((ME, true), false, &own).is_some());
        let more = acl(&[
            ace(0, OI_CI | INHERITED_ACE, FULL_CONTROL, &ME_BYTES),
            ace(0, OI_CI | INHERITED_ACE, FULL_CONTROL, &SYSTEM_BYTES),
            ace(0, OI_CI, 0x0012_0116, &EVERYONE),
        ]);
        assert!(within((ME, true), false, &more).is_some());
        // What a private folder has is not inherited.
        let private = acl(&[
            ace(0, OI_CI, FULL_CONTROL, &ME_BYTES),
            ace(0, OI_CI, FULL_CONTROL, &SYSTEM_BYTES),
        ]);
        assert!(within((ME, true), false, &private).is_some());
    }

    #[test]
    fn the_descriptor_text_names_the_user_as_owner_and_protects_the_list() {
        assert_eq!(
            sddl(ME),
            format!("O:{ME}D:P(A;OICI;FA;;;{ME})(A;OICI;FA;;;{SYSTEM})")
        );
        // It parses.
        Descriptor::from_sddl(&sddl(ME)).unwrap();
    }

    /// ckpt run as SYSTEM: the user and SYSTEM are one account, with one
    /// entry, and a directory so made is private on reopen.
    #[test]
    fn run_as_system_the_list_has_one_entry() {
        assert_eq!(sddl(SYSTEM), format!("O:{SYSTEM}D:P(A;OICI;FA;;;{SYSTEM})"));
        Descriptor::from_sddl(&sddl(SYSTEM)).unwrap();
        let one = acl(&[ace(0, OI_CI, FULL_CONTROL, &SYSTEM_BYTES)]);
        assert_eq!(verdict(SYSTEM, true, Some(&one), SYSTEM).unwrap(), None);
        let two = acl(&[
            ace(0, OI_CI, FULL_CONTROL, &SYSTEM_BYTES),
            ace(0, OI_CI, FULL_CONTROL, &EVERYONE),
        ]);
        assert!(verdict(SYSTEM, true, Some(&two), SYSTEM).unwrap().is_some());
        // For another user, SYSTEM's entry alone is not enough.
        assert!(verdict(ME, true, Some(&one), ME).unwrap().is_some());
    }
}
