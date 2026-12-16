# 0017: Windows sidecar and worker tree-kill via per-spawn Job Objects

Status: accepted, implemented

## Question

The cancellation contract (0014 §4, docs/cancellation.md) is: when the
owning task is cancelled, every child it spawned is tree-killed —
grandchildren included — before `TASK_CANCELLED` is reported. On POSIX
the mechanism is a process-group kill, which has no dead-link gap:
a grandchild stays in the victim's process group however its parent
died. On Windows the mechanism was `taskkill /T /F`, which walks **live**
parent links at the moment it runs. A grandchild whose own parent
already exited is no longer linked into the tree and survives the
cancel — a leaked process that burns CPU for the rest of the session,
exactly the failure mode the ownership rule exists to prevent. The gap
was documented in docs/binaries.md and README's known limitations, and
tracked in docs/ideas.md.

The gap is not exotic. Any wrapper-shaped sidecar hits it: a `.cmd`
launcher that starts the real binary and exits, a shell chain, a
supervisor-style binary that re-parents its worker. It applied to both
kill paths that used `taskkill /T`: `pylair.proc` sidecar cancellation
and the isolated/warm worker kill path (a worker runs arbitrary user
code, which can spawn arbitrary trees outside any registry).

How should Windows tree kills be mechanised so the contract holds
structurally rather than approximately?

## Decision

