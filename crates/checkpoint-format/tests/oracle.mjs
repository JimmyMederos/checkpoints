// crates/checkpoint-format/tests/oracle.mjs — the JS side of the byte-exact
// oracle. Driven by tests/oracle.rs: reads a battery file (JSON array of
// cases), runs each through the FROZEN engine, and prints one JSON array of
// results on stdout. The engine directory comes from ENGINE_DIR (the Rust
// test sets it to the worktree's packages/checkpoint-engine/src).
//
// Case shapes:
//   {name, kind: "canonical",  input: <raw JSON text>}
//       JSON.parse(input) then canonicalize + hashCanonical.
//       status "ok" {canonical, hash} | "refused" {code} | "parse-error" {}
//       (a raw SyntaxError from JSON.parse carries no refusal code).
//   {name, kind: "encode_uri", input: <string>}      -> {out}
//   {name, kind: "head_name",  input: <string>}      -> ok {filename} | refused {code}
//   {name, kind: "numstr",     input: <raw JSON number text>} -> {out: String(parsed)}

import { readFileSync } from "node:fs";
import path from "node:path";
import { pathToFileURL } from "node:url";

const batteryFile = process.argv[2];
const engineDir = process.env.ENGINE_DIR;
if (!batteryFile || !engineDir) {
  console.error("usage: ENGINE_DIR=<engine src> node oracle.mjs <battery.json>");
  process.exit(2);
}

const engine = (file) => pathToFileURL(path.join(engineDir, file)).href;
const { canonicalize, hashCanonical } = await import(engine("canonical.mjs"));
const { assertHeadName } = await import(engine("heads.mjs"));

const battery = JSON.parse(readFileSync(batteryFile, "utf8"));

const results = battery.map((c) => {
  if (c.kind === "canonical") {
    let value;
    try {
      value = JSON.parse(c.input);
    } catch {
      return { name: c.name, status: "parse-error" };
    }
    try {
      return { name: c.name, status: "ok", canonical: canonicalize(value), hash: hashCanonical(value) };
    } catch (error) {
      return { name: c.name, status: "refused", code: error.code ?? error.name };
    }
  }
  if (c.kind === "encode_uri") {
    return { name: c.name, status: "ok", out: encodeURIComponent(c.input) };
  }
  if (c.kind === "head_name") {
    try {
      assertHeadName(c.input);
      return { name: c.name, status: "ok", filename: encodeURIComponent(c.input) + ".json" };
    } catch (error) {
      return { name: c.name, status: "refused", code: error.code ?? error.name };
    }
  }
  if (c.kind === "numstr") {
    return { name: c.name, status: "ok", out: String(JSON.parse(c.input)) };
  }
  if (c.kind === "stringify") {
    // JSON.stringify preserves JSON.parse's key (insertion) order.
    return { name: c.name, status: "ok", out: JSON.stringify(JSON.parse(c.input)) };
  }
  throw new Error(`unknown case kind: ${c.kind}`);
});

process.stdout.write(JSON.stringify(results));
