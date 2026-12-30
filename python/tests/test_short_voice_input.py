"""VAD, Whisper, speaker profiles and Owner authentication."""
from __future__ import annotations

import asyncio
from concurrent.futures import ThreadPoolExecutor
import io
from threading import Event
from types import SimpleNamespace
import wave

import numpy as np
import pytest
from fastapi import HTTPException

from mai.app.voice import MAX_RECORDING_BYTES, MAX_RECORDING_SECONDS, VoiceService


def wav(seconds):
    samples = (np.sin(np.arange(int(seconds * 16000)) * 0.1) * 1000).astype("<i2")
    output = io.BytesIO()
    with wave.open(output, "wb") as recording:
        recording.setnchannels(1)
        recording.setsampwidth(2)
        recording.setframerate(16000)
        recording.writeframes(samples.tobytes())
    return output.getvalue()


class SpeechVAD:
    def get_speech_segments(self, audio, *, sample_rate, min_speech_duration):
        assert min_speech_duration == 0.0
        return [SimpleNamespace(start=0, end=len(audio) / sample_rate)]


class Transcriber:
    def __init__(self, text="응"):
        self.text = text
        self.calls = []

    def transcribe(self, speech, *, vad_filter):
        self.calls.append((len(speech), vad_filter))
        return iter([SimpleNamespace(text=self.text)]), None


def service():
    voice = VoiceService()
    voice._encoder = SimpleNamespace(embed=lambda audio: np.array([1., 0.], dtype=np.float32))
    voice._vad = SpeechVAD()
    voice._transcriber = Transcriber()
    return voice


@pytest.mark.parametrize("seconds", [0.05, 0.1, 0.25, 0.49])
def test_short_utterance_transcribes_after_verification(seconds, tmp_path):
    voice = service()
    voice.root = tmp_path
    voice.enroll("owner", wav(3))
    assert voice.transcribe_verified("owner", wav(seconds)) == "응"
    assert voice._transcriber.calls == [(int(seconds * 16000), False)]


def test_empty_transcription_is_rejected(tmp_path):
    voice = service()
    voice.root = tmp_path
    voice.enroll("owner", wav(3))
    voice._transcriber = Transcriber(" ")
    with pytest.raises(HTTPException) as exc:
        voice.transcribe_verified("owner", wav(0.1))
    assert exc.value.status_code == 422
    assert exc.value.detail == {
        "code": "insufficient_speech",
        "message": "no speech recognized",
    }


def test_empty_wav_is_insufficient_speech():
    voice = service()
    with pytest.raises(HTTPException) as exc:
        voice._waveform(wav(0))
    assert exc.value.status_code == 422
    assert exc.value.detail["code"] == "insufficient_speech"


def test_silence_is_insufficient_speech(tmp_path):
    voice = service()
    class SilentVAD:
        def get_speech_segments(self, audio, **kwargs):
            return []
    voice.root = tmp_path
    voice.enroll("owner", wav(3))
    voice._vad = SilentVAD()
    with pytest.raises(HTTPException) as exc:
        voice.transcribe_verified("owner", wav(0.1))
    assert exc.value.status_code == 422
    assert exc.value.detail["code"] == "insufficient_speech"


def test_activity_returns_first_and_last_speech_boundaries():
    class SegmentedVAD:
        def get_speech_segments(self, audio, **kwargs):
            return [SimpleNamespace(start=0.02, end=0.04), SimpleNamespace(start=0.08, end=0.1)]

    voice = service()
    voice._vad = SegmentedVAD()
    assert voice.speech_bounds(wav(0.1)) == pytest.approx((0.02, 0.1))


def test_activity_can_run_during_transcription(tmp_path):
    started = Event()
    release = Event()

    class BlockingTranscriber(Transcriber):
        def transcribe(self, speech, *, vad_filter):
            started.set()
            if not release.wait(timeout=5):
                raise TimeoutError("Test did not release transcription")
            return super().transcribe(speech, vad_filter=vad_filter)

    voice = service()
    voice.root = tmp_path
    voice.enroll("owner", wav(3))
    voice._transcriber = BlockingTranscriber()
    with ThreadPoolExecutor(max_workers=2) as executor:
        transcription = executor.submit(voice.transcribe_verified, "owner", wav(0.1))
        try:
            assert started.wait(timeout=5)
            activity = executor.submit(voice.speech_bounds, wav(0.1))
            assert activity.result(timeout=2) == pytest.approx((0, 0.1))
            speaker_activity = executor.submit(voice.speaker_activity, "owner", wav(0.1))
            assert speaker_activity.result(timeout=2)["segments"] == [{"start_seconds": 0.0, "end_seconds": 0.1}]
        finally:
            release.set()
        assert transcription.result(timeout=5) == "응"


