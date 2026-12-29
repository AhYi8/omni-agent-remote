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

function createHarness() {
  const toasts = [];
  const copied = [];
  const downloaded = [];
  const nodes = {};
  const makeNode = (id = '') => ({
    id,
    className: '',
    innerHTML: '',
    textContent: '',
    style: {},
    classList: makeClassList(),
    children: [],
    addEventListener() {},
    appendChild(child) {
      this.children.push(child);
      if (child.id) nodes[child.id] = child;
      return child;
    },
    click() {
      if (this.download) downloaded.push({ download: this.download, href: this.href });
    },
    querySelector: () => null,
    getBoundingClientRect: () => ({ left: 0, top: 0, width: 1280, height: 720 }),
  });

  nodes.remoteWrap = Object.assign(makeNode('remoteWrap'), { clientWidth: 1280, clientHeight: 720 });
  nodes.remoteVideo = Object.assign(makeNode('remoteVideo'), { videoWidth: 1920, videoHeight: 1080, srcObject: null, paused: false, ended: false, focus() {} });
  nodes.remoteHud = makeNode('remoteHud');
  nodes.remoteHud.classList.add('hidden');
  nodes.remoteHudToggle = { checked: true };
  nodes.remoteInfo = makeNode('remoteInfo');
  nodes.remoteHost = { value: 'win-box', addEventListener() {} };
  nodes.remoteCc = makeNode('remoteCc');
  nodes.ccDiagBadge = makeNode('ccDiagBadge');
  nodes.ccDiagSummary = makeNode('ccDiagSummary');
  nodes.ccDiagBody = makeNode('ccDiagBody');

  const blobs = [];
  const ctx = vm.createContext({
    $: (id) => nodes[id] || null,
    localStorage: { getItem: () => null, setItem() {} },
    document: {
      hidden: false,
      getElementById: (id) => nodes[id] || null,
      querySelectorAll: () => [],
      createElement: (tag) => makeNode(tag),
      addEventListener() {},
    },
    window: {
      devicePixelRatio: 1,
      addEventListener() {},
      matchMedia: () => ({ matches: false, addEventListener() {} }),
    },
    navigator: {
      clipboard: {
        writeText: async (text) => { copied.push(text); },
      },
    },
    Blob: function FakeBlob(parts, opts) {
      this.parts = parts;
      this.type = opts && opts.type;
      blobs.push(this);
    },
    URL: {
      createObjectURL: () => 'blob:mock-diag',
      revokeObjectURL() {},
    },
    performance: { now: () => 10000 },
    Date,
    Math,
    Number,
    String,
    Array,
    Object,
    JSON,
    Map,
    Set,
    console,
    setTimeout: () => 1,
    clearTimeout() {},
    setInterval: () => 1,
    clearInterval() {},
    toast: (msg) => toasts.push(msg),
    api: async () => ({}),
    status: { hosts: [{ name: 'win-box', os: 'windows' }] },
  });

  vm.runInContext(js, ctx);
  return { ctx, nodes, toasts, copied, downloaded, blobs };
}

test('diagnostics defaults to disconnected summary with collapsed details', () => {
  const { ctx, nodes } = createHarness();
  const sec = nodes.remoteCc.children.find((c) => c.id === 'ccDiagSec');
  assert.ok(sec, 'diagnostics section should be created inside #remoteCc');
  assert.match(sec.innerHTML, /<details class="diag-details" id="ccDiagDetails">/);
  assert.doesNotMatch(sec.innerHTML, /<details[^>]*\bopen\b/);

  const summary = ctx.remoteBuildDiagSummary(null);
  assert.equal(summary.connected, false);
  assert.equal(summary.health.level, 'off');
  assert.equal(summary.health.label, '未连接');
});

