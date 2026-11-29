# 0015: Release diagnostics and support bundles

Status: accepted

## Question

A released Pylair app is close to opaque when it fails on an end user's
machine. `eprintln!` and panic output have no console in a GUI-subsystem
build. `health()` is queryable only while the app is alive,
`pylair://stderr` is an in-memory event stream, and the inspector is
compiled out of release builds. `runtime-status.json` is dev-only by
explicit environment handoff. The updater is the exception: the hidden
`--pylair-upwatch` mode keeps a bounded `upwatch.log` beside its marker
files, which is why update acceptance can explain rollback decisions.

This decision designs the release-appropriate equivalent: a bounded,
privacy-conservative diagnostics log that exists in shipped apps, a way
to correlate Python stderr with bridge calls where attribution is real,
and a support bundle a user can send to a developer. Nothing is uploaded
automatically.

The design follows the evidence already in the tree: readiness state is
a generation-scoped host surface (0007); stderr is always drained,
line-capped at 8 KiB, queued drop-oldest, and lossy under backpressure;
the inspector's time-window correlation is explicitly not causation; and
the updater proves that a hidden argv mode plus bounded files under the
app data dir works on all three operating systems.

## 1. What gets recorded

The diagnostics log records facts, not application data. Every record is
one JSON object with at least:

```json
{"v":1,"at":"2026-11-29T00:00:00.000Z","seq":12,"source":"host","kind":"state","generation":3}
```

`seq` is per writer process, `generation` is present whenever the event
belongs to a Python runtime generation, and `source` is `host`,
`runtime`, `upwatch`, or `app`. `at` is the host write timestamp, even
for records relayed from the runtime; it is observation time, not a
causal timestamp.

Recorded by the host:

- runtime spawn, Ready transition, shutdown start and shutdown end;
- lifecycle transitions, including repeated `starting` slow-start hints
  only when they represent a real emitted transition;
- generation number, pid, exit code, signal, kill reason, and whether
  the exit was clean, crashed, fatal, dev restart, or update restart;
- restart accounting: crash count in the breaker window, next backoff,
  breaker opening, breaker reset, and the reason strings already used
  for state details;
- health verdict changes only: transport `ok/missing/unknown`, loop
  `ok/busy/unknown`, state changes, and app component phase changes.
  Progress ticks and pong timestamps are not logged every interval;
- diagnostics writer drop-count events when the bounded handoff queue
  evicts records;
- update events: download start/finish/failure, install start, pending
  window armed, ready marker, failed marker, watchdog start, update
  confirmation, rollback trigger and reason, rollback completion, and
  rollback-pending-approval. These mirror the existing marker files;
- watchdog decisions from `upwatch.log`, either copied into the main
  log by the next host boot or included as a separate shard in the
  support bundle;
- app-defined diagnostic events, if the app explicitly emits them
  through the Python API in section 3. They carry a namespaced event
  name and a small scalar-only object.

Recorded stderr:

- Python-level stderr lines, bounded exactly as today's drain bounds
  them: one line at most 8 KiB, invalid UTF-8 replaced, over-cap lines
  visibly truncated, flood drops represented by `[dropped N stderr
  lines]` marker records;
- host `eprintln!` diagnostics emitted by the plugin itself, not every
  host `RuntimeEvent::Stderr` consumer message.

Never recorded:

- call arguments, return values, stream chunks, or payload previews;
- blob bytes or blob contents under any encoding;
- environment variable names and values as a class. A fixed allowlist
  of booleans may say that a mode was active, never the value;
- tokens, signing keys, updater private keys, or HTTP authorization
  material;
- arbitrary file contents or directory listings;
- window titles, URLs other than the loopback wrap URL, or user-entered
  text intentionally logged by the app unless it passes stderr redaction.

### Position on stderr

Stderr is recorded by default, bounded and redacted. It is not limited
to counts and lengths, because then the feature cannot answer the first
support question: which exception, traceback, missing library, or update
reason occurred. A traceback is the difference between a usable report
and telemetry theater.

It is also not recorded raw. Before writing, each line passes a
conservative redactor that replaces:

- bearer tokens, PEM blocks, minisign signatures, and long high-entropy
  token-shaped strings;
