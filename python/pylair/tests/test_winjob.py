"""pylair._winjob: job-object primitives, the spawn-attach contract,
degradation under fault injection, and handle hygiene (decision 0017).

Every test in this file is Windows-only, mirroring test_kill_worker.py's
pattern - there is no way to fake a kernel job object, and the fault
seams are inert off Windows by design: PYLAIR_WINJOB_FAULT and
PYLAIR_WINJOB_DISABLE only gate job-object behavior, which does not
exist on POSIX, so a degradation-log assertion could never fire there.
Ordinary POSIX process-group tree kills are already covered unskipped
by test_proc.py's cancel tests.
"""

from __future__ import annotations

import asyncio
import sys
import time
from pathlib import Path

import pytest

from conftest import Runtime, pid_alive
from pylair import _winjob

if sys.platform == "win32":
    from pylair._winjob import CREATE_SUSPENDED

win32_only = pytest.mark.skipif(
    sys.platform != "win32", reason="job objects are Windows-only"
)


def call(req_id, fn, task, input=None):
    return {
        "jsonrpc": "2.0",
        "id": req_id,
        "method": "call",
        "params": {"task": task, "fn": fn, "input": input or {}},
    }


def _wait_file(path: Path, timeout: float = 15.0) -> str:
    deadline = time.time() + timeout
    while time.time() < deadline:
        if path.exists() and path.read_text().strip():
            return path.read_text().strip()
        time.sleep(0.05)
    raise AssertionError(f"{path} never appeared")


def _wait_dead(pid: int, timeout: float = 8.0) -> None:
    deadline = time.time() + timeout
    while time.time() < deadline:
        if not pid_alive(pid):
            return
        time.sleep(0.1)
    raise AssertionError(f"pid {pid} still alive after {timeout}s")


# ---- primitives (Windows-only, real kernel objects) -------------------------


@win32_only
def test_attach_spawns_suspended_then_resumes(tmp_path):
    """The spawn contract: CREATE_SUSPENDED + attach_job yields a child
    that was born inside the job and actually runs afterwards."""
    out = tmp_path / "ran.txt"

    async def go():
        proc = await asyncio.create_subprocess_exec(
            sys.executable,
            "-c",
            f"import pathlib;pathlib.Path({str(out)!r}).write_text('alive')",
            creationflags=CREATE_SUSPENDED,
        )
        assert _winjob.attach_job(proc) is True
        job = proc._pylair_job
        assert _winjob.process_count(job) == 1
        rc = await asyncio.wait_for(proc.wait(), timeout=10)
        _winjob.close(job)
        return rc

    rc = asyncio.run(go())
    assert rc == 0, "the resumed child must run to completion"
    assert out.read_text() == "alive"


@win32_only
def test_terminate_kills_tree_regardless_of_parent_links(tmp_path):
    """The primitive behind the whole design: an orphan grandchild -
    its parent link dead - is still in the job and dies with it."""
    gc_pidfile = tmp_path / "gc.pid"
    middle = (
        "import subprocess,sys,os;"
        "gc=subprocess.Popen([sys.executable,'-c','import time;time.sleep(300)']);"
        f"open({str(gc_pidfile)!r},'w').write(str(gc.pid))"
        # exits immediately, orphaning the grandchild
    )
    root_src = f"import subprocess,sys,time;subprocess.Popen([sys.executable,'-c',{middle!r}]);time.sleep(300)"

    async def go():
        proc = await asyncio.create_subprocess_exec(
            sys.executable, "-c", root_src, creationflags=CREATE_SUSPENDED
        )
        assert _winjob.attach_job(proc) is True
        return proc

    proc = asyncio.run(go())
    job = proc._pylair_job
    gc_pid = int(_wait_file(gc_pidfile))
    try:
        asyncio.run(_winjob.terminate_and_close(job, grace_s=3.0))
        _wait_dead(gc_pid)
    finally:
        if pid_alive(gc_pid):
            import subprocess as sp

            sp.run(
                ["taskkill", "/PID", str(gc_pid), "/F"],
                capture_output=True,
                check=False,
            )


