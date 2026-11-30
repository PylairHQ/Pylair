# 0016a: Torch-class packaging: T0 findings (CPU)

Status: findings

## Context

M0 (decision 0001) proved a bundled interpreter plus a uv-locked env ships
and runs. T0 asks the heavier question: does `pylair build` produce a
working installer for a realistic torch app on all three OSes *today*, and
what are the numbers a "heavy dependencies" guide will need?

Approach tested in `spikes/t0-torch/`:

- `sentence-transformers` + `transformers` + `numpy` + `torch`, locked by
  `uv.lock` (50 packages). Linux and Windows resolve `torch==2.15.0+cpu`
  from the PyTorch CPU index via `[[tool.uv.index]] explicit = true` and
  `[tool.uv.sources]`; macOS resolves the normal PyPI wheel
  (`torch==2.15.0`, MPS included).
- The model is NOT bundled. `models.model_snapshot` registers a pinned
  `sentence-transformers/all-MiniLM-L6-v2` snapshot
  (revision `1110a243fdf4706b3f48f1d95db1a4f5529b4d41`, allow-listed
  files), and `@expose(requires=...)` gates the call until the model
  manager has verified it into the app data dir.
- `embedding_similarity()` embeds three sentences on CPU and returns a
  cosine similarity over the bridge; `--self-test-embed` on the packaged
  exe drives the same call through the real supervisor headlessly.

## The index-pin question (answered first)

`pylair build` exports `uv.lock` to requirements-txt and runs
`uv pip install --target` with the bundled interpreter. A requirements
file cannot express per-package index pins, so the `[tool.uv.sources]`
association is lost in export. Measured behavior:

- **Export without index info:** install fails:
  `torch==2.15.0+cpu` is unsatisfiable, because `+cpu` builds exist only
  on the PyTorch index.
- **`--emit-index-url` + default `first-index` strategy:** still fails:
  uv stops at the first index that has a package *name*, so a dep found
  on the CPU index at the wrong version is never retried against PyPI.
- **Working fix (shipped in this PR):** `uv export --emit-index-url`
  (explicit indexes become a global `--extra-index-url` in the export)
  plus `--index-strategy unsafe-first-match` on `uv pip install`,
  enabled *only* when the exported file carries an `--extra-index-url`
  line (`requirementsHaveExtraIndexes` in `build/python.ts`).
  `first-match` keeps index-order preference (PyPI wins whenever it
  holds the pinned version) while letting a pin that exists only on the
  extra index (torch `+cpu`) fall through to it. Exported `--hash`
  entries still verify bytes for every wheel, so a confused index
  serving different content fails closed.

Caveats worth the guide's ink:

- Index association is flattened: every package may now resolve from the
  extra index if PyPI lacks the exact pin. With per-pin hashes this is a
  byte check, not a hole. But the path dep (`pylair` built from source)
  resolves its *build* deps in an isolated env without lock hashes; those
  come from PyPI today and only fall through if PyPI lacks the version.
- The alternative recorded but not taken: `uv export --format
  pylock.toml` + `uv pip install --pylock` preserves per-package index
  URLs exactly and also resolved correctly in probing, but `--pylock`
  install is still a preview feature on uv 0.13.5. Revisit if flattening
  ever bites.

## Measured

Numbers are from the `t0-torch-spike` CI legs (self-test ran on the
installed payload: dpkg-extracted deb on Linux, silent `/S` NSIS install
on Windows, `.app` contents on macOS). Windows was additionally
reproduced on a local machine with identical sizes.

| Metric | Linux (CI) | Windows (CI) | macOS (CI) |
|---|---|---|---|
| site-packages | 1181.3 MiB | 1007.7 MiB | 1032.7 MiB |
| staged resources total | 1362.8 MiB (interpreter 180.6 + site-packages + backend) | 1084.5 MiB | 1128.5 MiB (interpreter 95.0 + site-packages + backend) |
| installer / bundle | deb 410.3 MiB | NSIS 193.7 MiB, 1854.3 MiB headroom to the 2 GiB limit | `.app` bundle 1154.1 MiB (dmg not built in this leg) |
| build wall time | 4m15s | 17m25s (12m06s local) | 5m19s |
| import, CI runner | torch 1.5s, sentence-transformers +3.4s | torch 2.5s, sentence-transformers +5.4s | torch 1.8s, sentence-transformers +6.7s |
| import, local cold page cache | - | torch 9.8s, sentence-transformers +36.2s | - |
| bridge `--self-test-embed` | 7.9s wall, similarity 0.7052 | 15.4s wall (15.2s local), similarity 0.7052 | 10.4s wall, similarity 0.7052 |
| versions | torch 2.15.0+cpu, transformers 5.24.1, numpy 2.5.5 | same | torch 2.15.0 (PyPI wheel, MPS build), transformers 5.24.1, numpy 2.5.5 |

The identical 0.7052 similarity across OSes (and between bridge and
direct-invocation measurements) confirms the same model, the same
weights and the same code path everywhere. On macOS the leg ran on the
standard PyPI wheel: the CI VM has no Metal device, torch logged
"Skipping device ... does not support Metal 2.0" and quietly fell back
to CPU, which is exactly the degradation a headless self-test wants to
see.