test('direct P2P healthy session computes jitter, loss, codec, encoder, and channel states', () => {
  const { ctx, nodes } = createHarness();
  const m = { rtp: null, render: { presented: 100 }, renderBaseline: { at: 9000, presented: 70 }, route: 'p2p' };

  // Seed baseline window
  ctx.remoteVideoSample(m, {
    id: 'inbound-1',
    ssrc: 1234,
    timestamp: 9000,
    bytesReceived: 100000,
    framesDecoded: 100,
    framesDropped: 2,
    packetsLost: 1,
    packetsReceived: 1000,
    jitter: 0.006,
    frameWidth: 1920,
    frameHeight: 1080,
    jitterBufferDelay: 2.0,
    jitterBufferEmittedCount: 100,
    freezeCount: 0,
    totalFreezesDuration: 0,
  }, 9000, 'video/H264');

  // Advance 1s window
  m.render = { presented: 130 };
  m.renderBaseline = { at: 9000, presented: 100 };
  const sample = ctx.remoteVideoSample(m, {
    id: 'inbound-1',
    ssrc: 1234,
    timestamp: 10000,
    bytesReceived: 600000, // 4.0 Mbps
    framesDecoded: 130,
    framesDropped: 2,
    packetsLost: 1,
    packetsReceived: 1500,
    jitter: 0.005, // 5 ms
    frameWidth: 1920,
    frameHeight: 1080,
    jitterBufferDelay: 2.6,
    jitterBufferEmittedCount: 130, // 20 ms lag
    freezeCount: 0,
    totalFreezesDuration: 0,
  }, 10000, 'video/H264');
  m.sample = sample;

  assert.equal(sample.jitterMs, 5);
  assert.equal(sample.lossPct, 0);
  assert.equal(sample.framesDropped, 0);
  assert.equal(sample.codec, 'video/H264');
  assert.ok(Math.abs(sample.mbps - 4.0) < 0.01);
  assert.ok(Math.abs(sample.lagMs - 20) < 0.01);

  const cur = {
    mode: 'control',
    channel: 'direct',
    encoder: 'native:vram:h264',
    rttMs: 18,
    actual_fps: 30,
    fps: 30,
    bitrate_kbps: 4000,
    stream_w: 1920,
    stream_h: 1080,
    real_w: 2560,
    real_h: 1600,
    capture_ms: 4,
    encode_ms: 5,
    autoQos: true,
    tier: 1,
    idle: false,
    p2pDc: { readyState: 'open' },
    videoMetrics: m,
    diagEvents: [],
  };
  const s = ctx.remoteBuildDiagSummary(cur);
  assert.equal(s.health.level, 'ok');
  assert.equal(s.health.label, '连接顺畅');
  assert.equal(s.route, 'p2p');
  assert.equal(s.network.rtt_ms, 18);
  assert.equal(s.network.jitter_ms, 5);
  assert.equal(s.network.packet_loss_pct, 0);
  assert.equal(s.video.codec, 'video/H264');
  assert.equal(s.video.encoder_label, '原生硬编（显卡零拷贝）');
  assert.equal(s.channels.clipboard.mode, 'bidirectional');
  assert.equal(s.channels.file.mode, 'bidirectional');
  assert.equal(s.channels.datachannel_state, 'open');
});

test('forced relay (WHEP + relay443) nulls P2P-only fields and marks channels unavailable', () => {
  const { ctx } = createHarness();
  const cur = {
    mode: 'control',
    channel: 'relay443',
    encoder: 'libx264',
    rttMs: 999, // must be ignored when route is whep
    capture_ms: 12,
    encode_ms: 18,
    actual_fps: 25,
    fps: 30,
    bitrate_kbps: 2000,
    stream_w: 1280,
    stream_h: 720,
    p2pDc: null,
    videoMetrics: {
      route: 'whep',
      sample: { lagMs: 45, jitterMs: 9, lossPct: 0.2, decodeFps: 25, renderFps: 25, mbps: 1.8, freezes: 0, freezeMs: 0 },
    },
    diagEvents: [],
  };
  const s = ctx.remoteBuildDiagSummary(cur);
  assert.equal(s.route, 'whep');
  assert.equal(s.channel, 'relay443');
  assert.match(s.health.summary, /443 中继播放/);
  assert.equal(s.network.rtt_ms, null);
  assert.equal(s.video.capture_ms, null);
  assert.equal(s.video.encode_ms, null);
  assert.equal(s.video.actual_fps_remote, null);
  assert.equal(s.channels.datachannel_state, 'unavailable');
  assert.equal(s.channels.clipboard.ready, false);
  assert.equal(s.channels.file.ready, false);
  assert.equal(s.channels.audio.ready, false);
  assert.ok(s.missing_fields.some((f) => f.includes('rtt_ms')));
});

