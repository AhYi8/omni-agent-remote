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
  };
}

function makeEl(id) {
  return {
    id,
    style: {},
    classList: makeClassList(),
    textContent: '',
    innerHTML: '',
    checked: false,
    offsetWidth: 100,
    offsetHeight: 40,
    clientWidth: 1000,
    clientHeight: 600,
    addEventListener() {},
    removeEventListener() {},
    querySelector: () => null,
    appendChild() {},
    remove() {},
    focus() {},
  };
}

function loadHarness(keyboardImpl) {
  const wrap = makeEl('remoteWrap');
  const video = makeEl('remoteVideo');
  const badge = makeEl('ccLockBadge');
  const note = makeEl('ccLockNote');
  const ime = makeEl('remoteIme');
  const nodes = {
    remoteWrap: wrap,
    remoteVideo: video,
    ccLockBadge: badge,
    ccLockNote: note,
    remoteIme: ime,
    remoteHud: makeEl('remoteHud'),
    remoteHudToggle: makeEl('remoteHudToggle'),
    remoteCcBtn: makeEl('remoteCcBtn'),
    remoteCc: makeEl('remoteCc'),
  };
  const winListeners = new Map();
  const docListeners = new Map();
  const queued = [];

  const doc = {
    fullscreenElement: null,
    webkitFullscreenElement: null,
    activeElement: video,
    hidden: false,
    body: makeEl('body'),
    documentElement: makeEl('html'),
    getElementById: id => nodes[id] || null,
    querySelectorAll: () => [],
    createElement: () => makeEl('dyn'),
    addEventListener(type, fn) {
      if (!docListeners.has(type)) docListeners.set(type, []);
      docListeners.get(type).push(fn);
    },
  };
  const win = {
    innerWidth: 1280,
    innerHeight: 800,
    document: doc,
    addEventListener(type, fn) {
      if (!winListeners.has(type)) winListeners.set(type, []);
      winListeners.get(type).push(fn);
    },
    removeEventListener() {},
    matchMedia: () => ({matches: false, addEventListener() {}}),
  };

  const sandbox = {
    window: win,
    document: doc,
    localStorage: {getItem: () => null, setItem() {}, removeItem() {}},
    navigator: {maxTouchPoints: 0, userAgent: 'Mozilla/5.0', keyboard: keyboardImpl},
    $: id => nodes[id] || null,
    toast() {},
    setTimeout: () => 1,
    clearTimeout() {},
    setInterval: () => 1,
    clearInterval() {},
    performance: {now: () => 0},
    console, Math, Number, JSON, Object, Array, String, Set, Map, Date,
    encodeURIComponent, decodeURIComponent,
    api: async () => ({}),
    remoteStatus() {},
    remoteFocusVideo() {},
  };
  sandbox.globalThis = sandbox;

  const src = fs.readFileSync(path.join(__dirname, '..', 'remote.js'), 'utf8');
  vm.runInNewContext(src, sandbox, {filename: 'remote.js'});

  const triggerDoc = (type) => {
    for (const fn of (docListeners.get(type) || [])) fn({});
  };
  const triggerKey = (type, ev) => {
    let prevented = false, stopped = false;
    const e = Object.assign({
      preventDefault() { prevented = true; },
      stopPropagation() { stopped = true; },
    }, ev);
    for (const fn of (winListeners.get(type) || [])) fn(e);
    return {prevented, stopped};
  };

  return {sandbox, nodes, doc, triggerDoc, triggerKey, queued};
}

