//! A tiny pack and pack-index writer, so the tests can build packs that git
//! would never write: deep delta chains, reference-delta cycles, entries
//! whose stream expands past their declared size.
#![allow(dead_code)]

use checkpoint_gitread::{hash_object, sha1, Oid};

pub fn zlib(data: &[u8]) -> Vec<u8> {
    miniz_oxide::deflate::compress_to_vec_zlib(data, 6)
}

pub enum Body {
    /// A whole object: type 1 commit, 2 tree, 3 blob, 4 tag.
    Whole(u8, Vec<u8>),
    /// An ofs-delta against the entry `back` entries earlier... by index.
    Ofs { base_index: usize, delta: Vec<u8> },
    /// An ofs-delta with an explicit (possibly wrong) distance.
    OfsRaw { distance: u64, delta: Vec<u8> },
    /// A ref-delta against an object id.
    Ref { base: Oid, delta: Vec<u8> },
}

pub struct Entry {
    pub body: Body,
    /// What the header claims for the size of the inflated payload; `None`
    /// means the honest length.
    pub declared: Option<u64>,
    /// Replace the zlib stream with these bytes (for bombs).
    pub stream: Option<Vec<u8>>,
}

impl Entry {
    pub fn whole(ty: u8, data: &[u8]) -> Entry {
        Entry {
            body: Body::Whole(ty, data.to_vec()),
            declared: None,
            stream: None,
        }
    }

    pub fn ofs(base_index: usize, delta: Vec<u8>) -> Entry {
        Entry {
            body: Body::Ofs { base_index, delta },
            declared: None,
            stream: None,
        }
    }

    pub fn reference(base: Oid, delta: Vec<u8>) -> Entry {
        Entry {
            body: Body::Ref { base, delta },
            declared: None,
            stream: None,
        }
    }
}

fn header(ty: u8, size: u64) -> Vec<u8> {
    let mut out = Vec::new();
    let mut c = (ty << 4) | (size & 15) as u8;
    let mut rest = size >> 4;
    while rest > 0 {
        out.push(c | 0x80);
        c = (rest & 0x7f) as u8;
        rest >>= 7;
    }
    out.push(c);
    out
}

fn ofs_encode(mut n: u64) -> Vec<u8> {
    let mut buf = vec![(n & 0x7f) as u8];
    n >>= 7;
    while n > 0 {
        n -= 1;
        buf.push(0x80 | (n & 0x7f) as u8);
        n >>= 7;
    }
    buf.reverse();
    buf
}

/// A delta that copies all of `base_len` bytes and then inserts `suffix`
/// (at most 127 bytes).
pub fn append_delta(base_len: usize, suffix: &[u8]) -> Vec<u8> {
    assert!(suffix.len() < 128 && base_len < 0x100_0000);
    let var = |mut v: usize| {
        let mut o = Vec::new();
        loop {
            let b = (v & 0x7f) as u8;
            v >>= 7;
            if v == 0 {
                o.push(b);
                break;
            }
            o.push(b | 0x80);
        }
        o
    };
    let mut d = var(base_len);
    d.extend(var(base_len + suffix.len()));
    // copy: offset 0 (no offset bytes), size = base_len (up to 3 bytes)
    let mut op = 0x80u8;
    let mut size_bytes = Vec::new();
    for b in 0..3 {
        let byte = ((base_len >> (8 * b)) & 0xff) as u8;
        if byte != 0 {
            op |= 0x10 << b;
            size_bytes.push(byte);
        }
    }
    d.push(op);
    d.extend(size_bytes);
    if !suffix.is_empty() {
        d.push(suffix.len() as u8);
        d.extend(suffix);
    }
    d
}

/// Build a pack. Returns the bytes and each entry's offset.
pub fn build_pack(entries: &[Entry]) -> (Vec<u8>, Vec<u64>) {
    let mut p = b"PACK".to_vec();
    p.extend(2u32.to_be_bytes());
    p.extend((entries.len() as u32).to_be_bytes());
    let mut offs = Vec::new();
    for e in entries {
        let at = p.len() as u64;
        offs.push(at);
        let (ty, payload, extra): (u8, &Vec<u8>, Vec<u8>) = match &e.body {
            Body::Whole(t, d) => (*t, d, Vec::new()),
            Body::Ofs { base_index, delta } => (6, delta, ofs_encode(at - offs[*base_index])),
            Body::OfsRaw { distance, delta } => (6, delta, ofs_encode(*distance)),
            Body::Ref { base, delta } => (7, delta, base.0.to_vec()),
        };
        p.extend(header(ty, e.declared.unwrap_or(payload.len() as u64)));
        p.extend(extra);
        match &e.stream {
            Some(s) => p.extend(s),
            None => p.extend(zlib(payload)),
        }
    }
    let sum = sha1(&p).unwrap();
    p.extend(sum);
    (p, offs)
}

/// A version 2 pack index for `(oid, offset)` pairs.
pub fn build_idx(pack: &[u8], objects: &[(Oid, u64)]) -> Vec<u8> {
    let mut objs: Vec<&(Oid, u64)> = objects.iter().collect();
    objs.sort_by_key(|o| o.0);
    let mut idx = vec![0xff, b't', b'O', b'c', 0, 0, 0, 2];
    let mut fan = [0u32; 256];
    for (o, _) in &objs {
        fan[o.0[0] as usize] += 1;
    }
    let mut run = 0;
    for f in fan.iter_mut() {
        run += *f;
        *f = run;
    }
    for f in fan {
        idx.extend(f.to_be_bytes());
    }
    for (o, _) in &objs {
        idx.extend(o.0);
    }
    for _ in &objs {
        idx.extend(0u32.to_be_bytes());
    }
    for (_, off) in &objs {
        idx.extend((*off as u32).to_be_bytes());
    }
    idx.extend(&pack[pack.len() - 20..]);
    let sum = sha1(&idx).unwrap();
    idx.extend(sum);
    idx
}

pub fn commit_text(msg: &str) -> Vec<u8> {
    format!(
        "tree 4b825dc642cb6eb9a060e54bf8d69288fbee4904\nauthor a <a@b> 1 +0000\ncommitter a <a@b> 1 +0000\n\n{msg}\n"
    )
    .into_bytes()
}

pub fn commit_oid(data: &[u8]) -> Oid {
    hash_object("commit", data).unwrap()
}