test('rate-limited congestion reports honest symptoms, downgrade reason, and watch-mode channel limits', () => {
  const { ctx } = createHarness();
  const cur = {
    mode: 'watch',
    channel: 'direct',
    encoder: 'native:hwram:h264',
    rttMs: 210,
    fps: 60,
    bitrate_kbps: 10000,
    autoQos: false,
    manualCongested: true,
    idle: false,
    tier: 2,
    p2pDc: { readyState: 'open' },
    videoMetrics: {
      route: 'p2p',
      sample: {
        lagMs: 185,
        jitterMs: 36.4,
        lossPct: 6.5,
        decodeFps: 18,
        renderFps: 18,
        mbps: 1.5,
        freezes: 2,
        freezeMs: 640,
      },
    },
    diagEvents: [],
  };
  ctx.remoteRecordDiagEvent(cur, 'manual_congested', '手动锁档下网络吃紧（缓冲 185 ms，未自动降档）');
  const s = ctx.remoteBuildDiagSummary(cur);
  assert.equal(s.health.level, 'err');
  assert.equal(s.health.label, '连接偏卡');
  assert.match(s.health.summary, /缓冲偏高/);
  assert.match(s.health.summary, /延迟偏高/);
  assert.match(s.health.summary, /抖动偏大/);
  assert.match(s.health.summary, /丢包严重/);
  assert.match(s.health.summary, /频繁卡顿/);
  assert.equal(s.qos.downgrade_reason, 'manual_congested');
  assert.equal(s.channels.clipboard.mode, 'receive_only');
  assert.equal(s.channels.file.mode, 'download_only');
});

test('counter reset yields null packet loss instead of negative percentage', () => {
  const { ctx } = createHarness();
  const m = { rtp: null, render: null, renderBaseline: null };
  ctx.remoteVideoSample(m, {
    id: 'v1', ssrc: 1, timestamp: 1000,
    bytesReceived: 50000, framesDecoded: 50,
    packetsLost: 20, packetsReceived: 500,
    jitterBufferDelay: 1, jitterBufferEmittedCount: 50,
    freezeCount: 0, totalFreezesDuration: 0,
  }, 1000);
  const sample = ctx.remoteVideoSample(m, {
    id: 'v1', ssrc: 1, timestamp: 2000,
    bytesReceived: 80000, framesDecoded: 80,
    packetsLost: 5, packetsReceived: 600, // reset in packetsLost
    jitterBufferDelay: 2, jitterBufferEmittedCount: 80,
    freezeCount: 0, totalFreezesDuration: 0,
  }, 2000);
  assert.equal(sample.lossPct, null);
  assert.equal(sample.packetsLostDelta, null);
});

