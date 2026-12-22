'use strict';
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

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
    _set: set,
  };
}

function makeEl(id, opts = {}) {
  const listeners = new Map();
  return {
    id,
    style: {},
    classList: makeClassList(opts.classes || []),
    offsetWidth: opts.w ?? 100,
    offsetHeight: opts.h ?? 40,
    clientWidth: opts.cw ?? opts.w ?? 100,
    clientHeight: opts.ch ?? opts.h ?? 40,
    innerHTML: '',
    textContent: '',
    checked: opts.checked ?? false,
    title: '',
    addEventListener(type, fn) {
      if (!listeners.has(type)) listeners.set(type, []);
      listeners.get(type).push(fn);
    },
    removeEventListener(type, fn) {
      const arr = listeners.get(type) || [];
      listeners.set(type, arr.filter(x => x !== fn));
    },
    dispatch(type, ev = {}) {
      let stopped = false;
      let prevented = false;
      const e = Object.assign({
        button: 0,
        stopPropagation() { stopped = true; },
        preventDefault() { prevented = true; },
      }, ev);
      const arr = (listeners.get(type) || []).slice();
      for (const fn of arr) fn(e);
      return {stopped, prevented};
    },
    querySelector: () => null,
    appendChild() {},
    remove() {},
    focus() {},
  };
}

function loadHarness(initialStorage = {}, wrapSize = {w: 1000, h: 600}) {
  const store = new Map(Object.entries(initialStorage));
  const localStorage = {
    getItem: k => (store.has(k) ? store.get(k) : null),
    setItem: (k, v) => { store.set(k, String(v)); },
    removeItem: k => { store.delete(k); },
    _store: store,
  };

  const wrap = makeEl('remoteWrap', {cw: wrapSize.w, ch: wrapSize.h, w: wrapSize.w, h: wrapSize.h});
  const video = makeEl('remoteVideo', {cw: wrapSize.w, ch: wrapSize.h});
  const hud = makeEl('remoteHud', {w: 180, h: 32, classes: []});
  const hudToggle = makeEl('remoteHudToggle', {checked: true});
  const ccBtn = makeEl('remoteCcBtn', {w: 34, h: 34});
  const cc = makeEl('remoteCc', {w: 268, h: 320, classes: ['hidden']});
  const nodes = {remoteWrap: wrap, remoteVideo: video, remoteHud: hud, remoteHudToggle: hudToggle, remoteCcBtn: ccBtn, remoteCc: cc};

  const winListeners = new Map();
  const docListeners = new Map();
  const toasts = [];
  const win = {
    innerWidth: wrapSize.w,
    innerHeight: wrapSize.h,
    addEventListener(type, fn) {
      if (!winListeners.has(type)) winListeners.set(type, []);
      winListeners.get(type).push(fn);
    },
    removeEventListener(type, fn) {
      const arr = winListeners.get(type) || [];
      winListeners.set(type, arr.filter(x => x !== fn));
    },
    dispatch(type, ev = {}) {
      const arr = (winListeners.get(type) || []).slice();
      for (const fn of arr) fn(Object.assign({stopPropagation() {}, preventDefault() {}}, ev));
    },
    matchMedia: () => ({matches: false, addEventListener() {}}),
  };

  const sandbox = {
    window: win,
    document: {
      getElementById: id => nodes[id] || null,
      querySelectorAll: () => [],
      createElement: () => makeEl('dyn'),
      addEventListener(type, fn) {
        if (!docListeners.has(type)) docListeners.set(type, []);
        docListeners.get(type).push(fn);
      },
      body: makeEl('body'),
      documentElement: makeEl('html'),
      hidden: false,
      fullscreenElement: null,
    },
    localStorage,
    navigator: {maxTouchPoints: 0, userAgent: 'Mozilla/5.0'},
    $: id => nodes[id] || null,
    toast: msg => toasts.push(msg),
    setTimeout: () => 1,
    clearTimeout: () => {},
    setInterval: () => 1,
    clearInterval: () => {},
    performance: {now: () => 0},
    console,
    Math,
    Number,
    JSON,
    Object,
    Array,
    String,
    Set,
    Map,
    Date,
    encodeURIComponent,
    decodeURIComponent,
    api: async () => ({}),
    remoteStatus: () => {},
    remoteFocusVideo: () => {},
    remoteSyncCcUi: () => {},
  };
  win.document = sandbox.document;
  win.localStorage = localStorage;
  sandbox.globalThis = sandbox;

  const src = fs.readFileSync(path.join(__dirname, '..', 'remote.js'), 'utf8');
  vm.runInNewContext(src, sandbox, {filename: 'remote.js'});

  return {sandbox, nodes, store, win, toasts, docListeners};
}

