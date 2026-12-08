// checkpoint-conformance/gen/open-rust-store.mjs — JS OPENS A RUST-WRITTEN STORE.
//
// The cross-language evidence: a store written by the Rust
// `checkpoint-store` crate (init + publish_bytes + save_prefix) is opened and
// verified here by the FROZEN JavaScript engine, byte-laws intact. Zero
// dependencies; node builtins plus the frozen engine at
// packages/checkpoint-engine (imported, never edited).
//
// READ-ONLY POSTURE (deliberate, load-bearing):
//   - openStore itself is NOT used: its bootstrap is a WRITE path (it takes
//     the single-writer lock and can repair/stamp configs). This script uses
//     the lowest-level readers instead: `layout` for the pinned paths,
//     `RecordStore.listIds/read` for records (read verifies each record's
//     integrity through the engine's own verifyRecord), and direct sha256 over
//     object bytes for blobs — deliberately NOT `BlobStore.readBytes`, whose
//     damage path QUARANTINES (a write).
//   - Nothing under the store root is created, moved, or rewritten. No lock
//     acquisition of any kind.
//
// Usage:
//   node gen/open-rust-store.mjs <store-root>
//
// Output: ONE normalized JSON line on stdout (and nothing else on stdout):
// {
//   opened: boolean            — false when opening refused outright;
//                                `code` carries why
//   code?: string              — refusal/error code when opened=false
//                                ("ENOENT" for an absent store.json, the
//                                errno/V8 spelling per the corpus's
//                                errorInfo conventions)
//   config_integrity: string|null    — the stamped integrity claim
//   config_integrity_verified: boolean|null — hashCanonical(config −
//                                ["integrity"]) === integrity; null when no
//                                readable config
//   record_count: number       — ids enumerated across all shards
//   records: [{ id, integrity, integrity_verified }] — sorted by id;
//                                integrity_verified=false covers torn JSON,
//                                schema refusals, AND verifyRecord failures
//                                (a record that refuses IS data here, exactly
//                                like the conformance corpus)
//   blobs_verified: { total, matched, mismatched } — every object file under
//                                objects/ re-hashed against its own address
//   lanes: object|null          — per-lane observation of the SINGLE verified
//                                record (null otherwise): {codec_version,
//                                manifest_hash, payload_ok} per lane; the env
//                                lane adds `openings` (each sealed entry opened
//                                BY THE ENGINE with the pinned conformance key,
//                                reported as the sha256 of the plaintext); the
//                                state lane adds `barrier` and `floors`
//                                [{name, cursor_kind, cursor_value}]
//   verdict: "intact" | "damaged" | "cannot-tell"
//     intact      — opened, config stamp verified, EVERY record verified,
//                   every blob matched
//     damaged     — opened but any verification failed
//     cannot-tell — the store would not open at all, or unreadable pieces
//                   prevent a confident claim
// }
//
// Exit code: 0 whenever the summary line was produced (a DAMAGED verdict is a
// successful observation); nonzero only for usage errors or an unreadable
// root directory, where no honest summary exists.

import fs from "node:fs/promises";
import path from "node:path";

// The frozen JS engine no longer lives in this repository (packages/ was
// retired); name a checkout of it explicitly.
if (!process.env.CHECKPOINT_JS_ORACLE) {
  console.error("set CHECKPOINT_JS_ORACLE to a checkout of the frozen JS engine (packages/checkpoint-engine is no longer in this repository)");
  process.exit(2);
}
const ENGINE_URL = new URL("src/index.mjs", `file://${process.env.CHECKPOINT_JS_ORACLE.replace(/\/?$/, "/")}`);
const { layout, RecordStore, hashCanonical, omit, sha256Hex, openValue, staticKeyProvider } = await import(ENGINE_URL.href);

// The pinned conformance key (a corpus constant documented in PROVENANCE.md;
// never a real secret). Needed to OPEN the sealed ENV entries of a
// Rust-written store byte-for-byte inside the frozen engine.
const KEY_PROVIDER = staticKeyProvider({ "conformance-key": { 1: Buffer.alloc(32, 3) } });

function errorInfo(error) {
  return {
    code: error?.code ?? error?.name ?? "error",
    message: String(error?.message ?? error),
  };
}

async function readConfig(storeFile) {
  let text;
  try {
    text = await fs.readFile(storeFile, "utf8");
  } catch (error) {
    if (error?.code === "ENOENT") return { refused: "ENOENT" };
    throw error;
  }
  const config = JSON.parse(text); // torn/foreign JSON propagates as SyntaxError
  return {
    refused: null,
    config,
    integrity_verified:
      typeof config.integrity === "string"
        ? hashCanonical(omit(config, ["integrity"])) === config.integrity
        : false,
  };
}

async function readRecords(paths) {
  const records = new RecordStore({ recordsDir: paths.recordsDir, tmpDir: paths.tmpDir });
  const ids = (await records.listIds()).sort();
  const rows = [];
  for (const id of ids) {
    try {
      const record = await records.read(id); // verifies schema + integrity
      rows.push({ id, integrity: record.integrity ?? null, integrity_verified: true, lanes: record.lanes ?? null });
    } catch (error) {
      // Absent/unreadable are different facts: a RAW OS errno (EACCES, ...)
      // is an environment failure, not a store-content verdict — it
      // propagates and the run ends cannot-tell. Every STORE-CONTENT refusal
      // (typed `record/*` codes, JSON.parse SyntaxError, integrity mismatch)
      // is evidence: that record failed verification.
      const code = String(error?.code ?? "");
      if (/^[A-Z][A-Z0-9_]*$/.test(code)) throw error;
      rows.push({ id, integrity: null, integrity_verified: false, lanes: null });
    }
  }
  return { count: ids.length, rows };
}

