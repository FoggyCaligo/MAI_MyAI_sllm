from __future__ import annotations

import asyncio
import subprocess
import sys

from mai.app.chat_jobs import ChatJobStore


def run(coro):
    return asyncio.run(coro)


def test_chat_job_lifecycle_and_user_scope() -> None:
    store = ChatJobStore()
    job = store.create(auth_user_id="owner")

    pending = store.snapshot_for(job_id=job.job_id, auth_user_id="owner")
    assert pending is not None
    assert pending["status"] == "pending"
    assert pending["tools"] == []
    assert pending["thinking"] is None
    assert pending["model_round"] is None
    assert pending["verification_rejections"] == []
    assert store.snapshot_for(job_id=job.job_id, auth_user_id="other") is None

    store.mark_running(job.job_id)
    running = store.snapshot_for(job_id=job.job_id, auth_user_id="owner")
    assert running is not None
    assert running["status"] == "running"

    payload = {"answer": "done", "model": "test", "model_rounds": 1, "tools": []}
    store.complete(job.job_id, payload)
    completed = store.snapshot_for(job_id=job.job_id, auth_user_id="owner")
    assert completed is not None
    assert completed["status"] == "completed"
    assert completed["response"] == payload
    assert completed["error"] is None


def test_completed_tool_progress_is_visible_before_job_finishes() -> None:
    store = ChatJobStore()
    job = store.create(auth_user_id="owner")
    store.mark_running(job.job_id)

    first = {
        "name": "document_read",
        "arguments": {"path": "README.md"},
        "ok": True,
        "error_type": None,
        "result": "contents",
    }
    second = {
        "name": "terminal_run",
        "arguments": {"command": "bad-command"},
        "ok": False,
        "error_type": "TerminalCommandError",
        "result": "failed",
    }
    store.append_tool(job.job_id, first)
    store.append_tool(job.job_id, second)

    snapshot = store.snapshot_for(job_id=job.job_id, auth_user_id="owner")
    assert snapshot is not None
    assert snapshot["status"] == "running"
    assert snapshot["tools"] == [first, second]

    snapshot["tools"][0]["name"] = "mutated"
    fresh = store.snapshot_for(job_id=job.job_id, auth_user_id="owner")
    assert fresh is not None
    assert fresh["tools"][0]["name"] == "document_read"


def test_latest_model_thinking_is_visible_and_can_be_cleared() -> None:
    store = ChatJobStore()
    job = store.create(auth_user_id="owner")
    store.mark_running(job.job_id)

    store.update_model_progress(
        job.job_id,
        thinking="Inspect the file before answering.",
        model_round=2,
    )
    snapshot = store.snapshot_for(job_id=job.job_id, auth_user_id="owner")
    assert snapshot is not None
    assert snapshot["thinking"] == "Inspect the file before answering."
    assert snapshot["model_round"] == 2

    store.update_model_progress(job.job_id, thinking=None, model_round=3)
    cleared = store.snapshot_for(job_id=job.job_id, auth_user_id="owner")
    assert cleared is not None
    assert cleared["thinking"] is None
    assert cleared["model_round"] == 3


def test_verification_rejection_progress_is_preserved() -> None:
    store = ChatJobStore()
    job = store.create(auth_user_id="owner")
    store.mark_running(job.job_id)

    feedback = "The candidate final answer was rejected.\n- numeric_grounding_failed: 72000"
    store.append_verification_rejection(job.job_id, model_round=3, feedback=feedback)

    snapshot = store.snapshot_for(job_id=job.job_id, auth_user_id="owner")
    assert snapshot is not None
    assert snapshot["verification_rejections"] == [{
        "model_round": 3,
        "feedback": feedback,
    }]

    snapshot["verification_rejections"][0]["feedback"] = "mutated"
    fresh = store.snapshot_for(job_id=job.job_id, auth_user_id="owner")
    assert fresh is not None
    assert fresh["verification_rejections"][0]["feedback"] == feedback


