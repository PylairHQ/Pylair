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
// Usage: node scripts/prepare-units.mjs   (depuis la racine du spike,
//   apres `pnpm -r build` a la racine du monorepo - les modules
//   packages/cli/dist sont reutilises)

import { createHash } from "node:crypto";
import {
  cpSync,
  existsSync,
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

stripMissingTargets();
await buildCudaUnit();
console.log("prepare-units: ok");
