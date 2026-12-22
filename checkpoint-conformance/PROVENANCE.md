# Conformance corpus provenance

The corpus is frozen. It was minted by the original JavaScript engine, which is
no longer in this repository, so the generator scripts were removed too; they are
in the history as `checkpoint-conformance/gen/` at commit `5607679c`. The
expected answers were recaptured from that engine and byte-compared before it was
retired. Never edit a fixture or an expected answer to make Rust pass.

`fixture-hashes.txt` pins every fixture byte. To check or rewrite it (GNU tools):

```
cd checkpoint-conformance/fixtures
find . -type f -printf '%P\0' | LC_ALL=C sort -z | xargs -0 sha256sum | cmp - ../fixture-hashes.txt
```

## Engine provenance (pinned)

- Minting authority: the frozen JS engine at `packages/checkpoint-engine/`, imported from `src/index.mjs`, never edited.
- Pinned engine commit: `66f99a0caf12c893c25f5445eecf63865702c79d`
- Pinned engine tree: `9005218a7c0f6a4964bfa07389c97477eaab1f42`
- Runtime: node v24, zero dependencies, Node builtins only.

## Determinism techniques

- **Entropy**: `crypto.randomBytes` is overridden with a counter-seeded sha256 stream via `createRequire("node:module")` + `require("node:crypto")`, BEFORE the engine is dynamically imported, and left patched for the whole generator run. (Patching through `import crypto from "node:crypto"` does NOT work on node v24 — the ESM default export is not the live exports object the engine's named imports read; the require route is. Verified empirically.) The stream is re-seeded per fixture (`checkpoint-conformance/prng-v1` + fixture name), so each fixture's sealed envelopes and KDF salt depend on nothing outside the fixture.
- **Clocks**: every store is opened with `openStore({ now })` over a per-fixture mutable clock starting at a fixed epoch; every verb that accepts a timestamp gets one pinned (`checkpoint({ts})`, `captureFiles({now})`, `captureEnv({now, captureId})` with a FIXED captureId, `captureFloorCursors` with a stepping ISO-string clock, and `verifyStore`/`proveCheckpoint`/`log`/`graph`/`roots`/`journalHorizonFor` with a fixed answer-time ms, recorded per fixture as `constants.answer_now`).
- **Identities**: `projectId` = `conformance/project`, `rootId` = `conformance/root`, `producer` = `checkpoint-conformance@1.0.0`, files-lane `rootId` per fixture (see each expected file's `constants.files_root_id`), ENV key `conformance-key@v1` = 32 bytes of 0x03.
- **Paths**: captured work roots are scratch dirs under `.work/`; only relative paths enter manifests. Captured answers embed absolute paths (store root, prove target); those are normalized to `$STORE`/`$WORK`/`$TMPDIR` tokens before canonicalization, so expected files are byte-identical regardless of where the corpus is generated.
- **Modes**: every work-root file is chmodded before capture (0o644; 0o755 where a fixture exercises executables). Fixture store files are mode-normalized (files 0o644, dirs 0o755) after answer capture, so the generating machine's umask cannot leak into the tree.
- **Expected bytes**: expected files are written with the engine's own `canonicalize` plus one trailing newline. `fixture_tree_sha256` in each expected file is a sha256 over the sorted `relpath hash` lines of the fixture tree (bytes only, no modes/mtimes), taken after minting and asserted unchanged across answer capture.
- **Envelope-RNG carve-out (writer-lanes)**: envelope salts/nonces ARE entropy; they are deterministic here only because the PRNG pins `crypto.randomBytes` at generation time, so a Rust re-seal can never reproduce them. The writer-lanes fixture therefore splits its answers: identity keys (record id/integrity/serial, per-lane manifest hashes) pin the JS-minted bytes and the Rust arm republishes THE COMMITTED lane payloads through checkpoint-store's save prefix (the documented carve-out — env envelopes ride over verbatim), while reconstruction keys (files manifest hash — the fully-deterministic single-lane assertion, env open-roundtrip by plaintext sha256, state barrier/window/cursors) are reproduced from genuinely recaptured inputs with no carve-out. See the fixture's notes block.

## Answer conventions

- A verb that succeeds carries its raw verdict object.
- A verb that refuses carries `{ "thrown": { code, message, detail? } }` — the refusal IS the engine's answer; match on `code`.
- A verb deliberately not run carries `{ "skipped": "<reason>" }`.
- `prove` on deliberately damaged fixtures is captured against a throwaway `fs.cp` copy under `.work`, because prove reads through the real CAS, which quarantines a corrupt blob — a write the fixture must never see. The copy runs with `proveAnswer`'s own `into` path, so after `$WORK` normalization the `prove` answer is byte-identical to a direct run's; `prove_on_copy` pins the same refusal again wrapped in the copy note. (Audit correction 6: these `prove` answers were once `{skipped}`; the JS verb always answered them — the skip was fixture-write safety, not a missing answer.) The same applies to `prove_damaged_copy` in prove-recovery. No other verb used here mutates a store: `verifyStore` hashes objects itself precisely to avoid the quarantine side effect.
- `reachability.reachable.objects` is the engine's Map serialized as a key-sorted array; `journal_horizon.offered_seqs` is the engine's Set serialized sorted. Both conversions are ordering-only.

## Fixtures

### empty-store

An initialized store with zero checkpoints: layout dirs, store.json, no records/heads/journal. Pins the empty-store answers — every record/head list is empty, verify is intact, and log/prove refuse with store/empty.

### single-files

One checkpoint, one FILES lane, three small text files — bin/run.sh carries mode 0o755, the rest 0o644. The minimal non-empty store; prove earns `proved`.

### link-modes

Audit correction 4 corpus leg: one checkpoint whose FILES lane carries every entry shape the lane records — plain files at three OBSERVED POSIX modes (readme.txt 0o644, bin/run.sh 0o755 executable, etc/secret.conf 0o600 private) and four symlinks captured AS LINKS, never followed (§2a law 3): `latest` -> `bin/run.sh` (a file), `conf` -> `etc` (a directory), `broken` -> `no/such/target` (dangling: capture records it, restore recreates it, prove reads it back matched), `escape` -> `../outside` (a target that LEAVES the root: writing the link never writes THROUGH it, so restore recreates it and prove matches it by target string). prove earns `proved` with 3 files + 4 links all matched; verify counts only the 4 content objects, a link having no content object. PLATFORM: captured on Linux; modes are observable POSIX-only — on win32 MODE_OBSERVABLE=false and prove's mode rows answer `unenforceable` instead of `matched`. That is a documented platform split, not corpus drift; the committed corpus is the Linux capture.

### branched-graph

main holds three chained checkpoints (the third is minted with promote: true, so main is a promoted-pin root). `experiment` forks main's MIDDLE checkpoint and gains one divergent checkpoint; `archive-c1` forks the FIRST. current-head.json stays on main: neither fork nor a checkpoint on another head moves it — only load/setCurrent do.

### full-lanes

FILES + sealed ENV + report-only STATE in checkpoint 1; checkpoint 2 captures FILES only, so its record DROPS env and state (carry-forward is for lanes the minting registry does not know). ENV uses two fixed providers and the fixed conformance key; STATE uses fixed fake floor paths with an injected readCursor and a stepping ISO clock, so its barrier is an honest `assemblage` with a real window. verify is captured WITH the key (sealed entries open intact) and WITHOUT it (sealed entries cannot-tell).

### scoped-save

The work root holds THREE files; the capture scope names TWO. The manifest records scope.selectors, and extra/c.txt appears nowhere — absence-because-out-of-scope, the third fact §2a law 1 keeps distinct.

### diff-and-fork

Two checkpoints on main with one file changed, one removed, one added, one untouched; `side` forks the FIRST and makes its own edit. Expected answers pin diffCheckpoints at both detail levels, the since-fork three-way form, and findForkPoint for a parted pair (main vs side) and an ancestor pair (c1 vs c2).

### writer-basics

Gate 2 writer journey, minted WITHOUT head movement or journal (save ordering law: Gate 2 ends at record publication) using ONLY the frozen engine's low-level exports — BlobStore.putBytes for two seeded content blobs, writeManifest for a hand-built files-lane payload, RecordStore.mint for one record over empty parents. store.json is replicated byte-exactly as openStore bootstrap's writeConfig writes it (omit/hashCanonical/canonicalBytes/durableWrite + DEFAULT_SCRYPT + registry.snapshot(); writeConfig itself is module-private), with the KDF salt pinned via constants.kdf_salt_b64 — cited per the determinism law: pinned HERE, never in the engine. Expected answers are computed BY THE ENGINE at mint time and recomputed at recapture from the committed bytes alone: config integrity, blob hashes (re-hashed through the CAS read path), manifest hash, record id/serial/integrity.

### writer-lanes

Gate 2 Wave 2 MULTI-LANE writer journey, minted WITHOUT head movement or journal using ONLY the frozen engine's low-level exports, exactly like writer-basics: BlobStore.putBytes for three seeded content blobs (etc/app.conf carries the mode fact 0o600), writeManifest for a hand-built files payload (captured_at pinned at EPOCH+1000), an ENV payload from captureEnv over two fixed providers sealed with the pinned conformance key (captured_at EPOCH+2000, fixed capture id), a STATE payload from captureFloorCursors over two floors at PINNED literal paths with an injected byte-offset cursor and NO transaction token — barrier is therefore the honest `assemblage` with window EPOCH+3000..EPOCH+4000 from the stepping ISO clock — and one record over empty parents at ts EPOCH+5000. store.json replicates writeConfig byte-exactly with the KDF salt pinned via KDF salt pinned via constants.kdf_salt_b64. DETERMINISM DISCIPLINE (approach (b), documented): envelope salts/nonces are entropy — deterministic HERE only because the generator's PRNG pins crypto.randomBytes, so the Rust side can never re-seal to the same bytes. The corpus therefore splits its answers. IDENTITY keys (record id/integrity/serial, per-lane manifest hashes) pin the JS-minted bytes; the Rust arm republishes THE COMMITTED lane payloads through checkpoint-store's save_prefix into a fresh disposable store — the ONE documented entropy carve-out (env envelopes ride over verbatim) — and asserts the minted record is byte-identical, proving record-minting parity given identical manifests. RECONSTRUCTION keys are reproducible WITHOUT any carve-out: the Rust arm genuinely recaptures all three lanes via save_journey over the same logical inputs (seeded tree in a temp root; env entries injected as process-provider entries read from the live environment, set then restored; floors as temp files of known sizes) and asserts: the FILES lane manifest hash EXACTLY (the fully-deterministic single-lane assertion — no envelope, no absolute path enters it), each envelope OPENED back to plaintext via integrity open_value (compared by sha256 of the plaintext, never by ciphertext bytes), and the state barrier/window/cursors exactly — EXCEPT the window's closing edge, the one CLASSIFIED divergence D-3 (compare.rs): the frozen engine stamps read_at on readable floor rows too (state-lane.mjs:211), so its assemblage window closes wider than checkpoint-capture's two-observation window over the same floors; the started edge and every floor row are exact.

### history-window

Twelve lane-less checkpoints whose timestamps stride backwards from the pinned answer clock: checkpoint i is (125 - 10*i) days old. Against the 30-day hide window that hides 9 of 12 log rows (i<=9 are older than 30 days); against the 90-day journal horizon, entries 1 and 2 are beyond it while entry 3 (95 days) survives only through the OFFER FLOOR — the picker's default page of 10 covers seqs 3..12, and undoTarget offers seq 12. One fixture covers both windows, which share the answer clock by construction.

### unknown-lane

Checkpoint 1 is minted by a registry that knows a stub `future` lane; the store is then REOPENED with the standard registry and checkpoint 2 is minted by an engine that does not know it — so checkpoint 2 carries the future lane entry VERBATIM (carryLanesForward). All answers are captured with the standard registry: verify reports the lane as lane-known/cannot-tell, reachability refuses to complete (lane-unknown), and planRestore excludes it loudly.

### missing-object

Donor copy with ONE content blob (new.txt, referenced only by the tip checkpoint) deleted from objects/. verify reports it through the sweep-receipt check as damaged/gone-unexplained; reachability cannot complete over a missing object size. Answers are captured AFTER the deletion; prove runs on a throwaway copy.

### wrong-bytes

Donor copy with ONE content blob's bytes overwritten (same length, all 'X'; the filename is still the original hash). verify's own re-hash calls it damaged with the actual hash. Reachability still COMPLETES here — its walk stats objects rather than hashing them, so wrong bytes with a readable size are invisible to it; integrity is verify's question, not reachability's. A CAS read would quarantine the blob, which is why prove runs on a copy.

### truncated-record

Donor copy with the TIP record's .json truncated to half its length. listIds still enumerates it; every read of it fails JSON.parse — the records section carries the refusal as that record's row.

### truncated-blob

Donor copy with ONE content blob truncated to half its bytes. The hash no longer matches the address — same verdict class as wrong-bytes, reached through a shorter file.

### dangling-head

Donor copy whose main head JSON is rewritten (via the engine's own canonicalize) to name checkpoint_id 'ff..ff' — a head pointing at a record that does not exist. verify reports head-resolves/record-missing as damaged; reachability stops record-pruned-or-absent; log still renders the line with a pruned tip.

### prove-recovery

A good three-file store (one executable) whose prove verdict is `proved`, rehearsed into an empty .work directory the generator deletes. The damaged-half of the story is prove_damaged_copy: one content blob overwritten in a throwaway copy, where prove refuses prove/restore-refused because the CAS read quarantines and rejects the object BEFORE any readback. NOTE: a verdict-level `not-proved` is unreachable from store-side corruption alone — every corrupt object is refused at the CAS read, so the pinned recovery path IS the refusal.

