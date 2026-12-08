// checkpoint-conformance/gen/drive-engine.mjs — G3-CONF CONF-DRIVER-JS.
//
// Drives the FROZEN engine's mutating verbs against one disposable store
// according to a plan file (the schema is the one the g3 conformance tests write),
// emitting ONE normalized JSON line per operation plus a FINAL observation
// line. The normalization projection mirrors checkpoint-conformance's
// g3norm.rs exactly (spec §Determinism laws): volatile fields stripped,
// head lists sorted, refusal codes verbatim.
//
// Determinism: the injected clock starts at `now_epoch_ms` and advances by
// exactly 1000 ms per executed operation — the same law the Rust driver
// implements. No wall-clock reads, no OS entropy in any compared surface.
//
// Usage:
//   node gen/drive-engine.mjs <plan.json>
//
// Exit code: 0 whenever every line was produced (a refused OP is evidence,
// not a failure); nonzero only for usage errors, an unreadable plan, or a
// crash OUTSIDE an op (bootstrap refusal etc.), where no honest receipt
// exists.

import fs from "node:fs";
import process from "node:process";

// The frozen JS engine no longer lives in this repository (packages/ was
// retired); name a checkout of it explicitly.
if (!process.env.CHECKPOINT_JS_ORACLE) {
  console.error("set CHECKPOINT_JS_ORACLE to a checkout of the frozen JS engine (packages/checkpoint-engine is no longer in this repository)");
  process.exit(1);
}
const ENGINE_URL = new URL("src/index.mjs", `file://${process.env.CHECKPOINT_JS_ORACLE.replace(/\/?$/, "/")}`);
const {
  LaneRegistry,
  envLaneDefinition,
  filesLaneDefinition,
  stateLaneDefinition,
  openStore,
} = await import(ENGINE_URL.href);

// The standard lane set (generate.mjs's standardRegistry): the same lanes
// init_store stamps on the Rust side.
function standardRegistry() {
  return new LaneRegistry([envLaneDefinition(), filesLaneDefinition(), stateLaneDefinition()]);
}

function emit(line) {
  console.log(JSON.stringify(line));
}

function fail(message) {
  console.error(`drive-engine: ${message}`);
  process.exit(2);
}

function errorCode(error) {
  return error?.code ?? error?.name ?? "error";
}

// THE VOLATILE KEYS — identical to g3norm.rs's strip_volatile (the two are
// changed in one commit or not at all). Everything else in a head object or
// journal row is AUTHORITATIVE mutable metadata and compares.
const VOLATILE_KEYS = new Set(["ts", "created_at", "updated_at"]);

function stripVolatile(value) {
  if (Array.isArray(value)) return value.map(stripVolatile);
  if (value !== null && typeof value === "object") {
    const out = {};
    for (const key of Object.keys(value)) {
      if (VOLATILE_KEYS.has(key)) continue;
      out[key] = stripVolatile(value[key]);
    }
    return out;
  }
  return value;
}

function waitForBarrier(path) {
  // Contention rounds hold racers at the line until the harness creates
  // this file; then everyone races the SAME witnessed pre-state.
  const deadline = Date.now() + 30_000;
  while (!fs.existsSync(path)) {
    if (Date.now() > deadline) {
      process.stderr.write(`drive-engine: barrier ${path} never appeared\n`);
      process.exit(2);
    }
    Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 5);
  }
}

const LANE_TAG = "g3conf";

function lanePayload(opIndex) {
  // Byte-deterministic per op index; identical to g3norm.rs's lane_payload.
  // Shape satisfies the files codec's encode law (§2a law 1).
  return {
    entries: [
      { path: `${LANE_TAG}-op-${opIndex}.txt`, kind: "file", size: 8, hash: "0".repeat(64), mode: 0o644 },
    ],
    ignore: { source: null, patterns: [] },
    skipped: [],
  };
}

