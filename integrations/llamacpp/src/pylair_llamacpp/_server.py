"""One llama-server child process: loopback only, per-launch key, drained stderr.

The API key never travels on the command line - argv is world-readable
(/proc/<pid>/cmdline on Linux, ps on macOS). It is written to a 0600
file inside a private 0700 temp dir and passed as --api-key-file.

Process plumbing only - variant selection and the crash policy live in
client.py. The spawn goes through pylair.proc (decision 0014 sec. 4): the
tree dies on task cancellation and on runtime exit via supervisor
containment, plus the atexit terminate registered in client.py.
"""

import asyncio
import contextlib
import json
import os
import secrets
import shutil
import socket
import sys
import tempfile
import time
from collections import deque
from collections.abc import AsyncIterator
from pathlib import Path
from typing import TYPE_CHECKING

import httpx
from pylair import proc

if TYPE_CHECKING:
    from .client import LlamaConfig


def _free_port() -> int:
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    port = s.getsockname()[1]
    s.close()
    return port


class Server:
    """A spawned llama-server with its HTTP client and stderr tail."""

    def __init__(self, unit: str, variant: str, config: "LlamaConfig") -> None:
        self.unit = unit
        self.variant = variant
        self.config = config
        self.port = _free_port()
        self.api_key = secrets.token_hex(16)
        self.p: proc.Proc | None = None
        self.client: httpx.AsyncClient | None = None
        self.stderr_tail: deque[str] = deque(maxlen=80)
        self.started_ms: float | None = None
        self._drain: asyncio.Task | None = None
        self._keydir: Path | None = None
        self.keyfile = self._write_keyfile()

    def _write_keyfile(self) -> Path:
        """0600 key file inside a private 0700 temp dir - POSIX modes are
        enforced explicitly; on Windows the user's temp dir already has a
        per-user ACL, which is sufficient."""
        d = Path(tempfile.mkdtemp(prefix="pylair-llama-"))
        if os.name == "posix":
            os.chmod(d, 0o700)
        keyfile = d / "api-key"
        fd = os.open(keyfile, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
        with os.fdopen(fd, "w") as f:
            f.write(self.api_key + "\n")
        self._keydir = d
        return keyfile

    def cleanup_keydir(self) -> None:
        if self._keydir is not None:
            shutil.rmtree(self._keydir, ignore_errors=True)
            self._keydir = None

    def argv(self, model: Path) -> list[str]:
        cfg = self.config
        args = [
            "--host",
            "127.0.0.1",
            "--port",
            str(self.port),
            "--api-key-file",
            str(self.keyfile),
            "--model",
            str(model),
            "--ctx-size",
            str(cfg.context_size),
            "--parallel",
            "1",
        ]
        if cfg.threads:
            args += ["--threads", str(cfg.threads)]
        if cfg.embeddings:
            args.append("--embeddings")
        args += cfg.server_args
        return args

    async def start(self, model: Path) -> None:
        t0 = time.monotonic()
        self.p = await proc.spawn(
            self.unit,
            *self.argv(model),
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
        timeout = self.config.health_timeout_s
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            rc = self.p.returncode if self.p else None
            if rc is not None:
                tail = " | ".join(list(self.stderr_tail)[-6:])
                raise RuntimeError(f"{self.unit} exited rc={rc}: {tail}")
            try:
                remaining = deadline - time.monotonic()
                r = await self.client.get("/health", timeout=min(5.0, remaining))
                if r.status_code == 200:
                    return
            except httpx.HTTPError:
                pass
            await asyncio.sleep(0.25)
        raise RuntimeError(f"{self.unit}: /health timeout after {timeout}s")

    async def wait(self) -> int:
        assert self.p is not None
        return await self.p.wait()

    async def stop(self) -> None:
        # Every step tolerates a dead loop: stop() may run on a different
        # loop than start() (or after the spawn loop closed - tests,
        # interpreter teardown). The process kill is what must land.
        if self._drain is not None and not self._drain.get_loop().is_closed():
            self._drain.cancel()
            with contextlib.suppress(asyncio.CancelledError):
                await self._drain
        self._drain = None
        if self.client is not None:
            try:
                await self.client.aclose()
            except RuntimeError:  # client transports bound to a dead loop
                pass
            self.client = None
        if self.p is not None and self.p.returncode is None:
            try:
                await proc.kill_tree(self.p.process, grace_s=2.0)
            except Exception:  # noqa: BLE001 - dead loop mid-teardown
                try:
                    self.p.kill()
                except Exception:  # noqa: BLE001, S110
                    pass
        self.cleanup_keydir()

    def tail(self, n: int = 10) -> list[str]:
        return list(self.stderr_tail)[-n:]


async def stream_sse(
    client: httpx.AsyncClient, path: str, payload: dict
) -> AsyncIterator[dict]:
    """Yield parsed `data:` JSON objects from a llama-server SSE POST.

    Cancelling the consuming task unwinds the `async with`, which closes
    the HTTP stream - llama-server stops generating on connection close.
    """
    async with client.stream("POST", path, json=payload) as r:
        r.raise_for_status()
        async for line in r.aiter_lines():
            if not line.startswith("data:"):
                continue
            data = line[5:].strip()
            if not data or data == "[DONE]":
                continue
            try:
                yield json.loads(data)
            except ValueError:
                continue
