// checkpoint-conformance/gen/generate.mjs — the golden-store corpus generator.
//
// Mints the fixture stores under fixtures/<name>/ and the expected-answer files
// under expected/<name>.json, using the frozen JS engine at
// packages/checkpoint-engine as the ONLY minting authority, so a Rust port can
// be cross-checked byte-exactly against this corpus.
//
// DETERMINISM LAW. The corpus must regenerate to identical bytes on any
// machine. Everything the engine leaves to chance is pinned here, never in the
// engine source:
//
//   - ENTROPY: envelope sealing (salt+nonce), the store KDF salt, and every
//     staging filename come from crypto.randomBytes. Node's ESM facade over
//     node:crypto does NOT pick up a patch made through `import crypto from
//     "node:crypto"` (verified empirically on node v24: the default export is
//     not the live exports object). Patching through createRequire DOES — the
//     require()d object is the same mutable exports the engine's named imports
//     read. So the patch below runs through createRequire BEFORE the engine is
//     dynamically imported, and stays patched for the whole run.
//   - CLOCKS: openStore({now}), checkpoint({ts}) and every read verb that takes
//     a clock get pinned values from a per-fixture mutable clock.
//   - IDS/PATHS: projectId, rootId, producer, captureId and the files-lane
//     rootId are fixed strings; captured work roots are temp dirs so only
//     relative paths enter manifests.
//   - MODES: every work-root file is chmodded to a fixed mode before capture.
//     Fixture store files are mode-normalized (files 0o644, dirs 0o755) after
//     answer capture, so a foreign umask cannot leak into the checked-in tree.
//   - ANSWER PATHS: verb verdicts embed absolute paths (store root, prove
//     target). Those are normalized to $STORE/$WORK/$TMPDIR tokens before the
//     answer is canonicalized, so expected files are location-independent.
//
// Answer-value conventions in expected/<name>.json:
//   - a verb that succeeds carries its raw verdict object
//   - a verb that refuses/fails carries { "thrown": { code, message, detail? } }
//     — the refusal IS the engine's answer and the Rust side must match its code
//   - a verb deliberately not run carries { "skipped": "<reason>" }
//
// Usage:
//   node checkpoint-conformance/gen/generate.mjs              regenerate corpus
//   node checkpoint-conformance/gen/generate.mjs --out <dir>  generate into <dir>
//   node checkpoint-conformance/gen/generate.mjs --selfcheck  generate the whole
//       corpus twice into two temp dirs and byte-compare the trees
//
// Zero dependencies. Node builtins only. The engine is imported, never edited.

// ---- entropy pinning (must precede the engine import) ------------------------

import { createRequire } from "node:module";

const require = createRequire(import.meta.url);
const nodeCrypto = require("node:crypto");

// A counter-seeded sha256 byte stream stands in for randomBytes. The seed is
// reset per fixture, so a fixture's minted bytes depend on NOTHING outside the
// fixture: not run order, not the machine, not how many fixtures ran before it.
let prngSeed = "";
let prngCounter = 0;
let prngPool = Buffer.alloc(0);

nodeCrypto.randomBytes = (n) => {
  while (prngPool.length < n) {
    prngPool = Buffer.concat([
      prngPool,
      nodeCrypto.createHash("sha256").update("checkpoint-conformance/prng-v1").update(prngSeed).update(String(prngCounter++)).digest(),
    ]);
  }
  const out = prngPool.subarray(0, n);
  prngPool = prngPool.subarray(n);
  return out;
};

function resetPrng(seed) {
  prngSeed = seed;
  prngCounter = 0;
  prngPool = Buffer.alloc(0);
}

// ---- everything else ---------------------------------------------------------

import fs from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

// The frozen JS engine no longer lives in this repository (packages/ was
// retired); name a checkout of it explicitly.
if (!process.env.CHECKPOINT_JS_ORACLE) {
  console.error("set CHECKPOINT_JS_ORACLE to a checkout of the frozen JS engine (packages/checkpoint-engine is no longer in this repository)");
  process.exit(1);
}
const ENGINE_URL = new URL("src/index.mjs", `file://${process.env.CHECKPOINT_JS_ORACLE.replace(/\/?$/, "/")}`);
const engine = await import(ENGINE_URL.href);

const {
  LaneRegistry,
  openStore,
  canonicalize,
  canonicalBytes,
  hashCanonical,
  omit,
  sha256Hex,
  durableWrite,
  BlobStore,
  RecordStore,
  writeManifest,
  layout,
  SCHEMA_VERSION,
  STORE_SCHEMA_VERSION,
  DEFAULT_SCRYPT,
  captureFiles,
  captureEnv,
  captureFloorCursors,
  openValue,
  processEnvProvider,
  staticProvider,
  staticKeyProvider,
  envLaneDefinition,
  filesLaneDefinition,
  stateLaneDefinition,
  verifyStore,
  proveCheckpoint,
  diffCheckpoints,
  findForkPoint,
  classifyJournalEntry,
  offeredSeqs,
  HISTORY_HIDE_WINDOW_MS,
  JOURNAL_HORIZON_MS,
  DIFF_DETAIL_FILES,
  DIFF_DETAIL_HUNKS,
} = engine;

// ---- pinned constants --------------------------------------------------------

const ENGINE_COMMIT = "66f99a0caf12c893c25f5445eecf63865702c79d";
const ENGINE_TREE = "9005218a7c0f6a4964bfa07389c97477eaab1f42";

const EPOCH_MS = Date.parse("2026-01-05T00:00:00.000Z");
const PROJECT_ID = "conformance/project";
const ROOT_ID = "conformance/root";
const PRODUCER = { app: "checkpoint-conformance", version: "1.0.0" };
const KEY_ID = "conformance-key";
const KEY_VERSION = 1;
const KEY_BYTES = Buffer.alloc(32, 3);
const KEY_PROVIDER = staticKeyProvider({ [KEY_ID]: { [KEY_VERSION]: KEY_BYTES } });

const DEFAULT_ANSWER_NOW = "2026-02-01T00:00:00.000Z";
const DAY_MS = 24 * 60 * 60 * 1000;

// ---- writer-basics pins (the JS side of the writer journey) ----------

// The pinned KDF salt for the writer-basics store.json (see the fixture spec's
// constants note). "writer-basics-16" is exactly 16 UTF-8 bytes.
const KDF_SALT_B64 = Buffer.from("writer-basics-16", "utf8").toString("base64");
const FILES_ROOT_ID = "conformance-files-root/writer-basics";
// The seeded content blobs, in localeCompare-sorted path order. The Rust
// answer arm mirrors these EXACT bytes (see checkpoint-conformance/src/
// answers.rs §writer journey) — changing either side without the other is a
// corpus defect, and the hash gate + certify gate both go red.
const WRITER_SEEDS = [
  { path: "bin/run.sh", text: "#!/bin/sh\necho writer-basics\n", mode: 0o755 },
  { path: "hello.txt", text: "hello, writer journey\n", mode: 0o644 },
];

// The writer-lanes pins (the JS side of the multi-lane writer journey).
// "writer-lanes-16x" is exactly 16 UTF-8 bytes; the salt is PINNED here per
// the determinism law, never drawn from the PRNG, so store.json replicates
// byte-exactly regardless of draw order.
const KDF_SALT_LANES_B64 = Buffer.from("writer-lanes-16x", "utf8").toString("base64");
const FILES_ROOT_ID_LANES = "conformance-files-root/writer-lanes";
const ENV_CAPTURE_ID_LANES = "conformance-capture-writer-lanes-1";
const WRITER_LANES_SEEDS = [
  { path: "etc/app.conf", text: "mode fact: 0o600\n", mode: 0o600 },
  { path: "notes.txt", text: "writer-lanes notes\n", mode: 0o644 },
  { path: "run.sh", text: "#!/bin/sh\necho writer-lanes\n", mode: 0o755 },
];

function standardRegistry() {
  return new LaneRegistry([envLaneDefinition(), filesLaneDefinition(), stateLaneDefinition()]);
}

// A lane this build of the corpus pretends came from a newer engine.
function futureLaneDefinition() {
  return {
    name: "future",
    codecVersion: 1,
    capabilities: { restorable: true },
    codec: { encode: (p) => p, decode: (p) => p, blobRefs: () => [] },
  };
}

// ---- small deterministic machinery -------------------------------------------

function makeClock(startMs = EPOCH_MS) {
  const state = { t: startMs };
  return {
    get t() {
      return state.t;
    },
    set t(ms) {
      state.t = ms;
    },
    now: () => new Date(state.t),
    advance: (ms) => {
      state.t += ms;
    },
    set: (ms) => {
      state.t = ms;
    },
  };
}

// captureFloorCursors wants an ISO-STRING clock; this one steps forward a fixed
// stride on every call so started/read/ended timestamps form a real window.
function steppingIso(clock, stepMs = 1000) {
  return () => {
    const out = new Date(clock.t).toISOString();
    clock.t += stepMs;
    return out;
  };
}

function errorInfo(error) {
  const info = { code: error?.code ?? error?.name ?? "error", message: String(error?.message ?? error) };
  if (error?.detail !== undefined) info.detail = error.detail;
  return info;
}

// A refused verb is data, not a generator failure: the Rust port must reproduce
// the refusal, so the corpus records it.
async function attempt(fn) {
  try {
    return await fn();
  } catch (error) {
    return { thrown: errorInfo(error) };
  }
}