def test_voice_config_reports_local_profile(monkeypatch, tmp_path):
    from mai.app import server
    from mai.app.access import AccessPrincipal, AccessRole
    voice = service()
    voice.root = tmp_path
    owner = AccessPrincipal(user_id="owner", db_id="owner", role=AccessRole.OWNER)
    monkeypatch.setattr(server, "_voice_service", voice)
    monkeypatch.setattr(server, "_auth_sessions", {"owner-token": owner})
    monkeypatch.setenv("VOICE_STT_PROVIDER", "local")
    config = asyncio.run(server.voice_config(authorization="Bearer owner-token"))
    assert config["stt_provider"] == "local"
    assert config["max_recording_seconds"] == MAX_RECORDING_SECONDS
    assert config["max_recording_bytes"] == MAX_RECORDING_BYTES
    assert config["local_voice_profile"] == {"enrolled": False, "count": 0, "max_profiles": 5, "enrollment_min_speech_seconds": 3.0}
    assert "profile_path" not in config


def test_transcribe_endpoint_keeps_owner_auth(monkeypatch, tmp_path):
    from mai.app import server
    from mai.app.access import AccessPrincipal, AccessRole
    from starlette.datastructures import UploadFile
    voice = service()
    monkeypatch.setattr(server, "_voice_service", voice)
    monkeypatch.setattr(server, "_auth_sessions", {
        "owner-token": AccessPrincipal(user_id="owner", db_id="owner", role=AccessRole.OWNER),
        "trial-token": AccessPrincipal(user_id="trial", db_id="trial", role=AccessRole.TRIAL),
    })
    voice.root = tmp_path
    file = UploadFile(filename="voice.wav", file=io.BytesIO(wav(0.1)))
    with pytest.raises(HTTPException) as missing:
        asyncio.run(server.voice_transcribe(file=file, authorization="Bearer owner-token"))
    assert missing.value.status_code == 409
    sample = UploadFile(filename="enroll.wav", file=io.BytesIO(wav(3)))
    assert asyncio.run(server.voice_enroll(file=sample, authorization="Bearer owner-token")) == {"enrolled": True, "count": 1, "max_profiles": 5}
    file = UploadFile(filename="voice.wav", file=io.BytesIO(wav(0.1)))
    result = asyncio.run(server.voice_transcribe(file=file, authorization="Bearer owner-token"))
    assert result == {"text": "응"}
    activity_file = UploadFile(filename="activity.wav", file=io.BytesIO(wav(0.1)))
    activity = asyncio.run(server.voice_activity(file=activity_file, authorization="Bearer owner-token"))
    assert activity == {"speech_start_seconds": 0.0, "speech_end_seconds": 0.1}
    rejected = UploadFile(filename="voice.wav", file=io.BytesIO(wav(0.1)))
    with pytest.raises(HTTPException) as exc:
        asyncio.run(server.voice_transcribe(file=rejected, authorization="Bearer trial-token"))
    assert exc.value.status_code == 403

def test_profile_mismatch_does_not_transcribe_or_adapt(tmp_path, caplog):
    voice = service()
    voice.root = tmp_path
    voice.enroll("owner", wav(3))
    path = voice._profile_path("owner")
    original = path.read_bytes()
    voice._encoder = SimpleNamespace(embed=lambda audio: np.array([0., 1.], dtype=np.float32))
    with pytest.raises(HTTPException) as exc:
        voice.transcribe_verified("owner", wav(1))
    assert exc.value.status_code == 403
    assert exc.value.detail["code"] == "speaker_mismatch"
    assert "original=0.000" in caplog.text and "adapted=0.000" in caplog.text
    assert "speech_seconds=" in caplog.text
    assert voice._transcriber.calls == []
    assert path.read_bytes() == original


