'use strict';

const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const test = require('node:test');
const vm = require('node:vm');

const source = fs.readFileSync(path.join(__dirname, '..', 'terminal.js'), 'utf8');
const markup = fs.readFileSync(path.join(__dirname, '..', 'admin.html'), 'utf8');

function makeElement() {
  const children = [];
  const classes = new Set();
  const span = {};
  return {
    children, textContent: '', value: '', hidden: false, disabled: false,
    classList: {
      toggle(name, on) { if (on) classes.add(name); else classes.delete(name); },
      contains(name) { return classes.has(name); }
    },
    appendChild(el) {
      children.push(el);
      el.remove = () => children.splice(children.indexOf(el), 1);
    },
    querySelector(selector) { assert.equal(selector, 'span'); return span; }
  };
}

function setup(Peer) {
  const ui = Object.fromEntries(
    ['termHost', 'termTabs', 'termPanes', 'termInfo', 'termReopen', 'termSnippet', 'termFill']
      .map(id => {
        assert.match(markup, new RegExp('id="' + id + '"'));
        return [id, makeElement()];
      })
  );
  ui.termHost.value = 'first';
  const sockets = [], terms = [], timers = [];
  class WS {
    static CONNECTING = 0;
    static OPEN = 1;
    static CLOSED = 3;
    constructor(url) {
      Object.assign(this, {url, readyState: WS.CONNECTING, sent: []});
      sockets.push(this);
    }
    send(data) { assert.equal(this.readyState, WS.OPEN); this.sent.push(JSON.parse(data)); }
    open() { this.readyState = WS.OPEN; this.onopen(); }
    close() { this.readyState = WS.CLOSED; this.onclose(); }
    message(data) { this.onmessage({data: JSON.stringify(data)}); }
  }
  class Term {
    constructor() { Object.assign(this, {cols: 80, rows: 24, output: []}); terms.push(this); }
    loadAddon() {}
    open() {}
    writeln(data) { this.output.push(data); }
    write(data) { this.output.push(data); }
    focus() { this.focused = true; }
    dispose() { this.disposed = true; }
    onData(fn) { this.input = fn; }
    onResize(fn) { this.resize = fn; }
    onSelectionChange() {}
    paste(text) { this.pasted = text; this.input(text); }
  }
  const window = {addEventListener() {}};
  let offers = 0;
  vm.runInNewContext(source, {
    document: {getElementById: id => ui[id], createElement: makeElement},
    window, WebSocket: WS, Terminal: Term, FitAddon: {FitAddon: class { fit() {} }},
    location: {protocol: 'https:', host: 'test.invalid'}, csrf: 'fixture',
    navigator: {}, TextEncoder, Uint8Array, ArrayBuffer, btoa, atob,
    RTCPeerConnection: Peer, api: async () => { offers++; return {sdp: 'answer'}; },
    setTimeout: (fn, delay) => timers.push({fn, delay}), clearTimeout() {}
  });
  function open(device) {
    ui.termHost.value = device;
    window.termOpen();
    return sockets.at(-1);
  }
  function connect(sock) {
    sock.open();
    sock.message({type: 'term_ready', session_id: 'dummy'});
  }
  function tab(index, tagName = 'SPAN') { ui.termTabs.children[index].onclick({target: {tagName}}); }
  return {ui, sockets, terms, timers, open, connect, tab, offerCount: () => offers};
}

function fill(ctx, value) {
  ctx.ui.termSnippet.value = value;
  ctx.ui.termSnippet.onchange();
  ctx.ui.termFill.onclick();
}