- `key=value` or `key: value` forms whose key names credential material,
  such as token, secret, password, authorization, cookie, or key;
- email addresses;
- absolute home-directory paths with a stable `<home>` placeholder;
- URLs after their origin, so query strings and credentials never
  survive.

Redaction is a mitigation, not proof. Python code can print arbitrary
user data in a shape no redactor recognizes. Therefore the privacy copy
in section 6 must say that stderr may contain application-generated
diagnostic text, and developers must be able to turn stderr capture off.
That residual risk is preferable to making stderr opt-in for two
reasons: most developers will never discover an opt-in before their
first user incident, and the data never leaves the machine unless the
user deliberately sends a bundle.

## 2. Format and storage

Diagnostics live in `<app_data_dir>/diagnostics/`:

```text
diagnostics/
  events.jsonl       # current host/runtime/app shard
  events.1.jsonl     # previous rotated shard
  upwatch.jsonl      # copied watchdog events, when present
  writer.lock        # rotation coordination only
```

`events.jsonl` is append-only JSON Lines, UTF-8, one object per line,
newline-terminated. The default cap is 1 MiB for the current shard and
one retained 1 MiB shard, so normal retention is at most about 2 MiB.
The cap counts bytes, not lines. Rotation renames `events.jsonl` to
`events.1.jsonl` after closing it, replacing the older shard.

Crash safety is deliberately simple. A dedicated diagnostics writer task
in the host owns file writes. Producers enqueue complete serialized
records into a bounded handoff queue of 512 records; they never open the
file synchronously, and the stderr drain in particular never performs
file I/O. The writer batches records and flushes when it has 256 records
or 256 KiB of serialized JSON, or when the oldest unwritten record has
waited 250 ms, whichever comes first. It also flushes on host shutdown
and before creating a support bundle. Each flush opens the file,
appends the batch, flushes, and closes it. The file handle does not
stay open across suspension, update replacement, or rotation.

The handoff queue is lossy rather than blocking. If it fills, the
oldest unwritten records are evicted and the next batch includes a JSON
drop-count record. A process crash can leave a partial final line.
Readers must tolerate that line and continue treating all complete
lines before it as valid. A torn middle line from two writers racing is
possible in principle; writers prevent it in the normal case by writing
each record with one append operation after serializing the complete
line, and readers skip undecodable lines rather than failing the
bundle.

Multiple processes are handled by ownership, not by a daemon:

- the app host owns `events.jsonl` while it runs;
- the Python runtime does not write the file directly. It sends
  attributed records over the protocol and the host writes them;
- the watchdog remains a separate process and keeps writing its own
  bounded log. On the next normal boot the host imports new watchdog
  lines into `upwatch.jsonl`; if the app cannot boot, the hidden
  diagnostics mode includes the raw `upwatch.log` shard;
- two simultaneous app instances use the same directory. Rotation is
  guarded by `writer.lock`, created with fail-if-exists semantics and
  containing pid and boot time. A live holder wins. A stale lock may be
  replaced using the same pid-liveness pattern as `upwatch.lock`.

Windows file locking drives the open-append-close design. On Windows a
rename or delete of an open file can fail, so rotation never assumes it
can unlink another process's open handle. The lock only serializes
rotation. Ordinary appends are allowed to race rarely; a skipped or
partial line is preferable to a diagnostics writer that can block the
application. Diagnostics must never take a lock on the call path.

### Purpose-built writer, not tracing

Use a small purpose-built writer module in the crate. `tracing` plus a
nonblocking file layer and a rolling-file crate would bring additional
dependencies and still not provide the project-specific redaction,
generation tagging, update-shard import, Windows rotation rules, or the
exact JSONL schema. The crate already has `serde_json`; the writer needs
only std file I/O and existing time/version data. The cost we accept is
that there is no general tracing ecosystem integration, which is not a
goal here.

## 3. Correlation and the protocol surface

The runtime attributes Python-level stderr with `contextvars`. Each
bridge call sets a context variable carrying its call id before dispatch,
using the same copy-context rule already required for executor threads
in 0007. Async tasks inherit it naturally. Sync functions running on an
executor run under `contextvars.copy_context()`, because executor
threads do not propagate context automatically.

