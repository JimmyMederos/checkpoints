//! Who is running, and where the account database says their home is.
//!
//! `$HOME` can be unset, empty or wrong (cron, systemd units, CI, `sudo`), so
//! a command that must recognise a home directory asks the account database
//! too. Unix only; elsewhere there is nothing to ask and the caller uses the
//! profile variables. The database is read as the plain `passwd` file: names
//! served by NSS (LDAP, sssd) are not found, which the caller must treat as
//! "home not known", never as "no home".

use std::path::PathBuf;

/// The effective user id of this process (unix); `None` elsewhere.
pub fn effective_uid() -> Option<u32> {
    #[cfg(unix)]
    {
        Some(rustix::process::geteuid().as_raw())
    }
    #[cfg(not(unix))]
    {
        None
    }
}

/// The home directory field of the `passwd`-format line for `uid`, if there is
/// one and it is an absolute path. Malformed lines are skipped.
pub fn home_in_passwd(text: &str, uid: u32) -> Option<PathBuf> {
    text.lines().find_map(|line| {
        let fields: Vec<&str> = line.split(':').collect();
        if fields.len() < 6 || fields[2].parse::<u32>().ok()? != uid {
            return None;
        }
        let home = PathBuf::from(fields[5]);
        home.is_absolute().then_some(home)
    })
}

// The account database is a Unix file and its homes are POSIX paths; a
// `/home/alice` is not an absolute path on Windows, so the lookup is Unix-only
// by design (see the module docs).
#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn the_home_field_of_the_matching_uid_is_found() {
        let text = "root:x:0:0:root:/root:/bin/bash\n\
                    # a comment\n\
                    broken\n\
                    alice:x:1000:1000:Alice,,,:/home/alice:/bin/zsh\n\
                    rel:x:1001:1001::relative:/bin/sh\n";
        assert_eq!(
            home_in_passwd(text, 1000),
            Some(PathBuf::from("/home/alice"))
        );
        assert_eq!(home_in_passwd(text, 0), Some(PathBuf::from("/root")));
        assert_eq!(
            home_in_passwd(text, 1001),
            None,
            "a relative home is not a home"
        );
        assert_eq!(home_in_passwd(text, 4242), None);
    }
}
