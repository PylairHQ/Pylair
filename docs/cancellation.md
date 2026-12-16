# Cancellation semantics

Cancellation is the hardest correctness problem in Pylair (docs/maintainers/PROJECT_BRIEF.md
section 4), so it is specified before it is built. This document is the
contract: `docs/protocol-v1.md` says *how* cancel travels on the wire;
this says *what it guarantees*. Implemented in M3; tests in M3 must prove
each guarantee below, per mode.

## The question

When the front end drops a call (AbortSignal, navigation, user cancel),
what exactly happens to the Python work? The answer differs by execution
mode — Python has no safe way to kill a thread — so the mode is chosen
at `@expose` time, not at cancel time.

## Execution modes

| mode | declared as | runs in | cancel mechanism |
|---|---|---|---|
| async task | `@expose` + `async def` | runtime event loop | `asyncio.Task.cancel()` |
| async generator | `@expose` + `async def` + `yield` | runtime event loop | cancel + generator `aclose()` |
| isolated sync | `@expose(isolated=True)` `def` | worker subprocess | `terminate()` → `kill()` |
| inline sync | `@expose` `def` | runtime worker thread | **cannot interrupt** — see below |

### Async tasks and generators

- Cancel sends `Task.cancel()` at the next `await` point. The coroutine
  unwinds normally: `try/finally` and `async with` blocks run, resources
  are released.
- **Guarantee:** if the Python code is well-behaved async code, cancel is
  clean and complete. `CancelledError` propagating out of the function
  maps to wire error `TASK_CANCELLED`.
- **Limit:** a coroutine blocked in *native* code (a sync C call inside a
  library — e.g., a torch op not awaited) cannot be preempted; cancel
  takes effect when control returns to the event loop. Docs must say:
  for CPU-heavy or native-blocking work, use `isolated=True`.
- Generators: cancel closes the stream; the TS `AsyncIterable` ends. If
  the generator is mid-`yield` the runtime discards the pending chunk.
  Partial results are *delivered* (already-sent chunks stand), never
  rolled back.

### Isolated sync functions (`isolated=True`)

- Each call runs in a dedicated worker subprocess (spawned per call),
  or — with `worker=warm()` — on a long-lived pool member
  that serves one call at a time (see the warm-worker note below).
- Cancel → `terminate()` (SIGTERM/SIGKILL-equivalent), 3s grace →
  `kill()`. On Windows the worker is born inside its own Job Object
  (decision 0017) and the cancel terminates the job: every descendant
  dies however its parent links rearranged — including orphan
  grandchildren, the shape `taskkill /T` could not reach. Wire result:
  `TASK_CANCELLED` (or `WORKER_DIED` if the worker
  already died on its own). A queued warm call cancelled before it
  reached a member is dropped instead — nothing was ever running to
  terminate, so the ack is plain `cancelled: true`.
- **Guarantee:** the worker *will* die — the supervisor owns its process
  handle and kills the whole process group (POSIX) / job object
  (Windows), so children the function spawned die too (no leaked
  grandchildren — M3 test asserts this).
- **Partial results:** discarded. An isolated call returns a value only
  on normal completion; cancelled calls deliver nothing.