Python-level `sys.stdout` and `sys.stderr` writers are wrapped by the
runtime. This cannot corrupt protocol frames: startup hygiene has already
`dup()`ed real stdout into the private frame fd, pointed fd 1 at stderr,
and assigned `sys.stdout = sys.stderr` before user code is imported.
`print()` therefore writes to the stderr writer, never to the frame fd.
The runtime installs one wrapper object and assigns it to both names so
one write is captured once, not twice. Raw fd writes still bypass the
wrapper by design.

The wrapper is installed before user code runs but starts in pass-through
mode: each write goes to the real stderr fd unchanged, with no extra
buffering or reordering. This covers process startup and module import,
when no host answer can have arrived yet, and preserves today's behavior
exactly. No certain attribution is lost in this phase because the host
sends no call before the capability advertisement.

When the host advertises `diag_stderr`, the wrapper switches at the next
write boundary. Bytes already passed through are never replayed. Bytes
written after the switch are assembled into lines with the same 8 KiB
encoded-byte cap and visible truncation rule as the fd drain. Each line
is sent only as a `diag.stderr` frame, with `call_id` when the context
variable is set. They are not written to the fd. The wrapper attributes
a completed line only when every write composing it carried the same
call context; mixed-context lines are unattributed. `flush()` or runtime
shutdown emits any partial line as its own record because both are
visibility boundaries. A partial line spanning the switch is split
there rather than merged or replayed. Apart from the narrow fatal-error
mirror rule below, there is no deduplication rule because each byte
takes exactly one path.

If the host never advertises the capability, the wrapper remains in
pass-through mode and the runtime never sends `diag.stderr`. This is the
required new-runtime/old-host case.

The host advertises the capability as part of handshake completion:
after accepting `hello`, and before forwarding any call for that
generation, it sends the additive host-to-runtime notification
`host.capabilities` with `{diag_stderr: true}`. It travels on the
host-to-runtime control lane so it cannot arrive behind a data call.
Unknown notifications are ignored both directions, so an old runtime
tolerates the advertisement; a new runtime paired with an old host
simply never receives it. PR 2 must put both `host.capabilities` and
`diag.stderr` into `docs/protocol-v1.md` in the same commit. The
protocol version does not bump.

A host that understands `diag.stderr` treats each frame as the
Python-attributed form of the existing stderr stream. It applies the same
8 KiB encoded-byte cap and truncation rule, then injects the line into
the same host stderr fan-out an fd-drained line uses. Existing consumers
(`pylair://stderr`, the inspector, and the dev-terminal mirror) receive
the same plain line they would have received from the fd; the diagnostics
log records that line plus attribution metadata. The externally emitted
`pylair://stderr` payload remains the plain line. fd draining continues
unconditionally for C extensions, subprocesses, raw `os.write` calls,
and anything written before negotiation; those lines are recorded as
unattributed host-observed stderr. Because Python-level lines no longer
reach the fd after negotiation, they are not recorded twice.

`diag.stderr` is not stream traffic and consumes no stream credit. The
host-to-runtime control lane that carries `stream.credit` is not
involved; diagnostic frames travel in the opposite direction. They use
a dedicated runtime diagnostic queue feeding the shared frame writer as
the lowest-priority outbound lane. Non-diagnostic protocol frames
dequeue ahead of diagnostics, so queued diagnostic volume cannot delay
call results, stream chunks, pongs, or blob registrations. The queue is
bounded to 512 lines, each already capped at 8 KiB. Enqueueing never
blocks the event loop or an executor thread. Overflow evicts the oldest
undelivered line, counts evictions, and emits `[dropped N stderr
lines]` before the next surviving line, matching the fd-drain marker. A
full diagnostic queue never fails a call and never triggers the
outbound host-not-draining tripwire.

### Dying-process stderr

The runtime keeps the original stderr fd before installing the wrapper.
Fatal-output paths write to that fd directly, bypassing the diagnostic
queue and the frame channel:

- `sys.excepthook`, `threading.excepthook`, and `sys.unraisablehook`;
- the runtime's own fatal-error handler; and
- `faulthandler` output, including native-fault dumps.

