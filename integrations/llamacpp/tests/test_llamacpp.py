"""Unit tests against a fake llama-server: a tiny Rust HTTP stub
(tests/fake_llama_server.rs) compiled with `rustc -O` and mapped into
PYLAIR_BINARIES under the real unit names - same spawn path as
production, no network."""

import asyncio
import json
import shutil
import subprocess
import sys
from pathlib import Path

import pylair.proc as proc_mod
import pytest

import pylair_llamacpp as lc
from pylair_llamacpp import client as _client
from pylair_llamacpp.client import _candidates

HERE = Path(__file__).parent


@pytest.fixture(scope="session")
def fake_bins(tmp_path_factory):
    """One compiled stub copied under the three unit names."""
    out_dir = tmp_path_factory.mktemp("fake-llama")
    suffix = ".exe" if sys.platform == "win32" else ""
    subprocess.run(
        [
            "rustc",
            "-O",
            str(HERE / "fake_llama_server.rs"),
            "-o",
            str(out_dir / f"fake{suffix}"),
        ],
        check=True,
    )
    bins = {}
    for name in ("llama-server", "llama-server-vulkan", "llama-server-cuda"):
        p = out_dir / f"{name}{suffix}"
        shutil.copy(out_dir / f"fake{suffix}", p)
        bins[name] = str(p)
    return bins


@pytest.fixture
def units(fake_bins, monkeypatch):
    """Point every unit name at the stub and reset the parse-once cache."""
    monkeypatch.setenv("PYLAIR_BINARIES", json.dumps(fake_bins))
    proc_mod._reset_cache()
    yield fake_bins
    proc_mod._reset_cache()


@pytest.fixture
def model_file(tmp_path):
    p = tmp_path / "model.gguf"
    p.write_bytes(b"fake gguf")
    return p


def cfg(model_file, **kw):
    return lc.LlamaConfig(model=lc.ModelSpec(name="test", path=model_file), **kw)


def run(coro):
    loop = asyncio.new_event_loop()
    try:
        return loop.run_until_complete(coro)
    finally:
        loop.close()


async def _stop():
    await lc.stop()


@pytest.fixture(autouse=True)
def linux_chain(monkeypatch):
    """Force the win/linux vulkan->cpu candidate chain regardless of the
    host OS: on darwin _candidates returns a single unit, so the fallback
    behaviour under test only exists when the chain is injected."""
    real = _client._candidates
    monkeypatch.setattr(
        _client, "_candidates", lambda pref, **kw: real(pref, platform_="linux")
    )


@pytest.fixture(autouse=True)
def cleanup(units):
    yield
    run(_stop())


async def _wait_for(pred, timeout=8.0):
    """status() polling INSIDE the test's own loop - the watchdog task is
    bound to whichever loop called start(), so observing it requires
    staying on that loop."""
    for _ in range(int(timeout * 20)):
        s = await lc.status()
        if pred(s):
            return s
        await asyncio.sleep(0.05)
    return await lc.status()


# ---- variant selection (pure) ------------------------------------------------


def test_candidates_auto_and_overrides():
    assert _candidates("auto", platform_="linux") == [
        ("vulkan", "llama-server-vulkan"),
        ("cpu", "llama-server"),
    ]
    assert _candidates("cpu", platform_="linux") == [("cpu", "llama-server")]
    assert _candidates("vulkan", platform_="windows")[0] == (
        "vulkan",
        "llama-server-vulkan",
    )
    assert _candidates("cuda", platform_="linux") == [
        ("cuda", "llama-server-cuda"),
        ("cpu", "llama-server"),
    ]


def test_candidates_darwin_single_unit_no_probe():
    assert _candidates("auto", platform_="darwin", machine="arm64") == [
        ("metal", "llama-server")
    ]
    assert _candidates("auto", platform_="darwin", machine="x86_64") == [
        ("cpu", "llama-server")
    ]


# ---- lifecycle ---------------------------------------------------------------


def test_start_ready_and_status(model_file):
    async def go():
        try:
            await lc.start(cfg(model_file, variant="cpu"))
            s = await lc.status()
            assert s.state == "ready"
            assert s.variant == "cpu"
            assert s.attempts[0]["result"] == "started"
            assert "startup_ms" in s.attempts[0]
            assert s.error is None
            # The serving port and API key stay internal by design.
            assert not hasattr(s, "port")
            assert "fake: listening" in " | ".join(s.stderr_tail)
        finally:
            await _stop()

    run(go())


