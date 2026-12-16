"""Remote-worker parity, workspace selection, and persistent session checks."""
import asyncio
from pathlib import Path

import pytest

from mai.remote.python_worker import RemoteWorker, build_registry
from mai.remote.routing import register_routed_service_tools
from mai.remote.session import RemoteExecutionError
from mai.remote.workspace import WorkspaceContext
from mai.tools.browser import BrowserSessionManager
from mai.tools.registry import ToolRegistry


def test_worker_exposes_all_worker_portable_services():
    worker = build_registry()
    assert {
        "calculator", "market_data",
        "document_read", "file_write", "terminal_run", "code_symbols", "document_edit",
    }.issubset(worker.names())
    for name in ("web_search", "web_fetch", "browser_open", "browser_snapshot",
                 "browser_click", "browser_input_text", "browser_scroll",
                 "browser_press_key", "browser_close"):
        assert not worker.has(name)


def test_host_and_worker_portable_service_schemas_are_exact():
    host = ToolRegistry()
    register_routed_service_tools(
        host, workspace=WorkspaceContext(owner_id="owner"), browser_manager=BrowserSessionManager(),
    )
    worker = build_registry()
    for definition in host.definitions():
        remote_fields = set(definition.input_model.model_fields)
        if definition.category == "web":
            assert "at_remote_pc" not in remote_fields
            assert not worker.has(definition.name)
        else:
            worker_fields = set(worker.get(definition.name).input_model.model_fields)
            assert remote_fields == worker_fields


def test_remote_service_without_connection_fails_and_does_not_run_locally():
    workspace = WorkspaceContext(owner_id="owner-with-no-remote-session")
    host = ToolRegistry()
    register_routed_service_tools(
        host, workspace=workspace,
        browser_manager=BrowserSessionManager(),
    )

    async def exercise():
        assert host.has("calculator")
        assert host.has("market_data")
        with pytest.raises(RemoteExecutionError, match="No authenticated connected remote worker"):
            workspace.switch("client")
        assert workspace.target == "host"
    asyncio.run(exercise())


def test_remote_worker_rejects_web_and_browser_calls():
    from mai.tools.registry import UnknownToolError

    async def exercise():
        worker = RemoteWorker()
        try:
            for name, args in (
                ("web_search", {"query": "test"}),
                ("web_fetch", {"url": "https://example.org"}),
                ("browser_open", {"url": "https://example.org"}),
            ):
                with pytest.raises(UnknownToolError):
                    await worker.execute_native(name, args)
        finally:
            await worker.close()
    asyncio.run(exercise())


def test_connected_remote_service_routes_without_local_fallback(monkeypatch):
    from types import SimpleNamespace
    from mai.remote import workspace as workspace_module
    from mai.remote import routing

    owner_id = "valid-owner"
    session = SimpleNamespace(session_id="authenticated-session", owner_id=owner_id, connected=True)
    monkeypatch.setattr(workspace_module.remote_sessions, "owner_session", lambda owner: session)
    monkeypatch.setattr(workspace_module.remote_sessions, "get", lambda session_id: session)
    workspace = WorkspaceContext(owner_id=owner_id)
    host = ToolRegistry()
    routing.register_routed_pc_tools(host, workspace=workspace, cwd=".")
    workspace.switch("client")
    routed = []

    async def fake_execute(self, operation, arguments, *, timeout):
        routed.append((self.owner_id, self.remote_session_id, operation, arguments, timeout))
        return {"value": {"content": "remote text"}}

    monkeypatch.setattr(routing.ExecutionTarget, "execute", fake_execute)

    async def exercise():
        value = await host.get("document_read").invoke({"path": "probe.txt"})
        assert value["content"] == "remote text"
    asyncio.run(exercise())
    assert routed == [(
        owner_id, session.session_id, "native.invoke",
        {"name": "document_read", "arguments": {"path": "probe.txt", "encoding": "utf-8-sig", "max_chars": None}, "run_id": workspace.run_id}, 600,
    )]


def test_remote_transport_missing_value_envelope_fails(monkeypatch):
    from types import SimpleNamespace
    from mai.remote import workspace as workspace_module
    from mai.remote import routing

    owner_id = "valid-owner"
    session = SimpleNamespace(session_id="authenticated-session", owner_id=owner_id, connected=True)
    monkeypatch.setattr(workspace_module.remote_sessions, "owner_session", lambda owner: session)
    monkeypatch.setattr(workspace_module.remote_sessions, "get", lambda session_id: session)
    workspace = WorkspaceContext(owner_id=owner_id)
    host = ToolRegistry()
    routing.register_routed_pc_tools(host, workspace=workspace, cwd=".")
    workspace.switch("client")

    async def invalid_result(self, operation, arguments, *, timeout):
        return {"result": "old worker protocol"}

    monkeypatch.setattr(routing.ExecutionTarget, "execute", invalid_result)

    async def exercise():
        with pytest.raises(RemoteExecutionError, match="invalid tool-result envelope"):
            await host.get("document_read").invoke({"path": "probe.txt"})
    asyncio.run(exercise())