**Every sidecar and every worker is created suspended, assigned to its
own Job Object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`, and only then
resumed.** Job membership is recorded at birth, inherited by every
descendant automatically, and never depends on a parent link — so the
orphan shape that escaped `taskkill /T` is inside the job by
construction. Cancellation terminates the job (`TerminateJobObject`),
waits (bounded by the existing grace budget) for the job to drain, and
closes the handle; the close is itself a kill of anything left inside,
the backstop for a tree that refuses to die. The wire contract does not
change: the terminal frame is still sent only after the kill completes.

The implementation is a private module, `pylair/_winjob.py`, pure stdlib
ctypes, no new dependency. Three spawn sites use it: `pylair.proc.spawn`
(sidecars), `_run_isolated` and `_spawn_warm` (workers). Both kill paths
(`proc.kill_tree`, `_tasks._kill_proc`) prefer the job and fall back to
the pre-existing `taskkill` chain when there is no job — a degraded
spawn, or `PYLAIR_WINJOB_DISABLE=1` as an escape hatch.

The pieces and why:

- **Suspended spawn + assign + resume** is the only race-free ordering:
  the child executes no instruction outside the job, so nothing it
  spawns can start outside it either. This is exactly the ordering the
  host already uses for the runtime itself
  (docs/design/windows-job-object-race.md); this decision extends the
  same discipline one level down. `creationflags` flows through
  `asyncio.create_subprocess_exec` unmodified (verified against the
  CPython 3.12 proactor chain), and the resume uses the same
  Toolhelp-snapshot walk as the host's `resume_main_thread` — the
  primary thread handle is not available from either std or asyncio, so
  the one thread owned by the pid is found and resumed. A process
  created suspended has exactly one thread.
- **The resume runs on every path.** A suspended child that is never
  resumed is an inert orphan that cannot even see stdin EOF. On any
  job-setup failure the child is resumed first and the kill paths
  degrade to `taskkill`; a resume failure kills the child and fails the
  spawn. There is no path that leaves a suspended process behind.
- **Nested jobs are the production topology.** The runtime already sits
  inside the supervisor's job, and sidecars/workers are born inside it
  by inheritance. Assigning such a child to a fresh job nests it —
  supported since Windows 8, and the project floor is Windows 10
  (WebView2). Verified empirically on Windows 11: inheritance-born
  children accept nested assignment, closing the inner job kills only
  the inner tree, closing the outer still kills everything.
- **The job handle's lifetime is the tree's lifetime, not the root's.**
  `KILL_ON_JOB_CLOSE` cuts both ways: closing the last handle kills
  whatever is inside. The documented server pattern — a tree
  deliberately outliving its task — must survive, so the handle closes
  only when the job is *empty* or when cancellation terminates it
  deliberately. A single lazily-started reaper task polls the tracked
  jobs once a second and closes drained ones; a long-running runtime
  does not accumulate kernel objects. Runtime exit closes everything —
  the same containment the supervisor's outer job already guaranteed,
  now doubled.
- **Handle ownership is taken, not shared — by everyone.** A job is
  terminated and closed at most once: the kill paths detach the handle
  from the process object (`take_job`) before terminating, so a racing
  cancel or pool teardown falls to the `taskkill` fallback instead of
  double-closing a handle whose value the kernel may already have
  recycled. The reaper participates in the same protocol: it tracks a
  weak reference to each job's owning process and clears the owner's
  attribute before closing, because the drain window is real — a
  process can be dead at OS level (job empty at once: membership ends
  at termination, not object destruction) while asyncio has not yet
  run the exit callback, so a kill path that passes the returncode
  check in that window must find nothing to take.

## Evidence

- Reproduced the documented bug on Windows 11 before the change:
  root → middle → grandchild with the middle dead, `taskkill /T /F` on
  root — the grandchild survives. With race-free job assignment and
  `TerminateJobObject`, the same tree dies whole.
- `pytest tests/test_proc.py::test_cancel_kills_orphaned_grandchild`
  and `tests/test_protocol.py::test_cancel_isolated_kills_orphaned_grandchild`
  are the red-first regression proof: both fail against the unfixed
  runtime on Windows (orphan survives the cancel) and pass after.
  POSIX passes both before and after — `killpg` never had the gap.
- `tests/test_winjob.py` covers the primitives (suspended spawn is
  truly inert until resumed), the degradation contract (fault-injected
  create/assign failure still resumes the child and still kills through
  the fallback, logged exactly once), handle hygiene (empty jobs are
  reaped, live trees are never reaped), and the nested production
  topology end to end (the test runtime sits inside an outer job, as
  the supervisor would place it).
- The reference app carries an `orphan_tree`/`orphan_tree_state`
  fixture and the installed-webview self-test a `cancel-orphan-tree`
  check, so the Windows acceptance legs prove the guarantee in
  installed clean-machine apps, capability-gated to a skip on older
  backends like every other fixture.

## Consequences

- The documented Windows limitation is removed: cancellation tree kills
  cover orphan grandchildren. README's known limitations, docs/binaries.md,
  docs/cancellation.md and protocol-v1.md §6 change in the same commits.
- The semantics of Windows cancellation do not otherwise change: there
  was never a graceful phase on Windows (`taskkill /F` is forceful), so
  `TerminateJobObject` is not a behaviour regression.
- Runtime exit now reaps sidecar trees even outside the supervisor's
  job (dev/test embeddings, a failed outer assignment). That is the
  already-documented containment intent (0014 §4), now independent of
  the outer job.
- Per-spawn cost is one job creation, one assignment and one Toolhelp
  scan — microseconds against a tens-of-milliseconds process creation.
- `CREATE_SUSPENDED` + resume is a pattern some EDR heuristics watch
  (process-hollowing shape). The host already ships the same pattern
  for the runtime spawn; this extends it, it does not introduce it.
  Degradation is automatic and logged once per process if job creation
  or assignment ever fails in some exotic sandbox.
- A residual remains, unchanged and out of scope: a sidecar tree whose
  **root** exits before the cancel is invisible to the per-task registry
  on every platform (the registry discards exited children), so its
  survivors leak regardless of this mechanism. POSIX cannot safely
  close that one (a dead leader's process-group id can be recycled);
  Windows could (job membership survives the root's death). Tracked in
  docs/ideas.md.
- The wrap-mode launcher still uses `taskkill /T` for the server tree
  on its restart/EOF path. Same mechanism, smaller exposure (the outer
  containment reaps at app exit regardless); a fast-follow applies
  `_winjob` there too.
- Acceptance wiring beyond the reference app is release-train work: the
  reference legs in ci.yml already prove the check on installed Windows
  apps (fixture and runtime both resolve in-repo there, so no version
  skew is possible), while the scaffolded-app legs of
  acceptance-registry.yml resolve the *published* pylair — appending
  the fixture there needs the usual version gate (`>=` the first rc
  carrying job objects), which cannot be written until that version is
  assigned. A failing verdict already fails every leg by exit code;
  the skip path exists only for backends that genuinely predate the
  fixture.
- `CREATE_BREAKAWAY_FROM_JOB` is not permitted by these jobs, so a
  descendant cannot opt out — same posture as the supervisor's job.

## Alternatives considered

- **Keep `taskkill /T` and document the gap** — the status quo. The gap
  is hit by ordinary wrapper-shaped sidecars, not just adversarial
  trees, and the ownership rule is a headline guarantee of the
  framework. Rejected.
- **Assign after a normal (non-suspended) spawn.** One line simpler,
  but a wrapper binary can spawn a descendant in the microseconds
  before assignment — the same race the host's design doc measured and
  rejected for the runtime. Rejected: the fix must be structural.
- **`PROC_THREAD_ATTRIBUTE_JOB_LIST` at CreateProcess** — truly atomic,
  no suspend/resume at all. Not reachable through `asyncio` or
  `subprocess`: it means hand-rolling `CreateProcessW` with
  `STARTUPINFOEXW`, handle-inheritance lists and pipe setup in ctypes,
  and re-integrating the result with the proactor — hundreds of lines
  in the most delicate path. The same option was rejected host-side for
  the same reason (docs/design/windows-job-object-race.md §3b).
- **One job per task instead of per spawn.** Equivalent for
  cancellation, but it couples the handle lifetime of unrelated
  sidecars and complicates the server-outlives-the-call case. Per-spawn
  keeps each tree's lifetime independent.