def test_chat_job_failure_preserves_error_payload() -> None:
    store = ChatJobStore()
    job = store.create(auth_user_id="owner")
    payload = {
        "status_code": 500,
        "error_type": "RuntimeError",
        "detail": "boom",
        "model_rounds": 0,
        "tools": [],
    }

    store.fail(job.job_id, error="boom", response=payload)
    failed = store.snapshot_for(job_id=job.job_id, auth_user_id="owner")
    assert failed is not None
    assert failed["status"] == "failed"
    assert failed["response"] == payload
    assert failed["error"] == "boom"


def test_active_jobs_are_scoped_and_sorted_by_creation_time() -> None:
    store = ChatJobStore()
    first = store.create(auth_user_id="owner")
    second = store.create(auth_user_id="owner")
    store.create(auth_user_id="other")

    active = store.active_snapshots_for(auth_user_id="owner")
    assert [item["job_id"] for item in active] == [first.job_id, second.job_id]

    store.complete(first.job_id, {"answer": "done"})
    active_after_complete = store.active_snapshots_for(auth_user_id="owner")
    assert [item["job_id"] for item in active_after_complete] == [second.job_id]


def test_cancel_for_cancels_running_task_and_marks_job_cancelled() -> None:
    async def scenario() -> None:
        store = ChatJobStore()
        job = store.create(auth_user_id="owner")
        started = asyncio.Event()

        async def worker() -> None:
            started.set()
            await asyncio.sleep(3600)

        task = asyncio.create_task(worker())
        store.attach_task(job.job_id, task)
        store.mark_running(job.job_id)
        await started.wait()

        cancelled = await store.cancel_for(job_id=job.job_id, auth_user_id="owner")
        assert cancelled is True
        assert task.cancelled()

        snapshot = store.snapshot_for(job_id=job.job_id, auth_user_id="owner")
        assert snapshot is not None
        assert snapshot["status"] == "cancelled"
        assert snapshot["response"] == {"detail": "chat job cancelled by user"}
        assert store.active_snapshots_for(auth_user_id="owner") == []

        assert await store.cancel_for(job_id=job.job_id, auth_user_id="other") is None
        assert await store.cancel_for(job_id=job.job_id, auth_user_id="owner") is False

    run(scenario())


def test_shutdown_cancels_running_tasks() -> None:
    async def scenario() -> None:
        store = ChatJobStore()
        job = store.create(auth_user_id="owner")
        started = asyncio.Event()

        async def worker() -> None:
            started.set()
            await asyncio.sleep(3600)

        task = asyncio.create_task(worker())
        store.attach_task(job.job_id, task)
        await started.wait()
        await store.shutdown()
        assert task.cancelled()

    run(scenario())


def test_resumable_chat_routes_install_without_fastapi_model_error() -> None:
    result = subprocess.run(
        [
            sys.executable,
            "-c",
            "from mai.app.resumable_chat import install; install(); print('installed')",
        ],
        capture_output=True,
        text=True,
        check=False,
    )

    assert result.returncode == 0, result.stderr
    assert "installed" in result.stdout


def test_live_stream_progress_visible_during_running_job() -> None:
    store = ChatJobStore()
    job = store.create(auth_user_id="owner")
    store.mark_running(job.job_id)
    store.update_stream_progress(
        job.job_id, model_round=3,
        partial={
            "thinking": "reasoning in progress", "content": "partial",
            "chunks": 8, "finish_reason": None, "complete": False,
            "tool_fragments": [{"index": 0, "name": "document_read"}],
        },
    )
    snapshot = store.snapshot_for(job_id=job.job_id, auth_user_id="owner")
    assert snapshot is not None
    assert snapshot["status"] == "running"
    assert snapshot["model_round"] == 3
    assert snapshot["thinking"] == "reasoning in progress"
    assert snapshot["stream_progress"]["chunks"] == 8
    assert snapshot["stream_progress"]["complete"] is False
    assert snapshot["stream_progress"]["tool_call_fragments"] == 1
    store.update_stream_progress(
        job.job_id, model_round=3,
        partial={
            "thinking": "reasoning continues", "content": "",
            "chunks": 42, "finish_reason": None, "complete": False,
            "tool_fragments": [],
            "reasoning_diagnostics": {
                "status": "repetition_suspected", "thinking_chars": 8200,
                "semantic_validity": "not_assessed", "action": "diagnostic_only",
            },
        },
    )
    snapshot = store.snapshot_for(job_id=job.job_id, auth_user_id="owner")
    assert snapshot["stream_progress"]["reasoning_diagnostics"]["status"] == "repetition_suspected"

    assert store.snapshot_for(job_id=job.job_id, auth_user_id="other") is None


