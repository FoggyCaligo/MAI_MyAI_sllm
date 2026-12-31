"""Offline tests for optional cloud provider adapters; no paid calls."""
import json

import pytest

from mai.llm.cloud_api import CloudAPIAdapter, configured_models
from mai.llm.models import ChatRequest, ModelConfig
from mai.llm.errors import ModelProtocolError


def test_model_allowlist_requires_key(monkeypatch):
    for provider in ("OPENAI", "ANTHROPIC", "OPENROUTER"):
        monkeypatch.delenv(provider + "_API_KEY", raising=False)
        monkeypatch.setenv("MAI_" + provider + "_MODELS", "sample-model")
    assert configured_models() == ()
    monkeypatch.setenv("OPENROUTER_API_KEY", "unused-test-key")
    assert configured_models() == ("openrouter:sample-model",)


def test_openrouter_tool_payload():
    adapter = CloudAPIAdapter("openrouter", ModelConfig(model="vendor/model"))
    request = ChatRequest(messages=({"role": "user", "content": "calculate"},),
                          tools=({"type": "function", "function": {
                              "name": "calculator", "parameters": {"type": "object", "properties": {}}}},))
    payload = adapter._openai_payload(request)
    assert payload["model"] == "vendor/model"
    assert payload["tools"][0]["function"]["name"] == "calculator"


def test_openai_tool_response_normalization():
    adapter = CloudAPIAdapter("openai", ModelConfig(model="example"))
    data = {"choices": [{"finish_reason": "tool_calls", "message": {
        "role": "assistant", "content": None,
        "tool_calls": [{"type": "function", "id": "call_123", "function": {
            "name": "calculator", "arguments": json.dumps({"expression": "1+1"})}}]}}]}
    turn = adapter._openai_turn(data, ChatRequest(messages=()))
    assert turn.tool_calls[0].arguments["expression"] == "1+1"
    assert turn.assistant_message["tool_calls"][0]["function"]["name"] == "calculator"


def test_anthropic_tool_use_roundtrip():
    adapter = CloudAPIAdapter("anthropic", ModelConfig(model="test"))
    request = ChatRequest(messages=(
        {"role": "system", "content": "system instructions"},
        {"role": "user", "content": "compute"},
        {"role": "assistant", "content": "", "tool_calls": [{
            "type": "function", "function": {"name": "calculator", "arguments": {"value": 1}}}]},
        {"role": "tool", "tool_name": "calculator", "content": "done"},
    ), tools=({"type": "function", "function": {
        "name": "calculator", "parameters": {"type": "object"}}},))
    payload = adapter._anthropic_payload(request)
    assert payload["system"] == "system instructions"
    assert payload["messages"][1]["content"][0]["type"] == "tool_use"
    assert payload["messages"][2]["content"][0]["type"] == "tool_result"
    turn = adapter._anthropic_turn({"content": [
        {"type": "tool_use", "id": "tool_1", "name": "calculator", "input": {"value": 2}}],
        "stop_reason": "tool_use"}, request)
    assert turn.tool_calls[0].arguments == {"value": 2}


def test_invalid_cloud_args_are_rejected():
    adapter = CloudAPIAdapter("openai", ModelConfig(model="test"))
    with pytest.raises(ModelProtocolError):
        adapter._openai_turn({"choices": [{"message": {
            "content": "", "tool_calls": [{"type": "function", "function": {
                "name": "x", "arguments": "{invalid"}}]}}]}, ChatRequest(messages=()))


