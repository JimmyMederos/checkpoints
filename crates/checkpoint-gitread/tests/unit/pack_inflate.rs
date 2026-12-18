use super::*;
use crate::budget::Limits;
use miniz_oxide::deflate::compress_to_vec_zlib;
use miniz_oxide::inflate::core::DecompressorOxide;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

fn budget(memory: u64) -> Budget {
    Budget::new(&Limits {
        memory,
        ..Limits::default()
    })
}

fn decode(input: &[u8], size: usize) -> Result<Vec<u8>> {
    let mut out = vec![0; size];
    let n = inflate_pack_fixed(
        input,
        &mut out,
        &mut DecompressorOxide::new(),
        "test pack",
        &budget(u64::MAX),
    )?;
    out.truncate(n);
    Ok(out)
}

struct Fixture {
    path: PathBuf,
    compressed: usize,
}

impl Fixture {
    fn new(compressed: &[u8]) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "ckpt-gitread-pack-{}-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        let mut file = File::options()
            .create_new(true)
            .write(true)
            .open(path.join("payload"))
            .unwrap();
        file.write_all(compressed).unwrap();
        file.write_all(&[0; 20]).unwrap();
        Self {
            path,
            compressed: compressed.len(),
        }
    }

    fn read(&self, size: u64, budget: &Budget) -> Result<Charged<Vec<u8>>> {
        let db = Odb::new(Dir::open_root(&self.path).unwrap());
        let pack = Pack {
            name: Charged::new("fixture".to_string(), budget.reserve(0).unwrap()),
            idx: Charged::new(Vec::new(), budget.reserve(0).unwrap()),
            n: 0,
            file: File::open(self.path.join("payload")).unwrap(),
            len: self.compressed as u64 + 20,
        };
        let head = EntryHead {
            ty: 1,
            size,
            data: 0,
            ofs: 0,
            base: None,
        };
        db.payload(&pack, &head, budget)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        checkpoint_testdir::remove_tree(&self.path).unwrap();
    }
}

#[test]
fn fixed_decoder_accepts_zero_and_exact_output_and_checks_checksum() {
    for data in [
        Vec::new(),
        b"fixed output".to_vec(),
        vec![7; 2 * (128 << 10)],
    ] {
        let compressed = compress_to_vec_zlib(&data, 6);
        assert_eq!(decode(&compressed, data.len()).unwrap(), data);
        assert_eq!(decode(&compressed, data.len() + 1).unwrap(), data);
        let mut bad = compressed.clone();
        *bad.last_mut().unwrap() ^= 1;
        assert_eq!(
            decode(&bad, data.len()).unwrap_err().reason,
            Reason::CorruptObject
        );
    }
}

#[test]
fn output_overflow_and_truncation_keep_the_existing_refusals() {
    let compressed = compress_to_vec_zlib(b"larger than one", 6);
    for size in [0, 1, 14] {
        assert_eq!(
            decode(&compressed, size).unwrap_err().reason,
            Reason::InflateBomb
        );
    }
    for end in [0, 1, 2, compressed.len() - 1, compressed.len() - 4] {
        assert_eq!(
            decode(&compressed[..end], 15).unwrap_err().reason,
            Reason::CorruptObject
        );
    }
}

#[test]
fn bounded_input_windows_preserve_incompressible_output_history() {
    let mut random = 0x7b91_824du32;
    let data: Vec<u8> = (0..3 * (128 << 10))
        .map(|_| {
            random ^= random << 13;
            random ^= random >> 17;
            random ^= random << 5;
            random as u8
        })
        .collect();
    let compressed = compress_to_vec_zlib(&data, 6);
    assert!(compressed.len() > 2 * (128 << 10));
    assert_eq!(decode(&compressed, data.len()).unwrap(), data);
}

#[test]
fn checksum_split_at_an_input_window_still_reaches_stream_end() {
    const WINDOW: usize = 128 << 10;
    let (data, compressed) = (WINDOW - 128..WINDOW)
        .find_map(|n| {
            let data = vec![9; n];
            let compressed = compress_to_vec_zlib(&data, 0);
            ((WINDOW + 1..=WINDOW + 3).contains(&compressed.len())).then_some((data, compressed))
        })
        .expect("fixture checksum must straddle the input boundary");
    assert_eq!(decode(&compressed, data.len()).unwrap(), data);
    assert_eq!(
        decode(&compressed[..compressed.len() - 1], data.len())
            .unwrap_err()
            .reason,
        Reason::CorruptObject
    );
}

#[test]
fn complete_input_output_and_workspace_are_admitted_together() {
    let data = b"payload bytes";
    let compressed = compress_to_vec_zlib(data, 6);
    let fixture = Fixture::new(&compressed);
    let (input, output, total) = pack_sizes(data.len() as u64, compressed.len() as u64).unwrap();
    assert_eq!(input, compressed.len());
    assert_eq!(output, data.len());
    assert_eq!(
        total,
        (input + output + std::mem::size_of::<DecompressorOxide>()) as u64
    );
    let too_small = budget(total - 1);
    assert_eq!(
        fixture
            .read(data.len() as u64, &too_small)
            .unwrap_err()
            .reason,
        Reason::BudgetMemory
    );
    assert_eq!(too_small.live(), 0);
    let exact = budget(total);
    let out = fixture.read(data.len() as u64, &exact).unwrap();
    assert_eq!(&out[..], data);
    assert_eq!(
        exact.live(),
        data.len() as u64,
        "returned output retains its original admission"
    );
}

#[test]
fn short_stream_and_empty_payload_have_the_existing_payload_behavior() {
    let fixture = Fixture::new(&compress_to_vec_zlib(b"short", 6));
    assert_eq!(
        fixture.read(6, &budget(1 << 20)).unwrap_err().reason,
        Reason::CorruptPack
    );
    let empty = Fixture::new(&compress_to_vec_zlib(b"", 6));
    assert!(empty.read(0, &budget(1 << 20)).unwrap().is_empty());
}

#[test]
fn pack_layout_extremes_refuse_without_large_allocation_attempts() {
    assert_eq!(
        pack_sizes(u64::MAX, u64::MAX).unwrap_err().reason,
        Reason::BudgetSize
    );
    assert_eq!(
        pack_sizes(isize::MAX as u64 + 1, 0).unwrap_err().reason,
        Reason::BudgetSize
    );
    assert_eq!(
        pack_sizes(isize::MAX as u64, u64::MAX).unwrap_err().reason,
        Reason::BudgetSize
    );
    let (input, output, total) = pack_sizes(0, u64::MAX).unwrap();
    assert_eq!((input, output), (64, 0));
    assert_eq!(total, 64 + std::mem::size_of::<DecompressorOxide>() as u64);
}

#[test]
fn fixed_decoder_checks_the_call_deadline() {
    let compressed = compress_to_vec_zlib(b"deadline", 6);
    let expired = Budget::new(&Limits {
        time: std::time::Duration::ZERO,
        ..Limits::default()
    });
    let error = inflate_pack_fixed(
        &compressed,
        &mut [0; 8],
        &mut DecompressorOxide::new(),
        "expired pack",
        &expired,
    )
    .unwrap_err();
    assert_eq!(error.reason, Reason::BudgetTime);
    let fixture = Fixture::new(&compressed);
    let expired = Budget::new(&Limits {
        time: std::time::Duration::ZERO,
        memory: 0,
        ..Limits::default()
    });
    assert_eq!(
        fixture.read(8, &expired).unwrap_err().reason,
        Reason::BudgetTime
    );
    assert_eq!(expired.live(), 0);
}