def test_lazy_start_on_first_call(model_file, monkeypatch):
    # Lazy start builds the DEFAULT config - point its factory at the
    # local file so no model fetch happens.
    monkeypatch.setattr(_client, "LlamaConfig", lambda: cfg(model_file, variant="cpu"))

    async def go():
        try:
            assert (await lc.status()).state == "stopped"
            out = [t async for t in lc.complete("hi", n_predict=4)]
            assert out == ["Hel", "lo"]
            assert (await lc.status()).state == "ready"
        finally:
            await _stop()

    run(go())


def test_vulkan_falls_back_on_fail_fast(model_file, monkeypatch):
    monkeypatch.setenv("FAKE_LLAMA_EXIT_IF", "llama-server-vulkan")

    async def go():
        try:
            await lc.start(cfg(model_file, variant="auto"))
            s = await lc.status()
            assert s.state == "ready" and s.variant == "cpu"
            results = {a["variant"]: a["result"] for a in s.attempts}
            assert results == {"vulkan": "fail-fast", "cpu": "started"}
            assert "exited rc=7" in s.attempts[0]["error"]
            assert s.attempts[0]["devices"] is not None  # vulkan probed
        finally:
            await _stop()

    run(go())


def test_vulkan_falls_back_on_health_timeout(model_file, monkeypatch):
    monkeypatch.setenv("FAKE_LLAMA_HANG_IF", "llama-server-vulkan")

    async def go():
        try:
            await lc.start(cfg(model_file, variant="auto", health_timeout_s=1.5))
            s = await lc.status()
            assert s.state == "ready" and s.variant == "cpu"
            assert s.attempts[0]["result"] == "fail-fast"
            assert "/health timeout" in s.attempts[0]["error"]
        finally:
            await _stop()

    run(go())


def test_undeclared_unit_records_not_declared(model_file, fake_bins, monkeypatch):
    monkeypatch.setenv(
        "PYLAIR_BINARIES", json.dumps({"llama-server": fake_bins["llama-server"]})
    )
    proc_mod._reset_cache()

    async def go():
        try:
            await lc.start(cfg(model_file, variant="auto"))
            s = await lc.status()
            assert s.state == "ready" and s.variant == "cpu"
            assert s.attempts[0] == {
                "variant": "vulkan",
                "unit": "llama-server-vulkan",
                "result": "not-declared",
            }
        finally:
            await _stop()

    run(go())


def test_all_variants_fail_is_unhealthy(model_file, monkeypatch):
    # The realistic both-fail case: nothing declared at all.
    monkeypatch.setenv("PYLAIR_BINARIES", json.dumps({}))
    proc_mod._reset_cache()

    async def go():
        try:
            with pytest.raises(lc.LlamaCppError, match="could not start"):
                await lc.start(cfg(model_file, variant="auto"))
            s = await lc.status()
            assert s.state == "unhealthy"
            assert {a["result"] for a in s.attempts} == {"not-declared"}
        finally:
            await _stop()

    run(go())


def test_api_key_travels_by_file_never_argv(model_file):
    async def go():
        await lc.start(cfg(model_file, variant="cpu"))
        srv = _client._M.server
        argv = srv.argv(model_file)
        assert "--api-key-file" in argv
        assert srv.api_key not in argv
        assert srv.api_key not in " ".join(argv)
        assert srv.keyfile.read_text().strip() == srv.api_key
        if sys.platform != "win32":
            import stat as stat_mod

            assert stat_mod.S_IMODE(srv.keyfile.stat().st_mode) == 0o600
            assert stat_mod.S_IMODE(srv.keyfile.parent.stat().st_mode) == 0o700
        keydir = srv.keyfile.parent
        assert keydir.exists()
        await lc.stop()
        assert not keydir.exists()  # key material deleted with the dir
        assert (await lc.status()).state == "stopped"

    run(go())


# ---- HTTP behaviour ----------------------------------------------------------


def test_auth_header_and_streaming(model_file, monkeypatch, tmp_path):
    auth_log = tmp_path / "auth.txt"
    monkeypatch.setenv("FAKE_LLAMA_RECORD_AUTH", str(auth_log))

    async def go():
        try:
            await lc.start(cfg(model_file, variant="cpu"))
            out = [t async for t in lc.complete("hi")]
            assert out == ["Hel", "lo"]
            chat_out = [
                t async for t in lc.chat([lc.Message(role="user", content="hi")])
            ]
            assert chat_out == ["Hel", "lo"]
        finally:
            await _stop()

    run(go())
    lines = auth_log.read_text().splitlines()
    assert any(l.startswith("POST /completion auth=Bearer ") for l in lines), lines
    token = lines[0].rsplit("Bearer ", 1)[-1]
    assert len(token) == 32 and all(c in "0123456789abcdef" for c in token)


