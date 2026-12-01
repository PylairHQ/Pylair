# 0016: Bundled local inference via llama.cpp

Status: proposed

## Question

A shipped Pylair app that needs local AI currently requires Ollama
installed and running on the user's machine. That contradicts the
zero-prerequisite installer story: download, install, run. Decision 0014
already ships external binaries as staged units, and 0009 fetches
verified models on first run. The missing piece is the decision itself:
which inference engine, which build variants per platform, how the
server is spawned and secured, and what it costs in installer size and
startup time.

The spike (`spikes/i0-llamacpp`) answers this empirically: it declares
`llama-server` (ggml-org/llama.cpp release b12655) as binary units,
fetches a pinned GGUF through `pylair.models`, starts the server behind
`app.component` readiness, and streams completions through the bridge
with cancellation. CI builds the installer on all three OSes and runs
the webview self-test on GPU-less runners.

## Owner decisions (already taken)

- **Model delivery**: first-run download through the model manager with
  a pinned SHA-256. Snapshot bundling (0013) stays the documented
  offline option.
- **Default model**: an Apache-2.0 or MIT licensed instruct model near
  1.5B parameters in Q4_K_M. Verified: Qwen2.5-1.5B-Instruct,
  `Qwen/Qwen2.5-1.5B-Instruct-GGUF`, `qwen2.5-1.5b-instruct-q4_k_m.gguf`,
  Apache-2.0, 1,117,320,736 bytes (~1.04 GB). The spike uses a smaller
  CI model (see measurements).
- **Backends**: Metal on Apple Silicon (the macOS arm64 build ships
  it); Vulkan by default on Windows and Linux IF the spike shows clean
  behaviour on GPU-less machines; CPU fallback everywhere; CUDA only as
  an opt-in named unit `llama-server-cuda`, never default. Intel Mac is
  CPU.
- **Ollama stays supported**; the future `pylair-llamacpp` package
  mirrors the `pylair-ollama` API so apps swap backends with one import.
  A `chat` template comes in a later PR; existing templates unchanged.
- **Linux libgomp**: bundle `libgomp.so.1` inside each linux unit
  (extracted from a sha256-pinned `libgomp1` .deb, `$ORIGIN` rpath per
  0014). No system-package prerequisite.
- **Unit presets**: `pylair-llamacpp` ships CPU, Vulkan and Metal unit
  declarations with pinned hashes; an app may override any of them in
  its own pyproject. CUDA is never a preset.
- **CUDA delivery**: stays an opt-in bundled unit until the 0014 v2
  lazy-download surface exists; it does not ship in the default config.
- **Crash policy**: one restart after a short backoff, then `unhealthy`
  via `app.component` with the stderr tail. Never a restart loop.

## Variant selection algorithm

At startup, in order:

1. **macOS arm64**: `llama-server` (Metal-capable build), no probe -
   single candidate, so `--list-devices` is skipped (it cost a 15 s
   timeout on the first CI run).
   **macOS x64**: `llama-server` (CPU build), same.
2. **Windows/Linux**: if the app declares `llama-server-cuda` and the
   app explicitly selects it, use it. Otherwise try
   `llama-server-vulkan`: probe with `--list-devices` (Vulkan only -
   it is the variant that can degrade silently to `(none)` devices),
   then start and wait on `/health`. If the process exits or never
   becomes healthy, record `fail-fast` with the stderr tail and fall
   back to `llama-server` (CPU).
3. Every attempt is recorded (`llama_status().attempts`): variant, unit,
   result (`started` / `fail-fast` / `not-declared`), startup time,
   device list, stderr tail.

CI answered the open branch of decision 2: on GPU-less GitHub runners
(Windows AND Linux) the Vulkan build reaches `/health` and serves on
CPU internally - silent degradation, no fast-fail needed.

## Security model

- **Loopback bind**: `--host 127.0.0.1` always; the server is never
  reachable off-machine.
- **Per-session API key**: a random 128-bit key per launch; other
  local processes cannot drive the server without it. The key travels
  by file (`--api-key-file`, a 0600 file in a private 0700 temp dir,
  deleted on stop), never on the command line - argv is world-readable
  (`/proc/<pid>/cmdline` on Linux, `ps` on macOS).
- **Random port, no reuse**: a fresh free port per launch; no fixed
  port, no `--reuse-port`.
