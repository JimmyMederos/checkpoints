use super::*;
use miniz_oxide::deflate::compress_to_vec_zlib;
use miniz_oxide::inflate::decompress_to_vec_zlib_with_limit;
use std::time::Duration;

fn budget(memory: u64) -> Budget {
    Budget::new(&Limits {
        memory,
        ..Limits::default()
    })
}

fn oracle(input: &[u8], cap: usize) -> std::result::Result<Vec<u8>, Reason> {
    decompress_to_vec_zlib_with_limit(input, cap).map_err(|error| {
        if error.status == TINFLStatus::HasMoreOutput {
            Reason::InflateBomb
        } else {
            Reason::CorruptObject
        }
    })
}

fn compare(input: &[u8], cap: usize) {
    let actual = inflate_for_testing(input, cap, "comparison").map_err(|error| error.reason);
    assert_eq!(
        actual,
        oracle(input, cap),
        "input={} cap={cap}",
        input.len()
    );
}

#[test]
fn whole_stream_matrix_matches_locked_convenience_decoder() {
    for len in [0, 1, 63, WINDOW - 1, WINDOW, WINDOW + 1, 3 * WINDOW + 17] {
        let data: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
        for level in [0, 6, 10] {
            let compressed = compress_to_vec_zlib(&data, level);
            for cap in [0, len.saturating_sub(1), len, len + 1, 4 * WINDOW] {
                compare(&compressed, cap);
            }
        }
    }
}

#[test]
fn finite_corruption_and_truncation_matrix_matches_old_reasons() {
    let data: Vec<u8> = (0..1536).map(|i| (i % 251) as u8).collect();
    let compressed = compress_to_vec_zlib(&data, 6);
    for end in 0..compressed.len() {
        compare(&compressed[..end], data.len());
    }
    for at in 0..compressed.len() {
        for bit in [1, 8, 128] {
            let mut changed = compressed.clone();
            changed[at] ^= bit;
            compare(&changed, data.len());
        }
    }
}

#[test]
fn first_stream_ignores_trailing_junk_or_second_stream() {
    let data = b"first stream";
    for suffix in [b"junk".to_vec(), compress_to_vec_zlib(b"second", 6)] {
        let mut compressed = compress_to_vec_zlib(data, 6);
        compressed.extend_from_slice(&suffix);
        compare(&compressed, data.len());
        assert_eq!(
            inflate_for_testing(&compressed, data.len(), "trailing").unwrap(),
            data
        );
    }
}

#[test]
fn long_backreferences_survive_replacement_and_output_windows() {
    let prefix: Vec<u8> = (0..32768)
        .map(|i| ((i * 13 + i / 251) % 256) as u8)
        .collect();
    let data = prefix.repeat(40);
    let compressed = compress_to_vec_zlib(&data, 9);
    assert!(compressed.len() * 2 < data.len() / 2);
    compare(&compressed, data.len());
    assert_eq!(
        inflate_for_testing(&compressed, data.len(), "history").unwrap(),
        data
    );
}

#[test]
fn checksum_split_at_full_output_still_validates_the_stream() {
    let (data, compressed) = (WINDOW - 128..WINDOW)
        .find_map(|n| {
            let data = vec![9; n];
            let compressed = compress_to_vec_zlib(&data, 0);
            ((WINDOW + 1..=WINDOW + 3).contains(&compressed.len())).then_some((data, compressed))
        })
        .expect("fixture checksum must straddle the input boundary");
    assert_eq!(
        inflate_for_testing(&compressed, data.len(), "checksum").unwrap(),
        data
    );
    let mut bad = compressed.clone();
    *bad.last_mut().unwrap() ^= 1;
    for input in [&bad[..], &compressed[..compressed.len() - 1]] {
        assert_eq!(
            inflate_for_testing(input, data.len(), "checksum")
                .unwrap_err()
                .reason,
            Reason::CorruptObject
        );
        compare(input, data.len());
    }
}

#[test]
fn owners_retain_output_and_body_charges_until_explicit_object_boundary() {
    let data = b"blob 4\0body";
    let compressed = compress_to_vec_zlib(data, 6);
    let b = budget(1 << 20);
    let out = inflate_loose_owned(&compressed, data.len(), "owner", &b).unwrap();
    assert_eq!(&*out, data);
    assert_eq!(b.live(), data.len() as u64, "state must already be freed");
    let body = copy_loose_body(&out[7..], &b).unwrap();
    assert_eq!(b.live(), (data.len() + 4) as u64);
    let object = into_owned_object(body, Kind::Blob);
    assert_eq!(&**object.data, b"body");
    assert_eq!(
        b.live(),
        (data.len() + 4) as u64,
        "Object keeps its body admission"
    );
    drop(out);
    assert_eq!(b.live(), 4);
    drop(object);
    assert_eq!(b.live(), 0);
}

#[test]
fn state_and_initial_requests_are_admitted_together_and_release_on_error() {
    let data = b"small";
    let compressed = compress_to_vec_zlib(data, 6);
    let total = request::<DecompressorOxide>(1).unwrap() + data.len() as u64;
    let short = budget(total - 1);
    assert_eq!(
        inflate_loose_owned(&compressed, data.len(), "short", &short)
            .err()
            .unwrap()
            .reason,
        Reason::BudgetMemory
    );
    assert_eq!(short.live(), 0);
    let exact = budget(total);
    let out = inflate_loose_owned(&compressed, data.len(), "exact", &exact).unwrap();
    assert_eq!(&*out, data);
    assert_eq!(exact.live(), data.len() as u64);
    drop(out);
    assert_eq!(exact.live(), 0);
    let broken = budget(total);
    assert_eq!(
        inflate_loose_owned(b"not zlib", data.len(), "broken", &broken)
            .err()
            .unwrap()
            .reason,
        Reason::CorruptObject
    );
    assert_eq!(broken.live(), 0);
}

#[test]
fn replacement_requires_full_old_plus_new_overlap() {
    let data = vec![7; 4096];
    let compressed = compress_to_vec_zlib(&data, 9);
    let initial = 2 * compressed.len();
    assert!(initial * 2 < data.len());
    let total = request::<DecompressorOxide>(1).unwrap() + (initial * 3) as u64;
    let short = budget(total - 1);
    assert_eq!(
        inflate_loose_owned(&compressed, data.len(), "growth", &short)
            .err()
            .unwrap()
            .reason,
        Reason::BudgetMemory
    );
    assert_eq!(short.live(), 0);
    let b = budget(1 << 20);
    let out = inflate_loose_owned(&compressed, data.len(), "growth", &b).unwrap();
    assert_eq!(&*out, &data);
    assert_eq!(b.live(), data.len() as u64);
    drop(out);
    assert_eq!(b.live(), 0);
}

#[test]
fn huge_cap_is_not_a_request_and_expired_entry_refuses() {
    let compressed = compress_to_vec_zlib(b"tiny", 6);
    assert_eq!(
        inflate_for_testing(&compressed, usize::MAX, "cap").unwrap(),
        b"tiny"
    );
    assert_eq!(
        request::<u8>(usize::MAX).unwrap_err().reason,
        Reason::BudgetSize
    );
    let expired = Budget::new(&Limits {
        time: Duration::ZERO,
        ..Limits::default()
    });
    assert_eq!(
        inflate_loose_owned(&compressed, 4, "expired", &expired)
            .err()
            .unwrap()
            .reason,
        Reason::BudgetTime
    );
    assert_eq!(expired.live(), 0);
}
