"""Python stderr capture and app diagnostic events (decision 0015 §3).

The wrapper starts as a strict pass-through to the real stderr fd. Once
the host advertises ``diag_stderr`` it captures Python-level writes into
capped lines instead; raw fd writes still bypass it by design. Diagnostic
frames are lossy and low priority on the host channel — user code must
never block on them.
"""

from __future__ import annotations

import atexit
import contextvars
import math
import os
import re
import sys
import threading
import traceback
from collections import deque
from collections.abc import Callable
from typing import Any

LINE_CAP = 8 * 1024
TRUNC_MARK = "…[truncated]"
QUEUE_CAP = 512
APP_EVENT_CAP = 4096
DROP_MARK = "[dropped {} stderr lines]"

# The wire call id (the JSON-RPC request id), not the supervisor task id.
current_call_id: contextvars.ContextVar[int | str | None] = contextvars.ContextVar(
    "pylair_diag_call_id", default=None
)

_sender: Callable[[str, dict, bool], None] | None = None
_flush_hook: Callable[[float], bool] | None = None
_original_stderr_fd: int | None = None
_wrapper: DiagStream | None = None
_state_lock = threading.Lock()


class DiagEntry:
    """One queued diagnostic item.

    ``payload`` is opaque to the queue: serialized frame bytes in the
    runtime server, a small dict in a worker. ``dropped_before`` carries
    evictions forward even when the lines that first absorbed them are
    themselves evicted, so the count can never be lost.
    """

    __slots__ = ("counts_stderr", "dropped_before", "flush_event", "payload")

    def __init__(
        self,
        payload: Any = None,
        *,
        counts_stderr: bool = False,
        flush_event: threading.Event | None = None,
        dropped_before: int = 0,
    ) -> None:
        self.payload = payload
        self.counts_stderr = counts_stderr
        self.flush_event = flush_event
        self.dropped_before = dropped_before


class LossyDiagQueue:
    """Bounded drop-oldest diagnostic lane.

    Flush sentinels are ordering markers, not lines: they are never
    evicted and do not consume the 512-line budget.
    """

    def __init__(self, capacity: int = QUEUE_CAP) -> None:
        self.capacity = capacity
        self._items: deque[DiagEntry] = deque()
        self._pending_dropped = 0
        self._lock = threading.Lock()

    def _evict_one_locked(self) -> bool:
        for idx, entry in enumerate(self._items):
            if entry.payload is None:
                continue
            del self._items[idx]
            if entry.counts_stderr:
                self._pending_dropped += entry.dropped_before + 1
            return True
        return False

    def _line_count_locked(self) -> int:
        return sum(1 for entry in self._items if entry.payload is not None)

    def push(self, payload: Any, *, counts_stderr: bool) -> None:
        with self._lock:
            while self._line_count_locked() >= self.capacity:
                if not self._evict_one_locked():
                    break
            entry = DiagEntry(
                payload,
                counts_stderr=counts_stderr,
                dropped_before=self._pending_dropped,
            )
            self._pending_dropped = 0
            self._items.append(entry)

    def push_flush(self, event: threading.Event) -> None:
        with self._lock:
            self._items.append(DiagEntry(flush_event=event))

    def push_front(self, entry: DiagEntry) -> None:
        with self._lock:
            self._items.appendleft(entry)

    def pop(self) -> DiagEntry | None:
        with self._lock:
            if not self._items:
                return None
            return self._items.popleft()

    def drain_payloads(self) -> list[tuple[int, Any]]:
        """Empty the queue as ``(dropped_before, payload)`` pairs."""
        out: list[tuple[int, Any]] = []
        with self._lock:
            while self._items:
                entry = self._items.popleft()
                if entry.payload is not None:
                    out.append((entry.dropped_before, entry.payload))
            self._pending_dropped = 0
        return out

    def clear(self) -> None:
        with self._lock:
            self._items.clear()
            self._pending_dropped = 0


