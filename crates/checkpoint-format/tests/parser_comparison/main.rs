//! Parser comparison harness.
//!
//! Candidate A = this crate's hand-written parser (`parse_json_bytes`).
//! Candidate B = serde_json + lexical guard + conversion (`candidate_b`).
//!
//! Both run over: the shared node-oracle battery, the 14 conformance fixtures, and
//! a generated hostile corpus. Compared: acceptance agreement, refusal-code
//! agreement, and canonical output bytes where both accept. Resource use is
//! measured single-threaded by `examples/parser_resources.rs` (a counting
//! global allocator cannot isolate parallel test threads, so it lives in a
//! single-threaded binary, not in this target).

mod candidate_b;
mod corpus;

use candidate_b::parse_b;
use checkpoint_format::canonical::{canonical_bytes, canonicalize};
use checkpoint_format::records::{compute_id, verify_record};
use checkpoint_format::{parse_json_bytes, JsonValue};

#[path = "../shared/mod.rs"]
mod shared;

// --- comparison driver ----------------------------------------------------

type ParseFn = fn(&[u8]) -> Result<JsonValue, checkpoint_format::CheckpointError>;

fn parse_a(bytes: &[u8]) -> Result<JsonValue, checkpoint_format::CheckpointError> {
    parse_json_bytes(bytes)
}

const PARSERS: [(&str, ParseFn); 2] = [("A", parse_a), ("B", parse_b)];

struct Agreement {
    total: usize,
    both_accept: usize,
    both_refuse_same_code: usize,
    mismatches: Vec<String>,
}

fn compare_entry(entry: &corpus::CorpusEntry) -> Agreement {
    let mut agreement = Agreement {
        total: 1,
        both_accept: 0,
        both_refuse_same_code: 0,
        mismatches: Vec::new(),
    };
    let a = parse_a(&entry.bytes);
    let b = parse_b(&entry.bytes);
    match (&a, &b) {
        (Ok(va), Ok(vb)) => {
            let ca = canonical_bytes(va).expect("accepted values canonicalize");
            let cb = canonical_bytes(vb).expect("accepted values canonicalize");
            if ca == cb {
                agreement.both_accept = 1;
            } else {
                agreement.mismatches.push(format!(
                    "{}: canonical bytes differ: A={} B={}",
                    entry.name,
                    String::from_utf8_lossy(&ca),
                    String::from_utf8_lossy(&cb)
                ));
            }
        }
        (Err(ea), Err(eb)) => {
            if ea.code == eb.code && ea.kind == eb.kind {
                agreement.both_refuse_same_code = 1;
            } else {
                agreement.mismatches.push(format!(
                    "{}: refusal codes differ: A={} B={}",
                    entry.name, ea.code, eb.code
                ));
            }
        }
        _ => agreement.mismatches.push(format!(
            "{}: acceptance differs: A={} B={}",
            entry.name,
            a.as_ref()
                .map(|_| "ok".to_string())
                .unwrap_or_else(|e| e.code.to_string()),
            b.as_ref()
                .map(|_| "ok".to_string())
                .unwrap_or_else(|e| e.code.to_string()),
        )),
    }
    agreement
}

/// Run the comparison on a thread with a stack sized for the comparison
/// itself. Candidate B is a serde_json oracle whose recursive descent over a
/// depth-1024 document needs more than the 2 MiB default test-thread stack in
/// a Windows debug build (the production parser is separately proved to fit
/// in 1 MiB: `parse::tests::refusal_before_overflow_on_a_1_mib_stack`).
fn compare_corpus(name: &str, entries: Vec<corpus::CorpusEntry>) {
    let name = name.to_string();
    std::thread::Builder::new()
        .stack_size(16 << 20)
        .spawn(move || compare_corpus_inner(&name, entries))
        .expect("spawn the comparison thread")
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
}

fn compare_corpus_inner(name: &str, entries: Vec<corpus::CorpusEntry>) {
    let mut total = Agreement {
        total: 0,
        both_accept: 0,
        both_refuse_same_code: 0,
        mismatches: Vec::new(),
    };
    for entry in &entries {
        let agreement = compare_entry(entry);
        total.total += 1;
        total.both_accept += agreement.both_accept;
        total.both_refuse_same_code += agreement.both_refuse_same_code;
        total.mismatches.extend(agreement.mismatches);
    }
    eprintln!(
        "[{name}] {} entries: {} both-accept-identical-bytes, {} both-refuse-same-code, {} mismatches",
        total.total,
        total.both_accept,
        total.both_refuse_same_code,
        total.mismatches.len()
    );
    assert!(
        total.mismatches.is_empty(),
        "{name} corpus disagreements:\n{}",
        total.mismatches.join("\n")
    );
}

