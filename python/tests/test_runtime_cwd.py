import asyncio
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import AsyncMock

import pytest

from mai.app import runtime as runtime_module
from mai.app.access import AccessPrincipal, AccessRole


@pytest.mark.parametrize("cwd_kind", ["str", "path", "default"])
def test_runtime_cwd_and_memory_cleanup(tmp_path, monkeypatch, cwd_kind):
    monkeypatch.chdir(tmp_path)
    monkeypatch.setattr(runtime_module, "SentenceBreakerSegmenter",
                        lambda **kwargs: SimpleNamespace(close=lambda: None))
    cwd = {"str": str(tmp_path), "path": tmp_path, "default": None}[cwd_kind]
    runtime = runtime_module.MAIRuntime(
        model="test", memory_db_path=tmp_path / "memory.db",
        sentence_breaker_db_path=tmp_path / "segmenter.db",
        upload_root=tmp_path / "uploads", cwd=cwd,
    )
    principal = AccessPrincipal(user_id="owner", db_id="owner", role=AccessRole.OWNER)
    cleanup_paths = []
    try:
        assert isinstance(runtime.cwd, Path)
        assert runtime.cwd == tmp_path.resolve()
        monkeypatch.setattr(runtime.memory, "extract_facts", AsyncMock(return_value=()))
        monkeypatch.setattr(runtime.memory, "record_raw_user_evidence", lambda *args: None)
        monkeypatch.setattr(runtime.memory, "finish_turn", AsyncMock())
        monkeypatch.setattr(runtime_module, "clean_tmp_contents", cleanup_paths.append)
        asyncio.run(runtime._postprocess_memory(
            prompt="test", previous_assistant_message=None, final_answer="answer",
            principal=principal, tool_executions=(), fact_extractor=None,
        ))
        runtime.memory.finish_turn.assert_awaited_once()
        assert cleanup_paths == [tmp_path.resolve() / "tmp"]
    finally:
        runtime.close()