// 1. Snap to all 4 edges
{
  const h = loadHarness();
  const sLeft = h.sandbox.remoteSnapToEdge(20, 200, 100, 40, 1000, 600, 8);
  assert.equal(sLeft.edge, 'left');
  assert.ok(sLeft.offset > 0 && sLeft.offset < 1);

  const sRight = h.sandbox.remoteSnapToEdge(870, 200, 100, 40, 1000, 600, 8);
  assert.equal(sRight.edge, 'right');

  const sTop = h.sandbox.remoteSnapToEdge(450, 12, 100, 40, 1000, 600, 8);
  assert.equal(sTop.edge, 'top');

  const sBottom = h.sandbox.remoteSnapToEdge(450, 540, 100, 40, 1000, 600, 8);
  assert.equal(sBottom.edge, 'bottom');
}

// 2. Clamping on viewport shrink / tiny viewport
{
  const h = loadHarness();
  const pos = h.sandbox.remoteEdgeLayoutToPx({edge: 'right', offset: 1.5}, 180, 40, 400, 200, 8);
  assert.equal(pos.left, 400 - 180 - 8);
  assert.equal(pos.top, 200 - 40 - 8);

  const tiny = h.sandbox.remoteEdgeLayoutToPx({edge: 'right', offset: 0.9}, 500, 300, 320, 200, 8);
  assert.equal(tiny.left, 8);
  assert.equal(tiny.top, 8);
}

// 3. Control Center panel positioning in all 4 quadrants
{
  const h = loadHarness();
  const tr = h.sandbox.remoteCcPanelPosition({left: 958, top: 8}, 34, 34, 268, 300, 1000, 600, 8);
  assert.equal(tr.left, 958 + 34 - 268);
  assert.equal(tr.top, 8 + 34 + 6);

  const bl = h.sandbox.remoteCcPanelPosition({left: 8, top: 558}, 34, 34, 268, 300, 1000, 600, 8);
  assert.equal(bl.left, 8);
  assert.ok(bl.top < 558);
  assert.ok(bl.top >= 8);
}

// 4. Default state: HUD collapsed at top-left, CC button at top-right
{
  const h = loadHarness();
  assert.equal(h.nodes.remoteHud.classList.contains('is-collapsed'), true);
  assert.equal(h.nodes.remoteHud.style.left, '8px');
  assert.equal(h.nodes.remoteHud.style.top, '8px');
  assert.equal(h.nodes.remoteCcBtn.style.left, (1000 - 34 - 8) + 'px');
  assert.equal(h.nodes.remoteCcBtn.style.top, '8px');
}

