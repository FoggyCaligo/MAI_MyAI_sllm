"""Optional cloud API adapters for MAI's provider-neutral agent loop.

Secrets are read only from environment/.env, never from settings.yaml.
No cross-provider fallback. Tool calls are normalized to the existing MAI contract.
"""
from __future__ import annotations

import asyncio
import base64
import json
import logging
import os
import time
from typing import Any

import httpx

from .models import ChatRequest, ModelConfig, ModelTurn, NativeToolCall, reasoning_state_from_wire
from .errors import ModelChatTimeoutError, ModelProtocolError, ModelRequestError
from .llamacpp import _openai_messages

PROVIDER_ENDPOINTS = {
    "openai": ("https://api.openai.com/v1/chat/completions", "OPENAI_API_KEY"),
    "openrouter": ("https://openrouter.ai/api/v1/chat/completions", "OPENROUTER_API_KEY"),
    "anthropic": ("https://api.anthropic.com/v1/messages", "ANTHROPIC_API_KEY"),
    "vercel": ("https://ai-gateway.vercel.sh/v1/chat/completions", "AI_GATEWAY_API_KEY"),
    "requesty": ("https://router.requesty.ai/v1/chat/completions", "REQUESTY_API_KEY"),
}


# OpenRouter 목록은 서버 메모리에만 보관한다. 인증키가 변경되면 이전 목록은 사용하지 않는다.
_OPENROUTER_CATALOG_TTL = 300.0
_OPENROUTER_CATALOG_URL = "https://openrouter.ai/api/v1/models"
_openrouter_catalog_key: str | None = None
_openrouter_catalog_ids: tuple[str, ...] = ()
_openrouter_catalog_vision_ids: frozenset[str] = frozenset()
_openrouter_catalog_expires = 0.0
_openrouter_catalog_lock = asyncio.Lock()


_GATEWAY_CATALOGS = {
    "vercel": "https://ai-gateway.vercel.sh/v1/models",
    "requesty": "https://router.requesty.ai/v1/models/chat",
}
_gateway_catalog: dict[str, tuple[str, float, tuple[str, ...], frozenset[str]]] = {}
_gateway_locks = {provider: asyncio.Lock() for provider in _GATEWAY_CATALOGS}


def _standard_model(model: str) -> bool:
    return not model.lower().endswith((":flex", ":batch"))


async def _refresh_gateway(provider: str, inspect_capabilities: bool = False) -> None:
    key = os.getenv(PROVIDER_ENDPOINTS[provider][1], "").strip()
    if not key or ("*" not in _configured_ids(provider) and not inspect_capabilities):
        return
    async with _gateway_locks[provider]:
        cached = _gateway_catalog.get(provider)
        if cached and cached[0] == key and cached[1] > time.monotonic():
            return
        try:
            async with httpx.AsyncClient(timeout=10.0) as client:
                response = await client.get(_GATEWAY_CATALOGS[provider],
                                            headers={"Authorization": f"Bearer {key}"})
                response.raise_for_status()
                payload = response.json()
        except httpx.HTTPStatusError as exc:
            raise ModelRequestError(f"{provider} model catalog HTTP {exc.response.status_code}") from exc
        except (httpx.HTTPError, ValueError) as exc:
            raise ModelRequestError(f"{provider} model catalog request failed: {type(exc).__name__}") from exc
        if not isinstance(payload, dict) or not isinstance(payload.get("data"), list):
            raise ModelProtocolError(f"{provider} model catalog is missing data")
        ids, vision = [], set()
        for entry in payload["data"]:
            if not isinstance(entry, dict) or not isinstance(entry.get("id"), str) or not entry["id"].strip():
                raise ModelProtocolError(f"{provider} model catalog entry is missing id")
            if provider == "vercel" and entry.get("type") != "language":
                continue
            name = entry["id"]
            if not _standard_model(name):
                continue
            ids.append(name)
            if (provider == "requesty" and entry.get("supports_vision_inline") is True
                or provider == "vercel" and "vision" in (entry.get("tags") or [])):
                vision.add(name)
        _gateway_catalog[provider] = (key, time.monotonic() + _OPENROUTER_CATALOG_TTL,
                                      tuple(dict.fromkeys(ids)), frozenset(vision))


async def gateway_supports_vision(model: str) -> bool:
    provider, _, name = model.partition(":")
    if provider == "openrouter":
        return await openrouter_supports_vision(model)
    if provider not in _GATEWAY_CATALOGS:
        return False
    await _refresh_gateway(provider, inspect_capabilities=True)
    cached = _gateway_catalog.get(provider)
    return bool(cached and model in configured_models() and name in cached[3])


