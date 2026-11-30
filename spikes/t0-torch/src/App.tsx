import { useState } from "react";
import { call } from "@pylair/client";

type SimilarityReport = {
  similarity: number;
  dissimilarity: number;
  torch_version: string;
  transformers_version: string;
  numpy_version: string;
  embedding_shape: number[];
  model_load_seconds: number;
  encode_seconds: number;
};

export default function App() {
  const [report, setReport] = useState<SimilarityReport | null>(null);
  const [note, setNote] = useState("not run");
  const [busy, setBusy] = useState(false);

  const run = async () => {
    setBusy(true);
    setNote("waiting for the model and runtime");
    try {
      setReport(await call<SimilarityReport>("embedding_similarity"));
      setNote("finished");
    } catch (e) {
      setNote(`error: ${e instanceof Error ? e.message : String(e)}`);
    } finally {
      setBusy(false);
    }
  };

  return (
    <main style={{ fontFamily: "system-ui", padding: 32, maxWidth: 760 }}>
      <h1>Torch packaging spike</h1>
      <p>
        This app downloads a pinned MiniLM snapshot with the model manager,
        embeds three sentences on CPU, and returns their cosine similarities.
      </p>
      <button onClick={() => void run()} disabled={busy}>
        Compute embedding similarity
      </button>
      <p>{note}</p>
      {report && (
        <pre style={{ background: "#f5f5f5", padding: 12, whiteSpace: "pre-wrap" }}>
          {JSON.stringify(report, null, 2)}
        </pre>
      )}
    </main>
  );
}
