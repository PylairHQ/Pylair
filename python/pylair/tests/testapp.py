"""Test application module loaded by the runtime under test.

Exercises every execution mode plus the stdout-hygiene guarantees.
"""

import asyncio
import enum
import os
import sys
import threading
import time
from collections.abc import AsyncGenerator
from dataclasses import dataclass
from typing import NotRequired, Required, TypedDict

import pylair
from pylair import expose


@dataclass
class Point:
    x: float
    y: float
    label: str = ""


class SearchOpts(TypedDict, total=False):
    """A partial-options TypedDict: `limit` is required even though the
    class is total=False; `label` is optional."""

    limit: Required[int]
    label: str


class Wallet(TypedDict):
    """A TypedDict mixing a BigInt leaf and a dataclass member."""

    balance: pylair.BigInt
    owner: Point
    note: NotRequired[str]


@expose
def echo_opts(opts: SearchOpts) -> SearchOpts:
    return opts


@expose
def first_opt(options: list[SearchOpts]) -> SearchOpts | None:
    return options[0] if options else None


@expose
def read_wallet(w: Wallet) -> Wallet:
    # balance + 1 is a PLAIN int (int arithmetic drops the subclass) —
    # the declared return type must re-widen it for the wire tag.
    return {"balance": w["balance"] + 1, "owner": w["owner"]}


class Color(str, enum.Enum):
    RED = "red"
    BLUE = "blue"


@expose
def boom() -> None:
    """Raises on purpose - error-field tests drive the traceback path."""
    raise ValueError("boom")


@expose
def add(a: int, b: int) -> int:
    return a + b


@expose
def print_then_answer(text: str) -> str:
    # Both print() and a raw fd-1 write must land on stderr, never the
    # frame channel (protocol §1 stdout hygiene).
    print(f"print: {text}")
    os.write(1, b"raw fd-1 write\n")
    return text


@expose
async def async_print(text: str) -> str:
    print(f"async print: {text}")
    await asyncio.sleep(0)
    return text


@expose
def uncopied_thread_print(text: str) -> str:
    import threading

    def write() -> None:
        print(f"thread print: {text}")

    t = threading.Thread(target=write)
    t.start()
    t.join()
    return text


@expose
def mixed_context_print(text: str) -> str:
    import threading

    sys.stderr.write(f"mixed {text} ")
    t = threading.Thread(target=lambda: sys.stderr.write("tail\n"))
    t.start()
    t.join()
    return text


@expose
async def stream_print(text: str):
    print(f"stream print: {text}")
    yield text


@expose
async def cancel_print_sleep(text: str) -> str:
    print(f"cancel print: {text}")
    await asyncio.sleep(30)
    return text


@expose
def thread_raises() -> str:
    import threading

    def blow() -> None:
        raise RuntimeError("thread hook boom")

    t = threading.Thread(target=blow, name="diag-hook-test")
    t.start()
    t.join()
    return "joined"


@expose
def call_excepthook() -> str:
    import sys

    try:
        raise RuntimeError("sys hook boom")
    except RuntimeError as e:
        sys.excepthook(type(e), e, e.__traceback__)
    return "hooked"


@expose
def emit_app_event() -> str:
    pylair.diagnostic("model.load_finished", {"model": "small", "ms": 1234, "ok": True})
    return "emitted"


@expose
def flood_print(n: int, width: int = 200) -> str:
    for i in range(n):
        print(f"flood line {i} " + ("x" * width))
    os.write(1, b"flood fixture done\n")
    return "flood-done"


_gated_boom_lock = threading.Lock()
_gated_boom_done = threading.Event()
_gated_boom_count = 0


@expose
def gated_boom() -> None:
    global _gated_boom_count
    with _gated_boom_lock:
        _gated_boom_count += 1
        if _gated_boom_count >= 20:
            _gated_boom_done.set()
    raise ValueError("gated boom")