function serializeMarked(marked) {
  if (!marked?.complete) return marked;
  return {
    complete: true,
    records: marked.records,
    roots: marked.roots,
    objects: [...marked.objects.entries()]
      .sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0))
      .map(([key, object]) => ({ key, kind: object.kind, id: object.id, bytes: object.bytes, roots: [...object.roots].sort() })),
  };
}

// Absolute paths in verdicts are machine facts, not corpus facts. Every known
// root is replaced by a fixed token, longest path first so a prefix never eats
// a longer registered path.
function makeNormalizer() {
  const pairs = [];
  return {
    add(absPath, token) {
      pairs.push([absPath, token]);
      pairs.sort((a, b) => b[0].length - a[0].length);
    },
    apply(value) {
      let text = JSON.stringify(value);
      for (const [absPath, token] of pairs) text = text.split(absPath).join(token);
      return JSON.parse(text);
    },
  };
}

async function treeMap(root) {
  const map = new Map();
  const walk = async (dir, rel) => {
    const entries = await fs.readdir(dir, { withFileTypes: true });
    entries.sort((a, b) => (a.name < b.name ? -1 : a.name > b.name ? 1 : 0));
    for (const entry of entries) {
      const childRel = rel ? `${rel}/${entry.name}` : entry.name;
      const full = path.join(dir, entry.name);
      if (entry.isDirectory()) {
        map.set(`${childRel}/`, null);
        await walk(full, childRel);
      } else {
        map.set(childRel, sha256Hex(await fs.readFile(full)));
      }
    }
  };
  await walk(root, "");
  return map;
}

async function treeDigest(root) {
  const map = await treeMap(root);
  const rows = [...map.entries()].map(([rel, hash]) => (hash === null ? rel : `${rel} ${hash}`));
  return sha256Hex(Buffer.from(rows.join("\n"), "utf8"));
}

// Store file modes are a umask leak, not a fact the corpus pins by content.
// Normalize them so a checkout made under a different umask still diffs clean.
async function normalizeModes(root) {
  const walk = async (dir) => {
    for (const entry of await fs.readdir(dir, { withFileTypes: true })) {
      const full = path.join(dir, entry.name);
      if (entry.isDirectory()) {
        await fs.chmod(full, 0o755);
        await walk(full);
      } else {
        await fs.chmod(full, 0o644);
      }
    }
  };
  await fs.chmod(root, 0o755);
  await walk(root);
}

// ---- store and work-tree helpers ---------------------------------------------

async function openMint(fixtureRoot, clock, registry = standardRegistry()) {
  return openStore({
    root: fixtureRoot,
    projectId: PROJECT_ID,
    rootId: ROOT_ID,
    producer: PRODUCER,
    registry,
    keyProvider: KEY_PROVIDER,
    now: clock.now,
  });
}

async function openAnswer(fixtureRoot, answerNowMs, registry = standardRegistry()) {
  return openStore({
    root: fixtureRoot,
    projectId: PROJECT_ID,
    rootId: ROOT_ID,
    producer: PRODUCER,
    registry,
    keyProvider: KEY_PROVIDER,
    now: () => new Date(answerNowMs),
  });
}

// The captured tree lives in a temp dir; only relative paths and pinned modes
// enter the manifest.
async function writeWorkTree(workDir, name, files) {
  const root = path.join(workDir, name);
  await fs.rm(root, { recursive: true, force: true });
  await fs.mkdir(root, { recursive: true });
  for (const file of files) {
    const full = path.join(root, ...file.path.split("/"));
    await fs.mkdir(path.dirname(full), { recursive: true });
    if (file.link !== undefined) {
      // A symlink entry: created as a link, never followed, target verbatim.
      await fs.rm(full, { force: true });
      await fs.symlink(file.link, full);
      continue;
    }
    await fs.writeFile(full, file.text);
    await fs.chmod(full, file.mode ?? 0o644);
  }
  return root;
}

async function mintFilesCheckpoint(store, clock, workRoot, filesRootId, { scope = null } = {}) {
  const payload = await captureFiles({
    root: workRoot,
    blobs: store.blobs,
    storeRoot: store.root,
    rootId: filesRootId,
    scope,
    now: clock.now,
  });
  return store.checkpoint({ lanes: { files: payload }, ts: clock.now() });
}

// ---- the answer battery --------------------------------------------------------

/** The id of the one record no parent points from — the root of every line. */
async function rootRecordId(store) {
  for (const id of await store.records.listIds()) {
    const record = await store.records.read(id);
    if ((record.parents ?? []).length === 0) return id;
  }
  throw new Error("no parentless record in this store");
}

async function standardAnswers(store, answerNowMs) {
  const answers = {};
  answers.records = await attempt(async () => {
    const rows = [];
    for (const id of await store.records.listIds()) {
      try {
        rows.push(await store.records.read(id));
      } catch (error) {
        // A torn record is the point of some fixtures; its refusal is the row.
        rows.push({ id, error: errorInfo(error) });
      }
    }
    return rows;
  });
  answers.heads = await attempt(async () => ({ list: await store.heads.list(), current: await store.heads.current() }));
  answers.reachability = await attempt(async () => {
    const roots = await store.roots({ now: answerNowMs });
    const reachable = roots.complete ? serializeMarked(await store.reachable(roots.roots)) : { skipped: "root set incomplete" };
    return { roots, reachable };
  });
  answers.verify = await attempt(() =>
    verifyStore({ store, registry: store.registry, keyProvider: KEY_PROVIDER, readData: true, now: () => answerNowMs }),
  );
  answers.log = await attempt(() => store.log(null, { now: answerNowMs }));
  answers.graph = await attempt(() => store.graph({ now: answerNowMs }));
  answers.list_heads = await attempt(() => store.listHeads({ against: "main" }));
  answers.show = await attempt(() => store.show(null));
  return answers;
}

async function proveAnswer(store, ctx, norm, label, answerNowMs, ref = null) {
  const into = path.join(ctx.workDir, `prove-${label}`);
  await fs.rm(into, { recursive: true, force: true });
  return attempt(() => proveCheckpoint({ store, ref, into, now: () => answerNowMs }));
}

// The damaged-store `prove` answer (a certificate carries zero blocked requirements, so a
// generator-skip may not hide a real answer). The JS prove verb DOES answer these stores: a refusal record IS
// the answer. Capturing it against the committed fixture is still forbidden —
// prove reads through the real CAS, which QUARANTINES a corrupt blob (a
// write) — so the capture runs against a throwaway copy, but with
// proveAnswer's own `into` path. After $WORK normalization the captured
// answer is byte-identical to what a direct run against the fixture would
// have answered. This is oracle capture of an answer the old generator
// skipped, not fixture editing: no committed fixture byte moves.
async function proveDamagedAnswer(ctx, name, answerNowMs) {
  const scratch = path.join(ctx.workDir, `prove-copy-${name}`);
  await fs.rm(scratch, { recursive: true, force: true });
  const copyRoot = path.join(scratch, "store");
  await fs.cp(path.join(ctx.fixturesDir, name), copyRoot, { recursive: true });
  const store = await openAnswer(copyRoot, answerNowMs);
  const into = path.join(ctx.workDir, `prove-${name}`);
  await fs.rm(into, { recursive: true, force: true });
  const result = await attempt(() => proveCheckpoint({ store, ref: null, into, now: () => answerNowMs }));
  await fs.rm(scratch, { recursive: true, force: true });
  await fs.rm(into, { recursive: true, force: true });
  return result;
}

// prove reads through the real CAS, which QUARANTINES a corrupt blob — a write.
// On a damaged store it therefore runs against a throwaway copy under .work,
// never against the fixture.
async function proveOnCopy(ctx, norm, name, answerNowMs, registry = standardRegistry()) {
  const scratch = path.join(ctx.workDir, `prove-copy-${name}`);
  await fs.rm(scratch, { recursive: true, force: true });
  const copyRoot = path.join(scratch, "store");
  await fs.cp(path.join(ctx.fixturesDir, name), copyRoot, { recursive: true });
  const store = await openAnswer(copyRoot, answerNowMs, registry);
  const result = await attempt(() => proveCheckpoint({ store, ref: null, into: path.join(scratch, "into"), now: () => answerNowMs }));
  await fs.rm(scratch, { recursive: true, force: true });
  return {
    note: "run against a throwaway fs.cp copy of the fixture under .work (deleted afterwards): prove reads through the CAS, which quarantines a corrupt blob, so it must never run against the fixture itself",
    result,
  };
}

// ---- corrupt-fixture donor ------------------------------------------------------

// One good little store, copied and then damaged exactly once per corrupt
// fixture. Two checkpoints, three content blobs: shared.txt is referenced by
// both records, old.txt only by the first, new.txt only by the second.
async function mintDonor(donorRoot, workDir) {
  const clock = makeClock();
  const store = await openMint(donorRoot, clock);
  const root = await writeWorkTree(workDir, "donor", [
    { path: "shared.txt", text: "shared contents\n" },
    { path: "old.txt", text: "present only in the first checkpoint\n" },
  ]);
  await mintFilesCheckpoint(store, clock, root, "conformance-files-root/donor");
  clock.advance(DAY_MS);
  await fs.rm(path.join(root, "old.txt"));
  await fs.writeFile(path.join(root, "new.txt"), "added in the second checkpoint\n");
  await fs.chmod(path.join(root, "new.txt"), 0o644);
  const second = await mintFilesCheckpoint(store, clock, root, "conformance-files-root/donor");
  return { tipId: second.record.id };
}

