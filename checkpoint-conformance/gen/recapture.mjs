// checkpoint-conformance/gen/recapture.mjs — RECOMPUTE the expected answers
// from the committed fixture stores, without minting anything.
//
// This is the certification primitive: generation (generate.mjs) mints stores
// AND captures answers; recapture runs only the answer half, against the
// committed fixtures, with the pinned constants read back out of the committed
// expected/<name>.json (notably per-fixture answer_now_ms). The result must be
// BYTE-IDENTICAL to the committed expected doc — the Rust certification gate
// byte-compares, so any difference here is a finding, not a detail.
//
// The same mutation discipline as generation holds: fixtures/ and expected/
// are never written; prove on damaged stores runs against a throwaway copy
// under a scratch dir this script creates and removes; every fixture is
// asserted byte-unchanged across its capture; and the recaptured
// fixture_tree_sha256 must equal the committed one.
//
// Usage (from the repo root):
//   node checkpoint-conformance/gen/recapture.mjs --fixtures checkpoint-conformance/fixtures --expected checkpoint-conformance/expected --out <dir>
//   node checkpoint-conformance/gen/recapture.mjs --check [--fixtures ...] [--expected ...]
//
// --check writes nothing: it recaptures into a temp dir, byte-compares each
// doc against the committed expected/<name>.json, prints OK/DIFF per fixture,
// and exits nonzero on any DIFF.
//
// Zero dependencies. Node builtins only. The engine comes in through
// generate.mjs's exports (which perform the entropy pin first).

import fs from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

import { FIXTURES, treeDigest, makeNormalizer, expectedDocument, canonicalize } from "./generate.mjs";

function parseArgs(argv) {
  const get = (flag) => {
    const at = argv.indexOf(flag);
    return at >= 0 ? argv[at + 1] : null;
  };
  const here = fileURLToPath(new URL("..", import.meta.url));
  return {
    check: argv.includes("--check"),
    fixturesDir: path.resolve(get("--fixtures") ?? path.join(here, "fixtures")),
    expectedDir: path.resolve(get("--expected") ?? path.join(here, "expected")),
    outDir: get("--out") ? path.resolve(get("--out")) : null,
  };
}

async function recaptureOne(spec, fixturesDir, expectedDir, workDir) {
  const fixtureRoot = path.join(fixturesDir, spec.name);
  const expectedFile = path.join(expectedDir, `${spec.name}.json`);
  const committedBytes = await fs.readFile(expectedFile); // missing expected = a failure, thrown here
  const committed = JSON.parse(committedBytes.toString("utf8"));

  // The pinned answer clock comes from the COMMITTED doc, and is asserted
  // against the generator's own constant: drift between the two is a failure,
  // not a choice.
  const answerNowMs = committed?.constants?.answer_now_ms;
  if (!Number.isSafeInteger(answerNowMs)) throw new Error(`${spec.name}: committed expected file carries no constants.answer_now_ms`);
  if (answerNowMs !== Date.parse(spec.answerNow)) {
    throw new Error(`${spec.name}: committed answer_now_ms ${answerNowMs} disagrees with the generator's ${spec.answerNow}`);
  }

  const before = await treeDigest(fixtureRoot);
  if (before !== committed.fixture_tree_sha256) {
    throw new Error(`${spec.name}: committed fixture tree digest ${committed.fixture_tree_sha256} but the store on disk hashes to ${before} — the fixture has drifted`);
  }

  const ctx = { fixturesDir, expectedDir, workDir };
  const answers = await spec.answer(ctx, spec.name, answerNowMs);

  const after = await treeDigest(fixtureRoot);
  if (before !== after) throw new Error(`${spec.name}: fixture changed bytes during recapture (${before} -> ${after})`);

  const norm = makeNormalizer();
  norm.add(fixtureRoot, "$STORE");
  norm.add(workDir, "$WORK");
  norm.add(os.tmpdir(), "$TMPDIR");
  const doc = norm.apply(expectedDocument(spec, ctx, answers, after));
  const text = `${canonicalize(doc)}\n`;
  return { name: spec.name, text, identical: text === committedBytes.toString("utf8") };
}

async function main() {
  const { check, fixturesDir, expectedDir, outDir } = parseArgs(process.argv.slice(2));
  if (!check && !outDir) throw new Error("need --out <dir> (or --check, which writes nothing)");

  // One scratch dir for every prove rehearsal/copy this run makes. It lives in
  // the OS temp dir and is always removed; the $WORK token normalizes it out of
  // the answers, so its location cannot leak into a doc.
  const workDir = await fs.mkdtemp(path.join(os.tmpdir(), "conformance-recapture-work-"));
  const results = [];
  try {
    for (const spec of FIXTURES) {
      results.push(await recaptureOne(spec, fixturesDir, expectedDir, workDir));
    }
  } finally {
    await fs.rm(workDir, { recursive: true, force: true });
  }

  let failed = 0;
  for (const result of results) {
    if (!result.identical) failed += 1;
    console.log(`${result.identical ? "OK  " : "DIFF"} ${result.name}`);
  }

  if (check) {
    console.log(`recapture --check: ${results.length - failed}/${results.length} byte-identical to committed expected docs`);
    if (failed) process.exit(1);
    return;
  }

  await fs.mkdir(outDir, { recursive: true });
  for (const result of results) {
    await fs.writeFile(path.join(outDir, `${result.name}.json`), result.text);
  }
  console.log(`recaptured ${results.length} expected docs into ${outDir} (${failed} differ from committed)`);
  if (failed) process.exit(1);
}

await main();