def test_replacement_waits_for_cancel_and_allows_new_job_to_start() -> None:
    async def scenario():
        store = ChatJobStore()
        old = store.create(auth_user_id="owner")
        entered = asyncio.Event()
        unwound = asyncio.Event()

        async def old_generation():
            store.mark_running(old.job_id)
            try:
                entered.set()
                await asyncio.Future()
            finally:
                unwound.set()

        task = asyncio.create_task(old_generation())
        store.attach_task(old.job_id, task)
        await entered.wait()

        async with store.submission_lock_for("owner"):
            await store.cancel_active_for(auth_user_id="owner")
            assert unwound.is_set()
            assert task.cancelled()
            new = store.create(auth_user_id="owner")
            new_task = asyncio.create_task(asyncio.sleep(0))
            store.attach_task(new.job_id, new_task)
            store.mark_running(new.job_id)
        await new_task
        assert store.snapshot_for(job_id=old.job_id, auth_user_id="owner")["status"] == "cancelled"
        assert store.snapshot_for(job_id=new.job_id, auth_user_id="owner")["status"] == "running"

    run(scenario())


def test_replacement_does_not_cancel_other_account() -> None:
    async def scenario():
        store = ChatJobStore()
        a = store.create(auth_user_id="owner")
        b = store.create(auth_user_id="other")
        store.mark_running(a.job_id)
        store.mark_running(b.job_id)
        await store.cancel_active_for(auth_user_id="owner")
        assert store.snapshot_for(job_id=a.job_id, auth_user_id="owner")["status"] == "cancelled"
        assert store.snapshot_for(job_id=b.job_id, auth_user_id="other")["status"] == "running"

    run(scenario())


def test_terminal_jobs_clear_live_thinking_preview():
    async def exercise():
        for terminal in ("completed", "failed", "cancelled"):
            store = ChatJobStore()
            job = store.create(auth_user_id="owner")
            store.mark_running(job.job_id)
            store.update_model_progress(job.job_id, thinking="live only", model_round=1)
            assert store.snapshot_for(job_id=job.job_id, auth_user_id="owner")["thinking"] == "live only"
            if terminal == "completed":
                store.complete(job.job_id, {"answer": "ok"})
            elif terminal == "failed":
                store.fail(job.job_id, error="fixture", response={"detail": "fixture"})
            else:
                await store.cancel_for(job_id=job.job_id, auth_user_id="owner")
            snapshot = store.snapshot_for(job_id=job.job_id, auth_user_id="owner")
            assert snapshot["status"] == terminal
            assert snapshot["thinking"] is None
    asyncio.run(exercise())


def test_active_tool_attempt_is_separate_from_completed_results():
    store = ChatJobStore()
    job = store.create(auth_user_id="owner")
    store.mark_running(job.job_id)
    store.start_tool(job.job_id, round_number=4, name="terminal_run", arguments={"command": "echo test"})
    snapshot = store.snapshot_for(job_id=job.job_id, auth_user_id="owner")
    assert snapshot["active_tool"]["name"] == "terminal_run"
    assert snapshot["active_tool"]["round_number"] == 4
    assert snapshot["active_tool"]["started_at"] > 0
    assert snapshot["tools"] == []
    store.append_tool(job.job_id, {"name": "terminal_run", "ok": False, "error_type": "ToolArgumentsError"})
    snapshot = store.snapshot_for(job_id=job.job_id, auth_user_id="owner")
    assert snapshot["active_tool"] is None
    assert snapshot["tools"][0]["ok"] is False
    store.start_tool(job.job_id, round_number=5, name="terminal_run", arguments={"command": "echo test"})
    run(store.cancel_for(job_id=job.job_id, auth_user_id="owner"))
    assert store.snapshot_for(job_id=job.job_id, auth_user_id="owner")["active_tool"] is None
