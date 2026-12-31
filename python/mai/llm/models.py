"""Provider-neutral model request/response contracts used by the MAI runtime."""
from __future__ import annotations

from copy import deepcopy
from dataclasses import dataclass, field
import os
from typing import Any, Mapping, Sequence, Callable, Literal, TypedDict

from .errors import ModelProtocolError


def model_generation_limit(name: str, default: int) -> int:
    value = int(os.environ.get(name, str(default)))
    if value <= 0:
        raise ValueError('output token limit must be positive')
    return value


JsonObject = dict[str, Any]
Message = dict[str, Any]
ToolSchema = dict[str, Any]
ThinkSetting = bool | str


class ReasoningContentPart(TypedDict):
    format: Literal["reasoning_content"]
    data: str


class ReasoningDetailsPart(TypedDict):
    format: Literal["reasoning_details"]
    data: list[JsonObject]


ReasoningState = list[ReasoningContentPart | ReasoningDetailsPart]


def reasoning_state_from_wire(message: Mapping[str, Any]) -> ReasoningState:
    """Capture the supplied wire representations without deriving one from another."""
    state: ReasoningState = []
    content = message.get("reasoning_content")
    if content is not None:
        if not isinstance(content, str):
            raise ModelProtocolError("reasoning_content must be text")
        if content:
            state.append({"format": "reasoning_content", "data": content})
    details = message.get("reasoning_details")
    if details is not None:
        if not isinstance(details, list) or any(not isinstance(item, dict) for item in details):
            raise ModelProtocolError("reasoning_details must be an array of objects")
        state.append({"format": "reasoning_details", "data": deepcopy(details)})
    return state


def reasoning_state_to_wire(state: Any) -> JsonObject:
    """Restore exact protocol fields from the single internal state container."""
    if not isinstance(state, list):
        raise ModelProtocolError("reasoning_state must be an array")
    wire: JsonObject = {}
    for part in state:
        if not isinstance(part, dict) or set(part) != {"format", "data"}:
            raise ModelProtocolError("reasoning_state part is malformed")
        kind, data = part["format"], part["data"]
        if kind == "reasoning_content":
            if not isinstance(data, str):
                raise ModelProtocolError("reasoning_content must be text")
        elif kind == "reasoning_details":
            if not isinstance(data, list) or any(not isinstance(item, dict) for item in data):
                raise ModelProtocolError("reasoning_details must be an array of objects")
        else:
            raise ModelProtocolError("unknown reasoning_state format")
        if kind in wire:
            raise ModelProtocolError("duplicate reasoning_state format")
        wire[kind] = deepcopy(data)
    return wire


def working_message(message: Mapping[str, Any]) -> Message:
    """Run history holds only canonical state, never diagnostic or raw wire fields."""
    result = dict(message)
    for key in ("thinking", "reasoning", "reasoning_content", "reasoning_details"):
        result.pop(key, None)
    return result


def conversation_message(message: Mapping[str, Any]) -> Message:
    """Drop run-scoped reasoning and its provenance at task boundaries."""
    result = working_message(message)
    result.pop("reasoning_state", None)
    result.pop("_provider_state_source", None)
    return result


def _request_timeout_seconds_from_env() -> float:
    return float(os.environ.get("MODEL_REQUEST_TIMEOUT_SECONDS", "500"))


@dataclass(frozen=True, slots=True)
class ModelConfig:
    """Configuration for one llama.cpp-backed model adapter."""

    model: str
    host: str = "http://127.0.0.1:8080"
    think: ThinkSetting = True
    options: Mapping[str, Any] = field(default_factory=dict)
    max_output_tokens: int | None = None
    request_timeout_seconds: float = field(default_factory=_request_timeout_seconds_from_env)

    def __post_init__(self) -> None:
        if not self.model.strip():
            raise ValueError("model must be a non-empty model name")
        if not self.host.strip():
            raise ValueError("host must be a non-empty inference host")
        if self.request_timeout_seconds <= 0:
            raise ValueError("request_timeout_seconds must be positive")
        if self.max_output_tokens is not None and (type(self.max_output_tokens) is not int or self.max_output_tokens <= 0):
            raise ValueError("max_output_tokens must be a positive integer")


@dataclass(frozen=True, slots=True)
class NativeToolCall:
    """Normalized native function call."""

    name: str
    arguments: JsonObject
    index: int | None = None

    def __post_init__(self) -> None:
        if not self.name.strip():
            raise ValueError("tool call name must be non-empty")


@dataclass(frozen=True, slots=True)
class ModelTurn:
    """One assistant turn returned by the model adapter.

    `assistant_message` is deliberately retained in normalized model message
    form so the Agent Runtime can append it to the next native tool round
    without reconstructing tool calls from prose.
    """

    content: str
    thinking: str
    tool_calls: tuple[NativeToolCall, ...]
    assistant_message: Message

    @property
    def reasoning_state(self) -> ReasoningState | None:
        """Single work-scoped state; thinking is a separate diagnostic only."""
        return self.assistant_message.get("reasoning_state")

    @property
    def has_tool_calls(self) -> bool:
        return bool(self.tool_calls)


@dataclass(frozen=True, slots=True)
class ChatRequest:
    """Provider-neutral input accepted by the model adapter."""

    messages: Sequence[Mapping[str, Any]]
    tools: Sequence[Mapping[str, Any]] = ()
    think: ThinkSetting | None = None
    options: Mapping[str, Any] | None = None
    response_format: Mapping[str, Any] | str | None = None
    on_timeout_diagnostic: Callable[[dict[str, Any]], None] | None = None
    on_stream_progress: Callable[[dict[str, Any]], None] | None = None
    purpose: str = "main"
