// checkpoint-history oracle: read a FIXTURE STORE (built by the Rust test
// with the JS byte law) through the FROZEN JS engine and print the answers
// as JSON. The Rust side computes the same answers through
// checkpoint-history and requires byte-for-byte agreement.
//
// Usage: node tests/oracle.mjs <spec.json>   (ENGINE_DIR must point at the
// frozen packages/checkpoint-engine/src)
//
// The spec: { store_root, ambiguity_root, torn_tail_root, torn_interior_root,
//             now, ids, fork_pairs, divergence_pairs, budgets, details }.

import { readFile } from "node:fs/promises";
import path from "node:path";

const ENGINE = process.env.ENGINE_DIR;
if (!ENGINE) throw new Error("ENGINE_DIR is required");

const { RecordStore } = await import(path.join(ENGINE, "records.mjs"));
const { HeadStore, divergence } = await import(path.join(ENGINE, "heads.mjs"));
const { CommandJournal } = await import(path.join(ENGINE, "journal.mjs"));
const { readGraph, findForkPoint } = await import(path.join(ENGINE, "graph.mjs"));
const { collectRoots, reachableObjects, totalBytes } = await import(path.join(ENGINE, "reachability.mjs"));
const { journalHorizonFor, offeredSeqs, JOURNAL_HORIZON_MS } = await import(path.join(ENGINE, "journal-horizon.mjs"));
const { LaneRegistry, readManifest } = await import(path.join(ENGINE, "lanes.mjs"));
const { BlobStore } = await import(path.join(ENGINE, "cas.mjs"));
const { layout } = await import(path.join(ENGINE, "store.mjs"));
const { filesLaneDefinition } = await import(path.join(ENGINE, "files-lane.mjs"));
const { envLaneDefinition } = await import(path.join(ENGINE, "env-lane.mjs"));
const { stateLaneDefinition } = await import(path.join(ENGINE, "state-lane.mjs"));

const spec = JSON.parse(await readFile(process.argv[2], "utf8"));
const now = spec.now;

function makeStoreParts(root) {
  const paths = layout(root);
  return {
    paths,
    records: new RecordStore({ recordsDir: paths.recordsDir, tmpDir: paths.tmpDir }),
    heads: new HeadStore({ headsDir: paths.headsDir, tmpDir: paths.tmpDir, currentFile: paths.currentFile }),
    journal: new CommandJournal({ storeRoot: root }),
    blobs: new BlobStore({ objectsDir: paths.objectsDir, tmpDir: paths.tmpDir, quarantineDir: paths.quarantineDir }),
  };
}

const registry = new LaneRegistry([filesLaneDefinition(), envLaneDefinition(), stateLaneDefinition()]);

const capture = async (fn) => {
  try {
    return { ok: await fn() };
  } catch (error) {
    return { refused: error?.code ?? `raw:${error?.name ?? "?"}` , detail: error?.detail ?? null };
  }
};

const out = {};

// --- main store: records ----------------------------------------------------
{
  const { records } = makeStoreParts(spec.store_root);
  out.list_ids = await records.listIds();
  out.mint_serial = {};
  out.resolve = {};
  for (const id of spec.ids) {
    out.mint_serial[id] = await records.mintSerial(id);
    out.resolve[id] = await capture(() => records.resolve(id));
    out.resolve[id.slice(0, 8)] = await capture(() => records.resolve(id.slice(0, 8)));
  }
}

// --- ambiguity store: hand-placed files sharing an 8-char prefix ------------
{
  const { records } = makeStoreParts(spec.ambiguity_root);
  out.ambiguity = {
    prefix: await capture(() => records.resolve("abcdef01")),
    longer_a: await capture(() => records.resolve("abcdef010")),
    serial_a: await records.mintSerial("abcdef01" + "0".repeat(56)),
    serial_b: await records.mintSerial("abcdef01" + "1".repeat(56)),
  };
}

// --- heads ------------------------------------------------------------------
{
  const { heads } = makeStoreParts(spec.store_root);
  out.heads_list = await heads.list();
  const current = await capture(() => heads.current());
  out.current = current.ok === undefined && !current.refused ? { undefined: true } : current;
}

// --- journal ----------------------------------------------------------------
{
  const { journal } = makeStoreParts(spec.store_root);
  out.journal = {
    entries: await journal.entries(),
    history: await journal.history({ limit: 10, now }),
    history_all: await journal.history({ limit: 10, all: true, now }),
    picker: await journal.picker({ limit: 10 }),
    undo_target: await journal.undoTarget(),
    redo_target: await journal.redoTarget(),
    consecutive_undo: await journal.isConsecutiveUndo(),
    intervening: await journal.interveningCommands(),
    offered: [...await offeredSeqs(journal)].sort((a, b) => a - b),
  };
}

// --- collation battery: the corpus, sorted with localeCompare --------------
out.collation = [...spec.collation_corpus].sort((a, b) => a.localeCompare(b));

// --- torn journals -----------------------------------------------------------
{
  const torn = new CommandJournal({ storeRoot: spec.torn_tail_root });
  out.torn_tail_entries = await torn.entries();
  const interior = new CommandJournal({ storeRoot: spec.torn_interior_root });
  out.torn_interior = await capture(() => interior.entries());
}

// --- divergence + fork points -------------------------------------------------
{
  const { records } = makeStoreParts(spec.store_root);
  out.divergence = [];
  for (const [a, b] of spec.divergence_pairs) {
    out.divergence.push(await divergence(records, a, b));
  }
  out.forks = [];
  for (const [a, b] of spec.fork_pairs) {
    out.forks.push(await findForkPoint({ records, a, b }));
  }
}

// --- readGraph: the strongest pin, byte-exact JSON.stringify -------------------
{
  const { records, heads } = makeStoreParts(spec.store_root);
  out.graphs = [];
  for (const detail of spec.details) {
    for (const budgetBytes of spec.budgets) {
      const graph = await readGraph({ store: { records, heads }, now, budgetBytes, detail });
      out.graphs.push({ detail, budgetBytes, json: JSON.stringify(graph) });
    }
  }
}

// --- roots + reachability, wired exactly as store.mjs wires them ----------------
{
  const parts = makeStoreParts(spec.store_root);
  const store = { records: parts.records, heads: parts.heads, journal: parts.journal, blobs: parts.blobs };
  const found = await collectRoots({
    store,
    journalHorizon: await journalHorizonFor(parts.journal, { now }),
    readIntent: async () => {
      try {
        return JSON.parse(await readFile(path.join(parts.paths.root, "restore", "restore-intent.json"), "utf8"));
      } catch (error) {
        if (error?.code === "ENOENT") return null;
        throw error;
      }
    },
  });
  out.roots = found.complete
    ? { ...found, journal: { ...found.journal, horizon_ms: JOURNAL_HORIZON_MS } }
    : found;
  if (found.complete) {
    const marked = await reachableObjects({
      store,
      registry,
      roots: found.roots,
      paths: parts.paths,
      readRecord: (id) => parts.records.readIfPresent(id),
      decodeLane: (record, laneName) => readManifest(parts.blobs, registry, record, laneName),
    });
    out.reachable = marked.complete
      ? {
          complete: true,
          records: marked.records,
          objects: [...marked.objects.values()].map((o) => ({ kind: o.kind, id: o.id, bytes: o.bytes, roots: [...o.roots] })),
          total_bytes: totalBytes(marked),
        }
      : marked;
  }
}

process.stdout.write(JSON.stringify(out));
