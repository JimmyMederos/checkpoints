// checkpoint-conformance/gen/fixture-hashes.mjs — the fixture byte manifest.
//
// Writes checkpoint-conformance/fixture-hashes.txt: one line per FILE under
// fixtures/, format
//
//   <64-hex-sha256-of-file-bytes>  <fixture-name>/<posix-relative-path>
//
// lines sorted by path in UTF-16 code-unit order, LF endings, no timestamps,
// no absolute paths, trailing newline. The Rust gate asserts this manifest
// before and after touching fixtures, so the format is CONTRACTUAL — change it
// and the gate breaks.
//
// Usage (from the repo root):
//   node checkpoint-conformance/gen/fixture-hashes.mjs           write the manifest
//   node checkpoint-conformance/gen/fixture-hashes.mjs --check   recompute and compare, write nothing
//
// Zero dependencies. Node builtins only. The engine is not involved: this is a
// plain sha256 over fixture file bytes.

import { createHash } from "node:crypto";
import fs from "node:fs/promises";
import path from "node:path";
import { fileURLToPath } from "node:url";

const CONFORMANCE_ROOT = fileURLToPath(new URL("..", import.meta.url));
const FIXTURES_DIR = path.join(CONFORMANCE_ROOT, "fixtures");
const MANIFEST = path.join(CONFORMANCE_ROOT, "fixture-hashes.txt");

async function collectLines() {
  const entries = [];
  const walk = async (dir, rel) => {
    const listing = await fs.readdir(dir, { withFileTypes: true });
    for (const entry of listing) {
      const childRel = rel ? `${rel}/${entry.name}` : entry.name;
      const full = path.join(dir, entry.name);
      if (entry.isDirectory()) {
        await walk(full, childRel);
      } else {
        const hash = createHash("sha256").update(await fs.readFile(full)).digest("hex");
        entries.push({ key: childRel, line: `${hash}  ${childRel}` });
      }
    }
  };
  // Keys are POSIX relative paths starting at the fixture name.
  for (const fixture of await fs.readdir(FIXTURES_DIR, { withFileTypes: true })) {
    if (fixture.isDirectory()) await walk(path.join(FIXTURES_DIR, fixture.name), fixture.name);
  }
  entries.sort((a, b) => (a.key < b.key ? -1 : a.key > b.key ? 1 : 0));
  return entries.map((entry) => entry.line);
}

async function main() {
  const check = process.argv.slice(2).includes("--check");
  const text = `${(await collectLines()).join("\n")}\n`;
  if (check) {
    const committed = await fs.readFile(MANIFEST, "utf8");
    if (committed === text) {
      console.log(`fixture-hashes --check: OK (${text.trimEnd().split("\n").length} files, manifest matches)`);
      return;
    }
    console.error("fixture-hashes --check: DRIFT — the fixtures on disk do not match fixture-hashes.txt");
    process.exit(1);
  }
  await fs.writeFile(MANIFEST, text);
  console.log(`fixture-hashes: wrote ${text.trimEnd().split("\n").length} file hashes to ${path.relative(process.cwd(), MANIFEST)}`);
}

await main();