// The content blob of new.txt in the donor's tip checkpoint.
async function donorBlobPath(storeRoot, tipId) {
  const answer = await openAnswer(storeRoot, Date.parse(DEFAULT_ANSWER_NOW));
  const record = await answer.records.read(tipId);
  const payload = await answer.readLane(tipId, "files");
  const entry = payload.entries.find((row) => row.path === "new.txt");
  return answer.blobs.pathFor(entry.hash);
}

async function mintCorruptFixture(ctx, name, corrupt) {
  const donorRoot = path.join(ctx.workDir, `donor-${name}`);
  const { tipId } = await mintDonor(donorRoot, ctx.workDir);
  const fixtureRoot = path.join(ctx.fixturesDir, name);
  await fs.cp(donorRoot, fixtureRoot, { recursive: true });
  await fs.rm(donorRoot, { recursive: true, force: true });
  await corrupt(fixtureRoot, tipId);
}

async function corruptFixtureAnswers(ctx, name, answerNowMs) {
  const fixtureRoot = path.join(ctx.fixturesDir, name);
  const store = await openAnswer(fixtureRoot, answerNowMs);
  const answers = await standardAnswers(store, answerNowMs);
  answers.prove = await proveDamagedAnswer(ctx, name, answerNowMs);
  answers.prove_on_copy = await proveOnCopy(ctx, null, name, answerNowMs);
  return answers;
}

// ---- the fixtures ---------------------------------------------------------------

