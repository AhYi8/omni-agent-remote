#!/usr/bin/env node
'use strict';
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

const ROOT = path.resolve(__dirname, '..');
const remoteJs = fs.readFileSync(path.join(ROOT, 'remote.js'), 'utf8');
const remoteCss = fs.readFileSync(path.join(ROOT, 'remote.css'), 'utf8');
const adminHtml = fs.readFileSync(path.join(ROOT, 'admin.html'), 'utf8');

function makeClassList(initial = []) {
  const set = new Set(initial);
  return {
    add: (...cs) => cs.forEach(c => set.add(c)),
    remove: (...cs) => cs.forEach(c => set.delete(c)),
    contains: c => set.has(c),
    toggle: (c, force) => {
      if (force === undefined) {
        if (set.has(c)) { set.delete(c); return false; }
        set.add(c); return true;
      }
      if (force) set.add(c); else set.delete(c);
      return !!force;
    },
  };
}

function makeHarness(opts = {}) {
  let now = 1000;
  let nextTimerId = 1;
  const timers = new Map();
  const toasts = [];
  const apiCalls = [];
  const dcSent = [];
  const kbCalls = [];
  const downloads = [];
  let confirmCalls = 0;
  let fetchCalls = 0;
  const els = {};

  function makeEl(id, tag = 'div', classes = []) {
    const listeners = {};
    const attrs = {};
    const el = {
      id,
      tagName: tag.toUpperCase(),
      style: {},
      dataset: {},
      className: '',
      textContent: '',
      value: '',
      checked: false,
      hidden: false,
      composing: false,
      clientWidth: 800,
      clientHeight: 600,
      offsetWidth: 100,
      offsetHeight: 40,
      videoWidth: 1920,
      videoHeight: 1080,
      srcObject: null,
      children: [],
      _sub: {},
      classList: makeClassList(classes),
      set innerHTML(html) {
        this._html = html;
        if (html.includes('id="remoteMobileKbInput"')) {
          this._sub['#remoteMobileKbInput'] = els.remoteMobileKbInput = makeEl('remoteMobileKbInput', 'input');
          this._sub['#remoteKbBsBtn'] = els.remoteKbBsBtn = makeEl('remoteKbBsBtn', 'button');
          this._sub['#remoteKbEnterBtn'] = els.remoteKbEnterBtn = makeEl('remoteKbEnterBtn', 'button');
          this._sub['#remoteKbCloseBtn'] = els.remoteKbCloseBtn = makeEl('remoteKbCloseBtn', 'button');
        }
        if (html.includes('fm-chip')) {
          this._sub['.fm-chip'] = makeEl('fm-chip', 'div');
          this._sub['.fm-head'] = makeEl('fm-head', 'div');
          this._sub['.fm-close'] = makeEl('fm-close', 'button');
          this._sub['.fm-left'] = makeEl('fm-left', 'button');
          this._sub['.fm-right'] = makeEl('fm-right', 'button');
          this._sub['.fm-middle'] = makeEl('fm-middle', 'button');
          this._sub['.fm-up'] = makeEl('fm-up', 'button');
          this._sub['.fm-down'] = makeEl('fm-down', 'button');
        }
      },
      get innerHTML() { return this._html || ''; },
      appendChild(child) {
        this.children.push(child);
        if (child && child.id) els[child.id] = child;
        return child;
      },
      querySelector(sel) { return this._sub[sel] || null; },
      setAttribute(k, v) { attrs[k] = String(v); },
      getAttribute(k) { return attrs[k] ?? null; },
      focus() { doc.activeElement = this; },
      blur() { if (doc.activeElement === this) doc.activeElement = null; },
      play: async () => {},
      click() {
        if (this.tagName === 'A' && this.download) downloads.push({ download: this.download, href: this.href });
        if (typeof this.onclick === 'function') this.onclick();
        this.dispatch('click');
      },
      getContext() {
        return {
          drawImage() {},
          getImageData: () => ({ data: new Uint8ClampedArray(16) }),
        };
      },
      toDataURL: () => 'data:image/png;base64,AAAA',
      getBoundingClientRect() {
        return { left: 0, top: 0, width: 800, height: 600 };
      },
      addEventListener(type, fn) {
        (listeners[type] = listeners[type] || []).push(fn);
      },
      removeEventListener() {},
      dispatch(type, ev = {}) {
        ev.preventDefault = ev.preventDefault || (() => { ev.defaultPrevented = true; });
        ev.stopPropagation = ev.stopPropagation || (() => { ev.stopped = true; });
        for (const fn of (listeners[type] || [])) fn(ev);
        return ev;
      },
      requestFullscreen: async () => {
        doc.fullscreenElement = els.remoteWrap;
        doc.dispatch('fullscreenchange');
      },
    };
    return el;
  }

  els.remoteHost = makeEl('remoteHost', 'select');
  els.remoteHost.value = opts.host || 'lenovo';
  els.remoteStartBtn = makeEl('remoteStartBtn', 'button');
  els.remoteWatchBtn = makeEl('remoteWatchBtn', 'button');
  els.remoteInfo = makeEl('remoteInfo', 'span');
  els.remoteWrap = makeEl('remoteWrap', 'div');
  els.remoteVideo = makeEl('remoteVideo', 'video');
  els.remoteHud = makeEl('remoteHud', 'div', ['hidden']);
  els.remoteHudToggle = makeEl('remoteHudToggle', 'input');
  els.remoteHudToggle.checked = true;
  els.remoteCcBtn = makeEl('remoteCcBtn', 'button');
  els.remoteCc = makeEl('remoteCc', 'div', ['hidden']);
  els.ccModeControlBtn = makeEl('ccModeControlBtn', 'button', ['active']);
  els.ccModeControlBtn.dataset.mode = 'control';
  els.ccModeWatchBtn = makeEl('ccModeWatchBtn', 'button');
  els.ccModeWatchBtn.dataset.mode = 'watch';
  els.ccModeBadge = makeEl('ccModeBadge', 'span');
  els.ccModeNote = makeEl('ccModeNote', 'div');
  els.ccLockBadge = makeEl('ccLockBadge', 'span', ['off']);
  els.ccLockNote = makeEl('ccLockNote', 'div');
  els.ccFullscreenBtn = makeEl('ccFullscreenBtn', 'button');
  els.ccAudioBadge = makeEl('ccAudioBadge', 'span', ['off']);
  els.ccAudioBtn = makeEl('ccAudioBtn', 'button');
  els.ccAudioVol = makeEl('ccAudioVol', 'input');
  els.ccAudioVol.value = '80';
  els.ccClipText = makeEl('ccClipText', 'textarea');
  els.ccClipText.value = 'hello remote';
  els.ccFileStatus = makeEl('ccFileStatus', 'div');
  els.ccFileList = makeEl('ccFileList', 'div');
  els.ccMonitorsSec = makeEl('ccMonitorsSec', 'div');
  els.ccMonitorsGrid = makeEl('ccMonitorsGrid', 'div');
  els.ccPrivacyBadge = makeEl('ccPrivacyBadge', 'span', ['off']);
  els.ccPrivacyBtn = makeEl('ccPrivacyBtn', 'button');
  els.remoteIme = makeEl('remoteIme', 'input');
  els.remoteVkeys = makeEl('remoteVkeys', 'div');
  els.remoteKbBtn = makeEl('remoteKbBtn', 'button', ['hidden']);
  els.remoteFloatMouseToggle = makeEl('remoteFloatMouseToggle', 'button', ['hidden']);

  const docListeners = {};
  const winListeners = {};
  const doc = {
    fullscreenElement: null,
    webkitFullscreenElement: null,
    activeElement: els.remoteVideo,
    hidden: false,
    getElementById: id => els[id] || null,
    querySelectorAll(sel) {
      if (sel === '#remoteCc [data-mode]') return [els.ccModeControlBtn, els.ccModeWatchBtn];
      return [];
    },
    createElement: tag => makeEl('', tag),
    addEventListener(type, fn) {
      (docListeners[type] = docListeners[type] || []).push(fn);
    },
    dispatch(type, ev = {}) {
      for (const fn of (docListeners[type] || [])) fn(ev);
    },
    exitFullscreen: async () => {
      doc.fullscreenElement = null;
      doc.dispatch('fullscreenchange');
    },
  };

  class FakeRTCPeerConnection {
    constructor() {
      this.iceGatheringState = 'complete';
      this.connectionState = 'connected';
      this.localDescription = null;
      this.closed = false;
      this._dc = null;
    }
    addTransceiver() {}
    createDataChannel() {
      const dc = {
        readyState: 'open',
        bufferedAmount: 0,
        send(payload) { dcSent.push(payload); },
        onopen: null,
        onmessage: null,
        onclose: null,
      };
      this._dc = dc;
      return dc;
    }
    async createOffer() { return { type: 'offer', sdp: 'v=0\r\n' }; }
    async setLocalDescription(desc) { this.localDescription = desc; }
    async setRemoteDescription() {
      if (this._dc) {
        const fakeStream = { getVideoTracks: () => [{ id: 'v1', readyState: 'live' }] };
        if (this.ontrack) this.ontrack({ streams: [fakeStream], track: { id: 'v1' }, receiver: {} });
        if (this._dc.onopen) this._dc.onopen();
      }
    }
    close() { this.closed = true; this.connectionState = 'closed'; }
  }

  class FakeAudioContext {
    constructor() { this.state = 'running'; this.currentTime = 0; this.destination = {}; }
    createGain() { return { gain: { value: 1 }, connect() {} }; }
    async resume() {}
  }

  let sessionSeq = 0;
  let startShouldFail = false;

  const sandbox = {
    console, Math, Date, JSON, Set, Map, Promise, Number, Object, Array, String,
    Uint8Array, DataView, ArrayBuffer, parseInt, parseFloat, btoa: s => Buffer.from(s, 'binary').toString('base64'),
    atob: s => Buffer.from(s, 'base64').toString('binary'),
    performance: { now: () => now },
    setTimeout(fn, ms) {
      const id = nextTimerId++;
      timers.set(id, { fn, at: now + (ms || 0) });
      return id;
    },
    clearTimeout(id) { timers.delete(id); },
    setInterval: () => 0,
    clearInterval: () => {},
    localStorage: { getItem: () => null, setItem() {}, removeItem() {} },
    navigator: {
      maxTouchPoints: opts.mobile ? 5 : 0,
      vibrate: () => true,
      clipboard: {
        readText: async () => 'local-clip-text',
        writeText: async () => {},
      },
      keyboard: {
        lock: async list => { kbCalls.push({ type: 'lock', list }); },
        unlock: () => { kbCalls.push({ type: 'unlock' }); },
      },
    },
    screen: { orientation: { lock: async () => {}, unlock() {} } },
    innerWidth: opts.mobile ? 430 : 1280,
    innerHeight: 800,
    devicePixelRatio: 1,
    matchMedia: q => ({
      matches: !!opts.mobile && (q === '(pointer: coarse)' || q === '(hover: none)'),
      addEventListener() {},
    }),
    RTCPeerConnection: FakeRTCPeerConnection,
    MediaStream: class { constructor(tracks) { this.tracks = tracks; } getVideoTracks() { return this.tracks; } },
    AudioContext: FakeAudioContext,
    FileReader: class {
      readAsDataURL() {
        this.result = 'data:image/png;base64,AAAA';
        if (this.onload) this.onload();
      }
    },
    Image: class {
      set src(v) {
        this._src = v;
        this.width = 4;
        this.height = 4;
        if (this.onload) this.onload();
      }
    },
    fetch: async () => {
      fetchCalls++;
      return { ok: true, status: 200, text: async () => 'v=0\r\n' };
    },
    confirm: () => { confirmCalls++; return true; },
    status: { hosts: [{ name: 'lenovo', os: 'windows' }, { name: 'yy', os: 'macos' }] },
    document: doc,
    window: null,
    $: id => els[id] || null,
    toast: msg => toasts.push(msg),
    api: async (url, body) => {
      apiCalls.push({ url, body });
      if (url === '/admin/api/remote/start') {
        if (startShouldFail) throw new Error('boom');
        sessionSeq++;
        return {
          session_id: 'sess-' + sessionSeq,
          real_w: 1920,
          real_h: 1080,
          tier: 0,
          fps: 30,
          bitrate_kbps: 4000,
          stream_w: 1920,
          stream_h: 1080,
          whep_url: 'http://example/whep',
          view_user: 'u',
          view_key: 'k',
          channel: 'direct',
        };
      }
      if (url === '/admin/api/remote/webrtc_offer') {
        return { sdp: 'v=0\r\n' };
      }
      return { ok: true };
    },
    addEventListener(type, fn) {
      (winListeners[type] = winListeners[type] || []).push(fn);
    },
    removeEventListener() {},
  };
  sandbox.window = sandbox;
  sandbox.window.document = doc;
  sandbox.window.screen = sandbox.screen;
  sandbox.window.addEventListener = sandbox.addEventListener;
  sandbox.window.removeEventListener = sandbox.removeEventListener;
  sandbox.window.matchMedia = sandbox.matchMedia;
  sandbox.window.AudioContext = FakeAudioContext;
  sandbox.globalThis = sandbox;

  const ctx = vm.createContext(sandbox);
  vm.runInContext(remoteJs, ctx, { filename: 'remote.js' });

  function advance(ms) {
    now += ms;
    const due = [];
    for (const [id, t] of timers.entries()) {
      if (t.at <= now) due.push([id, t]);
    }
    due.sort((a, b) => a[1].at - b[1].at);
    for (const [id, t] of due) {
      if (!timers.has(id)) continue;
      timers.delete(id);
      t.fn();
    }
  }

  function dispatchWin(type, ev = {}) {
    ev.preventDefault = ev.preventDefault || (() => { ev.defaultPrevented = true; });
    ev.stopPropagation = ev.stopPropagation || (() => { ev.stopped = true; });
    for (const fn of (winListeners[type] || [])) fn(ev);
    return ev;
  }

  function clearLogs() {
    dcSent.length = 0;
    apiCalls.length = 0;
    toasts.length = 0;
    kbCalls.length = 0;
    confirmCalls = 0;
  }

  function parsedDc() {
    return dcSent.map(s => JSON.parse(s));
  }

  function inputApiCalls() {
    return apiCalls.filter(c => c.url === '/admin/api/remote/input');
  }

  return {
    ctx, sandbox, els, doc, toasts, apiCalls, dcSent, kbCalls, downloads,
    advance, dispatchWin, clearLogs, parsedDc, inputApiCalls,
    getConfirmCalls: () => confirmCalls,
    getFetchCalls: () => fetchCalls,
    setStartShouldFail: v => { startShouldFail = v; },
    getRemote: () => vm.runInContext('remote', ctx),
    getMode: () => vm.runInContext('remoteGetMode()', ctx),
    isWatch: () => vm.runInContext('remoteIsWatchMode()', ctx),
  };
}

