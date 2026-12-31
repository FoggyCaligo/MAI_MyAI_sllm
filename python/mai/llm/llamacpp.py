"""Strict llama.cpp OpenAI-compatible chat adapter. No automatic provider fallback."""
from __future__ import annotations

import json
import base64
import logging
from collections.abc import Mapping
from typing import Any

import httpx

from .models import (
    ChatRequest, ModelConfig, ModelTurn, NativeToolCall,
    reasoning_state_from_wire, reasoning_state_to_wire, working_message,
)
from .llamacpp_router import SingleResidentRouter, RouterModelTransitionError, wait_for_gateway_ram
from .errors import ModelChatTimeoutError, ModelProtocolError, ModelRequestError
from .stream_diagnostics import stream_completion


class LlamaCppAdapter:
    def __init__(self, config: ModelConfig, *, client: httpx.AsyncClient | None = None,
                 router: SingleResidentRouter | None = None) -> None:
        self.config = config
        self._client = client
        self._router = router

    async def chat(self, request: ChatRequest) -> ModelTurn:
        if request.options:
            raise ValueError("llama.cpp does not support unrecognized generation options")
        source = {"provider": "llamacpp", "model": self.config.model}
        payload: dict[str, Any] = {
            "model": self.config.model,
            "messages": _openai_messages(request.messages, provider_state_source=source),
            "tools": [dict(tool) for tool in request.tools],
            "stream": False,
            "cache_prompt": True,  # in-memory KV prefix reuse; no cache files.
        }
        if self.config.max_output_tokens is not None:
            payload["max_tokens"] = self.config.max_output_tokens
        if request.response_format is not None:
            if isinstance(request.response_format, Mapping):
                payload["response_format"] = {"type": "json_schema", "json_schema": {
                    "name": "mai_response", "schema": dict(request.response_format), "strict": True,
                }}
            elif request.response_format == "json":
                payload["response_format"] = {"type": "json_object"}
            else:
                raise ValueError("Unsupported llama.cpp response format")
        async def send(client: httpx.AsyncClient) -> dict[str, Any]:
            # Always stream from llama.cpp, even without an observer. Previously
            # request-detached jobs used a blocking non-streaming POST, leaving
            # no visibility into active GPU token generation until timeout.
            return await wait_for_gateway_ram(lambda: stream_completion(
                client,
                self.config.host.rstrip("/") + "/v1/chat/completions",
                payload,
                timeout_seconds=self.config.request_timeout_seconds,
                on_timeout=request.on_timeout_diagnostic,
                on_progress=request.on_stream_progress,
            ))
        try:
            if self._client is None:
                async with httpx.AsyncClient() as client:
                    result = (await self._router.execute(self.config.model, client, send)
                              if self._router is not None else await send(client))
            else:
                result = (await self._router.execute(self.config.model, self._client, send)
                          if self._router is not None else await send(self._client))
        except (httpx.TimeoutException, TimeoutError) as exc:
            raise ModelChatTimeoutError("llama.cpp chat request timed out") from exc
        except httpx.HTTPStatusError as exc:
            raise ModelRequestError(
                f"llama.cpp chat HTTP {exc.response.status_code} "
                f"model={self.config.model}: {exc.response.text[:1000]}"
            ) from exc
        except (httpx.HTTPError, ValueError) as exc:
            raise ModelRequestError(
                f"llama.cpp chat request failed model={self.config.model}: {type(exc).__name__}: {exc}"
            ) from exc
        raw_usage = result.get("usage")
        usage = raw_usage if isinstance(raw_usage, dict) else {}
        logging.getLogger("uvicorn.error").info(
            "MAI model_usage purpose=%s model=%s provider=llamacpp input_tokens=%s output_tokens=%s total_tokens=%s cost=None",
            request.purpose, self.config.model, usage.get("prompt_tokens"),
            usage.get("completion_tokens"), usage.get("total_tokens"),
        )
        choices = result.get("choices")
        if not isinstance(choices, list) or not choices or not isinstance(choices[0], dict):
            raise ModelProtocolError("llama.cpp response missing choices")
        finish_reason = choices[0].get("finish_reason")
        if finish_reason == "length":
            raise ModelProtocolError(
                f"llama.cpp output limit reached (finish_reason={finish_reason!r}, "
                f"max_tokens={self.config.max_output_tokens}); "
                "incomplete response or tool calls rejected"
            )
        msg = choices[0].get("message")
        if not isinstance(msg, dict) or msg.get("role") != "assistant":
            raise ModelProtocolError("llama.cpp response missing assistant message")
        content = msg.get("content") or ""
        thinking = msg.get("reasoning_content") or ""
        if not isinstance(content, str) or not isinstance(thinking, str):
            raise ModelProtocolError("llama.cpp content and reasoning must be strings")
        # A successful HTTP response can still be an unusable generation.
        # Never treat empty structured-review content as valid JSON.
        if request.response_format is not None and not content.strip():
            choice = choices[0]
            finish = choice.get("finish_reason")
            usage = result.get("usage")
            reason_chars = len(thinking)
            raise ModelProtocolError(
                "llama.cpp structured response contains no JSON content "
                f"(finish_reason={finish!r}, reasoning_chars={reason_chars}, "
                f"usage={usage!r}); check context size, output budget, "
                "and model chat-template/reasoning compatibility"
            )
        raw_calls = msg.get("tool_calls") or []
        if not isinstance(raw_calls, list):
            raise ModelProtocolError("llama.cpp tool_calls must be an array")
        calls: list[NativeToolCall] = []
        for raw in raw_calls:
            if not isinstance(raw, dict) or not isinstance(raw.get("function"), dict):
                raise ModelProtocolError("llama.cpp malformed tool call")
            function = raw["function"]
            name, args = function.get("name"), function.get("arguments")
            if not isinstance(name, str) or not name.strip():
                raise ModelProtocolError("llama.cpp tool call missing function name")
            if isinstance(args, str):
                try:
                    args = json.loads(args)
                except json.JSONDecodeError as exc:
                    raise ModelProtocolError("llama.cpp tool arguments are invalid JSON") from exc
            if not isinstance(args, dict):
                raise ModelProtocolError("llama.cpp tool arguments must be an object")
            calls.append(NativeToolCall(name=name, arguments=args))
        assistant: dict[str, Any] = {
            "role": "assistant", "content": content, "_provider_state_source": source,
        }
        state = reasoning_state_from_wire(msg)
        if state:
            assistant["reasoning_state"] = state
        if calls:
            assistant["tool_calls"] = [
                {"type": "function", "function": {"name": c.name, "arguments": c.arguments}}
                for c in calls
            ]
            call_ids: set[str] = set()
            for raw, call in zip(raw_calls, assistant["tool_calls"], strict=True):
                call_id = raw.get("id")
                if call_id is None or call_id == "":
                    # Local servers can omit IDs; the existing deterministic pairing remains.
                    continue
                if not isinstance(call_id, str) or not call_id.strip():
                    raise ModelProtocolError("llama.cpp tool call ID must be nonempty text")
                if call_id in call_ids:
                    raise ModelProtocolError("duplicate llama.cpp tool call ID")
                call_ids.add(call_id)
                call["id"] = call_id
        return ModelTurn(content=content, thinking=thinking, tool_calls=tuple(calls), assistant_message=assistant)