async function main() {
  // 1. Key list coverage (all Win/Meta combos, letters, digits, arrows, punctuation, F1-F12)
  {
    const h = loadHarness({lock: async () => {}, unlock() {}});
    const keys = vm.runInNewContext('REMOTE_LOCK_KEYS', h.sandbox);
    const required = [
      'MetaLeft', 'MetaRight', 'ControlLeft', 'ControlRight',
      'AltLeft', 'AltRight', 'ShiftLeft', 'ShiftRight',
      'Escape', 'Tab', 'Space', 'Period', 'Semicolon',
      'ArrowUp', 'ArrowDown', 'ArrowLeft', 'ArrowRight',
      'KeyV', 'KeyC', 'KeyX', 'KeyA', 'KeyI', 'KeyR', 'KeyS',
      'KeyQ', 'KeyE', 'KeyD', 'KeyM', 'KeyL', 'KeyG', 'KeyK', 'KeyP',
      'Digit1', 'Digit9', 'Digit0', 'F1', 'F4', 'F11', 'F12',
    ];
    for (const k of required) {
      assert.ok(keys.includes(k), `REMOTE_LOCK_KEYS missing ${k}`);
    }
    assert.equal(new Set(keys).size, keys.length, 'REMOTE_LOCK_KEYS should have no duplicates');
  }

  // 2. Non-fullscreen plain-language note (no Alt+V alternative)
  {
    const h = loadHarness({lock: async () => {}, unlock() {}});
    h.sandbox.remoteUpdateLockBadge();
    assert.equal(h.nodes.ccLockBadge.textContent, '未锁键');
    assert.match(h.nodes.ccLockNote.textContent, /全屏后可用 Win 组合键/);
    assert.ok(!/Alt\+V/i.test(h.nodes.ccLockNote.textContent), 'must not suggest Alt+V');
  }

  // 3. Fullscreen enter locks explicit key list; exit unlocks
  {
    const calls = [];
    const h = loadHarness({
      lock: async (list) => { calls.push({type: 'lock', list}); },
      unlock: () => { calls.push({type: 'unlock'}); },
    });
    h.doc.fullscreenElement = h.nodes.remoteWrap;
    h.triggerDoc('fullscreenchange');
    await new Promise(r => setImmediate(r));
    assert.equal(calls.length, 1);
    assert.equal(calls[0].type, 'lock');
    assert.ok(Array.isArray(calls[0].list) && calls[0].list.includes('MetaLeft') && calls[0].list.includes('KeyV'));
    assert.equal(h.nodes.ccLockBadge.textContent, '已锁键');
    assert.equal(h.nodes.ccLockBadge.classList.contains('off'), false);
    assert.match(h.nodes.ccLockNote.textContent, /Win\+L/);
    assert.match(h.nodes.ccLockNote.textContent, /Ctrl\+Alt\+Del/);

    h.doc.fullscreenElement = null;
    h.triggerDoc('fullscreenchange');
    assert.equal(calls[1].type, 'unlock');
    assert.equal(h.nodes.ccLockBadge.textContent, '未锁键');
    assert.equal(h.nodes.ccLockBadge.classList.contains('off'), true);
  }

  // 4. Fallback: explicit list fails -> no-arg lock() succeeds
  {
    let attempt = 0;
    const h = loadHarness({
      lock: async (list) => {
        attempt++;
        if (Array.isArray(list)) throw new Error('reject explicit');
      },
      unlock() {},
    });
    await h.sandbox.remoteLockKeys();
    assert.equal(attempt, 2);
    assert.equal(h.nodes.ccLockBadge.textContent, '已锁键');
  }

  // 5. Fallback: explicit & no-arg fail -> ['Escape'] succeeds -> mode='escape', NOT falsely '已锁键'
  {
    const h = loadHarness({
      lock: async (list) => {
        if (Array.isArray(list) && list.length === 1 && list[0] === 'Escape') return;
        throw new Error('only Escape allowed');
      },
      unlock() {},
    });
    await h.sandbox.remoteLockKeys();
    assert.equal(h.nodes.ccLockBadge.textContent, '仅锁Esc');
    assert.equal(h.nodes.ccLockBadge.classList.contains('off'), true);
    assert.equal(vm.runInNewContext('remoteKeysLocked', h.sandbox), false);
  }

  // 6. All lock attempts fail -> denied
  {
    const h = loadHarness({
      lock: async () => { throw new Error('denied'); },
      unlock() {},
    });
    await h.sandbox.remoteLockKeys();
    assert.equal(h.nodes.ccLockBadge.textContent, '未生效');
    assert.equal(vm.runInNewContext('remoteKeysLocked', h.sandbox), false);
  }

  // 7. Unsupported browser -> plain-language Chrome/Edge hint
  {
    const h = loadHarness(undefined);
    await h.sandbox.remoteLockKeys();
    assert.equal(h.nodes.ccLockBadge.textContent, '不支持');
    assert.match(h.nodes.ccLockNote.textContent, /Chrome 或 Edge/);
  }

  // 8. Physical key forwarding sends Meta + combos identically (no single-key special case for 'v')
  {
    const h = loadHarness({lock: async () => {}, unlock() {}});
    const events = [];
    vm.runInNewContext('remote = {queue: [], heldKeys: new Set(), flushing: true};', h.sandbox);
    h.sandbox.remoteQueue = ev => events.push(ev);
    const combos = [
      [{code: 'MetaLeft', key: 'Meta'}, {code: 'KeyV', key: 'v'}],
      [{code: 'MetaLeft', key: 'Meta'}, {code: 'KeyC', key: 'c'}],
      [{code: 'MetaLeft', key: 'Meta'}, {code: 'Tab', key: 'Tab'}],
      [{code: 'MetaLeft', key: 'Meta'}, {code: 'KeyD', key: 'd'}],
      [{code: 'MetaLeft', key: 'Meta'}, {code: 'Space', key: ' '}],
    ];
    for (const [mod, k] of combos) {
      events.length = 0;
      const r1 = h.triggerKey('keydown', mod);
      const r2 = h.triggerKey('keydown', k);
      const r3 = h.triggerKey('keyup', k);
      const r4 = h.triggerKey('keyup', mod);
      assert.ok(r1.prevented && r2.prevented && r3.prevented && r4.prevented);
      assert.equal(events[0].key, 'Meta');
      assert.equal(events[0].type, 'key_down');
      assert.equal(events[1].type, 'key_down');
      assert.equal(events[2].type, 'key_up');
      assert.equal(events[3].key, 'Meta');
      assert.equal(events[3].type, 'key_up');
    }
  }

  // 9. admin.html note contains no Alt+V suggestion
  {
    const adminHtml = fs.readFileSync(path.join(__dirname, '..', 'admin.html'), 'utf8');
    assert.ok(adminHtml.includes('id="ccLockNote"'));
    assert.ok(adminHtml.includes('全屏后可用 Win 组合键'));
    assert.ok(!/Alt\+V/i.test(adminHtml));
  }

  console.log('test_remote_keyboard_lock: all checks passed');
}

main().catch(err => { console.error(err); process.exit(1); });