test('exported diagnostic summary strips all tokens, SDP, host identifiers, frames, and clipboard contents', async () => {
  const { ctx, copied, blobs } = createHarness();
  const secretCur = {
    session_id: 'SECRET_SESSION_ID',
    host: 'SECRET_HOST_NAME',
    view_user: 'SECRET_VIEW_USER',
    view_key: 'SECRET_VIEW_KEY',
    whep_url: 'https://example.invalid/SECRET_WHEP_PATH',
    token: 'SECRET_BEARER_TOKEN',
    sdp: 'v=0 SECRET_SDP_DATA',
    clipboardText: 'SECRET_CLIPBOARD_BODY',
    lastClipSync: { at: Date.now(), dir: 'in', kind: 'text', len: 21 },
    mode: 'control',
    channel: 'direct',
    encoder: 'native:vram:h264',
    rttMs: 22,
    p2pDc: { readyState: 'open' },
    videoMetrics: { route: 'p2p', sample: { lagMs: 25, jitterMs: 4, lossPct: 0, mbps: 3.2, decodeFps: 30, renderFps: 30 } },
    diagEvents: [],
  };
  vm.runInContext('remote = ' + JSON.stringify(secretCur) + ';', ctx);
  const summary = ctx.remoteBuildDiagSummary();
  const raw = JSON.stringify(summary);

  for (const needle of [
    'SECRET_SESSION_ID',
    'SECRET_HOST_NAME',
    'SECRET_VIEW_USER',
    'SECRET_VIEW_KEY',
    'SECRET_WHEP_PATH',
    'SECRET_BEARER_TOKEN',
    'SECRET_SDP_DATA',
    'SECRET_CLIPBOARD_BODY',
    'session_id',
    'view_user',
    'view_key',
    'whep_url',
  ]) {
    assert.equal(raw.includes(needle), false, `diagnostic summary leaked ${needle}`);
  }

  const okCopy = await ctx.remoteCopyDiagSummary();
  assert.equal(okCopy, true);
  assert.equal(copied.length, 1);
  assert.equal(copied[0].includes('SECRET_'), false);

  const okExport = ctx.remoteExportDiagSummary();
  assert.equal(okExport, true);
  assert.equal(blobs.length, 1);
  assert.equal(blobs[0].parts.join('').includes('SECRET_'), false);
});

test('HUD labels static screen instead of alarming 0fps', () => {
  const src = fs.readFileSync(path.join(__dirname, '..', 'remote.js'), 'utf8');
  assert.match(src, /stillScreen = m\?\.route === 'p2p' &&\s+remoteStillScreen\(remote, effFps, Date\.now\(\)\)/);
  assert.match(src, /stillScreen \? '静止'/);
  const fn = src.match(/function remoteStillScreen\(remote, effFps, now\)\{[\s\S]*?\n\}/);
  assert.ok(fn, 'remoteStillScreen not found');
  const still = new Function(fn[0] + '; return remoteStillScreen;')();
  assert.equal(still({idle: true}, 0, 100000), true);
  assert.equal(still({idle: false, lastIdleAt: 90000}, 0, 100000), true);
  assert.equal(still({idle: false, lastIdleAt: 80000}, 0, 100000), false);
  assert.equal(still({idle: true}, 13, 100000), false);
  assert.equal(still({}, 0, 100000), false);
});

test('HUD falls back to decode fps when render fps is stuck at 0', () => {
  const src = fs.readFileSync(path.join(__dirname, '..', 'remote.js'), 'utf8');
  const fn = src.match(/function remoteEffectiveFps\(sample\)\{[\s\S]*?\n\}/);
  assert.ok(fn, 'remoteEffectiveFps not found');
  const eff = new Function(fn[0] + '; return remoteEffectiveFps;')();
  assert.equal(eff({renderFps: 0, decodeFps: 13}), 13);
  assert.equal(eff({renderFps: 25, decodeFps: 30}), 25);
  assert.equal(eff({renderFps: 0, decodeFps: 0}), 0);
  assert.equal(eff({}), null);
  assert.match(src, /const effFps = remoteEffectiveFps\(sample\)/);
});

test('Stage 0: render interval p50/p95, stall count, and rVFC fallback', () => {
  const { ctx } = createHarness();
  const binding = { route: 'p2p', sample: {} };
  // 30 fps target -> stall threshold = max(100, 83.3) = 100ms
  for (const ts of [0, 33, 66, 100, 240, 273, 306]) {
    ctx.remoteRecordRenderInterval(binding, ts, 30);
  }
  const rtSupported = ctx.remoteRenderTimingStats(binding, { requestVideoFrameCallback() {} });
  assert.equal(rtSupported.rvfc_supported, true);
  assert.equal(rtSupported.sample_count, 6);
  assert.equal(rtSupported.stall_count, 1); // 140ms gap
  assert.ok(rtSupported.interval_p50_ms >= 33 && rtSupported.interval_p50_ms <= 34);
  assert.ok(rtSupported.interval_p95_ms >= 34);

  const rtFallback = ctx.remoteRenderTimingStats({ route: 'whep' }, {});
  assert.equal(rtFallback.rvfc_supported, false);
  assert.equal(rtFallback.sample_count, 0);
  assert.equal(rtFallback.interval_p50_ms, null);
  assert.equal(rtFallback.interval_p95_ms, null);
});