def test_openrouter_reasoning_and_provider_ids_roundtrip(monkeypatch):
    import asyncio
    import httpx

    first_details = [
        {"type": "reasoning.text", "text": "public test fixture", "index": 0,
         "id": "reason-1", "signature": "fixture-signature", "format": "provider-format"},
        {"type": "reasoning.encrypted", "data": "opaque-fixture", "index": 1,
         "id": "reason-2", "extra": {"future_field": [1, 2]}},
    ]
    second_details = [{"type": "reasoning.summary", "summary": "fixture", "index": 0}]
    calls = [
        {"type": "function", "id": "provider-call-A", "function": {
            "name": "calculator", "arguments": '{"expression":"1+1"}'}},
        {"type": "function", "id": "provider-call-B", "function": {
            "name": "calculator", "arguments": '{"expression":"2+2"}'}},
    ]
    requests = []

    def responder(request):
        body = json.loads(request.content)
        requests.append(body)
        if len(requests) == 1:
            message = {"role": "assistant", "content": None,
                       "reasoning_details": first_details, "tool_calls": calls}
        elif len(requests) == 2:
            sent = body["messages"]
            assert sent[1]["reasoning_details"] == first_details
            assert [call["id"] for call in sent[1]["tool_calls"]] == [
                "provider-call-A", "provider-call-B"]
            assert [item["tool_call_id"] for item in sent[2:4]] == [
                "provider-call-A", "provider-call-B"]
            message = {"role": "assistant", "content": "",
                       "reasoning_details": second_details, "tool_calls": [
                           {"type": "function", "id": "provider-call-C",
                            "function": {"name": "calculator", "arguments": "{}"}}]}
        else:
            sent = body["messages"]
            assert sent[1]["reasoning_details"] == first_details
            assert sent[4]["reasoning_details"] == second_details
            assert sent[4]["tool_calls"][0]["id"] == sent[5]["tool_call_id"] == "provider-call-C"
            message = {"role": "assistant", "content": "done"}
        return httpx.Response(200, json={"choices": [{
            "finish_reason": "tool_calls" if message.get("tool_calls") else "stop",
            "message": message,
        }]})

    real_client = httpx.AsyncClient
    monkeypatch.setenv("OPENROUTER_API_KEY", "offline-test-fixture")
    monkeypatch.setattr(httpx, "AsyncClient", lambda **kwargs: real_client(
        transport=httpx.MockTransport(responder), **kwargs))

    async def run():
        adapter = CloudAPIAdapter("openrouter", ModelConfig(model="vendor/model"))
        history = [{"role": "user", "content": "calculate"}]
        tools = ({"type": "function", "function": {
            "name": "calculator", "parameters": {"type": "object"}}},)
        for expected in (first_details, second_details):
            turn = await adapter.chat(ChatRequest(messages=history, tools=tools))
            assert turn.reasoning_state == [{"format": "reasoning_details", "data": expected}]
            assert not any(key in turn.assistant_message for key in ("thinking", "reasoning_details", "reasoning_content"))
            history.append(dict(turn.assistant_message))
            for call in turn.tool_calls:
                history.append({"role": "tool", "tool_name": call.name, "content": "result"})
        final = await adapter.chat(ChatRequest(messages=history, tools=tools))
        assert final.content == "done"
        assert final.reasoning_state is None

    asyncio.run(run())
    assert len(requests) == 3


@pytest.mark.parametrize("details", [{}, "text", [None], ["text"]])
def test_openrouter_rejects_malformed_reasoning_details(details):
    adapter = CloudAPIAdapter("openrouter", ModelConfig(model="vendor/model"))
    with pytest.raises(ModelProtocolError, match="reasoning_details"):
        adapter._openai_turn({"choices": [{"message": {
            "content": "ok", "reasoning_details": details}}]}, ChatRequest(messages=()))


@pytest.mark.parametrize("ids", [[None], [""], ["duplicate", "duplicate"]])
def test_openrouter_rejects_missing_or_duplicate_provider_tool_ids(ids):
    adapter = CloudAPIAdapter("openrouter", ModelConfig(model="vendor/model"))
    calls = [{"type": "function", "id": value, "function": {
        "name": "calculator", "arguments": "{}"}} for value in ids]
    with pytest.raises(ModelProtocolError, match="tool call ID|tool call is missing"):
        adapter._openai_turn({"choices": [{"message": {
            "content": "", "tool_calls": calls}}]}, ChatRequest(messages=()))


def test_provider_reasoning_is_not_forwarded_to_other_adapters():
    from mai.llm.llamacpp import _openai_messages

    history = [
        {"role": "user", "content": "hello"},
        {"role": "assistant", "content": "", "reasoning_details": [
            {"type": "reasoning.encrypted", "data": "opaque-test"}],
         "tool_calls": [{"type": "function", "id": "provider-id",
                         "function": {"name": "calculator", "arguments": {}}}]},
        {"role": "tool", "tool_name": "calculator", "content": "done"},
    ]
    local = _openai_messages(history)
    assert "reasoning_details" not in local[1]
    assert local[1]["tool_calls"][0]["id"] == local[2]["tool_call_id"] == "call_1_0"
    openai = CloudAPIAdapter("openai", ModelConfig(model="example"))
    assert openai._openai_payload(ChatRequest(messages=history))["messages"] == local
    assert history[1]["reasoning_details"][0]["data"] == "opaque-test"