// 5. Mouse click toggles HUD collapse; mouse drag moves, snaps, persists, and suppresses click
{
  const h = loadHarness();
  // Tap/click (<5px move) -> expands HUD
  const down = h.nodes.remoteHud.dispatch('mousedown', {clientX: 20, clientY: 20});
  assert.equal(down.stopped, true);
  h.win.dispatch('mouseup', {clientX: 21, clientY: 21});
  h.nodes.remoteHud.dispatch('click', {});
  assert.equal(h.nodes.remoteHud.classList.contains('is-collapsed'), false);
  const savedAfterToggle = JSON.parse(h.store.get('war_hud_layout'));
  assert.equal(savedAfterToggle.collapsed, false);

  // Drag to right side (>=5px) -> stays expanded, snaps right, suppresses click
  h.nodes.remoteHud.dispatch('mousedown', {clientX: 20, clientY: 20});
  h.win.dispatch('mousemove', {clientX: 900, clientY: 250});
  assert.equal(h.nodes.remoteHud.classList.contains('is-dragging'), true);
  h.win.dispatch('mouseup', {clientX: 900, clientY: 250});
  assert.equal(h.nodes.remoteHud.classList.contains('is-dragging'), false);
  h.nodes.remoteHud.dispatch('click', {});
  assert.equal(h.nodes.remoteHud.classList.contains('is-collapsed'), false);
  const savedAfterDrag = JSON.parse(h.store.get('war_hud_layout'));
  assert.equal(savedAfterDrag.edge, 'right');
  assert.equal(h.nodes.remoteHud.style.left, (1000 - 180 - 8) + 'px');
}

// 6. Touch drag on CC button stops propagation and snaps to bottom/left
{
  const h = loadHarness();
  const ts = h.nodes.remoteCcBtn.dispatch('touchstart', {touches: [{clientX: 960, clientY: 20}]});
  assert.equal(ts.stopped, true);
  assert.equal(ts.prevented, true);
  h.nodes.remoteCcBtn.dispatch('touchmove', {touches: [{clientX: 20, clientY: 300}]});
  h.nodes.remoteCcBtn.dispatch('touchend', {});
  assert.equal(h.nodes.remoteCc.classList.contains('hidden'), true);
  const savedCc = JSON.parse(h.store.get('war_cc_layout'));
  assert.equal(savedCc.edge, 'left');

  // Touch tap (<5px) opens CC panel positioned next to button
  h.nodes.remoteCcBtn.dispatch('touchstart', {touches: [{clientX: 20, clientY: 300}]});
  h.nodes.remoteCcBtn.dispatch('touchend', {});
  assert.equal(h.nodes.remoteCc.classList.contains('hidden'), false);
  assert.equal(h.nodes.remoteCc.style.left, '8px');
}

// 7. Persistence restore + resize clamp + reset defaults
{
  const h = loadHarness({
    war_hud_layout: JSON.stringify({edge: 'right', offset: 0.5, collapsed: false}),
    war_cc_layout: JSON.stringify({edge: 'bottom', offset: 0.8}),
  }, {w: 800, h: 500});
  assert.equal(h.nodes.remoteHud.classList.contains('is-collapsed'), false);
  assert.equal(h.nodes.remoteHud.style.left, (800 - 180 - 8) + 'px');
  assert.equal(h.nodes.remoteCcBtn.style.top, (500 - 34 - 8) + 'px');

  // Shrink viewport and trigger resize -> stays inside bounds
  h.nodes.remoteWrap.clientWidth = 400;
  h.nodes.remoteWrap.clientHeight = 300;
  h.win.dispatch('resize');
  assert.ok(parseFloat(h.nodes.remoteHud.style.left) + 180 <= 400);
  assert.ok(parseFloat(h.nodes.remoteCcBtn.style.top) + 34 <= 300);

  // Reset defaults
  h.sandbox.remoteResetOverlayPositions();
  assert.equal(h.store.has('war_hud_layout'), false);
  assert.equal(h.store.has('war_cc_layout'), false);
  assert.equal(h.nodes.remoteHud.classList.contains('is-collapsed'), true);
  assert.equal(h.nodes.remoteHud.style.left, '8px');
  assert.equal(h.nodes.remoteHud.style.top, '8px');
  assert.equal(h.nodes.remoteCcBtn.style.left, (400 - 34 - 8) + 'px');
  assert.ok(h.toasts.length >= 1);
}

