"""pylair-llamacpp - bundled local inference via llama.cpp (0016).

Never a dependency of pylair core; apps opt in via their own deps plus
the unit presets in their pyproject, and @expose these helpers
themselves. See integrations/llamacpp/README.md.
"""

from .client import (
    COMPONENT,
    DEFAULT_MODEL_NAME,
    LlamaConfig,
    LlamaCppError,
    LlamaStatus,
    Message,
    ModelSpec,
    chat,
    complete,
    embeddings,
    start,
    status,
    stop,
)

__all__ = [
    "COMPONENT",
    "DEFAULT_MODEL_NAME",
    "LlamaConfig",
    "LlamaCppError",
    "LlamaStatus",
    "Message",
    "ModelSpec",
    "chat",
    "complete",
    "embeddings",
    "start",
    "status",
    "stop",
]
