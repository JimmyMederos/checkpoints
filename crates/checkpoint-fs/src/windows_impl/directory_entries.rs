use std::ffi::OsString;
use std::io;
use std::mem::offset_of;
use std::os::windows::ffi::OsStringExt;

use windows_sys::Wdk::Storage::FileSystem::FILE_FULL_DIR_INFORMATION;

use super::{kind_of_attributes, DirEntryInfo};

const NAME_AT: usize = offset_of!(FILE_FULL_DIR_INFORMATION, FileName);

pub(super) fn append_entries(
    buffer: &[u8],
    written: usize,
    limit: Option<u64>,
    out: &mut Vec<DirEntryInfo>,
) -> io::Result<()> {
    // A successful query must make progress. Use only the bytes the kernel
    // reported, after checking that count against the actual allocation.
    let mut remaining = buffer.get(..written).ok_or_else(invalid_entry)?;
    loop {
        let (entry, next) = parse_entry(remaining)?;
        if entry.name != "." && entry.name != ".." {
            #[cfg(test)]
            if limit.is_some() {
                super::ENTRIES_LIMITED_READ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            if let Some(limit) = limit {
                if out.len() as u64 >= limit {
                    return Err(io::Error::new(
                        io::ErrorKind::QuotaExceeded,
                        format!(
                            "directory holds more than {limit} entries (limit crossed during enumeration)"
                        ),
                    ));
                }
            }
            out.push(entry);
        }
        match next {
            Some(next) => remaining = next,
            None => return Ok(()),
        }
    }
}

fn invalid_entry() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid Windows directory listing record",
    )
}

fn parse_entry(buffer: &[u8]) -> io::Result<(DirEntryInfo, Option<&[u8]>)> {
    let header = buffer.get(..NAME_AT).ok_or_else(invalid_entry)?;
    let field = |offset: usize| {
        // Each offset names a u32 within the fixed-size header.
        u32::from_le_bytes(header[offset..][..4].try_into().unwrap())
    };
    let next_at = field(offset_of!(FILE_FULL_DIR_INFORMATION, NextEntryOffset)) as usize;
    let attributes = field(offset_of!(FILE_FULL_DIR_INFORMATION, FileAttributes));
    let name_len = field(offset_of!(FILE_FULL_DIR_INFORMATION, FileNameLength)) as usize;

    let (record, next) = if next_at == 0 {
        (buffer, None)
    } else {
        let (record, next) = buffer.split_at_checked(next_at).ok_or_else(invalid_entry)?;
        if !next_at.is_multiple_of(8) || next.len() < NAME_AT {
            return Err(invalid_entry());
        }
        (record, Some(next))
    };
    if name_len == 0 || !name_len.is_multiple_of(2) {
        return Err(invalid_entry());
    }
    // Bound the name within this record. Slicing twice also avoids overflow
    // even when a field contains u32::MAX on a 32-bit host.
    let name = record
        .get(NAME_AT..)
        .and_then(|rest| rest.get(..name_len))
        .ok_or_else(invalid_entry)?;
    let (pairs, _) = name.as_chunks::<2>();
    let units: Vec<_> = pairs.iter().copied().map(u16::from_le_bytes).collect();
    Ok((
        DirEntryInfo {
            name: OsString::from_wide(&units),
            kind: kind_of_attributes(attributes),
        },
        next,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::EntryKind;
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_DIRECTORY;

    fn record(next: u32, len: u32) -> Vec<u8> {
        let mut buffer = vec![0u8; 80];
        for (at, value) in [
            (offset_of!(FILE_FULL_DIR_INFORMATION, NextEntryOffset), next),
            (offset_of!(FILE_FULL_DIR_INFORMATION, FileNameLength), len),
            (
                offset_of!(FILE_FULL_DIR_INFORMATION, FileAttributes),
                FILE_ATTRIBUTE_DIRECTORY,
            ),
        ] {
            buffer[at..at + 4].copy_from_slice(&value.to_le_bytes());
        }
        buffer[NAME_AT..NAME_AT + 2].copy_from_slice(&0x3a9u16.to_le_bytes());
        buffer
    }

    #[test]
    fn listing_decodes_multiple_records() {
        let mut buffer = record(80, 2);
        buffer.extend(record(0, 2));
        let mut entries = Vec::new();
        append_entries(&buffer, buffer.len(), None, &mut entries).unwrap();
        assert_eq!(entries.len(), 2);
        assert!(entries
            .iter()
            .all(|entry| entry.name == "Ω" && entry.kind == EntryKind::Dir));
    }

    #[test]
    fn malformed_listing_sizes_are_rejected() {
        for (next, len, written) in [
            (0, 2, usize::MAX),
            (0, 2, 0),
            (0, 2, NAME_AT - 1),
            (0, 2, NAME_AT + 1),
            (0, 1, 80),
            (0, 0, 80),
            (0, u32::MAX - 1, 80),
            (u32::MAX, 2, 80),
            (8, 2, 80),
            (70, 2, 80),
            (72, 2, 80),
        ] {
            let err =
                append_entries(&record(next, len), written, None, &mut Vec::new()).unwrap_err();
            assert_eq!(
                err.kind(),
                io::ErrorKind::InvalidData,
                "{next}, {len}, {written}"
            );
        }

        let mut buffer = record(80, 20);
        buffer.extend(record(0, 2));
        let err = append_entries(&buffer, buffer.len(), None, &mut Vec::new()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }
}
