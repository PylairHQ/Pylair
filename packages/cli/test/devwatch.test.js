import { test, describe, after } from "node:test";
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

import {
  BUILTIN_IGNORES,
  devSessionAlive,
  manualTriggerContent,
  startDevWatch,
  triggerContent,
  watchMatch,
} from "../dist/devwatch.js";
import { loadConfig } from "../dist/config.js";

const bin = fileURLToPath(new URL("../dist/bin.js", import.meta.url));
const dirs = [];
const tmp = () => {
  const d = mkdtempSync(join(tmpdir(), "pylair-devwatch-"));
  dirs.push(d);
  return d;
};
after(() => {
  for (const d of dirs) rmSync(d, { recursive: true, force: true });
});

const base = { include: ["**/*.py"], ignore: [] };

describe("watchMatch include/ignore", () => {
  test("built-in ignores always apply", () => {
    for (const p of [
      ".venv/lib/python3.12/site-packages/x.py",
      "venv/x.py",
      "pkg/__pycache__/x.py",
      "node_modules/x.py",
      ".git/hooks/x.py",
      ".#app.py",
      "app.py~",
      "app.sw.py.tmp",
      "a/file.swp",
      "4913",
      ".pylair/restart-trigger.py",
    ]) {
      assert.equal(watchMatch(p, base), false, `${p} must be ignored`);
    }
    assert.equal(watchMatch("app.py", base), true);
    assert.equal(watchMatch("pkg/mod/deep.py", base), true);
  });

  test("user ignores subtract, include controls the positive set", () => {
    const set = { include: ["**/*.py", "**/*.toml"], ignore: ["fixtures/**"] };
    assert.equal(watchMatch("pyproject.toml", set), true);
    assert.equal(watchMatch("app.py", set), true);
    assert.equal(watchMatch("fixtures/data.py", set), false);
    assert.equal(watchMatch("src/app.js", set), false);
  });

  test("a nested .venv is ignored even deep in the tree", () => {
    assert.equal(watchMatch("sub/project/.venv/x.py", base), false);
    assert.equal(watchMatch("sub/project/x.py", base), true);
  });
});

describe("trigger content", () => {
  test("file trigger carries <millis> <file>; manual carries the marker", () => {
    const f = triggerContent("app.py");
    assert.match(f, /^\d+ app\.py$/);
    const m = manualTriggerContent();
    assert.match(m, /^\d+ manual$/);
    assert.notEqual(m.split(" ")[1], "app.py");
  });
});

describe("watch config validation", () => {
  const writePyproject = (dir, watchTable) => {
    writeFileSync(
      join(dir, "pyproject.toml"),
      `[project]\nname = "x"\nversion = "0.1.0"\n[tool.pylair]\napp-module = "app"\n${watchTable}`,
    );
  };

  test("defaults when the table is absent", () => {
    const dir = tmp();
    writePyproject(dir, "");
    const cfg = loadConfig(dir);
    assert.deepEqual(cfg.watch, { include: ["**/*.py"], ignore: [] });
  });

  test("include and ignore parse", () => {
    const dir = tmp();
    writePyproject(dir, `[tool.pylair.watch]\ninclude = ["**/*.py", "**/*.toml"]\nignore = ["fixtures/**"]\n`);
    const cfg = loadConfig(dir);
    assert.deepEqual(cfg.watch, { include: ["**/*.py", "**/*.toml"], ignore: ["fixtures/**"] });
  });

  test("unknown keys error clearly", () => {
    const dir = tmp();
    writePyproject(dir, `[tool.pylair.watch]\nincludes = ["**/*.py"]\n`);
    assert.throws(() => loadConfig(dir), /unknown key "includes"/);
  });

  test("non-string globs error clearly", () => {
    const dir = tmp();
    writePyproject(dir, `[tool.pylair.watch]\ninclude = [1]\n`);
    assert.throws(() => loadConfig(dir), /array of glob strings/);
  });
});

