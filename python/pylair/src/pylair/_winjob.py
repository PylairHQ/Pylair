"""Windows Job Objects for per-spawn tree containment (decision 0017).

The cancellation contract ("cancel kills the tree - grandchildren
included - before TASK_CANCELLED is reported") cannot be kept with
`taskkill /T`: it walks LIVE parent links at the moment it runs, so a
grandchild whose own parent already exited is no longer linked into the
tree and survives. POSIX killpg does not have the gap - group membership
survives the leader's death. The Windows equivalent of a process group
is a Job Object: membership is recorded at birth, inherited by every
descendant, and does not depend on any parent link.

Design (mirrors the host's own containment of the runtime, protocol §6
and docs/design/windows-job-object-race.md):

- Every sidecar (`pylair.proc.spawn`) and every worker is created
  suspended (CREATE_SUSPENDED), assigned to a fresh unnamed job with
  JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, and only then resumed - the child
  executes no instruction outside the job, so every descendant it ever
  spawns is born inside.
- The job handle is stored on the asyncio Process object itself
  (`process._pylair_job`), so both kill paths - proc.kill_tree and
  _tasks._kill_proc - find it through the one object they already hold.
- Cancellation terminates the job (deterministic, covers orphans), waits
  for it to drain within the existing grace budget, then closes the
  handle. The close is itself a kill of anything left inside - the
  backstop for a tree that refuses to die.
- Handles are kernel objects, not decorations: a job whose tree emptied
  must be closed or a long-running runtime would accumulate them. A
  single lazily-started reaper task polls the tracked jobs once a second
  and closes the empty ones. A live tree's handle stays open for as
  long as anything inside it runs - including the documented case of a
  server tree deliberately outliving the task that started it.
- Everything degrades: job creation or assignment failure (an exotic
  sandbox, an enterprise job policy) resumes the child anyway and the
  kill paths fall back to the taskkill chain, exactly as before. The
  degradation is logged once per process.

Pure stdlib ctypes, Windows-only. The module is importable on POSIX
(everything no-ops or raises) because proc.py and _tasks.py import it
unconditionally.

Fault-injection seams, same convention as PYLAIR_KILLPG_FAULT:
- PYLAIR_WINJOB_DISABLE (any value): behave as if jobs did not exist -
  no CREATE_SUSPENDED, no assignment, taskkill fallback everywhere.
- PYLAIR_WINJOB_FAULT=create: CreateJobObject raises.
- PYLAIR_WINJOB_FAULT=assign: AssignProcessToJobObject raises.
"""

from __future__ import annotations

import asyncio
import ctypes
import os
import sys
import weakref

CREATE_SUSPENDED = 0x0000004

# Grace for the drain after TerminateJobObject: the kill paths bound the
# whole operation with the same budget taskkill had (KILL_GRACE_S /
# ISOLATED_GRACE_S), so the terminal-frame ordering contract is unchanged.
_DRAIN_POLL_S = 0.05
# How often the reaper scans tracked jobs for emptiness. Hygiene, not
# correctness: a late close kills nothing, an early one is impossible
# (non-empty jobs are never closed here).
_REAPER_INTERVAL_S = 1.0

