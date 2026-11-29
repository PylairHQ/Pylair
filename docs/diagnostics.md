# Diagnostics and support bundles

Pylair keeps a small local diagnostics log in release and dev builds. It is
for failure evidence: lifecycle, restarts, health, update decisions, stderr,
and app-defined diagnostic events. It is not telemetry. Nothing is uploaded
automatically, and bundle creation never uses the network.

## What is recorded

Host records cover runtime spawn and shutdown, state transitions, restart
accounting, health and readiness observations, update watchdog decisions, and
diagnostics writer failures. Python stderr is recorded line by line after the
configured redaction. Runtimes that support stderr attribution also carry
call attribution metadata where it is certain. `pylair.diagnostic()` events
are recorded when `appEvents` is enabled.

The update watchdog's bounded `upwatch.log` is copied into `upwatch.jsonl`
when the app runs. Offline bundle export also reads watchdog lines that were
written after the last import, so a boot failure can still leave evidence.

## What is never intentionally recorded

Diagnostics do not intentionally record call payloads, file contents,
environment variables, binary blob contents, passwords, access tokens, or
signing keys. stderr redaction removes common credential, token, email, home
path, URL credential, and URL query shapes. Redaction is a mitigation rather
than proof: application error output can mention user data in a shape no
redactor recognizes. Users can review a bundle before sending it, and
developers can turn stderr capture off.

## Where files live

Files live under `<app data>/diagnostics/`:

```text
events.jsonl       current host/runtime/app shard
events.1.jsonl     previous rotated shard, when present
upwatch.jsonl      imported update watchdog lines, when present
writer.lock        rotation coordination only
upwatch.offset     watchdog import position
```

The app data directory follows Tauri's `app_data_dir` resolution:

- Windows: `%APPDATA%\<identifier>`
- macOS: `~/Library/Application Support/<identifier>`
- Linux: `$XDG_DATA_HOME/<identifier>`, or `~/.local/share/<identifier>`

`appDirectoriesOverride` changes these locations. Development builds also
honor `PYLAIR_APP_DATA_DIR`.

## Creating a support bundle

There are three local paths.

### 1. From the app UI

`pylair.diagnostics.bundle()` writes a timestamped bundle beside the
diagnostics log and resolves to its path:

```ts
import { diagnostics } from "@pylair/client";

const path = await diagnostics.bundle();
```

The command is not part of `pylair:default`. Grant it explicitly in the main
window capability:

```json
"pylair:allow-python-diagnostics-bundle",
"pylair:allow-python-diagnostics-reveal"
```

### 2. With Save As and reveal

`bundle({ saveAs: true })` opens the native Save As dialog. It suggests
`pylair-support-<YYYYMMDD-HHMMSS>.json` and starts in Downloads when the OS
exposes a Downloads directory. Cancel resolves `null`.

A menu item can create, reveal, and then leave sharing to the user:

```ts
import { diagnostics } from "@pylair/client";

async function createSupportBundle() {
  const path = await diagnostics.bundle({ saveAs: true });
  if (path !== null) await diagnostics.reveal(path);
}
```

`reveal` is restricted to bundle paths created by the host in the current
session. Windows selects the file in Explorer, macOS reveals it in Finder,
and Linux opens its parent directory with `xdg-open`.

### 3. Offline, before GUI startup

Installed apps accept:

```sh
my-app --pylair-diagnostics
```

This runs before GUI initialization, reads only files already on disk, writes
the same bundle shape with `health: null`, prints the path when stdout exists,
and exits. It is intended for applications that cannot boot far enough to
open a window.

## Bundle shape and redaction

The bundle is one JSON object with `schema`, `created_at`, `app`, `pylair`,
`os`, `health`, `events`, and `redaction`. In-app export includes the live
`health()` snapshot. Offline export writes `health: null`. Events from the
current shard, rotated shards, and watchdog shards are combined in oldest
available order as JSON objects.

Export applies a second redaction pass even when storage used `stderr:
"full"`: the stderr redactor runs again, non-loopback URL hostnames are
reduced to the host OS type, and install and app-data path prefixes are
normalized to `<install>` and `<app-data>`. The `redaction` object records
the configured storage mode and redactor rules version. Files are written
atomically through a temporary file followed by rename.

## Reading a support bundle

The CLI reader is local-only. It validates the bundle schema, merges the
current shard, rotated shards and watchdog rows, and skips torn JSONL lines
instead of failing the whole file:

```sh
pylair diagnostics show path/to/pylair-support-20260102-030405.json
```

The input may also be the diagnostics directory itself, the directory that
contains `events.jsonl`, any `events.N.jsonl` rotated shards and
`upwatch.jsonl`. The output starts with app, Pylair, operating-system,
creation-time, redaction and health metadata when the bundle carries it,
then prints a timestamp-ordered timeline with source, kind, generation,
sequence and attribution. `certain` means a runtime call id was present;
`unattributed` means the record does not prove which call produced the line.

Useful filters are:

```sh
pylair diagnostics show bundle.json --kind update
pylair diagnostics show bundle.json --stderr
pylair diagnostics show bundle.json --source runtime --generation 3
pylair diagnostics show bundle.json --since 2026-01-02T03:00:00Z --tail 50
pylair diagnostics show bundle.json --json
```

`--json` writes normalized records for scripts. A run ends with the count of
torn or malformed lines it skipped. Schema v1 bundles are accepted; a newer
schema is refused with a message naming the supported version, rather than
being guessed at.

To find the files for the project in the current directory:

```sh
pylair diagnostics path
```

The command prints the concrete dev and installed locations on this machine
and the per-OS forms for the project's identifier. It reads configuration
only; it does not create directories or upload anything.

## Configuration

Configuration lives under `plugins.pylair.diagnostics` in
`tauri.conf.json`:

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

- `enabled`: `false` turns off routine logging. Export still reads whatever
  already exists on disk; an export error may be written as the narrow
  failure evidence exception.
- `stderr`: `redacted`, `off`, or `full`. `full` is a developer opt-in and
  increases privacy risk, although export redaction still runs.
- `maxBytes`: current-shard byte cap, clamped to a small bounded range.
- `retainedFiles`: rotated shard count, also bounded.
- `appEvents`: controls only app-defined diagnostic events, never host or
  update events.

## Privacy text developers can adapt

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

Applications that set `stderr: "full"` must adjust the redacted wording.
