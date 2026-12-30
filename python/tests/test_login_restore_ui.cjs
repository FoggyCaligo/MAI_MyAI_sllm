const fs=require('node:fs');
const vm=require('node:vm');
const assert=require('node:assert/strict');
const path=require('node:path');
const html=fs.readFileSync(path.join(__dirname,'..','mai/app/static/index.html'),'utf8');
const start=html.indexOf('  let restoringSession=false');
const end=html.indexOf('  $loginForm.addEventListener',start);
assert.ok(start>=0&&end>start);
const body=html.slice(start,end);
const authStart=html.indexOf('  function isMaiAuthInvalid(');
const authEnd=html.indexOf('\n',authStart);
const source=html.slice(authStart,authEnd)+'\n'+body;
(async()=>{
  const replies=[new Error('offline'),new Response('gateway',{status:503}),
    new Response('proxy',{status:401}),new Response(JSON.stringify({user_id:'owner',role:'owner'}),{status:200})];
  const handlers={}, timers=new Map();let seq=0,logins=0,shown=0;
  const state={token:'saved-token',userId:null,role:null};
  const sandbox={state,document:{visibilityState:'visible',addEventListener(n,f){handlers[n]=f;}},
    window:{addEventListener(n,f){handlers[n]=f;}},$loginError:{textContent:''},
    authHeaders:()=>({Authorization:'Bearer '+state.token}),AbortController,console:{warn(){}},
    setTimeout(fn,ms){timers.set(++seq,{fn,ms});return seq;},clearTimeout(id){timers.delete(id);},
    async fetch(){const v=replies.shift();if(v instanceof Error)throw v;return v;},
    showLogin(){logins++;state.token=null;},showApp(){shown++;}
  };
  vm.runInNewContext(source,sandbox);
  for(let i=0;i<3;i++){
    await sandbox.restoreSession();
    assert.equal(state.token,'saved-token','temporary or non-MAI failure cannot erase bearer');
    assert.equal(logins,0);
    assert.match(sandbox.$loginError.textContent,/Retrying/);
    assert.ok([...timers.values()].some(t=>t.ms===3000));
  }
  await sandbox.restoreSession();
  assert.equal(shown,1);
  assert.equal(state.userId,'owner');
  assert.equal(state.token,'saved-token');
  state.userId=null;
  replies.push(new Response('{}',{status:401,headers:{'X-MAI-Auth-Invalid':'1'}}));
  await sandbox.restoreSession();
  assert.equal(logins,1,'explicit MAI rejection invalidates the credentials');
  assert.equal(state.token,null);
  console.log('Session recovery preserves token on transient failures and rejects invalid sessions');
})().catch(e=>{console.error(e);process.exitCode=1;});
