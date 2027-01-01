//! Before the receipt exists only this attempt's own, unchanged members may
//! be withdrawn. A crash leaves evidence for inspection. Never sweep by name.
use super::*;
use std::fs::File;
use std::os::unix::fs::PermissionsExt;

struct Member {
    name: String,
    original: File,
    hash: String,
}

/// Keep at most 32 pinned inodes, even if a directory sync fails after rename.
pub struct Pending<'a> {
    folder: &'a PlatformRootedDir,
    name: &'a str,
    pub(super) dest: &'a PlatformRootedDir,
    members: Vec<Member>,
    parents: std::collections::BTreeMap<String, PlatformRootedDir>,
}

impl<'a> Pending<'a> {
    pub fn new(folder: &'a PlatformRootedDir, name: &'a str, dest: &'a PlatformRootedDir) -> Self {
        Self {
            folder,
            name,
            dest,
            members: Vec::new(),
            parents: Default::default(),
        }
    }

    pub(super) fn write(
        &mut self,
        name: &str,
        bytes: &[u8],
        hash: &str,
    ) -> Result<(), CheckpointError> {
        // Schema 1 keeps target/{debug,release}/name.gz. Keep authorities
        // for the parents we created, so rollback can remove only those.
        let mut parts = name.split('/').peekable();
        let mut rel = String::new();
        let mut parent = self.name.to_owned();
        let leaf = loop {
            let part = parts.next().ok_or_else(|| stop("invalid member"))?;
            if parts.peek().is_none() {
                break part;
            }
            let next = if rel.is_empty() {
                part.into()
            } else {
                format!("{rel}/{part}")
            };
            if !self.parents.contains_key(&next) {
                let dir = self.parents.get(&rel).unwrap_or(self.dest);
                let child = dir.create_private_child_root(part)?;
                self.parents.insert(next.clone(), child);
                if !self.dest.sync_directory(&rel)? {
                    return Err(stop("could not sync archive path"));
                }
            }
            rel = next;
            parent.push('/');
            parent.push_str(part);
        };
        let staged = self.folder.stage_publication(
            self.name,
            "member",
            bytes,
            PublishOptions::ATOMIC_ONLY,
        )?;
        if staged.staging_parent_identity()? != self.dest.identity() {
            return Err(stop("archive directory changed"));
        }
        let file = staged.file();
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .map_err(io)?;
        staged.sync_file()?;
        self.members.push(Member {
            name: name.into(),
            original: file.try_clone().map_err(io)?,
            hash: hash.into(),
        });
        if !staged
            .promote_noreplace(&parent, leaf, PublishOptions::DURABLE)?
            .dir_synced
        {
            return Err(stop("could not sync the archive directory"));
        }
        Ok(())
    }

    /// Call only on a handled error before publication. A receipt, even
    /// one whose durability is uncertain, always wins over rollback.
    pub fn discard(self, path: &Path) -> Result<(), CheckpointError> {
        let unpublished = || {
            self.dest.assert_path_binding(path)?;
            if self.dest.metadata("manifest.json")?.is_some() {
                return Err(stop("archive receipt present"));
            }
            Ok(())
        };
        for m in &self.members {
            unpublished()?;
            self.dest.remove_entry_no_xdev_guarded(&m.name, &|entry| {
                let file = match entry {
                    Existing::Absent => return Ok(()),
                    Existing::File(file) => file,
                    _ => return Err(stop("archive member replaced")),
                };
                let expected = m.original.metadata().map_err(io)?;
                let observed = file.metadata().map_err(io)?;
                if observed.dev() != expected.dev()
                    || observed.ino() != expected.ino()
                    || observed.nlink() != 1
                    || observed.len() > MAX
                    || observed.mode() & 0o7777 != 0o600
                    || Some(observed.uid()) != checkpoint_fs::account::effective_uid()
                {
                    return Err(stop("archive member identity changed"));
                }
                let mut bytes = Vec::new();
                file.take(MAX + 1).read_to_end(&mut bytes).map_err(io)?;
                if sha256_hex(&bytes) != m.hash {
                    return Err(stop("archive member contents changed"));
                }
                unpublished()
            })?;
        }
        for (rel, held) in self.parents.iter().rev() {
            unpublished()?;
            held.assert_path_binding(&path.join(rel))?;
            self.dest.remove_empty_dir_no_xdev(rel)?;
        }
        unpublished()?;
        // rmdir refuses any unknown entries, including unpublished files.
        self.folder.remove_empty_dir_no_xdev(self.name)?;
        if !self.folder.sync_held_directory()? {
            return Err(stop("could not sync archive rollback"));
        }
        Ok(())
    }
}

fn io(e: std::io::Error) -> CheckpointError {
    stop(e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn only_this_attempts_unpublished_unchanged_members_can_be_withdrawn() {
        let base = checkpoint_testdir::TestDir::new("archive-rollback");
        let folder = PlatformRootedDir::open(&base).unwrap();
        for case in [
            "refused",
            "published",
            "replaced",
            "edited",
            "extra",
            "moved",
            "swapped-parent",
        ] {
            let (name, dest) = folder.create_private_dir(case).unwrap();
            let path = base.join(&name);
            let file = path.join("target/debug/one.gz");
            let mut pending = Pending::new(&folder, &name, &dest);
            pending
                .write("target/debug/one.gz", b"data", &sha256_hex(b"data"))
                .unwrap();
            match case {
                "published" => fs::write(path.join("manifest.json"), b"receipt").unwrap(),
                "replaced" => {
                    fs::remove_file(&file).unwrap();
                    fs::write(&file, b"data").unwrap();
                    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
                }
                "edited" => fs::write(&file, b"edit").unwrap(),
                "extra" => fs::write(path.join("different"), b"unrelated").unwrap(),
                "swapped-parent" => {
                    fs::rename(path.join("target"), path.join("saved")).unwrap();
                    fs::create_dir_all(file.parent().unwrap()).unwrap();
                    fs::write(&file, b"replacement").unwrap();
                }
                "moved" => {
                    fs::rename(&path, base.join("old")).unwrap();
                    fs::create_dir(&path).unwrap();
                }
                _ => {}
            }
            let result = pending.discard(&path);
            assert_eq!(result.is_ok(), case == "refused", "{case} {result:?}");
            match case {
                "refused" => assert!(!path.exists()),
                "extra" => assert_eq!(fs::read(path.join("different")).unwrap(), b"unrelated"),
                "moved" => assert!(path.exists() && base.join("old/target/debug/one.gz").exists()),
                "swapped-parent" => {
                    assert_eq!(fs::read(&file).unwrap(), b"replacement");
                    assert_eq!(fs::read(path.join("saved/debug/one.gz")).unwrap(), b"data");
                }
                "edited" => assert_eq!(fs::read(&file).unwrap(), b"edit"),
                _ => assert_eq!(fs::read(&file).unwrap(), b"data"),
            }
        }
    }
}