if sys.platform == "win32":
    import ctypes.wintypes as wt

    _k32 = ctypes.windll.kernel32
    # ctypes defaults every restype to c_int, which truncates 64-bit
    # HANDLEs on x64 - the classic ctypes-on-Windows bug. Declare every
    # prototype used below explicitly.
    _k32.CreateJobObjectW.restype = wt.HANDLE
    _k32.CreateJobObjectW.argtypes = [wt.LPVOID, wt.LPCWSTR]
    _k32.SetInformationJobObject.restype = wt.BOOL
    _k32.SetInformationJobObject.argtypes = [
        wt.HANDLE,
        ctypes.c_int,
        wt.LPVOID,
        wt.DWORD,
    ]
    _k32.QueryInformationJobObject.restype = wt.BOOL
    _k32.QueryInformationJobObject.argtypes = [
        wt.HANDLE,
        ctypes.c_int,
        wt.LPVOID,
        wt.DWORD,
        wt.LPDWORD,
    ]
    _k32.AssignProcessToJobObject.restype = wt.BOOL
    _k32.AssignProcessToJobObject.argtypes = [wt.HANDLE, wt.HANDLE]
    _k32.TerminateJobObject.restype = wt.BOOL
    _k32.TerminateJobObject.argtypes = [wt.HANDLE, wt.UINT]
    _k32.OpenProcess.restype = wt.HANDLE
    _k32.OpenProcess.argtypes = [wt.DWORD, wt.BOOL, wt.DWORD]
    _k32.OpenThread.restype = wt.HANDLE
    _k32.OpenThread.argtypes = [wt.DWORD, wt.BOOL, wt.DWORD]
    _k32.ResumeThread.restype = wt.DWORD
    _k32.ResumeThread.argtypes = [wt.HANDLE]
    _k32.CreateToolhelp32Snapshot.restype = wt.HANDLE
    _k32.CreateToolhelp32Snapshot.argtypes = [wt.DWORD, wt.DWORD]
    _k32.Thread32First.restype = wt.BOOL
    _k32.Thread32First.argtypes = [wt.HANDLE, wt.LPVOID]
    _k32.Thread32Next.restype = wt.BOOL
    _k32.Thread32Next.argtypes = [wt.HANDLE, wt.LPVOID]
    _k32.CloseHandle.restype = wt.BOOL
    _k32.CloseHandle.argtypes = [wt.HANDLE]

    class _JOBOBJECT_BASIC_LIMIT_INFORMATION(ctypes.Structure):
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

    class _IO_COUNTERS(ctypes.Structure):
        _fields_ = [
            (name, ctypes.c_uint64)
            for name in (
                "ReadOperationCount",
                "WriteOperationCount",
                "OtherOperationCount",
                "ReadTransferCount",
                "WriteTransferCount",
                "OtherTransferCount",
            )
        ]

    class _JOBOBJECT_EXTENDED_LIMIT_INFORMATION(ctypes.Structure):
        _fields_ = [
            ("BasicLimitInformation", _JOBOBJECT_BASIC_LIMIT_INFORMATION),
            ("IoInfo", _IO_COUNTERS),
            ("ProcessMemoryLimit", ctypes.c_size_t),
            ("JobMemoryLimit", ctypes.c_size_t),
            ("PeakProcessMemoryUsed", ctypes.c_size_t),
            ("PeakJobMemoryUsed", ctypes.c_size_t),
        ]

    class _THREADENTRY32(ctypes.Structure):
        _fields_ = [
            ("dwSize", wt.DWORD),
            ("cntUsage", wt.DWORD),
            ("th32ThreadID", wt.DWORD),
            ("th32OwnerProcessID", wt.DWORD),
            ("tpBasePri", ctypes.c_long),
            ("tpDeltaPri", ctypes.c_long),
            ("dwFlags", wt.DWORD),
        ]

    class _JOBOBJECT_BASIC_PROCESS_ID_LIST(ctypes.Structure):
        # Native layout: two DWORDs (8 bytes, so the ULONG_PTR array needs
        # no padding) followed by the process ids. The list truncates to
        # the buffer - fine, only the count is ever read.
        _fields_ = [
            ("NumberOfAssignedProcesses", wt.DWORD),
            ("NumberOfProcessIdsInList", wt.DWORD),
            ("ProcessIdList", ctypes.c_size_t * 64),
        ]

    _JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE = 0x00002000
    _JobObjectExtendedLimitInformation = 9
    _JobObjectBasicProcessIdList = 3
    _PROCESS_SET_QUOTA = 0x0100
    _PROCESS_TERMINATE = 0x0001
    _THREAD_SUSPEND_RESUME = 0x0002
    _TH32CS_SNAPTHREAD = 0x00000004
    _INVALID_HANDLE_VALUE = wt.HANDLE(-1).value

_FAULT = os.environ.get("PYLAIR_WINJOB_FAULT", "") if sys.platform == "win32" else ""


def _log(msg: str) -> None:
    print(f"[pylair] {msg}", file=sys.stderr, flush=True)


def enabled() -> bool:
    """Job containment in use at all. The disable env is the escape hatch
    and the test seam that exercises the taskkill fallback end to end."""
    return sys.platform == "win32" and not os.environ.get("PYLAIR_WINJOB_DISABLE")


def create_job() -> int:
    """An unnamed, non-inheritable job whose processes die when the last
    handle closes. Unnamed + non-inheritable is load-bearing: the handle
    we hold is the ONLY handle anywhere, so a runtime crash closes it
    (kernel teardown) and the tree dies - containment on top of the
    cancel path, at zero cost."""
    if _FAULT == "create":
        raise OSError(5, "PYLAIR_WINJOB_FAULT=create")
    job = _k32.CreateJobObjectW(None, None)
    if not job:
        raise ctypes.WinError(ctypes.GetLastError())
    info = _JOBOBJECT_EXTENDED_LIMIT_INFORMATION()
    info.BasicLimitInformation.LimitFlags = _JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
    if not _k32.SetInformationJobObject(
        job,
        _JobObjectExtendedLimitInformation,
        ctypes.byref(info),
        ctypes.sizeof(info),
    ):
        err = ctypes.GetLastError()
        _k32.CloseHandle(job)
        raise ctypes.WinError(err)
    return int(job)


