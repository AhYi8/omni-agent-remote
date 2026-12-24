#!/usr/bin/env node
// 断线自恢复与会话保持：退避/大白话原因/状态恢复/ICE restart/
// 全新重协商/防重复与旧会话代次校验。全部为模拟场景（假 RTCPeerConnection、
// 假 DataChannel、假定时器），不代表真机验证。
'use strict';
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

const ROOT = path.resolve(__dirname, '..');
const remoteJs = fs.readFileSync(path.join(ROOT, 'remote.js'), 'utf8');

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

function makeHarness() {
  let now = 100000;
  let nextId = 1;
  const timers = new Map(); // id -> {at, fn, interval}
  const toasts = [];
  const apiCalls = [];
  const pcs = [];
  let fetchImpl = async () => ({ ok: true, status: 200, text: async () => 'answer-sdp' });
  let modeVersionSeq = 0;
  let apiImpl = async () => ({ ok: true, sdp: 'answer-sdp', mode: 'control', mode_version: ++modeVersionSeq });

  function setTimeoutFake(fn, ms = 0) {
    const id = nextId++;
    timers.set(id, { at: now + Math.max(0, ms), fn, interval: 0 });
    return id;
  }
  function setIntervalFake(fn, ms = 0) {
    const id = nextId++;
    timers.set(id, { at: now + Math.max(1, ms), fn, interval: Math.max(1, ms) });
    return id;
  }
  async function flush() {
    for (let i = 0; i < 30; i++) await Promise.resolve();
  }
  async function advance(ms) {
    const target = now + ms;
    for (;;) {
      let best = null;
      for (const [id, t] of timers) {
        if (t.at <= target && (!best || t.at < best.t.at)) best = { id, t };
      }
      if (!best) break;
      now = best.t.at;
      if (best.t.interval) best.t.at = now + best.t.interval;
      else timers.delete(best.id);
      best.t.fn();
      await flush();
    }
    now = target;
    await flush();
  }

  const els = {};
  function makeEl(id) {
    if (els[id]) return els[id];
    const el = {
      id, tagName: 'DIV', style: {}, dataset: {}, className: '',
      textContent: '', value: '', checked: false, hidden: false,
      clientWidth: 800, clientHeight: 600, offsetWidth: 100, offsetHeight: 40,
      videoWidth: 1920, videoHeight: 1080, srcObject: null, children: [],
      currentTime: 0, paused: false, ended: false,
      classList: makeClassList(id === 'remoteHud' ? ['hidden'] : []),
      appendChild(c) { this.children.push(c); return c; },
      querySelector() { return null; },
      setAttribute() {}, getAttribute() { return null; },
      focus() {}, blur() {}, click() {},
      play: async () => {},
      addEventListener() {}, removeEventListener() {},
      getBoundingClientRect() { return { left: 0, top: 0, width: 800, height: 600 }; },
      getContext() { return { drawImage() {} }; },
    };
    els[id] = el;
    return el;
  }
  makeEl('remoteHost').value = 'lenovo';
  makeEl('remoteHudToggle').checked = true;

  class FakeDc {
    constructor() { this.readyState = 'connecting'; this.sent = []; }
    send(data) { this.sent.push(JSON.parse(data)); }
    open() { this.readyState = 'open'; if (this.onopen) this.onopen(); }
    close() { this.readyState = 'closed'; if (this.onclose) this.onclose(); }
  }
  class FakePc {
    constructor() {
      this.connectionState = 'new';
      this.iceConnectionState = 'new';
      this.iceGatheringState = 'complete';
      this.localDescription = null;
      this.offerOpts = [];
      this.closed = false;
      this.dc = null;
      pcs.push(this);
    }
    addTransceiver() {}
    createDataChannel() { this.dc = new FakeDc(); return this.dc; }
    async createOffer(opts) { this.offerOpts.push(opts || {}); return { type: 'offer', sdp: 'offer-sdp' }; }
    async setLocalDescription(d) { this.localDescription = d; }
    async setRemoteDescription() {}
    close() { this.closed = true; this.connectionState = 'closed'; }
    fireTrack() {
      const track = { id: 't' + pcs.length, readyState: 'live' };
      if (this.ontrack) this.ontrack({ track, streams: [{ getVideoTracks: () => [track] }], receiver: {} });
    }
    setState(conn, ice) {
      if (conn) this.connectionState = conn;
      if (ice) this.iceConnectionState = ice;
      if (this.onconnectionstatechange) this.onconnectionstatechange();
      if (this.oniceconnectionstatechange) this.oniceconnectionstatechange();
    }
  }

  const store = new Map();
  const ctx = vm.createContext({
    $: id => makeEl(id),
    localStorage: {
      getItem: k => (store.has(k) ? store.get(k) : null),
      setItem: (k, v) => store.set(k, String(v)),
    },
    document: {
      hidden: false, activeElement: null,
      getElementById: id => makeEl(id),
      querySelectorAll: () => [],
      createElement: () => makeEl('created-' + (nextId++)),
      addEventListener() {},
    },
    window: { devicePixelRatio: 1, addEventListener() {} },
    navigator: { maxTouchPoints: 0 },
    setTimeout: setTimeoutFake,
    clearTimeout: id => timers.delete(id),
    setInterval: setIntervalFake,
    clearInterval: id => timers.delete(id),
    console,
    performance: { now: () => now },
    Date: class extends Date { static now() { return now; } },
    toast: m => toasts.push(m),
    api: async (url, body) => { apiCalls.push({ url, body }); return apiImpl(url, body); },
    fetch: (...a) => fetchImpl(...a),
    RTCPeerConnection: FakePc,
    MediaStream: class { constructor(tracks) { this.tracks = tracks; } getVideoTracks() { return this.tracks; } },
    btoa: s => Buffer.from(s).toString('base64'),
    confirm: () => true,
  });
  vm.runInContext(remoteJs, ctx);
  const run = code => vm.runInContext(code, ctx);
  return {
    ctx, run, els, toasts, apiCalls, pcs, advance, flush,
    setFetch(f) { fetchImpl = f; },
    setApi(f) { apiImpl = f; },
    status() { return els.remoteInfo.textContent; },
  };
}

