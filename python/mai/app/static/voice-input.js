(() => {
  const mic = document.getElementById('mic-btn');
  const enroll = document.getElementById('voice-enroll-btn');
  const speaker = document.getElementById('tts-toggle-btn');
  const voiceSelect = document.getElementById('tts-voice-select');
  const voiceStorageKey = 'mai.tts.voiceURI';
  let selectedVoiceURI = '';
  try { selectedVoiceURI = localStorage.getItem(voiceStorageKey) || ''; } catch (_) { /* Storage may be disabled. */ }

  function refreshVoices() {
    if (!voiceSelect) return;
    const synth = window.speechSynthesis;
    if (!synth || typeof synth.getVoices !== 'function') {
      voiceSelect.disabled = true;
      return;
    }
    const allVoices = synth.getVoices();
    const koreanVoices = allVoices.filter(voice => /^ko(?:-|$)/i.test(voice.lang));
    const voices = koreanVoices.length ? koreanVoices : allVoices;
    voiceSelect.replaceChildren(new Option('Default', ''));
    for (const voice of voices) {
      voiceSelect.add(new Option(voice.name + ' (' + voice.lang + ')', voice.voiceURI));
    }
    // Keep the saved preference even if the browser loads voices asynchronously.
    voiceSelect.value = voices.some(voice => voice.voiceURI === selectedVoiceURI) ? selectedVoiceURI : '';
    voiceSelect.disabled = voices.length === 0;
    voiceSelect.title = voices.length ? 'Voice' : 'No available voice';
  }

  if (voiceSelect) {
    voiceSelect.addEventListener('change', () => {
      selectedVoiceURI = voiceSelect.value;
      try {
        if (selectedVoiceURI) localStorage.setItem(voiceStorageKey, selectedVoiceURI);
        else localStorage.removeItem(voiceStorageKey);
      } catch (_) { /* Selection still applies for this page. */ }
    });
    refreshVoices();
    if ('speechSynthesis' in window) {
      window.speechSynthesis.addEventListener?.('voiceschanged', refreshVoices);
    }
  }
  const status = document.getElementById('upload-status');
  const input = document.getElementById('msg-input');
  const wavHeaderBytes = 44;
  const pcmSampleBytes = Int16Array.BYTES_PER_ELEMENT;
  let active = null;
  let finishingCapture = null;
  let voiceMode = false;
  let ttsEnabled = false;
  let currentUtterance = null;
  let ttsError = '';
  let starting = false;
  let modeRevision = 0;
  let webRecognition = null;
  let enrollmentFull = false;
  let voiceProfileEnrolled = false;
  let monitorWanted = false;
  let waitingForWebAnswer = false;
  let pageSuspended = Boolean(document.hidden);
  let enrollmentRequested = false;
  let backlogRetried = false;

  function showEnrollment(profile) {
    if (typeof profile?.enrolled !== 'boolean') throw new Error('Invalid local voice profile configuration.');
    voiceProfileEnrolled = profile.enrolled;
    // Older running server versions only support one registration.
    if (profile.count === undefined && profile.max_profiles === undefined) {
      enroll.hidden = profile.enrolled;
      enrollmentFull = profile.enrolled;
    } else {
      const count = profile.count, maximum = profile.max_profiles;
      if (!Number.isSafeInteger(count) || !Number.isSafeInteger(maximum) ||
          count < 0 || maximum < 1 || count > maximum || profile.enrolled !== (count > 0)) {
        throw new Error('Invalid voice profile count.');
      }
      enroll.hidden = false;
      enrollmentFull = count >= maximum;
      enroll.textContent = count === 0 ? 'Enroll voice' : `Add voice (${count}/${maximum})`;
      enroll.title = enrollmentFull ? 'Voice profile limit reached' : 'Add another sample of your own voice';
      enroll.setAttribute('aria-label', enroll.title);
    }
    enroll.disabled = enrollmentFull || voiceMode;
  }


  function stopTts() {
    currentUtterance = null;
    if ('speechSynthesis' in window) window.speechSynthesis.cancel();
  }

  function setVoiceMode(enabled) {
    voiceMode = enabled;
    enroll.disabled = enabled || enrollmentFull;
    mic.classList.toggle('active', enabled);
    mic.setAttribute('aria-pressed', String(enabled));
    mic.title = enabled ? 'Stop listening' : 'Start listening';
    mic.setAttribute('aria-label', mic.title);
    if (!enabled) {
      monitorWanted = false;
      waitingForWebAnswer = false;
      enrollmentRequested = false;
      invalidateRecording();
    }
  }

  function invalidateRecording() {
    modeRevision += 1;
    finishingCapture?.controller.abort();
    finishingCapture = null;
    if (webRecognition) {
      const recognition = webRecognition;
      webRecognition = null;
      recognition.onresult = null;
      recognition.onend = null;
      recognition.onerror = null;
      recognition.abort();
    }
  }

  function suspendVoicePage() {
    if (pageSuspended) return;
    pageSuspended = true;
    if (!voiceMode) return;
    if (enrollmentRequested) {
      setVoiceMode(false);
      if (active) void finish(true);
      setStatus('Voice enrollment paused. Register again in the foreground.', true);
      return;
    }
    // Browser audio and network callbacks may be throttled or frozen in the
    // background. Keep the user's mic preference, not stale PCM or callbacks.
    invalidateRecording();
    if (active) void finish(true);
    setStatus('Voice mode paused in background · resumes when visible');
  }

  function resumeListening() {
    if (!voiceMode || pageSuspended || document.hidden || starting ||
        active || finishingCapture || webRecognition) return;
    if (waitingForWebAnswer && !monitorWanted) return;
    void start(false, '', monitorWanted);
  }

  function resumeVoicePage() {
    if (document.hidden || !pageSuspended) return;
    pageSuspended = false;
    backlogRetried = false;
    resumeListening();
  }

  document.addEventListener('visibilitychange', () => {
    if (document.hidden) suspendVoicePage();
    else resumeVoicePage();
  });
  document.addEventListener('freeze', suspendVoicePage);
  document.addEventListener('resume', resumeVoicePage);
  window.addEventListener?.('pagehide', suspendVoicePage);
  window.addEventListener?.('pageshow', resumeVoicePage);
  window.addEventListener?.('focus', resumeVoicePage);

  function spokenText(markdown) {
    if (typeof renderMarkdown !== 'function') {
      throw new Error('TTS requires the chat Markdown renderer');
    }
    const container = document.createElement('div');
    container.innerHTML = renderMarkdown(markdown);
    // Read the displayed prose, not Markdown markup or blocks of source code.
    container.querySelectorAll('pre, code, script, style').forEach(node => node.remove());
    container.querySelectorAll('p, h1, h2, h3, h4, li, tr').forEach(node => node.appendChild(document.createTextNode('\n')));
    return container.textContent
      .replace(/[\p{S}]/gu, ' ')
      .replace(/[ \t]+/g, ' ')
      .replace(/\n[\s\n]*/g, '. ')
      .trim();
  }


  function submitRecognizedText(recognized, verified = false) {
    if (!recognized.trim()) throw new Error('Empty speech recognition result.');
    const form = document.getElementById('chat-form');
    const send = document.getElementById('send-btn');
    if (!voiceMode || pageSuspended || document.hidden || input.innerText.trim() || (!verified && send.classList.contains('stop-mode'))) {
      setStatus('Auto-send skipped: voice mode off, draft in progress, or chat busy.', true);
      return false;
    }
    // Speech recognition only fills the normal text composer. It never
    // creates a chat job or loading bubble itself: the same form submit
    // handler used by the Send button owns the entire chat lifecycle.
    input.innerText = recognized.trim();
    input.dispatchEvent(new Event('input'));
    if (send.disabled) throw new Error('Send is disabled; cannot auto-submit.');
    form.requestSubmit(send);
    setStatus('Sending recognized message…');
    return true;
  }

  function startWebSpeech(config, revision) {
    const Recognition = window.SpeechRecognition || window.webkitSpeechRecognition;
    if (!Recognition) throw new Error('Web Speech is unavailable in this browser.');
    const recognition = new Recognition();
    recognition.lang = 'ko-KR';
    recognition.continuous = true;
    recognition.interimResults = true;
    let finalText = '';
    let silenceTimer = null;
    let recognitionError = null;
    const isCurrent = () => voiceMode && !pageSuspended && !document.hidden && revision === modeRevision && webRecognition === recognition;
    const clearSilence = () => {
      if (silenceTimer !== null) clearTimeout(silenceTimer);
      silenceTimer = null;
    };
    recognition.onresult = event => {
      if (!isCurrent()) return;
      let interim = '';
      for (let i = event.resultIndex; i < event.results.length; i += 1) {
        const result = event.results[i];
        const text = result[0]?.transcript || '';
        if (result.isFinal) finalText += text + ' ';
        else interim += text;
      }
      setStatus(interim ? 'Recognizing: ' + interim : 'Listening · waiting for pause…');
      clearSilence();
      if (finalText.trim()) {
        silenceTimer = setTimeout(() => {
          if (isCurrent()) recognition.stop();
        }, config.silence_seconds * 1000);
      }
    };
    recognition.onerror = event => {
      if (document.hidden) { suspendVoicePage(); return; }
      if (!isCurrent()) return;
      recognitionError = event.error;
      if (event.error !== 'no-speech') {
        clearSilence();
        setStatus('Browser speech error: ' + event.error, true);
        setVoiceMode(false);
      }
    };
    recognition.onend = () => {
      clearSilence();
      if (webRecognition === recognition) webRecognition = null;
      if (document.hidden) { suspendVoicePage(); return; }
      if (!voiceMode || pageSuspended || revision !== modeRevision) return;
      if (recognitionError && recognitionError !== 'no-speech') return;
      if (!finalText.trim()) {
        void start();
        return;
      }
      try {
        if (submitRecognizedText(finalText)) {
          waitingForWebAnswer = true;
          if (config.local_voice_profile.enrolled) {
            monitorWanted = true;
            void start(false, '', true);
          }
        }
      } catch (error) {
        setStatus('Browser speech failed: ' + error.message, true);
        setVoiceMode(false);
      }
    };
    webRecognition = recognition;
    try {
      recognition.start();
    } catch (error) {
      webRecognition = null;
      throw error;
    }
    setStatus('Listening · sends after the configured pause');
  }

  function suspendWebSpeechForPlayback() {
    if (!webRecognition) return false;
    const recognition = webRecognition;
    webRecognition = null;
    // A browser recognizer cannot reliably distinguish speaker playback from a person.
    // Aborting it also discards partial TTS echoes instead of submitting them as chat.
    recognition.onresult = null;
    recognition.onend = null;
    recognition.onerror = null;
    recognition.abort();
    return true;
  }

  function resumeAfterAnswer() {
    if (!voiceMode || currentUtterance) return;
    monitorWanted = false;
    waitingForWebAnswer = false;
    if (active?.interruptOnly && active.lastSpeechEnd === null) {
      // Return to the configured Web Speech provider when the answer ends,
      // but do not discard a verified utterance already being recorded.
      const revision = modeRevision;
      void finish(true).then(() => {
        if (voiceMode && revision === modeRevision) void start();
      });
      return;
    }
    if (active || finishingCapture || webRecognition || starting) return;
    void start();
  }

  function finishTts(error = '') {
    currentUtterance = null;
    ttsError = error;
    if (error) setStatus(active ? 'Listening…' : '');
    resumeAfterAnswer();
  }

  function setTtsEnabled(enabled) {
    ttsEnabled = enabled;
    speaker.classList.toggle('muted', !enabled);
    speaker.setAttribute('aria-pressed', String(enabled));
    speaker.title = enabled ? 'Mute voice output' : 'Enable voice output';
    speaker.setAttribute('aria-label', speaker.title);
    if (!enabled && currentUtterance) {
      stopTts();
      resumeAfterAnswer();
    }
  }

  speaker.addEventListener('click', () => {
    setTtsEnabled(!ttsEnabled);
  });

  document.addEventListener('mai:answer-complete', event => {
    if (!ttsEnabled || !event.detail?.text) { resumeAfterAnswer(); return; }
    // A verified local utterance takes precedence over a late previous answer.
    if (voiceMode && ((active && !active.enrolling && active.lastSpeechEnd !== null) ||
        (finishingCapture && !finishingCapture.enrolling))) {
      monitorWanted = false;
      waitingForWebAnswer = false;
      return;
    }
    try {
      const synth = window.speechSynthesis;
      if (typeof synth?.speak !== 'function') {
        finishTts('Speech synthesis unavailable in this browser.');
        return;
      }
      const message = spokenText(event.detail.text);
      if (!message) { resumeAfterAnswer(); return; }
      stopTts();
      const utterance = new SpeechSynthesisUtterance(message);
      currentUtterance = utterance;
      const interruptedWebSpeech = suspendWebSpeechForPlayback();
      // During playback, interruptions must use the enrolled-speaker monitor,
      // never an unverified browser transcription of MAI's own speech.
      if (interruptedWebSpeech && voiceMode && voiceProfileEnrolled && !active && !finishingCapture) {
        monitorWanted = true;
        void start(false, '', true);
      }
      utterance.lang = 'ko-KR';
      utterance.rate = 1;
      if (selectedVoiceURI) {
        const selectedVoice = synth.getVoices().find(voice => voice.voiceURI === selectedVoiceURI);
        if (selectedVoice) {
          utterance.voice = selectedVoice;
          utterance.lang = selectedVoice.lang;
        }
      }
      utterance.onend = () => {
        if (currentUtterance === utterance) finishTts();
      };
      utterance.onerror = eventError => {
        if (currentUtterance === utterance) {
          finishTts(eventError.error === 'canceled' ? '' : eventError.error);
        }
      };
      synth.speak(utterance);
    } catch (error) {
      finishTts(error.message);
    }
  });

  function setStatus(message, failed = false) {
    status.textContent = [message, ttsError && 'TTS error: ' + ttsError].filter(Boolean).join(' · ');
    status.classList.toggle('failed', failed || Boolean(ttsError));
  }

  async function request(path, options = {}) {
    const response = await fetch(path, {...options, headers: authHeaders(options.headers || {})});
    const contentType = response.headers.get('content-type') || '';
    if (!contentType.toLowerCase().includes('application/json')) {
      throw new Error(`Voice API returned HTTP ${response.status} with non-JSON content (${contentType || 'no content type'}). Check the MAI server terminal traceback.`);
    }
    const payload = await response.json();
    if (!response.ok) {
      const error = new Error(`Voice API HTTP ${response.status}: ${JSON.stringify(payload)}`);
      error.status = response.status;
      // Older MAI servers returned a plain string for empty Whisper
      // output. Treat that exact legacy response as recoverable too.
      error.code = payload?.detail?.code ??
        (response.status === 422 && payload?.detail === 'no speech recognized'
          ? 'insufficient_speech' : null);
      throw error;
    }
    return payload;
  }

  function toWave(samples, sampleRate) {
    const output = new ArrayBuffer(wavHeaderBytes + samples.length * pcmSampleBytes);
    const view = new DataView(output);
    const word = (offset, value) => {
      for (let i = 0; i < value.length; i += 1) view.setUint8(offset + i, value.charCodeAt(i));
    };
    word(0, 'RIFF');
    view.setUint32(4, output.byteLength - 8, true);
    word(8, 'WAVE');
    word(12, 'fmt ');
    view.setUint32(16, 16, true);
    view.setUint16(20, 1, true);
    view.setUint16(22, 1, true);
    view.setUint32(24, sampleRate, true);
    view.setUint32(28, sampleRate * 2, true);
    view.setUint16(32, 2, true);
    view.setUint16(34, 16, true);
    word(36, 'data');
    view.setUint32(40, samples.length * pcmSampleBytes, true);
    samples.forEach((sample, index) => {
      const clamped = Math.max(-1, Math.min(1, sample));
      view.setInt16(wavHeaderBytes + index * pcmSampleBytes, clamped < 0 ? clamped * 32768 : clamped * 32767, true);
    });
    return new Blob([output], {type: 'audio/wav'});
  }

  function readSamples(capture, start, end) {
    const samples = new Float32Array(end - start);
    let offset = capture.bufferStart;
    for (const chunk of capture.chunks) {
      const chunkEnd = offset + chunk.length;
      if (chunkEnd > start) {
        const from = Math.max(start, offset);
        const to = Math.min(end, chunkEnd);
        samples.set(chunk.subarray(from - offset, to - offset), from - start);
      }
      if (chunkEnd >= end) break;
      offset = chunkEnd;
    }
    return samples;
  }

  function discardSamplesBefore(capture, sample) {
    let count = 0;
    while (count < capture.chunks.length && capture.bufferStart + capture.chunks[count].length <= sample) {
      capture.bufferStart += capture.chunks[count].length;
      count += 1;
    }
    if (count) capture.chunks.splice(0, count);
    if (sample > capture.bufferStart) {
      capture.chunks[0] = capture.chunks[0].subarray(sample - capture.bufferStart);
      capture.bufferStart = sample;
    }
  }

  function queueTranscription(capture, samples) {
    const {signal} = capture.controller;
    capture.transcription = capture.transcription.then(async () => {
      if (signal.aborted || capture.transcriptionError) return;
      try {
        const body = new FormData();
        body.append('file', toWave(samples, capture.sampleRate), 'voice.wav');
        const result = await request('/voice/transcribe', {method: 'POST', body, signal});
        if (signal.aborted) return;
        if (typeof result.text !== 'string' || !result.text.trim()) {
          throw new Error('Invalid speech transcription response.');
        }
        capture.transcripts.push(result.text.trim());
      } catch (error) {
        if (signal.aborted) return;
        capture.transcriptionError = error;
        if (active === capture) void finish();
      }
    });
  }

  function takeVerifiedSamples(capture, count) {
    const samples = new Float32Array(count);
    let offset = 0;
    while (offset < count) {
      const part = capture.verifiedParts[0];
      const size = Math.min(part.length, count - offset);
      samples.set(part.subarray(0, size), offset);
      if (size === part.length) capture.verifiedParts.shift();
      else capture.verifiedParts[0] = part.subarray(size);
      offset += size;
    }
    capture.verifiedCount -= count;
    return samples;
  }

  async function checkSpeakerActivity(capture) {
    if (capture.checking || active !== capture) return;
    capture.checking = true;
    try {
      const {sampleRate, speakerContextSamples} = capture;
      // One-second cores with a half-second on each side for the VAD and
      // speaker model. Only the core is committed; overlap is never duplicated.
      while (active === capture &&
          capture.sampleCount >= capture.checkedThrough + sampleRate + speakerContextSamples) {
        const coreStart = capture.checkedThrough;
        const coreEnd = coreStart + sampleRate;
        const windowStart = Math.max(capture.bufferStart, coreStart - speakerContextSamples);
        const windowEnd = coreEnd + speakerContextSamples;
        const body = new FormData();
        body.append('file', toWave(readSamples(capture, windowStart, windowEnd), sampleRate), 'activity.wav');
        const result = await request('/voice/speaker-activity', {method: 'POST', body, signal: capture.controller.signal});
        if (document.hidden) { suspendVoicePage(); return; }
        if (active !== capture) return;
        if (!Array.isArray(result.segments) || !Number.isSafeInteger(result.rejected_segments) || result.rejected_segments < 0) {
          throw new Error('Invalid speaker activity response.');
        }
        let previous = windowStart;
        let matchedCore = false;
        // Validate the whole response before collecting any PCM.
        const accepted = [];
        for (const item of result.segments) {
          const first = item.start_seconds, last = item.end_seconds;
          if (!Number.isFinite(first) || !Number.isFinite(last) || first < 0 || first >= last ||
              last * sampleRate > windowEnd - windowStart + 1) {
            throw new Error('Invalid speaker activity interval.');
          }
          const start = windowStart + Math.round(first * sampleRate);
          const end = Math.min(windowEnd, windowStart + Math.round(last * sampleRate));
          if (start < previous) throw new Error('Overlapping speaker activity intervals.');
          previous = end;
          const left = Math.max(coreStart, start), right = Math.min(coreEnd, end);
          if (right > left) accepted.push([left, right]);
        }
        for (const [left, right] of accepted) {
          matchedCore = true;
          // Preserve a little natural gap between disjoint verified regions,
          // but never preserve the rejected speaker's actual samples.
          if (capture.lastSpeechEnd !== null && left > capture.lastSpeechEnd) {
            const gap = Math.min(left - capture.lastSpeechEnd, Math.round(sampleRate * 0.15));
            capture.verifiedParts.push(new Float32Array(gap));
            capture.verifiedCount += gap;
          }
          capture.verifiedParts.push(readSamples(capture, left, right));
          capture.verifiedCount += right - left;
          capture.lastSpeechEnd = right;
        }
        capture.checkedThrough = coreEnd;
        discardSamplesBefore(capture, Math.max(capture.bufferStart, coreEnd - speakerContextSamples));
        if (matchedCore) {
          // Never interrupt on raw microphone activity or a rejected speaker.
          // Leave the verified PCM intact for the next normal chat submission.
          if (currentUtterance) stopTts();
          setStatus('Listening · verified voice detected');
        }
        else if (result.rejected_segments > 0) setStatus('Other or unverified voice ignored · listening…', true);
        while (capture.verifiedCount > capture.chunkSamples) {
          const count = Math.min(capture.chunkSamples, capture.verifiedCount - capture.chunkTailSamples);
          queueTranscription(capture, takeVerifiedSamples(capture, count));
        }
        if (capture.lastSpeechEnd !== null && coreEnd - capture.lastSpeechEnd >= capture.silenceSamples) {
          void finish();
          return;
        }
      }
    } catch (error) {
      if (document.hidden) { suspendVoicePage(); return; }
      if (active === capture) {
        // Fail closed: never fall back to arbitrary VAD. Do not lose the
        // rejection reason, or accumulate unbounded raw audio on failures.
        setVoiceMode(false);
        void finish(true);
        setStatus(`Speaker activity failed: ${error.message}. Press the microphone to retry.`, true);
      }
    } finally {
      capture.checking = false;
    }
  }

  async function checkSpeechEnd(capture) {
    capture.checking = true;
    try {
      const {activitySamples, sampleRate} = capture;
      const windowEnd = Math.min(capture.sampleCount, capture.checkedThrough + activitySamples);
      const windowStart = Math.max(capture.bufferStart, windowEnd - activitySamples);
      const body = new FormData();
      body.append('file', toWave(readSamples(capture, windowStart, windowEnd), sampleRate), 'activity.wav');
      const result = await request('/voice/activity', {method: 'POST', body, signal: capture.controller.signal});
      if (active !== capture) return;
      const {speech_start_seconds: first, speech_end_seconds: last} = result;
      if (first !== null || last !== null) {
        if (!Number.isFinite(first) || !Number.isFinite(last) || first < 0 || first >= last ||
            first * sampleRate >= windowEnd - windowStart) {
          throw new Error('Invalid speech activity response.');
        }
        const speechStart = windowStart + Math.floor(first * sampleRate);
        const speechEnd = Math.min(windowEnd, windowStart + Math.ceil(last * sampleRate));
        capture.chunkStart ??= speechStart;
        capture.lastSpeechEnd = Math.max(capture.lastSpeechEnd ?? 0, speechEnd);
      }

      capture.checkedThrough = windowEnd;
      if (capture.enrolling && capture.chunkStart !== null &&
          capture.lastSpeechEnd - capture.chunkStart >= capture.chunkSamples) {
        void finish();
        return;
      }
      if (capture.lastSpeechEnd !== null && windowEnd - capture.lastSpeechEnd >= capture.silenceSamples) {
        void finish();
        return;
      }
      const recentStart = Math.max(capture.bufferStart, windowEnd - activitySamples + sampleRate);
      discardSamplesBefore(capture, Math.min(capture.chunkStart ?? recentStart, recentStart));
    } catch (error) {
      if (active === capture) {
        setStatus(`Voice activity failed: ${error.message} · still listening…`, true);
      }
    } finally {
      capture.checking = false;
    }
  }

  async function finish(discard = false) {
    if (!active) return;
    const capture = active;
    const revision = modeRevision;
    active = null;
    if (discard) capture.controller.abort();
    else finishingCapture = capture;
    capture.processor.disconnect();
    capture.source.disconnect();
    capture.stream.getTracks().forEach(track => track.stop());
    let retryAfterRecoverableVoiceFailure = false;
    let retryNotice = "";
    let continueListening = false;
    try {
      await capture.context.close();
      if (discard || !voiceMode || revision !== modeRevision) return;
      if (capture.enrolling) {
        if (capture.chunkStart === null || capture.lastSpeechEnd === null) {
          throw new Error('No speech detected for voice enrollment.');
        }
        const body = new FormData();
        const end = Math.min(capture.lastSpeechEnd, capture.chunkStart + capture.chunkSamples);
        body.append('file', toWave(readSamples(capture, capture.chunkStart, end), capture.sampleRate), 'voice.wav');
        setStatus('Registering voice profile...');
        const result = await request('/voice/enroll', {method: 'POST', body, signal: capture.controller.signal});
        if (!voiceMode || revision !== modeRevision) return;
        if (result.enrolled !== true) throw new Error('Invalid voice enrollment response.');
        showEnrollment(result);
        setVoiceMode(false);
        setStatus('Voice profile registered. Press the microphone to start listening.');
        return;
      }
      setStatus('Transcribing…');
      if (!capture.transcriptionError && capture.verifiedCount > 0) {
        queueTranscription(capture, takeVerifiedSamples(capture, capture.verifiedCount));
      }
      await capture.transcription;
      if (!voiceMode || revision !== modeRevision) return;
      if (capture.transcriptionError) throw capture.transcriptionError;
      const submitted = submitRecognizedText(capture.transcripts.join(' '), true);
      if (capture.interruptOnly && submitted) {
        monitorWanted = true;
        waitingForWebAnswer = true;
      }
      continueListening = true;
    } catch (error) {
      if (capture.enrolling && voiceMode && revision === modeRevision) {
        setVoiceMode(false);
        setStatus('Voice enrollment failed: ' + error.message, true);
        return;
      }
      const mismatch = error.status === 403 && error.code === 'speaker_mismatch';
      const invalidEmbedding = error.status === 422 && error.code === 'speaker_embedding_invalid';
      retryAfterRecoverableVoiceFailure = mismatch || invalidEmbedding ||
        (!capture.transcripts.length && error.status === 422 && error.code === 'insufficient_speech');
      if (retryAfterRecoverableVoiceFailure) {
        retryNotice = mismatch ? 'Voice profile mismatch - speak again in your normal voice.'
          : invalidEmbedding ? 'Voice could not be verified - speak a little longer.'
          : 'No speech recognized - please try again.';
      }
      if (voiceMode && revision === modeRevision) {
        setStatus(retryNotice || `Speech processing failed: ${error.message}`, true);
      }
    } finally {
      if (finishingCapture === capture) finishingCapture = null;
    }
    if ((retryAfterRecoverableVoiceFailure || continueListening) && voiceMode && revision === modeRevision) {
      // Open a fresh verified capture while the submitted turn is still running
      // and keep it open during TTS. The normal form replaces an active job.
      await start(false, retryNotice, capture.interruptOnly && monitorWanted);
    }
  }

  async function start(enrolling = false, retryNotice = "", interruptOnly = false) {
    if (starting || active || finishingCapture || webRecognition || !voiceMode || pageSuspended || document.hidden ||
        (currentUtterance && !interruptOnly && !enrolling)) return;
    const revision = modeRevision;
    starting = true;
    try {
      const config = await request('/voice/config');
      if (!['local', 'web_speech'].includes(config.stt_provider)) {
        throw new Error('Invalid server STT provider.');
      }
      if (!Number.isFinite(config.silence_seconds) || config.silence_seconds < 1 || config.silence_seconds > 120) {
        throw new Error('Invalid VOICE_SILENCE_SECONDS setting.');
      }
      if (!voiceMode || revision !== modeRevision || (currentUtterance && !interruptOnly && !enrolling)) return;
      showEnrollment(config.local_voice_profile);
      let webSpeechStartupError = null;
      if (interruptOnly && (!monitorWanted || !config.local_voice_profile.enrolled)) return;
      if (!enrolling && !interruptOnly && config.stt_provider === 'web_speech') {
        if (!voiceMode || revision !== modeRevision) return;
        try {
          startWebSpeech(config, revision);
          return;
        } catch (error) {
          // Only a synchronous Web Speech startup failure selects local STT.
          // Recognition errors after start remain explicit Web Speech failures.
          webSpeechStartupError = error;
          console.warn('Web Speech startup failed; trying local STT:', error);
        }
      }
      if (!voiceMode || revision !== modeRevision) return;
      const profile = config.local_voice_profile;
      if (typeof profile?.enrolled !== 'boolean' || !Number.isFinite(profile.enrollment_min_speech_seconds) ||
          profile.enrollment_min_speech_seconds <= 0) {
        throw new Error('Invalid local voice profile configuration.');
      }
      if (!enrolling && !profile.enrolled) {
        setVoiceMode(false);
        setStatus('Local STT requires a voice profile. Press Enroll voice to register.', true);
        return;
      }
      if (enrolling && enrollmentFull) {
        setVoiceMode(false);
        setStatus('Voice profile limit reached.', true);
        return;
      }
      const {max_recording_seconds: maxSeconds, max_recording_bytes: maxBytes} = config;
      if (!Number.isFinite(maxSeconds) || maxSeconds < 1 || !Number.isSafeInteger(maxBytes) ||
          maxBytes < wavHeaderBytes + pcmSampleBytes) {
        throw new Error('Invalid voice recording limits.');
      }
      const stream = await navigator.mediaDevices.getUserMedia({audio: {channelCount: 1, echoCancellation: true, noiseSuppression: true}});
      if (!voiceMode || revision !== modeRevision || (interruptOnly && !monitorWanted)) {
        stream.getTracks().forEach(track => track.stop());
        return;
      }
      const context = new AudioContext();
      const source = context.createMediaStreamSource(stream);
      const processor = context.createScriptProcessor(4096, 1, 1);
      const sink = context.createGain();
      sink.gain.value = 0;
      source.connect(processor);
      processor.connect(sink);
      sink.connect(context.destination);
      const chunkSamples = Math.min(
        Math.floor(context.sampleRate * maxSeconds),
        Math.floor((maxBytes - wavHeaderBytes) / pcmSampleBytes),
      );
      const capture = {
        stream, context, source, processor, chunks: [], enrolling, interruptOnly,
        sampleRate: context.sampleRate,
        sampleCount: 0, bufferStart: 0, checkedThrough: 0, lastCheck: 0, checking: false,
        chunkStart: null, lastSpeechEnd: null,
        activitySamples: context.sampleRate * 8,
        speakerContextSamples: Math.round(context.sampleRate / 2),
        verifiedParts: [], verifiedCount: 0,
        silenceSamples: context.sampleRate * config.silence_seconds,
        chunkSamples, chunkTailSamples: Math.min(context.sampleRate, Math.floor(chunkSamples / 2)),
        controller: new AbortController(),
        transcripts: [], transcription: Promise.resolve(), transcriptionError: null,
      };
      active = capture;
      processor.onaudioprocess = event => {
        if (active !== capture) return;
        if (document.hidden) { suspendVoicePage(); return; }
        const pcm = event.inputBuffer.getChannelData(0);
        const chunk = new Float32Array(pcm);
        capture.chunks.push(chunk);
        capture.sampleCount += chunk.length;
        if (!capture.enrolling && capture.sampleCount - capture.checkedThrough > 30 * capture.sampleRate) {
          if (backlogRetried) {
            setVoiceMode(false);
            void finish(true);
            setStatus('Speaker activity is still too slow after recovery. Press the microphone to retry.', true);
            return;
          }
          backlogRetried = true;
          const recoveryRevision = modeRevision;
          setStatus('Speaker activity is too slow · discarding stale audio and reconnecting…', true);
          void finish(true).then(() => {
            if (voiceMode && recoveryRevision === modeRevision) resumeListening();
          });
          return;
        }
        if (capture.enrolling) {
          if (!capture.checking && capture.sampleCount - capture.lastCheck >= capture.sampleRate) {
            capture.lastCheck = capture.sampleCount;
            void checkSpeechEnd(capture);
          }
        } else if (!capture.checking &&
            capture.sampleCount >= capture.checkedThrough + capture.sampleRate + capture.speakerContextSamples) {
          void checkSpeakerActivity(capture);
        }
      };
      setStatus(enrolling ? 'Speak for at least ' + profile.enrollment_min_speech_seconds + ' seconds, then pause.' : webSpeechStartupError
        ? `Web Speech startup failed (${webSpeechStartupError.message}); Local STT listening…`
        : retryNotice ? `${retryNotice} Listening again...` : 'Listening · sends after the configured pause', Boolean(retryNotice));
    } catch (error) {
      if (document.hidden) { suspendVoicePage(); return; }
      if (!voiceMode || revision !== modeRevision || pageSuspended) return;
      if (interruptOnly) {
        // Do not resume unverified Web Speech while the answer is speaking.
        setStatus(`Verified interruption unavailable: ${error.message}`, true);
      } else {
        if (voiceMode && revision === modeRevision) setVoiceMode(false);
        setStatus(`Microphone failed: ${error.message}`, true);
      }
    } finally {
      starting = false;
      if (revision !== modeRevision) resumeListening();
      if (interruptOnly && !monitorWanted && !currentUtterance && voiceMode && revision === modeRevision && !active) void start();
    }
  }

  document.addEventListener('mai:session-ended', () => {
    setVoiceMode(false);
    if (active) void finish(true);
    enroll.hidden = true;
    enrollmentFull = false;
  });
  document.addEventListener('mai:session-ready', async () => {
    enroll.hidden = true;
    if (typeof state === 'undefined' || state.role !== 'owner' || !state.token) return;
    const token = state.token;
    try {
      const config = await request('/voice/config');
      if (state.token !== token || voiceMode) return;
      showEnrollment(config.local_voice_profile);
    } catch (error) {
      if (state.token === token) console.warn('Voice profile status unavailable:', error);
    }
  });

  enroll.addEventListener('click', () => {
    if (enrollmentFull || voiceMode || starting || active || finishingCapture || webRecognition) return;
    enrollmentRequested = true;
    setVoiceMode(true);
    void start(true);
  });

  mic.addEventListener('click', () => {
    if (voiceMode) {
      setVoiceMode(false);
      if (active) void finish(true);
      // The listening prompt belongs to the ended voice session.
      setStatus('');
      return;
    }
    backlogRetried = false;
    setVoiceMode(true);
    setTtsEnabled(true);
    void start();
  });
  if (!navigator.mediaDevices?.getUserMedia) {
    mic.disabled = true;
    setStatus('Microphone requires HTTPS or localhost.', true);
  }
})();
