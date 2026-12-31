"""Ollama-native multi-round model/tool execution loop."""
from __future__ import annotations

import json
import logging
import os
import re
import time
from dataclasses import dataclass, replace
from typing import Any, Callable, Literal, Mapping, Sequence

from pydantic import BaseModel, ConfigDict, Field, ValidationError

from ..llm.models import (
    ChatRequest, Message, ModelTurn, NativeToolCall, ThinkSetting,
    conversation_message, working_message,
)
from ..llm.errors import ReasoningLoopDetected
from ..tools.registry import ToolArgumentsError, ToolRegistry, UnknownToolError
from ..tools.tool_manual import ToolManualInput, _tool_manual_schema, _insert_tool_catalog
from .guards import (
    AgentGuard,
    AgentGuardError,
    ExecutionObservation,
    GuardConfig,
    call_fingerprint,
    content_fingerprint,
)
from .tool_results import ToolResultStore
from .tool_errors import tool_failure_payload
from .verification import FinalGroundingVerifier, FinalVerificationResult


_LOG = logging.getLogger("uvicorn.error")
_TOOL_ARGS_LOG_LIMIT = 800
_MAX_NUMERIC_VERIFICATION_RETRIES = 2
_MAX_COVERAGE_VERIFICATION_RETRIES = 2
_MAX_EVIDENCE_VERIFICATION_RETRIES = 5

# Only deterministic, target-specific failures are reusable within one run.
# Transient timeouts, rate limits and server failures must always remain retryable.
_MISSING_RESOURCE_RE = re.compile(r"(?<!\d)404(?!\d)", re.IGNORECASE)


def _permanent_read_failure(name: str, execution: "ToolExecution") -> bool:
    if execution.ok or not execution.handler_started:
        return False
    if name == "web_fetch" and execution.error_type in {
        "WebFetchError", "HTTPStatusError", "WebFetchHTTPError",
    }:
        return bool(_MISSING_RESOURCE_RE.search(execution.audit_content))
    if name in {"document_read"}:
        return execution.error_type in {"FileNotFoundError", "NotADirectoryError"}
    return False



class AgentRuntimeError(RuntimeError):
    """Base class for Agent Runtime failures."""


class VerificationRetriesExhausted(AgentRuntimeError):
    """A candidate still failed verification after its correction budget."""


class ToolResultSerializationError(AgentRuntimeError):
    """A tool returned a value that cannot be represented in a tool message."""


class EmptyFinalResponseError(AgentRuntimeError):
    """The model repeatedly attempted to finish with an empty response."""


class ActivatedToolNotInvokedError(AgentRuntimeError):
    """An explicitly activated, invocation-required tool was never called."""


class BlockedActionReport(BaseModel):
    """Model-authored explanation of an incomplete action, not an execution receipt."""
    model_config = ConfigDict(extra="forbid")
    status: Literal["blocked"]
    explanation: str = Field(min_length=1)
    next_step: str = Field(min_length=1)


class ToolUnavailableInRoundError(AgentRuntimeError):
    """The model called a registered tool that was not exposed in this round."""


@dataclass(frozen=True, slots=True)
class ToolExecution:
    name: str
    arguments: dict[str, Any]
    ok: bool
    content: str
    error_type: str | None = None
    handler_started: bool = False
    source_content_fingerprint: str | None = None
    compact_history_content: str | None = None
    source_content: str | None = None
    reused: bool = False

    @property
    def audit_content(self) -> str:
        return self.content if self.source_content is None else self.source_content

    @property
    def context_content(self) -> str:
        return self.content


def _unresolved_handler_failures(executions: Sequence[ToolExecution]) -> list[ToolExecution]:
    """Retain actual failures not superseded by a successful identical call."""
    latest: dict[str, ToolExecution] = {}
    for execution in executions:
        if execution.handler_started:
            latest[call_fingerprint(execution.name, execution.arguments)] = execution
    return [execution for execution in latest.values() if not execution.ok]


def _failure_summary(executions: Sequence[ToolExecution]) -> str:
    descriptions = []
    for execution in _unresolved_handler_failures(executions)[-3:]:
        payload = json.loads(execution.audit_content)
        descriptions.append(f"{execution.name}: {payload['message']}")
    return "; ".join(descriptions)


ToolExecutionObserver = Callable[[ToolExecution], None]
ToolStartObserver = Callable[[int, NativeToolCall], None]
ModelTurnObserver = Callable[[int, ModelTurn], None]
VerificationRejectionObserver = Callable[[int, FinalVerificationResult], None]
VerificationAuditObserver = Callable[[int, str, Mapping[str, Any]], None]


@dataclass(frozen=True, slots=True)
class AgentFailureContext:
    """Execution evidence retained when an agent run terminates with an error."""

    messages: tuple[Message, ...]
    tool_executions: tuple[ToolExecution, ...]
    model_rounds: int
    last_rejected_draft: str | None = None
    last_verifier_feedback: str | None = None


