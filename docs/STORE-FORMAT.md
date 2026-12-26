# STORE-FORMAT — what a valid store is

This document defines, checkably, what a Checkpoints store looks like on disk
and which states are valid, refused, damaged or "cannot tell". It covers
store schemas 1.x (loose objects only), 2.x (packs allowed) and 3.x (packs,
split file lists and automatic saves). It is written for anyone who needs to read, repair or independently
reimplement a store reader, and for people who want to know what `ckpt verify`
means by its three answers.

How to read it:

- Section and item numbers (`§7.2 D5`, `V9`, `CL-3`, `R4`) are stable. Code
  comments and error messages refer to them.
- Tests are cited as `<crate>/<file> :: <test>`, with paths relative to
  `crates/` (a file under `src/` is a unit test in that module; `tests/` is an
  integration test). A claim marked **[no test]** has no test that pins it
  directly; it is true by construction or by review, and is listed so that a
  future change does not silently drop it.
- Every behavioural claim is classified:
  - **format-locked**: the exact bytes, acceptance or refusal code are part of
    the on-disk contract. Stores written by earlier versions, and by the
    original JavaScript implementation this engine replaced, must keep
    opening. Changing one is a format break.
  - **correction**: deliberately stricter or safer than the original
    implementation, with the compatibility consequence stated.
  - **implementation detail**: no compatibility obligation.
- Known ways a command could lose data are in [`HAZARDS.md`](HAZARDS.md). The
  filesystem-side guarantees (containment, races, locks, budgets) are in
  [`FS-THREAT-MODEL.md`](FS-THREAT-MODEL.md).

Conformance: `checkpoint-conformance/` holds seventeen golden stores, minted by
the original JavaScript engine, and tests that every reader here answers on
them exactly as recorded. Those fixtures are the executable form of §2-§7.

## 1. Definition

A directory tree is a **valid store** when all of the following hold:

1. Every member in §2 that is present is well-formed per §3-§5.
2. Every hash invariant in §4 that is checkable from present bytes holds.
3. No member is in a state §7 classifies as DAMAGED.

Validity is defined over **present bytes only**. Members the engine creates
lazily (§2) are not required to exist; their absence is a valid state, never
damage.

A valid store may be **empty** (no records, no heads, no journal). An absent
`store.json` means "not created yet": `ckpt init` creates it, and every other
verb refuses with `cli/no-project`.

Tests: `store/src/init/tests.rs :: init_creates_four_dirs_and_not_quarantine`,
`history/tests/hostile.rs :: absent_store_root_reads_as_absent_everywhere`,
`cli/tests/cli/init.rs` (the `init` family).

## 2. On-disk layout

Everything lives under one store root (`.checkpoints/` beside the project, or
wherever `--store` points).

| member | existence rule |
|---|---|
| `store.json` | LAZY. Absent = unborn store. Present: must parse and pass §3.2 / §4.2. |
| `current-head.json` | LAZY. Absent means no current head. Present: canonical `{name, updated_at}`; extra fields are ignored on read. |
| `heads/` | Created by writers. Readers MUST treat an absent directory as an empty list. |
| `records/` | Created by writers. Readers MUST treat an absent directory or shard as empty. |
| `objects/` | Created by writers. `objects/<hh>/<64-hex>` are loose objects; `objects/pack/<64-hex>.pack` are pack files (schema 2.x and later, §11). An absent object is `cas/missing-object` at read time, a verdict about that object and not a layout violation. |
| `tmp/` | Created by writers. Orphan staging files are legal and swept by GC; never damage. |
| `journal.jsonl` | LAZY. Absent = empty journal. An unreadable journal propagates; it never reads as empty. A `load` row may carry `files_before`: `{state: "saved", rescue_ref: "<head>@<serial>"}`, or `state` `"none"` (the directory held nothing to save) or `"untouched"` (no file changed); absent in rows of 0.1.1 and older. |
| `journal-pending/<encoded-head>.json` | OPTIONAL. A save records its before and after head snapshots and a digest of the preceding journal row here before publishing the head. An unchanged retry uses it to repair the journal when the live snapshots and journal agree. |
| `quarantine/` | LAZY. Created only after an actual quarantine. A reader MUST NOT require it. |
| `lock.guard` | Long-lived, empty. Never renamed or removed. Its OS advisory lock (`flock` / `LockFileEx`) serialises changes to `lock.json`. Presence is never damage; absence is recreated on first use. |
| `lock.json` | TRANSIENT. Absent or present (possibly stale or unreadable); presence is never damage. Reclaim rules are in [`FS-THREAT-MODEL.md`](FS-THREAT-MODEL.md) §4.2. |
| `restore/restore-intent.json` | OPTIONAL. Present only across an interrupted restore. Pretty-printed JSON with a trailing newline, not canonical. |
| `restore/restore.guard` | Long-lived once a restore has run, empty, never renamed or removed. Its OS advisory lock is held for the length of a restore (V13). Presence is never damage. |
| `gc/<run>/` | OPTIONAL. Present only after GC runs: `decisions.jsonl`, `swept.jsonl`, `done.json`, and (schema 2.x and later) `packs.jsonl` and `removals/`, and `salvage-<pack>.json` only after recovery salvaged a damaged stranded pack (§11.5). Plain JSON rows, not canonical. |
| `cache/` | Derived and non-authoritative: `ws new`'s tree map (`cache/git-tree-<git tree id>.json`, §12.1). Never evidence about the store; a missing, truncated or foreign cache loads empty. `cache/stat-*.bin` is a stat table older versions wrote; nothing reads it, and it may be deleted. |
| `workspaces/` | The registry of adopted working trees (§12). |

Rules:

