import { useEffect, useRef, useState } from "react";
import { health, isCancelled } from "@pylair/client";
import { llama_status, prepare, send_chat, stop_server } from "./api.generated";

interface Msg {
  role: "user" | "assistant";
  content: string;
}

interface ServerInfo {
  state: string;
  variant: string | null;
  model: string;
  error: string | null;
  stderr_tail: string[];
}

const VARIANT_LABEL: Record<string, string> = {
  metal: "Metal",
  vulkan: "Vulkan",
  cpu: "CPU",
  cuda: "CUDA",
};

const mono: React.CSSProperties = { fontFamily: "ui-monospace, Consolas, monospace" };

export default function App() {
  const [messages, setMessages] = useState<Msg[]>([]);
  const [input, setInput] = useState("");
  const [server, setServer] = useState<ServerInfo | null>(null);
  const [progress, setProgress] = useState<number | null>(null);
  const [detail, setDetail] = useState<string | null>(null);
  const [streaming, setStreaming] = useState(false);
  const [sendError, setSendError] = useState("");
  const cancel = useRef<AbortController | null>(null);
  const bottom = useRef<HTMLDivElement | null>(null);
  const ready = server?.state === "ready";

  // Start the backend as soon as the window opens: the model download
  // (first run only) overlaps the user reading the welcome screen.
  useEffect(() => {
    let dead = false;
    const tick = async () => {
      try {
        const snap = await health();
        const comps = snap.app?.components ?? {};
        // The model reports under its own name with byte progress;
        // llama-server is the server itself. Any other loading
        // component here is the model download.
        const model = Object.entries(comps).find(
          ([name, c]) => name !== "llama-server" && c.phase === "loading",
        );
        if (!dead) {
          setProgress(model ? model[1].progress : null);
          setDetail(model ? model[1].detail : null);
        }
      } catch {
        // health() rejecting means the host predates app readiness -
        // the bar falls back to indeterminate.
      }
      try {
        const s = (await llama_status()) as ServerInfo;
        if (!dead) setServer(s);
      } catch {
        // runtime restarting; the next tick retries
      }
    };
    prepare()
      .then((s) => !dead && setServer(s as ServerInfo))
      .catch((e) => !dead && setSendError(String(e instanceof Error ? e.message : e)));
    const id = setInterval(() => void tick(), 500);
    void tick();
    return () => {
      dead = true;
      clearInterval(id);
    };
  }, []);

  useEffect(() => {
    bottom.current?.scrollIntoView({ behavior: "smooth" });
  }, [messages]);

  const send = async () => {
    const text = input.trim();
    if (!text || streaming || !ready) return;
    const history = [...messages, { role: "user" as const, content: text }];
    setMessages([...history, { role: "assistant", content: "" }]);
    setInput("");
    setSendError("");
    setStreaming(true);
    const ctrl = new AbortController();
    cancel.current = ctrl;
    const wire = history.map((m) => ({ role: m.role, content: m.content }));
    try {
      for await (const delta of send_chat(wire, { signal: ctrl.signal })) {
        setMessages((ms) => {
          const copy = [...ms];
          copy[copy.length - 1] = {
            role: "assistant",
            content: copy[copy.length - 1].content + delta,
          };
          return copy;
        });
      }
    } catch (e) {
      if (!isCancelled(e)) setSendError(e instanceof Error ? e.message : String(e));
    } finally {
      setStreaming(false);
      cancel.current = null;
    }
  };

  const retry = async () => {
    setSendError("");
    await stop_server();
    try {
      setServer((await prepare()) as ServerInfo);
    } catch (e) {
      setSendError(e instanceof Error ? e.message : String(e));
    }
  };

  // Preparing screen: model download progress (first run), then server
  // startup. The unhealthy state gets the stderr tail and a Retry.
  if (!ready) {
    const unhealthy = server?.state === "unhealthy";
    return (
      <main style={{ fontFamily: "system-ui", padding: 32, maxWidth: 640, margin: "0 auto" }}>
        <h1 style={{ fontSize: 22 }}>Local chat</h1>
        {unhealthy ? (
          <section>
            <p style={{ color: "#b00020" }}>
              The inference server stopped unexpectedly{server?.error ? `: ${server.error}` : "."}
            </p>
            {server?.stderr_tail?.length ? (
              <pre
                style={{
                  ...mono,
                  background: "#f4f4f4",
                  padding: 12,
                  fontSize: 12,
                  whiteSpace: "pre-wrap",
                }}
              >
                {server.stderr_tail.join("\n")}
              </pre>
            ) : null}
            <button onClick={() => void retry()}>Retry</button>
          </section>
        ) : (
          <section>
            <p>
              {detail
                ? "Downloading the model - this happens once, and everything stays on this machine."
                : "Preparing the inference server..."}
            </p>
            <div style={{ background: "#e8e8e8", borderRadius: 4, height: 10, overflow: "hidden" }}>
              <div
                style={{
                  height: "100%",
                  borderRadius: 4,
                  background: "#3a6ea5",
                  transition: "width 0.3s",
                  width: progress != null ? `${Math.round(progress * 100)}%` : "15%",
                }}
              />
            </div>
            <p>
              <small>
                {detail ??
                  (server?.state === "starting" ? "model ready, starting the server" : "connecting")}
              </small>
            </p>
            {sendError ? <p style={{ color: "#b00020" }}>{sendError}</p> : null}
          </section>
        )}
      </main>
    );
  }

  return (
    <main
      style={{
        fontFamily: "system-ui",
        display: "flex",
        flexDirection: "column",
        height: "100vh",
        margin: 0,
      }}
    >
      <div style={{ flex: 1, overflowY: "auto", padding: "16px 24px" }}>
        {messages.length === 0 ? (
          <p style={{ color: "#666" }}>
            Ask anything. The model runs entirely on this machine - no account, no network.
          </p>
        ) : null}
        {messages.map((m, i) => (
          <div key={i} style={{ marginBottom: 12, textAlign: m.role === "user" ? "right" : "left" }}>
            <span
              style={{
                display: "inline-block",
                maxWidth: "80%",
                textAlign: "left",
                whiteSpace: "pre-wrap",
                padding: "8px 12px",
                borderRadius: 10,
                background: m.role === "user" ? "#dbeafe" : "#f1f1f1",
              }}
            >
              {m.content}
              {m.role === "assistant" && streaming && i === messages.length - 1 ? "|" : ""}
            </span>
          </div>
        ))}
        <div ref={bottom} />
      </div>
      {sendError ? (
        <div style={{ padding: "0 24px", color: "#b00020" }}>
          <small>{sendError}</small>
        </div>
      ) : null}
      <div style={{ padding: "8px 24px", borderTop: "1px solid #e5e5e5" }}>
        <div style={{ display: "flex", gap: 8 }}>
          <textarea
            value={input}
            rows={2}
            style={{ flex: 1, resize: "none", padding: 8, fontFamily: "inherit" }}
            placeholder="Type a message (Enter to send, Shift+Enter for a newline)"
            onChange={(e) => setInput(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Enter" && !e.shiftKey) {
                e.preventDefault();
                void send();
              }
            }}
          />
          {streaming ? (
            <button onClick={() => cancel.current?.abort()} style={{ alignSelf: "center" }}>
              Stop
            </button>
          ) : (
            <button
              onClick={() => void send()}
              disabled={!input.trim()}
              style={{ alignSelf: "center" }}
            >
              Send
            </button>
          )}
        </div>
        <small style={{ color: "#888" }}>
          {VARIANT_LABEL[server?.variant ?? ""] ?? server?.variant ?? "?"} | {server?.model}
        </small>
      </div>
    </main>
  );
}
