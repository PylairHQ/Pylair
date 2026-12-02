import { test, describe } from "node:test";
import assert from "node:assert/strict";
import { join } from "node:path";

import { codegenEnv, uvSyncArgs } from "../dist/dev.js";
import { importRoot } from "../dist/config.js";
import { formatMissing, missingTools, preflightChecks, realEnv, rustToolchain } from "../dist/preflight.js";

describe("codegenEnv", () => {
  test("PYTHONPATH is the configured source's import root", () => {
    // source = "server" → the module `server.app` resolves from appDir,
    // the PARENT of the source dir — not <appDir>/server itself.
    const env = codegenEnv("/app", "server");
    assert.equal(env.PYTHONPATH, importRoot("/app", "server"));
    assert.equal(env.PYTHONPATH, join("/app"));
    assert.notEqual(env.PYTHONPATH, join("/app", "server"));
  });

  test("nested source dirs resolve their parent", () => {
    const env = codegenEnv("/app", "src/backend");
    assert.equal(env.PYTHONPATH, join("/app", "src"));
  });
});

describe("uvSyncArgs", () => {
  test("dev sync selects the configured bundled interpreter class", () => {
    assert.deepEqual(uvSyncArgs("3.12"), ["sync", "--python", "3.12"]);
    assert.deepEqual(uvSyncArgs("3.13"), ["sync", "--python", "3.13"]);
  });
});

