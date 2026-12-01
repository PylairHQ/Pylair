"""Chat backend - thin @expose wrappers over pylair_llamacpp.

The inference lifecycle (server spawn, variant fallback, crash policy,
model download + verification) lives in the package; this module only
chooses the model and forwards calls. The first `send_chat` starts the
server lazily if `prepare` was never called.

Model override (documented in README.md): set CHAT_MODEL_URL plus
CHAT_MODEL_SHA256 (and optionally CHAT_MODEL_NAME / CHAT_MODEL_SIZE)
before launching the app to run a different GGUF. This is how CI points
the installed app at a tiny model - the same knob a user has.
"""

import os
from collections.abc import AsyncIterator
from typing import TypedDict

from pylair import expose
from pylair_llamacpp import LlamaConfig, Message, ModelSpec, chat, start, status, stop


class ServerInfo(TypedDict):
    """What the status line and error panel render. TypedDict so codegen
    emits the exact interface instead of Record<string, unknown>."""

    state: str
    variant: str | None
    model: str
    error: str | None
    stderr_tail: list[str]


class ChatMessage(TypedDict):
    role: str
    content: str


def _config() -> LlamaConfig | None:
    """None means the package default model (Qwen2.5-1.5B Q4_K_M);
    CHAT_MODEL_URL swaps in any pinned GGUF."""
    url = os.environ.get("CHAT_MODEL_URL")
    if not url:
        return None
    sha = os.environ.get("CHAT_MODEL_SHA256")
    if not sha:
        raise RuntimeError("CHAT_MODEL_URL requires CHAT_MODEL_SHA256")
    size_raw = os.environ.get("CHAT_MODEL_SIZE")
    return LlamaConfig(
        model=ModelSpec(
            name=os.environ.get("CHAT_MODEL_NAME", "custom-model"),
            url=url,
            sha256=sha,
            size=int(size_raw) if size_raw else None,
        )
    )


@expose
async def prepare() -> ServerInfo:
    """Start the server now (downloading the model on first run) instead
    of lazily on the first message. Progress surfaces through the model's
    readiness component, which the UI renders as the download bar."""
    await start(_config())
    return await llama_status()


@expose
async def llama_status() -> ServerInfo:
    """Server state for the status line and the unhealthy error panel."""
    s = await status()
    return {
        "state": s.state,
        "variant": s.variant,
        "model": s.model,
        "error": s.error,
        "stderr_tail": s.stderr_tail[-20:],
    }


@expose
async def send_chat(messages: list[ChatMessage]) -> AsyncIterator[str]:
    """Stream the assistant reply for the conversation so far, one delta
    at a time. Cancelling the bridge call stops generation."""
    if (await status()).state == "stopped":
        await start(_config())
    async for delta in chat(
        [Message(role=m["role"], content=m["content"]) for m in messages]
    ):
        yield delta


@expose
async def stop_server() -> None:
    """Retry path for the unhealthy state: stop, so the next send_chat
    cold-starts a fresh server."""
    await stop()
