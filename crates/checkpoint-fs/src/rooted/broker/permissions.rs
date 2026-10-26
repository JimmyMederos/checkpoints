//! Observed parent mutation access; this never reserves future permission.
use super::*;

pub(super) fn parent_mutation_access(
    parent: &StdDir,
    expected: HandleIdentity,
    child_path: &str,
) -> Result<(), CheckpointError> {
    if parent
        .identity()
        .map_err(|error| io_err(error, "inspect mutation parent", child_path))?
        != expected
    {
        return Err(refused(
            "fs/broker-directory-identity-changed",
            "mutation parent differs from the observed inventory",
        ));
    }
    // Query the kernel with the executor's actual effective credentials and
    // this exact held inode. In particular, mode bits alone do not describe
    // named-user ACL permissions. Dot is resolved only against this held
    // directory FD; no ambient source pathname is consulted. Errors refuse.
    rustix::fs::accessat(
        parent.broker_file(),
        ".",
        rustix::fs::Access::WRITE_OK | rustix::fs::Access::EXEC_OK,
        rustix::fs::AtFlags::EACCESS,
    )
    .map_err(|error| {
        checkpoint_format::error::refusal(
            "fs/broker-parent-permission",
            "broker lacks observed write and search access to a mutation parent",
            JsonObject::from([
                ("path", JsonValue::from(child_path)),
                (
                    "parent",
                    JsonValue::from(
                        child_path
                            .rsplit_once('/')
                            .map_or(".", |(parent, _)| parent),
                    ),
                ),
                ("required_access", JsonValue::from("write+search")),
                ("errno", JsonValue::Int(i64::from(error.raw_os_error()))),
            ]),
        )
    })
}

impl ProtectedRoot {
    pub(super) fn preflight_parent_access_as(
        &self,
        source: &StdRootedDir,
        child_path: &str,
        expected_parent: HandleIdentity,
        owner: SourceOwner,
    ) -> Result<(), CheckpointError> {
        if source.identity() != self.registration.source_identity {
            return Err(refused(
                "fs/broker-source-unregistered",
                "parent preflight requires the enrolled source",
            ));
        }
        let (parent, _) = self.source_parent_as(source, child_path, owner)?;
        parent_mutation_access(&parent, expected_parent, child_path)
    }

    /// Read-only observation of the ordinary project's source parent. Existing
    /// no-follow, enrollment, ownership, non-sticky and mount checks still apply.
    /// This is neither a source-move token nor a reservation of future access.
    pub fn preflight_regular_parent_access(
        &self,
        source: &StdRootedDir,
        child_path: &str,
        expected_parent: HandleIdentity,
    ) -> Result<(), CheckpointError> {
        self.preflight_parent_access_as(source, child_path, expected_parent, SourceOwner::Project)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn isolated(name: &str, action: impl FnOnce()) {
        const CHILD: &str = "CHECKPOINT_PARENT_ACCESS_CHILD";
        if std::env::var(CHILD).as_deref() == Ok(name) {
            assert_ne!(
                rustix::process::geteuid().as_raw(),
                0,
                "permission controls require an unprivileged effective broker identity"
            );
            assert_eq!(rustix::process::getuid(), rustix::process::geteuid());
            let status = std::fs::read_to_string("/proc/self/status").unwrap();
            let effective = status
                .lines()
                .find_map(|line| line.strip_prefix("CapEff:"))
                .unwrap();
            assert_eq!(u64::from_str_radix(effective.trim(), 16).unwrap(), 0);
            action();
            return;
        }
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                &format!("rooted::broker::permissions::tests::{name}"),
                "--nocapture",
            ])
            .env(CHILD, name)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
        assert!(String::from_utf8_lossy(&result.stdout).contains("1 passed"));
    }

    struct ParentFixture {
        path: std::path::PathBuf,
        parent: StdDir,
    }
    impl ParentFixture {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("parent-access-{}", std::process::id()));
            std::fs::create_dir(&path).unwrap();
            std::fs::write(path.join("read-only-leaf"), b"original source bytes").unwrap();
            std::fs::set_permissions(
                path.join("read-only-leaf"),
                std::fs::Permissions::from_mode(0o444),
            )
            .unwrap();
            let parent = StdDir::open_root(&path).unwrap();
            Self { path, parent }
        }
        fn mode(&self, mode: u32) {
            std::fs::set_permissions(&self.path, std::fs::Permissions::from_mode(mode)).unwrap();
        }
        fn check(&self) -> Result<(), CheckpointError> {
            parent_mutation_access(
                &self.parent,
                self.parent.identity().unwrap(),
                "nested/read-only-leaf",
            )
        }
    }
    impl Drop for ParentFixture {
        fn drop(&mut self) {
            self.mode(0o700); // Restore only this newly created unit fixture for cleanup.
            std::fs::remove_dir_all(&self.path).unwrap();
        }
    }

    #[test]
    fn nonroot_readable_parent_without_write_refuses_without_mutation() {
        isolated(
            "nonroot_readable_parent_without_write_refuses_without_mutation",
            || {
                let fixture = ParentFixture::new();
                fixture.mode(0o555);
                let error = fixture.check().unwrap_err();
                assert_eq!(error.code, "fs/broker-parent-permission");
                assert_eq!(error.detail.get("parent"), Some(&JsonValue::from("nested")));
                assert_eq!(error.detail.get("errno"), Some(&JsonValue::Int(13)));
                assert_eq!(
                    std::fs::metadata(&fixture.path).unwrap().mode() & 0o777,
                    0o555
                );
                assert_eq!(
                    std::fs::read(fixture.path.join("read-only-leaf")).unwrap(),
                    b"original source bytes"
                );
                assert_eq!(std::fs::read_dir(&fixture.path).unwrap().count(), 1);
            },
        );
    }

    #[test]
    fn write_without_search_refuses_but_read_only_leaf_does_not_require_file_write() {
        isolated(
            "write_without_search_refuses_but_read_only_leaf_does_not_require_file_write",
            || {
                let fixture = ParentFixture::new();
                fixture.mode(0o600);
                assert_eq!(
                    fixture.check().unwrap_err().code,
                    "fs/broker-parent-permission"
                );
                fixture.mode(0o700);
                fixture.check().unwrap();
                assert_eq!(
                    std::fs::metadata(fixture.path.join("read-only-leaf"))
                        .unwrap()
                        .mode()
                        & 0o777,
                    0o444
                );
                let mut wrong = fixture.parent.identity().unwrap();
                wrong.inode += 1;
                assert_eq!(
                    parent_mutation_access(&fixture.parent, wrong, "nested/leaf")
                        .unwrap_err()
                        .code,
                    "fs/broker-directory-identity-changed"
                );
            },
        );
    }
}
