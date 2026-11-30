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

## Variant selection algorithm

At startup, in order:

1. **macOS arm64**: `llama-server` (Metal-capable build).
   **macOS x64**: `llama-server` (CPU build).
2. **Windows/Linux**: if the app declares `llama-server-cuda` and the
   app explicitly selects it, use it. Otherwise try
   `llama-server-vulkan`: probe with `--list-devices`, then start and
   wait on `/health`. If the process exits or never becomes healthy,
   record `fail-fast` with the stderr tail and fall back to
   `llama-server` (CPU).
3. Every attempt is recorded (`llama_status().attempts`): variant, unit,
   result (`started` / `fail-fast` / `not-declared`), startup time,
   device list, stderr tail.

The CI job is the authority for the open branch of decision 2: on
GPU-less GitHub runners, does the Vulkan build still reach `/health`
(silent CPU fallback inside llama-server) or exit fast? Both are
acceptable per the owner decision; the record says which.

## Security model

- **Loopback bind**: `--host 127.0.0.1` always; the server is never
  reachable off-machine.
- **Per-session API key**: a random 128-bit `--api-key` per launch;
  other local processes cannot drive the server without it.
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

Fill-in from the CI `llamacpp-spike` job summaries; local numbers
(Windows dev box, AMD GPU) recorded during spike development:

| Variant | Unit on disk | Notes |
|---|---:|---|
| `llama-server` (win CPU) | 63 MB | 56 files |
| `llama-server-vulkan` (win) | 106 MB | adds ggml-vulkan.dll |
| `llama-server-cuda` (win) | 1343 MB | bin + cudart merged, 56 files |

- CUDA is the extreme case predicted by 0014 §2: ~750 MB of archives,
  1.3-1.4 GB on disk per OS, inside every installer, update download
  and rollback cache. It validates "opt-in named unit, never default".
- Cold start to `/health` (win CPU, SmolLM-135M Q2_K cached): ~1.3 s.
- `llama-server --list-devices` exits 0 and prints `Vulkan0: ...` /
  `(none)`; usable as the GPU probe.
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

CI `llamacpp-spike` results (all three legs green, GPU-less runners):

| OS | Installer | `pylair build` | Variant used | `/health` | First token | Stream | Cancel |
|---|---|---:|---|---:|---:|---|---|
| ubuntu-22.04 | 944 MB deb | 253 s | vulkan, devices `(none)` | 598 ms | 22 ms | 16 chunks | ok |
| windows-latest | 405 MB NSIS | 784 s | vulkan, devices `(none)` | 313 ms | 12 ms | 16 chunks | ok |
| macos-latest | 197 MB .app | 288 s | metal (arm64) | 33 172 ms | 1908 ms | 16 chunks | ok |

- Linux deb is large because all three units (incl. the 1.4 GB CUDA
  unit) are staged uncompressed; NSIS compresses better.
- macOS first launch is slow (33 s to `/health`, `--list-devices`
  probe timed out at 15 s yet the server still started): likely
  first-run Metal shader/dyld cost on ad-hoc-signed dylibs. Second
  launch would tell; flagged in open questions.
- **Linux runtime dep found**: the b12655 linux x86_64 binaries link
  `libgomp.so.1` (OpenMP) dynamically. In a clean ubuntu:22.04 container
  both the Vulkan and CPU units fail `rc=127` ("error while loading
  shared libraries"); installing `libgomp1` fixes it. The fallback chain
  behaved correctly (Vulkan fast-fail detected, CPU attempted, both
  failures reported with stderr tails). This breaks the zero-prerequisite
  goal on bare Linux unless we either bundle `libgomp.so.1` inside the
  unit (rpath `$ORIGIN`, per 0014 §rpath handling) or keep a documented
  system-package prerequisite. Open question below.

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
- The package owns variant selection, spawn lifecycle, key and port;
  apps declare the units in pyproject and call the API.

## macOS signing note

`pylair build` ad-hoc signs nested Mach-O files today; the llama-server
dylibs and executable pass through the same innermost-first signing the
bundled interpreter already gets. For notarized production builds every
dylib in the unit needs a real Developer ID signature (they are code in
the notarization sense); no extra work is needed beyond the existing
signing pipeline, but unsigned nested dylibs would fail the ticket.

## Open questions

- Vulkan with no GPU/no loader: answered on Windows and Linux - the
  unit starts, reports zero devices and serves on CPU. The Metal leg
  took 33 s to first `/health` on macos-latest; measure warm start
  before deciding whether a first-launch progress surface is needed.
- Linux `libgomp.so.1`: bundle it in each linux unit (extra ~1 MB, needs
  a `$ORIGIN` rpath check on the shipped binaries) or document
  `libgomp1` as a prerequisite? Bundling keeps zero-prereq true.
- Default-model size vs quality: Qwen2.5-1.5B Q4_K_M is ~1 GB on first
  run; is a ~0.5B alternative acceptable for the `chat` template?
- Should `pylair-llamacpp` ship the unit declarations itself (presets)
  or keep them in each app's pyproject (auditability)?
- CUDA as a lazy-download variant instead of a bundled unit once the
  0014 v2 download surface exists?
- Auto-restart policy for a crashed llama-server (none today: 0014 §4
  leaves sidecar restarts to the app).

## Follow-up PRs

1. `pylair-llamacpp` package: status/chat/complete/embeddings +
   variant selection, mirroring `pylair-ollama`.
2. `chat` scaffold template using llama.cpp.
3. whisper.cpp for speech-to-text, same unit pattern.
4. Optional: first-class `variant` key or lazy-download for GPU units
   (0014 v2).
