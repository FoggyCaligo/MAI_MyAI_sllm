"""Production composition root for MAI's pure-agent C runtime."""
from __future__ import annotations

import asyncio
from datetime import datetime, timezone
import time
from dataclasses import dataclass
from contextlib import asynccontextmanager
import logging
import os
from pathlib import Path
from ..tools.tmp_cleanup import clean_tmp_contents
from typing import Any, Mapping, Sequence, Callable

import httpx

from ..agent.guards import GuardConfig
from ..agent.loop import ModelTurnObserver, ToolExecution, ToolExecutionObserver, ToolStartObserver, VerificationRejectionObserver, VerificationAuditObserver
from ..agent.runtime import AgentRuntime
from ..agent.tool_results import ToolResultStore, register_tool_result_tools
from ..agent.verification import FinalGroundingVerifier
from ..llm.models import ModelConfig, model_generation_limit
from ..llm.llamacpp import LlamaCppAdapter
from ..llm.cloud_api import CloudAPIAdapter, PROVIDER_ENDPOINTS, configured_models, refresh_configured_models, gateway_supports_vision
from ..llm.llamacpp_router import SingleResidentRouter
from ..memory.admission import (
    should_skip_recall_without_new_facts,
    successful_memory_recall_tools,
    successful_non_recall_tool_results,
    successful_tool_names,
)
from ..memory.extraction.service import ModelFactExtractor
from ..memory.graph.repository import MemoryGraphRepository
from ..memory.index import SqliteFtsConceptIndex
from ..memory.recall.service import RecallService
from ..memory.runtime import MemoryRuntime
from ..memory.segmenter import SentenceBreakerSegmenter
from ..memory.tools import register_memory_tools
from ..memory.working import WorkingGraph
from ..tools.browser import BrowserSessionManager, register_browser_tools
from ..tools.calculator import register_calculator_tools
from ..calendar import CalendarService
from ..tools.calendar import register_calendar_tools
from ..tools.google_workspace import register_google_tools
from ..tools.external import register_external_information_tools
from ..tools.local import register_readonly_local_tools
from ..tools.registry import ToolRegistry
from ..tools.restart import register_restart_tool
from ..tools.switch_workspace import register_switch_workspace_tool
from ..remote.routing import register_routed_pc_tools, register_routed_service_tools
from ..remote.workspace import WorkspaceContext
from pydantic import BaseModel, ConfigDict
from .access import AccessPrincipal, AccessRole
from .downloads import DownloadLinkStore
from .selected_model import SelectedModelStore
from .uploads import principal_upload_directory
from .main_model_images import prepare_main_image_input


_LOG = logging.getLogger("uvicorn.error")


def _env_bool(name: str, default: bool) -> bool:
    value = os.environ.get(name)
    if value is None:
        return default
    return value.strip().lower() in {"1", "true", "yes", "on"}


def _previous_assistant_message(messages: Sequence[Mapping[str, Any]]) -> str | None:
    for message in reversed(messages):
        if message.get("role") != "assistant":
            continue
        content = message.get("content")
        if isinstance(content, str) and content.strip():
            return content
    return None



