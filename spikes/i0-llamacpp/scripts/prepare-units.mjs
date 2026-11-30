// Spike i0 - preparation des binary units pour la plateforme hote.
//
// 1) 0014 exige une source pour le triple hote sur CHAQUE binary declare :
//    llama-server-vulkan et llama-server-cuda n'ont volontairement pas de
//    target macOS, donc leurs tables sont retirees du pyproject sur darwin.
// 2) Sur win/linux, upstream publie CUDA en DEUX archives (binaire +
//    cudart/cublas) qu'aucune entree `url` unique ne peut exprimer : ce
//    script telecharge les deux, verifie leurs sha256 epingles ici, les
//    extrait et les fusionne dans .cuda-unit/<triple> (arborescence plate),
//    puis ecrit le manifest par-fichier attendu par `pylair build`.
//
// Usage: node scripts/prepare-units.mjs [--no-cuda]   (depuis la racine
//   du spike, apres `pnpm -r build` a la racine du monorepo - les
//   modules packages/cli/dist sont reutilises)
//   --no-cuda : retire llama-server-cuda du pyproject et saute la fusion
//   (mesure de la configuration par defaut : CPU + Vulkan/Metal).

import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import {
  cpSync,
  existsSync,
  lstatSync,
  mkdirSync,
  mkdtempSync,
  readdirSync,
  readFileSync,
  rmSync,
  statSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const appDir = dirname(dirname(fileURLToPath(import.meta.url)));
const repoRoot = join(appDir, "..", "..");

const TRIPLE = {
  win32: "x86_64-pc-windows-msvc",
  linux: "x86_64-unknown-linux-gnu",
  darwin:
    process.arch === "arm64" ? "aarch64-apple-darwin" : "x86_64-apple-darwin",
}[process.platform];
if (!TRIPLE) throw new Error(`unsupported host: ${process.platform}`);

const RELEASE = "b12655";
const BASE = `https://github.com/ggml-org/llama.cpp/releases/download/${RELEASE}`;

// sha256 publies/verifies pour chaque archive upstream (voir decision 0016).
const CUDA_ARCHIVES = {
  "x86_64-pc-windows-msvc": [
    {
      url: `${BASE}/llama-${RELEASE}-bin-win-cuda-12.4-x64.zip`,
      sha256: "0dbd9120332552733dc94bd23582dc3bfb3a60879ae907ddedf3afdb8a628b06",
    },
    {
      url: `${BASE}/cudart-llama-bin-win-cuda-12.4-x64.zip`,
      sha256: "8c79a9b226de4b3cacfd1f83d24f962d0773be79f1e7b75c6af4ded7e32ae1d6",
    },
  ],
  "x86_64-unknown-linux-gnu": [
    {
      url: `${BASE}/llama-${RELEASE}-bin-ubuntu-cuda-12.8-x64.tar.gz`,
      sha256: "c354d6cac2d5e17f0737be0e44ba2f93237b333b4b64f27da20890fa3a62e787",
    },
    {
      url: `${BASE}/cudart-llama-${RELEASE}-bin-ubuntu-cuda-12.8-x64.tar.gz`,
      sha256: "803844d3f33fb256143c25136d8bf51dfaec87e0f9f618a54a86e4080c4e8f07",
    },
  ],
};

const NO_CUDA = process.argv.includes("--no-cuda");

// libgomp1 (Ubuntu 22.04 amd64) : les .so linux d'upstream lient
// libgomp.so.1 dynamiquement ; on l'embarque dans chaque unit linux
// (rpath $ORIGIN) pour garder le zero-prerequis (decision 0016).
const LIBGOMP_DEB = {
  url: "https://archive.ubuntu.com/ubuntu/pool/main/g/gcc-12/libgomp1_12.3.0-1ubuntu1~22.04.3_amd64.deb",
  sha256: "870c27299185a5dd4accad3b15bf82a7409fd7073cccaa8025875307da4d0ce2",
};

const sha256hex = (buf) => createHash("sha256").update(buf).digest("hex");

// ---- 1. retirer les units sans target pour l'hote ---------------------------

function stripMissingTargets() {
  const file = join(appDir, "pyproject.toml");
  const text = readFileSync(file, "utf-8");
  const chunks = text.split(/(?=\n?\[)/);
  const declRe = /^\[tool\.pylair\.binaries\.([A-Za-z0-9_-]+)\]$/m;
  const names = [
    ...new Set(
      [...text.matchAll(/\[tool\.pylair\.binaries\.([A-Za-z0-9_-]+)\.[^\]]+\]/g)]
        .map((m) => m[1]),
    ),
  ];
  const dropped = [];
  const kept = chunks.filter((chunk) => {
    const m = /^\s*\[([^\]]+)\]/.exec(chunk);
    if (!m) return true;
    const table = m[1];
    const mm = /^tool\.pylair\.binaries\.([A-Za-z0-9_-]+)(?:\.(.+))?$/.exec(table);
    if (!mm) return true;
    const [, name, target] = mm;
    if (!names.includes(name)) return true;
    if (target === undefined) {
      // table de declaration: a garder seulement si le binary a un target hote
      return !dropped.includes(name) || true;
    }
    if (target === TRIPLE) return true;
    // target d'un AUTRE triple: a garder seulement si l'hote en a un aussi
    const hasHost = new RegExp(
      `\\[tool\\.pylair\\.binaries\\.${name}\\.${TRIPLE.replace(/[.-]/g, "\\$&")}\\]`,
    ).test(text);
    if (!hasHost) {
      if (!dropped.includes(name)) dropped.push(name);
      return false;
    }
    return true;
  });
  if (!dropped.length) return;
  // retire aussi la table de declaration des units abandonnees
  const out = kept.filter((chunk) => {
    const m = declRe.exec(chunk);
    return !(m && dropped.includes(m[1]));
  });
  writeFileSync(file, out.join(""));
  console.log(`units sans target ${TRIPLE} retirees: ${dropped.join(", ")}`);
}

