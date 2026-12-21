'use strict';
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const test = require('node:test');
const vm = require('node:vm');

const js = fs.readFileSync(path.join(__dirname, '..', 'remote.js'), 'utf8');

function harness(){
  let now = 1000;
  const calls = [], polls = [], dc = [];
  const nodes = {
    remoteVideo:{srcObject:null, paused:false, ended:false},
    remoteHud:{style:{}, classList:{remove(){}}},
    remoteHudToggle:{checked:true},
    remoteInfo:{},
  };
  const ctx = vm.createContext({
    $:id=>nodes[id], localStorage:{getItem(){return null;}},
    document:{hidden:false,getElementById(){return null;},addEventListener(){}}, setTimeout(){}, console,
    performance:{now:()=>now}, Date:{now:()=>now},
    api:async (url, body)=>{ calls.push({url, ...body}); return {ok:true}; },
    toast(){}, navigator:{maxTouchPoints:0}, window:{addEventListener(){}},
  });
  vm.runInContext(js, ctx);
  function stream(id){const track={id,readyState:'live'}; return {getVideoTracks:()=>[track]};}
  const whep = stream('w'), p2p = stream('p');
  function peer(name){
    return {name,connectionState:'connected',stats:new Map(),
      getStats(){polls.push(name);return this.pending || Promise.resolve(this.stats);}};
  }
  const w=peer('whep'), p=peer('p2p');
  const state={
    session_id:'session', pc:w, whepPeer:w, whepStream:whep, p2pPc:p,p2pPeer:p,p2pStream:p2p,
    fps:60,bitrate_kbps:12000,autoQos:true,
  };
  function select(route){
    state.p2pActive=route === 'p2p';
    state.p2pDc=state.p2pActive ? {readyState:'open',send:s=>dc.push(JSON.parse(s))} : null;
    nodes.remoteVideo.srcObject=route === 'p2p' ? p2p : whep;
    ctx.remoteVideoMetrics(state);
  }
  const use=(cur)=>{ctx.suppliedState=cur; vm.runInContext('remote=suppliedState',ctx);};
  use(state);
  select('whep');
  function set(peer, step, lag, overrides={}){
    peer.stats = new Map([['rtp',{
      id:'rtp',ssrc:42,type:'inbound-rtp',kind:'video',
      trackIdentifier:peer===p?'p':'w',timestamp:now,
      bytesReceived:step*1000000,framesDecoded:step*60,
      jitterBufferDelay:lag*step*60/1000,jitterBufferEmittedCount:step*60,
      freezeCount:step,totalFreezesDuration:step*0.1,...overrides,
    }]]);
  }
  async function tick(peer, step, lag, render, overrides){
    now+=1000;
    set(peer,step,lag,overrides);
    if(render != null) state.videoMetrics.render={presented:render};
    await ctx.remoteCheckLag();
  }
  return {ctx,state,w,p,calls,polls,nodes,select,tick,dc,use,set};
}

test('selects actually displayed peer, discards first window on each switch, separates HUD targets',async()=>{
  const h=harness();
  await h.tick(h.w,1,20,10);
  assert.equal(h.state.videoMetrics.sample.mbps,undefined);
  assert.match(h.nodes.remoteHud.innerHTML,/实收<\/span><span>未知/);
  await h.tick(h.w,2,20,65);
  let m=h.state.videoMetrics;
  assert.equal(m.route,'whep');
  assert.equal(m.sample.lagMs,20);
  assert.equal(m.sample.renderFps,55);
  assert.equal(m.sample.decodeFps,60);
  assert.equal(m.sample.mbps,8);
  assert.equal(m.sample.freezes,1);
  assert.equal(m.sample.freezeMs,100);
  assert.match(h.nodes.remoteHud.innerHTML,/60 fps \/ 12\.00 Mbps/);
  assert.match(h.nodes.remoteHud.innerHTML,/实收<\/span><span>8\.00 Mbps/);
  h.select('p2p');
  assert.match(h.nodes.remoteHud.innerHTML,/实收<\/span><span>未知/);
  await h.tick(h.p,8,150,100);
  assert.equal(h.calls.length,1);
  await h.tick(h.p,9,150,155);
  assert.equal(h.calls.at(-1).action,'downgrade');
  assert.equal(h.calls.at(-1).lag_ms,150);
  assert.deepEqual(h.polls,['whep','whep','p2p','p2p']);
  // Data channel can close before the displayed stream changes.
  h.state.p2pActive=false;
  assert.equal(h.ctx.remoteVideoMetrics(h.state).route,'p2p');
  h.select('whep');
  await h.tick(h.w,10,20);
  assert.equal(h.state.videoMetrics.sample.lagMs,undefined);
});