describe("startDevWatch burst debounce", () => {
  test("a burst of saves produces exactly one trigger", async () => {
    const dir = tmp();
    const src = join(dir, "backend");
    mkdirSync(src);
    writeFileSync(join(src, "app.py"), "x = 1\n");
    const trigger = join(dir, "trigger");
    writeFileSync(trigger, "0");
    let callbacks = 0;
    const writes = [];
    // 50ms debounce: the burst-coalescing semantics under test are
    // debounce-value-independent (five same-instant writes must
    // produce exactly one trigger either way), and the shorter window
    // keeps the probe phase below the time the original test spent
    // waiting out a 150ms cycle — the fix must not make the test
    // slower.
    const w = startDevWatch({
      srcDir: src,
      trigger,
      set: base,
      debounceMs: 50,
      onTrigger: () => callbacks++,
      onWrite: (content) => writes.push(content),
    });

    // fs.watch reports nothing until the platform stream is live, and it
    // carries no readiness signal — on macOS FSEvents activation is finite
    // but not instant, so a burst fired right after watch() can be dropped
    // whole. Prove the pipeline end-to-end first: probe writes, spaced past
    // the debounce so each can complete, until one produces a trigger.
    // Probing is not retrying an assertion — it stimulates a lossy-by-platform
    // stimulus until the system's own event evidences liveness. The 20s
    // ceiling is a hang guard, never the thing being tested.
    const probeDeadline = Date.now() + 20000;
    while (callbacks === 0) {
      assert.ok(Date.now() < probeDeadline, "the watcher never came alive");
      // The probe writes app.py itself: there is exactly one file in
      // play, so a late duplicate platform event can never overwrite
      // the debounce's last-changed slot with a different name.
      writeFileSync(join(src, "app.py"), `# probe ${Date.now()}\n`);
      // The debounce is 50ms: a seen probe completes well inside 200ms.
      // Probe spacing must exceed the debounce so a seen probe cannot
      // coalesce into the next one. Poll so a live pipeline exits the
      // loop as soon as it proves itself.
      for (let waited = 0; callbacks === 0 && waited < 200; waited += 10) {
        await new Promise((r) => setTimeout(r, 10));
      }
    }
    // Pipeline live. Measure the burst itself from a clean slate.
    callbacks = 0;
    writes.length = 0;

    // burst: five rapid saves
    for (let i = 0; i < 5; i++) writeFileSync(join(src, "app.py"), `x = ${i}\n`);

    // onWrite fires synchronously with the exact trigger content — no
    // second fs.watch hop on the trigger file (a macOS event-loss risk of
    // its own). Poll the captured writes with a hang-guard ceiling.
    const burstDeadline = Date.now() + 20000;
    let content;
    while (!content) {
      assert.ok(Date.now() < burstDeadline, "the burst never triggered");
      content = writes.find((c) => /^\d+ app\.py$/.test(c));
      if (!content) await new Promise((r) => setTimeout(r, 10));
    }
    assert.match(content, /^\d+ app\.py$/);

    // After a full additional debounce window any second trigger would
    // have fired: counting callbacks over that window must show exactly
    // one total. The window is generous for the same reason as the
    // original test — a spurious second trigger's own timer is
    // event-loop work that starvation can delay.
    await new Promise((r) => setTimeout(r, 300));
    assert.equal(callbacks, 1, "the burst must collapse into one trigger");
    w.close();
  });
});

describe("pylair restart without a dev session", () => {
  test("errors clearly", () => {
    const dir = tmp();
    mkdirSync(join(dir, ".pylair"), { recursive: true });
    const res = spawnSync(process.execPath, [bin, "restart", "--dir", dir], { encoding: "utf8" });
    assert.equal(res.status, 1);
    assert.match(res.stderr + res.stdout, /no `pylair dev` session/);
  });

  test("devSessionAlive false on a missing pid file", () => {
    const dir = tmp();
    assert.equal(devSessionAlive(dir).alive, false);
  });
});
