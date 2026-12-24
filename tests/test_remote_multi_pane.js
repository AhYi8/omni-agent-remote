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
    listeners: {},
    addEventListener(type, fn) { (el.listeners[type] = el.listeners[type] || []).push(fn); },
    removeEventListener(type, fn) {
      const arr = el.listeners[type] || [];
      const i = arr.indexOf(fn); if (i >= 0) arr.splice(i, 1);
    },
    dispatch(type, ev) {
      ev = Object.assign({preventDefault() {}, stopPropagation() {}}, ev || {});
      for (const fn of [...(el.listeners[type] || [])]) fn(ev);
      return ev;
    },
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
  const observers = [];
  let perfNow = 1000;
  const store = new Map();
  const sandbox = {
    console, Math, Date, JSON, Set, Map, Promise, parseInt, parseFloat,
    performance: {now: () => perfNow},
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
    MutationObserver: class {
      constructor(cb) { this.cb = cb; this.disconnected = false; observers.push(this); }
      observe() {}
      disconnect() { this.disconnected = true; }
    },
  };
  sandbox.window = sandbox;
  sandbox.globalThis = sandbox;
  const ctx = vm.createContext(sandbox);
  vm.runInContext(remoteJs, ctx, {filename: 'remote.js'});
  return {
    ctx, sandbox, winListeners, observers,
    advance(ms) { perfNow += ms; },
    dispatchWindow(type, ev) {
      ev = Object.assign({preventDefault() {}, stopPropagation() {}}, ev || {});
      for (const fn of [...(winListeners[type] || [])]) fn(ev);
    },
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

  // 6. Focus loss releases held key/mouse state and mutes audio (item 6).
  const sentB = [];
  paneB.remote.p2pDc = {readyState: 'open', send: m => sentB.push(JSON.parse(m))};
  paneB.remote.heldKeys = new Set(['Shift']);
  paneB.remote.heldButtons = new Map([['left', {nx: 0.5, ny: 0.5}]]);
  paneB.remote.queue = [{type: 'key_down', key: 'x'}, {type: 'key_up', key: 'a'}];
  paneB.remoteGain.gain.value = 0.8;
  b.els.remoteVideo.muted = false;
  manager.focus('A');
  assert.equal(paneB.remote.heldKeys.size, 0, 'held keys cleared on focus loss');
  assert.equal(paneB.remote.heldButtons.size, 0, 'held buttons cleared on focus loss');
  const released = sentB.flatMap(m => m.events || m);
  assert.ok(released.some(e => e.type === 'key_up' && e.key === 'Shift'),
    'key_up release sent for held Shift');
  assert.ok(released.some(e => e.type === 'up' && e.button === 'left'),
    'mouse up release sent for held button');
  assert.ok(released.some(e => e.type === 'key_up' && e.key === 'a'),
    'queued release event preserved');
  assert.ok(!released.some(e => e.type === 'key_down'),
    'queued normal input dropped on focus loss');
  assert.equal(paneB.remoteGain.gain.value, 0, 'audio gain muted on focus loss');
  assert.equal(b.els.remoteVideo.muted, true, 'video muted on focus loss');

  // 7. Non-focused pane pointer input never reaches remote; first
  //    pointer-down only takes focus (click consumed), later input flows.
  const qB0 = queuedB.length;
  b.els.remoteVideo.dispatch('mousemove', {clientX: 100, clientY: 100});
  b.els.remoteVideo.dispatch('wheel', {clientX: 100, clientY: 100, deltaY: 120, deltaX: 0, deltaMode: 0});
  assert.equal(queuedB.length, qB0, 'unfocused mouse/wheel not sent');
  assert.equal(manager.focused().id, 'A', 'hover/wheel does not steal focus');
  b.els.remoteVideo.dispatch('mousedown', {clientX: 100, clientY: 100, button: 0});
  assert.equal(manager.focused().id, 'B', 'first pointer-down focuses B');
  assert.equal(queuedB.length, qB0, 'focus-claim click not sent to remote');
  h.dispatchWindow('mouseup', {clientX: 100, clientY: 100, button: 0});
  assert.equal(queuedB.length, qB0, 'paired mouseup of focus click not sent');
  b.els.remoteVideo.dispatch('mousedown', {clientX: 100, clientY: 100, button: 0});
  assert.equal(queuedB.at(-1).type, 'down', 'focused pane mousedown sent');
  h.dispatchWindow('mouseup', {clientX: 100, clientY: 100, button: 0});
  assert.equal(queuedB.at(-1).type, 'up', 'focused pane mouseup sent');
  b.els.remoteVideo.dispatch('wheel', {clientX: 100, clientY: 100, deltaY: 120, deltaX: 0, deltaMode: 0});
  assert.equal(queuedB.at(-1).type, 'wheel', 'focused pane wheel sent');
  h.advance(50);
  b.els.remoteVideo.dispatch('mousemove', {clientX: 120, clientY: 100});
  assert.equal(queuedB.at(-1).type, 'move', 'focused pane mousemove sent');

  // Touch: first touch on unfocused A only focuses; whole gesture swallowed.
  const qA0 = queuedA.length;
  const touch = (x, y) => ({clientX: x, clientY: y});
  a.els.remoteVideo.dispatch('touchstart', {touches: [touch(100, 100)]});
  assert.equal(manager.focused().id, 'A', 'first touch focuses A');
  a.els.remoteVideo.dispatch('touchmove', {touches: [touch(140, 100)]});
  a.els.remoteVideo.dispatch('touchend', {touches: []});
  assert.equal(queuedA.length, qA0, 'focus-claim touch gesture not sent');
  a.els.remoteVideo.dispatch('touchstart', {touches: [touch(100, 100)]});
  a.els.remoteVideo.dispatch('touchend', {touches: []});
  assert.ok(queuedA.slice(qA0).some(e => e.type === 'down') &&
            queuedA.slice(qA0).some(e => e.type === 'up'),
    'focused pane tap sent after focus');

  // 8. Destroying B leaves A fully functional; destroy cleans up
  //    element listeners, MutationObserver and media tracks, and the
  //    pane cannot be revived by connect/reconnect.
  let tracksStopped = 0;
  const fakeTrack = () => ({stop() { tracksStopped++; }});
  b.els.remoteVideo.srcObject = {getTracks: () => [fakeTrack(), fakeTrack()]};
  paneB.remote.p2pStream = {getTracks: () => [fakeTrack()]};
  assert.ok((b.els.remoteVideo.listeners.mousedown || []).length > 0,
    'B video has element listeners before destroy');
  assert.equal(h.observers.length, 2, 'one MutationObserver per pane');
  await paneB.destroy();
  assert.equal(paneB.remote, null, 'B session stopped on destroy');
  assert.ok(paneA.remote, 'A session survives B destroy');
  assert.equal(tracksStopped, 3, 'all media tracks stopped on destroy');
  assert.equal(h.observers[1].disconnected, true, 'B observer disconnected');
  assert.equal(h.observers[0].disconnected, false, 'A observer untouched');
  for (const type of ['mousedown', 'mousemove', 'wheel', 'touchstart', 'touchend'])
    assert.equal((b.els.remoteVideo.listeners[type] || []).length, 0,
      'B ' + type + ' listener removed on destroy');
  const qB1 = queuedB.length;
  b.els.remoteVideo.dispatch('mousedown', {clientX: 1, clientY: 1, button: 0});
  assert.equal(queuedB.length, qB1, 'destroyed pane sends nothing');
  await assert.rejects(paneB.connect('macbook'), /destroyed/,
    'connect after destroy rejects');
  await paneB.remoteStart('control', {host: 'macbook'});
  assert.equal(paneB.remote, null, 'remoteStart after destroy does not revive');
  paneB.remoteScheduleP2pReconnect(fakeSession('macbook', 'control'), 'test');
  h.flushTimers();
  assert.equal(paneB.remote, null, 'reconnect after destroy does not revive');
  manager.focus('A');
  const qA1 = queuedA.length;
  h.keydown('KeyC', 'c');
  assert.equal(queuedA.length, qA1 + 1, 'A still receives keys after B destroy');
  assert.equal(queuedB.length, qB1, 'destroyed B receives nothing more');

  // 9. Legacy default pane still exposed as globals (single-pane compat).
  assert.equal(typeof h.ctx.remoteStart, 'function');
  assert.equal(typeof h.ctx.createRemotePane, 'function');
  assert.equal(h.ctx.defaultRemotePane.id, 'default');

  // 10. Manager rejects duplicate host by default; explicit opt-in allows.
  {
    const h3 = makeHarness();
    const m3 = h3.ctx.createRemotePaneManager();
    const r1 = makeRoot('lenovo'), r2 = makeRoot('lenovo'), r3 = makeRoot('lenovo');
    m3.add(h3.ctx.createRemotePane({id: 'P1', root: r1.root, host: 'lenovo', focused: true}));
    assert.throws(
      () => m3.add(h3.ctx.createRemotePane({id: 'P2', root: r2.root, host: 'lenovo', focused: false})),
      /duplicate host pane: lenovo/, 'same host rejected by default');
    const p3 = h3.ctx.createRemotePane({id: 'P3', root: r3.root, host: 'lenovo', focused: false});
    m3.add(p3, {allowDuplicateHost: true});
    assert.equal(m3.list().length, 2, 'per-add opt-in allows duplicate host');
    const m4 = h3.ctx.createRemotePaneManager({allowDuplicateHost: true});
    const r4 = makeRoot('lenovo'), r5 = makeRoot('lenovo');
    m4.add(h3.ctx.createRemotePane({id: 'Q1', root: r4.root, host: 'lenovo', focused: true}));
    m4.add(h3.ctx.createRemotePane({id: 'Q2', root: r5.root, host: 'lenovo', focused: false}));
    assert.equal(m4.list().length, 2, 'manager-level opt-in allows duplicate host');
  }

  // 11. Resize syncs each pane's own mobile UI, not the default pane's.
  {
    const h2 = makeHarness();
    const ra = makeRoot('lenovo'), rb = makeRoot('macbook');
    const pa = h2.ctx.createRemotePane({id: 'RA', root: ra.root, focused: true});
    const pb = h2.ctx.createRemotePane({id: 'RB', root: rb.root, focused: false});
    const m2 = h2.ctx.createRemotePaneManager();
    m2.add(pa); m2.add(pb);
    const beforeA = ra.els.remoteWrap.children.length;
    const beforeB = rb.els.remoteWrap.children.length;
    h2.dispatchWindow('resize', {});
    assert.ok(ra.els.remoteWrap.children.length > beforeA,
      'resize syncs pane A own UI');
    assert.ok(rb.els.remoteWrap.children.length > beforeB,
      'resize syncs pane B own UI (not default pane)');
  }

  // 12. setMode with unchanged intent but unconfirmed mode resends the
  //     server confirmation request; once confirmed it does not resend.
  {
    const h4 = makeHarness();
    const r = makeRoot('lenovo');
    const calls = [];
    const pane = h4.ctx.createRemotePane({id: 'M', root: r.root, focused: true,
      api: async (url, body) => {
        calls.push([url, body]);
        return {mode: 'control', mode_version: 5, capability: 'control'};
      }});
    pane.remote = fakeSession('lenovo', 'control');
    pane.remote.modeConfirmed = false;
    pane.remote.modeVersion = -1;
    assert.equal(pane.isInputBlocked(), true, 'unconfirmed control fail-closed');
    pane.setMode('control'); // prev === next, but unconfirmed
    assert.equal(calls.length, 1, 'confirmation request resent');
    assert.equal(calls[0][0], '/admin/api/remote/mode');
    assert.equal(calls[0][1].mode, 'control');
    await Promise.resolve(); await Promise.resolve(); await Promise.resolve();
    assert.equal(pane.isInputBlocked(), false, 'confirmed after resend');
    pane.setMode('control');
    assert.equal(calls.length, 1, 'no resend once confirmed');
  }

  console.log('test_remote_multi_pane: all checks passed');
}

main().catch(e => { console.error(e); process.exitCode = 1; });
