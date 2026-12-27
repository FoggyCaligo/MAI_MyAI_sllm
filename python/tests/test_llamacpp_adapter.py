import asyncio
import httpx
import pytest

from mai.llm.llamacpp import LlamaCppAdapter, _openai_message, _openai_messages
from mai.llm.models import ChatRequest, ModelConfig
from mai.llm.errors import ModelProtocolError


def test_llamacpp_tool_call_and_thinking_round_trip():
    captured = []
    def responder(request):
        import json
        captured.append(json.loads(request.content))
        return httpx.Response(200, json={"choices": [{"message": {
            "role": "assistant", "content": "", "reasoning_content": "memory needed",
            "tool_calls": [{"type": "function", "function": {
                "name": "memory_search", "arguments": "{\"keyword\":\"취미\"}"
            }}],
        }}]})
    async def run():
        async with httpx.AsyncClient(transport=httpx.MockTransport(responder)) as client:
            adapter = LlamaCppAdapter(ModelConfig(model="local", host="http://test", think=True), client=client)
            return await adapter.chat(ChatRequest(messages=[{"role":"user","content":"hello"}]))
    result = asyncio.run(run())
    assert result.thinking == "memory needed"
    assert result.tool_calls[0].arguments == {"keyword": "취미"}
    assert "reasoning_effort" not in captured[0]


def test_outgoing_tool_calls_serialized_to_openai_format():
    message = _openai_message({"role":"assistant","content":"","tool_calls":[
        {"type":"function","function":{"name":"memory_search","arguments":{"node_id":42}}}
    ]})
    assert message["tool_calls"][0]["function"]["arguments"] == '{"node_id": 42}'


def test_malformed_response_fails_visibly():
    async def run():
        async with httpx.AsyncClient(transport=httpx.MockTransport(
            lambda request: httpx.Response(200, json={"choices": []})
        )) as client:
            adapter = LlamaCppAdapter(ModelConfig(model="local", host="http://test"), client=client)
            return await adapter.chat(ChatRequest(messages=[{"role":"user","content":"hi"}]))
    with pytest.raises(ModelProtocolError):
        asyncio.run(run())


def test_tool_result_history_preserves_call_identity():
    turns = _openai_messages([
        {"role": "user", "content": "기억 조회"},
        {"role": "assistant", "content": "", "tool_calls": [
            {"type": "function", "function": {"name": "memory_search", "arguments": {"keyword": "취미"}}}
        ]},
        {"role": "tool", "tool_name": "memory_search", "content": "[]"},
    ])
    identifier = turns[1]["tool_calls"][0]["id"]
    assert turns[2]["tool_call_id"] == identifier
    assert turns[2]["role"] == "tool"
    assert "tool_name" not in turns[2]


def test_empty_structured_verifier_response_is_protocol_error_with_diagnostics():
    import json
    async def run():
        def reply(request):
            body = json.loads(request.content)
            assert body["model"] == "mai-verifier"
            assert body["response_format"]["type"] == "json_schema"
            return httpx.Response(200, json={
                "choices": [{"finish_reason": "length",
                             "message": {"role": "assistant", "content": "",
                                         "reasoning_content": "not finished"}}],
                "usage": {"prompt_tokens": 7800, "completion_tokens": 391},
            })
        async with httpx.AsyncClient(transport=httpx.MockTransport(reply)) as client:
            adapter = LlamaCppAdapter(ModelConfig(model="mai-verifier", host="http://test"), client=client)
            return await adapter.chat(ChatRequest(
                messages=[{"role": "user", "content": "review"}],
                think=False,
                response_format={"type": "object", "properties": {"ok": {"type": "boolean"}},
                                 "required": ["ok"]},
            ))
    with pytest.raises(ModelProtocolError, match="finish_reason='length'"):
        asyncio.run(run())


def test_llamacpp_omits_reasoning_effort_for_all_think_requests():
    captured = []

    def responder(request):
        import json
        captured.append(json.loads(request.content))
        return httpx.Response(200, json={"choices": [{"message": {
            "role": "assistant", "content": "ok", "reasoning_content": ""}}]})

    async def run():
        async with httpx.AsyncClient(transport=httpx.MockTransport(responder)) as client:
            for think in (True, False, None):
                adapter = LlamaCppAdapter(ModelConfig(model="local", host="http://test", think=True), client=client)
                result = await adapter.chat(ChatRequest(
                    messages=[{"role": "user", "content": "test"}], think=think,
                ))
                assert result.content == "ok"

    asyncio.run(run())
    assert len(captured) == 3
    assert all("reasoning_effort" not in request for request in captured)