def test_openrouter_preserves_empty_reasoning_array():
    adapter = CloudAPIAdapter("openrouter", ModelConfig(model="vendor/model"))
    turn = adapter._openai_turn({"choices": [{"message": {
        "content": "ok", "reasoning_details": []}}]}, ChatRequest(messages=()))
    assert turn.reasoning_state == [{"format": "reasoning_details", "data": []}]


def test_provider_state_is_scoped_to_the_original_provider_and_model():
    from mai.llm.llamacpp import _openai_messages

    details = [{"type": "reasoning.encrypted", "data": "opaque-fixture"}]
    for source in ({"provider": "llamacpp", "model": "local-A"},
                   {"provider": "openrouter", "model": "vendor/A"}):
        history = [
            {"role": "user", "content": "calculate"},
            {"role": "assistant", "content": "", "_provider_state_source": source,
             "reasoning_state": [
                 {"format": "reasoning_content", "data": "fixture"},
                 {"format": "reasoning_details", "data": details}],
             "tool_calls": [{"type": "function", "id": "real-id", "function": {
                 "name": "calculator", "arguments": {}}}]},
            {"role": "tool", "tool_name": "calculator", "content": "done"},
        ]
        same = _openai_messages(history, provider_state_source=source)
        assert same[1]["reasoning_details"] == details
        assert same[1]["reasoning_content"] == "fixture"
        assert same[1]["tool_calls"][0]["id"] == same[2]["tool_call_id"] == "real-id"
        assert "_provider_state_source" not in same[1]
        assert "reasoning_state" not in same[1]
        for other in (None, {"provider": source["provider"], "model": "different"},
                      {"provider": "openrouter" if source["provider"] == "llamacpp" else "llamacpp",
                       "model": source["model"]}):
            sent = _openai_messages(history, provider_state_source=other)
            assert "reasoning_details" not in sent[1]
            assert "reasoning_content" not in sent[1]
            assert "_provider_state_source" not in sent[1]
            assert "reasoning_state" not in sent[1]
            assert sent[1]["tool_calls"][0]["id"] == sent[2]["tool_call_id"] == "call_1_0"


def test_openrouter_thinking_is_diagnostic_only_and_state_is_opaque():
    adapter = CloudAPIAdapter("openrouter", ModelConfig(model="vendor/model"))
    details = [{"type": "reasoning.text", "text": "provider text", "signature": "sig"},
               {"type": "reasoning.encrypted", "data": "opaque"}]
    turn = adapter._openai_turn({"choices": [{"message": {
        "content": "ok", "reasoning": "readable diagnostic", "reasoning_details": details,
    }}]}, ChatRequest(messages=()))
    assert turn.thinking == "readable diagnostic"
    assert turn.reasoning_state == [{"format": "reasoning_details", "data": details}]
    assert "thinking" not in turn.assistant_message
    assert "reasoning" not in turn.assistant_message
    assert "reasoning_details" not in turn.assistant_message
    request = adapter._openai_payload(ChatRequest(messages=(turn.assistant_message,)))
    assert request["messages"][0]["reasoning_details"] == details
    assert "reasoning_state" not in request["messages"][0]
    assert "readable diagnostic" not in str(request)
    detail_only = adapter._openai_turn({"choices": [{"message": {
        "content": "ok", "reasoning_details": details,
    }}]}, ChatRequest(messages=()))
    assert detail_only.thinking == "provider text"


@pytest.mark.parametrize("state", [
    "bad", [{"format": "unknown", "data": "fixture"}],
    [{"format": "reasoning_content", "data": []}],
    [{"format": "reasoning_details", "data": "fixture"}],
    [{"format": "reasoning_content", "data": "a"},
     {"format": "reasoning_content", "data": "b"}],
])
def test_invalid_internal_reasoning_state_fails_before_request(state):
    from mai.llm.llamacpp import _openai_messages
    source = {"provider": "openrouter", "model": "vendor/model"}
    with pytest.raises(ModelProtocolError):
        _openai_messages([{"role": "assistant", "content": "", "reasoning_state": state,
                           "_provider_state_source": source}], provider_state_source=source)