function makeCur(h, extra = {}) {
  h.run(`remote = Object.assign({
    session_id:'sid-1', host:'lenovo', gen:1, mode:'control', modeConfirmed:true, modeVersion:-1,
    queue:[], releaseQueue:[], heldKeys:new Set(), heldButtons:new Map(),
    comboTimers:new Set(), real_w:1920, real_h:1080, chanTxt:'直连',
    whep_url:'https://x/whep', view_user:'u', view_key:'k',
    pc:null, p2pPc:null, p2pDc:null, p2pActive:false, p2pStream:null,
    reconnecting:false, lastReconnect:0, autoQos:true,
    monitorIndex:0, privacyOn:false, sessionSnapshot:null,
    p2pGen:0, p2pAttempt:0, p2pEverActive:false, p2pConnecting:false,
    p2pRecovering:false, iceRestarting:false, p2pReconnectTimer:null,
    p2pReconnectGen:0, iceGraceTimer:null, p2pConnectTimer:null,
    statusFailCount:0, failCount:0, failSince:0,
  }, ${JSON.stringify(extra)})`);
  return h.run('remote');
}

async function main() {
  // 1. 退避：指数增长、抖动有界、封顶
  {
    const h = makeHarness();
    const d = h.run('remoteBackoffDelay');
    for (let i = 0; i < 50; i++) {
      assert.ok(d(0, 1000, 30000) >= 750 && d(0, 1000, 30000) <= 1250);
      assert.ok(d(10, 1000, 30000) <= 30000, 'cap');
      assert.ok(d(3, 1000, 30000) >= 6000, 'exponential growth');
    }
    console.log('ok backoff');
  }

  // 2. 大白话原因分类
  {
    const h = makeHarness();
    const r = h.run('remotePlainReason');
    assert.match(r(new Error('会话不存在或已过期')), /过期.*重新连接/);
    assert.match(r(new Error('设备离线')), /离线.*上线后会自动恢复/);
    assert.match(r(new Error('HTTP 401')), /重新登录/);
    assert.match(r(new TypeError('Failed to fetch')), /网络好像断了/);
    assert.match(r(new Error('webrtc offer failed: timeout')), /超时/);
    console.log('ok plain reason');
  }

  // 3. 会话状态恢复：显示器/手动画质/节能/音频/隐私屏；观看模式不恢复隐私屏
  {
    const h = makeHarness();
    const cur = makeCur(h, { monitorIndex: 1, privacyOn: true, autoQos: false });
    cur.manualTarget = { bitrate_kbps: 10000, fps: 60 };
    const sent = [];
    cur.p2pDc = { readyState: 'open', send: d => sent.push(JSON.parse(d)) };
    h.run('remoteAudioOn = true; remotePowerSave = false;');
    assert.equal(h.run('remoteRestoreSessionState(remote)'), true);
    const types = sent.map(m => m.type + (m.power_save !== undefined ? ':power' : ''));
    assert.ok(sent.some(m => m.type === 'monitor' && m.index === 1), 'monitor restored');
    assert.ok(sent.some(m => m.type === 'config' && m.auto_qos === false && m.bitrate_kbps === 10000), 'quality restored');
    assert.ok(sent.some(m => m.type === 'config' && m.power_save === false), 'power restored');
    assert.ok(sent.some(m => m.type === 'audio' && m.enabled === true), 'audio restored');
    assert.ok(sent.some(m => m.type === 'privacy' && m.enabled === true), 'privacy restored in control');
    // watch mode: no privacy restore
    sent.length = 0;
    cur.mode = 'watch';
    h.run("remoteMode = 'watch'; remoteRestoreSessionState(remote)");
    assert.ok(!sent.some(m => m.type === 'privacy'), 'watch must not restore privacy');
    assert.ok(sent.some(m => m.type === 'monitor'), 'watch may restore monitor');
    console.log('ok restore state');
  }

  // 4. 防重复调度 + 代次校验：重复 schedule 只排一个；旧代次定时器不触发
  {
    const h = makeHarness();
    const cur = makeCur(h, { p2pEverActive: true });
    h.run('globalThis.__tries = 0; remoteTryP2p = () => { globalThis.__tries++; };');
    h.run("remoteScheduleP2pReconnect(remote, 'x'); remoteScheduleP2pReconnect(remote, 'x');");
    await h.advance(5000);
    assert.equal(h.run('globalThis.__tries'), 1, 'dedup schedule');
    // schedule again then invalidate generation (simulate stop/new session)
    h.run("remoteScheduleP2pReconnect(remote, 'x'); remote.p2pReconnectGen++;");
    await h.advance(60000);
    assert.equal(h.run('globalThis.__tries'), 1, 'stale generation must not revive');
    console.log('ok dedup + generation');
  }

  // 5. 从未连上直连只重试有限次
  {
    const h = makeHarness();
    makeCur(h, { p2pEverActive: false, p2pAttempt: 3 });
    h.run('globalThis.__tries = 0; remoteTryP2p = () => { globalThis.__tries++; };');
    h.run("remoteScheduleP2pReconnect(remote, 'x')");
    await h.advance(60000);
    assert.equal(h.run('globalThis.__tries'), 0, 'never-active retries capped');
    console.log('ok never-active cap');
  }

  // 6. ICE restart 成功：同 pc、iceRestart offer、状态恢复、attempt 清零
  {
    const h = makeHarness();
    const cur = makeCur(h, { p2pEverActive: true, p2pAttempt: 2, monitorIndex: 1, p2pGen: 5 });
    const pc = new h.ctx.RTCPeerConnection();
    cur.p2pPc = pc;
    const sent = [];
    cur.p2pDc = { readyState: 'open', send: d => sent.push(JSON.parse(d)) };
    cur.p2pStream = { getVideoTracks: () => [{ id: 't', readyState: 'live' }] };
    pc.iceConnectionState = 'connected';
    pc.connectionState = 'connected';
    const ok = await h.run('remoteIceRestartP2p(remote, remote.p2pPc)');
    assert.equal(ok, true);
    assert.equal(pc.offerOpts[0] && pc.offerOpts[0].iceRestart, true);
    assert.equal(cur.p2pAttempt, 0);
    assert.equal(cur.p2pActive, true);
    assert.ok(sent.some(m => m.type === 'monitor' && m.index === 1), 'state restored after ice restart');
    assert.ok(h.apiCalls.some(c => c.url.includes('webrtc_offer')), 'offer via existing api');
    console.log('ok ice restart');
  }

  // 7. 完整模拟断网恢复：P2P 连上 -> DataChannel 断 -> 退避 -> 全新重协商
  //    -> 状态恢复；旧 dc 迟到回调不影响新会话
  {
    const h = makeHarness();
    const cur = makeCur(h, { monitorIndex: 1, privacyOn: true });
    h.run('remoteAudioOn = true;');
    const p = h.run('remoteTryP2p()');
    await h.flush();
    const pc1 = h.pcs[h.pcs.length - 1];
    pc1.fireTrack();
    pc1.dc.open();
    await p; await h.flush();
    assert.equal(cur.p2pActive, true, 'p2p active');
    assert.equal(cur.p2pEverActive, true);
    const sent1 = pc1.dc.sent.length;
    assert.ok(pc1.dc.sent.some(m => m.type === 'monitor'), 'initial restore sends monitor');
    // 断网：dc 关闭
    pc1.setState('failed', 'failed');
    pc1.dc.close();
    await h.flush();
    assert.equal(cur.p2pActive, false);
    assert.match(h.status(), /直连断了|快速恢复|中继/, 'plain status on drop: ' + h.status());
    // ICE restart 会因 dc 已关而失败，随后退避全新重协商
    await h.advance(20000);
    const pc2 = h.pcs[h.pcs.length - 1];
    assert.notEqual(pc2, pc1, 'fresh pc for renegotiation');
    pc2.fireTrack();
    pc2.dc.open();
    await h.flush();
    assert.equal(cur.p2pActive, true, 'p2p recovered');
    assert.equal(cur.p2pAttempt, 0, 'attempt reset after recovery');
    assert.ok(pc2.dc.sent.some(m => m.type === 'monitor' && m.index === 1), 'monitor restored after reconnect');
    assert.ok(pc2.dc.sent.some(m => m.type === 'privacy' && m.enabled === true), 'privacy restored after reconnect');
    assert.ok(pc2.dc.sent.some(m => m.type === 'audio' && m.enabled === true), 'audio restored after reconnect');
    assert.ok(h.toasts.includes('直连已恢复'), 'recovery toast');
    // 旧 dc 迟到 onclose 不得打掉新会话
    pc1.dc.onclose && pc1.dc.onclose();
    await h.flush();
    assert.equal(cur.p2pActive, true, 'stale dc callback ignored');
    assert.equal(cur.p2pDc, pc2.dc);
    console.log('ok simulated drop + recovery');
  }

  // 8. WHEP 失败：退避重试 + 大白话状态；恢复后提示
  {
    const h = makeHarness();
    const cur = makeCur(h);
    let calls = 0;
    h.setFetch(async () => {
      calls++;
      if (calls <= 3) return { ok: false, status: 500, text: async () => '' };
      return { ok: true, status: 200, text: async () => 'answer-sdp' };
    });
    await h.run("remoteConnectWhep('画面连接断了')");
    await h.advance(30000);
    assert.ok(calls >= 4, 'whep retried with backoff, calls=' + calls);
    assert.equal(cur.failCount, 0, 'fail count reset after recovery');
    assert.ok(h.toasts.includes('画面已恢复'), 'whep recovery toast');
    console.log('ok whep retry');
  }

  // 9. WHEP 持续失败时状态含大白话原因与重试次数
  {
    const h = makeHarness();
    makeCur(h);
    h.setFetch(async () => { throw new TypeError('Failed to fetch'); });
    await h.run("remoteConnectWhep('')");
    await h.advance(20000);
    assert.match(h.status(), /网络好像断了/, 'plain whep reason: ' + h.status());
    assert.match(h.status(), /第 \d+ 次重试/);
    console.log('ok whep plain status');
  }

  // 10. 服务端 mode fail-closed：无有限 mode_version 确认前输入一律
  //     只读（全缺失保留 control 意图但禁输入+释放按下状态；只有 mode
  //     不放开；给了 version 没给 mode 按 watch）；有效 mode+version
  //     后才按服务端 mode 放开；旧响应不覆盖即时切换
  {
    const h = makeHarness();
    const cur = makeCur(h, { modeVersion: 0 });
    assert.equal(h.run("remoteApplyServerMode(remote, 'watch', 5)"), true);
    assert.equal(cur.mode, 'watch');
    assert.equal(cur.modeVersion, 5);
    // stale reconnect response must not revert to control
    assert.equal(h.run("remoteApplyServerMode(remote, 'control', 5)"), false);
    assert.equal(h.run("remoteApplyServerMode(remote, 'control', 3)"), false);
    assert.equal(cur.mode, 'watch');
    // newer version wins
    assert.equal(h.run("remoteApplyServerMode(remote, 'control', 6)"), true);
    assert.equal(cur.mode, 'control');
    // version without mode -> watch, never default control
    assert.equal(h.run("remoteApplyServerMode(remote, undefined, 7)"), true);
    assert.equal(cur.mode, 'watch');
    // mode=control without version -> capability unconfirmed, stay watch
    assert.equal(h.run("remoteApplyServerMode(remote, 'control', undefined)"), true);
    assert.equal(cur.mode, 'watch', 'control without version must not release');
    assert.equal(cur.modeVersion, 7, 'no version must not advance modeVersion');
    // mode=watch without version -> safe direction, accepted
    cur.mode = 'control';
    assert.equal(h.run("remoteApplyServerMode(remote, 'watch', undefined)"), true);
    assert.equal(cur.mode, 'watch');
    // current control + control without version -> downgrade to watch
    cur.mode = 'control';
    assert.equal(h.run("remoteApplyServerMode(remote, 'control', undefined)"), true);
    assert.equal(cur.mode, 'watch', 'unconfirmed control must downgrade');
    // invalid mode without version -> watch, never keep control
    cur.mode = 'control';
    assert.equal(h.run("remoteApplyServerMode(remote, null, undefined)"), true);
    assert.equal(cur.mode, 'watch');
    // non-finite version counts as no version
    assert.equal(h.run("remoteApplyServerMode(remote, 'control', NaN)"), true);
    assert.equal(cur.mode, 'watch');
    // no fields at all + frontend control intent -> intent kept for UI,
    // but input fail-closed and held state released until confirmation
    cur.mode = 'control';
    cur.modeConfirmed = true;
    cur.heldKeys.add('a');
    cur.heldButtons.set('left', { nx: 0.5, ny: 0.5 });
    cur.queue.push({ type: 'key_down', key: 'b' });
    assert.equal(h.run("remoteApplyServerMode(remote, undefined, undefined)"), true);
    assert.equal(cur.mode, 'control', 'intent retained');
    assert.equal(cur.modeConfirmed, false);
    assert.equal(h.run('remoteInputBlocked()'), true, 'unconfirmed must block input');
    assert.equal(cur.heldKeys.size, 0, 'held keys released');
    assert.equal(cur.heldButtons.size, 0, 'held buttons released');
    const releaseEvents = h.apiCalls
      .filter(c => c.url === '/admin/api/remote/input')
      .flatMap(c => c.body.events);
    assert.ok(releaseEvents.some(e => e.type === 'key_up' && e.key === 'a'),
      'key release sent via safety queue');
    assert.ok(releaseEvents.some(e => e.type === 'up' && e.button === 'left'),
      'button release sent via safety queue');
    assert.equal(cur.queue.length, 0, 'pending normal input discarded');
    h.run("remoteQueue({type:'key_down', key:'c'})");
    assert.equal(cur.queue.length, 0, 'queue blocked while unconfirmed');
    // repeated all-missing while already unconfirmed -> no-op
    assert.equal(h.run("remoteApplyServerMode(remote, undefined, undefined)"), false);
    // only mode=control, still no version -> must not release
    assert.equal(h.run("remoteApplyServerMode(remote, 'control', undefined)"), true);
    assert.equal(h.run('remoteInputBlocked()'), true);
    // valid mode+version confirmation -> release per server mode
    assert.equal(h.run("remoteApplyServerMode(remote, 'control', 8)"), true);
    assert.equal(cur.mode, 'control');
    assert.equal(cur.modeConfirmed, true);
    assert.equal(h.run('remoteInputBlocked()'), false, 'confirmed control releases input');
    // confirmed watch stays read-only
    assert.equal(h.run("remoteApplyServerMode(remote, 'watch', 9)"), true);
    assert.equal(h.run('remoteInputBlocked()'), true);
    // old session object: late mode response must be dropped entirely
    assert.equal(h.run("remoteApplyServerMode({mode:'watch'}, 'control', 99)"), false);
    assert.equal(cur.mode, 'watch', 'stale session mode response ignored');
    console.log('ok server mode guard');
  }

  console.log('test_remote_reconnect: all checks passed');
}

main().catch(e => { console.error(e); process.exit(1); });
