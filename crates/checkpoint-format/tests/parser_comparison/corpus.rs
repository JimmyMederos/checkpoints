//! Corpus for the parser comparison: the shared canonical battery, lane C's
//! 14 fixtures (every .json/.jsonl in them), and a generated hostile corpus.

/// A named corpus entry: raw input bytes.
pub struct CorpusEntry {
    pub name: String,
    pub bytes: Vec<u8>,
}

impl CorpusEntry {
    fn new(name: impl Into<String>, bytes: impl Into<Vec<u8>>) -> Self {
        CorpusEntry {
            name: name.into(),
            bytes: bytes.into(),
        }
    }
}

/// The hostile corpus: truncations, depth, size, duplicates, surrogates,
/// encoding, number boundaries, shape abuse.
pub fn hostile_corpus() -> Vec<CorpusEntry> {
    let mut corpus = Vec::new();

    // --- truncated at many offsets ---
    let doc = r#"{"schema_version":"1.0","project_id":"p","root_id":"r","producer":{"app":"a","version":"1"},"ts":"2026-08-20T00:00:00.000Z","parents":[],"timeline_id":"default","lanes":{"env":{"entries":{"KEY":{"sealed":"a2V5"}}}},"id":"ab","short_serial":"ab","integrity":"cd"}"#;
    for i in (0..doc.len()).step_by(7) {
        corpus.push(CorpusEntry::new(format!("truncated@{i}"), &doc[..i]));
    }

    // --- deep nesting around the shared 1024 law (ruling R-8), and beyond ---
    for depth in [128, 129, 511, 512, 513, 600, 1023, 1024, 1025, 2000] {
        corpus.push(CorpusEntry::new(
            format!("deep-{depth}"),
            format!("{}1{}", "[".repeat(depth), "]".repeat(depth)),
        ));
        corpus.push(CorpusEntry::new(
            format!("deep-object-{depth}"),
            format!("{}1{}", "{\"k\":".repeat(depth), "}".repeat(depth)),
        ));
    }

    // --- huge strings ---
    for size in [1 << 16, 1 << 20, 1 << 22] {
        corpus.push(CorpusEntry::new(
            format!("big-string-{size}"),
            format!("\"{}\"", "a".repeat(size)),
        ));
    }

    // --- duplicate keys, incl. __proto__ ---
    corpus.push(CorpusEntry::new("dup-simple", r#"{"a":1,"a":2}"#));
    corpus.push(CorpusEntry::new("dup-proto", r#"{"__proto__":1,"a":2}"#));
    corpus.push(CorpusEntry::new(
        "dup-proto-twice",
        r#"{"__proto__":1,"__proto__":2}"#,
    ));
    corpus.push(CorpusEntry::new(
        "dup-many",
        format!(
            "{{{}}}",
            (0..1000)
                .map(|i| format!("\"k{i}\":{i},\"k{i}\":{}", i + 1))
                .collect::<Vec<_>>()
                .join(",")
        ),
    ));

    // --- lone surrogates and escapes ---
    for (name, text) in [
        ("surrogate-lone-high", r#""\ud800""#),
        ("surrogate-lone-low", r#""\udfff""#),
        ("surrogate-high-then-char", r#""\ud800A""#),
        ("surrogate-high-then-space", r#""\ud800 ""#),
        ("surrogate-high-then-high", r#""\ud800\ud800""#),
        ("surrogate-high-then-nonlow-escape", r#""\ud800A""#),
        ("surrogate-pair-ok", r#""\ud83d\ude00""#),
        ("surrogate-pair-boundary-lo", r#""\ud800\udc00""#),
        ("surrogate-pair-boundary-hi", r#""\udbff\udfff""#),
        ("surrogate-escaped-backslash", r#""\\ud800""#), // literal text d800, NOT an escape
        ("escape-bad", r#""\x""#),
        ("escape-truncated", r#""\u12""#),
        ("escape-eof", r#""\"#),
    ] {
        corpus.push(CorpusEntry::new(name, text));
    }

    // --- encoding ---
    corpus.push(CorpusEntry::new("utf8-bom", b"\xef\xbb\xbf{}".to_vec()));
    corpus.push(CorpusEntry::new(
        "utf8-invalid-in-string",
        b"\"\xff\"".to_vec(),
    ));
    corpus.push(CorpusEntry::new("utf8-invalid-raw", b"\xff".to_vec()));
    corpus.push(CorpusEntry::new(
        "utf8-invalid-in-key",
        vec![b'{', b'"', 0xc3, 0x28, b'"', b':', b'1', b'}'],
    ));
    corpus.push(CorpusEntry::new("utf8-nul", b"[1,\x00]".to_vec()));
    corpus.push(CorpusEntry::new("utf8-replacement-char-ok", "\"\u{FFFD}\""));

    // --- numbers at every boundary ---
    for text in [
        "0",
        "-0",
        "0.0",
        "1e2",
        "5.0",
        "2.5e3",
        "1E+05",
        "9007199254740991",
        "-9007199254740991",
        "9007199254740992",
        "-9007199254740992",
        "9007199254740993",
        "9223372036854775807",
        "9223372036854775808",
        "18446744073709551615",
        "18446744073709551616",
        "1e20",
        "1e21",
        "-1e21",
        "1e400",
        "-1e400",
        "1e-999",
        "0.1",
        "1.5",
        "1e-3",
        "5e-324",
        "2.2250738585072014e-308",
        "01",
        "+1",
        ".5",
        "1.",
        "1e",
        "1e+",
        "NaN",
        "Infinity",
        "-Infinity",
    ] {
        corpus.push(CorpusEntry::new(format!("number-{text}"), text));
    }

    // --- structural malformed ---
    for (name, text) in [
        ("mal-empty", ""),
        ("mal-ws-only", "   \n\t "),
        ("mal-trailing", "1 2"),
        ("mal-trailing-comma-arr", "[1,]"),
        ("mal-trailing-comma-obj", r#"{"a":1,}"#),
        ("mal-unterminated-string", "\"abc"),
        ("mal-unterminated-array", "[1,2"),
        ("mal-unterminated-object", r#"{"a":1"#),
        ("mal-literal", "nul"),
        ("mal-literal-2", "truex"),
        ("mal-lone-comma", ","),
        ("mal-lone-close", "]"),
        ("mal-missing-colon", r#"{"a" 1}"#),
        ("mal-missing-key", r#"{:1}"#),
        ("mal-single-quotes", "'a'"),
        ("mal-raw-tab-in-string", "\"a\tb\""),
        ("mal-raw-newline-in-string", "\"a\nb\""),
        ("mal-second-value", "{} {}"),
    ] {
        corpus.push(CorpusEntry::new(name, text));
    }

    // --- 10k-key object ---
    corpus.push(CorpusEntry::new(
        "wide-10k-keys",
        format!(
            "{{{}}}",
            (0..10_000)
                .map(|i| format!("\"key{i:05}\":{i}"))
                .collect::<Vec<_>>()
                .join(",")
        ),
    ));

    // --- wide array, whitespace storm ---
    corpus.push(CorpusEntry::new(
        "wide-100k-array",
        format!(
            "[{}]",
            (0..100_000)
                .map(|i| i.to_string())
                .collect::<Vec<_>>()
                .join(",")
        ),
    ));
    corpus.push(CorpusEntry::new(
        "whitespace-storm",
        format!("{}{}{}", " ".repeat(1 << 16), "1", " ".repeat(1 << 16)),
    ));

    corpus
}

/// Every .json / .jsonl member of lane C's 14 fixtures (read-only). .jsonl
/// files contribute one entry per non-empty line.
pub fn lane_c_corpus() -> Vec<CorpusEntry> {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../checkpoint-conformance/fixtures")
        .canonicalize()
        .expect("lane C fixtures must exist");
    let mut corpus = Vec::new();
    let mut stack = vec![root.clone()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().and_then(|e| e.to_str()) == Some("json") {
                corpus.push(CorpusEntry::new(
                    path.strip_prefix(&root)
                        .unwrap()
                        .to_string_lossy()
                        .into_owned(),
                    std::fs::read(&path).unwrap(),
                ));
            } else if path.extension().and_then(|e| e.to_str()) == Some("jsonl") {
                let text = std::fs::read_to_string(&path).unwrap();
                for (index, line) in text.lines().filter(|l| !l.trim().is_empty()).enumerate() {
                    corpus.push(CorpusEntry::new(
                        format!(
                            "{}#line{}",
                            path.strip_prefix(&root).unwrap().to_string_lossy(),
                            index + 1
                        ),
                        line,
                    ));
                }
            }
        }
    }
    corpus.sort_by(|a, b| a.name.cmp(&b.name));
    corpus
}
