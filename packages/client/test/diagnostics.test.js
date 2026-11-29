import { test, afterEach } from "node:test";
import assert from "node:assert/strict";
import { dirname, join } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const here = dirname(fileURLToPath(import.meta.url));
const dist = join(here, "..", "dist");
const BUNDLE_CMD = "plugin:pylair|python_diagnostics_bundle";
const REVEAL_CMD = "plugin:pylair|python_diagnostics_reveal";
const m = await import(pathToFileURL(join(dist, "index.js")).href);

afterEach(() => m.setBridge(null));

function bridge(answers = {}) {
  const calls = [];
  return {
    calls,
    async invoke(cmd, args) {
      calls.push({ cmd, args });
      if (cmd in answers) {
        const v = answers[cmd];
        if (v instanceof Error || (v && typeof v === "object" && "code" in v)) throw v;
        return v;
      }
      return null;
    },
    async invokeChannel() {
      throw new Error("no streaming calls expected");
    },
    async listen() {
      return () => {};
    },
  };
}

test("diagnostics.bundle() invokes the host command and resolves the path", async () => {
  const b = bridge({ [BUNDLE_CMD]: "/data/diagnostics/pylair-support-20260101-010203.json" });
  m.setBridge(b);
  const out = await m.diagnostics.bundle();
  assert.equal(out, "/data/diagnostics/pylair-support-20260101-010203.json");
  assert.deepEqual(b.calls, [{ cmd: BUNDLE_CMD, args: { saveAs: false } }]);
});

test("diagnostics.bundle({saveAs:true}) passes saveAs and null is cancel", async () => {
  const b = bridge({ [BUNDLE_CMD]: null });
  m.setBridge(b);
  const out = await m.diagnostics.bundle({ saveAs: true });
  assert.equal(out, null);
  assert.deepEqual(b.calls[0].args, { saveAs: true });
});

test("diagnostics.reveal(path) invokes the restricted host command", async () => {
  const b = bridge();
  m.setBridge(b);
  await m.diagnostics.reveal("/data/diagnostics/pylair-support-20260101-010203.json");
  assert.deepEqual(b.calls, [
    {
      cmd: REVEAL_CMD,
      args: { path: "/data/diagnostics/pylair-support-20260101-010203.json" },
    },
  ]);
});

test("host refusal surfaces as a PythonError-shaped rejection", async () => {
  const err = { code: -32050, message: "reveal is restricted" };
  const b = bridge({ [REVEAL_CMD]: err });
  m.setBridge(b);
  await assert.rejects(
    m.diagnostics.reveal("/etc/passwd"),
    (e) => e instanceof m.PythonError && e.code === -32050,
  );
});
