"""Spike i0 - llama-server embarque en binary unit (decisions 0014/0016).

Demarre llama-server sur 127.0.0.1 (port aleatoire, --api-key aleatoire),
attend /health, publie la readiness via app.component, et expose un stream
/completion SSE a travers le bridge avec annulation.

Selection du backend (I0_LLAMA_BACKEND, defaut "auto"):
- macOS arm64: unit `llama-server` (le build macOS embarque Metal) ;
- macOS x64: unit `llama-server` (CPU) ;
- win/linux auto: `llama-server-vulkan` puis `llama-server` si le build
  Vulkan refuse de demarrer (pas de GPU / pas de loader) ;
- cuda: `llama-server-cuda` explicitement, jamais par defaut.
"""

import asyncio
import atexit
import json
import os
import secrets
import socket
import sys
import time
from collections import deque
from collections.abc import AsyncIterator
from pathlib import Path

import httpx
from pylair import binary, expose, failed, loading, models, on_startup, proc, ready

COMPONENT = "llama-server"
MODEL_NAME = "smollm2-135m-q2k"
# SmolLM-135M-Instruct, Apache-2.0, Q2_K - 88 MB pour la CI.
MODEL_URL = (
    "https://huggingface.co/second-state/SmolLM-135M-Instruct-GGUF"
    "/resolve/24b2243231d5a7b55cbd3f35a99ce2eda85c0310"
    "/SmolLM-135M-Instruct-Q2_K.gguf"
)
MODEL_SHA256 = "2dadcdb51a384f161d18fefa3d3b8ce779c4b603e2538b6d2bd4ea1edb64e803"
MODEL_SIZE = 88201632
HEALTH_TIMEOUT_S = 60.0

_INFO: dict = {"state": "starting", "attempts": []}
_SERVER: "Server | None" = None


def _free_port() -> int:
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    port = s.getsockname()[1]
    s.close()
    return port


class Server:
    """Un process llama-server: loopback only, cle par session, stderr draine."""

    def __init__(self, unit: str, variant: str) -> None:
        self.unit = unit
        self.variant = variant
        self.port = _free_port()
        self.api_key = secrets.token_hex(16)
        self.p: proc.Proc | None = None
        self.client: httpx.AsyncClient | None = None
        self.stderr_tail: deque[str] = deque(maxlen=80)
        self._drain: asyncio.Task | None = None
        self.started_ms: float | None = None

    async def start(self, model: Path) -> None:
        t0 = time.monotonic()
        self.p = await proc.spawn(
            self.unit,
            "--host",
            "127.0.0.1",
            "--port",
            str(self.port),
            "--api-key",
            self.api_key,
            "--model",
            str(model),
            "--ctx-size",
            "1024",
            "--threads",
            "4",
            "--parallel",
            "1",
            stdout=proc.DEVNULL,
            stderr=proc.PIPE,
        )
        self._drain = asyncio.create_task(self._drain_stderr())
        self.client = httpx.AsyncClient(
            base_url=f"http://127.0.0.1:{self.port}",
            headers={"Authorization": f"Bearer {self.api_key}"},
            timeout=httpx.Timeout(10.0),
        )
        await self._wait_health()
        self.started_ms = (time.monotonic() - t0) * 1000

    async def _drain_stderr(self) -> None:
        assert self.p is not None and self.p.stderr is not None
        async for line in self.p.stderr:
            line = line.rstrip()
            self.stderr_tail.append(line)
            print(f"[{self.unit}] {line}", file=sys.stderr)

    async def _wait_health(self) -> None:
        deadline = time.monotonic() + HEALTH_TIMEOUT_S
        while time.monotonic() < deadline:
            rc = self.p.returncode if self.p else None
            if rc is not None:
                tail = " | ".join(list(self.stderr_tail)[-6:])
                raise RuntimeError(f"{self.unit} exited rc={rc}: {tail}")
            try:
                r = await self.client.get("/health")
                if r.status_code == 200:
                    return
            except httpx.HTTPError:
                pass
            await asyncio.sleep(0.25)
        raise RuntimeError(f"{self.unit}: /health timeout after {HEALTH_TIMEOUT_S}s")

    async def stop(self) -> None:
        if self._drain is not None:
            self._drain.cancel()
        if self.client is not None:
            await self.client.aclose()
        if self.p is not None and self.p.returncode is None:
            try:
                await proc.kill_tree(self.p.process, grace_s=2.0)
            except Exception:  # noqa: BLE001, S110 - best-effort teardown
                pass


