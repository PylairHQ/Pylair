import { test } from "node:test";
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { existsSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { MIN_RUST_VERSION, RUST_TOOLCHAIN_PIN } from "../dist/preflight.js";

const bin = fileURLToPath(new URL("../dist/index.js", import.meta.url));

// Pin expectations derive from the vendored compatibility manifest - the
// release-bump PR edits compat.json (plus the train's Cargo.lock regen)
// and these tripwires keep verifying consistency, never version literals.
const COMPAT = JSON.parse(
  readFileSync(fileURLToPath(new URL("../src/compat.json", import.meta.url)), "utf8"),
);
const CURRENT = COMPAT.releases.find((r) => r.npm === COMPAT.current);
const esc = (x) => x.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");

function scaffold(args, cwd) {
  return spawnSync(process.execPath, [bin, ...args], { encoding: "utf8", cwd });
}

const EXPECTED_BRIDGE_STDOUT =
  "Created my-app/ (bridge)\n\n" +
  "Next:\n" +
  "  cd my-app\n" +
  "  npm install         # or pnpm install\n" +
  "  uv sync             # python env (https://docs.astral.sh/uv/)\n" +
  "  npx pylair dev      # supervised dev: python hot reload + vite\n" +
  "                      # (pnpm users: pnpm pylair dev / pnpm pylair build)\n" +
  "  npx pylair build    # native installer with bundled python\n" +
  "  npx pylair doctor   # diagnose environment any time\n" +
  "  Start here: https://github.com/PylairHQ/Pylair/blob/main/docs/learn/01-first-app.md\n\n";

test("scaffolds a complete app skeleton", () => {
  const dir = mkdtempSync(join(tmpdir(), "create-pylair-"));
  const res = scaffold(["my-app"], dir);
  assert.equal(res.status, 0, res.stderr);
  // Spawned with piped stdio the run never prompts; its finish block is
  // byte-exact so scripted callers see stable output.
  assert.equal(res.stdout, EXPECTED_BRIDGE_STDOUT);
  const app = join(dir, "my-app");
  for (const f of [
    "pyproject.toml",
    ".python-version",
    "requirements.txt",
    "package.json",
    "backend/app.py",
    "src-tauri/Cargo.toml",
    "src-tauri/Cargo.lock",
    "src-tauri/tauri.conf.json",
    "src-tauri/src/lib.rs",
    "src-tauri/capabilities/default.json",
    "src-tauri/icons/icon.icns",
    "src/App.tsx",
    "index.html",
    // npm strips .gitignore from tarballs — the template ships it as
    // _gitignore and the scaffolder renames it. Pin the rename.
    ".gitignore",
  ]) {
    assert.ok(existsSync(join(app, f)), `missing ${f}`);
  }
  assert.ok(!existsSync(join(app, "rust-toolchain.toml")), "bridge scaffold must not pin a rustup toolchain");
  const conf = JSON.parse(readFileSync(join(app, "src-tauri/tauri.conf.json"), "utf8"));
  assert.equal(conf.productName, "my-app");
  assert.equal(conf.identifier, "com.example.myapp");
  // The shipped .gitignore must keep real env files out of git while
  // still tracking an .env.example.
  const gi = readFileSync(join(app, ".gitignore"), "utf8").split("\n").map((l) => l.trim());
  for (const line of [".env", ".env.*", "!.env.example"])
    assert.ok(gi.includes(line), `.gitignore missing "${line}"`);
  const py = readFileSync(join(app, "pyproject.toml"), "utf8");
  assert.match(py, /app-module = "backend\.app"/);
  assert.match(py, new RegExp(`pylair==${esc(CURRENT.pylair)}`));
  const pkg = readFileSync(join(app, "package.json"), "utf8");
  assert.match(pkg, new RegExp(`"@pylair/client": "${esc(CURRENT.npm)}"`));
  assert.match(pkg, new RegExp(`"@pylair/cli": "${esc(CURRENT.npm)}"`));
  const lock = readFileSync(join(app, "src-tauri/Cargo.lock"), "utf8");
  assert.match(lock, /name = "my-app"/);
  assert.match(
    lock,
    new RegExp(`name = "tauri-plugin-pylair"\\nversion = "${esc(CURRENT.crate)}"`),
  );
  // Tripwire: the shipped lock must carry exactly the crate version the
  // scaffold pins in Cargo.toml, or a registry-mode build re-resolves.
  const cargo = readFileSync(join(app, "src-tauri/Cargo.toml"), "utf8");
  const pinned = cargo.match(/tauri-plugin-pylair = "=([^"]+)"/);
  assert.ok(pinned, "scaffolded Cargo.toml has no exact tauri-plugin-pylair pin");
  assert.ok(
    lock.includes(`name = "tauri-plugin-pylair"\nversion = "${pinned[1]}"\n`),
    `template Cargo.lock does not carry the pinned crate ${pinned[1]}`,
  );
  // Webviews may listen but must not inject events — a forged
  // pylair://stream terminal resolves another window's call.
  const caps = readFileSync(join(app, "src-tauri/capabilities/default.json"), "utf8");
  assert.match(caps, /core:event:deny-emit"/);
  assert.match(caps, /core:event:deny-emit-to"/);
  rmSync(dir, { recursive: true });
});

test("Tauri npm ranges stay on the locked crate minor in templates and learning examples", () => {
  function assertTauriRanges(label, pkg, lock) {
    const tauri = lock.match(/name = "tauri"\nversion = "([^"]+)"/);
    assert.ok(tauri, `${label} Cargo.lock does not resolve the tauri crate`);
    const [major, minor] = tauri[1].split(".");
    const seen = [];
    for (const section of ["dependencies", "devDependencies"]) {
      for (const [name, range] of Object.entries(pkg[section] ?? {})) {
        if (!name.startsWith("@tauri-apps/")) continue;
        seen.push(name);
        const pin = range.match(/^~?(\d+)\.(\d+)(?:\.\d+)?$/);
        assert.ok(
          pin,
          `${label} ${name} range "${range}" must be exact or ~-pinned so npm cannot cross a Tauri minor`,
        );
        assert.equal(
          `${pin[1]}.${pin[2]}`,
          `${major}.${minor}`,
          `${label} ${name} range "${range}" leaves the tauri crate minor ${major}.${minor}`,
        );
      }
    }
    assert.ok(seen.length > 0, `${label} has no @tauri-apps npm packages to pin`);
  }

  for (const template of ["default", "wrap", "chat"]) {
    const pkg = JSON.parse(
      readFileSync(new URL(`../templates/${template}/package.json.tmpl`, import.meta.url), "utf8"),
    );
    const lock = readFileSync(
      new URL(`../templates/${template}/src-tauri/Cargo.lock`, import.meta.url),
      "utf8",
    );
    assertTauriRanges(`template ${template}`, pkg, lock);
  }

  const examples = fileURLToPath(new URL("../../../examples/learn", import.meta.url));
  for (const step of readdirSync(examples).filter((name) => /^\d\d-/.test(name)).sort()) {
    const pkg = JSON.parse(readFileSync(join(examples, step, "package.json"), "utf8"));
    const lock = readFileSync(join(examples, step, "src-tauri", "Cargo.lock"), "utf8");
    assertTauriRanges(`examples/learn/${step}`, pkg, lock);
  }
});

test("Rust floor, template rust-version, example pins, and locked Tauri MSRV stay aligned", () => {
  // Deliberately a lookup, not a guess: when the template lock crosses a
  // Tauri minor this test fails until someone verifies that minor's MSRV
  // and records it here. Cargo.lock carries the resolved Tauri version but
  // not its rust-version field, so this verified table is the tripwire.
  const MSRV_BY_TAURI_MINOR = { "2.13": "1.92" };
  const [pinMajor, pinMinor] = RUST_TOOLCHAIN_PIN.split(".");
  assert.equal(`${pinMajor}.${pinMinor}`, MIN_RUST_VERSION, "toolchain pin and doctor floor diverged");

  for (const template of ["default", "wrap", "chat"]) {
    const root = new URL(`../templates/${template}/`, import.meta.url);
    const cargo = readFileSync(new URL("src-tauri/Cargo.toml.tmpl", root), "utf8");
    assert.match(
      cargo,
      new RegExp(`^rust-version = "${esc(MIN_RUST_VERSION)}"$`, "m"),
      `template ${template} rust-version drifted from the doctor floor`,
    );
    assert.equal(
      existsSync(new URL("rust-toolchain.toml", root)),
      false,
      `template ${template} must not pin a rustup toolchain`,
    );
    const lock = readFileSync(new URL("src-tauri/Cargo.lock", root), "utf8");
    const tauri = lock.match(/name = "tauri"\nversion = "([^"]+)"/);
    assert.ok(tauri, `template ${template} Cargo.lock does not resolve the tauri crate`);
    const minor = tauri[1].split(".").slice(0, 2).join(".");
    const msrv = MSRV_BY_TAURI_MINOR[minor];
    assert.ok(msrv, `verify the Rust MSRV of tauri ${minor} and record it in this test`);
    assert.equal(MIN_RUST_VERSION, msrv, `template ${template} locks tauri ${tauri[1]}, whose MSRV is ${msrv}`);
  }

  // The plugin crate inherits the workspace rust-version, so the published
  // metadata must admit the same floor its mandatory tauri 2.13 dependency
  // does. The checked-in example apps are user-facing compile surfaces too
  // (the learning docs offer them as standalone sparse checkouts), so they
  // keep an exact pin for reproducible use even though fresh scaffolds
  // deliberately leave the toolchain choice to the user.
  const floorRe = new RegExp(`^rust-version = "${esc(MIN_RUST_VERSION)}"$`, "m");
  assert.match(
    readFileSync(new URL("../../../Cargo.toml", import.meta.url), "utf8"),
    floorRe,
    "workspace rust-version drifted from the doctor floor",
  );
  const examples = fileURLToPath(new URL("../../../examples", import.meta.url));
  const exampleApps = readdirSync(join(examples, "learn"))
    .filter((name) => /^\d\d-/.test(name))
    .map((name) => join(examples, "learn", name));
  exampleApps.push(join(examples, "reference-app"));
  for (const appDir of exampleApps) {
    const manifest = join(appDir, "src-tauri", "Cargo.toml");
    assert.match(readFileSync(manifest, "utf8"), floorRe, `${manifest} rust-version drifted from the doctor floor`);
    assert.equal(
      readFileSync(join(appDir, "rust-toolchain.toml"), "utf8"),
      `[toolchain]\nchannel = "${RUST_TOOLCHAIN_PIN}"\n`,
      `${appDir} does not pin the standalone example rustup toolchain`,
    );
  }
});

