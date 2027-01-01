//! Opt-in archival of orphan Cargo binaries. Git exclusions and an ELF
//! header are discovery evidence only. A verified, durable gzip copy is
//! required for each individual removal. No directory is ever removed.
use super::{evidence, Facts, Metadata, MetadataExt, Path, PlatformRootedDir};
use crate::git;
use checkpoint_format::{error::refusal, sha256_hex, CheckpointError, JsonObject};
use checkpoint_fs::{ByteBudget, Existing, PublishOptions};
use std::io::Read;
use std::process::Command;

pub mod detected;
mod pending;
pub use pending::Pending;

const MAX: u64 = 192 << 20;

#[derive(Clone, Debug)]
pub struct Binary {
    pub path: String,
    pub allocated: u64,
    pub size: u64,
    pub mode: u32,
    device: u64,
    inode: u64,
    // External targets need not be named "target". Keep schema-1 recovery
    // names separate from the exact source path and digest the user saw.
    external: Option<(String, String)>,
    detected_hash: Option<String>,
}

/// A schema-1 output path, length and permission bits. Recovery must not
/// accept a broader set of names or modes than the archive writer.
pub fn valid_output(rel: &str, size: u64, mode: u32) -> bool {
    let Some((profile, name)) = rel.rsplit_once('/') else {
        return false;
    };
    matches!(profile, "target/debug" | "target/release")
        && name.len() <= 128
        && name
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        && mode <= 0o777
        && mode & 0o102 == 0o100
        && (1 << 20..=MAX).contains(&size)
}

pub(super) fn candidate(
    dir: &PlatformRootedDir,
    name: &str,
    rel: &str,
    meta: &Metadata,
) -> Option<Binary> {
    if !valid_output(rel, meta.len(), meta.mode() & 0o7777)
        || !meta.is_file()
        || meta.nlink() != 1
        // Linkers leave small holes. Savings are compared to real disk
        // allocation, never the apparent length, even for sparse binaries.
        || meta.blocks() * 512 < 1 << 20
    {
        return None;
    }
    // No execution or dynamic loading, even to identify the toolchain.
    let mut header = [0; 20];
    dir.open_regular_file(name)
        .ok()??
        .read_exact(&mut header)
        .ok()?;
    if !executable(&header) {
        return None;
    }
    Some(Binary {
        path: rel.to_owned(),
        allocated: meta.blocks() * 512,
        size: meta.len(),
        mode: meta.mode() & 0o777,
        device: meta.dev(),
        inode: meta.ino(),
        external: None,
        detected_hash: None,
    })
}

fn executable(header: &[u8]) -> bool {
    header.len() >= 20
        && &header[..4] == b"\x7fELF"
        && matches!(header[4], 1 | 2)
        && header[5..7] == [1, 1]
        && matches!(&header[16..18], [2 | 3, 0])
        && header[18..20] != [0, 0]
}

/// Only the bytes read from a named archive member reach gzip. Never use
/// the archived argv or any filenames embedded in the gzip stream.
pub fn unpack(packed: Vec<u8>, size: u64, hash: &str) -> Result<Vec<u8>, CheckpointError> {
    unpack_member(packed, size, hash, false)
}

pub fn unpack_member(
    packed: Vec<u8>,
    size: u64,
    hash: &str,
    detected: bool,
) -> Result<Vec<u8>, CheckpointError> {
    if !(1 << 20..=MAX).contains(&size) || packed.len() as u64 > size {
        return Err(stop("invalid size for archived output"));
    }
    let bytes = gzip(packed, true, size)?;
    let valid = if detected {
        detected::header(&bytes)
    } else {
        executable(&bytes)
    };
    if bytes.len() as u64 != size || !valid || sha256_hex(&bytes) != hash {
        return Err(stop("archived executable did not match its receipt"));
    }
    Ok(bytes)
}

pub(super) fn classify(tree: &Path, facts: &mut Facts) -> Result<(), String> {
    let files = &mut facts.binaries;
    // Never authorize a mixed directory. Require Git's answer for every
    // file in addition to the index and ordinary untracked-file checks.
    if files.is_empty()
        || facts.nested
        || !facts.unknown.is_empty()
        || facts.untracked_excluded != 0
        // real-path: literal root-relative Cargo output rule, not a recorded path.
        || !matches!(facts.excluded.as_slice(), [e] if e.path == "target" && e.files == files.len() as u64)
    {
        files.clear();
        return Ok(());
    }
    let mut args = vec!["check-ignore", "--"];
    args.extend(files.iter().map(|f| f.path.as_str()));
    let ignored = evidence::run(tree, &args)?;
    if ignored
        .split(|b| *b == b'\n')
        .filter(|p| !p.is_empty())
        .ne(files.iter().map(|f| f.path.as_bytes()))
    {
        files.clear();
    }
    Ok(())
}

fn stop(why: impl Into<String>) -> CheckpointError {
    refusal("cleanup/archive", why.into(), JsonObject::new())
}

// A fixed executable, no shell, no filenames or inherited gzip options.
// The subprocess and both pipes have the workspace's usual bounds.
fn gzip(input: Vec<u8>, restore: bool, limit: u64) -> Result<Vec<u8>, CheckpointError> {
    let mut command = Command::new("/usr/bin/gzip");
    command
        .env_clear()
        .arg(if restore { "-dc" } else { "-n1c" });
    let result = git::output_bounded(
        &mut command,
        git::subprocess_timeout_secs(),
        Some(input),
        Some(limit),
    )
    .map_err(|e| stop(e.reason("gzip")))?;
    if !result.status.success() || !result.stderr.is_empty() {
        return Err(stop("gzip failed. The original was kept"));
    }
    Ok(result.stdout)
}