async function main() {
  // 1. Static HTML & CSS verification
  {
    assert.ok(adminHtml.includes('<button id="remoteStartBtn" onclick="remoteStart()">连接并操控</button>'),
      'keep original #remoteStartBtn');
    assert.ok(adminHtml.includes('<button class="ghost" id="remoteWatchBtn" type="button" onclick="remoteStart(\'watch\')">远程观看</button>'),
      'add #remoteWatchBtn right next to #remoteStartBtn');
    assert.ok(adminHtml.indexOf('id="remoteWatchBtn"') > adminHtml.indexOf('id="remoteStartBtn"'),
      '#remoteWatchBtn should appear after #remoteStartBtn');
    assert.ok(adminHtml.includes('id="ccModeControlBtn"') && adminHtml.includes("remoteSetMode('control')"),
      'Control Center must have control mode button');
    assert.ok(adminHtml.includes('id="ccModeWatchBtn"') && adminHtml.includes("remoteSetMode('watch')"),
      'Control Center must have watch mode button');
    assert.ok(adminHtml.includes('id="ccModeBadge"'), 'Control Center must have mode badge');
    assert.ok(adminHtml.includes('class="cc-btn cc-control-only" onclick="remoteListFiles(\'downloads\')"'),
      'downloads file list button must carry .cc-control-only');
    assert.ok(adminHtml.includes('class="cc-btn cc-control-only" onclick="remoteListFiles(\'desktop\')"'),
      'desktop file list button must carry .cc-control-only');
    assert.ok(remoteCss.includes('#remoteWrap.is-watch-mode'), 'watch mode CSS styling required');
    assert.ok(remoteCss.includes('#remoteHud .hud-watch'), 'HUD watch badge CSS required');
  }

  // 2. Entry buttons set correct initial modes (watch vs control) & Mac watch skips modifier_map
  {
    const h = makeHarness({ host: 'yy' });
    await h.sandbox.remoteStart('watch');
    await new Promise(r => setImmediate(r));
    assert.equal(h.getMode(), 'watch');
    assert.equal(h.isWatch(), true);
    assert.equal(h.getRemote().mode, 'watch');
    assert.equal(h.els.ccModeWatchBtn.classList.contains('active'), true);
    assert.equal(h.els.ccModeControlBtn.classList.contains('active'), false);
    assert.equal(h.els.ccModeWatchBtn.getAttribute('aria-pressed'), 'true');
    assert.equal(h.els.ccModeControlBtn.getAttribute('aria-pressed'), 'false');
    assert.equal(h.els.ccModeBadge.textContent, '观看模式');
    assert.equal(h.els.remoteWrap.classList.contains('is-watch-mode'), true);
    assert.match(h.els.remoteInfo.textContent, /观看模式/);
    assert.match(h.els.remoteHud.innerHTML, /观看/);
    // Mac watch connect must not send modifier_map
    assert.equal(h.parsedDc().some(m => m.type === 'modifier_map'), false);

    // Entry via remoteStart() defaults to control mode
    await h.sandbox.remoteStart();
    await new Promise(r => setImmediate(r));
    assert.equal(h.getMode(), 'control');
    assert.equal(h.isWatch(), false);
    assert.equal(h.els.ccModeControlBtn.classList.contains('active'), true);
    assert.equal(h.els.ccModeWatchBtn.classList.contains('active'), false);
    assert.equal(h.els.ccModeBadge.textContent, '操控模式');
    assert.equal(h.els.remoteWrap.classList.contains('is-watch-mode'), false);
    assert.equal(h.parsedDc().some(m => m.type === 'modifier_map'), true);
  }

  // 3. Watch mode blocks ALL input/control paths while preserving ALL viewing capabilities
  {
    const h = makeHarness({ mobile: true });
    await h.sandbox.remoteStart('watch');
    await new Promise(r => setImmediate(r));
    h.clearLogs();

    // Mobile input UI must be hidden in watch mode
    assert.equal(h.els.remoteKbBtn.classList.contains('hidden'), true);
    assert.equal(h.els.remoteFloatMouseToggle.classList.contains('hidden'), true);

    const v = h.els.remoteVideo;
    // Mouse move / down / up / wheel
    h.advance(600);
    v.dispatch('mousemove', { clientX: 200, clientY: 200 });
    v.dispatch('mousedown', { button: 0, clientX: 200, clientY: 200 });
    h.dispatchWin('mouseup', { button: 0, clientX: 200, clientY: 200 });
    v.dispatch('wheel', { deltaY: 120, deltaX: 0, deltaMode: 0, clientX: 200, clientY: 200 });

    // Touch: single tap, single drag, long press, two-finger drag (non-pinch)
    v.dispatch('touchstart', { touches: [{ clientX: 150, clientY: 300 }] });
    h.advance(100);
    v.dispatch('touchend', { touches: [] });

    v.dispatch('touchstart', { touches: [{ clientX: 150, clientY: 300 }] });
    h.advance(40);
    v.dispatch('touchmove', { touches: [{ clientX: 240, clientY: 300 }] });
    v.dispatch('touchend', { touches: [] });

    v.dispatch('touchstart', { touches: [{ clientX: 150, clientY: 300 }] });
    h.advance(600);
    v.dispatch('touchend', { touches: [] });

    v.dispatch('touchstart', { touches: [{ clientX: 150, clientY: 300 }, { clientX: 250, clientY: 300 }] });
    v.dispatch('touchmove', { touches: [{ clientX: 150, clientY: 250 }, { clientX: 250, clientY: 250 }] });
    v.dispatch('touchend', { touches: [] });

    // Keyboard: keydown / keyup must neither send nor preventDefault
    const kd = h.dispatchWin('keydown', { code: 'KeyA', key: 'a' });
    const ku = h.dispatchWin('keyup', { code: 'KeyA', key: 'a' });
    assert.ok(!kd.defaultPrevented, 'watch mode must not swallow keydown');
    assert.ok(!ku.defaultPrevented, 'watch mode must not swallow keyup');

    // IME / text
    h.els.remoteIme.dispatch('compositionstart');
    h.els.remoteIme.dispatch('compositionend', { data: '你好' });
    h.els.remoteIme.value = 'abc';
    h.els.remoteIme.dispatch('input');

    // Mobile keyboard / float mouse / virtual keys / combos / release mods
    h.sandbox.remoteOpenKeyboard();
    h.sandbox.remoteSendKeyTap('Enter');
    h.sandbox.remoteSendFloatAction('click', { button: 'left' });
    h.sandbox.remoteSendCombo(['Control', 'c']);
    h.sandbox.remoteReleaseAllMods();

    // Clipboard text / local paste / image
    h.sandbox.remoteSendClipboard('secret');
    await h.sandbox.remotePasteLocalClipboard();
    h.sandbox.remoteSendClipboardImage({ name: 'a.png', size: 10 });

    // File upload + drop
    await h.sandbox.remoteUploadFile({ name: 'a.txt', size: 4, arrayBuffer: async () => new Uint8Array([1, 2, 3, 4]).buffer });
    h.els.remoteWrap.dispatch('drop', { dataTransfer: { files: [{ name: 'b.txt', size: 4, arrayBuffer: async () => new Uint8Array([1]).buffer }] } });

    // Privacy screen + remoteAction (mutating) + Mac TCC open
    h.sandbox.remoteTogglePrivacy();
    h.sandbox.remoteAction('lock_screen');
    h.sandbox.remoteAction('restart_explorer');
    h.sandbox.remoteAction('open_tcc_accessibility');
    await h.sandbox.remoteOpenMacTcc('accessibility');
    assert.equal(h.getConfirmCalls(), 0, 'watch mode must block mutating actions before confirm()');

    // Direct remoteQueue / remoteFlush
    h.sandbox.remoteQueue({ type: 'key_down', key: 'a' });
    h.sandbox.remoteFlush();

    // Fullscreen in watch mode must NOT lock keyboard
    await h.sandbox.remoteFullscreen();
    await new Promise(r => setImmediate(r));
    assert.equal(h.doc.fullscreenElement, h.els.remoteWrap);
    assert.equal(h.kbCalls.some(c => c.type === 'lock'), false, 'watch mode must never lock keyboard');
    assert.equal(h.els.ccLockBadge.textContent, '观看模式');

    // Advance timers to ensure no delayed events leak out
    h.advance(1000);
    assert.equal(h.dcSent.length, 0, 'expected zero outbound DC messages in watch mode, got: ' + JSON.stringify(h.dcSent));
    assert.equal(h.inputApiCalls().length, 0, 'expected zero HTTP input calls in watch mode');
    assert.equal(h.apiCalls.some(c => c.url === '/admin/api/tool'), false, 'expected zero tool calls in watch mode');

    // Local & viewing operations MUST still work in watch mode:
    // 1) Pinch zoom + local pan + reset
    v.dispatch('touchstart', { touches: [{ clientX: 150, clientY: 300 }, { clientX: 250, clientY: 300 }] });
    v.dispatch('touchmove', { touches: [{ clientX: 100, clientY: 300 }, { clientX: 300, clientY: 300 }] });
    assert.ok(v.style.transform.includes('scale(2.000)'), 'pinch zoom must work in watch mode');
    v.dispatch('touchend', { touches: [] });
    // Single-finger local pan while zoomed
    v.dispatch('touchstart', { touches: [{ clientX: 200, clientY: 300 }] });
    v.dispatch('touchmove', { touches: [{ clientX: 230, clientY: 320 }] });
    v.dispatch('touchend', { touches: [] });
    h.sandbox.remoteResetView();
    assert.equal(v.style.transform, '');

    // 2) Quality / FPS / Resolution / Auto QoS / Fit
    h.sandbox.remoteSetQuality('hd');
    h.sandbox.remoteSetFps(60);
    h.sandbox.remoteSetMaxWidth(1280);
    h.sandbox.remoteSetAutoQos();
    h.sandbox.remoteSetFit('fill');
    assert.equal(v.style.objectFit, 'fill');

    // 3) Audio toggle
    h.sandbox.remoteToggleAudio();

    // 4) HUD toggle
    h.sandbox.remoteToggleHudFromCc();
    assert.equal(h.els.remoteHud.style.display, 'none');
    h.sandbox.remoteToggleHudFromCc();
    assert.equal(h.els.remoteHud.style.display, '');

    // 5) Snapshot
    h.sandbox.remoteSnapshot();
    assert.equal(h.downloads.length, 1);

    // 6) Force IDR (both direct helper and remoteAction)
    h.sandbox.remoteForceIdr();
    h.sandbox.remoteAction('force_idr');

    // 7) Monitor switch
    h.sandbox.remoteRenderMonitors([
      { index: 0, primary: true, width: 1920, height: 1080 },
      { index: 1, primary: false, width: 1280, height: 720 },
    ], 0);
    h.els.ccMonitorsGrid.children[1].click();

    const sentTypes = h.parsedDc().map(m => m.type);
    assert.ok(sentTypes.includes('config'), 'quality/fps/res config allowed');
    assert.ok(sentTypes.includes('audio'), 'audio toggle allowed');
    assert.ok(sentTypes.includes('force_idr'), 'force_idr allowed');
    assert.ok(sentTypes.includes('action'), 'safe force_idr action allowed');
    assert.ok(sentTypes.includes('monitor'), 'monitor switch allowed');
  }

  // 4. Control Center switch (control -> watch) releases held keys, modifiers, mouse buttons, touch drag & pending combos without reconnect; switch back restores control
  {
    const h = makeHarness();
    await h.sandbox.remoteStart('control');
    await new Promise(r => setImmediate(r));
    const sidBefore = h.getRemote().session_id;
    const pcBefore = h.getRemote().p2pPc;

    // Enter fullscreen in control mode -> locks keyboard
    await h.sandbox.remoteFullscreen();
    await new Promise(r => setImmediate(r));
    assert.equal(h.kbCalls.some(c => c.type === 'lock'), true);

    h.clearLogs();
    const v = h.els.remoteVideo;
    // Hold keyboard keys + modifiers
    h.dispatchWin('keydown', { code: 'ControlLeft', key: 'Control' });
    h.dispatchWin('keydown', { code: 'KeyA', key: 'a' });
    // Hold right mouse button
    h.advance(600);
    v.dispatch('mousedown', { button: 2, clientX: 400, clientY: 300 });
    // Start touch drag (holds left button)
    v.dispatch('touchstart', { touches: [{ clientX: 100, clientY: 200 }] });
    h.advance(20);
    v.dispatch('touchmove', { touches: [{ clientX: 150, clientY: 200 }] });
    // Trigger combo (leaves 60ms release timer pending right before mode switch)
    h.sandbox.remoteSendCombo(['Meta', 'e']);

    h.clearLogs();
    // Switch to watch mode via Control Center without reconnecting
    h.sandbox.remoteSetMode('watch');

    assert.equal(h.getRemote().session_id, sidBefore, 'must not reconnect on mode switch');
    assert.equal(h.getRemote().p2pPc, pcBefore, 'P2P connection must stay intact');
    assert.equal(h.apiCalls.some(c => c.url === '/admin/api/remote/stop' || c.url === '/admin/api/remote/start'), false);
    assert.equal(h.getMode(), 'watch');
    assert.equal(h.els.ccModeWatchBtn.classList.contains('active'), true);
    assert.equal(h.els.ccModeControlBtn.classList.contains('active'), false);
    assert.equal(h.kbCalls.some(c => c.type === 'unlock'), true, 'switching to watch must unlock fullscreen keys');

    // Collect all events flushed during the safe release
    const released = h.parsedDc().flatMap(x => Array.isArray(x) ? x : [x]);
    const keyUps = released.filter(e => e.type === 'key_up').map(e => e.key);
    const btnUps = released.filter(e => e.type === 'up').map(e => e.button);
    assert.ok(keyUps.includes('Control'), 'Control must be released');
    assert.ok(keyUps.includes('a'), 'a must be released');
    assert.ok(keyUps.includes('Meta'), 'pending combo Meta must be released');
    assert.ok(keyUps.includes('e'), 'pending combo e must be released');
    assert.ok(btnUps.includes('right'), 'held right mouse button must be released');
    assert.ok(btnUps.includes('left'), 'active touch drag left button must be released');

    // After switching to watch, advancing timers and sending inputs must emit nothing
    h.clearLogs();
    h.advance(500);
    h.dispatchWin('keydown', { code: 'KeyB', key: 'b' });
    v.dispatch('mousedown', { button: 0, clientX: 400, clientY: 300 });
    assert.equal(h.dcSent.length, 0);

    // Switch back to control mode -> restores keyboard lock (still fullscreen) & input sending
    h.sandbox.remoteSetMode('control');
    await new Promise(r => setImmediate(r));
    assert.equal(h.getRemote().session_id, sidBefore);
    assert.equal(h.getMode(), 'control');
    assert.equal(h.els.ccModeControlBtn.classList.contains('active'), true);
    assert.equal(h.els.ccModeWatchBtn.classList.contains('active'), false);
    assert.equal(h.kbCalls.some(c => c.type === 'lock'), true, 'switching back to control in fullscreen restores key lock');

    h.clearLogs();
    h.advance(600);
    const kd2 = h.dispatchWin('keydown', { code: 'KeyZ', key: 'z' });
    assert.equal(kd2.defaultPrevented, true);
    v.dispatch('mousedown', { button: 0, clientX: 400, clientY: 300 });
    h.advance(50);
    const resumed = h.parsedDc().flatMap(x => Array.isArray(x) ? x : [x]);
    assert.ok(resumed.some(e => e.type === 'key_down' && e.key === 'z'), 'keyboard control restored');
    assert.ok(resumed.some(e => e.type === 'down' && e.button === 'left'), 'mouse control restored');
  }

  // 5. Disconnect cleans up state; reconnect follows entry button; failed start resets cleanly
  {
    const h = makeHarness();
    await h.sandbox.remoteStart('watch');
    await new Promise(r => setImmediate(r));
    assert.equal(h.getMode(), 'watch');

    h.clearLogs();
    await h.sandbox.remoteStop(true);
    assert.equal(h.getRemote(), null);
    assert.equal(h.getMode(), 'control');
    assert.equal(h.els.remoteWrap.classList.contains('is-watch-mode'), false);
    assert.equal(h.els.ccModeControlBtn.classList.contains('active'), true);
    assert.equal(h.els.ccModeWatchBtn.classList.contains('active'), false);
    assert.equal(h.dcSent.length, 0, 'stopping from watch mode sends no input events');

    // Reconnect via control entry -> control mode
    await h.sandbox.remoteStart();
    await new Promise(r => setImmediate(r));
    assert.equal(h.getMode(), 'control');

    // Switch to watch in CC, disconnect, then reconnect via control entry -> control mode
    h.sandbox.remoteSetMode('watch');
    assert.equal(h.getMode(), 'watch');
    await h.sandbox.remoteStop(true);
    await h.sandbox.remoteStart();
    await new Promise(r => setImmediate(r));
    assert.equal(h.getMode(), 'control');

    // Disconnect, then reconnect via watch entry -> watch mode
    await h.sandbox.remoteStop(true);
    await h.sandbox.remoteStart('watch');
    await new Promise(r => setImmediate(r));
    assert.equal(h.getMode(), 'watch');

    // Failed watch start resets mode cleanly
    await h.sandbox.remoteStop(true);
    h.setStartShouldFail(true);
    await h.sandbox.remoteStart('watch');
    assert.equal(h.getRemote(), null);
    assert.equal(h.getMode(), 'control');
    assert.equal(h.els.remoteWrap.classList.contains('is-watch-mode'), false);
  }

  // 6. Wire onclick attributes from admin.html + HTTP fallback in-flight release safety
  {
    const getOnclick = id => {
      const m = adminHtml.match(new RegExp(`id="${id}"[^>]*onclick="([^"]+)"`));
      assert.ok(m, `missing onclick for #${id}`);
      return m[1];
    };
    const h = makeHarness();
    // Click #remoteWatchBtn onclick handler from admin.html
    await vm.runInContext(getOnclick('remoteWatchBtn'), h.ctx);
    await new Promise(r => setImmediate(r));
    assert.equal(h.getMode(), 'watch');
    assert.equal(h.els.ccModeWatchBtn.classList.contains('active'), true);

    // Click #ccModeControlBtn onclick handler from admin.html
    vm.runInContext(getOnclick('ccModeControlBtn'), h.ctx);
    assert.equal(h.getMode(), 'control');
    assert.equal(h.els.ccModeControlBtn.classList.contains('active'), true);

    // Simulate HTTP fallback with in-flight flush while holding a key & mouse button
    const cur = h.getRemote();
    cur.p2pActive = false;
    cur.p2pDc = null;
    cur.flushing = true;
    cur.heldKeys.add('Shift');
    cur.heldButtons.set('left', { nx: 0.5, ny: 0.5 });
    h.clearLogs();

    // Click #ccModeWatchBtn onclick handler from admin.html
    vm.runInContext(getOnclick('ccModeWatchBtn'), h.ctx);
    assert.equal(h.getMode(), 'watch');
    assert.equal(h.els.ccModeWatchBtn.classList.contains('active'), true);
    const httpInputs = h.inputApiCalls();
    assert.equal(httpInputs.length, 1, 'must flush release events over HTTP even when flushing=true');
    const releasedEvs = httpInputs[0].body.events;
    assert.ok(releasedEvs.some(e => e.type === 'key_up' && e.key === 'Shift'));
    assert.ok(releasedEvs.some(e => e.type === 'up' && e.button === 'left'));

    // Further HTTP input in watch mode must be blocked
    h.clearLogs();
    cur.flushing = false;
    h.sandbox.remoteQueue({ type: 'key_down', key: 'x' });
    h.sandbox.remoteFlush();
    assert.equal(h.inputApiCalls().length, 0);

    // Click #remoteStartBtn onclick handler from admin.html -> reconnects in control mode
    await vm.runInContext(getOnclick('remoteStartBtn'), h.ctx);
    await new Promise(r => setImmediate(r));
    assert.equal(h.getMode(), 'control');
  }

  // 7. remoteRetryMacTcc preserves current mode when P2P is not open, and keeps check_tcc when P2P is open
  {
    const h = makeHarness({ host: 'yy' });
    await h.sandbox.remoteStart('watch');
    await new Promise(r => setImmediate(r));
    assert.equal(h.getMode(), 'watch');

    // P2P open -> sends read-only check_tcc without reconnecting and stays in watch mode
    h.clearLogs();
    const sidOpen = h.getRemote().session_id;
    h.sandbox.remoteRetryMacTcc();
    assert.equal(h.getRemote().session_id, sidOpen);
    assert.equal(h.getMode(), 'watch');
    assert.ok(h.parsedDc().some(m => m.type === 'action' && m.name === 'check_tcc'),
      'P2P open remoteRetryMacTcc should keep read-only check_tcc');

    // P2P not ready -> remoteRetryMacTcc reconnects while preserving watch mode
    h.getRemote().p2pDc = null;
    h.clearLogs();
    h.sandbox.remoteRetryMacTcc();
    await new Promise(r => setImmediate(r));
    await new Promise(r => setImmediate(r));
    assert.notEqual(h.getRemote().session_id, sidOpen, 'should reconnect when P2P DC is not open');
    assert.equal(h.getMode(), 'watch', 'remoteRetryMacTcc in watch mode must stay in watch mode');
    assert.equal(h.els.ccModeWatchBtn.classList.contains('active'), true);

    // Control mode with P2P not ready -> remoteRetryMacTcc preserves control mode
    h.sandbox.remoteSetMode('control');
    const sidCtrl = h.getRemote().session_id;
    h.getRemote().p2pDc = null;
    h.sandbox.remoteRetryMacTcc();
    await new Promise(r => setImmediate(r));
    await new Promise(r => setImmediate(r));
    assert.notEqual(h.getRemote().session_id, sidCtrl);
    assert.equal(h.getMode(), 'control', 'remoteRetryMacTcc in control mode must stay in control mode');
  }

  // 8. Watch mode blocks remote file listing (file_list) and file download clicks (file_down_req); control mode restores both
  {
    const h = makeHarness();
    await h.sandbox.remoteStart('control');
    await new Promise(r => setImmediate(r));

    // Render a file list while in control mode so items exist before switching to watch mode
    h.sandbox.remoteRenderFileList('downloads', [
      { name: 'report.pdf', size: 4096 },
      { name: 'notes.txt', size: 512 },
    ]);
    assert.equal(h.els.ccFileList.children.length, 2);
    assert.ok(h.els.ccFileList.children[0].className.includes('cc-control-only'),
      'rendered file list item should carry cc-control-only');

    // Switch to watch mode -> remoteListFiles and clicking rendered items must emit zero DC messages
    h.sandbox.remoteSetMode('watch');
    h.clearLogs();
    h.sandbox.remoteListFiles('downloads');
    h.sandbox.remoteListFiles('desktop');
    h.els.ccFileList.children[0].click();
    h.els.ccFileList.children[1].click();
    assert.equal(h.dcSent.length, 0, 'watch mode must block file_list and file_down_req');
    assert.ok(h.toasts.some(t => t.includes('观看模式禁止浏览被控端文件')));
    assert.ok(h.toasts.some(t => t.includes('观看模式禁止下载被控端文件')));

    // Switch back to control mode -> both listing and downloading work again
    h.sandbox.remoteSetMode('control');
    h.clearLogs();
    h.sandbox.remoteListFiles('downloads');
    h.els.ccFileList.children[0].click();
    const sent = h.parsedDc();
    assert.ok(sent.some(m => m.type === 'file_list' && m.dir === 'downloads'),
      'file_list should resume after switching back to control mode');
    assert.ok(sent.some(m => m.type === 'file_down_req' && m.dir === 'downloads' && m.name === 'report.pdf'),
      'file_down_req should resume after switching back to control mode');
  }

  console.log('test_remote_watch_mode: all checks passed');
}

main().catch(err => {
  console.error(err);
  process.exit(1);
});
