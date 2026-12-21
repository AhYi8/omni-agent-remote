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

// 1. Static CSS & HTML checks
assert(remoteCss.includes('touch-action:none'), 'video must disable browser touch scrolling');
assert(remoteCss.includes('#remoteWrap.is-pseudo-fs'), 'iOS pseudo-fullscreen CSS required');
assert(remoteCss.includes('#remoteZoomBadge'), 'zoom reset badge CSS required');
const cssVer = (adminHtml.match(/\/static\/remote\.css\?v=([\d.]+)/) || [])[1];
const jsVer = (adminHtml.match(/\/static\/remote\.js\?v=([\d.]+)/) || [])[1];
assert(cssVer, 'admin.html remote.css cache bust present');
assert(jsVer, 'admin.html remote.js cache bust present');
assert.strictEqual(cssVer, jsVer, 'admin.html remote.css/remote.js cache bust versions match');

// 2. Build a lightweight DOM + timer sandbox and execute remote.js
function makeHarness(opts = {}) {
  const queued = [];
  const toasts = [];
  let now = 1000;
  let nextTimerId = 1;
  const timers = new Map();

  function makeEl(id) {
    const listeners = {};
    const classes = new Set();
    return {
      id,
      style: {},
      textContent: '',
      value: '',
      hidden: false,
      clientWidth: opts.wrapWidth || 400,
      clientHeight: opts.wrapHeight || 800,
      videoWidth: opts.videoWidth || 1920,
      videoHeight: opts.videoHeight || 1080,
      children: [],
      classList: {
        add: c => classes.add(c),
        remove: c => classes.delete(c),
        contains: c => classes.has(c),
        toggle: (c, f) => { if (f === undefined) { if (classes.has(c)) classes.delete(c); else classes.add(c); } else { if (f) classes.add(c); else classes.delete(c); } },
      },
      appendChild(el) { this.children.push(el); els[el.id] = el; },
      querySelector() { return null; },
      focus() {},
      getBoundingClientRect() {
        return opts.rect || { left: 0, top: 0, width: 400, height: 800 };
      },
      addEventListener(type, fn) {
        (listeners[type] = listeners[type] || []).push(fn);
      },
      dispatch(type, ev = {}) {
        ev.preventDefault = ev.preventDefault || (() => { ev.defaultPrevented = true; });
        ev.stopPropagation = ev.stopPropagation || (() => {});
        for (const fn of (listeners[type] || [])) fn(ev);
      },
      requestFullscreen: opts.requestFullscreen,
      webkitRequestFullscreen: opts.webkitRequestFullscreen,
    };
  }

  const els = {
    remoteWrap: makeEl('remoteWrap'),
    remoteVideo: makeEl('remoteVideo'),
    remoteInfo: makeEl('remoteInfo'),
    remoteHost: makeEl('remoteHost'),
  };

  const docListeners = {};
  const winListeners = {};
  let orientationLocked = null;
  let orientationUnlocked = 0;

  const doc = {
    fullscreenElement: null,
    webkitFullscreenElement: null,
    activeElement: null,
    hidden: false,
    getElementById: id => els[id] || null,
    querySelectorAll: () => [],
    createElement: tag => makeEl('created_' + tag),
    addEventListener(type, fn) {
      (docListeners[type] = docListeners[type] || []).push(fn);
    },
    dispatch(type, ev = {}) {
      for (const fn of (docListeners[type] || [])) fn(ev);
    },
    exitFullscreen: opts.exitFullscreen || (async () => { doc.fullscreenElement = null; doc.dispatch('fullscreenchange'); }),
    webkitExitFullscreen: opts.webkitExitFullscreen,
  };

  const orientation = opts.noOrientation ? undefined : {
    lock: async mode => {
      if (opts.orientationReject) throw new Error('not supported');
      orientationLocked = mode;
    },
    unlock: () => { orientationUnlocked += 1; },
  };

  const sandbox = {
    console,
    Math,
    Date,
    JSON,
    Set,
    Map,
    Promise,
    parseInt,
    parseFloat,
    performance: { now: () => now },
    setTimeout(fn, ms) {
      const id = nextTimerId++;
      timers.set(id, { fn, at: now + (ms || 0) });
      return id;
    },
    clearTimeout(id) { timers.delete(id); },
    setInterval: () => 0,
    clearInterval: () => {},
    localStorage: { getItem: () => null, setItem: () => {} },
    navigator: {
      maxTouchPoints: opts.maxTouchPoints ?? 5,
      vibrate: () => true,
      keyboard: undefined,
    },
    screen: { orientation },
    matchMedia: () => ({ matches: (opts.maxTouchPoints ?? 5) > 0 }),
    document: doc,
    window: null,
    $: id => els[id] || null,
    toast: msg => toasts.push(msg),
    api: async () => ({ ok: true }),
    addEventListener(type, fn) {
      (winListeners[type] = winListeners[type] || []).push(fn);
    },
  };
  sandbox.window = sandbox;
  sandbox.window.screen = { orientation };
  sandbox.window.document = doc;
  sandbox.window.addEventListener = sandbox.addEventListener;
  sandbox.window.matchMedia = sandbox.matchMedia;

  const ctx = vm.createContext(sandbox);
  vm.runInContext(remoteJs, ctx, { filename: 'remote.js' });

  // Intercept remoteQueue so we can inspect emitted events synchronously.
  vm.runInContext('remote = {session_id: "s1", queue: [], timer: null, heldKeys: new Set()};', ctx);
  sandbox.__queued = queued;
  vm.runInContext('remoteQueue = ev => __queued.push(ev);', ctx);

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

  return {
    ctx, sandbox, els, doc, queued, toasts, advance,
    getOrientationLocked: () => orientationLocked,
    getOrientationUnlocked: () => orientationUnlocked,
  };
}