test('Stage 0: frame_timing sanitization, honest e2e estimate, and backward compatibility', () => {
  const { ctx } = createHarness();
  const curWithFt = {
    mode: 'control',
    channel: 'direct',
    encoder: 'native:vram:h264',
    rttMs: 20,
    fps: 30,
    bitrate_kbps: 4000,
    frameTiming: {
      clock: 'sender_monotonic',
      sample_stride: 1,
      window_capacity: 256,
      capture_wait_ms: { p50: 16.5, p95: 33.2, n: 60 },
      encode_ms: { p50: 4.5, p95: 9.1, n: 60 },
      queue_wait_ms: { p50: 1.0, p95: 3.0, n: 60 },
      send_ms: { p50: 99, p95: 99, n: 1 },
      sender_total_ms: { p50: 99, p95: 99, n: 1 },
      secret_leak: 'MUST_NOT_PASS',
    },
    p2pDc: { readyState: 'open' },
    videoMetrics: {
      route: 'p2p',
      sample: { lagMs: 15, jitterMs: 4, lossPct: 0, decodeFps: 30, renderFps: 30, mbps: 3.8 },
    },
    diagEvents: [],
  };
  const s = ctx.remoteBuildDiagSummary(curWithFt);
  assert.equal(s.frame_timing.clock, 'sender_monotonic');
  assert.equal(s.frame_timing.capture_wait_ms.p50, 16.5);
  assert.equal(s.frame_timing.capture_ms, undefined);
  assert.equal(s.frame_timing.send_ms, undefined);
  assert.equal(s.frame_timing.sender_total_ms, undefined);
  assert.equal(s.frame_timing.encode_ms.p95, 9.1);
  assert.equal(s.frame_timing.queue_wait_ms.p50, 1.0);
  assert.equal(JSON.stringify(s).includes('MUST_NOT_PASS'), false);
  // Excludes capture_wait_ms: encode(4.5) + queue_wait(1.0) + RTT/2(10.0) + lag(15.0) = 30.5
  assert.equal(s.e2e_estimate.p50_ms, 30.5);
  assert.match(s.e2e_estimate.label, /不含采集等待/);
  assert.ok(s.missing_fields.some((f) => f.includes('capture_ms_work')));
  assert.equal(s.e2e_estimate.method, 'estimated_rtt_half_plus_local_stages');
  assert.match(s.e2e_estimate.label, /估算/);

  // Older streamer without frame_timing stays backward compatible
  const curLegacy = {
    mode: 'control',
    channel: 'direct',
    rttMs: 20,
    fps: 30,
    bitrate_kbps: 4000,
    p2pDc: { readyState: 'open' },
    videoMetrics: { route: 'p2p', sample: { lagMs: 15 } },
    diagEvents: [],
  };
  const sOld = ctx.remoteBuildDiagSummary(curLegacy);
  assert.equal(sOld.frame_timing, null);
  assert.equal(sOld.e2e_estimate.p50_ms, null);
  assert.ok(sOld.missing_fields.some((f) => f.includes('frame_timing')));
  assert.ok(sOld.missing_fields.some((f) => f.includes('glass_to_glass_measured')));
});