@expose
def gated_success(text: str) -> str:
    # This executor thread proves work can finish independently of the event
    # loop; its raw fd marker is the synchronization event for the wire test.
    _gated_boom_done.wait()
    os.write(1, b"gated success executor ran\n")
    return text


@expose
async def echo_later(text: str, delay: float = 0.01) -> str:
    await asyncio.sleep(delay)
    return text


@expose
async def counter(n: int):
    for i in range(n):
        yield i


@expose
async def infinite():
    i = 0
    while True:
        yield i
        i += 1


_produced = 0


@expose
async def infinite_counted() -> AsyncGenerator[int, None]:
    """Infinite producer that counts what it yields — lets a test prove the
    producer actually STOPPED (not just that the consumer stopped reading)."""
    global _produced
    i = 0
    while True:
        _produced += 1
        yield i
        i += 1
        await asyncio.sleep(0)


@expose
def produced_count() -> int:
    return _produced


@expose
async def sleep_forever() -> None:
    await asyncio.sleep(3600)


@expose
async def loop_block(seconds: float) -> str:
    """Blocks the EVENT LOOP with a sync sleep - the pathological
    "blocking code inside an async def" case: inbound data floods while
    the loop is wedged and control must still reach dispatch."""
    time.sleep(seconds)  # noqa: ASYNC251 - blocking the loop is the point
    return "unblocked"


@expose
def sync_sleep(seconds: float) -> str:
    time.sleep(seconds)
    return "slept"


def _write_atomic(path: str, content: str) -> None:
    """Publish a marker atomically: a reader polling `exists()` must never
    see the empty file `open(path, "w")` leaves before the write lands."""
    tmp = f"{path}.tmp"
    with open(tmp, "w") as f:
        f.write(content)
    os.replace(tmp, path)


def _write_pidfile(path: str, pid: int) -> None:
    _write_atomic(path, str(pid))


@expose(isolated=True)
def isolated_sleep(seconds: float, pidfile: str | None = None) -> str:
    if pidfile:
        _write_pidfile(pidfile, os.getpid())
    time.sleep(seconds)
    return "slept"


@expose(isolated=True)
def sigterm_ignoring_sleep(seconds: float, pidfile: str | None = None) -> str:
    """Sleeps while ignoring SIGTERM: the kill path must burn the full
    SIGTERM grace and finish via SIGKILL (POSIX semantics only)."""
    import signal

    signal.signal(signal.SIGTERM, signal.SIG_IGN)
    if pidfile:
        _write_pidfile(pidfile, os.getpid())
    time.sleep(seconds)
    return "slept"


@expose(isolated=True)
def isolated_add(a: int, b: int) -> int:
    return a + b


@expose(isolated=True)
def isolated_env_flag() -> dict:
    """Report the env the isolated WORKER actually inherited — the proof
    that release-spec vars like PYTHONDONTWRITEBYTECODE reach workers
    spawned by the runtime, not just the runtime itself."""
    import os
    import sys

    return {
        "PYTHONDONTWRITEBYTECODE": os.environ.get("PYTHONDONTWRITEBYTECODE"),
        "dont_write_bytecode": sys.dont_write_bytecode,
    }


@expose(isolated=True)
def isolated_boom() -> None:
    raise ValueError("isolated boom")


@expose(isolated=True)
def isolated_print(text: str) -> str:
    # stdout hygiene inside the worker: print() must not corrupt the result.
    print(f"worker print: {text}")
    return text


@expose(isolated=True)
def orphan_maker(pidfile: str) -> str:
    """Spawn a grandchild that IGNORES SIGTERM, then sleep.

    Cancelling must kill the whole process group — the grandchild surviving
    is the leaked-orphan failure mode.
    """
    import subprocess

    proc = subprocess.Popen(
        [
            sys.executable,
            "-c",
            (
                "import signal, time\n"
                "signal.signal(signal.SIGTERM, signal.SIG_IGN)\n"
                "time.sleep(600)\n"
            ),
        ]
    )
    _write_pidfile(pidfile, proc.pid)
    time.sleep(600)
    return "never"


