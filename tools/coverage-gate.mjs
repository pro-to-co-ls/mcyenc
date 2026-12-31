#!/usr/bin/env node
// Reads a cargo-llvm-cov JSON export, prints a per-directory table of line
// and branch coverage to the log (thinnest directory first, raw counts
// summed, never averaged per-file percentages) and what was not reached, and
// exits non-zero when lines or branches are below a floor.
//
// The step summary is scripts/coverage-summary.mjs's: one producer (the
// coverage report), two renderers.
//
// Usage: node tools/coverage-gate.mjs <coverage.json> [floor]
//   floor defaults to 0, which never fails (report mode).

import { readFileSync } from "node:fs";
import { dirname, relative, sep } from "node:path";
import { fileURLToPath } from "node:url";

const repoRoot = dirname(dirname(fileURLToPath(import.meta.url)));
const KINDS = ["lines", "branches"];

const pathOf = (filename) => relative(repoRoot, filename).split(sep).join("/");
const percent = ({ covered, count }) => (count === 0 ? 100 : (covered / count) * 100);
const cell = (one) => `${one.covered} of ${one.count} | ${percent(one).toFixed(2)}%`;
const row = (label, kinds) => `| ${label} | ${KINDS.map((kind) => cell(kinds[kind])).join(" | ")} |`;

function sum(files) {
  const total = Object.fromEntries(KINDS.map((kind) => [kind, { covered: 0, count: 0 }]));
  for (const { summary } of files) {
    for (const kind of KINDS) {
      total[kind].covered += summary[kind]?.covered ?? 0;
      total[kind].count += summary[kind]?.count ?? 0;
    }
  }
  return total;
}

function table(files, total) {
  const areas = Map.groupBy(files, (file) => dirname(pathOf(file.filename)));
  const rows = [...areas].map(([area, some]) => ({ area, kinds: sum(some) }));
  const thinnest = ({ kinds }) => Math.min(...KINDS.map((kind) => percent(kinds[kind])));
  rows.sort((a, b) => thinnest(a) - thinnest(b) || a.area.localeCompare(b.area));
  return ["| Directory | Lines | % | Branches | % |", "| --- | --- | --- | --- | --- |", ...rows.map(({ area, kinds }) => row(area, kinds)), row("**Total**", total)].join("\n");
}

// The lines of a file that nothing ran. A segment says how often the code
// from its place to the next one ran.
function missedLines({ segments }) {
  const best = new Map();
  const note = (line, count) => best.set(line, Math.max(best.get(line) ?? 0, count));
  for (const [at, [line, , count, hasCount, , isGap]] of segments.entries()) {
    if (!hasCount || isGap) continue;
    const next = segments[at + 1];
    const last = next ? (next[1] === 1 ? next[0] - 1 : next[0]) : line;
    for (let one = line; one <= last; one++) note(one, count);
  }
  return [...best].filter(([, count]) => count === 0).map(([line]) => line).sort((a, b) => a - b);
}

// Conditions that were only ever true, or only ever false. A generic function
// is listed once for each type it was built for, and any of them counts.
function missedBranches({ branches = [] }) {
  const seen = new Map();
  for (const [line, column, , , whenTrue, whenFalse] of branches) {
    const place = `${line}:${column}`;
    const known = seen.get(place) ?? [0, 0];
    seen.set(place, [known[0] + whenTrue, known[1] + whenFalse]);
  }
  return [...seen].flatMap(([place, [whenTrue, whenFalse]]) => (whenTrue && whenFalse ? [] : [`${place} never ${whenTrue ? "false" : "true"}`]));
}

// The lines where a function starts that nothing ran. A closure at the end of a
// line that ran is one: it counts as a line of its own. Generic ones are listed
// as above.
function missedFunctions({ filename }, functions = []) {
  const seen = new Map();
  for (const { filenames, regions, count } of functions) {
    if (filenames[0] !== filename) continue;
    const [line, column] = regions[0];
    const place = `${line}:${column}`;
    seen.set(place, { line, count: (seen.get(place)?.count ?? 0) + count });
  }
  const lines = [...seen.values()].filter(({ count }) => count === 0).map(({ line }) => line);
  return [...new Set(lines)].sort((a, b) => a - b);
}

const [, , path, floor = "0"] = process.argv;
if (!path || Number.isNaN(Number(floor))) {
  console.error("usage: node tools/coverage-gate.mjs <coverage.json> [floor]");
  process.exit(1);
}
const report = JSON.parse(readFileSync(path, "utf8")).data?.[0];
if (!report) throw new Error(`no data[0] in ${path}`);

const total = sum(report.files);
console.log(table(report.files, total));
for (const file of report.files) {
  const isFull = KINDS.every((kind) => percent(file.summary[kind] ?? { covered: 0, count: 0 }) === 100);
  if (isFull) continue;
  const lines = missedLines(file);
  const functions = missedFunctions(file, report.functions);
  const branches = missedBranches(file);
  console.log(`\n${pathOf(file.filename)}`);
  if (lines.length > 0) console.log(`  lines ${lines.join(", ")}`);
  if (functions.length > 0) console.log(`  functions ${functions.join(", ")}`);
  if (branches.length > 0) console.log(`  branches ${branches.join(", ")}`);
}

// An export without branches says nothing about them.
const isMeasured = total.branches.count > 0;
const low = KINDS.filter((kind) => percent(total[kind]) < Number(floor));
if (Number(floor) > 0 && !isMeasured) console.error("coverage gate failed: no branches in the report");
for (const kind of low) console.error(`coverage gate failed: ${kind} ${percent(total[kind]).toFixed(2)}%, below ${floor}%`);
process.exit(Number(floor) > 0 && (low.length > 0 || !isMeasured) ? 1 : 0);