def _openai_message(
    message: Mapping[str, Any], *, provider_state_source: Mapping[str, str] | None = None,
) -> dict[str, Any]:
    """Serialize a MAI message, forwarding opaque state only to its original model."""
    result = working_message(message)
    message_source = result.pop("_provider_state_source", None)
    state = result.pop("reasoning_state", None)
    same_source = provider_state_source is not None and message_source == provider_state_source
    if same_source and state is not None:
        result.update(reasoning_state_to_wire(state))
    images = result.pop("images", None)
    if images:
        if result.get("role") != "user" or not isinstance(images, (list, tuple)):
            raise ModelProtocolError("llama.cpp image inputs must belong to a user turn")
        content = result.get("content", "")
        if not isinstance(content, str):
            raise ModelProtocolError("multimodal user text must be a string")
        parts = [{"type": "text", "text": content}]
        for image_bytes in images:
            if not isinstance(image_bytes, bytes) or not image_bytes:
                raise ModelProtocolError("image input must contain nonempty bytes")
            # Detect supported input encoding by signature, without changing bytes.
            if image_bytes.startswith(b"\x89PNG\r\n\x1a\n"):
                mime = "image/png"
            elif image_bytes.startswith(b"\xff\xd8\xff"):
                mime = "image/jpeg"
            elif image_bytes.startswith(b"RIFF") and image_bytes[8:12] == b"WEBP":
                mime = "image/webp"
            else:
                raise ModelProtocolError("llama.cpp inline image must be PNG, JPEG or WebP")
            parts.append({"type": "image_url", "image_url": {
                "url": f"data:{mime};base64,{base64.b64encode(image_bytes).decode('ascii')}"
            }})
        result["content"] = parts
    calls = result.get("tool_calls")
    if calls is None:
        return result
    if not isinstance(calls, list):
        raise ModelProtocolError("outgoing tool_calls must be a list")
    normalized = []
    for call in calls:
        if not isinstance(call, dict) or not isinstance(call.get("function"), dict):
            raise ModelProtocolError("outgoing tool call is malformed")
        function = dict(call["function"])
        arguments = function.get("arguments")
        if not isinstance(arguments, dict):
            raise ModelProtocolError("outgoing tool-call arguments must be an object")
        function["arguments"] = json.dumps(arguments, ensure_ascii=False)
        normalized_call: dict[str, Any] = {"type": "function", "function": function}
        if same_source:
            call_id = call.get("id")
            if call_id is not None:
                if not isinstance(call_id, str) or not call_id.strip():
                    raise ModelProtocolError("outgoing provider tool call ID must be nonempty text")
                normalized_call["id"] = call_id
            elif provider_state_source["provider"] == "openrouter":
                raise ModelProtocolError("outgoing provider tool call is missing its ID")
        normalized.append(normalized_call)
    result["tool_calls"] = normalized
    return result

 
