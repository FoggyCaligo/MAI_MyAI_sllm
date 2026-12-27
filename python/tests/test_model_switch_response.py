"""Regression coverage for the model selection response contract."""
import asyncio
from types import SimpleNamespace
from unittest.mock import AsyncMock

import pytest

from mai.app import server
from mai.app.access import AccessRole


@pytest.mark.parametrize(("model", "status"), [
    ("openrouter:deepseek/example", "selected"),
    ("gguf-local", "loaded"),
    ("local:quantized", "loaded"),
])
def test_model_selection_status_follows_registered_cloud_models(monkeypatch, model, status):
    monkeypatch.setenv("OPENROUTER_API_KEY", "test-only")
    monkeypatch.setenv("MAI_OPENROUTER_MODELS", "deepseek/example")
    principal = SimpleNamespace(role=AccessRole.OWNER)
    runtime = SimpleNamespace(select_model=AsyncMock(return_value=model))
    monkeypatch.setattr(server, "_principal_from_authorization", lambda _: (None, principal))
    monkeypatch.setattr(server, "_get_runtime", lambda: runtime)

    response = asyncio.run(server.select_model(server.ModelSelectionRequest(model=model), None))

    assert response == {"model": model, "status": status}
    runtime.select_model.assert_awaited_once_with(model)
