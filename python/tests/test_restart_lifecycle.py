"""Safety checks for the detached restart coordinator (never restart a real service)."""
import json
import os
from pathlib import Path
import subprocess

import pytest
from portable import restart_mai as restart


def configure_paths(monkeypatch, tmp_path):
    monkeypatch.setattr(restart, "ROOT", tmp_path)
    monkeypatch.setattr(restart, "DATA", tmp_path / "MAI_MEMORY")
    monkeypatch.setattr(restart, "IDENTITY", tmp_path / "MAI_MEMORY" / "server-process.json")
    monkeypatch.setattr(restart, "LOCK", tmp_path / "MAI_MEMORY" / "restart.lock")
    monkeypatch.setattr(restart, "PENDING", tmp_path / "MAI_MEMORY" / "restart.pending")
    monkeypatch.setattr(restart, "LOG", tmp_path / "MAI_MEMORY" / "restart.log")
    monkeypatch.setattr(restart, "LAUNCH_LOG", tmp_path / "MAI_MEMORY" / "restart-launcher.log")
    restart.DATA.mkdir()
    return restart


def test_restart_refuses_unknown_running_server(monkeypatch, tmp_path):
    module = configure_paths(monkeypatch, tmp_path)
    monkeypatch.setattr(module, "listening", lambda port: port == 8000)
    with pytest.raises(RuntimeError, match="without process registration"):
        module.stop_registered_server()


def test_restart_never_kills_reused_pid(monkeypatch, tmp_path):
    module = configure_paths(monkeypatch, tmp_path)
    module.IDENTITY.write_text(json.dumps({
        "schema": 1, "pid": 12345, "identity": "old-process",
        "root": str(tmp_path.resolve()),
    }))
    monkeypatch.setattr(module, "process_identity", lambda pid: "new-process")
    def forbidden_kill(*args):
        pytest.fail("Unrelated process must not be killed")
    monkeypatch.setattr(os, "kill", forbidden_kill)
    with pytest.raises(RuntimeError, match="PID reused"):
        module.stop_registered_server()


def test_restart_refuses_non_dev_before_shutdown(monkeypatch, tmp_path):
    module = configure_paths(monkeypatch, tmp_path)
    monkeypatch.setattr(subprocess, "check_output", lambda *args, **kwargs: "main\n")
    monkeypatch.setattr(module, "stop_registered_server", lambda: pytest.fail("Do not stop on main"))
    with pytest.raises(RuntimeError, match="Only dev"):
        module.coordinate(update=True)
    assert not module.LOCK.exists()


def test_restart_rejects_bad_registration(monkeypatch, tmp_path):
    module = configure_paths(monkeypatch, tmp_path)
    module.IDENTITY.write_text(json.dumps({"schema": 999, "pid": 12, "root": str(tmp_path)}))
    with pytest.raises(RuntimeError, match="Invalid server process registration"):
        module.stop_registered_server()


def test_tool_requires_explicit_boolean_and_handoff(monkeypatch):
    from mai.tools.registry import ToolArgumentsError, ToolRegistry
    from mai.tools.restart import register_restart_tool
    from mai.tools import restart as restart_module
    observed = []
    monkeypatch.setattr(restart_module, "detach", lambda **kwargs: observed.append(kwargs) or {
        "status": "accepted", "request_id": "test", "result_confirmed": False,
    })
    registry = ToolRegistry()
    register_restart_tool(registry)
    tool = registry.get("restart")
    assert tool.category == "host-lifecycle"
    with pytest.raises(ToolArgumentsError):
        tool.validate_arguments({"update": "true"})
    with pytest.raises(ToolArgumentsError):
        tool.validate_arguments({})
    import asyncio
    receipt = asyncio.run(tool.invoke({"update": False}))
    assert receipt["status"] == "accepted"
    assert receipt["result_confirmed"] is False
    assert len(observed) == 1
    assert observed[0]["update"] is False
    assert observed[0]["await_handoff"] is True
    assert isinstance(observed[0]["environ"], dict)


def test_handoff_is_atomic_and_structured(monkeypatch, tmp_path):
    module = configure_paths(monkeypatch, tmp_path)
    request_id = "1c4e858f-d497-4dc5-b559-b6fe0d24123d"
    module.signal_handoff(request_id, completed=True)
    module.wait_for_handoff(request_id)
    assert not (module.DATA / f"restart-handoff-{request_id}.json").exists()


def test_failed_handoff_blocks_shutdown(monkeypatch, tmp_path):
    module = configure_paths(monkeypatch, tmp_path)
    request_id = "1c4e858f-d497-4dc5-b559-b6fe0d24123d"
    module.signal_handoff(request_id, completed=False)
    with pytest.raises(RuntimeError, match="handoff failed"):
        module.wait_for_handoff(request_id)


