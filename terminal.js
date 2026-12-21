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
  var snippet = $('termSnippet');
  var fill = $('termFill');
  var reopen = $('termReopen');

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
  function currentSession() {
    return sessions.find(function (s) { return s.id === activeId; });
  }
  function ready(s) {
    return s && s.state === 'ready' && s.ws.readyState === WebSocket.OPEN;
  }
  function canReopen(s) {
    return s && ['ended', 'failed', 'disconnected'].indexOf(s.state) !== -1;
  }
  function snippetText() {
    var value = snippet.value;
    // Do not send Enter, paste multiline commands, or send terminal control keys.
    return value && !/[\x00-\x1f\x7f-\x9f\u2028\u2029]/.test(value) ? value : '';
  }
  function refreshInfo(s) {
    if (s && s.id !== activeId) return;
    reopen.hidden = !canReopen(s);
    snippet.disabled = !ready(s);
    fill.disabled = !ready(s) || !snippetText() || typeof s.term.paste !== 'function';
    var info = $('termInfo');
    if (!s) {
      info.textContent = '选一台在线设备，点「打开终端」。';
    } else if (s.state === 'connecting') {
      info.textContent = '正在连接 ' + s.device + ' …';
    } else if (ready(s)) {
      info.textContent = '已连接 ' + s.device + ' · ' + channelText(s) +
        '，直接打字就行；复制：选中即复制，粘贴：Ctrl+V';
    } else if (s.state === 'ready') {
      info.textContent = s.device + ' 的连接正在关闭…';
    } else {
      info.textContent = s.device + ' · ' + s.detail +
        '。可新开一个终端，旧标签保留输出。';
    }
  }

  snippet.onchange = function () { refreshInfo(currentSession()); };
  reopen.onclick = function () {
    var s = currentSession();
    if (canReopen(s)) openTerminal(s.device);
  };
  fill.onclick = function () {
    var s = currentSession();
    var value = snippetText();
    if (!ready(s) || !value || typeof s.term.paste !== 'function') return;
    s.term.paste(value);
    s.term.focus();
  };

  function activate(id) {
    if (activeId !== id) snippet.value = '';
    activeId = id;
    sessions.forEach(function (s) {
      s.el.classList.toggle('hidden', s.id !== id);
      s.tabEl.classList.toggle('on', s.id === id);
    });
    var s = currentSession();
    refreshInfo(s);
    if (s) {
      setTimeout(function () {
        if (currentSession() !== s) return;
        try { s.fit.fit(); } catch (e) {}
        s.term.focus();
      }, 30);
    }
  }

  function closePeer(s) {
    var pc = s.pc;
    s.pc = null;
    s.p2p = false;
    s.dc = null;
    s.rttMs = null;
    if (pc) { try { pc.close(); } catch (e) {} }
  }

  function closeSocket(s) {
    if (s.ws.readyState === WebSocket.OPEN ||
        s.ws.readyState === WebSocket.CONNECTING) {
      try { s.ws.close(); } catch (e) {}
    }
  }

  function finish(s, state, detail) {
    if (s.state !== 'connecting' && s.state !== 'ready') return;
    s.state = state;
    s.detail = detail;
    closePeer(s);
    closeSocket(s);
    s.tabEl.querySelector('span').textContent = s.device + '（' + detail + '）';
    s.tabEl.classList.toggle('offline', true);
    s.term.writeln('\r\n[' + detail + '。可点「新开终端」]');
    refreshInfo(s);
  }

  function closeSession(s) {
    var wasReady = ready(s);
    s.state = 'closed';
    closePeer(s);
    if (wasReady) {
      try { s.ws.send(JSON.stringify({ type: 'term_close' })); } catch (e) {}
    }
    closeSocket(s);
    s.term.dispose();
    s.el.remove();
    s.tabEl.remove();
    sessions = sessions.filter(function (x) { return x.id !== s.id; });
    if (activeId === s.id) {
      activate(sessions.length ? sessions[sessions.length - 1].id : null);
    }
  }

  function openTerminal(device) {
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
              rttMs: null, sessionId: null, state: 'connecting', detail: '' };
    sessions.push(s);
    tabEl.onclick = function (ev) {
      if (ev.target.tagName === 'I') { closeSession(s); return; }
      activate(id);
    };
    activate(id);
    term.writeln('正在连接 ' + device + ' …');

    var openingSize;
    ws.onopen = function () {
      if (s.state !== 'connecting') return;
      openingSize = { cols: term.cols, rows: term.rows };
      ws.send(JSON.stringify({ type: 'term_open',
                               cols: openingSize.cols, rows: openingSize.rows }));
    };
    ws.onmessage = function (ev) {
      if (s.state !== 'connecting' && s.state !== 'ready') return;
      var msg;
      try { msg = JSON.parse(ev.data); } catch (e) { return; }
      if (msg.type === 'term_data') {
        term.write(b64decodeToBytes(msg.data));
      } else if (msg.type === 'term_ready' && s.state === 'connecting') {
        s.state = 'ready';
        s.sessionId = msg.session_id || null;
        if (openingSize && (term.cols !== openingSize.cols || term.rows !== openingSize.rows)) {
          resizeTerminal({ cols: term.cols, rows: term.rows });
        }
        refreshInfo(s);
        tryP2p(s);
      } else if (msg.type === 'term_notice') {
        term.writeln('\r\n[提示] ' + msg.message);
      } else if (msg.type === 'term_exit') {
        if (msg.error) term.writeln('\r\n[提示] ' + msg.error);
        finish(s, 'ended', '已结束');
      } else if (msg.type === 'term_error') {
        if (msg.message) term.writeln('\r\n[提示] ' + msg.message);
        finish(s, 'failed', '打开失败');
      }
    };
    ws.onclose = function () {
      finish(s, s.state === 'connecting' ? 'failed' : 'disconnected',
        s.state === 'connecting' ? '连接失败' : '已断线');
    };
    term.onData(function (data) {
      if (!ready(s)) return;
      if (s.p2p && s.dc && s.dc.readyState === 'open') {
        try {
          s.dc.send(new TextEncoder().encode(data));
          return;
        } catch (e) { /* fall through to relay */ }
      }
      ws.send(JSON.stringify({ type: 'term_input', data: b64encode(data) }));
    });
    function resizeTerminal(size) {
      if (ready(s)) {
        ws.send(JSON.stringify({ type: 'term_resize', cols: size.cols, rows: size.rows }));
      }
    }
    term.onResize(resizeTerminal);
    term.onSelectionChange(function () {
      var sel = term.getSelection();
      if (sel) navigator.clipboard.writeText(sel).catch(function () {});
    });
  }

  async function tryP2p(s, attempt) {
    attempt = attempt || 0;
    if (!ready(s) || s.pc || !s.sessionId ||
        typeof RTCPeerConnection === 'undefined' || typeof api === 'undefined') return;
    var pc;
    try {
      pc = new RTCPeerConnection({
        iceServers: [
          { urls: 'stun:stun.cloudflare.com:3478' },
          { urls: 'stun:stun.l.google.com:19302' }
        ]
      });
      s.pc = pc;
      var dc = pc.createDataChannel('terminal', { ordered: true });
      dc.binaryType = 'arraybuffer';
      dc.onopen = function () {
        if (!ready(s) || s.pc !== pc) return;
        s.dc = dc;
        s.p2p = true;
        refreshInfo(s);
        updateRtt(s);
      };
      dc.onmessage = function (ev) {
        if (!ready(s) || s.pc !== pc || !s.p2p) return;
        if (ev.data instanceof ArrayBuffer) {
          s.term.write(new Uint8Array(ev.data));
        } else if (typeof ev.data === 'string') {
          s.term.write(ev.data);
        }
      };
      var dropToRelay = function () {
        if (s.pc === pc && s.p2p) {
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
      if (!ready(s) || s.pc !== pc) return;
      var res = await api('/admin/api/terminal/webrtc_offer', {
        session_id: s.sessionId,
        sdp: pc.localDescription.sdp
      });
      if (!ready(s) || s.pc !== pc) return;
      if (!res.sdp) throw new Error('no answer');
      await pc.setRemoteDescription({ type: 'answer', sdp: res.sdp });
      // Give ICE a bounded window; relay keeps working meanwhile.
      setTimeout(function () {
        if (ready(s) && !s.p2p && s.pc === pc) {
          closePeer(s);
          if (attempt < 2) tryP2p(s, attempt + 1);
        }
      }, 10000);
    } catch (e) {
      // Non-fatal: stay on relay, label already says 中转. Retry a few
      // times: first attempt may race the helper background download.
      if (!ready(s) || (pc && s.pc !== pc)) return;
      closePeer(s);
      refreshInfo(s);
      if (attempt < 3) setTimeout(function () { tryP2p(s, attempt + 1); }, 7000);
    }
  }

  async function updateRtt(s) {
    var pc = s.pc;
    if (!ready(s) || !pc || !s.p2p) return;
    try {
      var stats = await pc.getStats();
      if (!ready(s) || s.pc !== pc || !s.p2p) return;
      stats.forEach(function (r) {
        if (r.type === 'candidate-pair' && r.state === 'succeeded' &&
            r.currentRoundTripTime != null) {
          s.rttMs = r.currentRoundTripTime * 1000;
        }
      });
      refreshInfo(s);
    } catch (e) {}
    if (ready(s) && s.pc === pc && s.p2p) {
      setTimeout(function () {
        if (s.pc === pc) updateRtt(s);
      }, 5000);
    }
  }

  window.termOpen = function () { openTerminal($('termHost').value); };
  window.termRefreshDevices = refreshDevices;
  window.addEventListener('resize', function () {
    var s = sessions.find(function (x) { return x.id === activeId; });
    if (s && !$('tab-terminal').classList.contains('hidden')) {
      try { s.fit.fit(); } catch (e) {}
    }
  });
})();
