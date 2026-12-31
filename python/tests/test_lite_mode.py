"""Lite mode must never discover, load or contact the local model server."""
import asyncio
from unittest.mock import AsyncMock, Mock

import pytest

from mai.app import runtime as mod
from mai.app.selected_model import SelectedModelStore

CLOUD = "openrouter:provider/model"

def build(monkeypatch, tmp_path, cloud=(CLOUD,), model="local-default", explicit=None, memory=None):
    monkeypatch.setattr(mod, "configured_models", lambda: cloud)
    monkeypatch.delenv("MAI_LITE_MODEL", raising=False)
    monkeypatch.delenv('MAI_MEMORY_MODEL', raising=False)
    if memory is not None:
        monkeypatch.setenv('MAI_MEMORY_MODEL', memory)
    if explicit is not None:
        monkeypatch.setenv("MAI_LITE_MODEL", explicit)
    for name in ("DownloadLinkStore", "MemoryGraphRepository",
                 "SentenceBreakerSegmenter", "SqliteFtsConceptIndex",
                 "RecallService", "MemoryRuntime"):
        monkeypatch.setattr(mod, name, Mock())
    monkeypatch.setattr(mod, "SingleResidentRouter", Mock(side_effect=AssertionError("local router")))
    return mod.MAIRuntime(model=model, llm_backend="lite",
                          memory_db_path=tmp_path/"memory.sqlite3",
                          sentence_breaker_db_path=tmp_path/"break.sqlite3",
                          upload_root=tmp_path/"uploads")

def test_lite_start_and_model_access_without_local_files(monkeypatch, tmp_path):
    store = SelectedModelStore(tmp_path/"memory.sqlite3")
    store.write("last-local")
    runtime = build(monkeypatch, tmp_path)
    assert runtime.model == runtime.selected_model == CLOUD
    assert store.read(configured_default="x") == "last-local"
    assert runtime._llamacpp_router is None
    monkeypatch.setattr(mod.httpx, "AsyncClient", Mock(side_effect=AssertionError("local HTTP")))
    refresh = AsyncMock(return_value=(CLOUD,))
    monkeypatch.setattr(mod, "refresh_configured_models", refresh)
    from portable import llamacpp_model_catalog
    monkeypatch.setattr(llamacpp_model_catalog, "from_settings", Mock(side_effect=AssertionError("GGUF read")))
    assert asyncio.run(runtime.list_models()) == (CLOUD,)
    refresh.assert_awaited_once()
    assert runtime.model_labels() == {CLOUD:CLOUD}
    assert not runtime.model_supports_projector_vision(CLOUD)
    assert isinstance(runtime._adapter_for(CLOUD), mod.CloudAPIAdapter)
    assert isinstance(runtime._fact_extractor_for(CLOUD).adapter, mod.CloudAPIAdapter)
    with pytest.raises(ValueError):
        runtime._adapter_for("local-default")
    with pytest.raises(ValueError):
        runtime._fact_extractor_for("local-default")
    with pytest.raises(RuntimeError):
        asyncio.run(runtime.select_model("local-default"))
    assert asyncio.run(runtime.select_model(CLOUD)) == CLOUD

def test_lite_requires_explicit_choice_for_multiple_cloud_models(monkeypatch, tmp_path):
    with pytest.raises(ValueError, match="MAI_LITE_MODEL"):
        build(monkeypatch, tmp_path, cloud=(CLOUD,"openrouter:other/model"))
    with pytest.raises(ValueError, match="configured cloud model"):
        build(monkeypatch, tmp_path, cloud=())

def test_lite_reuses_saved_cloud_model(monkeypatch, tmp_path):
    SelectedModelStore(tmp_path/"memory.sqlite3").write(CLOUD)
    runtime = build(monkeypatch, tmp_path, cloud=(CLOUD,"openrouter:other/model"))
    assert runtime.model == runtime.selected_model == CLOUD

def test_lite_explicit_configured_model(monkeypatch, tmp_path):
    runtime = build(monkeypatch, tmp_path, cloud=(CLOUD,"openrouter:other/model"),
                    explicit="openrouter:other/model")
    assert runtime.model == runtime.selected_model == "openrouter:other/model"
    with pytest.raises(ValueError, match="MAI_LITE_MODEL"):
        build(monkeypatch, tmp_path, explicit="unavailable")

def test_independent_memory_model_lite(monkeypatch, tmp_path):
    other = "openrouter:provider/small"
    runtime = build(monkeypatch, tmp_path, cloud=(CLOUD, other),
                    explicit=CLOUD, memory=other)
    monkeypatch.setattr(mod.httpx, "AsyncClient", Mock(side_effect=AssertionError("local HTTP")))
    assert asyncio.run(runtime._resolve_memory_model(CLOUD, (CLOUD, other))) == other
    assert asyncio.run(runtime.select_model(other)) == other
    assert asyncio.run(runtime._resolve_memory_model(other, (CLOUD, other))) == other
    assert runtime._fact_extractor_for(other).adapter.config.model == "provider/small"
    assert runtime._adapter_for(CLOUD) is not runtime._fact_extractor_for(other).adapter


def test_memory_same_as_main_follows_current_selection(monkeypatch, tmp_path):
    other = "openrouter:provider/small"
    runtime = build(monkeypatch, tmp_path, cloud=(CLOUD, other), explicit=CLOUD)
    for selected in (CLOUD, other):
        assert asyncio.run(runtime._resolve_memory_model(selected, (CLOUD, other))) == selected


def test_independent_memory_model_rejects_local_in_lite(monkeypatch, tmp_path):
    with pytest.raises(ValueError, match="MAI_MEMORY_MODEL"):
        build(monkeypatch, tmp_path, memory="local-small")


def test_independent_memory_model_rejects_unregistered_cloud(monkeypatch, tmp_path):
    runtime = build(monkeypatch, tmp_path, memory="openrouter:provider/missing")
    refresh = AsyncMock(return_value=(CLOUD,))
    monkeypatch.setattr(mod, "refresh_configured_models", refresh)
    with pytest.raises(ValueError, match="MAI_MEMORY_MODEL is not registered"):
        asyncio.run(runtime._resolve_memory_model(CLOUD, (CLOUD,)))
    refresh.assert_awaited_once()


def test_normal_memory_model_can_use_local_with_cloud_main(monkeypatch):
    runtime = mod.MAIRuntime.__new__(mod.MAIRuntime)
    runtime.llm_backend = "llamacpp"
    runtime.memory_model = "local-small"
    runtime.list_models = AsyncMock(return_value=("local-small", CLOUD))
    assert asyncio.run(runtime._resolve_memory_model(CLOUD, (CLOUD,))) == "local-small"
    runtime.list_models.assert_awaited_once_with(refresh_cloud=False)
    runtime.list_models = AsyncMock(return_value=(CLOUD,))
    with pytest.raises(ValueError, match="MAI_MEMORY_MODEL is not registered"):
        asyncio.run(runtime._resolve_memory_model(CLOUD, (CLOUD,)))
