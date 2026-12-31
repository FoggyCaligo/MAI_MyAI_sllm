(() => {
  const nativeFetch = window.fetch.bind(window);
  const storageKey = 'MAI:pending-chat-job';
  const pollDelayMs = 1500;
  let currentSubmissionJobId = null;
  let recovering = false;
  // A foreground form submission owns its loading row before the server
  // has returned a job_id. Track every overlapping submission separately.
  let foregroundSubmissions = 0;
  let foregroundSubmissionEpoch = 0;

  function hasForegroundChat() {
    return foregroundSubmissions > 0 ||
      (typeof activeChat !== 'undefined' && Boolean(activeChat));
  }
  let liveProgressWrap = null;
  let historySyncing = false;
  let historyEpoch = 0;
  let resettingConversation = false;
  let renderedHistorySignature = null;
  const readTimeoutMs = 10000;
  const pendingReads = new Set();
  let recoveryReadController = null;
  let retryRecoveryOnRelease = false;

  // MAI currently exposes one continuing conversation per account. Keeping the
  // session id stable lets PC and phone restore the same server-side history.
  if (typeof state === 'object' && state) state.sessionId = 'default';

  const sleep = ms => new Promise(resolve => setTimeout(resolve, ms));

  function headersWithAuth(extra = {}) {
    if (typeof authHeaders === 'function') return authHeaders(extra);
    return extra;
  }

  // 상태 조회만 중단한다. 서버에서 실행 중인 채팅 작업은 취소하지 않는다.
  async function readSnapshot(url, signal) {
    const controller = new AbortController();
    const abort = () => controller.abort();
    if (signal?.aborted) abort();
    signal?.addEventListener('abort', abort, {once: true});
    pendingReads.add(controller);
    const timeout = setTimeout(abort, readTimeoutMs);
    try {
      const response = await nativeFetch(url, {
        headers: headersWithAuth(), cache: 'no-store', signal: controller.signal,
      });
      const data = response.ok ? await response.json() : null;
      return {response, data};
    } finally {
      clearTimeout(timeout);
      pendingReads.delete(controller);
      signal?.removeEventListener('abort', abort);
    }
  }

  function setSyncStatus(message = '') {
    const status = document.getElementById('chat-sync-status');
    if (!status) return;
    status.textContent = message;
    status.hidden = !message;
  }

  function reportSyncFailure(message, error) {
    console.warn(message, error);
    if (document.visibilityState !== 'hidden' && state?.token) {
      setSyncStatus(message + ' · retrying');
    }
  }

  function jsonResponse(payload, status = 200) {
    return new Response(JSON.stringify(payload ?? {}), {
      status,
      headers: {'Content-Type': 'application/json'},
    });
  }

  function latestMaiWrap() {
    const wraps = document.querySelectorAll('.msg-row.mai .content-wrap');
    return wraps.length ? wraps[wraps.length - 1] : null;
  }

  function setLiveProgressWrap(wrap) {
    clearLiveProgress();
    liveProgressWrap = wrap || null;
  }

  function clearLiveProgress() {
    if (liveProgressWrap) {
      liveProgressWrap.querySelector('[data-live-tool-progress="true"]')?.remove();
      liveProgressWrap.querySelector('[data-live-thinking="true"]')?.remove();
    }
    liveProgressWrap = null;
  }

  function renderLiveThinking(thinking, verificationRejections = []) {
    if (!liveProgressWrap) return;
    const bubble = liveProgressWrap.querySelector('.bubble');
    if (!bubble) return;

    let placeholder = bubble.querySelector('[data-live-thinking="true"]');
    const text = typeof thinking === 'string' ? thinking.trim() : '';
    const feedback = Array.isArray(verificationRejections)
      ? verificationRejections.map(item => {
          const message = typeof item?.feedback === 'string' ? item.feedback.trim() : '';
          if (!message) return '';
          const round = Number.isInteger(item?.model_round) ? ` · round ${item.model_round}` : '';
          return `REJECTED${round}\n${message}`;
        }).filter(Boolean) : [];
    const thinkingText = [text, ...feedback].filter(Boolean).join('\n\n');
    if (!thinkingText) {
      placeholder?.remove();
      return;
    }
    if (!placeholder) {
      placeholder = document.createElement('details');
      placeholder.dataset.liveThinking = 'true';
      placeholder.open = true;
      placeholder.style.marginTop = '8px';
      placeholder.style.color = 'var(--text-dim)';
      placeholder.style.opacity = '0.78';
      placeholder.style.fontSize = '13px';
      const heading = document.createElement('summary');
      heading.textContent = 'Thinking · generating';
      const body = document.createElement('div');
      body.dataset.thinkingBody = 'true';
      body.style.marginTop = '8px';
      body.style.lineHeight = '1.55';
      body.style.whiteSpace = 'pre-wrap';
      body.style.overflowWrap = 'anywhere';
      placeholder.append(heading, body);
      bubble.appendChild(placeholder);
    }
    // Only the dedicated thinking field is visible before completion.
    // Streamed content and provisional model turns are never answers.
    placeholder.querySelector('[data-thinking-body="true"]').textContent = thinkingText;
    if (typeof scrollToBottom === 'function') scrollToBottom();
  }

  async function settlePreviousPresentation(pending) {
    // A final answer may have reached the server before the UI's next poll.
    // Check the authoritative job status before labelling it interrupted.
    const jobId = currentSubmissionJobId;
    if (!jobId || !pending) return false;
    try {
      const response = await nativeFetch(`/chat/jobs/${encodeURIComponent(jobId)}`, {
        headers: headersWithAuth(), cache: 'no-store',
      });
      if (!response.ok) return false;
      const job = await response.json();
      if (job.status !== 'completed' || typeof job.response?.answer !== 'string') {
        return false;
      }
      const result = job.response;
      clearLiveProgress();
      pending.bubble.innerHTML = typeof renderMarkdown === 'function'
        ? renderMarkdown(result.answer) : result.answer;
      if (typeof setMessageTime === 'function') setMessageTime(pending);
      if (typeof renderToolLog === 'function') {
        renderToolLog(pending.wrap, result.tools || [], result.model_rounds || 0, result.model || 'unknown');
      }
      scrollToAnswerStart(pending);
      localStorage.removeItem(storageKey);
      return true;
    } catch (_) {
      // If the authoritative status is unavailable, never fake completion.
      return false;
    }
  }
  window.maiSettlePreviousPresentation = settlePreviousPresentation;

  function renderLiveToolProgress(tools, activeTool) {
    if (!liveProgressWrap || !Array.isArray(tools)) return;
    if (activeTool) tools = [...tools, {...activeTool, running: true}];
    if (!tools.length) return;

    let panel = liveProgressWrap.querySelector('[data-live-tool-progress="true"]');
    const existingEntries = panel?.querySelector('.tool-log-entries');
    const scrollTop = existingEntries?.scrollTop ?? 0;
    const openEntries = existingEntries
      ? Array.from(existingEntries.querySelectorAll('details.tool-entry'), entry => entry.open)
      : [];
    const wasOpen = panel?.open ?? false;

    if (!panel) {
      panel = document.createElement('details');
      panel.className = 'tool-log';
      panel.dataset.liveToolProgress = 'true';
      liveProgressWrap.appendChild(panel);
    }

    const summary = document.createElement('summary');
    summary.textContent = `tool log · ${tools.length} call${tools.length === 1 ? '' : 's'} · running`;
    const entries = document.createElement('div');
    entries.className = 'tool-log-entries';

    tools.forEach((tool, index) => {
      const entry = document.createElement('details');
      entry.className = 'tool-entry';
      entry.name = 'mai-tool-log-exclusive';
      entry.open = openEntries[index] ?? false;
      const head = document.createElement('summary');
      head.className = 'tool-head';
      const name = document.createElement('span');
      name.textContent = tool.name;
      const status = document.createElement('span');
      if (tool.running) {
        const seconds = Math.max(0, Math.floor(Date.now() / 1000 - tool.started_at));
        status.textContent = 'running (' + seconds + 's)';
      } else {
        status.textContent = tool.ok ? 'ok' : (tool.error_type || 'failed');
        if (!tool.ok) status.className = 'tool-failed';
      }
      head.append(name, status);

      const args = document.createElement('div');
      args.className = 'tool-args';
      args.textContent = JSON.stringify(tool.arguments, null, 2);
      entry.append(head, args);

      if (tool.result) {
        const result = document.createElement('div');
        result.className = 'tool-result';
        result.textContent = tool.result;
        entry.appendChild(result);
      }
      entries.appendChild(entry);
    });

    panel.replaceChildren(summary, entries);
    panel.open = wasOpen;
    entries.scrollTop = scrollTop;
  }

  function syncSingleSendControl() {
    const sendButton = document.getElementById('send-btn');
    const input = document.getElementById('msg-input');
    if (!sendButton || !input) return;

    sendButton.style.color = '';
    if (!currentSubmissionJobId) {
      if (typeof syncSendButton === 'function') syncSendButton();
      return;
    }

    const hasMessage = Boolean(input.innerText.trim()) || Boolean(document.getElementById('clipboard-previews')?.children.length);
    if (typeof setMaiIconButton === 'function') setMaiIconButton(sendButton, hasMessage ? 'send' : 'square', hasMessage ? 'Send' : 'Stop');
    sendButton.classList.toggle('stop-mode', !hasMessage);
    sendButton.disabled = false;
  }

  function setCurrentJob(jobId) {
    currentSubmissionJobId = jobId;
    if (!jobId) clearLiveProgress();
    syncSingleSendControl();
  }

  function isAuthInvalid(response) {
    return response.status === 401 && response.headers.get('X-MAI-Auth-Invalid') === '1';
  }

  function showExpiredLogin() {
    sessionStorage.removeItem('MAI:auth-token');
    if (typeof state === 'object' && state) state.token = null;
    renderedHistorySignature = null;
    setSyncStatus();
    if (typeof showLogin === 'function') {
      showLogin('Session expired or signed in elsewhere. Please sign in again.');
    }
  }

  function clearVisibleConversation() {
    const host = document.getElementById('messages');
    if (!host) return;
    if (typeof releaseImageObjectUrls === 'function') releaseImageObjectUrls();
    host.replaceChildren();
    const empty = document.createElement('div');
    empty.id = 'empty-state';
    const big = document.createElement('div');
    big.className = 'big';
    big.textContent = 'MAI';
    const hint = document.createElement('div');
    hint.textContent = 'Start a conversation';
    empty.append(big, hint);
    host.appendChild(empty);
    renderedHistorySignature = null;
  }

  function renderPersistentHistory(messages) {
    const host = document.getElementById('messages');
    if (!host || typeof addMessage !== 'function') return;
    const normalized = Array.isArray(messages) ? messages : [];
    const signature = JSON.stringify([state?.userId || null, normalized]);
    if (signature === renderedHistorySignature) return;

    const previousScroll = captureChatScroll();
    const renderedRows = [];
    if (typeof releaseImageObjectUrls === 'function') releaseImageObjectUrls();
    host.replaceChildren();
    if (!normalized.length) {
      const empty = document.createElement('div');
      empty.id = 'empty-state';
      const big = document.createElement('div');
      big.className = 'big';
      big.textContent = 'MAI';
      const hint = document.createElement('div');
      hint.textContent = 'Start a conversation';
      empty.append(big, hint);
      host.appendChild(empty);
    } else {
      normalized.forEach(message => {
        if (message?.role === 'user') {
          const rendered = addMessage('user', String(message.content || ''), Array.isArray(message?.metadata?.attachments) ? message.metadata.attachments : [], message?.created_at, false);
          renderedRows.push({...rendered, role: 'user'});
        }
        if (message?.role === 'assistant') {
          const metadata = message?.metadata;
          const isError = metadata?.kind === 'error';
          const rendered = addMessage('mai', isError ? '' : String(message.content || ''), [], message?.created_at, false);
          renderedRows.push({...rendered, role: 'mai'});
          if (isError) {
            rendered.bubble.classList.add('error');
            const prefix = metadata.error_type ? `${metadata.error_type}: ` : '';
            if (typeof metadata?.unverified_answer === 'string' && typeof renderUnverifiedAnswer === 'function') {
              renderUnverifiedAnswer(rendered.bubble, metadata);
            } else {
              rendered.bubble.textContent = `Error: ${prefix}${String(message.content || '')}`;
            }
          }
          if (metadata && typeof renderToolLog === 'function') {
            renderToolLog(
              rendered.wrap,
              Array.isArray(metadata.tools) ? metadata.tools : [],
              Number(metadata.model_rounds) || 0,
              String(metadata.model || 'unknown'),
            );
          }
        }
      });
    }
    renderedHistorySignature = signature;
    restoreHistoryScroll(previousScroll, renderedRows);
  }

  async function syncPersistentHistory(signal) {
    if (historySyncing || resettingConversation || currentSubmissionJobId || hasForegroundChat() || !state?.token) return;
    historySyncing = true;
    const epoch = historyEpoch;
    const token = state.token;
    try {
      const {response, data} = await readSnapshot(`/session/${encodeURIComponent(state.sessionId || 'default')}`, signal);
      if (token !== state.token || signal?.aborted) return;
      if (isAuthInvalid(response)) {
        showExpiredLogin();
        return;
      }
      if (!response.ok) throw new Error(`Chat history HTTP ${response.status}`);
      if (!Array.isArray(data?.messages)) throw new Error('Invalid chat history response');
      // The history request might have started before the user submitted
      // text/voice. Never replace a foreground loading row with stale history.
      if (epoch !== historyEpoch || resettingConversation ||
          currentSubmissionJobId || hasForegroundChat()) return;
      renderPersistentHistory(data.messages);
    } finally {
      historySyncing = false;
    }
  }

  async function cancelJob(jobId) {
    if (!jobId) return false;
    try {
      const response = await nativeFetch(`/chat/jobs/${encodeURIComponent(jobId)}`, {
        method: 'DELETE',
        headers: headersWithAuth(),
      });
      return response.ok;
    } catch (_) {
      return false;
    }
  }

  async function pollJob(jobId) {
    while (currentSubmissionJobId === jobId) {
      let res, data;
      try {
        ({response: res, data} = await readSnapshot(`/chat/jobs/${encodeURIComponent(jobId)}`));
      } catch (error) {
        if (currentSubmissionJobId !== jobId) break;
        reportSyncFailure('Chat status connection failed', error);
        // The detached server job keeps running across a temporary browser,
        // mobile-network, or Funnel disconnect. Keep the same job id and
        // resume polling instead of turning one failed status request into a
        // terminal chat error.
        await sleep(pollDelayMs);
        continue;
      }

      // A cancelled job's slow response (including a 404 or auth error)
      // must not overwrite the newer prompt or clear its saved job ID.
      if (currentSubmissionJobId !== jobId) break;
      if (isAuthInvalid(res)) return res;
      if ([408, 429, 502, 503, 504].includes(res.status)) {
        reportSyncFailure('Chat status connection failed', new Error(`HTTP ${res.status}`));
        await sleep(pollDelayMs);
        continue;
      }

      setSyncStatus();
      if (res.status === 404) {
        localStorage.removeItem(storageKey);
        return jsonResponse({detail: 'Chat job not found.'}, 410);
      }
      if (!res.ok) return res;
      if (data.status === 'pending' || data.status === 'running' || data.status === 'cancelling') {
        renderLiveThinking(data.thinking, data.verification_rejections);
        renderLiveToolProgress(Array.isArray(data.tools) ? data.tools : [], data.active_tool);
      }
      if (data.status === 'completed') {
        localStorage.removeItem(storageKey);
        return jsonResponse(data.response || {}, 200);
      }
      if (data.status === 'failed') {
        localStorage.removeItem(storageKey);
        const payload = data.response || {detail: data.error || 'Chat job failed'};
        return jsonResponse(payload, Number(payload.status_code) || 500);
      }
      if (data.status === 'cancelled') {
        localStorage.removeItem(storageKey);
        return jsonResponse(data.response || {detail: 'Request cancelled.'}, 499);
      }
      await sleep(pollDelayMs);
    }
    return jsonResponse({detail: 'Request replaced by a new message.'}, 499);
  }

  async function submitDetachedChat(init) {
    // Aborting the original /chat fetch must cancel the detached server job,
    // not just stop browser polling. The job-create POST must stay connected
    // long enough to obtain its id even if the user presses Stop mid-submit.
    const signal = init?.signal;
    if (signal?.aborted) return jsonResponse({detail: 'Request cancelled.'}, 499);
    // A replaced prompt must not race with the cancelled request's model
    // stream and the single-resident llama.cpp gateway. Wait for the old
    // task to release its server-side locks before posting the new one.
    const precedingJobId = currentSubmissionJobId;
    if (precedingJobId) {
      const cancelled = await cancelJob(precedingJobId);
      if (!cancelled) {
        return jsonResponse({detail: 'Could not confirm cancellation. New request not started.'}, 503);
      }
      if (currentSubmissionJobId === precedingJobId) setCurrentJob(null);
    }
    const submit = await nativeFetch('/chat/jobs', {...init, signal: undefined});
    if (!submit.ok) return submit;
    const data = await submit.json();
    if (!data.job_id) return jsonResponse({detail: 'Missing chat job ID.'}, 500);

    const jobId = data.job_id;
    let cancellation = null;
    const cancelOnAbort = () => {
      // Keep a single cancellation request even if Stop races job creation.
      if (!cancellation) cancellation = cancelJob(jobId);
    };
    signal?.addEventListener('abort', cancelOnAbort, {once: true});
    if (signal?.aborted) cancelOnAbort();
    const foregroundWrap = latestMaiWrap();
    const foregroundRow = foregroundWrap?.closest('.msg-row.mai');
    if (foregroundRow) foregroundRow.dataset.chatJobId = jobId;
    setLiveProgressWrap(foregroundWrap);
    setCurrentJob(jobId);
    localStorage.setItem(storageKey, JSON.stringify({job_id: jobId, created_at: Date.now()}));
    try {
      if (cancellation) {
        const cancelled = await cancellation;
        if (cancelled) localStorage.removeItem(storageKey);
        return jsonResponse({detail: cancelled ? 'Request cancelled.' : 'Server cancellation failed.'},
          cancelled ? 499 : 503);
      }
      return await pollJob(jobId);
    } finally {
      signal?.removeEventListener('abort', cancelOnAbort);
      if (currentSubmissionJobId === jobId) setCurrentJob(null);
    }
  }

  window.fetch = function(input, init = {}) {
    const url = typeof input === 'string' ? input : input?.url;
    const method = String(init?.method || 'GET').toUpperCase();
    if (url === '/chat' && method === 'POST') {
      // Voice recognition uses chat-form.requestSubmit(), just like text:
      // both create one foreground loading row in the form handler.
      // Suppress recovery from the instant submission begins, including
      // the period before POST /chat/jobs returns its ID.
      foregroundSubmissionEpoch += 1;
      foregroundSubmissions += 1;
      return submitDetachedChat(init).finally(() => {
        foregroundSubmissions -= 1;
      });
    }
    if (url === '/login' && method === 'POST') {
      return nativeFetch(input, init).then(response => {
        if (response.ok) {
          clearVisibleConversation();
          setTimeout(recoverPendingJob, 0);
        }
        return response;
      });
    }
    return nativeFetch(input, init);
  };

  async function discoverActiveJobs(signal) {
    const token = state.token;
    const {response, data} = await readSnapshot('/chat/jobs/active', signal);
    if (token !== state.token || signal?.aborted) return null;
    if (isAuthInvalid(response)) {
      showExpiredLogin();
      return null;
    }
    if (!response.ok) throw new Error(`Active jobs HTTP ${response.status}`);
    if (!Array.isArray(data?.jobs)) throw new Error('Invalid active jobs response');
    return data.jobs;
  }

  async function recoverPendingJob() {
    if (document.visibilityState === 'hidden' || !state?.token || !state.userId ||
        recovering || resettingConversation || currentSubmissionJobId || hasForegroundChat()) return;

    recovering = true;
    const readController = new AbortController();
    recoveryReadController = readController;
    const recoveryToken = state.token;
    const recoveryEpoch = historyEpoch;
    const recoverySubmissionEpoch = foregroundSubmissionEpoch;
    const foregroundStarted = () => (
      resettingConversation || recoveryToken !== state.token || recoveryEpoch !== historyEpoch ||
      recoverySubmissionEpoch !== foregroundSubmissionEpoch || hasForegroundChat()
    );
    let pending = null;
    let createdRecoveryPending = false;
    let recoveredJobId = null;
    try {
      // /session 및 /chat/jobs/active가 이미 인증을 검증한다.
      // 네트워크 왕복을 직렬화하지 않고 각각 응답하는 즉시 처리한다.
      const [history, active] = await Promise.allSettled([
        syncPersistentHistory(readController.signal),
        discoverActiveJobs(readController.signal),
      ]);
      if (recoveryReadController === readController) recoveryReadController = null;
      if (readController.signal.aborted || foregroundStarted()) return;
      if (history.status === 'rejected') reportSyncFailure('Chat history connection failed', history.reason);
      if (active.status === 'rejected') throw active.reason;
      if (history.status === 'fulfilled') setSyncStatus();
      if (!active.value) return;

      let saved = null;
      const raw = localStorage.getItem(storageKey);
      if (raw) {
        try { saved = JSON.parse(raw); }
        catch (_) { localStorage.removeItem(storageKey); }
      }
      const job = active.value.find(item => item.job_id === saved?.job_id) || active.value[0];
      if (!job?.job_id) {
        localStorage.removeItem(storageKey);
        return;
      }
      recoveredJobId = job.job_id;
      localStorage.setItem(storageKey, JSON.stringify({job_id: recoveredJobId, created_at: Date.now()}));
      if (foregroundStarted() || currentSubmissionJobId) return;

      // Reuse the single visible pending MAI row, if one already exists.
      // This is a presentation guard; the normal foreground submit path
      // always owns its row and never enters recovery.
      const loadingRow = Array.from(document.querySelectorAll('.msg-row.mai'))
        .find(row => row.dataset.chatJobId === recoveredJobId &&
          row.querySelector('.loader') && row.isConnected);
      if (loadingRow) {
        const wrap = loadingRow.querySelector('.content-wrap');
        const bubble = wrap?.querySelector('.bubble');
        if (wrap && bubble) pending = {row: loadingRow, wrap, bubble};
      }
      if (!pending && typeof addThinking === 'function') {
        pending = addThinking();
        createdRecoveryPending = Boolean(pending);
      }
      if (pending?.row) pending.row.dataset.chatJobId = recoveredJobId;
      setCurrentJob(recoveredJobId);
      setLiveProgressWrap(pending?.wrap || latestMaiWrap());
      const response = await pollJob(recoveredJobId);
      const data = await response.json().catch(() => ({}));

      if (isAuthInvalid(response) && recoveryToken === state.token) {
        pending?.row?.remove();
        showExpiredLogin();
        return;
      }

      if (foregroundStarted() || currentSubmissionJobId !== recoveredJobId) {
        // The recovery lost ownership to a foreground form submission.
        // Remove only the placeholder that this recovery created.
        if (createdRecoveryPending) pending?.row?.remove();
        return;
      }
      if (response.ok) {
        if (pending) {
          pending.bubble.innerHTML = typeof renderMarkdown === 'function' ? renderMarkdown(data.answer) : String(data.answer || '');
          if (typeof setMessageTime === 'function') setMessageTime(pending);
          if (typeof renderToolLog === 'function') renderToolLog(pending.wrap, data.tools || [], data.model_rounds || 0, data.model || 'unknown');
        } else if (typeof addMessage === 'function') {
          pending = addMessage('mai', data.answer || '', [], null, false);
        }
        document.dispatchEvent(new CustomEvent('mai:answer-complete', {detail: {text: data.answer || ''}}));
        if (pending) scrollToAnswerStart(pending);
        renderedHistorySignature = null;
      } else if (pending) {
        pending.bubble.classList.add('error');
        const prefix = data.error_type ? `${data.error_type}: ` : '';
        if (typeof data.unverified_answer === 'string' && typeof renderUnverifiedAnswer === 'function') {
          renderUnverifiedAnswer(pending.bubble, data);
        } else {
          pending.bubble.textContent = `Error: ${prefix}${data.detail || 'Could not recover chat job.'}`;
        }
        if (typeof renderToolLog === 'function') renderToolLog(pending.wrap, data.tools || [], data.model_rounds || 0, data.model || 'unknown');
        scrollToAnswerStart(pending);
      }
    } catch (error) {
      if (!readController.signal.aborted) reportSyncFailure('Chat recovery connection failed', error);
    } finally {
      if (recoveryReadController === readController) recoveryReadController = null;
      if (recoveredJobId && currentSubmissionJobId === recoveredJobId) setCurrentJob(null);
      recovering = false;
      // 일반 복귀에는 기록을 한 번만 조회한다. 실제 작업 완료 후에만 다시 동기화한다.
      if (recoveredJobId && !foregroundStarted() && !currentSubmissionJobId) {
        void syncPersistentHistory().catch(error => reportSyncFailure('Chat history connection failed', error));
      }
      if (retryRecoveryOnRelease) {
        retryRecoveryOnRelease = false;
        if (document.visibilityState !== 'hidden') void recoverPendingJob();
      }
    }
  }

  window.maiResetConversation = async function() {
    if (resettingConversation) throw new Error('Chat reset already in progress.');
    resettingConversation = true;
    historyEpoch += 1;
    try {
      const activeResponse = await nativeFetch('/chat/jobs/active', {
        headers: headersWithAuth(), cache: 'no-store',
      });
      if (!activeResponse.ok) throw new Error('Could not check active chat.');
      const active = await activeResponse.json();
      for (const job of active.jobs) {
        const cancelled = await nativeFetch(`/chat/jobs/${encodeURIComponent(job.job_id)}`, {
          method: 'DELETE', headers: headersWithAuth(),
        });
        if (!cancelled.ok) throw new Error('Failed to cancel active job.');
      }
      const result = await nativeFetch(`/session/${encodeURIComponent(state.sessionId || 'default')}`, {
        method: 'DELETE', headers: headersWithAuth(),
      });
      if (!result.ok) throw new Error('Failed to reset chat history.');
      localStorage.removeItem(storageKey);
      clearVisibleConversation();
    } finally {
      resettingConversation = false;
    }
  };

  const chatForm = document.getElementById('chat-form');
  const messageInput = document.getElementById('msg-input');
  // Cancellation is awaited in submitDetachedChat, not fired-and-forgotten
  // from a form event listener. This keeps replacement requests ordered.
  if (messageInput) {
    messageInput.addEventListener('input', syncSingleSendControl);
  }

  window.addEventListener('pageshow', recoverPendingJob);
  window.addEventListener('focus', recoverPendingJob);
  document.addEventListener('mai:session-ready', recoverPendingJob);
  document.addEventListener('visibilitychange', () => {
    if (document.visibilityState === 'hidden') {
      recoveryReadController?.abort();
      for (const controller of pendingReads) controller.abort();
      return;
    }
    if (recoveryReadController?.signal.aborted) retryRecoveryOnRelease = true;
    else void recoverPendingJob();
  });
  setInterval(recoverPendingJob, 3000);
  recoverPendingJob();
})();

