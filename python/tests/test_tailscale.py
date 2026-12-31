from __future__ import annotations

import asyncio
from types import SimpleNamespace

import pytest

import mai.app.tailscale as tailscale_module
from mai.app.tailscale import TailscaleFunnel, TailscaleFunnelError


def test_tailscale_funnel_configures_background_public_proxy_and_returns_status(monkeypatch):
    calls: list[list[str]] = []
    monkeypatch.setattr(tailscale_module.shutil, "which", lambda name: "tailscale")

    def fake_run(args, **kwargs):
        calls.append(list(args))
        if args[1:3] == ["funnel", "status"]:
            return SimpleNamespace(
                returncode=0,
                stdout="Available on the internet:\nhttps://machine.example.ts.net\n\n|-- / proxy http://127.0.0.1:8000\n",
                stderr="",
            )
        return SimpleNamespace(returncode=0, stdout="", stderr="")

    monkeypatch.setattr(tailscale_module.subprocess, "run", fake_run)

    funnel = TailscaleFunnel(port=8000)
    status = funnel.start()

    assert calls[0] == ["tailscale", "funnel", "status"]
    assert len(calls) == 1
    assert "https://machine.example.ts.net" in status
    assert funnel.status_text == status

    funnel.stop()
    assert funnel.status_text is None
    assert len(calls) == 1


def test_tailscale_funnel_configuration_failure_is_visible(monkeypatch):
    monkeypatch.setattr(tailscale_module.shutil, "which", lambda name: "tailscale")
    monkeypatch.setattr(
        tailscale_module.subprocess,
        "run",
        lambda *args, **kwargs: SimpleNamespace(
            returncode=1,
            stdout="",
            stderr="funnel configuration failed",
        ),
    )

    funnel = TailscaleFunnel(port=8000)
    with pytest.raises(TailscaleFunnelError, match="funnel configuration failed"):
        funnel.start()


def test_tailscale_funnel_status_failure_is_visible(monkeypatch):
    calls = 0
    monkeypatch.setattr(tailscale_module.shutil, "which", lambda name: "tailscale")

    def fake_run(*args, **kwargs):
        nonlocal calls
        calls += 1
        if calls == 1:
            return SimpleNamespace(returncode=1, stdout="", stderr="not configured")
        if calls == 2:
            return SimpleNamespace(returncode=0, stdout="", stderr="")
        return SimpleNamespace(returncode=1, stdout="", stderr="status failed")

    monkeypatch.setattr(tailscale_module.subprocess, "run", fake_run)

    funnel = TailscaleFunnel(port=8000)
    with pytest.raises(TailscaleFunnelError, match="status failed"):
        funnel.start()


def test_funnel_failure_does_not_block_local_server(monkeypatch, tmp_path, caplog):
    import mai.app.server as server

    class FailingFunnel:
        def start(self):
            raise TailscaleFunnelError("unexpected state: NoState")

    calendar_calls = []
    runtime = SimpleNamespace(close=lambda: None, model="test-model",
                              calendar=SimpleNamespace(refresh=calendar_calls.append))
    policy = SimpleNamespace(user_to_db_ids=lambda: {},
                             owners={"owner": SimpleNamespace(db_id="owner-db")})
    monkeypatch.setattr(server, "VoiceService", lambda: object())
    monkeypatch.setattr(server.AccessPolicy, "from_env_values", lambda **kwargs: policy)
    monkeypatch.setattr(server, "ChatSessionStore", lambda path: SimpleNamespace(migrate_db_id=lambda **kw: None))
    monkeypatch.setattr(server, "LoginRateLimiter", lambda path: object())
    runtime_options = {}

    def create_runtime(**kwargs):
        runtime_options.update(kwargs)
        return runtime

    monkeypatch.setattr(server, "MAIRuntime", create_runtime)

    def create_funnel(*, provider, port):
        assert provider == "tailscale" and port == 8000
        return FailingFunnel()

    monkeypatch.setattr(server, "create_hosting", create_funnel)
    monkeypatch.setenv("REMOTE_HOSTING_PROVIDER", "tailscale")

    async def check_startup():
        async with server.lifespan(server.app):
            assert server._runtime is runtime
            assert calendar_calls == ["owner-db"]
            assert runtime_options["llm_backend"] == "llamacpp"
            assert server._hosting is None
            assert (await server.health())["tailscale_funnel"] is False
        assert server._runtime is None

    asyncio.run(check_startup())
    assert "unexpected state: NoState" in caplog.text
    assert "local server remains available" in caplog.text


def test_tailscale_funnel_reconfigures_wrong_port(monkeypatch):
    calls = []
    monkeypatch.setattr(tailscale_module.shutil, "which", lambda name: "tailscale")

    def fake_run(args, **kwargs):
        calls.append(list(args))
        if len(calls) == 1:
            return SimpleNamespace(returncode=0, stdout="|-- / proxy http://127.0.0.1:8080", stderr="")
        if len(calls) == 2:
            return SimpleNamespace(returncode=0, stdout="", stderr="")
        return SimpleNamespace(returncode=0, stdout="|-- / proxy http://127.0.0.1:8000", stderr="")

    monkeypatch.setattr(tailscale_module.subprocess, "run", fake_run)
    assert "8000" in TailscaleFunnel(port=8000).start()
    assert calls == [
        ["tailscale", "funnel", "status"],
        ["tailscale", "funnel", "--bg", "--yes", "8000"],
        ["tailscale", "funnel", "status"],
    ]


def test_windows_fallback_without_path(monkeypatch, tmp_path):
    directory = tmp_path / "Tailscale"
    directory.mkdir()
    executable = directory / "tailscale.exe"
    executable.write_bytes(b"")
    monkeypatch.setattr(tailscale_module.shutil, "which", lambda name: None)
    monkeypatch.setattr(tailscale_module.sys, "platform", "win32")
    monkeypatch.setenv("ProgramFiles", str(tmp_path))
    assert tailscale_module._find_tailscale_executable() == str(executable)


def test_unix_without_path_has_no_windows_fallback(monkeypatch):
    monkeypatch.setattr(tailscale_module.shutil, "which", lambda name: None)
    monkeypatch.setattr(tailscale_module.sys, "platform", "linux")
    assert tailscale_module._find_tailscale_executable() is None
