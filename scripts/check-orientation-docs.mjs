// Orientation documents are the first thing a newcomer or agent reads.
// Keep their registry versions and workflow inventory tied to the repo.
// Runs from the repo root; unit tests pass a fixture root instead.

import { readdirSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const repoRoot = fileURLToPath(new URL("..", import.meta.url));

function lineOf(text, index) {
  return text.slice(0, Math.max(0, index)).split("\n").length;
}

function add(problems, file, line, message) {
  problems.push(`${file}:${line}: ${message}`);
}

function read(root, file) {
  return readFileSync(join(root, file), "utf-8");
}

function currentRelease(compat) {
  return compat.releases?.find((r) => r.npm === compat.current);
}

function checkReadme(root, release, problems) {
  const file = "README.md";
  const text = read(root, file);
  const checks = [
    {
      label: "pylair pin",
      expected: release.pylair,
      re: /pip install pylair==([^\s`]+)/,
      shape: "a pip install pylair==<version> pin",
    },
    {
      label: "pylair version",
      expected: release.pylair,
      re: /`pylair` at `([^`]+)`/,
      shape: "a pylair version sentence",
    },
    {
      label: "npm version",
      expected: release.npm,
      re: /npm packages at `([^`]+)`/,
      shape: "an npm packages version sentence",
    },
    {
      label: "crate version",
      expected: release.crate,
      re: /crate at `([^`]+)`/,
      shape: "a crate version sentence",
    },
  ];
  for (const check of checks) {
    const match = text.match(check.re);
    if (!match) {
      add(
        problems,
        file,
        1,
        `expected ${check.shape} matching ${check.expected} from compat.json current ${release.npm}`,
      );
      continue;
    }
    if (match[1] !== check.expected) {
      add(
        problems,
        file,
        lineOf(text, match.index),
        `expected ${check.label} ${check.expected} from compat.json current ${release.npm}, found ${match[1]}`,
      );
    }
  }
}

function workflowTable(text) {
  const heading = text.match(/^## Workflows\s*$/m);
  if (!heading) return { rows: [], headingIndex: 0, end: text.length };
  const start = heading.index + heading[0].length;
  const rest = text.slice(start);
  const next = rest.search(/^## /m);
  const end = next === -1 ? text.length : start + next;
  const section = text.slice(start, end);
  const rows = [];
  for (const match of section.matchAll(/^\| `([^`]+\.yml)`\s*\|/gm)) {
    rows.push({ name: match[1], index: start + match.index });
  }
  return { rows, headingIndex: heading.index, end };
}

function checkWorkflows(root, problems) {
  const file = "AGENTS.md";
  const text = read(root, file);
  const workflowDir = join(root, ".github", "workflows");
  const existing = readdirSync(workflowDir)
    .filter((f) => f.endsWith(".yml"))
    .sort();
  const { rows, headingIndex } = workflowTable(text);
  if (!rows.length && existing.length) {
    add(
      problems,
      file,
      lineOf(text, headingIndex),
      `expected a workflow table row for ${existing[0]} and every other .github/workflows/*.yml file`,
    );
    return;
  }
  const named = new Map(rows.map((r) => [r.name, r]));
  for (const name of existing) {
    if (!named.has(name)) {
      add(
        problems,
        file,
        lineOf(text, headingIndex),
        `expected workflow table row for ${name}; the file exists at .github/workflows/${name}`,
      );
    }
  }
  const existingSet = new Set(existing);
  for (const row of rows) {
    if (!existingSet.has(row.name)) {
      add(
        problems,
        file,
        lineOf(text, row.index),
        `expected no workflow table row for ${row.name}; .github/workflows/${row.name} does not exist`,
      );
    }
  }
}

function checkHandoff(root, release, problems) {
  const file = "docs/maintainers/HANDOFF.md";
  const text = read(root, file);
  const firstSection = text.search(/^## /m);
  const header = firstSection === -1 ? text : text.slice(0, firstSection);
  if (header.includes(release.npm)) return;
  const version = header.match(/0\.1\.0-rc\.\d+/);
  const line = version ? lineOf(text, version.index) : 1;
  const found = version ? `, found ${version[0]}` : "";
  add(
    problems,
    file,
    line,
    `expected header to name current npm version ${release.npm} from compat.json${found}`,
  );
}

export function checkOrientationDocs(root = repoRoot) {
  const problems = [];
  const compatFile = "packages/cli/src/compat.json";
  const compat = JSON.parse(read(root, compatFile));
  const release = currentRelease(compat);
  if (!release) {
    add(
      problems,
      compatFile,
      1,
      `expected a releases entry whose npm version equals current ${compat.current}`,
    );
    return problems;
  }
  checkReadme(root, release, problems);
  checkWorkflows(root, problems);
  checkHandoff(root, release, problems);
  return problems;
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  const problems = checkOrientationDocs();
  if (problems.length) {
    console.error(`orientation docs are stale:\n  ${problems.join("\n  ")}`);
    process.exit(1);
  }
  console.log("orientation docs ok: README pins, HANDOFF header and workflow table current");
}
