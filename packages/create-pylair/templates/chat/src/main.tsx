import { createRoot } from "react-dom/client";
import { invoke } from "@tauri-apps/api/core";
import App from "./App";
import { llamaStatus, prepare, sendChat } from "./api.generated";

createRoot(document.getElementById("root")!).render(<App />);

// Installed-app self-test (the acceptance legs run the installer output
// with PYLAIR_SELF_TEST_WEBVIEW=1, which makes the plugin set the flag
// and arms the report command): prepare the server - with whatever model
// the documented CHAT_MODEL_* override selects - then stream one real
// completion through the same exposed functions the UI uses. The verdict
// line is what CI greps. In normal runs this is a no-op.
async function selfTest() {
  const checks: Record<string, string> = {};
  let ok = true;
  try {
    const t0 = Date.now();
    const s = await prepare();
    const readyMs = Date.now() - t0;
    checks["prepare"] =
      s.state === "ready" ? `ok (ready in ${readyMs} ms incl. model download)` : `state ${s.state}`;
    const deltas: string[] = [];
    let firstTokenMs = -1;
    const t1 = Date.now();
    for await (const d of sendChat([{ role: "user", content: "Say hello in one word." }])) {
      if (firstTokenMs < 0) firstTokenMs = Date.now() - t1;
      deltas.push(d);
    }
    const text = deltas.join("");
    checks["completion"] =
      text.length > 0 ? `ok (first token ${firstTokenMs} ms)` : "no streamed deltas";
    const after = await llamaStatus();
    checks["server"] = after.state === "ready" ? `ok (${after.variant})` : `state ${after.state}`;
  } catch (e) {
    checks["error"] = e instanceof Error ? e.message : String(e);
  }
  for (const v of Object.values(checks)) if (!v.startsWith("ok")) ok = false;
  await invoke("plugin:pylair|python_selftest_report", { result: { ok, checks } });
}

if ((globalThis as { __PYLAIR_SELF_TEST__?: boolean }).__PYLAIR_SELF_TEST__) {
  void selfTest();
}
