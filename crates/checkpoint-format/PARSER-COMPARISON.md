# Parser comparison — checkpoint-format

Gate 1 evidence per `GOVERNING-DIRECTION.md` §"Parser comparison" and
`VALID-V1-STORE.md` §8/§9. Date: 2026-08-20. Lane D ownership:
`crates/checkpoint-format/` only.

**Verdict: KEEP candidate A (the hand-written parser) as the production
parser. Candidate B (serde_json + guards + conversion) is built, working,
and acceptance-equivalent on every corpus — but it costs a dependency plus
its own hand-written scanning code, wins no judged criterion outright, and
loses two (depth law, refusal-detail fidelity). No production swap is
proposed; B lives test-only under `tests/parser_comparison/` and the claim
stays reproducible (commands at the bottom).**

## Candidates

- **A** — `src/parse.rs`: hand-rolled strict parser directly into the
  integer-only `JsonValue` model, with JS f64 number semantics (CL-3),
  duplicate-key last-wins (CL-4), lone-surrogate refusal (CL-6), UTF-8
  refusal, depth bound 1024 (ruling R-8), iterative with an explicit heap
  stack so deep input refuses rather than overflowing any thread stack,
  JS-style `$`-path refusal details.
- **B** — `tests/parser_comparison/candidate_b.rs`: lexical guard (size,
  UTF-8, depth) → serde_json (`unbounded_depth` + `disable_recursion_limit`)
  → iterative conversion into `JsonValue` with the shared `classify_number`.

## Judged criteria

### 1. Exact persisted compatibility — TIE (both pass everything)

| Corpus | Entries | Both accept, identical canonical bytes | Both refuse, same code+kind | Mismatches |
|---|---|---|---|---|
| node-oracle battery (`tests/shared/`) | 45 | 30 | 15 | 0 |
| lane C fixtures (all `.json`/`.jsonl`, 14 stores) | 118 | 117 | 1 (the deliberately truncated record) | 0 |
| hostile corpus (generated) | 141 | 41 | 100 | 0 |

Additionally `fixture_records_verify_identically_under_both` runs
`verify_record`/`compute_id` on every record-shaped fixture member under
both parses: verdicts and ids agree. The hostile corpus covers truncations
at every 7th byte of a record document, depth
128/129/511/512/513/600/1023/1024/1025/2000,
strings to 4 MiB, duplicate keys incl. `__proto__` (×1, ×2, ×1000), all
lone-surrogate shapes, invalid UTF-8 (raw, in-string, in-key), BOM, NUL,
number boundaries (±2^53∓1, i64/u64 edges, 1e±400, 1e-999, 5e-324, -0,
integral-valued `1e2`/`5.0`), 10k-key objects, 100k arrays, structural
malformed inputs. B as built is acceptance- and code-equivalent to A on all
of it.

### 2. Bounded resource use — A WINS (and B cannot close the gap for free)

Measured single-threaded with a counting global allocator
(`examples/parser_resources.rs`; a counting allocator inside a `cargo test`
target reads garbage from parallel test threads — confirmed empirically:
the 10k-key peak read 25 MB there vs 1.4 MB isolated — hence the example).

| Case (input bytes) | A peak live | B peak live | A cum. | B cum. |
|---|---|---|---|---|
| 10k-key object (159 KB) | 1.44 MB | 2.37 MB | 1.9 MB | 4.8 MB |
| 4 MiB string | 6.3 MB | 4.2 MB | 8.4 MB | 4.2 MB |
| 100k array (589 KB) | 6.3 MB | 10.5 MB | 8.9 MB | 16.8 MB |
| depth-512 nesting (1 KB) | 94 KB | 154 KB | 124 KB | 248 KB |
| depth-1024 nesting (2 KB, R-8 bound) | 188 KB | 308 KB | 248 KB | 496 KB |

Post-R-8 note: A is now iterative with an explicit heap stack (ruling R-8),
so the depth rows measure heap frames instead of native call-stack frames —
the deep-512 row moved 68 KB → 94 KB peak (~187 B/frame, linear in depth),
while every shallow-path row is byte-identical to the pre-R-8 recursive
parser. B's rows are unchanged (its code is untouched), which confirms the
measurement is stable run to run.

B builds the full `serde_json::Value` tree and then the `JsonValue` tree, so
containers peak ~1.6–2.3× A. B wins only the huge-single-string case
(serde memcpy's; A pushes char-by-char — an A-side optimization opportunity,
not a correctness issue). Timings are debug-build comparable (±2× either
way); no pathological case in either.

