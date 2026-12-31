"""Strict streaming assembler for diagnosing incomplete llama.cpp chat responses.

Only a fully terminated stream can produce a normal chat completion. Partial
text is available to the caller exclusively for failure-only audit recording.
"""
from __future__ import annotations

import asyncio
import json
import logging
import os
import time
from dataclasses import dataclass, field
from typing import Any, Callable

import httpx

from .llamacpp_router import RAM_WAIT_HEADER
from .reasoning_monitor import ReasoningMonitor
from .errors import ModelProtocolError, ReasoningLoopDetected

_LOG = logging.getLogger("uvicorn.error")


@dataclass
class PartialCompletion:
    thinking_parts: list[str] = field(default_factory=list)
    content_parts: list[str] = field(default_factory=list)
    tool_fragments: dict[int, dict[str, str]] = field(default_factory=dict)
    finish_reason: str | None = None
    saw_done: bool = False
    chunks: int = 0
    reasoning_diagnostics: dict[str, Any] | None = None
    reasoning_details: list[dict[str, Any]] | None = None
    usage: dict[str, Any] | None = None

    def snapshot(self) -> dict[str, Any]:
        return {
            "thinking": "".join(self.thinking_parts),
            "content": "".join(self.content_parts),
            "tool_fragments": [
                {"index": index, **parts}
                for index, parts in sorted(self.tool_fragments.items())
            ],
            "chunks": self.chunks,
            "finish_reason": self.finish_reason,
            "complete": self.saw_done,
            "reasoning_diagnostics": self.reasoning_diagnostics,
        }

    def consume(self, data: str) -> None:
        if data == "[DONE]":
            if self.finish_reason is None:
                raise ModelProtocolError("llama.cpp stream ended without finish_reason")
            self.saw_done = True
            return
        try:
            chunk = json.loads(data)
        except json.JSONDecodeError as exc:
            raise ModelProtocolError("llama.cpp streaming chunk is not valid JSON") from exc
        if not isinstance(chunk, dict):
            raise ModelProtocolError("llama.cpp streaming chunk must be an object")
        if isinstance(chunk.get("usage"), dict):
            self.usage = chunk["usage"]
        choices = chunk.get("choices")
        if not isinstance(choices, list):
            raise ModelProtocolError("llama.cpp streaming choices must be a list")
        if not choices:
            return  # Usage-only trailer, not a model delta.
        if len(choices) != 1 or not isinstance(choices[0], dict):
            raise ModelProtocolError("llama.cpp streaming response must have one choice")
        choice = choices[0]
        if choice.get("index", 0) != 0:
            raise ModelProtocolError("llama.cpp streaming choice index must be 0")
        delta = choice.get("delta")
        if not isinstance(delta, dict):
            raise ModelProtocolError("llama.cpp streaming choice missing delta")
        for source, target in (("reasoning_content", self.thinking_parts), ("content", self.content_parts)):
            part = delta.get(source)
            if part is not None:
                if not isinstance(part, str):
                    raise ModelProtocolError(f"llama.cpp streaming {source} must be text")
                target.append(part)
        details = delta.get("reasoning_details")
        if details is not None:
            if not isinstance(details, list) or any(not isinstance(item, dict) for item in details):
                raise ModelProtocolError("llama.cpp streaming reasoning_details must be an array of objects")
            if self.reasoning_details is None:
                self.reasoning_details = []
            self.reasoning_details.extend(details)
        calls = delta.get("tool_calls", [])
        if not isinstance(calls, list):
            raise ModelProtocolError("llama.cpp streaming tool_calls must be a list")
        for call in calls:
            if not isinstance(call, dict) or type(call.get("index")) is not int or call["index"] < 0:
                raise ModelProtocolError("llama.cpp streaming tool call missing index")
            parts = self.tool_fragments.setdefault(call["index"], {"id": "", "name": "", "arguments": ""})
            identifier = call.get("id")
            if identifier is not None:
                if not isinstance(identifier, str):
                    raise ModelProtocolError("llama.cpp streaming tool call id must be text")
                parts["id"] += identifier
            function = call.get("function")
            if function is not None:
                if not isinstance(function, dict):
                    raise ModelProtocolError("llama.cpp streaming tool call function must be an object")
                for key in ("name", "arguments"):
                    fragment = function.get(key)
                    if fragment is not None:
                        if not isinstance(fragment, str):
                            raise ModelProtocolError(f"llama.cpp streaming tool call {key} must be text")
                        parts[key] += fragment
        finish = choice.get("finish_reason")
        if finish is not None:
            if not isinstance(finish, str):
                raise ModelProtocolError("llama.cpp streaming finish_reason must be text")
            self.finish_reason = finish
        self.chunks += 1

    def ready_tool_call_count(self) -> int:
        """Count tool calls with a complete function name and JSON object arguments."""
        count = 0
        for parts in self.tool_fragments.values():
            if not parts["name"].strip() or not parts["arguments"].strip():
                continue
            try:
                arguments = json.loads(parts["arguments"])
            except json.JSONDecodeError:
                continue  # Still assembling: not an executable tool call yet.
            if isinstance(arguments, dict):
                count += 1
        return count

    def completed_response(self) -> dict[str, Any]:
        if not self.saw_done or self.finish_reason is None:
            raise ModelProtocolError("llama.cpp streaming response did not complete")
        calls = [
            {"type": "function", "id": fragments["id"], "function": {
                "name": fragments["name"], "arguments": fragments["arguments"],
            }}
            for _, fragments in sorted(self.tool_fragments.items())
        ]
        message = {
            "role": "assistant",
            "reasoning_content": "".join(self.thinking_parts),
            "content": "".join(self.content_parts),
            "tool_calls": calls,
        }
        if self.reasoning_details is not None:
            message["reasoning_details"] = self.reasoning_details
        result = {"choices": [{"finish_reason": self.finish_reason, "message": message}]}
        if self.usage is not None:
            result["usage"] = self.usage
        return result