@expose(isolated=True)
def sigterm_immune(ready_file: str) -> str:
    """Worker that ignores SIGTERM and sleeps: its terminate path must
    wait the whole ISOLATED_GRACE_S before SIGKILL lands. Used to prove
    a slow kill doesn't stall the dispatch lane."""
    import signal

    signal.signal(signal.SIGTERM, signal.SIG_IGN)
    _write_atomic(ready_file, "ready")
    time.sleep(600)
    return "never"


# ---- warm workers (decision 0008) ------------------------------------------
# Each fixture runs in the function's own pool; `warm_pid` is the identity
# witness (same pid = same process = warm), the rest drive one behavior.


@expose(worker={"mode": "warm"})
def warm_boom() -> None:
    raise ValueError("warm boom")


@expose(worker={"mode": "warm"})
def warm_print(text: str) -> str:
    print(f"warm print: {text}")
    return text


@expose(worker={"mode": "warm"})
def warm_pid() -> int:
    return os.getpid()


@expose(worker={"mode": "warm"})
def warm_sleep(seconds: float, pidfile: str | None = None) -> str:
    if pidfile:
        _write_pidfile(pidfile, os.getpid())
    time.sleep(seconds)
    return "slept"


@expose(worker={"mode": "warm"})
def warm_maybe_crash(crash: bool = True) -> int:
    """Hard-die on demand — WORKER_DIED and crash-loop proofs. With
    crash=False it doubles as the success that resets the death count."""
    if crash:
        os._exit(3)
    return os.getpid()


_WARM_MARKS: list[str] = []


@expose(worker={"mode": "warm"})
def warm_mark(tag: str, delay: float = 0.0) -> list:
    """Append to a module global — a later call sees it, which proves both
    state persistence (same process) and FIFO order inside the pool."""
    if delay:
        time.sleep(delay)
    _WARM_MARKS.append(tag)
    return list(_WARM_MARKS)


@expose(worker={"mode": "warm", "pool": 2})
def warm2_sleep(seconds: float, pidfile: str | None = None) -> str:
    if pidfile:
        _write_pidfile(pidfile, os.getpid())
    time.sleep(seconds)
    return "slept"


@expose(worker={"mode": "warm"})
def warm_interrupt_immune(seconds: float, pidfile: str | None = None) -> str:
    """Ignores the interrupt signal entirely — the stuck path: the grace
    expires and the kill fallback runs."""
    import signal as _signal

    _signal.signal(_signal.SIGINT, _signal.SIG_IGN)
    if sys.platform == "win32":
        _signal.signal(_signal.SIGBREAK, _signal.SIG_IGN)
    if pidfile:
        _write_pidfile(pidfile, os.getpid())
    time.sleep(seconds)
    return "slept"


@expose(worker={"mode": "warm"})
def warm_immune_then_crash(die_after: float, pidfile: str | None = None) -> None:
    """SIGINT-immune member that dies on its own mid-grace — the cancel
    kill path then hits a zombie's group (EPERM on macOS), the exact
    chain behind the lost-terminal wedge."""
    import signal as _signal

    _signal.signal(_signal.SIGINT, _signal.SIG_IGN)
    if sys.platform == "win32":
        _signal.signal(_signal.SIGBREAK, _signal.SIG_IGN)
    if pidfile:
        _write_pidfile(pidfile, os.getpid())
    time.sleep(die_after)
    os._exit(3)


@expose(worker={"mode": "warm", "cancel_grace_ms": 150})
def warm_immune_fastgrace(seconds: float, pidfile: str | None = None) -> str:
    """Same ignoring worker with a 150 ms grace — proves the configured
    bound reaches the stuck path far faster than the 3 s default."""
    import signal as _signal

    _signal.signal(_signal.SIGINT, _signal.SIG_IGN)
    if sys.platform == "win32":
        _signal.signal(_signal.SIGBREAK, _signal.SIG_IGN)
    if pidfile:
        _write_pidfile(pidfile, os.getpid())
    time.sleep(seconds)
    return "slept"