// 8. Gear button always sits above panel (z-index) and never gets covered (fullscreen & non-fullscreen)
{
  const css = fs.readFileSync(path.join(__dirname, '..', 'remote.css'), 'utf8');
  const btnZ = Number((css.match(/#remoteCcBtn\{[^}]*z-index:(\d+)/) || [])[1]);
  const panelZ = Number((css.match(/#remoteCc\{[^}]*z-index:(\d+)/) || [])[1]);
  assert.ok(btnZ > panelZ, `expected #remoteCcBtn z-index (${btnZ}) > #remoteCc z-index (${panelZ})`);

  const rectsOverlap = (a, b) =>
    a.left < b.left + b.w && a.left + a.w > b.left &&
    a.top < b.top + b.h && a.top + a.h > b.top;

  // Test both non-fullscreen and fullscreen viewports across all edges & midpoints
  const viewports = [
    {name: 'non-fs-short', w: 960, h: 420},
    {name: 'non-fs-std', w: 1000, h: 560},
    {name: 'fs-1080p', w: 1920, h: 1080},
    {name: 'short-center', w: 800, h: 220},
  ];
  const edges = ['left', 'right', 'top', 'bottom'];
  const offsets = [0, 0.5, 1];
  for (const vp of viewports) {
    for (const edge of edges) {
      for (const offset of offsets) {
        const h = loadHarness({war_cc_layout: JSON.stringify({edge, offset})}, {w: vp.w, h: vp.h});
        if (vp.name.startsWith('fs-')) {
          h.sandbox.document.fullscreenElement = h.nodes.remoteWrap;
        }
        // Open panel via click
        h.nodes.remoteCcBtn.dispatch('mousedown', {clientX: 10, clientY: 10});
        h.win.dispatch('mouseup', {clientX: 10, clientY: 10});
        h.nodes.remoteCcBtn.dispatch('click', {});
        assert.equal(h.nodes.remoteCc.classList.contains('hidden'), false, `${vp.name} ${edge}@${offset} should open`);
        assert.equal(h.nodes.remoteCcBtn.classList.contains('hidden'), false, `${vp.name} ${edge}@${offset} gear must stay visible`);

        const btnRect = {
          left: parseFloat(h.nodes.remoteCcBtn.style.left),
          top: parseFloat(h.nodes.remoteCcBtn.style.top),
          w: 34, h: 34,
        };
        const panelH = Math.min(320, parseFloat(h.nodes.remoteCc.style.maxHeight));
        const panelRect = {
          left: parseFloat(h.nodes.remoteCc.style.left),
          top: parseFloat(h.nodes.remoteCc.style.top),
          w: 268, h: panelH,
        };
        assert.equal(
          rectsOverlap(btnRect, panelRect), false,
          `${vp.name} ${edge}@${offset}: panel ${JSON.stringify(panelRect)} overlaps gear ${JSON.stringify(btnRect)}`
        );

        // Close panel via second click
        h.nodes.remoteCcBtn.dispatch('mousedown', {clientX: 10, clientY: 10});
        h.win.dispatch('mouseup', {clientX: 10, clientY: 10});
        h.nodes.remoteCcBtn.dispatch('click', {});
        assert.equal(h.nodes.remoteCc.classList.contains('hidden'), true, `${vp.name} ${edge}@${offset} should close`);
      }
    }
  }
}

// 9. Dragging gear while panel is open follows pointer instead of snapping back mid-drag
{
  const h = loadHarness({war_cc_layout: JSON.stringify({edge: 'right', offset: 0})}, {w: 1000, h: 600});
  h.nodes.remoteCcBtn.dispatch('click', {});
  assert.equal(h.nodes.remoteCc.classList.contains('hidden'), false);
  const startLeft = parseFloat(h.nodes.remoteCcBtn.style.left);
  h.nodes.remoteCcBtn.dispatch('mousedown', {clientX: startLeft + 10, clientY: 20});
  h.win.dispatch('mousemove', {clientX: startLeft - 200, clientY: 150});
  const midLeft = parseFloat(h.nodes.remoteCcBtn.style.left);
  assert.ok(midLeft < startLeft - 150, `expected gear to move mid-drag, got ${midLeft} (start ${startLeft})`);
  h.win.dispatch('mouseup', {clientX: startLeft - 200, clientY: 150});
}

console.log('test_remote_overlay: all checks passed');
