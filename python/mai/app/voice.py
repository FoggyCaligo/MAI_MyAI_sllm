"""Local VAD, speaker verification and Whisper STT. HTTP Owner authentication remains mandatory."""
from __future__ import annotations

import io
import logging
import os
from pathlib import Path
from threading import Lock
import wave

from fastapi import HTTPException

_LOG = logging.getLogger("uvicorn.error")
MAX_RECORDING_SECONDS = 120
MAX_RECORDING_BYTES = 20 * 1024 * 1024


class VoiceService:
    _PROFILE_ENCODER = "speakeronnx/wespeaker-resnet34"
    enrollment_min_speech_seconds = 3.0

    def __init__(self) -> None:
        self.silence_seconds = float(os.environ.get("VOICE_SILENCE_SECONDS", "5"))
        if not 1 <= self.silence_seconds <= 120:
            raise ValueError("VOICE_SILENCE_SECONDS must be between 1 and 120")
        self.match_threshold = float(os.environ.get("VOICE_MATCH_THRESHOLD", "0.75"))
        if not 0 < self.match_threshold < 1:
            raise ValueError("VOICE_MATCH_THRESHOLD must be between 0 and 1")
        self.root = Path(os.environ.get("VOICE_PROFILE_DIR", str(Path(__file__).resolve().parents[2] / "MAI_MEMORY" / "voice_profiles"))).expanduser().resolve()
        self._encoder = None
        self._vad = None
        self._transcriber = None
        self._vad_lock = Lock()
        self._transcription_lock = Lock()

    def _speech_segments(self, audio):
        with self._vad_lock:
            if self._vad is None:
                from vadonnx import load_vad

                self._vad = load_vad("silero")
            return self._vad.get_speech_segments(audio, sample_rate=16000, min_speech_duration=0.0)

    def _waveform(self, payload: bytes, *, minimum_seconds: float = 0.0):
        import numpy as np
        from scipy.signal import resample_poly
        from math import gcd

        if len(payload) > MAX_RECORDING_BYTES:
            raise HTTPException(413, "voice recording exceeds 20 MB")
        try:
            with wave.open(io.BytesIO(payload), "rb") as file:
                channels, width, rate, count = (
                    file.getnchannels(), file.getsampwidth(), file.getframerate(), file.getnframes()
                )
                if channels != 1 or width != 2 or rate < 8000 or rate > 96000:
                    raise ValueError("expected mono 16-bit PCM WAV, sample rate 8–96 kHz")
                if count / rate > MAX_RECORDING_SECONDS:
                    raise ValueError(f"voice recording must not exceed {MAX_RECORDING_SECONDS} seconds")
                pcm = np.frombuffer(file.readframes(count), dtype="<i2").astype("float32") / 32768.0
        except (EOFError, wave.Error, ValueError) as exc:
            raise HTTPException(422, f"invalid WAV recording: {exc}") from exc
        if not pcm.size:
            raise HTTPException(422, {"code": "insufficient_speech", "message": "recording contains no audio samples"})
        if count / rate < minimum_seconds:
            raise HTTPException(422, {"code": "insufficient_speech", "message": f"at least {minimum_seconds:g} seconds of recording is required"})
        divisor = gcd(rate, 16000)
        processed = resample_poly(pcm, 16000 // divisor, rate // divisor).astype("float32")
        timestamps = self._speech_segments(processed)
        if not timestamps:
            raise HTTPException(422, {"code": "insufficient_speech", "message": "not enough speech detected in recording"})
        speech = np.concatenate([processed[int(segment.start * 16000):int(segment.end * 16000)] for segment in timestamps])
        if not speech.size or len(speech) < 16000 * minimum_seconds:
            raise HTTPException(422, {"code": "insufficient_speech", "message": "not enough speech detected in recording"})
        return speech

    def speech_bounds(self, payload: bytes) -> tuple[float | None, float | None]:
        """Find the first and last speech boundaries in a short recording."""
        import numpy as np
        from scipy.signal import resample_poly
        from math import gcd

        if len(payload) > 2 * 1024 * 1024:
            raise HTTPException(413, "voice activity window exceeds 2 MB")
        try:
            with wave.open(io.BytesIO(payload), "rb") as file:
                channels, width, rate, count = (
                    file.getnchannels(), file.getsampwidth(), file.getframerate(), file.getnframes()
                )
                if channels != 1 or width != 2 or not 8000 <= rate <= 96000:
                    raise ValueError("expected mono 16-bit PCM WAV, sample rate 8–96 kHz")
                if count / rate > 10:
                    raise ValueError("voice activity window exceeds 10 seconds")
                pcm = np.frombuffer(file.readframes(count), dtype="<i2").astype("float32") / 32768.0
        except (EOFError, wave.Error, ValueError) as exc:
            raise HTTPException(422, f"invalid WAV recording: {exc}") from exc

        divisor = gcd(rate, 16000)
        audio = resample_poly(pcm, 16000 // divisor, rate // divisor).astype("float32")
        segments = self._speech_segments(audio)
        if not segments:
            return None, None
        return float(min(segment.start for segment in segments)), float(max(segment.end for segment in segments))

    def _profile_path(self, db_id: str) -> Path:
        import hashlib
        return self.root / (hashlib.sha256(db_id.encode("utf-8")).hexdigest() + ".npz")

    def enrolled(self, db_id: str) -> bool:
        return self._profile_path(db_id).is_file()

    @staticmethod
    def _unit(vector):
        import numpy as np
        vector = np.asarray(vector, dtype=np.float32)
        norm = float(np.linalg.norm(vector))
        if vector.ndim != 1 or not np.isfinite(norm) or norm <= 0:
            raise ValueError("invalid speaker embedding")
        return vector / norm

    def _embedding(self, speech):
        if self._encoder is None:
            from speakeronnx import SpeakerEmbedder
            self._encoder = SpeakerEmbedder(model="wespeaker-resnet34", providers=["CPUExecutionProvider"])
        embedding = self._encoder.embed(speech)
        try:
            return self._unit(embedding)
        except ValueError as exc:
            # In particular, very short audio can produce a non-finite vector.
            # Keep this distinct from a mismatch or a corrupt stored profile.
            raise HTTPException(422, {
                "code": "speaker_embedding_invalid",
                "message": "speaker model did not return a valid embedding; speak a little longer",
            }) from exc

    @staticmethod
    def _save_profile(path: Path, original, adapted, count: int) -> None:
        import numpy as np
        temporary = path.with_suffix(".tmp")
        try:
            with temporary.open("wb") as out:
                np.savez(out, original=original, adapted=adapted, count=count, encoder=VoiceService._PROFILE_ENCODER)
            temporary.replace(path)
        finally:
            temporary.unlink(missing_ok=True)

    def enroll(self, db_id: str, recording: bytes) -> None:
        with self._transcription_lock:
            path = self._profile_path(db_id)
            if path.exists():
                raise HTTPException(409, {"code": "profile_already_exists", "message": "voice profile already exists; replacement is not enabled"})
            speech = self._waveform(recording, minimum_seconds=self.enrollment_min_speech_seconds)
            embedding = self._embedding(speech)
            self.root.mkdir(parents=True, exist_ok=True)
            self._save_profile(path, embedding, embedding, 1)

    def _transcribe_speech(self, speech) -> str:
        if self._transcriber is None:
            from faster_whisper import WhisperModel
            self._transcriber = WhisperModel(
                os.environ.get("VOICE_WHISPER_MODEL", "small"),
                device="cpu",
                compute_type="int8",
            )
        # Silero VAD has already selected speech; do not filter it again.
        segments, _ = self._transcriber.transcribe(speech, vad_filter=False)
        text = " ".join(segment.text.strip() for segment in segments).strip()
        if not text:
            _LOG.info("MAI voice transcription empty after VAD speech_seconds=%.3f", len(speech) / 16000)
            raise HTTPException(422, {
                "code": "insufficient_speech",
                "message": "no speech recognized",
            })
        return text


    def transcribe_verified(self, db_id: str, recording: bytes) -> str:
        """Verify the enrolled speaker before passing speech to Whisper."""
        import numpy as np
        with self._transcription_lock:
            path = self._profile_path(db_id)
            if not path.is_file():
                raise HTTPException(409, {"code": "profile_required", "message": "enroll a voice profile before using local voice input"})
            speech = self._waveform(recording)
            with np.load(path, allow_pickle=False) as profile:
                if "encoder" not in profile or str(profile["encoder"].item()) != self._PROFILE_ENCODER:
                    raise HTTPException(409, {"code": "profile_incompatible", "message": "voice profile belongs to a different speaker model"})
                original = self._unit(profile["original"])
                adapted = self._unit(profile["adapted"])
                count = int(profile["count"])
            actual = self._embedding(speech)
            if not (actual.shape == original.shape == adapted.shape) or not 1 <= count <= 20:
                raise ValueError("invalid stored speaker profile")
            original_similarity = float(np.dot(original, actual))
            adapted_similarity = float(np.dot(adapted, actual))
            if (
                not np.isfinite(original_similarity)
                or not np.isfinite(adapted_similarity)
                or original_similarity < self.match_threshold - 0.03
                or adapted_similarity < self.match_threshold
            ):
                raise HTTPException(403, {"code": "speaker_mismatch", "message": "speaker verification failed"})

            text = self._transcribe_speech(speech)
            # Preserve the immutable original enrollment and the legacy adaptation contract.
            sample_weight = 1.0 / min(count + 1, 20)
            adjusted = self._unit((1 - sample_weight) * adapted + sample_weight * actual)
            combined = self._unit(0.5 * original + 0.5 * adjusted)
            self._save_profile(path, original, combined, min(count + 1, 20))
            return text