def _configured_ids(provider: str) -> tuple[str, ...]:
    value = os.environ.get(f"MAI_{provider.upper()}_MODELS", "")
    return tuple(model.strip() for model in value.split(",") if model.strip())


async def _refresh_openrouter(*, inspect_capabilities: bool = False) -> tuple[str, ...]:
    """명시적으로 *를 허용한 OpenRouter 계정의 현재 채팅 모델 목록을 갱신한다."""
    global _openrouter_catalog_key, _openrouter_catalog_ids, _openrouter_catalog_expires, _openrouter_catalog_vision_ids
    key = os.environ.get("OPENROUTER_API_KEY", "").strip()
    if not key or ("*" not in _configured_ids("openrouter") and not inspect_capabilities):
        return configured_models()
    async with _openrouter_catalog_lock:
        if _openrouter_catalog_key == key and time.monotonic() < _openrouter_catalog_expires:
            return configured_models()
        try:
            async with httpx.AsyncClient(timeout=10.0) as client:
                response = await client.get(
                    _OPENROUTER_CATALOG_URL,
                    params={"output_modalities": "text", "endpoints": "/api/v1/chat/completions"},
                    headers={"Authorization": f"Bearer {key}"},
                )
                response.raise_for_status()
                payload = response.json()
        except httpx.HTTPStatusError as exc:
            raise ModelRequestError(f"OpenRouter model catalog HTTP {exc.response.status_code}") from exc
        except (httpx.HTTPError, ValueError) as exc:
            raise ModelRequestError(f"OpenRouter model catalog request failed: {type(exc).__name__}") from exc
        if not isinstance(payload, dict) or not isinstance(payload.get("data"), list):
            raise ModelProtocolError("OpenRouter model catalog is missing data")
        ids: list[str] = []
        vision_ids: set[str] = set()
        for entry in payload["data"]:
            if not isinstance(entry, dict) or not isinstance(entry.get("id"), str) or not entry["id"].strip():
                raise ModelProtocolError("OpenRouter model catalog entry is missing id")
            ids.append(entry["id"])
            architecture = entry.get("architecture")
            if isinstance(architecture, dict) and isinstance(architecture.get("input_modalities"), list) and "image" in architecture["input_modalities"]:
                vision_ids.add(entry["id"])
        _openrouter_catalog_key = key
        _openrouter_catalog_ids = tuple(dict.fromkeys(ids))
        _openrouter_catalog_vision_ids = frozenset(vision_ids)
        _openrouter_catalog_expires = time.monotonic() + _OPENROUTER_CATALOG_TTL
    return configured_models()


async def openrouter_supports_vision(model: str) -> bool:
    """Use the allowed selected model's published image input capability."""
    await _refresh_openrouter(inspect_capabilities=True)
    return model in configured_models() and model.removeprefix("openrouter:") in _openrouter_catalog_vision_ids


async def refresh_configured_models(*, inspect_capabilities: bool = False,
                                    provider: str | None = None) -> tuple[str, ...]:
    tasks = []
    if provider in (None, "openrouter"):
        tasks.append(_refresh_openrouter(inspect_capabilities=inspect_capabilities))
    for name in _GATEWAY_CATALOGS:
        if provider in (None, name):
            tasks.append(_refresh_gateway(name, inspect_capabilities=inspect_capabilities))
    await asyncio.gather(*tasks)
    return configured_models()


def configured_models() -> tuple[str, ...]:
    """명시적 허용 목록 또는 OpenRouter에서 실제 조회한 모델 ID를 반환한다."""
    models: list[str] = []
    for provider, (_, key_name) in PROVIDER_ENDPOINTS.items():
        key = os.environ.get(key_name, "").strip()
        if not key:
            continue
        for model in _configured_ids(provider):
            if provider == "openrouter" and model == "*":
                if _openrouter_catalog_key == key:
                    models.extend(f"{provider}:{name}" for name in _openrouter_catalog_ids)
            elif provider in _GATEWAY_CATALOGS and model == "*":
                cached = _gateway_catalog.get(provider)
                if cached and cached[0] == key:
                    models.extend(f"{provider}:{name}" for name in cached[2])
            elif provider not in _GATEWAY_CATALOGS or _standard_model(model):
                models.append(f"{provider}:{model}")
    return tuple(dict.fromkeys(models))