const FIXTURES = [
  {
    name: "empty-store",
    answerNow: DEFAULT_ANSWER_NOW,
    notes: "An initialized store with zero checkpoints: layout dirs, store.json, no records/heads/journal. Pins the empty-store answers — every record/head list is empty, verify is intact, and log/prove refuse with store/empty.",
    async mint({ fixtureRoot }) {
      await openMint(fixtureRoot, makeClock());
    },
    async answer(ctx, name, answerNowMs) {
      const store = await openAnswer(path.join(ctx.fixturesDir, name), answerNowMs);
      const answers = await standardAnswers(store, answerNowMs);
      answers.prove = await proveAnswer(store, ctx, null, name, answerNowMs);
      return answers;
    },
  },

  {
    name: "single-files",
    answerNow: DEFAULT_ANSWER_NOW,
    constants: { files_root_id: "conformance-files-root/single-files" },
    notes: "One checkpoint, one FILES lane, three small text files — bin/run.sh carries mode 0o755, the rest 0o644. The minimal non-empty store; prove earns `proved`.",
    async mint({ fixtureRoot, ctx }) {
      const clock = makeClock();
      const store = await openMint(fixtureRoot, clock);
      const root = await writeWorkTree(ctx.workDir, "single-files", [
        { path: "a.txt", text: "alpha\n" },
        { path: "b.txt", text: "bravo\nsecond line\n" },
        { path: "bin/run.sh", text: "#!/bin/sh\necho conformance\n", mode: 0o755 },
      ]);
      await mintFilesCheckpoint(store, clock, root, "conformance-files-root/single-files");
    },
    async answer(ctx, name, answerNowMs) {
      const store = await openAnswer(path.join(ctx.fixturesDir, name), answerNowMs);
      const answers = await standardAnswers(store, answerNowMs);
      answers.prove = await proveAnswer(store, ctx, null, name, answerNowMs);
      return answers;
    },
  },

  {
    name: "link-modes",
    answerNow: DEFAULT_ANSWER_NOW,
    constants: { files_root_id: "conformance-files-root/link-modes" },
    notes:
      "Audit correction 4 corpus leg: one checkpoint whose FILES lane carries every entry shape the lane records — plain files at three OBSERVED POSIX modes (readme.txt 0o644, bin/run.sh 0o755 executable, etc/secret.conf 0o600 private) and four symlinks captured AS LINKS, never followed (§2a law 3): `latest` -> `bin/run.sh` (a file), `conf` -> `etc` (a directory), `broken` -> `no/such/target` (dangling: capture records it, restore recreates it, prove reads it back matched), `escape` -> `../outside` (a target that LEAVES the root: writing the link never writes THROUGH it, so restore recreates it and prove matches it by target string). prove earns `proved` with 3 files + 4 links all matched; verify counts only the 4 content objects, a link having no content object. PLATFORM: captured on Linux; modes are observable POSIX-only — on win32 MODE_OBSERVABLE=false and prove's mode rows answer `unenforceable` instead of `matched`. That is a documented platform split, not corpus drift; the committed corpus is the Linux capture.",
    async mint({ fixtureRoot, ctx }) {
      const clock = makeClock();
      const store = await openMint(fixtureRoot, clock);
      const root = await writeWorkTree(ctx.workDir, "link-modes", [
        { path: "readme.txt", text: "read me\n" },
        { path: "bin/run.sh", text: "#!/bin/sh\necho link-modes\n", mode: 0o755 },
        { path: "etc/secret.conf", text: "token=conformance\n", mode: 0o600 },
        { path: "latest", link: "bin/run.sh" },
        { path: "conf", link: "etc" },
        { path: "broken", link: "no/such/target" },
        { path: "escape", link: "../outside" },
      ]);
      await mintFilesCheckpoint(store, clock, root, "conformance-files-root/link-modes");
    },
    async answer(ctx, name, answerNowMs) {
      const store = await openAnswer(path.join(ctx.fixturesDir, name), answerNowMs);
      const answers = await standardAnswers(store, answerNowMs);
      answers.prove = await proveAnswer(store, ctx, null, name, answerNowMs);
      return answers;
    },
  },

  {
    name: "branched-graph",
    answerNow: DEFAULT_ANSWER_NOW,
    constants: { files_root_id: "conformance-files-root/branched-graph" },
    notes:
      "main holds three chained checkpoints (the third is minted with promote: true, so main is a promoted-pin root). `experiment` forks main's MIDDLE checkpoint and gains one divergent checkpoint; `archive-c1` forks the FIRST. current-head.json stays on main: neither fork nor a checkpoint on another head moves it — only load/setCurrent do.",
    async mint({ fixtureRoot, ctx }) {
      const clock = makeClock();
      const store = await openMint(fixtureRoot, clock);
      const root = await writeWorkTree(ctx.workDir, "branched-graph", [{ path: "one.txt", text: "generation 1\n" }]);
      const c1 = await mintFilesCheckpoint(store, clock, root, "conformance-files-root/branched-graph");
      clock.advance(DAY_MS);
      await fs.writeFile(path.join(root, "one.txt"), "generation 2\n");
      await fs.chmod(path.join(root, "one.txt"), 0o644);
      const c2 = await mintFilesCheckpoint(store, clock, root, "conformance-files-root/branched-graph");
      clock.advance(DAY_MS);
      await fs.writeFile(path.join(root, "one.txt"), "generation 3\n");
      await fs.chmod(path.join(root, "one.txt"), 0o644);
      await store.checkpoint({
        lanes: { files: await captureFiles({ root, blobs: store.blobs, storeRoot: store.root, rootId: "conformance-files-root/branched-graph", now: clock.now }) },
        ts: clock.now(),
        promote: true,
      });
      clock.advance(DAY_MS);
      await store.fork(c2.record.id, "experiment", { confirm: true });
      clock.advance(DAY_MS);
      await fs.writeFile(path.join(root, "one.txt"), "experiment branch\n");
      await fs.writeFile(path.join(root, "exp-only.txt"), "only on the experiment line\n");
      await fs.chmod(path.join(root, "exp-only.txt"), 0o644);
      const payload = await captureFiles({ root, blobs: store.blobs, storeRoot: store.root, rootId: "conformance-files-root/branched-graph", now: clock.now });
      await store.checkpoint({ lanes: { files: payload }, head: "experiment", ts: clock.now() });
      clock.advance(DAY_MS);
      await store.fork(c1.record.id, "archive-c1", { confirm: true });
    },
    async answer(ctx, name, answerNowMs) {
      const store = await openAnswer(path.join(ctx.fixturesDir, name), answerNowMs);
      const answers = await standardAnswers(store, answerNowMs);
      answers.log_experiment = await attempt(() => store.log("experiment", { now: answerNowMs }));
      answers.prove = await proveAnswer(store, ctx, null, name, answerNowMs);
      return answers;
    },
  },

  {
    name: "full-lanes",
    answerNow: DEFAULT_ANSWER_NOW,
    constants: {
      files_root_id: "conformance-files-root/full-lanes",
      env_capture_id: "conformance-capture-full-lanes-1",
      state_floors: ["/floors/alpha.log", "/floors/beta.log"],
    },
    notes:
      "FILES + sealed ENV + report-only STATE in checkpoint 1; checkpoint 2 captures FILES only, so its record DROPS env and state (carry-forward is for lanes the minting registry does not know). ENV uses two fixed providers and the fixed conformance key; STATE uses fixed fake floor paths with an injected readCursor and a stepping ISO clock, so its barrier is an honest `assemblage` with a real window. verify is captured WITH the key (sealed entries open intact) and WITHOUT it (sealed entries cannot-tell).",
    async mint({ fixtureRoot, ctx }) {
      const clock = makeClock();
      const store = await openMint(fixtureRoot, clock);
      const root = await writeWorkTree(ctx.workDir, "full-lanes", [
        { path: "config.toml", text: "[conformance]\nenabled = true\n" },
        { path: "notes.md", text: "# full lanes\n" },
      ]);
      const files1 = await captureFiles({ root, blobs: store.blobs, storeRoot: store.root, rootId: "conformance-files-root/full-lanes", now: clock.now });
      const env1 = await captureEnv({
        providers: [
          processEnvProvider({ env: { CONFORMANCE_APP_HOME: "/opt/conformance", CONFORMANCE_TOKEN: "s3cr3t-token-value" } }),
          staticProvider({ name: "shell-adapter", scope: "shell", entries: { CONFORMANCE_SHELL_FLAG: "on" }, canWrite: true }),
        ],
        keyProvider: KEY_PROVIDER,
        keyId: KEY_ID,
        keyVersion: KEY_VERSION,
        captureId: "conformance-capture-full-lanes-1",
        now: clock.now,
      });
      const state1 = await captureFloorCursors({
        floors: [
          { name: "alpha", path: "/floors/alpha.log" },
          { name: "beta", path: "/floors/beta.log" },
        ],
        storeRoot: store.root,
        readCursor: async (floor) => ({ kind: "byte-offset", value: floor.name === "alpha" ? 4096 : 8192 }),
        now: steppingIso(clock),
      });
      await store.checkpoint({ lanes: { files: files1, env: env1, state: state1 }, ts: clock.now() });
      clock.advance(DAY_MS);
      await fs.writeFile(path.join(root, "notes.md"), "# full lanes\n\nrevision two\n");
      await fs.chmod(path.join(root, "notes.md"), 0o644);
      const files2 = await captureFiles({ root, blobs: store.blobs, storeRoot: store.root, rootId: "conformance-files-root/full-lanes", now: clock.now });
      await store.checkpoint({ lanes: { files: files2 }, ts: clock.now() });
    },
    async answer(ctx, name, answerNowMs) {
      const store = await openAnswer(path.join(ctx.fixturesDir, name), answerNowMs);
      const answers = await standardAnswers(store, answerNowMs);
      answers.verify_without_key = await attempt(() =>
        verifyStore({ store, registry: store.registry, keyProvider: null, readData: true, now: () => answerNowMs }),
      );
      // The FIRST checkpoint is the one no parent points from: the parentless
      // record. Derived from the store, so recapture needs no mint-time state.
      answers.show_first = await attempt(async () => store.show(await rootRecordId(store)));
      answers.prove = await proveAnswer(store, ctx, null, name, answerNowMs);
      return answers;
    },
  },

  {
    name: "scoped-save",
    answerNow: DEFAULT_ANSWER_NOW,
    constants: { files_root_id: "conformance-files-root/scoped-save", scope: ["a.txt", "dir/b.txt"] },
    notes: "The work root holds THREE files; the capture scope names TWO. The manifest records scope.selectors, and extra/c.txt appears nowhere — absence-because-out-of-scope, the third fact §2a law 1 keeps distinct.",
    async mint({ fixtureRoot, ctx }) {
      const clock = makeClock();
      const store = await openMint(fixtureRoot, clock);
      const root = await writeWorkTree(ctx.workDir, "scoped-save", [
        { path: "a.txt", text: "in scope\n" },
        { path: "dir/b.txt", text: "also in scope\n" },
        { path: "extra/c.txt", text: "never captured\n" },
      ]);
      await mintFilesCheckpoint(store, clock, root, "conformance-files-root/scoped-save", { scope: ["a.txt", "dir/b.txt"] });
    },
    async answer(ctx, name, answerNowMs) {
      const store = await openAnswer(path.join(ctx.fixturesDir, name), answerNowMs);
      const answers = await standardAnswers(store, answerNowMs);
      answers.prove = await proveAnswer(store, ctx, null, name, answerNowMs);
      return answers;
    },
  },

  {
    name: "diff-and-fork",
    answerNow: DEFAULT_ANSWER_NOW,
    constants: { files_root_id: "conformance-files-root/diff-and-fork" },
    notes:
      "Two checkpoints on main with one file changed, one removed, one added, one untouched; `side` forks the FIRST and makes its own edit. Expected answers pin diffCheckpoints at both detail levels, the since-fork three-way form, and findForkPoint for a parted pair (main vs side) and an ancestor pair (c1 vs c2).",
    async mint({ fixtureRoot, ctx }) {
      const clock = makeClock();
      const store = await openMint(fixtureRoot, clock);
      const root = await writeWorkTree(ctx.workDir, "diff-and-fork", [
        { path: "keep.txt", text: "never changes\n" },
        { path: "change.txt", text: "line one\nline two\nline three\n" },
        { path: "remove.txt", text: "gone in the second checkpoint\n" },
      ]);
      const c1 = await mintFilesCheckpoint(store, clock, root, "conformance-files-root/diff-and-fork");
      clock.advance(DAY_MS);
      await fs.writeFile(path.join(root, "change.txt"), "line one\nline TWO\nline three\nline four\n");
      await fs.chmod(path.join(root, "change.txt"), 0o644);
      await fs.rm(path.join(root, "remove.txt"));
      await fs.writeFile(path.join(root, "added.txt"), "new in the second checkpoint\n");
      await fs.chmod(path.join(root, "added.txt"), 0o644);
      await mintFilesCheckpoint(store, clock, root, "conformance-files-root/diff-and-fork");
      clock.advance(DAY_MS);
      await store.fork(c1.record.id, "side", { confirm: true });
      clock.advance(DAY_MS);
      await fs.rm(path.join(root, "added.txt"));
      await fs.writeFile(path.join(root, "remove.txt"), "gone in the second checkpoint\n");
      await fs.chmod(path.join(root, "remove.txt"), 0o644);
      await fs.writeFile(path.join(root, "change.txt"), "line one\nline two\nline three\nside line\n");
      await fs.chmod(path.join(root, "change.txt"), 0o644);
      const payload = await captureFiles({ root, blobs: store.blobs, storeRoot: store.root, rootId: "conformance-files-root/diff-and-fork", now: clock.now });
      await store.checkpoint({ lanes: { files: payload }, head: "side", ts: clock.now() });
    },
    async answer(ctx, name, answerNowMs) {
      const store = await openAnswer(path.join(ctx.fixturesDir, name), answerNowMs);
      const answers = await standardAnswers(store, answerNowMs);
      // References derived from the committed store, never from mint-time state:
      // c2 is main's tip, side's tip is the side head, c1 is c2's only parent.
      const heads = await store.heads.list();
      const c2Id = heads.find((head) => head.name === "main").checkpoint_id;
      const sideTipId = heads.find((head) => head.name === "side").checkpoint_id;
      const c1Id = (await store.records.read(c2Id)).parents[0];
      answers.diff_c1_to_c2_files = await attempt(() => diffCheckpoints({ store, from: c1Id, to: c2Id, detail: DIFF_DETAIL_FILES }));
      answers.diff_c1_to_c2_hunks = await attempt(() => diffCheckpoints({ store, from: c1Id, to: c2Id, detail: DIFF_DETAIL_HUNKS }));
      answers.diff_since_fork = await attempt(() => diffCheckpoints({ store, from: "side", to: "main", sinceFork: true, detail: DIFF_DETAIL_FILES }));
      answers.fork_point_main_vs_side = await attempt(() => findForkPoint({ records: store.records, a: c2Id, b: sideTipId }));
      answers.fork_point_c1_vs_c2 = await attempt(() => findForkPoint({ records: store.records, a: c1Id, b: c2Id }));
      answers.prove = await proveAnswer(store, ctx, null, name, answerNowMs);
      return answers;
    },
  },

  {
    name: "writer-basics",
    answerNow: DEFAULT_ANSWER_NOW,
    constants: {
      files_root_id: "conformance-files-root/writer-basics",
      // The one entropy this mint PINS instead of drawing from the PRNG: the
      // fresh-config KDF salt. Everything else the engine leaves to chance is
      // pinned by the corpus machinery; the salt is pinned here because the
      // Rust answer arm drives checkpoint-store::init_store, which mints its
      // own salt, so the corpus treats the salt like any other identity
      // constant and the Rust arm substitutes it before comparing stamps.
      // "writer-basics-16" is exactly 16 UTF-8 bytes; b64 is the JS encoding.
      kdf_salt_b64: KDF_SALT_B64,
    },
    notes:
      "Gate 2 writer journey, minted WITHOUT head movement or journal (save ordering law: Gate 2 ends at record publication) using ONLY the frozen engine's low-level exports — BlobStore.putBytes for two seeded content blobs, writeManifest for a hand-built files-lane payload, RecordStore.mint for one record over empty parents. store.json is replicated byte-exactly as openStore bootstrap's writeConfig writes it (omit/hashCanonical/canonicalBytes/durableWrite + DEFAULT_SCRYPT + registry.snapshot(); writeConfig itself is module-private), with the KDF salt pinned via constants.kdf_salt_b64 — cited per the determinism law: pinned HERE, never in the engine. Expected answers are computed BY THE ENGINE at mint time and recomputed at recapture from the committed bytes alone: config integrity, blob hashes (re-hashed through the CAS read path), manifest hash, record id/serial/integrity.",
    async mint({ fixtureRoot }) {
      const clock = makeClock();
      const registry = standardRegistry();
      const paths = layout(fixtureRoot);
      for (const dir of [paths.objectsDir, paths.recordsDir, paths.headsDir, paths.tmpDir]) {
        await fs.mkdir(dir, { recursive: true });
      }

      // init-equivalent: the exact fresh-config writeConfig performs
      // (store.mjs:60-75 + bootstrap draft store.mjs:1482-1488). writeConfig is
      // not exported, so the shape is replicated with exported engine helpers:
      // omit/hashCanonical/canonicalBytes (canonical.mjs), durableWrite
      // (durable.mjs), DEFAULT_SCRYPT (envelope.mjs), STORE_SCHEMA_VERSION /
      // SCHEMA_VERSION / layout (store.mjs+records.mjs), registry.snapshot().
      let config = {
        schema_version: STORE_SCHEMA_VERSION,
        record_schema_version: SCHEMA_VERSION,
        project_id: PROJECT_ID,
        root_id: ROOT_ID,
        created_at: clock.now().toISOString(),
        settings: { env_key_kdf: { algorithm: "scrypt", salt: KDF_SALT_B64, ...DEFAULT_SCRYPT } },
        lanes: registry.snapshot(),
      };
      const stamped = omit(config, ["integrity"]);
      stamped.integrity = hashCanonical(stamped);
      await durableWrite(paths.storeFile, canonicalBytes(stamped), { tmpDir: paths.tmpDir });

      // Seeded content blobs through the low-level CAS only.
      const blobs = new BlobStore({ objectsDir: paths.objectsDir, tmpDir: paths.tmpDir, quarantineDir: paths.quarantineDir });
      const seeds = WRITER_SEEDS.map((seed) => ({ ...seed, bytes: Buffer.from(seed.text, "utf8") }));
      const entries = [];
      for (const seed of seeds) {
        const stored = await blobs.putBytes(seed.bytes);
        entries.push({ path: seed.path, kind: "file", size: seed.bytes.length, hash: stored.hash, mode: seed.mode });
      }

      // A files-lane payload built by hand from the seeded entries (the same
      // shape captureFiles mints: whole-root capture, empty ignore set).
      const payload = {
        root_id: FILES_ROOT_ID,
        captured_at: clock.now().toISOString(),
        ignore: { source: null, patterns: [] },
        entries,
        skipped: [],
      };
      const { entry } = await writeManifest(blobs, registry, "files", payload);

      // One record over empty parents — the save prefix's end state: manifests
      // published, record written, NO head move, NO journal append.
      const records = new RecordStore({ recordsDir: paths.recordsDir, tmpDir: paths.tmpDir });
      await records.mint({
        projectId: PROJECT_ID,
        rootId: ROOT_ID,
        producer: PRODUCER,
        ts: clock.now().toISOString(),
        parents: [],
        lanes: { files: entry },
      });
    },
    async answer(ctx, name, answerNowMs) {
      const store = await openAnswer(path.join(ctx.fixturesDir, name), answerNowMs);

      // Every key below is recomputed from the committed bytes alone (never
      // from mint-time state), so recapture byte-matches generation.
      const ids = await store.records.listIds();
      if (ids.length !== 1) throw new Error(`writer-basics: expected exactly one record, found ${ids.length}`);
      const record = await store.records.read(ids[0]);

      const answers = {};
      // The stamped store.json: its integrity stamp plus an independent
      // re-computation over config − ["integrity"], and the whole stamped
      // config itself so the Rust comparator can pin every other byte through
      // structure rather than only through the hash.
      const cfg = store.config;
      answers.writer_config_integrity = await attempt(() => ({
        integrity: cfg.integrity,
        matches_recomputed: hashCanonical(omit(cfg, ["integrity"])) === cfg.integrity,
        config: cfg,
      }));
      // Each seeded content blob, read back through the verifying CAS path
      // (readBytes refuses a hash mismatch) and re-hashed independently.
      answers.writer_blob_hashes = await attempt(async () => {
        const rows = [];
        for (const seed of [...WRITER_SEEDS].sort((a, b) => (a.path < b.path ? -1 : a.path > b.path ? 1 : 0))) {
          const hash = sha256Hex(Buffer.from(seed.text, "utf8"));
          const readBack = await store.blobs.readAll({ kind: "whole", hash });
          rows.push({ path: seed.path, hash, size: readBack.length, verified: sha256Hex(readBack) === hash });
        }
        return rows;
      });
      // The record-facing files-lane entry, decoded through the lane codec to
      // prove the manifest is really there.
      answers.writer_manifest_hash = await attempt(async () => {
        const payload = await store.readLane(record.id, "files");
        return {
          manifest_hash: record.lanes.files.manifest_hash,
          codec_version: record.lanes.files.codec_version,
          entries: payload.entries.length,
        };
      });
      answers.writer_record_id = record.id;
      answers.writer_record_serial = record.short_serial;
      answers.writer_record_integrity = record.integrity;
      return answers;
    },
  },

  {
    name: "writer-lanes",
    answerNow: DEFAULT_ANSWER_NOW,
    constants: {
      files_root_id: FILES_ROOT_ID_LANES,
      env_capture_id: ENV_CAPTURE_ID_LANES,
      kdf_salt_b64: KDF_SALT_LANES_B64,
      state_floors: ["/floors/writer-lanes-alpha.log", "/floors/writer-lanes-beta.log"],
    },
    notes:
      "Gate 2 Wave 2 MULTI-LANE writer journey, minted WITHOUT head movement or journal using ONLY " +
      "the frozen engine's low-level exports, exactly like writer-basics: BlobStore.putBytes for three " +
      "seeded content blobs (etc/app.conf carries the mode fact 0o600), writeManifest for a hand-built " +
      "files payload (captured_at pinned at EPOCH+1000), an ENV payload from captureEnv over two fixed " +
      "providers sealed with the pinned conformance key (captured_at EPOCH+2000, fixed capture id), a " +
      "STATE payload from captureFloorCursors over two floors at PINNED literal paths with an injected " +
      "byte-offset cursor and NO transaction token — barrier is therefore the honest `assemblage` with " +
      "window EPOCH+3000..EPOCH+4000 from the stepping ISO clock — and one record over empty parents " +
      "at ts EPOCH+5000. store.json replicates writeConfig byte-exactly with the KDF salt pinned via " +
      "KDF salt pinned via constants.kdf_salt_b64. DETERMINISM DISCIPLINE (approach (b), documented): " +
      "envelope salts/nonces are entropy — deterministic HERE only because the generator's PRNG pins " +
      "crypto.randomBytes, so the Rust side can never re-seal to the same bytes. The corpus therefore " +
      "splits its answers. IDENTITY keys (record id/integrity/serial, per-lane manifest hashes) pin the " +
      "JS-minted bytes; the Rust arm republishes THE COMMITTED lane payloads through checkpoint-store's " +
      "save_prefix into a fresh disposable store — the ONE documented entropy carve-out (env envelopes " +
      "ride over verbatim) — and asserts the minted record is byte-identical, proving record-minting " +
      "parity given identical manifests. RECONSTRUCTION keys are reproducible WITHOUT any carve-out: the " +
      "Rust arm genuinely recaptures all three lanes via save_journey over the same logical inputs " +
      "(seeded tree in a temp root; env entries injected as process-provider entries read from the live " +
      "environment, set then restored; floors as temp files of known sizes) and asserts: the FILES lane " +
      "manifest hash EXACTLY (the fully-deterministic single-lane assertion — no envelope, no absolute " +
      "path enters it), each envelope OPENED back to plaintext via integrity open_value (compared by " +
      "sha256 of the plaintext, never by ciphertext bytes), and the state barrier/window/cursors " +
      "exactly — EXCEPT the window's closing edge, the one CLASSIFIED divergence D-3 (compare.rs): " +
      "the frozen engine stamps read_at on readable floor rows too (state-lane.mjs:211), so its " +
      "assemblage window closes wider than checkpoint-capture's two-observation window over the " +
      "same floors; the started edge and every floor row are exact.",
    async mint({ fixtureRoot, ctx }) {
      const clock = makeClock();
      const registry = standardRegistry();
      const paths = layout(fixtureRoot);
      for (const dir of [paths.objectsDir, paths.recordsDir, paths.headsDir, paths.tmpDir]) {
        await fs.mkdir(dir, { recursive: true });
      }

      // init-equivalent: the exact fresh-config writeConfig performs (see
      // writer-basics; the salt is pinned, not drawn).
      let config = {
        schema_version: STORE_SCHEMA_VERSION,
        record_schema_version: SCHEMA_VERSION,
        project_id: PROJECT_ID,
        root_id: ROOT_ID,
        created_at: clock.now().toISOString(),
        settings: { env_key_kdf: { algorithm: "scrypt", salt: KDF_SALT_LANES_B64, ...DEFAULT_SCRYPT } },
        lanes: registry.snapshot(),
      };
      const stamped = omit(config, ["integrity"]);
      stamped.integrity = hashCanonical(stamped);
      await durableWrite(paths.storeFile, canonicalBytes(stamped), { tmpDir: paths.tmpDir });

      const blobs = new BlobStore({ objectsDir: paths.objectsDir, tmpDir: paths.tmpDir, quarantineDir: paths.quarantineDir });

      // FILES at t1: hand-built from the seeded bytes, the same shape
      // captureFiles mints for a whole-root capture.
      clock.set(EPOCH_MS + 1000);
      const seeds = [...WRITER_LANES_SEEDS].sort((a, b) => a.path.localeCompare(b.path));
      const entries = [];
      for (const seed of seeds) {
        const bytes = Buffer.from(seed.text, "utf8");
        const stored = await blobs.putBytes(bytes);
        entries.push({ path: seed.path, kind: "file", size: bytes.length, hash: stored.hash, mode: seed.mode });
      }
      const filesPayload = {
        root_id: FILES_ROOT_ID_LANES,
        captured_at: clock.now().toISOString(),
        ignore: { source: null, patterns: [] },
        entries,
        skipped: [],
      };
      const filesEntry = (await writeManifest(blobs, registry, "files", filesPayload)).entry;

      // ENV at t2: two fixed providers, sealed with the pinned conformance key.
      clock.set(EPOCH_MS + 2000);
      const envPayload = await captureEnv({
        providers: [
          processEnvProvider({ env: { CONFORMANCE_APP_HOME: "/opt/conformance", CONFORMANCE_TOKEN: "s3cr3t-token-value" } }),
          staticProvider({ name: "shell-adapter", scope: "shell", entries: { CONFORMANCE_SHELL_FLAG: "on" }, canWrite: true }),
        ],
        keyProvider: KEY_PROVIDER,
        keyId: KEY_ID,
        keyVersion: KEY_VERSION,
        captureId: ENV_CAPTURE_ID_LANES,
        now: clock.now,
      });
      const envEntry = (await writeManifest(blobs, registry, "env", envPayload)).entry;

      // STATE t3..t4: NO transaction token -> assemblage with a real window.
      // The floor PATHS are pinned literals (never temp-dir paths): absolute
      // scratch paths would leak the generating machine into the STORE BYTES,
      // which no normalization ever touches ($WORK normalizes DOCS only) —
      // the corpus determinism law forbids that (this exact defect was caught
      // by --selfcheck during review). Cursor VALUES stay cross-language
      // honest: the Rust reconstruction observes REAL temp floor files of the
      // same sizes through the default stat cursor, so 4096/8192 parity is
      // earned, not assumed.
      clock.set(EPOCH_MS + 3000);
      const statePayload = await captureFloorCursors({
        floors: [
          { name: "alpha", path: "/floors/writer-lanes-alpha.log" },
          { name: "beta", path: "/floors/writer-lanes-beta.log" },
        ],
        storeRoot: fixtureRoot,
        readCursor: async (floor) => ({ kind: "byte-offset", value: floor.name === "alpha" ? 4096 : 8192 }),
        now: steppingIso(clock),
      });
      const stateEntry = (await writeManifest(blobs, registry, "state", statePayload)).entry;

      // The record at t5 over empty parents — the save prefix's end state.
      clock.set(EPOCH_MS + 5000);
      const records = new RecordStore({ recordsDir: paths.recordsDir, tmpDir: paths.tmpDir });
      await records.mint({
        projectId: PROJECT_ID,
        rootId: ROOT_ID,
        producer: PRODUCER,
        ts: clock.now().toISOString(),
        parents: [],
        lanes: { files: filesEntry, env: envEntry, state: stateEntry },
      });
    },
    async answer(ctx, name, answerNowMs) {
      const store = await openAnswer(path.join(ctx.fixturesDir, name), answerNowMs);
      const ids = await store.records.listIds();
      if (ids.length !== 1) throw new Error(`writer-lanes: expected exactly one record, found ${ids.length}`);
      const record = await store.records.read(ids[0]);

      const answers = {};
      // ---- identity keys (the JS-minted bytes) ----
      answers.writer_lanes_record_id = record.id;
      answers.writer_lanes_record_integrity = record.integrity;
      answers.writer_lanes_serial = record.short_serial;
      answers.writer_lanes_lane_entries = Object.fromEntries(
        ["env", "files", "state"].map((lane) => [
          lane,
          { codec_version: record.lanes[lane].codec_version, manifest_hash: record.lanes[lane].manifest_hash },
        ]),
      );

      // ---- reconstruction keys (reproducible without the entropy carve-out) ----
      const filesPayload = await store.readLane(record.id, "files");
      answers.writer_lanes_files_entry_count = filesPayload.entries.length;
      const modeRow = filesPayload.entries.find((row) => row.path === "etc/app.conf");
      if (!modeRow) throw new Error("writer-lanes: etc/app.conf missing from the committed files payload");
      answers.writer_lanes_files_entry = {
        manifest_hash: record.lanes.files.manifest_hash,
        codec_version: record.lanes.files.codec_version,
        mode_fact: modeRow.mode,
        paths: filesPayload.entries.map((row) => row.path),
      };

      const envPayload = await store.readLane(record.id, "env");
      answers.writer_lanes_env_shape = {
        captured_at: envPayload.captured_at,
        capture_id: envPayload.capture_id,
        providers: envPayload.providers.map((provider) => ({
          available: provider.available,
          note: provider.note ?? null,
          provider: provider.provider,
          scope: provider.scope,
          writable: provider.writable,
        })),
        shell_entries: envPayload.providers.find((provider) => provider.provider === "shell-adapter").entries.length,
      };
      // Open EVERY sealed entry back to plaintext with the engine's own
      // openValue and pin the sha256 of the plaintext — never the envelope
      // bytes, which carry per-entry entropy.
      const openedRows = [];
      for (const provider of envPayload.providers) {
        for (const sealed of provider.entries) {
          const value = await openValue({
            keyProvider: KEY_PROVIDER,
            envelope: sealed.envelope,
            name: sealed.name,
            scope: provider.scope,
            captureId: envPayload.capture_id,
          });
          const bytes = Buffer.from(value, "utf8");
          openedRows.push({ name: sealed.name, scope: provider.scope, size: bytes.length, value_sha256: sha256Hex(bytes) });
        }
      }
      openedRows.sort((a, b) => (a.name < b.name ? -1 : a.name > b.name ? 1 : 0));
      answers.writer_lanes_env_open_roundtrip = openedRows;

      const statePayload = await store.readLane(record.id, "state");
      answers.writer_lanes_state_barrier = statePayload.barrier;
      answers.writer_lanes_state_window = statePayload.window;
      answers.writer_lanes_state_cursors = statePayload.floors.map((floor) => ({
        cursor: { kind: floor.cursor.kind, value: floor.cursor.value },
        name: floor.name,
        state: floor.state,
      }));
      return answers;
    },
  },

  {
    name: "history-window",
    answerNow: "2026-08-01T00:00:00.000Z",
    constants: { history_hide_window_ms: HISTORY_HIDE_WINDOW_MS, journal_horizon_ms: JOURNAL_HORIZON_MS },
    notes:
      "Twelve lane-less checkpoints whose timestamps stride backwards from the pinned answer clock: checkpoint i is (125 - 10*i) days old. Against the 30-day hide window that hides 9 of 12 log rows (i<=9 are older than 30 days); against the 90-day journal horizon, entries 1 and 2 are beyond it while entry 3 (95 days) survives only through the OFFER FLOOR — the picker's default page of 10 covers seqs 3..12, and undoTarget offers seq 12. One fixture covers both windows, which share the answer clock by construction.",
    async mint({ fixtureRoot, ctx }) {
      const clock = makeClock();
      const store = await openMint(fixtureRoot, clock);
      const answerNowMs = Date.parse("2026-08-01T00:00:00.000Z");
      for (let i = 1; i <= 12; i++) {
        clock.set(answerNowMs - (125 - 10 * i) * DAY_MS);
        await store.checkpoint({ lanes: {}, ts: clock.now() });
      }
    },
    async answer(ctx, name, answerNowMs) {
      const store = await openAnswer(path.join(ctx.fixturesDir, name), answerNowMs);
      const answers = await standardAnswers(store, answerNowMs);
      answers.log_all = await attempt(() => store.log(null, { all: true, now: answerNowMs }));
      answers.journal_history = await attempt(() => store.journal.history({ now: answerNowMs }));
      answers.journal_history_all = await attempt(() => store.journal.history({ all: true, now: answerNowMs }));
      answers.journal_horizon = await attempt(async () => {
        const offered = await offeredSeqs(store.journal);
        const entries = [];
        for (const entry of await store.journal.entries()) {
          entries.push({ seq: entry.seq, ts: entry.ts, kind: entry.kind, class: classifyJournalEntry(entry, { now: answerNowMs, offered }) });
        }
        return { offered_seqs: [...offered].sort((a, b) => a - b), entries };
      });
      // prove DOES answer this store: the prove/no-files-lane refusal, which
      // is also pinned under prove_no_files_lane (same call, same `into`).
      // The old generator-skip hid a real answer;
      // the refusal happens before any CAS read, so capturing it against the
      // real fixture writes nothing — prove_no_files_lane proves that.
      answers.prove = await proveAnswer(store, ctx, null, name, answerNowMs);
      answers.prove_no_files_lane = await proveAnswer(store, ctx, null, name, answerNowMs);
      return answers;
    },
  },

  {
    name: "unknown-lane",
    answerNow: DEFAULT_ANSWER_NOW,
    constants: { files_root_id: "conformance-files-root/unknown-lane", unknown_lane: "future" },
    notes:
      "Checkpoint 1 is minted by a registry that knows a stub `future` lane; the store is then REOPENED with the standard registry and checkpoint 2 is minted by an engine that does not know it — so checkpoint 2 carries the future lane entry VERBATIM (carryLanesForward). All answers are captured with the standard registry: verify reports the lane as lane-known/cannot-tell, reachability refuses to complete (lane-unknown), and planRestore excludes it loudly.",
    async mint({ fixtureRoot, ctx }) {
      const clock = makeClock();
      const modern = await openMint(fixtureRoot, clock, new LaneRegistry([envLaneDefinition(), filesLaneDefinition(), stateLaneDefinition(), futureLaneDefinition()]));
      const root = await writeWorkTree(ctx.workDir, "unknown-lane", [{ path: "doc.txt", text: "written by a newer engine\n" }]);
      const files = await captureFiles({ root, blobs: modern.blobs, storeRoot: modern.root, rootId: "conformance-files-root/unknown-lane", now: clock.now });
      await modern.checkpoint({ lanes: { files, future: { from: "a newer engine" } }, ts: clock.now() });
      clock.advance(DAY_MS);
      // The older engine: same store, standard registry, no `future` lane.
      const older = await openMint(fixtureRoot, clock);
      const files2 = await captureFiles({ root, blobs: older.blobs, storeRoot: older.root, rootId: "conformance-files-root/unknown-lane", now: clock.now });
      await older.checkpoint({ lanes: { files: files2 }, ts: clock.now() });
    },
    async answer(ctx, name, answerNowMs) {
      const store = await openAnswer(path.join(ctx.fixturesDir, name), answerNowMs);
      const answers = await standardAnswers(store, answerNowMs);
      answers.read_lane_future = await attempt(() => store.readLane(null, "future"));
      answers.prove = await proveAnswer(store, ctx, null, name, answerNowMs);
      return answers;
    },
  },

  {
    name: "missing-object",
    answerNow: DEFAULT_ANSWER_NOW,
    notes:
      "Donor copy with ONE content blob (new.txt, referenced only by the tip checkpoint) deleted from objects/. verify reports it through the sweep-receipt check as damaged/gone-unexplained; reachability cannot complete over a missing object size. Answers are captured AFTER the deletion; prove runs on a throwaway copy.",
    async mint({ ctx }) {
      await mintCorruptFixture(ctx, "missing-object", async (fixtureRoot, tipId) => {
        await fs.rm(await donorBlobPath(fixtureRoot, tipId));
      });
    },
    answer: (ctx, name, answerNowMs) => corruptFixtureAnswers(ctx, name, answerNowMs),
  },

  {
    name: "wrong-bytes",
    answerNow: DEFAULT_ANSWER_NOW,
    notes: "Donor copy with ONE content blob's bytes overwritten (same length, all 'X'; the filename is still the original hash). verify's own re-hash calls it damaged with the actual hash. Reachability still COMPLETES here — its walk stats objects rather than hashing them, so wrong bytes with a readable size are invisible to it; integrity is verify's question, not reachability's. A CAS read would quarantine the blob, which is why prove runs on a copy.",
    async mint({ ctx }) {
      await mintCorruptFixture(ctx, "wrong-bytes", async (fixtureRoot, tipId) => {
        const blob = await donorBlobPath(fixtureRoot, tipId);
        const size = (await fs.stat(blob)).size;
        await fs.writeFile(blob, Buffer.alloc(size, 0x58));
      });
    },
    answer: (ctx, name, answerNowMs) => corruptFixtureAnswers(ctx, name, answerNowMs),
  },

  {
    name: "truncated-record",
    answerNow: DEFAULT_ANSWER_NOW,
    notes: "Donor copy with the TIP record's .json truncated to half its length. listIds still enumerates it; every read of it fails JSON.parse — the records section carries the refusal as that record's row.",
    async mint({ ctx }) {
      await mintCorruptFixture(ctx, "truncated-record", async (fixtureRoot, tipId) => {
        const file = path.join(fixtureRoot, "records", tipId.slice(0, 2), `${tipId}.json`);
        const bytes = await fs.readFile(file);
        await fs.writeFile(file, bytes.subarray(0, Math.floor(bytes.length / 2)));
      });
    },
    answer: (ctx, name, answerNowMs) => corruptFixtureAnswers(ctx, name, answerNowMs),
  },

  {
    name: "truncated-blob",
    answerNow: DEFAULT_ANSWER_NOW,
    notes: "Donor copy with ONE content blob truncated to half its bytes. The hash no longer matches the address — same verdict class as wrong-bytes, reached through a shorter file.",
    async mint({ ctx }) {
      await mintCorruptFixture(ctx, "truncated-blob", async (fixtureRoot, tipId) => {
        const blob = await donorBlobPath(fixtureRoot, tipId);
        const bytes = await fs.readFile(blob);
        await fs.writeFile(blob, bytes.subarray(0, Math.floor(bytes.length / 2)));
      });
    },
    answer: (ctx, name, answerNowMs) => corruptFixtureAnswers(ctx, name, answerNowMs),
  },

  {
    name: "dangling-head",
    answerNow: DEFAULT_ANSWER_NOW,
    notes: "Donor copy whose main head JSON is rewritten (via the engine's own canonicalize) to name checkpoint_id 'ff..ff' — a head pointing at a record that does not exist. verify reports head-resolves/record-missing as damaged; reachability stops record-pruned-or-absent; log still renders the line with a pruned tip.",
    async mint({ ctx }) {
      await mintCorruptFixture(ctx, "dangling-head", async (fixtureRoot) => {
        const file = path.join(fixtureRoot, "heads", "main.json");
        const head = JSON.parse(await fs.readFile(file, "utf8"));
        head.checkpoint_id = "f".repeat(64);
        await fs.writeFile(file, canonicalize(head));
      });
    },
    answer: (ctx, name, answerNowMs) => corruptFixtureAnswers(ctx, name, answerNowMs),
  },

  {
    name: "prove-recovery",
    answerNow: DEFAULT_ANSWER_NOW,
    constants: { files_root_id: "conformance-files-root/prove-recovery" },
    notes:
      "A good three-file store (one executable) whose prove verdict is `proved`, rehearsed into an empty .work directory the generator deletes. The damaged-half of the story is prove_damaged_copy: one content blob overwritten in a throwaway copy, where prove refuses prove/restore-refused because the CAS read quarantines and rejects the object BEFORE any readback. NOTE: a verdict-level `not-proved` is unreachable from store-side corruption alone — every corrupt object is refused at the CAS read, so the pinned recovery path IS the refusal.",
    async mint({ fixtureRoot, ctx }) {
      const clock = makeClock();
      const store = await openMint(fixtureRoot, clock);
      const root = await writeWorkTree(ctx.workDir, "prove-recovery", [
        { path: "hello.txt", text: "hello, conformance\n" },
        { path: "script.sh", text: "#!/bin/sh\ntrue\n", mode: 0o755 },
        { path: "data/notes.md", text: "# notes\n" },
      ]);
      await mintFilesCheckpoint(store, clock, root, "conformance-files-root/prove-recovery");
    },
    async answer(ctx, name, answerNowMs) {
      const store = await openAnswer(path.join(ctx.fixturesDir, name), answerNowMs);
      const answers = await standardAnswers(store, answerNowMs);
      answers.prove = await proveAnswer(store, ctx, null, name, answerNowMs);
      answers.prove_damaged_copy = await (async () => {
        const scratch = path.join(ctx.workDir, "prove-recovery-damaged");
        await fs.rm(scratch, { recursive: true, force: true });
        const copyRoot = path.join(scratch, "store");
        await fs.cp(path.join(ctx.fixturesDir, name), copyRoot, { recursive: true });
        const copy = await openAnswer(copyRoot, answerNowMs);
        const head = await copy.heads.read("main");
        const payload = await copy.readLane(head.checkpoint_id, "files");
        const blob = copy.blobs.pathFor(payload.entries.find((row) => row.path === "hello.txt").hash);
        const size = (await fs.stat(blob)).size;
        await fs.writeFile(blob, Buffer.alloc(size, 0x58));
        const result = await attempt(() => proveCheckpoint({ store: copy, ref: null, into: path.join(scratch, "into"), now: () => answerNowMs }));
        await fs.rm(scratch, { recursive: true, force: true });
        return { note: "one content blob overwritten in a throwaway fs.cp copy under .work (deleted afterwards); the copy's CAS quarantined it on read", result };
      })();
      return answers;
    },
  },
];