def test_llamacpp_max_tokens_is_sent_as_openai_payload_field():
    import json
    captured = []
    def responder(request):
        captured.append(json.loads(request.content))
        return httpx.Response(200, json={"choices": [{
            "finish_reason": "stop",
            "message": {"role": "assistant", "content": "ok"},
        }]})
    async def run():
        async with httpx.AsyncClient(transport=httpx.MockTransport(responder)) as client:
            adapter = LlamaCppAdapter(ModelConfig(
                model="local", host="http://test", max_output_tokens=32768,
            ), client=client)
            return await adapter.chat(ChatRequest(messages=[{"role":"user","content":"hello"}]))
    assert asyncio.run(run()).content == "ok"
    assert captured[0]["max_tokens"] == 32768
    assert "reasoning_effort" not in captured[0]


def test_llamacpp_rejects_output_truncated_before_answer_or_tool_completion():
    import json
    def responder(request):
        assert json.loads(request.content)["max_tokens"] == 32768
        return httpx.Response(200, json={"choices": [{
            "finish_reason": "length",
            "message": {"role": "assistant", "content": "partial answer",
                        "tool_calls": []},
        }]})
    async def run():
        async with httpx.AsyncClient(transport=httpx.MockTransport(responder)) as client:
            adapter = LlamaCppAdapter(ModelConfig(
                model="local", host="http://test", max_output_tokens=32768,
            ), client=client)
            await adapter.chat(ChatRequest(messages=[{"role":"user","content":"hello"}]))
    with pytest.raises(ModelProtocolError, match="output limit reached"):
        asyncio.run(run())


@pytest.mark.parametrize("invalid", [0, -1, True, 1.5, "32768"])
def test_llamacpp_typed_output_token_limit_rejects_invalid_values(invalid):
    with pytest.raises(ValueError, match="max_output_tokens"):
        ModelConfig(model="local", max_output_tokens=invalid)


def test_local_native_reasoning_content_and_optional_structured_state():
    import json

    requests = []

    def responder(request):
        body = json.loads(request.content)
        requests.append(body)
        if len(requests) == 1:
            message = {"role": "assistant", "content": "", "reasoning_content": "local thought",
                       "tool_calls": [{"type": "function", "function": {
                           "name": "calculator", "arguments": "{}"}}]}
        elif len(requests) == 2:
            history = body["messages"]
            assert history[1]["reasoning_content"] == "local thought"
            assert "reasoning_details" not in history[1]
            assert history[1]["tool_calls"][0]["id"] == history[2]["tool_call_id"] == "call_1_0"
            message = {"role": "assistant", "content": "answer", "reasoning_details": [
                {"type": "reasoning.encrypted", "data": "opaque-fixture"}]}
        else:
            assert body["messages"][3]["reasoning_details"] == [
                {"type": "reasoning.encrypted", "data": "opaque-fixture"}]
            message = {"role": "assistant", "content": "done"}
        return httpx.Response(200, json={"choices": [{"message": message}]})

    async def run():
        async with httpx.AsyncClient(transport=httpx.MockTransport(responder)) as client:
            adapter = LlamaCppAdapter(ModelConfig(model="local", host="http://test"), client=client)
            history = [{"role": "user", "content": "calculate"}]
            first = await adapter.chat(ChatRequest(messages=history))
            assert first.reasoning_state == [{"format": "reasoning_content", "data": "local thought"}]
            assert first.thinking == "local thought"
            history += [first.assistant_message, {"role": "tool",
                        "tool_name": "calculator", "content": "result"}]
            second = await adapter.chat(ChatRequest(messages=history))
            assert second.reasoning_state == [{"format": "reasoning_details", "data": [{"type": "reasoning.encrypted", "data": "opaque-fixture"}]}]
            history += [second.assistant_message, {"role": "user", "content": "continue"}]
            assert (await adapter.chat(ChatRequest(messages=history))).content == "done"

    asyncio.run(run())


@pytest.mark.parametrize("details", [{}, "text", [None]])
def test_local_json_rejects_invalid_reasoning_details(details):
    async def run():
        async with httpx.AsyncClient(transport=httpx.MockTransport(
            lambda request: httpx.Response(200, json={"choices": [{"message": {
                "role": "assistant", "content": "ok", "reasoning_details": details,
            }}]}))) as client:
            adapter = LlamaCppAdapter(ModelConfig(model="local", host="http://test"), client=client)
            await adapter.chat(ChatRequest(messages=[]))
    with pytest.raises(ModelProtocolError, match="reasoning_details"):
        asyncio.run(run())