pub struct Copy {
    pub name: String,
    pub hash: String,
    pub allocated: u64,
    compressed: String,
}

fn read(dir: &PlatformRootedDir, name: &str, limit: u64) -> Result<Vec<u8>, CheckpointError> {
    dir.read_file_bounded(name, ByteBudget::custom("archived executable", limit))?
        .ok_or_else(|| stop("file disappeared while archiving"))
}

impl Binary {
    /// Use the same admission rules and recovery format for an explicitly
    /// selected external Cargo output. The caller checks Cargo layout and
    /// uniqueness of recovery names across the entire batch.
    pub fn external(target: &PlatformRootedDir, rel: &str, meta: &Metadata) -> Option<Self> {
        let profile = rel.split_once('/')?.0;
        let name = rel.rsplit_once('/')?.1;
        if Some(meta.uid()) != checkpoint_fs::account::effective_uid() {
            return None;
        }
        let mut binary = candidate(target, rel, &format!("target/{profile}/{name}"), meta)?;
        let (len, hash) = target
            .hash_file_streaming(rel, ByteBudget::custom("Cargo output", binary.size))
            .ok()??;
        if len.bytes != binary.size {
            return None;
        }
        binary.external = Some((rel.to_owned(), hash));
        Some(binary)
    }

    pub fn source(&self) -> &str {
        self.external.as_ref().map_or(&self.path, |(rel, _)| rel)
    }

    pub fn planned_hash(&self) -> Option<&str> {
        self.detected_hash
            .as_deref()
            .or_else(|| self.external.as_ref().map(|(_, hash)| hash.as_str()))
    }

    pub fn detected(&self) -> bool {
        self.detected_hash.is_some()
    }

    /// Read-only projection. Apply always reads and verifies the input again.
    /// None means these verified bytes would not save enough space.
    pub fn estimate_gzip(&self, tree: &PlatformRootedDir) -> Result<Option<u64>, CheckpointError> {
        Ok(self.compress(tree)?.map(|(_, packed)| packed.len() as u64))
    }

    fn compress(
        &self,
        tree: &PlatformRootedDir,
    ) -> Result<Option<(String, Vec<u8>)>, CheckpointError> {
        let bytes = read(tree, self.source(), self.size)?;
        if bytes.len() as u64 != self.size {
            return Err(stop("executable changed while archiving"));
        }
        let hash = sha256_hex(&bytes);
        if self.planned_hash().is_some_and(|expected| expected != hash) {
            return Err(stop("executable changed since preview"));
        }
        let packed = gzip(bytes, false, self.size + (1 << 20))?;
        // Recovery bounds the gzip member by the logical size, even if
        // extra blocks were reserved past EOF. Leave room for the receipt too.
        let packed_size = packed.len() as u64;
        if packed_size > self.size || packed_size + 65536 >= self.allocated {
            return Ok(None);
        }
        Ok(Some((hash, packed)))
    }

    pub fn copy(
        &self,
        tree: &PlatformRootedDir,
        pending: &mut Pending<'_>,
    ) -> Result<Copy, CheckpointError> {
        let (hash, packed) = self
            .compress(tree)?
            .ok_or_else(|| stop("insufficient compression. The original was kept"))?;
        let name = if self.detected() {
            detected::member_name(&self.path)
        } else {
            format!("{}.gz", self.path)
        };
        let compressed = sha256_hex(&packed);
        pending.write(&name, &packed, &compressed)?;
        let dest = pending.dest;
        drop(packed);
        let saved = read(dest, &name, self.size)?;
        unpack_member(saved, self.size, &hash, self.detected())?;
        let allocated = dest
            .open_regular_file(&name)?
            .ok_or_else(|| stop("archive missing"))?
            .metadata()
            .map_err(|e| stop(e.to_string()))?
            .blocks()
            * 512;
        if allocated + 65536 >= self.allocated {
            return Err(stop("archive did not verify or save space"));
        }
        Ok(Copy {
            name,
            hash,
            allocated,
            compressed,
        })
    }

    pub fn remove_verified(
        &self,
        tree: &PlatformRootedDir,
        dest: &PlatformRootedDir,
        copy: &Copy,
    ) -> Result<(), CheckpointError> {
        // The guarded removal displaces just this entry and rolls it back
        // on any refusal. A concurrent replacement at the old name stays.
        tree.remove_entry_no_xdev_guarded(self.source(), &|entry| {
            let Existing::File(file) = entry else {
                return Err(stop("executable replaced"));
            };
            let meta = file.metadata().map_err(|e| stop(e.to_string()))?;
            if meta.dev() != self.device
                || meta.ino() != self.inode
                || meta.nlink() != 1
                || meta.mode() & 0o7777 != self.mode
                || meta.len() != self.size
                || Some(meta.uid()) != checkpoint_fs::account::effective_uid()
            {
                return Err(stop("executable identity changed"));
            }
            let mut bytes = Vec::new();
            file.take(self.size + 1)
                .read_to_end(&mut bytes)
                .map_err(|e| stop(e.to_string()))?;
            if sha256_hex(&bytes) != copy.hash
                || !dest
                    .hash_file_streaming(&copy.name, ByteBudget::custom("gzip copy", self.size))?
                    .is_some_and(|(_, hash)| hash == copy.compressed)
            {
                return Err(stop("executable or archive changed"));
            }
            Ok(())
        })
    }
}