// ---- assembly -------------------------------------------------------------------

function expectedDocument(spec, ctx, answers, treeSha) {
  return {
    fixture: spec.name,
    engine: { commit: ENGINE_COMMIT, tree: ENGINE_TREE, note: "pinned provenance of the minting engine; see PROVENANCE.md" },
    constants: {
      epoch_ms: EPOCH_MS,
      answer_now: spec.answerNow,
      answer_now_ms: Date.parse(spec.answerNow),
      project_id: PROJECT_ID,
      root_id: ROOT_ID,
      producer: PRODUCER,
      key_id: KEY_ID,
      key_version: KEY_VERSION,
      ...(spec.constants ?? {}),
    },
    normalization: {
      note: "absolute paths in verb verdicts were replaced by fixed tokens before canonicalization",
      tokens: { $STORE: "the fixture store root", $WORK: "the generator's scratch dir (checkpoint-conformance/.work), deleted after the run", $TMPDIR: "the OS temp dir" },
    },
    fixture_tree_sha256: treeSha,
    answers,
  };
}

async function runFixture(ctx, spec) {
  resetPrng(spec.name);
  const fixtureRoot = path.join(ctx.fixturesDir, spec.name);
  await spec.mint({ fixtureRoot, ctx });
  const answerNowMs = Date.parse(spec.answerNow);
  // Answers first, digest on both sides: a fixture must not move while the
  // engine is only being ASKED questions about it. (prove on damaged stores is
  // run against copies for exactly this reason.)
  const before = await treeDigest(fixtureRoot);
  const answers = await spec.answer(ctx, spec.name, answerNowMs);
  const after = await treeDigest(fixtureRoot);
  if (before !== after) throw new Error(`fixture ${spec.name} changed bytes during answer capture (${before} -> ${after})`);
  const norm = makeNormalizer();
  norm.add(fixtureRoot, "$STORE");
  norm.add(ctx.workDir, "$WORK");
  norm.add(os.tmpdir(), "$TMPDIR");
  const doc = norm.apply(expectedDocument(spec, ctx, answers, before));
  await fs.writeFile(path.join(ctx.expectedDir, `${spec.name}.json`), `${canonicalize(doc)}\n`);
  await normalizeModes(fixtureRoot);
  return { name: spec.name, tree: before };
}

