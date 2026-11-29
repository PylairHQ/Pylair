"""Diagnostics stderr attribution and lossy-lane protocol tests."""

import queue
import time

from pylair import _diag
from pylair import _protocol as proto
from pylair._server import _BoundedOut
from test_protocol import call, grant


def advertise(runtime) -> None:
    runtime.recv()  # hello
    runtime.send(proto.notification("host.capabilities", {"diag_stderr": True}))


def collect(runtime, rid: int, want_diag=None, timeout: float = 10.0) -> list[dict]:
    """Collect until the call terminal and the wanted diagnostics exist."""
    end = time.monotonic() + timeout
    msgs: list[dict] = []
    terminal_seen = False
    while time.monotonic() < end:
        try:
            msg = runtime.recv(timeout=max(0.05, end - time.monotonic()))
        except queue.Empty:
            break
        msgs.append(msg)
        terminal_seen = terminal_seen or msg.get("id") == rid
        if terminal_seen and (want_diag is None or want_diag(msgs)):
            return msgs
    raise AssertionError(f"missing terminal/diagnostic for {rid}: {msgs!r}")


def diag_lines(msgs: list[dict], rid: int | None = None) -> list[dict]:
    out = []
    for msg in msgs:
        if msg.get("method") != "diag.stderr":
            continue
        params = msg.get("params", {})
        if rid is None or params.get("call_id") == rid:
            out.append(params)
    return out


def test_inline_async_sync_stream_and_cancel_have_certain_attribution(runtime):
    advertise(runtime)

    runtime.send(call(1, "async_print", task=1, input={"text": "one"}, stream=False))
    msgs = collect(runtime, 1, lambda m: diag_lines(m, 1))
    assert diag_lines(msgs, 1)[0]["line"] == "async print: one"

    runtime.send(
        call(2, "print_then_answer", task=2, input={"text": "two"}, stream=False)
    )
    msgs = collect(runtime, 2, lambda m: diag_lines(m, 2))
    assert diag_lines(msgs, 2)[0]["line"] == "print: two"

    runtime.send(call(3, "stream_print", task=3, input={"text": "three"}, stream=True))
    runtime.send(grant(3, 2))
    msgs = collect(runtime, 3, lambda m: diag_lines(m, 3))
    assert diag_lines(msgs, 3)[0]["line"] == "stream print: three"

    runtime.send(
        call(4, "cancel_print_sleep", task=4, input={"text": "four"}, stream=False)
    )
    started = runtime.recv_until(
        lambda m: (
            m.get("method") == "diag.stderr" and m.get("params", {}).get("call_id") == 4
        )
    )
    assert started["params"]["line"] == "cancel print: four"
    runtime.send(proto.request(44, "cancel", {"task": 4}))
    terminal = runtime.recv_until(lambda m: m.get("id") == 4)
    assert terminal["error"]["code"] == proto.TASK_CANCELLED


def test_isolated_and_warm_worker_calls_have_certain_attribution(runtime):
    advertise(runtime)

    runtime.send(
        call(10, "isolated_print", task=10, input={"text": "iso"}, stream=False)
    )
    msgs = collect(runtime, 10, lambda m: diag_lines(m, 10), timeout=15)
    assert diag_lines(msgs, 10)[0]["line"] == "worker print: iso"

    runtime.send(call(11, "warm_print", task=11, input={"text": "warm"}, stream=False))
    msgs = collect(runtime, 11, lambda m: diag_lines(m, 11), timeout=15)
    assert diag_lines(msgs, 11)[0]["line"] == "warm print: warm"