@expose(worker={"mode": "warm"})
def warm_break_witness(witness: str, seconds: float, started: str | None = None) -> str:
    """Installs its own interrupt handler that writes `witness` before
    raising KeyboardInterrupt — a delivered-signal proof: the file can
    only exist if the interrupt actually reached this worker. `started`
    is a running-gate marker the test polls before cancelling."""
    import signal as _signal

    def _on_interrupt(_signum, _frame) -> None:
        _write_atomic(witness, "break")
        raise KeyboardInterrupt

    if sys.platform == "win32":
        _signal.signal(_signal.SIGBREAK, _on_interrupt)
    else:
        _signal.signal(_signal.SIGINT, _on_interrupt)
    if started:
        # Atomic: the test parses this as the member's pid — a bare
        # open/write would expose the create-then-write gap as "".
        _write_pidfile(started, os.getpid())
    time.sleep(seconds)
    return "slept"


@expose(worker={"mode": "warm"})
def warm_gated_start(gate: str, pidfile: str | None = None, seconds: float = 0) -> int:
    """Poll `gate` before doing the real work — the call sits inside the
    raise window doing nothing until the test releases it. Returns the
    serving pid so a reuse compare needs no files at all; the pidfile
    also lands in `finally` — an interrupt firing at the earliest legal
    point (fn entry, before any write) still records which member ran."""
    try:
        deadline = time.time() + 120
        while not os.path.exists(gate):
            assert time.time() < deadline, "gate never released"
            time.sleep(0.05)
        time.sleep(seconds)
        return os.getpid()
    finally:
        if pidfile:
            _write_pidfile(pidfile, os.getpid())


@expose(worker={"mode": "warm"})
def warm_crash_stderr(marker: str) -> None:
    """Write a marker to stderr then die hard — the member's bounded
    stderr tail must carry it into WORKER_DIED."""
    print(marker, file=sys.stderr, flush=True)
    os._exit(3)


@expose(worker={"mode": "warm"})
def warm_gated_result(marker: str, size: int) -> dict:
    """Write `marker` (carrying this worker's pid) then return a payload
    big enough that building and writing its frame takes measurable
    time — the interrupt-vs-completion race test lands signals inside
    exactly that window."""
    _write_pidfile(marker, os.getpid())
    return {"pid": os.getpid(), "items": ["x"] * size}


# idle_ttl_s fixtures (0008 §4): a 0.3 s idle lifetime — long enough that
# a call always fits inside it, short enough that "wait for the reap" is
# a fast poll instead of a stall.


@expose(worker={"mode": "warm", "idle_ttl_s": 0.3})
def warm_ttl_pid() -> int:
    """Identity witness for the idle reap: same pid = member survived."""
    return os.getpid()


@expose(worker={"mode": "warm", "idle_ttl_s": 0.3})
def warm_ttl_sleep(seconds: float) -> int:
    """A call longer than the TTL — the member must not be reaped while
    busy; returning the serving pid doubles as the reuse witness."""
    time.sleep(seconds)
    return os.getpid()


@expose(worker={"mode": "warm", "idle_ttl_s": 0.3})
def warm_ttl_maybe_crash(crash: bool = True) -> int:
    """Hard-die on demand inside a TTL pool — proves an idle reap burns
    no crash-loop token: two real deaths after a reap must NOT stop the
    pool (it would if the reap had counted)."""
    if crash:
        os._exit(3)
    return os.getpid()


@expose
def move(p: Point, dx: float = 0.0) -> Point:
    """Translate a point; dataclass in, dataclass out."""
    return Point(x=p.x + dx, y=p.y, label=p.label)


@expose
def pick(c: Color, fallback: str | None = None) -> str:
    return c.value if c is not None else (fallback or "none")


@expose
def roundtrip(data: bytes) -> bytes:
    return data[::-1]


@expose
def bigint_echo(value):
    """Unannotated passthrough: a $bigint param decodes to pylair.BigInt
    and re-encodes as the tag on the way out."""
    return value


