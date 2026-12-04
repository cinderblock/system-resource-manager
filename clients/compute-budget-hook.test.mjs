// Run with `node --test clients/compute-budget-hook.test.mjs`.

import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { unbudgeted } from "./compute-budget-hook.mjs";

const hook = join(dirname(fileURLToPath(import.meta.url)), "compute-budget-hook.mjs");

test("heavy commands outside the budget are caught", () => {
  for (const [command, found] of [
    ["cargo test --workspace", "cargo test"],
    ["cd crates && cargo build --release -j 8", "cargo build"],
    ["RUST_LOG=debug cargo +nightly clippy --all-targets", "cargo +nightly clippy"],
    ["timeout 600 bun src/cli.ts test --no-daemon", "bun src/cli.ts test"],
    ["npx playwright test", "playwright test"],
    ["bun run test:e2e 2>&1 | tail -20", "bun run test:e2e"],
    ["bun test", "bun test"],
    ["git pull; ctest -j8", "ctest"],
  ]) {
    assert.equal(unbudgeted(command), found, command);
  }
});

test("budgeted, remote and ordinary commands pass", () => {
  for (const command of [
    '~/.srm/bin/srmctl run --slots 4 --label "srm tests" -- cargo test --workspace',
    "srmctl.exe run --slots 2 -- bun run build",
    'node ~/.claude/bin/cpu-slots.mjs run --slots 3 -- bun test',
    "rbuild cargo test",
    "ssh build-box 'cargo test'",
    "cargo fmt --all -- --check",
    "cargo check -p srmd",
    "git status && git log --oneline -3",
    'git commit -m "cargo test passes now"',
    "git commit -F - <<'EOF'\nRun cargo test before pushing\nEOF",
    "grep -rn 'cargo build' docs/",
    "cargo test -p srmd broker::tests::one # srm: small",
  ]) {
    assert.equal(unbudgeted(command), null, command);
  }
});

function runHook(command, { installed }) {
  const home = mkdtempSync(join(tmpdir(), "srm-hook-"));
  try {
    if (installed) {
      mkdirSync(join(home, "bin"));
      const ctl = process.platform === "win32" ? "srmctl.exe" : "srmctl";
      writeFileSync(join(home, "bin", ctl), "");
    }
    return spawnSync("node", [hook], {
      input: JSON.stringify({ tool_name: "Bash", tool_input: { command } }),
      env: { ...process.env, SRM_HOME: home },
      encoding: "utf8",
      windowsHide: true,
    });
  } finally {
    rmSync(home, { recursive: true });
  }
}

test("the hook denies with a reason that says how to fix it", () => {
  const result = runHook("cargo test", { installed: true });
  assert.equal(result.status, 0, result.stderr);
  const output = JSON.parse(result.stdout).hookSpecificOutput;
  assert.equal(output.permissionDecision, "deny");
  assert.match(output.permissionDecisionReason, /srmctl run --slots N/);
});

test("the hook allows ordinary commands silently", () => {
  const result = runHook("git status", { installed: true });
  assert.equal(result.status, 0, result.stderr);
  assert.equal(result.stdout, "");
});

test("the hook does nothing on a machine without srmctl", () => {
  const result = runHook("cargo test", { installed: false });
  assert.equal(result.status, 0, result.stderr);
  assert.equal(result.stdout, "");
});