def test_uncopied_thread_mixed_context_and_raw_fd_stay_unattributed(runtime):
    advertise(runtime)

    runtime.send(
        call(20, "uncopied_thread_print", task=20, input={"text": "t"}, stream=False)
    )
    msgs = collect(
        runtime,
        20,
        lambda m: any(
            x.get("method") == "diag.stderr"
            and x.get("params", {}).get("line") == "thread print: t"
            for x in m
        ),
    )
    row = next(x["params"] for x in msgs if x.get("method") == "diag.stderr")
    assert "call_id" not in row

    runtime.send(
        call(21, "mixed_context_print", task=21, input={"text": "m"}, stream=False)
    )
    msgs = collect(
        runtime,
        21,
        lambda m: any(
            x.get("method") == "diag.stderr"
            and x.get("params", {}).get("line") == "mixed m tail"
            for x in m
        ),
    )
    row = next(x["params"] for x in msgs if x.get("method") == "diag.stderr")
    assert "call_id" not in row

    runtime.send(
        call(22, "print_then_answer", task=22, input={"text": "raw"}, stream=False)
    )
    msgs = collect(runtime, 22, lambda m: diag_lines(m, 22))
    assert not any(
        x["params"]["line"] == "raw fd-1 write"
        for x in msgs
        if x.get("method") == "diag.stderr"
    )
    end = time.monotonic() + 5
    while time.monotonic() < end and "raw fd-1 write\n" not in runtime.stderr_lines:
        time.sleep(0.01)
    assert "raw fd-1 write\n" in runtime.stderr_lines


def test_old_host_keeps_fd_passthrough_and_never_sends_diag(runtime):
    runtime.recv()  # hello, no host.capabilities: simulate an old host
    runtime.send(
        call(30, "print_then_answer", task=30, input={"text": "old"}, stream=False)
    )
    msgs = collect(runtime, 30)
    assert not any(m.get("method") == "diag.stderr" for m in msgs)
    end = time.monotonic() + 5
    while time.monotonic() < end and "print: old\n" not in runtime.stderr_lines:
        time.sleep(0.01)
    assert "print: old\n" in runtime.stderr_lines


def test_call_exception_is_attributed_diag_exception_not_visible_stderr(runtime):
    advertise(runtime)
    runtime.send(call(40, "boom", task=40, stream=False))
    msgs = collect(
        runtime,
        40,
        lambda m: any(
            x.get("method") == "diag.exception"
            and x.get("params", {}).get("line") == "ValueError: boom"
            for x in m
        ),
    )
    lines = [x["params"] for x in msgs if x.get("method") == "diag.exception"]
    assert any(x["line"] == "Traceback (most recent call last):" for x in lines)
    assert any(x["line"] == "ValueError: boom" for x in lines)
    assert all(x.get("call_id") == 40 for x in lines)
    assert not any(
        x.get("method") == "diag.stderr"
        and x.get("params", {}).get("line") == "ValueError: boom"
        for x in msgs
    )


def test_failing_calls_on_a_saturated_lane_do_not_block_a_success(runtime):
    advertise(runtime)
    # Pause the harness's stdout drain so the runtime's frame pipe really
    # backpressures. The raw stderr marker is independent evidence that the
    # flood producer completed with hundreds of frames still undrained.
    runtime.pause_stdout()
    runtime.send(
        call(70, "flood_print", task=70, input={"n": 800, "width": 7600}, stream=False)
    )
    runtime.wait_stderr("flood fixture done", timeout=15)

    for rid in range(71, 91):
        runtime.send(call(rid, "gated_boom", task=rid, stream=False))
    runtime.send(call(91, "gated_success", task=91, input={"text": "ok"}, stream=False))
    # The successful executor ran only after every failing executor raised.
    # In the old blocking design the loop was inside the first exception's
    # flush at this point; in the required design it has already accepted the
    # successful completion into the normal-priority outbound lane.
    runtime.wait_stderr("gated success executor ran", timeout=15)
    runtime.resume_stdout()

    end = time.monotonic() + 20
    while time.monotonic() < end:
        msg = runtime.recv(timeout=max(0.05, end - time.monotonic()))
        if msg.get("id") == 91:
            return
        if msg.get("method") == "diag.exception" and "gated boom" in msg.get(
            "params", {}
        ).get("line", ""):
            raise AssertionError(
                "exception diagnostics overran the concurrent successful response"
            )
    raise AssertionError("successful call never returned")


def test_fatal_hooks_write_the_original_stderr_fd_after_negotiation(runtime):
    advertise(runtime)
    runtime.send(call(92, "thread_raises", task=92, stream=False))
    collect(runtime, 92)
    end = time.monotonic() + 5
    while time.monotonic() < end and not any(
        "RuntimeError: thread hook boom" in x for x in runtime.stderr_lines
    ):
        time.sleep(0.01)
    assert any("RuntimeError: thread hook boom" in x for x in runtime.stderr_lines)

    runtime.send(call(93, "call_excepthook", task=93, stream=False))
    collect(runtime, 93)
    end = time.monotonic() + 5
    while time.monotonic() < end and not any(
        "RuntimeError: sys hook boom" in x for x in runtime.stderr_lines
    ):
        time.sleep(0.01)
    assert any("RuntimeError: sys hook boom" in x for x in runtime.stderr_lines)