@expose
def bigint_add(a: pylair.BigInt, b: pylair.BigInt) -> pylair.BigInt:
    """Exact big-int arithmetic over the tag — codegen maps the
    annotation to TS bigint. a + b is a plain int (int ops drop the
    subclass); the declared return type re-tags it."""
    return a + b


@expose
def bigint_list(xs: list[pylair.BigInt]) -> list[pylair.BigInt]:
    """Each element comes back a plain int (x + 1 drops the subclass);
    list[BigInt] tags them element-wise."""
    return [x + 1 for x in xs]


@expose
def bigint_maybe(n: int) -> pylair.BigInt | None:
    """Optional[BigInt]: a plain int tags, None stays null."""
    return n if n >= 0 else None


@expose
async def bigint_stream(
    n: int, base: pylair.BigInt
) -> AsyncGenerator[pylair.BigInt, None]:
    """AsyncGenerator[BigInt]: base + i is a plain int per chunk — the
    yield schema tags it (also beyond 2^63)."""
    for i in range(n):
        yield base + i


@expose
def bigint_weird() -> pylair.BigInt:
    """A non-int under a BigInt declaration keeps its own encoding —
    no silent str/float conversion."""
    return "notanint"  # type: ignore[return-value]


@expose
def unbounded_int() -> int:
    """A plain int past ±2^53 — int annotations never tag, so this still
    fails the call with the error naming pylair.BigInt."""
    return 1 << 60


@expose
async def numbers(n: int) -> AsyncGenerator[int, None]:
    for i in range(n):
        yield i


@expose
def nan_score() -> float:
    """Returns NaN — must fail this one call, never the runtime (§2)."""
    return float("nan")


# Latency bench (docs/performance.md): crates/.../tests/bench_latency.rs
# drives these through Handle::call on `python -m pylair testapp`; the
# same fixtures live in examples/reference-app/backend/app.py for the
# webview leg and in tests/bench_dispatch.py for the dispatch-only leg.
@dataclass
class BenchPoint:
    x: float
    y: float
    label: str


@dataclass
class BenchShape:
    name: str
    origin: BenchPoint
    points: list[BenchPoint]
    meta: dict[str, int]


@expose
def bench_noop() -> int:
    return 1


@expose
def bench_echo(s: str) -> str:
    return s


@expose
def bench_nested(shape: BenchShape) -> int:
    return len(shape.points) + shape.meta["n"]


@expose
def opaque_result() -> object:
    """A non-serializable result (stands in for numpy/tensor values)."""
    return object()


@expose
async def bad_stream() -> AsyncGenerator[int, None]:
    """A stream whose second chunk can't be serialized."""
    yield 1
    yield object()  # type: ignore[misc]


@expose
async def wedge_the_loop() -> None:
    # Starves the event loop in native code — the fault-injection case for
    # ping/pong liveness. Never returns on its own.
    time.sleep(3600)  # noqa: ASYNC251 - intentional event-loop starvation


@expose
async def block_loop(seconds: float) -> str:
    # Same starvation as wedge_the_loop but bounded and it returns: the
    # diagnostic-vs-kill case (a bounded stall must not be killed).
    time.sleep(seconds)  # noqa: ASYNC251 - intentional event-loop starvation
    return "unblocked"


def _nest(n: int):
    """n-deep nested dict: {"d": {"d": … {"d": 1}}}."""
    out = 1
    for _ in range(n):
        out = {"d": out}
    return out


@expose
def deep(n: int):
    # serde_json on the host refuses payloads nested deeper than 128 —
    # a legal Python result must fail THIS call, not the runtime.
    return _nest(n)


@expose
async def deep_stream(n: int):
    yield _nest(n)


@expose(isolated=True)
def isolated_deep(n: int):
    return _nest(n)


_spy_calls = 0


@expose
def spy(a: int) -> int:
    # Witness for input validation: on a rejected call this body must
    # never run — count invocations so tests can prove it.
    global _spy_calls
    _spy_calls += 1
    return a