def _openrouter_private_routing(model: str) -> dict[str, Any] | None:
    """Apply a configured inference-host allowlist to an exact model namespace."""
    raw = os.environ.get("OPENROUTER_PRIVATE_PROVIDER_ALLOWLIST", "{}")
    try:
        policy = json.loads(raw)
    except ValueError as exc:
        raise ValueError("Invalid OPENROUTER_PRIVATE_PROVIDER_ALLOWLIST JSON") from exc
    if not isinstance(policy, dict) or any(
        not isinstance(namespace, str) or not namespace or namespace != namespace.strip()
        or "/" in namespace or namespace != namespace.lower()
        or not isinstance(providers, list) or not providers
        or any(not isinstance(provider, str) or not provider
               or provider != provider.strip() or any(ch.isspace() for ch in provider)
               for provider in providers)
        for namespace, providers in policy.items()
    ):
        raise ValueError("OPENROUTER_PRIVATE_PROVIDER_ALLOWLIST must map model namespaces to nonempty provider slug lists")
    namespace, separator, _ = model.partition("/")
    if not separator or namespace.lower() not in policy:
        return None
    return {
        "only": list(policy[namespace.lower()]),
        "data_collection": "deny",
        "zdr": True,
        "allow_fallbacks": False,
    }


class CloudAPIAdapter:
    def __init__(self, provider: str, config: ModelConfig) -> None:
        if provider not in PROVIDER_ENDPOINTS:
            raise ValueError(f"Unsupported cloud provider: {provider}")
        if provider in _GATEWAY_CATALOGS and not _standard_model(config.model):
            raise ValueError("Flex and batch gateway models are not enabled")
        self.provider = provider
        self.config = config

    async def chat(self, request: ChatRequest) -> ModelTurn:
        if request.options:
            raise ValueError("Cloud provider does not support custom MAI generation options")
        endpoint, key_name = PROVIDER_ENDPOINTS[self.provider]
        secret = os.environ.get(key_name, "").strip()
        if not secret:
            raise ModelRequestError(f"{key_name} is not configured in .env")
        if self.provider == "anthropic":
            payload = self._anthropic_payload(request)
            headers = {
                "x-api-key": secret, "anthropic-version": "2023-06-01",
                "content-type": "application/json",
            }
        else:
            payload = self._openai_payload(request)
            headers = {"Authorization": f"Bearer {secret}"}
        tier = os.getenv("OPENROUTER_SERVICE_TIER", "default").strip().lower() if self.provider == "openrouter" else "default"
        if self.provider == "openrouter" and request.purpose == "memory":
            tier = os.getenv("MAI_MEMORY_SERVICE_TIER", tier).strip().lower()
        if tier not in {"default", "flex", "priority"}:
            raise ValueError("Invalid OPENROUTER_SERVICE_TIER")
        fallback = os.getenv("OPENROUTER_FLEX_FALLBACK", "true").lower() == "true"
        logger = logging.getLogger("uvicorn.error")
        async def send(active_tier):
            body = dict(payload)
            timeout = self.config.request_timeout_seconds
            if self.provider == "openrouter":
                body["service_tier"] = active_tier
                if active_tier == "flex":
                    timeout = float(os.getenv("OPENROUTER_FLEX_TIMEOUT", "120"))
            started = time.monotonic()
            async with httpx.AsyncClient(timeout=httpx.Timeout(timeout)) as client:
                response = await client.post(endpoint, json=body, headers=headers)
                response.raise_for_status()
                result = response.json()
            if isinstance(result, dict):
                raw_usage = result.get("usage")
                usage = raw_usage if isinstance(raw_usage, dict) else {}
                logger.info(
                    "MAI model_usage purpose=%s model=%s:%s requested_tier=%s actual_tier=%s "
                    "provider=%s elapsed_seconds=%.3f input_tokens=%s output_tokens=%s total_tokens=%s cost=%s",
                    request.purpose, self.provider, self.config.model, active_tier,
                    result.get("service_tier", "unknown"), result.get("provider", "unknown"),
                    time.monotonic() - started, usage.get("prompt_tokens", usage.get("input_tokens")),
                    usage.get("completion_tokens", usage.get("output_tokens")),
                    usage.get("total_tokens"), usage.get("cost"),
                )
            return result
        try:
            try:
                data = await send(tier)
            except (httpx.TimeoutException, httpx.HTTPStatusError) as exc:
                retryable = isinstance(exc, httpx.TimeoutException) or exc.response.status_code in {429, 502, 503, 504}
                if tier != "flex" or not fallback or not retryable:
                    raise
                logger.warning("OpenRouter flex failed; retrying once with default tier")
                data = await send("default")
        except httpx.TimeoutException as exc:
            raise ModelChatTimeoutError(f"{self.provider} chat request timed out") from exc
        except httpx.HTTPStatusError as exc:
            # Avoid logging response text, which can contain secrets or user content.
            raise ModelRequestError(f"{self.provider} API HTTP {exc.response.status_code}") from exc
        except (httpx.HTTPError, ValueError) as exc:
            raise ModelRequestError(f"{self.provider} API request failed: {type(exc).__name__}") from exc
        if not isinstance(data, dict):
            raise ModelProtocolError(f"{self.provider} response is not an object")
        return self._anthropic_turn(data, request) if self.provider == "anthropic" else self._openai_turn(data, request)

    def _openai_payload(self, request: ChatRequest) -> dict[str, Any]:
        payload: dict[str, Any] = {
            "model": self.config.model,
            "messages": _openai_messages(
                request.messages,
                provider_state_source={"provider": self.provider, "model": self.config.model}
                if self.provider in {"openrouter", "vercel", "requesty"} else None,
            ),
            "stream": False,
        }
        if self.provider == "openrouter":
            routing = _openrouter_private_routing(self.config.model)
            if routing is not None:
                payload["provider"] = routing
        if request.tools:
            payload["tools"] = [dict(tool) for tool in request.tools]
        if self.config.max_output_tokens is not None:
            payload["max_completion_tokens" if self.provider == "openai" else "max_tokens"] = self.config.max_output_tokens
        if request.response_format is not None:
            if request.response_format == "json":
                payload["response_format"] = {"type": "json_object"}
            elif isinstance(request.response_format, dict) or hasattr(request.response_format, "items"):
                payload["response_format"] = {
                    "type": "json_schema",
                    "json_schema": {"name": "mai_response", "schema": dict(request.response_format), "strict": True},
                }
            else:
                raise ModelProtocolError("Unsupported response format")
        return payload

    def _anthropic_payload(self, request: ChatRequest) -> dict[str, Any]:
        normalized = _openai_messages(request.messages)
        system_parts: list[str] = []
        messages: list[dict[str, Any]] = []
        for message in normalized:
            role = message.get("role")
            content = message.get("content") or ""
            if role in ("system", "developer"):
                system_parts.append(str(content))
                continue
            if role == "tool":
                messages.append({"role": "user", "content": [{
                    "type": "tool_result", "tool_use_id": message["tool_call_id"],
                    "content": str(content),
                }]})
                continue
            blocks: list[dict[str, Any]] = []
            if isinstance(content, str) and content:
                blocks.append({"type": "text", "text": content})
            elif isinstance(content, list):
                for item in content:
                    if item.get("type") == "text":
                        blocks.append(item)
                    elif item.get("type") == "image_url":
                        raw = item["image_url"]["url"]
                        if not raw.startswith("data:") or ";base64," not in raw:
                            raise ModelProtocolError("Anthropic requires base64 inline images")
                        mime, encoded = raw[5:].split(";base64,", 1)
                        blocks.append({"type": "image", "source": {
                            "type": "base64", "media_type": mime, "data": encoded,
                        }})
            for call in message.get("tool_calls", []):
                blocks.append({"type": "tool_use", "id": call["id"],
                               "name": call["function"]["name"],
                               "input": json.loads(call["function"]["arguments"])})
            if not blocks:
                blocks.append({"type": "text", "text": " "})
            # Anthropic requires consecutive same-role messages to be merged.
            target_role = "assistant" if role == "assistant" else "user"
            if messages and messages[-1]["role"] == target_role:
                previous = messages[-1]["content"]
                if isinstance(previous, list):
                    previous.extend(blocks)
                else:
                    raise ModelProtocolError("Malformed Anthropic messages")
            else:
                messages.append({"role": target_role, "content": blocks})
        tools = []
        for item in request.tools:
            fn = item.get("function")
            if not isinstance(fn, dict):
                raise ModelProtocolError("Invalid MAI tool schema")
            tools.append({"name": fn["name"], "description": fn.get("description", ""),
                          "input_schema": fn["parameters"]})
        payload: dict[str, Any] = {
            "model": self.config.model,
            "system": "\n\n".join(system_parts),
            "messages": messages,
            "max_tokens": min(self.config.max_output_tokens or 8192, 16384),
        }
        if tools:
            payload["tools"] = tools
        if request.response_format is not None:
            # Anthropic schema support differs by model; constrain through system
            # instruction and validate the returned JSON in the existing verifier.
            if request.response_format == "json":
                schema_text = "a single JSON object"
            else:
                schema_text = json.dumps(request.response_format, ensure_ascii=False)
            payload["system"] += "\nReturn only JSON conforming to: " + schema_text
        return payload

    def _openai_turn(self, data: dict[str, Any], request: ChatRequest) -> ModelTurn:
        choices = data.get("choices")
        if not isinstance(choices, list) or not choices:
            raise ModelProtocolError("Cloud response missing choices")
        choice = choices[0]
        if choice.get("finish_reason") == "length":
            raise ModelProtocolError("Cloud output token limit reached")
        msg = choice.get("message")
        if not isinstance(msg, dict):
            raise ModelProtocolError("Cloud response missing message")
        content = msg.get("content") or ""
        if not isinstance(content, str):
            raise ModelProtocolError("Cloud response content must be text")
        calls: list[NativeToolCall] = []
        provider_call_ids: list[str] = []
        for raw in msg.get("tool_calls") or []:
            if raw.get("type") != "function":
                raise ModelProtocolError("Unsupported cloud tool call type")
            fn = raw.get("function") or {}
            arguments = fn.get("arguments", "{}")
            try:
                args = json.loads(arguments) if isinstance(arguments, str) else arguments
            except (ValueError, TypeError) as exc:
                raise ModelProtocolError("Cloud tool arguments are invalid JSON") from exc
            if not isinstance(args, dict):
                raise ModelProtocolError("Cloud tool arguments must be an object")
            calls.append(NativeToolCall(name=fn["name"], arguments=args))
            if self.provider in {"openrouter", "vercel", "requesty"}:
                call_id = raw.get("id")
                if not isinstance(call_id, str) or not call_id.strip():
                    raise ModelProtocolError(f"{self.provider} tool call is missing its ID")
                if call_id in provider_call_ids:
                    raise ModelProtocolError(f"duplicate {self.provider} tool call ID")
                provider_call_ids.append(call_id)
        if request.response_format is not None and not content.strip():
            raise ModelProtocolError("Cloud structured response is empty")
        normalized: dict[str, Any] = {"role": "assistant", "content": content}
        thinking = ""
        if self.provider in {"openrouter", "vercel", "requesty"}:
            normalized["_provider_state_source"] = {"provider": self.provider, "model": self.config.model}
            state = reasoning_state_from_wire(msg)
            if state:
                normalized["reasoning_state"] = state
            # Log only a provider-supplied text representation, never opaque data.
            raw_thinking = msg.get("reasoning")
            if raw_thinking is not None:
                if not isinstance(raw_thinking, str):
                    raise ModelProtocolError(f"{self.provider} reasoning must be text")
                thinking = raw_thinking
            else:
                text_parts = []
                for part in state:
                    if part["format"] == "reasoning_content":
                        text_parts.append(part["data"])
                    elif part["format"] == "reasoning_details":
                        for item in part["data"]:
                            kind = item.get("type")
                            if kind == "reasoning.text" and isinstance(item.get("text"), str):
                                text_parts.append(item["text"])
                            elif kind == "reasoning.summary" and isinstance(item.get("summary"), str):
                                text_parts.append(item["summary"])
                thinking = "\n".join(text_parts)
        if calls:
            normalized["tool_calls"] = [
                {"type": "function", "function": {"name": c.name, "arguments": c.arguments}} for c in calls
            ]
            if self.provider in {"openrouter", "vercel", "requesty"}:
                for call, call_id in zip(normalized["tool_calls"], provider_call_ids, strict=True):
                    call["id"] = call_id
        return ModelTurn(content=content, thinking=thinking, tool_calls=tuple(calls), assistant_message=normalized)

    def _anthropic_turn(self, data: dict[str, Any], request: ChatRequest) -> ModelTurn:
        if data.get("stop_reason") == "max_tokens":
            raise ModelProtocolError("Anthropic output token limit reached")
        blocks = data.get("content")
        if not isinstance(blocks, list):
            raise ModelProtocolError("Anthropic response missing content")
        text_parts: list[str] = []
        calls: list[NativeToolCall] = []
        for block in blocks:
            if block.get("type") == "text":
                text_parts.append(block.get("text", ""))
            elif block.get("type") == "tool_use":
                args = block.get("input")
                if not isinstance(args, dict):
                    raise ModelProtocolError("Anthropic tool input must be an object")
                calls.append(NativeToolCall(name=block["name"], arguments=args))
        content = "\n".join(text_parts)
        if request.response_format is not None and not content.strip():
            raise ModelProtocolError("Anthropic structured response is empty")
        normalized: dict[str, Any] = {"role": "assistant", "content": content}
        if calls:
            normalized["tool_calls"] = [
                {"type": "function", "function": {"name": c.name, "arguments": c.arguments}} for c in calls
            ]
        return ModelTurn(content=content, thinking="", tool_calls=tuple(calls), assistant_message=normalized)
