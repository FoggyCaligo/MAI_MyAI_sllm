// Regression: local voice mode keeps listening across idle time and transcription boundaries.
const fs = require('node:fs');
const vm = require('node:vm');
const assert = require('node:assert/strict');
const path = require('node:path');
const source = fs.readFileSync(path.join(__dirname, '..', 'mai/app/static/voice-input.js'), 'utf8');

async function scenario({emptyFirst = false, longSpeech = false, failSecond = false, stopWhileTranscribing = false, needsEnrollment = false, mismatchFirst = false, invalidEmbeddingFirst = false, otherSpeaker = false, bargeIn = false, webBargeIn = false, webPlayback = false, tabResume = false, slowBacklog = false}) {
  const nodes = new Map();
  const listeners = {};
  const contexts = [];
  const recordingLengths = [];
  const utterances = [], recognitions = [];
  class SpeechRecognition {
    constructor() {recognitions.push(this);}
    start() {}
    stop() {}
    abort() {this.aborted = true;}
  }
  let cancelledSpeech = 0, chatBusy = false;
  const sampleRate = 8000;
  let resolveFirstChunk;
  let releaseActivity;
  let blockActivity = slowBacklog || tabResume;
  let sent = 0, transcribed = 0, microphoneStarts = 0, enrolled = !needsEnrollment, profileCount = needsEnrollment ? 0 : 1, enrollCalls = 0;
  const elt = id => {
    if (!nodes.has(id)) {
      nodes.set(id, {
        value: '', innerText: '', disabled: false, textContent: '', handlers: {}, attrs: {},
        classList: {
          active: false,
          toggle(key, on) { if (key === 'active') this.active = on; },
          contains(key) { return key === 'stop-mode' ? chatBusy : this.active; },
        },
        setAttribute(k, v) { this.attrs[k] = v; },
        dispatchEvent() {},
        addEventListener(key, cb) { this.handlers[key] = cb; },
        requestSubmit() { sent++; },
      });
    }
    return nodes.get(id);
  };
  class AudioContext {
    constructor() {
      this.sampleRate = sampleRate;
      this.currentTime = 0;
      contexts.push(this);
    }
    createMediaStreamSource() { return {connect() {}, disconnect() {}}; }
    createScriptProcessor() {
      const processor = {connect() {}, disconnect() {}};
      this.processor = processor;
      return processor;
    }
    createGain() { return {gain: {}, connect() {}}; }
    async close() {}
  }
  const sandbox = {
    document: {hidden: false, getElementById: elt, addEventListener(name, callback) {listeners[name] = callback;}, createElement() {return {set innerHTML(value) {this.textContent = value;}, querySelectorAll() {return [];}};}},
    window: bargeIn || webBargeIn || webPlayback ? {SpeechRecognition, speechSynthesis: {cancel() {cancelledSpeech++;}, speak(value) {utterances.push(value);}}} : {},
    setTimeout, clearTimeout,
    SpeechSynthesisUtterance: class {}, renderMarkdown: text => text,
    AudioContext, AbortController, Blob, FormData, Float32Array, ArrayBuffer, DataView,
    Event: class {},
    navigator: {mediaDevices: {async getUserMedia() {
      microphoneStarts++;
      return {getTracks() {return [{stop() {}}];}};
    }}},
    authHeaders: () => ({}),
    async fetch(url, options) {
      let data;
      if (url === '/voice/config') {
        data = {stt_provider: webBargeIn || webPlayback ? 'web_speech' : 'local', silence_seconds: 5, max_recording_seconds: 120, max_recording_bytes: 20 * 1024 * 1024, local_voice_profile: {enrolled, count: profileCount, max_profiles: 5, enrollment_min_speech_seconds: 3}};
      } else if (url === '/voice/activity') {
        const audio = new Int16Array(await options.body.get('file').arrayBuffer(), 44);
        assert.ok(audio.length <= 8 * sampleRate, 'VAD uses a bounded audio window');
        const first = audio.findIndex(sample => sample !== 0);
        const last = audio.findLastIndex(sample => sample !== 0);
        data = {
          speech_start_seconds: first < 0 ? null : first / sampleRate,
          speech_end_seconds: last < 0 ? null : (last + 1) / sampleRate,
        };
      } else if (url === '/voice/speaker-activity') {
        if (blockActivity) await new Promise(resolve => {releaseActivity = resolve;});
        const audio = new Int16Array(await options.body.get('file').arrayBuffer(), 44);
        assert.ok(audio.length <= 2 * sampleRate, 'Speaker activity uses a bounded context window');
        const segments = [];
        let rejected = 0;
        for (let i = 0; i < audio.length;) {
          const value = audio[i];
          let end = i + 1;
          while (end < audio.length && audio[end] === value) end++;
          if (value > 0 && value < 5000) segments.push({start_seconds: i / sampleRate, end_seconds: end / sampleRate});
          else if (value) rejected++;
          i = end;
        }
        data = {segments, rejected_segments: rejected};
      } else if (url === '/voice/enroll') {
        const audio = new Int16Array(await options.body.get('file').arrayBuffer(), 44);
        assert.ok(audio.length >= 3 * sampleRate);
        enrolled = true;
        enrollCalls++;
        profileCount++;
        data = {enrolled: true, count: profileCount, max_profiles: 5};
      } else if (url === '/voice/transcribe') {
        transcribed++;
        const audio = new Int16Array(await options.body.get('file').arrayBuffer(), 44);
        recordingLengths.push(audio.length);
        assert.ok(audio.every(sample => sample >= 0 && sample < 5000), 'Unverified speaker samples must never reach transcription');
        assert.ok(audio.length <= 120 * sampleRate, 'A transcription chunk must meet the server time limit');
        assert.ok(audio[0], 'The first chunk must start with the detected speech');
        if (invalidEmbeddingFirst && transcribed === 1) {
          return {ok: false, status: 422, headers: {get: () => 'application/json'},
            async json() {return {detail: {code: 'speaker_embedding_invalid'}};}};
        }
        if (mismatchFirst && transcribed === 1) {
          return {ok: false, status: 403, headers: {get: () => 'application/json'},
            async json() {return {detail: {code: 'speaker_mismatch'}};}};
        }
        if (emptyFirst && transcribed === 1) {
          return {
            ok: false, status: 422,
            headers: {get: () => 'application/json'},
            async json() {return {detail: {code: 'insufficient_speech', message: 'no speech recognized'}};},
          };
        }
        if (failSecond && transcribed === 2) throw new Error('second chunk failed');
        if (stopWhileTranscribing && transcribed === 1) {
          await new Promise(resolve => {resolveFirstChunk = resolve;});
          assert.equal(options.signal.aborted, true);
        }
        data = {text: longSpeech ? `구간 ${transcribed}` : '인식 성공'};
      } else throw new Error('unexpected endpoint ' + url);
      return {ok: true, status: 200,
        headers: {get: () => 'application/json'}, async json() {return data;}};
    },
  };
  vm.runInNewContext(source, sandbox);
  const flush = async () => {
    for (let i = 0; i < 18; i++) await new Promise(resolve => setImmediate(resolve));
  };
  const feed = (context, seconds, speaking = false) => {
    context.processor.onaudioprocess({inputBuffer: {
      getChannelData() {return new Float32Array(Math.round(seconds * sampleRate)).fill(speaking === "other" ? 0.4 : speaking ? 0.1 : 0);}
    }});
  };
  const feedSeconds = async (context, seconds, speaking = false) => {
    for (let i = 0; i < seconds; i++) {
      feed(context, 1, speaking);
      await flush();
    }
  };

  elt('mic-btn').handlers.click();
  await flush();
  if (needsEnrollment) {
    assert.equal(microphoneStarts, 0);
    assert.equal(elt('voice-enroll-btn').hidden, false);
    elt('voice-enroll-btn').handlers.click();
    await flush();
    assert.equal(microphoneStarts, 1);
    await feedSeconds(contexts[0], 4, true);
    await feedSeconds(contexts[0], 5);
    assert.equal(enrollCalls, 1);
    assert.equal(transcribed, 0);
    assert.equal(sent, 0);
    assert.equal(elt('voice-enroll-btn').hidden, false);
    assert.equal(elt('voice-enroll-btn').textContent, 'Add voice (1/5)');
    assert.equal(elt('mic-btn').classList.active, false);
    elt('voice-enroll-btn').handlers.click();
    await flush();
    assert.equal(microphoneStarts, 2);
    await feedSeconds(contexts[1], 4, true);
    await feedSeconds(contexts[1], 5);
    assert.equal(enrollCalls, 2);
    assert.equal(elt('voice-enroll-btn').textContent, 'Add voice (2/5)');
    assert.equal(sent, 0);
    return;
  }
  if (webPlayback) {
    assert.equal(recognitions.length, 1);
    assert.equal(microphoneStarts, 0);
    const browserRecognizer = recognitions[0];
    listeners['mai:answer-complete']({detail: {text: 'MAI 음성 출력'}});
    await flush();
    assert.equal(utterances.length, 1);
    assert.equal(browserRecognizer.aborted, true, 'Web Speech must stop before MAI reads its answer');
    assert.equal(browserRecognizer.onresult, null, 'Stale TTS transcript callbacks must be detached');
    assert.equal(sent, 0, 'MAI output must not send a new user message');
    assert.equal(microphoneStarts, 1, 'An enrolled speaker can still interrupt playback');
    utterances.at(-1).onend();
    await flush();
    assert.equal(recognitions.length, 2, 'Ordinary Web Speech resumes after playback');
    elt('mic-btn').handlers.click();
    return;
  }
  if (webBargeIn) {
    assert.equal(recognitions.length, 1);
    assert.equal(microphoneStarts, 0, 'Ordinary input uses Web Speech');
    recognitions[0].onresult({resultIndex: 0, results: [{isFinal: true, 0: {transcript: '첫 요청'}}]});
    recognitions[0].onend();
    await flush();
    assert.equal(sent, 1);
    assert.equal(microphoneStarts, 1, 'Web Speech opens an enrolled-speaker monitor after submitting');
    elt('msg-input').innerText = '';
    sandbox.document.hidden = true;
    listeners.visibilitychange();
    assert.equal(elt('mic-btn').classList.active, true);
    sandbox.document.hidden = false;
    listeners.visibilitychange();
    await flush();
    assert.equal(microphoneStarts, 2, 'Foreground restores verified monitor during agent work');
    assert.equal(recognitions.length, 1, 'Must not switch to unverified Web Speech while busy');
    const restoredMonitor = contexts.at(-1);
    listeners['mai:answer-complete']({detail: {text: '첫 답변'}});
    const before = cancelledSpeech;
    await feedSeconds(restoredMonitor, 3, 'other');
    assert.equal(cancelledSpeech, before);
    await feedSeconds(restoredMonitor, 3, true);
    assert.equal(cancelledSpeech, before + 1);
    await feedSeconds(restoredMonitor, 6);
    assert.equal(sent, 2);
    assert.equal(microphoneStarts, 3);
    assert.deepEqual(recordingLengths, [3 * sampleRate]);
    elt('msg-input').innerText = '';
    listeners['mai:answer-complete']({detail: {text: '새 답변'}});
    utterances.at(-1).onend();
    await flush();
    assert.equal(recognitions.length, 2, 'Normal Web Speech resumes when TTS finishes');
    assert.equal(microphoneStarts, 3);
    elt('mic-btn').handlers.click();
    return;
  }
  assert.equal(microphoneStarts, 1);
  if (tabResume || slowBacklog) {
    const old = contexts[0];
    feed(old, 2, true);
    await flush();
    assert.equal(typeof releaseActivity, 'function');
    const releaseOld = releaseActivity;
    if (tabResume) {
      sandbox.document.hidden = true;
      listeners.visibilitychange();
      feed(old, 35, true);
      assert.equal(elt('mic-btn').classList.active, true, 'Background must not disable mic preference');
      assert.equal(microphoneStarts, 1, 'No new background capture');
      sandbox.document.hidden = false;
      listeners.visibilitychange();
    } else {
      feed(old, 31, true);
    }
    blockActivity = false;
    releaseOld();
    await flush();
    assert.equal(microphoneStarts, 2, 'Recover to a new capture without clicking mic');
    assert.equal(elt('mic-btn').classList.active, true);
    assert.equal(sent, 0, 'Discard old speech and callbacks');
    await feedSeconds(contexts[1], 3, true);
    await feedSeconds(contexts[1], 6);
    assert.equal(sent, 1, 'New verified speech submits after recovery');
    assert.deepEqual(recordingLengths, [3 * sampleRate]);
    sandbox.document.hidden = true;
    listeners.visibilitychange();
    listeners['mai:session-ended']();
    sandbox.document.hidden = false;
    listeners.visibilitychange();
    await flush();
    assert.equal(elt('mic-btn').classList.active, false, 'Logout must cancel recovery');
    return;
  }
  if (bargeIn) {
    await feedSeconds(contexts[0], 3, true);
    await feedSeconds(contexts[0], 6);
    assert.equal(sent, 1);
    assert.equal(microphoneStarts, 2, 'Resume recording before the agent answers');
    elt('msg-input').innerText = '';
    listeners['mai:answer-complete']({detail: {text: '긴 답변'}});
    assert.equal(utterances.length, 1);
    const before = cancelledSpeech;
    await feedSeconds(contexts[1], 3, 'other');
    assert.equal(cancelledSpeech, before, 'Reject another speaker without cancelling TTS');
    assert.equal(sent, 1);
    await feedSeconds(contexts[1], 3, true);
    assert.equal(cancelledSpeech, before + 1, 'Verified voice interrupts TTS before transcription completes');
    listeners['mai:answer-complete']({detail: {text: '늦게 도착한 이전 답변'}});
    assert.equal(utterances.length, 1, 'A stale answer cannot speak over a verified utterance');
    utterances[0].onend();
    chatBusy = true;
    await feedSeconds(contexts[1], 6);
    assert.equal(sent, 2, 'Verified voice can replace a busy chat via its normal form');
    assert.deepEqual(recordingLengths, [3 * sampleRate, 3 * sampleRate]);
    assert.equal(microphoneStarts, 3);
    elt('msg-input').innerText = '보존해야 할 작성 중인 메시지';
    await feedSeconds(contexts[2], 3, true);
    await feedSeconds(contexts[2], 6);
    assert.equal(sent, 2, 'An existing draft must not be overwritten');
    assert.equal(elt('msg-input').innerText, '보존해야 할 작성 중인 메시지');
    elt('mic-btn').handlers.click();
    return;
  }
  if (otherSpeaker) {
    const context = contexts[0];
    await feedSeconds(context, 8, 'other');
    assert.equal(transcribed, 0, 'Other speaker cannot start a turn');
    await feedSeconds(context, 3, true);
    await feedSeconds(context, 4, 'other');
    assert.equal(transcribed, 0, 'Wait for the enrolled speaker pause');
    await feedSeconds(context, 2, 'other');
    assert.equal(sent, 1, 'Ongoing other speaker must not delay auto-send');
    assert.deepEqual(recordingLengths, [3 * sampleRate], 'Only enrolled audio is collected');
    return;
  }
  if (longSpeech) {
    const context = contexts[0];
    await feedSeconds(context, 130);
    await feedSeconds(context, 120, true);
    assert.equal(microphoneStarts, 1, 'Idle time and long speech keep the same microphone capture');
    assert.equal(transcribed, 0, 'The 120-second clock begins at speech, not microphone start');
    await feedSeconds(context, failSecond ? 122 : 125, true);
    assert.equal(sent, 0, 'A full chunk must not send a chat message');
    if (stopWhileTranscribing) {
      await feedSeconds(context, 5);
      elt('mic-btn').handlers.click();
      resolveFirstChunk();
      await flush();
      assert.equal(transcribed, 1, 'Stopping drops queued transcription chunks');
      assert.equal(sent, 0, 'Stopping during transcription must discard the pending message');
      return;
    }
    assert.equal(transcribed, 2, 'Audio keeps reaching Whisper across both chunk boundaries');
    if (failSecond) {
      assert.match(elt('upload-status').textContent, /second chunk failed/);
      assert.equal(sent, 0, 'A failed chunk must not send partial text');
      return;
    }
    await feedSeconds(context, 4);
    assert.equal(sent, 0, 'An utterance stays open until the full configured silence');
    await feedSeconds(context, 2);
    assert.equal(sent, 1);
    assert.deepEqual(recordingLengths, [120, 120, 5].map(seconds => seconds * sampleRate));
    assert.equal(elt('msg-input').innerText, '구간 1 구간 2 구간 3');
  } else {
    feed(contexts[0], 0.1, true);
    feed(contexts[0], 6.9);
    await flush();
    assert.equal(transcribed, 1);
    assert.equal(sent, 0, 'Empty Whisper transcript must not be auto-submitted');
    assert.equal(microphoneStarts, 2, 'Recoverable STT must restart listening');
    assert.match(elt('upload-status').textContent, mismatchFirst ? /Voice profile mismatch.*Listening again/ : invalidEmbeddingFirst ? /Voice could not be verified.*Listening again/ : /No speech recognized.*Listening again/);
    assert.equal(elt('mic-btn').classList.active, true);
    // Next utterance works through the same text form.
    feed(contexts[1], 0.1, true);
    feed(contexts[1], 6.9);
    await flush();
    assert.equal(transcribed, 2);
    assert.equal(sent, 1);
    assert.equal(elt('msg-input').innerText, '인식 성공');
    listeners['mai:answer-complete']({detail: {text: '반가워요'}});
    await flush();
    assert.equal(microphoneStarts, 3, 'Unavailable TTS must resume local capture');
    assert.match(elt('upload-status').textContent, /Listening.*Speech synthesis unavailable/);
  }
  elt('mic-btn').handlers.click();
  assert.equal(elt('mic-btn').classList.active, false);
}

(async () => {
  await scenario({emptyFirst: true});
  await scenario({mismatchFirst: true});
  await scenario({invalidEmbeddingFirst: true});
  await scenario({needsEnrollment: true});
  await scenario({otherSpeaker: true});
  await scenario({bargeIn: true});
  await scenario({webBargeIn: true});
  await scenario({webPlayback: true});
  await scenario({tabResume: true});
  await scenario({slowBacklog: true});
  await scenario({longSpeech: true});
  await scenario({longSpeech: true, failSecond: true});
  await scenario({longSpeech: true, stopWhileTranscribing: true});
  console.log('PASS: local STT keeps a single turn across chunk boundaries and discards canceled or failed turns.');
})().catch(err => {console.error(err); process.exitCode = 1;});