def test_flex_fallback(monkeypatch):
    import asyncio
    import httpx
    from mai.llm import cloud_api
    monkeypatch.setenv("OPENROUTER_API_KEY", "offline")
    monkeypatch.setenv("OPENROUTER_SERVICE_TIER", "flex")
    monkeypatch.setenv("OPENROUTER_FLEX_FALLBACK", "true")
    monkeypatch.setenv("OPENROUTER_FLEX_TIMEOUT", "120")
    calls = []
    class Client:
        def __init__(self, **kwargs):
            pass
        async def __aenter__(self):
            return self
        async def __aexit__(self, *args):
            pass
        async def post(self, endpoint, json, headers):
            calls.append(json["service_tier"])
            req = httpx.Request("POST", endpoint)
            if len(calls) == 1:
                return httpx.Response(503, request=req)
            return httpx.Response(200, request=req, json={"choices": [{"message": {"content": "ok"}, "finish_reason": "stop"}]})
    monkeypatch.setattr(cloud_api.httpx, "AsyncClient", Client)
    adapter = CloudAPIAdapter("openrouter", ModelConfig(model="vendor/model"))
    asyncio.run(adapter.chat(ChatRequest(messages=())))
    assert calls == ["flex", "default"]


@pytest.mark.parametrize("model", ["deepseek/deepseek-v4-pro", "deepseek/deepseek-v4.1-flash"])
def test_private_provider_policy_is_preserved_on_flex_retry(monkeypatch, model):
    import asyncio
    import httpx
    from mai.llm import cloud_api

    monkeypatch.setenv("OPENROUTER_API_KEY", "offline")
    monkeypatch.setenv("OPENROUTER_PRIVATE_PROVIDER_ALLOWLIST", '{"deepseek":["deepinfra"]}')
    monkeypatch.setenv("OPENROUTER_SERVICE_TIER", "flex")
    monkeypatch.setenv("OPENROUTER_FLEX_FALLBACK", "true")
    calls = []

    class Client:
        def __init__(self, **kwargs):
            pass
        async def __aenter__(self):
            return self
        async def __aexit__(self, *args):
            pass
        async def post(self, endpoint, json, headers):
            calls.append(json)
            req = httpx.Request("POST", endpoint)
            if len(calls) == 1:
                return httpx.Response(503, request=req)
            return httpx.Response(200, request=req, json={"choices": [
                {"message": {"content": "ok"}, "finish_reason": "stop"}]})

    monkeypatch.setattr(cloud_api.httpx, "AsyncClient", Client)
    adapter = CloudAPIAdapter("openrouter", ModelConfig(model=model))
    asyncio.run(adapter.chat(ChatRequest(messages=())))
    assert [call["service_tier"] for call in calls] == ["flex", "default"]
    assert all(call["provider"] == {
        "only": ["deepinfra"], "data_collection": "deny", "zdr": True,
        "allow_fallbacks": False,
    } for call in calls)


def test_private_provider_policy_does_not_change_other_models(monkeypatch):
    monkeypatch.setenv("OPENROUTER_PRIVATE_PROVIDER_ALLOWLIST", '{"deepseek":["deepinfra"]}')
    adapter = CloudAPIAdapter("openrouter", ModelConfig(model="openai/gpt-6-luna"))
    assert "provider" not in adapter._openai_payload(ChatRequest(messages=()))
    direct = CloudAPIAdapter("openai", ModelConfig(model="deepseek/deepseek-v4-pro"))
    assert "provider" not in direct._openai_payload(ChatRequest(messages=()))


@pytest.mark.parametrize("invalid", ["not-json", "null", '{"deepseek":[]}', '{"deepseek":"deepinfra"}'])
def test_invalid_private_provider_policy_fails_before_request(monkeypatch, invalid):
    monkeypatch.setenv("OPENROUTER_PRIVATE_PROVIDER_ALLOWLIST", invalid)
    adapter = CloudAPIAdapter("openrouter", ModelConfig(model="deepseek/deepseek-v4-pro"))
    with pytest.raises(ValueError, match="OPENROUTER_PRIVATE_PROVIDER_ALLOWLIST"):
        adapter._openai_payload(ChatRequest(messages=()))