test('Stage 0: diagnostics UI renders em-dash for missing actuals instead of target values', () => {
  const { ctx, nodes } = createHarness();
  vm.runInContext(
    "remote = { mode:'control', channel:'direct', fps:60, bitrate_kbps:10000, p2pDc:{readyState:'open'}, videoMetrics:{ route:'p2p', sample:{} }, diagEvents:[] };",
    ctx
  );
  ctx.remoteRenderDiagUi();
  const html = nodes.ccDiagBody.innerHTML;
  assert.match(html, /帧率 目标\/解码\/呈现\(窗均\)/);
  assert.match(html, /60 \/ — \/ —/);
  assert.match(html, /码率 BWE\/目标\/实收/);
  assert.match(html, /— \/ 10\.00 \/ —/);
  assert.match(html, /端到端估算/);
});

test('Stage 0 fix1: remotePercentile uses standard nearest-rank ceil formula', () => {
  const { ctx } = createHarness();
  const vals = [9, 2, 7, 1, 10, 4, 6, 3, 8, 5];
  assert.equal(ctx.remotePercentile(vals, 50), 5);
  assert.equal(ctx.remotePercentile(vals, 95), 10);
  assert.equal(ctx.remotePercentile([5, 6, 300, 400], 50), 6);
  assert.equal(ctx.remotePercentile([5, 6, 300, 400], 95), 400);
  assert.equal(ctx.remotePercentile([], 95), null);
});

test('Stage 1: adaptive jitter buffer target tiers and hysteresis', () => {
  const { ctx } = createHarness();
  assert.equal(ctx.remoteComputeJitterTargetMs(null, null), null);
  assert.equal(ctx.remoteComputeJitterTargetMs(25, 8), 0);
  assert.equal(ctx.remoteComputeJitterTargetMs(60, 15), 0);
  assert.equal(ctx.remoteComputeJitterTargetMs(120, 28), 20);
  assert.equal(ctx.remoteComputeJitterTargetMs(200, 50), 40);

  const m = { route: 'p2p' };
  const receiver = { jitterBufferTarget: 0, playoutDelayHint: 0 };
  // Initial assignment
  assert.equal(ctx.remoteApplyJitterTarget(m, receiver, 25, 8, 1000), 0);
  assert.equal(receiver.jitterBufferTarget, 0);
  // Cooldown blocks jump within 4000ms
  assert.equal(ctx.remoteApplyJitterTarget(m, receiver, 200, 50, 2500), 0);
  assert.equal(receiver.jitterBufferTarget, 0);
  // After cooldown and >= 15ms diff, updates cleanly
  assert.equal(ctx.remoteApplyJitterTarget(m, receiver, 200, 50, 6000), 40);
  assert.equal(receiver.jitterBufferTarget, 40);
  assert.equal(receiver.playoutDelayHint, 0.04);
  // Unsupported browser receiver does not throw
  assert.equal(ctx.remoteApplyJitterTarget({ route: 'p2p' }, {}, 30, 10, 1000), null);
});

test('Stage 1: BWE sanitization, server downgrade_reason preference, and rVFC active_fps', () => {
  const { ctx, nodes } = createHarness();
  const cur = {
    mode: 'control',
    channel: 'direct',
    rttMs: 36,
    fps: 60,
    bitrate_kbps: 7600,
    idle: true,
    bwe: {
      estimated_bps: 12400000,
      source: 'twcc',
      can_probe: true,
      pacer_bps: 15500000,
      pacer_burst_bytes: 28672,
      secret_bwe_field: 'STRIP_ME',
    },
    downgradeReason: 'bwe_cap',
    p2pDc: { readyState: 'open' },
    videoMetrics: {
      route: 'p2p',
      renderIntervals: [50, 50, 50],
      sample: { lagMs: 25, jitterMs: 11, lossPct: 0, decodeFps: 3, renderFps: 3, mbps: 1.2 },
    },
    diagEvents: [{ at: Date.now(), reason: 'auto_qos_lag', text: 'inferred' }],
  };
  const s = ctx.remoteBuildDiagSummary(cur);
  assert.equal(s.bwe.estimated_bps, 12400000);
  assert.equal(s.bwe.source, 'twcc');
  assert.equal(JSON.stringify(s).includes('STRIP_ME'), false);
  assert.equal(s.qos.downgrade_reason, 'bwe_cap');
  assert.equal(s.qos.downgrade_reason_source, 'server');
  assert.equal(s.render_timing.active_fps, 20.0);

  vm.runInContext('remote = ' + JSON.stringify(cur) + ';', ctx);
  ctx.remoteRenderDiagUi();
  const html = nodes.ccDiagBody.innerHTML;
  assert.match(html, /静止节能，非卡顿/);
  assert.match(html, /12\.40 \/ 7\.60 \/ 1\.20 Mbps/);
  assert.match(html, /20\.0 fps/);
});

