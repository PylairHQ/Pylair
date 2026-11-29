import { test } from "node:test";
import assert from "node:assert/strict";
import { mkdtempSync, mkdirSync, writeFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { checkOrientationDocs } from "./check-orientation-docs.mjs";

const CURRENT = {
  npm: "0.1.0-rc.38",
  crate: "0.1.0-rc.29",
  pylair: "0.1.0rc22",
};

function write(root, file, text) {
  const path = join(root, file);
  mkdirSync(join(path, ".."), { recursive: true });
  writeFileSync(path, text);
}

function fixture(t) {
  const root = mkdtempSync(join(tmpdir(), "orientation-docs-"));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  write(
    root,
    "packages/cli/src/compat.json",
    JSON.stringify({ current: CURRENT.npm, releases: [{ ...CURRENT, date: "2026-11-28" }] }),
  );
  write(
    root,
    "README.md",
    `# fixture\n\npip install pylair==${CURRENT.pylair} pylair-ollama==0.1.0rc3\n\n` +
      `the numbers won't match (\`pylair\` at \`${CURRENT.pylair}\`, npm packages at \`${CURRENT.npm}\`, the\n` +
      `crate at \`${CURRENT.crate}\`).\n`,
  );
  write(
    root,
    "AGENTS.md",
    "# agents\n\n## Workflows\n\n| Workflow | What |\n|---|---|\n| `ci.yml` | test CI |\n",
  );
  write(
    root,
    "docs/maintainers/HANDOFF.md",
    `# Handoff\n\nLast rewritten for current npm train: \`${CURRENT.npm}\`.\n\n## Where the tree is\n`,
  );
  write(root, ".github/workflows/ci.yml", "name: CI\n");
  return root;
}

function one(problems, re) {
  assert.equal(problems.length, 1, problems.join("\n"));
  assert.match(problems[0], re);
}

test("valid orientation docs pass", (t) => {
  assert.deepEqual(checkOrientationDocs(fixture(t)), []);
});

test("README pylair pin drift names file, line and expected value", (t) => {
  const root = fixture(t);
  write(
    root,
    "README.md",
    `# fixture\n\npip install pylair==0.1.0rc19 pylair-ollama==0.1.0rc3\n\n` +
      `the numbers won't match (\`pylair\` at \`${CURRENT.pylair}\`, npm packages at \`${CURRENT.npm}\`, the\n` +
      `crate at \`${CURRENT.crate}\`).\n`,
  );
  one(
    checkOrientationDocs(root),
    /^README\.md:3: expected pylair pin 0\.1\.0rc22 from compat\.json current 0\.1\.0-rc\.38, found 0\.1\.0rc19$/,
  );
});

test("README pylair version sentence drift names file, line and expected value", (t) => {
  const root = fixture(t);
  write(
    root,
    "README.md",
    `# fixture

pip install pylair==${CURRENT.pylair} pylair-ollama==0.1.0rc3

` +
      `the numbers won't match (\`pylair\` at \`0.1.0rc19\`, npm packages at \`${CURRENT.npm}\`, the
` +
      `crate at \`${CURRENT.crate}\`).
`,
  );
  one(
    checkOrientationDocs(root),
    /^README\.md:5: expected pylair version 0\.1\.0rc22 from compat\.json current 0\.1\.0-rc\.38, found 0\.1\.0rc19$/,
  );
});

test("README npm version drift names file, line and expected value", (t) => {
  const root = fixture(t);
  write(
    root,
    "README.md",
    `# fixture\n\npip install pylair==${CURRENT.pylair} pylair-ollama==0.1.0rc3\n\n` +
      `the numbers won't match (\`pylair\` at \`${CURRENT.pylair}\`, npm packages at \`0.1.0-rc.33\`, the\n` +
      `crate at \`${CURRENT.crate}\`).\n`,
  );
  one(
    checkOrientationDocs(root),
    /^README\.md:5: expected npm version 0\.1\.0-rc\.38 from compat\.json current 0\.1\.0-rc\.38, found 0\.1\.0-rc\.33$/,
  );
});

test("README crate version drift names file, line and expected value", (t) => {
  const root = fixture(t);
  write(
    root,
    "README.md",
    `# fixture\n\npip install pylair==${CURRENT.pylair} pylair-ollama==0.1.0rc3\n\n` +
      `the numbers won't match (\`pylair\` at \`${CURRENT.pylair}\`, npm packages at \`${CURRENT.npm}\`, the\n` +
      `crate at \`0.1.0-rc.26\`).\n`,
  );
  one(
    checkOrientationDocs(root),
    /^README\.md:6: expected crate version 0\.1\.0-rc\.29 from compat\.json current 0\.1\.0-rc\.38, found 0\.1\.0-rc\.26$/,
  );
});

test("a workflow missing from the AGENTS table fails", (t) => {
  const root = fixture(t);
  write(root, ".github/workflows/audit.yml", "name: Audit\n");
  one(
    checkOrientationDocs(root),
    /^AGENTS\.md:3: expected workflow table row for audit\.yml; the file exists at \.github\/workflows\/audit\.yml$/,
  );
});

test("an AGENTS workflow row for a missing file fails", (t) => {
  const root = fixture(t);
  write(
    root,
    "AGENTS.md",
    "# agents\n\n## Workflows\n\n| Workflow | What |\n|---|---|\n| `ci.yml` | test CI |\n| `missing.yml` | stale row |\n",
  );
  one(
    checkOrientationDocs(root),
    /^AGENTS\.md:8: expected no workflow table row for missing\.yml; \.github\/workflows\/missing\.yml does not exist$/,
  );
});

test("a HANDOFF header without the current npm version fails", (t) => {
  const root = fixture(t);
  write(
    root,
    "docs/maintainers/HANDOFF.md",
    "# Handoff\n\nLast rewritten for current npm train: `0.1.0-rc.33`.\n\n## Where the tree is\n",
  );
  one(
    checkOrientationDocs(root),
    /^docs\/maintainers\/HANDOFF\.md:3: expected header to name current npm version 0\.1\.0-rc\.38 from compat\.json, found 0\.1\.0-rc\.33$/,
  );
});