async def stream_completion(
    client: httpx.AsyncClient,
    url: str,
    payload: dict[str, Any],
    *,
    timeout_seconds: float,
    on_timeout: Callable[[dict[str, Any]], None] | None = None,
    on_progress: Callable[[dict[str, Any]], None] | None = None,
) -> dict[str, Any]:
    partial = PartialCompletion()
    stream_payload = {**payload, "stream": True}
    last_progress_at = 0.0
    stream_started = time.monotonic()
    last_logged_at = stream_started
    last_monitor_at = stream_started
    monitor = (ReasoningMonitor() if os.environ.get("AGENT_REASONING_MONITOR_ENABLED", "true").strip().lower() in {"true", "1", "yes"} else None)
    last_monitor_status: str | None = None
    try:
        # An absolute deadline is necessary: a model emitting tokens forever
        # must still time out even though each socket read succeeds.
        async with asyncio.timeout(timeout_seconds):
            async with client.stream(
                "POST", url, json=stream_payload, timeout=timeout_seconds,
                headers={RAM_WAIT_HEADER: "client"},
            ) as response:
                # HTTP errors can arrive as unread streams. Buffer only the
                # error response so the adapter can report its status and body
                # without masking the original failure with ResponseNotRead.
                if response.is_error:
                    await response.aread()
                response.raise_for_status()
                # Older llama.cpp adapters and controlled test doubles can
                # return an ordinary JSON completion despite stream=true.
                # Preserve compatibility, but use incremental SSE whenever
                # the provider supports it.
                if response.headers.get("content-type", "").lower().startswith("application/json"):
                    result = await response.aread()
                    try:
                        object_response = json.loads(result)
                    except (ValueError, TypeError) as exc:
                        raise ModelProtocolError("llama.cpp JSON fallback is invalid") from exc
                    if not isinstance(object_response, dict):
                        raise ModelProtocolError("llama.cpp JSON fallback must be an object")
                    return object_response
                pending_data: list[str] = []
                async for line in response.aiter_lines():
                    if line.startswith("data:"):
                        pending_data.append(line[5:].lstrip(" "))
                    elif not line:
                        if pending_data:
                            partial.consume("\n".join(pending_data))
                            pending_data.clear()
                            now = time.monotonic()
                            if monitor is not None and (now - last_monitor_at >= 1.0 or partial.saw_done):
                                diagnostic = monitor.observe(
                                    "".join(partial.thinking_parts),
                                    content_chars=sum(map(len, partial.content_parts)),
                                    tool_fragment_count=len(partial.tool_fragments),
                                    tool_call_ready_count=partial.ready_tool_call_count(),
                                )
                                partial.reasoning_diagnostics = diagnostic
                                if diagnostic["status"] != last_monitor_status and diagnostic["status"] in {
                                    "repetition_suspected", "long_unresolved",
                                }:
                                    _LOG.warning(
                                        "MAI reasoning diagnostic status=%s thinking_chars=%d repeat_checks=%d "
                                        "recent_similarity=%.3f action=diagnostic_only",
                                        diagnostic["status"], diagnostic["thinking_chars"],
                                        diagnostic["repeat_checks"], diagnostic["recent_similarity"],
                                    )
                                last_monitor_status = diagnostic["status"]
                                last_monitor_at = now
                                # Interrupt only confirmed repeated phrasing with no answer
                                # or tool-call fragments. Long, varied thought is advisory.
                                # Never interrupt a completed stream.
                                if (
                                    not partial.saw_done
                                    and diagnostic["status"] == "repetition_suspected"
                                    and diagnostic["repeat_checks"] >= 2
                                    and diagnostic["thinking_chars"] >= 2400
                                    and diagnostic["content_chars"] == 0
                                    and diagnostic["tool_fragment_count"] == 0
                                ):
                                    diagnostic["action"] = "interrupt_and_retry"
                                    _LOG.warning(
                                        "MAI reasoning loop interrupted thinking_chars=%d "
                                        "repeat_checks=%d similarity=%.3f",
                                        diagnostic["thinking_chars"],
                                        diagnostic["repeat_checks"],
                                        diagnostic["recent_similarity"],
                                    )
                                    # Exiting client.stream closes only this request.
                                    # Incomplete output/tool fragments are never replayed.
                                    raise ReasoningLoopDetected(diagnostic)
                            if partial.chunks == 1 or now - last_logged_at >= 10.0 or partial.saw_done:
                                _LOG.info(
                                    "MAI llama.cpp stream progress chunks=%d elapsed_ms=%d "
                                    "thinking_chars=%d content_chars=%d done=%s",
                                    partial.chunks, int((now - stream_started) * 1000),
                                    sum(map(len, partial.thinking_parts)),
                                    sum(map(len, partial.content_parts)),
                                    partial.saw_done,
                                )
                                last_logged_at = now
                            if on_progress is not None and (now - last_progress_at >= 0.5 or partial.saw_done):
                                on_progress(partial.snapshot())
                                last_progress_at = now
                    elif line.startswith(":") or line.startswith("event:"):
                        continue
                    else:
                        raise ModelProtocolError("llama.cpp stream has an unsupported SSE field")
                    if partial.saw_done:
                        break
                if pending_data and not partial.saw_done:
                    partial.consume("\n".join(pending_data))
                if monitor is not None:
                    partial.reasoning_diagnostics = monitor.observe(
                        "".join(partial.thinking_parts),
                        content_chars=sum(map(len, partial.content_parts)),
                        tool_fragment_count=len(partial.tool_fragments),
                        tool_call_ready_count=partial.ready_tool_call_count(),
                    )
                if on_progress is not None:
                    on_progress(partial.snapshot())
        return partial.completed_response()
    except (TimeoutError, httpx.TimeoutException):
        if monitor is not None:
            partial.reasoning_diagnostics = monitor.observe(
                "".join(partial.thinking_parts),
                content_chars=sum(map(len, partial.content_parts)),
                tool_fragment_count=len(partial.tool_fragments),
                tool_call_ready_count=partial.ready_tool_call_count(),
            )
        if on_timeout is not None:
            on_timeout(partial.snapshot())
        raise
