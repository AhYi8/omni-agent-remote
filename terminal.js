/* Web terminal page: xterm.js (vendored, no CDN). Bytes start on the
   admin WebSocket relay via the gateway, then upgrade in place to a
   direct WebRTC DataChannel to the agent (termrtc helper) when NAT
   allows; any failure keeps the relay. Gateway only signals.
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

  function channelText(s) {
    if (s.p2p) {
      return '直连' + (s.rttMs != null
        ? '（延迟约 ' + Math.round(s.rttMs) + ' 毫秒）' : '');
    }
    return '中转';
  }
  function refreshInfo(s) {
    if (!s || s.id !== activeId) return;
    $('termInfo').textContent = '已连接 ' + s.device + ' · ' +
      channelText(s) + '，直接打字就行；复制：选中即复制，粘贴：Ctrl+V';
  }

  function activate(id) {
    activeId = id;
    sessions.forEach(function (s) {
      s.el.classList.toggle('hidden', s.id !== id);
      s.tabEl.classList.toggle('on', s.id === id);
    });
    var s = sessions.find(function (x) { return x.id === id; });
    if (s) {
      refreshInfo(s);
      setTimeout(function () {
        try { s.fit.fit(); } catch (e) {}
        s.term.focus();
      }, 30);
    }
  }

  function closeSession(s, silent) {
    if (s.pc) { try { s.pc.close(); } catch (e) {} s.pc = null; }
    s.p2p = false; s.dc = null;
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
              el: el, tabEl: tabEl, pc: null, dc: null, p2p: false,
              rttMs: null, sessionId: null };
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
        s.sessionId = msg.session_id || null;
        refreshInfo(s);
        tryP2p(s);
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
      if (s.p2p && s.dc && s.dc.readyState === 'open') {
        try {
          s.dc.send(new TextEncoder().encode(data));
          return;
        } catch (e) { /* fall through to relay */ }
      }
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

  async function tryP2p(s, attempt) {
    attempt = attempt || 0;
    if (!s.sessionId || typeof RTCPeerConnection === 'undefined' ||
        typeof api === 'undefined') return;
    try {
      var pc = new RTCPeerConnection({
        iceServers: [
          { urls: 'stun:stun.cloudflare.com:3478' },
          { urls: 'stun:stun.l.google.com:19302' }
        ]
      });
      s.pc = pc;
      var dc = pc.createDataChannel('terminal', { ordered: true });
      dc.binaryType = 'arraybuffer';
      dc.onopen = function () {
        if (sessions.indexOf(s) < 0) return;
        s.dc = dc;
        s.p2p = true;
        refreshInfo(s);
        updateRtt(s);
      };
      dc.onmessage = function (ev) {
        if (ev.data instanceof ArrayBuffer) {
          s.term.write(new Uint8Array(ev.data));
        } else if (typeof ev.data === 'string') {
          s.term.write(ev.data);
        }
      };
      var dropToRelay = function () {
        if (s.p2p) {
          s.p2p = false;
          s.dc = null;
          s.rttMs = null;
          refreshInfo(s);
        }
      };
      dc.onclose = dropToRelay;
      pc.onconnectionstatechange = function () {
        if (pc.connectionState === 'failed' ||
            pc.connectionState === 'disconnected' ||
            pc.connectionState === 'closed') dropToRelay();
      };
      var offer = await pc.createOffer();
      await pc.setLocalDescription(offer);
      await new Promise(function (resolve) {
        if (pc.iceGatheringState === 'complete') return resolve();
        var t = setTimeout(resolve, 2500);
        pc.onicegatheringstatechange = function () {
          if (pc.iceGatheringState === 'complete') {
            clearTimeout(t); resolve();
          }
        };
      });
      if (sessions.indexOf(s) < 0) { pc.close(); return; }
      var res = await api('/admin/api/terminal/webrtc_offer', {
        session_id: s.sessionId,
        sdp: pc.localDescription.sdp
      });
      if (!res.sdp) throw new Error('no answer');
      await pc.setRemoteDescription({ type: 'answer', sdp: res.sdp });
      // Give ICE a bounded window; relay keeps working meanwhile.
      setTimeout(function () {
        if (!s.p2p && s.pc === pc) {
          try { pc.close(); } catch (e) {}
          if (s.pc === pc) s.pc = null;
          if (attempt < 2 && sessions.indexOf(s) >= 0) {
            tryP2p(s, attempt + 1);
          }
        }
      }, 10000);
    } catch (e) {
      // Non-fatal: stay on relay, label already says 中转. Retry a few
      // times: first attempt may race the helper background download.
      if (s.pc) { try { s.pc.close(); } catch (err) {} s.pc = null; }
      s.p2p = false;
      refreshInfo(s);
      if (attempt < 3 && sessions.indexOf(s) >= 0) {
        setTimeout(function () {
          if (!s.p2p && sessions.indexOf(s) >= 0) tryP2p(s, attempt + 1);
        }, 7000);
      }
    }
  }

  async function updateRtt(s) {
    if (!s.pc || !s.p2p) return;
    try {
      var stats = await s.pc.getStats();
      stats.forEach(function (r) {
        if (r.type === 'candidate-pair' && r.state === 'succeeded' &&
            r.currentRoundTripTime != null) {
          s.rttMs = r.currentRoundTripTime * 1000;
        }
      });
      refreshInfo(s);
    } catch (e) {}
    if (s.p2p) setTimeout(function () { updateRtt(s); }, 5000);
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
