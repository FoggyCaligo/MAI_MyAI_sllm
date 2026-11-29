from __future__ import annotations

import asyncio
from copy import deepcopy
from pathlib import Path

import pytest

from mai.agent import AgentRuntime
from mai.llm.models import ModelTurn, NativeToolCall
from mai.tools import ToolRegistry, register_filesystem_tools
from mai.tools.artifacts import TemporaryArtifactCleanupError, temporary_artifact_scope


def run(coro):
    return asyncio.run(coro)


class FakeAdapter:
    def __init__(self, turns):
        self.turns = list(turns)
        self.requests = []

    async def chat(self, request):
        self.requests.append(deepcopy(request))
        if not self.turns:
            raise AssertionError("unexpected extra model round")
        return self.turns.pop(0)


def assistant_turn(*, content="", calls=()):
    tool_calls = tuple(calls)
    message = {"role": "assistant", "content": content}
    if tool_calls:
        message["tool_calls"] = [
            {
                "type": "function",
                "function": {
                    "name": call.name,
                    "arguments": dict(call.arguments),
                },
            }
            for call in tool_calls
        ]
    return ModelTurn(
        content=content,
        thinking="",
        tool_calls=tool_calls,
        assistant_message=message,
    )


def test_runtime_removes_temporary_file_after_successful_final_answer(tmp_path: Path) -> None:
    registry = ToolRegistry()
    register_filesystem_tools(registry, cwd=tmp_path)
    adapter = FakeAdapter([
        assistant_turn(calls=(NativeToolCall(name="tool_manual", arguments={"tools": ["file_write"]}),)),
        assistant_turn(calls=(NativeToolCall(
            name="file_write",
            arguments={"path": "scratch.py", "content": "print('x')", "lifecycle": "temporary"},
        ),)),
        assistant_turn(content="done"),
    ])

    result = run(AgentRuntime(adapter, registry).run_user_message("inspect something"))

    assert result.content == "done"
    assert not (tmp_path / "scratch.py").exists()


def test_file_write_defaults_to_persistent_and_survives_final_answer(tmp_path: Path) -> None:
    registry = ToolRegistry()
    register_filesystem_tools(registry, cwd=tmp_path)
    adapter = FakeAdapter([
        assistant_turn(calls=(NativeToolCall(name="tool_manual", arguments={"tools": ["file_write"]}),)),
        assistant_turn(calls=(NativeToolCall(
            name="file_write",
            arguments={"path": "output.txt", "content": "keep me"},
        ),)),
        assistant_turn(content="created"),
    ])

    run(AgentRuntime(adapter, registry).run_user_message("create output"))

    assert (tmp_path / "output.txt").read_text() == "keep me"


def test_temporary_cleanup_failure_is_explicit(tmp_path: Path) -> None:
    directory = tmp_path / "not-a-file"
    directory.mkdir()

    with temporary_artifact_scope() as artifacts:
        artifacts.register(directory)
        with pytest.raises(TemporaryArtifactCleanupError, match="no longer a file"):
            artifacts.cleanup()


def test_terminal_declared_scratch_is_removed_after_task(tmp_path: Path, monkeypatch) -> None:
    from mai.tools import terminal

    scratch = tmp_path / "diagnostic.ps1"

    async def fake_command(command, cwd, *, shell):
        scratch.write_text("temporary", encoding="utf-8")
        return {"returncode": 0, "stdout": "", "stderr": ""}

    monkeypatch.setattr(terminal, "_run_command", fake_command)
    with temporary_artifact_scope() as ledger:
        result = run(terminal.terminal_run(
            command="create diagnostic", cwd=str(tmp_path),
            temporary_outputs=["diagnostic.ps1"],
        ))
        assert result["returncode"] == 0
        assert scratch.is_file()
        ledger.cleanup()
    assert not scratch.exists()


def test_existing_shell_output_is_protected_before_command_runs(tmp_path: Path, monkeypatch) -> None:
    from mai.tools import terminal

    existing = tmp_path / "user-result.txt"
    existing.write_text("keep", encoding="utf-8")

    async def unexpected_command(command, cwd, *, shell):
        raise AssertionError("terminal command should not start")

    monkeypatch.setattr(terminal, "_run_command", unexpected_command)
    with temporary_artifact_scope() as ledger:
        with pytest.raises(FileExistsError, match="already exists"):
            run(terminal.terminal_run(
                command="overwrite something", cwd=str(tmp_path),
                temporary_outputs=["user-result.txt"],
            ))
        ledger.cleanup()
    assert existing.read_text(encoding="utf-8") == "keep"


def test_failed_terminal_command_leaves_declared_scratch_for_final_cleanup(
    tmp_path: Path, monkeypatch,
) -> None:
    from mai.tools import terminal

    scratch = tmp_path / "broken.json"

    async def failing_command(command, cwd, *, shell):
        scratch.write_text("incomplete", encoding="utf-8")
        return {"returncode": 7, "stdout": "", "stderr": ""}

    monkeypatch.setattr(terminal, "_run_command", failing_command)
    with temporary_artifact_scope() as ledger:
        with pytest.raises(terminal.TerminalCommandError):
            run(terminal.terminal_run(
                command="create and fail", cwd=str(tmp_path),
                temporary_outputs=["broken.json"],
            ))
        ledger.cleanup()
    assert not scratch.exists()


def test_agent_run_failure_cleans_registered_scratch(tmp_path: Path) -> None:
    from mai.tools.artifacts import register_temporary_artifact

    scratch = tmp_path / "agent-temp.ps1"

    class FailingAdapter:
        async def chat(self, request):
            scratch.write_text("scratch", encoding="utf-8")
            register_temporary_artifact(scratch)
            raise RuntimeError("model failed")

    with pytest.raises(RuntimeError, match="model failed"):
        run(AgentRuntime(FailingAdapter(), ToolRegistry()).run_user_message("test error"))
    assert not scratch.exists()


def test_native_client_temporary_write_routes_to_worker(tmp_path: Path, monkeypatch) -> None:
    from types import SimpleNamespace
    from mai.remote.workspace import WorkspaceContext
    from mai.remote import workspace as workspace_module
    from mai.remote import routing

    session = SimpleNamespace(session_id="worker-1", owner_id="owner", connected=True)
    monkeypatch.setattr(workspace_module.remote_sessions, "owner_session", lambda owner: session)
    monkeypatch.setattr(workspace_module.remote_sessions, "get", lambda session_id: session)
    workspace = WorkspaceContext(owner_id="owner")
    registry = ToolRegistry()
    routing.register_routed_pc_tools(registry, workspace=workspace, cwd=str(tmp_path))
    workspace.switch("client")
    calls = []

    async def remote_execute(self, operation, arguments, *, timeout):
        calls.append((operation, arguments))
        return {"value": {"created": True}}

    monkeypatch.setattr(routing.ExecutionTarget, "execute", remote_execute)
    result = run(registry.get("file_write").invoke({
        "path": "tmp/client-temp.py",
        "content": "test",
        "lifecycle": "temporary",
    }))
    assert result["created"] is True
    assert calls[0][0] == "native.invoke"
    assert calls[0][1]["name"] == "file_write"
    assert calls[0][1]["arguments"]["lifecycle"] == "temporary"
    assert calls[0][1]["run_id"] == workspace.run_id
    assert not (tmp_path / "tmp" / "client-temp.py").exists()