- L1. A conformance runner MUST NOT fail a store for missing lazy members.
- L2. Path joins stay root-contained: no symlink following and no `..`. The
  engine is handed one store directory and never searches for another; the
  CLI finds it with `--store` or by walking up from the working directory to
  the nearest `.checkpoints`, within the limits and workspace-marker routing
  described in HAZARDS.md, "Finding the project" (it never leaves a
  filesystem or looks above the home directory's parent). Head names
  refuse `..`; object and record ids are hex-only so `..` cannot be
  constructed.
- L3. Object path `objects/<hh>/<64-hex>`, record path
  `records/<hh>/<64-hex>.json` (`<hh>` is the first two hex characters), head
  path `heads/<encodeURIComponent(name)>.json`.
- L4. Staging names in `tmp/`: `<label>-<pid hex>-<8 random bytes hex>.tmp`,
  plus temporary removal markers `marker.<target>.<pid hex>-<8 random bytes hex>.tmp`
  (falling back to `marker-<pid hex>-<8 random bytes hex>.tmp` only if `<target>`
  exceeds 200 bytes) written in `gc/<run>/removals/`, in `gc/<run>/head-removals/`
  (GC rescue-head removals) and in `tmp/` (with
  `<target>` = `swept-<pid hex>-<16 hex>.tmp`) while finishing a staged removal.
  Test for the removal-marker name contract:
  `fs/tests/public_contract.rs :: removal_marker_name_contract_is_exact`.
- L5. A name at the store root that is not in the list above is an **unknown
  member**: left alone, never damage and never an error. Test:
  `cli/tests/store_root_members.rs ::
  a_used_store_has_only_the_documented_members_and_a_stray_is_harmless`.

Tests for L2-L4: `format/src/heads.rs :: name_rule_refuses_with_exact_code_and_detail`,
`head_filename_maps_slash_and_json_suffix`, `ids.rs :: refuses_everything_else_with_exact_codes`,
`history/tests/hostile.rs :: symlinked_records_directory_is_refused_not_read`,
`symlinked_record_file_is_refused_not_followed`, `symlinked_current_head_is_refused`;
`store/tests/read_back.rs :: symlinked_store_root_refuses_and_touches_nothing`.
The `tmp/` name shape (L4) is **[no test]**.

## 3. Schema-version rules

A schema version is a `major.minor` string with decimal digits in both
components and a positive major. Any numeric minor of a supported major is
accepted. A well-formed higher major is an unknown schema. A missing or
malformed version in a record or store config is damage.

### 3.1 Records

- `schema_version` is written as `"1.0"`; the supported major is 1.
- A higher major is refused as `record/unknown-schema-major`. For a parsed
  document with a malformed or missing version, the decoder refuses
  `record/invalid-schema-version`. Tests in `format/src/records.rs` cover
  schema refusal details. `integrity/tests/verify/evidence.rs` checks that
  damage takes precedence when a store also has a future record.
- An optional `message` key (a string, written by `ckpt save -m`; at most 1000
  characters, newlines allowed, control and invisible characters refused at the
  CLI). It is part of the record body, so it is covered by `id` and `integrity`
  (R1, R2); in canonical form it sorts between `lanes` and `parents`. A record
  minted without a message has no `message` key at all, so it is byte-identical
  to a record from before the key existed, and its id is unchanged. A reader
  accepts records with or without it. Tests: `store/src/record/tests.rs ::
  a_message_is_hashed_into_the_id_and_absent_leaves_the_record_unchanged`.
- `timeline_id` is reserved and must equal `"default"` at mint; a record has at
  most one parent. Tests: `store/src/record/tests.rs :: refusals_carry_the_exact_js_codes`,
  `store/tests/save_lanes.rs :: unknown_explicit_parent_refuses_before_anything_publishes`.

### 3.2 Store config (`store.json`)

- `schema_version` is `"3.0"` for new stores. Majors 1, 2 and 3 open.
  `record_schema_version` stays `"1.0"`. A store may hold packs if and only if
  its major is at least 2 (`StoreConfig::allows_packs`).
- A well-formed major above 3 is refused as `store/unknown-schema-major`.
  Verify reports `verify/unknown-store-schema` and exits 3. The decoder checks
  for a future version before applying current integrity rules. Otherwise a
  mismatched integrity hash is `store/config-tampered`, even if the version has
  become invalid or disappeared.
- Invalid JSON, a non-object value or an invalid version is refused as
  `store/config-unreadable` if there is no integrity mismatch.
- A config naming a different project or root than the one asked for refuses
  `store/foreign-store`. Test: `format/src/config.rs :: foreign_store_refuses_with_found_and_wanted`.
- Optional, validated settings: `retention`, the workspace-rescue age
  (default 30 days) and `retention.removed_worktree_days`, how long `gc` keeps the saves of a
  worktree that Git no longer has (default 90 days, or `"never"`; an older ckpt ignores it). Tests: `format/src/config.rs :: retention_is_optional_defaulted_and_validated`,
  `workspace_rescue_days_default_to_thirty_and_are_validated`.

### 3.3 Lane manifests

- Record-facing lane entry: exactly `{codec_version: int, manifest_hash: 64-hex}`.
- Manifest object: canonical bytes of `{lane, codec_version, payload}`.
- Registered codec versions: FILES = 1 and 2 (§13), ENV = 1, STATE = 1. A codec
  version must be an integer of at least 1. Decoding uses the codec version in
  the manifest, which must equal the record entry's.
- A lane whose entry codec version exceeds the engine's is `lane/codec-too-new`
  on demand, but the lane is **preserved**, not parsed (§5 V3).
- Heads, journal rows, `lock.json`, GC receipts and restore intent carry no
  `schema_version`. Journal rows are not validated on read (§5 V9).

Tests: `history/tests/lane_honesty.rs :: record_entry_codec_version_must_be_an_integer_at_least_one`,
`manifest_codec_version_must_be_an_integer_at_least_one`,
`manifest_codec_must_equal_the_record_entrys`, `manifest_must_be_an_object`,
`manifest_lane_must_match_the_lane_asked_for`, `too_new_record_codec_is_still_too_new`,
`only_an_absent_lane_is_none`;
`store/src/manifest/tests.rs :: registration_refusals_carry_exact_codes_and_details`.

## 4. Hash invariants

Substrate: canonical JSON. UTF-8, no insignificant whitespace, object keys
sorted by UTF-16 code unit, integers only and within the safe range
(absolute value at most 2^53 - 1), strings escaped exactly as `JSON.stringify`
does. All hashes are lowercase-hex SHA-256 over canonical UTF-8 bytes. This
substrate is **format-locked** in full. Tests: `format/src/canonical.rs ::
scalars_render`, `containers_render_compactly`, `keys_sort_by_utf16_not_bytes`,
`string_escaping_is_json_stringify_exact`, `unsafe_integers_refuse_at_canonicalize`,
`sha256_hex_matches_known_vector`.

### 4.1 Records

- R1. `id = sha256(canonical(record - {id, short_serial, integrity}))`.
- R2. `integrity = sha256(canonical(record - {integrity}))`, which includes `id`
  and `short_serial`.
- R3. Both are verified on **every read**: `record/id-mismatch`,
  `record/integrity-mismatch`. Tests: `format/src/records.rs ::
  minted_record_verifies_and_decodes`, `content_tamper_fails_id_check`,
  `derived_key_tamper_fails_integrity_check`, `derived_keys_exclusion_is_exact`;
  `recover/tests/damaged_records.rs :: ref_and_list_verify_record_id_and_integrity_hashes`.
- R3a. A read is bound to the id it was asked for: a record that verifies on
  its own but is filed under another id (`records/<hh>/<X>.json` holding
  record Y) is `record/misfiled`, which verify reports DAMAGED. Tests:
  `history/tests/hostile.rs :: a_record_filed_under_another_id_is_refused_not_served`;
  `integrity/tests/verify/evidence.rs :: a_record_filed_under_another_records_id_is_damaged_not_intact`.
- R4. Hashes verify over the **parsed** object, not the file bytes: a record
  file with non-canonical whitespace or key order still verifies if its content
  hashes match. Byte-canonicality is a write-side property. **Format-locked
  acceptance**: a reader that refused semantically intact non-canonical bytes
  would reject stores the original engine verifies clean. **[no test]**
- R5. `short_serial` is at least 8 lowercase hex characters, a prefix of `id`,
  extended until unique within its two-hex shard. Tests: `store/src/record/tests.rs ::
  lone_record_gets_an_eight_char_serial`, `serial_extends_on_a_shard_prefix_collision`;
  `history/tests/store_behavior.rs :: serial_ambiguity_refuses_with_all_candidates`.

### 4.2 Store config

- C1. `integrity = sha256(canonical(config - {integrity}))`.
- C2. Verified only when `config.integrity` is a string; a mismatch is
  `store/config-tampered`. Tests: `format/src/config.rs :: tampered_config_refuses`,
  `absent_integrity_is_not_checked`.
- C3. The hash is **unkeyed**: tamper-evident against accident, not resistant
  to a writer who recomputes it. That is an honest limit, not a bug.
- C4. An absent or non-string `integrity` on a store **with** records is
  `store/config-unstamped`, but only when `init` (the bootstrap path) opens the
  store; on an empty store the config is stamped instead. The other verbs
  (save, verify, gc and the rest) read the config as it is and accept an
  unstamped one: C2 is checked only when `integrity` is a string. Test:
  `store/src/init/tests.rs :: unstamped_config_refuses_only_with_records`.
- C5. A missing `settings.env_key_kdf` on a store with records is
  `store/kdf-salt-missing`, again only from `init`. **[no test]** (the salt draw itself is covered by
  `store/tests/entropy_seam.rs :: failing_entropy_refuses_the_kdf_salt_draw_typed`
  and `store/tests/read_back.rs :: kdf_salt_differs_across_inits`).

### 4.3 Objects

- B1. Address = SHA-256 of the stored bytes; loose path
  `objects/<address[0..2]>/<address>`.
- B2. Every read re-hashes and compares. A mismatch is reported
  `cas/corrupt-object` and the bytes are **never served**. A read, however,
  never moves anything: the damaged file stays where it is. Tests:
  `cas/tests/blob_reader.rs :: corrupt_object_is_reported_and_left_in_place`,
  `missing_object_is_a_separate_fact`.
- B3. Quarantine is done by a **writer** that meets a corrupt occupant at the
  address it is publishing to (a dedup hit that fails verification): the
  damaged file is moved (best-effort rename) to
  `quarantine/<hash>.<actual[0..8]>.bin` and a good copy is published in its
  place. If the quarantine cannot be filed the write refuses and the damaged
  bytes stay. Neither `verify` nor `prove` writes anything, so neither
  quarantines; `verify` names an existing quarantine file as evidence. Tests:
  `store/tests/cas_repair.rs :: corrupt_object_is_quarantined_and_republished`,
  `unfileable_quarantine_refuses_and_leaves_the_damaged_bytes`;
  `integrity/tests/verify/receipts.rs :: quarantined_bytes_are_named_not_a_mystery`.
- B4. Descriptors: only `{kind: "whole", hash}` is legal; anything else is
  `cas/bad-descriptor`. Test: `cas/tests/blob_reader.rs ::
  descriptors_of_any_other_shape_are_refused_by_name`.
- B5. A manifest object's address is its record entry's `manifest_hash`; the
  re-hash on read covers the binding.
- B6. A symlink at an object address is unreadable, never read through. Test:
  `cas/tests/blob_reader.rs :: symlinked_object_file_is_unreadable_never_read_through`.

### 4.4 ENV and STATE lanes (retired)

No command writes these lanes. A reader accepts a record that has them and checks
their manifest objects like any other. The payloads are
`{providers: [{provider, scope, entries: [{name, envelope}]}]}` (ENV; `scope` is
`process`, `shell`, `user`, `machine` or `toolchain`) and `{floors: [{path}]}`
(STATE). One that lacks any of these is damaged (`env/bad-manifest`,
`env/bad-scope`, `state/bad-manifest`), never read as an empty lane. Neither
references objects of its own. A path named as a STATE floor is still protected
from a restore of that checkpoint. ENV entries hold environment values sealed
under a key that was never in the store; ckpt does not open them (0.1.1 is the
last version that does, and its STORE-FORMAT has the envelope). `store.json` keeps
`settings.env_key_kdf`, the salt they were sealed with, and `init` still writes it:
older versions refuse a store without it (C5). Tests:
`history/src/lanes.rs :: env_decoder_rejects_scope_authority_confusion_and_bad_rows`,
`state_decoder_refuses_a_floor_without_a_path`,
`plan_restore_applies_the_files_lane_alone`;
`store/tests/save_lanes.rs :: an_old_store_with_sealed_values_still_reads`;
`integrity/tests/verify/evidence.rs ::
a_retired_lane_manifest_it_cannot_follow_is_never_intact`;
`cli/tests/cli/sealed_lanes.rs`; `recover/tests/behavior.rs ::
the_files_of_a_checkpoint_with_retired_lanes_come_back`.

## 5. Legacy and retired states a valid store MAY carry

A conforming reader MUST accept all of these. A writer MUST NOT mint the
retired ones.

- V1. **Retired `settings.chunking` block in `store.json`.** Parses, is ignored,
  is never refused, stays on disk under the integrity hash, and opening does
  not rewrite the file. **Format-locked.** Test: `format/src/config.rs ::
  retired_chunking_block_is_tolerated_not_consulted`.
- V2. **Unknown lanes** are carried verbatim into child records and excluded
  from restore loudly. **Format-locked.** Tests: `store/tests/save_lanes.rs ::
  unknown_parent_lane_is_carried_forward_verbatim`;
  `history/src/lanes.rs :: plan_restore_preserves_unknown_and_too_new_lanes_loudly`.
- V3. **Codec-too-new lanes** are preserved, not parsed (`lane/codec-too-new`).
  **Format-locked.** Test: `history/tests/lane_honesty.rs :: too_new_record_codec_is_still_too_new`.
- V4. **Historical inconsistent FILES size metadata.** The original engine
  recorded `size` from the directory walk beside a hash over bytes read later,
  so a file that changed in between left `size` different from the object's
  length, with authentic content. This engine reads and restores such entries
  (**format-locked**) and never mints them: it records the length it actually
  hashed (**correction**). Tests for the mint side:
  `capture/tests/capture_lane/stability.rs :: stability_protocol_retries_a_single_race_then_succeeds`,
  `stability_protocol_refuses_after_bounded_retries`,
  `shrink_mid_hash_is_detected_and_retried`,
  `inode_swap_mid_hash_publishes_one_complete_inode_image`,
  `post_publish_disk_modification_leaves_the_published_pair_verifiable`;
  for the read side, `recover/tests/behavior.rs :: size_mismatch_is_recorded_but_the_file_still_comes_back`.
- V5. **Non-canonical record bytes on disk** (R4). Read-tolerant.
- V6. **Quarantine files**, including a same-name collision. Accepting their
  presence is format-locked. The collision behaviour is an implementation
  detail: quarantine is best-effort evidence-keeping, and the one law is that a
  failed or colliding quarantine never suppresses the integrity error. Test:
  `store/tests/cas_repair.rs :: unfileable_quarantine_refuses_and_leaves_the_damaged_bytes`.
  The collision case itself is **[no test]**.
- V7. **Orphan staging files in `tmp/`**: swept by GC, never damage. Test:
  `store/tests/gc_tmp.rs :: a_staging_named_symlink_is_left_alone_and_its_target_survives`
  and the rest of that file.
- V8. **GC run directories and receipts.** A torn **interior** receipt line makes
  the receipts unreadable (cannot-tell, `receipts-unreadable`) and is never
  silently skipped; the original engine dropped such lines, which could turn
  cannot-tell into a confident "unexplained". That is a **correction**: on a
  store with a torn interior receipt line this engine answers cannot-tell where
  the original might have answered "retired" or "unexplained". A torn **last**
  receipt line is tolerated as a crash artifact. Tests: `integrity/tests/verify/receipts.rs ::
  a_torn_interior_receipt_line_means_the_receipts_cannot_be_read`,
  `a_torn_final_receipt_line_is_a_crash_artifact_and_tolerated`,
  `unreadable_receipts_are_cannot_tell_not_damage`.
- V9. **Journal rows with unknown kinds or fields**, blank lines anywhere
  (dropped), and a torn **last** line (tolerated, reported as `torn`, healed on
  the next append). Only a line without its newline is torn; the rule reads raw
  bytes, so one that is not valid UTF-8 (an append cut inside a character) is
  the torn line too. Invalid UTF-8 in a terminated line is `json/invalid-utf8`. If the final line
  parses or is blank but lacks its newline, the writer preserves it and durably
  adds the newline before appending on Linux, macOS and Windows. Any other line that
  does not parse is DAMAGED, `journal/torn-interior`, the last one included when it
  has its newline. A reader that needs every row (`gc`, `verify`) refuses. A writer
  appends after the damage, never rewrites a journal that has any, and counts each
  damaged line as one `seq`. In such a journal a torn last line gets its newline and is
  damage from then on. Undo and redo read only the rows after the last damaged line,
  and refuse while the last line is torn as well.
  Undo and redo consult only `kind` and `target_seq`, so unknown kinds pass
  through. **Format-locked acceptance.** Tests: `store/tests/journal_write.rs ::
  torn_last_line_tolerated_and_reported_as_data`, `torn_interior_refuses_journal_torn_interior`,
  `heal_before_append_converts_torn_tail_to_clean_parseable_journal`,
  `append_terminates_a_complete_last_line_without_losing_history`,
  `heal_of_all_torn_journal_writes_empty_file_then_seeds_seq_one`,
  `a_torn_tail_cut_inside_a_character_is_tolerated_and_healed`,
  `invalid_utf8_in_a_terminated_line_still_refuses`,
  `an_append_goes_on_past_damage_and_keeps_every_byte_of_it`,
  `undo_and_redo_never_reach_back_past_damage`;
  `integrity/tests/verify/evidence.rs :: a_torn_last_journal_line_is_tolerated_an_interior_tear_is_not`;
  `history/tests/store_behavior.rs :: blank_journal_lines_drop_anywhere`;
  `history/tests/hostile.rs :: symlinked_journal_is_refused_not_swallowed_as_torn_tail`.
  Unknown-kind pass-through is **[no test]**.
- V10. **Head files whose embedded `name` disagrees with the filename.** Heads
  are not self-validating on read; a reader MUST NOT add a name-versus-filename
  cross-check that refuses a store the original engine opens. The
  recovery-relevant field is
  `checkpoint_id`. **[no test]** for the mismatch case.
- V11. **Pruned (retired) ancestors**: reading one yields state `pruned`, and
  walks report `complete: false`. **Format-locked.** Tests:
  `store/src/verbs/load/tests.rs :: pruned_tip_says_so_in_the_ceremony_sentence`,
  `verbs/tests/load_verb.rs :: a_pruned_tip_is_cannot_tell_and_the_pointer_still_moves`.
- V12. **A stale `lock.json`** is reclaimed per the lock law, never damage.
  Tests: see [`FS-THREAT-MODEL.md`](FS-THREAT-MODEL.md) §4.2.
- V13. **A present `restore/restore-intent.json`** is interrupted-restore state;
  reachability roots on it and GC never closes a head it names. While its phase
  is not `complete`, an optional `lineage` object (written since `--continue` and
  `--abort`: `verb`, `target_id`, `target_head`, `target_ref`, `scope`, `rescue_id`,
  `later_rescues[]`, `attempt`) roots the target, the original rescue and every
  later rescue by id, and `later_rescues[].rescue_head` is never closed. A
  record's `record_type` is `checkpoint-restore-intent`, or
  `checkpoint-restore-intent-v2` while it is open and has a `lineage.current_ignore[]`:
  the patterns, at least one, of the `.ckptignore` that was in the directory when the
  restore began. A resolution leaves alone what they name, so a reader that does not
  know the field MUST refuse the record, as ckpt 0.1.1 and older do for the type. A
  `complete` record never has the field, nor the v2 type. Any other `record_type`, or
  one that does not fit the field, is an unreadable record. A reader
  MUST ignore a record's absence of `lineage` (the original engine wrote none; such a
  record blocks but cannot be resolved by `--continue` or `--abort`) and MUST treat a
  malformed `lineage` as an unreadable record. `restore/restore.guard` is an empty
  file used only as an OS advisory lock; it carries no data. Tests: `cli/tests/cli/file_verbs/resolve/`,
  `store/tests/gc/rescue.rs :: the_target_and_every_rescue_of_an_open_restore_survive_collection`,
  `verbs/tests/execute_resume/execution.rs :: an_interrupted_record_is_superseded_with_a_fresh_rescue_never_resumed`,
  `store/tests/gc/rescue.rs :: a_head_named_by_an_in_flight_restore_intent_is_never_closed`.