def test_chat_model_mismatch(model_file):
    async def go():
        try:
            await lc.start(cfg(model_file, variant="cpu"))
            with pytest.raises(lc.LlamaCppError, match="one model"):
                [
                    t
                    async for t in lc.chat(
                        [lc.Message(role="user", content="x")], model="other"
                    )
                ]
        finally:
            await _stop()

    run(go())


def test_cancel_aborts_stream(model_file, monkeypatch):
    monkeypatch.setenv("FAKE_LLAMA_HANG_STREAM", "1")

    async def go():
        try:
            await lc.start(cfg(model_file, variant="cpu"))
            gen = lc.complete("hi")
            assert await gen.__anext__() == "Hel"
            assert await gen.__anext__() == "lo"
            # Third read blocks: the stub stalls before the terminal chunk.
            task = asyncio.ensure_future(gen.__anext__())
            await asyncio.sleep(0.1)
            task.cancel()
            with pytest.raises(asyncio.CancelledError):
                await asyncio.wait_for(task, 5)
            await gen.aclose()
            # Cancellation closed the HTTP stream; the server itself is
            # still healthy (llama-server aborts generation on close).
            assert (await lc.status()).state == "ready"
        finally:
            await _stop()

    run(go())


def test_embeddings(model_file):
    async def go():
        try:
            with pytest.raises(lc.LlamaCppError, match="embeddings"):
                await lc.embeddings(["x"])
            await lc.start(cfg(model_file, variant="cpu", embeddings=True))
            vecs = await lc.embeddings(["a", "b"])
            assert len(vecs) == 2
        finally:
            await _stop()

    run(go())


def test_embeddings_404_when_server_disables(model_file):
    async def go():
        try:
            # embeddings served only when the server started with the flag;
            # start WITHOUT it but call the endpoint path directly: the
            # public API refuses first (config check), so test the server
            # mapping via a direct client call on the running server.
            await lc.start(cfg(model_file, variant="cpu"))
            srv = _client._M.server
            r = await srv.client.post("/embedding", json={"content": ["x"]})
            assert r.status_code == 404
        finally:
            await _stop()

    run(go())


# ---- crash policy ------------------------------------------------------------


def test_crash_restarts_once(model_file, monkeypatch, tmp_path):
    marker = tmp_path / "died-once"
    monkeypatch.setenv("FAKE_LLAMA_DIE_AFTER_MS", "300")
    monkeypatch.setenv("FAKE_LLAMA_DIE_ONCE_FILE", str(marker))

    async def go():
        try:
            await lc.start(cfg(model_file, variant="cpu"))
            assert (await lc.status()).state == "ready"
            # First spawn dies at ~300 ms; the watchdog backs off 1 s and
            # restarts (the marker now exists, so the respawn stays up).
            s = await _wait_for(
                lambda s: (
                    s.state == "ready" and any(a.get("restart") for a in s.attempts)
                ),
                timeout=10,
            )
            results = [a["result"] for a in s.attempts]
            assert results.count("crashed") == 1
            assert results[-1] == "started"
        finally:
            await _stop()

    run(go())


def test_second_crash_is_unhealthy_never_loops(model_file, monkeypatch):
    monkeypatch.setenv("FAKE_LLAMA_DIE_AFTER_MS", "300")

    async def go():
        try:
            await lc.start(cfg(model_file, variant="cpu"))
            assert (await lc.status()).state == "ready"
            s = await _wait_for(lambda s: s.state == "unhealthy", timeout=15)
            results = [a["result"] for a in s.attempts]
            assert results.count("crashed") == 2  # one restart, terminal
            assert "rc=" in (s.error or "")
            with pytest.raises(lc.LlamaCppError, match="unhealthy"):
                [t async for t in lc.complete("x")]
        finally:
            await _stop()

    run(go())


def test_stop_kills_server(model_file):
    async def go():
        await lc.start(cfg(model_file, variant="cpu"))
        p = _client._M.server.p.process
        await lc.stop()
        assert (await lc.status()).state == "stopped"
        # stop() awaited kill_tree's grace - the exit is already in.
        await asyncio.wait_for(p.wait(), 5)
        assert p.returncode is not None

    run(go())
