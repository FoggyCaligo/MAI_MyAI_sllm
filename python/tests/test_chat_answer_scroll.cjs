const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const assert = require('node:assert/strict');
const html = fs.readFileSync(path.join(__dirname, '..', 'mai', 'app', 'static', 'index.html'), 'utf8');
const start = html.indexOf('  let stickToBottom=true;');
const end = html.indexOf('  // VisualViewport reflects', start);
assert.ok(start >= 0 && end > start);
const source = html.slice(start, end);

const frames = new Map();
let nextFrame = 0;
let rows = [];
let scrollHandler;
const calls = [];
const host = {
  scrollTop: 0, scrollHeight: 2200, clientHeight: 500, clientTop: 0,
  getBoundingClientRect: () => ({top: 100}),
  querySelectorAll: () => rows,
  addEventListener: (name, handler) => { if (name === 'scroll') scrollHandler = handler; },
  scrollTo({top, behavior}) {
    this.scrollTop = Math.max(0, Math.min(top, this.scrollHeight - this.clientHeight));
    calls.push({top:this.scrollTop, behavior});
    scrollHandler();
  },
};
const sandbox = {
  $messages:host, getComputedStyle:()=>({paddingTop:'22px'}),
  requestAnimationFrame(fn){const id=++nextFrame; frames.set(id,fn); return id;},
  cancelAnimationFrame(id){frames.delete(id);},
};
vm.runInNewContext(source, sandbox);
function row(top, height, pending=false) {
  return {
    isConnected:true,
    getBoundingClientRect:()=>({top:100+top-host.scrollTop,bottom:100+top+height-host.scrollTop}),
    querySelector:selector=>selector==='.loader'&&pending?{}:null,
  };
}
function rendered(role, top, height, pending=false) {
  const element=row(top,height,pending);
  return {role,row:element,bubble:element};
}
function flush(){ const pending=[...frames.values()]; frames.clear(); pending.forEach(fn=>fn()); }

// An earlier queued "go to bottom" must not override the final answer position.
const user=rendered('user',700,80);
const answer=rendered('mai',800,1300);
rows=[user.row,answer.row];
sandbox.scrollToBottom('smooth',true);
sandbox.scrollToAnswerStart(answer);
flush();
assert.equal(host.scrollTop,778);
assert.equal(calls.at(-1).behavior,'instant');
// Late progress callbacks may not restart bottom following after completion.
const finalScrollCalls=calls.length;
sandbox.scrollToBottom();
flush();
assert.equal(calls.length,finalScrollCalls);
assert.equal(host.scrollTop,778);

// An automatic history rebuild with the same message count must preserve
// the user's current position, including an offset inside a long answer.
host.scrollTo({top:1200,behavior:'instant'});
const previous=sandbox.captureChatScroll();
const rebuilt=[rendered('user',720,80),rendered('mai',830,1300)];
rows=rebuilt.map(item=>item.row);
host.scrollTop=0;
sandbox.restoreHistoryScroll(previous,rebuilt);
assert.equal(host.scrollTop,1230);

// The first history load and a pending answer that settles while the tab
// was away both align to the beginning of the latest assistant answer.
sandbox.restoreHistoryScroll({count:0,pending:false,index:-1,offset:0},rebuilt);
assert.equal(host.scrollTop,808);
rows=[user.row,rendered('mai',800,80,true).row];
const awaiting=sandbox.captureChatScroll();
rows=rebuilt.map(item=>item.row);
sandbox.restoreHistoryScroll(awaiting,rebuilt);
assert.equal(host.scrollTop,808);

// Sending a new user message still scrolls to the bottom.
sandbox.restoreHistoryScroll({count:1,pending:false,index:0,offset:0},[user,rendered('user',1700,80)]);
flush();
assert.equal(host.scrollTop,1700);
console.log('답변 시작 위치·기록 재동기화·기존 사용자 메시지 스크롤 회귀 테스트 통과');