test('connecting is not connected, and disconnect only enables an explicit new tab for that device', () => {
  const ctx = setup();
  const ws = ctx.open('first + 二');
  ws.open();
  assert.match(ctx.ui.termInfo.textContent, /正在连接/);
  assert.equal(ctx.ui.termFill.disabled, true);
  fill(ctx, 'pwd');
  ctx.terms[0].input('x');
  assert.deepEqual(ws.sent.map(x => x.type), ['term_open']);
  ws.message({type: 'term_ready'});
  ws.message({type: 'term_data', data: btoa('old output')});
  assert.match(ctx.ui.termInfo.textContent, /已连接/);
  ws.close();
  assert.match(ctx.ui.termInfo.textContent, /已断线/);
  assert.equal(ctx.ui.termReopen.hidden, false);
  assert.equal(ctx.sockets.length, 1);
  ctx.ui.termHost.value = 'different';
  ctx.ui.termReopen.onclick();
  ctx.ui.termReopen.onclick();
  assert.equal(ctx.sockets.length, 2);
  assert.equal(ctx.sockets[1].url, ws.url);
  assert.equal(ctx.ui.termHost.value, 'different');
  assert.equal(ctx.terms[0].disposed, undefined);
  assert.equal(Buffer.from(ctx.terms[0].output[1]).toString(), 'old output');
  assert.equal(ctx.ui.termReopen.hidden, true);
  ctx.tab(0);
  assert.match(ctx.ui.termInfo.textContent, /已断线/);
  assert.equal(ctx.ui.termFill.disabled, true);
});

test('a resize while connecting is sent once the shell is ready', () => {
  const ctx = setup();
  const ws = ctx.open('first');
  ws.open();
  ctx.terms[0].cols = 100;
  ctx.terms[0].rows = 32;
  ctx.terms[0].resize({cols: 100, rows: 32});
  assert.deepEqual(ws.sent, [{type: 'term_open', cols: 80, rows: 24}]);
  ws.message({type: 'term_ready'});
  assert.deepEqual(ws.sent.at(-1), {type: 'term_resize', cols: 100, rows: 32});
});

test('exit and failure are stable and a background session cannot overwrite active status', () => {
  const ctx = setup();
  const first = ctx.open('first');
  ctx.connect(first);
  const second = ctx.open('second');
  ctx.connect(second);
  first.message({type: 'term_exit'});
  assert.match(ctx.ui.termInfo.textContent, /已连接 second/);
  ctx.tab(0);
  assert.match(ctx.ui.termInfo.textContent, /已结束/);
  assert.equal(ctx.ui.termReopen.hidden, false);
  second.message({type: 'term_error', message: '设备报错'});
  ctx.tab(1);
  assert.match(ctx.ui.termInfo.textContent, /打开失败/);
  assert.match(ctx.terms[1].output.join(' '), /设备报错/);
  const bad = ctx.open('unreachable');
  bad.close();
  assert.match(ctx.ui.termInfo.textContent, /连接失败/);
});

test('closing a connecting tab cancels its socket and ignores late events', () => {
  const ctx = setup();
  const first = ctx.open('first');
  ctx.connect(first);
  const second = ctx.open('second');
  ctx.tab(1, 'I');
  assert.equal(second.readyState, 3);
  assert.equal(ctx.terms[1].disposed, true);
  second.onopen();
  second.message({type: 'term_ready'});
  assert.deepEqual(second.sent, []);
  assert.match(ctx.ui.termInfo.textContent, /已连接 first/);
  ctx.tab(0, 'I');
  assert.equal(first.sent.at(-1).type, 'term_close');
  assert.equal(ctx.ui.termReopen.hidden, true);
  assert.equal(ctx.ui.termFill.disabled, true);
});

test('snippets are inserted only into the active ready terminal and contain no Enter or control input', () => {
  const ctx = setup();
  const first = ctx.open('first');
  ctx.connect(first);
  const second = ctx.open('second');
  ctx.connect(second);
  fill(ctx, '');
  ['pwd\r', 'pwd\nls', 'ls\t', '\x1bpwd', 'ls\u2028pwd', 'ls\u2029pwd'].forEach(value => fill(ctx, value));
  assert.equal(second.sent.filter(x => x.type === 'term_input').length, 0);
  fill(ctx, 'git status --short');
  assert.equal(ctx.ui.termFill.disabled, false);
  assert.equal(ctx.terms[1].focused, true);
  assert.equal(ctx.terms[1].pasted, 'git status --short');
  const inputs = second.sent.filter(x => x.type === 'term_input');
  assert.deepEqual(inputs.map(x => Buffer.from(x.data, 'base64').toString()), ['git status --short']);
  assert.equal(first.sent.filter(x => x.type === 'term_input').length, 0);
  second.close();
  fill(ctx, 'pwd');
  assert.deepEqual(second.sent.filter(x => x.type === 'term_input'), inputs);
});