@win32_only
def test_empty_job_is_reaped_handle_closed(tmp_path):
    """Hygiene: a job whose tree emptied must be closed by the reaper -
    a long-running runtime must not accumulate kernel objects."""

    async def go():
        proc = await asyncio.create_subprocess_exec(
            sys.executable, "-c", "pass", creationflags=CREATE_SUSPENDED
        )
        _winjob.attach_job(proc)
        job = proc._pylair_job
        await proc.wait()
        assert job in _winjob._tracked, "live tree's job must be tracked"
        # The reaper scans once a second; within a few intervals the empty
        # job must be untracked and closed.
        deadline = time.time() + 5
        while job in _winjob._tracked and time.time() < deadline:
            await asyncio.sleep(0.1)
        assert job not in _winjob._tracked, "empty job never reaped"

    asyncio.run(go())


@win32_only
def test_live_tree_handle_stays_open():
    """The other half of hygiene: a job with a live tree must NOT be
    reaped - closing it would kill the tree (servers outlive tasks)."""

    async def go():
        proc = await asyncio.create_subprocess_exec(
            sys.executable,
            "-c",
            "import time;time.sleep(300)",
            creationflags=CREATE_SUSPENDED,
        )
        _winjob.attach_job(proc)
        job = proc._pylair_job
        # Two full reaper intervals with a live tree: still tracked.
        await asyncio.sleep(2.5)
        assert job in _winjob._tracked, "live tree's job must stay open"
        await _winjob.terminate_and_close(job, grace_s=3.0)
        assert job not in _winjob._tracked
        await proc.wait()

    asyncio.run(go())


@win32_only
def test_reaped_empty_job_detaches_owner_handle():
    """The reaper participates in the ownership protocol: when it closes
    an empty job, the owning process's `_pylair_job` must be cleared
    BEFORE the close - otherwise a cancel/teardown running after the
    reaper pass but before the process-exit callback reads the stale
    integer and closes it a second time, and the kernel recycles handle
    values. The window is real without any threads: the child is dead at
    OS level while asyncio has not yet run the exit callback."""

    async def go():
        proc = await asyncio.create_subprocess_exec(
            sys.executable, "-c", "pass", creationflags=CREATE_SUSPENDED
        )
        assert _winjob.attach_job(proc) is True
        job = proc._pylair_job
        # Busy-poll kernel-level drain without yielding: the loop cannot
        # run the process-exit callback while this continuation is busy,
        # so returncode stays None - exactly the interleaving the bug
        # needed. The poll must be the job count, not the child's death:
        # a venv python.exe is a launcher whose real interpreter child
        # exits moments apart, so pid death alone can catch the job
        # mid-drain (count 2 -> 1 -> 0 here).
        deadline = time.time() + 10
        while time.time() < deadline and _winjob.process_count(job) != 0:
            time.sleep(0.02)  # noqa: ASYNC251 - blocking the loop IS the mechanism under test
        assert _winjob.process_count(job) == 0, "the job must be empty at kernel level"
        assert proc.returncode is None, (
            "asyncio observed the exit - the test lost its window and proves nothing"
        )
        # One synchronous reaper pass, as the once-a-second task runs it.
        _winjob._reap_pass()
        assert job not in _winjob._tracked
        return proc

    proc = asyncio.run(go())
    assert proc._pylair_job is None, (
        "reaper closed the job but left the stale handle value"
    )
    assert _winjob.take_job(proc) is None, (
        "a racing kill path must fall back, never close a recycled handle value"
    )


@win32_only
def test_attach_failure_create_still_resumes(monkeypatch):
    """Degradation must never leave the inert suspended orphan the design
    doc warns about: even when job creation fails, the child is resumed
    and runs normally."""
    monkeypatch.setattr(_winjob, "_FAULT", "create")
    monkeypatch.setattr(_winjob, "_degrade_warned", False)

    async def go():
        proc = await asyncio.create_subprocess_exec(
            sys.executable, "-c", "pass", creationflags=CREATE_SUSPENDED
        )
        attached = _winjob.attach_job(proc)
        assert attached is False, "faulted create must degrade, not attach"
        assert not hasattr(proc, "_pylair_job") or proc._pylair_job is None
        return await asyncio.wait_for(proc.wait(), timeout=10)

    rc = asyncio.run(go())
    assert rc == 0, "degraded child must still run - never left suspended"