// 3. Coordinate mapping tests (contain letterbox, pillarbox, cover, transformed rect)
{
  const h = makeHarness();
  // 1920x1080 in 400x800 portrait container => contain width=400, height=225, oy=(800-225)/2=287.5
  const center = vm.runInContext(
    'remoteNormFromRect(200, 400, {left:0,top:0,width:400,height:800}, 1920, 1080, "contain")',
    h.ctx
  );
  assert(Math.abs(center.nx - 0.5) < 0.01 && Math.abs(center.ny - 0.5) < 0.01, JSON.stringify(center));

  const topLetterbox = vm.runInContext(
    'remoteNormFromRect(200, 100, {left:0,top:0,width:400,height:800}, 1920, 1080, "contain")',
    h.ctx
  );
  assert.strictEqual(topLetterbox.ny, 0, 'black bar above video should clamp ny to 0');

  const topVideoEdge = vm.runInContext(
    'remoteNormFromRect(0, 287.5, {left:0,top:0,width:400,height:800}, 1920, 1080, "contain")',
    h.ctx
  );
  assert(Math.abs(topVideoEdge.nx - 0) < 0.001 && Math.abs(topVideoEdge.ny - 0) < 0.001);

  const coverMid = vm.runInContext(
    'remoteNormFromRect(200, 400, {left:0,top:0,width:400,height:800}, 1920, 1080, "cover")',
    h.ctx
  );
  assert(Math.abs(coverMid.nx - 0.5) < 0.01 && Math.abs(coverMid.ny - 0.5) < 0.01);
}

// 4. Single tap -> move + down(left) + up(left), and synthetic mouse suppression
{
  const h = makeHarness();
  const v = h.els.remoteVideo;
  v.dispatch('touchstart', { touches: [{ clientX: 200, clientY: 400 }] });
  h.advance(100);
  v.dispatch('touchend', { touches: [] });
  assert.strictEqual(h.queued.length, 3, JSON.stringify(h.queued));
  assert.deepStrictEqual(h.queued.map(e => e.type), ['move', 'down', 'up']);
  assert.strictEqual(h.queued[1].button, 'left');
  assert.strictEqual(h.queued[2].button, 'left');

  // Synthetic mousedown immediately after touch must be ignored.
  v.dispatch('mousedown', { button: 0, clientX: 200, clientY: 400 });
  assert.strictEqual(h.queued.length, 3, 'synthetic mouse event must be suppressed');

  // Real mouse event after cooldown (>500ms) still works.
  h.advance(600);
  v.dispatch('mousedown', { button: 0, clientX: 200, clientY: 400 });
  assert.strictEqual(h.queued.length, 4, 'desktop mouse event must still work');
}

// 5. Single finger drag (>10px) -> left drag starting at touchstart point
{
  const h = makeHarness();
  const v = h.els.remoteVideo;
  v.dispatch('touchstart', { touches: [{ clientX: 100, clientY: 400 }] });
  h.advance(50);
  v.dispatch('touchmove', { touches: [{ clientX: 180, clientY: 400 }] });
  h.advance(30);
  v.dispatch('touchend', { touches: [] });
  assert.strictEqual(h.queued[0].type, 'move');
  assert.strictEqual(h.queued[1].type, 'down');
  assert.strictEqual(h.queued[1].button, 'left');
  assert(h.queued[1].nx < h.queued[h.queued.length - 1].nx, 'drag should start left and end right');
  assert.strictEqual(h.queued[h.queued.length - 1].type, 'up');
}