async function main() {
  const planPath = process.argv[2];
  if (!planPath) fail("usage: node gen/drive-engine.mjs <plan.json>");
  let plan;
  try {
    plan = JSON.parse(fs.readFileSync(planPath, "utf8"));
  } catch (error) {
    fail(`unreadable plan ${planPath}: ${error.message}`);
  }
  if (!Array.isArray(plan.ops)) fail("plan.ops must be an array");
  // ACKNOWLEDGE READINESS FIRST (before any store access): the harness holds
  // release until EVERY racer has checked in, so all racers are at the line
  // when the barrier appears.
  if (typeof plan.ready === "string" && plan.ready.length > 0) {
    fs.writeFileSync(plan.ready, "ready");
  }
  if (typeof plan.barrier === "string" && plan.barrier.length > 0) waitForBarrier(plan.barrier);

  let tick = 0;
  const clock = () => new Date(plan.now_epoch_ms + tick * 1000);

  let store;
  try {
    store = await openStore({
      root: plan.root,
      projectId: plan.project_id,
      rootId: plan.root_id,
      registry: standardRegistry(),
      now: clock,
    });
  } catch (error) {
    fail(`openStore refused: ${errorCode(error)}: ${error.message}`);
  }

  const resolveRef = async (ref) => {
    // "head:<name>" | "id:<record id>" | bare (resolved by the engine).
    if (typeof ref === "string" && ref.startsWith("head:")) {
      return { kind: "head", head: ref.slice(5), id: (await store.heads.read(ref.slice(5))).checkpoint_id };
    }
    return store.resolve(ref ?? null);
  };

  for (let i = 0; i < plan.ops.length; i++) {
    const op = plan.ops[i];
    tick = i; // the clock advances per EXECUTED op, deterministically
    try {
      let receipt = {};
      switch (op.op) {
        case "checkpoint": {
          const r = await store.checkpoint({
            lanes: { files: lanePayload(i) },
            ...(op.head ? { head: op.head } : {}),
            promote: Boolean(op.promote),
          });
          receipt = {
            head: r.head?.name ?? null,
            checkpoint_id: r.head?.checkpoint_id ?? null,
            rescue_head: r.rescue_head ?? null,
          };
          break;
        }
        case "fork": {
          const from = await resolveRef(op.target);
          const r = await store.fork(from.id, op.name ?? null, { confirm: true });
          receipt = { head: r.head?.name ?? null, checkpoint_id: r.head?.checkpoint_id ?? null };
          break;
        }
        case "delete_head": {
          const r = await store.deleteHead(op.name, { force: Boolean(op.force) });
          receipt = { deleted: r.deleted?.name ?? op.name };
          break;
        }
        case "overwrite": {
          const from = await resolveRef(op.target);
          const r = await store.overwriteHead(op.name, from.id, { confirm: true });
          receipt = {
            head: r.head?.name ?? null,
            checkpoint_id: r.head?.checkpoint_id ?? null,
            previous_checkpoint_id: r.previous_checkpoint_id ?? null,
            rescue_head: r.rescue_head?.name ?? null,
          };
          break;
        }
        case "undo": {
          const r = await store.undo();
          receipt = { target_seq: r.target_seq ?? null, current: r.receipt?.current ?? null };
          break;
        }
        case "redo": {
          const r = await store.redo();
          receipt = { target_seq: r.target_seq ?? null, current: r.receipt?.current ?? null };
          break;
        }
        default:
          fail(`unknown op at index ${i}: ${JSON.stringify(op.op)}`);
      }
      emit({ type: "op", i, ok: true, ...receipt });
    } catch (error) {
      emit({ type: "op", i, ok: false, code: errorCode(error) });
    }
  }

  // FINAL observation: COMPLETE heads (volatile keys stripped recursively,
  // sorted by name), current, COMPLETE journal rows (same strip), records
  // (ids + parents). Read-side only; no lock. The projection is g3norm.rs's
  // final_observation, spelled in JS — one law, two renderings.
  const heads = (await store.heads.list())
    .slice()
    .sort((a, b) => (a.name < b.name ? -1 : a.name > b.name ? 1 : 0))
    .map(stripVolatile);
  const current = (await store.heads.current()) ?? null;
  const journal = (await store.journal.entries()).map(stripVolatile);
  const records = [];
  for (const id of (await store.records.listIds()).sort()) {
    try {
      const found = await store.records.read(id);
      records.push({ id, parents: found.parents ?? [] });
    } catch {
      records.push({ id, unreadable: true });
    }
  }
  emit({ type: "final", heads, current, journal, records });
}

await main();