def test_profile_legacy_format_and_immutable_anchor(tmp_path):
    voice = service()
    voice.root = tmp_path
    path = voice._profile_path("stable-owner")
    np.savez(path, original=np.array([1., 0.], dtype=np.float32),
             adapted=np.array([1., 0.], dtype=np.float32), count=1,
             encoder="speakeronnx/wespeaker-resnet34")
    voice._encoder = SimpleNamespace(embed=lambda audio: np.array([0.9, 0.2], dtype=np.float32))
    voice.transcribe_verified("stable-owner", wav(1))
    with np.load(path, allow_pickle=False) as profile:
        np.testing.assert_array_equal(profile["original"], [1., 0.])
        assert profile["count"] == 2
    old_profile = path.read_bytes()
    assert voice.enroll("stable-owner", wav(3)) == 2
    assert path.read_bytes() == old_profile
    assert not voice.enrolled("other-owner")


def test_short_registration_does_not_create_profile(tmp_path):
    voice = service()
    voice.root = tmp_path
    with pytest.raises(HTTPException) as exc:
        voice.enroll("owner", wav(2.5))
    assert exc.value.status_code == 422
    assert not voice.enrolled("owner")

def test_invalid_embedding_never_reaches_whisper(tmp_path):
    voice = service()
    voice.root = tmp_path
    voice.enroll("owner", wav(3))
    path = voice._profile_path("owner")
    before = path.read_bytes()
    voice._encoder = SimpleNamespace(embed=lambda audio: np.array([np.nan, 0.], dtype=np.float32))
    with pytest.raises(HTTPException) as exc:
        voice.transcribe_verified("owner", wav(0.1))
    assert exc.value.status_code == 422
    assert exc.value.detail["code"] == "speaker_embedding_invalid"
    assert voice._transcriber.calls == []
    assert path.read_bytes() == before


def test_speaker_activity_filters_other_voice_without_adapting(tmp_path):
    voice = service()
    voice.root = tmp_path
    voice.enroll("owner", wav(3))
    path = voice._profile_path("owner")
    before = path.read_bytes()
    voice._vad = SimpleNamespace(get_speech_segments=lambda audio, **kw: [
        SimpleNamespace(start=0, end=0.5), SimpleNamespace(start=0.7, end=1.2),
        SimpleNamespace(start=1.3, end=1.8)])
    embeddings = iter([np.array([1., 0.]), np.array([0., 1.]), np.array([1., 0.])])
    voice._encoder = SimpleNamespace(embed=lambda audio: next(embeddings))
    result = voice.speaker_activity("owner", wav(2))
    assert result == {"segments": [{"start_seconds": 0.0, "end_seconds": 0.5},
                                   {"start_seconds": 1.3, "end_seconds": 1.8}],
                      "rejected_segments": 1}
    assert path.read_bytes() == before
    assert voice._transcriber.calls == []
    with pytest.raises(HTTPException) as missing:
        voice.speaker_activity("other-owner", wav(2))
    assert missing.value.status_code == 409


def test_speaker_activity_splits_continuous_speech(tmp_path):
    voice = service()
    voice.root = tmp_path
    voice.enroll("owner", wav(3))
    lengths = []
    def embed(audio):
        lengths.append(len(audio))
        return np.array([1., 0.]) if len(lengths) == 1 else np.array([0., 1.])
    voice._encoder = SimpleNamespace(embed=embed)
    result = voice.speaker_activity("owner", wav(2))
    assert lengths == [16000, 16000]
    assert result == {"segments": [{"start_seconds": 0., "end_seconds": 1.}], "rejected_segments": 1}


def test_speaker_activity_requires_owner_and_uses_account_profile(monkeypatch, tmp_path):
    from mai.app import server
    from mai.app.access import AccessPrincipal, AccessRole
    from starlette.datastructures import UploadFile
    voice = service()
    voice.root = tmp_path
    voice.enroll("db-a", wav(3))
    monkeypatch.setattr(server, "_voice_service", voice)
    monkeypatch.setattr(server, "_auth_sessions", {
        "a": AccessPrincipal("a", "db-a", AccessRole.OWNER),
        "b": AccessPrincipal("b", "db-b", AccessRole.OWNER),
        "trial": AccessPrincipal("trial", "db-a", AccessRole.TRIAL),
    })
    def call(token):
        return asyncio.run(server.voice_speaker_activity(
            file=UploadFile(filename="audio.wav", file=io.BytesIO(wav(1))),
            authorization=token))
    assert call("Bearer a")["segments"] == [{"start_seconds": 0.0, "end_seconds": 1.0}]
    for token, status in [(None, 401), ("Bearer trial", 403), ("Bearer b", 409)]:
        with pytest.raises(HTTPException) as exc:
            call(token)
        assert exc.value.status_code == status


