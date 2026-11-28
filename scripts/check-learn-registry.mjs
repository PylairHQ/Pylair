#!/usr/bin/env node
/* Post-publish install check for the learning-path examples.
 *
 * check-learn-ts.mjs proves the examples typecheck against freshly packed
 * tarballs BEFORE a publish (through a shim, because the pinned versions do
 * not exist on the registry yet). This script is the other half: AFTER the
 * publish, it reproduces exactly what a reader does — plain `npm ci`
 * against the real registry with the committed lockfiles, no shim, no
 * rewriting — then uv sync, codegen and a strict tsc pass. A stale or
 * wrong @pylair integrity hash in a committed package-lock.json fails here
 * (EINTEGRITY) instead of in a reader's terminal. Runs in
 * acceptance-registry.yml's registry mode only.
 */

import { readdirSync, existsSync } from "node:fs";
import { join, dirname } from "node:path";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";

const root = join(dirname(fileURLToPath(import.meta.url)), "..");
const learn = join(root, "examples", "learn");
const shell = process.platform === "win32";
const COMMAND_TIMEOUT_MS = 5 * 60 * 1000;

function quoted(command) {
  return command.map((x, i) => (i === 0 ? x : `"${x.replaceAll('"', '\\"')}"`)).join(" ");
}

function run(cmd, args, cwd) {
  const command = [cmd, ...args].join(" ");
  const options = { cwd, stdio: "inherit", timeout: COMMAND_TIMEOUT_MS };
  const res = shell
    ? spawnSync(quoted([cmd, ...args]), { ...options, shell: true })
    : spawnSync(cmd, args, options);
  if (res.error) {
    if (res.error.code === "ETIMEDOUT") {
      throw new Error(`${command} timed out in ${cwd}`);
    }
    throw res.error;
  }
  if (res.signal) {
    throw new Error(`${command} terminated by ${res.signal} in ${cwd}`);
  }
  if (res.status !== 0) {
    throw new Error(`${command} failed in ${cwd} with exit ${res.status}`);
  }
}

const steps = readdirSync(learn)
  .filter((name) => /^\d\d-/.test(name) && existsSync(join(learn, name, "package.json")))
  .sort();

if (steps.length === 0) {
  console.error("check-learn-registry: no learning examples found");
  process.exit(1);
}

for (const step of steps) {
  const cwd = join(learn, step);
  console.log(`check-learn-registry: ${step}`);
  // Exactly what a reader runs: the committed lockfile against the live
  // registry. No cache tricks either — a cold install is the reader's
  // first-run experience and the integrity verification must cover it.
  run("npm", ["ci", "--ignore-scripts", "--no-audit", "--no-fund"], cwd);
  run("uv", ["sync", "--frozen"], cwd);
  run(
    "npx",
    ["pylair", "codegen", "--module", "backend.app", "--out", "src/api.generated.ts"],
    cwd,
  );
  run("npx", ["tsc", "--noEmit"], cwd);
}

console.log(`check-learn-registry: ${steps.length} step(s) installed and typechecked`);
