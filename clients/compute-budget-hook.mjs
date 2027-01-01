/**
 * A Claude Code `PreToolUse` hook that stops heavy commands from running outside the
 * machine's compute budget.
 *
 * Load the budget can't see is load it can't share. Test suites run straight from an
 * agent's shell took 3 to 7 cores that nothing accounted for, so a benchmark that needed
 * a quiet machine redid its samples, held its slots for hours, and everything queued
 * behind it. Telling the agent at the moment it runs the command is what changes that:
 * it rewrites the command under `srmctl run` and tries again.
 *
 * Installed to `~/.claude/hooks/` by `scripts/install.ps1`, and registered in
 * `~/.claude/settings.json`:
 *
 *   "PreToolUse": [{ "matcher": "Bash|PowerShell", "hooks": [{ "type": "command",
 *     "command": "node ~/.claude/hooks/compute-budget-hook.mjs", "timeout": 5 }] }]
 *
 * Does nothing on a machine without `srmctl`. A command that really is small (an
 * incremental build of one crate, one test) says so with `# srm: small`.
 */

import { existsSync, readFileSync } from "node:fs";
import { homedir } from "node:os";
import { join } from "node:path";
import { pathToFileURL } from "node:url";

const WINDOWS = process.platform === "win32";
const HOME = process.env.SRM_HOME ?? join(homedir(), ".srm");
const CTL = join(HOME, "bin", WINDOWS ? "srmctl.exe" : "srmctl");

/** Says the command is small on purpose. */
const SMALL = /#\s*srm:\s*small\b/;

/** Commands that are already budgeted, or run elsewhere. */
const BUDGETED = /^(\S*[\\/])?(srmctl(\.exe)?\s+run\b|rbuild\b|ssh\b|\S*cpu-slots\.mjs\s+run\b|node\s+\S*cpu-slots\.mjs\s+run\b)/;

/** Prefixes that only change how the next command runs. */
const WRAPPERS = [
  /^\w+=\S*\s+/, // VAR=value
  /^(env|time|nohup|exec|command)\s+/,
  /^timeout\s+(-\S+\s+)*\S+\s+/,
  /^nice\s+(-n\s*\S+\s+|-\d+\s+)?/,
  /^(npx|bunx|pnpx)\s+(--?\S+\s+)*/,
  /^(pnpm|yarn)\s+(exec|dlx)\s+/,
  /^&\s*/, // PowerShell's call operator
];

/** Heavy work, by how it starts. Extend as new offenders show up. */
const HEAVY = [
  /^cargo\s+(\+\S+\s+)?(build|b|test|t|nextest|bench|clippy)\b/,
  /^(bun|npm|pnpm|yarn)\s+(run\s+)?(test|build|e2e)([:.-][\w:.-]*)?\b/,
  /^(bun|node|deno)\s+\S*cli\.[cm]?[jt]s\s+test\b/,
  /^playwright\s+test\b/,
  /^(vitest|jest|ctest|ninja|msbuild|gradlew?|mvn)\b/,
  /^cmake\s+--build\b/,
  /^meson\s+(compile|test)\b/,
  /^dotnet\s+(build|test)\b/,
  /^go\s+(build|test)\b/,
];

/** Drop what is text rather than commands: heredoc bodies, quoted strings, comments. */
function code(command) {
  return command
    .replace(/<<-?\s*(['"]?)(\w+)\1[^\n]*\n[\s\S]*?\n\s*\2\s*(\n|$)/g, "\n")
    .replace(/'[^']*'/g, "''")
    .replace(/"(\\.|[^"\\])*"/g, '""')
    .replace(/(^|\s)#[^\n]*/g, "$1");
}

function strip(segment) {
  let rest = segment.trim();
  for (let changed = true; changed; ) {
    changed = false;
    for (const wrapper of WRAPPERS) {
      const next = rest.replace(wrapper, "");
      if (next !== rest) {
        rest = next.trimStart();
        changed = true;
      }
    }
  }
  return rest;
}

/**
 * The heavy part of `command` that runs outside the budget, or `null`.
 */
export function unbudgeted(command) {
  if (SMALL.test(command)) return null;
  for (const segment of code(command).split(/&&|\|\||[;|\n]|\$\(|`/)) {
    const rest = strip(segment);
    if (BUDGETED.test(rest)) continue;
    const heavy = HEAVY.map((pattern) => pattern.exec(rest)).find(Boolean);
    if (heavy) return heavy[0];
  }
  return null;
}

export function reason(found) {
  return [
    `\`${found}\` is heavy work, and this command runs it outside the machine's compute budget.`,
    `If this machine has a build host (\`rbuild\`), run it there. Otherwise run it inside the budget, with slots`,
    `matching its parallelism (see the compute-budget skill):`,
    `  ~/.srm/bin/srmctl run --slots N --label "<repo> <what>" -- <command>`,
    `If it really is small (an incremental build of one crate, a single test), add \`# srm: small\` to the command.`,
  ].join("\n");
}

function main() {
  if (!existsSync(CTL)) return;
  const input = JSON.parse(readFileSync(0, "utf8"));
  const command = input.tool_input?.command;
  if (typeof command !== "string") return;
  const found = unbudgeted(command);
  if (!found) return;
  process.stdout.write(
    JSON.stringify({
      hookSpecificOutput: {
        hookEventName: "PreToolUse",
        permissionDecision: "deny",
        permissionDecisionReason: reason(found),
      },
    }),
  );
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) main();
