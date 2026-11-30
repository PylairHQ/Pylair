import { call, stream, isCancelled, state, onApp } from "@pylair/client";
import { invoke } from "@tauri-apps/api/core";
import { getCurrentWebview } from "@tauri-apps/api/webview";

declare global {
  interface Window {
    __PYLAIR_SELF_TEST__?: boolean;
  }
}

const statusEl = document.getElementById("status")!;
const outEl = document.getElementById("out")!;
const form = document.getElementById("f") as HTMLFormElement;
const promptInput = document.getElementById("prompt") as HTMLInputElement;

interface LlamaStatus {
  state: string;
  variant?: string;
  unit?: string;
  model?: string;
  startup_ms?: number;
  attempts: Array<Record<string, unknown>>;
}

function renderStatus(s: LlamaStatus): void {
  statusEl.textContent =
    s.state === "ready"
      ? `${s.variant} (${s.unit}) - pret en ${s.startup_ms} ms`
      : `llama-server: ${s.state}`;
}

async function refreshStatus(): Promise<LlamaStatus> {
  const s = (await call("llama_status")) as LlamaStatus;
  renderStatus(s);
  return s;
}

form.addEventListener("submit", async (e) => {
  e.preventDefault();
  outEl.textContent = "";
  try {
    for await (const chunk of stream("llama_complete", {
      prompt: promptInput.value,
      max_tokens: 32,
    })) {
      outEl.textContent += chunk;
    }
  } catch (err) {
    outEl.textContent += `\n[${isCancelled(err) ? "annule" : String(err)}]`;
  }
});

void onApp((c) => {
  if (c.name === "llama-server") void refreshStatus();
});
void state().then(() => refreshStatus().catch(() => {}));

// ---- self-test installe (PYLAIR_SELF_TEST_WEBVIEW) --------------------------

const sleep = (ms: number) => new Promise<void>((r) => setTimeout(r, ms));

async function selfTest(): Promise<void> {
  const checks: Record<string, string> = {};
  const measurements: Record<string, unknown> = {};
  let ok = true;
  try {
    const t0 = Date.now();
    let st = await refreshStatus();
    while (st.state === "starting" && Date.now() - t0 < 240_000) {
      await sleep(1000);
      st = await refreshStatus();
    }
    if (st.state !== "ready")
      throw new Error(`backend non pret: ${JSON.stringify(st.attempts)}`);
    measurements.server = st;
    checks["server-ready"] = `${st.variant} (${st.unit}) en ${st.startup_ms} ms`;

    const t1 = performance.now();
    let first = -1;
    let chunks = 0;
    let text = "";
    for await (const c of stream("llama_complete", {
      prompt: "Hello",
      max_tokens: 16,
    })) {
      if (first < 0) first = performance.now() - t1;
      chunks++;
      text += c as string;
    }
    if (!chunks) throw new Error("stream termine sans chunk");
    measurements.first_token_ms = Math.round(first);
    measurements.chunks = chunks;
    checks["stream"] = `${chunks} chunks, 1er token ${Math.round(first)} ms`;

    const ctrl = new AbortController();
    let cancelled = false;
    try {
      for await (const _ of stream(
        "llama_complete",
        { prompt: "x", max_tokens: 200 },
        { signal: ctrl.signal },
      )) {
        ctrl.abort();
      }
    } catch (e) {
      cancelled = isCancelled(e);
    }
    checks["cancel"] = cancelled ? "ok" : "FAIL: annulation non vue";
    if (!cancelled) ok = false;
  } catch (e) {
    checks["fatal"] = `FAIL: ${e instanceof Error ? e.message : e}`;
    ok = false;
  }
  await invoke("plugin:pylair|python_selftest_report", {
    result: { ok, checks, measurements },
  });
}

if (
  window.__PYLAIR_SELF_TEST__ &&
  getCurrentWebview().label === "main"
) {
  void selfTest();
}
