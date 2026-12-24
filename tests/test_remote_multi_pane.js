'use strict';
// Multi-pane core: two Pane instances must not leak mode/input/audio/
// disconnect-recovery state into each other, and DOM lookups stay scoped
// to each pane's root even though element ids repeat across panes.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

const remoteJs = fs.readFileSync(path.join(__dirname, '..', 'remote.js'), 'utf8');

function makeEl(id) {
  const classes = new Set();
  const el = {
    id: id || '', tagName: 'DIV', children: [], style: {}, dataset: {},
    textContent: '', innerHTML: '', value: '', title: '', className: '',
    videoWidth: 1920, videoHeight: 1080, muted: false,
    classList: {
      add: c => classes.add(c), remove: c => classes.delete(c),
      toggle: (c, force) => { if (force === undefined) force = !classes.has(c); force ? classes.add(c) : classes.delete(c); },
      contains: c => classes.has(c),
    },
    addEventListener() {}, removeEventListener() {},
    appendChild(child) { el.children.push(child); return child; },
    querySelector() { return null; },
    querySelectorAll() { return []; },
    getBoundingClientRect() { return {left: 0, top: 0, width: 800, height: 450}; },
    focus() {}, setAttribute() {}, click() {},
  };
  return el;
}

function makeRoot(host) {
  const els = {};
  for (const id of ['remoteHost', 'remoteVideo', 'remoteWrap', 'remoteInfo',
    'remoteHud', 'remoteCc', 'remoteCcBtn', 'remoteIme', 'ccAudioVol']) {
    els[id] = makeEl(id);
  }
  els.remoteHost.value = host;
  els.ccAudioVol.value = '80';
  const root = makeEl('root');
  root.querySelector = sel => (sel.startsWith('#') ? (els[sel.slice(1)] || null) : null);
  root.querySelectorAll = () => [];
  return {root, els};
}

function makeHarness() {
  const winListeners = {};
  const timers = [];
  const store = new Map();
  const sandbox = {
    console, Math, Date, JSON, Set, Map, Promise, parseInt, parseFloat,
    performance: {now: () => 1000},
    setTimeout(fn, ms) { const t = {fn, ms, cleared: false}; timers.push(t); return t; },
    clearTimeout(t) { if (t) t.cleared = true; },
    setInterval: () => 0, clearInterval: () => {},
    localStorage: {
      getItem: k => (store.has(k) ? store.get(k) : null),
      setItem: (k, v) => store.set(k, String(v)),
      removeItem: k => store.delete(k),
    },
    navigator: {maxTouchPoints: 0},
    document: {
      hidden: false, activeElement: null,
      getElementById: () => null,
      querySelectorAll: () => [],
      createElement: tag => makeEl(''),
      addEventListener() {}, removeEventListener() {},
    },
    $: () => null,
    toast: () => {},
    api: async () => ({ok: true}),
    addEventListener(type, fn) { (winListeners[type] = winListeners[type] || []).push(fn); },
    removeEventListener(type, fn) {
      const arr = winListeners[type] || [];
      const i = arr.indexOf(fn); if (i >= 0) arr.splice(i, 1);
    },
    atob: s => Buffer.from(s, 'base64').toString('binary'),
  };
  sandbox.window = sandbox;
  sandbox.globalThis = sandbox;
  const ctx = vm.createContext(sandbox);
  vm.runInContext(remoteJs, ctx, {filename: 'remote.js'});
  return {
    ctx, sandbox, winListeners,
    flushTimers() {
      let guard = 0;
      while (timers.length && guard++ < 100) {
        const t = timers.shift();
        if (!t.cleared) t.fn();
      }
    },
    keydown(code, key) {
      const e = {code, key, preventDefault() {}, stopPropagation() {}};
      for (const fn of [...(winListeners.keydown || [])]) fn(e);
    },
  };
}

function fakeSession(host, mode) {
  return {
    session_id: 'sid-' + host, host, gen: 1, mode,
    modeConfirmed: true, modeVersion: 1, capability: mode,
    queue: [], releaseQueue: [], heldKeys: new Set(), heldButtons: new Map(),
    comboTimers: new Set(), real_w: 1920, real_h: 1080, chanTxt: '直连',
    p2pActive: true, p2pDc: {readyState: 'open', send() {}},
    p2pAttempt: 0, p2pEverActive: true, p2pReconnectGen: 0,
    p2pReconnectTimer: null, monitorIndex: 0, privacyOn: false,
  };
}