def test_worker_call_exceptions_are_attributed_diag_exception(runtime):
    advertise(runtime)
    for rid, fn, tail in [
        (41, "isolated_boom", "ValueError: isolated boom"),
        (42, "warm_boom", "ValueError: warm boom"),
    ]:
        runtime.send(call(rid, fn, task=rid, stream=False))
        msgs = collect(
            runtime,
            rid,
            lambda m, tail=tail: any(
                x.get("method") == "diag.exception"
                and x.get("params", {}).get("line") == tail
                for x in m
            ),
            timeout=15,
        )
        rows = [x["params"] for x in msgs if x.get("method") == "diag.exception"]
        assert any(x.get("call_id") == rid and x["line"] == tail for x in rows)


def test_app_diagnostic_event_wire_shape(runtime):
    advertise(runtime)
    runtime.send(call(50, "emit_app_event", task=50, stream=False))
    msgs = collect(
        runtime,
        50,
        lambda m: any(x.get("method") == "diag.event" for x in m),
    )
    event = next(x for x in msgs if x.get("method") == "diag.event")
    assert event["params"] == {
        "name": "model.load_finished",
        "fields": {"model": "small", "ms": 1234, "ok": True},
    }


def test_diagnostic_lane_is_lower_priority_than_call_results(runtime):
    advertise(runtime)
    # Hold the host reader while the flood overflows the diagnostic lane.
    # The drop marker cannot already be in the pipe: it is materialized only
    # when the writer pops a surviving line after overflow, and the writer is
    # blocked behind the paused reader before that overflow begins.
    runtime.pause_stdout()
    runtime.send(
        call(60, "flood_print", task=60, input={"n": 800, "width": 7600}, stream=False)
    )
    runtime.wait_stderr("flood fixture done", timeout=15)
    runtime.send(
        call(61, "print_then_answer", task=61, input={"text": "priority"}, stream=False)
    )
    runtime.wait_stderr("raw fd-1 write", timeout=15)
    runtime.resume_stdout()

    end = time.monotonic() + 20
    msgs: list[dict] = []
    while time.monotonic() < end:
        msg = runtime.recv(timeout=max(0.05, end - time.monotonic()))
        msgs.append(msg)
        response_seen = any(x.get("id") == 61 for x in msgs)
        marker_seen = any(
            x.get("method") == "diag.stderr"
            and x.get("params", {}).get("line", "").startswith("[dropped ")
            for x in msgs
        )
        if response_seen and marker_seen:
            break
    else:
        raise AssertionError("flood did not produce a bounded-lane drop marker")
    response_index = next(i for i, x in enumerate(msgs) if x.get("id") == 61)
    marker_index = next(
        i
        for i, x in enumerate(msgs)
        if x.get("method") == "diag.stderr"
        and x.get("params", {}).get("line", "").startswith("[dropped ")
    )
    assert response_index < marker_index


def test_bounded_out_gets_normal_frames_before_diagnostics():
    out = _BoundedOut(10, 1024 * 1024)
    out.put_diag_nowait(b"diag", counts_stderr=True)
    out.put_nowait(b"normal")
    assert out.get() == b"normal"
    assert out.get() == b"diag"


def test_app_event_validation():
    assert _diag.validate_event("model.load", {"x": 1})[0] == "model.load"
    for bad_name in ["plain", "Model.load", "model..load"]:
        try:
            _diag.validate_event(bad_name, {})
        except ValueError:
            pass
        else:
            raise AssertionError(f"invalid name accepted: {bad_name}")
    for bad_value in [{"nested": {}}, {"items": []}, {"nan": float("nan")}]:
        try:
            _diag.validate_event("model.load", bad_value)
        except (TypeError, ValueError):
            pass
        else:
            raise AssertionError(f"invalid fields accepted: {bad_value}")
