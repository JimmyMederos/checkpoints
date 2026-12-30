//! Archive a bounded subset of the largest ordinary artifacts under automatically
//! detected roots. No custom exclusions, whole directory removals or link traversal.
use super::*;
use checkpoint_format::Sha256;

pub fn valid_path(rel: &str, size: u64, mode: u32) -> bool {
    (1 << 20..=MAX).contains(&size)
        && mode <= 0o777
        && mode & 0o402 == 0o400
        && rel.len() <= 1024
        && rel.contains('/')
        && rel.split('/').count() <= 32
        && checkpoint_fs::validate_rel_path(rel).is_ok()
        && rel.split('/').all(|part| {
            !crate::observe::is_metadata_name(part)
                && !part.eq_ignore_ascii_case(".checkpoints")
                && !crate::observe::is_aside_name(part)
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-+@".contains(&b))
        })
}

pub fn member_name(source: &str) -> String {
    format!("{}.gz", sha256_hex(source.as_bytes()))
}

// Limit discovery to native binaries, object archives, Rust compiler metadata
// and WebAssembly. Headers alone never permit removing a file.
pub(super) fn header(bytes: &[u8]) -> bool {
    executable(bytes)
        || bytes.starts_with(b"!<arch>\n")
        || bytes.starts_with(b"\0asm\x01\0\0\0")
        || bytes.starts_with(b"rust\0\0\0")
}

pub(in crate::inventory) fn offer(
    files: &mut Vec<Binary>,
    dir: &PlatformRootedDir,
    name: &str,
    rel: &str,
    meta: &Metadata,
) {
    let size = meta.len();
    let allocated = meta.blocks() * 512;
    let mode = meta.mode() & 0o7777;
    if !meta.is_file()
        || meta.nlink() != 1
        || allocated < 1 << 20
        || !valid_path(rel, size, mode)
        || (files.len() == 32 && allocated <= files.last().unwrap().allocated)
    {
        return;
    }
    let mut buf = [0u8; 20];
    let Ok(Some(mut f)) = dir.open_regular_file(name) else {
        return;
    };
    if f.read_exact(&mut buf).is_err() || !header(&buf) {
        return;
    }
    files.push(Binary {
        path: rel.into(),
        size,
        allocated,
        mode,
        device: meta.dev(),
        inode: meta.ino(),
        external: None,
        detected_hash: None,
    });
    files.sort_by_key(|f| std::cmp::Reverse(f.allocated));
    files.truncate(32);
}

pub(in crate::inventory) fn finish(
    tree: &Path,
    root: &PlatformRootedDir,
    facts: &mut Facts,
    digest: &mut Sha256,
) -> Result<(), String> {
    if facts.custom
        || facts.nested
        || facts.staged
        || facts.in_progress.is_some()
        || !facts.unknown.is_empty()
        || facts.untracked_excluded != 0
        || facts.excluded.iter().any(|x| x.source == "auto")
    {
        facts.binaries.clear();
        return Ok(());
    }
    let files = &mut facts.binaries;
    if files.is_empty() {
        return Ok(());
    }
    let mut remaining = 512 << 20;
    files.retain(|f| {
        if f.size <= remaining {
            remaining -= f.size;
            true
        } else {
            false
        }
    });
    let mut args = vec!["check-ignore", "--"];
    args.extend(files.iter().map(|f| f.path.as_str()));
    let ignored = evidence::run(tree, &args)?;
    if ignored
        .split(|&b| b == b'\n')
        .filter(|v| !v.is_empty())
        .ne(files.iter().map(|f| f.path.as_bytes()))
    {
        return Err("Git could not confirm ignored artifact paths".into());
    }
    digest.update(b"ckpt-detected-archive-v2\0");
    for file in files {
        let (meta, hash) = root
            .hash_file_streaming(&file.path, ByteBudget::custom("artifact", file.size))
            .map_err(|e| e.message)?
            .ok_or("artifact disappeared")?;
        if meta.bytes != file.size {
            return Err("artifact changed during preview".into());
        }
        digest.update(file.path.as_bytes());
        digest.update([0]);
        digest.update(hash.as_bytes());
        file.detected_hash = Some(hash);
    }
    Ok(())
}