test('Stage 1 fix2: remoteFeedback reads real cur.rttMs & m.sample.lossPct and remoteCheckLag reports every sample', async () => {
  const { ctx, nodes } = createHarness();
  const dcSent = [];
  const apiCalls = [];
  const fakeTrack = { id: 't1', kind: 'video', readyState: 'live' };
  const fakeStream = { getVideoTracks: () => [fakeTrack] };
  nodes.remoteVideo.srcObject = fakeStream;
  nodes.remoteVideo.paused = false;
  nodes.remoteVideo.ended = false;
  let statsStep = 0;
  const fakeReceiver = {
    track: fakeTrack,
    getStats: async () => {
      statsStep++;
      return new Map([
        ['in', {
          type: 'inbound-rtp',
          kind: 'video',
          ssrc: 1001,
          bytesReceived: statsStep * 100000,
          packetsReceived: statsStep * 100,
          packetsLost: statsStep === 1 ? 0 : (statsStep - 1) * 2,
          jitterBufferDelay: statsStep * 0.12 * 30,
          jitterBufferEmittedCount: statsStep * 30,
          framesDecoded: statsStep * 30,
        }],
      ]);
    },
  };
  const fakePeer = {
    connectionState: 'connected',
    getReceivers: () => [fakeReceiver],
  };
  const cur = {
    session_id: 's1',
    autoQos: true,
    rttMs: 42,
    feedbackEpoch: 1,
    p2pActive: true,
    p2pPeer: fakePeer,
    p2pPc: fakePeer,
    p2pStream: fakeStream,
    p2pDc: { readyState: 'open', send: (msg) => dcSent.push(JSON.parse(msg)) },
    diagEvents: [],
  };
  ctx.document.hidden = false;
  ctx.api = async (path, body) => { apiCalls.push({ path, body }); };
  let fakeNow = 10000;
  ctx.Date = Object.assign(function(...a){ return new Date(...a); }, { now: () => fakeNow });
  ctx.performance = { now: () => fakeNow };
  ctx.__testCur = cur;
  vm.runInContext('remote = __testCur;', ctx);

  // Sample 1 establishes baseline.
  await ctx.remoteCheckLag();
  // Samples 2, 3, 4: continuous high lag (~120 ms) with 2/102 (~1.96%) loss.
  for (let i = 0; i < 3; i++) {
    fakeNow += 1500;
    await ctx.remoteCheckLag();
  }
  const nf = dcSent.filter((m) => m.type === 'net_feedback');
  assert.equal(nf.length, 3, `expected 3 net_feedback sends, got ${nf.length}`);
  assert.equal(nf[0].rtt_ms, 42);
  assert.ok(nf[0].loss_pct > 1.9 && nf[0].loss_pct < 2.0, `unexpected loss_pct: ${nf[0].loss_pct}`);
  const sampleCalls = apiCalls.filter((c) => c.path === '/admin/api/remote/feedback' && c.body.action === 'sample');
  assert.equal(sampleCalls.length, 3, `expected 3 sample API calls, got ${sampleCalls.length}`);
});