- **Process lifecycle**: spawned through `pylair.proc` (0014 §4): the
  tree dies on task cancellation paths and on runtime exit via
  supervisor containment, plus an `atexit` terminate. stderr is drained
  (PIPE + tail buffer) so a chatty server cannot block on a full pipe
  and its lines land in the inspector timeline.
- **Pinned artifacts**: every release archive is sha256-pinned in
  `pyproject.toml`; the CUDA pair is verified in
  `scripts/prepare-units.mjs` and the merged tree carries a per-file
  manifest, which `pylair build` re-verifies.
- llama.cpp is MIT licensed; the unit copies its license text into the
  notices tree via `license_file`.

## Measurements

Unit sizes staged (Windows dev box; linux units gain `libgomp.so.1`,
+292 KB each):

| Variant | Unit on disk | Notes |
| --- | ---: | --- |
| `llama-server` (win CPU) | 63 MB | 56 files |
| `llama-server-vulkan` (win) | 106 MB | adds ggml-vulkan.dll |
| `llama-server-cuda` (win) | 1343 MB | bin + cudart merged, 56 files |
| `llama-server` (linux) | upstream +292 KB | includes `libgomp.so.1` |
| `llama-server-vulkan` (linux) | upstream +292 KB | includes `libgomp.so.1` |

- CUDA is the extreme case predicted by 0014 §2: ~750 MB of archives,
  1.3-1.4 GB on disk per OS, inside every installer, update download
  and rollback cache. It validates "opt-in named unit, never default".
- Cold start to `/health` (win CPU, SmolLM-135M Q2_K cached): ~1.3 s.
- `llama-server --list-devices` exits 0 and prints `Vulkan0: ...` /
  `(none)`; usable as the GPU probe (Vulkan variant only).
- CI model for the self-test: `second-state/SmolLM-135M-Instruct-GGUF`,
  `SmolLM-135M-Instruct-Q2_K.gguf`, Apache-2.0, 88,201,632 bytes
  (84 MB), sha256
  `2dadcdb51a384f161d18fefa3d3b8ce779c4b603e2538b6d2bd4ea1edb64e803`.
  Two smaller "tiny-random" GGUFs were rejected: their `output.weight`
  tensors fail current llama.cpp block-size checks.
- Vulkan-on-GPU-less-runner verdict (CI, windows-latest and
  ubuntu-22.04): the Vulkan unit **starts cleanly**; `--list-devices`
  reports `(none)` and llama-server serves on CPU internally. No
  fast-fail, no fallback needed - Vulkan-by-default is safe on
  GPU-less machines on both OSes.

CI `i0-llamacpp-spike.yml` results - **default configuration** (CPU +
Vulkan on win/linux, Metal on arm64 macOS; no CUDA unit):

| OS | Installer | `pylair build` | Variant used | `/health` | First token | Stream | Cancel |
| --- | --- | ---: | --- | ---: | ---: | --- | --- | --- |
| ubuntu-22.04 | 153 MB deb | 129 s | vulkan, devices `(none)` | 281 ms | 23 ms | 16 chunks | ok |
| windows-latest | 37 MB NSIS | 396 s | vulkan, devices `(none)` | 328 ms | 15 ms | 16 chunks | ok |
| macos-latest | 197 MB .app | 283 s | metal (arm64) | see launches | see launches | 16 chunks | ok |

macOS launch comparison (same job, two consecutive app launches):

| Launch | `/health` | First token |
| --- | ---: | ---: |
| cold (1st) | 32 434 ms | 2 002 ms |
| warm (2nd) | 25 610 ms | 2 542 ms |

Earlier run WITH the CUDA unit bundled (kept as the labelled
comparison; linux numbers predate the bundled libgomp):

| OS | Installer (with CUDA) | `pylair build` |
| --- | ---: | ---: |
| ubuntu-22.04 | 944 MB deb | 253 s |
| windows-latest | 405 MB NSIS | 784 s |
| macos-latest | 197 MB .app (no CUDA target) | 288 s |

