#!/usr/bin/env node
/* Measure the staged or installed torch bundle and run bundled-python probes. */

import { spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { performance } from "node:perf_hooks";

function parseArgs(argv) {
  const out = {};
  for (let i = 0; i < argv.length; i += 2) {
    const key = argv[i];
    if (!key.startsWith("--")) throw new Error(`bad argument ${key}`);
    out[key.slice(2)] = argv[i + 1];
  }
  return out;
}

function required(args, name) {
  if (!args[name]) throw new Error(`missing --${name}`);
  return path.resolve(args[name]);
}

function walk(root) {
  const files = [];
  const dirs = [];
  const visit = (dir) => {
    for (const ent of fs.readdirSync(dir, { withFileTypes: true })) {
      const p = path.join(dir, ent.name);
      if (ent.isDirectory()) {
        dirs.push(p);
        visit(p);
      } else {
        files.push(p);
      }
    }
  };
  visit(root);
  return { files, dirs };
}

function dirSize(root) {
  if (!fs.existsSync(root)) return 0;
  let total = 0;
  const visit = (dir) => {
    for (const ent of fs.readdirSync(dir, { withFileTypes: true })) {
      const p = path.join(dir, ent.name);
      if (ent.isDirectory()) {
        visit(p);
      } else {
        total += fs.lstatSync(p).size;
      }
    }
  };
  visit(root);
  return total;
}

function relPosix(root, p) {
  return path.relative(root, p).split(path.sep).join("/");
}

function mib(bytes) {
  return Math.round((bytes / 1024 ** 2) * 10) / 10;
}

function immediateDirSizes(root, prefix = "") {
  if (!fs.existsSync(root)) return [];
  return fs
    .readdirSync(root, { withFileTypes: true })
    .filter((e) => e.isDirectory())
    .map((e) => {
      const p = path.join(root, e.name);
      const rel = prefix ? `${prefix}/${e.name}` : e.name;
      return { path: rel, bytes: dirSize(p), mib: mib(dirSize(p)) };
    })
    .sort((a, b) => b.bytes - a.bytes);
}

function artifactFiles(bundleDir) {
  if (!fs.existsSync(bundleDir)) return [];
  const wanted = new Set([".exe", ".dmg", ".deb", ".appimage"]);
  const out = [];
  const visit = (dir) => {
    for (const ent of fs.readdirSync(dir, { withFileTypes: true })) {
      const p = path.join(dir, ent.name);
      if (ent.isDirectory()) {
        if (ent.name.endsWith(".app")) continue;
        visit(p);
      } else if (wanted.has(path.extname(ent.name).toLowerCase())) {
        const bytes = fs.statSync(p).size;
        out.push({ path: relPosix(bundleDir, p), bytes, mib: mib(bytes) });
      }
    }
  };
  visit(bundleDir);
  return out.sort((a, b) => a.path.localeCompare(b.path));
}

function findFirstAppDir(bundleDir) {
  const macDir = path.join(bundleDir, "macos");
  if (!fs.existsSync(macDir)) return null;
  const hit = fs.readdirSync(macDir).find((e) => e.endsWith(".app"));
  return hit ? path.join(macDir, hit) : null;
}

function pathLengthReport(root) {
  const rows = walk(root).files.map((p) => {
    const rel = relPosix(root, p);
    return { path: rel, relativeLength: rel.length, fullLength: p.length };
  });
  rows.sort((a, b) => b.relativeLength - a.relativeLength);
  return {
    maxRelativeLength: rows[0]?.relativeLength ?? 0,
    maxFullLengthInMeasurement: rows.reduce((n, r) => Math.max(n, r.fullLength), 0),
    countRelativeAtLeast180: rows.filter((r) => r.relativeLength >= 180).length,
    countRelativeAtLeast240: rows.filter((r) => r.relativeLength >= 240).length,
    longest: rows.slice(0, 10),
  };
}

function extensionReport(sitePackages) {
  const exts = [".a", ".lib", ".pdb"];
  const stats = Object.fromEntries(exts.map((e) => [e, { count: 0, bytes: 0, mib: 0 }]));
  for (const p of walk(sitePackages).files) {
    const ext = path.extname(p).toLowerCase();
    if (stats[ext]) {
      stats[ext].count += 1;
      stats[ext].bytes += fs.lstatSync(p).size;
    }
  }
  for (const e of exts) stats[e].mib = mib(stats[e].bytes);
  return stats;
}

function pruneCandidates(sitePackages) {
  const candidates = [];
  const dirCandidate = (rel, assessment) => {
    const p = path.join(sitePackages, ...rel.split("/"));
    if (!fs.existsSync(p)) return;
    const bytes = dirSize(p);
    candidates.push({ path: rel, bytes, mib: mib(bytes), assessment });
  };
  dirCandidate(
    "torch/include",
    "safe for Python-only use: headers are needed only when compiling C++ extensions",
  );
  dirCandidate(
    "torch/share",
    "safe for Python-only use: CMake packaging metadata is not used at runtime",
  );
  dirCandidate(
    "torch/test",
    "probably safe: upstream test suite, distinct from torch.testing which downstream code imports",
  );
  dirCandidate(
    "torch/bin",
    "not safe on Windows without inspection: runtime DLLs can live here",
  );
  const ext = extensionReport(sitePackages);
  if (ext[".a"].count) {
    candidates.push({
      path: "**/*.a",
      count: ext[".a"].count,
      bytes: ext[".a"].bytes,
      mib: ext[".a"].mib,
      assessment: "usually safe for Python-only use: static libraries are link-time inputs",
    });
  }
  if (ext[".lib"].count) {
    candidates.push({
      path: "**/*.lib",
      count: ext[".lib"].count,
      bytes: ext[".lib"].bytes,
      mib: ext[".lib"].mib,
      assessment: "usually safe for Python-only use on Windows: import libraries are link-time inputs",
    });
  }
  if (ext[".pdb"].count) {
    candidates.push({
      path: "**/*.pdb",
      count: ext[".pdb"].count,
      bytes: ext[".pdb"].bytes,
      mib: ext[".pdb"].mib,
      assessment: "safe unless native crash symbolication is required",
    });
  }
  return candidates.sort((a, b) => b.bytes - a.bytes);
}

function pythonPath(resources) {
  const rel = process.platform === "win32" ? ["python", "python.exe"] : ["python", "bin", "python3"];
  const p = path.join(resources, ...rel);
  if (!fs.existsSync(p)) throw new Error(`bundled python not found at ${p}`);
  return p;
}

function bundledEnv(resources, appData) {
  fs.mkdirSync(appData, { recursive: true });
  return {
    ...process.env,
    PYTHONPATH: [resources, path.join(resources, "site-packages")].join(path.delimiter),
    PYTHONUTF8: "1",
    PYTHONNOUSERSITE: "1",
    PYTHONDONTWRITEBYTECODE: "1",
    PYTHONSAFEPATH: "1",
    PYLAIR_APP_DATA_DIR: appData,
  };
}

function runProcess(command, args, options) {
  const started = performance.now();
  const r = spawnSync(command, args, {
    encoding: "utf8",
    maxBuffer: 64 * 1024 * 1024,
    ...options,
  });
  const wallSeconds = (performance.now() - started) / 1000;
  if (r.error) throw r.error;
  if (r.status !== 0) {
    throw new Error(
      `${command} ${args.join(" ")} exited ${r.status}\nstdout:\n${r.stdout}\nstderr:\n${r.stderr}`,
    );
  }
  return { ...r, wallSeconds };
}

function markedJson(output, marker) {
  const line = output
    .split(/\r?\n/)
    .find((l) => l.startsWith(`${marker}=`));
  if (!line) throw new Error(`marker ${marker} missing in output:\n${output}`);
  return JSON.parse(line.slice(marker.length + 1));
}

function main() {
  const args = parseArgs(process.argv.slice(2));
  const resources = required(args, "resources");
  const bundleDir = required(args, "bundle-dir");
  const outFile = required(args, "out");
  const exe = args.exe ? path.resolve(args.exe) : null;
  const appData = path.resolve(args["app-data"] || path.join(os.tmpdir(), "t0-torch-app-data"));
  const buildSeconds = args["build-seconds"] === undefined ? null : Number(args["build-seconds"]);

  const sitePackages = path.join(resources, "site-packages");
  const pythonDir = path.join(resources, "python");
  if (!fs.existsSync(sitePackages)) throw new Error(`site-packages missing at ${sitePackages}`);
  const py = pythonPath(resources);
  const env = bundledEnv(resources, appData);

  const importCode = [
    "import json,time",
    "out={}",
    "t=time.perf_counter(); import torch; out['torch_import_seconds']=round(time.perf_counter()-t,6)",
    "t=time.perf_counter(); import sentence_transformers; out['sentence_transformers_after_torch_seconds']=round(time.perf_counter()-t,6)",
    "out['torch_version']=torch.__version__",
    "print('T0_IMPORT_JSON='+json.dumps(out))",
  ].join("; ");
  const importRun = runProcess(py, ["-c", importCode], { env, cwd: os.tmpdir() });
  const importReport = markedJson(importRun.stdout, "T0_IMPORT_JSON");
  importReport.wall_seconds = round3(importRun.wallSeconds);

  let bridgeReport = null;
  if (exe) {
    const bridgeRun = runProcess(exe, ["--self-test-embed"], {
      env,
      cwd: os.tmpdir(),
      timeout: 15 * 60 * 1000,
    });
    const line = bridgeRun.stdout
      .split(/\r?\n/)
      .find((l) => l.startsWith("self-test(embed) ok: "));
    if (!line) {
      throw new Error(
        `bridge self-test verdict missing\nstdout:\n${bridgeRun.stdout}\nstderr:\n${bridgeRun.stderr}`,
      );
    }
    bridgeReport = {
      wall_seconds: round3(bridgeRun.wallSeconds),
      result: JSON.parse(line.slice("self-test(embed) ok: ".length)),
      stderr_tail: bridgeRun.stderr.split(/\r?\n/).slice(-30),
    };
  }

  const embedCode = [
    "import json",
    "import backend.app as app",
    "app.fetch_model()",
    "print('T0_EMBED_JSON='+json.dumps(app.embedding_similarity()))",
  ].join("; ");
  const embedRun = runProcess(py, ["-c", embedCode], {
    env,
    cwd: os.tmpdir(),
    timeout: 15 * 60 * 1000,
  });
  const embedReport = markedJson(embedRun.stdout, "T0_EMBED_JSON");
  embedReport.wall_seconds = round3(embedRun.wallSeconds);

  const artifacts = artifactFiles(bundleDir);
  const nsis = artifacts.find((a) => a.path.toLowerCase().endsWith(".exe"));
  const appDir = findFirstAppDir(bundleDir);
  const report = {
    schema: 1,
    platform: process.platform,
    arch: process.arch,
    measured_at: new Date().toISOString(),
    resources,
    build_seconds: buildSeconds,
    sizes: {
      resources_bytes: dirSize(resources),
      python_bytes: dirSize(pythonDir),
      site_packages_bytes: dirSize(sitePackages),
      site_packages_mib: mib(dirSize(sitePackages)),
      app_bundle_bytes: appDir ? dirSize(appDir) : null,
      installer_artifacts: artifacts,
      nsis_two_gib_headroom_bytes: nsis ? 2 * 1024 ** 3 - nsis.bytes : null,
      nsis_two_gib_headroom_mib: nsis ? mib(2 * 1024 ** 3 - nsis.bytes) : null,
    },
    largest_site_package_dirs: immediateDirSizes(sitePackages).slice(0, 15),
    largest_torch_dirs: immediateDirSizes(path.join(sitePackages, "torch"), "torch").slice(0, 15),
    prune_candidates: pruneCandidates(sitePackages),
    path_lengths: pathLengthReport(sitePackages),
    cold_import: importReport,
    bridge_selftest: bridgeReport,
    direct_embedding: embedReport,
  };
  fs.mkdirSync(path.dirname(outFile), { recursive: true });
  fs.writeFileSync(outFile, `${JSON.stringify(report, null, 2)}\n`);
  console.log(`wrote ${outFile}`);
  console.log(
    JSON.stringify(
      {
        site_packages_mib: report.sizes.site_packages_mib,
        installers: artifacts.map((a) => [a.path, a.mib]),
        torch_import_seconds: importReport.torch_import_seconds,
        bridge_wall_seconds: bridgeReport?.wall_seconds ?? null,
      },
      null,
      2,
    ),
  );
}

function round3(n) {
  return Math.round(n * 1000) / 1000;
}

main();
