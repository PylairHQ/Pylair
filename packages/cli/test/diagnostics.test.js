import { test, describe } from "node:test";
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { diagnosticsLocations, readJsonlLossy } from "../dist/diagnostics.js";

const cli = fileURLToPath(new URL("../dist/bin.js", import.meta.url));

function tmp() {
  return mkdtempSync(join(tmpdir(), "pylair-diagnostics-test-"));
}

function run(args, options = {}) {
  return spawnSync(process.execPath, [cli, "diagnostics", ...args, "--plain"], {
    encoding: "utf8",
    env: { ...process.env, NO_COLOR: "1", ...(options.env ?? {}) },
    cwd: options.cwd,
  });
}

function event(over) {
  return {
    v: 1,
    at: "2026-01-02T03:00:00.000Z",
    seq: 1,
    source: "host",
    kind: "lifecycle",
    generation: 1,
    ...over,
  };
}

function bundle(events, over = {}) {
  return {
    schema: 1,
    created_at: "2026-01-02T03:04:05Z",
    app: { name: "Example", version: "1.2.3", identifier: "com.example.app" },
    pylair: { npm: "0.1.0", crate: "0.2.0", python: "0.3.0" },
    os: { os: "linux", arch: "x86_64", version: "6.8" },
    health: {
      version: 1,
      state: "Ready",
      generation: 2,
      liveness: { transport: "ok", loop: "busy" },
      restarts: { crashes_in_window: 1 },
    },
    redaction: { stderr: "redacted", rules: 1 },
    events,
    ...over,
  };
}

function writeBundle(dir, events, over) {
  const file = join(dir, "support.json");
  writeFileSync(file, JSON.stringify(bundle(events, over)));
  return file;
}

