'use strict';
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const test = require('node:test');
const vm = require('node:vm');

const js = fs.readFileSync(path.join(__dirname, '..', 'remote.js'), 'utf8');

function makeClassList(initial = []) {
  const set = new Set(initial);
  return {
    add: (c) => set.add(c),
    remove: (c) => set.delete(c),
    toggle: (c, force) => (force === undefined ? (set.has(c) ? set.delete(c) : set.add(c)) : (force ? set.add(c) : set.delete(c))),
    contains: (c) => set.has(c),
  };
}

function createHarness(stored = {}, dpr = 1.5) {
  let now = 1000;
  const store = new Map(Object.entries(stored));
  const toasts = [];
  const dcSent = [];
  const apiCalls = [];
  const nodes = {
    remoteWrap: { style: {}, classList: makeClassList(), clientWidth: 1200, clientHeight: 750, addEventListener() {}, appendChild() {} },
    remoteVideo: {
      style: {},
      videoWidth: 2560,
      videoHeight: 1600,
      srcObject: null,
      paused: false,
      ended: false,
      focus() {},
      addEventListener() {},
      getBoundingClientRect() {
        const w = parseFloat(this.style.width) || 1200;
        const h = parseFloat(this.style.height) || 750;
        return { left: 0, top: 0, width: w, height: h };
      },
    },
    remoteHud: { style: {}, classList: makeClassList(['hidden']), innerHTML: '' },
    remoteHudToggle: { checked: true },
    remoteInfo: { textContent: '' },
    ccQosBadge: { textContent: '', className: '' },
    ccAutoQosBtn: { classList: makeClassList() },
  };
  const ctx = vm.createContext({
    $: (id) => nodes[id] || null,
    localStorage: {
      getItem: (k) => (store.has(k) ? store.get(k) : null),
      setItem: (k, v) => store.set(k, String(v)),
    },
    document: {
      hidden: false,
      getElementById: (id) => nodes[id] || null,
      querySelectorAll: () => [],
      createElement: () => ({ id: '', className: '', innerHTML: '', style: {}, classList: makeClassList(), addEventListener() {}, querySelector: () => null }),
      addEventListener() {},
    },
    window: {
      devicePixelRatio: dpr,
      addEventListener() {},
    },
    navigator: { maxTouchPoints: 0 },
    setTimeout() {},
    clearTimeout() {},
    clearInterval() {},
    console,
    performance: { now: () => now },
    Date: { now: () => now },
    toast: (msg) => toasts.push(msg),
    api: async (url, body) => {
      apiCalls.push({ url, ...body });
      return { ok: true };
    },
  });
  vm.runInContext(js, ctx);
  return {
    ctx,
    nodes,
    store,
    toasts,
    dcSent,
    apiCalls,
    advance(ms) { now += ms; },
    getNow() { return now; },
  };
}

test('QUALITY_PRESETS unlocks 24M original and 10M HD presets', () => {
  const h = createHarness();
  const presets = vm.runInContext('QUALITY_PRESETS', h.ctx);
  assert.equal(presets.orig.bitrate_kbps, 24000);
  assert.equal(presets.orig.fps, 60);
  assert.equal(presets.orig.max_width, 0);
  assert.equal(presets.hd.bitrate_kbps, 10000);
  assert.equal(presets.hd.fps, 60);
});

test('pixel-exact 1:1 mode aligns CSS dimensions to videoWidth / devicePixelRatio', () => {
  const h = createHarness({ war_cc_fit: 'none' }, 1.5);
  const exact = h.ctx.remoteComputePixelExactCss(2560, 1600, 1.5);
  assert.ok(Math.abs(exact.width - 2560 / 1.5) < 0.01);
  assert.ok(Math.abs(exact.height - 1600 / 1.5) < 0.01);

  h.ctx.remoteApplyFitMode();
  assert.equal(h.nodes.remoteWrap.classList.contains('is-pixel-exact'), true);
  assert.equal(h.nodes.remoteVideo.style.width, (2560 / 1.5).toFixed(2) + 'px');
  assert.equal(h.nodes.remoteVideo.style.height, (1600 / 1.5).toFixed(2) + 'px');
  assert.equal(h.nodes.remoteVideo.style.objectFit, 'fill');

  // Display scale should read ~1.0 (1:1 physical pixels) in pixel-exact mode.
  const dispScale = h.ctx.remoteComputeDisplayScale(h.nodes.remoteVideo, 1.5);
  assert.ok(Math.abs(dispScale - 1.0) < 0.01);

  // Switching back to contain clears inline dimensions and class.
  h.ctx.remoteSetFit('contain');
  assert.equal(h.nodes.remoteWrap.classList.contains('is-pixel-exact'), false);
  assert.equal(h.nodes.remoteVideo.style.width, '');
  assert.equal(h.nodes.remoteVideo.style.objectFit, 'contain');
});