test('late stats cannot cross a route round trip or a session change',async()=>{
  const h=harness();
  await h.tick(h.w,1,150);
  let release;
  h.w.pending=new Promise(r=>{release=r;});
  const old=h.ctx.remoteCheckLag();
  h.select('p2p');
  h.select('whep');
  delete h.w.pending;
  await h.tick(h.w,3,20);
  release(h.w.stats);
  await old;
  assert.equal(h.state.videoMetrics.sample.lagMs,undefined);
  assert.equal(h.calls.length,0);
  h.w.pending=new Promise(r=>{release=r;});
  const other=h.ctx.remoteCheckLag();
  h.use({...h.state,session_id:'next',videoMetrics:null});
  release(h.w.stats);
  await other;
  assert.equal(h.calls.length,0);
});

test('counter reset and track/SSRC changes reseed without feedback; no emitted frames is unknown',async()=>{
  const h=harness();
  await h.tick(h.w,2,50);
  await h.tick(h.w,1,50);
  assert.equal(h.state.videoMetrics.sample.decodeFps,undefined);
  assert.equal(h.calls.length,0);
  await h.tick(h.w,2,50,null,{jitterBufferEmittedCount:60,jitterBufferDelay:3});
  assert.equal(h.state.videoMetrics.sample.lagMs,null);
  assert.equal(h.calls.length,0);
  await h.tick(h.w,3,50,null,{ssrc:99});
  assert.equal(h.state.videoMetrics.sample.mbps,undefined);
  await h.tick(h.w,4,50,null,{trackIdentifier:'wrong'});
  assert.equal(h.state.videoMetrics.sample.decodeFps,undefined);
  await h.tick(h.w,5,50);
  assert.equal(h.state.videoMetrics.sample.lagMs,undefined);
  assert.equal(h.calls.length,0);
});

test('manual config sends auto_qos=false, suppresses pending or new feedback, keeps telemetry',async()=>{
  const h=harness();
  h.select('p2p');
  await h.tick(h.p,1,150,20);
  let release;
  h.p.pending=new Promise(r=>{release=r;});
  const old=h.tick(h.p,2,150,40);
  await h.ctx.remoteApplyConfig(6000,30,false,1920);
  assert.equal(h.dc.at(-1).auto_qos,false);
  release(h.p.stats);
  await old;
  delete h.p.pending;
  await h.tick(h.p,3,150,60);
  await h.ctx.remoteFeedback('stall',3000);
  assert.equal(h.calls.length,0);
  assert.equal(h.state.videoMetrics.sample.lagMs,150);
  assert.match(h.nodes.remoteHud.innerHTML,/锁档请求.*30 fps \/ 6\.00 Mbps/);
  await h.ctx.remoteApplyConfig(6000,30,true,1920);
  await h.tick(h.p,4,150,80);
  assert.equal(h.calls.at(-1).action,'downgrade');
});

test('receiver-scoped stats, absent counters, and stale WHEP mapping',async()=>{
  const h=harness();
  h.w.getReceivers=()=>[{track:h.state.whepStream.getVideoTracks()[0],
    getStats:()=>Promise.resolve(h.w.stats)}];
  await h.tick(h.w,1,30,null,{trackIdentifier:undefined,freezeCount:undefined});
  await h.tick(h.w,2,30,null,{trackIdentifier:undefined,freezeCount:undefined});
  assert.equal(h.polls.length,0);
  assert.equal(h.state.videoMetrics.sample.lagMs,30);
  assert.equal(h.state.videoMetrics.sample.freezes,null);
  h.state.pc={getStats(){throw Error('must not sample a new peer with the old video');}};
  await h.ctx.remoteCheckLag();
  assert.equal(h.state.videoMetrics,null);
  assert.match(h.nodes.remoteHud.innerHTML,/等待画面/);
  h.select('p2p');
  h.state.p2pPc={getStats(){throw Error('must not sample a new peer with the old video');}};
  await h.ctx.remoteCheckLag();
  assert.equal(h.state.videoMetrics,null);
});

test('presentation callback ignores old-track frames and stopped sessions',()=>{
  const h=harness();
  const work=[];
  const video=h.nodes.remoteVideo;
  video.requestVideoFrameCallback=cb=>work.push(cb);
  h.ctx.remoteWatchVideoFrames(h.state,video);
  h.select('p2p');
  work.shift()(1000,{presentedFrames:500});
  assert.equal(h.state.videoMetrics.render,undefined);
  work.shift()(1017,{presentedFrames:501});
  assert.equal(h.state.videoMetrics.render.presented,501);
  h.use(null);
  work.shift()(1034,{presentedFrames:502});
  assert.equal(work.length,0);
});

test('suppresses automatic feedback while hidden and handles ambiguous video reports',async()=>{
  const h=harness();
  h.ctx.document.hidden=true;
  await h.tick(h.w,1,150);
  await h.tick(h.w,2,150);
  assert.equal(h.state.videoMetrics.sample.lagMs,150);
  assert.equal(h.calls.length,0);
  h.ctx.document.hidden=false;
  h.set(h.w,3,150,{trackIdentifier:undefined});
  h.w.stats.set('other',{...h.w.stats.get('rtp'),id:'other',ssrc:43});
  await h.ctx.remoteCheckLag();
  assert.equal(h.state.videoMetrics.sample.lagMs,undefined);
  assert.equal(h.calls.length,0);
});