// ---- 2. fusion CUDA (win/linux) ---------------------------------------------

function treeRoot(dir) {
  const ents = readdirSync(dir);
  return ents.length === 1 && statSync(join(dir, ents[0])).isDirectory()
    ? join(dir, ents[0])
    : dir;
}

async function buildCudaUnit() {
  const specs = CUDA_ARCHIVES[TRIPLE];
  if (!specs) return;
  const { extractUnitArchive, inventoryDirectoryTree } = await import(
    pathToFileURL(join(repoRoot, "packages/cli/dist/build/units.js")).href
  );
  const { downloadWithRetry } = await import(
    pathToFileURL(join(repoRoot, "packages/cli/dist/build/download.js")).href
  );
  const dest = join(appDir, ".cuda-unit", TRIPLE);
  const manifestPath = `${dest}.manifest.json`;
  if (existsSync(dest) && existsSync(manifestPath)) {
    console.log(`cuda unit deja preparee: ${dest}`);
    return;
  }
  rmSync(dest, { recursive: true, force: true });
  mkdirSync(dest, { recursive: true });
  const tmp = mkdtempSync(join(tmpdir(), "i0-cuda-"));
  try {
    for (const spec of specs) {
      const archive = join(tmp, spec.url.split("/").pop());
      if (!existsSync(archive)) {
        console.log(`download ${spec.url.split("/").pop()}`);
        await downloadWithRetry(spec.url, archive);
      }
      const got = sha256hex(readFileSync(archive));
      if (got !== spec.sha256)
        throw new Error(
          `hash mismatch ${spec.url}: attendu ${spec.sha256}, recu ${got}`,
        );
      const stage = join(tmp, `x-${specs.indexOf(spec)}`);
      extractUnitArchive(readFileSync(archive), stage, "llama-server-cuda");
      cpSync(treeRoot(stage), dest, {
        recursive: true,
        verbatimSymlinks: true,
      });
    }
    const inv = inventoryDirectoryTree(dest, "llama-server-cuda");
    const manifest = Object.fromEntries(
      [...inv.entries.entries()].map(([p, e]) => [p, e.sha256]),
    );
    writeFileSync(manifestPath, JSON.stringify(manifest, null, 2) + "\n");
    console.log(
      `cuda unit: ${inv.fileCount} fichiers, ${(inv.totalBytes / 1e6).toFixed(0)} MB -> ${dest}`,
    );
  } finally {
    rmSync(tmp, { recursive: true, force: true });
  }
}

// ---- 3. --no-cuda : configuration par defaut -------------------------------

function stripUnits(names) {
  if (!names.length) return;
  const file = join(appDir, "pyproject.toml");
  const text = readFileSync(file, "utf-8");
  const out = text.split(/(?=\n?\[)/).filter((chunk) => {
    const m = /^\s*\[([^\]]+)\]/.exec(chunk);
    if (!m) return true;
    const mm = /^tool\.pylair\.binaries\.([A-Za-z0-9_-]+)(?:\.(.+))?$/.exec(
      m[1],
    );
    return !(mm && names.includes(mm[1]));
  });
  writeFileSync(file, out.join(""));
  console.log(`units retirees (--no-cuda): ${names.join(", ")}`);
}

// ---- 4. units linux : archives upstream + libgomp embarque ------------------

const LINUX_ARCHIVES = {
  "llama-server": [
    {
      url: `${BASE}/llama-${RELEASE}-bin-ubuntu-x64.tar.gz`,
      sha256: "372088458e55305e10989066b6f8f82541e96e4278539091b5a67f2223c4bbaf",
    },
  ],
  "llama-server-vulkan": [
    {
      url: `${BASE}/llama-${RELEASE}-bin-ubuntu-vulkan-x64.tar.gz`,
      sha256: "5b495fb0ec0ba5c7cf9e342fb2222b0ccea8a6d3a591c7a7331d4dd53c251c39",
    },
  ],
};