test("templates and standalone examples pin the dev interpreter to the bundle class", () => {
  for (const template of ["default", "wrap", "chat"]) {
    const root = new URL(`../templates/${template}/`, import.meta.url);
    assert.equal(readFileSync(new URL(".python-version", root), "utf8"), "3.12\n");
    assert.match(
      readFileSync(new URL("pyproject.toml.tmpl", root), "utf8"),
      /^python-version = "3\.12"$/m,
      `${template} .python-version and [tool.pylair] python-version diverged`,
    );
  }
  const examples = fileURLToPath(new URL("../../../examples", import.meta.url));
  const apps = readdirSync(join(examples, "learn"))
    .filter((name) => /^\d\d-/.test(name))
    .map((name) => join(examples, "learn", name));
  apps.push(join(examples, "reference-app"));
  for (const app of apps)
    assert.equal(readFileSync(join(app, ".python-version"), "utf8"), "3.12\n", `${app} lost its interpreter pin`);
});

test("--local wires all three deps at the checkout", () => {
  const dir = mkdtempSync(join(tmpdir(), "create-pylair-"));
  const res = scaffold(["local-app", "--local", "/fake/repo"], dir);
  assert.equal(res.status, 0, res.stderr);
  const app = join(dir, "local-app");
  // On Windows "/fake/repo" resolves under a drive letter; the file URI
  // must still have three slashes (file:///C:/fake/...).
  assert.match(readFileSync(join(app, "pyproject.toml"), "utf8"), /file:\/\/\/(?:[A-Za-z]:\/)?fake\/repo\/python\/pylair/);
  assert.match(readFileSync(join(app, "package.json"), "utf8"), /file:(?:[A-Za-z]:)?\/fake\/repo\/packages\/client/);
  assert.match(
    readFileSync(join(app, "src-tauri/Cargo.toml"), "utf8"),
    /tauri-plugin-pylair = \{ path = "(?:[A-Za-z]:)?\/fake\/repo\/crates\/tauri-plugin-pylair" \}/,
  );
  rmSync(dir, { recursive: true });
});

