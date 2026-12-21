/* Web terminal page: xterm.js (vendored, no CDN) over the admin
   WebSocket to the gateway, which forwards to the agent PTY.
   Session-management shape inspired by Termix: device picker on top,
   one tab per live terminal. */
(function () {
  'use strict';
  var sessions = [];   // {id, device, term, fit, ws, el, tabEl}
  var activeId = null;
  var seq = 0;

  function $(id) { return document.getElementById(id); }
  function b64encode(str) {
    var bytes = new TextEncoder().encode(str);
    var bin = '';
    bytes.forEach(function (b) { bin += String.fromCharCode(b); });
    return btoa(bin);
  }
  function b64decodeToBytes(b64) {
    var bin = atob(b64);
    var bytes = new Uint8Array(bin.length);
    for (var i = 0; i < bin.length; i++) bytes[i] = bin.charCodeAt(i);
    return bytes;
  }

  function refreshDevices() {
    var sel = $('termHost');
    if (!sel || typeof status === 'undefined' || !status) return;
    var hosts = (status.hosts || []).filter(function (h) { return h.online; });
    var cur = sel.value;
    sel.innerHTML = hosts.map(function (h) {
      return '<option value="' + h.name + '">' + h.name +
        (h.os ? '（' + h.os + '）' : '') + '</option>';
    }).join('') || '<option value="">没有在线设备</option>';
    if (cur && hosts.some(function (h) { return h.name === cur; })) sel.value = cur;
  }

  function activate(id) {
    activeId = id;
    sessions.forEach(function (s) {
      s.el.classList.toggle('hidden', s.id !== id);
      s.tabEl.classList.toggle('on', s.id === id);
    });
    var s = sessions.find(function (x) { return x.id === id; });
    if (s) {
      setTimeout(function () {
        try { s.fit.fit(); } catch (e) {}
        s.term.focus();
      }, 30);
    }
  }

  function closeSession(s, silent) {
    if (s.ws && s.ws.readyState === WebSocket.OPEN) {
      try { s.ws.send(JSON.stringify({ type: 'term_close' })); } catch (e) {}
      try { s.ws.close(); } catch (e) {}
    }
    s.term.dispose();
    s.el.remove();
    s.tabEl.remove();
    sessions = sessions.filter(function (x) { return x.id !== s.id; });
    if (activeId === s.id) {
      activeId = sessions.length ? sessions[sessions.length - 1].id : null;
      if (activeId) activate(activeId);
    }
    if (!silent) $('termInfo').textContent = '终端已关闭';
  }

  function openTerminal() {
    var device = $('termHost').value;
    if (!device) { $('termInfo').textContent = '先选一台在线设备'; return; }
    if (typeof Terminal === 'undefined') {
      $('termInfo').textContent = '终端组件没加载出来，刷新页面再试';
      return;
    }
    var id = ++seq;
    var el = document.createElement('div');
    el.className = 'term-pane';
    $('termPanes').appendChild(el);
    var tabEl = document.createElement('button');
    tabEl.className = 'term-tab';
    tabEl.innerHTML = '<span></span><i title="关闭">×</i>';
    tabEl.querySelector('span').textContent = device;
    $('termTabs').appendChild(tabEl);

    var term = new Terminal({
      cursorBlink: true,
      fontSize: 14,
      fontFamily: 'Consolas, "Cascadia Mono", Menlo, monospace',
      theme: { background: '#0b0e14' },
      scrollback: 5000
    });
    var fit = new FitAddon.FitAddon();
    term.loadAddon(fit);
    term.open(el);
    try { fit.fit(); } catch (e) {}

    var proto = location.protocol === 'https:' ? 'wss:' : 'ws:';
    var ws = new WebSocket(proto + '//' + location.host +
      '/admin/api/terminal/ws?device=' + encodeURIComponent(device) +
      '&csrf=' + encodeURIComponent(csrf || ''));
    var s = { id: id, device: device, term: term, fit: fit, ws: ws,
              el: el, tabEl: tabEl };
    sessions.push(s);
    tabEl.onclick = function (ev) {
      if (ev.target.tagName === 'I') { closeSession(s); return; }
      activate(id);
    };
    activate(id);
    term.writeln('正在连接 ' + device + ' …');

    ws.onopen = function () {
      ws.send(JSON.stringify({ type: 'term_open',
                               cols: term.cols, rows: term.rows }));
    };
    ws.onmessage = function (ev) {
      var msg;
      try { msg = JSON.parse(ev.data); } catch (e) { return; }
      if (msg.type === 'term_data') {
        term.write(b64decodeToBytes(msg.data));
      } else if (msg.type === 'term_ready') {
        $('termInfo').textContent = '已连接 ' + device +
          '，直接打字就行；复制：选中即复制，粘贴：Ctrl+V';
      } else if (msg.type === 'term_notice') {
        term.writeln('\r\n[提示] ' + msg.message);
      } else if (msg.type === 'term_exit') {
        term.writeln('\r\n[终端已结束' +
          (msg.error ? '：' + msg.error : '') + '，关掉标签重新开]');
        $('termInfo').textContent = device + ' 的终端已结束';
      } else if (msg.type === 'term_error') {
        term.writeln('\r\n[打不开] ' + msg.message);
        $('termInfo').textContent = msg.message;
      }
    };
    ws.onclose = function () {
      if (sessions.indexOf(s) >= 0) {
        term.writeln('\r\n[连接已断开，关掉标签重新开]');
      }
    };
    term.onData(function (data) {
      if (ws.readyState === WebSocket.OPEN) {
        ws.send(JSON.stringify({ type: 'term_input',
                                 data: b64encode(data) }));
      }
    });
    term.onResize(function (size) {
      if (ws.readyState === WebSocket.OPEN) {
        ws.send(JSON.stringify({ type: 'term_resize',
                                 cols: size.cols, rows: size.rows }));
      }
    });
    term.onSelectionChange(function () {
      var sel = term.getSelection();
      if (sel) navigator.clipboard.writeText(sel).catch(function () {});
    });
  }

  window.termOpen = openTerminal;
  window.termRefreshDevices = refreshDevices;
  window.addEventListener('resize', function () {
    var s = sessions.find(function (x) { return x.id === activeId; });
    if (s && !$('tab-terminal').classList.contains('hidden')) {
      try { s.fit.fit(); } catch (e) {}
    }
  });
})();
