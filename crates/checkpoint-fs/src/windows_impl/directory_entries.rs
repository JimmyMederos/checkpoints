use std::ffi::OsString;
use std::io;
use std::mem::offset_of;
use std::os::windows::ffi::OsStringExt;

use windows_sys::Wdk::Storage::FileSystem::{
    FILE_FULL_DIR_INFORMATION, FILE_ID_FULL_DIR_INFORMATION,
};

use super::{kind_of_attributes, DirEntryInfo};

const NAME_AT: usize = offset_of!(FILE_FULL_DIR_INFORMATION, FileName);
/// The same record with the file id between the EA size and the name; every
/// field before that is where `FILE_FULL_DIR_INFORMATION` has it.
const ID_AT: usize = offset_of!(FILE_ID_FULL_DIR_INFORMATION, FileId);
const NAME_AFTER_ID_AT: usize = offset_of!(FILE_ID_FULL_DIR_INFORMATION, FileName);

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
        let (entry, next) = parse_entry(remaining, NAME_AT)?;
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

/// [`append_entries`] for `FileIdFullDirectoryInformation` records: each
/// entry with its 64-bit file reference.
pub(super) fn append_entries_with_ids(
    buffer: &[u8],
    written: usize,
    out: &mut Vec<(DirEntryInfo, u64)>,
) -> io::Result<()> {
    let mut remaining = buffer.get(..written).ok_or_else(invalid_entry)?;
    loop {
        let (entry, next) = parse_entry(remaining, NAME_AFTER_ID_AT)?;
        let id = remaining
            .get(ID_AT..ID_AT + 8)
            .and_then(|id| id.try_into().ok())
            .ok_or_else(invalid_entry)?;
        if entry.name != "." && entry.name != ".." {
            out.push((entry, u64::from_le_bytes(id)));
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

fn parse_entry(buffer: &[u8], name_at: usize) -> io::Result<(DirEntryInfo, Option<&[u8]>)> {
    let header = buffer.get(..name_at).ok_or_else(invalid_entry)?;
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
        if !next_at.is_multiple_of(8) || next.len() < name_at {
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
        .get(name_at..)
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
    fn a_listing_with_ids_decodes_each_id_and_name() {
        let with_id = |next: u32, id: u64| {
            let mut buffer = record(next, 2);
            // `record` wrote the name where a record without an id has it.
            buffer[NAME_AT..NAME_AT + 2].fill(0);
            buffer.resize(88, 0);
            buffer[ID_AT..ID_AT + 8].copy_from_slice(&id.to_le_bytes());
            buffer[NAME_AFTER_ID_AT..NAME_AFTER_ID_AT + 2].copy_from_slice(&0x3a9u16.to_le_bytes());
            buffer
        };
        let mut buffer = with_id(88, 0x0019_0000_0012_41bd);
        buffer.extend(with_id(0, 7));
        let mut entries = Vec::new();
        append_entries_with_ids(&buffer, buffer.len(), &mut entries).unwrap();
        let ids: Vec<u64> = entries.iter().map(|(_, id)| *id).collect();
        assert_eq!(ids, [0x0019_0000_0012_41bd, 7]);
        assert!(entries.iter().all(|(entry, _)| entry.name == "Ω"));
        for written in [0, ID_AT, NAME_AFTER_ID_AT - 1, NAME_AFTER_ID_AT + 1] {
            append_entries_with_ids(&with_id(0, 7), written, &mut Vec::new()).unwrap_err();
        }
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
