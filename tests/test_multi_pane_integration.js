// Multi-pane integration wiring: admin.html layout layer + pane_id.
const assert = require('assert');
const fs = require('fs');
const path = require('path');
const root = path.join(__dirname, '..');
const admin = fs.readFileSync(path.join(root, 'admin.html'), 'utf8');
const remote = fs.readFileSync(path.join(root, 'remote.js'), 'utf8');

for (const n of [1, 2, 4, 9, 16])
  assert(admin.includes(`data-oar-layout="${n}"`), `layout ${n} button`);
assert(admin.includes('createRemotePaneManager()'), 'manager used');
assert(admin.includes('createRemotePane({'), 'per-cell pane created');
assert(admin.includes('cloneNode(true)'), 'full remote DOM cloned per cell');
assert(admin.includes('manager.remove(entry.pane.id)'), 'shrink destroys surplus');
assert(admin.includes('defaultRemotePane'), 'pane-0 is the default instance');
assert(remote.includes("pane_id: paneGatewayId"), 'start carries pane_id');
assert(remote.includes("id: 'pane-0'"), 'default pane id is pane-0');
assert(remote.includes('已在另一个分屏'), '409 conflict surfaced plainly');
console.log('multi-pane integration ok');
