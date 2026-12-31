"""Strict configuration loading: local secrets in .env, non-secret defaults in YAML."""
from __future__ import annotations

import os
from pathlib import Path
from collections.abc import Mapping

import yaml
from dotenv import load_dotenv

# Track only variables introduced by project files, not explicit parent overrides.
_file_loaded_keys: frozenset[str] = frozenset()

# The YAML file is deliberately a flat mapping of existing environment-setting names.
# This keeps the pre-existing typed validation at each consumer intact.
_ALLOWED_KEYS = frozenset((
    "LLM_BACKEND", "LLAMACPP_HOST", "MAIN_MODEL", "MAI_LITE_MODEL", "MAI_MEMORY_MODEL", "MAI_MEMORY_SERVICE_TIER",
    "OPENROUTER_PRIVATE_PROVIDER_ALLOWLIST",
    "LLAMACPP_MAIN_GGUF_PATH", "LLAMACPP_GGUF_DIRECTORY",
    "LLAMACPP_MAIN_MMPROJ_PATH", "LLAMACPP_VISION_GGUF_PATH", "LLAMACPP_VISION_MMPROJ_PATH",
    "LLAMACPP_MAIN_VISION", "LLAMACPP_REASONING_PRESERVE", "LLAMACPP_CACHE_RAM_MIB", "MAI_VERIFIER_BLOCKING_MODE",
    "LLAMACPP_CONTEXT_SIZE", "LLAMACPP_MEMORY_GUARD_ENABLED", "LLAMACPP_MIN_FREE_VRAM_MIB",
    "MAI_MIN_AVAILABLE_RAM_MIB", "AGENT_EVIDENCE_REUSE_ENABLED", "AGENT_PROGRESS_SUMMARY_ENABLED",
    "MODEL_REQUEST_TIMEOUT_SECONDS", "MODEL_MAX_OUTPUT_TOKENS",
    "MAI_DEBUG_MODEL_INPUT", "AGENT_MAX_IDENTICAL_CALLS",
    "AGENT_MAX_IDENTICAL_FAILURES", "AGENT_MAX_NO_PROGRESS_ROUNDS",
    "AGENT_REASONING_MONITOR_ENABLED",
    "TOOL_TIMEOUT_SECONDS", "TERMINAL_TIMEOUT_SECONDS",
    "MAX_INLINE_TOOL_RESULT_CHARS", "MEMORY_RECALL_INCLUDE_UTTERANCES",
    "SESSION_HISTORY_MESSAGES", "MAI_ANSWER_QUALITY_REVIEW", "MAI_VERIFIER_ENABLED",
    "MAI_VERIFIER_NUMERIC", "MAI_VERIFIER_FACTUAL", "MAI_VERIFIER_ACTION_GROUNDING",
    "REMOTE_HOSTING_PROVIDER", "VOICE_SILENCE_SECONDS",
    "VOICE_WHISPER_MODEL", "VOICE_STT_PROVIDER", "VOICE_MATCH_THRESHOLD", "VOICE_PROFILE_DIR",
))


class _UniqueMappingLoader(yaml.SafeLoader):
    pass


def _unique_mapping(loader: yaml.SafeLoader, node: yaml.nodes.MappingNode) -> dict[str, object]:
    result: dict[str, object] = {}
    for key_node, value_node in node.value:
        key = loader.construct_object(key_node, deep=True)
        if not isinstance(key, str):
            raise ValueError("settings.yaml keys must be strings")
        if key in result:
            raise ValueError(f"settings.yaml contains duplicate key: {key}")
        result[key] = loader.construct_object(value_node, deep=True)
    return result


_UniqueMappingLoader.add_constructor(
    yaml.resolver.BaseResolver.DEFAULT_MAPPING_TAG, _unique_mapping,
)


def load_settings(path: Path, *, environ: dict[str, str] | None = None) -> dict[str, str]:
    """Parse settings explicitly and fill only absent process environment entries."""
    content = path.read_text(encoding="utf-8-sig")
    parsed = yaml.load(content, Loader=_UniqueMappingLoader)
    if not isinstance(parsed, Mapping):
        raise TypeError("settings.yaml must contain a top-level mapping")
    unknown = set(parsed).difference(_ALLOWED_KEYS)
    if unknown:
        raise ValueError(f"unknown settings.yaml keys: {', '.join(sorted(unknown))}")
    result: dict[str, str] = {}
    for key, value in parsed.items():
        if isinstance(value, bool):
            encoded = "true" if value else "false"
        elif isinstance(value, (int, float, str)) and not isinstance(value, complex):
            encoded = str(value)
        else:
            raise TypeError(f"settings.yaml {key} must be a string, number, or boolean")
        if not encoded.strip():
            raise ValueError(f"settings.yaml {key} must not be blank")
        if key == "VOICE_STT_PROVIDER" and encoded not in {"local", "web_speech"}:
            raise ValueError("VOICE_STT_PROVIDER must be local or web_speech")
        result[key] = encoded
    target = os.environ if environ is None else environ
    for key, value in result.items():
        target.setdefault(key, value)
    return result


def load_runtime_settings(root: Path) -> None:
    """Load project configuration while retaining its environment provenance."""
    global _file_loaded_keys
    before = set(os.environ)
    load_dotenv(root / ".env")
    load_settings(root / "settings.yaml")
    _file_loaded_keys = _file_loaded_keys | (set(os.environ) - before)


def restart_environment() -> dict[str, str]:
    """Preserve explicit parent overrides; reload file-derived settings on restart."""
    return {key: value for key, value in os.environ.items() if key not in _file_loaded_keys}
