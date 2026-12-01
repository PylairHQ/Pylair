import { test } from "node:test";
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import { mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { after } from "node:test";

/* The chat template (decision 0016 follow-up 2): registry-mode scaffolding
 * is gated on the compatibility manifest recording a published
 * pylair-llamacpp, the presets in the template pyproject must never drift
 * from the package's own presets.toml, and the scaffolded output is
 * golden-hashed like the default template so release pins PRs update both.
 *
 * Golden regeneration: GOLDEN_WRITE=1 pnpm test rewrites golden-chat.json
 * (run it in the pins PR beside the default golden's refresh). The golden
 * uses registry-mode substitutions through the copyTree seam - the CLI
 * gate lives in run.ts, one layer up, and stays covered by its own test. */

const bin = fileURLToPath(new URL("../dist/index.js", import.meta.url));
const scaffoldJs = new URL("../dist/scaffold.js", import.meta.url).href;
const REPO = fileURLToPath(new URL("../../..", import.meta.url));

const dirs = [];
const tmp = () => {
  const d = mkdtempSync(join(tmpdir(), "create-pylair-chat-"));
  dirs.push(d);
  return d;
};
after(() => {
  for (const d of dirs) rmSync(d, { recursive: true, force: true });
});

function scaffold(args, cwd) {
  return spawnSync(process.execPath, [bin, ...args], { encoding: "utf8", cwd });
}

const sha = (p) => createHash("sha256").update(readFileSync(p)).digest("hex");
function hashTree(root) {
  const map = {};
  (function walk(p, rel) {
    for (const e of readdirSync(p, { withFileTypes: true })) {
      const c = join(p, e.name),
        r = rel ? `${rel}/${e.name}` : e.name;
      if (e.isDirectory()) walk(c, r);
      else map[r] = sha(c);
    }
  })(root, "");
  return map;
}

test("registry-mode chat scaffold pins pylair-llamacpp from the compat entry", () => {
  const cwd = tmp();
  const res = scaffold(["my-chat", "--template", "chat"], cwd);
  assert.equal(res.status, 0, res.stderr);
  const py = readFileSync(join(cwd, "my-chat", "pyproject.toml"), "utf8");
  // The rc.41 compat entry is the first to carry the llamacpp field, so
  // the gate is open and the pin is the published version it records.
  assert.match(py, /pylair-llamacpp==0\.1\.0rc2/);
});

test("chatUnavailable still refuses any compat entry without the field", async () => {
  const { chatUnavailable } = await import(scaffoldJs);
  // A release entry predating the package (no llamacpp field) keeps the
  // clear refusal pointing at --local...
  const why = chatUnavailable(undefined, {});
  assert.match(why, /pylair-llamacpp/);
  assert.match(why, /--local/);
  // ...the current entry carries the field, so the gate is open...
  assert.equal(chatUnavailable(undefined), undefined);
  // ...and --local always passes regardless.
  assert.equal(chatUnavailable("/some/checkout", {}), undefined);
});

test("chat with --local scaffolds and wires both python deps as file paths", () => {
  const cwd = tmp();
  const res = scaffold(["my-chat", "--template", "chat", "--local", REPO], cwd);
  assert.equal(res.status, 0, res.stderr);
  const py = readFileSync(join(cwd, "my-chat", "pyproject.toml"), "utf8");
  assert.match(py, /pylair @ file:\/\//);
  assert.match(py, /pylair-llamacpp @ file:\/\//);
  assert.match(py, /integrations\/llamacpp/);
  const reqs = readFileSync(join(cwd, "my-chat", "requirements.txt"), "utf8");
  assert.match(reqs, /pylair-llamacpp @ file:\/\//);
});

test("the template's preset block is verbatim the package's presets.toml", () => {
  const tmpl = readFileSync(
    fileURLToPath(new URL("../templates/chat/pyproject.toml.tmpl", import.meta.url)),
    "utf8",
  );
  const presets = readFileSync(
    join(REPO, "integrations/llamacpp/src/pylair_llamacpp/presets.toml"),
    "utf8",
  );
  assert.ok(
    tmpl.includes(presets.trimEnd()),
    "templates/chat/pyproject.toml.tmpl drifted from integrations/llamacpp presets.toml - " +
      "re-copy the block (`python -m pylair_llamacpp presets`)",
  );
});

test("the template ships the license file its presets reference", () => {
  const tmpl = readFileSync(
    fileURLToPath(new URL("../templates/chat/licenses/llama.cpp.txt", import.meta.url)),
    "utf8",
  );
  const pkg = readFileSync(
    join(REPO, "integrations/llamacpp/src/pylair_llamacpp/licenses/llama.cpp.txt"),
    "utf8",
  );
  assert.equal(tmpl, pkg, "licenses/llama.cpp.txt drifted from the package copy");
});

test("chat scaffold output is byte-identical to the golden", async () => {
  const { TEMPLATES, copyTree, substitutions } = await import(scaffoldJs);
  const dest = join(tmp(), "my-chat");
  copyTree(join(TEMPLATES, "chat"), dest, substitutions("my-chat", "com.example.mychat"), {
    skip: (rel) => rel === "variants" || rel.startsWith("variants/"),
  });
  const goldenPath = fileURLToPath(new URL("./golden-chat.json", import.meta.url));
  const got = hashTree(dest);
  if (process.env.GOLDEN_WRITE) {
    writeFileSync(goldenPath, JSON.stringify(got, null, 2) + "\n");
  }
  const golden = JSON.parse(readFileSync(goldenPath, "utf8"));
  assert.deepEqual(got, golden);
});

test("the compat schema tolerates the optional llamacpp field", () => {
  const compat = JSON.parse(
    readFileSync(fileURLToPath(new URL("../src/compat.json", import.meta.url)), "utf8"),
  );
  for (const r of compat.releases) {
    if ("llamacpp" in r) assert.match(r.llamacpp, /^\d+\.\d+\.\d+(rc\d+)?$/, `llamacpp in ${r.npm}`);
  }
});