async function writeProvenance(outRoot, results) {
  const lines = [];
  lines.push("# Conformance corpus provenance");
  lines.push("");
  lines.push("Regenerate from the repo root, with `CHECKPOINT_JS_ORACLE` naming a checkout");
  lines.push("of the frozen JS engine at the pinned commit below (its directory holding");
  lines.push("`src/index.mjs`):");
  lines.push("");
  lines.push("```");
  lines.push("CHECKPOINT_JS_ORACLE=\"/path/to/checkpoint-engine\" node checkpoint-conformance/gen/generate.mjs");
  lines.push("CHECKPOINT_JS_ORACLE=\"/path/to/checkpoint-engine\" node checkpoint-conformance/gen/generate.mjs --selfcheck   # two-temp-dir byte-compare proof");
  lines.push("```");
  lines.push("");
  lines.push("## Engine provenance (pinned)");
  lines.push("");
  lines.push(`- Minting authority: the frozen JS engine at \`packages/checkpoint-engine/\`, imported from \`src/index.mjs\`, never edited.`);
  lines.push(`- Pinned engine commit: \`${ENGINE_COMMIT}\``);
  lines.push(`- Pinned engine tree: \`${ENGINE_TREE}\``);
  lines.push("- Runtime: node v24, zero dependencies, Node builtins only.");
  lines.push("");
  lines.push("## Determinism techniques");
  lines.push("");
  lines.push("- **Entropy**: `crypto.randomBytes` is overridden with a counter-seeded sha256 stream via `createRequire(\"node:module\")` + `require(\"node:crypto\")`, BEFORE the engine is dynamically imported, and left patched for the whole generator run. (Patching through `import crypto from \"node:crypto\"` does NOT work on node v24 — the ESM default export is not the live exports object the engine's named imports read; the require route is. Verified empirically.) The stream is re-seeded per fixture (`checkpoint-conformance/prng-v1` + fixture name), so each fixture's sealed envelopes and KDF salt depend on nothing outside the fixture.");
  lines.push("- **Clocks**: every store is opened with `openStore({ now })` over a per-fixture mutable clock starting at a fixed epoch; every verb that accepts a timestamp gets one pinned (`checkpoint({ts})`, `captureFiles({now})`, `captureEnv({now, captureId})` with a FIXED captureId, `captureFloorCursors` with a stepping ISO-string clock, and `verifyStore`/`proveCheckpoint`/`log`/`graph`/`roots`/`journalHorizonFor` with a fixed answer-time ms, recorded per fixture as `constants.answer_now`).");
  lines.push(`- **Identities**: \`projectId\` = \`${PROJECT_ID}\`, \`rootId\` = \`${ROOT_ID}\`, \`producer\` = \`${PRODUCER.app}@${PRODUCER.version}\`, files-lane \`rootId\` per fixture (see each expected file's \`constants.files_root_id\`), ENV key \`${KEY_ID}@v${KEY_VERSION}\` = 32 bytes of 0x03.`);
  lines.push("- **Paths**: captured work roots are scratch dirs under `.work/`; only relative paths enter manifests. Captured answers embed absolute paths (store root, prove target); those are normalized to `$STORE`/`$WORK`/`$TMPDIR` tokens before canonicalization, so expected files are byte-identical regardless of where the corpus is generated.");
  lines.push("- **Modes**: every work-root file is chmodded before capture (0o644; 0o755 where a fixture exercises executables). Fixture store files are mode-normalized (files 0o644, dirs 0o755) after answer capture, so the generating machine's umask cannot leak into the tree.");
  lines.push("- **Expected bytes**: expected files are written with the engine's own `canonicalize` plus one trailing newline. `fixture_tree_sha256` in each expected file is a sha256 over the sorted `relpath hash` lines of the fixture tree (bytes only, no modes/mtimes), taken after minting and asserted unchanged across answer capture.");
  lines.push("- **Envelope-RNG carve-out (writer-lanes)**: envelope salts/nonces ARE entropy; they are deterministic here only because the PRNG pins `crypto.randomBytes` at generation time, so a Rust re-seal can never reproduce them. The writer-lanes fixture therefore splits its answers: identity keys (record id/integrity/serial, per-lane manifest hashes) pin the JS-minted bytes and the Rust arm republishes THE COMMITTED lane payloads through checkpoint-store's save prefix (the documented carve-out — env envelopes ride over verbatim), while reconstruction keys (files manifest hash — the fully-deterministic single-lane assertion, env open-roundtrip by plaintext sha256, state barrier/window/cursors) are reproduced from genuinely recaptured inputs with no carve-out. See the fixture's notes block.");
  lines.push("");
  lines.push("## Answer conventions");
  lines.push("");
  lines.push("- A verb that succeeds carries its raw verdict object.");
  lines.push("- A verb that refuses carries `{ \"thrown\": { code, message, detail? } }` — the refusal IS the engine's answer; match on `code`.");
  lines.push("- A verb deliberately not run carries `{ \"skipped\": \"<reason>\" }`.");
  lines.push("- `prove` on deliberately damaged fixtures is captured against a throwaway `fs.cp` copy under `.work`, because prove reads through the real CAS, which quarantines a corrupt blob — a write the fixture must never see. The copy runs with `proveAnswer`'s own `into` path, so after `$WORK` normalization the `prove` answer is byte-identical to a direct run's; `prove_on_copy` pins the same refusal again wrapped in the copy note. (Audit correction 6: these `prove` answers were once `{skipped}`; the JS verb always answered them — the skip was fixture-write safety, not a missing answer.) The same applies to `prove_damaged_copy` in prove-recovery. No other verb used here mutates a store: `verifyStore` hashes objects itself precisely to avoid the quarantine side effect.");
  lines.push("- `reachability.reachable.objects` is the engine's Map serialized as a key-sorted array; `journal_horizon.offered_seqs` is the engine's Set serialized sorted. Both conversions are ordering-only.");
  lines.push("");
  lines.push("## Fixtures");
  lines.push("");
  for (const spec of FIXTURES) {
    lines.push(`### ${spec.name}`);
    lines.push("");
    lines.push(spec.notes);
    lines.push("");
  }
  await fs.writeFile(path.join(outRoot, "PROVENANCE.md"), `${lines.join("\n")}\n`);
}