def _stop_at_exit() -> None:
    srv = _SERVER
    if srv is not None and srv.p is not None and srv.p.returncode is None:
        try:
            srv.p.terminate()
        except Exception:  # noqa: BLE001, S110
            pass


atexit.register(_stop_at_exit)


async def _list_devices(unit: str) -> str:
    """`llama-server --list-devices`: probe des devices visibles par le build."""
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


def _candidates() -> list[tuple[str, str]]:
    if sys.platform == "darwin":
        return [("metal" if os.uname().machine == "arm64" else "cpu", "llama-server")]
    pref = os.environ.get("I0_LLAMA_BACKEND", "auto")
    if pref == "cuda":
        return [("cuda", "llama-server-cuda"), ("cpu", "llama-server")]
    if pref == "cpu":
        return [("cpu", "llama-server")]
    return [("vulkan", "llama-server-vulkan"), ("cpu", "llama-server")]


@on_startup
async def _start_llama() -> None:
    global _SERVER
    loading(COMPONENT, 0.05, "modele")
    model = await asyncio.to_thread(
        models.fetch, MODEL_NAME, url=MODEL_URL, sha256=MODEL_SHA256, size=MODEL_SIZE
    )
    loading(COMPONENT, 0.4, "llama-server")
    last_err: Exception | None = None
    for variant, unit in _candidates():
        try:
            binary(unit)
        except (KeyError, RuntimeError):
            _INFO["attempts"].append(
                {"variant": variant, "unit": unit, "result": "not-declared"}
            )
            continue
        # probe --list-devices : utile pour Vulkan (degradation silencieuse
        # "(none)") ; inutile sur darwin (un seul candidat) et cpu.
        devices = await _list_devices(unit) if variant == "vulkan" else None
        srv = Server(unit, variant)
        try:
            await srv.start(model)
        except Exception as e:  # noqa: BLE001 - any failure falls back
            await srv.stop()
            last_err = e
            _INFO["attempts"].append(
                {
                    "variant": variant,
                    "unit": unit,
                    "result": "fail-fast",
                    "error": str(e),
                    "devices": devices,
                    "stderr_tail": list(srv.stderr_tail)[-10:],
                }
            )
            continue
        _INFO["attempts"].append(
            {
                "variant": variant,
                "unit": unit,
                "result": "started",
                "startup_ms": round(srv.started_ms or 0),
                "devices": devices,
            }
        )
        _SERVER = srv
        _INFO.update(
            {
                "state": "ready",
                "variant": variant,
                "unit": unit,
                "model": MODEL_NAME,
                "startup_ms": round(srv.started_ms or 0),
            }
        )
        ready(COMPONENT)
        return
    _INFO["state"] = "failed"
    failed(COMPONENT, str(last_err) if last_err else "no declared backend")


# ---- API exposee ---------------------------------------------------------


@expose
def llama_status() -> dict:
    """Etat du serveur + historique des tentatives de backend."""
    return dict(_INFO)


@expose(requires=(COMPONENT,))
async def llama_complete(prompt: str, max_tokens: int = 32) -> AsyncIterator[str]:
    """Stream SSE /completion. L'annulation du task ferme la requete
    httpx (le `async with` sort), donc llama-server arrete de generer."""
    srv = _SERVER
    if srv is None or srv.client is None:
        raise RuntimeError("llama-server not running")
    payload = {
        "prompt": prompt,
        "n_predict": max(1, min(int(max_tokens), 256)),
        "stream": True,
        "temperature": 0.0,
        "cache_prompt": False,
    }
    async with srv.client.stream("POST", "/completion", json=payload) as r:
        r.raise_for_status()
        async for line in r.aiter_lines():
            if not line.startswith("data:"):
                continue
            data = line[5:].strip()
            if not data or data == "[DONE]":
                continue
            try:
                obj = json.loads(data)
            except ValueError:
                continue
            content = obj.get("content")
            if content:
                yield content
            if obj.get("stop"):
                return


# Fixture du self-test headless (--self-test / PYLAIR_SELF_TEST_GUI).
@expose
def hello(name: str = "world") -> str:
    return f"hello, {name} - from i0-llamacpp"