#[test]
fn agree_on_node_oracle_battery() {
    let entries: Vec<corpus::CorpusEntry> = shared::canonical_cases()
        .into_iter()
        .map(|(name, input)| corpus::CorpusEntry {
            name: name.to_string(),
            bytes: input.as_bytes().to_vec(),
        })
        .collect();
    compare_corpus("oracle-battery", entries);
}

#[test]
fn agree_on_lane_c_fixtures() {
    compare_corpus("lane-c-fixtures", corpus::lane_c_corpus());
}

#[test]
fn agree_on_hostile_corpus() {
    compare_corpus("hostile", corpus::hostile_corpus());
}

/// Where both accept a conformance fixture record, identity must agree too:
/// same computed id, same verify verdict.
#[test]
fn fixture_records_verify_identically_under_both() {
    for entry in corpus::lane_c_corpus() {
        let (Ok(a), Ok(b)) = (parse_a(&entry.bytes), parse_b(&entry.bytes)) else {
            continue;
        };
        let (Some(oa), Some(ob)) = (a.as_object(), b.as_object()) else {
            continue;
        };
        // Only objects carrying record-ish keys are records; verify_record
        // refuses cleanly otherwise — the VERDICTS must agree either way.
        if oa.contains_key("integrity") && oa.contains_key("id") {
            let va = verify_record(oa);
            let vb = verify_record(ob);
            assert_eq!(
                va.as_ref().map(|_| ()).map_err(|e| e.code),
                vb.as_ref().map(|_| ()).map_err(|e| e.code),
                "verify verdicts differ on {}",
                entry.name
            );
            if va.is_ok() {
                assert_eq!(
                    compute_id(oa).unwrap().as_str(),
                    compute_id(ob).unwrap().as_str(),
                    "ids differ on {}",
                    entry.name
                );
            }
        }
    }
}

/// Both parsers behind one `fn parse(&[u8])` shape: the fuzz-target
/// contract. Demonstrated by dispatching through a function pointer.
#[test]
fn one_fuzz_target_shape_fits_both() {
    let input = br#"{"a":[1,2,{"b":"c"}]}"#;
    for (_name, parser) in PARSERS {
        let value = parser(input).expect("parses");
        assert!(canonicalize(&value).is_ok());
    }
}

/// Blocker fixture: lone-surrogate escapes. What V8 does is pinned by the
/// node oracle; here both candidates must REFUSE with json/lone-surrogate
/// (format-locked).
#[test]
fn blocker_lone_surrogates_refuse_identically() {
    for input in [
        r#""\ud800""#,
        r#""\udfff""#,
        r#"{"k":"\ud800"}"#,
        r#""\ud800A""#,
    ] {
        for (pname, parser) in PARSERS {
            let err = parser(input.as_bytes()).unwrap_err();
            assert_eq!(err.code, "json/lone-surrogate", "parser {pname} on {input}");
        }
    }
}

/// Blocker fixture: depth. The shared 1024 bound (raised from 512
/// after a valid 600-deep payload was found) binds both candidates equally; serde_json's
/// own 128 limit never fires (guard first).
#[test]
fn blocker_depth_bound_is_shared() {
    use checkpoint_format::parse::MAX_DEPTH;
    for depth in [MAX_DEPTH, MAX_DEPTH + 1, 2000] {
        let input = format!("{}1{}", "[".repeat(depth), "]".repeat(depth));
        for (pname, parser) in PARSERS {
            let result = parser(input.as_bytes());
            if depth <= MAX_DEPTH {
                assert!(result.is_ok(), "parser {pname} must accept depth {depth}");
            } else {
                assert_eq!(
                    result.unwrap_err().code,
                    "json/too-deep",
                    "parser {pname} must refuse depth {depth}"
                );
            }
        }
    }
}

/// Blocker fixture: invalid UTF-8 refuses identically in both candidates.
#[test]
fn blocker_invalid_utf8_refuses_identically() {
    for input in [&b"\"\xff\""[..], &b"\xff"[..], &b"\xef\xbb\xbf{}"[..]] {
        for (pname, parser) in PARSERS {
            let result = parser(input);
            assert!(result.is_err(), "parser {pname} must refuse {input:?}");
        }
        // Note: BOM is json/malformed (not invalid-utf8 — it IS valid
        // UTF-8), matching JSON.parse's SyntaxError.
        assert_eq!(
            parse_a(input).unwrap_err().code,
            parse_b(input).unwrap_err().code
        );
    }
}
