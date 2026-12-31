"""Streaming model-output diagnostics are not accepted as completed turns."""
from __future__ import annotations

import asyncio
import json

import httpx
import pytest

from mai.llm.llamacpp import LlamaCppAdapter
from mai.llm.models import ChatRequest, ModelConfig
from mai.llm.errors import ModelChatTimeoutError, ModelProtocolError


def frame(delta: dict, finish: str | None = None) -> bytes:
    return ("data: " + json.dumps({
        "choices": [{"index": 0, "delta": delta, "finish_reason": finish}],
    }) + "\n\n").encode()


def test_completed_stream_preserves_thinking_answer_and_tool_calls():
    seen = []
    def responder(request):
        body = json.loads(request.content)
        assert body["stream"] is True
        events = b"".join([
            frame({"role": "assistant", "reasoning_content": "think "}),
            frame({"reasoning_content": "more", "content": "hello"}),
            frame({"tool_calls": [{"index": 0, "id": "call_0",
                                   "function": {"name": "calculator", "arguments": '{"expression":'}}]}),
            frame({"tool_calls": [{"index": 0,
                                   "function": {"arguments": '"1+2"}'}}]}, "tool_calls"),
            b"data: [DONE]\n\n",
        ])
        return httpx.Response(200, content=events, headers={"content-type": "text/event-stream"})
    async def run():
        async with httpx.AsyncClient(transport=httpx.MockTransport(responder)) as client:
            adapter = LlamaCppAdapter(ModelConfig(model="local", host="http://test"), client=client)
            return await adapter.chat(ChatRequest(
                messages=[{"role": "user", "content": "test"}],
                on_timeout_diagnostic=seen.append,
            ))
    result = asyncio.run(run())
    assert result.thinking == "think more"
    assert result.content == "hello"
    assert result.tool_calls[0].name == "calculator"
    assert result.tool_calls[0].arguments == {"expression": "1+2"}
    assert seen == []


def test_timeout_preserves_partial_thinking_and_content_without_accepting_response():
    diagnostics = []

    class SlowStream(httpx.AsyncByteStream):
        async def __aiter__(self):
            yield frame({"reasoning_content": "I am still reasoning "})
            yield frame({"content": "unfinished answer"})
            await asyncio.sleep(0.1)
            yield frame({}, "stop")
            yield b"data: [DONE]\n\n"

        async def aclose(self):
            pass

    async def run():
        async with httpx.AsyncClient(transport=httpx.MockTransport(
            lambda request: httpx.Response(
                200, stream=SlowStream(),
                headers={"content-type": "text/event-stream"},
            )
        )) as client:
            adapter = LlamaCppAdapter(ModelConfig(
                model="local", host="http://test", request_timeout_seconds=0.02,
            ), client=client)
            return await adapter.chat(ChatRequest(
                messages=[{"role": "user", "content": "test"}],
                on_timeout_diagnostic=diagnostics.append,
            ))

    with pytest.raises(ModelChatTimeoutError):
        asyncio.run(run())
    assert len(diagnostics) == 1
    assert diagnostics[0]["thinking"] == "I am still reasoning "
    assert diagnostics[0]["content"] == "unfinished answer"
    assert diagnostics[0]["complete"] is False


def test_stream_missing_done_fails_protocol_contract():
    diagnostics = []
    async def run():
        events = frame({"content": "not done"}, "stop")
        async with httpx.AsyncClient(transport=httpx.MockTransport(
            lambda request: httpx.Response(200, content=events)
        )) as client:
            adapter = LlamaCppAdapter(ModelConfig(model="local", host="http://test"), client=client)
            return await adapter.chat(ChatRequest(
                messages=[{"role": "user", "content": "test"}],
                on_timeout_diagnostic=diagnostics.append,
            ))
    with pytest.raises(ModelProtocolError, match="did not complete"):
        asyncio.run(run())
    assert diagnostics == []


def test_json_compatibility_fallback_when_server_ignores_stream_request():
    def responder(request):
        assert json.loads(request.content)["stream"] is True
        return httpx.Response(200, json={
            "choices": [{"message": {"role": "assistant", "content": "ok"}}],
        })
    async def run():
        async with httpx.AsyncClient(transport=httpx.MockTransport(responder)) as client:
            adapter = LlamaCppAdapter(ModelConfig(model="local", host="http://test"), client=client)
            return await adapter.chat(ChatRequest(messages=[{"role":"user","content":"test"}]))
    assert asyncio.run(run()).content == "ok"


def test_streaming_without_timeout_diagnostics_still_yields_progress():
    progress = []
    def responder(request):
        assert json.loads(request.content)["stream"] is True
        return httpx.Response(
            200,
            content=b"".join([
                frame({"reasoning_content": "still thinking"}),
                frame({"content": "finished"}, "stop"),
                b"data: [DONE]\n\n",
            ]),
            headers={"content-type": "text/event-stream"},
        )
    async def run():
        async with httpx.AsyncClient(transport=httpx.MockTransport(responder)) as client:
            adapter = LlamaCppAdapter(ModelConfig(model="local", host="http://test"), client=client)
            return await adapter.chat(ChatRequest(
                messages=[{"role": "user", "content": "test"}],
                on_stream_progress=progress.append,
            ))
    result = asyncio.run(run())
    assert result.content == "finished"
    assert result.thinking == "still thinking"
    assert progress and progress[-1]["complete"] is True
    assert any(item["thinking"] == "still thinking" for item in progress)


