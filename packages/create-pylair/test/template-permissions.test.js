import { test } from "node:test";
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

/* Every `pylair:*` permission a template capability file names must exist
 * in the PUBLISHED crate the scaffold pins - not the workspace crate.
 * Pack-mode registry acceptance scaffolds this repo's templates but
 * resolves the pinned crate version from the live registry, so a template
 * that references a permission added after that version was published
 * fails the build on main (the rc.29 diagnostics lesson, #241).
 *
 * Registry versions are immutable and the publish workflow tags the
 * released commit (`tauri-plugin-pylair-v<version>`), so the pinned
 * crate's permission set is readable exactly: the permission TOMLs at the
 * tag. The pinned version comes from the SAME vendored compat.json the
 * scaffolder derives its pins from, so this test cannot drift from what
 * a scaffolded app actually resolves. The tag is fetched on demand -
 * CI checkouts are shallow and carry no tags.
 */

const PKG = fileURLToPath(new URL("..", import.meta.url));
const TEMPLATES = join(PKG, "templates");

function git(args) {
  return execFileSync("git", args, { cwd: PKG, encoding: "utf8" });
}

function ensureTag(tag) {
  try {
    git(["cat-file", "-e", tag]);
    return;
  } catch {
    // Shallow checkouts carry no tags; fetch just this one (depth 1 is
    // enough - the permission check reads only that commit's tree).
  }
  try {
    git(["fetch", "--depth", "1", "origin", `refs/tags/${tag}:refs/tags/${tag}`]);
  } catch (e) {
    throw new Error(
      `the pinned crate's release tag ${tag} is missing locally and could not be fetched ` +
        `(offline?): the template-permission check needs it to prove the published crate ` +
        `defines every permission the templates name. Cause: ${String(e.message ?? e).split("\n")[0]}`,
    );
  }
}

/** The permission identifiers the crate defined at the tagged release. */
function permissionsAtTag(tag) {
  // The `:/` pathspec is repository-root relative: git interprets plain
  // pathspecs against the cwd, and tests run from the package directory.
  const out = git([
    "grep",
    "-h",
    "identifier = ",
    tag,
    "--",
    ":/crates/tauri-plugin-pylair/permissions/",
  ]);
  const ids = new Set();
  for (const line of out.split("\n")) {
    const m = line.match(/identifier = "([^"]+)"/);
    if (m) ids.add(m[1]);
  }
  assert.ok(ids.size > 10, `expected many permissions at ${tag}, got ${ids.size} - the grep is broken`);
  // The default permission set carries no identifier line of its own; it
  // exists wherever permissions/default.toml declares the [default] table.
  const def = git(["show", `${tag}:crates/tauri-plugin-pylair/permissions/default.toml`]);
  if (/^\[default\]/m.test(def)) ids.add("default");
  return ids;
}

/** The `pylair:` permission identifiers a template capability file names. */
function templatePylairPermissions(template) {
  const cap = JSON.parse(
    readFileSync(join(TEMPLATES, template, "src-tauri", "capabilities", "default.json"), "utf8"),
  );
  const out = [];
  for (const entry of cap.permissions ?? []) {
    const id = typeof entry === "string" ? entry : entry?.identifier;
    if (typeof id === "string" && id.startsWith("pylair:")) out.push(id.slice("pylair:".length));
  }
  return out;
}

const compat = JSON.parse(readFileSync(join(PKG, "src", "compat.json"), "utf8"));
const current = compat.releases.find((r) => r.npm === compat.current);
const tag = `tauri-plugin-pylair-v${current.crate}`;

for (const template of ["default", "wrap"]) {
  test(`${template} template names only permissions the pinned published crate ${current.crate} defines`, () => {
    ensureTag(tag);
    const published = permissionsAtTag(tag);
    const missing = templatePylairPermissions(template).filter((p) => !published.has(p));
    assert.deepEqual(
      missing,
      [],
      `the ${template} template references permissions absent from published crate ` +
        `${current.crate} (tag ${tag}). Pack-mode acceptance builds templates against the ` +
        `published crate, so template wiring that depends on an unpublished crate feature ` +
        `must wait for the pins PR (docs/maintainers/HANDOFF.md, standing rules).`,
    );
  });
}
