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
  els.remoteStartBtn = makeEl('remoteStartBtn', 'button', ['active']);
  els.remoteWatchBtn = makeEl('remoteWatchBtn', 'button');
  els.remoteInfo = makeEl('remoteInfo', 'span');
  els.remoteTccBar = makeEl('remoteTccBar', 'div', ['hidden']);
  els.tccScreenBadge = makeEl('tccScreenBadge', 'span');
  els.tccAxBadge = makeEl('tccAxBadge', 'span');
  els.tccOpenScreenBtn = makeEl('tccOpenScreenBtn', 'button');
  els.tccOpenAxBtn = makeEl('tccOpenAxBtn', 'button');
  els.remoteTccGuide = makeEl('remoteTccGuide', 'div', ['hidden']);
  els.remoteTccGuideText = makeEl('remoteTccGuideText', 'div');
  els.remoteTccOpenBtn = makeEl('remoteTccOpenBtn', 'button');
  els.remoteTccRetryBtn = makeEl('remoteTccRetryBtn', 'button');
  els.ccTccSec = makeEl('ccTccSec', 'div', ['hidden']);
  els.ccTccScreenBadge = makeEl('ccTccScreenBadge', 'span');
  els.ccTccAxBadge = makeEl('ccTccAxBadge', 'span');
  els.ccTccNote = makeEl('ccTccNote', 'div');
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
  els.remoteVkeysToggle = makeEl('remoteVkeysToggle', 'a');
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
  let modeVersionSeq = 0;
  let serverMode = 'control';
  let startShouldFail = false;
  let apiHook = null;
  let kbLockHook = null;
  const intervals = new Map();
  let nextIntervalId = 1;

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
    setInterval(fn, ms) {
      const id = nextIntervalId++;
      intervals.set(id, { fn, ms });
      return id;
    },
    clearInterval(id) { intervals.delete(id); },
    localStorage: { getItem: () => null, setItem() {}, removeItem() {} },
    navigator: {
      maxTouchPoints: opts.mobile ? 5 : 0,
      vibrate: () => true,
      clipboard: {
        readText: async () => 'local-clip-text',
        writeText: async () => {},
      },
      keyboard: {
        lock: async list => {
          kbCalls.push({ type: 'lock', list });
          if (kbLockHook) return await kbLockHook(list);
        },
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
      if (apiHook) {
        const res = apiHook(url, body);
        if (res !== undefined) return await res;
      }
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
          mode: (serverMode = (body && body.mode === 'watch') ? 'watch' : 'control'),
          mode_version: ++modeVersionSeq,
        };
      }
      if (url === '/admin/api/remote/mode') {
        return {
          mode: (serverMode = (body && body.mode === 'watch') ? 'watch' : 'control'),
          mode_version: ++modeVersionSeq,
        };
      }
      if (url === '/admin/api/remote/webrtc_offer') {
        return { sdp: 'v=0\r\n', mode: serverMode, mode_version: ++modeVersionSeq };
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
    ctx, sandbox, els, doc, toasts, apiCalls, dcSent, kbCalls, downloads, intervals,
    advance, dispatchWin, clearLogs, parsedDc, inputApiCalls,
    getConfirmCalls: () => confirmCalls,
    getFetchCalls: () => fetchCalls,
    resetFetchCalls: () => { fetchCalls = 0; },
    setStartShouldFail: v => { startShouldFail = v; },
    setApiHook: fn => { apiHook = fn; },
    setKbLockHook: fn => { kbLockHook = fn; },
    getRemote: () => vm.runInContext('remote', ctx),
    getMode: () => vm.runInContext('remoteGetMode()', ctx),
    isWatch: () => vm.runInContext('remoteIsWatchMode()', ctx),
    isKeysLocked: () => vm.runInContext('remoteKeysLocked', ctx),
  };
}

