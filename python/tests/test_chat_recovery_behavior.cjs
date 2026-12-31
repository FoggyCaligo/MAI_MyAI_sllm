const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const assert = require('node:assert/strict');
const source = fs.readFileSync(path.join(__dirname, '..', 'mai', 'app', 'static', 'resumable-chat.js'), 'utf8');
const response = data => new Response(JSON.stringify(data));
const deferred = () => {
  let resolve;
  const promise = new Promise(r => { resolve = r; });
  return {promise, resolve: data => resolve(response(data))};
};
const flush = async () => { for (let i=0;i<12;i++) await new Promise(r=>setImmediate(r)); };
const key = 'MAI:pending-chat-job';

function harness(fetch) {
  const rows=[], requests=[], storage=new Map(), events=[], answerScrolls=[], historyScrolls=[];
  let created=0, cleared=0;
  const makeRow = (jobId) => {
    const row={dataset:jobId?{chatJobId:jobId}:{},isConnected:true,remove(){
      this.isConnected=false; rows.splice(rows.indexOf(this),1);
    }};
    const bubble={innerHTML:'',textContent:'',classList:{add(){}}};
    const wrap={closest:()=>row,querySelector:s=>s==='.bubble'?bubble:null};
    row.querySelector=s=>s==='.loader'?{}:s==='.content-wrap'?wrap:null;
    rows.push(row);
    return {row,wrap,bubble};
  };
  const host={replaceChildren(){cleared++; rows.splice(0);},appendChild(){}};
  const document={
    visibilityState:'visible',
    createElement:()=>({append(){}}),
    getElementById:id=>id==='messages'?host:null,
    querySelectorAll:s=>s==='.msg-row.mai'?rows:s==='.msg-row.mai .content-wrap'?rows.map(r=>r.querySelector('.content-wrap')):[],
    addEventListener(){},dispatchEvent:e=>events.push(e)
  };
  const localStorage={getItem:k=>storage.get(k)||null,setItem:(k,v)=>storage.set(k,v),removeItem:k=>storage.delete(k)};
  const window={addEventListener(){},fetch(url,init){requests.push(url);return fetch(url,init);}};
  const sandbox={window,document,localStorage,sessionStorage:localStorage,Response,AbortController,
    CustomEvent:class {constructor(type,options){this.type=type;this.detail=options.detail;}},
    state:{token:'token',userId:'owner'},authHeaders:()=>({}),
    setTimeout,clearTimeout,setInterval(fn){sandbox.interval=fn;},
    addThinking(){created++;return makeRow();},addMessage(){return makeRow();},
    captureChatScroll:()=>({count:rows.length}),restoreHistoryScroll:(before,rendered)=>historyScrolls.push({before,rendered}),
    scrollToAnswerStart:pending=>answerScrolls.push(pending),console};
  vm.runInNewContext(source,sandbox);
  return {window,rows,requests,storage,events,answerScrolls,historyScrolls,makeRow,interval:()=>sandbox.interval(),
    counts:()=>({created,cleared})};
}

async function foregroundGuards() {
  const history=deferred(), active=deferred(), submission=deferred();
  const h=harness(url=>{
    if(url==='/session/default')return history.promise;
    if(url==='/chat/jobs/active')return active.promise;
    if(url==='/chat/jobs')return submission.promise;
    if(url==='/chat/jobs/foreground')return Promise.resolve(response({status:'completed',response:{answer:'ok'}}));
    throw Error('unexpected '+url);
  });
  const pending=h.makeRow();
  const result=h.window.fetch('/chat',{method:'POST'});
  history.resolve({messages:[{role:'user',content:'old'}]});
  active.resolve({jobs:[{job_id:'old'}]});
  await flush();
  h.interval(); await flush();
  assert.equal(h.counts().cleared,0,'stale history must not replace foreground loader');
  assert.equal(h.counts().created,0,'recovery must not create a second loading row before the job ID');
  assert.deepEqual(h.requests,['/session/default','/chat/jobs/active','/chat/jobs']);
  assert.equal(h.rows[0],pending.row);
  submission.resolve({job_id:'foreground'});
  assert.equal((await result).status,200);
  assert.equal(pending.row.dataset.chatJobId,'foreground');
  assert.equal(h.storage.has(key),false);
}