def test_remote_worker_doubles_native_timeouts_without_changing_local_defaults(tmp_path):
    from mai.tools.local import register_local_pc_tools
    from mai.tools.registry import ToolRegistry
    from mai.remote.python_worker import REMOTE_TOOL_TIMEOUT_MULTIPLIER

    local = ToolRegistry()
    register_local_pc_tools(
        local, cwd=tmp_path, filesystem_timeout_seconds=120,
        code_timeout_seconds=120,
    )
    remote = build_registry(cwd=tmp_path)
    assert REMOTE_TOOL_TIMEOUT_MULTIPLIER == 2
    for definition in local.definitions():
        expected = (None if definition.timeout_seconds is None
                    else definition.timeout_seconds * REMOTE_TOOL_TIMEOUT_MULTIPLIER)
        assert remote.get(definition.name).timeout_seconds == expected
    assert not remote.has("browser_open")
    assert remote.get("calculator").timeout_seconds == 40


def test_remote_transport_budget_covers_terminal_execution():
    import inspect
    from mai.remote.session import RemoteSessionManager
    timeout = inspect.signature(RemoteSessionManager.execute).parameters["timeout"].default
    assert timeout == 600
    assert timeout > 240 * 2


def test_switch_to_already_selected_host_workspace_is_noop(monkeypatch):
    from mai.remote import workspace as workspace_module

    def unexpected_lookup(owner_id):
        raise AssertionError("worker lookup should not occur for an unchanged target")

    monkeypatch.setattr(workspace_module.remote_sessions, "owner_session", unexpected_lookup)
    workspace = WorkspaceContext(owner_id="owner")
    assert workspace.switch("host") == {
        "ok": True,
        "workspace": "host",
        "changed": False,
        "message": "이미 host에 있습니다.",
    }
    assert workspace.target == "host"


def test_switch_to_already_selected_client_workspace_is_noop(monkeypatch):
    from types import SimpleNamespace
    from mai.remote import workspace as workspace_module

    session = SimpleNamespace(session_id="session-1", connected=True)
    monkeypatch.setattr(workspace_module.remote_sessions, "owner_session", lambda owner: session)
    workspace = WorkspaceContext(owner_id="owner")
    assert workspace.switch("client")["workspace"] == "client"
    original_snapshot = workspace.snapshot()

    def unexpected_lookup(owner_id):
        raise AssertionError("worker lookup should not occur for an unchanged target")

    monkeypatch.setattr(workspace_module.remote_sessions, "owner_session", unexpected_lookup)
    assert workspace.switch("client") == {
        "ok": True,
        "workspace": "client",
        "changed": False,
        "message": "이미 client에 있습니다.",
    }
    assert workspace.snapshot() is original_snapshot


def test_switch_to_client_still_fails_without_worker(monkeypatch):
    from mai.remote import workspace as workspace_module

    monkeypatch.setattr(workspace_module.remote_sessions, "owner_session", lambda owner: None)
    workspace = WorkspaceContext(owner_id="owner")
    with pytest.raises(RemoteExecutionError, match="No authenticated connected remote worker"):
        workspace.switch("client")
    assert workspace.target == "host"


def test_worker_scratch_cleanup_preserves_deliverables(tmp_path):
    worker = RemoteWorker(cwd=tmp_path)
    run_id = "a" * 32
    (tmp_path / "deliverable.txt").write_text("keep")

    async def check():
        value = await worker.execute_native("file_write", {
            "path": "intermediate.txt", "content": "scratch", "lifecycle": "temporary",
        }, run_id=run_id)
        result = await worker.cleanup_tmp(run_id)
        assert result["cleaned"] is True
        assert not Path(value["path"]).exists()
        assert (tmp_path / "deliverable.txt").read_text() == "keep"
        await worker.close()

    asyncio.run(check())


def test_worker_restricts_temporary_outputs_to_own_tmp(tmp_path):
    worker = RemoteWorker(cwd=tmp_path)
    run_id = "a" * 32

    async def check():
        with pytest.raises(ValueError, match="task run ID"):
            await worker.execute_native("file_write", {
                "path": "deliverable.txt", "content": "bad", "lifecycle": "temporary",
            })
        with pytest.raises(ValueError, match="temporary paths"):
            await worker.execute_native("terminal_run", {
                "command": "echo bad", "temporary_outputs": ["../outside.txt"],
            }, run_id=run_id)
        result = await worker.execute_native("file_write", {
            "path": "scratch.txt", "content": "ok", "lifecycle": "temporary",
        }, run_id=run_id)
        scratch = Path(result["path"])
        assert result["created"] is True
        assert scratch == tmp_path / "tmp" / run_id / "scratch.txt"
        await worker.cleanup_tmp(run_id)
        assert not scratch.exists()
        await worker.close()

    asyncio.run(check())