@expose
def spy_count() -> int:
    return _spy_calls


@expose
def int_or_str(v: int | str):
    return v


@expose
def passthrough(x):
    # Unannotated parameters are not checked — any wire value passes.
    return type(x).__name__


@expose(isolated=True)
def isolated_spy(a: int) -> int:
    return a


@expose(isolated=True)
def isolated_pick(c: str | None = None) -> str:
    return c or "none"


@expose
def maybe(x: str = None) -> str:  # noqa: RUF013 - implicit-optional on purpose
    # A None *default* admits None even without an Optional annotation.
    return repr(x)


@expose(isolated=True)
def isolated_maybe(x: str = None) -> str:  # noqa: RUF013
    return repr(x)


# ---- app data dir (decision 0009, model manager PR 1) ----------------------
# The host hands the app's data dir to the runtime as PYLAIR_APP_DATA_DIR.
# Same env-witness shape as isolated_env_flag: one read in the runtime,
# one inside a warm worker — workers spawn from the runtime, so the var
# must propagate to them with no extra plumbing.


@expose
def app_data_dir_env() -> str | None:
    return os.environ.get("PYLAIR_APP_DATA_DIR")


@expose(worker={"mode": "warm"})
def warm_app_data_dir_env() -> str | None:
    return os.environ.get("PYLAIR_APP_DATA_DIR")


# ---- blob values (decision 0010) ---------------------------------------------
# Small payload fixtures for the wire/runtime tests: the runtime's
# response carries a $blob tag, the file lands under PYLAIR_BLOB_DIR, and
# the worker variants prove registrations ride home through the parent.


@expose
def make_blob() -> "pylair.Blob":
    return pylair.Blob(b"tiny-png-ish-bytes", mime="image/png")


@expose
def sized_blob(n: int) -> "pylair.Blob":
    """A Blob of exactly n bytes — the crate's limit tests drive the
    registry caps (per-blob, generation total, per-window share) with
    sizes they choose instead of make_blob's fixed payload."""
    return pylair.Blob(b"x" * n, mime="application/octet-stream")


@expose
def three_blobs() -> list:
    """One result carrying three $blob tags — three registers ahead of
    one terminal. The orphan-release test breaks the last register and
    asserts the first two never linger."""
    return [
        pylair.Blob(b"multi-1", mime="text/plain"),
        pylair.Blob(b"multi-2", mime="text/plain"),
        pylair.Blob(b"multi-3", mime="text/plain"),
    ]


@expose
async def stream_mixed_blobs() -> AsyncGenerator:
    """Chunk 1 carries one blob; chunk 2 carries three — the host's
    orphan-release must free the two that registered inside the
    refused chunk while the delivered chunk's handle stays live."""
    yield [pylair.Blob(b"s-first", mime="text/plain")]
    yield [
        pylair.Blob(b"s-a", mime="text/plain"),
        pylair.Blob(b"s-b", mime="text/plain"),
        pylair.Blob(b"s-c", mime="text/plain"),
    ]


@expose
async def stream_blob() -> AsyncGenerator:
    """One scalar chunk, then a Blob chunk — ordering must hold for
    stream.chunk frames exactly as for responses (§3)."""
    import pylair

    yield "lead"
    yield pylair.Blob(b"streamed-blob-bytes", mime="text/plain")


@expose
def make_blob_path(tmp_name: str) -> "pylair.Blob":
    """from_path — hardlink into the blob dir (source lives beside the
    dir in the test so the hardlink path provably applies)."""
    return pylair.Blob.from_path(tmp_name, mime="audio/wav")


@expose(isolated=True)
def isolated_blob() -> dict:
    """A Blob made in an isolated worker — the registration must ride
    back in the payload and the parent must bind it to this task."""
    import os

    return {
        "pid": os.getpid(),
        "dir": os.environ.get("PYLAIR_BLOB_DIR"),
        "blob": pylair.Blob(b"isolated-worker-bytes", mime="text/plain"),
    }