async function generate(outRoot) {
  const ctx = {
    outRoot,
    fixturesDir: path.join(outRoot, "fixtures"),
    expectedDir: path.join(outRoot, "expected"),
    workDir: path.join(outRoot, ".work"),
  };
  // Wipe only what this generator owns. Cargo.toml and src/ are not ours.
  await fs.rm(ctx.fixturesDir, { recursive: true, force: true });
  await fs.rm(ctx.expectedDir, { recursive: true, force: true });
  await fs.rm(ctx.workDir, { recursive: true, force: true });
  await fs.mkdir(ctx.fixturesDir, { recursive: true });
  await fs.mkdir(ctx.expectedDir, { recursive: true });
  await fs.mkdir(ctx.workDir, { recursive: true });

  const results = [];
  for (const spec of FIXTURES) {
    results.push(await runFixture(ctx, spec));
    console.log(`fixture ${spec.name}: tree ${results.at(-1).tree.slice(0, 16)}`);
  }
  await writeProvenance(outRoot, results);
  await fs.rm(ctx.workDir, { recursive: true, force: true });
  console.log(`corpus: ${results.length} fixtures + expected answers under ${outRoot}`);
}

// ---- selfcheck ------------------------------------------------------------------

async function compareTrees(a, b) {
  const mapA = await treeMap(a);
  const mapB = await treeMap(b);
  const problems = [];
  for (const rel of [...mapA.keys()].sort()) {
    if (!mapB.has(rel)) problems.push(`only in first:  ${rel}`);
    else if (mapA.get(rel) !== mapB.get(rel)) problems.push(`bytes differ:    ${rel}`);
  }
  for (const rel of [...mapB.keys()].sort()) {
    if (!mapA.has(rel)) problems.push(`only in second: ${rel}`);
  }
  return problems;
}

