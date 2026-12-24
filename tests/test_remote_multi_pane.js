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
  root.querySelectorAll = sel => (sel === '*' ? Object.values(els) : []);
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
  paneB.remote.whepStream = {getTracks: () => [fakeTrack()]};
  const dynBtn = makeEl('dynBtn');
  dynBtn.onclick = () => {};
  b.els.remoteWrap.appendChild(dynBtn);
  b.els.remoteVideo.onclick = () => {};
  b.els.remoteCcBtn.onmousedown = () => {};
  a.els.remoteVideo.onclick = () => {};
  assert.ok((b.els.remoteVideo.listeners.mousedown || []).length > 0,
    'B video has element listeners before destroy');
  assert.equal(h.observers.length, 2, 'one MutationObserver per pane');
  await paneB.destroy();
  assert.equal(paneB.remote, null, 'B session stopped on destroy');
  assert.ok(paneA.remote, 'A session survives B destroy');
  assert.equal(tracksStopped, 4,
    'video + p2pStream + whepStream tracks all stopped on destroy');
  assert.equal(b.els.remoteVideo.onclick, null,
    'element onclick handler cleared on destroy');
  assert.equal(b.els.remoteCcBtn.onmousedown, null,
    'element onmousedown handler cleared on destroy');
  assert.equal(dynBtn.onclick, null,
    'dynamically created child onclick cleared on destroy');
  assert.equal(typeof a.els.remoteVideo.onclick, 'function',
    'other pane on* handlers untouched by destroy');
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
  assert.equal(h.ctx.defaultRemotePane.id, 'pane-0');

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
    const midA = ra.els.remoteWrap.children.length;
    const midB = rb.els.remoteWrap.children.length;
    h2.dispatchWindow('orientationchange', {});
    assert.ok(ra.els.remoteWrap.children.length > midA,
      'orientationchange syncs pane A own UI');
    assert.ok(rb.els.remoteWrap.children.length > midB,
      'orientationchange syncs pane B own UI (not default pane)');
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

  // 13. Duplicate host is re-checked at connect/remoteStart time:
  //     panes added with empty host, then both connect the same host;
  //     changing host onto another pane's host is also rejected, with
  //     no session created and host intent untouched.
  {
    const h5 = makeHarness();
    const r1 = makeRoot(''), r2 = makeRoot('');
    const starts1 = [], starts2 = [];
    const pendingApi = starts => async (url, body) => {
      if (url === '/admin/api/remote/start') {
        starts.push(body);
        return new Promise(() => {}); // session creation stays in flight
      }
      return {ok: true};
    };
    const p1 = h5.ctx.createRemotePane({id: 'D1', root: r1.root,
      focused: true, api: pendingApi(starts1)});
    const p2 = h5.ctx.createRemotePane({id: 'D2', root: r2.root,
      focused: false, api: pendingApi(starts2)});
    const m5 = h5.ctx.createRemotePaneManager();
    m5.add(p1); m5.add(p2); // empty host at add time: allowed
    p1.connect('lenovo'); // claims lenovo, start in flight
    await Promise.resolve(); await Promise.resolve(); await Promise.resolve();
    assert.equal(starts1.length, 1, 'first pane connect creates session');
    await assert.rejects(p2.connect('lenovo'), /duplicate host pane: lenovo/,
      'second pane connect same host rejected');
    assert.equal(starts2.length, 0, 'rejected connect creates no session');
    assert.equal(p2.getHost(), '', 'rejected connect leaves host intent empty');
    assert.equal(r2.els.remoteHost.value, '',
      'rejected connect leaves selector untouched');
    await assert.rejects(
      p2.remoteStart('control', {host: 'lenovo'}),
      /duplicate host pane: lenovo/,
      'direct remoteStart same host rejected via manager check');
    assert.equal(starts2.length, 0, 'rejected remoteStart creates no session');
    p2.connect('macbook');
    await Promise.resolve(); await Promise.resolve(); await Promise.resolve();
    assert.equal(starts2.length, 1, 'different host connect proceeds');
    assert.equal(p2.getHost(), 'macbook');
    await assert.rejects(p2.connect('lenovo'), /duplicate host pane: lenovo/,
      'changing host onto duplicate rejected');
    assert.equal(p2.getHost(), 'macbook',
      'rejected host change keeps previous host intent');
    assert.equal(starts2.length, 1, 'rejected host change creates no session');
    // Explicit opt-in still allows duplicate connect.
    const h5b = makeHarness();
    const ra = makeRoot(''), rb = makeRoot('');
    const sa = [], sb = [];
    const m5b = h5b.ctx.createRemotePaneManager({allowDuplicateHost: true});
    const pa = h5b.ctx.createRemotePane({id: 'E1', root: ra.root,
      focused: true, api: pendingApi(sa)});
    const pb = h5b.ctx.createRemotePane({id: 'E2', root: rb.root,
      focused: false, api: pendingApi(sb)});
    m5b.add(pa); m5b.add(pb);
    pa.connect('lenovo'); pb.connect('lenovo');
    await Promise.resolve(); await Promise.resolve(); await Promise.resolve();
    assert.equal(sa.length + sb.length, 2,
      'allowDuplicateHost opt-in permits duplicate connect');
  }

  // 14. Destroy during in-flight remoteStart: late start response must
  //     not revive the pane, must stop the just-created server
  //     session, and must not send input.
  {
    const h6 = makeHarness();
    const r = makeRoot('lenovo');
    const calls = [];
    let resolveStart = null;
    const events6 = [];
    const pane = h6.ctx.createRemotePane({id: 'R', root: r.root,
      focused: true,
      onEvent: (type, detail) => events6.push(type),
      api: async (url, body) => {
        calls.push([url, body]);
        if (url === '/admin/api/remote/start')
          return new Promise(res => { resolveStart = res; });
        return {ok: true};
      }});
    const connecting = pane.connect('lenovo');
    await Promise.resolve(); await Promise.resolve(); await Promise.resolve();
    assert.ok(resolveStart, 'start request in flight');
    await pane.destroy();
    assert.equal(pane.isDestroyed(), true);
    resolveStart({session_id: 'sid-late', host: 'lenovo', mode: 'control',
      mode_version: 1, capability: 'control', channel: 'direct'});
    await connecting;
    await Promise.resolve();
    assert.equal(pane.remote, null, 'late start response does not revive pane');
    assert.equal(pane.getState().connected, false, 'no session residue');
    assert.ok(calls.some(([url, body]) =>
      url === '/admin/api/remote/stop' && body.session_id === 'sid-late'),
      'just-created server session stopped after destroy race');
    assert.ok(!events6.includes('connected'),
      'no connected event from late response');
    pane.remoteQueue({type: 'down', button: 'left', nx: 0.5, ny: 0.5});
    await Promise.resolve();
    assert.ok(!calls.some(([url]) => url === '/admin/api/remote/input'),
      'destroyed pane sends no input after late response');
  }

  // 15. Focus-claim mouse swallow pairs by button and expires: other
  //     buttons' mouseup flows normally, and after the swallow window
  //     a legit mouseup for the same button is not eaten.
  {
    const h7 = makeHarness();
    const ra = makeRoot('lenovo'), rb = makeRoot('macbook');
    const pa = h7.ctx.createRemotePane({id: 'FA', root: ra.root, focused: true});
    const pb = h7.ctx.createRemotePane({id: 'FB', root: rb.root, focused: false});
    const m7 = h7.ctx.createRemotePaneManager();
    m7.add(pa); m7.add(pb);
    pa.remote = fakeSession('lenovo', 'control');
    pb.remote = fakeSession('macbook', 'control');
    const queued = [];
    pb.remoteQueue = ev => queued.push(ev);
    rb.els.remoteVideo.dispatch('mousedown',
      {clientX: 100, clientY: 100, button: 0}); // focus claim, left
    assert.equal(m7.focused().id, 'FB', 'focus claim focuses B');
    assert.equal(queued.length, 0, 'focus-claim mousedown not sent');
    rb.els.remoteVideo.dispatch('mousedown',
      {clientX: 100, clientY: 100, button: 2}); // right, now focused
    assert.deepEqual(queued.map(e => [e.type, e.button]),
      [['down', 'right']], 'right mousedown sent after focus');
    h7.dispatchWindow('mouseup', {clientX: 100, clientY: 100, button: 2});
    assert.deepEqual(queued.map(e => [e.type, e.button]),
      [['down', 'right'], ['up', 'right']],
      'other button mouseup not swallowed');
    h7.dispatchWindow('mouseup', {clientX: 100, clientY: 100, button: 0});
    assert.equal(queued.length, 2,
      'paired left mouseup of focus claim swallowed');
    // Expiry: claim again, let the swallow window lapse, then the
    // same button's mouseup must flow.
    m7.focus('FA');
    rb.els.remoteVideo.dispatch('mousedown',
      {clientX: 100, clientY: 100, button: 0});
    assert.equal(m7.focused().id, 'FB', 'second focus claim focuses B');
    h7.flushTimers(); // swallow entry expires
    h7.dispatchWindow('mouseup', {clientX: 100, clientY: 100, button: 0});
    assert.equal(queued.at(-1).type, 'up',
      'mouseup after swallow expiry not eaten');
    assert.equal(queued.at(-1).button, 'left');
  }


  // 16. Host identity is trim + case-insensitive for same-host checks
  //     (manager add, connect-time, standalone injected checker), while
  //     display/intent keep the original entered value. A standalone
  //     pane without a manager and without an injected checker has no
  //     same-host guard at all.
  {
    const h8 = makeHarness();
    const m8 = h8.ctx.createRemotePaneManager();
    const r1 = makeRoot(' HostA '), r2 = makeRoot('hosta');
    m8.add(h8.ctx.createRemotePane({id: 'H1', root: r1.root,
      host: ' HostA ', focused: true}));
    assert.throws(
      () => m8.add(h8.ctx.createRemotePane({id: 'H2', root: r2.root,
        host: 'hosta', focused: false})),
      /duplicate host pane: hosta/,
      "' HostA ' vs 'hosta' duplicate at manager add");
    // Connect-time: empty at add, then claim with messy casing/spacing.
    const h8b = makeHarness();
    const ra = makeRoot(''), rb = makeRoot('');
    const sa = [], sb = [];
    const pendingApi = starts => async (url, body) => {
      if (url === '/admin/api/remote/start') {
        starts.push(body);
        return new Promise(() => {});
      }
      return {ok: true};
    };
    const pa = h8b.ctx.createRemotePane({id: 'H3', root: ra.root,
      focused: true, api: pendingApi(sa)});
    const pb = h8b.ctx.createRemotePane({id: 'H4', root: rb.root,
      focused: false, api: pendingApi(sb)});
    const m8b = h8b.ctx.createRemotePaneManager();
    m8b.add(pa); m8b.add(pb);
    pa.connect(' HostA ');
    await Promise.resolve(); await Promise.resolve(); await Promise.resolve();
    assert.equal(sa.length, 1, 'first pane connect proceeds');
    assert.equal(pa.getHost(), ' HostA ',
      'host intent keeps original entered value');
    await assert.rejects(pb.connect('hosta'), /duplicate host pane: hosta/,
      "'hosta' rejected against claimed ' HostA ' at connect time");
    assert.equal(sb.length, 0, 'rejected normalized duplicate: no session');
    assert.equal(pb.getHost(), '', 'rejected connect leaves intent empty');
    // Standalone pane + injected checker: checker sees the original
    // value and compares via pane.normalizeHost().
    const h8c = makeHarness();
    const rc = makeRoot('');
    const sc = [];
    const seen = [];
    let pc8;
    pc8 = h8c.ctx.createRemotePane({id: 'H5', root: rc.root,
      focused: true, api: pendingApi(sc),
      duplicateHostChecker: host => {
        seen.push(host);
        return pc8.normalizeHost(host) === 'hosta' ? {id: 'other'} : null;
      }});
    await assert.rejects(pc8.connect(' HostA '),
      /duplicate host pane:  HostA /,
      'standalone injected checker rejects normalized duplicate');
    assert.deepEqual(seen, [' HostA '],
      'checker receives original entered host');
    assert.equal(sc.length, 0, 'injected-checker rejection: no session');
    assert.equal(pc8.getHost(), '', 'intent untouched after rejection');
    pc8.connect('hostb');
    await Promise.resolve(); await Promise.resolve(); await Promise.resolve();
    assert.equal(sc.length, 1,
      'injected checker returning null lets connect proceed');
    // Standalone without manager/checker: no same-host guard (documented).
    const h8d = makeHarness();
    const rd = makeRoot(''), re = makeRoot('');
    const sd = [], se = [];
    const pd = h8d.ctx.createRemotePane({id: 'H6', root: rd.root,
      focused: true, api: pendingApi(sd)});
    const pe = h8d.ctx.createRemotePane({id: 'H7', root: re.root,
      focused: false, api: pendingApi(se)});
    pd.connect('hosta'); pe.connect(' HostA ');
    await Promise.resolve(); await Promise.resolve(); await Promise.resolve();
    assert.equal(sd.length + se.length, 2,
      'standalone panes without checker are not duplicate-guarded');
  }

  // 17. WHEP stale checks at every await: session switch while
  //     createOffer is in flight -> offer never posted; destroy while
  //     fetch is in flight -> answer never applied, pc closed, tracks
  //     stopped, no retry armed for the dead session.
  {
    const makeFakePcClass = (pcs, behavior) => class {
      constructor() {
        this.iceGatheringState = 'complete';
        this.localDescription = null;
        this.closed = false;
        this.setRemoteCalls = 0;
        pcs.push(this);
      }
      addTransceiver() {}
      createOffer() { return behavior.createOffer(this); }
      async setLocalDescription(offer) { this.localDescription = offer; }
      async setRemoteDescription() { this.setRemoteCalls++; }
      close() { this.closed = true; }
    };
    const whepSession = host => Object.assign(fakeSession(host, 'control'), {
      p2pActive: false, pc: null, reconnecting: false, failCount: 0,
      whep_url: 'https://whep/' + host, view_user: 'u', view_key: 'k',
      reconnectTimer: null,
    });
    // 17a. Switch session during createOffer: fetch must not fire.
    const h9 = makeHarness();
    const pcs9 = [];
    let resolveOffer = null;
    h9.sandbox.RTCPeerConnection = makeFakePcClass(pcs9, {
      createOffer: () => new Promise(res => { resolveOffer = res; }),
    });
    h9.sandbox.btoa = s => Buffer.from(s, 'binary').toString('base64');
    const fetchCalls9 = [];
    h9.sandbox.fetch = async (url, opts) => {
      fetchCalls9.push([url, opts]);
      return {ok: true, text: async () => 'answer-sdp'};
    };
    const r9 = makeRoot('hosta');
    const pane9 = h9.ctx.createRemotePane({id: 'W1', root: r9.root,
      focused: true});
    pane9.remote = whepSession('hosta');
    const connecting9 = pane9.remoteConnectWhep('');
    assert.equal(pcs9.length, 1, 'WHEP pc created');
    // Session switch while createOffer is still pending.
    const newSession = whepSession('hostb');
    newSession.gen = 2;
    pane9.remote = newSession;
    resolveOffer({type: 'offer', sdp: 'old-offer'});
    await connecting9;
    assert.equal(fetchCalls9.length, 0,
      'stale WHEP offer never posted after session switch');
    assert.equal(pcs9[0].closed, true, 'stale WHEP pc closed');
    assert.equal(pcs9[0].setRemoteCalls, 0, 'no answer applied to stale pc');
    assert.equal(pane9.remote, newSession, 'new session untouched');
    assert.equal(newSession.pc, null, 'new session pc slot untouched');
    // 17b. Destroy during fetch: answer not applied, pc closed.
    const h10 = makeHarness();
    const pcs10 = [];
    h10.sandbox.RTCPeerConnection = makeFakePcClass(pcs10, {
      createOffer: async () => ({type: 'offer', sdp: 'offer-sdp'}),
    });
    h10.sandbox.btoa = s => Buffer.from(s, 'binary').toString('base64');
    h10.sandbox.MediaStream = class {
      constructor(tracks) { this.tracks = tracks || []; }
      getTracks() { return this.tracks; }
    };
    let resolveFetch = null;
    const fetchCalls10 = [];
    h10.sandbox.fetch = (url, opts) => {
      fetchCalls10.push([url, opts]);
      return new Promise(res => { resolveFetch = res; });
    };
    const r10 = makeRoot('hosta');
    const pane10 = h10.ctx.createRemotePane({id: 'W2', root: r10.root,
      focused: true});
    const sess10 = whepSession('hosta');
    pane10.remote = sess10;
    const connecting10 = pane10.remoteConnectWhep('');
    // Let createOffer/setLocalDescription/ICE steps run to the fetch.
    for (let i = 0; i < 10 && !resolveFetch; i++)
      await Promise.resolve();
    assert.ok(resolveFetch, 'WHEP fetch in flight');
    assert.equal(fetchCalls10.length, 1, 'offer posted once');
    assert.equal(fetchCalls10[0][0], 'https://whep/hosta',
      'offer posted to the captured session whep_url');
    assert.equal(fetchCalls10[0][1].body, 'offer-sdp');
    // A track arrives, then the pane is destroyed mid-fetch.
    let trackStops = 0;
    const track = {stop() { trackStops++; }};
    const stream = {getTracks: () => [track]};
    r10.els.remoteVideo.play = async () => {};
    pcs10[0].ontrack({receiver: {}, streams: [stream], track});
    assert.equal(sess10.whepStream, stream, 'track attached before destroy');
    await pane10.destroy();
    assert.equal(pane10.isDestroyed(), true);
    resolveFetch({ok: true, text: async () => 'answer-sdp'});
    await connecting10;
    assert.equal(pcs10[0].setRemoteCalls, 0,
      'late WHEP answer not applied after destroy');
    assert.equal(pcs10[0].closed, true, 'WHEP pc closed after destroy race');
    assert.ok(trackStops >= 1, 'WHEP tracks stopped after destroy race');
    assert.equal(pane10.remote, null, 'destroyed pane stays disconnected');
    h10.flushTimers();
    assert.equal(fetchCalls10.length, 1,
      'no WHEP retry armed for destroyed pane');
  }


  // 18. Gateway pane_id contract: stable legal mapping, start payload
  //     carries it (replace only for orphan takeover), same cell
  //     reconnect reuses it, 409 device_conflict with a live in-page
  //     owner focuses that pane without replacing, an orphan session
  //     (owner absent or present-but-not-connected) is taken over
  //     with one replace=true retry, and session_limit gets a
  //     plain-language prompt.
  {
    const legal = /^[A-Za-z0-9_-]{1,64}$/;
    const h11 = makeHarness();
    assert.equal(h11.ctx.defaultRemotePane.getPaneId(), 'pane-0',
      'default pane has stable pane_id');
    const mk = (h, id, extra) => h.ctx.createRemotePane(Object.assign(
      {id, root: makeRoot('').root, focused: false}, extra || {}));
    assert.equal(mk(h11, 'cell-1').getPaneId(), 'cell-1',
      'clean layout id passes through');
    const messy1 = mk(h11, 'cell/1:甲').getPaneId();
    const messy2 = mk(makeHarness(), 'cell/1:甲').getPaneId();
    assert.ok(legal.test(messy1), 'mapped pane_id is legal: ' + messy1);
    assert.equal(messy1, messy2, 'mapping stable across instances');
    assert.notEqual(mk(h11, 'a/b').getPaneId(), mk(h11, 'a:b').getPaneId(),
      'ids sanitizing alike stay distinct via hash suffix');
    const longId = 'cell-' + 'x'.repeat(100) + '/甲';
    const longMapped = mk(h11, longId).getPaneId();
    assert.ok(legal.test(longMapped) && longMapped.length <= 64,
      'overlong id mapped within 64 chars');
    assert.equal(longMapped, mk(makeHarness(), longId).getPaneId(),
      'overlong mapping stable');
    assert.ok(legal.test(mk(h11, '甲乙丙').getPaneId()),
      'all-illegal id still maps to a legal pane_id');
    assert.equal(mk(h11, 'whatever', {pane_id: 'fixed/格'}).getPaneId(),
      mk(makeHarness(), 'other', {pane_id: 'fixed/格'}).getPaneId(),
      'explicit pane_id option is mapped stably too');

    // Start payload + same-cell reconnect reuses the same pane_id.
    const h12 = makeHarness();
    const starts12 = [];
    const pane12 = h12.ctx.createRemotePane({id: '格/7',
      root: makeRoot('').root, focused: true,
      api: async (url, body) => {
        if (url === '/admin/api/remote/start') {
          starts12.push(body);
          return new Promise(() => {}); // stays in flight
        }
        return {ok: true};
      }});
    pane12.connect('lenovo');
    await Promise.resolve(); await Promise.resolve(); await Promise.resolve();
    assert.equal(starts12.length, 1, 'start issued');
    assert.equal(starts12[0].pane_id, pane12.getPaneId(),
      'start payload carries stable pane_id');
    assert.ok(legal.test(starts12[0].pane_id), 'payload pane_id legal');
    assert.ok(!('replace' in starts12[0]), 'start never sends replace');
    await pane12.disconnect();
    pane12.connect('lenovo');
    await Promise.resolve(); await Promise.resolve(); await Promise.resolve();
    assert.equal(starts12.length, 2, 'reconnect issues a new start');
    assert.equal(starts12[1].pane_id, starts12[0].pane_id,
      'same cell reconnect reuses the same pane_id');

    // device_conflict: focus original pane, no replace, intent intact.
    // (Original pane's host intent is empty here so the local same-host
    // guard does not pre-empt the server 409 being simulated.)
    const h13 = makeHarness();
    const toasts13 = [];
    const starts13 = [];
    const conflictErr = new Error('device_conflict');
    conflictErr.code = 'device_conflict';
    conflictErr.existing_session_id = 'sid-existing';
    conflictErr.existing_pane_id = '格/1';
    const pOrig = h13.ctx.createRemotePane({id: '格/1',
      root: makeRoot('').root, focused: true});
    const rNew = makeRoot('');
    const pNew = h13.ctx.createRemotePane({id: '格/2', root: rNew.root,
      focused: false, toast: m => toasts13.push(m),
      api: async (url, body) => {
        if (url === '/admin/api/remote/start') {
          starts13.push(body);
          throw conflictErr;
        }
        return {ok: true};
      }});
    // Original pane really holds the conflicting session (host kept
    // different so the local same-host guard does not pre-empt the
    // server 409 being simulated; matched by session id).
    pOrig.remote = {host: 'otherhost', session_id: 'sid-existing'};
    const m13 = h13.ctx.createRemotePaneManager();
    m13.add(pOrig); m13.add(pNew);
    m13.focus('格/2');
    assert.equal(m13.focused().id, '格/2', 'new pane focused before connect');
    // Server reports the mapped pane_id of the original cell.
    conflictErr.existing_pane_id = pOrig.getPaneId();
    const result13 = await pNew.connect('lenovo');
    assert.equal(result13.ok, false, 'conflict connect reports failure');
    assert.equal(result13.code, 'device_conflict');
    assert.equal(result13.focusedExisting, true, 'original pane located');
    assert.equal(m13.focused().id, '格/1',
      'focus moved to the original pane');
    assert.equal(starts13.length, 1, 'exactly one start attempt');
    assert.ok(!('replace' in starts13[0]),
      'live-owner device_conflict does not auto-replace');
    assert.equal(pNew.remote, null, 'conflicting pane created no session');
    assert.equal(pNew.getHost(), '', 'host intent untouched by conflict');
    assert.equal(rNew.els.remoteHost.value, '',
      'host selector untouched by conflict');
    assert.ok(toasts13.some(m => m.includes('已在另一个窗格打开')),
      'plain-language conflict toast shown');

    // device_conflict via legacy api() shape: only the code text (and
    // a JSON fragment) survives in Error.message.
    const h13b = makeHarness();
    const starts13b = [];
    const p13b = h13b.ctx.createRemotePane({id: 'solo', focused: true,
      root: makeRoot('').root,
      api: async (url, body) => {
        if (url === '/admin/api/remote/start'){
          starts13b.push(body);
          throw new Error('{"code":"device_conflict",' +
            '"existing_session_id":"sid-x","existing_pane_id":"ghost-1"}');
        }
        return {ok: true};
      }});
    const result13b = await p13b.connect('lenovo');
    assert.equal(result13b.code, 'device_conflict',
      'conflict parsed from message JSON');
    assert.equal(result13b.existing_pane_id, 'ghost-1');
    assert.equal(result13b.focusedExisting, false,
      'orphan existing pane cannot be focused locally');
    assert.equal(starts13b.length, 2,
      'orphan conflict retried once for takeover');
    assert.ok(!('replace' in starts13b[0]), 'first start has no replace');
    assert.equal(starts13b[1].replace, true,
      'takeover retry sends replace=true');
    assert.equal(p13b.getHost(), '', 'failed takeover leaves intent intact');
    assert.equal(p13b.remote, null, 'failed takeover creates no session');

    // session_limit: plain-language prompt, intent intact.
    const h14 = makeHarness();
    const toasts14 = [];
    const r14 = makeRoot('');
    const limitErr = new Error('session_limit');
    limitErr.code = 'session_limit';
    limitErr.session_limit = 16;
    const p14 = h14.ctx.createRemotePane({id: '格/17', root: r14.root,
      focused: true, toast: m => toasts14.push(m),
      api: async url => {
        if (url === '/admin/api/remote/start') throw limitErr;
        return {ok: true};
      }});
    const result14 = await p14.connect('lenovo');
    assert.equal(result14.ok, false);
    assert.equal(result14.code, 'session_limit');
    assert.ok(toasts14.some(m => m.includes('16') && m.includes('上限')),
      'session_limit plain-language toast: ' + toasts14.join(' | '));
    assert.ok(r14.els.remoteInfo.textContent.includes('16'),
      'session_limit status mentions the limit');
    assert.equal(p14.getHost(), '', 'session_limit leaves intent intact');
    assert.equal(p14.remote, null, 'session_limit creates no session');
  }


  // 19. Low-risk follow-ups from the 923afa5 review:
  //     a) stale ontrack explicitly stops the arriving track (WHEP+P2P)
  //     b) WHEP stale checks at the remaining await stages
  //        (setLocalDescription / ICE gather / r.text() /
  //        setRemoteDescription), not only createOffer/fetch
  //     c) connect('   ') prompts to pick a computer and writes no
  //        whitespace into host intent or the selector
  //     d) the manager-installed duplicate checker takes precedence
  //        over an injected options.duplicateHostChecker
  {
    const flush = async n => {
      for (let i = 0; i < (n || 20); i++) await Promise.resolve();
    };
    const whepSession19 = host => Object.assign(
      fakeSession(host, 'control'), {
        p2pActive: false, pc: null, reconnecting: false, failCount: 0,
        whep_url: 'https://whep/' + host, view_user: 'u', view_key: 'k',
        reconnectTimer: null,
      });
    // Fake pc with per-stage behaviour hooks for the await tests.
    const fakePcClass19 = (pcs, behavior) => class {
      constructor() {
        this.iceGatheringState = behavior.iceGatheringState || 'complete';
        this.localDescription = null;
        this.closed = false;
        this.setLocalCalls = 0;
        this.setRemoteCalls = 0;
        pcs.push(this);
      }
      addTransceiver() {}
      createDataChannel() { return {readyState: 'connecting', send() {}}; }
      createOffer() {
        return behavior.createOffer
          ? behavior.createOffer(this)
          : Promise.resolve({type: 'offer', sdp: 'offer-sdp'});
      }
      setLocalDescription(offer) {
        this.setLocalCalls++;
        this.localDescription = offer;
        return behavior.setLocalDescription
          ? behavior.setLocalDescription(this) : Promise.resolve();
      }
      setRemoteDescription() {
        this.setRemoteCalls++;
        return behavior.setRemoteDescription
          ? behavior.setRemoteDescription(this) : Promise.resolve();
      }
      close() { this.closed = true; }
    };
    const whepPane19 = (behavior, fetchImpl) => {
      const h = makeHarness();
      const pcs = [];
      h.sandbox.RTCPeerConnection = fakePcClass19(pcs, behavior);
      h.sandbox.btoa = x => Buffer.from(x, 'binary').toString('base64');
      h.sandbox.MediaStream = class {
        constructor(tracks) { this.tracks = tracks || []; }
        getTracks() { return this.tracks; }
      };
      const fetchCalls = [];
      h.sandbox.fetch = (url, opts) => {
        fetchCalls.push([url, opts]);
        return fetchImpl
          ? fetchImpl(url, opts)
          : Promise.resolve({ok: true, text: async () => 'answer-sdp'});
      };
      const r = makeRoot('hosta');
      const pane = h.ctx.createRemotePane({id: 'W19', root: r.root,
        focused: true});
      const sess = whepSession19('hosta');
      pane.remote = sess;
      return {h, pcs, pane, sess, fetchCalls, r};
    };
    const switchSession19 = pane => {
      const next = whepSession19('hostb');
      next.gen = 2;
      pane.remote = next;
      return next;
    };

    // 19a. Stale WHEP ontrack: arriving track is stopped, not attached.
    {
      let resolveOffer;
      const w = whepPane19({
        createOffer: () => new Promise(res => { resolveOffer = res; }),
      });
      const connecting = w.pane.remoteConnectWhep('');
      assert.equal(w.pcs.length, 1, 'WHEP pc created (stale ontrack)');
      const next = switchSession19(w.pane);
      let stops = 0;
      const track = {stop() { stops++; }};
      w.pcs[0].ontrack({receiver: {}, streams: [{getTracks: () => [track]}],
        track});
      assert.equal(stops, 1, 'stale WHEP ontrack stops the track');
      assert.ok(!w.sess.whepStream, 'stale track not attached to old session');
      assert.ok(!next.whepStream, 'stale track not attached to new session');
      resolveOffer({type: 'offer', sdp: 'old-offer'});
      await connecting;
      assert.equal(w.fetchCalls.length, 0, 'stale WHEP offer never posted');
    }

    // 19a2. Stale P2P ontrack: arriving track is stopped, not attached.
    {
      const h = makeHarness();
      const pcs = [];
      let resolveOffer;
      h.sandbox.RTCPeerConnection = fakePcClass19(pcs, {
        createOffer: () => new Promise(res => { resolveOffer = res; }),
      });
      h.sandbox.MediaStream = class {
        constructor(tracks) { this.tracks = tracks || []; }
        getTracks() { return this.tracks; }
      };
      const pane = h.ctx.createRemotePane({id: 'P19',
        root: makeRoot('hosta').root, focused: true});
      const sess = fakeSession('hosta', 'control');
      sess.p2pConnecting = false;
      pane.remote = sess;
      const trying = pane.remoteTryP2p();
      assert.equal(pcs.length, 1, 'P2P pc created (stale ontrack)');
      assert.equal(typeof pcs[0].ontrack, 'function');
      const next = fakeSession('hostb', 'control');
      next.gen = 2;
      pane.remote = next;
      let stops = 0;
      const track = {stop() { stops++; }};
      pcs[0].ontrack({streams: [{getTracks: () => [track]}], track});
      assert.equal(stops, 1, 'stale P2P ontrack stops the track');
      assert.ok(!sess.p2pStream, 'stale P2P track not attached');
      resolveOffer({type: 'offer', sdp: 'old-offer'});
      await trying;
      assert.equal(pcs[0].closed, true, 'stale P2P pc closed');
    }

    // 19b1. Stale during setLocalDescription: offer never posted.
    {
      let resolveLocal;
      const w = whepPane19({
        setLocalDescription: () => new Promise(res => { resolveLocal = res; }),
      });
      const connecting = w.pane.remoteConnectWhep('');
      await flush();
      assert.equal(w.pcs[0].setLocalCalls, 1, 'setLocalDescription in flight');
      switchSession19(w.pane);
      resolveLocal();
      await connecting;
      assert.equal(w.fetchCalls.length, 0,
        'stale after setLocalDescription: offer never posted');
      assert.equal(w.pcs[0].closed, true,
        'stale after setLocalDescription: pc closed');
      assert.equal(w.pcs[0].setRemoteCalls, 0,
        'stale after setLocalDescription: no answer applied');
    }

    // 19b2. Stale during ICE gather: offer never posted once gather ends.
    {
      const w = whepPane19({iceGatheringState: 'gathering'});
      const connecting = w.pane.remoteConnectWhep('');
      await flush();
      assert.equal(w.fetchCalls.length, 0, 'ICE gather still pending');
      assert.equal(typeof w.pcs[0].onicegatheringstatechange, 'function');
      switchSession19(w.pane);
      w.pcs[0].iceGatheringState = 'complete';
      w.pcs[0].onicegatheringstatechange();
      await connecting;
      assert.equal(w.fetchCalls.length, 0,
        'stale after ICE gather: offer never posted');
      assert.equal(w.pcs[0].closed, true, 'stale after ICE gather: pc closed');
      assert.equal(w.pcs[0].setRemoteCalls, 0,
        'stale after ICE gather: no answer applied');
    }

    // 19b3. Stale during r.text(): answer never applied.
    {
      let resolveText;
      let textCalls = 0;
      const w = whepPane19({}, () => Promise.resolve({
        ok: true,
        text: () => { textCalls++;
          return new Promise(res => { resolveText = res; }); },
      }));
      const connecting = w.pane.remoteConnectWhep('');
      await flush();
      assert.equal(w.fetchCalls.length, 1, 'offer posted before r.text()');
      assert.equal(textCalls, 1, 'r.text() in flight');
      switchSession19(w.pane);
      resolveText('answer-sdp');
      await connecting;
      assert.equal(w.pcs[0].setRemoteCalls, 0,
        'stale during r.text(): answer not applied');
      assert.equal(w.pcs[0].closed, true, 'stale during r.text(): pc closed');
    }

    // 19b4. Stale during setRemoteDescription: attempt aborted after the
    //       await, pc closed and detached, new session untouched.
    {
      let resolveRemote;
      const w = whepPane19({
        setRemoteDescription: () =>
          new Promise(res => { resolveRemote = res; }),
      });
      const connecting = w.pane.remoteConnectWhep('');
      await flush();
      assert.equal(w.pcs[0].setRemoteCalls, 1,
        'setRemoteDescription in flight');
      const next = switchSession19(w.pane);
      resolveRemote();
      await connecting;
      assert.equal(w.pcs[0].closed, true,
        'stale during setRemoteDescription: pc closed');
      assert.equal(w.sess.pc, null,
        'stale during setRemoteDescription: pc detached from old session');
      assert.equal(next.pc, null, 'new session pc slot untouched');
      assert.equal(w.pane.remote, next, 'new session remains current');
    }

    // 19c. Blank host: prompt, no whitespace in intent/selector, no start.
    {
      const h = makeHarness();
      const toasts = [];
      const starts = [];
      const api = async (url, body) => {
        if (url === '/admin/api/remote/start') starts.push(body);
        return {ok: true};
      };
      const r1 = makeRoot('');
      const p1 = h.ctx.createRemotePane({id: 'B1', root: r1.root,
        focused: true, toast: m => toasts.push(m), api});
      await p1.connect('   ');
      assert.ok(toasts.some(m => m.includes('先选一台电脑')),
        'blank host prompts to pick a computer: ' + toasts.join(' | '));
      assert.equal(p1.getHost(), '', 'blank host not written into intent');
      assert.equal(r1.els.remoteHost.value, '',
        'blank host not written into selector');
      assert.equal(starts.length, 0, 'blank host creates no session');
      // Existing intent/selector survive a later blank connect.
      const r2 = makeRoot('hosta');
      const p2 = h.ctx.createRemotePane({id: 'B2', root: r2.root,
        host: 'hosta', focused: false, toast: m => toasts.push(m), api});
      await p2.connect('   ');
      assert.equal(p2.getHost(), 'hosta',
        'blank connect keeps previous host intent');
      assert.equal(r2.els.remoteHost.value, 'hosta',
        'blank connect keeps previous selector value');
      assert.equal(starts.length, 0, 'blank connect still creates no session');
    }

    // 19d. Manager checker wins over injected duplicateHostChecker:
    //      injected returning null cannot allow a manager duplicate, and
    //      injected returning a pane cannot block a manager-free host.
    {
      const h = makeHarness();
      const starts = [];
      const pendingApi = async (url, body) => {
        if (url === '/admin/api/remote/start') {
          starts.push(body);
          return new Promise(() => {});
        }
        return {ok: true};
      };
      const manager = h.ctx.createRemotePaneManager();
      const pa = h.ctx.createRemotePane({id: 'M1',
        root: makeRoot('hosta').root, host: 'hosta', focused: true,
        api: pendingApi});
      const injectedSeen = [];
      const pb = h.ctx.createRemotePane({id: 'M2',
        root: makeRoot('').root, focused: false, api: pendingApi,
        duplicateHostChecker: host => {
          injectedSeen.push(host);
          // Injected says: hosta is free, hostb is taken. The manager
          // knows the opposite; the manager must win both ways.
          return host === 'hostb' ? {id: 'injected-other'} : null;
        }});
      manager.add(pa);
      manager.add(pb);
      await assert.rejects(pb.connect('hosta'),
        /duplicate host pane: hosta/,
        'manager checker rejects duplicate despite injected null');
      assert.equal(starts.length, 0, 'manager rejection: no session');
      assert.equal(pb.getHost(), '', 'manager rejection leaves intent empty');
      pb.connect('hostb');
      await flush(5);
      assert.equal(starts.length, 1,
        'manager-free host proceeds despite injected duplicate');
      assert.equal(starts[0].host, 'hostb');
      assert.deepEqual(injectedSeen, [],
        'injected checker not consulted while manager checker installed');
    }
  }


  // 20. Integration: real gateway 409 bodies through the REAL admin
  //     api() error shape. The gateway error text is human Chinese
  //     without the code; code/existing_*/session_limit are separate
  //     fields. admin api() must attach them to the thrown error
  //     (message unchanged) or paneStartConflictInfo sees null and
  //     focus/orphan/limit/host-restore never trigger in production.
  {
    const adminHtml = fs.readFileSync(
      path.join(__dirname, '..', 'admin.html'), 'utf8');
    const apiMatch = adminHtml.match(
      /async function api\(path, body\)\{[\s\S]*?\n\}\nfunction showLogin/);
    assert.ok(apiMatch, 'admin api() extracted from admin.html');
    const apiSrc = apiMatch[0].replace(/\nfunction showLogin$/, '');
    const makeAdminApi = fetchImpl => new Function(
      'fetch', 'csrf', 'showLogin',
      apiSrc + '\nreturn api;')(fetchImpl, 'csrf-test', () => {});
    // Real gateway 409 bodies (gateway_http_admin.py remote/start).
    const conflictBody = existingPaneId => ({
      error: '设备「lenovo」已在另一个分屏中打开，同一台设备只能开' +
        '一个分屏；请先关闭那个分屏，或直接在原分屏里操作。',
      code: 'device_conflict', host: 'lenovo', device: 'lenovo',
      existing_session_id: 'sid-orig',
      existing_pane_id: existingPaneId,
    });
    const limitBody = {
      error: '同时打开的远程分屏已达上限 16 个，请先关闭不用的分屏。',
      code: 'session_limit', host: 'lenovo', device: 'lenovo',
      active_sessions: 16, session_limit: 16,
    };
    const fetch409 = (body, sent) => async (url, opts) => {
      if (sent) sent.push([url, opts]);
      return {status: 409, ok: false, json: async () => body};
    };

    // 20a. api() itself: message unchanged, fields attached.
    {
      const body = conflictBody('pane-1');
      const api = makeAdminApi(fetch409(body));
      const err = await api('/admin/api/remote/start',
        {host: 'lenovo', mode: 'control', pane_id: 'pane-2'})
        .then(() => null, e => e);
      assert.ok(err instanceof Error, 'admin api() still throws Error');
      assert.equal(err.message, body.error,
        'error.message unchanged for existing callers');
      assert.equal(err.status, 409, 'status attached');
      assert.equal(err.code, 'device_conflict', 'code attached');
      assert.equal(err.existing_pane_id, 'pane-1',
        'existing_pane_id attached');
      assert.equal(err.existing_session_id, 'sid-orig',
        'existing_session_id attached');
      assert.deepEqual(err.data, body, 'parsed body attached as data');
      const limitErr = await makeAdminApi(fetch409(limitBody))(
        '/admin/api/remote/start', {host: 'lenovo'})
        .then(() => null, e => e);
      assert.equal(limitErr.code, 'session_limit');
      assert.equal(limitErr.session_limit, 16, 'session_limit attached');
      assert.equal(limitErr.message, limitBody.error);
    }

    // 20b. device_conflict through admin api(): original pane focused,
    //      no session created, host intent/selector restored.
    {
      const h = makeHarness();
      const sent = [];
      const toasts = [];
      const manager = h.ctx.createRemotePaneManager();
      const orig = h.ctx.createRemotePane({id: 'pane-1',
        root: makeRoot('').root, focused: true});
      const rNew = makeRoot('');
      const pNew = h.ctx.createRemotePane({id: 'pane-2', root: rNew.root,
        focused: false, toast: m => toasts.push(m),
        api: makeAdminApi(fetch409(conflictBody(orig.getPaneId()), sent))});
      orig.remote = {host: 'otherhost', session_id: 'sid-orig'};
      manager.add(orig);
      manager.add(pNew);
      manager.focus('pane-2');
      const result = await pNew.connect('lenovo');
      assert.equal(result.ok, false, 'conflict connect reports failure');
      assert.equal(result.code, 'device_conflict',
        'real 409 body parsed through admin api() shape');
      assert.equal(result.existing_pane_id, 'pane-1');
      assert.equal(result.focusedExisting, true, 'original pane located');
      assert.equal(manager.focused().id, 'pane-1',
        'focus moved to the original pane');
      assert.equal(pNew.remote, null, 'conflicting pane created no session');
      assert.equal(pNew.getHost(), '', 'host intent restored after 409');
      assert.equal(rNew.els.remoteHost.value, '',
        'host selector restored after 409');
      assert.ok(toasts.some(m => m.includes('已为你切到原窗格')),
        'focus toast shown: ' + toasts.join(' | '));
      const startBody = JSON.parse(sent[0][1].body);
      assert.equal(startBody.pane_id, 'pane-2',
        'start carried this cell pane_id');
      assert.ok(!('replace' in startBody), 'live owner never auto-replaced');
    }

    // 20c. Orphan device_conflict whose takeover retry also 409s
    //      (race): plain-language prompt, previous host
    //      intent/selector restored.
    {
      const h = makeHarness();
      const toasts = [];
      const r = makeRoot('macbook');
      const sent = [];
      const pane = h.ctx.createRemotePane({id: 'pane-3', root: r.root,
        host: 'macbook', focused: true, toast: m => toasts.push(m),
        api: makeAdminApi(fetch409(conflictBody('ghost-9'), sent))});
      const result = await pane.connect('lenovo');
      assert.equal(result.code, 'device_conflict');
      assert.equal(result.existing_pane_id, 'ghost-9');
      assert.equal(result.focusedExisting, false,
        'orphan existing pane cannot be focused locally');
      assert.equal(sent.length, 2, 'orphan takeover retried once');
      assert.equal(JSON.parse(sent[1][1].body).replace, true,
        'takeover retry body carries replace=true');
      assert.equal(pane.remote, null, 'orphan conflict creates no session');
      assert.equal(pane.getHost(), 'macbook',
        'previous host intent restored after orphan 409');
      assert.equal(r.els.remoteHost.value, 'macbook',
        'previous selector restored after orphan 409');
      assert.ok(toasts.some(m => m.includes('已在另一个窗格打开')),
        'orphan toast shown: ' + toasts.join(' | '));
      assert.ok(r.els.remoteInfo.textContent.includes('已被另一个窗格占用'),
        'orphan status explains the occupying pane: ' +
        r.els.remoteInfo.textContent);
    }

    // 20e. Orphan takeover succeeds: gateway still holds a pane-0
    //      session for dell (old layout), the single-screen pane-0
    //      exists in this page but never connected -> not a live
    //      owner, so the multi-pane cell retries replace=true,
    //      connects, and toasts the takeover in plain language.
    {
      const h = makeHarness();
      assert.equal(h.ctx.defaultRemotePane.getState().connected, false,
        'single-screen pane-0 present but not connected');
      const toasts = [];
      const starts = [];
      h.sandbox.RTCPeerConnection = class {
        constructor(){ this.iceGatheringState = 'complete'; }
        addTransceiver() {}
        async createOffer(){ return {type: 'offer', sdp: 'offer-sdp'}; }
        async setLocalDescription(offer){ this.localDescription = offer; }
        async setRemoteDescription() {}
        close() {}
      };
      h.sandbox.btoa = x => Buffer.from(x, 'binary').toString('base64');
      h.sandbox.fetch = async () =>
        ({ok: true, text: async () => 'answer-sdp'});
      const pane = h.ctx.createRemotePane({id: 'mpane-0',
        root: makeRoot('').root, focused: true,
        toast: m => toasts.push(m),
        api: async (url, body) => {
          if (url === '/admin/api/remote/start'){
            starts.push(body);
            if (!body.replace){
              const err = new Error('device_conflict');
              err.code = 'device_conflict';
              err.existing_session_id = 'sid-orphan';
              err.existing_pane_id = 'pane-0';
              throw err;
            }
            return {session_id: 'sid-new', host: 'dell',
              mode: 'control', mode_version: 1, capability: 'control',
              channel: 'direct', whep_url: 'https://whep/dell',
              view_user: 'u', view_key: 'k'};
          }
          return {ok: true};
        }});
      await pane.connect('dell');
      assert.equal(starts.length, 2, 'takeover issued a second start');
      assert.equal(starts[0].pane_id, 'mpane-0');
      assert.ok(!('replace' in starts[0]), 'first start has no replace');
      assert.equal(starts[1].replace, true, 'retry replaces orphan');
      assert.equal(starts[1].pane_id, 'mpane-0',
        'retry keeps this cell pane_id');
      assert.ok(pane.remote && pane.remote.session_id === 'sid-new',
        'pane connected after takeover');
      assert.equal(pane.getHost(), 'dell', 'host intent kept');
      assert.ok(toasts.some(m => m.includes('已接管这台电脑的旧连接')),
        'takeover toast shown: ' + toasts.join(' | '));
      await pane.destroy();
    }

    // 20d. session_limit through admin api(): limit prompt, host restored.
    {
      const h = makeHarness();
      const toasts = [];
      const r = makeRoot('macbook');
      const pane = h.ctx.createRemotePane({id: 'pane-4', root: r.root,
        host: 'macbook', focused: true, toast: m => toasts.push(m),
        api: makeAdminApi(fetch409(limitBody))});
      const result = await pane.connect('lenovo');
      assert.equal(result.ok, false);
      assert.equal(result.code, 'session_limit',
        'real session_limit body parsed through admin api() shape');
      assert.equal(Number(result.session_limit), 16);
      assert.ok(toasts.some(m => m.includes('16') && m.includes('上限')),
        'session_limit toast mentions the limit: ' + toasts.join(' | '));
      assert.ok(r.els.remoteInfo.textContent.includes('16'),
        'session_limit status mentions the limit');
      assert.equal(pane.remote, null, 'session_limit creates no session');
      assert.equal(pane.getHost(), 'macbook',
        'previous host intent restored after session_limit');
      assert.equal(r.els.remoteHost.value, 'macbook',
        'previous selector restored after session_limit');
    }
  }

  console.log('test_remote_multi_pane: all checks passed');
}

main().catch(e => { console.error(e); process.exitCode = 1; });