class AgentRunFailure(AgentRuntimeError):
    """A failed agent run with the original error identity and execution evidence."""

    def __init__(self, cause: Exception, *, context: AgentFailureContext) -> None:
        self.error_type = type(cause).__name__
        self.error_message = str(cause)
        self.context = context
        super().__init__(f"{self.error_type}: {self.error_message}")

    @property
    def user_visible_error(self) -> str:
        """Expose the last unapproved draft as diagnostic data, not a valid answer."""
        if self.context.last_rejected_draft is None:
            return self.error_message
        return (
            f"{self.error_message}\n\n"
            "[검증에 통과하지 못한 마지막 임시답변 — 사실 오류가 있을 수 있으며 확정 답변이 아닙니다]\n\n"
            f"{self.context.last_rejected_draft}"
        )


@dataclass(frozen=True, slots=True)
class AgentRunResult:
    content: str
    messages: tuple[Message, ...]
    tool_executions: tuple[ToolExecution, ...]
    model_rounds: int
    final_turn: ModelTurn
    final_verification: FinalVerificationResult | None = None


class AgentLoop:
    def __init__(
        self,
        adapter,
        registry: ToolRegistry,
        *,
        guard_config: GuardConfig | None = None,
        final_verifier: FinalGroundingVerifier | None = None,
        max_semantic_verification_retries: int = 2,
        tool_result_store: ToolResultStore | None = None,
    ) -> None:
        if max_semantic_verification_retries < 0:
            raise ValueError("max_semantic_verification_retries must be non-negative")
        self.adapter = adapter
        self.registry = registry
        self.guard_config = guard_config or GuardConfig()
        self.final_verifier = final_verifier
        self.max_semantic_verification_retries = max_semantic_verification_retries
        self.tool_result_store = tool_result_store

    async def run(
        self,
        messages: Sequence[Mapping[str, Any]],
        *,
        think: ThinkSetting | None = None,
        options: Mapping[str, Any] | None = None,
        on_tool_execution: ToolExecutionObserver | None = None,
        on_tool_start: ToolStartObserver | None = None,
        on_model_turn: ModelTurnObserver | None = None,
        on_round_timing: Callable[[int, dict[str, Any]], None] | None = None,
        on_model_timeout_diagnostic: Callable[[int, dict[str, Any]], None] | None = None,
        on_model_stream_progress: Callable[[int, dict[str, Any]], None] | None = None,
        on_verification_rejection: VerificationRejectionObserver | None = None,
        on_verification_audit: VerificationAuditObserver | None = None,
    ) -> AgentRunResult:
        history: list[Message] = [conversation_message(message) for message in messages]
        executions: list[ToolExecution] = []
        if self.registry.has("tool_manual"):
            raise ValueError("tool_manual is reserved for native lazy tool activation")
        activated_tool_names: set[str] = set()
        manual_schema = _tool_manual_schema(self.registry.names())
        active_tools = (manual_schema,)
        active_tool_names = frozenset({"tool_manual"})
        guard = AgentGuard(self.guard_config)
        reuse_enabled = os.environ.get("AGENT_EVIDENCE_REUSE_ENABLED", "true").lower() in {"true", "1", "yes"}
        progress_enabled = os.environ.get("AGENT_PROGRESS_SUMMARY_ENABLED", "true").lower() in {"true", "1", "yes"}
        read_cache: dict[str, ToolExecution] = {}
        permanent_failure_cache: dict[str, ToolExecution] = {}
        reuse_count = 0
        round_number = 1
        semantic_verification_retries = 0
        evidence_verification_retries = 0
        numeric_verification_retries = 0
        coverage_verification_retries = 0
        empty_final_retries = 0
        activation_completion_retries = 0
        blocked_action_report: tuple[tuple[str, ...], str] | None = None
        blocked_report_retries = 0
        pending_history_compactions: dict[int, str] = {}
        rejected_final_indices: list[int] = []
        rejection_feedback_indices: list[int] = []
        latest_verification_rejection: tuple[int, int] | None = None
        latest_correction_contract: dict[str, Any] | None = None
        latest_verifier_feedback: str | None = None
        pending_verification_candidate: str | None = None
        consecutive_grounding_rejections = 0
        hypothesis_reconsideration_pending = False
        rejected_evidence_snapshot: frozenset[tuple[str, str]] | None = None
        unchanged_evidence_rejections = 0


        def record_timing(round_idx: int, status: str, *, model_ms: int = 0,
                          tool_ms: int = 0, verifier_ms: int = 0) -> None:
            total_ms = int((time.perf_counter() - round_started) * 1000)
            details = {
                "status": status, "total_elapsed_ms": total_ms,
                "model_elapsed_ms": model_ms, "tool_elapsed_ms": tool_ms,
                "verifier_elapsed_ms": verifier_ms,
            }
            _LOG.info("MAI round timing round=%d %s", round_idx, " ".join(
                f"{key}={value}" for key, value in details.items()
            ))
            if on_round_timing is not None:
                on_round_timing(round_idx, details)

        try:
            while True:
                round_started = time.perf_counter()
                tool_elapsed_ms = 0
                model_elapsed_ms = 0
                _LOG.info("MAI model round start round=%d", round_number)
                # Keep the latest rejected draft and its corresponding verifier
                # feedback together. Older rejected drafts, reasoning, and
                # feedback remain in the audit trail, not the model prompt.
                latest_rejected, latest_feedback = latest_verification_rejection if latest_verification_rejection is not None else (None, None)
                model_history = []
                for index, message in enumerate(history):
                    if index in rejected_final_indices or index in rejection_feedback_indices:
                        continue
                    model_history.append(dict(message))
                if latest_rejected is not None:
                    if latest_feedback is None:
                        raise RuntimeError("rejected draft is missing its verifier feedback")
                    model_history.append({
                        "role": "system",
                        "content": (
                            "The preceding provisional answer was rejected before release; its text is included below only as a draft to reconstruct, never as evidence. "
                            "Continue the SAME agent run with the existing native tools: "
                            "re-observe the unsupported facts using tools or remove/narrow them. "
                            "Do not treat any rejected draft or verifier diagnosis as evidence. "
                            + (
                                "Grounding was rejected repeatedly with unchanged successful evidence. "
                                "Re-observe the disputed facts or change the calculation/verification approach, "
                                "or remove/narrow unsupported claims. Do not merely replace a number "
                                "or paraphrase the same assertion based on the verifier's diagnosis. "
                                if unchanged_evidence_rejections >= 2 else ""
                            )
                            + (
                                "Repeated factual grounding failures: reconsider the central assumption "
                                "behind the previous answer, independently of that answer. "
                                "Return to the original user request and observed evidence; "
                                "consider alternative hypotheses instead of only defending or "
                                "rephrasing the rejected one. Do not assume any alternative is true "
                                "without evidence. "
                                if hypothesis_reconsideration_pending else ""
                            )
                            + "This is the ONLY retained verifier rejection feedback; earlier "
                            "feedback is in the audit log, not this model context.\\n"
                            + json.dumps({
                                "reconsider_initial_hypothesis": hypothesis_reconsideration_pending,
                                "unchanged_evidence_rejections": unchanged_evidence_rejections,
                                "correction_contract": latest_correction_contract,
                                "rejected_provisional_answer": history[latest_rejected].get("content", ""),
                                "verifier_feedback": history[latest_feedback].get("content", ""),
                            }, ensure_ascii=False)
                        ),
                    })
                activated_order = [
                    name for name in self.registry.names()
                    if name in activated_tool_names
                ]
                if progress_enabled and len(executions) >= 3:
                    recent = []
                    seen = set()
                    for item in reversed(executions):
                        if item.name == "tool_manual":
                            continue
                        key = call_fingerprint(item.name, item.arguments)
                        if key in seen:
                            continue
                        seen.add(key)
                        target = item.arguments.get("url") or item.arguments.get("path") or item.arguments.get("target")
                        recent.append({
                            "tool": item.name, "ok": item.ok,
                            "error_type": item.error_type,
                            "source_sha256": item.source_content_fingerprint,
                            "target": str(target)[:200] if target is not None else None,
                        })
                        if len(recent) == 6:
                            break
                    model_history.append({
                        "role": "system",
                        "content": "Deterministic progress ledger (tool metadata only; not a factual summary): "
                                   + json.dumps({
                                       "total_tool_calls": len(executions),
                                       "successful": sum(item.ok for item in executions),
                                       "failed": sum(not item.ok for item in executions),
                                       "reused_read_calls": reuse_count,
                                       "recent_distinct_executions": recent,
                                   }, ensure_ascii=False, separators=(",", ":"))
                                   + ". Refer to original tool outputs or tool_result_read for factual claims.",
                    })
                workspace = getattr(self.registry, "workspace", None)
                if workspace is not None:
                    model_history.append({
                        "role": "system",
                        "content": "Current task workspace (host-verified): "
                                   + workspace.target
                                   + f"; authenticated client worker connected: {str(workspace.client_connected).lower()}"
                                   + ". This target persists for ALL subsequent workspace-capable tools in this task until another successful switch; "
                                   "web, browser, memory, restart, and host tools always run on host. "
                                   "To change target use switch_workspace(target=host|client), "
                                   "not a per-tool remote argument.",
                    })
                if blocked_action_report is None:
                    _insert_tool_catalog(model_history, self.registry, activated_order)
                    active_tools = (manual_schema, *self.registry.native_schemas(activated_order))
                    active_tool_names = frozenset({"tool_manual", *activated_order})
                else:
                    active_tools = ()
                    active_tool_names = frozenset()
                    missing, failures = blocked_action_report
                    model_history.append({
                        "role": "system",
                        "content": (
                            "The recovery attempt could not complete required operations. "
                            "This round is a user-facing blocked-action report, never an execution. "
                            "Do not call any tools or claim the incomplete actions were performed. "
                            "Explain the observed problem and give a practical next step or focused "
                            "question in the user's language. Use only the observed evidence. "
                            "Return the structured report with status=blocked. "
                            "Unexecuted operations: " + ", ".join(missing)
                            + ". Observed unresolved failures: " + failures
                        ),
                    })
                model_started = time.perf_counter()
                try:
                    turn = await self.adapter.chat(ChatRequest(
                        messages=model_history,
                        tools=active_tools,
                        think=think,
                        options=options,
                        response_format=(BlockedActionReport.model_json_schema() if blocked_action_report is not None else None),
                        on_timeout_diagnostic=(
                            (lambda partial: on_model_timeout_diagnostic(round_number, partial))
                            if on_model_timeout_diagnostic is not None else None
                        ),
                        on_stream_progress=(
                            (lambda partial: on_model_stream_progress(round_number, partial))
                            if on_model_stream_progress is not None else None
                        ),
                    ))
                except ReasoningLoopDetected as exc:
                    # The streaming adapter already closed this single model
                    # request. Discard its entire partial assistant message,
                    # including potentially incomplete native tool-call JSON.
                    # Earlier completed tool results and conversation remain.
                    diagnostic = dict(exc.diagnostics)
                    _LOG.warning(
                        "MAI agent recovering from reasoning loop round=%d "
                        "thinking_chars=%s repeat_checks=%s",
                        round_number, diagnostic.get("thinking_chars"),
                        diagnostic.get("repeat_checks"),
                    )
                    if on_model_stream_progress is not None:
                        # Clear the live thinking preview and notify the audit
                        # sink without replaying any partial reasoning text.
                        on_model_stream_progress(round_number, {
                            "thinking": "", "content": "", "tool_fragments": [],
                            "chunks": 0, "finish_reason": None, "complete": False,
                            "reasoning_diagnostics": diagnostic,
                            "recovery_event": "reasoning_loop_interrupted",
                        })
                    # Keep only the most recent recovery instruction in model
                    # context. Repeated recoveries have no count limit but
                    # must not accumulate identical system prompts forever.
                    recovery_indices = [
                        index for index, item in enumerate(history)
                        if item.get("role") == "system"
                        and str(item.get("content", "")).startswith("[REASONING_LOOP_DETECTED]")
                    ]
                    if recovery_indices:
                        removed = set(recovery_indices)
                        history[:] = [
                            item for index, item in enumerate(history) if index not in removed
                        ]
                        # Pending tool-result compactions use indices into
                        # history; removing a prior notice must rebase them.
                        pending_history_compactions = {
                            index - sum(old < index for old in recovery_indices): content
                            for index, content in pending_history_compactions.items()
                            if index not in removed
                        }
                    history.append({
                        "role": "system",
                        "content": (
                            "[REASONING_LOOP_DETECTED] 이전 모델 턴에서 사고무한반복이 확인됨. "
                            "해당 모델 호출만 중지되었고 미완성 사고 및 도구 호출은 폐기되었습니다. "
                            "완료된 도구 결과는 유지됩니다. 이전의 가정이나 결론을 검증 없이 "
                            "사실로 취급하지 마세요. 이미 확보한 증거로 해결할 수 있으면 "
                            "최종 답변을 작성하고, 아니면 한계를 명시하세요. "
                            "동일한 추론을 반복하지 마세요."
                        ),
                    })
                    record_timing(
                        round_number, "reasoning_loop_recovered",
                        model_ms=int((time.perf_counter() - model_started) * 1000),
                    )
                    round_number += 1
                    continue
                model_elapsed_ms = int((time.perf_counter() - model_started) * 1000)
                _LOG.info("MAI model timing round=%d model_elapsed_ms=%d", round_number, model_elapsed_ms)
                for history_index, compact_content in pending_history_compactions.items():
                    previous = history[history_index]
                    history[history_index] = {**previous, "content": compact_content}
                pending_history_compactions.clear()
                if on_model_turn is not None:
                    on_model_turn(round_number, turn)
                history.append(working_message(turn.assistant_message))

                if blocked_action_report is not None:
                    missing, failures = blocked_action_report
                    try:
                        if turn.tool_calls:
                            raise ValueError("blocked-action report must not call tools")
                        report = BlockedActionReport.model_validate_json(turn.content, strict=True)
                    except (ValueError, ValidationError):
                        if blocked_report_retries < 1:
                            blocked_report_retries += 1
                            history.pop()
                            history.append({"role": "system", "content": "The blocked-action report did not follow its schema. Return status=blocked, explanation, and next_step without tool calls."})
                            record_timing(round_number, "blocked_report_retry", model_ms=model_elapsed_ms)
                            round_number += 1
                            continue
                        # Report the observed failure even if the reporting model
                        # cannot produce the required structured explanation.
                        report = None
                    status_text = (
                        "Requested operations not executed: " + ", ".join(missing)
                        + ".\n\nObserved execution context: " + failures
                    )
                    content = (report.explanation + "\n\n" + report.next_step + "\n\n" + status_text
                               if report is not None else status_text + "\n\nThe model could not provide a valid recovery explanation.")
                    turn = replace(turn, content=content, tool_calls=(),
                                   assistant_message={"role": "assistant", "content": content})
                    history[-1] = working_message(turn.assistant_message)
                    # The actual incomplete status is appended from execution
                    # records, not supplied by the model. Normal verification
                    # below still applies when enabled.

                if not turn.tool_calls:
                    # Some side-effecting native tools require a real invocation
                    # after activation. Never treat tool_manual success as the
                    # effect's execution receipt; reject unsupported final output
                    # using structural registry metadata, not text matching.
                    pending_actions = [
                        name for name in activated_tool_names
                        if self.registry.get(name).activation_requires_invocation
                        and not any(execution.name == name and execution.handler_started for execution in executions)
                    ]
                    if pending_actions and blocked_action_report is None:
                        failed_prerequisites = _failure_summary(executions)
                        if activation_completion_retries >= 1:
                            blocked_action_report = (
                                tuple(sorted(pending_actions)),
                                failed_prerequisites or "No unresolved handler failure was recorded; the required tool was not invoked.",
                            )
                            record_timing(round_number, "blocked_action_report_requested", model_ms=model_elapsed_ms)
                            round_number += 1
                            continue
                        activation_completion_retries += 1
                        _LOG.warning(
                            "MAI missing required tool invocation round=%d tools=%s",
                            round_number, ",".join(sorted(pending_actions)),
                        )
                        history.append({
                            "role": "system",
                            "content": (
                                "Your latest final answer was rejected: you activated "
                                "these side-effecting native tools but never invoked them: "
                                + ", ".join(sorted(pending_actions))
                                + ". tool_manual only exposes a tool schema; it DOES NOT "
                                "perform the operation. Only call the activated tool when "
                                "its required arguments and prerequisites are established. "
                                "If an earlier tool failed, safely resolve that prerequisite "
                                "on the intended workspace if possible. Never invent "
                                "arguments or invoke a side effect merely to satisfy this guard. "
                                "If you cannot resolve the prerequisite, report the observed "
                                "failure and the operation that remains unexecuted. "
                                "Do not claim acceptance or success without a real receipt."
                                + (" Observed unresolved tool failures: " + failed_prerequisites
                                   if failed_prerequisites else "")
                            ),
                        })
                        record_timing(round_number, "activation_invocation_retry", model_ms=model_elapsed_ms)
                        round_number += 1
                        continue
                    if not turn.content.strip():
                        if empty_final_retries >= 1:
                            raise EmptyFinalResponseError(
                                "model returned an empty final response again after a structural retry"
                            )
                        empty_final_retries += 1
                        _LOG.warning(
                            "MAI empty final response rejected round=%d retry=%d/1",
                            round_number,
                            empty_final_retries,
                        )
                        history.append({
                            "role": "system",
                            "content": (
                                "Your previous assistant turn attempted to finish with an empty response. "
                                "Do not finish with empty content. Continue the task: call any additional tools "
                                "you still need, or provide a non-empty final answer that directly addresses the user."
                            ),
                        })
                        record_timing(round_number, "empty_final_retry", model_ms=model_elapsed_ms, tool_ms=tool_elapsed_ms)
                        round_number += 1
                        continue

                    _LOG.info(
                        "MAI provisional answer verification round=%d chars=%d semantic_retries=%d numeric_retries=%d coverage_retries=%d",
                        round_number,
                        len(turn.content),
                        semantic_verification_retries,
                        numeric_verification_retries,
                        coverage_verification_retries,
                    )
                    verification_started = time.perf_counter()
                    if self.final_verifier is not None:
                        pending_verification_candidate = turn.content
                        verification = await self.final_verifier.verify(
                            candidate=turn.content,
                            messages=[conversation_message(message) for index, message in enumerate(history) if index not in rejected_final_indices and index not in rejection_feedback_indices],
                            # executions starts empty for this run and contains only tool calls
                            # after the current user input, across any correction rounds.
                            # Never pull tool results from prior conversation history.
                            tool_results=tuple(
                                (execution.name, execution.ok, execution.error_type, execution.content)
                                for execution in executions
                            ),
                            tool_arguments=tuple(execution.arguments for execution in executions),
                            on_audit_event=(
                                (lambda event, details: on_verification_audit(round_number, event, details))
                                if on_verification_audit is not None else None
                            ),
                        )
                        pending_verification_candidate = None
                        if not verification.ok:
                            rejected_final_indices.append(len(history) - 1)
                            issue_codes = ",".join(issue.code for issue in verification.issues) or "unknown"
                            numeric_failure = any(
                                issue.code == "numeric_grounding_failed"
                                for issue in verification.issues
                            )
                            semantic_failure = any(
                                issue.code == "task_alignment_failed"
                                for issue in verification.issues
                            )
                            evidence_failure = any(
                                issue.code in {
                                    "evidence_grounding_failed", "claim_grounding_failed",
                                    "evidence_scope_expansion", "action_outcome_unverified",
                                    "action_outcome_contradicted",
                                }
                                for issue in verification.issues
                            )
                            # A repeated factual-grounding rejection is a signal to
                            # reconsider the answer hypothesis, not merely reword it.
                            # This is task-agnostic and does not prescribe tool queries.
                            if any(issue.code in {
                                "claim_grounding_failed", "evidence_grounding_failed",
                                "evidence_scope_expansion",
                            } for issue in verification.issues):
                                consecutive_grounding_rejections += 1
                            else:
                                consecutive_grounding_rejections = 0
                            hypothesis_reconsideration_pending = consecutive_grounding_rejections >= 2
                            if numeric_failure or evidence_failure:
                                evidence_snapshot = frozenset(
                                    (execution.name, execution.source_content_fingerprint
                                     or content_fingerprint(execution.content))
                                    for execution in executions
                                    if execution.ok and execution.name != "tool_manual"
                                )
                                unchanged_evidence_rejections = (
                                    unchanged_evidence_rejections + 1
                                    if evidence_snapshot == rejected_evidence_snapshot else 1
                                )
                                rejected_evidence_snapshot = evidence_snapshot
                            else:
                                unchanged_evidence_rejections = 0
                                rejected_evidence_snapshot = None
                            coverage_failure = any(
                                issue.code == "evidence_coverage_insufficient"
                                for issue in verification.issues
                            )
                            exhausted = (
                                (numeric_failure and numeric_verification_retries >= _MAX_NUMERIC_VERIFICATION_RETRIES)
                                or (semantic_failure and semantic_verification_retries >= self.max_semantic_verification_retries)
                                or (evidence_failure and evidence_verification_retries >= _MAX_EVIDENCE_VERIFICATION_RETRIES)
                                or (coverage_failure and coverage_verification_retries >= _MAX_COVERAGE_VERIFICATION_RETRIES)
                            )
                            latest_verifier_feedback = verification.feedback_message()
                            if on_verification_rejection is not None:
                                on_verification_rejection(round_number, verification)
                            if exhausted:
                                raise VerificationRetriesExhausted(
                                    "provisional answer verification correction budget exhausted: " + issue_codes)
                            if numeric_failure:
                                numeric_verification_retries += 1
                            if semantic_failure:
                                semantic_verification_retries += 1
                            if evidence_failure:
                                evidence_verification_retries += 1
                            if coverage_failure:
                                coverage_verification_retries += 1
                            _LOG.warning(
                                "MAI provisional answer rejected round=%d issues=%s semantic_retries=%d/%d numeric_retries=%d/%d coverage_retries=%d/%d evidence_retries=%d/%d",
                                round_number,
                                issue_codes,
                                semantic_verification_retries,
                                self.max_semantic_verification_retries,
                                numeric_verification_retries,
                                _MAX_NUMERIC_VERIFICATION_RETRIES,
                                coverage_verification_retries,
                                _MAX_COVERAGE_VERIFICATION_RETRIES,
                                evidence_verification_retries,
                                _MAX_EVIDENCE_VERIFICATION_RETRIES,
                            )
                            feedback = verification.feedback_message()
                            latest_correction_contract = verification.correction_contract()
                            history.append({"role": "system", "content": feedback})
                            rejection_feedback_indices.append(len(history) - 1)
                            latest_verification_rejection = (rejected_final_indices[-1], len(history) - 1)
                            record_timing(round_number, "verification_retry", model_ms=model_elapsed_ms, tool_ms=tool_elapsed_ms, verifier_ms=int((time.perf_counter()-verification_started)*1000))
                            round_number += 1
                            continue
                    record_timing(round_number, "blocked_action_report" if blocked_action_report is not None else "completed", model_ms=model_elapsed_ms, tool_ms=tool_elapsed_ms, verifier_ms=int((time.perf_counter()-verification_started)*1000) if self.final_verifier is not None else 0)
                    _LOG.info("MAI final accepted round=%d", round_number)
                    for history_index in reversed(rejected_final_indices):
                        del history[history_index]
                    return AgentRunResult(
                        content=turn.content,
                        messages=tuple(conversation_message(message) for message in history),
                        tool_executions=tuple(executions),
                        model_rounds=round_number,
                        final_turn=replace(turn, thinking="", assistant_message=conversation_message(turn.assistant_message)),
                        final_verification=verification if self.final_verifier is not None else None,
                    )

                round_observations: list[ExecutionObservation] = []
                round_notices: list[str] = []
                for call in turn.tool_calls:
                    call_fp = call_fingerprint(call.name, call.arguments)
                    guard_blocked = False
                    _LOG.info(
                        "MAI tool call round=%d name=%s args=%s",
                        round_number,
                        call.name,
                        _format_log_arguments(call.arguments),
                    )
                    started = time.perf_counter()
                    if on_tool_start is not None:
                        on_tool_start(round_number, call)
                    try:
                        guard.before_tool_call(call.name, call.arguments)
                    except AgentGuardError as exc:
                        guard_blocked = True
                        execution = self._guard_failure_execution(call, exc)
                        round_notices.append(
                            "Structural guard blocked one native tool call after repeated unchanged behavior. "
                            "That blocked call is a real failed tool result. Other tool results from the same round remain valid. "
                            "Use the success and failure results above, change the call or approach if more work is needed, "
                            "or finish by reporting the remaining failure."
                        )
                    else:
                        cacheable = call.name in {"web_search", "web_fetch", "document_read", "code_read"}
                        cached_failure = permanent_failure_cache.get(call_fp)
                        cached = read_cache.get(call_fp) if reuse_enabled and cacheable else None
                        if cached_failure is not None:
                            # Exact failed target, known permanent result. Preserve
                            # the original error while avoiding the repeated I/O.
                            execution = replace(cached_failure, reused=True, handler_started=False)
                            _LOG.info("MAI permanent failure cache hit round=%d name=%s", round_number, call.name)
                        elif cached is not None:
                            # Read-only success reuse is separately opt-in.
                            execution = replace(cached, reused=True, handler_started=False)
                            reuse_count += 1
                            _LOG.info("MAI read cache hit round=%d name=%s", round_number, call.name)
                        else:
                            execution = await self._execute_tool(
                                call,
                                available_tool_names=active_tool_names,
                                activated_tool_names=activated_tool_names,
                            )
                            if call.name == "switch_workspace" and execution.ok:
                                # Location changes invalidate read results and
                                # permanent failures from the previous workspace.
                                read_cache.clear()
                                permanent_failure_cache.clear()
                            if _permanent_read_failure(call.name, execution):
                                permanent_failure_cache[call_fp] = execution
                            if reuse_enabled and cacheable and execution.ok and execution.handler_started:
                                read_cache[call_fp] = execution
                            if call.name in {"file_write", "document_edit", "terminal_run", "code_write"}:
                                # An arbitrary shell command can modify local files.
                                read_cache.clear()
                                # Local paths may now exist. Web 404s are independent.
                                for fingerprint, failure in list(permanent_failure_cache.items()):
                                    if failure.name in {"document_read", "code_read"}:
                                        del permanent_failure_cache[fingerprint]
                    elapsed_ms = int((time.perf_counter() - started) * 1000)
                    tool_elapsed_ms += elapsed_ms
                    executions.append(execution)
                    if on_tool_execution is not None:
                        on_tool_execution(execution)
                    _LOG.info(
                        "MAI tool result round=%d name=%s ok=%s handler_started=%s reused=%s error_type=%s elapsed_ms=%d visible_chars=%d",
                        round_number,
                        execution.name,
                        str(execution.ok).lower(),
                        str(execution.handler_started).lower(),
                        str(execution.reused).lower(),
                        execution.error_type or "-",
                        elapsed_ms,
                        len(execution.content),
                    )
                    history.append({"role": "tool", "tool_name": call.name, "content": execution.content})
                    if execution.compact_history_content is not None:
                        pending_history_compactions[len(history) - 1] = execution.compact_history_content
                    observation = ExecutionObservation(
                        call_fingerprint=call_fp,
                        ok=execution.ok,
                        content_fingerprint=(
                            execution.source_content_fingerprint
                            or content_fingerprint(execution.content)
                        ),
                        error_type=execution.error_type,
                    )
                    if not guard_blocked:
                        notice = guard.after_tool_execution(observation)
                        if notice is not None:
                            round_notices.append(notice)
                        if not execution.ok:
                            similar_notice = guard.after_similar_failure(
                                call.name, call.arguments, ok=False,
                                error_type=execution.error_type,
                                execution_target=(getattr(getattr(self.registry, "workspace", None), "target", "host")),
                            )
                            if similar_notice is not None:
                                round_notices.append(similar_notice)
                    round_observations.append(observation)

                try:
                    guard.after_tool_round(round_observations)
                except AgentGuardError as exc:
                    _LOG.warning(
                        "MAI structural round guard reported round=%d error_type=%s message=%s",
                        round_number,
                        type(exc).__name__,
                        str(exc),
                    )
                    round_notices.append(
                        "Structural guard detected a repeated no-progress tool round. "
                        "The completed success and failure tool results above remain authoritative. "
                        "Do not repeat the same tool round unchanged; choose a different approach or provide the final answer."
                    )
                for notice in dict.fromkeys(round_notices):
                    _LOG.warning("MAI structural recovery notice round=%d message=%s", round_number, notice)
                    history.append({"role": "system", "content": notice})
                record_timing(round_number, "tools", model_ms=model_elapsed_ms, tool_ms=tool_elapsed_ms)
                round_number += 1
        except AgentRunFailure:
            raise
        except Exception as exc:
            record_timing(round_number, "failed", tool_ms=tool_elapsed_ms, model_ms=model_elapsed_ms)
            _LOG.exception("MAI agent run failed round=%d error_type=%s", round_number, type(exc).__name__)
            raise AgentRunFailure(
                exc,
                context=AgentFailureContext(
                    messages=tuple(conversation_message(message) for message in history),
                    tool_executions=tuple(executions),
                    model_rounds=round_number,
                    last_rejected_draft=(
                        pending_verification_candidate if pending_verification_candidate is not None
                        else (str(history[rejected_final_indices[-1]].get("content", ""))
                              if rejected_final_indices else None)
                    ),
                    last_verifier_feedback=latest_verifier_feedback,
                ),
            ) from exc

    async def _execute_tool(
        self,
        call: NativeToolCall,
        *,
        available_tool_names: frozenset[str],
        activated_tool_names: set[str],
    ) -> ToolExecution:
        if call.name not in available_tool_names and (self.registry.has(call.name) or call.name == "tool_manual"):
            exc = ToolUnavailableInRoundError(
                f"native tool '{call.name}' is registered but not activated in the current model round; "
                "activate it with tool_manual before using its schema. This is not a missing capability."
            )
            payload = tool_failure_payload(exc, required_activation={"name": "tool_manual", "arguments": {"tools": [call.name]}})
            source_content = _serialize_tool_content(payload)
            model_content, compact_content = self._model_contents(source_content)
            return ToolExecution(
                name=call.name,
                arguments=dict(call.arguments),
                ok=False,
                content=model_content,
                error_type=type(exc).__name__,
                handler_started=False,
                source_content_fingerprint=content_fingerprint(source_content),
                compact_history_content=compact_content, source_content=source_content,
            )
        try:
            if call.name == "tool_manual":
                try:
                    request = ToolManualInput.model_validate(call.arguments, strict=True)
                except ValidationError as exc:
                    raise ToolArgumentsError("invalid arguments for native tool 'tool_manual'") from exc
                requested = request.tools
                unknown = sorted(set(requested) - frozenset(self.registry.names()))
                if unknown:
                    exc = UnknownToolError(f"tool_manual requested unknown tools: {unknown}")
                    payload = tool_failure_payload(exc, unknown_tools=unknown, available_tools=list(self.registry.names()))
                    source_content = _serialize_tool_content(payload)
                    model_content, compact_content = self._model_contents(source_content)
                    return ToolExecution(
                        name=call.name,
                        arguments=dict(call.arguments),
                        ok=False,
                        content=model_content,
                        error_type=type(exc).__name__,
                        handler_started=False,
                        source_content_fingerprint=content_fingerprint(source_content),
                        compact_history_content=compact_content, source_content=source_content,
                    )
                # Validate all contexts before activating any tool. Do not put
                # the context instructions into this control tool's response.
                self.registry.model_context(names=requested)
                value = {"activated_tools": requested, "available_next_round": True}
                activated_tool_names.update(requested)
            else:
                value = await self.registry.invoke(call)
        except Exception as exc:
            payload = tool_failure_payload(exc)
            source_content = _serialize_tool_content(payload)
            model_content, compact_content = self._model_contents(source_content)
            return ToolExecution(
                name=call.name,
                arguments=dict(call.arguments),
                ok=False,
                content=model_content,
                error_type=type(exc).__name__,
                handler_started=not isinstance(exc, (UnknownToolError, ToolArgumentsError)),
                source_content_fingerprint=content_fingerprint(source_content),
                compact_history_content=compact_content, source_content=source_content,
            )
        source_content = _serialize_tool_content(value)
        if call.name in {"web_search", "web_fetch"} and self.tool_result_store is not None:
            # Preserve full evidence for audit and on-demand reads, while
            # keeping only literal source excerpts in subsequent model rounds.
            views = self.tool_result_store.web_model_views(source_content, tool_name=call.name)
            model_content, compact_content = views.initial_content, views.compact_history_content
        elif call.name in {"document_read", "code_read"} and self.tool_result_store is not None and os.environ.get("AGENT_PROGRESS_SUMMARY_ENABLED", "true").lower() in {"true", "1", "yes"}:
            views = self.tool_result_store.file_model_views(source_content, tool_name=call.name)
            model_content, compact_content = views.initial_content, views.compact_history_content
        else:
            model_content, compact_content = self._model_contents(source_content)
        return ToolExecution(
            name=call.name,
            arguments=dict(call.arguments),
            ok=True,
            content=model_content,
            handler_started=True,
            source_content_fingerprint=content_fingerprint(source_content),
            compact_history_content=compact_content, source_content=source_content,
        )

    def _guard_failure_execution(self, call: NativeToolCall, exc: AgentGuardError) -> ToolExecution:
        payload = tool_failure_payload(exc)
        source_content = _serialize_tool_content(payload)
        model_content, compact_content = self._model_contents(source_content)
        return ToolExecution(
            name=call.name,
            arguments=dict(call.arguments),
            ok=False,
            content=model_content,
            error_type=type(exc).__name__,
            handler_started=False,
            source_content_fingerprint=content_fingerprint(source_content),
            compact_history_content=compact_content, source_content=source_content,
        )

    def _model_contents(self, content: str) -> tuple[str, str | None]:
        if self.tool_result_store is None:
            return content, None
        views = self.tool_result_store.model_views(content)
        return views.initial_content, views.compact_history_content


def _format_log_arguments(arguments: Mapping[str, Any], *, limit: int = _TOOL_ARGS_LOG_LIMIT) -> str:
    try:
        text = json.dumps(dict(arguments), ensure_ascii=False, sort_keys=True, separators=(",", ":"))
    except (TypeError, ValueError):
        text = repr(dict(arguments))
    if len(text) <= limit:
        return text
    return text[: max(0, limit - 18)] + "...[truncated]"


def _serialize_tool_content(value: Any) -> str:
    if isinstance(value, str):
        return value
    try:
        return json.dumps(value, ensure_ascii=False, separators=(",", ":"))
    except (TypeError, ValueError) as exc:
        raise ToolResultSerializationError(
            f"tool result of type {type(value).__name__} is not JSON serializable"
        ) from exc
