"""Bundled local inference via llama.cpp (decision 0016).

An app pastes the unit presets into its pyproject (`python -m
pylair_llamacpp presets`), depends on `pylair-llamacpp`, and gets a
loopback llama-server with a pinned GGUF fetched through the model
manager - no Ollama, no system prerequisites, streaming deltas through
the normal bridge (cancellation aborts the HTTP request mid-token).

Variant selection (0016): macOS uses `llama-server` directly (the arm64
build is Metal-capable; no probe). Windows/Linux use `llama-server-cuda`
only when explicitly selected, else `llama-server-vulkan` first and
`llama-server` (CPU) on fail-fast or no /health. Every attempt lands in
`status().attempts`. Crash policy: one restart after a short backoff, a
second crash reports the component failed - never a restart loop.
"""

from __future__ import annotations

import asyncio
import atexit
import contextlib
import platform
import sys
from collections.abc import AsyncIterator
from dataclasses import dataclass, field
from pathlib import Path

import httpx
from pylair import binary, failed, loading, models, proc, ready

from ._server import Server, stream_sse

COMPONENT = "llama-server"
_RESTARTS = 1
_BACKOFF_S = 1.0


class LlamaCppError(RuntimeError):
    """Raised for unreachable/crashed/erroring llama-server - the message
    is written for app UIs, not logs."""


@dataclass
class Message:
    role: str  # "system" | "user" | "assistant" | "tool"
    content: str


@dataclass
class ModelSpec:
    """A GGUF the model manager fetches and verifies, or a local file.

    `path` bypasses the fetch entirely (dev loops, snapshot-bundled
    models, tests); otherwise `url` + `sha256` are required and `size`
    feeds progress reporting."""

    name: str
    url: str | None = None
    sha256: str | None = None
    size: int | None = None
    path: str | Path | None = None


def _default_model() -> ModelSpec:
    # Decision 0016: Qwen2.5-1.5B-Instruct Q4_K_M, Apache-2.0, ~1.04 GB.
    # Hash from the HF tree API (X-Linked-ETag), checked 2026-12.
    return ModelSpec(
        name="qwen2.5-1.5b-instruct-q4_k_m",
        url=(
            "https://huggingface.co/Qwen/Qwen2.5-1.5B-Instruct-GGUF"
            "/resolve/91cad51170dc346986eccefdc2dd33a9da36ead9"
            "/qwen2.5-1.5b-instruct-q4_k_m.gguf"
        ),
        sha256="6a1a2eb6d15622bf3c96857206351ba97e1af16c30d7a74ee38970e434e9407e",
        size=1_117_320_736,
    )


DEFAULT_MODEL_NAME = "qwen2.5-1.5b-instruct-q4_k_m"


@dataclass
class LlamaConfig:
    """Server configuration. `variant` picks the backend: "auto"
    (Vulkan then CPU on win/linux, llama-server on macOS), "cpu",
    "vulkan", or "cuda" (needs the app-declared llama-server-cuda unit).
    CPU is always the final fallback except for "cpu" itself."""

    model: ModelSpec = field(default_factory=_default_model)
    variant: str = "auto"
    context_size: int = 4096
    threads: int = 0  # 0 = server default
    embeddings: bool = False
    # llama-server needs ~30 s on macOS for its first Metal-less cold
    # start; the default keeps generous headroom (decision 0016 measured
    # 25-38 s).
    health_timeout_s: float = 60.0
    server_args: tuple[str, ...] = ()  # extra argv appended verbatim


@dataclass
class LlamaStatus:
    """What `status()` reports. The serving port and API key stay
    internal by design - nothing off this process may drive the server."""

    state: str  # "stopped" | "starting" | "ready" | "unhealthy"
    variant: str | None
    model: str
    attempts: list[dict] = field(default_factory=list)
    stderr_tail: list[str] = field(default_factory=list)
    error: str | None = None