**The load-bearing fact is structural, not numeric**: serde_json's
recursion limit is compile-fixed at 128 and can only be *disabled*
(`unbounded_depth` + `disable_recursion_limit()`), never raised (verified
in serde_json-1.0.151 `src/de.rs`). Disabled-without-a-guard means hostile
deep input recurses the native stack during parse, and serde_json's own
docs warn a deep `Value` can overflow the stack again *on drop*. So B
REQUIRES the hand-written lexical depth guard (~50 LOC) to satisfy "refuse,
don't stack-overflow" — B cannot be assembled from serde_json alone.

### 3. Diagnosable typed failures — A WINS on detail fidelity

Both reach the typed refusal surface without touching the cannot-tell law
(that law governs I/O errors, which neither parser raises). Codes are the
contract (`VALID-V1-STORE` §8.4) and B matches A's codes on all 117
refusal corpus entries — but only because B's mapping layer contains:

- a lone-surrogate escape scanner (~60 LOC): serde_json's messages do not
  carry the classification (`"\ud800"` → "unexpected end of hex escape",
  `"\udfff"` → "lone leading surrogate in hex escape", `\u12"` → "EOF
  while parsing a string");
- a "number out of range" → `canonical/non-integer` map (serde_json refuses
  `1e400` at parse; JS parses it to Infinity and refuses at canonicalize —
  same code, different point).

**Detail divergence (B, documented)**: serde_json reports line/column; A
reproduces the JS `$.a[1]` paths byte-for-byte (canonical.mjs refusal
messages embed them). For number refusals B's detail `path` is `"$"`.

### 4. Fuzzability — TIE

Both candidates sit behind one signature, demonstrated as function pointers
through a single driver (`one_fuzz_target_shape_fits_both`):

```rust
fn parse(&[u8]) -> Result<JsonValue, CheckpointError>
```

Either is a drop-in cargo-fuzz target. (B's guard-first structure means a
fuzz build should keep `unbounded_depth` + the guard exactly as shipped.)

### 5. Maintainability — A WINS on total owned complexity

| | A | B |
|---|---|---|
| Owned code (excl. tests, excl. comments) | 381 LOC (`src/parse.rs`, incl. the `js_number_to_string` ECMAScript port) | 255 LOC (guard + classifier + surrogate scanner + iterative conversion) |
| External code taken on | none | serde_json 1.0.151 + transitives (serde, serde_core, itoa, ryu, unicode-ident, zmij) |
| Permanent hazard classes | none known | CL-3 exactness trap (serde_json parses integer literals EXACTLY into i64/u64 — `9007199254740993` stays exact in the raw `Value`; if that ever leaked to `canonicalize` it would hash different bytes and surface `record/id-mismatch` where JS raises `canonical/unsafe-integer`); insertion order silently byte-sorted by `BTreeMap` (harmless for canonical bytes, wrong for `stringify_json` unless the `preserve_order` feature is added) |

B's 255 LOC are smaller than A's 381, but B's ledger must also count the
dependency's attack/update surface and the fact that its trickiest parts
(guard, surrogate scanner, number remap) are precisely the hand-written
JSON-semantics code the dependency was meant to eliminate.

## Named blockers — proven with fixtures

1. **Lone-surrogate JSON escapes.** V8: `JSON.parse('"\ud800"')` ACCEPTS
   (lone-surrogate string); `canonicalize` re-escapes it, so stored record
   bytes are pure ASCII `\ud800` (hex `5c 75 64 38 30 30`, valid UTF-8) and
   the JS read path round-trips them stably — a JS-mintable store CAN carry
   lone-surrogate escapes, and no Rust `String` can hold the decoded value.
   This is pinned: CL-6 (format-locked refusal at canonical/decode
   boundaries) and INTERFACES.md ("a refusal, not a lossy conversion").
   Both candidates refuse with `json/lone-surrogate`
   (`blocker_lone_surrogates_refuse_identically`, hostile corpus
   `surrogate-*`). Reopening = owner ruling accepting lossy decode at a
   canonical boundary, per CL-6.
2. **Nesting deeper than 1024.** Measured on node v24.19.0: `JSON.parse` is
   ITERATIVE — it survived 2,000,000 nesting; `canonicalize` is recursive
   and RangeErrors between depth 1812 (ok) and 1875 (RangeError). The
   writer path (mint) and the read path (`records.read` → `verifyRecord` →
   `hashCanonical`) both go through `canonicalize`, so **the JS engine can
   neither mint nor re-read a record deeper than ~1.8k** — deep records are
   a raw RangeError in JS, not a typed refusal. The shipped lanes mint
   shallow payloads (<16 deep), but adversarial finding F-5 demonstrated a
   manifest payload nested 600 deep that the JS side reads intact while the
   old 512 bound refused it in Rust — falsifying the "persisted entities
   are shallow" premise this blocker originally rested on. **RESOLVED by
   ruling R-8 (2026-08-20): the shared law is now `MAX_DEPTH = 1024`** —
   above the demonstrated-valid 600 with margin, below the JS ceiling
   (~1812), so every accepted payload still round-trips through JS — **and
   the parser and canonicalizer are iterative with explicit heap stacks**,
   so a breach refuses `json/too-deep` / `canonical/too-deep` on any thread
   stack size instead of overflowing (proven on a 1 MiB stack at depth
   MAX_DEPTH+1 by `refusal_before_overflow_on_a_1_mib_stack`; the naive
   recursive raise SIGABRT'd there). B's serde-default (128) would be
   strictly worse; B-with-guard matches A exactly
   (`blocker_depth_bound_is_shared`: 1024 accepted, 1025/2000 →
   `json/too-deep`, both).
3. **Invalid UTF-8.** Premise demonstrated: every file the shipped writer
   creates that is later JSON-parsed (records, heads, config,
   current-head, journal lines) is written from `canonicalBytes` /
   `JSON.stringify` output — a JS string encoded to UTF-8 is always valid
   UTF-8 (even lone surrogates, which canonicalize has already escaped to
   ASCII; demonstrated: `Buffer.from(canonicalize(JSON.parse('"\ud800"')))`
   is pure ASCII). Blobs are arbitrary bytes but are never JSON-parsed.
   Therefore `json/invalid-utf8` refusal cannot reject a writable store —
   permissible per the governing rule. Both candidates refuse identically
   (`blocker_invalid_utf8_refuses_identically`, incl. BOM →
   `json/malformed`, matching `JSON.parse`'s SyntaxError; the `--state`
   floors-file BOM strip in `bin/checkpoint.mjs` is a CLI-floor behavior,
   not a parser behavior).

## JS-semantics surprises (classified per the governing rule)

- **S1. JSON.parse / canonicalize depth asymmetry** (iterative 2M vs
  RangeError ~1.8k): JS read path RangeErrors on deep records instead of a
  typed refusal. Non-contractual robustness gap in JS; Rust's typed
  `json/too-deep` is a strict improvement; no persisted bytes differ.
- **S2. serde_json exact integer parsing** (i64/u64): the CL-3 trap,
  closed in B's conversion, contract-locked refusal surface preserved.
  Proven: raw `serde_json::Value` for `9007199254740993` is
  `Number(9007199254740993)` exact; through B it refuses
  `canonical/unsafe-integer`, identical to A and to JS.
- **S3. serde_json `1e400` → "number out of range" parse error** where JS
  parses to Infinity and refuses at canonicalize: same refusal code after
  mapping, different refusal point; contract-compatible.
- **S4. `serde_json::Value` uses BTreeMap (byte-ordered keys)**: canonical
  bytes unaffected (canonicalize re-sorts by UTF-16); insertion order is
  lost, so B-parse → `stringify_json` would not be JS-faithful without the
  `preserve_order` feature. Observable only through `stringify_json`;
  identity bytes unaffected. Non-contractual detail; recorded in case B is
  ever promoted.
- **S5. Refusal detail shape**: B carries line/column; A carries JS
  `$`-paths byte-identical to canonical.mjs messages. Codes identical.
  Non-contractual detail.

## Panic surface

Neither candidate panicked anywhere on the 304-corpus-entry run; every
failure is a typed `CheckpointError`. B's one structural panic risk
(deep-`Value` recursive drop) is neutralized by the guard bounding depth
before serde_json runs, and by the conversion moving children out
iteratively.

## Reproduce

```
cargo test -p checkpoint-format                       # unit + oracle + comparison
cargo test -p checkpoint-format --test parser_comparison -- --nocapture
cargo run  -p checkpoint-format --example parser_resources   # resource CSV
cargo run  -p checkpoint-format --example serde_probe        # raw serde_json behaviors
cargo run  -p checkpoint-format --example serde_probe2
```

Node oracle ground truth: `tests/oracle.rs` (skips loudly without node;
`CKPT_FORMAT_ORACLE=required` makes it a hard failure).

## Dependency record delta (for DEPENDENCY_POLICY.md at integration)

- Added DEV-dependencies only, in `crates/checkpoint-format/Cargo.toml`:
  `serde_json = { version = "1", default-features = false, features =
  ["std", "unbounded_depth"] }` and `serde = { version = "1",
  default-features = false }` (named only for the `Deserialize` trait;
  already serde_json's mandatory transitive). Cargo.lock gained serde_json
  1.0.151 and transitives. No production code path uses them; removal
  boundary = delete `tests/parser_comparison/`, `examples/serde_probe*.rs`,
  `examples/parser_resources.rs`, and the dev-dependency block.