test('pending P2P negotiation cannot revive a disconnected session', async () => {
  let peer, resolveOffer;
  class Peer {
    constructor() {
      peer = this;
      this.dc = {readyState: 'open', send() { throw Error('stale DC'); }};
    }
    createDataChannel() { return this.dc; }
    createOffer() { return new Promise(resolve => { resolveOffer = resolve; }); }
    async setLocalDescription() { this.iceGatheringState = 'complete'; }
    close() { this.closed = true; }
  }
  const ctx = setup(Peer);
  const first = ctx.open('first');
  ctx.connect(first);
  first.close();
  assert.equal(peer.closed, true);
  const oldOutput = ctx.terms[0].output.slice();
  peer.dc.onopen();
  peer.dc.onmessage({data: 'late'});
  resolveOffer({});
  await new Promise(resolve => setImmediate(resolve));
  assert.match(ctx.ui.termInfo.textContent, /已断线/);
  assert.deepEqual(ctx.terms[0].output, oldOutput);
  assert.equal(ctx.offerCount(), 0);
});

test('closing only the direct channel falls back to relay without requiring a new shell', async () => {
  let peer;
  class Peer {
    constructor() {
      peer = this;
      this.direct = [];
      this.dc = {readyState: 'open', send: data => this.direct.push(Buffer.from(data).toString())};
    }
    createDataChannel() { return this.dc; }
    async createOffer() { return {sdp: 'offer'}; }
    async setLocalDescription(offer) {
      this.localDescription = offer;
      this.iceGatheringState = 'complete';
    }
    async setRemoteDescription() {}
    async getStats() { return new Map(); }
  }
  const ctx = setup(Peer);
  const first = ctx.open('first');
  ctx.connect(first);
  await new Promise(resolve => setImmediate(resolve));
  peer.dc.onopen();
  assert.match(ctx.ui.termInfo.textContent, /直连/);
  fill(ctx, 'pwd');
  assert.deepEqual(peer.direct, ['pwd']);
  peer.dc.onclose();
  assert.match(ctx.ui.termInfo.textContent, /中转/);
  assert.equal(ctx.ui.termReopen.hidden, true);
  fill(ctx, 'ls');
  assert.equal(Buffer.from(first.sent.at(-1).data, 'base64').toString(), 'ls');
});

test('bundled xterm emits preset text without Enter in both paste modes', async () => {
  const vendor = fs.readFileSync(path.join(__dirname, '..', 'vendor', 'xterm.js'), 'utf8');
  const module = {exports: {}};
  const browser = {
    module, exports: module.exports, self: {}, console,
    queueMicrotask, setTimeout, clearTimeout, setInterval, clearInterval, performance,
    navigator: {userAgent: 'Node test', platform: 'Linux', appVersion: '', language: 'en'},
    document: {createElement: () => ({getContext: () => ({})})},
    devicePixelRatio: 1
  };
  browser.window = browser.self = browser;
  vm.runInNewContext(vendor, browser);
  const term = new module.exports.Terminal();
  // Stub the textarea that xterm normally creates when attached to a renderer.
  term._core.textarea = {value: ''};
  const data = [];
  term.onData(text => data.push(text));
  term.paste('git status --short');
  assert.deepEqual(data.splice(0), ['git status --short']);
  await new Promise(resolve => term.write('\x1b[?2004h', resolve));
  term.paste('pwd');
  assert.deepEqual(data, ['\x1b[200~pwd\x1b[201~']);
  term.dispose();
});