@expose(worker={"mode": "warm"})
def warm_blob() -> dict:
    import os

    return {
        "pid": os.getpid(),
        "dir": os.environ.get("PYLAIR_BLOB_DIR"),
        "blob": pylair.Blob(b"warm-worker-bytes", mime="text/plain"),
    }


@expose
def make_blob_copy(src: str) -> "pylair.Blob":
    """copy=True forces the plain-copy path even when a hardlink would
    work — the test asserts a second inode, not a shared one."""
    import pylair

    return pylair.Blob.from_path(src, mime="text/plain", copy=True)


# The SAME Blob object returned by any number of calls — a module-level
# cache. Every call must mint its own handle: fresh id, fresh file.


@expose
def shared_blob() -> pylair.Blob:
    if getattr(shared_blob, "_cached", None) is None:
        shared_blob._cached = pylair.Blob(b"shared-cached-payload", mime="text/plain")
    return shared_blob._cached


# ---- external binaries (decision 0014) fixtures -------------------------


def _write_tree_scripts(workdir: str) -> tuple[str, str]:
    """The two-level tree fixture as real script files - no nested quoting.
    Neither child nor grandchild creates a new session, so the grandchild
    shares the child's process group: exactly what the POSIX killpg must
    sweep, and what taskkill /T must walk on Windows."""
    gc_py = os.path.join(workdir, "tree_grandchild.py")
    with open(gc_py, "w") as f:
        f.write(
            "import os, sys, time\n"
            "open(sys.argv[1], 'w').write(str(os.getpid()))\n"
            "time.sleep(600)\n"
        )
    child_py = os.path.join(workdir, "tree_child.py")
    with open(child_py, "w") as f:
        f.write(
            "import os, subprocess, sys, time\n"
            "subprocess.Popen([sys.executable, sys.argv[2], sys.argv[3]])\n"
            "open(sys.argv[1], 'w').write(str(os.getpid()))\n"
            "time.sleep(600)\n"
        )
    return child_py, gc_py


@expose
async def proc_tree_sleep(
    child_pidfile: str, grandchild_pidfile: str, workdir: str
) -> None:
    # Spawns the two-level tree, then waits forever - only a cancel ends
    # this task, so the terminal ordering proves the kill happened first.
    child_py, gc_py = _write_tree_scripts(workdir)
    await pylair.proc.spawn(
        sys.executable, child_py, child_pidfile, gc_py, grandchild_pidfile
    )
    await asyncio.Event().wait()


def _write_orphan_tree_scripts(workdir: str) -> tuple[str, str]:
    """The orphaning three-level tree fixture as real script files, paths
    baked in (no argv threading). root sleeps forever; middle spawns the
    grandchild and EXITS, orphaning it - the exact shape taskkill /T
    cannot walk, because the grandchild's only parent link is dead.
    Pidfiles land at fixed names: ot-root.pid / ot-mid.pid / ot-gc.pid."""
    gc_py = os.path.join(workdir, "ot_gc.py")
    mid_py = os.path.join(workdir, "ot_mid.py")
    root_py = os.path.join(workdir, "ot_root.py")
    with open(gc_py, "w") as f:
        f.write(
            "import os, time\n"
            f"open({os.path.join(workdir, 'ot-gc.pid')!r}, 'w').write(str(os.getpid()))\n"
            "time.sleep(600)\n"
        )
    with open(mid_py, "w") as f:
        f.write(
            "import os, subprocess, sys\n"
            f"subprocess.Popen([sys.executable, {gc_py!r}])\n"
            f"open({os.path.join(workdir, 'ot-mid.pid')!r}, 'w').write(str(os.getpid()))\n"
            # No sleep: the middle exits here, orphaning the grandchild.
        )
    with open(root_py, "w") as f:
        f.write(
            "import os, subprocess, sys, time\n"
            f"p = subprocess.Popen([sys.executable, {mid_py!r}])\n"
            f"open({os.path.join(workdir, 'ot-root.pid')!r}, 'w').write(str(os.getpid()))\n"
            # Reap the middle: an unreaped POSIX zombie still answers
            # os.kill(pid, 0), so the death witness would read it alive
            # forever. Reaping changes nothing about the tree shape -
            # the grandchild's parent link is dead either way.
            "p.wait()\n"
            "time.sleep(600)\n"
        )
    return root_py, mid_py


