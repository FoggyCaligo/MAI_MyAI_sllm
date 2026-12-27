const fs = require('node:fs');
const vm = require('node:vm');
const assert = require('node:assert/strict');
const path = require('node:path');

const html = fs.readFileSync(path.join(__dirname, '..', 'mai', 'app', 'static', 'index.html'), 'utf8');
const start = html.indexOf("$model.addEventListener('change',async()=>{");
const end = html.indexOf('  function showApp()', start);
assert.ok(start >= 0 && end > start);
const handler = html.slice(start, end);

async function exercise(requested, response, ok = true) {
  const classes = new Set();
  const model = {
    value: requested, disabled: false,
    addEventListener(event, callback) { assert.equal(event, 'change'); this.change = callback; },
  };
  const status = {
    textContent: '',
    classList: {add: name => classes.add(name), remove: name => classes.delete(name)},
  };
  const sandbox = {
    $model: model, $uploadStatus: status, modelBackend: 'llamacpp',
    loadedModel: 'previous', activeChat: false, switchingModel: false,
    authHeaders: headers => headers,
    async fetch(url, options) {
      assert.equal(url, '/models/select');
      assert.equal(JSON.parse(options.body).model, requested);
      return {ok, json: async () => response};
    },
  };
  vm.runInNewContext(handler, sandbox);
  await model.change();
  assert.equal(model.disabled, false);
  assert.equal(sandbox.switchingModel, false);
  return {model: model.value, loaded: sandbox.loadedModel, failed: classes.has('failed'), status: status.textContent};
}

(async () => {
  for (const [model, status, message] of [
    ['openrouter:deepseek/example', 'selected', 'Model selected'],
    ['gguf-local', 'loaded', 'Model loaded'],
  ]) {
    assert.deepEqual(await exercise(model, {model, status}),
      {model, loaded: model, failed: false, status: message});
  }
  for (const response of [{model: 'next', status: 'unknown'}, {model: 'wrong', status: 'selected'}]) {
    assert.deepEqual(await exercise('next', response),
      {model: 'previous', loaded: 'previous', failed: true, status: 'Model switch failed: Invalid model switch response'});
  }
  assert.deepEqual(await exercise('next', {detail: 'denied'}, false),
    {model: 'previous', loaded: 'previous', failed: true, status: 'Model switch failed: denied'});
  console.log('PASS: local/cloud model selection and error contracts');
})().catch(error => {console.error(error); process.exitCode = 1;});