- **Linux runtime dep found and fixed**: the b12655 linux binaries
  link `libgomp.so.1` dynamically (`libggml-base.so` and
  `libggml-cpu-*.so` NEED it; a bare ubuntu:22.04 container failed
  `rc=127` on both units). Owner decision: bundle `libgomp.so.1`
  inside each linux unit - extracted from the sha256-pinned
  `libgomp1_12.3.0-1ubuntu1~22.04.3_amd64.deb` (+292 KB per unit),
  with `$ORIGIN` patched into every ELF's rpath (RUNPATH is not
  transitive to a `.so`'s own deps). The clean container self-test
  runs WITHOUT `libgomp1` installed - proof lives in CI.
- **Ubuntu deb shrank 944 MB -> 153 MB** in the default config (the
  CUDA unit was the bulk); NSIS 405 MB -> 37 MB. Default-config
  units: linux CPU 99 MB / Vulkan 143 MB (deref'd soname links +
  libgomp), self-test passes in the bare container without
  `libgomp1` installed.
- **macOS cold vs warm**: the probe removal took ~1 s off (32.4 s),
  and the warm launch only dropped to 25.6 s - the residual cost is
  NOT one-time Gatekeeper/dyld assessment (that would mostly vanish
  on the second exec). What it IS cannot be claimed: 0016a found the
  macos-latest CI VM has no usable Metal device, so the Metal
  backend may not even initialize there and "per-process Metal
  shader compilation" stays an unproven hypothesis measured on a
  Metal-less VM. For the record the b12655 macOS build does embed
  its metallib (the asset ships only `libggml-metal.dylib`, no
  `.metal`/`.metallib` file - upstream builds with
  `GGML_METAL_EMBED_LIBRARY`), so no compile-on-first-use file is
  missing. Model load, dyld fixups and per-process backend init are
  equally plausible contributors; measure on real Apple Silicon
  before naming a cause (open items).

## Proposed `pylair-llamacpp` API

Mirrors `pylair-ollama` one for one so an app swaps backends by
changing an import:

```python
from pylair_llamacpp import Message, chat, complete, embeddings, status

async for delta in chat([Message(role="user", content=prompt)]): ...
async for delta in complete(prompt): ...
vec = await embeddings(text)
s = await status()   # variant, model, ready state
```

- Streaming chat and completion with bridge cancellation propagated to
  the HTTP request (same contract as `pylair_ollama.chat`).
- Embeddings via `llama-server --embeddings`.
- The package owns variant selection, spawn lifecycle, key and port.
  It ships CPU, Vulkan and Metal unit presets (pinned hashes); an app
  may override any preset in its own pyproject, and may additionally
  declare the opt-in `llama-server-cuda` unit. CUDA is never a preset.

## macOS signing note

`pylair build` ad-hoc signs nested Mach-O files today; the llama-server
dylibs and executable pass through the same innermost-first signing the
bundled interpreter already gets. For notarized production builds every
dylib in the unit needs a real Developer ID signature (they are code in
the notarization sense); no extra work is needed beyond the existing
signing pipeline, but unsigned nested dylibs would fail the ticket.

## Open questions

Resolved by owner decisions (recorded above): Vulkan GPU-less behaviour
(starts, `(none)` devices, serves on CPU), libgomp bundling (bundle it),
default model (Qwen2.5-1.5B Q4_K_M; a ~0.5B instruct stays the documented
lighter option for the `chat` template), unit presets (package ships
CPU/Vulkan/Metal, overridable in the app pyproject, CUDA never a
preset), CUDA delivery (opt-in bundled unit until 0014 v2 lazy
download), crash policy (one restart after a short backoff, then
`unhealthy` via `app.component` with the stderr tail - no loop).

Still open:

- macOS warm-start: measured on the CI VM - warm launch is still
  ~25 s, so the cost is not one-time OS assessment. But that VM has
  no usable Metal device (0016a), so per-process Metal shader
  compilation is only a hypothesis. Next step: measure cold and warm
  start on real Apple Silicon; a first-launch progress surface is
  premature until the cause is known.
- The bundled `libgomp.so.1` is pinned to the jammy `libgomp1` deb;
  glibc floor and whether to rebuild it per LTS or vendor a static
  OpenMP build is a follow-up decision.

## Follow-up PRs

1. `pylair-llamacpp` package: status/chat/complete/embeddings +
   variant selection, mirroring `pylair-ollama`. **(in progress)**
2. `chat` scaffold template using llama.cpp. **(in progress)**
3. whisper.cpp for speech-to-text, same unit pattern.
4. Optional: first-class `variant` key or lazy-download for GPU units
   (0014 v2).
