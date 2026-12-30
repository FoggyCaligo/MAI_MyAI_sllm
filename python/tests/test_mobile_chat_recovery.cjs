const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const assert = require('node:assert/strict');
const source = fs.readFileSync(path.join(__dirname, '..', 'mai', 'app', 'static', 'resumable-chat.js'), 'utf8');
const tick = () => new Promise(resolve => setImmediate(resolve));
const flush = async () => { for (let i=0; i<10; i++) await tick(); };
const response = data => new Response(JSON.stringify(data), {status: 200});

(async () => {
  const requests=[], rendered=[], handlers={}, windowHandlers={};
  const state={token:'test-token',userId:'owner',sessionId:'default'};
  const host={replaceChildren(){rendered.length=0;}};
  const status={hidden:true,textContent:''};
  const storage=new Map();
  const localStorage={getItem:key=>storage.get(key)||null,setItem:(key,value)=>storage.set(key,value),removeItem:key=>storage.delete(key)};
  const document={
    visibilityState:'visible',
    addEventListener(name,fn){handlers[name]=fn;},
    getElementById(id){return id==='messages'?host:id==='chat-sync-status'?status:null;},
    querySelectorAll(){return [];},
  };
  let block=true;
  const window={
    addEventListener(name,fn){windowHandlers[name]=fn;},
    fetch(url,init){
      requests.push({url,init});
      if(block) return new Promise((_,reject)=>init.signal.addEventListener('abort',()=>reject(new Error('aborted')),{once:true}));
      if(url==='/session/default') return Promise.resolve(response({messages:[{role:'user',content:'휴대폰 대화'}]}));
      if(url==='/chat/jobs/active') return Promise.resolve(response({jobs:[]}));
      throw new Error('Unexpected request '+url);
    }
  };
  const sandbox={window,document,state,localStorage,sessionStorage:localStorage,Response,AbortController,
    authHeaders:()=>({Authorization:'Bearer test-token'}),
    setTimeout,clearTimeout,setInterval(fn){sandbox.interval=fn;},
    addMessage(role,content){rendered.push([role,content]);},captureChatScroll:()=>({count:rendered.length}),restoreHistoryScroll(){},console};
  vm.runInNewContext(source,sandbox);
  assert.deepEqual(requests.map(r=>r.url), ['/session/default','/chat/jobs/active'], '기록 및 작업 조회가 병렬로 시작되어야 한다');
  document.visibilityState='hidden';handlers.visibilitychange();
  assert.ok(requests.every(r=>r.init.signal.aborted),'백그라운드 전환에서 진행 중인 조회를 중지해야 한다');
  sandbox.interval();
  assert.equal(requests.length,2,'백그라운드에서는 새 복구 조회를 시작하지 않아야 한다');
  block=false;
  document.visibilityState='visible';handlers.visibilitychange();
  windowHandlers.pageshow();windowHandlers.focus();
  await flush();
  assert.deepEqual(requests.map(r=>r.url), ['/session/default','/chat/jobs/active','/session/default','/chat/jobs/active']);
  assert.deepEqual(rendered,[['user','휴대폰 대화']]);
  assert.equal(state.token,'test-token','복귀가 인증 세션을 제거하지 않아야 한다');
  assert.ok(requests.every(r=>r.init.method===undefined),'조회 취소는 서버 채팅 작업을 취소하지 않아야 한다');
  sandbox.interval();await flush();
  assert.equal(requests.length,6,'유휴 동기화는 두 번의 조회만 사용해야 한다');
  assert.deepEqual(rendered,[['user','휴대폰 대화']]);
  console.log('모바일 채팅 복구 회귀 테스트 통과');
})().catch(error=>{console.error(error);process.exitCode=1;});