def test_multiple_profiles_accept_distinct_voices_and_adapt_only_best_match(tmp_path):
    voice = service()
    voice.root = tmp_path
    voice.match_threshold = 0.5
    voice._encoder = SimpleNamespace(embed=lambda audio: np.array([1., 0., 0.]))
    assert voice.enroll("owner", wav(3)) == 1
    original_path = voice._profile_path("owner")
    first_before = original_path.read_bytes()
    voice._encoder = SimpleNamespace(embed=lambda audio: np.array([0., 1., 0.]))
    assert voice.enroll("owner", wav(3)) == 2
    second_path = next(path for path in voice._profile_paths("owner") if path != original_path)
    second_before = second_path.read_bytes()
    assert voice.speaker_activity("owner", wav(1))["segments"] == [{"start_seconds": 0.0, "end_seconds": 1.0}]
    assert second_path.read_bytes() == second_before
    assert voice.transcribe_verified("owner", wav(1)) == "응"
    assert original_path.read_bytes() == first_before
    with np.load(second_path, allow_pickle=False) as stored:
        assert stored["count"] == 2
        np.testing.assert_array_equal(stored["original"], [0., 1., 0.])
    voice._encoder = SimpleNamespace(embed=lambda audio: np.array([1., 0., 0.]))
    assert voice.transcribe_verified("owner", wav(1)) == "응"
    voice._encoder = SimpleNamespace(embed=lambda audio: np.array([0., 0., 1.]))
    assert voice.speaker_activity("owner", wav(1))["segments"] == []
    with pytest.raises(HTTPException) as mismatch:
        voice.transcribe_verified("owner", wav(1))
    assert mismatch.value.status_code == 403
    voice._encoder = SimpleNamespace(embed=lambda audio: np.array([0., 1., 0.]))
    with pytest.raises(HTTPException) as missing:
        voice.transcribe_verified("other", wav(1))
    assert missing.value.status_code == 409
    assert voice.profile_count("other") == 0


def test_voice_profile_limit_preserves_all_existing_samples(tmp_path):
    voice = service()
    voice.root = tmp_path
    for count in range(1, voice.max_profiles + 1):
        assert voice.enroll("owner", wav(3)) == count
    before = {path: path.read_bytes() for path in voice._profile_paths("owner")}
    with pytest.raises(HTTPException) as exc:
        voice.enroll("owner", wav(3))
    assert exc.value.detail["code"] == "profile_limit_reached"
    assert {path: path.read_bytes() for path in voice._profile_paths("owner")} == before
    assert voice.enroll("other", wav(3)) == 1


def test_profile_addition_endpoint_is_scoped_to_current_owner(monkeypatch, tmp_path):
    from mai.app import server
    from mai.app.access import AccessPrincipal, AccessRole
    from starlette.datastructures import UploadFile
    voice = service()
    voice.root = tmp_path
    monkeypatch.setattr(server, "_voice_service", voice)
    monkeypatch.setattr(server, "_auth_sessions", {
        "a": AccessPrincipal("a", "db-a", AccessRole.OWNER),
        "b": AccessPrincipal("b", "db-b", AccessRole.OWNER),
        "trial": AccessPrincipal("trial", "db-a", AccessRole.TRIAL),
    })
    def enroll(token):
        return asyncio.run(server.voice_enroll(file=UploadFile(filename="voice.wav",
            file=io.BytesIO(wav(3))), authorization=token))
    assert enroll("Bearer a")["count"] == 1
    assert enroll("Bearer a")["count"] == 2
    assert enroll("Bearer b")["count"] == 1
    with pytest.raises(HTTPException) as exc:
        enroll("Bearer trial")
    assert exc.value.status_code == 403
    assert voice.profile_count("db-a") == 2
    assert voice.profile_count("db-b") == 1