async function terminalRecovery(status) {
  const history=deferred(), active=deferred(), terminal=deferred();
  let histories=0, discoveries=0;
  const h=harness(url=>{
    if(url==='/session/default'){histories++;return histories===1?history.promise:Promise.resolve(response({messages:[{role:'assistant',content:'settled'}]}));}
    if(url==='/chat/jobs/active'){discoveries++;return discoveries===1?active.promise:Promise.resolve(response({jobs:[]}));}
    if(url==='/chat/jobs/resumed')return terminal.promise;
    throw Error('unexpected '+url);
  });
  // The history request completes first; then an existing loader appears before
  // active discovery resolves. Recovery must reuse the row for this job.
  history.resolve({messages:[{role:'user',content:'prompt'}]}); await flush();
  const pending=h.makeRow('resumed');
  active.resolve({jobs:[{job_id:'resumed'}]}); await flush();
  assert.equal(h.counts().created,0,'must reuse existing job-owned loader');
  assert.equal(JSON.parse(h.storage.get(key)).job_id,'resumed');
  h.interval(); await flush();
  assert.equal(h.requests.filter(u=>u==='/chat/jobs/resumed').length,1);
  const payload=status==='completed'?{answer:'done'}:{detail:status};
  terminal.resolve({status,response:payload}); await flush();
  assert.equal(h.storage.has(key),false,'terminal job storage is cleared');
  assert.equal(h.answerScrolls.length,1,'복구된 답변/오류의 시작 위치로 한 번 이동해야 한다');
  assert.equal(h.answerScrolls[0].row,pending.row);
  assert.equal(h.historyScrolls.at(-1).before.count,2,'후속 기록 동기화가 기존 스크롤 상태를 전달해야 한다');
  if(status==='completed') {
    assert.equal(pending.bubble.innerHTML,'done');
    assert.equal(h.events.filter(e=>e.type==='mai:answer-complete').length,1);
  } else {
    assert.equal(pending.bubble.textContent,'Error: '+status);
    assert.equal(h.events.length,0);
  }
  h.interval(); await flush();
  assert.equal(h.requests.filter(u=>u==='/chat/jobs/resumed').length,1,'terminal job must not be recovered twice');
}

async function transientPolling() {
  let attempts=0;
  const completions=deferred();
  const h=harness(url=>{
    if (url==='/session/default') return Promise.resolve(response({messages:[]}));
    if (url==='/chat/jobs/active') return Promise.resolve(response({jobs:[]}));
    if (url==='/chat/jobs') return Promise.resolve(response({job_id:'retry'}));
    if (url==='/chat/jobs/retry') {
      attempts++;
      if (attempts===1) return Promise.reject(Error('temporary disconnect'));
      if (attempts===2) return Promise.resolve(new Response('{}',{status:503}));
      return completions.promise;
    }
    throw Error('unexpected '+url);
  });
  await flush();
  h.makeRow();
  const result=h.window.fetch('/chat',{method:'POST'});
  await flush();
  assert.equal(JSON.parse(h.storage.get(key)).job_id,'retry');
  // Both network rejection and HTTP 503 are retried using the same ID.
  for(let i=0;i<500 && attempts<3;i++)await new Promise(r=>setTimeout(r,10));
  assert.equal(attempts,3);
  assert.equal(JSON.parse(h.storage.get(key)).job_id,'retry');
  completions.resolve({status:'completed',response:{answer:'done'}});
  assert.equal((await result).status,200);
  assert.equal(h.storage.has(key),false);
}

async function staleNotFoundDoesNotClearNewJob() {
  let submissions=0;
  let resolveOld;
  const oldPoll=new Promise(resolve=>{resolveOld=resolve;});
  const nextPoll=deferred();
  const h=harness((url,init)=>{
    if(url==='/session/default')return Promise.resolve(response({messages:[]}));
    if(url==='/chat/jobs/active')return Promise.resolve(response({jobs:[]}));
    if(url==='/chat/jobs')return Promise.resolve(response({job_id:++submissions===1?'old':'new'}));
    if(url==='/chat/jobs/old' && init?.method==='DELETE')return Promise.resolve(response({status:'cancelled'}));
    if(url==='/chat/jobs/old')return oldPoll;
    if(url==='/chat/jobs/new')return nextPoll.promise;
    throw Error('unexpected '+url);
  });
  await flush();
  h.makeRow();
  const old=h.window.fetch('/chat',{method:'POST'});
  await flush();
  h.makeRow();
  const next=h.window.fetch('/chat',{method:'POST'});
  await flush();
  assert.equal(JSON.parse(h.storage.get(key)).job_id,'new');
  resolveOld(new Response('{}',{status:404}));
  assert.equal((await old).status,499);
  assert.equal(JSON.parse(h.storage.get(key)).job_id,'new');
  nextPoll.resolve({status:'completed',response:{answer:'new answer'}});
  assert.equal((await next).status,200);
}

(async()=>{
  await foregroundGuards();
  await transientPolling();
  await staleNotFoundDoesNotClearNewJob();
  for(const status of ['completed','failed','cancelled'])await terminalRecovery(status);
  console.log('Foreground, stale history, and terminal recovery behavior passed');
})().catch(e=>{console.error(e);process.exitCode=1;});