test("rejects bad names and non-empty dirs", () => {
  const dir = mkdtempSync(join(tmpdir(), "create-pylair-"));
  assert.notEqual(scaffold(["Bad Name"], dir).status, 0);
  assert.equal(scaffold(["ok-app"], dir).status, 0);
  assert.notEqual(scaffold(["ok-app"], dir).status, 0); // now non-empty
  rmSync(dir, { recursive: true });
});

test("no args fails loudly when stdin is not a TTY", () => {
  const dir = mkdtempSync(join(tmpdir(), "create-pylair-"));
  const res = scaffold([], dir);
  assert.equal(res.status, 1);
  assert.match(res.stderr, /app name required/);
  rmSync(dir, { recursive: true });
});

const REPO = fileURLToPath(new URL("../../..", import.meta.url));

test("--mode wrap works without --local since wrap mode is published", () => {
  const dir = mkdtempSync(join(tmpdir(), "create-pylair-"));
  const res = scaffold(["w-app", "--mode", "wrap"], dir);
  assert.equal(res.status, 0, res.stderr);
  assert.match(res.stdout, /^Created w-app\/ \(wrap, command\)/m);
  const app = join(dir, "w-app");
  const py = readFileSync(join(app, "pyproject.toml"), "utf8");
  assert.match(py, /mode = "wrap"/);
  assert.match(py, new RegExp(`pylair==${esc(CURRENT.pylair)}`));
  // Same tripwire as the bridge scaffold: the shipped lock must carry
  // exactly the crate version the wrap Cargo.toml pins.
  const cargo = readFileSync(join(app, "src-tauri/Cargo.toml"), "utf8");
  const pinned = cargo.match(/tauri-plugin-pylair = "=([^"]+)"/);
  assert.ok(pinned, "scaffolded wrap Cargo.toml has no exact tauri-plugin-pylair pin");
  const lock = readFileSync(join(app, "src-tauri/Cargo.lock"), "utf8");
  assert.ok(
    lock.includes(`name = "tauri-plugin-pylair"\nversion = "${pinned[1]}"\n`),
    `wrap template Cargo.lock does not carry the pinned crate ${pinned[1]}`,
  );
  rmSync(dir, { recursive: true });
});