// 6. Long press (550ms) -> right click, no stray left click on lift
{
  const h = makeHarness();
  const v = h.els.remoteVideo;
  v.dispatch('touchstart', { touches: [{ clientX: 200, clientY: 400 }] });
  h.advance(560);
  assert.deepStrictEqual(h.queued.map(e => e.type), ['move', 'down', 'up']);
  assert.strictEqual(h.queued[1].button, 'right');
  v.dispatch('touchend', { touches: [] });
  assert.strictEqual(h.queued.length, 3, 'no extra event on lift after long-press');
}

// 7. Two-finger scroll -> wheel events, no stray click when lifting one finger first
{
  const h = makeHarness();
  const v = h.els.remoteVideo;
  v.dispatch('touchstart', { touches: [{ clientX: 150, clientY: 400 }, { clientX: 250, clientY: 400 }] });
  v.dispatch('touchmove', { touches: [{ clientX: 150, clientY: 360 }, { clientX: 250, clientY: 360 }] });
  const wheels = h.queued.filter(e => e.type === 'wheel');
  assert(wheels.length >= 1, 'expected wheel event from two-finger drag');
  assert(wheels[0].delta_y < 0, 'swipe up should scroll down (negative delta_y)');
  // Lift one finger, then the other -> must not emit click
  v.dispatch('touchend', { touches: [{ clientX: 250, clientY: 360 }] });
  v.dispatch('touchend', { touches: [] });
  assert.strictEqual(h.queued.filter(e => e.type === 'down').length, 0);
}

// 8. Two-finger pinch zoom -> updates video transform & zoom badge, clamped to [1, 4]
{
  const h = makeHarness();
  const v = h.els.remoteVideo;
  v.dispatch('touchstart', { touches: [{ clientX: 150, clientY: 400 }, { clientX: 250, clientY: 400 }] });
  v.dispatch('touchmove', { touches: [{ clientX: 50, clientY: 400 }, { clientX: 350, clientY: 400 }] });
  assert(v.style.transform.includes('scale(3'), `expected ~3x scale, got ${v.style.transform}`);
  assert(h.els.remoteZoomBadge && !h.els.remoteZoomBadge.hidden, 'zoom badge should be visible');
  v.dispatch('touchmove', { touches: [{ clientX: 0, clientY: 400 }, { clientX: 900, clientY: 400 }] });
  assert(v.style.transform.includes('scale(4.000)'), `scale must clamp at 4x, got ${v.style.transform}`);
  vm.runInContext('remoteResetView()', h.ctx);
  assert.strictEqual(v.style.transform, '');
}

// 9. Fullscreen + landscape lock (Android Chrome) and iOS fallback
(async () => {
  // Android Chrome happy path
  const h1 = makeHarness({
    maxTouchPoints: 5,
    async requestFullscreen() {
      h1.doc.fullscreenElement = h1.els.remoteWrap;
      h1.doc.dispatch('fullscreenchange');
    },
  });
  h1.sandbox.remoteFullscreen();
  await new Promise(r => setImmediate(r));
  assert.strictEqual(h1.getOrientationLocked(), 'landscape');
  h1.sandbox.remoteFullscreen();
  await new Promise(r => setImmediate(r));
  assert.strictEqual(h1.getOrientationUnlocked(), 1);

  // orientation.lock rejection -> plain-language toast, no throw
  const h2 = makeHarness({
    maxTouchPoints: 5,
    orientationReject: true,
    async requestFullscreen() {
      h2.doc.fullscreenElement = h2.els.remoteWrap;
      h2.doc.dispatch('fullscreenchange');
    },
  });
  h2.sandbox.remoteFullscreen();
  await new Promise(r => setImmediate(r));
  assert(h2.toasts.some(m => m.includes('手动旋转手机')), JSON.stringify(h2.toasts));

  // iOS Safari fallback (no requestFullscreen, no orientation.lock)
  const h3 = makeHarness({
    maxTouchPoints: 5,
    noOrientation: true,
    requestFullscreen: undefined,
    webkitRequestFullscreen: undefined,
  });
  h3.sandbox.remoteFullscreen();
  assert(h3.els.remoteWrap.classList.contains('is-pseudo-fs'), 'should enter pseudo-fullscreen');
  assert(h3.toasts.some(m => m.includes('手动旋转手机')), JSON.stringify(h3.toasts));
  h3.sandbox.remoteFullscreen();
  assert(!h3.els.remoteWrap.classList.contains('is-pseudo-fs'), 'should exit pseudo-fullscreen');

  console.log('test_remote_touch: all checks passed');
})().catch(err => {
  console.error(err);
  process.exit(1);
});
