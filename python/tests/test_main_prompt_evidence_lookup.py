"""Semantic contracts for consolidated main-agent prompt."""
from mai.app.runtime import AGENT_SYSTEM_PROMPT


def test_main_prompt_requires_evidence_and_uncertainty():
    assert "Distinguish user-provided facts, observed evidence" in AGENT_SYSTEM_PROMPT
    assert "Verify unsupported factual claims" in AGENT_SYSTEM_PROMPT


def test_main_prompt_documents_file_and_document_permissions():
    assert "file_list" not in AGENT_SYSTEM_PROMPT
    assert "document_read reads plain text and supported structured" in AGENT_SYSTEM_PROMPT
    assert "Trial accounts may use file_write only inside their own upload directory" in AGENT_SYSTEM_PROMPT
    assert "There is no separate file_create tool" in AGENT_SYSTEM_PROMPT


def test_main_prompt_requires_complete_answers_without_brevity_directives():
    assert "Answer the current request completely" in AGENT_SYSTEM_PROMPT
    assert "Report material failures and uncertainty" in AGENT_SYSTEM_PROMPT
    assert "Keep final answers concise" not in AGENT_SYSTEM_PROMPT


def test_main_prompt_requires_workspace_and_scratch_cleanup():
    assert 'switch_workspace(target="client")' in AGENT_SYSTEM_PROMPT
    assert "A failed switch preserves the prior target" in AGENT_SYSTEM_PROMPT
    assert "without falling back to host" in AGENT_SYSTEM_PROMPT
    assert "after memory postprocessing" in AGENT_SYSTEM_PROMPT
    assert 'terminal_run(temporary_outputs=[...])' in AGENT_SYSTEM_PROMPT
    assert "removes only that task's directory" in AGENT_SYSTEM_PROMPT


def test_main_prompt_preserves_numeric_and_calculator_contracts():
    assert "aggregation levels" in AGENT_SYSTEM_PROMPT
    assert "Do not silently transform, round, or reconcile source values" in AGENT_SYSTEM_PROMPT
    assert "activate and use the calculator tool instead of mental arithmetic" in AGENT_SYSTEM_PROMPT
    assert "Preserve the formula and source values" in AGENT_SYSTEM_PROMPT


def test_main_prompt_requires_restart_authorization_and_verified_outcomes():
    assert "it is not a permanent model shutdown" in AGENT_SYSTEM_PROMPT
    assert "Otherwise ask the user and do not invoke restart" in AGENT_SYSTEM_PROMPT
    assert "never infer authorization from keyword matching alone" in AGENT_SYSTEM_PROMPT
    assert "confirms only external handoff" in AGENT_SYSTEM_PROMPT