def _openai_messages(
    messages: Any, *, provider_state_source: Mapping[str, str] | None = None,
) -> list[dict[str, Any]]:
    """Pair Ollama-style tool result messages with stable OpenAI tool_call_id values."""
    out: list[dict[str, Any]] = []
    pending: list[tuple[str, str]] = []
    for turn_index, original in enumerate(messages):
        if original.get("role") == "tool":
            message = working_message(original)
            message.pop("reasoning_state", None)
            message.pop("_provider_state_source", None)
            tool_name = message.pop("tool_name", None)
            if not pending:
                raise ModelProtocolError("tool result without preceding assistant tool call")
            expected_name, call_id = pending.pop(0)
            if tool_name != expected_name:
                raise ModelProtocolError("tool result name does not match preceding tool call")
            message["tool_call_id"] = call_id
            out.append(message)
            continue
        normalized = _openai_message(original, provider_state_source=provider_state_source)
        if normalized.get("tool_calls"):
            batch_ids: set[str] = set()
            for index, tool_call in enumerate(normalized["tool_calls"]):
                call_id = tool_call.get("id", f"call_{turn_index}_{index}")
                if call_id in batch_ids:
                    raise ModelProtocolError("duplicate outgoing tool call ID")
                batch_ids.add(call_id)
                tool_call["id"] = call_id
                pending.append((tool_call["function"]["name"], call_id))
        out.append(normalized)
    if pending:
        raise ModelProtocolError("assistant tool calls are missing tool results")
    return out
