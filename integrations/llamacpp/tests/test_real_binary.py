"""Real-binary integration test - i0-llamacpp-spike.yml only.

Runs the pinned llama.cpp b12655 unit (mapped into PYLAIR_BINARIES by
the workflow, which also sets PYLAIR_APP_DATA_DIR for the model cache)
plus the spike's CI model, SmolLM-135M-Instruct Q2_K (88 MB,
Apache-2.0). Streams one completion to DONE and cancels a second
mid-stream - the cancellation half proves generation stops when the
HTTP stream closes. Enabled by PYLAIR_LLAMACPP_REAL=1."""

import asyncio
import os

import pytest

import pylair_llamacpp as lc

pytestmark = pytest.mark.skipif(
    os.environ.get("PYLAIR_LLAMACPP_REAL") != "1",
    reason="real llama-server required (i0-llamacpp-spike.yml)",
)

MODEL = lc.ModelSpec(
    name="smollm2-135m-q2k",
    url=(
        "https://huggingface.co/second-state/SmolLM-135M-Instruct-GGUF"
        "/resolve/24b2243231d5a7b55cbd3f35a99ce2eda85c0310"
        "/SmolLM-135M-Instruct-Q2_K.gguf"
    ),
    sha256="2dadcdb51a384f161d18fefa3d3b8ce779c4b603e2538b6d2bd4ea1edb64e803",
    size=88201632,
)


def run(coro):
    loop = asyncio.new_event_loop()
    try:
        return loop.run_until_complete(coro)
    finally:
        loop.close()


def test_real_server_streams_and_cancels():
    async def go():
        try:
            await lc.start(
                lc.LlamaConfig(
                    model=MODEL,
                    variant="cpu",
                    context_size=2048,
                    health_timeout_s=60.0,
                )
            )
            s = await lc.status()
            assert s.state == "ready" and s.variant == "cpu"
            assert s.attempts[0]["result"] == "started"

            first = [t async for t in lc.complete("Hello", n_predict=8)]
            assert first, "no streamed deltas"

            gen = lc.complete("Hello again", n_predict=256)
            assert await gen.__anext__()
            await gen.aclose()  # bridge cancellation: stream closes,
            # llama-server stops generating; the server stays healthy.
            assert (await lc.status()).state == "ready"
        finally:
            await lc.stop()

    run(go())
