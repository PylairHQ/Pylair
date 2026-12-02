import { test } from "node:test";
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const cli = fileURLToPath(new URL("../dist/bin.js", import.meta.url));

function systemPython() {
  for (const cmd of ["python3", "python"]) {
    const r = spawnSync(cmd, ["-c", "import sys;print('%d.%d'%sys.version_info[:2])"], { encoding: "utf8" });
    if (r.status === 0) return { cmd, version: r.stdout.trim() };
  }
  return null;
}

function writeApp(dir, pythonVersion) {
  mkdirSync(join(dir, "backend"), { recursive: true });
  mkdirSync(join(dir, "src-tauri"), { recursive: true });
  writeFileSync(join(dir, "requirements.txt"), "");
  writeFileSync(
    join(dir, "pyproject.toml"),
    `[project]\nname = "x"\nversion = "0.1.0"\nrequires-python = ">=3.12"\n\n` +
      `[tool.pylair]\napp-module = "backend.app"\nsource = "backend"\npython-version = "${pythonVersion}"\n`,
  );
  writeFileSync(
    join(dir, "src-tauri", "tauri.conf.json"),
    JSON.stringify({ productName: "x", identifier: "com.example.x" }),
  );
}

function doctor(dir) {
  return spawnSync(process.execPath, [cli, "--plain", "doctor", "--dir", dir], { encoding: "utf8" });
}

test("doctor compares the project venv interpreter with the bundled class", (t) => {
  const py = systemPython();
  if (!py) {
    t.skip("requires a system Python");
    return;
  }
  const dir = mkdtempSync(join(tmpdir(), "pylair-doctor-py-"));
  try {
    writeApp(dir, py.version);
    const made = spawnSync(py.cmd, ["-m", "venv", join(dir, ".venv")], { encoding: "utf8" });
    if (made.status !== 0) {
      t.skip(`python -m venv failed: ${made.stderr.trim()}`);
      return;
    }

    const matching = doctor(dir);
    assert.match(matching.stdout + matching.stderr, /venv python\s+.*matches the bundled interpreter class/);

    const other = py.version === "3.12" ? "3.13" : "3.12";
    writeApp(dir, other);
    const mismatched = doctor(dir);
    const out = mismatched.stdout + mismatched.stderr;
    assert.match(out, new RegExp(`venv uses ${py.version.replace(".", "\.")}; the installer bundles ${other.replace(".", "\.")}`));
    assert.match(out, new RegExp(`uv sync --python ${other.replace(".", "\.")}`));
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});