class DiagStream:
    """One text-writer object installed as both sys.stdout and sys.stderr."""

    encoding = "utf-8"
    errors = "replace"

    def __init__(self, fd: int) -> None:
        self._fd = fd
        self._capture = False
        self._lock = threading.RLock()
        self._buf = bytearray()
        self._over = False
        self._line_ctx: Any = _NO_CONTEXT
        self._line_mixed = False

    def fileno(self) -> int:
        # faulthandler and low-level users that genuinely want the fd get
        # the real stderr fd. Their writes are deliberately unattributed.
        return self._fd

    def isatty(self) -> bool:
        try:
            return os.isatty(self._fd)
        except OSError:
            return False

    def writable(self) -> bool:
        return True

    def enable_capture(self) -> None:
        with self._lock:
            # A pass-through partial line is split here, never replayed or
            # merged: capture starts at this write boundary (0015 §3).
            self._buf.clear()
            self._over = False
            self._line_ctx = _NO_CONTEXT
            self._line_mixed = False
            self._capture = True

    def write(self, text: Any) -> int:
        if not isinstance(text, str):
            text = str(text)
        data = text.encode("utf-8", errors="replace")
        if not data:
            return 0
        with self._lock:
            if not self._capture:
                view = memoryview(data)
                while view:
                    try:
                        n = os.write(self._fd, view)
                    except InterruptedError:
                        continue
                    except OSError:
                        break
                    view = view[n:]
                return len(text)
            call_id = current_call_id.get()
            for part in data.splitlines(keepends=True):
                self._feed_part(part, call_id)
            return len(text)

    def writelines(self, lines: list[str]) -> None:
        for line in lines:
            self.write(line)

    def _feed_part(self, part: bytes, call_id: Any) -> None:
        body = part[:-1] if part.endswith(b"\n") else part
        if not self._buf and not self._over and self._line_ctx is _NO_CONTEXT:
            self._line_ctx = call_id
        elif self._line_ctx != call_id:
            self._line_mixed = True
        if body and not self._over:
            room = LINE_CAP - len(self._buf)
            if len(body) <= room:
                self._buf.extend(body)
            else:
                self._buf.extend(body[:room])
                self._over = True
        elif body:
            # Already over the cap: swallow the tail of this one line.
            pass
        if part.endswith(b"\n"):
            self._complete_line()

    def _complete_line(self) -> None:
        if not self._buf and not self._over and self._line_ctx is _NO_CONTEXT:
            return
        line = bytes(self._buf).decode("utf-8", errors="replace")
        if self._over:
            line += TRUNC_MARK
        call_id = (
            None
            if self._line_mixed or self._line_ctx is _NO_CONTEXT
            else self._line_ctx
        )
        self._buf.clear()
        self._over = False
        self._line_ctx = _NO_CONTEXT
        self._line_mixed = False
        _emit_stderr_line(line, call_id)

    def flush(self) -> None:
        with self._lock:
            if self._capture:
                self._complete_line()

    def shutdown(self) -> None:
        self.flush()


_NO_CONTEXT = object()


def install() -> DiagStream:
    """Install the shared wrapper once and keep the original stderr fd."""
    global _original_stderr_fd, _wrapper
    with _state_lock:
        if _wrapper is not None:
            return _wrapper
        fd = os.dup(2)
        _original_stderr_fd = fd
        wrapper = DiagStream(fd)
        sys.stdout = wrapper
        sys.stderr = wrapper
        _wrapper = wrapper
        _install_fatal_hooks()
        atexit.register(_atexit_flush)
        return wrapper


def wrapper() -> DiagStream | None:
    return _wrapper


def configure(
    sender: Callable[[str, dict, bool], None] | None,
    flush_hook: Callable[[float], bool] | None = None,
) -> None:
    """Attach the process-local diagnostic lane.

    ``sender(method, params, counts_stderr)`` must never block or raise.
    The runtime server supplies the low-priority frame lane; workers supply
    their private-channel handoff.
    """
    global _sender, _flush_hook
    with _state_lock:
        _sender = sender
        _flush_hook = flush_hook


def enable_capture() -> None:
    if _wrapper is not None:
        _wrapper.enable_capture()


def capture_enabled() -> bool:
    return bool(_wrapper is not None and _wrapper._capture)


def _emit_stderr_line(line: str, call_id: int | str | None) -> None:
    sender = _sender
    if sender is None:
        return
    params: dict[str, Any] = {"line": line}
    if call_id is not None:
        params["call_id"] = call_id
    try:
        sender("diag.stderr", params, True)
    except Exception:  # noqa: BLE001,S110 - diagnostics never fail user code
        pass


def cap_line_text(text: str) -> str:
    """Apply the encoded-byte line cap to already-valid text."""
    data = text.encode("utf-8", errors="replace")
    if len(data) <= LINE_CAP:
        return text
    return data[:LINE_CAP].decode("utf-8", errors="replace") + TRUNC_MARK


def emit_stderr_line(line: str, call_id: int | str | None = None) -> None:
    """Emit one already-complete stderr line when negotiation enabled capture."""
    if not capture_enabled():
        return
    _emit_stderr_line(cap_line_text(line), call_id)


def emit_exception_line(line: str, call_id: int | str | None = None) -> None:
    """Emit one diagnostics-only exception line when capture is negotiated."""
    if not capture_enabled():
        return
    sender = _sender
    if sender is None:
        return
    params: dict[str, Any] = {"line": cap_line_text(line)}
    if call_id is not None:
        params["call_id"] = call_id
    try:
        sender("diag.exception", params, True)
    except Exception:  # noqa: BLE001,S110 - diagnostics never fail user code
        pass


def emit_exception_traceback(exc: BaseException, call_id: int | str | None) -> None:
    """The call-boundary traceback copy required by decision 0015 section 3."""
    if not capture_enabled():
        return
    text = "".join(traceback.format_exception(type(exc), exc, exc.__traceback__))
    for line in text.splitlines():
        emit_exception_line(line, call_id)