- V14. **A 1.x store.** A schema 1.x store has loose objects only. This engine
  opens it and keeps writing loose objects to it (never a pack, so an older
  binary never meets one) until `ckpt upgrade` moves it (§11.6).
  Tests: `cli/tests/upgrade.rs :: the_fixture_really_is_a_loose_only_1x_store`.
- V15. **Existing over-long head files (> 128 characters).** Writers never mint
  a head name over 128 characters (`W9`), but readers listing or scanning
  `heads/` (`HeadStoreReader::list`, `graph`, `roots`, `verify`) accept existing
  over-long head files and never refuse to open a store because of one. GC
  reports an existing stamped rescue head whose name falls outside the
  head-name rule in `outside_bound` (`bad-name`; a promoted, current, pinned or
  in-flight-restore head is exempt before any name check and is neither
  reported nor touched; a stamped rescue head whose
  tip or age cannot be read is `malformed-head`), leaves it in place, and
  continues collecting eligible heads (including settling any interrupted
  pending head decision without refusing `head/bad-name`: the decision is
  settled `left-in-place` with reason `bad-name`). Operations that
  address a head directly by name still enforce the 128-character head-name
  rule (`head/bad-name`). Tests:
  `store/tests/travel/rescue_names.rs :: existing_overlong_head_name_remains_readable_and_store_opens`,
  `gc_skips_overlong_stamped_rescue_heads_without_wedging_store`;
  `history/tests/store_behavior.rs :: existing_overlong_head_name_remains_readable_when_opening_store`.
- V16. **FILES codec 1**: the whole file list in the manifest (§13), alone or beside
  codec 2 in one store. **Format-locked.** Every golden store has it. Tests:
  `cli/tests/files_codecs.rs :: every_command_reads_what_codec_1_stored`,
  `a_store_with_both_codecs_is_one_history_to_every_command`.

## 6. Writer-side invariants (what this engine never mints)

- W1. No multiple parents, no unknown parents, no timeline other than `default`.
- W2. No `settings.chunking` in new configs.
- W3. No knowingly stale FILES size metadata (V4).
- W4. Every persisted write stages in `tmp/`, writes, fsyncs, creates any
  missing destination directory (fsyncing its held parent — such as `objects/`
  or `records/` — immediately after `mkdir` on Linux and in `durable_write` on
  macOS before anything is placed inside it, removing the empty directory if
  that parent fsync fails), renames, then fsyncs the destination directory and
  `tmp/` (POSIX; macOS promotions also sync destination ancestors; directory
  fsync is a documented no-op on Windows). Once a shard directory exists,
  subsequent new and reused publications (and interrupted-GC recovery retries)
  sync only the destination directory and `tmp/` on Linux (plus destination
  ancestors on macOS). **Residual window (Linux):** a shard whose creator
  has not completed its parent fsync (killed, still in flight, or failed and
  unable to remove the empty directory), followed by another process
  publishing into that shard in the same boot and a power loss before anything
  syncs `records/` or `objects/`, can lose that shard entry.
  Restore content writes are rename-only by design. Tests:
  `fs/tests/torture.rs :: durable_write_mirrors_durable_mjs_semantics`,
  `durable_promote_renames_staged_file_and_syncs`;
  `fs/tests/promote_sync_failure.rs :: destination_sync_failure_propagates_typed_after_the_rename_completed`;
  `store/src/record/tests.rs :: mint_into_new_shard_syncs_records_parent`,
  `publish_bytes_into_new_shard_syncs_objects_parent`,
  `publication_fsync_counts_match_main_for_existing_shards_and_add_one_on_create`,
  `interrupted_creation_after_mkdir_has_already_synced_shard_parent`,
  `failed_parent_sync_at_mkdir_refuses_before_rename_and_retries_cleanly`;
  `store/tests/gc/receipts.rs :: salvage_into_new_shard_syncs_objects_parent_and_rechecks_on_retry`;
  `store/tests/crash_seams.rs` (kills at every seam).
- W5. Journal rows are canonical, one per line, `seq = max(existing) + 1`
  seeded at 1. Tests: `store/tests/journal_write.rs ::
  appended_rows_are_canonical_fixed_point_with_pinned_fields`,
  `seq_is_max_plus_one_surviving_row_deletion_not_a_count`.
- W6. A 1.x store never receives a pack. Test: `store/tests/packed_publish.rs`
  (the 1.x leg of that file).