Largest site-packages directories (Linux / Windows / macOS MiB):
`torch` 660.9 / 513.4 / 590.2 (of which `torch/lib` 460.6 / 360.3 /
434.1 and `torch/bin` 52.0 / 2.7 / 7.7; the Linux wheel keeps runtime
.so's under `bin`), `scipy` 102.5 / 109.2 / 94.3, `transformers`
107.2 / 107.2 / 107.2, `sympy` 65.9 / 65.9 / 65.9, `sklearn`
42.6 / 39.2 / 43.1, `networkx` 15.2 / 15.2 / 15.2.

Safe-prune candidates (Python-only use): `torch/include` headers
38.0-38.7 MiB, `torch/share` CMake metadata 0.3 MiB, `**/*.lib` import
libraries 43.3 MiB (Windows only), `**/*.a` 0.1-0.2 MiB; about 82 MiB
total on Windows, 38-39 MiB on Linux and macOS. `torch/bin` is
deliberately NOT a candidate: runtime binaries live there (52 MiB on
Linux, 7.7 MiB on macOS, 2.7 MiB on Windows). These are measurements
for the guide; the spike prunes nothing extra.

Path lengths: longest relative path inside site-packages is 130-137
chars on all three OSes (cudnn license dirs under the `+cpu`
dist-info on Linux/Windows; `torch/include/kai/` ARM matmul headers on
macOS). Zero files ≥180 relative. On Windows the longest absolute path
reached 218 in the local checkout; no MAX_PATH flag, but a
`%LOCALAPPDATA%\<long-user>` install adds ~40-50 chars, so the margin
is real but not infinite.

## Findings

1. **The premise holds for CPU torch on all three OSes.** With the
   index fix, `pylair build` produced working installers (deb 410.3 MiB,
   NSIS 193.7 MiB, `.app` 1154.1 MiB) from ~1.1-1.4 GiB staged trees,
   and all three installed apps computed a real embedding over the
   bridge with no system Python and byte-identical results
   (similarity 0.7052 everywhere, PyPI-wheel torch on macOS included).
2. **`uv export` index flattening was the only real gap**, and it is now
   handled with a tested, opt-in fallback. Apps that pin CUDA wheels the
   same way (explicit cu12x index) get the same path for free.
3. **A torch-class app is a ~1-1.2 GiB site-packages and a 200-410 MiB
   compressed installer.** Well inside the NSIS 2 GiB cap (~1.85 GiB
   headroom measured). The macOS `.app` bundle ships uncompressed at
   ~1.15 GiB (a dmg would compress it similarly). The guide should tell
   users to expect this class, and that installer compression is
   effective on torch's native binaries (~5.7x into NSIS, ~3.3x into
   deb here).
4. **Cold start is the real cost.** ~46s to `import torch +
   sentence_transformers` on a cold page cache (measured locally);
   CI runners with warm caches do it in 5-8s. Model load is cheap
   (~0.2-0.4s) once the snapshot is verified. Apps should surface
   readiness; `requires=` did its job (the bridge call simply waited).
5. **The model manager kept ~90 MiB out of the installer.** The pinned
   snapshot fetched on first run into the app data dir, verified by
   `requires=`, and worked identically from the installed app. This is
   the right default for anything beyond a trivial model.
6. **Pruning has ~80 MiB of safe headroom** (headers, import libs, CMake
   metadata), not worth automatic pruning, worth documenting for apps
   that care. `torch/lib` (360 MiB of runtime binaries) is the floor.

## What a CUDA build would add (estimate, not built)

Switching the source from the `cpu` index to a cu12x index changes the
regime entirely. The linux cu12x torch wheel alone is ~0.8-0.9 GB
compressed, and it pulls the `nvidia-*-cu12` family: cudnn (~0.6-0.7 GB),
cublas (~0.4-0.5 GB), plus nvrtc, cuda-runtime, cusparse, cufft, curand,
cusolver, nccl, nvjitlink and triton (~0.5-0.8 GB combined), roughly
2-3 GB of wheels, ~4-6 GiB installed. That quadruples site-packages,
would push an NSIS installer toward or past the 2 GiB ceiling (GPU users
on Windows typically still need the bundled CUDA deps), and makes cold
import modestly slower. The guide's honest answer for GPU builds: they
outgrow "bundle everything"; a heavier app wants per-platform pruning or
staged delivery through decision 0014's external-binaries channel rather
than inflating the installer fourfold.

## Decisions

- Ship the export fix: `--emit-index-url` always; `--index-strategy
  unsafe-first-match` only when the export carries `--extra-index-url`.
  Small, tested in `build.test.js`, and scoped to the locked-export path
  where every non-path dep is pinned and hashed.
- Keep the spike's `t0-torch-spike` workflow as weekly/on-demand
  evidence, not a merge gate: three legs that each download ~1 GB of
  wheels plus a model snapshot.
- The heavy-dependencies guide can now be written with real numbers:
  pin CPU wheels via `explicit = true`, expect ~1 GiB site-packages /
  ~200 MiB installer / ~45s first import on CPU, document the ~80 MiB
  prune list, and steer CUDA apps away from naive bundling.

## Fixes shipped with this spike (called out per the task rules)

- `packages/cli/src/build/python.ts` + `build.ts`: emit index URLs on
  export; opt into `unsafe-first-match` only for exports carrying extra
  indexes. Covered by new tests in `build.test.js`
  ("uv export / pip-install flags").
- Spike-side only: `--self-test-embed` in the app's `lib.rs`, including
  the Windows `AttachConsole` call a GUI-subsystem exe needs for its
  verdict to reach a terminal (mirrors the plugin's own self-test).