def _candidates(
    pref: str, *, platform_: str | None = None, machine: str | None = None
) -> list[tuple[str, str]]:
    """(variant, unit) pairs to try, in order. Injectable platform for
    tests; the real values come from sys.platform/platform.machine()."""
    plat = platform_ if platform_ is not None else sys.platform
    if plat == "darwin":
        mach = machine if machine is not None else platform.machine()
        return [("metal" if mach == "arm64" else "cpu", "llama-server")]
    if pref == "cpu":
        return [("cpu", "llama-server")]
    if pref == "cuda":
        return [("cuda", "llama-server-cuda"), ("cpu", "llama-server")]
    if pref == "vulkan":
        return [("vulkan", "llama-server-vulkan"), ("cpu", "llama-server")]
    return [("vulkan", "llama-server-vulkan"), ("cpu", "llama-server")]


async def _list_devices(unit: str) -> str:
    """`llama-server --list-devices`: which devices the Vulkan build sees.

    Probe is Vulkan-only (decision 0016): it is the variant that can
    degrade silently to `(none)` devices. Never raises - a failed probe
    is recorded, not fatal."""
    try:
        p = await proc.spawn(unit, "--list-devices", stdout=proc.PIPE, stderr=proc.PIPE)
        out: list[str] = []
        err: list[str] = []

        async def rd(lines, acc):
            if lines is not None:
                async for line in lines:
                    acc.append(line.rstrip())

        await asyncio.wait_for(
            asyncio.gather(rd(p.stdout, out), rd(p.stderr, err), p.wait()),
            timeout=15,
        )
        return "\n".join(out + err).strip()
    except Exception as e:  # noqa: BLE001 - probe never kills startup
        return f"probe failed: {type(e).__name__}: {e}"


def _err(e: Exception) -> LlamaCppError:
    if isinstance(e, httpx.HTTPStatusError):
        try:
            detail = e.response.json().get("error", e.response.text)
        except (ValueError, AttributeError):
            detail = e.response.text
        if isinstance(detail, dict):
            detail = detail.get("message", str(detail))
        return LlamaCppError(f"llama-server error {e.response.status_code}: {detail}")
    if isinstance(e, (httpx.ConnectError, httpx.ConnectTimeout)):
        return LlamaCppError(
            "llama-server is not reachable - it may have crashed "
            f"({_M.status().error or 'see status()'})"
        )
    return LlamaCppError(f"llama-server request failed: {e or type(e).__name__}")


