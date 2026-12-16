# Ideas (not in v0.1 scope)

Parking lot for ideas that come up during development. Do not implement
from this file — promote to a milestone or a decision doc first.

- PyInstaller as an opt-in alternative packaging backend
  (evaluate after M0 findings; docs/maintainers/PROJECT_BRIEF.md section 4).
- Bundled inference runtime (llama.cpp or similar) instead of requiring
  external Ollama — owner question, section 12.
- Unix socket / Windows named pipe transport behind the transport trait.
- Svelte template (`packages/create-pylair/templates/svelte-ts`).
- Snapshot xet protocol / chunk-level dedup for Hugging Face transfers
  (decision 0013 §8: verification by `lfs.oid` sha256 is backend-independent;
  the xet chunk API is bandwidth optimization).
- Snapshot cross-revision file reuse: unchanged shards are re-downloaded in
  v1; the content-addressed layout makes reuse a safe later addition
  (decision 0013 §8).
- Per-file parallel range download within one snapshot file (parallelism is
  across files today).
- Shared-machine model caches across apps (per-app data dir only, as in 0009).
- Dataset repos in `pylair.models` snapshots (the `datasets/` API shape
  differs; model repos only in v1).
- Loading snapshots into inference frameworks (torch/transformers/llama.cpp)
  behind a helper API — `pylair.models` ends at a verified directory path.
- Sidecar trees whose ROOT exits before the cancel are invisible to the
  per-task registry on every platform (the registry discards exited
  children), so their survivors leak regardless of the tree-kill
  mechanism. Windows could close it now: per-spawn Job Objects
  (decision 0017) track membership independent of the root's death, so
  keeping the job in the per-task registry and terminating it on cancel
  would cover the shape. POSIX cannot safely follow: a dead leader's
  process-group id is recyclable, so a late killpg could hit an
  unrelated group. Also still open on Windows: the wrap-mode launcher's
  server-tree kill still uses `taskkill /T` — same `_winjob` treatment
  applies there.
- Doctor Versions: probe the Tauri pair and flag minor skew. Today
  `packages/cli/src/versions.ts` reads only the four Pylair components
  (`@pylair/client`, `@pylair/cli`, `tauri-plugin-pylair`, `pylair`), so it
  cannot flag an app on crate rc.29 with `@tauri-apps/*` 2.12 (or the
  reverse); the crate floor and Tauri's own CLI cover it with build-time
  errors instead. `probeNpm` already takes the package name, but
  `probeCrate` is hardcoded to `tauri-plugin-pylair` and would need the
  same treatment, and compat.json release entries would need to carry the
  expected Tauri minor for the verdict logic to judge the pairing
  (documented in docs/maintainers/HANDOFF.md, Tauri 2.13 upgrade section).
- Harden the NSIS update-acceptance scenario c probe: it still waits on the
  fixture's lossy boot-line count, the flake class scenario e already fixed
  by switching to product evidence (boots/*.json / update.state). Scenario c
  needs the same treatment for the restored-v2 boot (observed as a 300s
  timeout flake in PR #212's CI).
- Deliberate major dependency upgrades now available, each as its own PR:
  TypeScript 7; Vite 8 together with plugin-react 6; ureq 3; sha2 0.11;
  base64 0.23; windows-sys 0.61.
