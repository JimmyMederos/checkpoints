//! Who is running, and where the account database says their home is.
//!
//! `$HOME` can be unset, empty or wrong (cron, systemd units, CI, `sudo`), so
//! a command that must recognise a home directory asks the account database
//! too. Linux reads the plain passwd file, which misses accounts served by
//! NSS (for example LDAP or sssd). macOS also queries the system account
//! database, which includes Open Directory accounts. An unsuccessful lookup
//! means "home not known", never "no home". Other platforms use their profile
//! variables.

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

/// The account's absolute home directory as reported by the macOS account
/// database. An unavailable entry, invalid path or lookup error is unknown.
#[cfg(target_os = "macos")]
pub fn home_from_directory_service(uid: u32) -> Option<PathBuf> {
    let home = nix::unistd::User::from_uid(nix::unistd::Uid::from_raw(uid))
        .ok()??
        .dir;
    home.is_absolute().then_some(home)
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
    fn effective_uid_matches_the_processs_effective_uid() {
        let uid = effective_uid().expect("unix process has an effective uid");
        let output = std::process::Command::new("id")
            .arg("-u")
            .output()
            .expect("id -u");
        assert!(output.status.success(), "{output:?}");
        let expected: u32 = std::str::from_utf8(&output.stdout)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_eq!(uid, expected);
        #[cfg(target_os = "linux")]
        {
            let status = std::fs::read_to_string("/proc/self/status").unwrap();
            let euid: u32 = status
                .lines()
                .find_map(|line| line.strip_prefix("Uid:"))
                .and_then(|rest| rest.split_whitespace().nth(1))
                .and_then(|field| field.parse().ok())
                .expect("effective uid in /proc/self/status");
            assert_eq!(uid, euid);
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn directory_service_returns_an_existing_absolute_home_for_the_effective_uid() {
        let home = home_from_directory_service(effective_uid().unwrap())
            .expect("the effective user has a directory-service home");
        assert!(home.is_absolute() && home.is_dir(), "{}", home.display());
    }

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
