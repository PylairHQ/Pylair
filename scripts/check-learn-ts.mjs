#!/usr/bin/env node
/* TypeScript and sparse-checkout checks for the learning-path examples.
 *
 * The examples are standalone apps, deliberately outside the pnpm workspace.
 * This script reproduces the user-facing setup in each one: npm install,
 * uv sync, codegen, then a strict tsc pass. It never touches the network
 * beyond package resolution; the Python runtime harness lives in the Python
 * lane.
 */

import { readdirSync, existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { join, dirname } from "node:path";
import { spawn, spawnSync } from "node:child_process";
import { tmpdir } from "node:os";
import { fileURLToPath } from "node:url";
import http from "node:http";

const root = join(dirname(fileURLToPath(import.meta.url)), "..");
const learn = join(root, "examples", "learn");
const shell = process.platform === "win32";
const CHECK_DEADLINE_MS = 6 * 60 * 1000;
let deadline = Number.POSITIVE_INFINITY;

function quoted(command) {
  return command.map((x, i) => (i === 0 ? x : `"${x.replaceAll('"', '\\"')}"`)).join(" ");
}

function remainingTime() {
  const left = deadline - Date.now();
  if (left <= 0) throw new Error("check-learn-ts exceeded its six-minute deadline");
  return left;
}

function run(cmd, args, cwd, timeoutMs) {
  const command = [cmd, ...args].join(" ");
  const options = { cwd, stdio: "inherit" };
  if (timeoutMs) options.timeout = timeoutMs;
  const res = shell
    ? spawnSync(quoted([cmd, ...args]), { ...options, shell: true })
    : spawnSync(cmd, args, options);
  if (res.error) {
    if (res.error.code === "ETIMEDOUT") {
      throw new Error(`${command} timed out after ${Math.round((timeoutMs ?? 0) / 1000)}s in ${cwd}`);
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

function runAsync(cmd, args, cwd, timeoutMs) {
  const command = [cmd, ...args].join(" ");
  const options = { cwd, stdio: "inherit" };
  const child = shell
    ? spawn(quoted([cmd, ...args]), { ...options, shell: true })
    : spawn(cmd, args, options);
  return new Promise((resolve, reject) => {
    let timedOut = false;
    const timer = timeoutMs
      ? setTimeout(() => {
          timedOut = true;
          child.kill("SIGTERM");
        }, timeoutMs)
      : null;
    child.on("error", (error) => {
      if (timer) clearTimeout(timer);
      reject(error);
    });
    child.on("close", (status, signal) => {
      if (timer) clearTimeout(timer);
      if (timedOut) {
        reject(new Error(`${command} timed out after ${Math.round((timeoutMs ?? 0) / 1000)}s in ${cwd}`));
      } else if (signal) {
        reject(new Error(`${command} terminated by ${signal} in ${cwd}`));
      } else if (status !== 0) {
        reject(new Error(`${command} failed in ${cwd} with exit ${status}`));
      } else {
        resolve();
      }
    });
  });
}

function capture(cmd, args, cwd) {
  const res = shell
    ? spawnSync(quoted([cmd, ...args]), { cwd, encoding: "utf8", shell: true })
    : spawnSync(cmd, args, { cwd, encoding: "utf8" });
  if (res.error) throw res.error;
  if (res.status !== 0) {
    throw new Error(`${[cmd, ...args].join(" ")} failed in ${cwd}: ${res.stderr}`);
  }
  return res.stdout;
}

const steps = readdirSync(learn)
  .filter((name) => /^\d\d-/.test(name) && existsSync(join(learn, name, "package.json")))
  .sort();

if (steps.length === 0) {
  console.error("check-learn-ts: no learning examples found");
  process.exit(1);
}

run("pnpm", ["--filter", "@pylair/client", "build"], root);
run("pnpm", ["--filter", "@pylair/cli", "build"], root);

const packDir = mkdtempSync(join(tmpdir(), "pylair-learn-packs-"));
const npmCacheDir = mkdtempSync(join(tmpdir(), "pylair-learn-npm-cache-"));
const tarballs = new Map();
const tarballInfo = new Map();
const packuments = new Map();
for (const pkg of ["client", "cli"]) {
  const out = capture(
    "npm",
    ["pack", "--pack-destination", packDir, "--json"],
    join(root, "packages", pkg),
  );
  const info = JSON.parse(out)[0];
  const [scope, short] = info.name.split("/");
  const tarballPath = `/${scope}/${short}/-/${short}-${info.version}.tgz`;
  tarballs.set(tarballPath, join(packDir, info.filename));
  tarballInfo.set(tarballPath, info);
  packuments.set(`/${info.name}`, {
    tarballPath,
    document: {
      name: info.name,
      "dist-tags": { next: info.version },
      versions: {
        [info.version]: {
          name: info.name,
          version: info.version,
          dist: { integrity: info.integrity, tarball: "" },
        },
      },
    },
  });
}

const shimRequests = [];
const unexpectedShimRequests = [];
const registryServer = http.createServer((req, res) => {
  try {
    const path = decodeURIComponent(new URL(req.url, "http://localhost").pathname);
    shimRequests.push(path);
    const local = tarballs.get(path);
    if (local) {
      res.writeHead(200, { "content-type": "application/octet-stream" });
      res.end(readFileSync(local));
      return;
    }
    const packument = packuments.get(path);
    if (packument) {
      const document = structuredClone(packument.document);
      const version = Object.keys(document.versions)[0];
      document.versions[version].dist.tarball = `${registry}${packument.tarballPath}`;
      res.writeHead(200, { "content-type": "application/vnd.npm.install-v1+json" });
      res.end(JSON.stringify(document));
      return;
    }
    unexpectedShimRequests.push(path);
    res.writeHead(502, { "content-type": "text/plain" });
    res.end(`learning shim received an unexpected non-Pylair registry request: ${path}`);
  } catch (error) {
    res.writeHead(500);
    res.end(String(error?.stack ?? error));
  }
});
// The shim serves two small local tarballs only. Bound header and whole-
// request time so a regression fails in seconds, not after a long CI stall.
registryServer.headersTimeout = 5_000;
registryServer.requestTimeout = 15_000;
registryServer.keepAliveTimeout = 5_000;
await new Promise((resolve) => registryServer.listen(0, "127.0.0.1", resolve));
const registry = `http://127.0.0.1:${registryServer.address().port}`;

deadline = Date.now() + CHECK_DEADLINE_MS;
try {
  for (const step of steps) {
    const cwd = join(learn, step);
    console.log(`check-learn-ts: ${step}`);
    // npm rewrites registry.npmjs.org lock URLs to --registry by default
    // (replace-registry-host=npmjs). Disable that rewriting and point only
    // the two unpublished Pylair tarball URLs at the shim for exactly the
    // duration of npm ci, then restore the committed bytes. Everything else
    // keeps using registry.npmjs.org directly with its committed integrity.
    const lockPath = join(cwd, "package-lock.json");
    const originalLock = readFileSync(lockPath, "utf8");
    const lock = JSON.parse(originalLock);
    for (const entry of Object.values(lock.packages ?? {})) {
      if (!entry || typeof entry !== "object" || typeof entry.resolved !== "string") continue;
      for (const [path, info] of tarballInfo) {
        if (entry.resolved === `https://registry.npmjs.org${path}`) {
          entry.resolved = `${registry}${path}`;
          // Pins PRs commit no integrity for the two Pylair entries (the
          // correct hash cannot exist before the publish; see the release
          // order in docs/maintainers/HANDOFF.md), and a fresh pack need
          // not match any older committed value either, because npm pack
          // output is not byte-reproducible across hosts. This pre-publish
          // harness checks installability and dependency resolution with
          // the artifacts it just built, verified against their own
          // integrity here. Keep every non-Pylair integrity byte locked.
          entry.integrity = info.integrity;
        }
      }
    }
    writeFileSync(lockPath, `${JSON.stringify(lock, null, 2)}\n`);
    try {
      // This must be asynchronous: the shim lives in this same Node process,
      // and a synchronous spawn would block the event loop that has to answer
      // npm's tarball requests.
      await runAsync(
        "npm",
        [
          "ci",
          "--ignore-scripts",
          "--no-audit",
          "--no-fund",
          "--prefer-offline",
          "--cache",
          npmCacheDir,
          "--registry",
          registry,
          "--replace-registry-host=never",
          "--update-notifier=false",
        ],
        cwd,
        remainingTime(),
      );
    } finally {
      writeFileSync(lockPath, originalLock);
    }
    run("uv", ["sync", "--frozen"], cwd, remainingTime());
    run(
      "npx",
      ["pylair", "codegen", "--module", "backend.app", "--out", "src/api.generated.ts"],
      cwd,
      remainingTime(),
    );
    run("npx", ["tsc", "--noEmit"], cwd, remainingTime());
    // Shipping and binary declarations are validated without building
    // installers or requiring the host GUI toolchain in the JS lane.
    if (/^0[45]-/.test(step)) {
      run("node", [join(root, "scripts", "check-learn-build-config.mjs"), cwd], root, remainingTime());
    }
  }

  const tarballRequests = shimRequests.filter((path) => tarballs.has(path)).length;
  const packumentRequests = shimRequests.filter((path) => packuments.has(path)).length;
  console.log(
    `check-learn-ts: shim served ${shimRequests.length} request(s): ` +
      `${tarballRequests} tarball(s), ${packumentRequests} packument(s)`,
  );
  if (unexpectedShimRequests.length > 0) {
    throw new Error(
      `learning shim received non-Pylair registry request(s): ${unexpectedShimRequests.join(", ")}`,
    );
  }
  if (tarballRequests < 2) {
    throw new Error(
      `learning shim served ${tarballRequests} Pylair tarball request(s); expected both unpublished tarballs`,
    );
  }

  run("node", [join(root, "scripts", "check-learn-sparse.mjs")], root, remainingTime());
} finally {
  registryServer.close();
  registryServer.closeAllConnections?.();
  rmSync(packDir, { recursive: true, force: true });
  rmSync(npmCacheDir, { recursive: true, force: true });
}
console.log(`check-learn-ts: ${steps.length} step(s) typechecked`);