def test_duplicate_restart_rejected_before_spawn(monkeypatch, tmp_path):
    module = configure_paths(monkeypatch, tmp_path)
    module.PENDING.write_text("already requested")
    monkeypatch.setattr(subprocess, "Popen", lambda *a, **k: pytest.fail("No new coordinator"))
    with pytest.raises(FileExistsError):
        module.detach(update=True, await_handoff=True)


def test_restart_description_does_not_conflate_restart_with_permanent_shutdown():
    from mai.tools.registry import ToolRegistry
    from mai.tools.restart import register_restart_tool
    registry = ToolRegistry()
    register_restart_tool(registry)
    tool = registry.get("restart")
    assert "NOT a permanent shutdown" in tool.description
    assert "git pull --ff-only origin dev" in tool.description
    assert "launches MAI and the model runtime again" in tool.description
    assert "in-flight" in tool.description


def test_update_preflight_failure_does_not_stop_running_mai(monkeypatch, tmp_path):
    module = configure_paths(monkeypatch, tmp_path)
    monkeypatch.setattr(subprocess, "check_output", lambda *args, **kwargs: "dev")
    monkeypatch.setattr(module, "preflight_update", lambda: (_ for _ in ()).throw(
        RuntimeError("Cannot safely update dev")
    ))
    monkeypatch.setattr(module, "stop_registered_server", lambda: pytest.fail(
        "MAI must remain alive when preflight fails"
    ))
    with pytest.raises(RuntimeError, match="Cannot safely update dev"):
        module.coordinate(update=True)
    assert not module.LOCK.exists()


def test_restart_without_update_skips_git_preflight(monkeypatch, tmp_path):
    module = configure_paths(monkeypatch, tmp_path)
    monkeypatch.setattr(subprocess, "check_output", lambda *args, **kwargs: "dev")
    monkeypatch.setattr(module, "preflight_update", lambda: pytest.fail("Unexpected git update"))
    monkeypatch.setattr(module, "stop_registered_server", lambda: None)
    monkeypatch.setattr(module, "wait_for_launcher", lambda process, seconds: None)
    started = []
    class Process:
        pid = 3456
    monkeypatch.setattr(subprocess, "Popen", lambda *args, **kwargs: started.append(args) or Process())
    module.coordinate(update=False)
    assert started


def test_update_preflight_rejects_remote_divergence(monkeypatch, tmp_path):
    module = configure_paths(monkeypatch, tmp_path)
    monkeypatch.setattr(subprocess, "check_output", lambda args, **kwargs: (
        "remote-commit\\n" if args[-1] == "FETCH_HEAD" else "local-commit\\n"
    ))
    calls = []
    def run(args, **kwargs):
        calls.append(args)
        if "merge-base" in args:
            raise subprocess.CalledProcessError(1, args)
    monkeypatch.setattr(subprocess, "run", run)
    with pytest.raises(subprocess.CalledProcessError):
        module.preflight_update()
    assert any("merge-base" in args for args in calls)


def test_launcher_exit_is_reported_without_waiting_for_timeout(monkeypatch, tmp_path):
    module = configure_paths(monkeypatch, tmp_path)
    class ExitedLauncher:
        pid = 9988
        def poll(self):
            return 1
    with pytest.raises(RuntimeError, match="exit_code=1"):
        module.wait_for_launcher(ExitedLauncher(), 150)


def test_running_launcher_with_ready_ports_passes(monkeypatch, tmp_path):
    module = configure_paths(monkeypatch, tmp_path)
    class RunningLauncher:
        pid = 9988
        def poll(self):
            return None
    monkeypatch.setattr(module, "listening", lambda port: port != 8081)
    module.wait_for_launcher(RunningLauncher(), 1)


def test_unready_running_launcher_does_not_claim_success(monkeypatch, tmp_path):
    module = configure_paths(monkeypatch, tmp_path)
    class RunningLauncher:
        pid = 9988
        def poll(self):
            return None
    monkeypatch.setattr(module, "listening", lambda port: False)
    with pytest.raises(TimeoutError, match="port_states"):
        module.wait_for_launcher(RunningLauncher(), 0)


def test_windows_launcher_uses_hidden_console_not_detached_process(monkeypatch):
    from portable import restart_mai
    import subprocess
    monkeypatch.setattr(subprocess, "CREATE_NEW_PROCESS_GROUP", 0x200, raising=False)
    monkeypatch.setattr(subprocess, "CREATE_NO_WINDOW", 0x8000000, raising=False)
    monkeypatch.setattr(subprocess, "DETACHED_PROCESS", 0x8, raising=False)
    flags = restart_mai.launcher_creation_flags("win32")
    assert flags & subprocess.CREATE_NEW_PROCESS_GROUP
    assert flags & subprocess.CREATE_NO_WINDOW
    assert flags & subprocess.DETACHED_PROCESS == 0
    assert restart_mai.launcher_creation_flags("linux") == 0


