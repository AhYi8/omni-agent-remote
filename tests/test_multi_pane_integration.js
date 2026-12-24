// Multi-pane integration wiring: separate 多屏中控 view + pane_id.
const assert = require('assert');
const fs = require('fs');
const path = require('path');
const root = path.join(__dirname, '..');
const admin = fs.readFileSync(path.join(root, 'admin.html'), 'utf8');
const remote = fs.readFileSync(path.join(root, 'remote.js'), 'utf8');
const css = fs.readFileSync(path.join(root, 'remote.css'), 'utf8');

for (const n of [1, 2, 4, 9, 16])
  assert(admin.includes(`data-oar-layout="${n}"`), `layout ${n} button`);
assert(admin.includes('createRemotePaneManager()'), 'manager used');
assert(admin.includes('createRemotePane({'), 'per-cell pane created');
assert(admin.includes('cloneNode(true)'), 'remote DOM cloned per cell');
assert(admin.includes('manager.remove(entry.pane.id)'), 'shrink destroys surplus');
assert(remote.includes("pane_id: paneGatewayId"), 'start carries pane_id');
assert(remote.includes("id: 'pane-0'"), 'default pane id is pane-0');
assert(remote.includes('已在另一个分屏'), '409 conflict surfaced plainly');

// Menu split: 远程桌面 (single) and 多屏中控 (grid) are independent views.
assert(admin.includes('data-tab="remote">远程桌面'), 'single menu');
assert(admin.includes('data-tab="multipane">多屏中控'), 'multipane menu');
const single = admin.slice(admin.indexOf('id="tab-remote"'),
                           admin.indexOf('id="tab-multipane"'));
const multi = admin.slice(admin.indexOf('id="tab-multipane"'),
                          admin.indexOf('id="tab-terminal"'));
assert(single.includes('id="remoteWrap"'), 'single view owns the wrap');
assert(!single.includes('oarPaneGrid'), 'single view has no grid toolbar');
assert(!single.includes('data-oar-layout'), 'single view has no layout switch');
assert(multi.includes('id="oarPaneGrid"'), 'multipane view owns the grid');
assert(!multi.includes('id="remoteWrap"'), 'grid cells are clones, not the single wrap');
assert(admin.includes("'mpane-' + index"), 'multipane cells are own instances');
assert(admin.includes('window.oarOnTabSwitch'), 'tab switch keeps connections, moves focus');

// Minimal cells: no status subbar / TCC bar / HUD checkbox cloned in.
assert(!admin.includes('oar-pane-subbar'), 'no per-cell status subbar');
assert(!admin.includes('tccBarTemplate'), 'no per-cell Mac TCC bar');
assert(!admin.includes('remoteHudToggle'), 'HUD checkbox removed (admin)');
assert(!remote.includes('remoteHudToggle'), 'HUD checkbox removed (remote.js)');
assert(!css.includes('hud-switch'), 'HUD checkbox styles removed');
assert(remote.includes('remoteHudOn'), 'HUD visibility is CC-controlled state');
assert(admin.includes("data-act=\"control\">连接"), 'cell connect button');
assert(admin.includes("data-act=\"watch\">观看"), 'cell watch button');
assert(admin.includes("data-act=\"stop\">断开"), 'cell stop button');
assert(!admin.includes('data-act="fullscreen"'), 'no extra cell buttons');

// ⚙/HUD must re-anchor inside the small cell, not keep single-view px.
assert(admin.includes("ccBtn.style.left = ccBtn.style.top = ''"),
       'clone clears ⚙ inline position');
assert(admin.includes('remotePositionOverlays()'),
       'overlays repositioned after layout/tab switch');
// Orphan takeover: cross-view focus hook + replace retry + toast.
assert(admin.includes('window.oarFocusExistingPane'),
       'cross-view conflict focus hook installed');
assert(admin.includes("clickTab('remote')") &&
       admin.includes("clickTab('multipane')"),
       'hook switches to the owning view');
assert(remote.includes('remoteLivePanes'), 'live pane registry');
assert(remote.includes('paneLiveConflictOwner'), 'orphan detection');
assert(remote.includes('body.replace = true'), 'takeover retry sends replace');
assert(remote.includes('已接管这台电脑的旧连接'), 'takeover toast plain language');

// Single-screen page must not auto-create a session on load/tab
// switch: connecting is button-only, so merely opening 远程桌面
// (or selecting a device) never occupies it on the gateway.
assert(admin.includes('onclick="remoteStart()"'), 'single connect is a button');
assert(admin.includes("onclick=\"remoteStart('watch')\""), 'single watch is a button');
const tabSwitch = admin.slice(admin.indexOf('window.oarOnTabSwitch = function'),
                              admin.indexOf('buttons.forEach'));
assert(!tabSwitch.includes('remoteStart') && !tabSwitch.includes('.connect('),
       'tab switch never auto-connects');
console.log('multi-pane integration ok');