class _Manager:
    """Session state: config, live server, variant attempts, the crash
    counter, and the state machine behind status()."""

    def __init__(self) -> None:
        self.config = LlamaConfig()
        self.state = "stopped"
        self.server: Server | None = None
        self.model_path: Path | None = None
        self.attempts: list[dict] = []
        self.restarts = 0
        self.error: str | None = None
        self._stopping = False
        self._lock: asyncio.Lock | None = None
        self._changed: asyncio.Event | None = None
        self._watch: asyncio.Task | None = None
        self._loop: asyncio.AbstractEventLoop | None = None

    def _sync_primitives(self) -> None:
        loop = asyncio.get_running_loop()
        if self._loop is not loop:
            self._loop = loop
            self._lock = asyncio.Lock()
            self._changed = asyncio.Event()

    def _set_state(self, state: str) -> None:
        self.state = state
        if self._changed is not None:
            self._changed.set()
            self._changed = asyncio.Event()

    def status(self) -> LlamaStatus:
        return LlamaStatus(
            state=self.state,
            variant=self.server.variant if self.server else None,
            model=self.config.model.name,
            attempts=list(self.attempts),
            stderr_tail=self.server.tail() if self.server else [],
            error=self.error,
        )

    async def _resolve_model(self) -> Path:
        spec = self.config.model
        if spec.path is not None:
            return Path(spec.path)
        if not spec.url or not spec.sha256:
            raise LlamaCppError(
                f"model {spec.name!r}: pass either path= or url=+sha256="
            )
        loading(COMPONENT, 0.05, spec.name)
        p = await asyncio.to_thread(
            models.fetch,
            spec.name,
            url=spec.url,
            sha256=spec.sha256,
            size=spec.size,
        )
        loading(COMPONENT, 0.4, COMPONENT)
        return p

    async def start(self, config: LlamaConfig) -> None:
        self._sync_primitives()
        assert self._lock is not None
        async with self._lock:
            if self.state == "ready" and self.config == config:
                return
            if self.state in ("ready", "starting"):
                await self._stop_locked()
            self.config = config
            self.error = None
            self.restarts = 0
            self.attempts = []
            self._set_state("starting")
            try:
                self.model_path = await self._resolve_model()
                await self._spawn_chain()
            except Exception:
                if self.state == "starting":
                    self._set_state("unhealthy")
                raise

    async def _spawn_chain(self) -> None:
        assert self.model_path is not None
        last_err: Exception | None = None
        for variant, unit in _candidates(self.config.variant):
            try:
                binary(unit)
            except (KeyError, RuntimeError):
                self.attempts.append(
                    {"variant": variant, "unit": unit, "result": "not-declared"}
                )
                continue
            devices = await _list_devices(unit) if variant == "vulkan" else None
            srv = Server(unit, variant, self.config)
            try:
                await srv.start(self.model_path)
            except Exception as e:  # noqa: BLE001 - any failure falls back
                await srv.stop()
                last_err = e
                self.attempts.append(
                    {
                        "variant": variant,
                        "unit": unit,
                        "result": "fail-fast",
                        "error": str(e),
                        "devices": devices,
                        "stderr_tail": srv.tail(),
                    }
                )
                continue
            self.attempts.append(
                {
                    "variant": variant,
                    "unit": unit,
                    "result": "started",
                    "startup_ms": round(srv.started_ms or 0),
                    "devices": devices,
                }
            )
            self.server = srv
            self._set_state("ready")
            ready(COMPONENT)
            self._watch = asyncio.create_task(self._watch_exit(srv))
            return
        self.error = str(last_err) if last_err else "no declared backend"
        self._set_state("unhealthy")
        failed(COMPONENT, self.error)
        raise LlamaCppError(f"llama-server could not start: {self.error}")

    async def _watch_exit(self, srv: Server) -> None:
        """Crash policy (0016): one restart after a short backoff, then
        unhealthy with the stderr tail. Never a restart loop."""
        rc = await srv.wait()
        srv.cleanup_keydir()  # dead process - the key file is no longer needed
        if self._stopping or self.state != "ready" or self.server is not srv:
            return
        self.attempts.append(
            {
                "variant": srv.variant,
                "unit": srv.unit,
                "result": "crashed",
                "returncode": rc,
                "stderr_tail": srv.tail(),
            }
        )
        if self.restarts >= _RESTARTS:
            self.error = (
                f"{srv.unit} exited rc={rc} after {_RESTARTS} restart(s): "
                + " | ".join(srv.tail(6))
            )
            self._set_state("unhealthy")
            failed(COMPONENT, self.error)
            return
        self.restarts += 1
        self._set_state("starting")
        loading(COMPONENT, None, f"{srv.unit} crashed (rc={rc}); restarting")
        await asyncio.sleep(_BACKOFF_S)
        if self._stopping:
            return
        assert self.model_path is not None
        new = Server(srv.unit, srv.variant, srv.config)
        try:
            await new.start(self.model_path)
        except Exception as e:  # noqa: BLE001 - crash restart failed
            await new.stop()
            self.attempts.append(
                {
                    "variant": new.variant,
                    "unit": new.unit,
                    "result": "restart-failed",
                    "error": str(e),
                    "stderr_tail": new.tail(),
                }
            )
            self.error = f"{new.unit} failed to restart: {e}"
            self._set_state("unhealthy")
            failed(COMPONENT, self.error)
            return
        self.attempts.append(
            {
                "variant": new.variant,
                "unit": new.unit,
                "result": "started",
                "startup_ms": round(new.started_ms or 0),
                "restart": True,
            }
        )
        self.server = new
        self._set_state("ready")
        ready(COMPONENT)
        self._watch = asyncio.create_task(self._watch_exit(new))

    async def ensure(self) -> Server:
        """The running server, lazily starting on first use. Raises for
        the unhealthy terminal state - explicit start() is the recovery."""
        self._sync_primitives()
        while True:
            if self.state == "ready" and self.server is not None:
                return self.server
            if self.state == "unhealthy":
                raise LlamaCppError(f"llama-server is unhealthy: {self.error}")
            if self.state == "stopped":
                await self.start(LlamaConfig())
                continue
            # starting: wait for the next transition
            assert self._changed is not None
            await self._changed.wait()

    async def stop(self) -> None:
        self._sync_primitives()
        assert self._lock is not None
        async with self._lock:
            await self._stop_locked()

    async def _stop_locked(self) -> None:
        self._stopping = True
        if self._watch is not None:
            if not self._watch.get_loop().is_closed():
                self._watch.cancel()
                with contextlib.suppress(asyncio.CancelledError):
                    await self._watch
            self._watch = None
        if self.server is not None:
            await self.server.stop()
            self.server = None
        self._stopping = False
        self._set_state("stopped")