The fd drain records their lines as ordinary unattributed fd lines.
Before a direct fatal write, the runtime performs one bounded diagnostic
flush: it moves queued diagnostic frames into the frame writer and waits
for the writer to write them to the frame fd. The wait is at most 250 ms,
never waits for a host acknowledgement, and does not delay the hook after
a timeout, a full writer, or a dead frame channel. Orderly shutdown uses
the same bounded flush in the runtime shutdown path and in the runtime's
`atexit` hook before the frame channel closes, so ordinary lines emitted
before shutdown are not stranded behind a final traceback or process
exit.

When a user exception escapes the function body and the runtime catches
it at the call boundary, the runtime emits the formatted traceback as
diagnostic lines attributed to that call before sending `INTERNAL`. More
generally, when the runtime knows which call raised fatal output, it may
send the same lines as attributed `diag.stderr` frames in addition to
the mandatory direct fd write. Only this fatal-mirror case is
deduplicated: same generation, exact post-cap line text, and frame/fd
copies observed within 250 ms. When both representations exist, the
runtime flushes the attributed frames before the direct write, so the
surviving copy is attributed in normal ordering. The host suppresses the
second copy without delaying either path. Any other direct fatal output
remains fd-only. A missed deduplication leaves a duplicate; similar but not
identical lines are never dropped.

A hard kill or a native crash can still lose lines already queued in the
runtime or waiting in its frame writer, because no Python flush runs.
That residual is accepted. The fd path covers C-level output that reached
the fd before the process died, including output from C extensions,
subprocesses, and `faulthandler` when it still runs.

Fatal fd lines and frame-carried Python lines can interleave slightly out
of emission order because they travel on different pipes. Ordering in the
log is the host write timestamp plus per-writer `seq`; `seq` is total
only within one writer process. Neither establishes causation across the
two paths.

An attributed diagnostic record has the form:

```json
{"v":1,"kind":"stderr","line":"Traceback ...","call_id":42,"attribution":"certain"}
```

A line written outside a call has no `call_id` and is still recorded.
The inspector continues to show time-window correlation as a fallback,
but labels rows distinctly:

- `certain`: the runtime supplied `call_id` from context;
- `time-window`: the inspector only observed the line between call start
  and end;
- `unattributed`: no call association is known.

Attribution is deliberately limited. These cannot be attributed for
certain:

- C extensions writing directly to file descriptors;
- subprocesses inheriting stderr;
- raw `os.write` calls that bypass the Python writer objects;
- threads started without copying the parent context;
- output emitted after the call context has exited.

The inspector must never present a time-window line as certain.

App-defined events use a separate Python API, not stderr parsing:

```python
pylair.diagnostic("model.load_finished", {"model": "small", "ms": 1234})
```

Values are limited to strings, numbers, booleans and null, with a small
serialized-size cap. No nested user objects, bytes, or arbitrary reprs
in v1. The event name must be namespaced and low cardinality.

## 4. Support bundle

A support bundle is one local JSON file, not a remote upload and not a
zip dependency:

```json
{
  "schema": 1,
  "created_at": "2026-11-29T00:00:00Z",
  "app": {"name": "Example", "version": "1.2.3", "identifier": "com.example.app"},
  "pylair": {"npm": "0.1.0-rc.38", "crate": "0.1.0-rc.29", "python": "0.1.0rc22"},
  "os": {"os": "windows", "arch": "x86_64", "version": "10.0.26200"},
  "health": {},
  "events": [],
  "redaction": {"stderr": "redacted", "rules": 1}
}
```

The compat tuple records what the app was built against when available,
not live registry state. `health` is the live `health()` snapshot when
the bundle is produced inside a running app, or `null` when produced by
the hidden offline mode.

There are three ways to produce it:

1. **Application action:** the app calls `pylair.diagnostics.bundle()`
   from the client. By default the host collects the current health
   snapshot and diagnostics shards, writes the JSON file beside the log,
   and returns the path. `bundle({ saveAs: true })` instead opens the
   existing native `rfd` Save As dialog with a timestamped
   `pylair-support.json` filename, using Downloads as the initial
   directory when available. Cancelling the dialog resolves `null`;
   choosing a destination writes there and returns that path. Developers
   are expected to expose this as a menu item such as "Create support
   bundle"; the example should prefer Save As and then offer "Reveal in
   folder" after creation. When Save As is not used, "Reveal in folder"
   is the documented way to present the returned path. End users should
   never have to browse the app-data directory manually.