@expose
async def proc_orphan_tree_sleep(workdir: str) -> None:
    # The sidecar orphan shape: root (the spawned child) stays alive, so
    # the cancel path has a live tree root to kill - but the grandchild's
    # parent link is dead, which is what taskkill /T cannot cross.
    root_py, _ = _write_orphan_tree_scripts(workdir)
    await pylair.proc.spawn(sys.executable, root_py)
    await asyncio.Event().wait()


@expose(isolated=True)
def orphan_tree_worker(workdir: str) -> str:
    """The worker orphan shape, as arbitrary user code: plain subprocess,
    no pylair.proc. The worker plays root - alive at cancel time - while
    the middle exits after spawning the grandchild."""
    import subprocess

    _, mid_py = _write_orphan_tree_scripts(workdir)
    p = subprocess.Popen([sys.executable, mid_py])
    # Reap the middle (see _write_orphan_tree_scripts): an unreaped POSIX
    # zombie reads as alive to os.kill(pid, 0) forever.
    p.wait()
    time.sleep(600)
    return "never"


@expose(worker={"mode": "warm"})
def orphan_tree_warm(workdir: str) -> str:
    """The same orphan shape through the warm-pool spawn path, which has
    distinct creation flags (CREATE_NEW_PROCESS_GROUP | CREATE_SUSPENDED)
    and its own attach integration in _spawn_warm - coverage the isolated
    worker test cannot give it."""
    import subprocess

    _, mid_py = _write_orphan_tree_scripts(workdir)
    p = subprocess.Popen([sys.executable, mid_py])
    p.wait()
    time.sleep(600)
    return "never"


def _write_sleeper(workdir: str) -> str:
    sleeper = os.path.join(workdir, "sleeper.py")
    with open(sleeper, "w") as f:
        f.write(
            "import os, sys, time\n"
            "open(sys.argv[1], 'w').write(str(os.getpid()))\n"
            "time.sleep(600)\n"
        )
    return sleeper


@expose
async def proc_spawn_then_finish(pidfile: str, workdir: str) -> str:
    # Normal completion: the child must NOT be killed when the task ends.
    proc = await pylair.proc.spawn(sys.executable, _write_sleeper(workdir), pidfile)
    return str(proc.pid)


@expose
async def proc_spawn_devnull_then_finish(pidfile: str, workdir: str) -> str:
    # Same shape as proc_spawn_then_finish but with stdout=DEVNULL: the
    # unread-PIPE warning must not fire for a child with no pipe to drain.
    proc = await pylair.proc.spawn(
        sys.executable,
        _write_sleeper(workdir),
        pidfile,
        stdout=pylair.proc.DEVNULL,
    )
    return str(proc.pid)


@expose
async def proc_cat_lines() -> list[str]:
    # Line iteration: the child prints three lines; the iterator must
    # yield them as text in order.
    proc = await pylair.proc.spawn(
        sys.executable, "-c", "print('one');print('two');print('three')"
    )
    lines = []
    assert proc.stdout is not None
    async for line in proc.stdout:
        lines.append(line.rstrip("\n").rstrip("\r"))
    await proc.wait()
    return lines


@expose
async def proc_binary_path(name: str) -> str:
    return str(pylair.binary(name))


@expose(worker={"mode": "process"})
def proc_binary_path_isolated(name: str) -> str:
    # Workers inherit the runtime env, so resolution is unchanged (0014 §3).
    return str(pylair.binary(name))


@expose(worker={"mode": "warm"})
def proc_binary_path_warm(name: str) -> str:
    return str(pylair.binary(name))
