use super::*;
use crate::Limits;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

struct Fixture {
    path: PathBuf,
    len: u64,
    header_len: usize,
}
impl Fixture {
    fn new(size: u64, stream: &[u8]) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "gitread-pack-probe-{}-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        let mut bytes = b"PACK\0\0\0\x02\0\0\0\x01".to_vec();
        let mut first = 0x30 | (size & 15) as u8;
        let mut remaining = size >> 4;
        while remaining != 0 {
            bytes.push(first | 0x80);
            first = (remaining & 127) as u8;
            remaining >>= 7;
        }
        bytes.push(first);
        let header_len = bytes.len() - 12;
        bytes.extend_from_slice(stream);
        // Extra body bytes make pack_sizes' complete old request visible even
        // when the compressed stream itself is much shorter. This fixture
        // tests entry decoding, not whole-pack/trailer qualification.
        bytes.extend_from_slice(&[0xee; 1100]);
        bytes.extend_from_slice(&[0; 20]);
        std::fs::write(path.join("pack"), &bytes).unwrap();
        Self {
            path,
            len: bytes.len() as u64,
            header_len,
        }
    }
    fn pack(&self, budget: &Budget) -> Pack {
        // Fixture descriptors/index bytes are caller-owned test setup. Payload
        // allocations use the production admissions under the tested Budget.
        Pack {
            name: Charged::new("fixture".to_string(), budget.reserve(0).unwrap()),
            idx: Charged::new(Vec::new(), budget.reserve(0).unwrap()),
            n: 1,
            file: File::open(self.path.join("pack")).unwrap(),
            len: self.len,
        }
    }
    fn db(&self) -> Odb {
        Odb::new(Dir::open_root(&self.path).unwrap())
    }
    fn truncate(&self, len: u64) {
        File::options()
            .write(true)
            .open(self.path.join("pack"))
            .unwrap()
            .set_len(len)
            .unwrap();
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        checkpoint_testdir::remove_tree(&self.path).unwrap();
    }
}
fn budget(memory: u64) -> Budget {
    Budget::new(&Limits {
        memory,
        ..Limits::default()
    })
}

#[test]
fn actual_entry_probe_uses_exact_input_keeps_admission_and_returns_independent_storage() {
    let data = b"a complete ordinary probe object";
    let fixture = Fixture::new(
        data.len() as u64,
        &miniz_oxide::deflate::compress_to_vec_zlib(data, 6),
    );
    let db = fixture.db();
    let setup = budget(u64::MAX);
    let p = fixture.pack(&setup);
    let (h, probe) = db.entry_head(&p, 12).unwrap();
    assert_eq!(probe.valid, ENTRY_PROBE_BYTES);
    assert_eq!(h.data, 12 + fixture.header_len as u64);
    let (want, _, total) = pack_sizes(h.size, p.len - 20 - h.data).unwrap();
    assert_eq!(probe.payload_input(h.data, want).unwrap().len(), want);
    let short = budget(total - 1);
    assert_eq!(
        db.payload_with_probe(&p, &h, Some(&probe), &short)
            .unwrap_err()
            .reason,
        Reason::BudgetMemory
    );
    assert_eq!(short.live(), 0);
    // The bytes were already observed. A fast-path payload must not reread the
    // file; this intentionally witnesses the documented observation-order change.
    fixture.truncate(0);
    let exact = budget(total);
    let out = {
        let mut probe = probe;
        let out = db.payload_with_probe(&p, &h, Some(&probe), &exact).unwrap();
        probe.bytes.fill(0x77);
        out
    };
    assert_eq!(&out[..], data);
    assert_eq!(exact.live(), data.len() as u64);
    drop(out);
    assert_eq!(exact.live(), 0);
}

#[test]
fn actual_entry_probe_falls_back_for_large_input_and_respects_short_valid_prefix() {
    let mut seed = 0x1234abcd_u32;
    let data: Vec<_> = (0..4096)
        .map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed as u8
        })
        .collect();
    let fixture = Fixture::new(
        data.len() as u64,
        &miniz_oxide::deflate::compress_to_vec_zlib(&data, 0),
    );
    let db = fixture.db();
    let b = budget(1 << 20);
    let p = fixture.pack(&b);
    let (h, probe) = db.entry_head(&p, 12).unwrap();
    let (want, _, _) = pack_sizes(h.size, p.len - 20 - h.data).unwrap();
    assert!(want > ENTRY_PROBE_BYTES);
    assert!(probe.payload_input(h.data, want).is_none());
    let out = db.payload_with_probe(&p, &h, Some(&probe), &b).unwrap();
    assert_eq!(&out[..], &data);
    drop(out);
    assert_eq!(b.live(), 0);
    fixture.truncate(12 + fixture.header_len as u64 + 5);
    let (h, mut probe) = db.entry_head(&p, 12).unwrap();
    assert_eq!(probe.valid, fixture.header_len + 5);
    probe.bytes[probe.valid..].fill(0x55); // initialized tail is not read data
    assert!(probe.payload_input(h.data, want).is_none());
    assert_eq!(
        db.payload_with_probe(&p, &h, Some(&probe), &b)
            .unwrap_err()
            .reason,
        Reason::CorruptObject
    );
    assert_eq!(b.live(), 0);
    let expired = Budget::new(&Limits {
        time: std::time::Duration::ZERO,
        ..Limits::default()
    });
    assert_eq!(
        db.payload_with_probe(&p, &h, Some(&probe), &expired)
            .unwrap_err()
            .reason,
        Reason::BudgetTime
    );
}

