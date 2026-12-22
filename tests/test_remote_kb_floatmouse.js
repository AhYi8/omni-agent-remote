#!/usr/bin/env node
'use strict';
const assert = require('assert');
const fs = require('fs');
const path = require('path');
const vm = require('vm');

const ROOT = path.resolve(__dirname, '..');
const remoteJs = fs.readFileSync(path.join(ROOT, 'remote.js'), 'utf8');
const remoteCss = fs.readFileSync(path.join(ROOT, 'remote.css'), 'utf8');
const adminHtml = fs.readFileSync(path.join(ROOT, 'admin.html'), 'utf8');

// 1. Static HTML & CSS assertions
assert(adminHtml.includes('id="remoteKbBtn"'), 'toolbar keyboard button required');
assert(adminHtml.includes('id="remoteFloatMouseToggle"'), 'toolbar float mouse toggle required');
const gatewayVersion = fs.readFileSync(path.join(ROOT, 'gateway_common.py'), 'utf8')
  .match(/VERSION = "([^"]+)"/)[1];
assert(adminHtml.includes(`/static/remote.css?v=${gatewayVersion}`), 'remote.css cache-bust matches gateway version');
assert(adminHtml.includes(`/static/remote.js?v=${gatewayVersion}`), 'remote.js cache-bust matches gateway version');
assert(remoteCss.includes('#remoteFloatMouse'), 'floating mouse CSS required');
assert(remoteCss.includes('#remoteKbBar'), 'mobile keyboard bar CSS required');
assert(remoteCss.includes('#remoteKbFab'), 'fullscreen keyboard FAB CSS required');
assert(remoteCss.includes('#remoteKbBar.hidden'), '#remoteKbBar.hidden must override display:flex');

function makeHarness(maxTouchPoints = 5, opts = {}) {
  const queued = [];
  const toasts = [];
  let now = 1000;
  const els = {};

  function makeEl(id, tag = 'div') {
    const listeners = {};
    const classes = new Set();
    const el = {
      id,
      tagName: tag.toUpperCase(),
      style: {},
      textContent: '',
      value: '',
      hidden: false,
      composing: false,
      clientWidth: 400,
      clientHeight: 800,
      offsetWidth: id === 'remoteFloatMouse' ? 46 : 100,
      offsetHeight: id === 'remoteFloatMouse' ? 46 : 40,
      videoWidth: 1920,
      videoHeight: 1080,
      children: [],
      _sub: {},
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
      classList: {
        add: c => classes.add(c),
        remove: c => classes.delete(c),
        contains: c => classes.has(c),
        toggle: (c, force) => {
          if (force === undefined) {
            if (classes.has(c)) classes.delete(c); else classes.add(c);
          } else {
            if (force) classes.add(c); else classes.delete(c);
          }
        },
      },
      appendChild(child) {
        this.children.push(child);
        if (child.id) els[child.id] = child;
      },
      querySelector(sel) {
        return this._sub[sel] || null;
      },
      focus() { doc.activeElement = this; },
      blur() { if (doc.activeElement === this) doc.activeElement = null; },
      click() { this.dispatch('click'); },
      getBoundingClientRect() {
        return { left: parseFloat(this.style.left) || 0, top: parseFloat(this.style.top) || 0, width: this.clientWidth, height: this.clientHeight };
      },
      addEventListener(type, fn) { (listeners[type] = listeners[type] || []).push(fn); },
      dispatch(type, ev = {}) {
        ev.preventDefault = ev.preventDefault || (() => { ev.defaultPrevented = true; });
        ev.stopPropagation = ev.stopPropagation || (() => { ev.stopped = true; });
        for (const fn of (listeners[type] || [])) fn(ev);
      },
    };
    return el;
  }

  els.remoteWrap = makeEl('remoteWrap');
  els.remoteVideo = makeEl('remoteVideo', 'video');
  els.remoteInfo = makeEl('remoteInfo', 'span');
  els.remoteHost = makeEl('remoteHost', 'select');
  els.remoteKbBtn = makeEl('remoteKbBtn', 'button');
  els.remoteKbBtn.classList.add('hidden');
  els.remoteFloatMouseToggle = makeEl('remoteFloatMouseToggle', 'button');
  els.remoteFloatMouseToggle.classList.add('hidden');

  const doc = {
    activeElement: null,
    fullscreenElement: null,
    hidden: false,
    getElementById: id => els[id] || null,
    querySelectorAll: () => [],
    createElement: tag => makeEl('', tag),
    addEventListener() {},
  };

  const vvListeners = {};
  const vv = {
    height: 800,
    offsetTop: 0,
    addEventListener(type, fn) { (vvListeners[type] = vvListeners[type] || []).push(fn); },
    dispatch(type) { for (const fn of (vvListeners[type] || [])) fn(); },
  };

  const sandbox = {
    console, Math, Date, JSON, Set, Map, Promise, parseInt, parseFloat,
    performance: { now: () => now },
    setTimeout: fn => { fn(); return 0; },
    clearTimeout() {},
    setInterval: () => 0,
    clearInterval() {},
    localStorage: { getItem: () => null, setItem() {} },
    navigator: { maxTouchPoints, vibrate: () => true },
    screen: {},
    innerWidth: opts.innerWidth || (maxTouchPoints > 0 ? 430 : 1440),
    innerHeight: 800,
    visualViewport: vv,
    matchMedia: q => ({ matches: q === '(pointer: coarse)' ? (opts.coarse ?? maxTouchPoints > 0) : q === '(hover: none)' ? (opts.noHover ?? maxTouchPoints > 0) : false, addEventListener() {} }),
    document: doc,
    window: null,
    $: id => els[id] || null,
    toast: msg => toasts.push(msg),
    api: async () => ({ ok: true }),
    addEventListener() {},
  };
  sandbox.window = sandbox;
  sandbox.window.document = doc;
  sandbox.window.screen = {};
  sandbox.window.visualViewport = vv;
  const winListeners = {};
  sandbox.window.addEventListener = (t, fn) => { (winListeners[t] = winListeners[t] || []).push(fn); };
  sandbox.__dispatchWin = t => (winListeners[t] || []).forEach(fn => fn());

  const ctx = vm.createContext(sandbox);
  vm.runInContext(remoteJs, ctx, { filename: 'remote.js' });
  vm.runInContext('remote = {session_id: "s1", queue: [], timer: null, heldKeys: new Set()};', ctx);
  sandbox.__queued = queued;
  vm.runInContext('remoteQueue = ev => __queued.push(ev);', ctx);

  return { ctx, sandbox, els, doc, vv, queued, toasts };
}