test("--mode wrap --local scaffolds a wrap app with no React and no remote capability", () => {
  const dir = mkdtempSync(join(tmpdir(), "create-pylair-"));
  const res = scaffold(["w-app", "--mode", "wrap", "--local", REPO], dir);
  assert.equal(res.status, 0, res.stderr);
  const app = join(dir, "w-app");
  for (const f of [
    "pyproject.toml",
    ".python-version",
    "app/main.py",
    "ui/index.html",
    "ui/restarting.html",
    "ui/status.js",
    "src-tauri/Cargo.toml",
    "src-tauri/Cargo.lock",
    "src-tauri/tauri.conf.json",
    "src-tauri/capabilities/default.json",
    "src-tauri/src/lib.rs",
    ".gitignore",
  ])
    assert.ok(existsSync(join(app, f)), `missing ${f}`);
  assert.ok(!existsSync(join(app, "rust-toolchain.toml")), "wrap scaffold must not pin a rustup toolchain");
  for (const f of ["src/App.tsx", "vite.config.ts", "index.html"])
    assert.ok(!existsSync(join(app, f)), `wrap template must not ship ${f}`);
  const py = readFileSync(join(app, "pyproject.toml"), "utf8");
  assert.match(py, /mode = "wrap"/);
  assert.match(py, /framework = "command"/);
  const conf = JSON.parse(readFileSync(join(app, "src-tauri/tauri.conf.json"), "utf8"));
  assert.equal(conf.app.windows[0].create, false, "the plugin builds the window");
  // Permanent: the wrapped page is a remote origin and must get no IPC, so
  // no capability may name a remote url.
  const caps = JSON.parse(readFileSync(join(app, "src-tauri/capabilities/default.json"), "utf8"));
  assert.equal(caps.remote, undefined);
  assert.deepEqual(caps.windows, ["main"]);
  rmSync(dir, { recursive: true });
});