#[test]
fn actual_probe_never_enlarges_old_compressed_input_cap() {
    // Valid zlib output 'x', padded with legal empty blocks before the final
    // block. The 112-byte stream exceeds the old size=1 input cap of 65.
    let mut stream = vec![0x78, 0x01];
    for _ in 0..20 {
        stream.extend_from_slice(&[0, 0, 0, 0xff, 0xff]);
    }
    stream.extend_from_slice(&[1, 1, 0, 0xfe, 0xff, b'x', 0, 0x79, 0, 0x79]);
    assert_eq!(stream.len(), 112);
    assert_eq!(
        miniz_oxide::inflate::decompress_to_vec_zlib(&stream).unwrap(),
        b"x"
    );
    let fixture = Fixture::new(1, &stream);
    let db = fixture.db();
    let b = budget(1 << 20);
    let p = fixture.pack(&b);
    let (h, probe) = db.entry_head(&p, 12).unwrap();
    let (want, _, _) = pack_sizes(h.size, p.len - 20 - h.data).unwrap();
    assert_eq!(want, 65);
    assert_eq!(probe.payload_input(h.data, want).unwrap().len(), 65);
    assert_eq!(
        db.payload_with_probe(&p, &h, Some(&probe), &b)
            .unwrap_err()
            .reason,
        Reason::CorruptObject
    );
    assert_eq!(b.live(), 0);
}

#[test]
fn packed_read_and_cache_returns_still_verify_requested_object_identity() {
    let data = b"ordinary checked blob";
    let fixture = Fixture::new(
        data.len() as u64,
        &miniz_oxide::deflate::compress_to_vec_zlib(data, 6),
    );
    let oid = hash_object("blob", data).unwrap();
    for requested in [oid, Oid([0x42; 20])] {
        let db = fixture.db();
        let b = budget(1 << 20);
        let mut p = fixture.pack(&b);
        let mut index = vec![0; SHA_TABLE + 28 + 40];
        for first in requested.0[0] as usize..256 {
            index[FANOUT + first * 4..FANOUT + first * 4 + 4].copy_from_slice(&1u32.to_be_bytes());
        }
        index[SHA_TABLE..SHA_TABLE + 20].copy_from_slice(&requested.0);
        index[SHA_TABLE + 24..SHA_TABLE + 28].copy_from_slice(&12u32.to_be_bytes());
        p.idx = Charged::new(index, b.reserve(0).unwrap());
        *db.packs.borrow_mut() = Some(Rc::new(Charged::new(vec![p], b.reserve(0).unwrap())));
        for _ in 0..2 {
            let answer = db.read(&requested, &b);
            if requested == oid {
                assert_eq!(&answer.unwrap().data[..], data);
            } else {
                assert_eq!(answer.unwrap_err().reason, Reason::CorruptObject);
            }
        }
    }
}

#[test]
fn entry_head_never_reads_into_the_pack_trailer() {
    let fixture = Fixture::new(0, &[]);
    // Replace the fixture pack with 12-byte header + 1 ref-delta header byte + 20-byte trailer.
    let mut bytes = b"PACK\0\0\0\x02\0\0\0\x01".to_vec();
    bytes.push(0x70); // ref-delta (type 7, size 0), missing its 20-byte base oid
    bytes.extend_from_slice(&[0xaa; 20]); // pack trailer (must not be parsed as base oid)
    std::fs::write(fixture.path.join("pack"), &bytes).unwrap();
    let db = fixture.db();
    let b = budget(1 << 20);
    let mut p = fixture.pack(&b);
    p.len = bytes.len() as u64;
    let err = db
        .entry_head(&p, 12)
        .err()
        .expect("truncated ref-delta must fail");
    assert_eq!(err.reason, Reason::CorruptPack);
    assert!(
        err.detail.ends_with(": truncated ref-delta header"),
        "{err}"
    );
    // Offsets into header or trailer are also refused directly.
    for bad_off in [0, 11, bytes.len() as u64 - 20, bytes.len() as u64] {
        let err = db
            .entry_head(&p, bad_off)
            .err()
            .expect("out-of-bounds offset must fail");
        assert_eq!(err.reason, Reason::CorruptPack);
    }
}