async function selfcheck() {
  const first = await fs.mkdtemp(path.join(os.tmpdir(), "conformance-selfcheck-a-"));
  const second = await fs.mkdtemp(path.join(os.tmpdir(), "conformance-selfcheck-b-"));
  try {
    await generate(first);
    await generate(second);
    const problems = await compareTrees(first, second);
    if (problems.length) {
      console.error(`SELFCHECK FAILED: ${problems.length} difference(s) between two generations of the corpus:`);
      for (const problem of problems) console.error(`  ${problem}`);
      process.exit(1);
    }
    console.log(`SELFCHECK OK: two independent generations are byte-identical (${[...(await treeMap(first)).keys()].length} entries compared).`);
  } finally {
    await fs.rm(first, { recursive: true, force: true });
    await fs.rm(second, { recursive: true, force: true });
  }
}

// ---- entry ------------------------------------------------------------------------

// Exported for recapture.mjs, which re-runs the ANSWER half of every fixture
// against the committed stores. Importing this module performs the entropy pin
// and the engine import, but must not generate — generation runs only when this
// file is the entry point.
export { FIXTURES, treeDigest, treeMap, makeNormalizer, expectedDocument, canonicalize };

const invokedAs = process.argv[1] ? path.resolve(process.argv[1]) : null;
if (invokedAs === fileURLToPath(import.meta.url)) {
  const args = process.argv.slice(2);
  if (args.includes("--selfcheck")) {
    await selfcheck();
  } else {
    const outAt = args.indexOf("--out");
    const outRoot = outAt >= 0 ? path.resolve(args[outAt + 1]) : fileURLToPath(new URL("..", import.meta.url));
    await generate(outRoot);
  }
}
