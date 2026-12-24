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

// No title/description block on the multipane page: only one compact
// toolbar row (layout switch + 全屏中控) above the grid.
assert(!multi.includes('<h2>多屏中控</h2>'), 'multipane title removed');
assert(!multi.includes('oar-pane-toolbar-copy'), 'toolbar copy removed');
assert(!multi.includes('每格独立连接一台设备'), 'toolbar hint removed');
assert(!css.includes('oar-pane-toolbar-copy') &&
       !css.includes('oar-pane-toolbar-hint'), 'toolbar copy styles removed');
assert(multi.includes('id="oarMultiFsBtn"'), 'fullscreen-center button');
assert(multi.includes('全屏中控'), 'fullscreen-center label plain language');
assert(css.includes('.oar-pane-toolbar{') && css.includes('height:36px'),
       'toolbar is one compact 36px row');
const toolbarAt = multi.indexOf('oar-pane-toolbar');
assert(toolbarAt >= 0 && toolbarAt < multi.indexOf('oarPaneGrid'),
       'toolbar sits above grid');
for (const n of [1, 2, 4, 9, 16])
  assert(multi.includes(`data-oar-layout="${n}"`),
         `layout ${n} switch stays in multipane toolbar`);

// 全屏中控: whole shell fullscreen (not a single pane wrap), floating
// auto-hide toolbar, grid fills screen, Esc exits, no keyboard lock.
assert(admin.includes('shell.requestFullscreen()'),
       'fullscreen targets the whole multipane shell');
assert(admin.includes('window.oarToggleMultiFullscreen'),
       'fullscreen toggle exposed');
assert(admin.includes("addEventListener('fullscreenchange', onMultiFullscreenChange)"),
       'fullscreen change handled');
assert(admin.includes('ev.clientY <= 2'),
       'toolbar reveal needs mouse at the very top edge (y<=2px)');
assert(!admin.includes('ev.clientY <= 48'),
       'old 48px top zone no longer reveals toolbar');
assert(admin.includes('multiFsDwellTimer = setTimeout') &&
       admin.includes('}, 1500);'),
       'toolbar appears only after 1.5s dwell at top edge');
assert(admin.includes('clearTimeout(multiFsDwellTimer)'),
       'leaving the edge cancels the dwell timer');
assert(admin.includes('鼠标贴住顶部边缘停留可唤出工具条，按 Esc 退出'),
       'entering fullscreen only toasts how to reveal toolbar');
assert(!admin.includes('showToolbar(); // 先露一下工具条'),
       'entering fullscreen does not flash the toolbar');
assert(admin.includes('setToolbarVisible(false)'),
       'toolbar auto-hides');
assert(admin.includes("shell.classList.toggle('toolbar-visible', visible)"),
       'toolbar visibility syncs shell class for top padding');
assert(admin.includes("toolbar.classList.toggle('is-visible', visible)"),
       'toolbar visibility toggled in one place');
assert(admin.includes('按 Esc 退出'), 'Esc exit told to user plainly');
const multiFsBlock = admin.slice(
  admin.indexOf('// 全屏中控：整个多屏容器'),
  admin.indexOf('window.oarIsMultiFullscreen'));
assert(multiFsBlock.length > 0, 'fullscreen-center block present');
assert(!multiFsBlock.includes('keyboard.lock(') &&
       !multiFsBlock.includes('remoteLockKeys('),
       'fullscreen-center never locks keyboard (single-pane lock only)');
assert(css.includes('#oarPaneShell:fullscreen{'),
       'shell fullscreen fills screen');
assert(css.includes('#oarPaneShell:fullscreen .oar-pane-toolbar{position:fixed'),
       'toolbar floats on top in fullscreen');
assert(css.includes('transform:translateY(-110%)'),
       'toolbar hidden by default in fullscreen');
assert(css.includes('#oarPaneShell:fullscreen .oar-pane-toolbar.is-visible{transform:none}'),
       'toolbar slides in when visible');
// Visible toolbar pushes panes down instead of covering the top row's
// controls: shell gains 36px top padding (toolbar height) with a
// transition; hidden toolbar -> padding back to 0, panes fill screen.
assert(css.includes('#oarPaneShell:fullscreen.toolbar-visible{padding-top:36px}'),
       'visible toolbar adds 36px top padding pushing panes down');
assert(css.includes('padding-top:0;transition:padding-top .18s ease'),
       'top padding animates and retracts when toolbar hides');
assert(css.includes('grid-template-rows:repeat(var(--oar-rows,1),minmax(0,1fr))'),
       'grid rows fill fullscreen height');
assert(css.includes('#oarPaneShell:fullscreen .oar-pane-stage{flex:1 1 auto'),
       'cell stage stretches in fullscreen (no fixed 16/9 letterbox row)');
for (const [layout, rows] of [[1, 1], [2, 1], [4, 2], [9, 3], [16, 4]])
  assert(css.includes(
    `#oarPaneGrid[data-layout="${layout}"]{--oar-cols:`) &&
    css.includes(`--oar-rows:${rows}}`),
    `layout ${layout} declares ${rows} fullscreen row(s)`);
// Esc in container fullscreen exits instead of forwarding to remote;
// single-pane fullscreen (fsEl === own wrap) still forwards Esc.
assert(remote.includes("key === 'Escape' && fsEl && fsEl !== $('remoteWrap')"),
       'Esc not forwarded during container fullscreen');
console.log('multi-pane integration ok');
