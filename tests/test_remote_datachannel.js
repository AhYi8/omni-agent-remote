'use strict';
const assert=require('node:assert/strict'), vm=require('node:vm'),fs=require('node:fs');
const src=fs.readFileSync(require('node:path').join(__dirname,'../remote.js'),'utf8');
function cut(a,b){const i=src.indexOf(a),j=src.indexOf(b,i);assert(i>=0&&j>i);return src.slice(i,j);}
const c={ArrayBuffer,Uint8Array,DataView,Date,setTimeout,$:()=>null};vm.createContext(c);
vm.runInContext('let remote;\n'+cut('const REMOTE_BULK_CHUNK','function remoteListFiles')+
cut('function remoteSendP2pInput','async function remoteFlush')+
'\nglobalThis.t={remoteSendP2pInput,remoteBulkChannel,remoteBulkWritable,remoteSetupSplit,remotePackBulk,remoteBulkReceive,set(v){remote=v}};',c);
const t=c.t;
const channel=()=>({readyState:'open', bufferedAmount:0, sent:[],send(x){this.sent.push(x);},
close(){if(this.readyState!=='closed'){this.readyState='closed';this.onclose?.();}}});
(async()=>{
const ctrl=channel(), opts=[], pc={createDataChannel(label,o){opts.push({label,...o});return channel();}};
const cur={p2pPc:pc,p2pDc:ctrl};t.set(cur);
const es=[{type:'move'},{type:'down'},{type:'wheel'},{type:'key_up'},{type:'up'}];
t.remoteSendP2pInput(cur,es);assert.deepEqual(JSON.parse(ctrl.sent.shift()),es);
pc.sctp={maxMessageSize:4096};t.remoteSetupSplit(cur,pc,ctrl,()=>{});assert.equal(opts.length,0);
pc.sctp.maxMessageSize=16384;t.remoteSetupSplit(cur,pc,ctrl,()=>{});
assert.deepEqual(opts,[{label:'motion-v1',ordered:false,maxRetransmits:0},{label:'bulk-v1',ordered:true}]);
assert.equal(JSON.parse(ctrl.sent.shift()).type,'dc_ready');assert.equal(t.remoteBulkChannel(cur),ctrl);
cur.splitReady=true;t.remoteSendP2pInput(cur,es);
const order=JSON.parse(ctrl.sent.shift());assert.equal(order.motion_seq,4);
assert.deepEqual(order.events.map(e=>e.type),['down','key_up','up']);
assert.deepEqual(cur.splitMotion.sent.map(x=>JSON.parse(x).seq),[1,3]);
cur.splitBulk.bufferedAmount=128*1024;
let resumed=false;const wait=t.remoteBulkWritable(cur.splitBulk,()=>true).then(()=>{resumed=true;});
await new Promise(r=>setTimeout(r,20));assert(!resumed);
t.remoteSendP2pInput(cur,[{type:'key_down'}]);assert.equal(JSON.parse(ctrl.sent.shift()).events[0].type,'key_down');
cur.splitBulk.bufferedAmount=0;await wait;
const pkt=t.remotePackBulk(2,0x1234abcd,new Uint8Array([0,255,128]));
assert.deepEqual([...pkt],[2,0x12,0x34,0xab,0xcd,0,255,128]);
cur._downFile={binary:true,id:0x1234abcd,size:3,received:0,chunks:[]};
t.remoteBulkReceive(cur,pkt.buffer);assert.deepEqual([...cur._downFile.chunks[0]],[0,255,128]);
t.remoteBulkReceive(cur,pkt.buffer);assert(cur._downFile.invalid);
cur.splitBulk.close();assert.equal(t.remoteBulkChannel(cur),ctrl);
console.log('DataChannel negotiation, fallback, routing, binary framing and queue pressure passed');
})().catch(e=>{console.error(e);process.exitCode=1;});