def assign(job: int, pid: int) -> None:
    """Put the process in the job. Nested jobs are Windows 8+ and the
    runtime itself already sits in the supervisor's job: assignment of a
    job-inheriting child to a fresh job nests it, verified on Windows 10+
    (decision 0017). The project floor (WebView2) is Windows 10."""
    if _FAULT == "assign":
        raise OSError(5, "PYLAIR_WINJOB_FAULT=assign")
    proc = _k32.OpenProcess(_PROCESS_SET_QUOTA | _PROCESS_TERMINATE, False, pid)
    if not proc:
        raise ctypes.WinError(ctypes.GetLastError())
    ok = _k32.AssignProcessToJobObject(job, proc)
    err = ctypes.GetLastError()
    _k32.CloseHandle(proc)
    if not ok:
        raise ctypes.WinError(err)


def resume_main_thread(pid: int) -> None:
    """Resume the single thread of a process created with CREATE_SUSPENDED.
    asyncio/subprocess close the primary thread handle at spawn, so the
    thread is found by walking a Toolhelp snapshot for the one owned by
    pid - exactly the host's resume_main_thread in
    crates/tauri-plugin-pylair/src/supervisor/platform_windows.rs. A
    process created suspended has exactly one thread; the first match is
    the right one."""
    snap = _k32.CreateToolhelp32Snapshot(_TH32CS_SNAPTHREAD, 0)
    if not snap or snap == _INVALID_HANDLE_VALUE:
        raise ctypes.WinError(ctypes.GetLastError())
    entry = _THREADENTRY32()
    entry.dwSize = ctypes.sizeof(_THREADENTRY32)
    tid = None
    more = _k32.Thread32First(snap, ctypes.byref(entry))
    while more:
        if entry.th32OwnerProcessID == pid:
            tid = entry.th32ThreadID
            break
        more = _k32.Thread32Next(snap, ctypes.byref(entry))
    _k32.CloseHandle(snap)
    if tid is None:
        raise OSError(f"no thread found for suspended process {pid}")
    thread = _k32.OpenThread(_THREAD_SUSPEND_RESUME, False, tid)
    if not thread:
        raise ctypes.WinError(ctypes.GetLastError())
    previous = _k32.ResumeThread(thread)
    err = ctypes.GetLastError()
    _k32.CloseHandle(thread)
    if previous == 0xFFFFFFFF:  # (DWORD)-1 is the failure return
        raise ctypes.WinError(err)


def terminate(job: int, exit_code: int = 1) -> None:
    """TerminateJobObject: every process in the job, at once, whether or
    not its parent links still exist - the operation taskkill /T only
    approximates."""
    if not _k32.TerminateJobObject(job, exit_code):
        raise ctypes.WinError(ctypes.GetLastError())


def close(job: int) -> None:
    untrack(job)
    _k32.CloseHandle(job)


def process_count(job: int) -> int:
    """Live processes in the job right now. The query truncates to the
    buffer, but truncation only understates a nonzero count - zero is
    always exactly zero, and emptiness is the only question asked."""
    info = _JOBOBJECT_BASIC_PROCESS_ID_LIST()
    out_len = wt.DWORD(0)
    if not _k32.QueryInformationJobObject(
        job,
        _JobObjectBasicProcessIdList,
        ctypes.byref(info),
        ctypes.sizeof(info),
        ctypes.byref(out_len),
    ):
        raise ctypes.WinError(ctypes.GetLastError())
    return int(info.NumberOfProcessIdsInList)


# ---- handle bookkeeping: the empty-job reaper ------------------------------

# Open job handles this process holds, mapped to a weak reference to the
# owning process object. A handle must stay open for as long as anything
# inside the job runs - closing it is a kill - and must close once the
# job drains or the handles accumulate forever. The kill paths close
# their own jobs; the reaper is for everyone else: the exited batch
# child, the server tree that outlived its task and later died on its
# own. The owner reference exists so a closing pass can participate in
# the exact-once ownership protocol take_job implements (see _reap_pass).
_tracked: dict[int, weakref.ref[asyncio.subprocess.Process]] = {}
_reaper_task: asyncio.Task | None = None


def track(job: int, process: asyncio.subprocess.Process) -> None:
    """Register a live job handle and lazily start the reaper. Tracking
    is idempotent; untracking a job the kill path already closed is a
    no-op by design."""
    global _reaper_task
    _tracked[job] = weakref.ref(process)
    if _reaper_task is None or _reaper_task.done():
        try:
            loop = asyncio.get_running_loop()
        except RuntimeError:
            return  # no loop: the handle closes at process exit instead
        _reaper_task = loop.create_task(_reap_loop())