def test_stop_clears_stale_registration_when_all_ports_closed(monkeypatch, tmp_path):
    module = configure_paths(monkeypatch, tmp_path)
    module.IDENTITY.write_text(json.dumps({
        "schema": 1, "pid": 12345, "identity": "matching-process",
        "root": str(tmp_path.resolve()),
    }))
    monkeypatch.setattr(module, "process_identity", lambda pid: "matching-process")
    monkeypatch.setattr(module, "listening", lambda port: False)
    monkeypatch.setattr(os, "kill", lambda *args: pytest.fail("Must not kill processes"))
    module.stop_registered_server()
    assert not module.IDENTITY.exists()


def test_stop_reports_orphaned_gateway_without_killing(monkeypatch, tmp_path):
    module = configure_paths(monkeypatch, tmp_path)
    module.IDENTITY.write_text(json.dumps({
        "schema": 1, "pid": 12345, "identity": "matching-process",
        "root": str(tmp_path.resolve()),
    }))
    monkeypatch.setattr(module, "process_identity", lambda pid: "matching-process")
    monkeypatch.setattr(module, "listening", lambda port: port == 8080)
    monkeypatch.setattr(os, "kill", lambda *args: pytest.fail("Must not kill processes"))
    with pytest.raises(RuntimeError, match="companion ports remain occupied"):
        module.stop_registered_server()
    assert module.IDENTITY.exists()


def test_equal_revision_skips_dirty_tree_checks(monkeypatch, tmp_path):
    module = configure_paths(monkeypatch, tmp_path)
    monkeypatch.setattr(subprocess, "check_output", lambda *args, **kwargs: "same-commit\n")
    calls = []
    def run(args, **kwargs):
        calls.append(args)
        assert "diff" not in args
    monkeypatch.setattr(subprocess, "run", run)
    assert module.preflight_update() is None
    assert any("fetch" in args for args in calls)


def test_detach_passes_clean_environment(monkeypatch, tmp_path):
    module = configure_paths(monkeypatch, tmp_path)
    seen = {}
    class Process:
        pid = 1234
    def popen(*args, **kwargs):
        seen.update(kwargs)
        return Process()
    monkeypatch.setattr(subprocess, "Popen", popen)
    env = {"EXPLICIT_OVERRIDE": "present"}
    assert module.detach(update=False, environ=env)["status"] == "accepted"
    assert seen["env"] == env


def test_lite_launcher_checks_only_api_port(monkeypatch, tmp_path):
    module = configure_paths(monkeypatch, tmp_path)
    ports = []
    monkeypatch.setattr(module, "listening", lambda port: ports.append(port) or port == 8000)
    process = type("Process", (), {"pid": 123, "poll": lambda self: None})()
    module.wait_for_launcher(process, 1, lite=True)
    assert ports == [8000]


def test_lite_stop_ignores_unrelated_local_model_ports(monkeypatch, tmp_path):
    module = configure_paths(monkeypatch, tmp_path)
    module.DATA.mkdir(exist_ok=True)
    module.IDENTITY.write_text(json.dumps({"schema":1,"root":str(module.ROOT.resolve()),
        "pid":123,"identity":"matching","lite":True}),encoding="utf-8")
    monkeypatch.setattr(module,"process_identity",lambda pid:"matching")
    ports = []
    monkeypatch.setattr(module,"listening",lambda port: ports.append(port) or port in (8080,8081))
    monkeypatch.setattr(os,"kill",lambda *args:pytest.fail("Must not kill processes"))
    module.stop_registered_server()
    assert not module.IDENTITY.exists()
    assert set(ports) == {8000}


def test_restart_preserves_registered_lite_mode(monkeypatch, tmp_path):
    module = configure_paths(monkeypatch, tmp_path)
    module.DATA.mkdir(exist_ok=True)
    module.IDENTITY.write_text(json.dumps({"schema":1,"root":str(module.ROOT.resolve()),
        "pid":123,"identity":"matching","lite":True}),encoding="utf-8")
    monkeypatch.setattr(subprocess,"check_output",lambda *a,**k:"dev")
    stopped, ready, launched = [], [], []
    monkeypatch.setattr(module,"stop_registered_server",lambda **kw:stopped.append(kw))
    monkeypatch.setattr(module,"wait_for_launcher",lambda process,seconds,**kw:ready.append(kw))
    monkeypatch.setattr(subprocess,"Popen",lambda command,**kw:launched.append(command) or type("P",(),{"pid":456})())
    module.coordinate(update=False)
    assert stopped == [{"lite_if_unregistered":True}]
    assert ready == [{"lite":True}]
    assert launched[0][-1] in ("--lite","-Lite")