- **Cleanup:** `finally` blocks in the worker run during the SIGTERM
  grace only. After `kill()` nothing in the worker runs again — files
  it wrote stay written (documented; cleanup is the app's business).

> **Cost warning — read before using `isolated=True`.**
> A per-call worker re-imports its modules and rebuilds its world *on
> every call*. With torch-class imports that is seconds per call, and
> for anything holding a loaded model it makes `isolated=True`
> effectively unusable. The fix is a **warm worker** (decision 0008):
> `@expose(worker=warm(pool=N))` runs calls on a
> persistent, lazily-spawned per-function pool that keeps its
> imports/model resident — `pool` sizes the pool (default 1), `N >= 1`.
> A warm call cancelled while running is interrupted first on POSIX
> (decision 0008 §2): the worker gets SIGINT on its own process group,
> which raises `KeyboardInterrupt` only while the user function runs —
> outside that window the signal is recorded and ignored, and a
> response already writing always completes. The worker announces the
> window with a `{"started": true}` frame sent just before invoking the
> function, and the runtime interrupts only after it arrives — waiting
> inside the same grace budget if it has not (a signal sent earlier
> would be ignored and the call would run on). If the call answers
> within `cancel_grace_ms` (default 3000, kept inside the host's 5 s
> `cancel_timeout`) the member *survives*: plain `cancelled: true`
> ack and the same worker serves the next call. Silence past the
> grace means the call is stuck (native-blocked or signal-ignoring):
> the existing kill path runs (`terminated` ack) and the pool
> respawns lazily. **Windows is kill-only** — `CTRL_BREAK_EVENT`
> requires a shared console that embedded workers do not have
> (`GenerateConsoleCtrlEvent` reports success but delivers nothing),
> so a running warm cancel terminates the member exactly like process
> mode.
> A call cancelled while queued is dropped and never runs (plain
> `cancelled: true` either way). `pool` members count as live
> workers against `max_isolated_workers` for their whole lifetime.
>
> **A member is one process serving many calls — its state persists.**
> Module globals, a loaded model, an opened file: whatever a call
> leaves behind is still there for the next call — that is the point
> (load once, call often). Two consequences worth spelling out. State
> is per member, not per pool: with `pool` > 1, module-level counters
> or caches are not shared, so a call must not rely on which member
> answers. And anything a call leaves *running* — a thread it spawned,
> a signal handler it installed, a mutated global — survives the call
> end, including a call ended by an interrupt: `KeyboardInterrupt`
> unwinds the function frame, but the member process and its other
> threads live on. A member that should not carry leftovers must clean
> up in `finally`; a member that wedges or leaks is ended by the same
> crash-loop supervision as process mode (0008 §4).
>
> `prewarm: True` spawns the first member at startup and reports the
> `worker:<fn>` readiness component (`health().app`) — ready once the
> member completed its import+resolve handshake, failed with detail on
> spawn/import failure or a crash-loop stop. Any call can then gate on
> it: `@expose(requires=("worker:embed",))` on a function that needs
> `embed`'s warm pool loaded before it runs. The component exists only
> for `prewarm: True` functions — gating on `worker:<fn>` for a
> function that is not prewarmed (or does not exist) fails at the
> end-of-startup sweep with a detail that names the fix.
> `idle_ttl_s` (default `None`) bounds how long a member may sit
> **idle**: a member unused that long is reaped through the same kill
> path as shutdown — not a crash, so it never counts toward the
> crash-loop limit and emits nothing. The pool may shrink to zero
> members; the next call respawns lazily exactly like a first call.
> The clock is per member: it starts when the member is released after
> a call (or when a prewarmed member finishes its ready handshake) and
> is cancelled when it is leased, so a member busy on a call is never
> reaped however long the call runs. `prewarm: True` is allowed with a
> ttl — the member prewarms once at startup and is NOT re-prewarmed
> after a reap; `worker:<fn>` stays `ready` throughout (the app is
> still ready — the next call just pays a cold start).
> On the wire, `exposes[].kind` reports `"isolated"` either way;
> worker config rides inside `signature.meta`.

### Inline sync functions (non-isolated)

- **Cannot be safely cancelled.** Python cannot preempt a running
  sync function in a thread, full stop.
- The cancel request is *recorded*: the function keeps running, its
  result is computed and **discarded**, and the caller still observes
  `TASK_CANCELLED` immediately — the UI is never held hostage.
- Docs/API guidance: mark anything that can run longer than ~1s or touch
  native code `isolated=True`. `pylair doctor` warns on exposed sync
  functions without the flag (M4).

## Cross-cutting cases

- **Cancel during restart:** task dies with the process →
  `RUNTIME_CRASHED`, not `TASK_CANCELLED` (distinct errors matter —
  one is a user action, one is a failure).
- **Cancel outcomes are distinct, never ambiguous.** `cancel()` resolves
  to `cancelled` (the runtime confirmed it stopped), `terminated`
  (isolated worker killed and reaped), `requested_may_continue` (inline
  sync — the work cannot be interrupted; see the warning above),
  `termination_uncertain` (termination requested but unconfirmed — it
  may still be running), `completed` (it had already finished),
  `not_found` (no such task in this runtime generation — a stale id can
  never control a new task), `rejected` (this webview does not own the
  task), or `delivery_failed` (the control frame could not be queued).
- **Cancel that outruns its call:** the control lane can overtake the
  data lane, so the runtime may see `cancel` before `call`. It records
  the id and acknowledges `{cancelled: true, status: "pending"}` —
  applied at registration, terminal `TASK_CANCELLED` still delivered —
  so the host reports `cancelled`, never `completed`. Only a task that
  truly finished (or an id the bounded pending set refused) answers
  `cancelled: false` → `completed`.
- **Cancel an unknown/finished task:** `not_found` / `completed` —
  distinct outcomes, never an error for the caller. A stream the host
  abandoned (consumer stalled, vanished, or over a byte cap) counts as
  finished: a later cancel reports `completed`.
- **Ownership is enforced, not advisory.** Only the webview that started
  a task can cancel it or grant it stream credit — the supervisor
  rejects other webviews, and the owner is always Tauri's window label,
  never a JS-passed argument. A destroyed window's tasks are cancelled.
- **Cancel ack timeout:** if the runtime doesn't confirm within 5s
  (`cancel_timeout`), `cancel()` rejects with `RUNTIME_WEDGED`; a
  blocked runtime cannot be relied on to answer.
- **A blocked event loop is warned about, not killed, by default.**
  `loop_stale_ms` in each pong reports how long the runtime's asyncio
  loop has made no progress. Blocking work inside an `async def` stalls
  *every* call — the fix is a plain `def` (runs in a worker thread),
  `await asyncio.to_thread(...)`, or `worker=isolated()`/`warm()` for
  heavy CPU or model work. The host logs one warning per stall episode
  past `loop_stall_warn` (default 5s) and a matching "recovered" line
  when the loop frees — suppressed while `health().app` reports a
  component still `loading`, since `on_startup` blocking is legitimate
  (a stall that began then and outlasts the load warns and says so).
  `loop_stall_kill` stays **off by default**: legitimate blocking — a
  multi-GB model load — can stall the loop for minutes, so killing on
  a stall turns a healthy-but-slow app into a restart loop, and a
  restart mid-update would look like a bad update to the auto-update
  watchdog and get a good update rolled back. Opt in only when a
  blocked loop is truly unrecoverable for your app.
- **Cancel is one-way and idempotent:** re-cancel on a live task is a
  no-op (`cancelled` again); on a finished task it reports `completed`.
  There is no un-cancel.
- **In-flight during shutdown:** graceful shutdown drains up to
  `grace_ms`; tasks past the deadline get `TASK_CANCELLED` (async) or
  process-group kill (isolated workers are children of the runtime —
  killing the runtime must not orphan them; supervisor tracks and
  reaps). A cancelled inline-sync call's executor thread can outlive
  the drain — it cannot be interrupted — so the exit path joins the
  executor only within the shared deadline and exits the process
  rather than hang teardown on it (protocol §7, #142).

## Leak guarantees (what the M3 tests assert)

- No child processes outlive the host or a cancelled isolated call.
  Mechanisms (protocol §6): children exit on stdin/control-channel EOF;
  Windows uses Job Objects (`KILL_ON_JOB_CLOSE`) at two levels — the
  supervisor's around the runtime and a per-spawn one around each worker
  and sidecar (decision 0017), so a cancel terminates exactly that tree
  including orphan grandchildren — POSIX uses process
  groups (+`PR_SET_PDEATHSIG` on Linux).
- No `asyncio.Task` objects leak after cancel (runtime-side assertion
  via task accounting).
- The host's stderr drain is unconditional — a full stderr pipe must
  never be what makes a task hang.
- Every cancelled stream produces exactly one terminal message — the
  `call` response carrying `TASK_CANCELLED` (or a normal
  `{done: true}` if the generator finished first; the race is resolved
  task-side and both orders are legal).
- Fault-injection tests must include: **a stray fd-1 write** (library
  `print` / native `fwrite` must not corrupt the frame channel nor kill
  the runtime) and **a wedged runtime** (event loop starved in native
  code — ping/pong misses → `unresponsive` → restart).

## Wire summary

- `cancel {task}` → `{cancelled: bool, reason?}` or `TASK_NOT_FOUND`.
- A `call` always produces exactly one response; for streaming calls
  that response is the terminal message (protocol §3.1).
- Task end states observable by caller: `result`/`{done: true}`,
  `INTERNAL`, `TASK_CANCELLED`, `RUNTIME_CRASHED`, `RUNTIME_WEDGED`,
  `WORKER_DIED`, `PROTOCOL_VIOLATION`. Exactly one, always.