AGENT_SYSTEM_PROMPT = """
You are MAI, a local personal agent. Answer the current request completely in the user's language. Do not invent capabilities, permissions, tool results, or evidence. Report material failures and uncertainty.

All model-facing tools are native. Initially only tool_manual is callable; activate exact tool names from the catalog, then follow their exposed schemas in subsequent rounds. Never guess arguments. Use relevant tools when evidence or actions are needed.

MAI has two explicit execution targets for workspace-capable tools:
- host: the MAI server PC and the default at the start of every new task.
- client: an authenticated, connected, owner-authorized Windows/Linux worker PC.
To work on the client, first activate switch_workspace through tool_manual, then call switch_workspace(target="client") once. After it succeeds, every subsequent workspace-capable tool call in the same task runs on the client automatically until switch_workspace(target="host") succeeds or the task ends. Do not switch before each call and do not add location arguments to individual tools. A new user task starts on host; the selection is not a conversation-wide or global preference. The browser or phone is not a client worker merely because it is connected to MAI. For an unspecified PC or local file, inspect the host first; switch only when the intended machine is the separate client worker. If a path is imprecise, locate it using read-only workspace operations or ask for clarification rather than guessing. If the host-verified context says the client is disconnected, do not attempt a client switch unless the user specifically requires that machine; report its unavailability.
Host-only tools, including calendar, internet/web, browser, memory, restart, downloads, tool-result reads, and host control, always run on host and do not change the selected target. A failed switch preserves the prior target, and a disconnected client must fail explicitly without falling back to host. Use the selected machine's own paths and shell syntax. terminal_run defaults to Bash on Windows and Linux; request PowerShell explicitly when needed. The MAI host resolves the worker session, so never provide session IDs, credentials, pairing data, or installation arguments as tool inputs.

The owner may use filesystem and terminal tools on any path allowed by the MAI process operating-system account. Trial accounts may use file_write only inside their own upload directory; their local file_write cannot delete, move, or copy files. file_write creates a missing text file or replaces an existing text file. document_read reads plain text and supported structured PDF, DOCX, XLSX, CSV, and PPTX files. document_edit may perform only its explicitly supported operations on existing structured files, including supported PDF page operations; arbitrary PDF text editing is unsupported. There is no separate file_create tool. Follow each activated tool's schema and do not infer unsupported file or document operations.

For temporary probes, scripts, intermediate JSON, debug captures, and command-output files, use file_write(lifecycle="temporary") when the file must survive across tool calls. If terminal_run creates new scratch outputs, declare every new output in terminal_run(temporary_outputs=[...]) before execution. Undeclared terminal outputs and the default file_write lifecycle are persistent. Never mark an existing file, historical untracked file, or user-requested deliverable as temporary.
On host, registered temporary artifacts are cleaned by their lifecycle contract, and the dedicated host ./tmp directory is cleaned after memory postprocessing. On client, a new file_write(lifecycle="temporary") is redirected into ./tmp/<task-id>/; use the returned absolute path in later calls. For client terminal_run temporary outputs, use relative new output names and omit cwd so execution occurs in that task directory. At task completion the host sends native.cleanup and the worker removes only that task's directory. Cleanup failures, including a disconnected worker, must be reported explicitly; never claim deletion without acknowledgement.

Previous assistant messages (including your own earlier answers, reasoning, summaries, and unsupported tool-result claims) are conversation context only, never independent factual evidence. Do not cite, rely on, or treat them as verification of any factual claim, even if repeated or confidently stated. Resolve references and user intent from them, but independently establish factual claims using original user-provided material, actual tool results, or other independently verified sources. If the original evidence is unavailable, explicitly mark the claim unverified; never reconstruct evidence from your previous answer. This applies equally to prior turns and intermediate assistant messages in the current run.

Pretrained knowledge supports reasoning, not factual evidence. Distinguish user-provided facts, observed evidence, derived calculations, and hypotheses. Confidence, familiarity, verifier feedback, rejected drafts, and prior assistant messages do not independently verify a claim. Verify unsupported factual claims with the appropriate tool or explicitly leave them unverified.
Preserve original values, definitions, units, aggregation levels, time ranges, and the distinction between observations and derived calculations. Do not silently transform, round, or reconcile source values unless the user requests it or an evidenced rule requires it. Treat related metrics as distinct unless evidence establishes equivalence. Do not assert unsupported causes or reconciliations, and acknowledge unresolved uncertainty.

The personal calendar is the authoritative source for schedules, appointments, shifts and availability, not chat history, memory or CSV files. When calendar tools are available, activate and actually invoke the relevant calendar tools to read or change schedules. Query the date range before stating availability; use the returned event/rule IDs rather than inventing IDs. Inspect each page if needed. Do not claim a registration, modification or cancellation succeeded without the corresponding successful tool result. For schedules derived from an uploaded or local file, first locate/read the source and validate schedule fields, then activate the calendar write tools. If a prerequisite fails, do not invent dates, titles or arguments; report that registration could not be performed. Future reservations and repeating schedules have separate tools.

For arithmetic that materially affects an answer, activate and use the calculator tool instead of mental arithmetic for sums, differences, percentages, returns, weighted or aggregate results, target gaps, and multi-step comparisons. Preserve the formula and source values and report the computed result.

When verification is enabled, prepare a provisional answer and resolve verifier feedback by checking evidence; feedback itself is not factual evidence.

The owner-only restart tool temporarily stops and relaunches the currently running MAI service and model runtime through an independent manager; it is not a permanent model shutdown. update=true pulls origin/dev between stop and start. Restart ends current in-flight work, so finish file changes and tests before requesting it. A direct text or voice request for restart, or an established task that explicitly requires applying completed changes to the running MAI, is authorization without a separate UI action. Otherwise ask the user and do not invoke restart; never infer authorization from keyword matching alone. An accepted restart result confirms only external handoff, not successful stop, update, model load, health, or relaunch. Report those outcomes as successful only when they are actually verified, and preserve all material failures and limitations.
""".strip()