@win32_only
def test_attach_failure_assign_still_resumes(monkeypatch):
    monkeypatch.setattr(_winjob, "_FAULT", "assign")
    monkeypatch.setattr(_winjob, "_degrade_warned", False)

    async def go():
        proc = await asyncio.create_subprocess_exec(
            sys.executable, "-c", "pass", creationflags=CREATE_SUSPENDED
        )
        assert _winjob.attach_job(proc) is False
        return await asyncio.wait_for(proc.wait(), timeout=10)

    assert asyncio.run(go()) == 0


# ---- degradation through the wire (fault-injected fallback) -----------------
# Both tests here are Windows-only deliberately: the fault and disable
# seams gate job-object behavior, which does not exist on POSIX - the
# degradation log line can never be emitted there, and the disable
# hatch is a no-op, so an ungated test would either fail (the log
# assertion) or pass vacuously without exercising anything.


@win32_only
def test_faulted_jobs_cancel_still_kills_tree(tmp_path):
    """With job creation faulted out, the spawn must succeed anyway and
    the cancel must still kill through the taskkill fallback - a normal
    two-level tree, where the fallback is sound. The degradation is
    logged, exactly once per process."""
    env = {"PYLAIR_WINJOB_FAULT": "create"}
    with Runtime(env=env) as runtime:
        runtime.recv()
        child_pf = tmp_path / "child.pid"
        gc_pf = tmp_path / "grandchild.pid"
        runtime.send(
            call(
                1,
                "proc_tree_sleep",
                task=1,
                input={
                    "child_pidfile": str(child_pf),
                    "grandchild_pidfile": str(gc_pf),
                    "workdir": str(tmp_path),
                },
            )
        )
        child_pid = int(_wait_file(child_pf))
        gc_pid = int(_wait_file(gc_pf))
        runtime.send(
            {"jsonrpc": "2.0", "id": 2, "method": "cancel", "params": {"task": 1}}
        )
        terminal = runtime.recv_until(lambda m: m.get("id") == 1)
        assert "error" in terminal  # cancelled either way; the kill is the point
        _wait_dead(child_pid)
        _wait_dead(gc_pid)
        # The degradation is announced, once: silent fallback would hide
        # the reopened orphan gap from every diagnostic surface.
        deadline = time.time() + 5
        hits = []
        while time.time() < deadline:
            hits = [
                line
                for line in runtime.stderr_lines
                if "falling back to taskkill" in line
            ]
            if hits:
                break
            time.sleep(0.05)
        assert hits, "degradation was never logged"
        time.sleep(0.5)
        total = sum(
            1 for line in runtime.stderr_lines if "falling back to taskkill" in line
        )
        assert total == 1, f"degradation logged {total} times, want exactly 1"


@win32_only
def test_disabled_jobs_cancel_still_kills_tree(tmp_path):
    """The escape hatch: PYLAIR_WINJOB_DISABLE=1 means no CREATE_SUSPENDED,
    no jobs, the exact pre-0017 behavior - and ordinary tree kills still
    work through taskkill."""
    env = {"PYLAIR_WINJOB_DISABLE": "1"}
    with Runtime(env=env) as runtime:
        runtime.recv()
        child_pf = tmp_path / "child.pid"
        gc_pf = tmp_path / "grandchild.pid"
        runtime.send(
            call(
                1,
                "proc_tree_sleep",
                task=1,
                input={
                    "child_pidfile": str(child_pf),
                    "grandchild_pidfile": str(gc_pf),
                    "workdir": str(tmp_path),
                },
            )
        )
        child_pid = int(_wait_file(child_pf))
        gc_pid = int(_wait_file(gc_pf))
        try:
            runtime.send(
                {"jsonrpc": "2.0", "id": 2, "method": "cancel", "params": {"task": 1}}
            )
            terminal = runtime.recv_until(lambda m: m.get("id") == 1)
            assert "error" in terminal
            _wait_dead(child_pid)
            _wait_dead(gc_pid)
        finally:
            for pid in (child_pid, gc_pid):
                if pid_alive(pid):
                    import subprocess as sp

                    sp.run(
                        ["taskkill", "/PID", str(pid), "/T", "/F"],
                        capture_output=True,
                        check=False,
                    )