// 2. Desktop isolation: floating mouse & FAB must NOT be created/shown on desktop
{
  const h = makeHarness(0);
  assert.strictEqual(h.els.remoteFloatMouse, undefined, 'desktop must not create floating mouse');
  assert(h.els.remoteFloatMouseToggle.classList.contains('hidden'), 'desktop must keep toggle hidden');
  assert.strictEqual(h.els.remoteKbFab, undefined, 'desktop must not show mobile keyboard FAB');
  assert(h.els.remoteKbBtn.classList.contains('hidden'), 'desktop must keep toolbar keyboard button hidden');
  assert(h.els.remoteKbBar.classList.contains('hidden'), 'desktop must keep bottom keyboard bar hidden');
}

// 2b. Windows touch laptop (fine pointer + wide screen) must stay in desktop mode; resize toggles cleanly
{
  const h = makeHarness(5, { innerWidth: 1440, coarse: false, noHover: false });
  assert.strictEqual(h.els.remoteFloatMouse, undefined, 'touch laptop wide screen must hide float mouse');
  assert(h.els.remoteKbBtn.classList.contains('hidden'), 'touch laptop wide screen must hide keyboard button');
  assert(h.els.remoteKbBar.classList.contains('hidden'), 'touch laptop wide screen must hide keyboard bar');
  assert(h.els.remoteFloatMouseToggle.classList.contains('hidden'), 'touch laptop wide screen must hide toggle');
  // Shrink viewport <= 900 -> mobile UI appears
  h.sandbox.innerWidth = 430;
  h.sandbox.__dispatchWin('resize');
  assert(h.els.remoteFloatMouse && !h.els.remoteFloatMouse.classList.contains('hidden'), 'narrow touch viewport shows float mouse');
  assert(!h.els.remoteKbBtn.classList.contains('hidden'), 'narrow touch viewport shows keyboard button');
  assert(!h.els.remoteKbFab.classList.contains('hidden'), 'narrow touch viewport shows keyboard FAB');
  // Open keyboard, then widen back -> keyboard closes & mobile UI hides
  h.sandbox.remoteToggleKeyboard();
  assert(!h.els.remoteKbBar.classList.contains('hidden'));
  h.sandbox.innerWidth = 1280;
  h.sandbox.__dispatchWin('resize');
  assert(h.els.remoteFloatMouse.classList.contains('hidden'), 'wide viewport hides float mouse');
  assert(h.els.remoteKbBtn.classList.contains('hidden'), 'wide viewport hides keyboard button');
  assert(h.els.remoteKbFab.classList.contains('hidden'), 'wide viewport hides keyboard FAB');
  assert(h.els.remoteKbBar.classList.contains('hidden'), 'wide viewport closes keyboard bar');
}

