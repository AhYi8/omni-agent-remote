// Remote desktop frontend (split from admin.html).
// Multi-pane core: the whole remote-control implementation lives inside
// createRemotePane(options) so each grid cell (2/4/9/16 split screen) owns an
// independent Pane instance: state, DOM scope, events, session, mode
// (mode_version + fail-closed), HUD/control center, diagnostics and
// disconnect recovery are all per-pane. A default pane is created at load and
// its API is re-exported as the legacy globals, so single-pane behaviour and
// admin.html inline handlers are unchanged.
// Pane options: {id, root, host, focused, storagePrefix, onEvent, toast, api,
//                duplicateHostChecker, pane_id, onDeviceConflict}
//   root: this pane's DOM container; every id lookup is scoped inside it, so
//         the layout layer clones the existing remote DOM per cell and ids
//         may repeat across cells. Create the pane after its DOM exists.
//   duplicateHostChecker(host) -> other pane|null: same-host guard for a
//         standalone pane that is not managed by createRemotePaneManager.
//         Without a manager and without this option a standalone pane has
//         NO same-host checker (it cannot see other panes), so duplicate
//         hosts are not rejected. The manager installs its own checker via
//         setDuplicateHostChecker(), which takes precedence while managed.
//         The checker receives the host exactly as entered (display/intent
//         keep the original value); compare with pane.normalizeHost()
//         (trim + lower-case) so ' HostA ' and 'hosta' count as one host.
//   pane_id: stable gateway pane identity sent on every remote/start
//         (gateway contract: <=64 chars, [A-Za-z0-9_-] only; same pane_id
//         reopening replaces its own old session, another pane's device
//         yields 409 device_conflict). Defaults to a stable mapping of
//         options.id (see remoteStablePaneId); the default pane is
//         'pane-0' (the layout layer's first cell). Reconnect/reopen
//         of the same cell must reuse it, or an orphaned session from
//         a crashed tab blocks the new start.
//         INTEGRATION PREREQUISITE: the layout layer must give the
//         same cell the same id across reconnect, page refresh and
//         reopen (persist the layout; never mint a random id per
//         mount). pane_id is derived from that id, so an unstable
//         layout id makes the gateway see a different pane: the
//         cell's own orphaned session then blocks it with
//         device_conflict instead of being replaced.
//   onDeviceConflict(existingPaneId, detail) -> bool: standalone hook for
//         a 409 device_conflict; return true if the original pane was
//         located/focused. The manager installs its own focuser (by
//         pane_id) which takes precedence while managed. A session
//         whose owning pane is not live in this page (closed tab, old
//         layout's pane_id, or a pane that exists but is not connected
//         to that device) is an orphan: the start is retried once with
//         replace=true (admin-authenticated endpoint, same admin) and
//         a plain-language toast says the old connection was taken
//         over. A live in-page owner is focused, never replaced.
//   onEvent(type, detail): 'status' | 'connected' | 'disconnected' |
//         'reconnecting' | 'recovered' | 'mode-changed' | 'focus-changed',
//         detail always carries the pane id.
// Keyboard input goes only to the focused pane; audio plays only from the
// focused pane. Expects shared console globals from admin.html: $
// (getElementById), toast, api (overridable per pane via options).
// Host identity key for same-host comparisons only: trim + lower-case.
// Display and stored host intent always keep the original entered value.
function remoteHostKey(host){
  return String(host == null ? '' : host).trim().toLowerCase();
}
// Stable gateway pane_id for a layout cell id: gateway accepts only
// [A-Za-z0-9_-]{1,64}. A clean id passes through unchanged; anything else
// (illegal chars, empty, overlong) is sanitized and given a short
// deterministic hash suffix of the ORIGINAL id, so the same cell always
// maps to the same pane_id (reopen/reconnect replaces its own session)
// while ids that sanitize alike ('a/b' vs 'a:b') stay distinct.
function remoteStablePaneId(rawId){
  const raw = String(rawId == null ? '' : rawId);
  if(/^[A-Za-z0-9_-]{1,64}$/.test(raw)) return raw;
  let hash = 0x811c9dc5; // FNV-1a 32-bit
  for(let i = 0; i < raw.length; i++){
    hash ^= raw.charCodeAt(i);
    hash = Math.imul(hash, 0x01000193) >>> 0;
  }
  const suffix = '-' + hash.toString(16).padStart(8, '0');
  let base = raw.replace(/[^A-Za-z0-9_-]+/g, '-')
    .replace(/^[-_]+|[-_]+$/g, '');
  if(!base) base = 'pane';
  return base.slice(0, 64 - suffix.length) + suffix;
}
// Every live pane in this page (single-screen default + multi-pane
// cells), so a 409 device_conflict can tell a real in-page owner from
// an orphaned gateway session left by a closed tab / old layout.
const remoteLivePanes = new Set();
function createRemotePane(options){
options = options || {};
const paneId = options.id || 'pane';
const paneGatewayId = remoteStablePaneId(
  options.pane_id || options.paneId || paneId);
let paneRoot = options.root || null;
let paneHost = options.host || '';
let paneFocused = options.focused !== false;
let paneDestroyed = false;
let paneSyncMobileUi = null;
const paneStoragePrefix = options.storagePrefix || '';
const paneListeners = [];
const paneObservers = [];
let paneFocusRequester = null; // set by manager: () => manager.focus(paneId)
let paneDuplicateHostChecker = null; // set by manager: (host) => other pane|null
// Standalone injection (options.duplicateHostChecker): used only while no
// manager checker is installed; see the options note at the top.
let paneInjectedDuplicateHostChecker =
  (typeof options.duplicateHostChecker === 'function')
    ? options.duplicateHostChecker : null;
let paneConflictFocuser = null; // set by manager: (existingPaneId) => bool
let paneInjectedConflictHandler =
  (typeof options.onDeviceConflict === 'function')
    ? options.onDeviceConflict : null;
// Locate/focus the pane that already owns the device (409
// device_conflict). Returns true only if it was actually focused.
function paneFocusConflictPane(existingPaneId, detail){
  const fn = (typeof paneConflictFocuser === 'function')
    ? paneConflictFocuser : paneInjectedConflictHandler;
  if(typeof fn === 'function'){
    try{ if(fn(existingPaneId, detail || {})) return true; }catch(_){}
  }
  // Cross-view owner (single-screen <-> multi-pane): the layout layer
  // switches tab and focuses the owning cell.
  const hook = (typeof globalThis !== 'undefined')
    ? globalThis.oarFocusExistingPane : null;
  if(typeof hook === 'function'){
    try{ return !!hook(existingPaneId, detail || {}); }catch(_){}
  }
  return false;
}
// The in-page pane that actually holds the conflicting session, or
// null when the gateway session is an orphan. A pane that merely
// exists (e.g. the single-screen pane-0, never connected, while an
// old layout left a pane-0 session on the gateway) does NOT count:
// it must be connected, and match by session id, or by pane_id +
// host. Destroyed panes never count.
function paneLiveConflictOwner(conflict, host){
  if(!conflict) return null;
  const wantPane = conflict.existing_pane_id || '';
  const wantSession = conflict.existing_session_id || '';
  for(const other of remoteLivePanes){
    if(typeof paneApi !== 'undefined' && other === paneApi) continue;
    try{
      if(typeof other.isDestroyed === 'function' && other.isDestroyed())
        continue;
      const st = (typeof other.getState === 'function')
        ? other.getState() : null;
      if(!st || !st.connected) continue;
      if(wantSession && st.sessionId === wantSession) return other;
      const otherPaneId = (typeof other.getPaneId === 'function')
        ? other.getPaneId() : other.pane_id;
      if(wantPane && (otherPaneId === wantPane || other.id === wantPane) &&
         remoteHostKey(st.host) === remoteHostKey(host)) return other;
      if(!wantPane && !wantSession &&
         remoteHostKey(st.host) === remoteHostKey(host)) return other;
    }catch(_){}
  }
  return null;
}
// Parse a gateway 409 from whatever shape the api layer threw: an error
// object carrying code/existing_* fields (admin api() attaches the
// parsed body as err.data plus err.code/existing_*/session_limit; an
// injected api may do the same), or a JSON body in the message.
// Returns
// {code, existing_session_id, existing_pane_id, session_limit} or null.
function paneStartConflictInfo(e){
  const msg = String((e && e.message) || e || '');
  const objs = [];
  for(const cand of [e, e && e.body, e && e.response, e && e.data]){
    if(cand && typeof cand === 'object') objs.push(cand);
  }
  const jsonAt = msg.indexOf('{');
  if(jsonAt >= 0){
    try{ objs.push(JSON.parse(msg.slice(jsonAt))); }catch(_){}
  }
  let code = '';
  for(const o of objs){
    if(o.code === 'device_conflict' || o.code === 'session_limit'){
      code = o.code; break;
    }
  }
  if(!code && msg.includes('device_conflict')) code = 'device_conflict';
  if(!code && msg.includes('session_limit')) code = 'session_limit';
  if(!code) return null;
  const pick = key => {
    for(const o of objs){
      if(o[key] !== undefined && o[key] !== null && o[key] !== '')
        return o[key];
    }
    const m = msg.match(new RegExp(
      '"' + key + '"\\s*:\\s*"?([A-Za-z0-9_-]+)"?'));
    return m ? m[1] : '';
  };
  return {code: code,
    existing_session_id: pick('existing_session_id'),
    existing_pane_id: pick('existing_pane_id'),
    session_limit: pick('session_limit')};
}
const paneDestroyHooks = [];
function paneDuplicateHost(host){
  if(!remoteHostKey(host)) return null;
  const checker = (typeof paneDuplicateHostChecker === 'function')
    ? paneDuplicateHostChecker : paneInjectedDuplicateHostChecker;
  if(typeof checker !== 'function') return null;
  try{ return checker(host) || null; }catch(_){ return null; }
}
function paneIsOwnHost(host){
  const key = remoteHostKey(host);
  return !!key && !!remote && remoteHostKey(remote.host) === key;
}
function paneDuplicateHostError(host){
  return new Error('duplicate host pane: ' + host +
    ' (pass allowDuplicateHost to allow)');
}
// Clear on* property handlers (onclick & friends) on every element in
// this pane's root, including dynamically created children. Listener
// removal alone does not drop property handlers, and a destroyed pane's
// DOM may be reused by the layout layer for a fresh pane.
function paneClearOnHandlers(){
  if(!paneRoot) return;
  const known = ['onclick','ondblclick','onmousedown','onmouseup',
    'onmousemove','onmouseover','onmouseout','onmouseenter','onmouseleave',
    'onwheel','oncontextmenu','onkeydown','onkeyup','onkeypress',
    'ontouchstart','ontouchmove','ontouchend','ontouchcancel',
    'oninput','onchange','onfocus','onblur','onsubmit','onload',
    'onerror','onresize','onscroll','onpointerdown','onpointerup',
    'onpointermove','onpointercancel','ondragstart','ondragover',
    'ondrop','onpaste','oncopy','oncut'];
  const seen = new Set();
  const stack = [paneRoot];
  while(stack.length){
    const el = stack.pop();
    if(!el || seen.has(el)) continue;
    seen.add(el);
    for(const name of known){
      try{ if(typeof el[name] === 'function') el[name] = null; }catch(_){}
    }
    try{
      for(const name of Object.keys(el)){
        if(/^on[a-z]+$/.test(name) && typeof el[name] === 'function')
          el[name] = null;
      }
    }catch(_){}
    try{
      if(typeof el.querySelectorAll === 'function')
        for(const child of el.querySelectorAll('*')) stack.push(child);
    }catch(_){}
    try{
      if(el.children) for(const child of el.children) stack.push(child);
    }catch(_){}
  }
}
function paneRequestFocus(){
  if(paneDestroyed || paneFocused) return;
  if(typeof paneFocusRequester === 'function') paneFocusRequester();
  else paneSetFocused(true);
}
// Click-to-focus: first pointer-down on an unfocused pane only takes
// focus; that click is consumed locally and never sent to the remote.
// Returns true when the event was consumed by the focus switch.
function paneClaimFocusFromPointer(){
  if(paneDestroyed) return true;
  if(paneFocused) return false;
  paneRequestFocus();
  return true;
}
function paneEmit(type, detail){
  if(typeof options.onEvent === 'function'){
    try{ options.onEvent(type, Object.assign({paneId: paneId}, detail || {})); }catch(_){}
  }
}
function paneAddListener(target, type, fn, opts){
  if(target && typeof target.addEventListener === 'function'){
    target.addEventListener(type, fn, opts);
    paneListeners.push([target, type, fn, opts]);
  }
}
function paneRemoveListeners(){
  for(const entry of paneListeners){
    try{ entry[0].removeEventListener(entry[1], entry[2], entry[3]); }catch(_){}
  }
  paneListeners.length = 0;
}
// Scoped $: with a root, never fall back to another pane's elements.
// The default pane (pane-0, no explicit root) is the single-screen
// 「远程桌面」view: it scopes to that section so the multi-pane grid's
// cloned duplicate ids never leak in. Multi-pane cells always pass an
// explicit root. Falls back to the page only when the section is
// absent (tests / legacy layout).
function paneScopeRoot(){
  if(paneRoot) return paneRoot;
  if(paneId === 'pane-0' && typeof document !== 'undefined' &&
     typeof document.getElementById === 'function'){
    return document.getElementById('tab-remote');
  }
  return null;
}
const $ = function(id){
  const root = paneScopeRoot();
  if(root){
    if(typeof root.querySelector === 'function'){
      const hit = root.querySelector('#' + id) ||
        root.querySelector('[data-remote-id="' + id + '"]');
      if(hit) return hit;
      if(paneRoot) return null; // explicit root: no cross-pane fallback
    }else if(paneRoot) return null;
  }
  if(typeof globalThis.$ === 'function') return globalThis.$(id);
  return document.getElementById(id);
};
function paneQueryAll(sel){
  const root = paneScopeRoot();
  if(root && typeof root.querySelectorAll === 'function'){
    return root.querySelectorAll(sel);
  }
  return document.querySelectorAll(sel);
}
function paneById(id){
  if(paneScopeRoot()) return $(id);
  return document.getElementById(id);
}
const toast = options.toast || function(){ return globalThis.toast.apply(null, arguments); };
const api = options.api || function(){ return globalThis.api.apply(null, arguments); };
const localStorage = {
  getItem: k => globalThis.localStorage.getItem(paneStoragePrefix + k),
  setItem: (k, v) => globalThis.localStorage.setItem(paneStoragePrefix + k, v),
  removeItem: k => globalThis.localStorage.removeItem(paneStoragePrefix + k),
};
// ---- remote desktop: WHEP playback + mouse/keyboard control ----
let remote = null; // {session_id, pc, queue, timer, ...}
let remoteMode = 'control'; // 'control' | 'watch'
let remoteStartSeq = 0;
let remoteModeSeq = 0; // guards out-of-order /remote/mode responses
let remoteStarting = false;
let remoteResetTouchState = null;
const REMOTE_WATCH_SAFE_ACTIONS = new Set(['force_idr', 'check_tcc']);
function remoteIsWatchMode(){
  // 意图/界面状态：用户想用 watch 还是 control。
  if(remote && (remote.mode === 'watch' || remote.mode === 'control')){
    return remote.mode === 'watch';
  }
  return remoteMode === 'watch';
}
function remoteGetMode(){
  return remoteIsWatchMode() ? 'watch' : 'control';
}
function remoteModeUnconfirmed(){
  // fail-closed：会话存在但还没收到带有限 mode_version 的服务端
  // mode/capability 确认（字段全缺失/只有 mode/mode 无效都算未确认）。
  return !!(remote && remote.modeConfirmed === false);
}
function remoteInputBlocked(){
  // 实际输入门控以服务端确认为准：意图 control 但未确认时同样只读。
  return remoteIsWatchMode() || remoteModeUnconfirmed();
}
function remoteConnectedStatusText(cur){
  if(!cur) return '未连接';
  if(remoteModeUnconfirmed() && !remoteIsWatchMode()){
    return '已连接 · 正在等待服务端确认操控权限，确认前暂按只读处理（不会发送操控输入）';
  }
  if(remoteInputBlocked()){
    if(cur.p2pActive){
      return '已连接（观看模式）· P2P 直连（仅观看画面与声音，已禁止向被控端发送操控输入）';
    }
    return '已连接（观看模式）· 通道 ' + cur.chanTxt + '（仅观看画面，已禁止向被控端发送操控输入）';
  }
  if(cur.p2pActive){
    return '已连接 · P2P 直连（视频+键鼠低延迟直通）';
  }
  return '已连接 · 通道 ' + cur.chanTxt + '：点画面即可操控（鼠标/拖拽/滚轮/键盘/组合键）';
}
let remotePrefs = {
  quality: localStorage.getItem('war_cc_quality') || 'balanced',
  fps: parseInt(localStorage.getItem('war_cc_fps') || '30', 10) || 30,
  maxWidth: parseInt(localStorage.getItem('war_cc_maxw') || '1920', 10),
  autoQos: localStorage.getItem('war_cc_auto_qos') !== '0',
  mouseMode: localStorage.getItem('war_cc_mouse') || 'remote',
  fitMode: localStorage.getItem('war_cc_fit') || 'contain',
};
let remoteKeysLocked = false;
let remoteKeysLockMode = 'off'; // 'off' | 'full' | 'escape' | 'unsupported' | 'denied'
let remoteLockEpoch = 0;
// Physical KeyboardEvent.code list covering all Win/Meta, Ctrl, Alt, Shift combinations,
// letters, digits, navigation, punctuation, and function keys (no single-key special cases).
const REMOTE_LOCK_KEYS = Object.freeze([
  'MetaLeft', 'MetaRight',
  'ControlLeft', 'ControlRight',
  'AltLeft', 'AltRight',
  'ShiftLeft', 'ShiftRight',
  'Escape', 'Tab', 'Enter', 'Space', 'Backspace', 'Delete', 'Insert',
  'Home', 'End', 'PageUp', 'PageDown', 'CapsLock',
  'ArrowUp', 'ArrowDown', 'ArrowLeft', 'ArrowRight',
  'Minus', 'Equal', 'BracketLeft', 'BracketRight', 'Backslash',
  'Semicolon', 'Quote', 'Backquote', 'Comma', 'Period', 'Slash',
  ...Array.from({length: 26}, (_, i) => 'Key' + String.fromCharCode(65 + i)),
  ...Array.from({length: 10}, (_, i) => 'Digit' + i),
  ...Array.from({length: 12}, (_, i) => 'F' + (i + 1)),
]);
const QUALITY_PRESETS = {
  smooth:   {bitrate_kbps: 1000,  fps: 20, max_width: 1280},
  balanced: {bitrate_kbps: 4000,  fps: 30, max_width: 1920},
  hd:       {bitrate_kbps: 10000, fps: 60, max_width: 1920},
  orig:     {bitrate_kbps: 24000, fps: 60, max_width: 0},
};
function remoteStatus(msg){ const el=$('remoteInfo'); if(el) el.textContent = msg; paneEmit('status', {message: msg}); }
function remoteFocusVideo(){
  setTimeout(()=>{ const v=$('remoteVideo'); if(v) v.focus(); }, 60);
}
function remoteUpdateLockBadge(){
  const b = $('ccLockBadge');
  const note = $('ccLockNote');
  if(remoteInputBlocked()){
    if(b){
      b.textContent = '观看模式'; b.classList.add('off');
    }
    if(note){
      note.textContent = '观看模式下不会锁键或转发按键，按 Esc 可直接退出全屏。';
    }
    return;
  }
  const unsupported = !navigator.keyboard || typeof navigator.keyboard.lock !== 'function';
  if(b){
    if(remoteKeysLockMode === 'full'){
      b.textContent = '已锁键'; b.classList.remove('off');
    }else if(remoteKeysLockMode === 'escape'){
      b.textContent = '仅锁Esc'; b.classList.add('off');
    }else if(remoteKeysLockMode === 'unsupported' || (unsupported && remoteKeysLockMode === 'off')){
      b.textContent = '不支持'; b.classList.add('off');
    }else if(remoteKeysLockMode === 'denied'){
      b.textContent = '未生效'; b.classList.add('off');
    }else{
      b.textContent = '未锁键'; b.classList.add('off');
    }
  }
  if(note){
    if(remoteKeysLockMode === 'full'){
      note.textContent = '全屏锁键已开启，按下的 Win 等组合键会按你的映射发往远端（长按 Esc 2秒退出全屏；Win+L / Ctrl+Alt+Del 为系统保留无法拦截）。';
    }else if(remoteKeysLockMode === 'escape'){
      note.textContent = '当前仅锁住 Esc，部分 Win 组合键可能仍被本机拦截（长按 Esc 2秒退出全屏）。';
    }else if(remoteKeysLockMode === 'unsupported' || (unsupported && remoteKeysLockMode === 'off')){
      note.textContent = '当前浏览器不支持全屏锁键，Win 组合键会被本机拦截；建议使用 Chrome 或 Edge。';
    }else if(remoteKeysLockMode === 'denied'){
      note.textContent = '全屏锁键未生效，请重试全屏或检查浏览器权限；未锁键时 Win 组合键会被本机拦截。';
    }else{
      note.textContent = '全屏后可用 Win 组合键（非全屏时会被本机拦截，长按 Esc 2秒退出全屏）。';
    }
  }
}
async function remoteLockKeys(){
  if(remoteInputBlocked()){
    remoteUnlockKeys();
    return;
  }
  const epoch = ++remoteLockEpoch;
  const w = $('remoteWrap');
  const startedInFs = !!(w && remoteIsFullscreen());
  const isValid = () => {
    if(epoch !== remoteLockEpoch || remoteInputBlocked()) return false;
    if(startedInFs && (!w || !remoteIsFullscreen())) return false;
    return true;
  };
  const abortLock = (acquired) => {
    const stillFs = !w || remoteIsFullscreen();
    if(acquired && (remoteInputBlocked() || !stillFs || !remoteKeysLocked)){
      try{ if(navigator.keyboard && navigator.keyboard.unlock) navigator.keyboard.unlock(); }catch(_){}
    }
    if(remoteInputBlocked() || epoch === remoteLockEpoch){
      remoteKeysLocked = false;
      remoteKeysLockMode = (!navigator.keyboard || typeof navigator.keyboard.lock !== 'function')
        ? 'unsupported' : 'off';
      remoteUpdateLockBadge();
    }
  };
  if(!navigator.keyboard || typeof navigator.keyboard.lock !== 'function'){
    remoteKeysLocked = false;
    remoteKeysLockMode = 'unsupported';
    remoteUpdateLockBadge();
    return;
  }
  try{
    await navigator.keyboard.lock(REMOTE_LOCK_KEYS.slice());
    if(!isValid()){ abortLock(true); return; }
    remoteKeysLocked = true;
    remoteKeysLockMode = 'full';
  }catch(_){
    if(!isValid()){ abortLock(false); return; }
    try{
      await navigator.keyboard.lock();
      if(!isValid()){ abortLock(true); return; }
      remoteKeysLocked = true;
      remoteKeysLockMode = 'full';
    }catch(__){
      if(!isValid()){ abortLock(false); return; }
      try{
        await navigator.keyboard.lock(['Escape']);
        if(!isValid()){ abortLock(true); return; }
        remoteKeysLocked = false;
        remoteKeysLockMode = 'escape';
      }catch(___){
        if(!isValid()){ abortLock(false); return; }
        remoteKeysLocked = false;
        remoteKeysLockMode = 'denied';
      }
    }
  }
  if(!isValid()){ abortLock(remoteKeysLocked); return; }
  remoteUpdateLockBadge();
}
function remoteUnlockKeys(){
  remoteLockEpoch++;
  try{ if(navigator.keyboard && navigator.keyboard.unlock) navigator.keyboard.unlock(); }catch(_){}
  remoteKeysLocked = false;
  remoteKeysLockMode = (!navigator.keyboard || typeof navigator.keyboard.lock !== 'function')
    ? 'unsupported' : 'off';
  remoteUpdateLockBadge();
}
let remotePseudoFs = false;
function remoteIsFullscreen(){
  const w = $('remoteWrap');
  const fsEl = document.fullscreenElement || document.webkitFullscreenElement;
  return (!!w && fsEl === w) || remotePseudoFs;
}
function remoteIsTouchDevice(){
  return (navigator.maxTouchPoints > 0) ||
    ('ontouchstart' in window) ||
    (typeof window.matchMedia === 'function' && window.matchMedia('(pointer: coarse)').matches);
}
function remoteIsMobileUi(){
  const w = Number(window.innerWidth) || 0;
  const hasMatch = typeof window.matchMedia === 'function';
  const coarse = hasMatch && window.matchMedia('(pointer: coarse)').matches;
  const noHover = hasMatch && window.matchMedia('(hover: none)').matches;
  const touch = remoteIsTouchDevice();
  // Primary touch/no-hover devices (phones & tablets), or narrow touch viewports.
  // Desktops and touch-screen laptops (fine pointer + wide screen) stay in desktop mode.
  if(coarse) return true;
  if(touch && noHover) return true;
  if(touch && w > 0 && w <= 900) return true;
  return false;
}
async function remoteLockLandscape(){
  if(!remoteIsTouchDevice()) return;
  const ori = window.screen && window.screen.orientation;
  if(!ori || typeof ori.lock !== 'function'){
    toast('当前浏览器不支持自动横屏，请手动旋转手机横屏观看');
    return;
  }
  try{
    await ori.lock('landscape');
  }catch(_){
    toast('未能自动切换横屏，请手动旋转手机（若已开启竖屏锁定请先关闭）');
  }
}
function remoteUnlockLandscape(){
  const ori = window.screen && window.screen.orientation;
  if(ori && typeof ori.unlock === 'function'){
    try{ ori.unlock(); }catch(_){}
  }
}
function remoteOnFullscreenChange(){
  const w = $('remoteWrap');
  const fsEl = document.fullscreenElement || document.webkitFullscreenElement;
  if(w && fsEl === w){
    if(remoteInputBlocked()) remoteUnlockKeys();
    else remoteLockKeys();
    remoteFocusVideo();
    remoteLockLandscape();
  }else{
    remoteUnlockKeys();
    remoteUnlockLandscape();
  }
}
paneAddListener(document, 'fullscreenchange', remoteOnFullscreenChange);
paneAddListener(document, 'webkitfullscreenchange', remoteOnFullscreenChange);
function remoteFullscreen(){
  const w = $('remoteWrap');
  if(!w) return;
  const fsEl = document.fullscreenElement || document.webkitFullscreenElement;
  if(remotePseudoFs){
    remotePseudoFs = false;
    w.classList.remove('is-pseudo-fs');
    remoteUnlockKeys();
    remoteUnlockLandscape();
    return;
  }
  if(fsEl){
    if(document.exitFullscreen) document.exitFullscreen().catch(()=>{});
    else if(document.webkitExitFullscreen) document.webkitExitFullscreen();
    return;
  }
  if(w.requestFullscreen){
    w.requestFullscreen().catch(err=>{
      // Some mobile WebViews block Fullscreen API; fall back cleanly.
      remotePseudoFs = true;
      w.classList.add('is-pseudo-fs');
      remoteLockLandscape();
      toast('已进入全屏模式；如未自动横屏，请手动旋转手机');
    });
  }else if(w.webkitRequestFullscreen){
    try{
      w.webkitRequestFullscreen();
    }catch(_){
      remotePseudoFs = true;
      w.classList.add('is-pseudo-fs');
      toast('当前浏览器不支持自动横屏，请手动旋转手机横屏观看');
    }
  }else{
    // iOS Safari does not support requestFullscreen on arbitrary divs or orientation.lock.
    remotePseudoFs = true;
    w.classList.add('is-pseudo-fs');
    toast('当前浏览器不支持自动横屏，请手动旋转手机横屏观看');
  }
  setTimeout(()=>{ const v=$('remoteVideo'); if(v) v.focus(); }, 300);
}
const MAC_MOD_DEFAULT = {meta: 'command', alt: 'option', control: 'control'};
const MAC_MOD_LABELS = {command: '⌘ Command', option: '⌥ Option', control: '⌃ Control'};
function remoteLoadMacModMap(){
  try{
    const raw = JSON.parse(localStorage.getItem('war_cc_mac_modmap') || 'null');
    if(raw && typeof raw === 'object'){
      const ok = v => v === 'command' || v === 'option' || v === 'control';
      return {
        meta: ok(raw.meta) ? raw.meta : MAC_MOD_DEFAULT.meta,
        alt: ok(raw.alt) ? raw.alt : MAC_MOD_DEFAULT.alt,
        control: ok(raw.control) ? raw.control : MAC_MOD_DEFAULT.control,
      };
    }
  }catch(_){}
  return {...MAC_MOD_DEFAULT};
}
let remoteMacModMap = remoteLoadMacModMap();
function remoteSyncMacModUi(){
  const m = remoteMacModMap;
  if($('ccModMeta')) $('ccModMeta').value = m.meta;
  if($('ccModAlt')) $('ccModAlt').value = m.alt;
  if($('ccModCtrl')) $('ccModCtrl').value = m.control;
  if($('ccMacKeyNote')){
    $('ccMacKeyNote').textContent =
      '键位映射：Win→' + MAC_MOD_LABELS[m.meta] +
      ' · Alt→' + MAC_MOD_LABELS[m.alt] +
      ' · Ctrl→' + MAC_MOD_LABELS[m.control];
  }
}
function remoteSendMacModMap(silent=false){
  if(!remoteIsMacHost()) return;
  if(remoteInputBlocked()){
    if(!silent) toast('已保存修饰键映射（切回操控模式后自动下发）');
    return;
  }
  if(remote && remote.p2pDc && remote.p2pDc.readyState === 'open'){
    try{
      remote.p2pDc.send(JSON.stringify({
        type: 'modifier_map',
        meta: remoteMacModMap.meta,
        alt: remoteMacModMap.alt,
        control: remoteMacModMap.control,
      }));
      if(!silent) toast('已实时下发 Mac 修饰键映射');
    }catch(_){}
  } else if(!silent){
    toast('已保存修饰键映射（建立 P2P 直连后自动下发）');
  }
}
function remoteUpdateMacModMap(){
  remoteMacModMap = {
    meta: ($('ccModMeta') && $('ccModMeta').value) || MAC_MOD_DEFAULT.meta,
    alt: ($('ccModAlt') && $('ccModAlt').value) || MAC_MOD_DEFAULT.alt,
    control: ($('ccModCtrl') && $('ccModCtrl').value) || MAC_MOD_DEFAULT.control,
  };
  try{ localStorage.setItem('war_cc_mac_modmap', JSON.stringify(remoteMacModMap)); }catch(_){}
  remoteSyncMacModUi();
  remoteSendMacModMap(false);
}
function remoteResetMacModMap(){
  remoteMacModMap = {...MAC_MOD_DEFAULT};
  try{ localStorage.setItem('war_cc_mac_modmap', JSON.stringify(remoteMacModMap)); }catch(_){}
  remoteSyncMacModUi();
  remoteSendMacModMap(false);
}
function remoteComputePixelExactCss(vw, vh, dpr){
  const scale = (Number.isFinite(dpr) && dpr > 0) ? dpr : 1;
  if(!(vw > 0 && vh > 0)) return null;
  return {width: vw / scale, height: vh / scale};
}
function remoteComputeDisplayScale(videoEl, dpr){
  if(!videoEl || !(videoEl.videoWidth > 0) || !(videoEl.videoHeight > 0)) return null;
  if(typeof videoEl.getBoundingClientRect !== 'function') return null;
  const r = videoEl.getBoundingClientRect();
  if(!(r && r.width > 0 && r.height > 0)) return null;
  const scale = (Number.isFinite(dpr) && dpr > 0) ? dpr : 1;
  const fit = remotePrefs.fitMode || 'contain';
  let dispCssW = r.width;
  if(fit === 'contain'){
    dispCssW = videoEl.videoWidth * Math.min(r.width / videoEl.videoWidth, r.height / videoEl.videoHeight);
  }else if(fit === 'cover'){
    dispCssW = videoEl.videoWidth * Math.max(r.width / videoEl.videoWidth, r.height / videoEl.videoHeight);
  }
  return (dispCssW * scale) / videoEl.videoWidth;
}
function remoteApplyFitMode(){
  const v = $('remoteVideo');
  const w = $('remoteWrap');
  if(!v) return;
  const fit = remotePrefs.fitMode || 'contain';
  if(fit === 'none'){
    if(w && w.classList) w.classList.add('is-pixel-exact');
    const dpr = (typeof window !== 'undefined' && Number(window.devicePixelRatio)) || 1;
    const exact = remoteComputePixelExactCss(v.videoWidth, v.videoHeight, dpr);
    if(exact){
      v.style.width = exact.width.toFixed(2) + 'px';
      v.style.height = exact.height.toFixed(2) + 'px';
      v.style.objectFit = 'fill';
    }else{
      v.style.width = '';
      v.style.height = '';
      v.style.objectFit = 'none';
    }
  }else{
    if(w && w.classList) w.classList.remove('is-pixel-exact');
    v.style.width = '';
    v.style.height = '';
    v.style.objectFit = fit;
  }
}
function remoteSyncModeUi(){
  const watch = remoteIsWatchMode(); // 按钮/徽标展示意图
  const blocked = remoteInputBlocked(); // 操控区显隐按实际门控
  const wrap = $('remoteWrap');
  if(wrap && wrap.classList) wrap.classList.toggle('is-watch-mode', blocked);
  const vkeys = $('remoteVkeys');
  if(vkeys && vkeys.classList) vkeys.classList.toggle('is-watch-mode', blocked);
  const vkeysToggle = $('remoteVkeysToggle');
  if(vkeysToggle && vkeysToggle.classList) vkeysToggle.classList.toggle('hidden', blocked);
  const setModeBtn = (el, active) => {
    if(!el) return;
    if(el.classList) el.classList.toggle('active', active);
    if(typeof el.setAttribute === 'function') el.setAttribute('aria-pressed', active ? 'true' : 'false');
  };
  setModeBtn($('remoteStartBtn'), !watch);
  setModeBtn($('remoteWatchBtn'), watch);
  const ccModeBtns = paneQueryAll('#remoteCc [data-mode]');
  if(ccModeBtns && ccModeBtns.length){
    ccModeBtns.forEach(el => setModeBtn(el, el.dataset.mode === 'watch' ? watch : !watch));
  }else{
    setModeBtn($('ccModeControlBtn'), !watch);
    setModeBtn($('ccModeWatchBtn'), watch);
  }
  const mb = $('ccModeBadge');
  if(mb){
    mb.textContent = watch ? '观看模式'
      : (remoteModeUnconfirmed() ? '操控模式（待确认）' : '操控模式');
    mb.className = 'cc-badge' + (watch ? ' info' : '');
  }
  const mn = $('ccModeNote');
  if(mn){
    if(watch){
      mn.textContent = remote
        ? '当前仅观看画面与声音，已禁止向被控端发送键鼠、文字和修改类操作；可随时切回操控模式。'
        : '下次连接将使用观看模式（仅观看画面与声音，禁止操控输入）。';
    }else if(remoteModeUnconfirmed()){
      mn.textContent = '已记录操控意图，正在等待服务端确认权限；确认前暂按只读处理，不会发送操控输入。';
    }else{
      mn.textContent = '可随时在操控与观看间切换，无需断开重连。';
    }
  }
  const fsBtn = $('ccFullscreenBtn');
  if(fsBtn) fsBtn.textContent = blocked ? '全屏观看' : '全屏+锁键';
}
function remoteRequestServerMode(cur, next){
  // 即时切换向服务端要确认（任务7 /admin/api/remote/mode），只发一次。
  // 响应带 mode+有限 mode_version 才放开（remoteApplyServerMode）；
  // 服务端拒绝（如 watch-capability 会话）以服务端 mode 为准；
  // 字段缺失保持未确认 fail-closed；请求失败切 control 时回退 watch。
  if(!cur || !cur.session_id) return;
  const sid = cur.session_id, gen = cur.gen;
  const seq = ++remoteModeSeq;
  cur.modePending = true;
  api('/admin/api/remote/mode', {session_id: sid, mode: next})
    .then(res=>{
      if(seq !== remoteModeSeq || remote !== cur ||
         cur.session_id !== sid || cur.gen !== gen) return;
      cur.modePending = false;
      if(res && res.capability) cur.capability = res.capability;
      if(res) cur.permissionEnforced = !!res.permission_enforced;
      remoteApplyServerMode(cur, res && res.mode, res && res.mode_version);
      if(res && res.mode && res.mode !== next)
        toast('服务端当前为观看模式，已禁止操控输入');
      remoteSyncCcUi();
    })
    .catch(()=>{
      if(seq !== remoteModeSeq || remote !== cur ||
         cur.session_id !== sid || cur.gen !== gen) return;
      cur.modePending = false;
      if(next === 'control'){
        remoteMode = 'watch';
        cur.mode = 'watch';
        remoteSyncCcUi();
        toast('切换操控模式失败，仍为观看模式');
      }
    });
}
function remoteSetMode(mode){
  const next = (mode === 'watch') ? 'watch' : 'control';
  // 不本地伪造 mode_version：服务端单调递增，旧响应 version <= 当前值
  // 会被 remoteApplyServerMode 拒绝，覆盖不了即时切换。本地切换只记录
  // 意图；切到 control 后在服务端确认前输入仍 fail-closed 只读。
  const prev = remoteGetMode();
  if(prev === next){
    remoteMode = next;
    if(remote) remote.mode = next;
    // 意图未变但服务端尚未确认（fail-closed 未确认 control）：允许重发
    // 确认请求，否则一次丢失/失败的确认会让输入永远放不开。
    if(remote && remoteModeUnconfirmed()) remoteRequestServerMode(remote, next);
    remoteSyncCcUi();
    return;
  }
  if(next === 'watch'){
    // 切入观看模式前，先安全释放已按下的键盘键、修饰键、鼠标键与触摸状态
    remoteCancelUpload('watch');
    if(remote) remoteReleaseActiveInputs();
    else remoteUnlockKeys();
    remoteMode = 'watch';
    if(remote) remote.mode = 'watch';
  }else{
    remoteMode = 'control';
    if(remote){
      remote.mode = 'control';
      // 之前的确认是 watch 的 capability，不能拿来放开 control。
      if(remote.modeConfirmed !== false || remote.modeVersion >= 0)
        remote.modeConfirmed = false;
      remoteReleaseActiveInputs();
    }
  }
  // Server is authoritative: gateway blocks HTTP input and the
  // streamer blocks DataChannel input while in watch. UI switches
  // instantly; confirmation/refusal/failure handled in one request.
  if(remote) remoteRequestServerMode(remote, next);
  remoteSyncCcUi();
  if(typeof paneSyncMobileUi === 'function') paneSyncMobileUi();
  if(remote){
    remoteHudUpdate();
    if(remote.noticeCode !== 'secure_desktop' && remote.noticeCode !== 'display_asleep' &&
       remote.noticeCode !== 'secure_desktop_unavailable'){
      remoteStatus(remoteConnectedStatusText(remote));
    }
  }
  toast(next === 'watch'
    ? '已切换为观看模式（已释放按键并禁止操控输入）'
    : (remoteModeUnconfirmed()
      ? '已记录操控意图，等待服务端确认权限后放开输入'
      : '已切换为操控模式（已恢复键鼠与控制能力）'));
  if(next === 'control') remoteFocusVideo();
}
function remoteSyncCcUi(){
  remoteSyncModeUi();
  const isAuto = remote ? (remote.autoQos !== false) : (remotePrefs.autoQos !== false);
  const qb = $('ccQosBadge');
  if(qb){
    qb.textContent = isAuto ? '自动 QoS' : '手动锁档';
    qb.className = 'cc-badge' + (isAuto ? '' : ' warn');
  }
  const ab = $('ccAutoQosBtn');
  if(ab) ab.classList.toggle('active', isAuto);
  paneQueryAll('#remoteCc [data-q]').forEach(el=>
    el.classList.toggle('active', !isAuto && el.dataset.q === remotePrefs.quality));
  paneQueryAll('#remoteCc [data-fps]').forEach(el=>
    el.classList.toggle('active', parseInt(el.dataset.fps,10) === remotePrefs.fps));
  paneQueryAll('#remoteCc [data-res]').forEach(el=>
    el.classList.toggle('active', parseInt(el.dataset.res,10) === remotePrefs.maxWidth));
  paneQueryAll('#remoteCc [data-mouse]').forEach(el=>
    el.classList.toggle('active', el.dataset.mouse === remotePrefs.mouseMode));
  paneQueryAll('#remoteCc [data-fit]').forEach(el=>
    el.classList.toggle('active', el.dataset.fit === remotePrefs.fitMode));
  remoteApplyFitMode();
  const v = $('remoteVideo');
  if(v){
    v.style.cursor = (remoteInputBlocked() || remotePrefs.mouseMode === 'local')
      ? 'default'
      : ((remote && remote.cursorShape) || 'default');
  }
  const mn = $('ccMouseNote');
  if(mn){
    mn.textContent = remotePrefs.mouseMode === 'local'
      ? '显示本地系统光标，零输入滞后感'
      : (remotePrefs.mouseMode === 'smart'
        ? '智能模式：实时同步远端光标形状，点击精确'
        : '实时同步被控端真实光标形状（箭头/工字/手型/拉伸）');
  }
  remoteUpdateLockBadge();
  const isMac = remoteIsMacHost();
  if($('ccShortcutsWin')) $('ccShortcutsWin').classList.toggle('hidden', !!isMac);
  if($('ccShortcutsMac')) $('ccShortcutsMac').classList.toggle('hidden', !isMac);
  if($('ccMacKeyNote')) $('ccMacKeyNote').classList.toggle('hidden', !isMac);
  if($('ccMacModSec')) $('ccMacModSec').classList.toggle('hidden', !isMac);
  if($('ccRestartExplorerBtn')) $('ccRestartExplorerBtn').classList.toggle('hidden', !!isMac);
  if($('ccTccSec')) $('ccTccSec').classList.toggle('hidden', !isMac);
  if($('ccAudioTitle')) $('ccAudioTitle').textContent = isMac ? '声音传输（ScreenCaptureKit）' : '声音传输（WASAPI）';
  if($('ccPrivacyNote')) $('ccPrivacyNote').textContent = isMac
    ? '开启后被控 Mac 物理屏显示全黑，远控画面正常可见；断开连接或退出时自动恢复（需 macOS 12.3+）。'
    : '开启后被控物理屏显示全黑，远控画面正常可见；断开连接或退出时自动恢复（需 Win10 2004+）。';
  remoteSyncMacModUi();
  remoteRenderTccUi();
}
let remoteTcc = {screen: null, ax: null};
function remoteIsMacHost(){
  const selHost = $('remoteHost') ? $('remoteHost').value : '';
  const hostObj = (typeof status !== 'undefined' && status && status.hosts || []).find(h=>h.name===selHost);
  return !!(hostObj && hostObj.os === 'macos');
}
function remoteRenderTccUi(){
  const isMac = remoteIsMacHost();
  const bar = $('remoteTccBar'), guide = $('remoteTccGuide');
  if(bar) bar.classList.toggle('hidden', !isMac);
  if(!isMac){
    if(guide) guide.classList.add('hidden');
    return;
  }
  const setPill = (id, label, state, ccId) => {
    const el = $(id), cc = $(ccId);
    const txt = state === true ? label + '：已授权'
      : (state === false ? label + '：未授权' : label + '：待检测');
    const cls = state === true ? 'ok' : (state === false ? (label === '屏幕录制' ? 'err' : 'warn') : 'idle');
    if(el){ el.textContent = txt; el.className = 'tcc-pill ' + cls; }
    if(cc){ cc.textContent = txt; cc.className = 'cc-badge ' + (state === true ? '' : (state === false ? cls : 'off')); }
  };
  setPill('tccScreenBadge', '屏幕录制', remoteTcc.screen, 'ccTccScreenBadge');
  setPill('tccAxBadge', '辅助功能', remoteTcc.ax, 'ccTccAxBadge');
  const watch = remoteIsWatchMode();
  for(const bid of ['tccOpenScreenBtn', 'tccOpenAxBtn']){
    const btn = $(bid);
    if(btn){
      btn.disabled = watch;
      if(btn.classList) btn.classList.toggle('hidden', watch);
    }
  }
  const ccTccNote = $('ccTccNote');
  if(ccTccNote){
    ccTccNote.textContent = watch
      ? '当前为观看模式，不能操作被控端；如需修复 Mac 权限请切回操控模式。'
      : '若无法看画面请开「屏幕录制」；若鼠标键盘点不动请开「辅助功能」，勾选 streamer-mac 即可。';
  }
  if(!guide) return;
  const gText = $('remoteTccGuideText'), openBtn = $('remoteTccOpenBtn'), retryBtn = $('remoteTccRetryBtn');
  if(remoteTcc.screen === false){
    guide.classList.remove('hidden');
    guide.classList.add('err');
    if(gText){
      gText.textContent = watch
        ? '当前为观看模式，不能操作被控端；这台 Mac 还没允许「屏幕录制」，请切回操控模式修复 Mac 权限后再重试观看。'
        : '这台 Mac 还没允许「屏幕录制」，所以暂时看不到画面。点下面按钮会直接打开被控 Mac 的「系统设置 → 隐私与安全性 → 屏幕录制」，勾选 streamer-mac 后点「我已勾选，重新连接」。';
    }
    if(openBtn){
      openBtn.textContent = '一键打开 Mac 屏幕录制设置';
      openBtn.disabled = watch;
      if(openBtn.classList) openBtn.classList.toggle('hidden', watch);
    }
    if(retryBtn) retryBtn.textContent = watch ? '重新连接观看' : '我已勾选，重新连接';
  } else if(remoteTcc.ax === false){
    guide.classList.remove('hidden');
    guide.classList.remove('err');
    if(gText){
      gText.textContent = watch
        ? '当前为观看模式，不能操作被控端；这台 Mac 还没允许「辅助功能」（不影响仅观看画面），请切回操控模式修复 Mac 权限后再重试操控。'
        : '画面能正常看，但这台 Mac 还没允许「辅助功能」，所以鼠标和键盘暂时点不动。点下面按钮会直接打开被控 Mac 的「系统设置 → 隐私与安全性 → 辅助功能」，勾选 streamer-mac 后几秒内会自动恢复操控。';
    }
    if(openBtn){
      openBtn.textContent = '一键打开 Mac 辅助功能设置';
      openBtn.disabled = watch;
      if(openBtn.classList) openBtn.classList.toggle('hidden', watch);
    }
    if(retryBtn) retryBtn.textContent = '重新检测权限';
  } else {
    guide.classList.add('hidden');
  }
}
async function remoteOpenMacTcc(kind){
  if(remoteInputBlocked()){
    toast('观看模式禁止操作被控端系统设置');
    return;
  }
  const target = kind || (remoteTcc.screen === false ? 'screen' : 'accessibility');
  const pane = target === 'screen' ? 'Privacy_ScreenCapture' : 'Privacy_Accessibility';
  const label = target === 'screen' ? '屏幕录制' : '辅助功能';
  const cmd = 'open "x-apple.systempreferences:com.apple.preference.security?' + pane + '"';
  if(remote && remote.p2pDc && remote.p2pDc.readyState === 'open'){
    try{
      remote.p2pDc.send(JSON.stringify({
        type: 'action',
        name: target === 'screen' ? 'open_tcc_screen_recording' : 'open_tcc_accessibility',
      }));
      toast('已在被控 Mac 上打开「' + label + '」设置页，请勾选 streamer-mac');
      return;
    }catch(_){}
  }
  const host = $('remoteHost') ? $('remoteHost').value : '';
  if(host){
    try{
      await api('/admin/api/tool', {
        name: 'ssh_exec',
        host,
        arguments: {command: cmd, shell: 'zsh', timeout_sec: 15},
      });
      toast('已在被控 Mac 上打开「' + label + '」设置页，请勾选 streamer-mac');
      return;
    }catch(_){}
  }
  try{
    if(navigator.clipboard && navigator.clipboard.writeText){
      await navigator.clipboard.writeText(cmd);
      toast('已复制打开命令到剪贴板，请在 Mac 终端粘贴运行');
      return;
    }
  }catch(_){}
  toast('请在 Mac 打开：系统设置 → 隐私与安全性 → ' + label);
}
function remoteRetryMacTcc(){
  if(remote && remote.p2pDc && remote.p2pDc.readyState === 'open'){
    remote.p2pDc.send(JSON.stringify({type:'action', name:'check_tcc'}));
    toast('正在重新检测 Mac 权限…');
  } else {
    remoteStart(remoteGetMode(), {force: true});
  }
}
function remoteToggleCc(){
  const cc = $('remoteCc'); if(!cc) return;
  cc.classList.toggle('hidden');
  remoteSyncCcUi();
  remoteUpdateLockBadge();
  if(!cc.classList.contains('hidden')){
    remoteRenderDiagUi();
    if(typeof remotePositionCcPanel === 'function') remotePositionCcPanel();
  }else{
    remoteFocusVideo();
  }
}
async function remoteApplyConfig(bitrate_kbps, fps, auto_qos=false, max_width=undefined){
  if(!remote){ toast('请先连接远程桌面'); return; }
  const cur = remote;
  cur.feedbackEpoch = (cur.feedbackEpoch || 0) + 1;
  cur.autoQos = auto_qos;
  cur.manualCongested = false;
  cur.manualTarget = auto_qos ? null : {
    fps: fps ?? cur.manualTarget?.fps ?? cur.fps,
    bitrate_kbps: bitrate_kbps ?? cur.manualTarget?.bitrate_kbps ?? cur.bitrate_kbps,
  };
  if(cur.videoMetrics){ cur.videoMetrics.lagBad = 0; cur.videoMetrics.manualLagBad = 0; }
  if(bitrate_kbps != null) remote.bitrate_kbps = bitrate_kbps;
  if(fps != null) remote.fps = fps;
  remoteHudUpdate();
  const payload = {type:'config', auto_qos};
  if(bitrate_kbps != null) payload.bitrate_kbps = bitrate_kbps;
  if(fps != null) payload.fps = fps;
  if(max_width !== undefined) payload.max_width = max_width;
  if(remote.p2pActive && remote.p2pDc && remote.p2pDc.readyState === 'open'){
    try{
      remote.p2pDc.send(JSON.stringify(payload));
      const label = auto_qos ? '自动画质（QoS）' : (max_width === 0 ? '原画' : (max_width ? max_width+'px' : (bitrate_kbps+' kbps / '+fps+' fps')));
      toast('已切换：'+label+'（P2P 直连即时生效）');
      return;
    }catch(_){}
  }
  try{
    const httpBody = {session_id: remote.session_id, auto_qos};
    if(bitrate_kbps != null) httpBody.bitrate_kbps = bitrate_kbps;
    if(fps != null) httpBody.fps = fps;
    if(max_width !== undefined) httpBody.max_width = max_width;
    const res = await api('/admin/api/remote/set', httpBody);
    if(res && res.ok) toast('已切换画质参数');
    else toast('切换失败：'+(res && res.error ? res.error : '设备未就绪'));
  }catch(e){
    toast('切换失败：'+(e.message||e));
  }
}
function remoteApplySavedPrefsOnConnect(cur){
  if(!cur || !cur.p2pDc || cur.p2pDc.readyState !== 'open') return;
  if(remotePrefs.autoQos !== false) return;
  const p = QUALITY_PRESETS[remotePrefs.quality] || QUALITY_PRESETS.balanced;
  const bitrate = p.bitrate_kbps;
  const fps = remotePrefs.fps || p.fps;
  const maxWidth = Number.isFinite(remotePrefs.maxWidth) ? remotePrefs.maxWidth : p.max_width;
  cur.feedbackEpoch = (cur.feedbackEpoch || 0) + 1;
  cur.autoQos = false;
  cur.manualCongested = false;
  cur.manualTarget = {fps, bitrate_kbps: bitrate};
  cur.fps = fps;
  cur.bitrate_kbps = bitrate;
  try{
    cur.p2pDc.send(JSON.stringify({
      type: 'config',
      auto_qos: false,
      bitrate_kbps: bitrate,
      fps,
      max_width: maxWidth,
    }));
  }catch(_){}
  remoteSyncCcUi();
}
function remoteSetAutoQos(){
  remotePrefs.autoQos = true;
  try{ localStorage.setItem('war_cc_auto_qos', '1'); }catch(_){}
  remoteSyncCcUi();
  if(remote) remoteApplyConfig(null, null, true);
  remoteFocusVideo();
}
function remoteSetMaxWidth(mw){
  remotePrefs.maxWidth = mw;
  remotePrefs.autoQos = false;
  try{
    localStorage.setItem('war_cc_maxw', String(mw));
    localStorage.setItem('war_cc_auto_qos', '0');
  }catch(_){}
  remoteSyncCcUi();
  remoteApplyConfig(null, null, false, mw);
  remoteFocusVideo();
}
function remoteSetQuality(name){
  const p = QUALITY_PRESETS[name]; if(!p) return;
  remotePrefs.quality = name; remotePrefs.fps = p.fps; remotePrefs.maxWidth = p.max_width;
  remotePrefs.autoQos = false;
  try{
    localStorage.setItem('war_cc_quality', name);
    localStorage.setItem('war_cc_fps', String(p.fps));
    localStorage.setItem('war_cc_maxw', String(p.max_width));
    localStorage.setItem('war_cc_auto_qos', '0');
  }catch(_){}
  remoteSyncCcUi();
  remoteApplyConfig(p.bitrate_kbps, p.fps, false, p.max_width);
  remoteFocusVideo();
}
function remoteSetFps(fps){
  remotePrefs.fps = fps;
  remotePrefs.autoQos = false;
  try{
    localStorage.setItem('war_cc_fps', String(fps));
    localStorage.setItem('war_cc_auto_qos', '0');
  }catch(_){}
  const p = QUALITY_PRESETS[remotePrefs.quality] || QUALITY_PRESETS.balanced;
  remoteSyncCcUi();
  remoteApplyConfig(p.bitrate_kbps, fps, false);
  remoteFocusVideo();
}
function remoteSetMouseMode(mode){
  remotePrefs.mouseMode = mode;
  localStorage.setItem('war_cc_mouse', mode);
  remoteSyncCcUi();
  remoteFocusVideo();
}
function remoteSetFit(mode){
  remotePrefs.fitMode = mode;
  localStorage.setItem('war_cc_fit', mode);
  remoteSyncCcUi();
  remoteFocusVideo();
}
function remoteForceIdr(){
  if(!remote || !remote.p2pActive || !remote.p2pDc || remote.p2pDc.readyState !== 'open'){
    toast('当前未在 P2P 直连中'); return;
  }
  try{ remote.p2pDc.send(JSON.stringify({type:'force_idr'})); toast('已请求刷新关键帧'); }catch(_){}
  remoteFocusVideo();
}
// Split channels are created only after the remote explicitly advertises v1.
const REMOTE_BULK_CHUNK = 16 * 1024 - 5;
const REMOTE_BULK_HIGH = 128 * 1024;
const REMOTE_IMAGE_LIMIT = 9 * 1024 * 1024;
function remoteBulkChannel(cur){
  if(cur?.splitReady && cur.splitBulk?.readyState === 'open') return cur.splitBulk;
  return cur?.p2pDc;
}
function remotePackBulk(kind, id, bytes){
  const frame = new Uint8Array(5 + bytes.length);
  frame[0] = kind;
  new DataView(frame.buffer).setUint32(1, id, false);
  frame.set(bytes, 5);
  return frame;
}
function remoteBulkReceive(cur, frame){
  if(!(frame instanceof ArrayBuffer) || frame.byteLength <= 5 ||
     frame.byteLength > REMOTE_BULK_CHUNK + 5) return;
  const h = new DataView(frame);
  const rx = h.getUint8(0) === 2 ? cur._downFile :
             h.getUint8(0) === 3 ? cur._clipImg : null;
  if(!rx?.binary || rx.id !== h.getUint32(1, false) || rx.invalid) return;
  rx.received += frame.byteLength - 5;
  if(rx.received > rx.size){ rx.invalid = true; rx.chunks = []; return; }
  rx.chunks.push(new Uint8Array(frame, 5));
}
async function remoteBulkWritable(dc, current){
  const end = Date.now() + 15000;
  while(current() && dc.bufferedAmount >= REMOTE_BULK_HIGH){
    if(Date.now() >= end) throw new Error('传输等待超时');
    await new Promise(r=>setTimeout(r, 10));
  }
  return current();
}
function remoteNextTransfer(cur){
  cur.bulkId = ((cur.bulkId || 0) + 1) >>> 0;
  return cur.bulkId;
}
function remoteBulkAction(cur, msg){
  const dc = remoteBulkChannel(cur);
  if(dc?.readyState === 'open') dc.send(JSON.stringify(msg));
}
function remoteSetupSplit(cur, pc, dc, handle){
  if(cur.splitMotion || cur.splitBulk ||
     (pc.sctp?.maxMessageSize != null && pc.sctp.maxMessageSize < REMOTE_BULK_CHUNK + 5)) return;
  try{
    const motion = pc.createDataChannel('motion-v1', {ordered:false, maxRetransmits:0});
    cur.splitMotion = motion;
    const bulk = pc.createDataChannel('bulk-v1', {ordered:true});
    cur.splitBulk = bulk;
    bulk.binaryType = 'arraybuffer';
    let requested = false;
    const ready = ()=>{
      if(remote !== cur || cur.p2pPc !== pc || dc.readyState !== 'open' ||
         requested || bulk.readyState !== 'open' || motion.readyState !== 'open') return;
      dc.send(JSON.stringify({type:'dc_ready', version:1}));
      requested = true;
    };
    motion.onopen = bulk.onopen = ready;
    motion.onclose = ()=>{
      if(remote === cur && cur.p2pPc === pc){
        cur.splitReady = false;
        if(bulk.readyState === 'open') bulk.close();
      }
    };
    bulk.onclose = ()=>{
      if(remote === cur && cur.p2pPc === pc){
        cur.splitReady = false;
        if(cur._downFile?.binary){
          cur._downFile = null;
          const st = $('ccFileStatus');
          if(st) st.textContent = '下载中断：连接已断开';
        }
        if(cur._clipImg?.binary) cur._clipImg = null;
        if(motion.readyState === 'open') motion.close();
      }
    };
    bulk.onmessage = ev=>handle(ev, true);
    ready();
  }catch(_){
    try{ cur.splitMotion?.close(); }catch(_){}
    try{ cur.splitBulk?.close(); }catch(_){}
  }
}
let remoteUploadState = null;
let remoteUploadCancelBtn = null;
function remoteSyncUploadCancelBtn(){
  const canCancel = !!(remoteUploadState && remoteUploadState.started &&
    remoteUploadState.caps && remoteUploadState.caps.cancel);
  if(remoteUploadCancelBtn) remoteUploadCancelBtn.style.display = canCancel ? '' : 'none';
}
function remoteCancelUpload(reason){
  const up = remoteUploadState;
  if(!up) return false;
  remoteUploadState = null;
  up.cancelled = true;
  if(up.started && up.dc && up.dc.readyState === 'open' &&
     up.caps && up.caps.cancel){
    try{ up.dc.send(JSON.stringify({type:'file_up_cancel', id:up.id})); }catch(_){}
  }
  up.started = false;
  remoteSyncUploadCancelBtn();
  const st = $('ccFileStatus');
  if(reason === 'watch'){
    if(st) st.textContent = '上传已取消：已切换为观看模式';
    toast('已切换为观看模式，停止文件上传');
  }else if(reason === 'disconnect'){
    if(st) st.textContent = '上传中断：P2P 连接已断开';
    toast('上传中断：连接已断开');
  }else{
    if(st) st.textContent = '上传已取消';
    toast('已取消上传');
  }
  return true;
}
function remoteSetupUploadCancelButton(){
  if(remoteUploadCancelBtn) return;
  const sec = $('ccFileSec');
  const grid = sec && sec.querySelector ? sec.querySelector('.cc-grid3') : null;
  if(!grid || typeof document === 'undefined' || !document.createElement ||
     !grid.appendChild) return;
  const btn = document.createElement('button');
  btn.type = 'button';
  btn.className = 'cc-btn cc-control-only';
  btn.textContent = '取消上传';
  btn.style.display = 'none';
  btn.onclick = ()=>remoteCancelUpload('button');
  grid.appendChild(btn);
  remoteUploadCancelBtn = btn;
}
function remoteListFiles(dir){
  if(remoteInputBlocked()){ toast('观看模式禁止浏览被控端文件'); return; }
  if(!(remote && remote.p2pDc && remote.p2pDc.readyState === 'open')){
    toast('需要 P2P 直连后才能浏览文件'); return;
  }
  remoteBulkAction(remote, {type:'file_list', dir});
}
function remoteRenderFileList(dir, files){
  const el = $('ccFileList');
  if(!el) return;
  el.innerHTML = '';
  el.style.display = 'flex';
  if(!files.length){
    el.innerHTML = '<div class="cc-note">目录为空</div>';
    return;
  }
  files.forEach(f=>{
    const b = document.createElement('button');
    b.type = 'button';
    b.className = 'cc-btn cc-control-only';
    b.style.cssText = 'text-align:left;display:flex;justify-content:space-between;gap:6px;padding:4px 6px';
    const kb = f.size >= 1048576 ? (f.size/1048576).toFixed(1)+'M' : Math.max(1,Math.round(f.size/1024))+'K';
    b.innerHTML = '<span style="overflow:hidden;text-overflow:ellipsis;white-space:nowrap">'+f.name+'</span><span style="opacity:.7;flex:0 0 auto">'+kb+'</span>';
    b.onclick = ()=>{
      if(remoteInputBlocked()){ toast('观看模式禁止下载被控端文件'); return; }
      if(remote && remote.p2pDc && remote.p2pDc.readyState === 'open'){
        remoteBulkAction(remote, {type:'file_down_req', dir, name:f.name});
      }
    };
    el.appendChild(b);
  });
}
function remoteSaveDownloadedFile(name, chunks){
  const byteArrays = chunks.map(b64=>{
    if(typeof b64 !== 'string') return b64;
    const bin = atob(b64);
    const arr = new Uint8Array(bin.length);
    for(let i=0;i<bin.length;i++) arr[i]=bin.charCodeAt(i);
    return arr;
  });
  const blob = new Blob(byteArrays);
  const url = URL.createObjectURL(blob);
  const a = document.createElement('a');
  a.href = url; a.download = name; a.click();
  setTimeout(()=>URL.revokeObjectURL(url), 5000);
  const st = $('ccFileStatus');
  if(st) st.textContent = '已下载：' + name;
  toast('已下载文件：' + name);
}
async function remoteUploadFile(file){
  if(!file) return;
  if(remoteInputBlocked()){ toast('观看模式禁止上传文件'); return; }
  if(!(remote && remote.p2pDc && remote.p2pDc.readyState === 'open')){
    toast('需要 P2P 直连后才能上传文件'); return;
  }
  if(file.size > 100 * 1024 * 1024){ toast('单文件上限 100 MB'); return; }
  const cur = remote;
  const dc = remoteBulkChannel(cur);
  const binary = dc !== cur.p2pDc;
  const control = cur.p2pDc;
  const gen = cur.gen;
  const st = $('ccFileStatus');
  let up = null;
  let halted = false;
  const stopUpload = reason=>{
    if(halted) return false;
    halted = true;
    if(up && remoteUploadState === up){
      remoteCancelUpload(reason);
    }else{
      if(st) st.textContent = reason === 'watch'
        ? '上传已取消：已切换为观看模式' : '上传中断：P2P 连接已断开';
      toast(reason === 'watch'
        ? '已切换为观看模式，停止文件上传' : '上传中断：连接已断开');
    }
    return false;
  };
  const canSend = () => {
    if(halted) return false;
    if(up && (up.cancelled || remoteUploadState !== up)){ halted = true; return false; }
    // Fail-closed: watch or unconfirmed mode stops the upload and
    // sends file_up_cancel so the streamer cleans the .part file.
    if(remoteInputBlocked()) return stopUpload('watch');
    if(!remote || remote !== cur || remote.gen !== gen ||
       remote.p2pDc !== control || dc.readyState !== 'open'){
      return stopUpload('disconnect');
    }
    return true;
  };
  if(cur.bulkUpload) return;
  cur.bulkUpload = true;
  try{
    if(st) st.textContent = '准备上传：' + file.name + '…';
    let buf;
    try{
      buf = new Uint8Array(await file.arrayBuffer());
    }catch(_){
      if(st) st.textContent = '上传失败：读取文件失败';
      toast('读取文件失败');
      return;
    }
    if(!canSend()) return;
    const caps = cur.fileCaps || {};
    let sha256 = '';
    if(caps.sha256 && typeof crypto !== 'undefined' && crypto.subtle && crypto.subtle.digest){
      try{
        const digest = await crypto.subtle.digest('SHA-256', buf);
        const bytes = new Uint8Array(digest);
        for(let i=0;i<bytes.length;i++) sha256 += bytes[i].toString(16).padStart(2,'0');
      }catch(_){ sha256 = ''; }
    }
    if(!canSend()) return;
    const id = remoteNextTransfer(cur);
    up = {id, dc, gen, caps, started:false, cancelled:false};
    remoteUploadState = up;
    const startMsg = {type:'file_up_start', id, name:file.name, size:file.size};
    if(sha256) startMsg.sha256 = sha256;
    dc.send(JSON.stringify(startMsg));
    up.started = true;
    remoteSyncUploadCancelBtn();
    const chunkSz = binary ? REMOTE_BULK_CHUNK : 16384;
    for(let off = 0; off < buf.length; off += chunkSz){
      if(binary && (!await remoteBulkWritable(dc, canSend) || !canSend())) return;
      while(!binary && dc.bufferedAmount > 2 * 1024 * 1024 && dc.readyState === 'open' &&
            !remoteInputBlocked() && remote === cur && remote.gen === gen && remote.p2pDc === control){
        await new Promise(r=>setTimeout(r, 20));
      }
      if(!canSend()) return;
      const slice = buf.subarray(off, off + chunkSz);
      if(binary){
        dc.send(remotePackBulk(1, id, slice));
      }else{
        let bin = '';
        for(let i=0;i<slice.length;i+=4096){
          bin += String.fromCharCode.apply(null, slice.subarray(i, i+4096));
        }
        if(!canSend()) return;
        dc.send(JSON.stringify({type:'file_up_chunk', id, data:btoa(bin)}));
      }
      if(st){
        const pct = Math.min(100, Math.round(((off + slice.length) * 100) / Math.max(1, buf.length)));
        st.textContent = '正在上传 ' + file.name + '：' + pct + '%';
      }
      if((off / chunkSz) % 8 === 7){
        await new Promise(r=>setTimeout(r, 8));
        if(!canSend()) return;
      }
    }
    if(!canSend()) return;
    dc.send(JSON.stringify({type:'file_up_end', id}));
    up.started = false;
    if(remoteUploadState === up) remoteUploadState = null;
    remoteSyncUploadCancelBtn();
  }catch(e){
    if(st) st.textContent = '上传中断：' + (e.message || '连接已断开');
  }finally{
    cur.bulkUpload = false;
    if(up && remoteUploadState === up && !up.started){
      remoteUploadState = null;
      remoteSyncUploadCancelBtn();
    }
  }
}
(function(){
  const wrap = $('remoteWrap');
  if(!wrap) return;
  paneAddListener(wrap, 'dragover', e=>{ e.preventDefault(); });
  paneAddListener(wrap, 'drop', e=>{
    e.preventDefault();
    if(remoteInputBlocked()){ toast('观看模式禁止上传文件'); return; }
    const f = e.dataTransfer && e.dataTransfer.files && e.dataTransfer.files[0];
    if(f) remoteUploadFile(f);
  });
})();
let remoteAudioOn = false, remoteAudioCtx = null, remoteGain = null, remoteAudioTime = 0;
const IMA_STEPS = [7,8,9,10,11,12,13,14,16,17,19,21,23,25,28,31,34,37,41,45,50,55,60,66,73,80,88,97,107,118,130,143,157,173,190,209,230,253,279,307,337,371,408,449,494,544,598,658,724,796,876,963,1060,1166,1282,1411,1552,1707,1878,2066,2272,2499,2749,3024,3327,3660,4026,4428,4871,5358,5894,6484,7132,7845,8630,9493,10442,11487,12635,13899,15289,16818,18500,20350,22385,24623,27086,29794,32767];
const IMA_IDXT = [-1,-1,-1,-1,2,4,6,8,-1,-1,-1,-1,2,4,6,8];
function remoteToggleAudio(){
  remoteAudioOn = !remoteAudioOn;
  const badge = $('ccAudioBadge'), btn = $('ccAudioBtn');
  if(badge){ badge.textContent = remoteAudioOn ? '传输中' : '已静音'; badge.className = 'cc-badge ' + (remoteAudioOn ? 'on' : 'off'); }
  if(btn){ btn.className = 'cc-btn' + (remoteAudioOn ? ' on' : ''); btn.textContent = remoteAudioOn ? '静音远端声音' : '开启远端声音'; }
  if(remoteAudioOn){
    if(!remoteAudioCtx){
      remoteAudioCtx = new (window.AudioContext || window.webkitAudioContext)({sampleRate:24000});
      remoteGain = remoteAudioCtx.createGain();
      remoteGain.gain.value = (Number(($('ccAudioVol')||{}).value || 80)) / 100;
      remoteGain.connect(remoteAudioCtx.destination);
    }
    if(remoteAudioCtx.state === 'suspended') remoteAudioCtx.resume().catch(()=>{});
    remoteAudioTime = 0;
  }
  if(remote && remote.p2pDc && remote.p2pDc.readyState === 'open'){
    remote.p2pDc.send(JSON.stringify({type:'audio', enabled:remoteAudioOn}));
  }
  remoteRenderDiagUi();
}
function remotePlayAdpcm(msg){
  if(!paneFocused || !remoteAudioCtx || !remoteGain) return;
  const bin = atob(msg.d || '');
  const n = msg.n || (bin.length * 2);
  let pred = msg.p || 0, idx = msg.i || 0;
  const buf = remoteAudioCtx.createBuffer(1, n, msg.sr || 24000);
  const ch = buf.getChannelData(0);
  let out = 0;
  for(let i = 0; i < bin.length && out < n; i++){
    const b = bin.charCodeAt(i);
    for(let k = 0; k < 2 && out < n; k++){
      const nib = k === 0 ? (b & 0xf) : ((b >> 4) & 0xf);
      const step = IMA_STEPS[idx];
      let diff = step >> 3;
      if(nib & 4) diff += step;
      if(nib & 2) diff += step >> 1;
      if(nib & 1) diff += step >> 2;
      pred = (nib & 8) ? (pred - diff) : (pred + diff);
      if(pred > 32767) pred = 32767; else if(pred < -32768) pred = -32768;
      idx += IMA_IDXT[nib]; if(idx < 0) idx = 0; else if(idx > 88) idx = 88;
      ch[out++] = pred / 32768;
    }
  }
  const src = remoteAudioCtx.createBufferSource();
  src.buffer = buf; src.connect(remoteGain);
  const now = remoteAudioCtx.currentTime;
  if(remoteAudioTime < now || remoteAudioTime > now + 0.35) remoteAudioTime = now + 0.04;
  src.start(remoteAudioTime);
  remoteAudioTime += buf.duration;
}
let remotePowerSave = true;
function remoteSyncPowerUi(on){
  remotePowerSave = !!on;
  const badge = $('ccPowerBadge'), btn = $('ccPowerBtn');
  if(badge){ badge.textContent = on ? '已开启' : '已关闭'; badge.className = 'cc-badge ' + (on ? 'on' : 'off'); }
  if(btn){ btn.className = 'cc-btn' + (on ? ' on' : ''); btn.textContent = on ? '静止 1.5s 自动降到 2 fps' : '已关闭（始终保持目标帧率）'; }
}
function remoteTogglePowerSave(){
  const next = !remotePowerSave;
  remoteSyncPowerUi(next);
  if(remote && remote.p2pDc && remote.p2pDc.readyState === 'open'){
    remote.p2pDc.send(JSON.stringify({type:'config', power_save:next}));
    toast(next ? '已开启智能节能降帧' : '已关闭智能节能降帧');
  }
}
let remoteSyncedImgUrl = '';
function remoteShowSyncedImg(b64){
  const img = $('ccClipImgPreview'), wrap = $('ccClipImgWrap');
  if(!img || !wrap || !b64) return;
  if(remoteSyncedImgUrl?.startsWith('blob:')) URL.revokeObjectURL(remoteSyncedImgUrl);
  remoteSyncedImgUrl = Array.isArray(b64)
    ? URL.createObjectURL(new Blob(b64, {type:'image/bmp'}))
    : 'data:image/bmp;base64,' + b64;
  img.src = remoteSyncedImgUrl;
  wrap.style.display = '';
  toast('已同步远端剪贴板图片');
}
async function remoteCopySyncedImg(){
  if(!remoteSyncedImgUrl){ toast('还没有同步到远端图片'); return; }
  try{
    const img = $('ccClipImgPreview');
    const c = document.createElement('canvas');
    c.width = img.naturalWidth; c.height = img.naturalHeight;
    c.getContext('2d').drawImage(img, 0, 0);
    const blob = await new Promise(res => c.toBlob(res, 'image/png'));
    if(blob && navigator.clipboard && navigator.clipboard.write && window.ClipboardItem){
      await navigator.clipboard.write([new ClipboardItem({'image/png': blob})]);
      toast('已复制图片到本机剪贴板');
      return;
    }
  }catch(e){}
  const a = document.createElement('a');
  a.download = 'clipboard.bmp'; a.href = remoteSyncedImgUrl; a.click();
  toast('浏览器不支持直接写入图片，已改为下载');
}
function remoteSendClipboardImage(file){
  if(!file) return;
  if(remoteInputBlocked()){ toast('观看模式禁止向远端发送图片'); return; }
  if(!(remote && remote.p2pDc && remote.p2pDc.readyState === 'open')){
    toast('需要 P2P 直连后才能同步图片'); return;
  }
  const cur = remote, control = cur.p2pDc;
  const reader = new FileReader();
  reader.onload = ()=>{
    const img = new Image();
    img.onload = async ()=>{
      if(remote !== cur || cur.p2pDc !== control || remoteInputBlocked()) return;
      const maxW = 1920;
      let w = img.width, h = img.height;
      if(w > maxW){ h = Math.round(h * maxW / w); w = maxW; }
      const c = document.createElement('canvas');
      c.width = w; c.height = h;
      const ctx = c.getContext('2d');
      ctx.drawImage(img, 0, 0, w, h);
      const idata = ctx.getImageData(0, 0, w, h).data;
      if(40 + w * h * 4 > REMOTE_IMAGE_LIMIT){ toast('图片太大，无法同步'); return; }
      const dib = new Uint8Array(40 + w * h * 4);
      const dv = new DataView(dib.buffer);
      dv.setUint32(0, 40, true);
      dv.setInt32(4, w, true);
      dv.setInt32(8, h, true);
      dv.setUint16(12, 1, true);
      dv.setUint16(14, 32, true);
      dv.setUint32(20, w * h * 4, true);
      for(let y = 0; y < h; y++){
        const srcRow = (h - 1 - y) * w * 4;
        const dstRow = 40 + y * w * 4;
        for(let x = 0; x < w; x++){
          const s = srcRow + x * 4, d = dstRow + x * 4;
          dib[d] = idata[s+2]; dib[d+1] = idata[s+1]; dib[d+2] = idata[s]; dib[d+3] = idata[s+3];
        }
      }
      const dc = remoteBulkChannel(cur), id = remoteNextTransfer(cur);
      if(dc !== control){
        if(cur.bulkImage) return;
        cur.bulkImage = true;
        const current = ()=>remote === cur && cur.p2pDc === control &&
          !remoteInputBlocked() && dc.readyState === 'open';
        try{
          if(!await remoteBulkWritable(dc, current) || !current()) return;
          dc.send(JSON.stringify({type:'clip_img_start', id, total:dib.length}));
          for(let off=0; off<dib.length; off+=REMOTE_BULK_CHUNK){
            if(!await remoteBulkWritable(dc, current) || !current()) return;
            dc.send(remotePackBulk(3, id, dib.subarray(off, off+REMOTE_BULK_CHUNK)));
          }
          if(!current()) return;
          dc.send(JSON.stringify({type:'clip_img_end', id}));
          toast('已发送图片到远端剪贴板（'+w+'×'+h+'）');
        }catch(_){ toast('图片同步中断'); }
        finally{ cur.bulkImage = false; }
        return;
      }
      let bin = '';
      for(let i = 0; i < dib.length; i += 8192){
        bin += String.fromCharCode.apply(null, dib.subarray(i, i + 8192));
      }
      const b64 = btoa(bin);
      dc.send(JSON.stringify({type:'clip_img_start', id, total:b64.length}));
      for(let i = 0; i < b64.length; i += 24576){
        dc.send(JSON.stringify({type:'clip_img_chunk', id, data:b64.slice(i, i + 24576)}));
      }
      dc.send(JSON.stringify({type:'clip_img_end', id}));
      toast('已发送图片到远端剪贴板（'+w+'×'+h+'）');
    };
    img.src = reader.result;
  };
  reader.readAsDataURL(file);
}
function remoteRenderMonitors(list, activeIdx){
  if(remote && Number.isInteger(activeIdx)) remote.monitorIndex = activeIdx;
  const activeMon = Array.isArray(list) ? (list.find(m => m.index === activeIdx) || list[0]) : null;
  if(remote && activeMon && activeMon.width > 0 && activeMon.height > 0){
    remote.real_w = activeMon.width;
    remote.real_h = activeMon.height;
  }
  const sec = $('ccMonitorsSec');
  const grid = $('ccMonitorsGrid');
  if(!sec || !grid) return;
  if(!list || list.length <= 1){
    sec.style.display = 'none';
    grid.innerHTML = '';
    return;
  }
  sec.style.display = '';
  grid.innerHTML = '';
  list.forEach(m=>{
    const b = document.createElement('button');
    b.type = 'button';
    b.className = 'cc-btn' + (m.index === activeIdx ? ' on active' : '');
    b.textContent = (m.primary ? '主屏 ' : '副屏 ') + (m.index + 1) + ' (' + m.width + '×' + m.height + ')';
    if(typeof m.x === 'number' && typeof m.y === 'number'){
      b.title = '坐标偏移 (' + m.x + ', ' + m.y + ')';
    }
    b.onclick = ()=>{
      if(remote) remote.monitorIndex = m.index;
      if(remote && remote.p2pDc && remote.p2pDc.readyState === 'open'){
        remote.p2pDc.send(JSON.stringify({type:'monitor', index:m.index}));
        toast('正在切换到显示器 ' + (m.index + 1));
      } else {
        toast('当前未建立 P2P 直连，暂不支持热切显示器');
      }
    };
    grid.appendChild(b);
  });
}
function remoteAction(name){
  if(remoteInputBlocked() && !REMOTE_WATCH_SAFE_ACTIONS.has(name)){
    toast('观看模式禁止执行该控制操作');
    return;
  }
  if(name === 'lock_screen' && !confirm('确定要锁屏被控电脑吗？锁屏后画面可能暂时无法查看。')) return;
  if(name === 'restart_explorer' && !confirm('确定要重启被控端资源管理器吗？')) return;
  if(remote && remote.p2pDc && remote.p2pDc.readyState === 'open'){
    remote.p2pDc.send(JSON.stringify({type:'action', name}));
    toast('已发送操作：' + name);
  } else {
    toast('需要 P2P 直连后才能执行该系统操作');
  }
}
function remoteSnapshot(){
  const v = $('remoteVideo');
  if(!v || !v.videoWidth || !v.videoHeight){ toast('当前没有可截图的画面'); return; }
  const c = document.createElement('canvas');
  c.width = v.videoWidth; c.height = v.videoHeight;
  c.getContext('2d').drawImage(v, 0, 0);
  const a = document.createElement('a');
  const ts = new Date().toISOString().replace(/[:.]/g,'-').slice(0,19);
  a.download = 'remote-' + ts + '.png';
  a.href = c.toDataURL('image/png');
  a.click();
  toast('已保存截图 ' + c.width + '×' + c.height);
}
function remoteSendCombo(keys){
  if(!remote){ toast('请先连接远程桌面'); return; }
  if(remoteInputBlocked()){ toast('观看模式禁止发送快捷键'); return; }
  if(!remote.heldKeys) remote.heldKeys = new Set();
  if(!remote.comboTimers) remote.comboTimers = new Set();
  for(const k of keys){
    remote.heldKeys.add(k);
    remoteQueue({type:'key_down', key:k});
  }
  remoteFlush();
  const cur = remote;
  const tid = setTimeout(()=>{
    if(cur.comboTimers) cur.comboTimers.delete(tid);
    if(remote !== cur || remoteInputBlocked()) return;
    for(const k of keys.slice().reverse()){
      if(cur.heldKeys) cur.heldKeys.delete(k);
      remoteQueue({type:'key_up', key:k});
    }
    remoteFlush();
  }, 60);
  remote.comboTimers.add(tid);
  remoteFocusVideo();
}
function remoteReleaseAllMods(){
  if(!remote){ toast('请先连接远程桌面'); return; }
  if(remoteInputBlocked()){ toast('当前为观看模式，已禁止操控输入'); return; }
  if(remote.heldKeys) remote.heldKeys.clear();
  for(const k of ['Control','Shift','Alt','Meta']) remoteQueue({type:'key_up', key:k});
  remoteFlush();
  toast('已释放全部修饰键');
  remoteFocusVideo();
}
let remoteHudOn = true; // 状态框显隐只由控制中心开关，无复选框
function remoteToggleHudFromCc(){
  remoteHudOn = !remoteHudOn;
  remoteHudVisible();
  remoteFocusVideo();
}
function remoteSyncPrivacyUi(){
  const on = !!(remote && remote.privacyOn);
  const b = $('ccPrivacyBadge'), btn = $('ccPrivacyBtn');
  if(b){ b.textContent = on ? '已开启' : '已关闭'; b.classList.toggle('off', !on); }
  if(btn){
    btn.textContent = on ? '关闭被控隐私屏' : '开启被控隐私屏';
    btn.classList.toggle('active', on);
  }
}
function remoteTogglePrivacy(){
  if(remoteInputBlocked()){ toast('观看模式禁止切换被控隐私屏'); return; }
  if(!remote || !remote.p2pActive || !remote.p2pDc || remote.p2pDc.readyState !== 'open'){
    toast('请先建立 P2P 直连后再开启隐私屏'); return;
  }
  const next = !remote.privacyOn;
  try{
    remote.p2pDc.send(JSON.stringify({type:'privacy', enabled: next}));
    remote.privacyOn = next;
    remoteSyncPrivacyUi();
    toast(next ? '已开启被控隐私屏（断线自动恢复）' : '已关闭被控隐私屏');
  }catch(_){
    toast('隐私屏指令发送失败');
  }
  remoteFocusVideo();
}
function remoteSendClipboard(overrideText){
  if(remoteInputBlocked()){ toast('观看模式禁止向远端发送剪贴板'); return; }
  if(!remote || !remote.p2pActive || !remote.p2pDc || remote.p2pDc.readyState !== 'open'){
    toast('请先建立 P2P 直连'); return;
  }
  const ta = $('ccClipText');
  const text = overrideText !== undefined ? String(overrideText) : (ta ? ta.value : '');
  if(!text){ toast('没有可发送的文本'); return; }
  try{
    remote.p2pDc.send(JSON.stringify({type:'clipboard', text}));
    toast('已发送到远端剪贴板（'+text.length+' 字）');
  }catch(_){
    toast('剪贴板发送失败');
  }
  remoteFocusVideo();
}
async function remotePasteLocalClipboard(){
  if(remoteInputBlocked()){ toast('观看模式禁止向远端发送剪贴板'); return; }
  try{
    const text = await navigator.clipboard.readText();
    const ta = $('ccClipText'); if(ta) ta.value = text;
    remoteSendClipboard(text);
  }catch(_){
    toast('浏览器阻止读取剪贴板，请在输入框中手动 Ctrl+V');
  }
}
setTimeout(remoteSyncCcUi, 0);
// presentedFrames (renderFps) can sit at 0 while frames are decoding
// fine: requestVideoFrameCallback does not fire for a hidden/offscreen
// pane, and some browsers stall it after a track swap. Trusting a 0
// renderFps made the HUD scream 0fps on a healthy stream (lenovo
// 2026-12-24, sender at 13fps). Fall back to decodeFps in that case;
// a real stall has both at ~0.
function remoteEffectiveFps(sample){
  const render = sample?.renderFps, decode = sample?.decodeFps;
  if(Number.isFinite(render) && render > 0.5) return render;
  if(Number.isFinite(decode) && decode > 0.5) return decode;
  if(Number.isFinite(render)) return render;
  return Number.isFinite(decode) ? decode : null;
}
// Idle flips off the moment input lands, but decode/render fps need a
// sample window to climb back from ~0; without a grace window the HUD
// flashes 0fps on a static screen right after power_save_idle ends
// (lenovo 2026-12-24 diag: idle event at :20, decode 0 at :36).
function remoteStillScreen(remote, effFps, now){
  if(effFps > 0.5) return false;
  if(remote?.idle) return true;
  const last = remote?.lastIdleAt;
  return Number.isFinite(last) && now - last < 15000;
}
function remoteHudVisible(){
  const hud = $('remoteHud');
  if(hud) hud.style.display = remoteHudOn ? '' : 'none';
}
function remoteHudUpdate(){
  const hud = $('remoteHud'); if(!hud || !remote) return;
  const m = remote.videoMetrics;
  const chan = m?.route === 'p2p' ? 'P2P 直连' :
    (m?.route === 'whep' ? '中继播放（WHEP）' : '等待画面');
  const format = (value, digits=0) => Number.isFinite(value) ? value.toFixed(digits) : '未知';
  const unit = (value, suffix, digits=0) =>
    Number.isFinite(value) ? format(value, digits)+suffix : '未知';
  const lag = m?.sample?.lagMs;
  const lagCls = lag == null ? '' : (lag < 60 ? 'lag-ok' : (lag < 120 ? 'lag-warn' : 'lag-bad'));
  const row = (k,v,cls)=>'<div class="hud-row"><span class="hud-k">'+k+
    '</span><span'+(cls?' class="'+cls+'"':'')+'>'+v+'</span></div>';
  const sample = m?.sample;
  const target = remote.manualTarget || remote;
  const watchBadge = remoteInputBlocked() ? ' <span class="hud-watch">· 观看</span>' : '';
  const shortWatch = remoteInputBlocked() ? '·看' : '';
  const idleBadge = m?.route === 'p2p' && remote.idle ? ' · 节能' : '';
  const congestedBadge = remote.autoQos === false && remote.manualCongested
    ? ' <span class="hud-warn">· 网络吃紧</span>' : '';
  const rtt = m?.route === 'p2p' && remote.rttMs != null
    ? row('往返 RTT', unit(remote.rttMs, ' ms')) : '';
  const capEnc = m?.route === 'p2p' && remote.capture_ms != null && remote.encode_ms != null
    ? row('采/编', format(remote.capture_ms)+' / '+unit(remote.encode_ms, ' ms')) : '';
  const dpr = (typeof window !== 'undefined' && Number(window.devicePixelRatio)) || 1;
  const dispScale = remoteComputeDisplayScale($('remoteVideo'), dpr);
  const scaleTag = Number.isFinite(dispScale)
    ? ((dispScale >= 0.98 && dispScale <= 1.02) ? ' (1:1)' : (' ('+dispScale.toFixed(2)+'×)'))
    : '';
  const shortChan = m?.route === 'p2p' ? 'P2P' :
    (m?.route === 'whep' ? '中继' : '等待');
  // Static screens legitimately emit ~0 fps (streamer stops sending
  // unchanged frames); label that 静止 instead of alarming 0fps.
  // 0fps without idle means frames stopped while motion was expected.
  const effFps = remoteEffectiveFps(sample);
  const stillScreen = m?.route === 'p2p' &&
    remoteStillScreen(remote, effFps, Date.now());
  const shortFps = stillScreen ? '静止' :
    (Number.isFinite(effFps) ? format(effFps, 0)+'fps' :
    (Number.isFinite(target.fps) ? format(target.fps, 0)+'fps' : '--'));
  const shortRtt = m?.route === 'p2p' && Number.isFinite(remote.rttMs)
    ? ' · '+format(remote.rttMs, 0)+'ms' : '';
  hud.innerHTML =
    '<div class="hud-compact"><span class="hud-dot"></span>'+
      '<span>'+shortChan+shortWatch+(idleBadge ? '·节' : '')+'</span>'+
      '<span>· '+shortFps+shortRtt+'</span>'+
      '<span class="hud-caret">▾</span></div>'+
    '<div class="hud-detail">'+
    '<div class="hud-chan"><span class="hud-chan-l"><span class="hud-dot"></span>'+chan+watchBadge+idleBadge+congestedBadge+'</span><span class="hud-caret">▴</span></div>'+
    row(remote.autoQos === false ? '锁档请求' : '目标',
        unit(target.fps, ' fps')+' / '+unit(Number.isFinite(target.bitrate_kbps) ?
        target.bitrate_kbps / 1000 : null, ' Mbps', 2))+
    row('实收', unit(sample?.mbps, ' Mbps', 2))+
    row('解码 / 呈现 FPS', format(sample?.decodeFps, 1)+' / '+format(sample?.renderFps, 1))+
    row('播放缓冲', unit(lag, ' ms'), lagCls)+
    row('卡顿（本窗）', unit(sample?.freezes, ' 次')+' / '+unit(sample?.freezeMs, ' ms'))+
    rtt+capEnc+
    row('分辨率', format(remote.stream_w)+'×'+format(remote.stream_h)+scaleTag)+
    '</div>';
  if(hud.classList && typeof hud.classList.toggle === 'function'){
    hud.classList.toggle('is-collapsed', !!(typeof remoteHudLayout !== 'undefined' && remoteHudLayout.collapsed));
  }
  hud.classList.remove('hidden');
  remoteHudVisible();
  if(typeof remotePositionOverlay === 'function' && typeof remoteHudLayout !== 'undefined'){
    remotePositionOverlay(hud, remoteHudLayout);
  }
  remoteRenderDiagUi();
}
function remoteTierTxt(t){
  return '画质档位 '+(t.tier??0)+'：'+(t.stream_w||'?')+'×'+
    (t.stream_h||'?')+' · '+(t.fps||'?')+' 帧 · '+
    ((t.bitrate_kbps||0)/1000)+' Mbps';
}

// ---- 断线自恢复：退避、大白话原因、会话状态快照/恢复 ----
// 指数退避 + ±25% 抖动 + 上限，避免多端/多任务同时重试把网关打满。
function remoteBackoffDelay(attempt, base = 500, cap = 30000){
  const n = Math.max(0, Math.floor(attempt) || 0);
  const exp = Math.min(cap, base * Math.pow(2, n));
  return Math.min(cap, Math.round(exp * (0.75 + Math.random() * 0.5)));
}
// 把技术错误翻译成用户能看懂的原因 + 下一步，不堆术语。
function remotePlainReason(err){
  const msg = String((err && err.message) || err || '');
  if(/会话不存在|已过期|HTTP 404|status 404|\b404\b/.test(msg))
    return '这次连接已经过期了（电脑可能重启过推流），请断开后重新连接';
  if(/HTTP 401|HTTP 403|\b401\b|\b403\b|登录/.test(msg))
    return '登录状态过期了，请重新登录后台后再连接';
  if(/设备离线|电脑离线|HTTP 409|\b409\b/.test(msg))
    return '电脑好像离线了（关机、睡眠或断网），它上线后会自动恢复，也可以检查电脑电源和网络';
  if(/HTTP 502|HTTP 503|\b502\b|\b503\b/.test(msg))
    return '网关暂时联系不上电脑，正在自动重试';
  if(/Failed to fetch|NetworkError|network|fetch/i.test(msg))
    return '你这边的网络好像断了，恢复后会自动重连';
  if(/timeout|timed out|超时/i.test(msg))
    return '等电脑回应超时了，可能是网络太慢或电脑正忙，正在自动重试';
  if(/ice|ICE|直连/.test(msg))
    return '直连通道没打通（可能是网络限制了 UDP），画面先走中继，正在重试直连';
  return '连接暂时中断，正在自动重试';
}
// 断线瞬间拍快照：重连后按快照恢复，用户不用重新设置一遍。
function remoteSnapshotSession(cur){
  if(!cur) return null;
  return {
    mode: cur.mode || remoteGetMode(),
    monitorIndex: Number.isInteger(cur.monitorIndex) ? cur.monitorIndex : 0,
    privacyOn: !!cur.privacyOn,
    audioOn: !!remoteAudioOn,
    kbOpen: !!remoteKbOpen,
    autoQos: cur.autoQos,
    manualTarget: cur.manualTarget ? {...cur.manualTarget} : null,
    powerSave: !!remotePowerSave,
  };
}
// P2P 通道恢复后把会话状态推回被控端。只用现有 DataChannel 消息类型，
// 不改协议。观看模式下绝不恢复隐私屏/键盘等操控类状态。
function remoteRestoreSessionState(cur){
  const dc = cur && cur.p2pDc;
  if(!cur || !dc || dc.readyState !== 'open') return false;
  const snap = {...(cur.sessionSnapshot || {}),
    monitorIndex: Number.isInteger(cur.monitorIndex) ? cur.monitorIndex : 0,
    privacyOn: !!cur.privacyOn, audioOn: !!remoteAudioOn,
    kbOpen: !!remoteKbOpen, powerSave: !!remotePowerSave};
  const send = obj => { try{ dc.send(JSON.stringify(obj)); }catch(_){} };
  if(snap.monitorIndex > 0) send({type:'monitor', index:snap.monitorIndex});
  if(cur.autoQos === false && cur.manualTarget){
    send({type:'config', auto_qos:false,
      bitrate_kbps:cur.manualTarget.bitrate_kbps, fps:cur.manualTarget.fps,
      max_width:Number.isFinite(remotePrefs.maxWidth) ? remotePrefs.maxWidth : undefined});
  }else{
    remoteApplySavedPrefsOnConnect(cur);
  }
  send({type:'config', power_save: snap.powerSave});
  if(snap.audioOn) send({type:'audio', enabled:true});
  if(snap.privacyOn && cur.mode !== 'watch' && cur.modeConfirmed !== false){
    send({type:'privacy', enabled:true});
    cur.privacyOn = true;
    remoteSyncPrivacyUi();
  }
  remoteSendMacModMap(true);
  remoteSyncCcUi();
  if(snap.kbOpen && cur.mode !== 'watch' && cur.modeConfirmed !== false && !remoteKbOpen){
    const bar = remoteEnsureKbUi();
    if(bar){ remoteKbOpen = true; bar.classList.remove('hidden'); }
  }
  return true;
}
// 服务端会话是 mode/capability 的唯一事实源（任务7）。没有带有限
// mode_version 的服务端确认前，输入一律 fail-closed 只读，无论字段是
// 全缺失、只有 mode、还是 mode 无效；前端 mode 只保留意图/界面状态。
// 收到有效 mode+mode_version 后才按服务端 mode 放开（control 放开、
// watch 只读），version 单调递增、旧响应不得覆盖即时切换。
// 合并顺序：任务7（服务端 mode/mode_version）应先于任务6合入，否则
// 旧服务端无字段会让 control 一直未确认只读，这是 fail-closed 的代价。
function remoteApplyServerMode(cur, mode, version){
  if(!cur || remote !== cur) return false;
  const hasVersion = Number.isFinite(version);
  if(hasVersion && version <= (cur.modeVersion ?? -1)) return false;
  const syncUi = ()=>{
    remoteSyncCcUi();
    if(typeof paneSyncMobileUi === 'function') paneSyncMobileUi();
  };
  const failClosed = (forceWatchMode)=>{
    const wasConfirmed = cur.modeConfirmed !== false;
    const prevMode = cur.mode;
    // 先释放已按下状态（释放事件走安全释放队列），再关门控。
    remoteReleaseActiveInputs();
    cur.modeConfirmed = false;
    if(forceWatchMode){ cur.mode = 'watch'; remoteMode = 'watch'; }
    syncUi();
    if(wasConfirmed || prevMode !== cur.mode)
      remoteStatus('暂时确认不了当前权限，已先按只读处理；服务端确认后再放开操控');
    return true;
  };
  if(mode === undefined && version === undefined){
    // 全缺失：保留 control 意图展示，但未确认期间禁止输入并释放按下状态。
    if(cur.modeConfirmed === false &&
       !(cur.heldKeys && cur.heldKeys.size) &&
       !(cur.heldButtons && cur.heldButtons.size)) return false;
    return failClosed(false);
  }
  if(!hasVersion){
    // 只有 mode、没有 version：无法确认 capability 新旧与来源。
    if(mode === 'watch'){
      const changed = cur.mode !== 'watch' || cur.modeConfirmed !== false;
      remoteReleaseActiveInputs();
      cur.mode = 'watch'; remoteMode = 'watch';
      cur.modeConfirmed = false;
      syncUi();
      if(changed) remoteStatus(remoteConnectedStatusText(cur));
      return true;
    }
    return failClosed(true);
  }
  cur.modeVersion = version;
  if(mode !== 'watch' && mode !== 'control'){
    return failClosed(true);
  }
  const wasUnconfirmed = cur.modeConfirmed === false;
  const prevMode = cur.mode;
  if(mode === 'watch') remoteReleaseActiveInputs();
  cur.mode = mode; remoteMode = mode;
  cur.modeConfirmed = true;
  syncUi();
  if(mode === 'control'){
    remoteSendMacModMap(true);
    const w = $('remoteWrap');
    if(w && remoteIsFullscreen()) remoteLockKeys();
  }
  if(prevMode !== mode || wasUnconfirmed){
    remoteStatus(remoteConnectedStatusText(cur));
    paneEmit('mode-changed', {mode: mode, modeVersion: version, host: cur.host || paneHost || ''});
  }
  return true;
}
// (Re)negotiate WHEP playback only. The control session (session_id,
// input queue, status polling) is untouched, so mouse/keyboard keep
// working while the picture reconnects. Needed because a tier change
// restarts ffmpeg at a new resolution/fps and the old decoder freezes
// on the last frame instead of picking up the new stream.
async function remoteConnectWhep(reason){
  if(paneDestroyed || !remote || remote.reconnecting) return;
  const cur = remote;
  const gen = cur.gen;
  const sid = cur.session_id;
  // Capture this session's WHEP endpoint/credentials up front: reading
  // remote.whep_url after an await could pick up a NEW session's URL and
  // post this pc's offer to it if the pane switched sessions meanwhile.
  const whepUrl = cur.whep_url;
  const viewUser = cur.view_user, viewKey = cur.view_key;
  cur.reconnecting = true;
  cur.lastReconnect = Date.now();
  if(reason) remoteStatus(reason + (remoteInputBlocked() ? '，正在重新连接画面…' : '，正在重新连接画面…（操控不受影响）'));
  const old = cur.pc;
  const pc = new RTCPeerConnection();
  cur.pc = pc;
  remoteVideoMetrics(cur);
  // Stale = pane destroyed, session object replaced, generation/session
  // moved on, or this pc superseded. Checked before AND after every
  // await below (createOffer/setLocalDescription/ICE gather/fetch/
  // r.text()/setRemoteDescription), in particular right before fetch so
  // a late offer is never posted, and right before applying the answer.
  const whepStale = () => paneDestroyed || remote !== cur ||
    cur.gen !== gen || cur.session_id !== sid || cur.pc !== pc;
  const abortWhep = () => {
    // Late/expired attempt: close the pc and stop any tracks it already
    // delivered. The server session itself is stopped by the existing
    // destroy/remoteStop/remoteStart-stale paths, not duplicated here.
    try{ pc.close(); }catch(e){}
    if(cur.whepPeer === pc){
      const stream = cur.whepStream;
      cur.whepStream = null; cur.whepPeer = null;
      try{
        const v = $('remoteVideo');
        if(v && stream && v.srcObject === stream) v.srcObject = null;
      }catch(e){}
      try{
        const tracks = (stream && typeof stream.getTracks === 'function')
          ? stream.getTracks() : [];
        for(const track of tracks){ try{ track.stop(); }catch(e){} }
      }catch(e){}
    }
    if(cur.pc === pc) cur.pc = null;
  };
  const abortIfStale = () => {
    if(!whepStale()) return false;
    abortWhep();
    return true;
  };
  pc.addTransceiver('video', {direction:'recvonly'});
  pc.ontrack = ev=>{ try{ ev.receiver.jitterBufferTarget = 0; }catch(e){}
    try{ ev.receiver.playoutDelayHint = 0; }catch(e){}
    if(whepStale()){
      // Explicitly stop the late track instead of just ignoring it,
      // so the decoder/transport resources behind it are released.
      try{ if(ev.track) ev.track.stop(); }catch(e){}
      return;
    }
    cur.whepStream = ev.streams[0] || new MediaStream([ev.track]);
    cur.whepPeer = pc;
    if(cur.p2pActive) return;
    const v = $('remoteVideo');
    v.srcObject = cur.whepStream;
    remoteVideoMetrics(cur);
    v.play().catch(()=>{});
    remoteMarkFrame();
  };
  pc.onconnectionstatechange = ()=>{
    if(whepStale() || cur.p2pActive) return;
    if(pc.connectionState==='failed' ||
       pc.connectionState==='disconnected')
      remoteReconnectSoon('画面连接断了');
  };
  try{
    if(abortIfStale()) return;
    const offer = await pc.createOffer();
    if(abortIfStale()) return;
    await pc.setLocalDescription(offer);
    if(abortIfStale()) return;
    await new Promise(res=>{
      if(pc.iceGatheringState==='complete') return res();
      pc.onicegatheringstatechange = ()=>{
        if(pc.iceGatheringState==='complete') res(); };
      setTimeout(res, 800);
    });
    if(abortIfStale()) return;
    const r = await fetch(whepUrl, {method:'POST',
      headers:{'Content-Type':'application/sdp',
        'Authorization':'Basic '+btoa(viewUser+':'+viewKey)},
      body: pc.localDescription.sdp});
    if(abortIfStale()) return;
    if(!r.ok) throw new Error('播放连接失败 HTTP '+r.status+
      '（反代 /remote/ 或 UDP/TCP 8189 可能没通）');
    const answerSdp = await r.text();
    if(abortIfStale()) return;
    await pc.setRemoteDescription({type:'answer', sdp: answerSdp});
    if(abortIfStale()) return;
    if(old && old !== pc){ try{ old.close(); }catch(e){} }
    remoteMarkFrame();
    const wasFailing = (cur.failCount || 0) > 0;
    cur.failSince = 0; cur.failCount = 0; cur.lastWhepError = null;
    if(wasFailing){ toast('画面已恢复'); paneEmit('recovered', {via: 'whep', host: paneHost || ''}); }
    if(cur.noticeCode !== 'secure_desktop_unavailable'){
      cur.noticeCode = null; cur.noticeAt = 0; cur.noticeFrames = 0;
    }
    remoteStatus(remoteConnectedStatusText(cur));
  }catch(e){
    if(whepStale()){
      abortWhep();
    }else{
      // Transient 404 while ffmpeg restarts between tiers is normal:
      // retry silently at first, then explain in plain words with the
      // retry count and next delay. Backoff grows to a 15s cap.
      if(!cur.failSince) cur.failSince = Date.now();
      cur.failCount = (cur.failCount||0)+1;
      cur.lastWhepError = e;
      const backoff = remoteBackoffDelay(cur.failCount-1, 250, 15000);
      if(Date.now()-cur.failSince > 5000 || cur.failCount >= 3){
        const why = /HTTP 404/.test(String(e && e.message || e))
          ? '电脑推流正在重启或还没准备好'
          : remotePlainReason(e);
        remoteStatus('画面暂时连不上：'+why+'（第 '+cur.failCount+
          ' 次重试，约 '+Math.max(1, Math.round(backoff/1000))+' 秒后再试'+
          (remoteInputBlocked() ? '）' : '，操控不受影响）'));
      }
      clearTimeout(cur.reconnectTimer);
      cur.reconnectTimer = setTimeout(()=>{
        if(!paneDestroyed && remote === cur && cur.gen===gen &&
           cur.session_id===sid) remoteConnectWhep('');
      }, backoff);
    }
  }finally{
    if(remote === cur && cur.gen === gen && cur.session_id === sid)
      cur.reconnecting = false;
  }
}
// Debounced reconnect with cooldown so a flapping stream cannot spin
// a tight reconnect loop.
function remoteReconnectSoon(reason, force){
  if(paneDestroyed || !remote || remote.reconnecting || remote.p2pActive) return;
  const wait = force ? 0 :
    Math.max(0, 3000 - (Date.now()-(remote.lastReconnect||0)));
  const cur = remote, gen = cur.gen;
  clearTimeout(remote.reconnectTimer);
  remote.reconnectTimer = setTimeout(()=>{
    if(remote === cur && cur.gen === gen) remoteConnectWhep(reason);
  }, wait);
}
function remoteMarkFrame(){
  if(!remote) return;
  remote.lastFrameAt = Date.now();
  remote.lastVideoTime = $('remoteVideo').currentTime;
}
function remoteWatchVideoFrames(cur, video){
  if(!video?.requestVideoFrameCallback) return;
  const binding = remoteVideoMetrics(cur);
  cur.videoFrameCallback = video.requestVideoFrameCallback((_, frame)=>{
    if(remote !== cur) return;
    // The first callback across a track swap may still describe the old stream.
    if(binding && remoteVideoMetrics(cur) === binding){
      if(Number.isFinite(frame?.presentedFrames)) binding.render = {presented:frame.presentedFrames};
      const frameTs = Number.isFinite(frame?.presentationTime) ? frame.presentationTime :
                      (Number.isFinite(frame?.expectedDisplayTime) ? frame.expectedDisplayTime : performance.now());
      remoteRecordRenderInterval(binding, frameTs, (cur.manualTarget || cur)?.fps, frame?.receiveTime);
      remoteMarkFrame();
      if((cur.noticeCode === 'secure_desktop' || cur.noticeCode === 'display_asleep' ||
          cur.noticeCode === 'secure_desktop_unavailable') &&
         Date.now() - (cur.noticeAt || 0) >= 500){
        cur.noticeFrames = (cur.noticeFrames || 0) + 1;
        if(cur.noticeFrames >= 2) remoteClearSecureNotice();
      }
    }
    remoteWatchVideoFrames(cur, video);
  });
}
function remoteClearSecureNotice(){
  // 锁屏与屏幕睡眠两类提示都需要在画面恢复后自动消失
  if(!remote || (remote.noticeCode !== 'secure_desktop' &&
                 remote.noticeCode !== 'display_asleep' &&
                 remote.noticeCode !== 'secure_desktop_unavailable')) return;
  remote.noticeCode = null;
  remote.noticeAt = 0;
  remote.noticeFrames = 0;
  remoteStatus(remoteConnectedStatusText(remote));
}
// Stall watchdog: if no new frame arrives for a few seconds while we
// believe we are connected, the decoder is frozen -- reconnect WHEP.
function remoteWatchStall(){
  if(!remote || remote.reconnecting || remoteVideoMetrics(remote)?.route !== 'whep') return;
  if(document.hidden || remote.noticeCode === 'secure_desktop' ||
     remote.noticeCode === 'display_asleep' ||
     remote.noticeCode === 'secure_desktop_unavailable') return;
  const v = $('remoteVideo');
  if(v.paused || v.ended) return;
  if(v.currentTime !== remote.lastVideoTime) remoteMarkFrame();
  else if(remote.lastFrameAt &&
          Date.now()-remote.lastFrameAt > 2500){
    remoteFeedback('stall', Date.now()-remote.lastFrameAt);
    remoteReconnectSoon('画面卡住了');
  }
}
// Bind measurements to the stream actually assigned to the video element.
function remoteVideoMetrics(cur){
  const video = $('remoteVideo');
  const stream = video?.srcObject;
  const route = stream && stream === cur.p2pStream && cur.p2pPeer === cur.p2pPc ? 'p2p' :
    (stream && stream === cur.whepStream && cur.whepPeer === cur.pc ? 'whep' : null);
  const peer = route === 'p2p' ? cur.p2pPc : route === 'whep' ? cur.pc : null;
  const track = stream?.getVideoTracks?.()[0];
  const old = cur.videoMetrics;
  if(!peer || !track || track.readyState === 'ended' ||
     peer.connectionState === 'failed' || peer.connectionState === 'closed'){
    if(old){ cur.videoMetrics = null; remoteHudUpdate(); }
    return null;
  }
  if(old?.peer === peer && old.video === video && old.stream === stream && old.track === track)
    return old;
  cur.videoMetrics = {peer, video, stream, track, route, lagBad:0};
  remoteHudUpdate();
  return cur.videoMetrics;
}
function remoteInboundVideo(stats, track, receiverScoped){
  const rows = [];
  stats.forEach(r=>{
    if(r.type === 'inbound-rtp' && (r.kind || r.mediaType) === 'video') rows.push(r);
  });
  const matches = rows.filter(r=>r.trackIdentifier && r.trackIdentifier === track.id);
  if(matches.length === 1) return matches[0];
  if(matches.length || rows.length !== 1) return null;
  return receiverScoped || !rows[0].trackIdentifier ? rows[0] : null;
}
function remoteCounterDelta(next, prev, key){
  const a = next?.[key], b = prev?.[key];
  return Number.isFinite(a) && Number.isFinite(b) && a >= b && b >= 0 ? a-b : null;
}
function remoteVideoSample(m, report, now, codec){
  const curr = report ? { id:report.id, ssrc:report.ssrc,
    at:Number.isFinite(report.timestamp) ? report.timestamp : now,
    bytesReceived:report.bytesReceived, framesDecoded:report.framesDecoded,
    framesDropped:report.framesDropped,
    packetsLost:report.packetsLost, packetsReceived:report.packetsReceived,
    jitter:report.jitter,
    frameWidth:report.frameWidth, frameHeight:report.frameHeight,
    jitterBufferDelay:report.jitterBufferDelay, jitterBufferEmittedCount:report.jitterBufferEmittedCount,
    jitterBufferMinimumDelay:report.jitterBufferMinimumDelay,
    totalAssemblyTime:report.totalAssemblyTime,
    framesAssembledFromMultiplePackets:report.framesAssembledFromMultiplePackets,
    totalDecodeTime:report.totalDecodeTime,
    freezeCount:report.freezeCount, totalFreezesDuration:report.totalFreezesDuration } : null;
  const prev = m.rtp;
  m.rtp = curr;
  const render = m.render;
  const renderPrev = m.renderBaseline;
  m.renderBaseline = render ? {at:now, presented:render.presented} : null;
  const shown = remoteCounterDelta(render, renderPrev, 'presented');
  const renderFps = shown != null && now > renderPrev.at ? shown*1000/(now-renderPrev.at) : null;
  const sample = {
    renderFps,
    jitterMs: curr && Number.isFinite(curr.jitter) && curr.jitter >= 0 ? curr.jitter * 1000 : null,
    packetsLostTotal: curr && Number.isFinite(curr.packetsLost) && curr.packetsLost >= 0 ? curr.packetsLost : null,
    packetsReceivedTotal: curr && Number.isFinite(curr.packetsReceived) && curr.packetsReceived >= 0 ? curr.packetsReceived : null,
    frameWidth: curr && Number.isFinite(curr.frameWidth) && curr.frameWidth > 0 ? curr.frameWidth : null,
    frameHeight: curr && Number.isFinite(curr.frameHeight) && curr.frameHeight > 0 ? curr.frameHeight : null,
    codec: typeof codec === 'string' && codec ? codec : null,
  };
  if(!curr || !prev || curr.id !== prev.id || curr.ssrc !== prev.ssrc || curr.at <= prev.at) return sample;
  const delta = key=>remoteCounterDelta(curr, prev, key);
  // A reset in any supported cumulative counter invalidates this whole RTP window.
  if(['bytesReceived','framesDecoded','jitterBufferDelay','jitterBufferEmittedCount',
      'freezeCount','totalFreezesDuration'].some(k=>
        Number.isFinite(curr[k]) && Number.isFinite(prev[k]) && curr[k] < prev[k])) return sample;
  const elapsed = curr.at-prev.at, bytes = delta('bytesReceived'), decoded = delta('framesDecoded');
  const delay = delta('jitterBufferDelay'), emitted = delta('jitterBufferEmittedCount');
  const jbMinDelay = delta('jitterBufferMinimumDelay');
  const asmTime = delta('totalAssemblyTime'), asmCnt = delta('framesAssembledFromMultiplePackets');
  const decTime = delta('totalDecodeTime');
  const freezeDuration = delta('totalFreezesDuration');
  sample.mbps = bytes != null ? bytes*8/(elapsed*1000) : null;
  sample.decodeFps = decoded != null ? decoded*1000/elapsed : null;
  sample.lagMs = delay != null && emitted > 0 ? delay*1000/emitted : null;
  sample.jbMinMs = jbMinDelay != null && emitted > 0 ? jbMinDelay*1000/emitted : null;
  sample.assemblyMs = asmTime != null && asmCnt > 0 ? asmTime*1000/asmCnt : null;
  sample.decodeMs = decTime != null && decoded > 0 ? decTime*1000/decoded : null;
  sample.freezes = delta('freezeCount');
  sample.freezeMs = freezeDuration != null ? freezeDuration*1000 : null;
  sample.framesDropped = delta('framesDropped');
  const dLost = (Number.isFinite(curr.packetsLost) && Number.isFinite(prev.packetsLost) &&
                 curr.packetsLost >= prev.packetsLost && prev.packetsLost >= 0)
    ? (curr.packetsLost - prev.packetsLost) : null;
  const dRecv = delta('packetsReceived');
  sample.packetsLostDelta = dLost;
  sample.packetsReceivedDelta = dRecv;
  sample.lossPct = (dLost != null && dRecv != null && (dLost + dRecv) > 0)
    ? (dLost * 100 / (dLost + dRecv)) : null;
  return sample;
}
async function remoteFeedback(action, lagMs, m=remote?.videoMetrics){
  const cur = remote;
  if(!cur || !m || cur.autoQos === false || remoteVideoMetrics(cur) !== m) return;
  const now = Date.now();
  if(action === 'sample'){
    if(m.lastSample != null && now-m.lastSample < 1000) return;
    m.lastSample = now;
  }else{
    const cooldown = action==='downgrade' ? 3000 : 15000;
    if(m.lastFeedback != null && now-m.lastFeedback < cooldown) return;
    m.lastFeedback = now;
  }
  if(m.route === 'p2p' && cur.p2pDc && cur.p2pDc.readyState === 'open'){
    const rttMs = Number.isFinite(cur.rttMs) ? Math.round(cur.rttMs) : null;
    const rawLoss = m.sample?.lossPct;
    const lossPct = Number.isFinite(rawLoss) ? Math.round(rawLoss * 100) / 100 : null;
    if(rttMs != null || lossPct != null){
      try{ cur.p2pDc.send(JSON.stringify({type:'net_feedback', rtt_ms:rttMs, loss_pct:lossPct})); }catch(e){}
    }
  }
  try{ await api('/admin/api/remote/feedback',
    {session_id:cur.session_id, action, lag_ms:Math.round(lagMs)});
  }catch(e){}
}
// Stage 1: Adaptive jitter buffer target (ms) with hysteresis.
function remoteComputeJitterTargetMs(rttMs, jitterMs){
  const hasRtt = Number.isFinite(rttMs) && rttMs >= 0;
  const hasJit = Number.isFinite(jitterMs) && jitterMs >= 0;
  if(!hasRtt && !hasJit) return null;
  const rtt = hasRtt ? rttMs : 0;
  const jit = hasJit ? jitterMs : 0;
  // Hotfix 2026-12-29: non-zero targets made receiver buffer grow far
  // beyond target (213ms at target 40). Keep 0 on normal RTT links.
  if(rtt <= 80) return 0;
  if(rtt <= 150 && jit <= 35) return 20;
  return 40;
}
function remoteApplyJitterTarget(m, receiver, rttMs, jitterMs, nowMs){
  if(!m || !receiver) return null;
  const next = remoteComputeJitterTargetMs(rttMs, jitterMs);
  if(next == null) return m.jitterTargetMs ?? null;
  const prev = Number.isFinite(m.jitterTargetMs) ? m.jitterTargetMs : null;
  const lastAt = Number.isFinite(m.jitterTargetAt) ? m.jitterTargetAt : 0;
  if(prev != null){
    if(Math.abs(next - prev) < 15 || (nowMs - lastAt) < 4000){
      return prev;
    }
  }
  let applied = false;
  try{
    if('jitterBufferTarget' in receiver){
      receiver.jitterBufferTarget = next;
      applied = true;
    }
  }catch(_){}
  try{
    if('playoutDelayHint' in receiver){
      receiver.playoutDelayHint = next / 1000;
      applied = true;
    }
  }catch(_){}
  if(applied){
    m.jitterTargetMs = next;
    m.jitterTargetAt = nowMs;
  }
  return m.jitterTargetMs ?? null;
}
function remoteSanitizePacer(pacer){
  if(!pacer || typeof pacer !== 'object') return null;
  const mode = (pacer.mode === 'tx_pacer' || pacer.mode === 'str0m_bwe') ? pacer.mode : null;
  const bps = Number.isFinite(pacer.pacer_bps) && pacer.pacer_bps >= 0 ? Math.floor(pacer.pacer_bps) : null;
  const burst = Number.isFinite(pacer.pacer_burst_bytes) && pacer.pacer_burst_bytes >= 0 ? Math.floor(pacer.pacer_burst_bytes) : null;
  const pdMax = Number.isFinite(pacer.playout_max_ms) && pacer.playout_max_ms >= 0 ? Math.floor(pacer.playout_max_ms) : null;
  if(!mode && bps == null && burst == null && pdMax == null) return null;
  return { mode, pacer_bps: bps, pacer_burst_bytes: burst, playout_max_ms: pdMax };
}
function remoteSanitizeBwe(bwe){
  if(!bwe || typeof bwe !== 'object') return null;
  const est = Number.isFinite(bwe.estimated_bps) && bwe.estimated_bps >= 0 ? Math.floor(bwe.estimated_bps) : null;
  if(est == null) return null;
  return {
    estimated_bps: est,
    source: (bwe.source === 'twcc' || bwe.source === 'remb') ? bwe.source : 'unknown',
    can_probe: typeof bwe.can_probe === 'boolean' ? bwe.can_probe : null,
    pacer_bps: Number.isFinite(bwe.pacer_bps) && bwe.pacer_bps >= 0 ? Math.floor(bwe.pacer_bps) : null,
    pacer_burst_bytes: Number.isFinite(bwe.pacer_burst_bytes) && bwe.pacer_burst_bytes >= 0 ? Math.floor(bwe.pacer_burst_bytes) : null,
  };
}
async function remoteCheckLag(){
  const cur = remote;
  if(!cur) return;
  const m = remoteVideoMetrics(cur);
  if(!m) return;
  const now = performance.now();
  if(m.poll && now-m.poll.started < 3000) return;
  if(m.poll){ m.sample = null; m.rtp = null; m.renderBaseline = null; m.lagBad = 0; remoteHudUpdate(); }
  const epoch = cur.feedbackEpoch;
  const poll = {started:now};
  m.poll = poll;
  try{
    const receiver = m.peer.getReceivers?.().find(r=>r.track === m.track);
    const receiverScoped = typeof receiver?.getStats === 'function';
    const stats = await (receiverScoped ? receiver.getStats() : m.peer.getStats());
    if(remote !== cur || remoteVideoMetrics(cur) !== m || m.poll !== poll) return;
    const report = remoteInboundVideo(stats, m.track, receiverScoped);
    let codec = null;
    if(report && report.codecId && typeof stats?.get === 'function'){
      const codecRow = stats.get(report.codecId);
      if(codecRow && typeof codecRow.mimeType === 'string') codec = codecRow.mimeType;
    }
    const sample = remoteVideoSample(m, report, performance.now(), codec);
    m.sample = sample;
    if(m.route === 'p2p' && receiver){
      remoteApplyJitterTarget(m, receiver, cur.rttMs, sample.jitterMs, Date.now());
    }
    remoteHudUpdate();
    const lagMs = sample.lagMs;
    if(!Number.isFinite(lagMs) || cur.feedbackEpoch !== epoch ||
       document.hidden || m.video.paused || m.video.ended ||
       cur.noticeCode === 'secure_desktop' || cur.noticeCode === 'display_asleep' ||
       cur.noticeCode === 'secure_desktop_unavailable'){
      m.lagBad = 0;
      m.manualLagBad = 0;
      return;
    }
    if(cur.autoQos === false){
      // Manual lock: never silently downgrade, but honestly warn when link cannot sustain preset.
      m.lagBad = 0;
      const congested = lagMs > 120 || (Number.isFinite(sample.freezes) && sample.freezes >= 2);
      if(congested){
        m.manualLagBad = (m.manualLagBad || 0) + 1;
        if(m.manualLagBad >= 3){
          if(!cur.manualCongested){
            cur.manualCongested = true;
            remoteRecordDiagEvent(cur, 'manual_congested', '手动锁档下网络吃紧（缓冲 '+Math.round(lagMs)+' ms，未自动降档）');
            remoteHudUpdate();
          }
          const tNow = Date.now();
          if(!m.lastManualWarn || tNow - m.lastManualWarn >= 30000){
            m.lastManualWarn = tNow;
            toast('当前锁档画质超出网络承载（缓冲 ' + Math.round(lagMs) + ' ms），可降低画质或点「恢复自动画质」');
          }
        }
      }else if(lagMs < 80 && (!Number.isFinite(sample.freezes) || sample.freezes === 0)){
        m.manualLagBad = 0;
        if(cur.manualCongested){
          cur.manualCongested = false;
          remoteHudUpdate();
        }
      }
      return;
    }
    // Single-layer QoS counting (Stage 1 fix2): frontend reports every sample
    // (throttled at 1s) with real RTT/loss via net_feedback; streamer Qos owns
    // the sole bad_streak / loss downgrade decision to avoid 3x3 double-counting.
    const lossPct = Number.isFinite(sample.lossPct) ? sample.lossPct : 0;
    if(lossPct >= 5){
      remoteRecordDiagEvent(cur, 'packet_loss', '丢包偏高（'+lossPct.toFixed(1)+'%），已上报自动 QoS');
    }else if(lagMs > 80){
      m.lagBad = (m.lagBad || 0) + 1;
      if(m.lagBad === 3){
        remoteRecordDiagEvent(cur, 'auto_qos_lag', '持续缓冲偏高（'+Math.round(lagMs)+' ms），已上报自动 QoS');
      }
    }else{
      m.lagBad = 0;
    }
    remoteFeedback('sample', lagMs, m);
  }catch(e){
    if(remote === cur && remoteVideoMetrics(cur) === m && m.poll === poll){
      m.sample = remoteVideoSample(m, null, performance.now());
      m.lagBad = 0;
      remoteHudUpdate();
    }
  }finally{
    if(m.poll === poll) m.poll = null;
  }
}
function remoteEncoderTxt(enc){
  if(!enc) return '';
  if(enc.startsWith('native:vram:')) return '原生硬编（显卡零拷贝）';
  if(enc.startsWith('native:hwram:')) return '原生硬编';
  if(enc==='h264_qsv') return 'Intel 硬编（兼容模式）';
  if(enc==='h264_nvenc') return 'NVIDIA 硬编（兼容模式）';
  if(enc==='libx264') return '软件编码（兼容模式）';
  return enc;
}
async function remoteStart(mode = 'control', opts = {}){
  if(paneDestroyed) return; // destroyed pane must not revive
  const targetMode = (mode === 'watch') ? 'watch' : 'control';
  const host = (opts && opts.host) || ($('remoteHost') ? $('remoteHost').value : '') || paneHost || '';
  if(!remoteHostKey(host)){ toast('先选一台电脑'); return; }
  if(!(opts && opts.force) && paneIsOwnHost(host)){
    if(remoteGetMode() === targetMode){
      toast(targetMode === 'watch' ? '当前已在观看模式' : '当前已在操控模式');
      return;
    }
    remoteSetMode(targetMode);
    return;
  }
  // Same-host guard at connect time, not only at manager.add(): the
  // host may have been empty at add() and chosen later, or changed to
  // a host another pane already claims. Reject before touching this
  // pane's existing session or host intent, and never create a session.
  // Restarting this pane's own live session on the same host is exempt.
  if(!paneIsOwnHost(host) && paneDuplicateHost(host)){
    toast('这台电脑已在另一个窗格打开，不能重复连接');
    remoteStatus('连接被拒绝：这台电脑已在另一个窗格打开（同 host 不允许双开）');
    throw paneDuplicateHostError(host);
  }
  const prevPaneHost = paneHost;
  paneHost = host;
  const attempt = ++remoteStartSeq;
  const isStale = () => paneDestroyed || attempt !== remoteStartSeq;
  await remoteStop(true, {keepAttempt: true});
  if(isStale()) return;
  remoteStarting = true;
  remoteMode = targetMode;
  remoteSyncCcUi();
  if(typeof paneSyncMobileUi === 'function') paneSyncMobileUi();
  remoteStatus(targetMode === 'watch'
    ? '正在以观看模式连接电脑…（如需更新组件会显示下载进度）'
    : '正在让电脑开始推流…（如需更新组件会显示下载进度）');
  const fmtBytes = b => (b/1048576).toFixed(1)+' MB';
  const fmtSpeed = bps => bps>=1048576 ? (bps/1048576).toFixed(1)+' MB/s' : Math.round(bps/1024)+' KB/s';
  let startDone = false;
  const progTimer = setInterval(async ()=>{
    if(startDone || isStale()){ clearInterval(progTimer); return; }
    try{
      const p = await api('/admin/api/remote/progress', {host});
      if(startDone || isStale() || paneDestroyed || !p || !p.phase || p.phase==='idle') return;
      const ver = p.version ? ' v'+p.version : '';
      const fn = p.file || '推流组件';
      if(p.phase==='downloading'){
        if(p.pct>=0 && p.total>0){
          remoteStatus(`正在下载 ${fn}${ver}：${p.pct}%（${fmtBytes(p.bytes)} / ${fmtBytes(p.total)}，${fmtSpeed(p.speed_bps)}）`);
        }else{
          remoteStatus(`正在下载 ${fn}${ver}：${fmtBytes(p.bytes)}（${fmtSpeed(p.speed_bps)}）`);
        }
      }else if(p.phase==='verifying'){
        remoteStatus(`正在校验 ${fn}${ver} SHA256…`);
      }else if(p.phase==='starting'){
        remoteStatus(`正在启动原生推流 ${fn}${ver}…`);
      }else if(p.phase==='checking'){
        remoteStatus(`正在检查 ${fn} 版本…`);
      }
    }catch(e){}
  }, 600);
  let s;
  // Every start carries this cell's stable pane_id: reopening the
  // same cell replaces its own orphaned session, while a device owned
  // by another pane comes back as 409 device_conflict. If that owner
  // is not live in this page (orphan: closed tab, old layout, or a
  // pane that exists but never connected), retry once with
  // replace=true to take the old connection over instead of leaving
  // the user stuck with "已在另一个窗格中打开" and no such pane.
  try{
   for(let replaceTry = 0; ; replaceTry++){
    try{
      const body = {host, mode: targetMode, pane_id: paneGatewayId};
      if(replaceTry) body.replace = true;
      s = await api('/admin/api/remote/start', body);
      if(replaceTry) toast('已接管这台电脑的旧连接');
      break;
    }catch(e){
    if(isStale()) return;
    const msg = String(e && e.message || e);
    const conflict = paneStartConflictInfo(e);
    if(conflict && conflict.code === 'device_conflict' &&
       replaceTry === 0 && !paneLiveConflictOwner(conflict, host)){
      remoteStatus('这台电脑留着一个旧连接，正在接管…');
      continue;
    }
    if(conflict){
      // 409: this pane created no session; restore host intent and
      // never auto-replace the other pane's session.
      paneHost = prevPaneHost;
      remoteMode = targetMode;
      remoteSyncCcUi();
      if(typeof paneSyncMobileUi === 'function') paneSyncMobileUi();
      if(conflict.code === 'session_limit'){
        const limit = conflict.session_limit || 16;
        toast('已达 ' + limit + ' 格上限，先关掉一格再开');
        remoteStatus('连接被拒绝：同时打开的窗格已达 ' + limit +
          ' 格上限，先关掉一格再开新连接');
        paneEmit('session-limit', {host: host, limit: Number(limit) || 16});
        return {ok: false, code: 'session_limit',
          session_limit: conflict.session_limit};
      }
      const liveOwner = paneLiveConflictOwner(conflict, host);
      const focused = !!liveOwner && paneFocusConflictPane(
        conflict.existing_pane_id, {
        host: host,
        existing_session_id: conflict.existing_session_id,
        existing_pane_id: conflict.existing_pane_id,
      });
      if(focused){
        toast('这台电脑已在另一个窗格打开，已为你切到原窗格');
        remoteStatus('连接被拒绝：这台电脑已在另一个窗格打开，已切到原窗格（本格未连接）');
      }else{
        toast('这台电脑已在另一个窗格打开，不能重复连接');
        remoteStatus('连接被拒绝：这台电脑已被另一个窗格占用' +
          (conflict.existing_pane_id
            ? '（原窗格 ' + conflict.existing_pane_id + '）'
            : '') +
          '，请先在原处断开再连接，本格未连接');
      }
      paneEmit('device-conflict', {host: host,
        existingPaneId: conflict.existing_pane_id || '',
        existingSessionId: conflict.existing_session_id || '',
        focusedExisting: focused});
      return {ok: false, code: 'device_conflict',
        existing_pane_id: conflict.existing_pane_id,
        existing_session_id: conflict.existing_session_id,
        focusedExisting: focused};
    }
    if(msg.includes('tcc_screen_recording')){
      remoteTcc.screen = false;
      remoteRenderTccUi();
      remoteStatus('启动失败：请在被控 Mac 的「系统设置 → 隐私与安全性 → 屏幕录制」中勾选 streamer-mac 后重试');
    } else if(msg.includes('tcc_accessibility')){
      remoteTcc.ax = false;
      remoteRenderTccUi();
      remoteStatus('启动失败：请在被控 Mac 的「系统设置 → 隐私与安全性 → 辅助功能」中勾选 streamer-mac 后重试');
    } else {
      remoteStatus('启动失败：'+msg);
      // 409 same-device / session-limit from the gateway is already
      // plain-language; surface it as a toast too so multi-pane users
      // see why this cell did not connect.
      if(msg.includes('已在另一个分屏') || msg.includes('分屏已达上限'))
        toast(msg);
    }
    remoteMode = targetMode;
    remoteSyncCcUi();
    if(typeof paneSyncMobileUi === 'function') paneSyncMobileUi();
    return;
    }
   }
  }
  finally{
    startDone = true;
    clearInterval(progTimer);
    if(!isStale()) remoteStarting = false;
  }
  if(isStale()){
    // 本次启动已被断开或更新的启动取代，清理服务端已建会话，不触碰当前状态
    if(s && s.session_id){
      api('/admin/api/remote/stop', {session_id: s.session_id}).catch(()=>{});
    }
    return;
  }
  if(remoteIsMacHost()){
    remoteTcc.screen = true;
    remoteRenderTccUi();
  }
  const chanTxt = (s.channel==='relay443'
    ? '443 中继（这台电脑网络只放行 443，已自动切换）' : '直连')+
    ' · '+remoteTierTxt(s)+
    (s.encoder?' · 编码 '+remoteEncoderTxt(s.encoder):'')+
    (s.real_w?' · 屏幕 '+s.real_w+'×'+s.real_h:'');
  remoteMode = (s.mode === 'watch' || s.mode === 'control') ? s.mode : targetMode;
  const cur = {session_id:s.session_id, host, pc:null, queue:[], releaseQueue:[],
               timer:null, flushing:false, flushPromise:null,
               mode: (s.mode === 'watch' || s.mode === 'control') ? s.mode : targetMode,
               capability: s.capability || 'control',
               permissionEnforced: !!s.permission_enforced,
               heldKeys: new Set(), heldButtons: new Map(), comboTimers: new Set(),
               real_w:s.real_w, real_h:s.real_h, tier:s.tier,
               fps:s.fps, bitrate_kbps:s.bitrate_kbps,
               stream_w:s.stream_w, stream_h:s.stream_h,
               channel:s.channel || null, encoder:s.encoder || null,
               diagEvents:[], lastClipSync:null,
               whep_url:s.whep_url, view_user:s.view_user,
               view_key:s.view_key, chanTxt, gen:attempt,
               reconnecting:false, lastReconnect:0, autoQos:true,
               lastFrameAt:0, lastVideoTime:-1,
               p2pPc:null, p2pDc:null, p2pActive:false, p2pStream:null,
               monitorIndex:0, privacyOn:false, sessionSnapshot:null, modeVersion:-1, modeConfirmed:false,
               p2pGen:0, p2pAttempt:0, p2pEverActive:false,
               p2pConnecting:false, p2pRecovering:false, iceRestarting:false,
               p2pReconnectTimer:null, p2pReconnectGen:0, iceGraceTimer:null,
               p2pConnectTimer:null, statusFailCount:0,
               statusTimer:null, stallTimer:null, reconnectTimer:null};
  remote = cur;
  paneEmit('connected', {host: host, sessionId: s.session_id, mode: cur.mode});
  remoteApplyServerMode(cur, s && s.mode, s && s.mode_version);
  remoteSyncCcUi();
  if(typeof paneSyncMobileUi === 'function') paneSyncMobileUi();
  await remoteConnectWhep('');
  if(isStale() || paneDestroyed || remote !== cur){
    // Destroyed (or superseded) while WHEP was connecting: do not arm
    // timers/input for a dead pane. If this session is somehow still
    // the live one, stop it server-side instead of leaving it behind.
    if(paneDestroyed && remote === cur){
      remote = null;
      if(cur.session_id)
        api('/admin/api/remote/stop', {session_id: cur.session_id}).catch(()=>{});
    }
    return;
  }
  remoteTryP2p();
  const v = $('remoteVideo');
  if(v) v.focus();
  remoteHudUpdate();
  remoteWatchVideoFrames(cur, v);
  cur.stallTimer = setInterval(()=>{ remoteWatchStall();
    remoteCheckLag(); }, 1000);
  cur.statusTimer = setInterval(async ()=>{
    const cur = remote;
    if(!cur) return;
    const epoch = cur.feedbackEpoch;
    const sid = cur.session_id, gen = cur.gen;
    try{
      const t = await api('/admin/api/remote/status',
        {session_id:cur.session_id});
      // 旧会话/旧代次的迟到状态响应（含 mode）一律丢弃。
      if(remote !== cur || cur.session_id !== sid || cur.gen !== gen ||
         cur.feedbackEpoch !== epoch) return;
      if((cur.statusFailCount || 0) >= 2){
        // 复用现有状态轮询做设备上线提醒：之前联系不上、现在通了。
        toast('电脑已重新上线，正在恢复画面和直连');
        remoteReconnectSoon('电脑已重新上线', true);
        remoteKickReconnect(cur);
      }
      cur.statusFailCount = 0;
      cur.sessionExpiredNotified = false;
      // Server mode wins if it drifted (e.g. another tab switched);
      // never fight an in-flight switch of our own (任务7 modePending)。
      // 字段缺失时不调用：保持未确认、输入 fail-closed（任务6）。
      if(t && !cur.modePending &&
         (t.mode !== undefined || t.mode_version !== undefined)){
        if(remoteApplyServerMode(cur, t.mode, t.mode_version) &&
           t.capability) cur.capability = t.capability;
        remoteHudUpdate();
      }
      const changed = t.tier !== remote.tier ||
        (t.fps && t.fps !== remote.fps) ||
        (t.bitrate_kbps && t.bitrate_kbps !== remote.bitrate_kbps) ||
        (t.stream_w && t.stream_w !== remote.stream_w) ||
        (t.stream_h && t.stream_h !== remote.stream_h);
      if(changed){
        if(t.tier !== remote.tier){
          remoteRecordDiagEvent(remote, 'tier_changed', '画质档位变化：'+(remote.tier??0)+' → '+(t.tier??0));
        }
        remote.tier = t.tier;
        remote.fps = t.fps; remote.bitrate_kbps = t.bitrate_kbps;
        remote.stream_w = t.stream_w; remote.stream_h = t.stream_h;
        remote.chanTxt = remote.chanTxt.replace(/画质档位.*?(?= · 编码| · 屏幕|$)/,
          remoteTierTxt(t));
        // Resolution is fixed for the session; only fps/bitrate
        // adapt, so the picture continues without reconnecting.
        // Reconnect only if the size somehow changed.
        if(t.stream_w && remote.prevW && t.stream_w !== remote.prevW)
          remoteReconnectSoon('画质已自动调整 · 当前'+remoteTierTxt(t), true);
        else
          remoteStatus(remoteConnectedStatusText(remote));
        remote.prevW = t.stream_w; remoteHudUpdate();
      }
    }catch(e){
      if(remote !== cur) return;
      cur.statusFailCount = (cur.statusFailCount || 0) + 1;
      const msg = String(e && e.message || e);
      if(/会话不存在|已过期/.test(msg)){
        if(!cur.sessionExpiredNotified){
          cur.sessionExpiredNotified = true;
          remoteStatus(remotePlainReason(e));
          toast('这次连接已经过期，请断开后重新连接');
        }
      }else if(cur.statusFailCount === 2){
        remoteStatus('暂时联系不上电脑：'+remotePlainReason(e));
      }
    }
  }, 5000);
}

// P2P 直连断线自恢复：先 ICE restart（不断会话、不断 DataChannel），
// 不行再全新重协商（streamer 收到新 offer 会替换旧 peer，是既有路径）。
// 防重复：同一会话同时只允许一个重连定时器/一次协商；代次校验让旧
// 会话、旧 peer 的迟到回调全部失效，防旧会话复活。
function remoteScheduleP2pReconnect(cur, reason){
  if(paneDestroyed) return;
  paneEmit('reconnecting', {reason: String(reason || '')});
  if(!cur || remote !== cur) return;
  if(cur.p2pReconnectTimer || cur.p2pConnecting || cur.iceRestarting) return;
  // 从未连上过直连（多半是网络不支持 UDP）：只重试几次，别无限 churn；
  // 连上过又断的，会话活着就一直退避重试，电脑上线后能自己回来。
  if(!cur.p2pEverActive && (cur.p2pAttempt || 0) >= 3) return;
  cur.sessionSnapshot = remoteSnapshotSession(cur);
  if(cur.p2pEverActive) cur.p2pRecovering = true;
  const delay = remoteBackoffDelay(cur.p2pAttempt || 0, 1000, 30000);
  cur.p2pAttempt = (cur.p2pAttempt || 0) + 1;
  const gen = cur.gen;
  const rgen = cur.p2pReconnectGen = (cur.p2pReconnectGen || 0) + 1;
  if(cur.p2pEverActive){
    remoteStatus('直连断了，画面已切到中继；约 '+
      Math.max(1, Math.round(delay/1000))+' 秒后自动重连直连，显示器/画质/模式会一起恢复…');
  }
  cur.p2pReconnectTimer = setTimeout(()=>{
    cur.p2pReconnectTimer = null;
    if(remote !== cur || cur.gen !== gen || cur.p2pReconnectGen !== rgen) return;
    remoteTryP2p();
  }, delay);
}
// 设备重新上线等明确信号时，跳过退避立即恢复。
function remoteKickReconnect(cur){
  if(paneDestroyed || !cur || remote !== cur) return;
  clearTimeout(cur.p2pReconnectTimer); cur.p2pReconnectTimer = null;
  cur.p2pReconnectGen = (cur.p2pReconnectGen || 0) + 1;
  cur.p2pAttempt = 0;
  if(!cur.p2pActive && !cur.p2pConnecting) remoteTryP2p();
}
async function remoteIceRestartP2p(cur, pc){
  if(!cur || remote !== cur || cur.p2pPc !== pc || cur.iceRestarting) return false;
  if(!pc || pc.connectionState === 'closed' ||
     typeof pc.createOffer !== 'function') return false;
  cur.iceRestarting = true;
  cur.sessionSnapshot = remoteSnapshotSession(cur);
  if(cur.p2pEverActive) cur.p2pRecovering = true;
  const gen = cur.gen, pgen = cur.p2pGen;
  const stale = () => remote !== cur || cur.gen !== gen ||
    cur.p2pPc !== pc || cur.p2pGen !== pgen;
  try{
    remoteStatus('直连不稳，正在尝试快速恢复（ICE restart）…');
    const offer = await pc.createOffer({iceRestart:true});
    if(stale()) return false;
    await pc.setLocalDescription(offer);
    await new Promise(resolve=>{
      if(pc.iceGatheringState === 'complete') return resolve();
      const t = setTimeout(resolve, 2500);
      pc.onicegatheringstatechange = ()=>{
        if(pc.iceGatheringState === 'complete'){ clearTimeout(t); resolve(); }
      };
    });
    if(stale()) return false;
    const res = await api('/admin/api/remote/webrtc_offer', {
      session_id: cur.session_id,
      sdp: pc.localDescription.sdp,
    });
    if(stale() || !res.sdp) return false;
    remoteApplyServerMode(cur, res.mode, res.mode_version);
    await pc.setRemoteDescription({type:'answer', sdp:res.sdp});
    // 等 ICE 真正连通且 DataChannel 还活着，才算恢复成功。
    const ok = await new Promise(resolve=>{
      const deadline = Date.now() + 8000;
      const tick = ()=>{
        if(stale()) return resolve(false);
        const iceOk = pc.iceConnectionState === 'connected' ||
          pc.iceConnectionState === 'completed' ||
          pc.connectionState === 'connected';
        const dcOk = cur.p2pDc && cur.p2pDc.readyState === 'open';
        if(iceOk && dcOk) return resolve(true);
        if(pc.connectionState === 'closed' ||
           (cur.p2pDc && cur.p2pDc.readyState === 'closed') ||
           Date.now() > deadline) return resolve(false);
        setTimeout(tick, 250);
      };
      tick();
    });
    if(ok && !stale()){
      cur.p2pActive = true;
      cur.p2pAttempt = 0;
      const v = $('remoteVideo');
      if(v && cur.p2pStream && v.srcObject !== cur.p2pStream){
        v.srcObject = cur.p2pStream;
        v.play().catch(()=>{});
      }
      remoteVideoMetrics(cur);
      remoteRestoreSessionState(cur);
      try{ cur.p2pDc.send(JSON.stringify({type:'force_idr'})); }catch(_){}
      if(cur.p2pRecovering){ cur.p2pRecovering = false; toast('直连已恢复'); paneEmit('recovered', {via: 'p2p', host: cur.host || paneHost || ''}); }
      remoteHudUpdate();
      remoteStatus(remoteConnectedStatusText(cur));
      return true;
    }
    return false;
  }catch(e){
    return false;
  }finally{
    cur.iceRestarting = false;
  }
}
let remoteTryP2p = async function remoteTryP2p(){
  const cur = remote;
  if(!cur || !cur.real_w || !cur.real_h) return;
  if(cur.p2pConnecting) return; // 防重复协商
  cur.p2pConnecting = true;
  clearTimeout(cur.p2pReconnectTimer); cur.p2pReconnectTimer = null;
  const gen = cur.gen;
  const pgen = cur.p2pGen = (cur.p2pGen || 0) + 1;
  const stale = () => remote !== cur || cur.gen !== gen || cur.p2pGen !== pgen;
  // 全新重协商前关掉旧 peer，旧回调靠代次校验失效。
  if(cur.p2pPc){ try{ cur.p2pPc.close(); }catch(_){} cur.p2pPc = null; }
  cur.p2pActive = false; cur.p2pDc = null;
  clearTimeout(cur.p2pConnectTimer);
  cur.p2pConnectTimer = setTimeout(()=>{
    if(stale() || cur.p2pActive) return;
    // 协商长时间没结果：关掉卡死的 peer，按退避重试。
    if(cur.p2pPc){ try{ cur.p2pPc.close(); }catch(_){} cur.p2pPc = null; }
    cur.p2pConnecting = false;
    remoteScheduleP2pReconnect(cur, 'p2p-timeout');
  }, 15000);
  try{
    const pc = new RTCPeerConnection({
      iceServers:[
        {urls:'stun:stun.cloudflare.com:3478'},
        {urls:'stun:stun.l.google.com:19302'},
      ],
    });
    cur.p2pPc = pc;
    remoteVideoMetrics(cur);
    pc.addTransceiver('video', {direction:'recvonly'});
    const dc = pc.createDataChannel('input', {ordered:true});
    let videoReady = false, dcReady = false, activated = false;
    const activate = ()=>{
      if(stale() || activated) return;
      if(dcReady && videoReady && cur.p2pStream){
        activated = true;
        clearTimeout(cur.p2pConnectTimer);
        const v = $('remoteVideo');
        if(v && v.srcObject !== cur.p2pStream){
          v.srcObject = cur.p2pStream;
          v.play().catch(()=>{});
        }
        cur.p2pDc = dc;
        cur.p2pActive = true;
        cur.p2pEverActive = true;
        cur.p2pAttempt = 0;
        remoteVideoMetrics(cur);
        remoteRestoreSessionState(cur);
        try{ dc.send(JSON.stringify({type:'force_idr'})); }catch(_){}
        if(cur.p2pRecovering){ cur.p2pRecovering = false; toast('直连已恢复'); paneEmit('recovered', {via: 'p2p', host: cur.host || paneHost || ''}); }
        clearInterval(cur.pingTimer);
        const sendPing = ()=>{
          if(!remote || remote.gen !== gen || !cur.p2pActive ||
             !cur.p2pDc || cur.p2pDc.readyState !== 'open') return;
          try{ cur.p2pDc.send(JSON.stringify({type:'ping', t:performance.now()})); }catch(_){}
        };
        sendPing();
        cur.pingTimer = setInterval(sendPing, 2000);
        remoteHudUpdate();
        if(cur.noticeCode !== 'secure_desktop' &&
           cur.noticeCode !== 'display_asleep' &&
           cur.noticeCode !== 'secure_desktop_unavailable'){
          remoteStatus(remoteConnectedStatusText(cur));
        }
      }
    };
    cur.splitReady = false;
    cur.splitMotion = cur.splitBulk = null;
    cur.motionSeq = 0;
    const handle = (ev, binary = false)=>{
      if(stale() || cur.p2pPc !== pc) return;
      try{
        if(binary && typeof ev.data !== 'string'){ remoteBulkReceive(cur, ev.data); return; }
        const msg = JSON.parse(ev.data);
        if(!msg) return;
        if(binary && !/^(file_|clip_img_|notice$)/.test(msg.type)) return;
        if(!binary && msg.type === 'dc_caps' && msg.version === 1){
          remoteSetupSplit(cur, pc, dc, handle);
        } else if(!binary && msg.type === 'dc_ready' && msg.version === 1 &&
                  cur.splitMotion?.readyState === 'open' && cur.splitBulk?.readyState === 'open'){
          cur.splitReady = true;
        } else if(msg && msg.type === 'pong' && typeof msg.t === 'number'){
          cur.rttMs = Math.max(0, performance.now() - msg.t);
          remoteHudUpdate();
        } else if(msg && msg.type === 'file_caps'){
          cur.fileCaps = {cancel: msg.cancel === true, sha256: msg.sha256 === true};
        } else if(msg && msg.type === 'cursor' && typeof msg.shape === 'string'){
          cur.cursorShape = msg.shape;
          if(!remoteInputBlocked() && remotePrefs.mouseMode !== 'local'){
            const v = $('remoteVideo');
            if(v) v.style.cursor = msg.shape;
          }
        } else if(msg && msg.type === 'clipboard' && typeof msg.text === 'string'){
          cur.lastClipSync = {at:Date.now(), dir:'in', kind:'text', len:msg.text.length};
          const ta = $('ccClipText');
          if(ta) ta.value = msg.text;
          if(navigator.clipboard && navigator.clipboard.writeText){
            navigator.clipboard.writeText(msg.text).catch(()=>{});
          }
          toast('已同步远端剪贴板（'+msg.text.length+' 字）');
        } else if(msg && msg.type === 'clip_img_start'){
          if(binary && (!Number.isSafeInteger(msg.total) || msg.total < 1 ||
             msg.total > REMOTE_IMAGE_LIMIT)) return;
          cur._clipImg = {id:msg.id, chunks:[], binary, size:msg.total, received:0};
        } else if(msg && msg.type === 'clip_img_chunk' && !binary && cur._clipImg && !cur._clipImg.binary && cur._clipImg.id === msg.id){
          cur._clipImg.chunks.push(msg.data || '');
        } else if(msg && msg.type === 'clip_img_end' && cur._clipImg && cur._clipImg.binary === binary && cur._clipImg.id === msg.id){
          cur.lastClipSync = {at:Date.now(), dir:'in', kind:'image'};
          const img = cur._clipImg;
          cur._clipImg = null;
          if(!binary) remoteShowSyncedImg(img.chunks.join(''));
          else if(!img.invalid && img.received === img.size) remoteShowSyncedImg(img.chunks);
        } else if(msg && msg.type === 'file_up_done'){
          if(remoteUploadState && remoteUploadState.id === msg.id){
            remoteUploadState.cancelled = true;
            remoteUploadState = null;
            remoteSyncUploadCancelBtn();
          }
          const st = $('ccFileStatus');
          const loc = msg.path ? (' -> ' + msg.path) : '';
          if(st) st.textContent = '已上传：' + msg.name + '（' + (msg.size/1024).toFixed(1) + ' KB）' + loc;
          toast('文件已保存到远端：' + msg.name);
        } else if(msg && msg.type === 'file_up_err'){
          if(remoteUploadState && remoteUploadState.id === msg.id){
            remoteUploadState.cancelled = true;
            remoteUploadState = null;
            remoteSyncUploadCancelBtn();
          }
          const st = $('ccFileStatus');
          if(st) st.textContent = '上传失败：' + msg.error;
          toast('上传失败：' + msg.error);
        } else if(msg && msg.type === 'file_list_res'){
          remoteRenderFileList(msg.dir, msg.files || []);
        } else if(msg && msg.type === 'file_down_start'){
          if(binary && (!Number.isSafeInteger(msg.size) || msg.size < 0 ||
             msg.size > 100 * 1024 * 1024)) return;
          cur._downFile = {id:msg.id, name:msg.name, size:msg.size, chunks:[], binary, received:0};
          const st = $('ccFileStatus');
          if(st) st.textContent = '正在下载：' + msg.name + '…';
        } else if(msg && msg.type === 'file_down_chunk' && !binary && cur._downFile && !cur._downFile.binary && cur._downFile.id === msg.id){
          cur._downFile.chunks.push(msg.data || '');
        } else if(msg && msg.type === 'file_down_end' && cur._downFile && cur._downFile.binary === binary && cur._downFile.id === msg.id){
          const df = cur._downFile; cur._downFile = null;
          if(!binary || (!df.invalid && df.received === df.size)){
            remoteSaveDownloadedFile(df.name, df.chunks);
          }else{
            const st = $('ccFileStatus');
            if(st) st.textContent = '下载不完整，请重试';
          }
        } else if(msg && msg.type === 'audio' && remoteAudioOn){
          remotePlayAdpcm(msg);
        } else if(msg && msg.type === 'monitors' && Array.isArray(msg.list)){
          remoteRenderMonitors(msg.list, msg.active || 0);
        } else if(msg && msg.type === 'tcc'){
          remoteTcc.screen = !!msg.screen_recording;
          remoteTcc.ax = !!msg.accessibility;
          remoteRenderTccUi();
        } else if(msg && msg.type === 'privacy' && typeof msg.enabled === 'boolean'){
          cur.privacyOn = msg.enabled;
          remoteSyncPrivacyUi();
        } else if(msg && msg.type === 'notice' && msg.message){
          if(msg.code === 'secure_desktop' || msg.message.includes('画面采集受阻')){
            cur.noticeCode = 'secure_desktop';
            cur.noticeAt = Date.now();
            cur.noticeFrames = 0;
          }else{
            cur.noticeCode = msg.code || '';
            if(cur.noticeCode === 'display_asleep' ||
               cur.noticeCode === 'secure_desktop_unavailable'){
              cur.noticeAt = Date.now();
              cur.noticeFrames = 0;
            }
          }
          toast(msg.message);
          remoteStatus(msg.message);
        } else if(msg && msg.type === 'stats'){
          if(remoteVideoMetrics(cur)?.peer !== pc) return;
          if(Number.isFinite(msg.target_fps)) cur.fps = msg.target_fps;
          cur.actual_fps = msg.actual_fps;
          if(msg.enc_w) cur.stream_w = msg.enc_w;
          if(msg.enc_h) cur.stream_h = msg.enc_h;
          if(msg.bitrate_kbps) cur.bitrate_kbps = msg.bitrate_kbps;
          cur.capture_ms = msg.capture_ms;
          cur.encode_ms = msg.encode_ms;
          cur.frameTiming = (msg.frame_timing && typeof msg.frame_timing === 'object') ? msg.frame_timing : null;
          cur.bwe = (msg.bwe && typeof msg.bwe === 'object') ? msg.bwe : null;
          cur.pacer = (msg.pacer && typeof msg.pacer === 'object') ? msg.pacer : null;
          cur.downgradeReason = (typeof msg.downgrade_reason === 'string' && msg.downgrade_reason) ? msg.downgrade_reason : null;
          const prevIdle = !!cur.idle;
          cur.idle = !!msg.idle;
          if(cur.idle) cur.lastIdleAt = Date.now();
          if(cur.idle && !prevIdle){
            remoteRecordDiagEvent(cur, 'power_save_idle', '画面静止节能，已自动降到 2 fps');
          }
          if(typeof msg.power_save === 'boolean') remoteSyncPowerUi(msg.power_save);
          if((cur.noticeCode === 'secure_desktop' ||
              cur.noticeCode === 'display_asleep' ||
              cur.noticeCode === 'secure_desktop_unavailable') &&
             Number(msg.actual_fps) > 0 &&
             Date.now() - (cur.noticeAt || 0) >= 2000){
            remoteClearSecureNotice();
          }
          remoteHudUpdate();
        }
      }catch(_){}
    };
    dc.onmessage = ev=>handle(ev);
    dc.onopen = ()=>{ if(stale()) return; dcReady = true; activate(); };
    dc.onclose = ()=>{
      if(stale()) return;
      cur.sessionSnapshot = remoteSnapshotSession(cur);
      remoteCancelUpload('disconnect');
      if(cur.p2pActive) remoteRecordDiagEvent(cur, 'route_fallback', '直连数据通道已断开，已回退到中继播放');
      clearInterval(cur.pingTimer); cur.pingTimer = null;
      cur.p2pActive = false; cur.p2pDc = null; cur.rttMs = null;
      cur.capture_ms = null; cur.encode_ms = null; cur.actual_fps = null; cur.idle = false; cur.frameTiming = null; cur.bwe = null; cur.pacer = null; cur.downgradeReason = null;
      cur.splitReady = false; cur._downFile = cur._clipImg = null;
      if(cur.whepStream){
        const v = $('remoteVideo');
        if(v && v.srcObject !== cur.whepStream) v.srcObject = cur.whepStream;
      }
      remoteVideoMetrics(cur);
      remoteHudUpdate();
      // DataChannel 已关，ICE restart 救不回来，走全新重协商（退避）。
      if(!cur.iceRestarting) remoteScheduleP2pReconnect(cur, 'dc-closed');
    };
    pc.ontrack = ev=>{
      try{ if(ev.receiver && 'jitterBufferTarget' in ev.receiver) ev.receiver.jitterBufferTarget = 0; }catch(_){}
      try{ if(ev.receiver && 'playoutDelayHint' in ev.receiver) ev.receiver.playoutDelayHint = 0; }catch(_){}
      if(stale() || cur.p2pPc !== pc){
        try{ if(ev.track) ev.track.stop(); }catch(_){}
        return;
      }
      cur.p2pStream = ev.streams && ev.streams[0] ?
        ev.streams[0] : new MediaStream([ev.track]);
      cur.p2pPeer = pc;
      videoReady = true; activate();
    };
    const onP2pDown = (why)=>{
      if(stale()) return;
      cur.sessionSnapshot = remoteSnapshotSession(cur);
      remoteCancelUpload('disconnect');
      clearInterval(cur.pingTimer); cur.pingTimer = null;
      clearTimeout(cur.p2pConnectTimer);
      const wasActive = cur.p2pActive;
      if(wasActive) remoteRecordDiagEvent(cur, 'route_fallback', '直连已断开（'+why+'），已回退到中继播放');
      cur.p2pActive = false; cur.rttMs = null;
      cur.capture_ms = null; cur.encode_ms = null; cur.actual_fps = null; cur.idle = false; cur.frameTiming = null; cur.bwe = null; cur.pacer = null; cur.downgradeReason = null;
      if(cur.whepStream){
        const v = $('remoteVideo');
        if(v && v.srcObject !== cur.whepStream) v.srcObject = cur.whepStream;
      }
      remoteVideoMetrics(cur);
      remoteHudUpdate();
      if(pc.connectionState === 'closed'){
        cur.p2pDc = null;
        remoteScheduleP2pReconnect(cur, why);
        return;
      }
      // 先 ICE restart 快速恢复，不行再退避全新重协商。
      remoteIceRestartP2p(cur, pc).then(ok=>{
        if(!ok && !stale()){
          cur.p2pDc = null;
          remoteScheduleP2pReconnect(cur, why);
        }
      });
    };
    pc.onconnectionstatechange = ()=>{
      if(stale() || cur.p2pPc !== pc) return;
      if(pc.connectionState === 'failed' || pc.connectionState === 'closed'){
        clearTimeout(cur.iceGraceTimer);
        onP2pDown('pc-'+pc.connectionState);
      }else if(pc.connectionState === 'disconnected'){
        // disconnected 常是短暂抖动：给几秒自愈，不行再 ICE restart。
        clearTimeout(cur.iceGraceTimer);
        cur.iceGraceTimer = setTimeout(()=>{
          if(stale() || cur.p2pPc !== pc) return;
          if(pc.connectionState === 'disconnected' ||
             pc.connectionState === 'failed') onP2pDown('pc-disconnected');
        }, 3000);
      }else if(pc.connectionState === 'connected'){
        clearTimeout(cur.iceGraceTimer);
      }
    };
    pc.oniceconnectionstatechange = ()=>{
      if(stale() || cur.p2pPc !== pc) return;
      if(pc.iceConnectionState === 'failed'){
        clearTimeout(cur.iceGraceTimer);
        onP2pDown('ice-failed');
      }
    };
    const offer = await pc.createOffer();
    await pc.setLocalDescription(offer);
    await new Promise(resolve=>{
      if(pc.iceGatheringState === 'complete') return resolve();
      const t = setTimeout(resolve, 2500);
      pc.onicegatheringstatechange = ()=>{
        if(pc.iceGatheringState === 'complete'){ clearTimeout(t); resolve(); }
      };
    });
    if(stale()){ pc.close(); return; }
    const res = await api('/admin/api/remote/webrtc_offer', {
      session_id: cur.session_id,
      sdp: pc.localDescription.sdp,
    });
    if(stale() || !res.sdp){ pc.close(); return; }
    remoteApplyServerMode(cur, res.mode, res.mode_version);
    await pc.setRemoteDescription({type:'answer', sdp:res.sdp});
  }catch(e){
    if(!stale()){
      if(cur.p2pPc === pc){ try{ pc.close(); }catch(_){} cur.p2pPc = null; }
      if(remote === cur) remoteCancelUpload('disconnect');
      console.warn('P2P fallback to MediaMTX:', e.message || e);
      if(cur.p2pEverActive)
        remoteStatus('直连暂时恢复不了：'+remotePlainReason(e)+'（画面先走中继）');
      cur.p2pConnecting = false;
      remoteScheduleP2pReconnect(cur, 'offer-failed');
    }
  }finally{
    if(!stale()) cur.p2pConnecting = false;
  }
}
function remoteReleaseHeldKeys(){
  remoteReleaseActiveInputs({unlockKeys: false, closeKeyboard: false});
}
function remoteReleaseActiveInputs(opts = {}){
  const unlockKeys = opts.unlockKeys !== false;
  const closeKeyboard = opts.closeKeyboard !== false;
  const cur = remote;
  if(!cur){
    if(typeof remoteResetTouchState === 'function') remoteResetTouchState(false);
    if(closeKeyboard && typeof remoteCloseKeyboard === 'function') remoteCloseKeyboard();
    if(unlockKeys) remoteUnlockKeys();
    return;
  }
  // watch/未确认时同样要释放已按下状态：普通输入丢弃，只保留
  // key_up/up 安全释放事件经 releaseQueue 发出，避免远端按键卡住。
  if(cur.comboTimers && cur.comboTimers.size){
    for(const tid of cur.comboTimers) clearTimeout(tid);
    cur.comboTimers.clear();
  }
  clearTimeout(cur.timer);
  cur.timer = null;
  const releases = [];
  // 保留队列里已排队的 key_up / up 释放事件，丢弃尚未发出的普通输入（move/down/key_down/wheel/text）
  if(Array.isArray(cur.queue) && cur.queue.length){
    for(const ev of cur.queue){
      if(ev && (ev.type === 'key_up' || ev.type === 'up')){
        releases.push(ev);
      }
    }
    cur.queue.length = 0;
  }
  if(typeof remoteResetTouchState === 'function'){
    const touchRelease = remoteResetTouchState(true);
    if(touchRelease) releases.push(touchRelease);
  }
  if(cur.heldKeys && cur.heldKeys.size){
    const keys = Array.from(cur.heldKeys);
    cur.heldKeys.clear();
    for(const k of keys) releases.push({type:'key_up', key:k});
  }
  if(cur.heldButtons && cur.heldButtons.size){
    const btns = Array.from(cur.heldButtons.entries());
    cur.heldButtons.clear();
    for(const [button, pt] of btns){
      releases.push({type:'up', button, nx: pt.nx, ny: pt.ny});
    }
  }
  if(releases.length){
    if(!Array.isArray(cur.releaseQueue)) cur.releaseQueue = [];
    cur.releaseQueue.push(...releases);
    remoteFlush();
  }
  if(closeKeyboard && typeof remoteCloseKeyboard === 'function') remoteCloseKeyboard();
  if(unlockKeys) remoteUnlockKeys();
}
async function remoteStop(notify=true, opts = {}){
  if(remote) paneEmit('disconnected', {host: remote.host || paneHost || ''});
  if(!opts || !opts.keepAttempt) remoteStartSeq++;
  const wasStarting = remoteStarting;
  if(!opts || !opts.keepAttempt) remoteStarting = false;
  if(!remote){
    if(typeof remoteResetTouchState === 'function') remoteResetTouchState(false);
    remoteUnlockKeys();
    remoteMode = 'control';
    remoteSyncCcUi();
    if(typeof paneSyncMobileUi === 'function') paneSyncMobileUi();
    if(notify && wasStarting && (!opts || !opts.keepAttempt)) remoteStatus('已断开');
    return;
  }
  remoteReleaseActiveInputs();
  remoteCancelUpload('disconnect');
  remote.privacyOn = false;
  remoteSyncPrivacyUi();
  if(remoteAudioOn){
    remoteAudioOn = false;
    const ab = $('ccAudioBadge'), btn = $('ccAudioBtn');
    if(ab){ ab.textContent = '已静音'; ab.className = 'cc-badge off'; }
    if(btn){ btn.className = 'cc-btn'; btn.textContent = '开启远端声音'; }
  }
  const sid = remote.session_id;
  clearInterval(remote.statusTimer);
  if(typeof remoteResetView === 'function') remoteResetView();
  if(typeof remoteCloseKeyboard === 'function') remoteCloseKeyboard();
  clearInterval(remote.stallTimer);
  clearInterval(remote.pingTimer);
  clearTimeout(remote.reconnectTimer);
  clearTimeout(remote.p2pReconnectTimer);
  clearTimeout(remote.iceGraceTimer);
  clearTimeout(remote.p2pConnectTimer);
  remote.p2pReconnectGen = (remote.p2pReconnectGen || 0) + 1;
  remote.p2pGen = (remote.p2pGen || 0) + 1;
  try{ if(remote.pc) remote.pc.close(); }catch(e){}
  try{ if(remote.p2pPc) remote.p2pPc.close(); }catch(e){}
  const video = $('remoteVideo');
  if(remote.videoFrameCallback != null) video.cancelVideoFrameCallback?.(remote.videoFrameCallback);
  video.srcObject = null;
  $('remoteHud').classList.add('hidden');
  remoteRenderDiagUi();
  remote = null;
  remoteMode = 'control';
  remoteSyncCcUi();
  if(typeof paneSyncMobileUi === 'function') paneSyncMobileUi();
  if(notify){
    try{ await api('/admin/api/remote/stop', {session_id:sid}); }catch(e){}
    remoteStatus('已断开');
  }
}
let remoteQueue = function remoteQueue(ev){
  if(paneDestroyed || !paneFocused || !remote || remoteInputBlocked()) return;
  // Coalesce moves only (keep latest); down/up/wheel/keys are never
  // merged or delayed -- flush them immediately so clicks land.
  if(ev.type==='move' && remote.queue.length &&
     remote.queue[remote.queue.length-1].type==='move')
    remote.queue[remote.queue.length-1] = ev;
  else
    remote.queue.push(ev);
  if(ev.type==='down' || ev.type==='up' || remote.queue.length >= 50)
    return remoteFlush();
  if(!remote.timer) remote.timer = setTimeout(remoteFlush, 16);
}
function remoteMapEventsForP2p(events, rw, rh){
  return events.map(ev=>{
    if(ev.type==='move' || ev.type==='down' || ev.type==='up' || ev.type==='wheel'){
      const x = Math.round(Math.min(Math.max(ev.nx||0,0),1)*(rw-1));
      const y = Math.round(Math.min(Math.max(ev.ny||0),1)*(rh-1));
      const o = {type:ev.type, x, y};
      if(ev.type==='down' || ev.type==='up') o.button = ev.button||'left';
      if(ev.type==='wheel'){ o.delta_y = ev.delta_y||0; o.delta_x = ev.delta_x||0; }
      return o;
    }
    return ev;
  });
}
function remoteSendP2pInput(cur, events){
  const control = cur.p2pDc, motion = cur.splitMotion;
  if(!cur.splitReady || motion?.readyState !== 'open'){
    control.send(JSON.stringify(events));
    return;
  }
  const next = ()=>cur.motionSeq = ((cur.motionSeq || 0) + 1) >>> 0;
  // Fence a reliable click against earlier motion. The click carries its own position.
  // Reliable payloads are sent first so an optional motion send cannot lose a release.
  const reliable = [], datagrams = [];
  let fence;
  for(const event of events){
    if(event.type === 'move' || event.type === 'wheel'){
      datagrams.push({type:'motion', seq:next(), event});
    }else{
      if(event.type === 'down' || event.type === 'up') fence = next();
      reliable.push(event);
    }
  }
  if(reliable.length) control.send(JSON.stringify({type:'input', events:reliable, motion_seq:fence}));
  for(const msg of datagrams){
    if(motion.bufferedAmount >= 16 * 1024) break;
    try{ motion.send(JSON.stringify(msg)); }catch(_){ break; }
  }
}
async function remoteFlush(){
  const cur = remote;
  if(!cur || cur.flushing) return cur && cur.flushPromise;
  clearTimeout(cur.timer); cur.timer = null;
  // 观看模式下只允许排空切入前登记的安全释放队列，绝不发送普通输入队列
  const allowNormal = !remoteInputBlocked();
  const events = [];
  if(Array.isArray(cur.releaseQueue) && cur.releaseQueue.length){
    events.push(...cur.releaseQueue.splice(0, cur.releaseQueue.length));
  }
  if(allowNormal && Array.isArray(cur.queue) && cur.queue.length){
    events.push(...cur.queue.splice(0, cur.queue.length));
  }
  if(!events.length) return;
  if(cur.p2pActive && cur.p2pDc && cur.p2pDc.readyState==='open' &&
     cur.real_w && cur.real_h){
    try{
      remoteSendP2pInput(cur, remoteMapEventsForP2p(events, cur.real_w, cur.real_h));
      return;
    }catch(e){}
  }
  cur.flushing = true;
  const p = (async ()=>{
    try{
      await api('/admin/api/remote/input', {session_id:cur.session_id, events});
    }catch(e){
      if(remote === cur && !remoteInputBlocked()) remoteStatus('操控失败：'+(e && e.message || e));
    }finally{
      cur.flushing = false;
      if(cur.flushPromise === p) cur.flushPromise = null;
      if(remote === cur){
        const hasRelease = Array.isArray(cur.releaseQueue) && cur.releaseQueue.length > 0;
        const hasNormal = !remoteInputBlocked() && Array.isArray(cur.queue) && cur.queue.length > 0;
        if(hasRelease || hasNormal) remoteFlush();
      }
    }
  })();
  cur.flushPromise = p;
  return p;
}
let remoteView = {scale: 1, tx: 0, ty: 0};
function remoteApplyView(){
  const v = $('remoteVideo');
  const w = $('remoteWrap');
  if(!v) return;
  if(remoteView.scale <= 1.01){
    remoteView.scale = 1; remoteView.tx = 0; remoteView.ty = 0;
    v.style.transform = '';
  }else{
    v.style.transform = `translate(${remoteView.tx.toFixed(1)}px, ${remoteView.ty.toFixed(1)}px) scale(${remoteView.scale.toFixed(3)})`;
  }
  let badge = $('remoteZoomBadge');
  if(remoteView.scale > 1.01 && w){
    if(!badge){
      badge = document.createElement('button');
      badge.id = 'remoteZoomBadge';
      badge.type = 'button';
      badge.title = '点击还原画面缩放';
      paneAddListener(badge, 'click', ev=>{ ev.stopPropagation(); remoteResetView(); });
      w.appendChild(badge);
    }
    badge.textContent = Math.round(remoteView.scale * 100) + '% · 还原';
    badge.hidden = false;
  }else if(badge){
    badge.hidden = true;
  }
}
function remoteResetView(){
  remoteView = {scale: 1, tx: 0, ty: 0};
  remoteApplyView();
}
function remoteClampViewPan(){
  const w = $('remoteWrap');
  if(!w || remoteView.scale <= 1.01){ remoteView.tx = 0; remoteView.ty = 0; return; }
  const maxX = Math.max(0, (w.clientWidth * (remoteView.scale - 1)) / 2);
  const maxY = Math.max(0, (w.clientHeight * (remoteView.scale - 1)) / 2);
  remoteView.tx = Math.min(maxX, Math.max(-maxX, remoteView.tx));
  remoteView.ty = Math.min(maxY, Math.max(-maxY, remoteView.ty));
}
function remoteNormFromRect(clientX, clientY, r, vw, vh, fitMode){
  vw = vw || 1920; vh = vh || 1200;
  if(fitMode === 'fill' && r.width > 0 && r.height > 0){
    return {nx: Math.min(1, Math.max(0, (clientX-r.left)/r.width)),
            ny: Math.min(1, Math.max(0, (clientY-r.top)/r.height))};
  }
  const scale = fitMode === 'cover'
    ? Math.max(r.width/vw, r.height/vh)
    : Math.min(r.width/vw, r.height/vh);
  const cw = vw*scale, ch = vh*scale;
  const ox = r.left + (r.width-cw)/2, oy = r.top + (r.height-ch)/2;
  return {nx: Math.min(1, Math.max(0, (clientX-ox)/cw)),
          ny: Math.min(1, Math.max(0, (clientY-oy)/ch))};
}
function remoteNorm(e){
  const v = $('remoteVideo');
  const fit = (typeof remotePrefs !== 'undefined' && remotePrefs && remotePrefs.fitMode) || 'contain';
  return remoteNormFromRect(e.clientX, e.clientY, v.getBoundingClientRect(), v.videoWidth, v.videoHeight, fit);
}
(function(){
  const rh = paneById('remoteHost');
  if(rh){
    paneAddListener(rh, 'change', ()=>{
      remoteTcc = {screen: null, ax: null};
      remoteSyncCcUi();
    });
    if(typeof MutationObserver !== 'undefined'){
      const mo = new MutationObserver(()=>remoteSyncCcUi());
      mo.observe(rh, {childList: true});
      paneObservers.push(mo);
    }
  }
  const v = paneById('remoteVideo');
  if(!v) return;
  paneAddListener(v, 'loadedmetadata', ()=>{ remoteApplyFitMode(); remoteHudUpdate(); });
  paneAddListener(v, 'resize', ()=>{ remoteApplyFitMode(); remoteHudUpdate(); });
  paneAddListener(window, 'resize', ()=>{ if(remotePrefs.fitMode === 'none') remoteApplyFitMode(); });
  let lastMove = 0;
  let lastTouchAt = 0;
  // mouseup pairing the focus-claim mousedown, keyed by button: only
  // that button's mouseup is swallowed, other buttons flow normally.
  // Entries expire so a lost mouseup cannot swallow a later legit one.
  const mouseFocusSwallow = new Map(); // button -> expiry timer
  const MOUSE_FOCUS_SWALLOW_MS = 3000;
  function mouseSwallowArm(button){
    const old = mouseFocusSwallow.get(button);
    if(old) clearTimeout(old);
    mouseFocusSwallow.set(button, setTimeout(()=>{
      mouseFocusSwallow.delete(button);
    }, MOUSE_FOCUS_SWALLOW_MS));
  }
  function mouseSwallowTake(button){
    if(!mouseFocusSwallow.has(button)) return false;
    clearTimeout(mouseFocusSwallow.get(button));
    mouseFocusSwallow.delete(button);
    return true;
  }
  paneDestroyHooks.push(()=>{
    for(const t of mouseFocusSwallow.values()) clearTimeout(t);
    mouseFocusSwallow.clear();
  });
  let touchFocusSwallow = false; // rest of the focus-claim touch gesture
  const isSyntheticMouse = () => (performance.now() - lastTouchAt) < 500;
  paneAddListener(v, 'mousemove', e=>{
    if(!paneFocused || !remote || remoteInputBlocked() || isSyntheticMouse()) return;
    const now = performance.now();
    if(now-lastMove < 16) return; lastMove = now;
    const pt = remoteNorm(e);
    if(remote.heldButtons && remote.heldButtons.size){
      for(const btn of remote.heldButtons.keys()) remote.heldButtons.set(btn, pt);
    }
    remoteQueue({type:'move', ...pt});
  });
  paneAddListener(v, 'mousedown', e=>{
    if(isSyntheticMouse()) return;
    if(paneClaimFocusFromPointer()){
      mouseSwallowArm(['left','middle','right'][e.button] || 'left');
      e.preventDefault(); return;
    }
    if(!remote || remoteInputBlocked()) return;
    v.focus(); e.preventDefault();
    const button = ['left','middle','right'][e.button] || 'left';
    const pt = remoteNorm(e);
    if(!remote.heldButtons) remote.heldButtons = new Map();
    remote.heldButtons.set(button, pt);
    remoteQueue({type:'down', button, ...pt});
  });
  paneAddListener(window, 'mouseup', e=>{
    const button = ['left','middle','right'][e.button] || 'left';
    if(mouseSwallowTake(button)) return;
    if(!paneFocused || !remote || remoteInputBlocked() || isSyntheticMouse()) return;
    if(remote.heldButtons) remote.heldButtons.delete(button);
    remoteQueue({type:'up', button, ...remoteNorm(e)});
  });
  paneAddListener(v, 'contextmenu', e=>e.preventDefault());

  // Touch gesture mapping for mobile browsers:
  // - Single tap -> left click
  // - Single drag (>10px) -> left mouse drag (starts at touchstart point)
  // - Long press (550ms) -> right click
  // - Two-finger drag -> wheel scroll (natural direction)
  // - Two-finger pinch -> local video zoom (1x..4x) + pan
  const TOUCH_TAP_SLOP = 10;
  const TOUCH_LONG_PRESS_MS = 550;
  const TOUCH_PINCH_DEADZONE = 8;
  const touchState = {
    mode: 'idle', // idle | pending | drag | longpress | two_finger | watch_pan | cooldown
    startX: 0, startY: 0,
    lastX: 0, lastY: 0,
    lastEmitAt: 0,
    timer: null,
    pinchStartDist: 0,
    pinchStartScale: 1,
    pinchActive: false,
    midX: 0, midY: 0,
  };
  function clearLongPress(){
    if(touchState.timer){ clearTimeout(touchState.timer); touchState.timer = null; }
  }
  remoteResetTouchState = function(releaseDrag){
    clearLongPress();
    let releaseEv = null;
    if(releaseDrag && remote && touchState.mode === 'drag'){
      const pt = remoteNorm({clientX: touchState.lastX, clientY: touchState.lastY});
      if(remote.heldButtons) remote.heldButtons.delete('left');
      releaseEv = {type:'up', button:'left', ...pt};
    }
    touchState.mode = 'idle';
    touchState.pinchActive = false;
    return releaseEv;
  };
  function touchDist(t1, t2){
    const dx = t2.clientX - t1.clientX, dy = t2.clientY - t1.clientY;
    return Math.hypot(dx, dy);
  }
  function touchMid(t1, t2){
    return {clientX: (t1.clientX + t2.clientX) / 2, clientY: (t1.clientY + t2.clientY) / 2};
  }
  paneAddListener(v, 'touchstart', e=>{
    lastTouchAt = performance.now();
    if(paneClaimFocusFromPointer()){
      touchFocusSwallow = true;
      clearLongPress(); touchState.mode = 'idle';
      e.preventDefault(); return;
    }
    if(!remote) return;
    const ts = e.touches;
    if(remoteInputBlocked()){
      clearLongPress();
      if(ts.length >= 2){
        e.preventDefault();
        const mid = touchMid(ts[0], ts[1]);
        touchState.mode = 'two_finger';
        touchState.pinchStartDist = touchDist(ts[0], ts[1]);
        touchState.pinchStartScale = remoteView.scale;
        touchState.pinchActive = false;
        touchState.midX = mid.clientX;
        touchState.midY = mid.clientY;
      }else if(ts.length === 1 && remoteView.scale > 1.01){
        e.preventDefault();
        touchState.mode = 'watch_pan';
        touchState.lastX = ts[0].clientX;
        touchState.lastY = ts[0].clientY;
      }else{
        touchState.mode = 'idle';
      }
      return;
    }
    e.preventDefault();
    v.focus();
    if(ts.length === 1 && (touchState.mode === 'idle' || touchState.mode === 'cooldown')){
      const t = ts[0];
      touchState.mode = 'pending';
      touchState.startX = t.clientX; touchState.startY = t.clientY;
      touchState.lastX = t.clientX; touchState.lastY = t.clientY;
      clearLongPress();
      touchState.timer = setTimeout(()=>{
        if(touchState.mode !== 'pending' || !remote || remoteInputBlocked()) return;
        touchState.mode = 'longpress';
        const pt = remoteNorm({clientX: touchState.startX, clientY: touchState.startY});
        remoteQueue({type:'move', ...pt});
        remoteQueue({type:'down', button:'right', ...pt});
        remoteQueue({type:'up', button:'right', ...pt});
        try{ if(navigator.vibrate) navigator.vibrate(20); }catch(_){}
      }, TOUCH_LONG_PRESS_MS);
    }else if(ts.length >= 2){
      clearLongPress();
      if(touchState.mode === 'drag'){
        const pt = remoteNorm({clientX: touchState.lastX, clientY: touchState.lastY});
        if(remote.heldButtons) remote.heldButtons.delete('left');
        remoteQueue({type:'up', button:'left', ...pt});
      }
      const mid = touchMid(ts[0], ts[1]);
      touchState.mode = 'two_finger';
      touchState.pinchStartDist = touchDist(ts[0], ts[1]);
      touchState.pinchStartScale = remoteView.scale;
      touchState.pinchActive = false;
      touchState.midX = mid.clientX;
      touchState.midY = mid.clientY;
    }
  }, {passive:false});
  paneAddListener(v, 'touchmove', e=>{
    lastTouchAt = performance.now();
    if(touchFocusSwallow || !paneFocused){ e.preventDefault(); return; }
    if(!remote) return;
    const ts = e.touches;
    if(remoteInputBlocked()){
      if(ts.length >= 2 && touchState.mode === 'two_finger'){
        e.preventDefault();
        const mid = touchMid(ts[0], ts[1]);
        const dist = touchDist(ts[0], ts[1]);
        const dx = mid.clientX - touchState.midX;
        const dy = mid.clientY - touchState.midY;
        touchState.midX = mid.clientX;
        touchState.midY = mid.clientY;
        if(!touchState.pinchActive && Math.abs(dist - touchState.pinchStartDist) >= TOUCH_PINCH_DEADZONE){
          touchState.pinchActive = true;
        }
        if(touchState.pinchActive && touchState.pinchStartDist > 0){
          remoteView.scale = Math.min(4, Math.max(1, touchState.pinchStartScale * (dist / touchState.pinchStartDist)));
          remoteView.tx += dx;
          remoteView.ty += dy;
          remoteClampViewPan();
          remoteApplyView();
        }else if(remoteView.scale > 1.01){
          remoteView.tx += dx;
          remoteView.ty += dy;
          remoteClampViewPan();
          remoteApplyView();
        }
      }else if(ts.length === 1 && touchState.mode === 'watch_pan'){
        e.preventDefault();
        const t = ts[0];
        remoteView.tx += t.clientX - touchState.lastX;
        remoteView.ty += t.clientY - touchState.lastY;
        touchState.lastX = t.clientX;
        touchState.lastY = t.clientY;
        remoteClampViewPan();
        remoteApplyView();
      }
      return;
    }
    e.preventDefault();
    if(ts.length === 1 && (touchState.mode === 'pending' || touchState.mode === 'drag')){
      const t = ts[0];
      const moved = Math.hypot(t.clientX - touchState.startX, t.clientY - touchState.startY);
      if(touchState.mode === 'pending' && moved > TOUCH_TAP_SLOP){
        clearLongPress();
        touchState.mode = 'drag';
        const startPt = remoteNorm({clientX: touchState.startX, clientY: touchState.startY});
        if(!remote.heldButtons) remote.heldButtons = new Map();
        remote.heldButtons.set('left', startPt);
        remoteQueue({type:'move', ...startPt});
        remoteQueue({type:'down', button:'left', ...startPt});
      }
      touchState.lastX = t.clientX; touchState.lastY = t.clientY;
      if(touchState.mode === 'drag'){
        const now = performance.now();
        if(now - touchState.lastEmitAt >= 16){
          touchState.lastEmitAt = now;
          const pt = remoteNorm(t);
          if(remote.heldButtons) remote.heldButtons.set('left', pt);
          remoteQueue({type:'move', ...pt});
        }
      }
    }else if(ts.length >= 2 && touchState.mode === 'two_finger'){
      const mid = touchMid(ts[0], ts[1]);
      const dist = touchDist(ts[0], ts[1]);
      const dx = mid.clientX - touchState.midX;
      const dy = mid.clientY - touchState.midY;
      touchState.midX = mid.clientX;
      touchState.midY = mid.clientY;
      if(!touchState.pinchActive && Math.abs(dist - touchState.pinchStartDist) >= TOUCH_PINCH_DEADZONE){
        touchState.pinchActive = true;
      }
      if(touchState.pinchActive && touchState.pinchStartDist > 0){
        remoteView.scale = Math.min(4, Math.max(1, touchState.pinchStartScale * (dist / touchState.pinchStartDist)));
        remoteView.tx += dx;
        remoteView.ty += dy;
        remoteClampViewPan();
        remoteApplyView();
      }else if(Math.abs(dy) >= 1 || Math.abs(dx) >= 1){
        const pt = remoteNorm(mid);
        remoteQueue({
          type: 'wheel',
          delta_y: Math.round(dy * 2.5),
          delta_x: Math.round(-dx * 2.5),
          ...pt,
        });
      }
    }
  }, {passive:false});
  function handleTouchEnd(e){
    lastTouchAt = performance.now();
    if(touchFocusSwallow){
      if(!e.touches || e.touches.length === 0) touchFocusSwallow = false;
      clearLongPress(); touchState.mode = 'idle'; e.preventDefault(); return;
    }
    if(!paneFocused){ clearLongPress(); touchState.mode = 'idle'; return; }
    if(!remote){ clearLongPress(); touchState.mode = 'idle'; return; }
    const remaining = e.touches ? e.touches.length : 0;
    if(remoteInputBlocked()){
      clearLongPress();
      if(touchState.mode === 'two_finger' || touchState.mode === 'watch_pan') e.preventDefault();
      if(remaining === 0) touchState.mode = 'idle';
      else if(touchState.mode === 'two_finger') touchState.mode = 'cooldown';
      return;
    }
    e.preventDefault();
    if(touchState.mode === 'two_finger'){
      if(remaining === 0) touchState.mode = 'idle';
      else touchState.mode = 'cooldown';
      return;
    }
    if(remaining > 0) return;
    clearLongPress();
    if(touchState.mode === 'pending'){
      const pt = remoteNorm({clientX: touchState.startX, clientY: touchState.startY});
      remoteSyncFloatMouseToNorm(pt.nx, pt.ny);
      remoteQueue({type:'move', ...pt});
      remoteQueue({type:'down', button:'left', ...pt});
      remoteQueue({type:'up', button:'left', ...pt});
    }else if(touchState.mode === 'drag'){
      const pt = remoteNorm({clientX: touchState.lastX, clientY: touchState.lastY});
      if(remote.heldButtons) remote.heldButtons.delete('left');
      remoteSyncFloatMouseToNorm(pt.nx, pt.ny);
      remoteQueue({type:'move', ...pt});
      remoteQueue({type:'up', button:'left', ...pt});
    }
    touchState.mode = 'idle';
  }
  paneAddListener(v, 'touchend', handleTouchEnd, {passive:false});
  paneAddListener(v, 'touchcancel', handleTouchEnd, {passive:false});
  paneAddListener(v, 'wheel', e=>{
    // Wheel over an unfocused pane is dropped (no focus steal, no remote
    // input); click the pane first, then wheel goes to the focused pane.
    if(!paneFocused || !remote || remoteInputBlocked()) return;
    e.preventDefault();
    const mult = e.deltaMode === 1 ? 32 : (e.deltaMode === 2 ? 320 : 1);
    remoteQueue({type:'wheel', delta_y: Math.round(-e.deltaY * mult),
      delta_x: Math.round(e.deltaX * mult), ...remoteNorm(e)});
  }, {passive:false});
  const ime = paneById('remoteIme');
  if(ime){
    paneAddListener(ime, 'compositionstart', ()=>{ ime.composing = true; });
    paneAddListener(ime, 'compositionend', e=>{
      ime.composing = false;
      if(paneFocused && remote && !remoteInputBlocked() && e.data) remoteQueue({type:'text', text:e.data});
      ime.value = '';
    });
    paneAddListener(ime, 'input', ()=>{
      // Non-composition text (only when user explicitly focuses ime).
      if(paneFocused && remote && !remoteInputBlocked() && ime.value && !ime.composing){
        remoteQueue({type:'text', text:ime.value}); ime.value='';
      }
    });
  }
  const CODE_MAP = {
    Minus:'-', Equal:'=', BracketLeft:'[', BracketRight:']',
    Backslash:'\\', Semicolon:';', Quote:"'", Backquote:'`',
    Comma:',', Period:'.', Slash:'/', Space:' ',
    Escape:'Escape', Tab:'Tab', Enter:'Enter', NumpadEnter:'Enter',
    Backspace:'Backspace', Delete:'Delete', Insert:'Insert',
    Home:'Home', End:'End', PageUp:'PageUp', PageDown:'PageDown',
    ArrowUp:'ArrowUp', ArrowDown:'ArrowDown',
    ArrowLeft:'ArrowLeft', ArrowRight:'ArrowRight',
    ShiftLeft:'Shift', ShiftRight:'Shift',
    ControlLeft:'Control', ControlRight:'Control',
    AltLeft:'Alt', AltRight:'Alt',
    MetaLeft:'Meta', MetaRight:'Meta',
    CapsLock:'CapsLock',
  };
  function remoteKeyName(e){
    const c = e.code || '';
    if(/^Key[A-Z]$/.test(c)) return c[3].toLowerCase();
    if(/^Digit[0-9]$/.test(c)) return c[5];
    if(/^F([1-9]|1[0-2])$/.test(c)) return c;
    if(CODE_MAP[c]) return CODE_MAP[c];
    return e.key;
  }
  const isAllowedKey = k => !!k && (k.length === 1 || [
    'Escape','Tab','Enter','Backspace','Delete','Insert','Home','End',
    'PageUp','PageDown','ArrowUp','ArrowDown','ArrowLeft','ArrowRight',
    'Shift','Control','Alt','Meta','CapsLock','Space',
    'F1','F2','F3','F4','F5','F6','F7','F8','F9','F10','F11','F12'
  ].includes(k));
  const inField = el => el && (el.tagName==='INPUT' ||
    el.tagName==='TEXTAREA' || el.tagName==='SELECT' ||
    el.isContentEditable);
  paneAddListener(window, 'blur', ()=>remoteReleaseHeldKeys());
  paneAddListener(document, 'visibilitychange', ()=>{
    if(document.hidden) remoteReleaseHeldKeys();
  });
  // Capture phase on window: intercept physical keys before browser/local IME
  // shortcuts (Ctrl+V, Ctrl+W, Space, etc.) and forward scancode-equivalent
  // key_down/key_up so the remote PC's own IME and shortcuts handle them.
  paneAddListener(window, 'keydown', e=>{
    if(!paneFocused || !remote || remoteInputBlocked()) return;
    const ae = document.activeElement;
    if(inField(ae) && ae !== ime) return;
    const key = remoteKeyName(e);
    if(!isAllowedKey(key)) return;
    // 全屏中控（整个多屏容器全屏、不锁键）下 Esc 是浏览器退出
    // 全屏，不要再转发给远端；单格全屏锁键时 fullscreenElement
    // 就是本格 wrap，Esc 照常转发（长按退出由锁键逻辑处理）。
    const fsEl = document.fullscreenElement || document.webkitFullscreenElement;
    if(key === 'Escape' && fsEl && fsEl !== $('remoteWrap')) return;
    e.preventDefault();
    e.stopPropagation();
    if(!remote.heldKeys) remote.heldKeys = new Set();
    remote.heldKeys.add(key);
    remoteQueue({type:'key_down', key});
  }, true);
  paneAddListener(window, 'keyup', e=>{
    if(!paneFocused || !remote || remoteInputBlocked()) return;
    const ae = document.activeElement;
    if(inField(ae) && ae !== ime) return;
    const key = remoteKeyName(e);
    if(!isAllowedKey(key)) return;
    const fsEl = document.fullscreenElement || document.webkitFullscreenElement;
    if(key === 'Escape' && fsEl && fsEl !== $('remoteWrap')) return;
    e.preventDefault();
    e.stopPropagation();
    if(remote.heldKeys) remote.heldKeys.delete(key);
    remoteQueue({type:'key_up', key});
  }, true);
})();
// ---- mobile keyboard trigger & floating mouse (touch-only) ----
let remoteKbOpen = false;
let remoteFloatMouseHidden = false;
try{ remoteFloatMouseHidden = localStorage.getItem('war_float_mouse_hidden') === '1'; }catch(_){}
let remoteFloatState = {
  nx: 0.65,
  ny: 0.55,
  expanded: false,
  initialized: false,
};

function remoteSendKeyTap(key){
  if(!remote || remoteInputBlocked()) return;
  remoteQueue({type:'key_down', key});
  remoteQueue({type:'key_up', key});
}

function remoteAdjustForViewport(){
  const w = $('remoteWrap');
  if(!w) return;
  const vv = window.visualViewport;
  if(!remoteKbOpen || !vv){
    w.classList.remove('kb-open');
    w.style.paddingBottom = '';
    return;
  }
  const kbHeight = Math.max(0, Math.round(window.innerHeight - vv.height - vv.offsetTop));
  if(kbHeight > 80){
    w.classList.add('kb-open');
    w.style.paddingBottom = Math.min(kbHeight, 360) + 'px';
  }else{
    w.classList.remove('kb-open');
    w.style.paddingBottom = '';
  }
}

function remoteEnsureKbUi(){
  const w = $('remoteWrap');
  if(!w) return null;
  const isMobile = remoteIsMobileUi();
  const allowInput = isMobile && !remoteInputBlocked();
  let fab = $('remoteKbFab');
  if(allowInput && !fab){
    fab = document.createElement('button');
    fab.id = 'remoteKbFab';
    fab.type = 'button';
    fab.textContent = '⌨ 键盘';
    paneAddListener(fab, 'click', ev=>{ ev.stopPropagation(); remoteToggleKeyboard(); });
    w.appendChild(fab);
  }
  if(fab) fab.classList.toggle('hidden', !allowInput);
  const kbBtn = $('remoteKbBtn');
  if(kbBtn) kbBtn.classList.toggle('hidden', !allowInput);
  let bar = $('remoteKbBar');
  if(!bar){
    bar = document.createElement('div');
    bar.id = 'remoteKbBar';
    bar.className = 'hidden';
    bar.innerHTML =
      '<input id="remoteMobileKbInput" type="text" autocomplete="off" autocorrect="off" autocapitalize="off" spellcheck="false" enterkeyhint="send" placeholder="点此打字，中文选词后自动发出">' +
      '<button type="button" id="remoteKbBsBtn">退格</button>' +
      '<button type="button" id="remoteKbEnterBtn">回车</button>' +
      '<button type="button" id="remoteKbCloseBtn">收起</button>';
    paneAddListener(bar, 'touchstart', ev=>ev.stopPropagation(), {passive:true});
    paneAddListener(bar, 'mousedown', ev=>ev.stopPropagation());
    paneAddListener(bar, 'click', ev=>ev.stopPropagation());
    w.appendChild(bar);

    const inp = $('remoteMobileKbInput');
    if(inp){
      inp.composing = false;
      paneAddListener(inp, 'compositionstart', ()=>{ inp.composing = true; });
      paneAddListener(inp, 'compositionend', e=>{
        inp.composing = false;
        const text = e.data || inp.value || '';
        if(remote && !remoteInputBlocked() && text) remoteQueue({type:'text', text});
        inp.value = '';
      });
      paneAddListener(inp, 'input', e=>{
        if(!remote || remoteInputBlocked() || inp.composing || (e && e.isComposing)) return;
        const it = (e && e.inputType) || '';
        if(it === 'deleteContentBackward'){
          remoteSendKeyTap('Backspace');
          inp.value = '';
          return;
        }
        if(it === 'insertLineBreak' || it === 'insertParagraph'){
          remoteSendKeyTap('Enter');
          inp.value = '';
          return;
        }
        if(inp.value){
          remoteQueue({type:'text', text: inp.value});
          inp.value = '';
        }
      });
      paneAddListener(inp, 'keydown', e=>{
        if(!remote || remoteInputBlocked() || inp.composing || e.isComposing) return;
        if(e.key === 'Backspace' && !inp.value){
          e.preventDefault();
          remoteSendKeyTap('Backspace');
        }else if(e.key === 'Enter'){
          e.preventDefault();
          if(inp.value){
            remoteQueue({type:'text', text: inp.value});
            inp.value = '';
          }
          remoteSendKeyTap('Enter');
        }else if(e.key === 'Escape'){
          e.preventDefault();
          remoteCloseKeyboard();
        }
      });
    }
    const bs = $('remoteKbBsBtn');
    if(bs) paneAddListener(bs, 'click', ()=>{
      if(remoteInputBlocked()) return;
      remoteSendKeyTap('Backspace');
      const i = $('remoteMobileKbInput'); if(i) i.focus();
    });
    const en = $('remoteKbEnterBtn');
    if(en) paneAddListener(en, 'click', ()=>{
      if(remoteInputBlocked()) return;
      const i = $('remoteMobileKbInput');
      if(remote && i && i.value){ remoteQueue({type:'text', text: i.value}); i.value = ''; }
      remoteSendKeyTap('Enter');
      if(i) i.focus();
    });
    const cl = $('remoteKbCloseBtn');
    if(cl) paneAddListener(cl, 'click', ()=>remoteCloseKeyboard());
  }
  return bar;
}

function remoteOpenKeyboard(){
  if(!remote){ toast('请先连接远程桌面'); return; }
  if(remoteInputBlocked()){
    remoteCloseKeyboard();
    toast('当前为观看模式，无法输入键盘');
    return;
  }
  const bar = remoteEnsureKbUi();
  if(!bar) return;
  remoteKbOpen = true;
  bar.classList.remove('hidden');
  const inp = $('remoteMobileKbInput');
  if(inp){
    inp.focus();
    try{ inp.click(); }catch(_){}
  }
  remoteAdjustForViewport();
}

function remoteCloseKeyboard(){
  remoteKbOpen = false;
  const bar = $('remoteKbBar');
  if(bar) bar.classList.add('hidden');
  const inp = $('remoteMobileKbInput');
  if(inp){ inp.value = ''; inp.composing = false; inp.blur(); }
  remoteAdjustForViewport();
}

function remoteToggleKeyboard(){
  if(remoteKbOpen) remoteCloseKeyboard();
  else remoteOpenKeyboard();
}

function remoteFloatMouseToPx(nx, ny){
  const w = $('remoteWrap'), v = $('remoteVideo'), fm = $('remoteFloatMouse');
  if(!w || !fm || !v) return {x: 16, y: 16};
  const wr = w.getBoundingClientRect();
  const vr = v.getBoundingClientRect();
  const vw = v.videoWidth || 1920, vh = v.videoHeight || 1200;
  const fit = (typeof remotePrefs !== 'undefined' && remotePrefs && remotePrefs.fitMode) || 'contain';
  const scale = fit === 'cover' ? Math.max(vr.width/vw, vr.height/vh) : Math.min(vr.width/vw, vr.height/vh);
  const cw = vw * scale, ch = vh * scale;
  const ox = vr.left - wr.left + (vr.width - cw)/2;
  const oy = vr.top - wr.top + (vr.height - ch)/2;
  const elW = fm.offsetWidth || (remoteFloatState.expanded ? 168 : 46);
  const elH = fm.offsetHeight || (remoteFloatState.expanded ? 156 : 46);
  const maxX = Math.max(0, (wr.width || w.clientWidth || 300) - elW);
  const maxY = Math.max(0, (wr.height || w.clientHeight || 300) - elH);
  return {
    x: Math.min(maxX, Math.max(0, ox + nx * cw - elW / 2)),
    y: Math.min(maxY, Math.max(0, oy + ny * ch - elH / 2)),
  };
}

function remotePositionFloatMouse(){
  const fm = $('remoteFloatMouse');
  if(!fm) return;
  const pos = remoteFloatMouseToPx(remoteFloatState.nx, remoteFloatState.ny);
  fm.style.left = Math.round(pos.x) + 'px';
  fm.style.top = Math.round(pos.y) + 'px';
}

function remoteSyncFloatMouseToNorm(nx, ny){
  if(!remoteIsMobileUi()) return;
  remoteFloatState.nx = Math.min(1, Math.max(0, nx));
  remoteFloatState.ny = Math.min(1, Math.max(0, ny));
  remotePositionFloatMouse();
}

function remoteSendFloatAction(type, extra){
  if(!remote){ toast('请先连接远程桌面'); return; }
  if(remoteInputBlocked()){ toast('当前为观看模式，无法操控鼠标'); return; }
  const pt = {nx: remoteFloatState.nx, ny: remoteFloatState.ny};
  if(type === 'click'){
    const btn = (extra && extra.button) || 'left';
    remoteQueue({type:'move', ...pt});
    remoteQueue({type:'down', button: btn, ...pt});
    remoteQueue({type:'up', button: btn, ...pt});
  }else if(type === 'wheel'){
    remoteQueue({type:'wheel', delta_y: (extra && extra.delta_y) || 0, delta_x: 0, ...pt});
  }
}

function remoteEnsureFloatMouse(){
  const toggleBtn = $('remoteFloatMouseToggle');
  const existing = $('remoteFloatMouse');
  if(!remoteIsMobileUi() || remoteInputBlocked()){
    if(toggleBtn) toggleBtn.classList.add('hidden');
    if(existing) existing.classList.add('hidden');
    return null;
  }
  if(toggleBtn){
    toggleBtn.classList.remove('hidden');
    toggleBtn.textContent = remoteFloatMouseHidden ? '显示悬浮鼠标' : '隐藏悬浮鼠标';
  }
  const w = $('remoteWrap');
  if(!w) return null;
  let fm = $('remoteFloatMouse');
  if(!fm){
    fm = document.createElement('div');
    fm.id = 'remoteFloatMouse';
    fm.innerHTML =
      '<div class="fm-chip" title="拖动定位，轻点展开">🖱</div>' +
      '<div class="fm-panel">' +
        '<div class="fm-head"><span>拖动定位光标</span><button type="button" class="fm-close" aria-label="收起">×</button></div>' +
        '<div class="fm-body">' +
          '<button type="button" class="fm-btn fm-left">左键</button>' +
          '<div class="fm-mid">' +
            '<button type="button" class="fm-btn fm-up">▲</button>' +
            '<button type="button" class="fm-btn fm-middle">中键</button>' +
            '<button type="button" class="fm-btn fm-down">▼</button>' +
          '</div>' +
          '<button type="button" class="fm-btn fm-right">右键</button>' +
        '</div>' +
      '</div>';
    w.appendChild(fm);

    let dragStart = null;
    let moved = false;
    let lastEmit = 0;
    const startDrag = (cx, cy)=>{
      const rect = fm.getBoundingClientRect();
      dragStart = {cx, cy, left: rect.left, top: rect.top};
      moved = false;
    };
    const moveDrag = (cx, cy)=>{
      if(!dragStart) return;
      const dx = cx - dragStart.cx, dy = cy - dragStart.cy;
      if(Math.hypot(dx, dy) > 8) moved = true;
      if(!moved) return;
      const wr = w.getBoundingClientRect();
      const elW = fm.offsetWidth || 46;
      const elH = fm.offsetHeight || 46;
      const nxPx = Math.min(Math.max(0, (wr.width || w.clientWidth || 300) - elW), Math.max(0, dragStart.left - wr.left + dx));
      const nyPx = Math.min(Math.max(0, (wr.height || w.clientHeight || 300) - elH), Math.max(0, dragStart.top - wr.top + dy));
      fm.style.left = Math.round(nxPx) + 'px';
      fm.style.top = Math.round(nyPx) + 'px';
      const center = remoteNorm({clientX: wr.left + nxPx + elW/2, clientY: wr.top + nyPx + elH/2});
      remoteFloatState.nx = center.nx;
      remoteFloatState.ny = center.ny;
      const now = performance.now();
      if(remote && !remoteInputBlocked() && now - lastEmit >= 16){
        lastEmit = now;
        remoteQueue({type:'move', nx: center.nx, ny: center.ny});
      }
    };
    const endDrag = (toggleOnTap)=>{
      const wasMoved = moved;
      dragStart = null;
      if(toggleOnTap && !wasMoved && !remoteFloatState.expanded){
        remoteFloatState.expanded = true;
        fm.classList.add('expanded');
        remotePositionFloatMouse();
      }
    };

    const chip = fm.querySelector('.fm-chip');
    const head = fm.querySelector('.fm-head');
    const stopAll = ev=>{ ev.stopPropagation(); };
    paneAddListener(fm, 'touchstart', stopAll, {passive:false});
    paneAddListener(fm, 'touchmove', stopAll, {passive:false});
    paneAddListener(fm, 'touchend', stopAll, {passive:false});
    paneAddListener(fm, 'mousedown', stopAll);
    paneAddListener(fm, 'click', stopAll);

    if(chip){
      paneAddListener(chip, 'touchstart', ev=>{
        ev.preventDefault(); ev.stopPropagation();
        if(ev.touches && ev.touches[0]) startDrag(ev.touches[0].clientX, ev.touches[0].clientY);
      }, {passive:false});
      paneAddListener(chip, 'touchmove', ev=>{
        ev.preventDefault(); ev.stopPropagation();
        if(ev.touches && ev.touches[0]) moveDrag(ev.touches[0].clientX, ev.touches[0].clientY);
      }, {passive:false});
      paneAddListener(chip, 'touchend', ev=>{
        ev.preventDefault(); ev.stopPropagation();
        endDrag(true);
      }, {passive:false});
      paneAddListener(chip, 'click', ev=>{
        ev.stopPropagation();
        if(!remoteFloatState.expanded){
          remoteFloatState.expanded = true;
          fm.classList.add('expanded');
          remotePositionFloatMouse();
        }
      });
    }
    if(head){
      paneAddListener(head, 'touchstart', ev=>{
        if(ev.target && ev.target.classList && ev.target.classList.contains('fm-close')) return;
        ev.preventDefault(); ev.stopPropagation();
        if(ev.touches && ev.touches[0]) startDrag(ev.touches[0].clientX, ev.touches[0].clientY);
      }, {passive:false});
      paneAddListener(head, 'touchmove', ev=>{
        ev.preventDefault(); ev.stopPropagation();
        if(ev.touches && ev.touches[0]) moveDrag(ev.touches[0].clientX, ev.touches[0].clientY);
      }, {passive:false});
      paneAddListener(head, 'touchend', ev=>{
        ev.stopPropagation();
        endDrag(false);
      }, {passive:false});
    }
    const closeBtn = fm.querySelector('.fm-close');
    if(closeBtn) paneAddListener(closeBtn, 'click', ev=>{
      ev.stopPropagation();
      remoteFloatState.expanded = false;
      fm.classList.remove('expanded');
      remotePositionFloatMouse();
    });
    const bindBtn = (sel, fn)=>{
      const el = fm.querySelector(sel);
      if(!el) return;
      paneAddListener(el, 'click', ev=>{ ev.stopPropagation(); fn(); });
    };
    bindBtn('.fm-left', ()=>remoteSendFloatAction('click', {button:'left'}));
    bindBtn('.fm-right', ()=>remoteSendFloatAction('click', {button:'right'}));
    bindBtn('.fm-middle', ()=>remoteSendFloatAction('click', {button:'middle'}));
    bindBtn('.fm-up', ()=>remoteSendFloatAction('wheel', {delta_y: 120}));
    bindBtn('.fm-down', ()=>remoteSendFloatAction('wheel', {delta_y: -120}));
  }
  fm.classList.toggle('hidden', remoteFloatMouseHidden);
  if(!remoteFloatMouseHidden) remotePositionFloatMouse();
  return fm;
}

function remoteToggleFloatMouse(){
  remoteFloatMouseHidden = !remoteFloatMouseHidden;
  try{ localStorage.setItem('war_float_mouse_hidden', remoteFloatMouseHidden ? '1' : '0'); }catch(_){}
  remoteEnsureFloatMouse();
}


// ---- Draggable & edge-snapping overlays (HUD & Control Center button) ----
const OVERLAY_EDGE_MARGIN = 8;
const OVERLAY_DRAG_THRESHOLD = 5;
const OVERLAY_HUD_KEY = 'war_hud_layout';
const OVERLAY_CC_KEY = 'war_cc_layout';
const OVERLAY_DEFAULT_HUD = {edge: 'left', offset: 0, collapsed: true};
const OVERLAY_DEFAULT_CC = {edge: 'right', offset: 0};

function remoteClampNum(val, min, max){
  if(!Number.isFinite(val)) return min;
  if(max < min) return min;
  return Math.min(max, Math.max(min, val));
}
function remoteLoadOverlayLayout(key, defaults){
  const base = Object.assign({}, defaults);
  try{
    const raw = localStorage.getItem(key);
    if(!raw) return base;
    const obj = JSON.parse(raw);
    if(obj && typeof obj === 'object'){
      if(['left','right','top','bottom'].includes(obj.edge)) base.edge = obj.edge;
      if(Number.isFinite(obj.offset)) base.offset = remoteClampNum(obj.offset, 0, 1);
      if(typeof defaults.collapsed === 'boolean' && typeof obj.collapsed === 'boolean'){
        base.collapsed = obj.collapsed;
      }
    }
  }catch(_){}
  return base;
}
function remoteSaveOverlayLayout(key, layout){
  try{ localStorage.setItem(key, JSON.stringify(layout)); }catch(_){}
}
let remoteHudLayout = remoteLoadOverlayLayout(OVERLAY_HUD_KEY, OVERLAY_DEFAULT_HUD);
let remoteCcLayout = remoteLoadOverlayLayout(OVERLAY_CC_KEY, OVERLAY_DEFAULT_CC);

function remoteSnapToEdge(left, top, elW, elH, wrapW, wrapH, margin = OVERLAY_EDGE_MARGIN){
  const minX = margin, maxX = Math.max(margin, wrapW - elW - margin);
  const minY = margin, maxY = Math.max(margin, wrapH - elH - margin);
  const cx = remoteClampNum(left, minX, maxX);
  const cy = remoteClampNum(top, minY, maxY);
  const dLeft = cx - minX;
  const dRight = maxX - cx;
  const dTop = cy - minY;
  const dBottom = maxY - cy;
  const m = Math.min(dLeft, dRight, dTop, dBottom);
  const spanX = Math.max(1, maxX - minX);
  const spanY = Math.max(1, maxY - minY);
  if(m === dLeft) return {edge: 'left', offset: remoteClampNum((cy - minY) / spanY, 0, 1)};
  if(m === dRight) return {edge: 'right', offset: remoteClampNum((cy - minY) / spanY, 0, 1)};
  if(m === dTop) return {edge: 'top', offset: remoteClampNum((cx - minX) / spanX, 0, 1)};
  return {edge: 'bottom', offset: remoteClampNum((cx - minX) / spanX, 0, 1)};
}
function remoteEdgeLayoutToPx(layout, elW, elH, wrapW, wrapH, margin = OVERLAY_EDGE_MARGIN){
  const minX = margin, maxX = Math.max(margin, wrapW - elW - margin);
  const minY = margin, maxY = Math.max(margin, wrapH - elH - margin);
  const spanX = Math.max(0, maxX - minX);
  const spanY = Math.max(0, maxY - minY);
  const off = remoteClampNum(layout && layout.offset, 0, 1);
  const edge = (layout && layout.edge) || 'left';
  let left = minX, top = minY;
  if(edge === 'left'){ left = minX; top = minY + off * spanY; }
  else if(edge === 'right'){ left = maxX; top = minY + off * spanY; }
  else if(edge === 'top'){ left = minX + off * spanX; top = minY; }
  else if(edge === 'bottom'){ left = minX + off * spanX; top = maxY; }
  return {
    left: Math.round(remoteClampNum(left, minX, maxX)),
    top: Math.round(remoteClampNum(top, minY, maxY)),
  };
}
function remoteCcPanelPosition(btnPos, btnW, btnH, panelW, panelH, wrapW, wrapH, margin = OVERLAY_EDGE_MARGIN){
  const gap = 6;
  const btnCenterX = btnPos.left + btnW / 2;
  const availBelow = Math.max(0, wrapH - (btnPos.top + btnH + gap) - margin);
  const availAbove = Math.max(0, btnPos.top - gap - margin);
  const openBelow = availBelow >= availAbove;
  const maxVert = openBelow ? availBelow : availAbove;
  let left = btnCenterX < wrapW / 2 ? btnPos.left : (btnPos.left + btnW - panelW);
  left = remoteClampNum(left, margin, Math.max(margin, wrapW - panelW - margin));
  let top, maxHeight;
  if(maxVert >= 120 || wrapW - btnW - gap - 2 * margin < Math.min(panelW, 200)){
    maxHeight = Math.max(0, maxVert);
    const h = Math.min(panelH || maxHeight, maxHeight);
    if(openBelow){
      top = btnPos.top + btnH + gap;
    }else{
      top = btnPos.top - gap - h;
    }
    top = remoteClampNum(top, margin, Math.max(margin, wrapH - margin - h));
  }else{
    // Very short viewport with button near vertical center: place panel beside button
    // so it never covers the ⚙ button.
    const placeRight = (wrapW - (btnPos.left + btnW + gap) - margin) >= (btnPos.left - gap - margin);
    left = placeRight ? (btnPos.left + btnW + gap) : (btnPos.left - gap - panelW);
    left = remoteClampNum(left, margin, Math.max(margin, wrapW - panelW - margin));
    maxHeight = Math.max(0, wrapH - 2 * margin);
    const h = Math.min(panelH || maxHeight, maxHeight);
    top = remoteClampNum(btnPos.top, margin, Math.max(margin, wrapH - margin - h));
  }
  return {left: Math.round(left), top: Math.round(top), maxHeight: Math.round(maxHeight)};
}
function remoteGetWrapSize(){
  const w = $('remoteWrap');
  if(!w) return null;
  const cw = w.clientWidth || 0, ch = w.clientHeight || 0;
  if(cw <= 0 || ch <= 0) return null;
  return {wrapW: cw, wrapH: ch};
}
function remotePositionOverlay(el, layout){
  if(!el || !el.style || (el.classList && el.classList.contains && el.classList.contains('hidden'))) return null;
  const sz = remoteGetWrapSize();
  if(!sz) return null;
  const elW = el.offsetWidth || 0;
  const elH = el.offsetHeight || 0;
  const pos = remoteEdgeLayoutToPx(layout, elW, elH, sz.wrapW, sz.wrapH, OVERLAY_EDGE_MARGIN);
  el.style.left = pos.left + 'px';
  el.style.top = pos.top + 'px';
  el.style.right = 'auto';
  el.style.bottom = 'auto';
  return pos;
}
function remotePositionCcPanel(){
  const btn = $('remoteCcBtn'), cc = $('remoteCc');
  if(!btn || !cc || !cc.style || (cc.classList && cc.classList.contains && cc.classList.contains('hidden'))) return null;
  const sz = remoteGetWrapSize();
  if(!sz) return null;
  const btnW = btn.offsetWidth || 34, btnH = btn.offsetHeight || 34;
  const fallback = remoteEdgeLayoutToPx(remoteCcLayout, btnW, btnH, sz.wrapW, sz.wrapH, OVERLAY_EDGE_MARGIN);
  const rawLeft = parseFloat(btn.style.left);
  const rawTop = parseFloat(btn.style.top);
  const btnPos = {
    left: Number.isFinite(rawLeft) ? rawLeft : fallback.left,
    top: Number.isFinite(rawTop) ? rawTop : fallback.top,
  };
  // Measure natural panel height without stale inline maxHeight from a previous corner.
  cc.style.maxHeight = 'none';
  const panelW = cc.offsetWidth || 268;
  const panelH = cc.scrollHeight || cc.offsetHeight || 300;
  const pos = remoteCcPanelPosition(
    btnPos, btnW, btnH, panelW, panelH, sz.wrapW, sz.wrapH, OVERLAY_EDGE_MARGIN
  );
  cc.style.left = pos.left + 'px';
  cc.style.top = pos.top + 'px';
  cc.style.right = 'auto';
  cc.style.bottom = 'auto';
  cc.style.maxHeight = pos.maxHeight + 'px';
  return pos;
}
function remotePositionOverlays(){
  remotePositionOverlay($('remoteHud'), remoteHudLayout);
  remotePositionOverlay($('remoteCcBtn'), remoteCcLayout);
  remotePositionCcPanel();
}
function remoteBindDraggableOverlay(el, getLayout, saveKey, onTap, onAfterMove){
  if(!el || !el.addEventListener || el._oarDraggableBound) return;
  el._oarDraggableBound = true;
  let drag = null;
  let suppressClick = false;
  const stopBubble = ev=>{ if(ev && ev.stopPropagation) ev.stopPropagation(); };
  const start = (clientX, clientY)=>{
    const sz = remoteGetWrapSize();
    if(!sz) return;
    const layout = getLayout();
    const cur = remoteEdgeLayoutToPx(layout, el.offsetWidth || 0, el.offsetHeight || 0, sz.wrapW, sz.wrapH, OVERLAY_EDGE_MARGIN);
    const left = Number.isFinite(parseFloat(el.style.left)) ? parseFloat(el.style.left) : cur.left;
    const top = Number.isFinite(parseFloat(el.style.top)) ? parseFloat(el.style.top) : cur.top;
    drag = {x0: clientX, y0: clientY, left0: left, top0: top, moved: false};
  };
  const move = (clientX, clientY)=>{
    if(!drag) return;
    const dx = clientX - drag.x0, dy = clientY - drag.y0;
    if(!drag.moved && Math.hypot(dx, dy) < OVERLAY_DRAG_THRESHOLD) return;
    if(!drag.moved){
      drag.moved = true;
      if(el.classList && el.classList.add) el.classList.add('is-dragging');
    }
    const sz = remoteGetWrapSize();
    if(!sz) return;
    const elW = el.offsetWidth || 0, elH = el.offsetHeight || 0;
    const nx = remoteClampNum(drag.left0 + dx, OVERLAY_EDGE_MARGIN, Math.max(OVERLAY_EDGE_MARGIN, sz.wrapW - elW - OVERLAY_EDGE_MARGIN));
    const ny = remoteClampNum(drag.top0 + dy, OVERLAY_EDGE_MARGIN, Math.max(OVERLAY_EDGE_MARGIN, sz.wrapH - elH - OVERLAY_EDGE_MARGIN));
    el.style.left = Math.round(nx) + 'px';
    el.style.top = Math.round(ny) + 'px';
    el.style.right = 'auto';
    el.style.bottom = 'auto';
    if(onAfterMove) onAfterMove();
  };
  const end = (fromTouch)=>{
    if(!drag) return;
    const d = drag; drag = null;
    if(el.classList && el.classList.remove) el.classList.remove('is-dragging');
    if(d.moved){
      suppressClick = true;
      const sz = remoteGetWrapSize();
      if(sz){
        const curLeft = parseFloat(el.style.left);
        const curTop = parseFloat(el.style.top);
        const snapped = remoteSnapToEdge(
          Number.isFinite(curLeft) ? curLeft : d.left0,
          Number.isFinite(curTop) ? curTop : d.top0,
          el.offsetWidth || 0, el.offsetHeight || 0,
          sz.wrapW, sz.wrapH, OVERLAY_EDGE_MARGIN
        );
        const layout = getLayout();
        layout.edge = snapped.edge;
        layout.offset = snapped.offset;
        remoteSaveOverlayLayout(saveKey, layout);
        remotePositionOverlay(el, layout);
        if(onAfterMove) onAfterMove();
      }
      setTimeout(()=>{ suppressClick = false; }, 120);
    }else if(fromTouch){
      suppressClick = true;
      if(onTap) onTap();
      setTimeout(()=>{ suppressClick = false; }, 350);
    }
  };

  paneAddListener(el, 'mousedown', ev=>{
    stopBubble(ev);
    if(ev.button !== undefined && ev.button !== 0) return;
    if(ev.preventDefault) ev.preventDefault();
    start(ev.clientX, ev.clientY);
    const onWinMove = mev=>{ stopBubble(mev); move(mev.clientX, mev.clientY); };
    const onWinUp = uev=>{
      stopBubble(uev);
      window.removeEventListener('mousemove', onWinMove);
      window.removeEventListener('mouseup', onWinUp);
      end(false);
    };
    paneAddListener(window, 'mousemove', onWinMove);
    paneAddListener(window, 'mouseup', onWinUp);
  });
  paneAddListener(el, 'touchstart', ev=>{
    stopBubble(ev);
    if(ev.preventDefault) ev.preventDefault();
    if(ev.touches && ev.touches[0]) start(ev.touches[0].clientX, ev.touches[0].clientY);
  }, {passive: false});
  paneAddListener(el, 'touchmove', ev=>{
    stopBubble(ev);
    if(ev.preventDefault) ev.preventDefault();
    if(ev.touches && ev.touches[0]) move(ev.touches[0].clientX, ev.touches[0].clientY);
  }, {passive: false});
  paneAddListener(el, 'touchend', ev=>{
    stopBubble(ev);
    if(ev.preventDefault) ev.preventDefault();
    end(true);
  }, {passive: false});
  paneAddListener(el, 'touchcancel', ev=>{
    stopBubble(ev);
    end(false);
  }, {passive: false});
  paneAddListener(el, 'click', ev=>{
    stopBubble(ev);
    if(suppressClick){
      suppressClick = false;
      if(ev.preventDefault) ev.preventDefault();
      return;
    }
    if(onTap) onTap();
  });
}
function remoteToggleHudCollapse(){
  const hud = $('remoteHud');
  remoteHudLayout.collapsed = !remoteHudLayout.collapsed;
  remoteSaveOverlayLayout(OVERLAY_HUD_KEY, remoteHudLayout);
  if(hud && hud.classList && typeof hud.classList.toggle === 'function'){
    hud.classList.toggle('is-collapsed', !!remoteHudLayout.collapsed);
  }
  remotePositionOverlay(hud, remoteHudLayout);
}
function remoteResetOverlayPositions(){
  remoteHudLayout = Object.assign({}, OVERLAY_DEFAULT_HUD);
  remoteCcLayout = Object.assign({}, OVERLAY_DEFAULT_CC);
  try{
    localStorage.removeItem(OVERLAY_HUD_KEY);
    localStorage.removeItem(OVERLAY_CC_KEY);
  }catch(_){}
  const hud = $('remoteHud');
  if(hud && hud.classList && typeof hud.classList.toggle === 'function'){
    hud.classList.toggle('is-collapsed', !!remoteHudLayout.collapsed);
  }
  remotePositionOverlays();
  if(typeof toast === 'function') toast('已恢复状态框和控制中心到默认位置');
}

// ---- Connection Diagnostics Panel (read-only telemetry + sanitized export) ----
const DIAG_MAX_EVENTS = 20;
function remoteRecordDiagEvent(cur, reason, text){
  if(!cur) return;
  if(!Array.isArray(cur.diagEvents)) cur.diagEvents = [];
  cur.diagEvents.push({at: Date.now(), reason: String(reason || 'unknown'), text: String(text || '')});
  if(cur.diagEvents.length > DIAG_MAX_EVENTS){
    cur.diagEvents.splice(0, cur.diagEvents.length - DIAG_MAX_EVENTS);
  }
}
function remoteEvalDiagHealth(cur, sample){
  if(!cur) return {level:'off', label:'未连接', summary:'连接一台电脑后，这里会自动诊断链路和画质。'};
  const route = cur.videoMetrics?.route || null;
  if(!route){
    return {level:'warn', label:'等待画面', summary:'正在建立画面连接，暂未收到实时视频数据。'};
  }
  const issues = [];
  let level = 'ok';
  const bump = (lvl, msg)=>{
    if(lvl === 'err') level = 'err';
    else if(lvl === 'warn' && level === 'ok') level = 'warn';
    if(msg) issues.push(msg);
  };
  const lag = sample?.lagMs;
  if(Number.isFinite(lag)){
    if(lag > 120) bump('err', '缓冲偏高（'+Math.round(lag)+' ms）');
    else if(lag > 60) bump('warn', '缓冲略有升高（'+Math.round(lag)+' ms）');
  }
  const rtt = route === 'p2p' ? cur.rttMs : null;
  if(Number.isFinite(rtt)){
    if(rtt > 150) bump('err', '延迟偏高（'+Math.round(rtt)+' ms）');
    else if(rtt > 80) bump('warn', '延迟一般（'+Math.round(rtt)+' ms）');
  }
  const jitter = sample?.jitterMs;
  if(Number.isFinite(jitter)){
    if(jitter >= 30) bump('err', '抖动偏大（'+jitter.toFixed(1)+' ms）');
    else if(jitter >= 15) bump('warn', '抖动略有波动（'+jitter.toFixed(1)+' ms）');
  }
  const loss = sample?.lossPct;
  if(Number.isFinite(loss)){
    if(loss >= 5) bump('err', '丢包严重（'+loss.toFixed(1)+'%）');
    else if(loss >= 1) bump('warn', '出现少量丢包（'+loss.toFixed(1)+'%）');
  }
  const freezes = sample?.freezes;
  if(Number.isFinite(freezes)){
    if(freezes >= 2) bump('err', '画面频繁卡顿（本窗 '+freezes+' 次）');
    else if(freezes === 1) bump('warn', '画面轻微卡顿（本窗 1 次）');
  }
  if(cur.autoQos === false && cur.manualCongested){
    bump('warn', '手动锁档下网络吃紧');
  }
  const target = cur.manualTarget || cur;
  if(!cur.idle && Number.isFinite(sample?.mbps) && Number.isFinite(target?.bitrate_kbps) && target.bitrate_kbps > 0){
    const targetMbps = target.bitrate_kbps / 1000;
    const actualFps = remoteEffectiveFps(sample);
    if(sample.mbps < targetMbps * 0.5 && Number.isFinite(actualFps) && Number.isFinite(target?.fps) && actualFps < target.fps * 0.65){
      bump('warn', '实收码率/帧率低于目标');
    }
  }
  const routeTxt = route === 'p2p' ? 'P2P 直连' : (cur.channel === 'relay443' ? '443 中继播放' : '中继播放（WHEP）');
  if(level === 'ok'){
    const note = route === 'p2p' ? '，延迟和缓冲正常，画面顺畅。' : '，当前画面稳定（走中继延迟通常会比直连略高）。';
    return {level:'ok', label:'连接顺畅', summary:'当前'+routeTxt+note};
  }
  const advice = route === 'whep'
    ? '建议检查双方网络或切到「流畅」档。'
    : (cur.autoQos === false ? '建议降低画质或点「恢复自动画质」。' : '系统会自动适配画质，若持续卡顿可切到「流畅」档。');
  return {
    level,
    label: level === 'err' ? '连接偏卡' : '略有波动',
    summary: '当前'+routeTxt+'，'+issues.join('、')+'。'+advice,
  };
}
function remoteDiagChannelStates(cur){
  const dcState = cur?.p2pDc?.readyState || 'unavailable';
  const dcOpen = !!(cur && cur.p2pDc && dcState === 'open');
  const watch = cur ? (cur.mode === 'watch') : remoteIsWatchMode();
  const audioOn = typeof remoteAudioOn !== 'undefined' ? !!remoteAudioOn : false;
  const audioCtxState = (typeof remoteAudioCtx !== 'undefined' && remoteAudioCtx && remoteAudioCtx.state)
    ? String(remoteAudioCtx.state) : 'uninitialized';
  const audioReady = dcOpen && audioOn;
  const audioLabel = !cur ? '未连接'
    : (!dcOpen ? '未就绪（需直连）'
    : (audioOn ? '传输中' : '已静音（就绪）'));
  const clipLabel = !cur ? '未连接'
    : (!dcOpen ? '未就绪（需直连）'
    : (watch ? '只读接收（观看模式）' : '双向就绪'));
  const fileLabel = !cur ? '未连接'
    : (!dcOpen ? '未就绪（需直连）'
    : (watch ? '仅下载（观看模式）' : '双向就绪'));
  return {
    dcState, dcOpen, watch,
    audio: { enabled: audioOn, state: audioCtxState, ready: audioReady, label: audioLabel },
    clipboard: {
      ready: dcOpen,
      mode: watch ? 'receive_only' : 'bidirectional',
      label: clipLabel,
      last_sync_dir: cur?.lastClipSync?.dir || null,
      last_sync_kind: cur?.lastClipSync?.kind || null,
    },
    file: {
      ready: dcOpen,
      mode: watch ? 'download_only' : 'bidirectional',
      label: fileLabel,
    },
  };
}
function remotePercentile(values, p){
  if(!Array.isArray(values) || !values.length) return null;
  const sorted = values.filter(Number.isFinite).slice().sort((a,b)=>a-b);
  if(!sorted.length) return null;
  const clamped = Math.max(0, Math.min(100, Number(p) || 0));
  if(clamped === 0) return sorted[0];
  const idx = Math.max(0, Math.min(sorted.length - 1, Math.ceil((clamped / 100) * sorted.length) - 1));
  return sorted[idx];
}
function remoteRecordRenderInterval(binding, nowMs, targetFps, receiveTimeMs){
  if(!binding || !Number.isFinite(nowMs)) return;
  if(Number.isFinite(binding.lastRenderTs) && nowMs > binding.lastRenderTs){
    const dt = nowMs - binding.lastRenderTs;
    if(!Array.isArray(binding.renderIntervals)) binding.renderIntervals = [];
    binding.renderIntervals.push(dt);
    if(binding.renderIntervals.length > 60){
      binding.renderIntervals.splice(0, binding.renderIntervals.length - 60);
    }
    const fps = Number.isFinite(targetFps) && targetFps > 0 ? targetFps : 30;
    const stallThreshold = Math.max(100, (1000 / fps) * 2.5);
    if(dt > stallThreshold){
      binding.renderStalls = (binding.renderStalls || 0) + 1;
    }
  }
  binding.lastRenderTs = nowMs;
  if(Number.isFinite(receiveTimeMs)){
    if(Number.isFinite(binding.lastRxTs) && receiveTimeMs > binding.lastRxTs){
      if(!Array.isArray(binding.rxIntervals)) binding.rxIntervals = [];
      binding.rxIntervals.push(receiveTimeMs - binding.lastRxTs);
      if(binding.rxIntervals.length > 60){
        binding.rxIntervals.splice(0, binding.rxIntervals.length - 60);
      }
    }
    binding.lastRxTs = receiveTimeMs;
  }
}
function remoteRenderTimingStats(binding, video){
  const rvfcSupported = !!(video && typeof video.requestVideoFrameCallback === 'function');
  const intervals = Array.isArray(binding?.renderIntervals) ? binding.renderIntervals : [];
  const p50 = remotePercentile(intervals, 50);
  const p95 = remotePercentile(intervals, 95);
  const activeFps = (Number.isFinite(p50) && p50 > 0) ? Number((1000 / p50).toFixed(1)) : null;
  const rxIntervals = Array.isArray(binding?.rxIntervals) ? binding.rxIntervals : [];
  const rxP50 = remotePercentile(rxIntervals, 50);
  const rxP95 = remotePercentile(rxIntervals, 95);
  return {
    rvfc_supported: rvfcSupported,
    sample_count: intervals.length,
    interval_p50_ms: Number.isFinite(p50) ? Number(p50.toFixed(1)) : null,
    interval_p95_ms: Number.isFinite(p95) ? Number(p95.toFixed(1)) : null,
    active_fps: activeFps,
    stall_count: Number.isFinite(binding?.renderStalls) ? binding.renderStalls : 0,
    rx_sample_count: rxIntervals.length,
    rx_interval_p50_ms: Number.isFinite(rxP50) ? Number(rxP50.toFixed(1)) : null,
    rx_interval_p95_ms: Number.isFinite(rxP95) ? Number(rxP95.toFixed(1)) : null,
  };
}
function remoteSanitizeStageStat(st){
  if(!st || typeof st !== 'object') return null;
  const p50 = Number.isFinite(st.p50) && st.p50 >= 0 ? Number(st.p50.toFixed(2)) : null;
  const p95 = Number.isFinite(st.p95) && st.p95 >= 0 ? Number(st.p95.toFixed(2)) : null;
  const n = Number.isFinite(st.n) && st.n >= 0 ? Math.floor(st.n) : null;
  if(p50 == null && p95 == null) return null;
  return { p50, p95, n };
}
function remoteSanitizeFrameTiming(ft){
  if(!ft || typeof ft !== 'object') return null;
  return {
    clock: typeof ft.clock === 'string' && ft.clock === 'sender_monotonic' ? 'sender_monotonic' : 'unknown',
    sample_stride: Number.isFinite(ft.sample_stride) && ft.sample_stride >= 1 ? Math.floor(ft.sample_stride) : null,
    window_capacity: Number.isFinite(ft.window_capacity) && ft.window_capacity >= 1 ? Math.floor(ft.window_capacity) : null,
    capture_wait_ms: remoteSanitizeStageStat(ft.capture_wait_ms),
    encode_ms: remoteSanitizeStageStat(ft.encode_ms),
    queue_wait_ms: remoteSanitizeStageStat(ft.queue_wait_ms),
    tx_interval_ms: remoteSanitizeStageStat(ft.tx_interval_ms),
    tx_pace_ms: remoteSanitizeStageStat(ft.tx_pace_ms),
    pts_drift_ms: remoteSanitizeStageStat(ft.pts_drift_ms),
  };
}
function remoteEstimateE2e(cur, sample, ft){
  const route = cur?.videoMetrics?.route || null;
  const method = 'estimated_rtt_half_plus_local_stages';
  if(route !== 'p2p' || !Number.isFinite(cur?.rttMs) || !ft){
    return { p50_ms: null, method, label: '估算值（数据不足，非真实 glass-to-glass）' };
  }
  if(!Number.isFinite(ft.encode_ms?.p50)){
    return { p50_ms: null, method, label: '估算值（缺少编码分段，非真实 glass-to-glass）' };
  }
  const queueP50 = Number.isFinite(ft.queue_wait_ms?.p50) ? ft.queue_wait_ms.p50 : 0;
  const lag = Number.isFinite(sample?.lagMs) ? sample.lagMs : 0;
  const est = ft.encode_ms.p50 + queueP50 + (cur.rttMs / 2) + lag;
  return {
    p50_ms: Number(est.toFixed(1)),
    method,
    label: '估算值（编码+队列等待+RTT/2+缓冲，不含采集等待，非真实 glass-to-glass）',
  };
}
function remoteBuildDiagSummary(cur = remote){
  const m = cur?.videoMetrics || null;
  const sample = m?.sample || null;
  const route = m?.route || null;
  const target = cur ? (cur.manualTarget || cur) : null;
  const video = $('remoteVideo');
  const ch = remoteDiagChannelStates(cur);
  const health = remoteEvalDiagHealth(cur, sample);
  const frameTiming = route === 'p2p' ? remoteSanitizeFrameTiming(cur?.frameTiming) : null;
  const bwe = route === 'p2p' ? remoteSanitizeBwe(cur?.bwe) : null;
  const pacer = route === 'p2p' ? remoteSanitizePacer(cur?.pacer) : null;
  const renderTiming = remoteRenderTimingStats(m, video);
  const e2eEstimate = remoteEstimateE2e(cur, sample, frameTiming);
  const events = Array.isArray(cur?.diagEvents)
    ? cur.diagEvents.slice(-10).map(e=>({
        at: Number.isFinite(e.at) ? new Date(e.at).toISOString() : null,
        reason: e.reason,
        text: e.text,
      }))
    : [];
  const lastEvent = events.length ? events[events.length - 1] : null;
  const numOrNull = (v, d=null)=>Number.isFinite(v) ? (d != null ? Number(v.toFixed(d)) : v) : null;
  const missing = [];
  if(cur){
    if(route === 'p2p' && !Number.isFinite(cur.rttMs)) missing.push('rtt_ms');
    if(route !== 'p2p') missing.push('rtt_ms(仅P2P提供)', 'capture_ms(仅P2P提供)', 'encode_ms(仅P2P提供)');
    if(!Number.isFinite(sample?.jitterMs)) missing.push('jitter_ms');
    if(!Number.isFinite(sample?.lossPct)) missing.push('packet_loss_pct');
    if(!Number.isFinite(sample?.decodeFps)) missing.push('decode_fps');
    if(!Number.isFinite(sample?.renderFps)) missing.push('render_fps');
    if(!Number.isFinite(sample?.mbps)) missing.push('mbps_received');
    if(!cur.encoder) missing.push('encoder');
    if(!sample?.codec) missing.push('codec');
    if(!frameTiming) missing.push('frame_timing(被控端未上报分段p50/p95)');
    if(!renderTiming.rvfc_supported) missing.push('rvfc_render_interval(浏览器不支持rVFC)');
    missing.push('capture_ms_work(无独立采集工作量测量，已拆出capture_wait_ms)');
    missing.push('glass_to_glass_measured(跨设备单向延迟不可实测，仅提供估算)');
    missing.push('server_downgrade_reason(协议未透传，由前端事件推断)');
  }
  const platform = cur ? (remoteIsMacHost() ? 'mac' : 'win') : 'unknown';
  const channel = cur ? (cur.channel === 'relay443' ? 'relay443' : (cur.channel ? String(cur.channel) : 'direct')) : 'unknown';
  return {
    schema_version: 1,
    generated_at: new Date().toISOString(),
    connected: !!cur,
    platform,
    mode: cur ? (cur.mode === 'watch' ? 'watch' : 'control') : null,
    route,
    channel,
    health: {
      level: health.level,
      label: health.label,
      summary: health.summary,
    },
    network: {
      rtt_ms: route === 'p2p' ? numOrNull(cur?.rttMs, 1) : null,
      jitter_ms: numOrNull(sample?.jitterMs, 2),
      packet_loss_pct: numOrNull(sample?.lossPct, 2),
      packets_lost_window: numOrNull(sample?.packetsLostDelta, 0),
      packets_received_window: numOrNull(sample?.packetsReceivedDelta, 0),
      packets_lost_total: numOrNull(sample?.packetsLostTotal, 0),
      packets_received_total: numOrNull(sample?.packetsReceivedTotal, 0),
      lag_ms: numOrNull(sample?.lagMs, 1),
      jb_min_ms: numOrNull(sample?.jbMinMs, 1),
      assembly_ms: numOrNull(sample?.assemblyMs, 1),
    },
    video: {
      actual_fps_remote: route === 'p2p' ? numOrNull(cur?.actual_fps, 1) : null,
      decode_fps: numOrNull(sample?.decodeFps, 1),
      decode_ms: numOrNull(sample?.decodeMs, 1),
      render_fps: numOrNull(sample?.renderFps, 1),
      target_fps: numOrNull(target?.fps, 0),
      mbps_received: numOrNull(sample?.mbps, 2),
      target_bitrate_kbps: numOrNull(target?.bitrate_kbps, 0),
      stream_w: numOrNull(cur?.stream_w, 0),
      stream_h: numOrNull(cur?.stream_h, 0),
      video_w: numOrNull(sample?.frameWidth || video?.videoWidth, 0),
      video_h: numOrNull(sample?.frameHeight || video?.videoHeight, 0),
      screen_w: numOrNull(cur?.real_w, 0),
      screen_h: numOrNull(cur?.real_h, 0),
      freezes_window: numOrNull(sample?.freezes, 0),
      freeze_ms_window: numOrNull(sample?.freezeMs, 0),
      frames_dropped_window: numOrNull(sample?.framesDropped, 0),
      capture_ms: route === 'p2p' ? numOrNull(cur?.capture_ms, 1) : null,
      encode_ms: route === 'p2p' ? numOrNull(cur?.encode_ms, 1) : null,
      encoder_raw: cur?.encoder || null,
      encoder_label: cur?.encoder ? remoteEncoderTxt(cur.encoder) : null,
      codec: sample?.codec || null,
      idle: route === 'p2p' ? !!cur?.idle : false,
    },
    channels: {
      datachannel_state: ch.dcState,
      audio: { enabled: ch.audio.enabled, state: ch.audio.state, ready: ch.audio.ready },
      clipboard: {
        ready: ch.clipboard.ready,
        mode: ch.clipboard.mode,
        last_sync_dir: ch.clipboard.last_sync_dir,
        last_sync_kind: ch.clipboard.last_sync_kind,
      },
      file: { ready: ch.file.ready, mode: ch.file.mode },
    },
    qos: {
      auto_qos: cur ? (cur.autoQos !== false) : null,
      manual_congested: cur ? !!cur.manualCongested : false,
      tier: numOrNull(cur?.tier, 0),
      downgrade_reason: cur?.downgradeReason || (lastEvent ? lastEvent.reason : null),
      downgrade_reason_source: cur?.downgradeReason ? 'server' : (lastEvent ? 'client_inferred' : null),
      recent_events: events,
    },
    bwe,
    pacer,
    jitter_target_ms: Number.isFinite(m?.jitterTargetMs) ? m.jitterTargetMs : null,
    frame_timing: frameTiming,
    render_timing: renderTiming,
    e2e_estimate: e2eEstimate,
    missing_fields: missing,
  };
}
function remoteEscHtml(s){
  return String(s ?? '').replace(/&/g,'&amp;').replace(/</g,'&lt;').replace(/>/g,'&gt;').replace(/"/g,'&quot;');
}
function remoteEnsureDiagUi(){
  const cc = $('remoteCc');
  if(!cc || typeof cc.appendChild !== 'function') return null;
  let sec = $('ccDiagSec');
  if(sec) return sec;
  sec = document.createElement('div');
  sec.id = 'ccDiagSec';
  sec.className = 'cc-sec';
  sec.innerHTML =
    '<div class="cc-title"><span>连接诊断</span><span class="cc-badge off" id="ccDiagBadge">未连接</span></div>'+
    '<div class="diag-summary-box"><div class="diag-summary-text" id="ccDiagSummary">连接一台电脑后，这里会自动诊断链路和画质。</div></div>'+
    '<details class="diag-details" id="ccDiagDetails">'+
      '<summary>技术细节（默认折叠）</summary>'+
      '<div class="diag-rows" id="ccDiagBody"></div>'+
    '</details>'+
    '<div class="cc-grid diag-actions">'+
      '<button type="button" class="cc-btn" id="ccDiagCopyBtn">复制诊断摘要</button>'+
      '<button type="button" class="cc-btn" id="ccDiagExportBtn">导出 JSON</button>'+
    '</div>';
  cc.appendChild(sec);
  const copyBtn = $('ccDiagCopyBtn'), exportBtn = $('ccDiagExportBtn');
  if(copyBtn) paneAddListener(copyBtn, 'click', ()=>remoteCopyDiagSummary());
  if(exportBtn) paneAddListener(exportBtn, 'click', ()=>remoteExportDiagSummary());
  return sec;
}
function remoteRenderDiagUi(){
  const sec = remoteEnsureDiagUi();
  if(!sec) return;
  const s = remoteBuildDiagSummary(remote);
  const badge = $('ccDiagBadge');
  if(badge){
    badge.textContent = s.health.label;
    badge.className = 'cc-badge' + (s.health.level === 'ok' ? '' : (s.health.level === 'warn' ? ' warn' : (s.health.level === 'err' ? ' err' : ' off')));
  }
  const sum = $('ccDiagSummary');
  if(sum) sum.textContent = s.health.summary;
  const body = $('ccDiagBody');
  if(!body) return;
  const fmt = (v, unit='', digits=0)=>Number.isFinite(v) ? v.toFixed(digits)+unit : '—';
  const fmtPair = (st)=>st && (Number.isFinite(st.p50) || Number.isFinite(st.p95))
    ? fmt(st.p50, '', 2)+' / '+fmt(st.p95, ' ms', 2) : '—';
  const row = (k, v, cls)=>'<div class="diag-row"><span class="diag-k">'+remoteEscHtml(k)+'</span><span class="diag-v'+(cls?' '+cls:'')+'">'+remoteEscHtml(v)+'</span></div>';
  const routeTxt = s.route === 'p2p' ? 'P2P 直连' : (s.route === 'whep' ? '中继播放（WHEP）' : '等待画面');
  const sigTxt = s.channel === 'relay443' ? '443 中继' : (s.channel === 'direct' ? '直连' : '未知');
  const ch = remoteDiagChannelStates(remote);
  const lagCls = !Number.isFinite(s.network.lag_ms) ? '' : (s.network.lag_ms < 60 ? 'ok' : (s.network.lag_ms < 120 ? 'warn' : 'err'));
  const lossCls = !Number.isFinite(s.network.packet_loss_pct) ? '' : (s.network.packet_loss_pct < 1 ? 'ok' : (s.network.packet_loss_pct < 5 ? 'warn' : 'err'));
  const jitCls = !Number.isFinite(s.network.jitter_ms) ? '' : (s.network.jitter_ms < 15 ? 'ok' : (s.network.jitter_ms < 30 ? 'warn' : 'err'));
  const rttCls = !Number.isFinite(s.network.rtt_ms) ? '' : (s.network.rtt_ms < 80 ? 'ok' : (s.network.rtt_ms < 150 ? 'warn' : 'err'));
  const resTxt = (s.video.stream_w && s.video.stream_h)
    ? s.video.stream_w+'×'+s.video.stream_h
    : ((s.video.video_w && s.video.video_h) ? s.video.video_w+'×'+s.video.video_h : '未知');
  const encTxt = s.video.encoder_label
    ? (s.video.codec ? s.video.encoder_label+' ('+s.video.codec+')' : s.video.encoder_label)
    : (s.video.codec || '未知');
  const fpsTxt = fmt(s.video.target_fps, '', 0)+' / '+fmt(s.video.decode_fps, '', 1)+' / '+fmt(s.video.render_fps, '', 1);
  const bweMbps = Number.isFinite(s.bwe?.estimated_bps) ? s.bwe.estimated_bps / 1e6 : null;
  const bwTxt = fmt(bweMbps, '', 2)+' / '+fmt(Number.isFinite(s.video.target_bitrate_kbps)?s.video.target_bitrate_kbps/1000:null, '', 2)+' / '+fmt(s.video.mbps_received, ' Mbps', 2);
  const ft = s.frame_timing;
  const rt = s.render_timing;
  const rvfcTxt = rt && rt.sample_count > 0
    ? fmt(rt.interval_p50_ms, '', 1)+' / '+fmt(rt.interval_p95_ms, ' ms', 1)+'（累计卡顿 '+rt.stall_count+'）'
    : '—';
  const e2eTxt = Number.isFinite(s.e2e_estimate?.p50_ms)
    ? '~'+s.e2e_estimate.p50_ms.toFixed(1)+' ms（估算）' : '—';
  let eventsHtml = '';
  if(s.qos.recent_events.length){
    eventsHtml = '<div class="diag-subhead">画质/降档记录</div><ul class="diag-events">' +
      s.qos.recent_events.slice(-5).reverse().map(e=>'<li>'+remoteEscHtml(e.text)+'</li>').join('') +
      '</ul>';
  }else{
    eventsHtml = '<div class="diag-subhead">画质/降档记录</div><div class="diag-row"><span class="diag-k">原因</span><span class="diag-v">暂无降档或异常事件</span></div>';
  }
  body.innerHTML =
    row('画面路径', routeTxt) +
    row('信令通道', sigTxt) +
    row('往返延迟', fmt(s.network.rtt_ms, ' ms', 0), rttCls) +
    row('播放缓冲', fmt(s.network.lag_ms, ' ms', 0), lagCls) +
    row('网络抖动', fmt(s.network.jitter_ms, ' ms', 1), jitCls) +
    row('丢包率（本窗）', fmt(s.network.packet_loss_pct, '%', 2), lossCls) +
    row('帧率 目标/解码/呈现(窗均)', fpsTxt + (s.video.idle ? '（静止节能，非卡顿）' : '')) +
    row('rVFC 活跃帧率(1000/p50)', fmt(rt?.active_fps, ' fps', 1)) +
    row('码率 BWE/目标/实收', bwTxt) +
    row('抖动缓冲目标', fmt(s.jitter_target_ms, ' ms', 0)) +
    row('分辨率', resTxt) +
    row('编码器', encTxt) +
    row('卡顿（本窗）', fmt(s.video.freezes_window, ' 次', 0)+' / '+fmt(s.video.freeze_ms_window, ' ms', 0)) +
    row('丢帧（本窗）', fmt(s.video.frames_dropped_window, ' 帧', 0)) +
    row('采/编平均耗时', fmt(s.video.capture_ms, ' ms', 0)+' / '+fmt(s.video.encode_ms, ' ms', 0)) +
    '<div class="diag-subhead">分段耗时 p50 / p95（本地单调时钟）</div>' +
    row('采集等待', fmtPair(ft?.capture_wait_ms)) +
    row('编码耗时', fmtPair(ft?.encode_ms)) +
    row('发送队列等待', fmtPair(ft?.queue_wait_ms)) +
    row('发送帧间隔 / 节流', fmtPair(ft?.tx_interval_ms) + ' | ' + fmtPair(ft?.tx_pace_ms)) +
    row('RTP 时间戳漂移', fmtPair(ft?.pts_drift_ms)) +
    row('组帧 / 缓冲下限 / 解码', fmt(s.network.assembly_ms, ' ms', 1)+' / '+fmt(s.network.jb_min_ms, ' ms', 1)+' / '+fmt(s.video.decode_ms, ' ms', 1)) +
    row('呈现帧间隔（rVFC）', rvfcTxt) +
    row('端到端估算', e2eTxt) +
    '<div class="diag-subhead">通道状态</div>' +
    row('数据通道', ch.dcState) +
    row('音频通道', ch.audio.label) +
    row('剪贴板通道', ch.clipboard.label) +
    row('文件通道', ch.file.label) +
    eventsHtml;
}
async function remoteCopyDiagSummary(){
  const json = JSON.stringify(remoteBuildDiagSummary(remote), null, 2);
  try{
    if(navigator.clipboard && typeof navigator.clipboard.writeText === 'function'){
      await navigator.clipboard.writeText(json);
      toast('已复制脱敏诊断摘要');
      return true;
    }
  }catch(_){}
  return remoteExportDiagSummary();
}
function remoteExportDiagSummary(){
  const json = JSON.stringify(remoteBuildDiagSummary(remote), null, 2);
  const ts = new Date().toISOString().replace(/[:.]/g,'-').slice(0,19);
  const filename = 'remote-diagnostics-'+ts+'.json';
  try{
    if(typeof Blob === 'function' && typeof URL !== 'undefined' && typeof URL.createObjectURL === 'function'){
      const blob = new Blob([json], {type:'application/json'});
      const url = URL.createObjectURL(blob);
      const a = document.createElement('a');
      a.href = url; a.download = filename;
      a.click();
      setTimeout(()=>{ try{ URL.revokeObjectURL(url); }catch(_){} }, 1000);
      toast('已导出脱敏诊断摘要：'+filename);
      return true;
    }
  }catch(_){}
  toast('当前浏览器不支持自动导出');
  return false;
}

function remoteInitOverlays(){
  const hud = $('remoteHud');
  const ccBtn = $('remoteCcBtn');
  if(hud){
    hud.title = '点击展开/收起指标，拖动可调整位置';
    if(hud.classList && typeof hud.classList.toggle === 'function'){
      hud.classList.toggle('is-collapsed', !!remoteHudLayout.collapsed);
    }
    remoteBindDraggableOverlay(hud, ()=>remoteHudLayout, OVERLAY_HUD_KEY, remoteToggleHudCollapse);
  }
  if(ccBtn){
    remoteBindDraggableOverlay(ccBtn, ()=>remoteCcLayout, OVERLAY_CC_KEY, remoteToggleCc, remotePositionCcPanel);
  }
  remotePositionOverlays();
  remoteRenderDiagUi();
}

(function(){
  if(window.visualViewport && typeof window.visualViewport.addEventListener === 'function'){
    paneAddListener(window.visualViewport, 'resize', remoteAdjustForViewport);
    paneAddListener(window.visualViewport, 'scroll', remoteAdjustForViewport);
  }
  paneSyncMobileUi = function remoteSyncMobileUi(){
    remoteEnsureKbUi();
    if(remoteIsMobileUi()){
      remoteEnsureFloatMouse();
      if(!remoteFloatMouseHidden) remotePositionFloatMouse();
    }else{
      remoteEnsureFloatMouse();
      remoteCloseKeyboard();
    }
  };
  paneAddListener(window, 'resize', ()=>{
    if(typeof paneSyncMobileUi === 'function') paneSyncMobileUi();
    remotePositionOverlays();
  });
  paneAddListener(window, 'orientationchange', ()=>{
    if(typeof paneSyncMobileUi === 'function') paneSyncMobileUi();
    remotePositionOverlays();
  });
  if(typeof document !== 'undefined' && typeof document.addEventListener === 'function'){
    paneAddListener(document, 'fullscreenchange', ()=>{ remotePositionOverlays(); });
  }
  if(typeof window.matchMedia === 'function'){
    ['(pointer: coarse)', '(hover: none)'].forEach(q=>{
      const mq = window.matchMedia(q);
      if(mq && typeof mq.addEventListener === 'function'){
        paneAddListener(mq, 'change', ()=>paneSyncMobileUi());
      }
    });
  }
  paneSyncMobileUi();
  remoteInitOverlays();
  remoteSetupUploadCancelButton();
})();

// ---- Pane public API (layout layer) ----
function paneSetFocused(focused){
  if(paneDestroyed) return;
  const next = !!focused;
  if(paneFocused === next) return;
  paneFocused = next;
  if(!paneFocused){
    try{ remoteReleaseActiveInputs(); }catch(_){}
    if(remoteGain) remoteGain.gain.value = 0;
  }else if(remoteGain){
    remoteGain.gain.value = (Number(($('ccAudioVol') || {}).value || 80)) / 100;
  }
  const v = $('remoteVideo');
  if(v) v.muted = !paneFocused;
  paneEmit('focus-changed', {focused: paneFocused});
}
const paneApi = {
  id: paneId,
  get root(){ return paneRoot; },
  mount(root){
    if(paneDestroyed) return paneApi;
    if(root) paneRoot = root;
    if(typeof paneSyncMobileUi === 'function') paneSyncMobileUi();
    remoteInitOverlays();
    remoteSetupUploadCancelButton();
    return paneApi;
  },
  async destroy(){
    if(paneDestroyed) return;
    paneDestroyed = true;
    remoteLivePanes.delete(paneApi);
    paneFocused = false;
    // Invalidate any in-flight remoteStart immediately: its late
    // response must not assign `remote`, arm timers or send input,
    // and the just-created server session gets stopped (see the
    // isStale branch in remoteStart).
    remoteStartSeq++;
    remoteStarting = false;
    paneDuplicateHostChecker = null;
    paneInjectedDuplicateHostChecker = null;
    paneConflictFocuser = null;
    paneInjectedConflictHandler = null;
    for(const hook of paneDestroyHooks){ try{ hook(); }catch(_){} }
    paneDestroyHooks.length = 0;
    // Stop media tracks before remoteStop drops the stream references.
    const streams = new Set();
    try{
      const v = $('remoteVideo');
      if(v && v.srcObject) streams.add(v.srcObject);
    }catch(_){}
    if(remote){
      if(remote.p2pStream) streams.add(remote.p2pStream);
      if(remote.whepStream) streams.add(remote.whepStream);
      clearTimeout(remote.reconnectTimer);
      clearTimeout(remote.p2pReconnectTimer);
    }
    for(const stream of streams){
      try{
        const tracks = typeof stream.getTracks === 'function' ? stream.getTracks() : [];
        for(const track of tracks){ try{ track.stop(); }catch(_){} }
      }catch(_){}
    }
    try{ await remoteStop(true); }catch(_){}
    for(const mo of paneObservers){ try{ mo.disconnect(); }catch(_){} }
    paneObservers.length = 0;
    paneRemoveListeners();
    paneClearOnHandlers();
    paneFocusRequester = null;
    if(remoteAudioCtx && typeof remoteAudioCtx.close === 'function'){
      try{ await remoteAudioCtx.close(); }catch(_){}
    }
    paneEmit('destroyed', {});
  },
  connect(host, mode){
    if(paneDestroyed) return Promise.reject(new Error('remote pane destroyed: ' + paneId));
    // Blank host ('   '): prompt to pick a computer and do not write
    // the whitespace into host intent or the selector.
    if(typeof host === 'string' && host !== '' && !remoteHostKey(host)){
      toast('先选一台电脑');
      return Promise.resolve();
    }
    // Duplicate-host pre-check before mutating host intent, so a
    // rejected connect leaves getHost()/the selector untouched.
    const target = host || paneHost ||
      (($('remoteHost') && $('remoteHost').value) || '');
    if(target && !paneIsOwnHost(target) &&
       paneDuplicateHost(target)){
      toast('这台电脑已在另一个窗格打开，不能重复连接');
      remoteStatus('连接被拒绝：这台电脑已在另一个窗格打开（同 host 不允许双开）');
      return Promise.reject(paneDuplicateHostError(target));
    }
    const prevHost = paneHost;
    const sel = $('remoteHost');
    const prevSel = sel ? sel.value : '';
    if(host){
      paneHost = host;
      if(sel) sel.value = host;
    }
    return Promise.resolve(
      remoteStart(mode || 'control', {host: paneHost || undefined})
    ).then(result => {
      // Gateway 409 (device_conflict/session_limit): no session was
      // created for this pane, so host intent/selector stay as before.
      if(result && result.ok === false &&
         (result.code === 'device_conflict' ||
          result.code === 'session_limit')){
        paneHost = prevHost;
        if(sel) sel.value = prevSel;
      }
      return result;
    });
  },
  disconnect(){ return remoteStop(true); },
  setFocused: paneSetFocused,
  isFocused(){ return paneFocused; },
  isDestroyed(){ return paneDestroyed; },
  getHost(){
    if(remote && remote.host) return remote.host;
    if(paneHost) return paneHost;
    const sel = $('remoteHost');
    return (sel && sel.value) || '';
  },
  setFocusRequester(fn){ paneFocusRequester = (typeof fn === 'function') ? fn : null; },
  setDuplicateHostChecker(fn){
    paneDuplicateHostChecker = (typeof fn === 'function') ? fn : null;
  },
  // Host identity key (trim + lower-case) for duplicateHostChecker authors;
  // display/intent keep the original entered value.
  normalizeHost: remoteHostKey,
  // Stable gateway pane_id sent on remote/start (see remoteStablePaneId).
  getPaneId(){ return paneGatewayId; },
  get pane_id(){ return paneGatewayId; },
  setDeviceConflictHandler(fn){
    paneConflictFocuser = (typeof fn === 'function') ? fn : null;
  },
  setMode(mode){ return remoteSetMode(mode); },
  getMode(){ return remoteGetMode(); },
  isInputBlocked(){ return remoteInputBlocked(); },
  getState(){
    return {
      id: paneId,
      pane_id: paneGatewayId,
      host: (remote && remote.host) || paneHost || '',
      connected: !!remote,
      sessionId: remote ? (remote.session_id || null) : null,
      mode: remoteGetMode(),
      modeConfirmed: remote ? remote.modeConfirmed !== false : false,
      inputBlocked: remoteInputBlocked(),
      focused: paneFocused,
      reconnecting: !!(remote && (remote.reconnectTimer || remote.p2pRecovering)),
    };
  },
  syncMobileUi(){ if(typeof paneSyncMobileUi === 'function') paneSyncMobileUi(); },
  remoteIsWatchMode: remoteIsWatchMode,
  remoteGetMode: remoteGetMode,
  remoteModeUnconfirmed: remoteModeUnconfirmed,
  remoteInputBlocked: remoteInputBlocked,
  remoteConnectedStatusText: remoteConnectedStatusText,
  remoteStatus: remoteStatus,
  remoteFocusVideo: remoteFocusVideo,
  remoteUpdateLockBadge: remoteUpdateLockBadge,
  remoteLockKeys: remoteLockKeys,
  remoteUnlockKeys: remoteUnlockKeys,
  remoteIsFullscreen: remoteIsFullscreen,
  remoteIsTouchDevice: remoteIsTouchDevice,
  remoteIsMobileUi: remoteIsMobileUi,
  remoteLockLandscape: remoteLockLandscape,
  remoteUnlockLandscape: remoteUnlockLandscape,
  remoteOnFullscreenChange: remoteOnFullscreenChange,
  remoteFullscreen: remoteFullscreen,
  remoteLoadMacModMap: remoteLoadMacModMap,
  remoteSyncMacModUi: remoteSyncMacModUi,
  remoteSendMacModMap: remoteSendMacModMap,
  remoteUpdateMacModMap: remoteUpdateMacModMap,
  remoteResetMacModMap: remoteResetMacModMap,
  remoteComputePixelExactCss: remoteComputePixelExactCss,
  remoteComputeDisplayScale: remoteComputeDisplayScale,
  remoteApplyFitMode: remoteApplyFitMode,
  remoteSyncModeUi: remoteSyncModeUi,
  remoteRequestServerMode: remoteRequestServerMode,
  remoteSetMode: remoteSetMode,
  remoteSyncCcUi: remoteSyncCcUi,
  remoteIsMacHost: remoteIsMacHost,
  remoteRenderTccUi: remoteRenderTccUi,
  remoteOpenMacTcc: remoteOpenMacTcc,
  remoteRetryMacTcc: remoteRetryMacTcc,
  remoteToggleCc: remoteToggleCc,
  remoteApplyConfig: remoteApplyConfig,
  remoteApplySavedPrefsOnConnect: remoteApplySavedPrefsOnConnect,
  remoteSetAutoQos: remoteSetAutoQos,
  remoteSetMaxWidth: remoteSetMaxWidth,
  remoteSetQuality: remoteSetQuality,
  remoteSetFps: remoteSetFps,
  remoteSetMouseMode: remoteSetMouseMode,
  remoteSetFit: remoteSetFit,
  remoteForceIdr: remoteForceIdr,
  remoteBulkChannel: remoteBulkChannel,
  remotePackBulk: remotePackBulk,
  remoteBulkReceive: remoteBulkReceive,
  remoteBulkWritable: remoteBulkWritable,
  remoteNextTransfer: remoteNextTransfer,
  remoteBulkAction: remoteBulkAction,
  remoteSetupSplit: remoteSetupSplit,
  remoteSyncUploadCancelBtn: remoteSyncUploadCancelBtn,
  remoteCancelUpload: remoteCancelUpload,
  remoteSetupUploadCancelButton: remoteSetupUploadCancelButton,
  remoteListFiles: remoteListFiles,
  remoteRenderFileList: remoteRenderFileList,
  remoteSaveDownloadedFile: remoteSaveDownloadedFile,
  remoteUploadFile: remoteUploadFile,
  remoteToggleAudio: remoteToggleAudio,
  remotePlayAdpcm: remotePlayAdpcm,
  remoteSyncPowerUi: remoteSyncPowerUi,
  remoteTogglePowerSave: remoteTogglePowerSave,
  remoteShowSyncedImg: remoteShowSyncedImg,
  remoteCopySyncedImg: remoteCopySyncedImg,
  remoteSendClipboardImage: remoteSendClipboardImage,
  remoteRenderMonitors: remoteRenderMonitors,
  remoteAction: remoteAction,
  remoteSnapshot: remoteSnapshot,
  remoteSendCombo: remoteSendCombo,
  remoteReleaseAllMods: remoteReleaseAllMods,
  remoteToggleHudFromCc: remoteToggleHudFromCc,
  remoteSyncPrivacyUi: remoteSyncPrivacyUi,
  remoteTogglePrivacy: remoteTogglePrivacy,
  remoteSendClipboard: remoteSendClipboard,
  remotePasteLocalClipboard: remotePasteLocalClipboard,
  remoteHudVisible: remoteHudVisible,
  remoteHudUpdate: remoteHudUpdate,
  remoteTierTxt: remoteTierTxt,
  remoteBackoffDelay: remoteBackoffDelay,
  remotePlainReason: remotePlainReason,
  remoteSnapshotSession: remoteSnapshotSession,
  remoteRestoreSessionState: remoteRestoreSessionState,
  remoteApplyServerMode: remoteApplyServerMode,
  remoteConnectWhep: remoteConnectWhep,
  remoteReconnectSoon: remoteReconnectSoon,
  remoteMarkFrame: remoteMarkFrame,
  remoteWatchVideoFrames: remoteWatchVideoFrames,
  remoteClearSecureNotice: remoteClearSecureNotice,
  remoteWatchStall: remoteWatchStall,
  remoteVideoMetrics: remoteVideoMetrics,
  remoteInboundVideo: remoteInboundVideo,
  remoteCounterDelta: remoteCounterDelta,
  remoteVideoSample: remoteVideoSample,
  remoteFeedback: remoteFeedback,
  remoteCheckLag: remoteCheckLag,
  remoteEncoderTxt: remoteEncoderTxt,
  remoteStart: remoteStart,
  remoteScheduleP2pReconnect: remoteScheduleP2pReconnect,
  remoteKickReconnect: remoteKickReconnect,
  remoteIceRestartP2p: remoteIceRestartP2p,
  get remoteTryP2p(){ return remoteTryP2p; }, set remoteTryP2p(v){ remoteTryP2p = v; },
  remoteReleaseHeldKeys: remoteReleaseHeldKeys,
  remoteReleaseActiveInputs: remoteReleaseActiveInputs,
  remoteStop: remoteStop,
  get remoteQueue(){ return remoteQueue; }, set remoteQueue(v){ remoteQueue = v; },
  remoteMapEventsForP2p: remoteMapEventsForP2p,
  remoteSendP2pInput: remoteSendP2pInput,
  remoteFlush: remoteFlush,
  remoteApplyView: remoteApplyView,
  remoteResetView: remoteResetView,
  remoteClampViewPan: remoteClampViewPan,
  remoteNormFromRect: remoteNormFromRect,
  remoteNorm: remoteNorm,
  remoteSendKeyTap: remoteSendKeyTap,
  remoteAdjustForViewport: remoteAdjustForViewport,
  remoteEnsureKbUi: remoteEnsureKbUi,
  remoteOpenKeyboard: remoteOpenKeyboard,
  remoteCloseKeyboard: remoteCloseKeyboard,
  remoteToggleKeyboard: remoteToggleKeyboard,
  remoteFloatMouseToPx: remoteFloatMouseToPx,
  remotePositionFloatMouse: remotePositionFloatMouse,
  remoteSyncFloatMouseToNorm: remoteSyncFloatMouseToNorm,
  remoteSendFloatAction: remoteSendFloatAction,
  remoteEnsureFloatMouse: remoteEnsureFloatMouse,
  remoteToggleFloatMouse: remoteToggleFloatMouse,
  remoteClampNum: remoteClampNum,
  remoteLoadOverlayLayout: remoteLoadOverlayLayout,
  remoteSaveOverlayLayout: remoteSaveOverlayLayout,
  remoteSnapToEdge: remoteSnapToEdge,
  remoteEdgeLayoutToPx: remoteEdgeLayoutToPx,
  remoteCcPanelPosition: remoteCcPanelPosition,
  remoteGetWrapSize: remoteGetWrapSize,
  remotePositionOverlay: remotePositionOverlay,
  remotePositionCcPanel: remotePositionCcPanel,
  remotePositionOverlays: remotePositionOverlays,
  remoteBindDraggableOverlay: remoteBindDraggableOverlay,
  remoteToggleHudCollapse: remoteToggleHudCollapse,
  remoteResetOverlayPositions: remoteResetOverlayPositions,
  remoteRecordDiagEvent: remoteRecordDiagEvent,
  remoteEvalDiagHealth: remoteEvalDiagHealth,
  remoteDiagChannelStates: remoteDiagChannelStates,
  remoteComputeJitterTargetMs: remoteComputeJitterTargetMs,
  remoteApplyJitterTarget: remoteApplyJitterTarget,
  remoteSanitizeBwe: remoteSanitizeBwe,
  remoteSanitizePacer: remoteSanitizePacer,
  remotePercentile: remotePercentile,
  remoteRecordRenderInterval: remoteRecordRenderInterval,
  remoteRenderTimingStats: remoteRenderTimingStats,
  remoteSanitizeStageStat: remoteSanitizeStageStat,
  remoteSanitizeFrameTiming: remoteSanitizeFrameTiming,
  remoteEstimateE2e: remoteEstimateE2e,
  remoteBuildDiagSummary: remoteBuildDiagSummary,
  remoteEscHtml: remoteEscHtml,
  remoteEnsureDiagUi: remoteEnsureDiagUi,
  remoteRenderDiagUi: remoteRenderDiagUi,
  remoteCopyDiagSummary: remoteCopyDiagSummary,
  remoteExportDiagSummary: remoteExportDiagSummary,
  remoteInitOverlays: remoteInitOverlays,
  get remoteAudioCtx(){ return remoteAudioCtx; }, set remoteAudioCtx(v){ remoteAudioCtx = v; },
  get remoteGain(){ return remoteGain; }, set remoteGain(v){ remoteGain = v; },
  get remoteAudioTime(){ return remoteAudioTime; }, set remoteAudioTime(v){ remoteAudioTime = v; },
  get remote(){ return remote; }, set remote(v){ remote = v; },
  get remoteMode(){ return remoteMode; }, set remoteMode(v){ remoteMode = v; },
  get remoteStartSeq(){ return remoteStartSeq; }, set remoteStartSeq(v){ remoteStartSeq = v; },
  get remoteModeSeq(){ return remoteModeSeq; }, set remoteModeSeq(v){ remoteModeSeq = v; },
  get remoteStarting(){ return remoteStarting; }, set remoteStarting(v){ remoteStarting = v; },
  get remoteResetTouchState(){ return remoteResetTouchState; }, set remoteResetTouchState(v){ remoteResetTouchState = v; },
  get remotePrefs(){ return remotePrefs; }, set remotePrefs(v){ remotePrefs = v; },
  get remoteKeysLocked(){ return remoteKeysLocked; }, set remoteKeysLocked(v){ remoteKeysLocked = v; },
  get remoteKeysLockMode(){ return remoteKeysLockMode; }, set remoteKeysLockMode(v){ remoteKeysLockMode = v; },
  get remoteLockEpoch(){ return remoteLockEpoch; }, set remoteLockEpoch(v){ remoteLockEpoch = v; },
  get remotePseudoFs(){ return remotePseudoFs; }, set remotePseudoFs(v){ remotePseudoFs = v; },
  get remoteMacModMap(){ return remoteMacModMap; }, set remoteMacModMap(v){ remoteMacModMap = v; },
  get remoteTcc(){ return remoteTcc; }, set remoteTcc(v){ remoteTcc = v; },
  get remoteUploadState(){ return remoteUploadState; }, set remoteUploadState(v){ remoteUploadState = v; },
  get remoteUploadCancelBtn(){ return remoteUploadCancelBtn; }, set remoteUploadCancelBtn(v){ remoteUploadCancelBtn = v; },
  get remoteAudioOn(){ return remoteAudioOn; }, set remoteAudioOn(v){ remoteAudioOn = v; },
  get remotePowerSave(){ return remotePowerSave; }, set remotePowerSave(v){ remotePowerSave = v; },
  get remoteSyncedImgUrl(){ return remoteSyncedImgUrl; }, set remoteSyncedImgUrl(v){ remoteSyncedImgUrl = v; },
  get remoteView(){ return remoteView; }, set remoteView(v){ remoteView = v; },
  get remoteKbOpen(){ return remoteKbOpen; }, set remoteKbOpen(v){ remoteKbOpen = v; },
  get remoteFloatMouseHidden(){ return remoteFloatMouseHidden; }, set remoteFloatMouseHidden(v){ remoteFloatMouseHidden = v; },
  get remoteFloatState(){ return remoteFloatState; }, set remoteFloatState(v){ remoteFloatState = v; },
  get remoteHudLayout(){ return remoteHudLayout; }, set remoteHudLayout(v){ remoteHudLayout = v; },
  get remoteCcLayout(){ return remoteCcLayout; }, set remoteCcLayout(v){ remoteCcLayout = v; },
  REMOTE_WATCH_SAFE_ACTIONS: REMOTE_WATCH_SAFE_ACTIONS,
  REMOTE_LOCK_KEYS: REMOTE_LOCK_KEYS,
  QUALITY_PRESETS: QUALITY_PRESETS,
  MAC_MOD_DEFAULT: MAC_MOD_DEFAULT,
  MAC_MOD_LABELS: MAC_MOD_LABELS,
  REMOTE_BULK_CHUNK: REMOTE_BULK_CHUNK,
  REMOTE_BULK_HIGH: REMOTE_BULK_HIGH,
  REMOTE_IMAGE_LIMIT: REMOTE_IMAGE_LIMIT,
  IMA_STEPS: IMA_STEPS,
  IMA_IDXT: IMA_IDXT,
  OVERLAY_EDGE_MARGIN: OVERLAY_EDGE_MARGIN,
  OVERLAY_DRAG_THRESHOLD: OVERLAY_DRAG_THRESHOLD,
  OVERLAY_HUD_KEY: OVERLAY_HUD_KEY,
  OVERLAY_CC_KEY: OVERLAY_CC_KEY,
  OVERLAY_DEFAULT_HUD: OVERLAY_DEFAULT_HUD,
  OVERLAY_DEFAULT_CC: OVERLAY_DEFAULT_CC,
  DIAG_MAX_EVENTS: DIAG_MAX_EVENTS,
};
remoteLivePanes.add(paneApi);
return paneApi;
}

// Layout-layer helper: keeps exactly one pane focused (keyboard/audio route).
function createRemotePaneManager(managerOptions){
  managerOptions = managerOptions || {};
  const panes = new Map();
  return {
    // Same host in two panes is rejected by default (two sessions would
    // fight over one streamer); pass {allowDuplicateHost:true} to the
    // manager or to add() to opt in explicitly.
    add(pane, addOptions){
      const allowDup = (addOptions && addOptions.allowDuplicateHost) ||
        managerOptions.allowDuplicateHost;
      const existing = panes.get(pane.id);
      if(existing && existing !== pane)
        throw new Error('duplicate pane id: ' + pane.id);
      const findDuplicate = host => {
        const key = remoteHostKey(host);
        if(!key || allowDup) return null;
        for(const other of panes.values()){
          if(other !== pane &&
             !(typeof other.isDestroyed === 'function' && other.isDestroyed()) &&
             typeof other.getHost === 'function' &&
             remoteHostKey(other.getHost()) === key) return other;
        }
        return null;
      };
      const host = (typeof pane.getHost === 'function' && pane.getHost()) || '';
      if(findDuplicate(host))
        throw new Error('duplicate host pane: ' + host +
          ' (pass allowDuplicateHost to allow)');
      panes.set(pane.id, pane);
      // Re-check at connect/remoteStart time too: host may be empty
      // now and chosen later, or changed onto another pane's host.
      if(typeof pane.setDuplicateHostChecker === 'function')
        pane.setDuplicateHostChecker(findDuplicate);
      if(typeof pane.setFocusRequester === 'function')
        pane.setFocusRequester(()=>this.focus(pane.id));
      // 409 device_conflict: locate the owning pane by its gateway
      // pane_id (fall back to layout id) and focus it; never replace.
      if(typeof pane.setDeviceConflictHandler === 'function')
        pane.setDeviceConflictHandler(existingPaneId => {
          if(!existingPaneId) return false;
          for(const other of panes.values()){
            if(other === pane) continue;
            if(typeof other.isDestroyed === 'function' &&
               other.isDestroyed()) continue;
            const otherPaneId = (typeof other.getPaneId === 'function')
              ? other.getPaneId() : other.pane_id;
            if(otherPaneId === existingPaneId || other.id === existingPaneId){
              this.focus(other.id);
              return true;
            }
          }
          return false;
        });
      if(panes.size === 1) pane.setFocused(true);
      else if(pane.isFocused()) this.focus(pane.id);
      return pane;
    },
    focus(id){
      for(const pane of panes.values()) pane.setFocused(pane.id === id);
    },
    focused(){
      for(const pane of panes.values()) if(pane.isFocused()) return pane;
      return null;
    },
    get(id){ return panes.get(id) || null; },
    list(){ return Array.from(panes.values()); },
    async remove(id){
      const pane = panes.get(id);
      if(!pane) return;
      const wasFocused = pane.isFocused();
      panes.delete(id);
      if(typeof pane.setFocusRequester === 'function') pane.setFocusRequester(null);
      if(typeof pane.setDuplicateHostChecker === 'function')
        pane.setDuplicateHostChecker(null);
      if(typeof pane.setDeviceConflictHandler === 'function')
        pane.setDeviceConflictHandler(null);
      await pane.destroy();
      if(wasFocused && panes.size) this.focus(panes.keys().next().value);
    },
  };
}

// Default pane + legacy globals: single-pane page behaves exactly as before.
const defaultRemotePane = createRemotePane({id: 'pane-0', focused: true});
(function(){
  const legacy = ["remoteIsWatchMode", "remoteGetMode", "remoteModeUnconfirmed", "remoteInputBlocked", "remoteConnectedStatusText", "remoteStatus", "remoteFocusVideo", "remoteUpdateLockBadge", "remoteLockKeys", "remoteUnlockKeys", "remoteIsFullscreen", "remoteIsTouchDevice", "remoteIsMobileUi", "remoteLockLandscape", "remoteUnlockLandscape", "remoteOnFullscreenChange", "remoteFullscreen", "remoteLoadMacModMap", "remoteSyncMacModUi", "remoteSendMacModMap", "remoteUpdateMacModMap", "remoteResetMacModMap", "remoteComputePixelExactCss", "remoteComputeDisplayScale", "remoteApplyFitMode", "remoteSyncModeUi", "remoteRequestServerMode", "remoteSetMode", "remoteSyncCcUi", "remoteIsMacHost", "remoteRenderTccUi", "remoteOpenMacTcc", "remoteRetryMacTcc", "remoteToggleCc", "remoteApplyConfig", "remoteApplySavedPrefsOnConnect", "remoteSetAutoQos", "remoteSetMaxWidth", "remoteSetQuality", "remoteSetFps", "remoteSetMouseMode", "remoteSetFit", "remoteForceIdr", "remoteBulkChannel", "remotePackBulk", "remoteBulkReceive", "remoteBulkWritable", "remoteNextTransfer", "remoteBulkAction", "remoteSetupSplit", "remoteSyncUploadCancelBtn", "remoteCancelUpload", "remoteSetupUploadCancelButton", "remoteListFiles", "remoteRenderFileList", "remoteSaveDownloadedFile", "remoteUploadFile", "remoteToggleAudio", "remotePlayAdpcm", "remoteSyncPowerUi", "remoteTogglePowerSave", "remoteShowSyncedImg", "remoteCopySyncedImg", "remoteSendClipboardImage", "remoteRenderMonitors", "remoteAction", "remoteSnapshot", "remoteSendCombo", "remoteReleaseAllMods", "remoteToggleHudFromCc", "remoteSyncPrivacyUi", "remoteTogglePrivacy", "remoteSendClipboard", "remotePasteLocalClipboard", "remoteHudVisible", "remoteHudUpdate", "remoteTierTxt", "remoteBackoffDelay", "remotePlainReason", "remoteSnapshotSession", "remoteRestoreSessionState", "remoteApplyServerMode", "remoteConnectWhep", "remoteReconnectSoon", "remoteMarkFrame", "remoteWatchVideoFrames", "remoteClearSecureNotice", "remoteWatchStall", "remoteVideoMetrics", "remoteInboundVideo", "remoteCounterDelta", "remoteVideoSample", "remoteFeedback", "remoteCheckLag", "remoteEncoderTxt", "remoteStart", "remoteScheduleP2pReconnect", "remoteKickReconnect", "remoteIceRestartP2p", "remoteTryP2p", "remoteReleaseHeldKeys", "remoteReleaseActiveInputs", "remoteStop", "remoteQueue", "remoteMapEventsForP2p", "remoteSendP2pInput", "remoteFlush", "remoteApplyView", "remoteResetView", "remoteClampViewPan", "remoteNormFromRect", "remoteNorm", "remoteSendKeyTap", "remoteAdjustForViewport", "remoteEnsureKbUi", "remoteOpenKeyboard", "remoteCloseKeyboard", "remoteToggleKeyboard", "remoteFloatMouseToPx", "remotePositionFloatMouse", "remoteSyncFloatMouseToNorm", "remoteSendFloatAction", "remoteEnsureFloatMouse", "remoteToggleFloatMouse", "remoteClampNum", "remoteLoadOverlayLayout", "remoteSaveOverlayLayout", "remoteSnapToEdge", "remoteEdgeLayoutToPx", "remoteCcPanelPosition", "remoteGetWrapSize", "remotePositionOverlay", "remotePositionCcPanel", "remotePositionOverlays", "remoteBindDraggableOverlay", "remoteToggleHudCollapse", "remoteResetOverlayPositions", "remoteRecordDiagEvent", "remoteEvalDiagHealth", "remoteDiagChannelStates", "remoteComputeJitterTargetMs", "remoteApplyJitterTarget", "remoteSanitizeBwe", "remoteSanitizePacer", "remotePercentile", "remoteRecordRenderInterval", "remoteRenderTimingStats", "remoteSanitizeStageStat", "remoteSanitizeFrameTiming", "remoteEstimateE2e", "remoteBuildDiagSummary", "remoteEscHtml", "remoteEnsureDiagUi", "remoteRenderDiagUi", "remoteCopyDiagSummary", "remoteExportDiagSummary", "remoteInitOverlays", "remote", "remoteMode", "remoteStartSeq", "remoteModeSeq", "remoteStarting", "remoteResetTouchState", "remotePrefs", "remoteKeysLocked", "remoteKeysLockMode", "remoteLockEpoch", "remotePseudoFs", "remoteMacModMap", "remoteTcc", "remoteUploadState", "remoteUploadCancelBtn", "remoteAudioOn", "remotePowerSave", "remoteSyncedImgUrl", "remoteView", "remoteKbOpen", "remoteFloatMouseHidden", "remoteFloatState", "remoteHudLayout", "remoteCcLayout", "REMOTE_WATCH_SAFE_ACTIONS", "REMOTE_LOCK_KEYS", "QUALITY_PRESETS", "MAC_MOD_DEFAULT", "MAC_MOD_LABELS", "REMOTE_BULK_CHUNK", "REMOTE_BULK_HIGH", "REMOTE_IMAGE_LIMIT", "IMA_STEPS", "IMA_IDXT", "OVERLAY_EDGE_MARGIN", "OVERLAY_DRAG_THRESHOLD", "OVERLAY_HUD_KEY", "OVERLAY_CC_KEY", "OVERLAY_DEFAULT_HUD", "OVERLAY_DEFAULT_CC", "DIAG_MAX_EVENTS", "remoteAudioCtx", "remoteGain", "remoteAudioTime"];
  for(const name of legacy){
    try{
      Object.defineProperty(globalThis, name, {
        configurable: true,
        enumerable: true,
        get(){ return defaultRemotePane[name]; },
        set(v){ defaultRemotePane[name] = v; },
      });
    }catch(_){ globalThis[name] = defaultRemotePane[name]; }
  }
  globalThis.createRemotePane = createRemotePane;
  globalThis.createRemotePaneManager = createRemotePaneManager;
  globalThis.defaultRemotePane = defaultRemotePane;
  if(typeof window !== 'undefined'){
    window.remoteSyncMobileUi = function(){ defaultRemotePane.syncMobileUi(); };
  }
})();
