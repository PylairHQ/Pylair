"""Torch-class packaging probe exposed over the Pylair bridge."""

import time
from typing import Any

from pylair import expose, models

MODEL_NAME = "minilm-l6-v2"
MODEL_REPO = "sentence-transformers/all-MiniLM-L6-v2"
MODEL_REVISION = "1110a243fdf4706b3f48f1d95db1a4f5529b4d41"
MODEL_ALLOW = [
    "*.json",
    "*.txt",
    "1_Pooling/config.json",
    "model.safetensors",
]

models.model_snapshot(
    MODEL_NAME,
    repo=MODEL_REPO,
    revision=MODEL_REVISION,
    allow=MODEL_ALLOW,
)

_embedder: Any = None
_embedder_load_seconds = 0.0


@expose
def hello(name: str = "world") -> str:
    return f"hello, {name} - from python"


def fetch_model():
    """Fetch and verify the pinned snapshot with pylair.models."""
    return models.fetch_snapshot(
        MODEL_NAME,
        repo=MODEL_REPO,
        revision=MODEL_REVISION,
        allow=MODEL_ALLOW,
    )


def _embedder_instance():
    global _embedder, _embedder_load_seconds
    if _embedder is None:
        from sentence_transformers import SentenceTransformer

        started = time.perf_counter()
        _embedder = SentenceTransformer(str(models.path(MODEL_NAME)), device="cpu")
        _embedder_load_seconds = time.perf_counter() - started
    return _embedder


@expose(requires=(MODEL_NAME,))
def embedding_similarity() -> dict:
    """Embed three sentences with the verified snapshot and compare them."""
    import numpy as np
    import torch
    import transformers

    sentences = [
        "A desktop application ships with its own Python runtime.",
        "An installer bundles Python for a desktop app.",
        "The weather forecast calls for rain tomorrow.",
    ]
    model = _embedder_instance()
    started = time.perf_counter()
    embeddings = model.encode(
        sentences,
        convert_to_numpy=True,
        normalize_embeddings=True,
        show_progress_bar=False,
    )
    encode_seconds = time.perf_counter() - started
    matrix = embeddings @ embeddings.T
    return {
        "sentences": sentences,
        "similarity": float(matrix[0, 1]),
        "dissimilarity": float(matrix[0, 2]),
        "embedding_shape": list(embeddings.shape),
        "torch_version": torch.__version__,
        "transformers_version": transformers.__version__,
        "numpy_version": np.__version__,
        "model_load_seconds": round(_embedder_load_seconds, 6),
        "encode_seconds": round(encode_seconds, 6),
    }