- W7. On macOS the store writer requires APFS. If the held directory reports a
  different filesystem type or the query fails, store admission refuses with
  `store/unsupported-filesystem` before any write. Native coverage uses an
  exFAT image in `cli/tests/macos_restore_scope/store.rs`. External exFAT store
  support is tracked in [#53](https://github.com/JimmyMederos/checkpoints/issues/53).
- W8. **Undo and redo head recreation preserves the full snapshot object.**
  When `apply_head_state` recreates an absent head (undo of `delete`, redo of
  `fork`, redo of a rescue-creating `overwrite` or rewound `checkpoint`, or
  redo of an initial `checkpoint`), it restores the snapshot's raw head object
  through `HeadStore::restore_raw` — setting `name` to the target spelling
  (matching `create` and V10, so a head copied from another filename does not
  block undo) while keeping `workspace`, `reclaimed_at`, `created_at`,
  `updated_at`, `rescue`, move metadata, and unknown extra fields intact
  (HAZARDS.md H174). Every recreated head is preflight-validated before any
  write in the replay (head-name rule, canonical `checkpoint_id`, canonical
  JSON, and `ByteBudget::HEAD`; `rescue`, `workspace` and `reclaimed_at` are
  kept as written, since every reader treats a mistyped one leniently) and
  checked for
  absence, readability, and case aliasing before publication. Tests:
  `store/tests/heads_write.rs :: restore_raw_preserves_every_field_byte_for_byte`,
  `restore_raw_normalizes_mismatched_name_and_accepts_legacy_shapes`,
  `restore_raw_enforces_name_exists_alias_unreadable_shape_and_budget`;
  `store/tests/travel/restore_fields.rs :: undo_delete_preserves_workspace_rescue_fields_and_gc_retention`,
  `workspace_rescue_delete_undo_redo_undo_round_trip_is_byte_for_byte_equal`,
  `fork_overwrite_and_checkpoint_undo_redo_preserve_exact_heads`,
  `undo_delete_restores_v10_mismatched_name_and_legacy_shapes_without_blocking_stack`,
  `apply_head_state_validates_recreated_head_before_any_write`.
- W9. **Generated rescue head names stay within the 128-character limit.**
  `rescue_head_name` produces `pre-<basis>-<MMDD>` (with `-2`..`-999` collision
  suffixes). Every candidate that fits within `MAX_HEAD_NAME_LEN` (128)
  characters keeps its exact unhashed spelling (including 116–119-character
  bases whenever the candidate and any suffix still fit); only candidates that
  would exceed 128 characters switch to the deterministic shortened base
  `pre-<prefix>-<8-hex sha256(basis)>-<MMDD>` (trimming any trailing `/` before
  the tag and leaving room for `-999`), keeping distinct long heads distinct
  and deterministic (HAZARDS.md H174). Tests:
  `store/tests/travel/rescue_names.rs :: long_head_rewound_save_and_overwrite_succeed_within_name_limit`,
  `rescue_head_name_boundaries_uniqueness_determinism_and_exhaustion`.

## 7. Boundary: DAMAGED, NOT-A-STORE and CANNOT-TELL

Three-state honesty is law: uncertainty never collapses into "damaged" or
"intact".

### 7.1 CANNOT-TELL (an I/O condition, not a corruption verdict)

- The closed OS-code list: `EPERM, EACCES, EBUSY, EMFILE, ENFILE, EAGAIN, EIO,
  ETIMEDOUT, EISDIR, UNKNOWN`. **Format-locked.** Tests:
  `format/src/os_code.rs :: cannot_tell_vocabulary_is_covered`;
  `integrity/tests/verify/evidence.rs :: unreadable_object_is_cannot_tell_never_damage`,
  `a_directory_at_an_object_address_is_cannot_tell_eisdir`.
- ENOENT is **absent**: an answer, never cannot-tell. Absent is not unreadable
  and not empty, anywhere. Tests: `cas/tests/blob_reader.rs ::
  unreadable_object_is_cannot_tell_never_absent`, `missing_object_is_a_separate_fact`;
  `store/tests/heads_write.rs :: current_absent_is_none_but_unreadable_propagates`;
  `store/tests/journal_write.rs :: unreadable_journal_propagates_never_reads_as_empty`;
  `recover/tests/behavior.rs :: unreadable_records_dir_is_a_named_error_never_an_empty_store`.
- Sealed ENV values (§4.4) are CANNOT-TELL (exit 3), one finding per checkpoint:
  they are not read, so nothing is claimed about them. Test:
  `integrity/tests/verify/evidence.rs ::
  sealed_values_are_said_once_and_called_neither_damaged_nor_intact`.
- Any unreadable input flips a reachability or verify walk to `complete: false`
  / cannot-tell with reasons, never to a confident answer. Tests:
  `history/tests/reachability_malformed.rs :: every_silently_shortened_head_target_class_is_cannot_tell`,
  `every_silently_shortened_parent_class_blocks_a_compound_walk`;
  `integrity/tests/verify/evidence.rs :: an_unreadable_lane_manifest_is_cannot_tell_on_both_legs`;
  `corrupt_and_truncated_blobs_are_damaged_with_the_actual_hash_named`.
- `prove` classifies an object its rehearsal could not read the way `verify`
  does: an errno from the list above, or our own size budget, is
  `prove/restore-cannot-tell` (exit 3), never "not proved"; a corrupt or
  missing object is `prove/restore-refused` (exit 1), and damage outranks
  cannot-tell. Tests: `integrity/tests/prove.rs ::
  an_object_the_restore_cannot_read_is_cannot_tell_not_refused`;
  `cli/tests/cli.rs :: prove_exits_three_when_an_object_cannot_be_read`.
- A budget breach on read is cannot-tell-class: a statement about our limit, not
  about the bytes. Tests: `integrity/tests/verify/evidence.rs :: an_oversized_head_is_cannot_tell_never_damaged`;
  `a_truncated_record_is_damaged_and_an_oversized_one_is_cannot_tell`.
- A pack that is present but cannot be loaded makes "not found" cannot-tell,
  never absent. For the pack itself (`pack-readable`), `UnreadablePackCause`
  classifies `Io` (open, read, or metadata errors) and `Unsupported` (a newer
  pack format version) as CANNOT-TELL, and `Malformed` (truncated, corrupt, or
  invalid version 0) and `NotRegular` (directory, symlink, special file) as
  DAMAGED. Tests: `cas/tests/packs.rs :: torn_pack_is_cannot_tell_never_absent`,
  `mode_000_pack_on_typed_listing_records_io_error_not_damaged`,
  `unsupported_pack_version_records_unsupported_cause`;
  `store/tests/verify_packs.rs :: a_torn_pack_is_reported_unreadable_and_its_objects_are_not_called_gone`,
  `verify_mode_000_pack_on_typed_listing_is_cannot_tell_not_damaged`,
  `verify_unsupported_pack_version_is_cannot_tell_not_damaged`.
- `current-head.json` is optional: absent is fine (no finding), an I/O or
  budget failure reading it is CANNOT-TELL (`current-head-readable`), and
  malformed JSON, invalid UTF-8, or wrong shape is DAMAGED naming
  `current-head.json`. Tests: `integrity/tests/verify/evidence.rs ::
  garbage_current_head_is_damaged_naming_the_file`,
  `unreadable_current_head_is_cannot_tell_not_damaged`.

### 7.2 DAMAGED (a statement about the bytes)

Any PRESENT member that fails a checkable invariant:

- D1. Object content-hash mismatch (`cas/corrupt-object`, B2). A missing object
  that no receipt explains is DAMAGED; one that a GC receipt explains is
  `retired`, a separate verdict excluded from the worst-of rollup. A live record
  that reaches an object is damaged whatever the receipts say. Tests:
  `integrity/tests/verify/receipts.rs :: sweep_receipts_make_a_missing_object_retired_not_damage`,
  `a_plan_without_a_swept_row_is_not_retirement`, `a_live_record_outranks_the_receipts`,
  `a_missing_record_a_live_head_reaches_is_damaged_naming_its_referrer`,
  `a_missing_lane_manifest_a_live_head_reaches_is_damaged_naming_its_referrer`,
  `a_missing_record_nothing_live_reaches_is_still_retired`;
  `cli/tests/store_races.rs :: verify_is_damaged_when_a_live_record_reaches_an_object_the_receipts_say_was_swept`.
- D2. Record id or integrity mismatch (R3).
- D3. Config integrity mismatch (`store/config-tampered`, C2).
- D4. Torn interior journal line (`journal/torn-interior`, V9).
- D5. Unparseable JSON in any present member. The config gives the typed refusal
  `store/config-unreadable`; the CONTROL FLOW at each site (typed refusal,
  degrade, or error) is contract-locked, and the wording of a parser message is
  an implementation detail. Tests: `format/src/config.rs ::
  unreadable_config_refuses_with_cause`; `integrity/tests/verify/evidence.rs ::
  a_truncated_record_is_damaged_and_an_oversized_one_is_cannot_tell`.

### 7.3 NOT-A-STORE

- N1. At engine level there is no "not a store" refusal: an absent `store.json`
  is an unborn store, and only `init` creates one. There is no upward search.
- N2. At CLI level, every verb other than `init` refuses `cli/no-project` where
  no store exists, and creates nothing. Test: `cli/tests/cli/general.rs` (the
  no-project cases) and `cli/tests/cli/init.rs`.
- N3. Access refusals are a distinct surface from damage. A parseable but wrong
  store refuses `store/unknown-schema-major` or `store/foreign-store`; the
  conformance runner asserts the refusal CODE, not a damage verdict. Test:
  `format/src/config.rs :: foreign_store_refuses_with_found_and_wanted`.
- N4. A parseable non-object `store.json` (an array or scalar) is
  `store/config-unreadable`, like a missing or unparseable one (the CLI) and
  `init` (which also refuses it). Test: `cli/tests/init_damaged.rs ::
  a_store_json_that_is_not_an_object_is_config_unreadable_from_init_too`.
- N5. **What `init` may overwrite.** A store directory without a `store.json` is
  either a store whose config was lost or the leftovers of an `init` that did not
  finish. `init` writes a config only when the directory holds nothing but what
  its own half-finished run leaves: the working directories (`objects/`,
  `records/`, `heads/`) empty, plain scratch files in `tmp/`, and its own
  `lock.json` / `lock.guard`. Anything else (records, heads or objects, a journal,
  `workspaces/`, `current-head.json`, a symlink, an unknown entry) means a store
  that already existed, and `init` refuses `store/config-unreadable` rather than
  mint a new config with a new key-derivation salt. Tests: `cli/tests/init_damaged.rs ::
  init_over_a_store_that_lost_its_config_refuses_and_writes_nothing`,
  `any_sign_of_an_existing_store_refuses_and_only_an_unfinished_init_does_not`.

## 8. Conformance checklist

Per golden store, the runner (`checkpoint-conformance/tests/conformance.rs`):

1. Verifies the fixture tree hashes before **and after** (no fixture is edited
   to make the code pass).
2. Classifies every present or absent member per §2 and does not fail lazy
   members (L1).
3. Recomputes §4 invariants from parsed content (tolerant read, R4) and checks
   byte-canonicality separately as a write-side property.
4. Asserts refusal codes exactly (§7 N3, D2-D5): codes are the contract.
5. Exercises every §5 legacy state at least once.
6. Asserts the §9 classifications where observable (exit codes, verdicts,
   acceptance).
7. Pins the parser edge cases (`format/tests/parser_comparison/`):
   - f64 number semantics through the parser (`9007199254740993`, `1e21`, `-0`,
     `5e-324`; CL-3);
   - duplicate keys: last wins, including `__proto__` (CL-4);
   - lone-surrogate escapes refuse at canonical and decode boundaries (CL-6);
   - nesting depth: the parser accepts up to `MAX_DEPTH = 1024`
     (`format/src/parse.rs`) and refuses deeper input typed, without
     overflowing the stack; a valid 600-deep manifest payload round-trips;
     custom lane payloads may legally exceed built-in shapes, so acceptance is
     proven, not assumed; a breach on read is cannot-tell-class, never damage;
   - invalid UTF-8 is refused;
   - a byte-order mark is stripped only from the `--state` floors file;
     everywhere else a BOM'd file fails to parse.
   Tests: `format/src/parse/tests.rs :: lone_surrogates_refuse`,
   `duplicate_keys_last_wins`, `depth_bound_refuses_instead_of_overflowing`,
   `f5_depth_600_manifest_round_trips`, `invalid_utf8_bytes_refuse`,
   `malformed_numbers_refuse`; `format/tests/parser_comparison/main.rs ::
   blocker_lone_surrogates_refuse_identically`, `blocker_depth_bound_is_shared`,
   `blocker_invalid_utf8_refuses_identically`, `agree_on_node_oracle_battery`.
   The BOM rule is **[no test]**.

## 9. Compatibility classifications

One entry per behaviour that was unpinned or differs from the original
implementation: classification, basis, compatibility note, and what evidence
would reopen it.

- CL-1. **Sealed values are CANNOT-TELL** (correction). See §7.1.
- CL-2. **Torn interior GC receipt lines make receipts unreadable** (correction).
  See §5 V8.
- CL-3. **Stored numbers parse with ECMAScript f64 semantics before the
  safe-integer gate** (format-locked refusal surface). JSON parsing rounds every
  number to f64, then canonicalisation refuses unsafe integers
  (`canonical/unsafe-integer`). A reader that let a 64-bit integer reach
  canonicalisation would hash different bytes and report `record/id-mismatch`
  where the original reports `canonical/unsafe-integer`. Tests:
  `format/src/canonical.rs :: unsafe_integers_refuse_at_canonicalize`,
  `format/src/parse/tests.rs :: malformed_numbers_refuse`, `js_number_rendering_matches_js`.
  A through-the-parser test of the four edge numbers is **[no test]** in the
  unit suite; `agree_on_node_oracle_battery` covers it when the oracle is present.
- CL-4. **Duplicate JSON keys: last wins** (format-locked acceptance). The last
  value participates in identity; a parser refusing duplicates would reject
  stores the original accepts. `__proto__` is an ordinary key here (an
  implementation detail: no shipped writer mints one). Test:
  `format/src/parse/tests.rs :: duplicate_keys_last_wins`.
- CL-5. **Schema-minor tolerance** (format-locked acceptance). See §3.
- CL-6. **Canonical and JSON boundaries refuse lone surrogates** (format-locked).
  Test: `format/src/parse/tests.rs :: lone_surrogates_refuse`.
- CL-7. **Head name versus filename mismatch** (format-locked acceptance). See V10.
- CL-8. **Quarantine name collision** (implementation detail). See V6.
- CL-9. **Head listing order** is view-only, never persisted, and not asserted
  by the runner (implementation detail). **[no test]**
- CL-10. **Absent member directories on a store with a `store.json` read as
  empty** (format-locked acceptance); any engine open recreates them. A fixture
  in that state is VALID (degenerate), not DAMAGED. Test:
  `history/tests/hostile.rs :: absent_store_root_reads_as_absent_everywhere`.
- CL-11. **STATE cursor `kind` is open text** (format-locked acceptance): the
  lane is retired (§4.4) and cursors are not read.
- CL-12. **recover: manifest entry paths are contained under `--out`**
  (correction). The original recovery script joined `out` and the entry path
  directly, so a `..` entry wrote outside `--out`. `checkpoint-recover`
  refuses an escaping path typed (`fs/path-invalid`), counts it in `bad`, exits
  1, and recovers the rest. Tests: `recover/tests/behavior.rs ::
  escaping_entry_paths_are_refused_typed_and_counted`.
- CL-13. **recover: record and manifest JSON is parsed by the restricted value
  model** (correction). Floats, lone surrogates, invalid UTF-8 and excessive
  depth refuse typed (exit 1, no receipt) where the original's permissive parser
  would accept them. Test: the `recover/tests/hostile/malformed.rs` suite and
  `malformed_entry_hash_is_counted_typed`.
- CL-14. **recover: non-format surfaces are approximated** (implementation
  detail): ordering of timestamps is by code unit (identical for the
  fixed-width ISO-8601 timestamps the engine writes), OS error bodies are
  tabled for the common Linux errnos, and an uncaught error prints its message
  without a stack trace. Test: `recover/tests/behavior.rs :: a_missing_blob_speaks_node_enoent`;
  `recover/src/store.rs :: list_rows_sort_by_string_ts_and_render_placeholders`.
- CL-15. **recover: malformed entry field types refuse typed** (format-locked
  refusal surface). A non-string `path`, `hash` or `manifest_hash`, or a
  non-integer `mode`, refuses typed where the original threw a raw error; both
  exit 1 with no receipt. Tests: `recover/tests/hostile/malformed.rs ::
  malformed_manifest_hash_is_refused_before_path_construction`,
  `malformed_entry_hash_is_counted_typed`.
- CL-16. **recover: store-side reads are contained, address-validated and
  bounded** (correction). Choosing a store does not make its contents
  trustworthy, and a recovery tool is exactly where distrust matters. The store
  is opened once through the rooted authority and that handle is carried
  through record discovery, record reads, manifest reads and object reads;
  every component is no-follow and type-checked. Record ids and object hashes
  are validated as 64 lowercase hex before any path is built
  (`recover/bad-content-address`). Reads run under the `record`,
  `files-manifest` and `files-content` role budgets, raisable per role with
  `CHECKPOINT_RS_BUDGET_OVERRIDES` or `--budget`, never lowered. Directory
  enumeration is bounded too (the `dir-entries` role, 65 536 entries). Tests:
  `recover/tests/hostile/symlinks.rs` (all seven), `hostile/races.rs`,
  `hostile/budgets.rs`, `hostile/operation_budgets.rs`,
  `hostile/malformed.rs :: malformed_record_ids_are_refused_before_path_construction`,
  `hostile/output_authority.rs :: record_enumeration_above_the_dir_entries_budget_refuses_naming_the_override`.
- CL-17. **recover: setuid and setgid bits are stripped from manifest modes by
  default** (correction). A recovered tree must not hand the operator privileged
  executables minted by a store they did not write. The sticky bit survives.
  The receipt counts `privileged_modes_stripped`; the separately armed
  `--allow-privileged-modes` restores them verbatim and says so in the receipt.
  Tests: `recover/tests/hostile/output_authority.rs ::
  setuid_mode_is_stripped_by_default_and_restored_when_armed`;
  `recover/src/receipt.rs :: privileged_mode_members_render_only_when_they_have_something_to_say`.
- CL-18. **recover: the `--out` authority is acquired once, by handle and not
  by name** (correction). The final component of `out` is bound by a no-follow,
  identity-witnessed open; missing intermediates are created handle-relative; a
  symlink at any component is refused. After acquisition the name can be
  swapped without redirecting a write. Tests: `recover/tests/hostile/output_authority.rs ::
  out_final_component_symlink_is_refused_typed_and_never_followed`,
  `out_name_swap_race_never_redirects_writes`.
- CL-19. **recover: the source and output relationship is checked by handle
  identity (dev and inode), not path strings** (correction). `out` equal to the
  store, or beneath it, is refused before anything is created
  (`recover/out-is-store`, `recover/out-inside-store`); the CLI adds a
  string-level usage refusal at exit 2. The store **beneath** `out`, which is
  recovering into the project root above `.checkpoints`, is allowed, and any
  manifest entry whose walk would enter the store's inode is refused
  (`fs/forbidden-identity`), counted per entry, and never written. Tests:
  `recover/tests/hostile/output_authority.rs :: out_is_store_or_beneath_it_is_a_usage_refusal`,
  `out_is_store_is_also_refused_by_handle_identity`,
  `store_beneath_out_is_allowed_but_its_subtree_is_protected`,
  `store_rename_swap_beneath_out_never_writes_into_the_store`, and the three
  `*_spelling_*` alias tests in the same file.
- CL-20. **recover without `--out` is a dry run** and says so on stderr: `dry
  run: nothing written, pass --out <dir> to recover the files into it`. Test:
  `recover/tests/behavior.rs :: without_out_the_run_says_it_wrote_nothing`.
- CL-21. **recover: direct 64-hex record lookup, record verification, and
  resilient listing** (correction, issue #67 / H173). A full 64-lowercase-hex
  `--ref` reads `records/<id[..2]>/<id>.json` directly without scanning
  `records/`, so stray files or damaged records elsewhere cannot block
  recovery; only after a direct miss, a damaged direct copy, or a plain
  non-directory at `records/<id[..2]>` does it fall back to probing
  `<id>.json` across every other real directory one level under `records/`
  (whatever its name — including renamed/backup directories such as
  `records/4c copy/` or `records/backup/`) and directly at top-level
  `records/<id>.json` (refusing immediately on any symlinked top-level entry
  and naming both the damaged direct copy and the symlink when fallback started
  from direct damage). Every record chosen by full or prefix `--ref` or listed
  as healthy by `--list` passes strict JSON parsing, `assert_supported_schema`
  (major 1), `verify_record` (`id` and `integrity`), and filename binding
  (`record/misfiled`: a file named for one id holding a different record is
  refused); a damaged chosen record (with no valid copy in another scanned
  location) refuses before `--out` is created. A cryptographically valid record
  whose filename matches its verified id but sits in another one-level
  directory under `records/` or directly at `records/<id>.json` stays
  recoverable on full `--ref`, prefix `--ref`, and `--list`, emitting a stderr
  warning naming both its actual location and expected shard (naming both
  copies when a damaged direct copy fell back to a valid copy, and still
  printing resolution warnings on stderr before any later post-resolution
  error); in `--list` it does not count as damage (exit 0 when no other record
  is damaged) because the checkpoint is intact and only misfiled. Prefix
  `--ref` scans candidate filenames across one directory level under `records/`
  (every real directory directly under `records/`, names-only listing without
  reading unrelated records) plus top-level `records/<64-hex>.json` plain
  files, refuses whenever any top-level directory cannot be read, is a symlink,
  or has a non-UTF-8 name regardless of candidate count, skips plain non-record
  non-directory entries (`fs/type-mismatch`, not symlinks), malformed `.json`
  names, and non-record stray entries via the capped `skipped:` collector
  (first 10 plus a total count), deduplicates copies of the same 64-hex id
  across scanned locations (canonical shard first, noting any unread extra file
  named for that id), and refuses ambiguous prefixes naming multiple distinct
  checkpoints (marking damaged candidates). Nested subdirectories deeper than
  one level under `records/` are not recursed (matching base), and directories
  whose names fail cross-platform path validation (such as colons or trailing
  dots) refuse `fs/path-invalid` on record read. `--list` walks the same
  one-level directories and top-level `records/<64-hex>.json` files, skips
  stray non-record entries (such as `.DS_Store` or `._*` AppleDouble dotfiles,
  bounded to the first 10 plus a total count) on stderr without failing (exit 0
  when no record is damaged), lists healthy records (deduplicated by verified
  id) on stdout, reports each unreadable, corrupt, unverified, or
  wrong-filename record or unreadable, symlinked, or non-UTF-8 directory on
  stderr as damaged with its reason, and exits 1 when any damaged entry is
  present (matching recover's 0/1/2 exit-code contract). Intentional asymmetry
  between `--list` and `--ref`: `--list` reports a plain regular file occupying
  a 2-hex shard name (such as `records/4c`) or a malformed `.json` filename
  inside a directory (such as `records/4c/<UPPERCASE>.json`) as damaged and
  exits 1, while `--ref` skips those same entries with a bounded `skipped:`
  note on stderr so recovery of healthy checkpoints is not blocked. Where a
  malformed name sits decides how `--list` classifies it: inside a directory,
  a UTF-8 name ending in `.json` whose stem is not a lowercase 64-hex id is
  damaged (except an AppleDouble `._*.json`, which is skipped), but a
  non-UTF-8 name (even one ending in `.json`) is not read as a record name and
  is skipped; directly under `records/`, only a plain `<64-hex>.json` file is a
  candidate record, a plain file occupying a 2-hex shard name is damaged (as
  above), and any other plain file (an uppercase or `-copy` name included) is
  a stray and is skipped. None of this
  changes which record is recovered. Tests:
  `recover/tests/damaged_records.rs` (including
  `damaged_records/fallback_and_prefix.rs` and
  `damaged_records/renamed_shards.rs`, all twenty-two on Linux / twenty-one on
  other platforms) and `recover/tests/hostile/symlinks.rs ::
  symlinked_other_shard_refuses_full_id_fallback_and_never_follows`.

## 10. Role budgets

The per-role read budgets (`checkpoint-fs/src/budget.rs`) are bounds on
**hostile** stores, not format limits. Each is the largest value seen across
the largest value seen across the golden stores when the roles were calibrated (fourteen then; the corpus now holds seventeen) times 4096, rounded up to a power of two, unless the
member's content model argues otherwise. Any named role can be raised with
`CHECKPOINT_RS_BUDGET_OVERRIDES="record=16MiB,store-config=8MiB"`; a role can
never be lowered or disabled wholesale. A store that exceeds a budget is not
damaged: the operation refuses naming the role, the limit and the override.
The table is in [`FS-THREAT-MODEL.md`](FS-THREAT-MODEL.md) §8.

## 11. Pack files (schema 2.x and later)

Small objects are stored in pack files so that a save writes one file and one
fsync instead of one of each per object. Loose objects remain valid in every
store forever; readers look in packs and loose.

### 11.1 Layout and constants

```
objects/<hh>/<hash>            loose object
objects/pack/<name>.pack       pack file; <name> = lowercase hex SHA-256 of the
                               pack's index section
```

`objects/pack` is created on demand and holds only finished packs; in-progress
writes stage under `tmp/`. Unknown files in `objects/pack/` are ignored by
readers and reported by verify. Constants (`checkpoint-cas::pack`):
`PACK_OBJECT_LIMIT` = 1 MiB (objects strictly smaller go to packs; larger ones
stay loose), `PACK_TARGET_BYTES` = 256 MiB (a writer rolls to a new pack at
this size), `PACK_MERGE_TRIGGER` = 16 packs, writer buffer 256 KiB. There is no
compression (codec byte 0 only; other values make an entry unreadable). Packs
are read with positional reads, never memory-mapped.

### 11.2 Pack file format v1 (all integers little-endian)

```
header   (16 bytes)
  magic        8   b"CKPTPACK"
  version      u32 = 1
  reserved     u32 = 0
entries  (repeated, in write order)
  codec        u8  = 0
  hash         32  raw SHA-256 of the object bytes
  len          u64 stored length (== object length for codec 0)
  bytes        len
index    (starts at index_offset)
  count        u64
  count x { hash 32 | entry_offset u64 | len u64 | written_at_ms u64 }
               sorted ascending by hash, no duplicate hashes
footer   (fixed 56 bytes, at EOF)
  index_offset u64
  count        u64
  index_sha256 32  SHA-256 of the index section bytes [index_offset, footer)
  magic        8   b"CKPTPEND"
```

- `entry_offset` points at the entry's codec byte. The entry header repeats the
  hash and length so that a pack whose index is damaged can still be walked.
- `written_at_ms` is when the object first entered the store. GC's grace window
  uses it instead of file mtime. Merging keeps the **oldest** `written_at_ms`
  among duplicates. It resets in one case: when a pack is rewritten and a damaged
  copy of the object goes with it, the object is taken from a good copy and gets the
  time of the rewrite. With the old time the new pack could have the name of the
  damaged one, which is there until the new one is durable. Tests:
  `store/tests/packed_publish.rs :: merge_gives_a_mended_pack_a_name_of_its_own`,
  `store/tests/gc_packs.rs :: a_mended_survivor_does_not_meet_its_damaged_twin`.
- The pack name is the hex of `index_sha256`; two packs with the same name have
  identical indexes and therefore identical content sets. A pack whose file name
  differs from the SHA-256 of its index is unreadable (the name is part of the
  proof).
- Loading a pack = read the footer, read the index, check `index_sha256`, check
  sorted and unique, check every entry range lies within `[16, index_offset)`.
  Any failure makes the pack **unreadable (cannot-tell)**; its objects are not
  treated as absent. The whole-pack checksum is not verified on load; each
  object read re-hashes.

Tests: `cas/tests/packs.rs :: round_trip_reads_has_size_without_loose`,
`index_corruption_is_detected_by_checksum`, `torn_pack_is_cannot_tell_never_absent`,
`unknown_files_are_ignored_and_listed`, `pack_set_picks_up_packs_that_appear_after_load`.

### 11.3 Reading

- Lookup order is packs (an in-memory index, no syscall), then loose. A located
  copy that fails its re-hash falls through to the next copy; only when none
  verifies is `cas/corrupt-object` answered. Tests: `cas/tests/packs.rs ::
  corrupt_packed_entry_falls_back_to_loose_then_to_corrupt`,
  `duplicate_across_packs_serves_the_good_copy`.
- After a miss everywhere, the pack directory is re-listed once; if it changed
  (another process merged packs) the lookup is retried. Test:
  `cas/tests/packs.rs :: pack_set_picks_up_packs_that_appear_after_load`.
- A pack that is present but unloadable makes "not found" `cas/object-unreadable`
  (cannot-tell); a directory that cannot be listed is `cas/pack-dir-unreadable`.
  Test: `cas/tests/packs.rs :: torn_pack_is_cannot_tell_never_absent`.
- Authority-bound readers open packs through the rooted handle, with the same
  containment as loose reads. Test: `cas/tests/packs.rs :: rooted_reader_reads_packs_too`.

### 11.4 Writing and merging

- A pack is written under `tmp/`, then: index and footer, fsync the file,
  rename into `objects/pack/<name>.pack` **no-replace** (an existing pack with
  that name has the same content set, so ours is discarded), fsync
  `objects/pack/` and `objects/`. On Linux and macOS, the batch also syncs
  the held `tmp/` directory after the last rename, once per distinct
  staging parent across packs and loose objects. Records and manifests that
  reference packed objects are published after these barriers. The batch
  law: a save returns success only when every object it published is durable
  where readers will look. Tests: `store/tests/crash_seams_packs.rs` (kills at
  `save:pack-written-unsynced`, `save:pack-synced-unrenamed`,
  `save:pack-renamed-dir-unsynced`, `pack:merged-inputs-present`,
  `pack:merged-inputs-removed-dir-unsynced`);
  `store/tests/packed_publish.rs`, `store/tests/batched_publish.rs`.
- No pack is ever modified in place.
- For a small object in a pack-capable store the loose address is **not**
  consulted for dedup (a pure index lookup). A loose small occupant therefore
  costs a duplicate in a pack, never correctness. A packed occupant is verified
  by reading it back and comparing bytes; a damaged one fails the comparison
  and a fresh copy goes into the batch's pack. Tests:
  `store/tests/dedup_receipt_guards.rs`, `store/tests/batched_publish.rs ::
  corrupt_occupant_is_quarantined_and_republished_through_a_batch`.
- Merging runs at the end of a save that wrote something, **under the store
  lock**, only when the store holds more than 16 packs. It merges the smallest
  packs geometrically, at most 64 MiB of input per save (a backlog is worked off
  over later saves; only when the store holds more than 64 packs may one save
  spend up to a pack's 256 MiB target). Every entry is re-hashed; the merged pack is durable before any
  input is unlinked; an input that cannot be unlinked is a harmless duplicate
  for the next merge. A corrupt entry **abandons** the merge (nothing removed,
  pack reported, left untouched), so a corrupt pack never grows duplicates on
  every later merge. Merging never drops an object, reachable or not; only GC
  drops objects. Tests: `store/tests/pack_merge_locked.rs :: a_batch_never_merges_and_the_save_that_follows_does`,
  `one_save_merges_a_bounded_amount_and_later_saves_finish_the_job`,
  `parallel_saves_and_collections_lose_nothing_and_keep_the_pack_set_small`
  (H22); `store/src/publish/packs.rs :: plan_skips_peers_that_are_too_large_to_be_geometric`.

### 11.5 GC, verify, recover on packs

- GC inventory requires every file in `objects/pack/` to be `<64 hex>.pack`, a
  regular file whose index loads from the witnessed inode; anything else makes
  the assessment refuse `gc/cannot-assess`. Age of a packed copy is
  `written_at_ms`; an object's age is its **youngest** copy. To collect from a
  pack, GC writes a durable replacement pack of the survivors (re-hashed,
  timestamps carried), then moves the old pack to `gc/<run>/removals/pack-<name>`
  with a witnessed no-replace rename. Receipts stay per object; `gc/<run>/packs.jsonl`
  also records each replaced pack's `dropped` blob hashes so recovery after a
  crash between finishing an old pack's staged removal (atomically swapping an
  attributable 0-byte marker `marker.<target>.<pid hex>-<16 hex>.tmp` over it,
  never modifying the removed inode's bytes) and writing `swept.jsonl`
  (`gc:pack-old-removed-rows-unwritten`) reconciles the missing `swept.jsonl`
  rows for dropped objects no longer on disk before the run is closed or pruned
  into `gc/receipt-overflow.jsonl`. A leftover non-empty attributable marker in
  `gc/<run>/removals/` is accepted only when its `<target>` belongs to that
  run's expected transitions and its bytes match `<target>`'s content address;
  when `<target>` itself is absent, recovery restores (or, for a body-damaged
  pack, salvages) it. A survivor that
  fails its re-hash refuses the sweep with nothing removed. Recovery puts a
  stranded old pack back after validating that its name equals its index hash
  and that its body keeps the index's commitments (every entry header, every
  entry re-hashed). Any copy that verifies is restored, from whichever pending
  run holds it. When no copy verifies, each entry intact in some copy is
  published as a loose object, the copies are left in place, and
  `gc/<run>/salvage-<pack>.json` in every run that holds a copy (a plain JSON
  object: `pack`, `copies`, `salvaged`, `unrecoverable`) plus the outcome's `pack_salvage` name the
  objects no copy held intact; GC then goes on. Receipt retention never counts
  or removes a run holding such a receipt, so the damaged copies and the
  receipt stay until an operator releases them: once nothing more is wanted
  from the copies under `gc/<run>/removals/pack-<pack>` (`ckpt verify` says
  whether anything still reaches the unrecoverable objects), delete each run's `gc/<run>/salvage-<pack>.json` by
  hand, and the next GC's retention treats those runs like any other. Tests: `store/tests/gc_packs.rs`,
  `store/tests/crash_seams_gc.rs` (the `gc:pack-*` seams),
  `store/tests/gc/receipts.rs :: a_stranded_pack_whose_body_rotted_is_never_restored`.
- Verify: a full verify re-hashes the first verifying copy; `--quick` answers
  packed presence from the index. Unloadable packs are classified by
  `UnreadablePackCause` (`Io` and newer `Unsupported` version -> CANNOT-TELL;
  `Malformed` and `NotRegular` -> DAMAGED). The report carries a `packs` key
  only for a store with packs: `{count, objects, unreadable[], unknown[]}`.
  Tests: `store/tests/verify_packs.rs`.
- Recover (`checkpoint-recover::pack`, independent of both): consulted only on a
  loose miss or loose re-hash failure; strict index only; a corrupt packed copy
  is `BLOB CORRUPT`, never served. Tests: `recover/tests/packs.rs`.

### 11.6 `ckpt upgrade`

New stores use schema 3.0. A normal save keeps the existing store's major.
Before [upgrading](UPGRADING.md), stop writers, back up the store and update
each machine. A newly started ckpt 0.1.1 refuses schema 3.0 before it can
move an automatically saved head with its older undo logic (H219).

Under the store lock, `ckpt upgrade` rewrites a 1.x or 2.x store's `store.json`
to schema 3.0 (durably; a crash leaves the old file or the new one, never a
torn one), and with `--repack` then moves small loose objects into packs: packs
durable, every object read back from its pack and re-hashed, and only then the
loose files removed. Every step is idempotent; run it again after a crash.
`--dry-run` takes no lock and writes nothing. Tests: `cli/tests/upgrade.rs`
(all), `cli/tests/upgrade_crash.rs :: every_upgrade_seam_leaves_a_valid_store_that_the_rerun_finishes`.

Known gaps: no compression, and on Windows a pack another process holds open
cannot be unlinked by a merge (ignored, harmless duplicate) or by GC's staged
removal (surfaced) when that other process opened it without `FILE_SHARE_DELETE`;
an ordinary reader's handle does not block the unlink (it is done with POSIX
semantics, HAZARDS.md W3). The Windows pack paths run in CI.

## 12. Workspace registry

`workspaces/<workspace_id>.json` holds one record per adopted working tree, and
each registered tree carries a marker file at its root. The record answers
"which working trees does this store know about"; the marker answers "is the
tree at this path the one the record means". `ws reclaim` deletes only when the
record, the marker and the live directory all agree.

Record (schema 1): `{schema: 1, workspace_id: "ws-<16 hex>", name, path
(canonical, symlinks resolved), project_id | null, base: {checkpoint | null,
vcs_rev | null}, policy_hash | null, backend: "adopted", state, created_at,
last_seen_at, rescue_head?, released_at?, session?, marker_nonce, reclaim?,
restore?, store?, worktree?}`.

`worktree` is there for a linked Git worktree: `{git_dir | null, removed_at | null,
branch | null}`; `branch` is the one that a run last saw it on.
`git_dir` is Git's own folder of it, whose file `ckpt-id` has the workspace's id and
nothing else. State `removed` is history, like `reclaimed`: Git no longer has the worktree
(`removed_at`). Its heads have no `rescue` stamp, so that a ckpt that knows no
`removed_worktree_days` keeps them; `gc` closes them by this record and then removes it. A `name` that reads as a path (`.`, `..`, or with `/` or `\`) makes the
record damaged.
A head that a run of `ckpt protect` moved last has `last_move_reason: "automatic save"`, and
no journal row has that move. The head of a workspace (by its field `workspace`, or its name
`ws-<16 hex>`) also roots its `previous_checkpoint_id` for `gc`, while that record is there.
`workspaces/protect.json` is what the runs of `ckpt protect` saw, by workspace. It can be
deleted: the next run then saves every worktree again.

`released_at` (an ISO time) is there while the workspace is released: `ws
release` writes it (and keeps the first time), `ws release --undo` removes it,
and the end of a `ws run` session writes it. `session` is there while a `ws
run` session is on record: `{unit, started_at, runner | null, boot?, keep}`.
`unit` names the session (Linux: the systemd scope
`ckpt-ws-<workspace_id>-<random>.scope`; Windows: `job:<12 hex>`, the job has
no name). `runner` is `<pid>:<start>` of the `ckpt ws run` process (Linux: the
start time in clock ticks since boot, `/proc/<pid>/stat` field 22; Windows:
the creation time in 100 ns ticks). `boot`, Windows only, is `<machine
guid>/<boot id>` (the installation id, and when this boot began, in 100 ns
ticks, less the clock's adjustments). `keep` is true when `ws release --undo`
was given during the session: its end does not release the workspace. A
`session` with a `boot` (a Windows one) is written with `schema: 3`, whatever
the state: ckpt 0.1.1 and older read schemas 1 and 2 only, and would take
`job:` for a systemd scope that does not exist (ended) on Linux, or drop
`boot` when rewriting the record on Windows; they list such a record as
damaged and never act on it or rewrite it. When the session is cleared the
record is written with schema 1 (or 2) again. A session without `boot` (a
Linux one) changes nothing. This ckpt reads a Linux session as cannot-tell on
Windows, and a Windows one as cannot-tell on Linux (it never asks systemd
about a `job:` unit); macOS reads every session as cannot-tell. Tests:
`workspace/src/registry/tests/sessions.rs ::
a_windows_session_is_written_with_a_schema_older_binaries_refuse`;
`workspace/src/session/job_tests.rs ::
a_session_of_the_other_system_is_cannot_tell`,
`a_job_unit_is_never_taken_for_a_systemd_scope`.

`store` is the real path of the store that the record belongs to: written with
every new record, and with the changes that this store's ckpt makes under the
store lock once it is certain. A path that still leads to this store (a link, a
bind mount) is kept as it is. The records in a copy of the project still name the
first one's store, and are not changed there (HAZARDS.md H199). The marker in the
tree names the store too, and is believed first, unless the store it names cannot
be looked at and the record names this one. A path that is not UTF-8 is written lossily, as in the marker.

`create.store` (below) is the store that began the `ws new` which made the
workspace, and is never changed. `store` starts as the same, follows a project
that was moved, and is there for every workspace, adopted ones too. Where both
are there, `store` is asked first. Both are optional: ckpt 0.1.0 ignores them, and
a record that it wrote again has neither. Such a record is judged by the marker,
and where there is no tree by the projects of the repository it is registered
in. That never says that it is another project's, only that it cannot be told. The
next change by a ckpt that knows `store` writes it again.

A record file is removed by `ws new --abandon` of a run that placed no tree, and by
`ws forget`, which removes one of another project's workspace. The heads and
checkpoints that a removed record named stay, and GC, which does not read records,
collects the same as before.

`ws restore` adds the state `restoring` and the `restore` object `{op, phase
(intent | staged | placed | attaching | done | abandoned), target, name,
checkpoint, checkpoints: [every checkpoint combined, oldest first],
from_reclaim (the reclaim it undid, on the ready record) | absent,
marker_nonce (the nonce the restored tree's marker carries; the
record takes it when the restore finishes), staging: [paths of every staging
container an attempt made, written before each is made], staging_left (those of
earlier operations, and of attempts that went another way, that are still
there: never placed from) | absent, tree_identity
("device:inode[:birth ns]" of the staged tree, recorded before it is renamed
into place) | null, git_temp | null, reclaim_op | null, started_at,
restored_at | null, git | null, note | null}`, kept with `phase: done` on the
ready record it ends with. A `restoring` record is written with `schema: 2`
(every other state stays schema 1), so a binary that reads only schema 1
lists it as damaged and never rewrites it. A reclaim records for it
`reclaim.git` `{layout, branch, head, common_dir, remote}`,
`reclaim.rescue_checkpoints` (every checkpoint the rescue is made of, oldest
first; only added to once a delete has begun), `reclaim.parent_identity`
(`device:inode` of the tree's parent) and `reclaim.inside_workspace` (the
live workspace it lay in, if any); its `note` is appended to, never
replaced. A reclaim holds the advisory lock
`workspaces/.reclaim-<workspace_id>.lock` (an empty file, left in place) from
before its plan until it returns: an ordinary reclaim, each workspace a stale
run acts on, and `--move-back`. A restore holds the advisory lock
`workspaces/.restore-<workspace_id>.lock` (an empty file) while it runs, and
removes the head's rescue stamp (`rescue`, `reclaimed_at`) when it begins, so
retention never closes a rescue that is being restored (it is stamped again
if the restore is abandoned). A binary that predates these fields drops them
when it rewrites a record.

Guarantees: registering never moves or deletes anything and writes exactly one
file into the tree (the marker) plus, for a git tree, one line in the
repository's local `info/exclude`; every write is atomic and durable and runs
under the store lock; reads take no lock and never write; a record that cannot
be read is reported as damaged, never dropped; the same tree reached through
different links is one workspace. Tests: `workspace/src/registry/tests.rs ::
symlinked_paths_resolve_to_one_workspace`, `a_symlinked_marker_is_refused_not_followed`;
`cli/tests/ws_reclaim_safety.rs :: a_marker_that_cannot_be_read_is_cannot_tell_exit_3`.
The remaining guarantees of the registry (single-file write footprint, damaged
records reported) are covered by the other tests in `workspace/src/registry/tests.rs`
and the `ws` journeys in `cli/tests/`; no single test asserts "exactly one file"
**[no test]**.

`ws new` adds the state `creating` and the `create` object `{op, phase
(intent | done), method (fast | git), rev, commit, branch | null, new_branch,
common_dir, checkpoint | null, staging (the container, named before it is
made) | null, git_temp | null, marker_nonce, started_at, finished_at |
null}`, kept with `phase: done` (staging and git_temp cleared) on the ready
record it ends with, and the backend `created`. A `creating` record is
written with `schema: 2`, like `restoring`. `create.store` (optional, also on a
recycle's record) is the real path of the store that began the operation: a copy
of the project has the record, but the run is the first project's. A ckpt from
before the field ignores it, and drops it when it writes the record again. Where
it is missing, the repository alone says whose the run is, so a copy of a project
whose repository is not in it (a linked worktree, a `--separate-git-dir`, a folder
of a larger repository) is then taken for the project itself.

`ws new --recycle` adds two states and two fields (HAZARDS.md H150-H154).
The OLD workspace, whose tree is taken over in place, becomes `recycling`,
then `recycled`, with the `recycle` object `{op, phase (intent | clearing |
placing | attaching | done | abandoned), into_id, into_name, rev, commit,
checkpoint (the new commit's import), branch | null, new_branch, common_dir,
staging (the private container beside the tree, named before it is made),
marker_nonce (the new workspace's), rescue_checkpoints [oldest first: one,
unless a `--continue` saved files that changed after the proof as a later
part], saved_files, saved_bytes (what the first part holds), ignore_digest,
git {layout, branch, head, common_dir, remote} (the tree's git before the
recycle), dir_identity, parent_identity | null, started_at, finished_at |
null, removed, written, kept, note | null}`, and when they apply: `umask`
(the one the checkout's modes were judged under), `git_step` (`branch-made` |
`head-moved`, written before each), `no_sync: true` (`--no-sync`), and
`rewritten` (the files the tree had as the commit has them, staged and written
anew all the same for another name they had; written before any is staged,
only ever added to; absent means none). A `recycled` record is history,
like `reclaimed` (it claims no path and holds no name); it also gets a
`reclaim` object in the shape `ws restore` reads (`phase: done`, the same
`op`, `rescue_checkpoints`, `git`) and `rescue_head` (its own head, stamped
as a rescue), so `ws restore <id> --to <dir>` brings the previous agent's
files back; a restore of it that is let go of returns it to `recycled`.
Both states are written with `schema: 2`. The NEW workspace is a `creating`
record (`create.method: recycle`, backend `recycled`) until it is `ready`,
and keeps `recycled_from {workspace_id, name, op}`. The two records of the
intent are written in one store lock (the new one first); the old one's
phase is the operation's state. A recycle holds the advisory lock
`workspaces/.recycle-<old workspace_id>.lock` (and the new one's
`.new-<id>.lock`) while it runs.

### 12.1 `ws new`'s imports

A commit's tree imported by `ws new` is an ordinary checkpoint (one `files`
lane, no ignore patterns, file modes `0o644`/`0o755`, links as links, no
gitlinks) on the head `git-imports`, each import the child of the previous
one; it is written by `save_onto_internal_head` (no journal row; the current
head is never set or changed). `cache/git-tree-<tree id>.json` (canonical
JSON, schema 1): `{schema, kind: "git-tree-import", tree, commit,
checkpoint, contents, binding, imported_at}`, where `contents` holds one
line per tree row in git's order (`<sha256> <size>` for a file, `L` for a
link) and `binding` is the SHA-256 of one line per row `<git mode octal>
<git blob id> <sha256 | "link"> <size> <path>` (gitlinks `160000 - - 0
<path>`). A reader uses an entry only when the binding recomputed from the
tree as it reads it now matches and the checkpoint's record exists; anything
else is a miss (the tree is imported again).

Workspace rescue heads are collected by age (30 days from reclaim by default,
configurable in `store.json`). `rescue: true` alone does not say that the tree is gone: ckpt
0.1.1 could leave it on the head of a live workspace. So a head whose workspace has a record
goes by its age only if the state there is `reclaimed` or `recycled`; past its age, `gc` names
it under `outside_bound` (`not-reclaimed`). `damaged` keeps the head: its rescue is not whole.
One without a record goes by the head. Tests: `store/tests/gc/workspace_rescue.rs` (all),
`cli/tests/cli/ws_reclaim/closed_heads.rs`.

## 13. The file list in parts (FILES codec 2)

Codec 1 keeps the whole list of a checkpoint's files in its manifest, as
`payload.entries`. Codec 2 cuts the same list into parts, each an object of its
own, so that a checkpoint stores the parts that changed and names the others.
Readers accept both codecs. Writers use codec 1 on 1.x and 2.x stores and
codec 2 on 3.x stores. Upgrading a store leaves existing records untouched.
Some development builds already wrote codec 2 to 2.x stores. An ordinary
save cannot make those earlier records readable by ckpt 0.1.1.
The rows and the rest of the payload are the same in both codecs. The code is `format/src/files_list.rs`.

### 13.1 Objects

- **Row.** A file `{hash, kind: "file", mode, path, size}` or a link
  `{kind: "link", path, target}`, as in codec 1. `path` is the whole path from the
  root, with `/`. `mode` is left out where the system has none (Windows), so the
  same files can have another id there. A reader ignores further keys of a row.
- **Part.** The canonical bytes of an object with exactly one key: `files`, a list
  of rows, or `parts`, a list of `{first, hash}`. `hash` is the address of a
  lower part, and `first` the path of the first row in or below it; a `{first, hash}`
  with any other key is refused. A part has at least one row.
- **Payload.** The payload of the manifest has exactly one of the same two keys,
  `files` or `parts`, beside its other keys (`ignore`). `files` may be empty there.
  It never has the key `entries`: a program that knows only codec 1 looks for that key
  and must not find an empty list.

### 13.2 Order

Rows are sorted by path, compared by **UTF-16 code unit** (as `Array.sort` in
JavaScript). This is not the order of the UTF-8 bytes when a name has a character
outside the Basic Multilingual Plane: U+1F600 comes before U+FF5E, because its first
code unit is D83D. Each path is strictly greater than the one before it, over the
whole list. That one rule makes several others true, and a reader checks it: no path
twice, no part twice in one list, and every path in or below a part is less than the
`first` of the part after it.

### 13.3 Cuts

A writer makes levels, from level 0. The rows of level 0 are the file rows; the key
of a row is its path. The rows of level L + 1 are the `{first, hash}` of the parts of
level L; the key of a row is its `first`.

1. A level with **8 rows or fewer** is not cut. Its rows go into the payload, under
   `files` on level 0 and under `parts` on every other. So a list of 8 files has
   no part, and one of 9 has at least one.
2. A level with 9 rows or more is cut, from its first row to its last. The first
   row begins the first part. Each later row begins a new part if the part before it
   - holds **256 rows** already; or
   - holds **2 rows or more** already, and the row's *cut word* is divisible by 8.

   Otherwise the row goes into the part before it. So every part has from 2 to 256
   rows, except the last of its level, which has from 1 to 256. The end of the
   level ends the last part, whatever its size; a level can end up as one part, and is
   then the one row of the next level.
3. The *cut word* of a row on level L: take the SHA-256 of its key's UTF-8 bytes,
   exactly as they are in the list (no normalization, no terminator, the JSON string's
   value and not its escaped form). The word is the four bytes at offset
   `4 * (L mod 8)`, as an unsigned little-endian integer.
4. Each part is stored as an object. All parts, and the manifest, are durable before
   the record that names them. A writer that finds a part in the store already
   compares it with the stored bytes, and stores it again when they differ: so a
   damaged part is repaired by the next save that has the same one, which is one of a
   directory where every file below the part is as it was.

The cuts depend on the paths and on nothing else. An edited file changes one part on
each level; an added or removed one changes the part it is in and, at most now and
then, a neighbour. Equal lists have equal parts, and equal payloads equal manifests: the payload does not
say when it was captured (codec 1 did, in `captured_at`; the record's `ts` says it). So
"nothing changed" is one comparison of ids. The first save after codec 1 is a new
checkpoint also when no file changed.

The 256 rows are there for names that no cut comes before, by chance or by choice:
without the limit such a list is one part, and that part can be too large to read.

### 13.4 Limits

- A list has at most **4,194,304** (2^22) rows. A writer refuses more.
- A list has at most **24** levels of parts. A writer cannot reach that: a level of n
  rows becomes at most ceil(n / 2) rows, because every part but the last has 2 rows
  or more, and 2^22 rows are down to 8 after 19 levels. The other 5 are room.

- A reader takes no more than **256 MiB** of parts for one list, the `files-manifest`
  budget (raised with `CHECKPOINT_RS_BUDGET_OVERRIDES`); `verify` and `gc`, which keep
  no list in memory, have no such limit.

A reader refuses a list beyond a limit. It does not check where the cuts are: a
part of another size reads like any other.

It does check that a part is in its **place**: its first path is the `first` it is named
with, its last path is less than the `first` of the part after it (at the end of a part,
of the part after that one), and it is not too deep. A part is held to its place, and the
rows so far to their limit, before anything in it is used or a part below it is read. So
what is read rises over the whole list, also behind a broken part, and no part is
gone into twice. A part in a wrong place says nothing about the part: another checkpoint
can have the same one in its right place.

### 13.5 What a reader says

Three things are different, and none of them is an empty or an unchanged list:

- **A codec above 2**: `lane/codec-too-new`. A newer ckpt wrote it and nothing is wrong
  with it (`verify`: unknown schema, exit 3).
- **A part that is not one of codec 2**: `files/unknown-part`. Its bytes are the ones
  its address names, but it has another key, no list, or a row of no known kind. Codec 2
  is closed: anything new gets a new codec, so this is damage. A list that breaks the
  order, a `first` or a limit is `files/bad-list`, damage too.
- **A part that is missing** or does not match its address: `cas/missing-object`,
  `cas/corrupt-object`, as for every object.

Every one of the last two names the files it is about, as "the files from `a` up to, not
including, `b`", because the list itself cannot say more. `verify` looks at every part,
reports a broken one once however many checkpoints have it, and goes on with the rest.
`checkpoint-recover` brings back all files of the parts it can read, reports the others
and exits 1. `gc` deletes nothing while a part cannot be read.

### 13.6 Vectors

`format/src/files_list/golden.json` freezes 13.1 to 13.3. Each case has the paths, the
address of every part in the order they are written (level 0 first, and from the first to
the last within a level), and the address of the manifest. A path that begins with
`link` is `{"kind":"link","path":<path>,"target":"to"}`; any other is
`{"hash":<SHA-256 of the path's UTF-8 bytes>,"kind":"file","mode":420,"path":<path>,"size":<number of those bytes>}`.
The manifest is `{"codec_version":2,"lane":"files","payload":<payload>}`, and the payload
has, beside `files` or `parts`, `"ignore":{"patterns":["target/"],"source":".ckptignore"}`,
`"root_id":"r2-` and 32 zeros`"`, and `"skipped":[]`. The cases have no files, 1, 8 and 9 files, names that nothing cuts, names that every level cuts,
links, and names whose UTF-16 and byte order differ. The file was made by a second
implementation of this section, not by the code it checks.

Tests: `format/src/files_list/tests.rs` (all); `history/tests/list_in_parts.rs` (all);
`integrity/tests/verify/list.rs` (all); `recover/tests/list_in_parts.rs` (all);
`verbs/src/plan/captured/tests.rs`; `store/tests/list_repair.rs` (all);
`cli/tests/files_codecs.rs` (all): the stores of codec 1, stores with both, and what each
command says.
