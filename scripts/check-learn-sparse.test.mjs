import { test } from "node:test";
import assert from "node:assert/strict";
import { cloneArgs, firstNonEmpty, resolveRef, resolveSha } from "./check-learn-sparse.mjs";

test("pull_request shape: the head branch wins over the merge ref name", () => {
  // On pull_request events GITHUB_REF_NAME is "<number>/merge" - cloning
  // it would not match the documented command shape, so GITHUB_HEAD_REF
  // must take precedence.
  const env = { GITHUB_HEAD_REF: "feat/learn-rework", GITHUB_REF_NAME: "242/merge" };
  assert.equal(resolveRef(env, ""), "feat/learn-rework");
});

test("push shape: an empty GITHUB_HEAD_REF falls through to GITHUB_REF_NAME", () => {
  // The regression that turned every main push red: GitHub sets
  // GITHUB_HEAD_REF to the EMPTY string on push events, and a `??` chain
  // does not fall through empty strings - the clone got `--branch ""`.
  const env = { GITHUB_HEAD_REF: "", GITHUB_REF_NAME: "main", GITHUB_SHA: "abc123" };
  assert.equal(resolveRef(env, ""), "main");
  assert.equal(resolveRef({ GITHUB_REF_NAME: "main" }, ""), "main");
});

test("local shape: no CI variables means the local branch, then main", () => {
  assert.equal(resolveRef({}, "feat/my-branch"), "feat/my-branch");
  assert.equal(resolveRef({}, ""), "main");
  assert.equal(resolveRef({ GITHUB_HEAD_REF: "", GITHUB_REF_NAME: "" }, "  "), "main");
});

test("the explicit override beats every other source", () => {
  const env = { LEARN_SPARSE_REF: "detached-check", GITHUB_HEAD_REF: "pr-branch" };
  assert.equal(resolveRef(env, "local-branch"), "detached-check");
});

test("firstNonEmpty treats missing, empty and whitespace as unset", () => {
  assert.equal(firstNonEmpty(undefined, "", "   ", "x"), "x");
  assert.equal(firstNonEmpty("", ""), undefined);
  assert.equal(firstNonEmpty(42, "x"), "x", "non-strings never win");
});

test("resolveSha picks the exact commit, override first", () => {
  assert.equal(resolveSha({ GITHUB_SHA: "abc" }), "abc");
  assert.equal(resolveSha({ LEARN_SPARSE_SHA: "def", GITHUB_SHA: "abc" }), "def");
  assert.equal(resolveSha({ LEARN_SPARSE_SHA: "", GITHUB_SHA: "" }), undefined);
  assert.equal(resolveSha({}), undefined);
});

test("cloneArgs matches the documented command on main, branches otherwise", () => {
  const main = cloneArgs("https://example/repo.git", "/tmp/co", "main");
  assert.ok(!main.includes("--branch"), "main clones verbatim, as documented");
  assert.deepEqual(main.slice(-2), ["https://example/repo.git", "/tmp/co"]);
  const pr = cloneArgs("https://example/repo.git", "/tmp/co", "feat/x");
  assert.deepEqual(pr.slice(5, 7), ["--branch", "feat/x"]);
  // The regression shape: no shape may ever produce `--branch ""` or a
  // missing ref argument - the url must never follow --branch directly.
  for (const args of [main, pr]) {
    const i = args.indexOf("--branch");
    if (i !== -1) assert.ok(args[i + 1] && args[i + 1] !== args[args.length - 2]);
  }
});