test("--mode must be bridge or wrap, and the bridge template is untouched", () => {
  const dir = mkdtempSync(join(tmpdir(), "create-pylair-"));
  const bad = scaffold(["x-app", "--mode", "hybrid"], dir);
  assert.equal(bad.status, 1);
  assert.match(bad.stderr, /--mode must be "bridge" or "wrap"/);
  const ok = scaffold(["b-app", "--mode", "bridge"], dir);
  assert.equal(ok.status, 0, ok.stderr);
  assert.ok(existsSync(join(dir, "b-app/src/App.tsx")));
  assert.ok(!existsSync(join(dir, "b-app/ui")));
  rmSync(dir, { recursive: true });
});

test("--framework scaffolds the per-framework wrap variant without prompting", () => {
  const dir = mkdtempSync(join(tmpdir(), "create-pylair-"));
  const res = scaffold(["g-app", "--mode", "wrap", "--framework", "gradio"], dir);
  assert.equal(res.status, 0, res.stderr);
  const app = join(dir, "g-app");
  const py = readFileSync(join(app, "pyproject.toml"), "utf8");
  assert.match(py, /framework = "gradio"/);
  assert.match(py, /entry = "app\.py"/);
  assert.match(py, /"gradio>=5,<6"/);
  assert.ok(existsSync(join(app, "app", "app.py")));
  assert.ok(!existsSync(join(app, "app", "main.py")), "gradio ships app.py, not the FastAPI sample");
  assert.match(readFileSync(join(app, "requirements.txt"), "utf8"), /gradio>=5,<6/);
  assert.match(res.stdout, /Created g-app\/ \(wrap, gradio\)/);

  // --framework alone means wrap: no --mode needed.
  const res2 = scaffold(["s-app", "--framework", "streamlit"], dir);
  assert.equal(res2.status, 0, res2.stderr);
  assert.match(readFileSync(join(dir, "s-app", "pyproject.toml"), "utf8"), /framework = "streamlit"/);
  assert.match(res2.stdout, /Created s-app\/ \(wrap, streamlit\)/);
  rmSync(dir, { recursive: true });
});

test("bad flag combinations fail loudly without prompting", () => {
  const dir = mkdtempSync(join(tmpdir(), "create-pylair-"));
  const fw = scaffold(["x-app", "--framework", "flask"], dir);
  assert.equal(fw.status, 1);
  assert.match(fw.stderr, /--framework must be "command", "gradio" or "streamlit"/);
  const both = scaffold(["x-app", "--mode", "bridge", "--framework", "gradio"], dir);
  assert.equal(both.status, 1);
  assert.match(both.stderr, /--framework is for wrap mode/);
  rmSync(dir, { recursive: true });
});

test("spawned output is ASCII-only and never prompts without a TTY", () => {
  const dir = mkdtempSync(join(tmpdir(), "create-pylair-"));
  const res = scaffold(["ascii-app", "--mode", "wrap", "--framework", "gradio"], dir);
  assert.equal(res.status, 0, res.stderr);
  assert.match(res.stdout + res.stderr, /^[\x09\x0a\x0d\x20-\x7e]*$/);
  rmSync(dir, { recursive: true });
});

test("--into adds the wrap shell to an existing project without overwriting anything", () => {
  const dir = mkdtempSync(join(tmpdir(), "create-pylair-"));
  writeFileSync(join(dir, "pyproject.toml"), "# mine\n");
  writeFileSync(join(dir, "package.json"), "{}\n");
  const res = scaffold(["--mode", "wrap", "--into", dir, "--name", "mine", "--local", REPO], dir);
  assert.equal(res.status, 0, res.stderr);
  const out = JSON.parse(res.stdout.trim().split("\n").pop());
  assert.ok(out.kept.includes("package.json"));
  assert.ok(out.written.includes("src-tauri/tauri.conf.json"));
  assert.ok(!existsSync(join(dir, "rust-toolchain.toml")), "the added shell must not pin a rustup toolchain");
  assert.ok(!existsSync(join(dir, ".python-version")), "--into must not impose a Python policy on an existing project");
  assert.equal(readFileSync(join(dir, "pyproject.toml"), "utf8"), "# mine\n");
  assert.equal(readFileSync(join(dir, "package.json"), "utf8"), "{}\n");
  assert.ok(!existsSync(join(dir, "app")), "no sample app in an existing project");
  assert.notEqual(scaffold(["--mode", "wrap", "--into", dir, "--name", "Bad Name", "--local", REPO], dir).status, 0);
  rmSync(dir, { recursive: true });
});
