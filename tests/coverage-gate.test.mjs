// What the coverage gate names and when it fails (tools/coverage-gate.mjs).

import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";

const root = new URL("..", import.meta.url).pathname;
const filename = join(root, "crates/one/src/lib.rs");
const full = { count: 4, covered: 4 };

function gate({ lines = full, branches = full, segments = [], cases = [], functions = [] }) {
  const folder = mkdtempSync(join(tmpdir(), "coverage-gate-"));
  const path = join(folder, "coverage.json");
  const files = [{ filename, summary: { lines, branches }, segments, branches: cases }];
  writeFileSync(path, JSON.stringify({ data: [{ files, functions }] }));
  const { status, stdout, stderr } = spawnSync("node", [join(root, "tools/coverage-gate.mjs"), path, "100"], { encoding: "utf8" });
  rmSync(folder, { recursive: true });
  return { status, stdout, stderr };
}

test("everything reached passes", () => {
  const { status, stdout } = gate({});
  assert.equal(status, 0);
  assert.match(stdout, /\| \*\*Total\*\* \| 4 of 4 \| 100\.00% \| 4 of 4 \| 100\.00% \|/);
  assert.doesNotMatch(stdout, /lib\.rs/);
});

test("lines and conditions that were not reached are named", () => {
  const segments = [
    [3, 1, 1, true, true, false],
    [5, 1, 0, true, true, false],
    [7, 1, 2, true, true, false],
  ];
  const cases = [[3, 8, 3, 12, 4, 0, 0, 0, 4]];
  const { status, stdout, stderr } = gate({ lines: { count: 4, covered: 2 }, branches: { count: 2, covered: 1 }, segments, cases });
  assert.equal(status, 1);
  assert.match(stdout, /crates\/one\/src\/lib\.rs\n {2}lines 5, 6\n {2}branches 3:8 never false\n/);
  assert.match(stderr, /lines 50\.00%, below 100%/);
  assert.match(stderr, /branches 50\.00%, below 100%/);
});

// It counts as a line of its own, so the total is short of one that the lines
// do not show.
test("a function on a line that ran is named too", () => {
  const at = (line, count) => ({ count, filenames: [filename], regions: [[line, 20, line, 40, count, 0, 0, 0]] });
  const segments = [[3, 1, 1, true, true, false]];
  const functions = [at(3, 0), at(8, 0), at(8, 2), { ...at(9, 0), filenames: ["/elsewhere.rs"] }];
  const { status, stdout } = gate({ lines: { count: 4, covered: 3 }, segments, functions });
  assert.equal(status, 1);
  assert.match(stdout, /lib\.rs\n {2}functions 3\n/);
});

test("a report without branches does not pass", () => {
  const { status, stderr } = gate({ branches: { count: 0, covered: 0 } });
  assert.equal(status, 1);
  assert.match(stderr, /no branches in the report/);
});