_M = _Manager()


def _stop_at_exit() -> None:
    srv = _M.server
    if srv is not None:
        if srv.p is not None and srv.p.returncode is None:
            try:
                srv.p.terminate()
            except Exception:  # noqa: BLE001, S110
                pass
        srv.cleanup_keydir()


atexit.register(_stop_at_exit)


# ---- public API -------------------------------------------------------------


async def start(config: LlamaConfig | None = None) -> None:
    """Fetch the model (first run), pick a backend, spawn llama-server,
    wait on /health. Calling chat/complete/embeddings without start()
    starts lazily with the default config. Re-starting with a different
    config replaces the server."""
    await _M.start(config or LlamaConfig())


async def stop() -> None:
    """Kill the server tree. Supervisor containment also reaps it on
    runtime exit, plus the atexit terminate."""
    await _M.stop()


async def status() -> LlamaStatus:
    """Server state, the chosen variant, and every variant attempt
    (started / fail-fast / not-declared / crashed / restart-failed)."""
    return _M.status()


async def chat(
    messages: list[Message], *, model: str | None = None, **params
) -> AsyncIterator[str]:
    """Yield assistant content deltas for a chat completion
    (/v1/chat/completions SSE). Cancelling the consuming task aborts the
    HTTP request mid-stream, which stops server-side generation."""
    srv = await _M.ensure()
    assert srv.client is not None
    loaded = _M.config.model.name
    if model is not None and model != loaded:
        raise LlamaCppError(
            f"llama-server is loaded with {loaded!r}; a bundled server "
            "serves one model per process - pass model=None or restart "
            "with a matching LlamaConfig"
        )
    payload = {
        "model": loaded,
        "messages": [{"role": m.role, "content": m.content} for m in messages],
        "stream": True,
        **params,
    }
    try:
        async for obj in stream_sse(srv.client, "/v1/chat/completions", payload):
            choices = obj.get("choices") or []
            if not choices:
                continue
            delta = (choices[0].get("delta") or {}).get("content")
            if delta:
                yield delta
            if choices[0].get("finish_reason"):
                return
    except LlamaCppError:
        raise
    except httpx.HTTPError as e:
        raise _err(e) from e


async def complete(prompt: str, **params) -> AsyncIterator[str]:
    """Yield content deltas for a raw /completion. Same streaming and
    cancellation contract as chat()."""
    srv = await _M.ensure()
    assert srv.client is not None
    payload = {"prompt": prompt, "n_predict": 256, "stream": True, **params}
    try:
        async for obj in stream_sse(srv.client, "/completion", payload):
            content = obj.get("content")
            if content:
                yield content
            if obj.get("stop"):
                return
    except LlamaCppError:
        raise
    except httpx.HTTPError as e:
        raise _err(e) from e


async def embeddings(texts: list[str]) -> list[list[float]]:
    """One embedding vector per input text. Requires the server to have
    been started with `LlamaConfig(embeddings=True)` - llama-server only
    serves /embedding then."""
    if not _M.config.embeddings:
        raise LlamaCppError(
            "embeddings need the server started with LlamaConfig(embeddings=True)"
        )
    srv = await _M.ensure()
    assert srv.client is not None
    try:
        r = await srv.client.post("/embedding", json={"content": list(texts)})
        r.raise_for_status()
    except httpx.HTTPError as e:
        raise _err(e) from e
    data = r.json()
    emb = data.get("embedding")
    if not isinstance(emb, list):
        raise LlamaCppError(f"unexpected /embedding response: {data!r}")
    # A single-element answer can come back as a flat vector.
    if emb and not isinstance(emb[0], list):
        return [emb]
    return emb