describe("diagnostics show: bundles", () => {
  test("prints the header and a timeline with honest mixed attribution and fatal-mirror dedupe", () => {
    const dir = tmp();
    try {
      const file = writeBundle(dir, [
        event({ seq: 1, kind: "lifecycle", event: "start" }),
        event({
          at: "2026-01-02T03:00:00.100Z",
          seq: 2,
          source: "runtime",
          kind: "stderr",
          generation: 2,
          attribution: "certain",
          call_id: 42,
          line: "fatal mirror line",
        }),
        event({
          at: "2026-01-02T03:00:00.150Z",
          seq: 3,
          source: "host",
          kind: "stderr",
          generation: 2,
          attribution: "unattributed",
          line: "fatal mirror line",
        }),
        event({
          at: "2026-01-02T03:00:01.000Z",
          seq: 4,
          source: "host",
          kind: "stderr",
          generation: 2,
          attribution: "unattributed",
          line: "ordinary stderr",
        }),
      ]);
      const r = run(["show", file]);
      assert.equal(r.status, 0, r.stderr);
      assert.match(r.stdout, /app: Example 1\.2\.3 \(com\.example\.app\)/);
      assert.match(r.stdout, /pylair: npm=0\.1\.0 crate=0\.2\.0 python=0\.3\.0/);
      assert.match(r.stdout, /os: linux x86_64 6\.8/);
      assert.match(r.stdout, /created: 2026-01-02T03:04:05Z/);
      assert.match(r.stdout, /redaction: stderr=redacted rules=1/);
      assert.match(r.stdout, /health: state=Ready generation=2 transport=ok loop=busy crashes=1/);
      assert.match(r.stdout, /certain call=42/);
      assert.match(r.stdout, /unattributed/);
      assert.equal((r.stdout.match(/fatal mirror line/g) ?? []).length, 1, r.stdout);
      assert.match(r.stdout, /torn\/malformed lines skipped: 0/);
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  test("offline health null is labelled, and future schema versions are refused", () => {
    const dir = tmp();
    try {
      const offline = writeBundle(dir, [], { health: null });
      const ok = run(["show", offline]);
      assert.equal(ok.status, 0, ok.stderr);
      assert.match(ok.stdout, /health: null \(offline export\)/);

      const future = join(dir, "future.json");
      writeFileSync(future, JSON.stringify({ ...bundle([]), schema: 2 }));
      const bad = run(["show", future]);
      assert.equal(bad.status, 1);
      assert.match(bad.stderr, /schema 2/);
      assert.match(bad.stderr, /schema 1/);
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });
});

describe("diagnostics show: directories, torn lines and filters", () => {
  test("merges rotated shards, the current shard and upwatch, skipping a torn final line", () => {
    const dir = tmp();
    const diag = join(dir, "diagnostics");
    mkdirSync(diag);
    try {
      writeFileSync(
        join(diag, "events.2.jsonl"),
        `${JSON.stringify(event({ at: "2026-01-01T00:00:00Z", seq: 1, kind: "oldest", line: "oldest" }))}\n`,
      );
      writeFileSync(
        join(diag, "events.1.jsonl"),
        `${JSON.stringify(event({ at: "2026-01-01T00:00:01Z", seq: 2, kind: "middle", line: "middle" }))}\n`,
      );
      writeFileSync(
        join(diag, "events.jsonl"),
        `${JSON.stringify(event({ at: "2026-01-01T00:00:02Z", seq: 3, kind: "current", line: "current" }))}\n{"torn":`,
      );
      writeFileSync(
        join(diag, "upwatch.jsonl"),
        `${JSON.stringify(event({ at: "2026-01-01T00:00:03Z", seq: 0, source: "upwatch", kind: "upwatch", generation: null, line: "watch" }))}\n`,
      );
      const r = run(["show", diag]);
      assert.equal(r.status, 0, r.stderr);
      for (const text of ["oldest", "middle", "current", "watch", "[events.2.jsonl]", "[events.jsonl]", "[upwatch.jsonl]"])
        assert.ok(r.stdout.includes(text), `${text} missing from\n${r.stdout}`);
      assert.ok(r.stdout.indexOf("oldest") < r.stdout.indexOf("middle"));
      assert.ok(r.stdout.indexOf("middle") < r.stdout.indexOf("current"));
      assert.ok(r.stdout.indexOf("current") < r.stdout.indexOf("watch"));
      assert.match(r.stdout, /torn\/malformed lines skipped: 1/);
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  test("--kind, --source, --generation, --since, --tail and --json select normalized records", () => {
    const dir = tmp();
    try {
      const file = writeBundle(dir, [
        event({ at: "2026-01-02T00:00:00Z", seq: 1, kind: "lifecycle", line: "skip kind" }),
        event({
          at: "2026-01-02T00:00:01Z",
          seq: 2,
          source: "runtime",
          kind: "stderr",
          generation: 1,
          attribution: "unattributed",
          line: "wrong generation",
        }),
        event({
          at: "2026-01-02T00:00:02Z",
          seq: 3,
          source: "runtime",
          kind: "stderr",
          generation: 2,
          attribution: "certain",
          call_id: 7,
          line: "first match",
        }),
        event({
          at: "2026-01-02T00:00:03Z",
          seq: 4,
          source: "runtime",
          kind: "stderr",
          generation: 2,
          attribution: "certain",
          call_id: 8,
          line: "last match",
        }),
      ]);
      const r = run([
        "show",
        file,
        "--kind",
        "stderr",
        "--source",
        "runtime",
        "--generation",
        "2",
        "--since",
        "2026-01-02T00:00:00Z",
        "--tail",
        "1",
        "--json",
      ]);
      assert.equal(r.status, 0, r.stderr);
      const out = JSON.parse(r.stdout);
      assert.equal(out.skipped_torn_lines, 0);
      assert.equal(out.events.length, 1);
      assert.equal(out.events[0].line, "last match");
      assert.equal(out.events[0].attribution, "certain");
      assert.equal(out.events[0].call_id, 8);
      assert.equal(out.events[0].generation, 2);
      assert.equal(out.events[0].source, "runtime");
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  test("--stderr is the decision-documented shortcut for --kind stderr", () => {
    const dir = tmp();
    try {
      const file = writeBundle(dir, [
        event({ kind: "lifecycle", event: "start" }),
        event({ kind: "stderr", attribution: "unattributed", line: "stderr line" }),
      ]);
      const r = run(["show", file, "--stderr", "--json"]);
      assert.equal(r.status, 0, r.stderr);
      const out = JSON.parse(r.stdout);
      assert.equal(out.events.length, 1);
      assert.equal(out.events[0].kind, "stderr");
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });
});

describe("lossy reader and diagnostics path", () => {
  test("readJsonlLossy skips malformed complete rows, non-objects and invalid utf8", () => {
    const good = Buffer.from('{"ok":true}\n');
    const malformed = Buffer.from('{"bad":\n');
    const nonObject = Buffer.from('[1]\n');
    const invalid = Buffer.concat([Buffer.from('{"x":"'), Buffer.from([0xff]), Buffer.from('"}\n')]);
    const read = readJsonlLossy(Buffer.concat([good, malformed, nonObject, invalid]));
    assert.deepEqual(read.events, [{ ok: true }]);
    assert.equal(read.skipped, 3);
  });


  test("diagnosticsLocations resolves the default per-OS app data roots", () => {
    const dir = tmp();
    mkdirSync(join(dir, "src-tauri"));
    writeFileSync(
      join(dir, "src-tauri", "tauri.conf.json"),
      JSON.stringify({ productName: "Example", identifier: "com.example.os" }),
    );
    try {
      assert.equal(
        diagnosticsLocations(dir, {}, "linux", "/home/u").installed,
        join("/home/u", ".local", "share", "com.example.os", "diagnostics"),
      );
      assert.equal(
        diagnosticsLocations(dir, { XDG_DATA_HOME: "/xdg" }, "linux", "/home/u").installed,
        join("/xdg", "com.example.os", "diagnostics"),
      );
      assert.equal(
        diagnosticsLocations(dir, {}, "darwin", "/Users/u").installed,
        join("/Users/u", "Library", "Application Support", "com.example.os", "diagnostics"),
      );
      assert.equal(
        diagnosticsLocations(dir, { APPDATA: "C:/Roaming" }, "win32", "C:/Users/u").installed,
        join("C:/Roaming", "com.example.os", "diagnostics"),
      );
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  test("diagnostics path prints dev and installed locations for the project identifier", () => {
    const dir = tmp();
    mkdirSync(join(dir, "src-tauri"));
    writeFileSync(
      join(dir, "src-tauri", "tauri.conf.json"),
      JSON.stringify({ productName: "Example", identifier: "com.example.path" }),
    );
    try {
      const r = run(["path", "--dir", dir]);
      assert.equal(r.status, 0, r.stderr);
      assert.match(r.stdout, /com\.example\.path/);
      assert.match(r.stdout, /dev: /);
      assert.match(r.stdout, /installed: /);
      assert.ok(r.stdout.includes(join("com.example.path", "diagnostics")), r.stdout);

      const override = join(dir, "override-data");
      const dev = run(["path", "--dir", dir], { env: { PYLAIR_APP_DATA_DIR: override } });
      assert.equal(dev.status, 0, dev.stderr);
      assert.ok(dev.stdout.includes(join(override, "diagnostics")), dev.stdout);
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });
});