test('latency diagnostics: p2p ontrack sets jitterBufferTarget=0, assembly/decode/jbMin/rxInterval & pacer allowlist', () => {
  const { ctx } = createHarness();
  // Verify p2pPc.ontrack immediately initializes jitterBufferTarget=0 and playoutDelayHint=0.
  assert.match(js, /pc\.ontrack = ev=>\{\s*try\{ if\(ev\.receiver && 'jitterBufferTarget' in ev\.receiver\) ev\.receiver\.jitterBufferTarget = 0;/);

  const m = { rtp: null, render: null, renderBaseline: null, route: 'p2p' };
  ctx.remoteVideoSample(m, {
    id: 'v1', ssrc: 9, timestamp: 1000,
    bytesReceived: 100000, framesDecoded: 10,
    jitterBufferDelay: 0.2, jitterBufferEmittedCount: 10,
    jitterBufferMinimumDelay: 0.1,
    totalAssemblyTime: 0.05, framesAssembledFromMultiplePackets: 10,
    totalDecodeTime: 0.04,
    freezeCount: 0, totalFreezesDuration: 0,
  }, 1000);
  const s = ctx.remoteVideoSample(m, {
    id: 'v1', ssrc: 9, timestamp: 2000,
    bytesReceived: 500000, framesDecoded: 40,
    jitterBufferDelay: 1.1, jitterBufferEmittedCount: 40, // 30ms lag
    jitterBufferMinimumDelay: 0.7, // 20ms jbMin
    totalAssemblyTime: 0.35, framesAssembledFromMultiplePackets: 40, // 10ms assembly
    totalDecodeTime: 0.19, // 5ms decode
    freezeCount: 0, totalFreezesDuration: 0,
  }, 2000);
  assert.ok(Math.abs(s.lagMs - 30) < 0.01);
  assert.ok(Math.abs(s.jbMinMs - 20) < 0.01);
  assert.ok(Math.abs(s.assemblyMs - 10) < 0.01);
  assert.ok(Math.abs(s.decodeMs - 5) < 0.01);

  const binding = { route: 'p2p', sample: s };
  for (const ts of [100, 133, 166, 200]) {
    ctx.remoteRecordRenderInterval(binding, ts, 30, ts - 2);
  }
  const rt = ctx.remoteRenderTimingStats(binding, { requestVideoFrameCallback() {} });
  assert.equal(rt.rx_sample_count, 3);
  assert.ok(rt.rx_interval_p50_ms >= 33 && rt.rx_interval_p50_ms <= 34);

  const cur = {
    mode: 'control',
    channel: 'direct',
    rttMs: 28,
    fps: 30,
    bitrate_kbps: 7600,
    pacer: { mode: 'tx_pacer', pacer_bps: 40000000, pacer_burst_bytes: 28672, playout_max_ms: 0, secret_pacer: 'NOPE' },
    frameTiming: {
      clock: 'sender_monotonic',
      sample_stride: 1,
      window_capacity: 256,
      capture_wait_ms: { p50: 4.5, p95: 34.0, n: 60 },
      encode_ms: { p50: 4.2, p95: 6.1, n: 60 },
      queue_wait_ms: { p50: 0.3, p95: 1.1, n: 60 },
      tx_interval_ms: { p50: 33.1, p95: 35.2, n: 60 },
      tx_pace_ms: { p50: 0.0, p95: 4.5, n: 60 },
      pts_drift_ms: { p50: 0.4, p95: 1.2, n: 60 },
    },
    p2pDc: { readyState: 'open' },
    videoMetrics: binding,
    diagEvents: [],
  };
  const sum = ctx.remoteBuildDiagSummary(cur);
  assert.equal(sum.network.assembly_ms, 10);
  assert.equal(sum.network.jb_min_ms, 20);
  assert.equal(sum.video.decode_ms, 5);
  assert.equal(sum.pacer.mode, 'tx_pacer');
  assert.equal(sum.pacer.playout_max_ms, 0);
  assert.equal(sum.frame_timing.tx_interval_ms.p50, 33.1);
  assert.equal(sum.frame_timing.tx_pace_ms.p95, 4.5);
  assert.equal(sum.frame_timing.pts_drift_ms.p50, 0.4);
  assert.equal(JSON.stringify(sum).includes('NOPE'), false);
});