test('remoteNormFromRect maps fill and contain accurately', () => {
  const h = createHarness();
  const r = { left: 100, top: 50, width: 800, height: 600 };
  // Fill stretches across entire rect regardless of 16:10 video aspect.
  const pFill = h.ctx.remoteNormFromRect(500, 350, r, 1920, 1080, 'fill');
  assert.equal(pFill.nx, 0.5);
  assert.equal(pFill.ny, 0.5);
  const pEdge = h.ctx.remoteNormFromRect(100, 50, r, 1920, 1080, 'fill');
  assert.equal(pEdge.nx, 0);
  assert.equal(pEdge.ny, 0);
});

test('saved manual preset is auto-applied on P2P connect while default stays auto QoS', () => {
  // Case 1: user saved manual orig preset
  const h1 = createHarness({
    war_cc_quality: 'orig',
    war_cc_fps: '60',
    war_cc_maxw: '0',
    war_cc_auto_qos: '0',
  });
  const sent1 = [];
  const cur1 = {
    p2pDc: { readyState: 'open', send: (s) => sent1.push(JSON.parse(s)) },
    autoQos: true,
    fps: 30,
    bitrate_kbps: 2500,
  };
  h1.ctx.remoteApplySavedPrefsOnConnect(cur1);
  assert.equal(sent1.length, 1);
  assert.deepEqual(sent1[0], {
    type: 'config',
    auto_qos: false,
    bitrate_kbps: 24000,
    fps: 60,
    max_width: 0,
  });
  assert.equal(cur1.autoQos, false);
  assert.equal(cur1.manualTarget.bitrate_kbps, 24000);

  // Case 2: fresh user (autoQos default true) does not override streamer startup
  const h2 = createHarness({});
  const sent2 = [];
  const cur2 = {
    p2pDc: { readyState: 'open', send: (s) => sent2.push(JSON.parse(s)) },
    autoQos: true,
    fps: 30,
    bitrate_kbps: 2500,
  };
  h2.ctx.remoteApplySavedPrefsOnConnect(cur2);
  assert.equal(sent2.length, 0);
  assert.equal(cur2.autoQos, true);
});

test('manual locked mode warns honestly on congestion without silent downgrade', async () => {
  const h = createHarness();
  const track = { id: 'p', readyState: 'live' };
  const stream = { getVideoTracks: () => [track] };
  let stats = new Map();
  const peer = {
    connectionState: 'connected',
    getStats: () => Promise.resolve(stats),
  };
  const state = {
    session_id: 's1',
    p2pPc: peer,
    p2pPeer: peer,
    p2pStream: stream,
    p2pActive: true,
    p2pDc: { readyState: 'open', send: (s) => h.dcSent.push(JSON.parse(s)) },
    fps: 60,
    bitrate_kbps: 24000,
    stream_w: 2560,
    stream_h: 1600,
    autoQos: false,
    manualTarget: { fps: 60, bitrate_kbps: 24000 },
  };
  h.nodes.remoteVideo.srcObject = stream;
  h.ctx.supplied = state;
  vm.runInContext('remote = supplied', h.ctx);
  h.ctx.remoteVideoMetrics(state);

  let totalBytes = 0, totalFrames = 0, totalDelay = 0, totalFreezes = 0, totalFreezeDur = 0;
  async function sampleStep(lagMs, freezes = 0) {
    h.advance(1000);
    totalBytes += 2000000;
    totalFrames += 60;
    totalDelay += (lagMs * 60) / 1000;
    totalFreezes += freezes;
    totalFreezeDur += freezes * 0.1;
    stats = new Map([['rtp', {
      id: 'rtp', ssrc: 7, type: 'inbound-rtp', kind: 'video',
      trackIdentifier: 'p', timestamp: h.getNow(),
      bytesReceived: totalBytes, framesDecoded: totalFrames,
      jitterBufferDelay: totalDelay,
      jitterBufferEmittedCount: totalFrames,
      freezeCount: totalFreezes, totalFreezesDuration: totalFreezeDur,
    }]]);
    await h.ctx.remoteCheckLag();
  }

  // Baseline window + 3 consecutive high-lag windows (>120ms)
  await sampleStep(160);
  await sampleStep(160);
  await sampleStep(160);
  assert.equal(state.manualCongested, undefined);
  await sampleStep(160);
  assert.equal(state.manualCongested, true);
  // NEVER silently downgrades via feedback API
  assert.equal(h.apiCalls.length, 0);
  assert.ok(h.toasts.some((t) => t.includes('超出网络承载')));
  assert.match(h.nodes.remoteHud.innerHTML, /网络吃紧/);

  // Recovery clears congestion flag
  await sampleStep(30, 0);
  assert.equal(state.manualCongested, false);

  // Resume auto QoS sends auto_qos: true and persists pref
  h.ctx.remoteSetAutoQos();
  assert.equal(h.store.get('war_cc_auto_qos'), '1');
  assert.equal(h.dcSent.at(-1).auto_qos, true);
});