def flush_partial() -> None:
    if _wrapper is not None:
        _wrapper.flush()


def flush_queue(timeout_s: float = 0.25) -> bool:
    """Wait for queued diagnostics to reach the frame fd, bounded."""
    flush_partial()
    hook = _flush_hook
    if hook is None:
        return False
    try:
        return bool(hook(timeout_s))
    except Exception:  # noqa: BLE001 - a diagnostic flush never fails fatal output
        return False


def direct_write(text: str) -> None:
    """Write fatal output to the original stderr fd, bypassing capture."""
    fd = _original_stderr_fd if _original_stderr_fd is not None else 2
    data = text.encode("utf-8", errors="replace")
    view = memoryview(data)
    while view:
        try:
            n = os.write(fd, view)
        except InterruptedError:
            continue
        except OSError:
            return
        view = view[n:]


def fatal_write(text: str) -> None:
    """The fatal-path ordering: bounded queue flush, then direct fd write."""
    flush_queue(0.250)
    direct_write(text)


def _format_unraisable(args: sys.UnraisableHookArgs) -> str:
    obj = getattr(args, "object", None)
    prefix = (
        f"Exception ignored in: {obj!r}\n" if obj is not None else "Exception ignored\n"
    )
    return prefix + "".join(
        traceback.format_exception(args.exc_type, args.exc_value, args.exc_traceback)
    )


def _install_fatal_hooks() -> None:
    def excepthook(exc_type: type[BaseException], exc: BaseException, tb: Any) -> None:
        fatal_write("".join(traceback.format_exception(exc_type, exc, tb)))

    def threading_hook(args: threading.ExceptHookArgs) -> None:
        thread = getattr(args, "thread", None)
        prefix = f"Exception in thread {thread.name}:\n" if thread is not None else ""
        fatal_write(
            prefix
            + "".join(
                traceback.format_exception(
                    args.exc_type, args.exc_value, args.exc_traceback
                )
            )
        )

    def unraisable(args: sys.UnraisableHookArgs) -> None:
        fatal_write(_format_unraisable(args))

    sys.excepthook = excepthook
    threading.excepthook = threading_hook
    sys.unraisablehook = unraisable


def _atexit_flush() -> None:
    flush_queue(0.250)


_NAME_RE = re.compile(r"^[a-z][a-z0-9_]*(?:\.[a-z][a-z0-9_]*)+$")


def validate_event(name: Any, fields: Any) -> tuple[str, dict[str, Any]]:
    """Validate the public app-event shape before it enters the lane."""
    if not isinstance(name, str) or not _NAME_RE.fullmatch(name):
        raise ValueError(
            "diagnostic event names must be lowercase and namespaced, like 'model.load_finished'"
        )
    if fields is None:
        fields = {}
    if not isinstance(fields, dict):
        raise TypeError("diagnostic fields must be a dict of scalar values")
    clean: dict[str, Any] = {}
    for key, value in fields.items():
        if not isinstance(key, str) or not key:
            raise TypeError("diagnostic field names must be non-empty strings")
        if (
            value is None
            or isinstance(value, (bool, str, int))
            or (isinstance(value, float) and math.isfinite(value))
        ):
            clean[key] = value
        else:
            raise TypeError(
                f"diagnostic field {key!r} must be a string, finite number, boolean or null"
            )
    return name, clean


def forward_event(name: str, fields: dict[str, Any]) -> None:
    """Forward an already-validated worker event without revalidation."""
    sender = _sender
    if sender is not None:
        try:
            sender("diag.event", {"name": name, "fields": fields}, False)
        except Exception:  # noqa: BLE001,S110 - diagnostics never fail user code
            pass


def diagnostic(name: str, fields: dict[str, Any] | None = None) -> None:
    """Emit an app-defined diagnostic event on the lossy lane."""
    name, clean = validate_event(name, fields)
    params = {"name": name, "fields": clean}
    # json is imported lazily so importing pylair._diag never depends on
    # the runtime codec module's own initialization order.
    import json

    encoded = json.dumps(params, ensure_ascii=False, separators=(",", ":")).encode()
    if len(encoded) > APP_EVENT_CAP:
        raise ValueError(f"diagnostic event exceeds the {APP_EVENT_CAP}-byte cap")
    sender = _sender
    if sender is not None:
        try:
            sender("diag.event", params, False)
        except Exception:  # noqa: BLE001,S110 - diagnostics never fail user code
            pass


def reset_for_tests() -> None:
    """Test isolation only: detach sender state; the installed stream stays."""
    configure(None, None)
    if _wrapper is not None:
        with _wrapper._lock:
            _wrapper._capture = False
            _wrapper._buf.clear()
            _wrapper._over = False
            _wrapper._line_ctx = _NO_CONTEXT
            _wrapper._line_mixed = False
