// What .gitignore keeps out of a commit, asked of git itself in an empty
// repository that holds nothing but a copy of the file.

import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { copyFileSync, mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { after, test } from "node:test";

const root = new URL("..", import.meta.url).pathname;
const folder = mkdtempSync(join(tmpdir(), "gitignore-"));
const git = (...args) => spawnSync("git", args, { cwd: folder, encoding: "utf8" });

assert.equal(git("init", "--quiet").status, 0, "git init");
copyFileSync(join(root, ".gitignore"), join(folder, ".gitignore"));
after(() => rmSync(folder, { recursive: true }));

// Exit status 0: ignored. 1: not ignored.
const isIgnored = (path) => git("check-ignore", "--quiet", "--no-index", path).status === 0;

test("assistant files are ignored at any depth", () => {
  const paths = [
    "CLAUDE.md",
    "CLAUDE.local.md",
    "src/CLAUDE.md",
    "src/ui/CLAUDE.local.md",
    ".claude/settings.json",
    ".claude/settings.local.json",
    "tests/.claude/notes.md",
    ".mcp.json",
    ".superpowers/sdd/plan/progress.md",
    "docs/superpowers/specs/design.md",
    "docs/superpowers/plans/plan.md",
  ];
  for (const path of paths) {
    assert.ok(isIgnored(path), `${path} is not ignored`);
  }
});

test("the project's own files are not ignored", () => {
  const paths = ["README.md", "docs/usage.md", "src/main.rs", "tests/run.rs", ".github/workflows/ci.yml", "Cargo.lock"];
  for (const path of paths) {
    assert.ok(!isIgnored(path), `${path} is ignored`);
  }
});