def test_local_stream_reasoning_state_and_native_ids_survive_three_rounds():
    details_a = {"type": "reasoning.text", "text": "fixture A",
                 "id": "detail-a", "index": 0, "signature": "fixture-signature"}
    details_b = {"type": "reasoning.encrypted", "data": "opaque-fixture",
                 "id": "detail-b", "index": 1, "future": {"values": [1, 2]}}
    details_c = {"type": "reasoning.summary", "summary": "fixture C", "index": 0}
    requests = []

    def responder(request):
        body = json.loads(request.content)
        requests.append(body)
        history = body["messages"]
        assert all("_provider_state_source" not in item for item in history)
        if len(requests) == 1:
            frames = [
                frame({"role": "assistant", "reasoning_content": "first ",
                       "reasoning_details": [details_a]}),
                frame({"reasoning_content": "thought", "reasoning_details": [details_b]}),
                frame({"tool_calls": [
                    {"index": 0, "id": "local-A", "function": {
                        "name": "calculator", "arguments": "{}"}},
                    {"index": 1, "id": "local-B", "function": {
                        "name": "calculator", "arguments": "{}"}},
                ]}, "tool_calls"),
            ]
        elif len(requests) == 2:
            assert history[1]["reasoning_details"] == [details_a, details_b]
            assert history[1]["reasoning_content"] == "first thought"
            assert "thinking" not in history[1]
            assert [call["id"] for call in history[1]["tool_calls"]] == ["local-A", "local-B"]
            assert [item["tool_call_id"] for item in history[2:4]] == ["local-A", "local-B"]
            frames = [
                frame({"reasoning_content": "second thought", "reasoning_details": [details_c]}),
                frame({"tool_calls": [{"index": 0, "id": "local-C", "function": {
                    "name": "calculator", "arguments": "{}"}}]}, "tool_calls"),
            ]
        else:
            assert history[1]["reasoning_details"] == [details_a, details_b]
            assert history[4]["reasoning_details"] == [details_c]
            assert history[4]["reasoning_content"] == "second thought"
            assert history[4]["tool_calls"][0]["id"] == history[5]["tool_call_id"] == "local-C"
            frames = [frame({"content": "done"}, "stop")]
        return httpx.Response(200, content=b"".join(frames) + b"data: [DONE]\n\n",
                              headers={"content-type": "text/event-stream"})

    async def run():
        async with httpx.AsyncClient(transport=httpx.MockTransport(responder)) as client:
            adapter = LlamaCppAdapter(ModelConfig(model="local", host="http://test"), client=client)
            history = [{"role": "user", "content": "calculate"}]
            for thought, expected in (("first thought", [details_a, details_b]),
                                      ("second thought", [details_c])):
                turn = await adapter.chat(ChatRequest(messages=history))
                assert turn.reasoning_state == [
                    {"format": "reasoning_content", "data": thought},
                    {"format": "reasoning_details", "data": expected},
                ]
                assert not any(key in turn.assistant_message for key in ("thinking", "reasoning_content", "reasoning_details"))
                history.append(dict(turn.assistant_message))
                for call in turn.tool_calls:
                    history.append({"role": "tool", "tool_name": call.name, "content": "done"})
            final = await adapter.chat(ChatRequest(messages=history))
            assert final.content == "done"
            assert final.reasoning_state is None

    asyncio.run(run())
    assert len(requests) == 3


@pytest.mark.parametrize("details", [{}, "text", [None], ["text"]])
def test_local_stream_rejects_malformed_reasoning_array(details):
    from mai.llm.stream_diagnostics import PartialCompletion

    partial = PartialCompletion()
    data = json.dumps({"choices": [{"delta": {"reasoning_details": details}}]})
    with pytest.raises(ModelProtocolError, match="reasoning_details"):
        partial.consume(data)


def test_local_stream_preserves_empty_array_but_not_incomplete_state():
    from mai.llm.stream_diagnostics import PartialCompletion

    partial = PartialCompletion()
    partial.consume(json.dumps({"choices": [{"delta": {"reasoning_details": []},
                                            "finish_reason": "stop"}]}))
    assert "reasoning_details" not in partial.snapshot()
    with pytest.raises(ModelProtocolError, match="did not complete"):
        partial.completed_response()
    partial.consume("[DONE]")
    assert partial.completed_response()["choices"][0]["message"]["reasoning_details"] == []

def test_stream_preserves_usage_trailer():
    from mai.llm.stream_diagnostics import PartialCompletion
    partial = PartialCompletion()
    partial.consume(json.dumps({"choices": [{"delta": {"content": "ok"}, "finish_reason": "stop"}]}))
    usage = {"prompt_tokens": 11, "completion_tokens": 2, "total_tokens": 13}
    partial.consume(json.dumps({"choices": [], "usage": usage}))
    partial.consume("[DONE]")
    assert partial.completed_response()["usage"] == usage