2. **Offline fallback:** running the app with `--pylair-diagnostics`
   enters a hidden mode before GUI initialization, following the
   `--pylair-upwatch` precedent. It writes the bundle from the files on
   disk and prints the path when a console exists. It never uploads.
3. **Documented location:** the log directory itself is documented, so a
   technical user can preserve it before reinstalling or clearing app
   data.

Nothing ever leaves the machine automatically. There is no telemetry
endpoint, no upload prompt baked into the plugin, and no network call in
bundle creation. Sending the file is a user action outside Pylair.

Bundle redaction applies the same stderr redactor again on export. In
addition, hostnames are reduced to OS type, paths under the install and
app data directories are normalized, and the bundle manifest lists the
redaction rules version so a developer knows what transformation was
applied.

## 5. Developer controls and reading

Diagnostics are on by default in release builds and in `pylair dev`.
Without that default, the first incident is still undiagnosable. In
development the host writes to the dev run's app data directory, normally
the same per-user identifier directory the installed app will use, with
the debug-only `PYLAIR_APP_DATA_DIR` override still honored. This lets
developers exercise support-bundle creation before shipping. The
inspector remains the richer development tool; the diagnostics log is
the smaller durable record and the bundle source. The surface is
configured in `tauri.conf.json`, because the host owns the files and the
process:

```json
{
  "plugins": {
    "pylair": {
      "diagnostics": {
        "enabled": true,
        "stderr": "redacted",
        "maxBytes": 1048576,
        "retainedFiles": 1,
        "appEvents": true
      }
    }
  }
}
```

`enabled: false` turns off routine diagnostic logging. The narrow
exception is bundle export itself: an export error may still be written
so a failed or partial export leaves evidence, but this does not
re-enable routine logging. `stderr` accepts `redacted`, `off`, or
`full`; `full` is an explicit developer opt-in and is called out in the
generated privacy text as increased risk. `maxBytes` is clamped to a
small range so a typo cannot produce unbounded logs. `retainedFiles` is
capped. `appEvents` controls only app-defined events, never host
lifecycle or update events. `pyproject.toml` is not the owner of these
knobs in v1; it travels with Python source, while release diagnostics
are a host packaging concern.

Reading is deliberately plain:

```sh
pylair diagnostics show path/to/pylair-support.json
pylair diagnostics show path/to/pylair-support.json --stderr
pylair diagnostics show path/to/pylair-support.json --kind update
```

The CLI validates schema version, skips torn lines, prints a timeline,
marks stderr attribution certainty, and never phones home. `show` is a
reader, not an analyzer that claims causation the data does not prove.

## 6. Privacy and compliance copy

Developers can adapt this text for their own privacy policy:

> This application keeps a small local diagnostics log in its application
> data directory. The log records application lifecycle, restart, health,
> update, and error information needed to diagnose failures. Python error
> output may be included after automated redaction of common credential,
> token, email, path, and URL-query patterns. App-defined diagnostic
> events are chosen by the developer and may include application data the
> developer chooses to log. The log does not intentionally record call
> payloads, file contents, environment variables, binary blob contents,
> passwords, access tokens, or signing keys. The log is size limited and
> older entries are rotated away. It is not uploaded automatically. A
> support bundle is created only when you choose to create it, and sharing
> that file with the developer is your choice. Because application error
> output can sometimes mention user data in unexpected ways, you may
> review the bundle before sending it.

Applications that set `stderr: "full"` must not use the redacted wording
without adjusting it.

## 7. Out of scope for v1

Explicitly out of scope:

- remote upload, telemetry endpoints, crash-reporting services, or any
  automatic network transmission;
- crash dumps, minidumps, core dumps, memory snapshots, or native stack
  unwinding;
- metrics, counters aggregation, tracing spans, performance profiling,
  or analytics;
- operating-system log integration such as Event Log, syslog, or unified
  logging;
- log upload encryption or access control, because there is no upload;
- retroactive capture of stderr after the bounded ring has rotated away;
- attribution of C extension, subprocess, raw-fd, or uncopied-thread
  output beyond the honest `unattributed` label.