// 3. Mobile keyboard: open, Chinese IME composition, Backspace, Enter, visualViewport shift, close
{
  const h = makeHarness(5);
  assert(h.els.remoteFloatMouse, 'mobile must create floating mouse');
  assert(!h.els.remoteFloatMouseToggle.classList.contains('hidden'), 'mobile must show toggle button');
  assert(h.els.remoteKbFab, 'mobile must show fullscreen keyboard FAB');

  h.sandbox.remoteToggleKeyboard();
  assert(!h.els.remoteKbBar.classList.contains('hidden'), 'keyboard bar should open');
  assert.strictEqual(h.doc.activeElement, h.els.remoteMobileKbInput, 'keyboard input should receive focus');

  // Simulate viewport shrinking when soft keyboard appears
  h.vv.height = 460;
  h.vv.dispatch('resize');
  assert(h.els.remoteWrap.classList.contains('kb-open'), 'remoteWrap should enter kb-open');
  assert.strictEqual(h.els.remoteWrap.style.paddingBottom, '340px');

  // Chinese IME composition: intermediate pinyin must NOT be sent
  const inp = h.els.remoteMobileKbInput;
  inp.dispatch('compositionstart');
  inp.value = 'nihao';
  inp.dispatch('input', { inputType: 'insertCompositionText', isComposing: true });
  assert.strictEqual(h.queued.length, 0, 'intermediate pinyin must not be sent');

  // Composition confirmed: send full Chinese text once
  inp.dispatch('compositionend', { data: '你好' });
  assert.strictEqual(h.queued.length, 1);
  assert.deepStrictEqual(JSON.parse(JSON.stringify(h.queued[0])), { type: 'text', text: '你好' });

  // Backspace via inputType (common on Android soft keyboards)
  inp.dispatch('input', { inputType: 'deleteContentBackward' });
  assert.deepStrictEqual(JSON.parse(JSON.stringify(h.queued.slice(1))), [
    { type: 'key_down', key: 'Backspace' },
    { type: 'key_up', key: 'Backspace' },
  ]);

  // Enter button
  h.els.remoteKbEnterBtn.click();
  assert.deepStrictEqual(JSON.parse(JSON.stringify(h.queued.slice(3))), [
    { type: 'key_down', key: 'Enter' },
    { type: 'key_up', key: 'Enter' },
  ]);

  // Close restores viewport padding
  h.els.remoteKbCloseBtn.click();
  assert(h.els.remoteKbBar.classList.contains('hidden'));
  assert(!h.els.remoteWrap.classList.contains('kb-open'));
}

// 4. Floating mouse: tap expand, left/right/middle click, scroll up/down, close collapse, hide toggle
{
  const h = makeHarness(5);
  const fm = h.els.remoteFloatMouse;
  const chip = fm.querySelector('.fm-chip');
  const close = fm.querySelector('.fm-close');

  // Sync position to (0.25, 0.5)
  h.sandbox.remoteSyncFloatMouseToNorm(0.25, 0.5);

  // Tap chip -> expand
  chip.dispatch('click');
  assert(fm.classList.contains('expanded'), 'chip click should expand panel');

  // Left click
  fm.querySelector('.fm-left').click();
  assert.deepStrictEqual(h.queued.map(e => e.type), ['move', 'down', 'up']);
  assert.strictEqual(h.queued[1].button, 'left');
  assert(Math.abs(h.queued[1].nx - 0.25) < 0.001);

  // Right click
  fm.querySelector('.fm-right').click();
  assert.strictEqual(h.queued[4].button, 'right');

  // Middle click
  fm.querySelector('.fm-middle').click();
  assert.strictEqual(h.queued[7].button, 'middle');

  // Wheel up & down
  fm.querySelector('.fm-up').click();
  assert.strictEqual(h.queued[9].type, 'wheel');
  assert(h.queued[9].delta_y > 0);
  fm.querySelector('.fm-down').click();
  assert.strictEqual(h.queued[10].type, 'wheel');
  assert(h.queued[10].delta_y < 0);

  // Close collapses back to chip
  close.click();
  assert(!fm.classList.contains('expanded'), 'close button should collapse panel');

  // Toolbar toggle hides & shows floating mouse
  h.sandbox.remoteToggleFloatMouse();
  assert(fm.classList.contains('hidden'));
  h.sandbox.remoteToggleFloatMouse();
  assert(!fm.classList.contains('hidden'));
}

console.log('test_remote_kb_floatmouse: all checks passed');
