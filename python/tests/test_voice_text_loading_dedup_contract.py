"""Static contracts for a single loading row shared by text and voice submissions."""
from pathlib import Path


ROOT = Path(__file__).resolve().parents[1]
CHAT = (ROOT / "mai/app/static/resumable-chat.js").read_text(encoding="utf-8")
VOICE = (ROOT / "mai/app/static/voice-input.js").read_text(encoding="utf-8")
UI = (ROOT / "mai/app/static/index.html").read_text(encoding="utf-8")


def test_voice_recognition_only_submits_the_standard_text_form():
    assert "input.innerText = recognized.trim();" in VOICE
    assert "input.dispatchEvent(new Event('input'));" in VOICE
    assert "form.requestSubmit(send);" in VOICE
    assert "'/chat/jobs'" not in VOICE
    assert "const pending=addThinking();" in UI


def test_chat_recovery_behavior():
    import shutil
    import subprocess
    import pytest

    node = shutil.which("node")
    if node is None:
        pytest.skip("Node.js required for executing browser recovery behavior")
    subprocess.run([node, str(ROOT / "tests/test_chat_recovery_behavior.cjs")],
                   cwd=ROOT, check=True, timeout=30)


def test_voice_auto_send_after_silence_and_resume_after_answer_unchanged():
    # Both local VAD and Web Speech use the configured silence duration;
    # recognition text goes through the normal form submit, not a second chat API.
    assert "windowEnd - capture.lastSpeechEnd >= capture.silenceSamples" in VOICE
    assert "silenceSamples: context.sampleRate * config.silence_seconds" in VOICE
    assert "config.silence_seconds * 1000" in VOICE
    assert "form.requestSubmit(send);" in VOICE

    # MAI reply completion resumes listening, immediately without TTS or
    # after TTS completes. No parallel voice-specific loading bubble is made.
    assert "document.addEventListener('mai:answer-complete', event => {" in VOICE
    assert "function resumeAfterAnswer()" in VOICE
    assert "if (!ttsEnabled || !event.detail?.text) { resumeAfterAnswer(); return; }" in VOICE
    assert "utterance.onend = () => {" in VOICE
    assert "resumeAfterAnswer();" in VOICE
    assert "function addThinking()" not in VOICE
