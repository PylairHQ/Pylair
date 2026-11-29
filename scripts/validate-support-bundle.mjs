#!/usr/bin/env node
// Validate the decision-0015 support-bundle shape in acceptance legs.
// Usage: node scripts/validate-support-bundle.mjs <bundle.json> [--hidden|--live]
import { readFileSync } from "node:fs";

const [file, mode = "--live"] = process.argv.slice(2);
if (!file || !["--hidden", "--live"].includes(mode)) {
  console.error("usage: validate-support-bundle.mjs <bundle.json> [--hidden|--live]");
  process.exit(2);
}
let doc;
try {
  doc = JSON.parse(readFileSync(file, "utf8"));
} catch (e) {
  console.error(`support bundle is not valid JSON: ${e.message}`);
  process.exit(1);
}
const fail = (msg) => {
  console.error(`support bundle shape invalid: ${msg}`);
  process.exit(1);
};
if (doc.schema !== 1) fail(`schema ${JSON.stringify(doc.schema)}`);
if (typeof doc.created_at !== "string" || !doc.created_at.endsWith("Z")) fail("created_at");
for (const key of ["name", "version", "identifier"])
  if (typeof doc.app?.[key] !== "string" || doc.app[key].length === 0) fail(`app.${key}`);
for (const key of ["npm", "crate", "python"])
  if (!(key in (doc.pylair ?? {}))) fail(`pylair.${key} missing`);
for (const key of ["os", "arch", "version"])
  if (typeof doc.os?.[key] !== "string" || doc.os[key].length === 0) fail(`os.${key}`);
if (!Array.isArray(doc.events)) fail("events is not an array");
for (const [i, event] of doc.events.entries())
  if (event === null || typeof event !== "object" || Array.isArray(event)) fail(`events[${i}] is not an object`);
if (typeof doc.redaction?.stderr !== "string") fail("redaction.stderr");
if (typeof doc.redaction?.rules !== "number") fail("redaction.rules");
if (mode === "--hidden" && doc.health !== null) fail("hidden health is not null");
if (mode === "--live" && (doc.health === null || typeof doc.health !== "object" || Array.isArray(doc.health)))
  fail("live health is not an object");
console.log(`support bundle shape ok (${mode}): ${file}`);