// Multi-lane inspection of a (single-record) Rust-written store, READ-ONLY:
// each lane manifest is read directly out of objects/<h2>/<hash> and re-hashed
// against its own address (deliberately NOT BlobStore.readBytes, whose damage
// path quarantines — a write). Sealed ENV entries are opened INSIDE the frozen
// engine with the pinned conformance key; only the sha256 of each plaintext
// travels, never the plaintext itself.
async function inspectLanes(objectsDir, lanes) {
  const out = {};
  for (const [lane, entry] of Object.entries(lanes ?? {})) {
    const hash = entry?.manifest_hash ?? null;
    const row = { codec_version: entry?.codec_version ?? null, manifest_hash: hash, payload_ok: false };
    if (typeof hash === "string" && hash.length === 64) {
      let bytes = null;
      try {
        bytes = await fs.readFile(path.join(objectsDir, hash.slice(0, 2), hash));
      } catch {
        bytes = null;
      }
      if (bytes !== null && sha256Hex(bytes) === hash) {
        // The manifest blob is {lane, codec_version, payload} — the lane
        // payload lives under `payload` (lanes.mjs writeManifest).
        let parsed = null;
        try {
          parsed = JSON.parse(bytes.toString("utf8"));
        } catch {
          parsed = null;
        }
        const payload = parsed !== null && typeof parsed === "object" ? (parsed.payload ?? null) : null;
        row.payload_ok = payload !== null && typeof payload === "object";
        if (row.payload_ok && lane === "env") {
          row.openings = [];
          for (const provider of payload.providers ?? []) {
            for (const sealed of provider.entries ?? []) {
              try {
                const value = await openValue({
                  keyProvider: KEY_PROVIDER,
                  envelope: sealed.envelope,
                  name: sealed.name,
                  scope: provider.scope,
                  captureId: payload.capture_id,
                });
                row.openings.push({
                  name: sealed.name,
                  scope: provider.scope,
                  value_sha256: sha256Hex(Buffer.from(value, "utf8")),
                });
              } catch (error) {
                row.openings.push({ name: sealed.name ?? null, scope: provider.scope ?? null, error: error?.code ?? "error" });
              }
            }
          }
          row.openings.sort((a, b) => String(a.name ?? "").localeCompare(String(b.name ?? "")));
        }
        if (row.payload_ok && lane === "state") {
          row.barrier = payload.barrier ?? null;
          row.floors = (payload.floors ?? []).map((floor) => ({
            name: floor.name ?? null,
            cursor_kind: floor.cursor?.kind ?? null,
            cursor_value: floor.cursor?.value ?? null,
          }));
        }
      }
    }
    out[lane] = row;
  }
  return out;
}

async function verifyBlobs(objectsDir) {
  const totals = { total: 0, matched: 0, mismatched: 0 };
  let entries = [];
  try {
    entries = await fs.readdir(objectsDir, { withFileTypes: true });
  } catch (error) {
    if (error?.code === "ENOENT") return totals; // no objects dir = nothing stored
    throw error;
  }
  for (const shard of entries.sort((a, b) => (a.name < b.name ? -1 : a.name > b.name ? 1 : 0))) {
    if (!shard.isDirectory()) continue;
    for (const file of (await fs.readdir(path.join(objectsDir, shard.name))).sort()) {
      totals.total += 1;
      const bytes = await fs.readFile(path.join(objectsDir, shard.name, file));
      if (sha256Hex(bytes) === file) totals.matched += 1;
      else totals.mismatched += 1;
    }
  }
  return totals;
}

async function main() {
  const root = process.argv[2];
  if (!root) {
    console.error("usage: node gen/open-rust-store.mjs <store-root>");
    process.exit(2);
  }
  const paths = layout(root);

  let summary;
  try {
    // Sanity: the argument must be a readable directory, else there is no
    // honest summary to print.
    const stat = await fs.stat(root);
    if (!stat.isDirectory()) throw Object.assign(new Error("not a directory"), { code: "ENOTDIR" });

    const cfg = await readConfig(paths.storeFile);
    if (cfg.refused !== null) {
      summary = {
        opened: false,
        code: cfg.refused,
        config_integrity: null,
        config_integrity_verified: null,
        record_count: 0,
        records: [],
        blobs_verified: { total: 0, matched: 0, mismatched: 0 },
        verdict: "cannot-tell",
      };
    } else {
      const records = await readRecords(paths);
      const blobs = await verifyBlobs(paths.objectsDir);
      const damaged =
        !cfg.integrity_verified ||
        records.rows.some((row) => !row.integrity_verified) ||
        blobs.total !== blobs.matched;
      // Multi-lane observation: only meaningful for a single verified record
      // (the cross-open leg's shape); null otherwise.
      const lanes =
        records.count === 1 && records.rows[0].integrity_verified
          ? await inspectLanes(paths.objectsDir, records.rows[0].lanes)
          : null;
      summary = {
        opened: true,
        config_integrity: cfg.config.integrity ?? null,
        config_integrity_verified: cfg.integrity_verified,
        record_count: records.count,
        records: records.rows,
        lanes,
        blobs_verified: blobs,
        verdict: damaged ? "damaged" : "intact",
      };
    }
  } catch (error) {
    const info = errorInfo(error);
    console.error(`open-rust-store: cannot summarize ${root}: ${info.code}: ${info.message}`);
    process.exit(2);
  }

  console.log(JSON.stringify(summary));
}

await main();