## Rejected

- **Do nothing and tell users to run from a terminal.** GUI-subsystem
  apps often have no console even when launched from one, and end users
  should not need terminal instructions. It also fails for auto-updates
  and restart loops that happen when nobody is watching.
- **Ship the inspector in release.** The inspector is deliberately
  debug-only and can include optional payload previews. Shipping it would
  enlarge the app, expose internal control surface, and violate the
  payload privacy boundary. Release diagnostics reuse its event model,
  not its dev-only UI or payload features.
- **Write unbounded text logs.** Text is easy to read but hard to filter,
  redact, or correlate. Unbounded growth is unacceptable in a consumer
  desktop app. JSON Lines gives structure while staying inspectable in a
  text editor.
- **Only line counts and lengths for stderr.** Too weak for the primary
  use case. It cannot show a traceback, a missing dynamic library, or an
  updater reason.
- **Raw stderr opt-in only.** Safer in isolation but operationally close
  to no diagnostics, because most developers will not enable it before
  the first incident. Bounded redacted stderr by default is the better
  privacy-utility tradeoff, with an explicit off switch.
- **Use `tracing` plus a rolling file layer.** Rejected on dependency
  and fit grounds in section 2. The hard parts are schema, redaction,
  attribution, Windows rotation and bundle export, not log macros.
- **A daemon or background collector.** A second always-running process
  is another update, containment and lifecycle problem. The app host is
  already the process that understands generations and health.
- **Automatic upload with consent prompt.** Consent UX does not change
  the fact that a network path expands attack surface, secrets handling,
  retention policy, and compliance obligations. v1 has no network path.
- **Full crash dumps.** Minidumps can contain arbitrary memory, including
  payloads and secrets. They also require platform-specific symbol and
  debug information stories. They are excluded explicitly.
- **Perfect stderr attribution.** fd-level output has no causality
  metadata. Pretending subprocesses and C extensions belong to whichever
  call was active would create false debugging certainty. Certain and
  time-window attribution must remain separate.

## Implementation plan

1. **Crate PR: storage and host events.** Configuration parsing from
   `plugins.pylair.diagnostics`, the purpose-built JSONL writer,
   redaction rules and tests, rotation with the Windows-safe lock,
   lifecycle/generation/restart/breaker/health-verdict recording, and
   update-event recording. Unit tests cover partial lines, caps,
   rotation, redaction, concurrent writers and lock staleness, batch
   flush triggers, and proof that the stderr drain never performs file
   I/O.
2. **Runtime and protocol PR: attribution.** `docs/protocol-v1.md` gains
   `host.capabilities` and the additive `diag.stderr` notification in the
   same commit. The Python runtime adds the call-id context variable,
   copy-context executor behavior, single stdout/stderr writer wrapping,
   the lossy low-priority diagnostic queue, the fatal direct-fd and
   bounded-flush paths, and `pylair.diagnostic`. Host decoding records
   certain attribution and re-emits the plain line into the existing
   stderr fan-out. Tests cover async calls, sync executor calls, threads
   without copied context, raw fd writes, cancellation and stream calls,
   drop-oldest markers, bounded dying-process flushes, and the
   negotiation matrix: advertised hosts receive each Python-level line
   exactly once as a frame, while a new runtime paired with a host that
   never advertises the capability keeps today's fd behavior and sends
   no `diag.stderr` frames. An unhandled exception during a call after
   negotiation must produce the traceback in the log.
3. **Support bundle PR:** the host collection command, client
   `pylair.diagnostics.bundle()` with default-path and `saveAs` behavior,
   hidden `--pylair-diagnostics` entry in the template, offline health
   `null` behavior, OS/version/compat manifest, second-pass export
   redaction, and acceptance coverage that creates a bundle in an
   installed app without opening a window.
4. **CLI and docs PR:** `pylair diagnostics show`, filtering and
   attribution labels in output, the template menu-item example with
   Save As and "Reveal in folder", developer documentation, privacy copy,
   README update, and docs-index links. The CLI suite covers malformed
   and partial bundles.

PR order is 1, then 2, then 3 and 4. PRs 3 and 4 can combine if small.
No publish workflow is part of the decision itself; versioning follows
the normal release train.
