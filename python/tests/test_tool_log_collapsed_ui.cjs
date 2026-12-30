const fs = require('node:fs');
const vm = require('node:vm');
const path = require('node:path');
const assert = require('node:assert/strict');
const root = path.join(__dirname, '..', 'mai', 'app', 'static');
const script = fs.readFileSync(path.join(root, 'resumable-chat.js'), 'utf8');
const html = fs.readFileSync(path.join(root, 'index.html'), 'utf8');

class Element {
  constructor(tag) {
    this.tagName = tag;
    this.children = [];
    this.dataset = {};
    this.className = '';
    this.open = false;
    this.scrollTop = 0;
  }
  appendChild(child) { this.children.push(child); return child; }
  append(...children) { children.forEach(child => this.appendChild(child)); }
  replaceChildren(...children) { this.children = children; }
  matches(selector) {
    if (selector === '[data-live-tool-progress="true"]') return this.dataset.liveToolProgress === 'true';
    if (selector === '.tool-log-entries') return this.className === 'tool-log-entries';
    if (selector === 'details.tool-entry') return this.tagName === 'details' && this.className === 'tool-entry';
    if (selector === 'details.tool-log') return this.tagName === 'details' && this.className === 'tool-log';
    return false;
  }
  querySelectorAll(selector) {
    return this.children.flatMap(child => [
      ...(child.matches(selector) ? [child] : []), ...child.querySelectorAll(selector)
    ]);
  }
  querySelector(selector) { return this.querySelectorAll(selector)[0] || null; }
}
const doc = {createElement: tag => new Element(tag)};
const wrap = new Element('div');
const sandbox = {document: doc, liveProgressWrap: wrap, modelDisplayName: model => model};
const liveStart = script.indexOf('  function renderLiveToolProgress(');
const liveEnd = script.indexOf('  function syncSingleSendControl(', liveStart);
assert.ok(liveStart >= 0 && liveEnd > liveStart);
vm.runInNewContext(script.slice(liveStart, liveEnd), sandbox);
const tools = [{name:'example', arguments:{value:1}, ok:true, result:'done'}];
sandbox.renderLiveToolProgress(tools, null);
const panel = wrap.querySelector('details.tool-log');
assert.equal(panel.open, false, 'Live tool log starts collapsed');
const entry = panel.querySelector('details.tool-entry');
assert.equal(entry.open, false);
panel.open = true; entry.open = true; // native details user click
sandbox.renderLiveToolProgress(tools, {name:'second',arguments:{},started_at:Date.now()/1000});
assert.equal(panel.open, true, 'Polling preserves manually expanded log');
assert.equal(panel.querySelectorAll('details.tool-entry')[0].open, true);
assert.equal(panel.querySelectorAll('details.tool-entry')[1].open, false);
panel.open = false;
sandbox.renderLiveToolProgress(tools, null);
assert.equal(panel.open, false, 'Polling preserves manually collapsed log');

const finalStart = html.indexOf('  function renderToolLog(');
const finalEnd = html.indexOf('\n  function renderVerificationRejections(', finalStart);
assert.ok(finalStart >= 0 && finalEnd > finalStart);
vm.runInNewContext(html.slice(finalStart, finalEnd), sandbox);
const finalWrap = new Element('div');
sandbox.renderToolLog(finalWrap, tools, 1, 'test');
assert.equal(finalWrap.querySelector('details.tool-log').open, false, 'Final tool log starts collapsed');
console.log('Live/final tool logs default closed and polling preserves user toggle');