// Les archives linux upstream contiennent des liens versionnes
// (libggml.so -> libggml.so.1 -> .so.1.0.0) : on les remplace par des
// copies reelles pour que l'inventory/manifest reste simple et que
// patchelf opere sur des fichiers reels.
function derefSymlinks(dir) {
  for (const f of readdirSync(dir)) {
    const p = join(dir, f);
    const lst = lstatSync(p);
    if (!lst.isSymbolicLink()) continue;
    const real = readFileSync(p); // suit la chaine de liens
    rmSync(p);
    writeFileSync(p, real);
  }
}

// libgomp.so.1 est chargee par libggml-*.so : le RUNPATH de l'exe ne
// s'applique pas aux dependances transitives, donc chaque ELF de l'unit
// recoit $ORIGIN dans son rpath (arborescence plate).
function patchOriginRpath(dir) {
  for (const f of readdirSync(dir)) {
    const p = join(dir, f);
    if (!statSync(p).isFile()) continue;
    try {
      const old = execFileSync("patchelf", ["--print-rpath", p], {
        encoding: "utf8",
      }).trim();
      const parts = ["$ORIGIN", ...(old ? old.split(":") : [])];
      execFileSync("patchelf", ["--set-rpath", parts.join(":"), p]);
    } catch {
      // pas un ELF : on ignore
    }
  }
}

function extractLibgomp(tmp, deb) {
  execFileSync("ar", ["x", deb], { cwd: tmp });
  const dataTar = readdirSync(tmp).find((f) => f.startsWith("data.tar"));
  if (!dataTar) throw new Error("data.tar absent du .deb libgomp1");
  execFileSync("tar", ["-xf", join(tmp, dataTar), "-C", tmp]);
  const lib = join(tmp, "usr/lib/x86_64-linux-gnu/libgomp.so.1.0.0");
  if (!existsSync(lib)) throw new Error(`libgomp.so.1.0.0 absente: ${lib}`);
  return lib;
}

async function buildLinuxUnits() {
  const specsByUnit = { ...LINUX_ARCHIVES };
  if (!NO_CUDA) specsByUnit["llama-server-cuda"] = CUDA_ARCHIVES[TRIPLE];
  const { extractUnitArchive, inventoryDirectoryTree } = await import(
    pathToFileURL(join(repoRoot, "packages/cli/dist/build/units.js")).href
  );
  const { downloadWithRetry } = await import(
    pathToFileURL(join(repoRoot, "packages/cli/dist/build/download.js")).href
  );
  const tmp = mkdtempSync(join(tmpdir(), "i0-linux-units-"));
  try {
    const deb = join(tmp, "libgomp1.deb");
    console.log(`download ${LIBGOMP_DEB.url.split("/").pop()}`);
    await downloadWithRetry(LIBGOMP_DEB.url, deb);
    const debHash = sha256hex(readFileSync(deb));
    if (debHash !== LIBGOMP_DEB.sha256)
      throw new Error(
        `hash mismatch libgomp1: attendu ${LIBGOMP_DEB.sha256}, recu ${debHash}`,
      );
    const libgomp = extractLibgomp(tmp, deb);
    for (const [name, specs] of Object.entries(specsByUnit)) {
      const dest = join(appDir, ".linux-units", name);
      const manifestPath = `${dest}.manifest.json`;
      if (existsSync(dest) && existsSync(manifestPath)) {
        console.log(`unit ${name} deja preparee: ${dest}`);
        continue;
      }
      rmSync(dest, { recursive: true, force: true });
      mkdirSync(dest, { recursive: true });
      for (const spec of specs) {
        const archive = join(tmp, spec.url.split("/").pop());
        if (!existsSync(archive)) {
          console.log(`download ${spec.url.split("/").pop()}`);
          await downloadWithRetry(spec.url, archive);
        }
        const got = sha256hex(readFileSync(archive));
        if (got !== spec.sha256)
          throw new Error(
            `hash mismatch ${spec.url}: attendu ${spec.sha256}, recu ${got}`,
          );
        const stage = join(tmp, `x-${name}-${specs.indexOf(spec)}`);
        extractUnitArchive(readFileSync(archive), stage, name);
        cpSync(treeRoot(stage), dest, { recursive: true });
      }
      cpSync(libgomp, join(dest, "libgomp.so.1"));
      derefSymlinks(dest);
      patchOriginRpath(dest);
      const inv = inventoryDirectoryTree(dest, name);
      const manifest = Object.fromEntries(
        [...inv.entries.entries()].map(([p, e]) => [p, e.sha256]),
      );
      writeFileSync(manifestPath, JSON.stringify(manifest, null, 2) + "\n");
      console.log(
        `unit ${name}: ${inv.fileCount} fichiers, ${(inv.totalBytes / 1e6).toFixed(0)} MB (libgomp inclus) -> ${dest}`,
      );
    }
  } finally {
    rmSync(tmp, { recursive: true, force: true });
  }
}

stripMissingTargets();
if (NO_CUDA) stripUnits(["llama-server-cuda"]);
if (TRIPLE === "x86_64-unknown-linux-gnu") await buildLinuxUnits();
else if (!NO_CUDA) await buildCudaUnit();
console.log("prepare-units: ok");