async function main() {
  // 1. Static HTML & CSS verification
  {
    assert.ok(adminHtml.includes('<button id="remoteStartBtn" class="active" aria-pressed="true" onclick="remoteStart()">连接并操控</button>'),
      'keep original #remoteStartBtn with active/aria-pressed state');
    assert.ok(adminHtml.includes('<button class="ghost" id="remoteWatchBtn" type="button" aria-pressed="false" onclick="remoteStart(\'watch\')">远程观看</button>'),
      'add #remoteWatchBtn right next to #remoteStartBtn with aria-pressed');
    assert.ok(adminHtml.indexOf('id="remoteWatchBtn"') > adminHtml.indexOf('id="remoteStartBtn"'),
      '#remoteWatchBtn should appear after #remoteStartBtn');
    assert.ok(adminHtml.includes('id="ccModeControlBtn"') && adminHtml.includes("remoteSetMode('control')"),
      'Control Center must have control mode button');
    assert.ok(adminHtml.includes('id="ccModeWatchBtn"') && adminHtml.includes("remoteSetMode('watch')"),
      'Control Center must have watch mode button');
    assert.ok(adminHtml.includes('id="ccModeBadge" aria-live="polite"'),
      'Control Center mode badge must have aria-live="polite"');
    assert.ok(adminHtml.includes('role="group" aria-label="连接模式"'),
      'Control Center mode button group must have role="group" aria-label="连接模式"');
    assert.ok(adminHtml.includes('<div class="cc-sec cc-control-only" id="ccFileSec">'),
      'entire file transfer section must be hidden in watch mode via .cc-control-only');
    assert.ok(adminHtml.includes('<div class="cc-grid cc-control-only">') && adminHtml.includes("remoteOpenMacTcc('screen')"),
      'Mac TCC open buttons inside CC must be hidden in watch mode');
    assert.ok(remoteCss.includes('#remoteWrap.is-watch-mode .cc-control-only,#remoteVkeys.is-watch-mode{display:none!important}'),
      'watch mode must hide .cc-control-only and #remoteVkeys with display:none!important');
    assert.ok(!remoteCss.includes('#remoteWrap.is-watch-mode .cc-control-only,#remoteVkeys.is-watch-mode{opacity:'),
      'must not use opacity-only dimming for watch mode');
    assert.ok(remoteCss.includes('#remoteCc .cc-badge.info'), 'neutral blue info badge CSS required');
    assert.ok(/@media\s*\(pointer:\s*coarse\)[\s\S]*#ccModeControlBtn,#ccModeWatchBtn\{min-height:42px\}/.test(remoteCss),
      'coarse pointer 42px touch target CSS required for mode buttons');
    assert.ok(remoteCss.includes('.remote-bar #remoteStartBtn.active,.remote-bar #remoteWatchBtn.active'),
      'toolbar entry button active state CSS required');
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
    assert.equal(h.els.ccModeBadge.className, 'cc-badge info', 'watch badge must use neutral info style, not warn');
    assert.equal(h.els.remoteWrap.classList.contains('is-watch-mode'), true);
    assert.equal(h.els.remoteVkeysToggle.classList.contains('hidden'), true);
    assert.ok(!h.els.ccModeNote.textContent.includes('触控'), 'connected watch note must not claim touch is blocked');
    assert.match(h.els.ccModeNote.textContent, /仅观看画面与声音/);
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
    await new Promise(r => setImmediate(r)); // server mode confirmation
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

    // Failed watch start preserves watch mode intent until explicit disconnect
    await h.sandbox.remoteStop(true);
    h.setStartShouldFail(true);
    await h.sandbox.remoteStart('watch');
    assert.equal(h.getRemote(), null);
    assert.equal(h.getMode(), 'watch', 'failed watch start must preserve watch intent');
    assert.equal(h.els.remoteWrap.classList.contains('is-watch-mode'), true);
    assert.equal(h.els.remoteWatchBtn.classList.contains('active'), true);
    assert.equal(h.els.remoteStartBtn.classList.contains('active'), false);
    assert.match(h.els.ccModeNote.textContent, /下次连接将使用观看模式/);

    // Explicit disconnect resets back to default control mode
    await h.sandbox.remoteStop(true);
    assert.equal(h.getMode(), 'control');
    assert.equal(h.els.remoteWrap.classList.contains('is-watch-mode'), false);
    assert.equal(h.els.remoteStartBtn.classList.contains('active'), true);
    assert.equal(h.els.remoteWatchBtn.classList.contains('active'), false);
  }

  // 6. Wire onclick attributes from admin.html + serialized HTTP fallback in-flight release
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
    await new Promise(r => setImmediate(r)); // server mode confirmation
    assert.equal(h.getMode(), 'control');
    assert.equal(h.els.ccModeControlBtn.classList.contains('active'), true);

    // Simulate HTTP fallback with a real deferred in-flight flush while holding a key & mouse button
    const cur = h.getRemote();
    cur.p2pActive = false;
    cur.p2pDc = null;
    const pending = [];
    h.setApiHook(url => {
      if (url === '/admin/api/remote/input') {
        let resolve, reject;
        const p = new Promise((res, rej) => { resolve = res; reject = rej; });
        pending.push({ resolve, reject });
        return p;
      }
    });
    h.clearLogs();
    h.advance(600);
    h.els.remoteVideo.dispatch('mousedown', { button: 0, clientX: 400, clientY: 300 });
    h.dispatchWin('keydown', { code: 'ShiftLeft', key: 'Shift' });
    assert.equal(h.inputApiCalls().length, 1, 'mousedown should trigger initial HTTP flush');

    // Click #ccModeWatchBtn onclick handler from admin.html while req #1 is still in flight
    vm.runInContext(getOnclick('ccModeWatchBtn'), h.ctx);
    assert.equal(h.getMode(), 'watch');
    assert.equal(h.els.ccModeWatchBtn.classList.contains('active'), true);
    // Must NOT fire concurrent req #2 while req #1 is still pending
    assert.equal(h.inputApiCalls().length, 1, 'no concurrent HTTP release request while first flush is in flight');

    // Resolve req #1 -> req #2 fires in strict order with both Shift key_up and left up
    pending[0].resolve({ ok: true });
    await new Promise(r => setImmediate(r));
    await new Promise(r => setImmediate(r));
    assert.equal(h.inputApiCalls().length, 2, 'release batch should flush right after in-flight request settles');
    const releasedEvs = h.inputApiCalls()[1].body.events;
    assert.ok(releasedEvs.some(e => e.type === 'key_up' && e.key === 'Shift'));
    assert.ok(releasedEvs.some(e => e.type === 'up' && e.button === 'left'));
    pending[1].resolve({ ok: true });
    await new Promise(r => setImmediate(r));

    // Further HTTP input in watch mode must be blocked
    h.clearLogs();
    h.sandbox.remoteQueue({ type: 'key_down', key: 'x' });
    h.sandbox.remoteFlush();
    assert.equal(h.inputApiCalls().length, 0);

    // Click #remoteStartBtn onclick handler from admin.html -> reconnects in control mode
    h.setApiHook(null);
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
    await new Promise(r => setImmediate(r)); // server mode confirmation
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
    await new Promise(r => setImmediate(r)); // server mode confirmation
    h.clearLogs();
    h.sandbox.remoteListFiles('downloads');
    h.els.ccFileList.children[0].click();
    const sent = h.parsedDc();
    assert.ok(sent.some(m => m.type === 'file_list' && m.dir === 'downloads'),
      'file_list should resume after switching back to control mode');
    assert.ok(sent.some(m => m.type === 'file_down_req' && m.dir === 'downloads' && m.name === 'report.pdf'),
      'file_down_req should resume after switching back to control mode');
  }

  // 9. P1-1: HTTP fallback serialized release (queued key_up/up, held mousedown, touch drag, first-req failure, disconnect isolation, resume)
  {
    const makeDeferred = () => {
      let resolve, reject;
      const promise = new Promise((res, rej) => { resolve = res; reject = rej; });
      return { promise, resolve, reject };
    };
    const flushMicrotasks = async () => {
      for (let i = 0; i < 6; i++) await new Promise(r => setImmediate(r));
    };

    // 9a: key_down flushed in flight, key_up queued (heldKeys now empty) -> switch watch -> no concurrent req; req #2 carries key_up
    {
      const h = makeHarness();
      await h.sandbox.remoteStart('control');
      await flushMicrotasks();
      const cur = h.getRemote();
      cur.p2pActive = false; cur.p2pDc = null;
      const defs = [];
      h.setApiHook(url => {
        if (url === '/admin/api/remote/input') {
          const d = makeDeferred(); defs.push(d); return d.promise;
        }
      });
      h.clearLogs();

      h.dispatchWin('keydown', { code: 'KeyA', key: 'a' });
      h.advance(20); // triggers first HTTP flush for key_down('a')
      assert.equal(h.inputApiCalls().length, 1);
      assert.deepEqual(JSON.parse(JSON.stringify(h.inputApiCalls()[0].body.events)), [{ type: 'key_down', key: 'a' }]);

      // User releases 'a' while req #1 is still in flight -> heldKeys is cleared, key_up sits in queue
      h.dispatchWin('keyup', { code: 'KeyA', key: 'a' });
      assert.equal(cur.heldKeys.size, 0);
      assert.equal(h.inputApiCalls().length, 1, 'no concurrent HTTP request during in-flight flush');

      // Switch to watch mode while req #1 is still in flight
      h.sandbox.remoteSetMode('watch');
      assert.equal(h.inputApiCalls().length, 1, 'switching to watch must not launch concurrent HTTP request');

      // Resolve req #1 -> req #2 fires in order with queued key_up('a')
      defs[0].resolve({ ok: true });
      await flushMicrotasks();
      assert.equal(h.inputApiCalls().length, 2);
      assert.deepEqual(JSON.parse(JSON.stringify(h.inputApiCalls()[1].body.events)), [{ type: 'key_up', key: 'a' }]);
      defs[1].resolve({ ok: true });
      await flushMicrotasks();

      // Steady watch mode emits nothing further; switching back to control resumes flush
      h.dispatchWin('keydown', { code: 'KeyB', key: 'b' });
      h.advance(50);
      assert.equal(h.inputApiCalls().length, 2);
      h.sandbox.remoteSetMode('control');
      await new Promise(r => setImmediate(r)); // server mode confirmation
      h.dispatchWin('keydown', { code: 'KeyC', key: 'c' });
      h.advance(20);
      assert.equal(h.inputApiCalls().length, 3);
      assert.deepEqual(JSON.parse(JSON.stringify(h.inputApiCalls()[2].body.events)), [{ type: 'key_down', key: 'c' }]);
      defs[2].resolve({ ok: true });
      await flushMicrotasks();
    }

    // 9b: mousedown flushed in flight -> switch watch -> req #2 releases up; + queued down/up while in flight preserves up
    {
      const h = makeHarness();
      await h.sandbox.remoteStart('control');
      await flushMicrotasks();
      const cur = h.getRemote();
      cur.p2pActive = false; cur.p2pDc = null;
      const defs = [];
      h.setApiHook(url => {
        if (url === '/admin/api/remote/input') {
          const d = makeDeferred(); defs.push(d); return d.promise;
        }
      });
      h.clearLogs();
      h.advance(600);

      // Flush right mousedown immediately (req #1 in flight)
      h.els.remoteVideo.dispatch('mousedown', { button: 2, clientX: 200, clientY: 200 });
      assert.equal(h.inputApiCalls().length, 1);
      assert.equal(h.inputApiCalls()[0].body.events[0].type, 'down');
      assert.equal(h.inputApiCalls()[0].body.events[0].button, 'right');

      // While req #1 is in flight, left down+up are both queued
      h.els.remoteVideo.dispatch('mousedown', { button: 0, clientX: 250, clientY: 250 });
      h.dispatchWin('mouseup', { button: 0, clientX: 250, clientY: 250 });
      assert.equal(h.inputApiCalls().length, 1);

      h.sandbox.remoteSetMode('watch');
      assert.equal(h.inputApiCalls().length, 1);
      defs[0].resolve({ ok: true });
      await flushMicrotasks();
      assert.equal(h.inputApiCalls().length, 2);
      const evs = h.inputApiCalls()[1].body.events;
      assert.ok(evs.some(e => e.type === 'up' && e.button === 'left'), 'queued up(left) must not be lost');
      assert.ok(evs.some(e => e.type === 'up' && e.button === 'right'), 'held right button must be released');
      assert.equal(evs.some(e => e.type === 'down'), false, 'unsent down must not leak after switching to watch');
      defs[1].resolve({ ok: true });
      await flushMicrotasks();
    }

    // 9c: touch drag release merged in order after in-flight req #1, even if req #1 REJECTS
    {
      const h = makeHarness();
      await h.sandbox.remoteStart('control');
      await flushMicrotasks();
      const cur = h.getRemote();
      cur.p2pActive = false; cur.p2pDc = null;
      const defs = [];
      h.setApiHook(url => {
        if (url === '/admin/api/remote/input') {
          const d = makeDeferred(); defs.push(d); return d.promise;
        }
      });
      h.clearLogs();

      // Start touch drag -> emits move + down(left) as req #1 (in flight)
      h.els.remoteVideo.dispatch('touchstart', { touches: [{ clientX: 100, clientY: 200 }] });
      h.advance(20);
      h.els.remoteVideo.dispatch('touchmove', { touches: [{ clientX: 160, clientY: 200 }] });
      assert.equal(h.inputApiCalls().length, 1);

      h.sandbox.remoteSetMode('watch');
      assert.equal(h.inputApiCalls().length, 1);

      // Reject req #1 -> req #2 MUST still fire to release touch drag up(left)
      defs[0].reject(new Error('network blip'));
      await flushMicrotasks();
      assert.equal(h.inputApiCalls().length, 2, 'must still send release batch after first request fails');
      const evs = h.inputApiCalls()[1].body.events;
      assert.ok(evs.some(e => e.type === 'up' && e.button === 'left'), 'touch drag release up(left) sent in order');
      defs[1].resolve({ ok: true });
      await flushMicrotasks();
    }

    // 9d: if disconnected while req #1 is in flight, settling req #1 must NOT send to old session
    {
      const h = makeHarness();
      await h.sandbox.remoteStart('control');
      await flushMicrotasks();
      const cur = h.getRemote();
      cur.p2pActive = false; cur.p2pDc = null;
      const defs = [];
      h.setApiHook(url => {
        if (url === '/admin/api/remote/input') {
          const d = makeDeferred(); defs.push(d); return d.promise;
        }
      });
      h.clearLogs();
      h.advance(600);
      h.els.remoteVideo.dispatch('mousedown', { button: 0, clientX: 100, clientY: 100 });
      assert.equal(h.inputApiCalls().length, 1);
      h.sandbox.remoteSetMode('watch');
      await h.sandbox.remoteStop(true);
      defs[0].resolve({ ok: true });
      await flushMicrotasks();
      assert.equal(h.inputApiCalls().length, 1, 'must not send release events to disconnected old session');
    }
  }

  // 10. P1-2: remoteUploadFile checks mode/session after every await (arrayBuffer & final 8ms throttle)
  {
    const flushMicrotasks = async () => {
      for (let i = 0; i < 6; i++) await new Promise(r => setImmediate(r));
    };

    // 10a: switch to watch while file.arrayBuffer() is pending -> ZERO DC frames (no file_up_start)
    {
      const h = makeHarness();
      await h.sandbox.remoteStart('control');
      await flushMicrotasks();
      h.clearLogs();

      let resolveBuf;
      const fakeFile = {
        name: 'doc.bin',
        size: 1024,
        arrayBuffer: () => new Promise(res => { resolveBuf = res; }),
      };
      const upPromise = h.sandbox.remoteUploadFile(fakeFile);
      assert.equal(h.dcSent.length, 0, 'file_up_start must not be sent before arrayBuffer resolves');

      h.sandbox.remoteSetMode('watch');
      resolveBuf(new Uint8Array(1024).buffer);
      await upPromise;
      assert.equal(h.dcSent.length, 0, 'switching to watch during arrayBuffer must emit zero DC frames');
      assert.match(h.els.ccFileStatus.textContent, /观看模式/);
    }

    // 10b: 8-chunk (128 KiB) file hits 8ms throttle on final chunk -> switch watch during throttle -> no file_up_end
    {
      const h = makeHarness();
      await h.sandbox.remoteStart('control');
      await flushMicrotasks();
      h.clearLogs();

      const size = 16384 * 8;
      const fakeFile = {
        name: 'eight-chunks.bin',
        size,
        arrayBuffer: async () => new Uint8Array(size).buffer,
      };
      const upPromise = h.sandbox.remoteUploadFile(fakeFile);
      await flushMicrotasks();
      // 1 start + 8 chunks sent; currently paused inside the 8ms throttle before file_up_end
      const beforeSwitch = h.parsedDc();
      assert.equal(beforeSwitch[0].type, 'file_up_start');
      assert.equal(beforeSwitch.filter(m => m.type === 'file_up_chunk').length, 8);
      assert.equal(beforeSwitch.some(m => m.type === 'file_up_end'), false);

      // Switch to watch during the final 8ms throttle, then advance timers
      h.sandbox.remoteSetMode('watch');
      h.clearLogs();
      h.advance(50);
      await upPromise;
      assert.equal(h.dcSent.length, 0, 'must not send file_up_end or any frame after switching to watch during throttle');
      assert.match(h.els.ccFileStatus.textContent, /观看模式/);

      // Switch back to control -> new upload completes normally with file_up_end
      h.sandbox.remoteSetMode('control');
      await new Promise(r => setImmediate(r)); // server mode confirmation
      h.clearLogs();
      const smallFile = {
        name: 'ok.txt',
        size: 16,
        arrayBuffer: async () => new Uint8Array(16).buffer,
      };
      await h.sandbox.remoteUploadFile(smallFile);
      const types = h.parsedDc().map(m => m.type);
      assert.deepEqual(types, ['file_up_start', 'file_up_chunk', 'file_up_end']);
    }
  }

  // 11. P1-3: deferred remoteStart cancelled by remoteStop or superseded by newer remoteStart
  {
    const makeDeferred = () => {
      let resolve, reject;
      const promise = new Promise((res, rej) => { resolve = res; reject = rej; });
      return { promise, resolve, reject };
    };
    const flushMicrotasks = async () => {
      for (let i = 0; i < 6; i++) await new Promise(r => setImmediate(r));
    };
    const mkStartPayload = sid => ({
      session_id: sid, real_w: 1920, real_h: 1080, tier: 0, fps: 30,
      bitrate_kbps: 4000, stream_w: 1920, stream_h: 1080,
      whep_url: 'http://example/whep', view_user: 'u', view_key: 'k', channel: 'direct',
    });

    // 11a: watch start pending -> user clicks remoteStop() -> mode resets to control; late response stays null, no WHEP/P2P, stale session cleaned up
    {
      const h = makeHarness();
      const dStart = makeDeferred();
      h.setApiHook(url => {
        if (url === '/admin/api/remote/start') return dStart.promise;
      });
      h.resetFetchCalls();

      const startP = h.sandbox.remoteStart('watch');
      await flushMicrotasks();
      assert.equal(h.getMode(), 'watch');
      assert.equal(h.getRemote(), null);

      // User clicks Disconnect while /remote/start is still pending
      await h.sandbox.remoteStop(true);
      assert.equal(h.getMode(), 'control');
      assert.equal(h.getRemote(), null);
      assert.equal(h.els.ccModeControlBtn.classList.contains('active'), true);

      // Late start response arrives -> must NOT attach remote, must NOT start WHEP/P2P, must clean up stale session
      dStart.resolve(mkStartPayload('sess-stale-1'));
      await startP;
      await flushMicrotasks();
      assert.equal(h.getRemote(), null, 'late start response must not populate remote after disconnect');
      assert.equal(h.getMode(), 'control');
      assert.equal(h.getFetchCalls(), 0, 'cancelled start must not connect WHEP');
      assert.equal(h.apiCalls.some(c => c.url === '/admin/api/remote/webrtc_offer'), false, 'cancelled start must not connect P2P');
      assert.ok(h.apiCalls.some(c => c.url === '/admin/api/remote/stop' && c.body.session_id === 'sess-stale-1'),
        'stale server session must be stopped best-effort');
      assert.equal(h.intervals.size, 0, 'progress timer must be cleared');
    }

    // 11b: two overlapping starts (watch then control) -> late first response is cleaned up without touching second session
    {
      const h = makeHarness();
      const startDefs = [];
      h.setApiHook(url => {
        if (url === '/admin/api/remote/start') {
          const d = makeDeferred(); startDefs.push(d); return d.promise;
        }
      });

      const p1 = h.sandbox.remoteStart('watch');
      await flushMicrotasks();
      const p2 = h.sandbox.remoteStart('control');
      await flushMicrotasks();
      assert.equal(startDefs.length, 2);

      // Second start resolves first
      startDefs[1].resolve(mkStartPayload('sess-new'));
      await p2;
      await flushMicrotasks();
      assert.equal(h.getRemote().session_id, 'sess-new');
      assert.equal(h.getMode(), 'control');

      // First (stale) start resolves late -> cleans up sess-old only, never touches sess-new
      startDefs[0].resolve(mkStartPayload('sess-old'));
      await p1;
      await flushMicrotasks();
      assert.equal(h.getRemote().session_id, 'sess-new', 'late stale start must not overwrite active session');
      assert.equal(h.getMode(), 'control');
      assert.ok(h.apiCalls.some(c => c.url === '/admin/api/remote/stop' && c.body.session_id === 'sess-old'),
        'superseded session must be cleaned up');
      assert.equal(h.apiCalls.some(c => c.url === '/admin/api/remote/stop' && c.body.session_id === 'sess-new'), false,
        'active session must NOT be stopped');
    }
  }

  // 12. P1-4: fullscreen keyboard lock epoch prevents late reject fallback or late resolve from re-locking in watch mode
  {
    const makeDeferred = () => {
      let resolve, reject;
      const promise = new Promise((res, rej) => { resolve = res; reject = rej; });
      return { promise, resolve, reject };
    };
    const flushMicrotasks = async () => {
      for (let i = 0; i < 6; i++) await new Promise(r => setImmediate(r));
    };

    // 12a: first lock(list) pending -> switch watch -> first lock rejects -> NO fallback lock() calls
    {
      const h = makeHarness();
      await h.sandbox.remoteStart('control');
      await flushMicrotasks();
      const d1 = makeDeferred();
      h.setKbLockHook(() => d1.promise);
      h.clearLogs();

      h.doc.fullscreenElement = h.els.remoteWrap;
      h.doc.dispatch('fullscreenchange');
      assert.equal(h.kbCalls.filter(c => c.type === 'lock').length, 1);

      // Switch to watch while first lock(list) is still pending
      h.sandbox.remoteSetMode('watch');
      assert.equal(h.getMode(), 'watch');
      assert.equal(h.isKeysLocked(), false);

      // First lock rejects -> must NOT invoke fallback lock() or lock(['Escape'])
      d1.reject(new Error('first lock failed'));
      await flushMicrotasks();
      assert.equal(h.kbCalls.filter(c => c.type === 'lock').length, 1, 'no fallback lock() allowed after switching to watch');
      assert.equal(h.getMode(), 'watch');
      assert.equal(h.isKeysLocked(), false);
      assert.equal(h.els.ccLockBadge.textContent, '观看模式');
    }

    // 12b: first lock(list) pending -> switch watch -> first lock resolves late -> unlocks & never marks locked; switch back to control re-locks
    {
      const h = makeHarness();
      await h.sandbox.remoteStart('control');
      await flushMicrotasks();
      const d1 = makeDeferred();
      let useDeferred = true;
      h.setKbLockHook(() => useDeferred ? d1.promise : Promise.resolve());
      h.clearLogs();

      h.doc.fullscreenElement = h.els.remoteWrap;
      h.doc.dispatch('fullscreenchange');
      assert.equal(h.kbCalls.filter(c => c.type === 'lock').length, 1);

      h.sandbox.remoteSetMode('watch');
      const unlocksBefore = h.kbCalls.filter(c => c.type === 'unlock').length;
      d1.resolve();
      await flushMicrotasks();
      assert.equal(h.isKeysLocked(), false, 'late lock resolve must not mark keys locked in watch mode');
      assert.equal(h.els.ccLockBadge.textContent, '观看模式');
      assert.ok(h.kbCalls.filter(c => c.type === 'unlock').length > unlocksBefore,
        'late lock resolve in watch mode must unlock immediately');

      // Switch back to control while still fullscreen -> cleanly re-locks
      useDeferred = false;
      h.sandbox.remoteSetMode('control');
      await new Promise(r => setImmediate(r)); // server mode confirmation
      await flushMicrotasks();
      assert.equal(h.isKeysLocked(), true);
      assert.equal(h.els.ccLockBadge.textContent, '已锁键');
    }
  }

  // 13. P2: window blur & visibilitychange release heldKeys, heldButtons, touch drag & long-press timer in control mode; watch mode sends nothing
  {
    const flushMicrotasks = async () => {
      for (let i = 0; i < 6; i++) await new Promise(r => setImmediate(r));
    };

    // 13a: blur in control mode releases held key + held mouse button + touch drag and cancels pending long-press timer
    {
      const h = makeHarness();
      await h.sandbox.remoteStart('control');
      await flushMicrotasks();
      const v = h.els.remoteVideo;

      h.advance(600);
      h.dispatchWin('keydown', { code: 'AltLeft', key: 'Alt' });
      v.dispatch('mousedown', { button: 2, clientX: 300, clientY: 200 });
      // Start touch drag (holds left button)
      v.dispatch('touchstart', { touches: [{ clientX: 100, clientY: 100 }] });
      h.advance(20);
      v.dispatch('touchmove', { touches: [{ clientX: 160, clientY: 100 }] });

      h.clearLogs();
      h.dispatchWin('blur');
      const released = h.parsedDc().flatMap(x => Array.isArray(x) ? x : [x]);
      assert.ok(released.some(e => e.type === 'key_up' && e.key === 'Alt'), 'blur must release held key');
      assert.ok(released.some(e => e.type === 'up' && e.button === 'right'), 'blur must release held mouse button');
      assert.ok(released.some(e => e.type === 'up' && e.button === 'left'), 'blur must release active touch drag');

      // Pending long-press timer cancelled by blur -> advancing 600ms must NOT emit right click
      h.clearLogs();
      v.dispatch('touchstart', { touches: [{ clientX: 200, clientY: 200 }] });
      h.advance(200);
      h.dispatchWin('blur');
      h.advance(600);
      assert.equal(h.dcSent.length, 0, 'blur must cancel touch long-press timer');
    }

    // 13b: visibilitychange (hidden) in control mode releases held buttons/keys & cancels long-press; watch mode emits zero
    {
      const h = makeHarness();
      await h.sandbox.remoteStart('control');
      await flushMicrotasks();
      const v = h.els.remoteVideo;

      h.advance(600);
      h.dispatchWin('keydown', { code: 'ControlLeft', key: 'Control' });
      v.dispatch('mousedown', { button: 0, clientX: 200, clientY: 200 });
      v.dispatch('touchstart', { touches: [{ clientX: 220, clientY: 220 }] });

      h.clearLogs();
      h.doc.hidden = true;
      h.doc.dispatch('visibilitychange');
      const released = h.parsedDc().flatMap(x => Array.isArray(x) ? x : [x]);
      assert.ok(released.some(e => e.type === 'key_up' && e.key === 'Control'));
      assert.ok(released.some(e => e.type === 'up' && e.button === 'left'));
      h.clearLogs();
      h.advance(700);
      assert.equal(h.dcSent.length, 0, 'hidden visibilitychange must cancel touch long-press timer');

      // Watch mode: blur / visibilitychange only cleans up locally, zero outbound sends
      h.doc.hidden = false;
      h.sandbox.remoteSetMode('watch');
      h.clearLogs();
      h.dispatchWin('blur');
      h.doc.hidden = true;
      h.doc.dispatch('visibilitychange');
      assert.equal(h.dcSent.length, 0);
      assert.equal(h.inputApiCalls().length, 0);
    }
  }

  // 14. Mac TCC permission failure preserves watch intent, hides/disables open-settings CTA in watch mode, and restores on control mode
  {
    const flushMicrotasks = async () => {
      for (let i = 0; i < 6; i++) await new Promise(r => setImmediate(r));
    };
    const h = makeHarness({ host: 'yy' });
    let failTcc = true;
    h.setApiHook(url => {
      if (url === '/admin/api/remote/start' && failTcc) {
        return Promise.reject(new Error('tcc_screen_recording'));
      }
    });

    await h.sandbox.remoteStart('watch');
    await flushMicrotasks();
    assert.equal(h.getRemote(), null);
    assert.equal(h.getMode(), 'watch', 'Mac TCC failure from watch entry must preserve watch mode');
    assert.equal(h.els.remoteTccGuide.classList.contains('hidden'), false);
    assert.equal(h.els.remoteTccOpenBtn.disabled, true, 'open Mac settings CTA must be disabled in watch mode');
    assert.equal(h.els.remoteTccOpenBtn.classList.contains('hidden'), true, 'open Mac settings CTA must be hidden in watch mode');
    assert.equal(h.els.tccOpenScreenBtn.disabled, true);
    assert.equal(h.els.tccOpenScreenBtn.classList.contains('hidden'), true);
    assert.equal(h.els.tccOpenAxBtn.disabled, true);
    assert.equal(h.els.tccOpenAxBtn.classList.contains('hidden'), true);
    assert.match(h.els.remoteTccGuideText.textContent, /当前为观看模式，不能操作被控端/);

    // Direct remoteOpenMacTcc still sends zero tool calls
    h.clearLogs();
    await h.sandbox.remoteOpenMacTcc('screen');
    assert.equal(h.apiCalls.some(c => c.url === '/admin/api/tool'), false);

    // Switching to control mode refreshes TCC guide & restores open-settings button
    h.sandbox.remoteSetMode('control');
    await new Promise(r => setImmediate(r)); // server mode confirmation
    assert.equal(h.els.remoteTccOpenBtn.disabled, false);
    assert.equal(h.els.remoteTccOpenBtn.classList.contains('hidden'), false);
    assert.equal(h.els.tccOpenScreenBtn.disabled, false);
    assert.equal(h.els.tccOpenScreenBtn.classList.contains('hidden'), false);

    // Switch back to watch, fix permission, retry via remoteRetryMacTcc -> reconnects in watch mode
    h.sandbox.remoteSetMode('watch');
    assert.equal(h.els.remoteTccOpenBtn.disabled, true);
    failTcc = false;
    h.sandbox.remoteRetryMacTcc();
    await flushMicrotasks();
    assert.ok(h.getRemote(), 'retry after fixing permission should connect');
    assert.equal(h.getMode(), 'watch', 'remoteRetryMacTcc after TCC fix must reconnect in watch mode');
    assert.equal(h.els.remoteTccGuide.classList.contains('hidden'), true, 'guide hidden once permissions are granted');
  }

  // 15. Pseudo-fullscreen (is-pseudo-fs) restores keyboard lock on watch -> control and unlocks on exit
  {
    const flushMicrotasks = async () => {
      for (let i = 0; i < 6; i++) await new Promise(r => setImmediate(r));
    };
    const h = makeHarness();
    // Force pseudo-fullscreen fallback (no native requestFullscreen)
    h.els.remoteWrap.requestFullscreen = undefined;
    h.els.remoteWrap.webkitRequestFullscreen = undefined;

    await h.sandbox.remoteStart('watch');
    await flushMicrotasks();
    h.clearLogs();

    h.sandbox.remoteFullscreen();
    assert.equal(h.els.remoteWrap.classList.contains('is-pseudo-fs'), true);
    assert.equal(h.isKeysLocked(), false, 'watch mode in pseudo-fs must not lock keys');

    // Switch to control while in pseudo-fs -> must lock keyboard
    h.sandbox.remoteSetMode('control');
    await new Promise(r => setImmediate(r)); // server mode confirmation
    await flushMicrotasks();
    assert.equal(h.kbCalls.some(c => c.type === 'lock'), true, 'watch -> control in pseudo-fs must restore key lock');
    assert.equal(h.isKeysLocked(), true);

    // Exit pseudo-fs -> unlocks keys
    h.clearLogs();
    h.sandbox.remoteFullscreen();
    assert.equal(h.els.remoteWrap.classList.contains('is-pseudo-fs'), false);
    assert.equal(h.kbCalls.some(c => c.type === 'unlock'), true);
    assert.equal(h.isKeysLocked(), false);
  }

  // 16. Entry button active state sync + same-host same-mode idempotency + host-switch reconnect
  {
    const flushMicrotasks = async () => {
      for (let i = 0; i < 6; i++) await new Promise(r => setImmediate(r));
    };
    const h = makeHarness({ host: 'lenovo' });
    // Initial state: control entry active
    assert.equal(h.els.remoteStartBtn.classList.contains('active'), true);
    assert.equal(h.els.remoteWatchBtn.classList.contains('active'), false);

    // Connect watch on lenovo
    await h.sandbox.remoteStart('watch');
    await flushMicrotasks();
    const sidWatch = h.getRemote().session_id;
    assert.equal(h.getRemote().host, 'lenovo');
    assert.equal(h.els.remoteWatchBtn.classList.contains('active'), true);
    assert.equal(h.els.remoteWatchBtn.getAttribute('aria-pressed'), 'true');
    assert.equal(h.els.remoteStartBtn.classList.contains('active'), false);
    assert.equal(h.els.remoteStartBtn.getAttribute('aria-pressed'), 'false');

    // Click watch entry again on same host -> idempotent (zero stop/start/WHEP)
    h.clearLogs();
    h.resetFetchCalls();
    await h.sandbox.remoteStart('watch');
    await flushMicrotasks();
    assert.equal(h.getRemote().session_id, sidWatch);
    assert.equal(h.apiCalls.length, 0, 'same host + same watch mode must not call stop/start');
    assert.equal(h.getFetchCalls(), 0, 'same host + same watch mode must not reconnect WHEP');
    assert.ok(h.toasts.some(t => t.includes('已在观看模式')));

    // Switch to control in CC -> toolbar entry buttons stay in sync; clicking control entry is idempotent
    h.sandbox.remoteSetMode('control');
    await new Promise(r => setImmediate(r)); // server mode confirmation
    assert.equal(h.els.remoteStartBtn.classList.contains('active'), true);
    assert.equal(h.els.remoteWatchBtn.classList.contains('active'), false);
    h.clearLogs();
    h.resetFetchCalls();
    await h.sandbox.remoteStart();
    await flushMicrotasks();
    assert.equal(h.getRemote().session_id, sidWatch);
    assert.equal(h.apiCalls.length, 0, 'same host + same control mode must not call stop/start');
    assert.equal(h.getFetchCalls(), 0);
    assert.ok(h.toasts.some(t => t.includes('已在操控模式')));

    // Switch host to 'yy' and click control entry -> different host MUST reconnect
    h.els.remoteHost.value = 'yy';
    h.clearLogs();
    await h.sandbox.remoteStart();
    await flushMicrotasks();
    assert.notEqual(h.getRemote().session_id, sidWatch, 'changing host must reconnect');
    assert.equal(h.getRemote().host, 'yy');
    assert.equal(h.getMode(), 'control');

    // Same host 'yy' connected in control -> click top #remoteWatchBtn (admin.html onclick) switches mode instantly without reconnecting
    const getOnclick = id => {
      const m = adminHtml.match(new RegExp(`id="${id}"[^>]*onclick="([^"]+)"`));
      assert.ok(m, `missing onclick for #${id}`);
      return m[1];
    };
    const sidYyCtrl = h.getRemote().session_id;
    const whepPcYyCtrl = h.getRemote().pc;
    const pcYyCtrl = h.getRemote().p2pPc;
    const dcYyCtrl = h.getRemote().p2pDc;
    const intervalCountBefore = h.intervals.size;
    h.doc.fullscreenElement = h.els.remoteWrap;
    h.doc.dispatch('fullscreenchange');
    await flushMicrotasks();
    assert.equal(h.isKeysLocked(), true);
    h.dispatchWin('keydown', { code: 'KeyA', key: 'a' });
    h.clearLogs();
    h.resetFetchCalls();

    await vm.runInContext(getOnclick('remoteWatchBtn'), h.ctx);
    await flushMicrotasks();
    assert.equal(h.getRemote().session_id, sidYyCtrl, 'same-host control -> watch via top button must NOT reconnect');
    assert.equal(h.getRemote().pc, whepPcYyCtrl, 'WHEP PeerConnection must remain intact');
    assert.equal(whepPcYyCtrl.closed, false);
    assert.equal(h.getRemote().p2pPc, pcYyCtrl, 'P2P PeerConnection must remain intact');
    assert.equal(h.getRemote().p2pDc, dcYyCtrl, 'P2P DataChannel must remain intact');
    assert.equal(pcYyCtrl.closed, false);
    assert.equal(h.intervals.size, intervalCountBefore, 'must not leak progress interval timer');
    assert.equal(h.apiCalls.some(c => c.url === '/admin/api/remote/stop' || c.url === '/admin/api/remote/start' || c.url === '/admin/api/remote/webrtc_offer'), false);
    assert.equal(h.getFetchCalls(), 0, 'must not reconnect WHEP');
    assert.equal(vm.runInContext('remoteStarting', h.ctx), false);
    assert.equal(h.getMode(), 'watch');
    assert.equal(h.els.remoteWatchBtn.classList.contains('active'), true);
    assert.equal(h.els.remoteStartBtn.classList.contains('active'), false);
    assert.equal(h.els.ccModeWatchBtn.classList.contains('active'), true);
    assert.equal(h.isKeysLocked(), false, 'switching to watch via top button must unlock keys');
    // Held key 'a' must be safely released before watch blocks further input
    const releasedOnSwitch = h.parsedDc().flatMap(x => Array.isArray(x) ? x : [x]);
    assert.ok(releasedOnSwitch.some(e => e.type === 'key_up' && e.key === 'a'));
    h.clearLogs();
    h.dispatchWin('keydown', { code: 'KeyB', key: 'b' });
    assert.equal(h.dcSent.length, 0, 'watch input blocking active after top-button switch');

    // Click top #remoteStartBtn (admin.html onclick) while still on same host 'yy' -> switches back to control instantly without reconnecting
    h.clearLogs();
    h.resetFetchCalls();
    await vm.runInContext(getOnclick('remoteStartBtn'), h.ctx);
    await flushMicrotasks();
    assert.equal(h.getRemote().session_id, sidYyCtrl, 'same-host watch -> control via top button must NOT reconnect');
    assert.equal(h.getRemote().pc, whepPcYyCtrl);
    assert.equal(whepPcYyCtrl.closed, false);
    assert.equal(h.getRemote().p2pPc, pcYyCtrl);
    assert.equal(h.getRemote().p2pDc, dcYyCtrl);
    assert.equal(pcYyCtrl.closed, false);
    assert.equal(h.intervals.size, intervalCountBefore);
    assert.equal(h.apiCalls.some(c => c.url === '/admin/api/remote/stop' || c.url === '/admin/api/remote/start' || c.url === '/admin/api/remote/webrtc_offer'), false);
    assert.equal(h.getFetchCalls(), 0);
    assert.equal(vm.runInContext('remoteStarting', h.ctx), false);
    assert.equal(h.getMode(), 'control');
    assert.equal(h.els.remoteStartBtn.classList.contains('active'), true);
    assert.equal(h.els.remoteWatchBtn.classList.contains('active'), false);
    assert.equal(h.els.ccModeControlBtn.classList.contains('active'), true);
    assert.equal(h.isKeysLocked(), true, 'switching back to control in fullscreen via top button restores key lock');
    h.clearLogs();
    h.dispatchWin('keydown', { code: 'KeyC', key: 'c' });
    h.advance(20);
    assert.ok(h.parsedDc().flatMap(x => Array.isArray(x) ? x : [x]).some(e => e.type === 'key_down' && e.key === 'c'),
      'keyboard input restored after top-button switch back to control');

    // Explicit {force: true} on same host + same mode MUST still reconnect
    await h.sandbox.remoteStart('control', { force: true });
    await flushMicrotasks();
    assert.notEqual(h.getRemote().session_id, sidYyCtrl, 'force:true must reconnect even on same host & mode');
    assert.equal(h.getRemote().host, 'yy');
    assert.equal(h.getMode(), 'control');
  }

  // 17. Server-side mode sync: start carries mode, switches call
  // /remote/mode without reconnecting, server refusal wins.
  {
    const flushMicrotasks = async () => {
      for (let i = 0; i < 6; i++) await new Promise(r => setImmediate(r));
    };
    const h = makeHarness({ host: 'lenovo' });
    await h.sandbox.remoteStart('watch');
    await flushMicrotasks();
    const startCall = h.apiCalls.find(
      c => c.url === '/admin/api/remote/start');
    assert.equal(startCall.body.mode, 'watch',
      'start must tell the gateway the initial mode');
    h.clearLogs();
    h.sandbox.remoteSetMode('control');
    await flushMicrotasks();
    const modeCall = h.apiCalls.find(
      c => c.url === '/admin/api/remote/mode');
    assert.ok(modeCall, 'switch must notify the gateway');
    assert.equal(modeCall.body.mode, 'control');
    assert.equal(modeCall.body.session_id, h.getRemote().session_id);
    assert.equal(h.getMode(), 'control');
    // Server says this session is watch-capability: UI must fall
    // back to watch instead of pretending control works.
    h.sandbox.remoteSetMode('watch');
    await flushMicrotasks();
    h.setApiHook((url) => {
      if (url === '/admin/api/remote/mode') {
        return { ok: true, mode: 'watch', capability: 'watch',
                 permission_enforced: true };
      }
      return undefined;
    });
    h.sandbox.remoteSetMode('control');
    await flushMicrotasks();
    assert.equal(h.getMode(), 'watch',
      'server watch refusal must override optimistic control UI');
    h.setApiHook(null);
  }

  console.log('test_remote_watch_mode: all checks passed');
}

main().catch(err => {
  console.error(err);
  process.exit(1);
});
