#!/usr/bin/env node
/* Smoke-test the sparse-checkout command documented in docs/learn/README.md.
 *
 * The documentation clones main. Before the learning path reaches main, CI
 * clones the pull-request branch (GITHUB_HEAD_REF); on push events the ref
 * is GITHUB_REF_NAME. Both are then pinned down to the exact commit under
 * test through GITHUB_SHA, so the smoke test always exercises the tree CI
 * is building. The sparse checkout itself is the behavior under test.
 *
 * GitHub sets CI environment variables even when they do not apply to the
 * event - GITHUB_HEAD_REF is present but EMPTY on push events - so empty
 * strings must fall through to the next source. `??` alone is not enough:
 * an empty GITHUB_HEAD_REF used to win the chain and produce
 * `git clone --branch "" <url>`, failing every main push with exit 128.
 */

import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { existsSync, mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { pathToFileURL } from "node:url";

/** The first value that is a non-empty, non-whitespace string, or undefined. */
export function firstNonEmpty(...values) {
  for (const v of values) {
    if (typeof v === "string" && v.trim().length > 0) return v.trim();
  }
  return undefined;
}

/** The ref to clone: explicit override, then the pull-request branch, then
 * the pushed ref, then whatever branch the local checkout is on, then the
 * documented default. */
export function resolveRef(env, localBranch) {
  return (
    firstNonEmpty(
      env.LEARN_SPARSE_REF,
      env.GITHUB_HEAD_REF,
      env.GITHUB_REF_NAME,
      localBranch,
    ) ?? "main"
  );
}

/** The exact commit under test, when the environment knows one. */
export function resolveSha(env) {
  return firstNonEmpty(env.LEARN_SPARSE_SHA, env.GITHUB_SHA);
}

/** main needs no --branch: the clone then matches the documented command
 * verbatim. Anything else names the branch explicitly. */
export function cloneArgs(url, checkout, ref) {
  const args = ["clone", "--depth", "1", "--filter=blob:none", "--sparse"];
  if (ref !== "main") args.push("--branch", ref);
  args.push(url, checkout);
  return args;
}

function git(args, cwd) {
  const res = spawnSync("git", args, { cwd, encoding: "utf8" });
  if (res.error) throw res.error;
  if (res.status !== 0) {
    throw new Error(
      `git ${args.join(" ")} failed with exit ${res.status}\n${res.stdout}${res.stderr}`,
    );
  }
}

function main() {
  const url = process.env.LEARN_SPARSE_URL ?? "https://github.com/PylairHQ/Pylair.git";
  const localBranch = spawnSync("git", ["branch", "--show-current"], { encoding: "utf8" })
    .stdout.trim();
  const ref = resolveRef(process.env, localBranch);
  const sha = resolveSha(process.env);
  const step = process.env.LEARN_SPARSE_STEP ?? "01-first-app";
  const parent = mkdtempSync(join(tmpdir(), "pylair-learn-sparse-"));
  const checkout = join(parent, "pylair-learn");

  try {
    git(cloneArgs(url, checkout, ref), parent);
    if (sha) {
      // The branch clone is a starting point, not necessarily the commit
      // under test: on pull requests GITHUB_SHA is the merge commit, and a
      // branch tip can race ahead of a push. Fetch the exact commit (the
      // merge commit is reachable through refs/pull/N/merge, a pushed
      // commit through its branch) and detach onto it.
      git(["fetch", "--depth", "1", "origin", sha], checkout);
      git(["checkout", "--detach", "FETCH_HEAD"], checkout);
    }
    git(["sparse-checkout", "set", `examples/learn/${step}`], checkout);
    const root = join(checkout, "examples", "learn", step);
    for (const rel of ["package.json", "pyproject.toml", "backend/app.py", "src/App.tsx"]) {
      assert.ok(existsSync(join(root, rel)), `${step}/${rel} missing after sparse checkout`);
    }
    console.log(`check-learn-sparse: ${step} fetched from ${url} at ${sha ?? ref}`);
  } finally {
    rmSync(parent, { recursive: true, force: true });
  }
}

if (import.meta.url === pathToFileURL(process.argv[1] ?? "").href) main();