async function main() {
  const h = makeHarness();
  const a = makeRoot('lenovo'), b = makeRoot('macbook');
  const events = [];
  const paneA = h.ctx.createRemotePane({id: 'A', root: a.root, focused: true,
    onEvent: (type, detail) => events.push(['A', type, detail])});
  const paneB = h.ctx.createRemotePane({id: 'B', root: b.root, focused: false,
    onEvent: (type, detail) => events.push(['B', type, detail])});
  const manager = h.ctx.createRemotePaneManager();
  manager.add(paneA); manager.add(paneB);
  assert.equal(manager.focused().id, 'A', 'manager keeps A focused');

  paneA.remote = fakeSession('lenovo', 'control');
  paneB.remote = fakeSession('macbook', 'control');

  // 1. DOM scoping: status text lands only in the owning pane.
  paneA.remoteStatus('hello A');
  assert.equal(a.els.remoteInfo.textContent, 'hello A');
  assert.notEqual(b.els.remoteInfo.textContent, 'hello A', 'status must not leak to B');

  // 2. Mode isolation + fail-closed per pane.
  paneA.remoteApplyServerMode(paneA.remote, 'watch', 2);
  assert.equal(paneA.getMode(), 'watch');
  assert.equal(paneA.isInputBlocked(), true);
  assert.equal(paneB.getMode(), 'control', 'B mode unaffected by A watch');
  assert.equal(paneB.isInputBlocked(), false);
  paneB.remote.modeConfirmed = false; // server has not confirmed B yet
  assert.equal(paneB.isInputBlocked(), true, 'B fail-closed while unconfirmed');
  paneA.remoteApplyServerMode(paneA.remote, 'control', 3);
  assert.equal(paneA.isInputBlocked(), false, 'A confirmed control opens');
  assert.equal(paneB.isInputBlocked(), true, 'B still fail-closed');
  paneB.remoteApplyServerMode(paneB.remote, 'control', 2);
  assert.equal(paneB.isInputBlocked(), false);

  // 3. Keyboard only enters the focused pane; focus switch reroutes.
  const queuedA = [], queuedB = [];
  paneA.remoteQueue = ev => queuedA.push(ev);
  paneB.remoteQueue = ev => queuedB.push(ev);
  h.keydown('KeyA', 'a');
  assert.equal(queuedA.length, 1, 'focused pane A receives key');
  assert.equal(queuedB.length, 0, 'unfocused pane B receives nothing');
  manager.focus('B');
  assert.equal(paneA.isFocused(), false);
  assert.equal(paneB.isFocused(), true);
  h.keydown('KeyB', 'b');
  assert.equal(queuedA.length, 1, 'A no longer receives keys');
  assert.equal(queuedB.length, 1, 'B receives keys after focus switch');

  // 4. Audio only plays from the focused pane.
  let buffers = 0;
  const fakeCtx = {
    currentTime: 0,
    createBuffer: (ch, n) => { buffers++; return {duration: n / 24000, getChannelData: () => new Float32Array(n)}; },
    createBufferSource: () => ({connect() {}, start() {}}),
  };
  paneA.remoteAudioCtx = fakeCtx; paneA.remoteGain = {gain: {value: 0.8}};
  paneB.remoteAudioCtx = fakeCtx; paneB.remoteGain = {gain: {value: 0.8}};
  const frame = {d: Buffer.from([0x11, 0x22]).toString('base64'), n: 4, sr: 24000};
  paneA.remotePlayAdpcm(frame); // A unfocused now
  assert.equal(buffers, 0, 'unfocused pane audio is dropped');
  paneB.remotePlayAdpcm(frame);
  assert.equal(buffers, 1, 'focused pane audio plays');

  // 5. Disconnect recovery isolation: A schedules/dedups its own reconnect,
  //    B's session and counters stay untouched.
  let triesA = 0, triesB = 0;
  paneA.remoteTryP2p = () => { triesA++; };
  paneB.remoteTryP2p = () => { triesB++; };
  paneA.remoteScheduleP2pReconnect(paneA.remote, 'test');
  paneA.remoteScheduleP2pReconnect(paneA.remote, 'test');
  h.flushTimers();
  assert.equal(triesA, 1, 'A reconnect fires once (dedup)');
  assert.equal(triesB, 0, 'B never reconnects for A');
  assert.equal(paneB.remote.p2pAttempt, 0, 'B attempt counter untouched');
  assert.ok(events.some(([id, type]) => id === 'A' && type === 'reconnecting'),
    'A reconnecting event emitted with pane id');
  assert.ok(!events.some(([id, type]) => id === 'B' && type === 'reconnecting'),
    'no B reconnecting event');

  // 6. Destroying B leaves A fully functional.
  await paneB.destroy();
  assert.equal(paneB.remote, null, 'B session stopped on destroy');
  assert.ok(paneA.remote, 'A session survives B destroy');
  manager.focus('A');
  h.keydown('KeyC', 'c');
  assert.equal(queuedA.length, 2, 'A still receives keys after B destroy');
  assert.equal(queuedB.length, 1, 'destroyed B receives nothing more');

  // 7. Legacy default pane still exposed as globals (single-pane compat).
  assert.equal(typeof h.ctx.remoteStart, 'function');
  assert.equal(typeof h.ctx.createRemotePane, 'function');
  assert.equal(h.ctx.defaultRemotePane.id, 'default');

  console.log('test_remote_multi_pane: all checks passed');
}

main().catch(e => { console.error(e); process.exitCode = 1; });
