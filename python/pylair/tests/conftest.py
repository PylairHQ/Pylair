"""Shared harness: drive a real `python -m pylair` subprocess over frames."""

from __future__ import annotations

import json
import os
import queue
import struct
import subprocess
import sys
import threading
from pathlib import Path

import pytest

HERE = Path(__file__).parent
_LEN = struct.Struct(">I")


class Runtime:
    """A spawned pylair runtime with frame-level access."""

    def __init__(
        self,
        module: str = "testapp",
        env: dict | None = None,
        python: str | None = None,
    ):
        env = dict(os.environ) | (env or {})
        env.pop("PYTHONPATH", None)
        # A SIGABRT to a wedged runtime dumps every thread's stack to its
        # stderr — the flake-hunt diagnostics in test_warm._hang_dump rely
        # on it. No effect on normal operation.
        env["PYTHONFAULTHANDLER"] = "1"
        self.proc = subprocess.Popen(
            # _diag_run.py wraps `python -m pylair` (runpy, alter_sys —
            # identical argv/env semantics) to add a SIGUSR1 coroutine-task
            # dump for the warm-suite flake hunt.
            [python or sys.executable, str(HERE / "_diag_run.py"), module],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            cwd=HERE,
            env=env,
        )
        self._q: queue.Queue = queue.Queue()
        self.stderr_lines: list[str] = []
        self.stderr_cond = threading.Condition()
        self._stdout_resume = threading.Event()
        self._stdout_resume.set()
        self.io_error: str | None = None
        self._stdout_t = threading.Thread(target=self._drain_stdout, daemon=True)
        self._stdout_t.start()
        self._stderr_t = threading.Thread(target=self._drain_stderr, daemon=True)
        self._stderr_t.start()

    def _drain_stdout(self) -> None:
        try:
            while True:
                self._stdout_resume.wait()
                hdr = self.proc.stdout.read(4)
                if len(hdr) < 4:
                    return
                (n,) = _LEN.unpack(hdr)
                body = self.proc.stdout.read(n)
                self._q.put(json.loads(body))
        except (OSError, ValueError) as e:
            # The reader thread is now dead — every later frame is lost.
            # Surface it on the next recv instead of starving the wait.
            self.io_error = str(e)
            self._q.put({"__io_error__": str(e)})

    def _drain_stderr(self) -> None:
        for line in self.proc.stderr:
            with self.stderr_cond:
                self.stderr_lines.append(line.decode(errors="replace"))
                self.stderr_cond.notify_all()

    def pause_stdout(self) -> None:
        self._stdout_resume.clear()

    def resume_stdout(self) -> None:
        self._stdout_resume.set()

    def wait_stderr(self, needle: str, timeout: float = 10.0) -> None:
        """Block until a raw stderr line contains needle (no polling sleep)."""
        with self.stderr_cond:
            found = self.stderr_cond.wait_for(
                lambda: any(needle in line for line in self.stderr_lines), timeout
            )
        if not found:
            raise AssertionError(
                f"missing stderr line containing {needle!r}: {self.stderr_lines!r}"
            )

    def send(self, msg: dict) -> None:
        body = json.dumps(msg).encode()
        self.proc.stdin.write(_LEN.pack(len(body)) + body)
        self.proc.stdin.flush()

    def send_raw(self, data: bytes) -> None:
        self.proc.stdin.write(data)
        self.proc.stdin.flush()

    def recv(self, timeout: float = 10.0) -> dict:
        msg = self._q.get(timeout=timeout)
        if "__io_error__" in msg:
            raise RuntimeError(f"runtime stdout reader died: {msg['__io_error__']}")
        return msg

    def recv_until(self, pred, timeout: float = 10.0) -> dict:
        import time

        deadline = time.time() + timeout
        while time.time() < deadline:
            msg = self.recv(timeout=max(0.1, deadline - time.time()))
            if pred(msg):
                return msg
        raise TimeoutError("predicate not satisfied")

    def close_stdin(self) -> None:
        self.proc.stdin.close()

    def kill(self) -> None:
        self.proc.kill()

    def __enter__(self):
        return self

    def __exit__(self, *exc):
        if self.proc.poll() is None:
            self.proc.kill()
            self.proc.wait(timeout=5)
        return False


@pytest.fixture
def runtime():
    with Runtime() as r:
        yield r


def pid_alive(pid: int) -> bool:
    """Correct cross-platform liveness probe.

    POSIX: os.kill(pid, 0) raises for the dead - with one caveat: a
    zombie still answers it. A zombie is never alive-but-misread (the
    direction that would hide a leak), only dead-but-misread, and the
    death-wait polling in the tests absorbs init's asynchronous reap
    window. Windows has no signal 0:
    os.kill(pid, 0) does not raise reliably while any handle to the
    process object is still open (the object outlives the process), so
    the probe reads the real exit code instead - STILL_ACTIVE is the
    only state that means alive, however many handles exist."""
    if sys.platform == "win32":
        import ctypes
        import ctypes.wintypes as wt

        k32 = ctypes.windll.kernel32
        proc = k32.OpenProcess(0x1000, False, pid)  # PROCESS_QUERY_LIMITED_INFORMATION
        if not proc:
            return False
        code = wt.DWORD(0)
        ok = k32.GetExitCodeProcess(proc, ctypes.byref(code))
        k32.CloseHandle(proc)
        return bool(ok) and code.value == 259  # STILL_ACTIVE
    try:
        os.kill(pid, 0)
        return True
    except OSError:
        return False