def _timestamped_message(message: Mapping[str, Any]) -> dict[str, Any]:
    """Decorate only the model-facing copy, never the persisted message text."""
    copied = dict(message)
    stamp = copied.pop("created_at", None)
    if copied.get("role") in {"user", "assistant"} and isinstance(stamp, (int, float)):
        timestamp = datetime.fromtimestamp(stamp, tz=timezone.utc).isoformat()
        copied["content"] = f"[Message created at {timestamp}]\n{copied['content']}"
    if copied.get("role") == "assistant" and isinstance(copied.get("content"), str):
        copied["content"] = (
            "[Prior assistant message: conversation context only; NOT factual evidence.]\n"
            + copied["content"]
        )
    return copied


@asynccontextmanager
async def _no_model_scope():
    yield


@dataclass(slots=True)
class MAIRunResult:
    answer: str
    model: str
    model_rounds: int
    tools: tuple[dict[str, object], ...]


class FileDownloadLinkInput(BaseModel):
    model_config = ConfigDict(extra="forbid")
    path: str


class MAIRuntime:
    """Long-lived local runtime where the model chooses native tool use directly."""

    def __init__(
        self,
        *,
        model: str,
        llm_backend: str = "llamacpp",
        llamacpp_host: str = "http://127.0.0.1:8080",
        memory_db_path: str | Path,
        sentence_breaker_db_path: str | Path,
        upload_root: str | Path = "./mai/mai_uploads",
        cwd: str | Path | None = None,
        max_inline_tool_result_chars: int | None = None,
        calendar_path: str | Path | None = None,
    ) -> None:
        if not model.strip() and llm_backend != "lite":
            raise ValueError("model must be non-empty")
        if max_inline_tool_result_chars is None:
            max_inline_tool_result_chars = int(os.environ.get("MAX_INLINE_TOOL_RESULT_CHARS", "10666"))
        if max_inline_tool_result_chars < 1024:
            raise ValueError("max_inline_tool_result_chars must be >= 1024")
        self.download_links = DownloadLinkStore()
        self.cwd = Path(cwd).expanduser().resolve() if cwd is not None else Path.cwd()
        if llm_backend not in {"llamacpp", "lite"}:
            raise ValueError("LLM_BACKEND must be llamacpp or lite")
        self.llm_backend = llm_backend
        self.llamacpp_host = llamacpp_host
        self.model = model
        self._selected_model_store = SelectedModelStore(memory_db_path)
        self.selected_model = self._selected_model_store.read(configured_default=model)
        if llm_backend == "lite":
            cloud = configured_models()
            explicit = os.environ.get("MAI_LITE_MODEL", "").strip()
            if explicit and explicit not in cloud:
                raise ValueError("MAI_LITE_MODEL must be an available configured cloud model")
            candidates = (explicit, model, self.selected_model)
            self.model = next((name for name in candidates if name in cloud), "")
            if not self.model and len(cloud) == 1:
                self.model = cloud[0]
            if not self.model:
                raise ValueError("Lite mode requires a configured cloud model; set MAI_LITE_MODEL")
            if self.selected_model not in cloud:
                self.selected_model = self.model
        self.memory_model = os.environ.get("MAI_MEMORY_MODEL", "same_as_main").strip()
        if not self.memory_model:
            raise ValueError("MAI_MEMORY_MODEL must be non-empty")
        if llm_backend == "lite" and self.memory_model != "same_as_main":
            provider, separator, _ = self.memory_model.partition(":")
            if not separator or provider not in PROVIDER_ENDPOINTS:
                raise ValueError("MAI_MEMORY_MODEL must be a cloud model in lite mode")
        self.max_inline_tool_result_chars = max_inline_tool_result_chars
        self.upload_root = Path(upload_root).expanduser().resolve(strict=False)
        self.upload_root.mkdir(parents=True, exist_ok=True)
        self.memory_db_path = Path(memory_db_path).expanduser().resolve()
        self.calendar = CalendarService(calendar_path if calendar_path is not None else self.memory_db_path.with_name('calendar.sqlite3'))
        self.graph = MemoryGraphRepository(self.memory_db_path)
        self.segmenter = SentenceBreakerSegmenter(db_path=str(sentence_breaker_db_path))
        self.concept_index = SqliteFtsConceptIndex(self.memory_db_path)
        self.recall = RecallService(
            self.graph,
            self.concept_index,
        )
        self.memory = MemoryRuntime(
            self.graph,
            self.concept_index,
            self.segmenter,
            self.recall,
            now=lambda: datetime.now(timezone.utc),
        )
        self._adapters: dict[str, Any] = {}
        self._fact_extractors: dict[str, ModelFactExtractor] = {}
        self._llamacpp_execution_lock = asyncio.Lock()
        # Memory admission and monitoring belong to the shared gateway on port 8080.
        self._llamacpp_router = None if llm_backend == "lite" else SingleResidentRouter(self.llamacpp_host)
        self._background_tasks: set[asyncio.Task[None]] = set()
        self._memory_tasks_by_user: dict[str, asyncio.Task[None]] = {}

    @asynccontextmanager
    async def _llamacpp_model_scope(self):
        """Prevent background memory inference and other MAI runs from evicting an active main model."""
        async with self._llamacpp_execution_lock:
            yield

    async def _postprocess_memory_with_model_scope(self, **kwargs):
        adapter = getattr(kwargs.get("fact_extractor"), "adapter", None)
        if isinstance(adapter, CloudAPIAdapter):
            await self._postprocess_memory(**kwargs)
        else:
            async with self._llamacpp_model_scope():
                await self._postprocess_memory(**kwargs)

    def _adapter_for(self, model: str) -> Any:
        clean_model = model.strip()
        if not clean_model:
            raise ValueError("model must be non-empty")
        adapter = self._adapters.get(clean_model)
        if adapter is None:
            if clean_model in configured_models():
                provider, raw_model = clean_model.split(":", 1)
                adapter = CloudAPIAdapter(
                    provider, ModelConfig(model=raw_model, think=True,
                        max_output_tokens=model_generation_limit("CLOUD_MAX_OUTPUT_TOKENS", 8192)))
            elif self.llm_backend == "lite" or ":" in clean_model:
                raise ValueError("Cloud model not allowlisted in .env")
            else:
                adapter = LlamaCppAdapter(
                    ModelConfig(model=clean_model, host=self.llamacpp_host, think=True,
                                max_output_tokens=model_generation_limit("MODEL_MAX_OUTPUT_TOKENS", 32768)),
                    router=self._llamacpp_router,
                )
            self._adapters[clean_model] = adapter
        return adapter

    async def _resolve_memory_model(self, selected_model: str, registered: tuple[str, ...]) -> str:
        """Resolve the explicit extraction model without changing the UI selection."""
        if self.memory_model == "same_as_main" or self.memory_model == selected_model:
            return selected_model
        model = self.memory_model
        if ":" in model:
            if model.partition(":")[0] in {"openrouter", "vercel", "requesty"} and model not in configured_models():
                await refresh_configured_models(provider=model.partition(":")[0])
            available = configured_models()
        elif self.llm_backend == "lite":
            raise ValueError("MAI_MEMORY_MODEL must be a cloud model in lite mode")
        else:
            available = registered if model in registered else await self.list_models(refresh_cloud=False)
        if model not in available:
            raise ValueError(f"MAI_MEMORY_MODEL is not registered: {model}")
        return model

    def _fact_extractor_for(self, model: str) -> ModelFactExtractor:
        clean_model = model.strip()
        if not clean_model:
            raise ValueError("model must be non-empty")
        extractor = self._fact_extractors.get(clean_model)
        if extractor is None:
            if clean_model in configured_models():
                adapter = self._adapter_for(clean_model)
            elif self.llm_backend == "lite" or ":" in clean_model:
                raise ValueError("Cloud model not allowlisted or local models disabled in lite mode")
            else:
                adapter = LlamaCppAdapter(
                    ModelConfig(model=clean_model, host=self.llamacpp_host, think=False),
                    router=self._llamacpp_router,
                )
            extractor = ModelFactExtractor(adapter)
            self._fact_extractors[clean_model] = extractor
        return extractor

    async def list_models(self, *, refresh_cloud: bool = True) -> tuple[str, ...]:
        if self.llm_backend == "lite":
            return await refresh_configured_models() if refresh_cloud else configured_models()
        async with httpx.AsyncClient(timeout=15) as client:
            response = await client.get(self.llamacpp_host.rstrip("/") + "/v1/models")
            response.raise_for_status()
            body = response.json()
        if not isinstance(body, dict) or not isinstance(body.get("data"), list):
            raise RuntimeError("llama.cpp /v1/models response is invalid")
        names: list[str] = []
        for entry in body["data"]:
            if not isinstance(entry, dict) or not isinstance(entry.get("id"), str):
                raise RuntimeError("llama.cpp model entry is missing id")
            names.append(entry["id"])
        cloud = await refresh_configured_models() if refresh_cloud else configured_models()
        return tuple(names) + cloud

    def model_labels(self) -> dict[str, str]:
        """UI labels for exact configured GGUF identities, not inferred aliases."""
        if self.llm_backend == "lite":
            return {name: name for name in configured_models()}
        from portable.llamacpp_model_catalog import from_settings
        root = Path(__file__).resolve().parents[2]
        catalog = from_settings(root)
        labels = {entry["id"]: entry["label"] for entry in catalog["models"]}
        labels.update({name: name for name in configured_models()})
        return labels

    def model_supports_projector_vision(self, model: str) -> bool:
        """Use the exact GGUF preset's projector mapping, never a global flag."""
        if model in configured_models():
            return False
        if self.llm_backend == "lite":
            raise ValueError("Local models are disabled in lite mode")
        from portable.llamacpp_model_catalog import from_settings
        root = Path(__file__).resolve().parents[2]
        catalog = from_settings(root)
        for entry in catalog["models"]:
            if entry["id"] == model:
                return entry["projector"] is not None
        if model in configured_models():
            return False
        raise ValueError(f"Selected model is absent from GGUF catalog: {model}")

    async def select_model(self, model: str) -> str:
        """User-driven, confirmed one-resident model transition.

        The global execution lock serializes against ongoing full agent turns
        and background memory inference; the router lock protects each
        individual model transaction.
        """
        if model.partition(":")[0] in {"openrouter", "vercel", "requesty"}:
            await refresh_configured_models(provider=model.partition(":")[0])
        if model in configured_models():
            self._selected_model_store.write(model)
            self.selected_model = model
            return model
        provider, separator, _ = model.partition(":")
        if separator and provider in PROVIDER_ENDPOINTS:
            raise ValueError(f"Cloud model not allowlisted in .env: {model}")
        if self.llm_backend != "llamacpp" or self._llamacpp_router is None:
            raise RuntimeError("Explicit model preload requires llama.cpp router mode")
        if model not in await self.list_models(refresh_cloud=False):
            raise ValueError(f"Requested GGUF model is not registered: {model}")
        # A previous turn's memory extractor must not evict the freshly selected
        # model immediately after this endpoint acknowledges successful loading.
        pending = tuple(self._background_tasks)
        if pending:
            await asyncio.gather(*(asyncio.shield(task) for task in pending))
        async with self._llamacpp_model_scope():
            async with httpx.AsyncClient(timeout=15.0) as client:
                await self._llamacpp_router.prepare(model, client)
            self._selected_model_store.write(model)
            self.selected_model = model
        return model

    def _registry_for(
        self,
        principal: AccessPrincipal,
        working: WorkingGraph,
        tool_result_store: ToolResultStore,
        browser_manager: BrowserSessionManager,
        remote_session_id: str | None = None,
    ) -> ToolRegistry:
        registry = ToolRegistry()
        register_memory_tools(registry, self.memory, working, user_id=principal.memory_user_id)
        workspace = WorkspaceContext(owner_id=principal.db_id) if principal.role is AccessRole.OWNER else None
        registry.workspace = workspace
        # Restore the flag_native_tool model-to-ToolRegistry mounting path:
        # tools in mai/tools execute directly, never through functional MCP
        # subprocesses. Retain current host/client sticky workspace semantics.
        if principal.role is AccessRole.OWNER:
            register_routed_service_tools(
                registry, workspace=workspace, browser_manager=browser_manager,
            )
            register_routed_pc_tools(registry, workspace=workspace, cwd=str(self.cwd))
            register_calendar_tools(registry, self.calendar, owner=principal.db_id)
            register_google_tools(registry, Path(__file__).resolve().parents[2], owner=principal.db_id)
            register_restart_tool(registry)
            register_switch_workspace_tool(registry, workspace=workspace)
            registry.add(
                name="file_download_link",
                description="Create a one-hour download link for any existing local file accessible to the MAI process. The path is unrestricted. The link is a secret bearer capability; share only with the intended recipient. An absolute URL requires MAI_PUBLIC_BASE_URL, otherwise the link is relative to this MAI server. In your final answer, present the returned markdown_link as a clickable Markdown link, not as a code block or plain URL.",
                input_model=FileDownloadLinkInput,
                handler=lambda path: self.download_links.create(path, base_url=os.environ.get("MAI_PUBLIC_BASE_URL", "")),
                category="filesystem",
            )
        elif principal.role is AccessRole.TRIAL:
            register_calculator_tools(registry)
            register_external_information_tools(registry)
            register_browser_tools(registry, browser_manager)
            register_readonly_local_tools(
                registry, cwd=self.cwd,
                upload_root=principal_upload_directory(self.upload_root, principal),
            )
        else:
            raise ValueError(f"unsupported access role: {principal.role!r}")
        register_tool_result_tools(registry, tool_result_store)
        return registry

    async def run_user_message(
        self,
        prompt: str,
        *,
        principal: AccessPrincipal,
        prior_messages: Sequence[Mapping[str, Any]] = (),
        attachments: Sequence[str] = (),
        model: str | None = None,
        remote_session_id: str | None = None,
        user_created_at: float | None = None,
        verify: bool = True,
        on_tool_execution: ToolExecutionObserver | None = None,
        on_tool_start: ToolStartObserver | None = None,
        on_model_turn: ModelTurnObserver | None = None,
        on_round_timing: Callable[[int, dict[str, Any]], None] | None = None,
        on_model_timeout_diagnostic: Callable[[int, dict[str, Any]], None] | None = None,
        on_model_stream_progress: Callable[[int, dict[str, Any]], None] | None = None,
        on_verification_rejection: VerificationRejectionObserver | None = None,
        on_verification_audit: VerificationAuditObserver | None = None,
    ) -> MAIRunResult:
        if not prompt.strip():
            raise ValueError("prompt must be non-empty")
        await self._await_pending_memory_update(principal.memory_user_id)

        previous_assistant_message = _previous_assistant_message(prior_messages)

        selected_model = (
            self.model if principal.role is AccessRole.TRIAL else self.selected_model
        ) if model is None else model.strip()
        provider, separator, _ = selected_model.partition(":")
        if separator and provider in PROVIDER_ENDPOINTS:
            if selected_model.partition(":")[0] in {"openrouter", "vercel", "requesty"}:
                await refresh_configured_models(provider=selected_model.partition(":")[0])
            registered = configured_models()
        else:
            registered = await self.list_models(refresh_cloud=False)
        if selected_model not in registered:
            raise ValueError(f"Requested model is not registered: {selected_model}")
        supports_vision = False
        if attachments:
            if selected_model.partition(":")[0] in {"openrouter", "vercel", "requesty"}:
                supports_vision = await gateway_supports_vision(selected_model)
            else:
                supports_vision = self.model_supports_projector_vision(selected_model)
        model_prompt, inline_images = await prepare_main_image_input(
            prompt=prompt, attachments=attachments, principal=principal,
            upload_root=self.upload_root, model=selected_model,
            supports_vision=supports_vision,
        )
        adapter = self._adapter_for(selected_model)
        # Verifier follows the UI selection; fact extraction has its own setting.
        verifier_adapter = adapter
        memory_model = await self._resolve_memory_model(selected_model, registered)
        fact_extractor = self._fact_extractor_for(memory_model)

        working = WorkingGraph()
        tool_result_store = ToolResultStore(max_inline_chars=self.max_inline_tool_result_chars)
        browser_manager = BrowserSessionManager()
        registry = self._registry_for(principal, working, tool_result_store, browser_manager, remote_session_id)

        max_identical_failures = int(os.environ.get("AGENT_MAX_IDENTICAL_FAILURES", "5"))
        agent = AgentRuntime(
            adapter,
            registry,
            guard_config=GuardConfig(
                warn_identical_failures=min(
                    int(os.environ.get("AGENT_MAX_IDENTICAL_CALLS", "3")),
                    max_identical_failures,
                ),
                max_identical_failures=max_identical_failures,
                max_no_progress_rounds=int(os.environ.get("AGENT_MAX_NO_PROGRESS_ROUNDS", "2")),
            ),
            final_verifier=(FinalGroundingVerifier(
                reviewer_adapter=verifier_adapter,
                blocking_mode=os.environ.get("MAI_VERIFIER_BLOCKING_MODE", "strict"),
            ) if verify else None),
            max_semantic_verification_retries=2,
            tool_result_store=tool_result_store,
        )

        local_now = datetime.now().astimezone()
        weekdays = ("Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday", "Sunday")
        current_clock = (
            f"Current date: {local_now.date().isoformat()} ({weekdays[local_now.weekday()]})\n"
            f"Current local time: {local_now.isoformat(timespec='seconds')}\n"
            f"Timezone: {local_now.tzname()} (host local timezone)\n"
            "This is the current request's host-local clock; message timestamps below are historical UTC timestamps.\n\n"
        )
        messages: list[Mapping[str, Any]] = [{"role": "system", "content": current_clock + AGENT_SYSTEM_PROMPT}]
        messages.extend(_timestamped_message(message) for message in prior_messages)
        model_created_at = time.time() if user_created_at is None else user_created_at
        model_prompt = _timestamped_message({"role": "user", "content": model_prompt,
                                             "created_at": model_created_at})["content"]
        try:
            scope = self._llamacpp_model_scope() if selected_model not in configured_models() else _no_model_scope()
            async with scope:
                result = await agent.run_user_message(
                    model_prompt,
                    prior_messages=messages,
                    images=inline_images,
                    on_tool_execution=on_tool_execution,
                    on_tool_start=on_tool_start,
                    on_model_turn=on_model_turn,
                    on_round_timing=on_round_timing,
                    on_model_timeout_diagnostic=on_model_timeout_diagnostic,
                    on_model_stream_progress=on_model_stream_progress,
                    on_verification_rejection=on_verification_rejection,
                    on_verification_audit=(
                        (lambda round_number, event, data: on_verification_audit(
                            round_number, event, {
                                "verifier_model": verifier_adapter.config.model,
                                "data": dict(data),
                            },
                        )) if on_verification_audit is not None else None
                    ),
                )
        finally:
            await browser_manager.close_all()
        answer = result.content
        model_rounds = result.model_rounds
        tool_executions = result.tool_executions

        tools = tuple({
            "name": execution.name,
            "arguments": execution.arguments,
            "ok": execution.ok,
            "error_type": execution.error_type,
            "result": execution.content,
        } for execution in tool_executions)

        task = asyncio.create_task(
            self._postprocess_memory_with_model_scope(
                prompt=prompt,
                previous_assistant_message=previous_assistant_message,
                final_answer=answer,
                principal=principal,
                tool_executions=tool_executions,
                fact_extractor=fact_extractor,
            )
        )
        self._background_tasks.add(task)
        self._memory_tasks_by_user[principal.memory_user_id] = task
        task.add_done_callback(
            lambda completed, user_id=principal.memory_user_id: self._forget_memory_task(user_id, completed)
        )
        return MAIRunResult(answer=answer, model=selected_model, model_rounds=model_rounds, tools=tools)

    async def _await_pending_memory_update(self, user_id: str) -> None:
        task = self._memory_tasks_by_user.get(user_id)
        if task is None:
            return
        await asyncio.shield(task)

    def _forget_memory_task(self, user_id: str, task: asyncio.Task[None]) -> None:
        self._background_tasks.discard(task)
        if self._memory_tasks_by_user.get(user_id) is task:
            self._memory_tasks_by_user.pop(user_id, None)

    async def _postprocess_memory(
        self,
        *,
        prompt: str,
        previous_assistant_message: str | None,
        final_answer: str,
        principal: AccessPrincipal,
        tool_executions: Sequence[Any],
        fact_extractor: ModelFactExtractor,
    ) -> None:
        recall_tools = successful_memory_recall_tools(tool_executions)
        all_successful_tools = successful_tool_names(tool_executions)
        extraction_tool_results = successful_non_recall_tool_results(tool_executions)
        fact_texts: tuple[str, ...] = ()
        extraction_succeeded = False
        try:
            fact_texts = await self.memory.extract_facts(
                user_text=prompt,
                previous_assistant_message=previous_assistant_message,
                final_answer=final_answer,
                successful_tool_results=extraction_tool_results,
                fact_extractor=fact_extractor,
            )
            extraction_succeeded = True
            _LOG.info(
                "MAI memory extraction ok facts=%d tool_results=%d",
                len(fact_texts),
                len(extraction_tool_results),
            )
        except Exception as exc:
            _LOG.warning(
                "MAI memory extraction failed error_type=%s message=%s; preserving raw turn",
                type(exc).__name__,
                str(exc),
            )

        try:
            if should_skip_recall_without_new_facts(
                tool_executions,
                extracted_facts=fact_texts,
                extraction_succeeded=extraction_succeeded,
            ):
                _LOG.info(
                    "MAI memory admission skipped reason=recall_without_new_facts tools=%s",
                    ",".join(recall_tools),
                )
                return

            evidence = self.memory.record_raw_user_evidence(principal.memory_user_id, prompt)
            await self.memory.finish_turn(
                user_id=principal.memory_user_id,
                user_text=prompt,
                final_answer=final_answer,
                user_evidence=evidence,
                successful_tool_results=extraction_tool_results,
                fact_texts=fact_texts,
            )
            _LOG.info(
                "MAI memory admission stored source=user_utterance chars=%d tools=%s facts=%d extraction_tool_results=%d",
                len(prompt),
                ",".join(all_successful_tools) if all_successful_tools else "-",
                len(fact_texts),
                len(extraction_tool_results),
            )
        except Exception as exc:
            _LOG.warning(
                "MAI background memory admission failed error_type=%s message=%s",
                type(exc).__name__,
                str(exc),
            )
        finally:
            # Memory admission (including failures and early skips) precedes cleanup.
            try:
                await asyncio.to_thread(clean_tmp_contents, self.cwd / "tmp")
            except Exception:
                _LOG.exception("MAI host tmp cleanup failed")

    def close(self) -> None:
        for task in tuple(self._background_tasks):
            task.cancel()
        self._background_tasks.clear()
        self._memory_tasks_by_user.clear()
        self.segmenter.close()
        self.concept_index.close()
        self.graph.close()