describe("preflightChecks", () => {
  // The fake env answers like a clean machine unless told otherwise —
  // same injectable env shape nativeToolchain already takes.
  const env = (over = {}) => ({
    platform: "linux",
    run: (cmd) => {
      if (cmd === "cargo") return "cargo 1.92.0 (test)";
      if (cmd === "rustc") return "rustc 1.92.0 (test)";
      return "ok 1.0";
    },
    exists: () => true,
    list: () => [],
    env: {},
    ...over,
  });

  test("a clean machine reports node, uv, cargo and the toolchain ok", () => {
    const items = preflightChecks(env());
    assert.deepEqual(
      items.map((i) => i.name),
      ["node", "uv", "rust/cargo", "native toolchain"],
    );
    assert.deepEqual(missingTools(items), []);
  });

  test("missing uv and cargo land in missingTools with their fixes", () => {
    const items = preflightChecks(
      env({
        run: (cmd) => {
          if (cmd === "uv" || cmd === "cargo") return null;
          if (cmd === "rustc") return "rustc 1.92.0 (test)";
          return "ok 1.0";
        },
      }),
    );
    const missing = missingTools(items);
    assert.deepEqual(
      missing.map((m) => m.name),
      ["uv", "rust/cargo"],
    );
    const lines = formatMissing(missing);
    assert.match(lines[0], /^uv: not found - install uv: https:\/\/docs\.astral\.sh\/uv\//);
    assert.match(lines[1], /^rust\/cargo: cargo not found - install or select Rust 1\.92 or newer with rustup: https:\/\/rustup\.rs/);
  });

  test("an old rustc fails even when cargo executes", () => {
    const items = preflightChecks(
      env({
        run: (cmd) => {
          if (cmd === "cargo") return "cargo 1.92.0 (test)";
          if (cmd === "rustc") return "rustc 1.85.1 (test)";
          return "ok 1.0";
        },
      }),
    );
    const rust = items.find((i) => i.name === "rust/cargo");
    assert.equal(rust.ok, false);
    assert.match(rust.detail, /rustc 1\.85\.1 is below the required 1\.92/);
    assert.deepEqual(missingTools(items).map((i) => i.name), ["rust/cargo"]);
  });

  test("cargo must execute, but rustc decides the version floor", () => {
    const items = preflightChecks(
      env({
        run: (cmd) => {
          if (cmd === "cargo") return "cargo 1.85.1 (test)";
          if (cmd === "rustc") return "rustc 1.92.0 (test)";
          return "ok 1.0";
        },
      }),
    );
    const rust = items.find((i) => i.name === "rust/cargo");
    assert.equal(rust.ok, true);
    assert.equal(rust.detail, "rustc 1.92.0; cargo 1.85.1");
  });

  test("an uninstalled rustup override is distinguished from missing Rust", () => {
    const items = preflightChecks(
      env({
        run: (cmd) => {
          if (cmd === "rustup") return "rustup 1.29.3 (test)";
          if (cmd === "cargo" || cmd === "rustc") return null;
          return "ok 1.0";
        },
      }),
    );
    const rust = items.find((i) => i.name === "rust/cargo");
    assert.equal(rust.ok, false);
    assert.equal(rust.detail, "rustup is installed, but the active toolchain for this directory is not installed");
    assert.equal(rust.fix, "run `rustup toolchain install` in the app directory");
  });

  test("cargo and rustc probes run in the app dir so rustup applies its override", () => {
    const appDir = join("some", "app");
    const calls = [];
    preflightChecks(
      env({
        run: (cmd, args, cwd) => {
          calls.push([cmd, cwd]);
          if (cmd === "cargo") return "cargo 1.92.0 (test)";
          if (cmd === "rustc") return "rustc 1.92.0 (test)";
          return "ok 1.0";
        },
      }),
      appDir,
    );
    assert.deepEqual(
      calls.filter(([cmd]) => cmd === "cargo" || cmd === "rustc"),
      [
        ["cargo", appDir],
        ["rustc", appDir],
      ],
    );
  });

  test("live rustup probes honor the app dir override", async (t) => {
    // A deliberately custom (never downloadable) toolchain name makes the
    // override fail closed without network access. If cwd were wrong, the
    // host's working rustc would answer instead and this test would go red.
    // RUSTUP_TOOLCHAIN outranks even a directory file, so neutralise it for
    // exactly this probe (CI images sometimes set it).
    const toolchainEnv = process.env.RUSTUP_TOOLCHAIN;
    delete process.env.RUSTUP_TOOLCHAIN;
    const { mkdtempSync, rmSync, writeFileSync } = await import("node:fs");
    const { tmpdir } = await import("node:os");
    const dir = mkdtempSync(join(tmpdir(), "pylair-rust-override-"));
    try {
      // Control in the empty temp dir, not no-cwd: no-cwd inherits this
      // repository's own pin, which JS-only CI jobs need not have installed.
      // Some JS-only CI images have no Rust at all; the fake-env tests still
      // cover cwd propagation there, while this integration check needs a
      // rustup installation with some selectable default toolchain.
      const env = realEnv();
      const rustup = env.run("rustup", ["--version"]);
      if (!rustup?.startsWith("rustup")) {
        t.skip("requires rustup");
        return;
      }
      if (env.run("cargo", ["--version"], dir) === null || env.run("rustc", ["--version"], dir) === null) {
        t.skip("requires a selectable default Rust toolchain");
        return;
      }
      // The host default may itself be older than the floor; what matters is
      // that adding the impossible override changes the effective probe.
      const control = rustToolchain(env, dir);
      writeFileSync(join(dir, "rust-toolchain.toml"), '[toolchain]\nchannel = "pylair-definitely-not-installed"\n');
      const overridden = rustToolchain(env, dir);
      assert.equal(overridden.ok, false);
      assert.match(overridden.detail, /active toolchain.*not installed/);
      assert.match(overridden.fix, /rustup toolchain install/);
      assert.notEqual(overridden.detail, control.detail, "the directory override did not change the rustup probe");
    } finally {
      if (toolchainEnv === undefined) delete process.env.RUSTUP_TOOLCHAIN;
      else process.env.RUSTUP_TOOLCHAIN = toolchainEnv;
      rmSync(dir, { recursive: true, force: true });
    }
  });

  test("a nonexistent app dir is not used as the probe cwd", () => {
    const calls = [];
    preflightChecks(
      env({
        exists: () => false,
        run: (cmd, args, cwd) => {
          calls.push([cmd, cwd]);
          if (cmd === "cargo") return "cargo 1.92.0 (test)";
          if (cmd === "rustc") return "rustc 1.92.0 (test)";
          return "ok 1.0";
        },
      }),
      join("missing", "app"),
    );
    assert.deepEqual(
      calls.filter(([cmd]) => cmd === "cargo" || cmd === "rustc"),
      [
        ["cargo", undefined],
        ["rustc", undefined],
      ],
    );
  });

  test("a missing native toolchain is reported through the same list", () => {
    // No cc/pkg-config answers on linux → the toolchain item fails with
    // the apt-get fix nativeToolchain produces.
    const items = preflightChecks(env({ run: () => null }));
    const missing = missingTools(items);
    assert.deepEqual(
      missing.map((m) => m.name),
      ["uv", "rust/cargo", "native toolchain"],
    );
    assert.match(
      formatMissing(missing).find((l) => l.startsWith("native toolchain")),
      /apt-get install/,
    );
  });

  test("formatMissing emits one 'name: detail - fix' line per miss", () => {
    const lines = formatMissing([
      { name: "uv", ok: false, detail: "not found", fix: "install uv" },
      { name: "x", ok: false, detail: "absent" },
    ]);
    assert.deepEqual(lines, ["uv: not found - install uv", "x: absent"]);
  });
});

describe("codegen status file (docs/inspector.md)", () => {
  test("writeCodegenStatus writes parseable status under .pylair", async () => {
    const { writeCodegenStatus, codegenStatusPath } = await import("../dist/dev.js");
    const { mkdtempSync, readFileSync } = await import("node:fs");
    const { tmpdir } = await import("node:os");
    const dir = mkdtempSync(join(tmpdir(), "pylair-cgstat-"));
    writeCodegenStatus(dir, { ok: false, error: "boom" });
    const raw = JSON.parse(readFileSync(codegenStatusPath(dir), "utf-8"));
    assert.equal(raw.ok, false);
    assert.equal(raw.error, "boom");
    assert.equal(typeof raw.at, "number");
    writeCodegenStatus(dir, { ok: true, functions: 3 });
    const ok = JSON.parse(readFileSync(codegenStatusPath(dir), "utf-8"));
    assert.equal(ok.ok, true);
    assert.equal(ok.functions, 3);
  });

  test("the path is .pylair/codegen-status.json under the app dir", async () => {
    const { codegenStatusPath } = await import("../dist/dev.js");
    assert.equal(codegenStatusPath("/app"), join("/app", ".pylair", "codegen-status.json"));
  });
});