def untrack(job: int) -> None:
    _tracked.pop(job, None)


def _reap_pass() -> None:
    """One scan over the tracked jobs, closing the empty ones. Deliberately
    synchronous end to end: a kill path untracks before it closes, so a
    reaper pass that never awaits can never close a handle a kill path
    already closed (handle values are recycled by the kernel - a double
    close is a close of the WRONG object). Keep awaits out of the body.

    The close participates in the exact-once ownership protocol: the
    owner's `_pylair_job` is detached BEFORE CloseHandle, so a kill path
    that runs after this pass - its process dead at OS level but the
    exit callback not yet observed, so the returncode check lets it
    through - reads None from take_job and takes the harmless fallback
    instead of closing a recycled handle value. An owner already
    garbage-collected cannot reach the attribute, so closing without
    detaching is safe."""
    for job, owner_ref in list(_tracked.items()):
        try:
            empty = process_count(job) == 0
        except OSError:
            empty = True  # an answerable handle is the only kind worth keeping
        if empty:
            owner = owner_ref()
            if owner is not None and getattr(owner, "_pylair_job", None) == job:
                owner._pylair_job = None  # type: ignore[attr-defined]
            del _tracked[job]
            _k32.CloseHandle(job)


async def _reap_loop() -> None:
    while True:
        await asyncio.sleep(_REAPER_INTERVAL_S)
        _reap_pass()


# ---- the spawn-time integration --------------------------------------------

_degrade_warned = False


def attach_job(process: asyncio.subprocess.Process) -> bool:
    """Create a job, assign the freshly-spawned SUSPENDED process, resume
    it. True = contained (the handle is on `process._pylair_job` and
    tracked); False = degraded to the taskkill fallback.

    The resume runs on EVERY path - a suspended child never resumed is
    an inert orphan that cannot even see stdin EOF (the host's design
    doc names this the one trade-off of the suspended-spawn pattern). A
    resume failure kills the child and raises: the spawn is a failure,
    not a silently broken process."""
    global _degrade_warned
    pid = process.pid
    job: int | None = None
    degrade_err = None
    try:
        job = create_job()
        assign(job, pid)
    except OSError as e:
        degrade_err = e
    try:
        resume_main_thread(pid)
    except OSError as e:
        try:
            process.kill()
        except (ProcessLookupError, PermissionError):
            pass
        if job is not None:
            untrack(job)
            _k32.CloseHandle(job)
        raise OSError(f"could not resume suspended child pid {pid}: {e}") from e
    if degrade_err is not None:
        if job is not None:
            untrack(job)
            _k32.CloseHandle(job)
        if not _degrade_warned:
            _degrade_warned = True
            _log(
                "job object unavailable; falling back to taskkill tree kills "
                f"({degrade_err}); cancelled orphan grandchildren may survive "
                "on Windows - set PYLAIR_WINJOB_DISABLE=1 to silence this"
            )
        return False
    assert job is not None
    process._pylair_job = job  # type: ignore[attr-defined]
    track(job, process)
    return True


def take_job(process: asyncio.subprocess.Process) -> int | None:
    """Detach the job handle from the process, returning it. The first
    killer wins: a later caller (a racing cancel, a pool teardown) gets
    None and takes the fallback path. There is no interleaving between
    the read and the clear - asyncio is single-threaded and neither op
    awaits - so the job is terminated and closed at most once, and a
    recycled handle value is never closed by mistake."""
    job = getattr(process, "_pylair_job", None)
    if job is not None:
        process._pylair_job = None  # type: ignore[attr-defined]
    return job


async def terminate_and_close(job: int, grace_s: float) -> None:
    """The cancellation operation: terminate everything in the job, wait
    (bounded) for the drain, close the handle. Deterministic death
    BEFORE the terminal frame is the contract, so the drain is polled
    rather than assumed; the close is itself a kill of anything still
    inside, so a tree that somehow survives termination dies at the
    deadline instead of leaking. Ownership is taken up front: the reaper
    must never close a handle this drain is still polling."""
    untrack(job)
    try:
        terminate(job)
    except OSError:
        pass  # already closed or invalid: the drain/close below is still correct
    loop = asyncio.get_running_loop()
    deadline = loop.time() + grace_s
    while True:
        try:
            remaining = process_count(job)
        except OSError:
            remaining = 0
        if remaining == 0:
            break
        if loop.time() >= deadline:
            _log(f"job did not drain within {grace_s}s - closing handle kills the rest")
            break
        await asyncio.sleep(_DRAIN_POLL_S)
    _k32.CloseHandle(job)  # already untracked; KILL_ON_JOB_CLOSE is the backstop