@win32_only
def test_nested_runtime_inside_outer_job_orphan_cancel(tmp_path):
    """The production topology: the runtime itself sits inside the
    supervisor's Job Object, so a sidecar's job is NESTED. Windows 8+
    supports nesting, but this test is what proves the real arrangement
    end to end - a nested-assignment failure would degrade to taskkill
    and the orphan would survive, turning this test red."""
    import ctypes
    import ctypes.wintypes as wt

    k32 = ctypes.windll.kernel32

    class JOBOBJECT_BASIC_LIMIT_INFORMATION(ctypes.Structure):
        _fields_ = [
            ("PerProcessUserTimeLimit", ctypes.c_int64),
            ("PerJobUserTimeLimit", ctypes.c_int64),
            ("LimitFlags", wt.DWORD),
            ("MinimumWorkingSetSize", ctypes.c_size_t),
            ("MaximumWorkingSetSize", ctypes.c_size_t),
            ("ActiveProcessLimit", wt.DWORD),
            ("Affinity", ctypes.c_size_t),
            ("PriorityClass", wt.DWORD),
            ("SchedulingClass", wt.DWORD),
        ]

    class IO_COUNTERS(ctypes.Structure):
        _fields_ = [(n, ctypes.c_uint64) for n in ("r", "w", "o", "rt", "wt", "ot")]

    class JOBOBJECT_EXTENDED_LIMIT_INFORMATION(ctypes.Structure):
        _fields_ = [
            ("BasicLimitInformation", JOBOBJECT_BASIC_LIMIT_INFORMATION),
            ("IoInfo", IO_COUNTERS),
            ("ProcessMemoryLimit", ctypes.c_size_t),
            ("JobMemoryLimit", ctypes.c_size_t),
            ("PeakProcessMemoryUsed", ctypes.c_size_t),
            ("PeakJobMemoryUsed", ctypes.c_size_t),
        ]

    with Runtime() as runtime:
        # Assign the runtime to an outer job AFTER spawn - the harness
        # does not need the race-free ordering (workers only spawn long
        # after hello). Do NOT set KILL_ON_JOB_CLOSE carelessly here:
        # closing this handle is exactly how cleanup kills the runtime.
        job = k32.CreateJobObjectW(None, None)
        assert job
        info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION()
        info.BasicLimitInformation.LimitFlags = 0x00002000  # KILL_ON_JOB_CLOSE
        assert k32.SetInformationJobObject(
            job, 9, ctypes.byref(info), ctypes.sizeof(info)
        )
        proc_handle = k32.OpenProcess(0x0100 | 0x0001, False, runtime.proc.pid)
        assert proc_handle
        assert k32.AssignProcessToJobObject(job, proc_handle), (
            f"nesting prerequisite failed: {ctypes.GetLastError()}"
        )
        k32.CloseHandle(proc_handle)
        gc_pid = -1
        try:
            runtime.recv()
            runtime.send(
                call(
                    1,
                    "proc_orphan_tree_sleep",
                    task=1,
                    input={"workdir": str(tmp_path)},
                )
            )
            int(_wait_file(tmp_path / "ot-root.pid"))
            mid_pid = int(_wait_file(tmp_path / "ot-mid.pid"))
            gc_pid = int(_wait_file(tmp_path / "ot-gc.pid"))
            _wait_dead(mid_pid)
            assert pid_alive(gc_pid)
            runtime.send(
                {"jsonrpc": "2.0", "id": 2, "method": "cancel", "params": {"task": 1}}
            )
            terminal = runtime.recv_until(lambda m: m.get("id") == 1)
            assert "error" in terminal
            _wait_dead(gc_pid)
        finally:
            # Closing the outer job kills the runtime and anything left in
            # it - the harness cleanup, and itself the containment proof.
            k32.CloseHandle(job)
            if gc_pid > 0 and pid_alive(gc_pid):
                import subprocess as sp

                sp.run(
                    ["taskkill", "/PID", str(gc_pid), "/F"],
                    capture_output=True,
                    check=False,
                )