def test_cloud_usage_log_distinguishes_memory_and_main(monkeypatch, caplog):
    import asyncio
    import httpx
    import logging
    from mai.llm import cloud_api
    monkeypatch.setenv("OPENROUTER_API_KEY", "offline")
    monkeypatch.setenv("OPENROUTER_SERVICE_TIER", "default")

    class Client:
        def __init__(self, **kwargs):
            pass
        async def __aenter__(self):
            return self
        async def __aexit__(self, *args):
            pass
        async def post(self, endpoint, json, headers):
            assert "purpose" not in json
            return httpx.Response(200, request=httpx.Request("POST", endpoint), json={
                "choices": [{"message": {"content": "ok"}, "finish_reason": "stop"}],
                "usage": {"prompt_tokens": 42, "completion_tokens": 5,
                          "total_tokens": 47, "cost": 0.001},
            })

    monkeypatch.setattr(cloud_api.httpx, "AsyncClient", Client)
    adapter = CloudAPIAdapter("openrouter", ModelConfig(model="vendor/small"))
    with caplog.at_level(logging.INFO, logger="uvicorn.error"):
        for purpose in ("main", "memory", "verifier"):
            asyncio.run(adapter.chat(ChatRequest(messages=(), purpose=purpose)))
    for purpose in ("main", "memory", "verifier"):
        assert f"purpose={purpose} model=openrouter:vendor/small" in caplog.text
    assert "input_tokens=42 output_tokens=5 total_tokens=47 cost=0.001" in caplog.text

def test_openrouter_catalog_detects_image_capability_for_explicit_allowlist(monkeypatch):
    import asyncio
    import httpx
    from mai.llm import cloud_api
    monkeypatch.setenv("OPENROUTER_API_KEY", "offline-vision")
    monkeypatch.setenv("MAI_OPENROUTER_MODELS", "vendor/vision,vendor/text")
    monkeypatch.setattr(cloud_api, "_openrouter_catalog_key", None)
    monkeypatch.setattr(cloud_api, "_openrouter_catalog_vision_ids", frozenset())
    calls = []
    class Client:
        def __init__(self, **kwargs): pass
        async def __aenter__(self): return self
        async def __aexit__(self, *args): pass
        async def get(self, endpoint, **kwargs):
            calls.append(endpoint)
            return httpx.Response(200, request=httpx.Request("GET", endpoint), json={"data": [
                {"id": "vendor/vision", "architecture": {"input_modalities": ["text", "image"]}},
                {"id": "vendor/text", "architecture": {"input_modalities": ["text"]}},
                {"id": "vendor/not-allowed", "architecture": {"input_modalities": ["image"]}},
            ]})
    monkeypatch.setattr(cloud_api.httpx, "AsyncClient", Client)
    async def check():
        assert await cloud_api.openrouter_supports_vision("openrouter:vendor/vision")
        assert not await cloud_api.openrouter_supports_vision("openrouter:vendor/text")
        assert not await cloud_api.openrouter_supports_vision("openrouter:vendor/not-allowed")
    asyncio.run(check())
    assert len(calls) == 1


def test_memory_tier_override_does_not_change_main_tier(monkeypatch):
    import asyncio
    import httpx
    from mai.llm import cloud_api
    monkeypatch.setenv("OPENROUTER_API_KEY", "offline")
    monkeypatch.setenv("OPENROUTER_SERVICE_TIER", "flex")
    monkeypatch.setenv("MAI_MEMORY_SERVICE_TIER", "default")
    calls = []
    class Client:
        def __init__(self, **kwargs): pass
        async def __aenter__(self): return self
        async def __aexit__(self, *args): pass
        async def post(self, endpoint, json, headers):
            calls.append(json["service_tier"])
            return httpx.Response(200, request=httpx.Request("POST", endpoint), json={"choices": [{"message": {"content": "ok"}, "finish_reason": "stop"}]})
    monkeypatch.setattr(cloud_api.httpx, "AsyncClient", Client)
    adapter = CloudAPIAdapter("openrouter", ModelConfig(model="vendor/model"))
    asyncio.run(adapter.chat(ChatRequest(messages=(), purpose="memory")))
    asyncio.run(adapter.chat(ChatRequest(messages=())))
    assert calls == ["default", "flex"]
