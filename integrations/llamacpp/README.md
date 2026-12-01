# pylair-llamacpp

Bundled local inference via llama.cpp (decision 0016) - never a
dependency of Pylair core. An app adds `pylair-llamacpp`, pastes the
unit presets into its pyproject, and gets streaming chat, completion
and embeddings through the normal bridge: no Ollama, no system
prerequisites, no GPU requirement.

Ollama stays supported (`pylair-ollama`); this package mirrors its API
so an app swaps backends by changing an import.

## Setup

```toml
[project]
dependencies = ["pylair-llamacpp", "pylair"]
```

Then paste the unit declarations and write the license file:

```sh
python -m pylair_llamacpp presets >> pyproject.toml
python -m pylair_llamacpp licenses      # writes licenses/llama.cpp.txt
```

The presets pin llama.cpp b12655: `llama-server` (CPU on win/linux,
Metal on macOS arm64, CPU on macOS x64) and `llama-server-vulkan`
(win/linux). Linux units come from the `llamacpp-units-b12655` release
assets, which bundle `libgomp.so.1` with `$ORIGIN` rpaths - the declared
license lists `GPL-3.0-or-later WITH GCC-exception-3.1` beside MIT -
the GCC Runtime Library Exception means using the runtime as shipped
imposes no source-offer obligation on your app. Every entry is sha256-pinned and any entry
may be edited or overridden in the app's own pyproject.

## Usage

```python
from collections.abc import AsyncIterator

from pylair import expose
from pylair_llamacpp import Message, chat, status


@expose
async def llama_ready() -> dict:
    s = await status()
    return {"state": s.state, "variant": s.variant}


@expose(requires=("llama-server",))
async def ask(prompt: str) -> AsyncIterator[str]:
    async for delta in chat([Message(role="user", content=prompt)]):
        yield delta
```

The first `chat`/`complete`/`embeddings` call starts the server lazily
with the default config; call `await start(LlamaConfig(...))` yourself
to pick a variant, context size, embeddings or a different model:

```python
from pylair_llamacpp import LlamaConfig, ModelSpec, start

await start(LlamaConfig(
    variant="auto",          # "auto" | "cpu" | "vulkan" | "cuda"
    context_size=8192,
    threads=8,               # 0 = server default
    embeddings=True,         # serves /embedding
    model=ModelSpec(         # any GGUF the model manager can verify
        name="my-model",
        url="https://huggingface.co/.../model.gguf",
        sha256="<64 hex>",
        size=123456789,      # optional, feeds progress reporting
    ),
))
```

`chat(messages, model=None, **params)` and `complete(prompt, **params)`
stream deltas; extra params pass through to llama-server
(`temperature`, `n_predict`, ...). `embeddings(texts)` returns one
vector per input and requires `embeddings=True` at start. Cancelling a
bridge call closes the HTTP stream and stops generation.

## How it works

- `llama-server` spawns via `pylair.proc`: `--host 127.0.0.1`, a fresh
  free port and a random per-launch API key (128-bit) keep the server
  unreachable and undrivable by other local processes. The key travels
  by file (`--api-key-file`, a 0600 file in a private 0700 temp dir
  deleted on stop), never on the command line - argv is world-readable.
  stderr is drained into a bounded tail.
- Readiness waits on `/health` and reports through the `llama-server`
  component (`loading`/`ready`/`failed`).
- Variant order on Windows/Linux: Vulkan first (probe via
  `--list-devices`), CPU on fail-fast or no health; macOS uses the
  `llama-server` build directly, no probe. Every attempt is recorded in
  `status().attempts` (`started` / `fail-fast` / `not-declared` /
  `crashed` / `restart-failed`).
- Crash policy: one restart after a short backoff; a second crash marks
  the state `unhealthy` with the stderr tail - never a restart loop.
- The model downloads on first run through `pylair.models` (pinned
  SHA-256, resumable, progress reported). Default:
  `Qwen2.5-1.5B-Instruct` Q4_K_M (Apache-2.0, ~1.04 GB). A ~0.5B
  instruct model is the documented lighter option; snapshot bundling
  (decision 0013) is the offline path.

## CUDA (opt-in, never a preset)

CUDA adds ~1.3 GB to every installer, update download and rollback
cache, so it ships in no preset. To opt in, declare the unit yourself
and select it:

```toml
[tool.pylair.binaries.llama-server-cuda]
license = "MIT"   # NVIDIA runtime libraries need the CUDA EULA instead
license_file = "licenses/cuda-eula.txt"
# per target: merge the upstream bin + cudart archives (see
# spikes/i0-llamacpp/scripts/prepare-units.mjs for the recipe)
```

```python
await start(LlamaConfig(variant="cuda"))
```

An undeclared `llama-server-cuda` records a `not-declared` attempt and
falls back to CPU.

## Out of scope

Publishing to PyPI, a `chat` scaffold template, whisper.cpp: follow-up
PRs in decision 0016.
