# 交付报告：OAR P2P 远控黑屏攻坚（streamer 0.1.47）

- **日期**：2026-12-24
- **负责人**：Antigravity
- **分支**：`antigravity/fix-p2p-blackscreen`（基于 `origin/main` `ffa8e86`，未合入 `main`、未碰 `Dockerfile`/网关版本号、未动生产容器）
- **Release Tag**：`streamer-v0.1.47`
- **下载 URL**：`https://github.com/AhYi8/omni-agent-remote/releases/download/streamer-v0.1.47/streamer-0.1.47.exe`
- **SHA256**：`19b3d15a6f113be9efa8ddf6c195e33e649056f6105544d88cddcb5ba00ef2d3`
- **文件大小**：`24,296,960` 字节（`--version` 冒烟：`streamer 0.1.47`，退出码 `0`）

---

## 一、根因定案（四重叠加，实测逐帧取证）

在 lenovo 本机直接调用 `WgcCapturer` + `hwram:h264_amf` 采集/编码并逐帧解析 Annex-B NAL、配合 `ffmpeg` 独立解码与 `agent.log` / `hwcodec` / `str0m` 源码核查，确认 **WGC 采集画面本身完全正常**（`2560x1600`，`99.9%` 非零像素，`meanRGB=(128.6, 150.3, 171.3)`），真正导致 dell Chrome 持续黑屏（`decode_fps=0, render_fps=0`）的是以下四个叠加根因：

### 1. 主杀手：`h264_amf` 仅在编码器第 0 帧输出 SPS/PPS，后续周期 IDR 缺失参数集
- `hwcodec/cpp/common/util.cpp:44` 误将 `AV_CODEC_FLAG2_LOCAL_HEADER` 写入 `c->flags`（应为 `c->flags2`）且未配置 AMF `header_spacing`。
- 本机 `hwram:h264_amf` 实测逐帧 NAL：
  - 第 0 帧（1920x1200）：`key=true len=145204 nals=[9(AUD), 7(SPS), 8(PPS), 5(IDR)]`，`sps_plid=640432`（High Profile Level 5.0）
  - 第 1~89 帧：`key=false len=315..6174 nals=[9, 1]`
  - **第 90 帧周期 IDR**：`key=true len=158902 nals=[9(AUD), 5(IDR)]`（**无 SPS 7、无 PPS 8！**）
  - 2560x1600 同理：第 0 帧 `[9, 7, 8, 5]`（172 KB），第 90 帧 `[9, 5]`（245 KB，**无 SPS/PPS**）。
- 推流端启动后立刻开始编码，而浏览器完成 P2P ICE/DTLS 需 1~3 秒；**第 0 帧在 `!sess.connected` 期间被 `p2p.rs` 丢弃**。之后 P2P 连上后发往 Chrome 的所有帧（含第 90/180/… 帧 IDR）全部不含 SPS/PPS，接收端永远报 `non-existing PPS 0 referenced` 无法初始化解码器，黑屏锁死。
- **完整解释所有历史现象**：
  - `0.1.44`（2560x1600 DXGI）和 `0.1.46`（1920x1200 WGC）：编码器均在 P2P 建连前启动，第 0 帧被丢弃 -> 永久黑屏；P 帧 350~600 B × ~10 fps 恰好是 `mbps_received=0.04`（40 kbps）。
  - UU 远程连上切 `1920x1080` 或中途回退 WGC `1920x1200`（`16:08:19`）为何画面立刻恢复：当时 P2P 已建连，`session.rs` **重建了全新编码器**，新编码器第 0 帧 `[9, 7, 8, 5]` 直接送入已连上的 P2P，Chrome 立即出画。

### 2. 二号杀手：PLI / `force_idr` / P2P 建连关键帧请求在 `h264_amf` 上完全无效
- `session.rs` 收到 `take_keyframe_request` 或 `Action("force_idr")` 时仅调用 `encoder.set_quality(ratio)`；而 `hwcodec` 的 `change_bit_rate` 仅改写 `c->bit_rate`，不会触发 AMF 强制 IDR。
- 本机实测：第 15 帧前调用 `set_quality(同码率)`、第 25 帧前调用 `set_quality(新码率)`，输出均为 `key=false nals=[9, 1]`（无 IDR）。在静止节能 2 fps 下，等待下一个 90 帧周期 IDR 长达 45 秒；若屏幕完全静止，建连后甚至不会立刻编码出帧。

### 3. H.264 SDP Profile / `packetization-mode` 协商错配
- `hwcodec`（Windows `FF_PROFILE_H264_HIGH`）与 VideoToolbox（macOS）实际输出的都是 **High Profile**（`sps_plid=640432`）。
- 旧 `p2p.rs` 用 `.find(|p| p.spec().codec == Codec::H264)` 盲选 Chrome Offer 中第一个 H.264 PT：**`Pt(102)`（`profile-level-id=42001f` Baseline Level 3.1）**，忽略了同 SDP 中的 **`Pt(118)`（`profile-level-id=64001f` High, `packetization-mode=1`, RTX `119`）**，且 `enable_h264(true)` 还保留了与 `str0m` STAP-A/FU-A 不兼容的 `packetization-mode=0` 条目。

### 4. 大尺寸 IDR 无平滑突发（145~245 KB 瞬时灌包）导致 UDP 丢包
- 实测单帧 AMF IDR 为 145~159 KB（1920x1200）至 172~245 KB（2560x1600），约 130~225 个 RTP 包。
- `str0m` 默认 `NullPacer` 在单次 `poll_output` 循环内 <0.5 ms 全部同步 `send_to`，瞬时远超 Windows 默认 64 KB UDP 接收缓冲与局域网/Wi-Fi 队列，引发 IDR 突发丢包（复现现场 ~12% 丢包）。

### 5. 附带修复：运行期动态调低 `max-width` 切回 DXGI 缩放的潜在回归
- 若会话以原生 DXGI 启动，运行期通过 `Set` / DataChannel `Config` 下调 `max-width` 进入缩放态时，原代码未切换到 WGC，会再次触发 `0.1.45` 的 `frame.to()` 转换失败。现已同步在运行期缩放前切至 WGC。

---

## 二、改动摘要

仅改动 `streamer/`（不动 `Dockerfile`、网关或前端）：

1. **`streamer/src/rtsp.rs`**
   - 新增平台无关 `H264StreamState`：持续解析并缓存最新 SPS（NAL 7）、PPS（NAL 8）及 `profile_idc`；对缺失 SPS/PPS 的任意 IDR（NAL 5）自动前置 `[00 00 00 01, SPS, 00 00 00 01, PPS]` 并清理冗余 AUD，保证每个 IDR 均自包含可解码。
   - `Publisher::send_frame` 同步支持对缺参数集的 IDR 自动补发缓存 SPS/PPS（兼顾 RTSP 重连回退路径）。
   - 新增单测 `h264_stream_state_injects_cached_sps_pps_into_bare_idr`。

2. **`streamer/src/p2p.rs`**
   - **SDP 编解码与 PT 选择**：`configure_h264_codecs` 仅配置 `packetization-mode=1` 且带 RTX 的 H.264 档位（优先 High `64001f` / Constrained High `640c1f`，保留 Main `4d001f` / Constrained Baseline `42e01f` / Baseline `42001f` 兜底）；新增 `select_h264_pt` 按 `packetization-mode=1` + 实际 SPS `profile_idc` + RTX 评分选 PT，并在 SPS 到达后动态校正。
   - **全程参数集嗅探 + 首帧关键帧门控**：`run_loop` 在未连接状态仍通过 `H264StreamState::observe` 嗅探 SPS/PPS（不再丢失第 0 帧参数集）；建连初置 `awaiting_keyframe=true` 丢弃首帧 IDR 前的孤儿 P 帧，且不再因 `Connected` -> `Completed` 重复触发双关键帧；写视频出错改为限频日志输出而非静默吞错。
   - **紧急建连关键帧信号**：新增 `P2pHandle::take_urgent_keyframe()`，建连瞬间零冷却触发首帧 IDR。
   - **非阻塞令牌桶突发平滑器 `TxPacer`**：单次突发上限 `28 KB`（低于 Windows 64 KB UDP 缓冲一半）、平滑速率 `40 Mbps`（`5000 B/ms`）、严格 FIFO 顺序；普通小 P 帧 / STUN / DTLS / 输入零延迟，145~245 KB IDR 平滑发出不溢缓冲且不阻塞收包。
   - 新增单测：`select_h264_pt_prefers_high_pm1_over_baseline_and_pm0`、`tx_pacer_caps_idr_burst_and_preserves_order`、`str0m_p2p_loopback_late_join_injects_sps_pps_and_selects_high_pt` 与本机硬件端到端回环验证测试 `live_wgc_amf_str0m_loopback_decodable`（`#[ignore]`）。

3. **`streamer/src/session.rs`**
   - 新增 `force_idr_now`：建连紧急请求（0 ms 冷却）、RTCP PLI/FIR（HwRam 1500 ms 冷却防风暴 / VRAM 250 ms）与 `Action("force_idr")` 在 `HwRamEncoder` 上重建编码器（本机实测 ~125 ms init + 12~15 ms encode，100% 保证首帧 `[AUD, SPS, PPS, IDR]`），并**立即用最近缓存 YUV 帧重编发出**，确保纯静止桌面建连后 ~140 ms 内即出画。
   - 运行期动态下调 `max-width` 进入缩放态时自动切换 WGC 采集。
   - RTSP 路径共享 `H264StreamState` 归一化，避免 RTSP 重连后丢失 SPS/PPS。

4. **`streamer/Cargo.toml` / `streamer/Cargo.lock`**
   - 版本由 `0.1.46` 升至 `0.1.47`。

---

## 三、自证证据（修复前复现 vs 修复后端到端解码验证）

### 1. 修复前复现（对照基线）
- 本机 `WGC + hwram:h264_amf 1920x1200` 连续编码 105 帧，丢弃前 5 帧（模拟 P2P 在第 0 帧后建连）保存为 `amf_1920x1200_late5.h264`（包含第 90 帧周期 IDR `[9, 5]`）。
- `ffmpeg -v info -f h264 -i amf_1920x1200_late5.h264 -f null -`：
  - **结果**：退出码 `1`，持续报错 `[h264] non-existing PPS 0 referenced` / `no frame!`，**解码 0 帧**（即使经过第 90 帧 IDR 仍完全解不出）。
  - 对照组 `amf_1920x1200_all.h264`（含第 0 帧）：105/105 帧全部正常解码。

### 2. 修复后全量单测与内存 P2P 回环
- 命令：`cargo test --target x86_64-pc-windows-msvc`
- **结果**：**81 passed; 0 failed; 1 ignored**（`0.21s`），包含模拟 Chrome 多 Profile SDP + 丢弃第 0 帧 + 裸 AMF IDR 的 `str0m` 发送端↔接收端内存回环测试 `str0m_p2p_loopback_late_join_injects_sps_pps_and_selects_high_pt`。

### 3. 修复后本机真硬件 `WGC + h264_amf + str0m DTLS/SRTP` 端到端回环 + `ffmpeg` 解码像素验证
- 方法：运行 `cargo test --target x86_64-pc-windows-msvc live_wgc_amf_str0m_loopback_decodable -- --ignored --nocapture`：
  1. 用 `WgcCapturer::new_primary()` 采集 lenovo 真实桌面（2560x1600 -> 1920x1200）。
  2. 用真实 `hwram:h264_amf` 在建连前先编码 5 帧（丢弃不发，仅由 `H264StreamState` 嗅探）。
  3. 构造与 dell Chrome 一致的多 Profile Offer（含 `102=42001f`、`104=42001f pm=0`、`108=42e01f`、`116=4d001f`、`118=64001f` + RTX），跑完整 `str0m` ICE + DTLS + SRTP 握手与 RTP 收发。
  4. 建连后执行 `HwRamEncoder` 重建即出首帧 IDR，并连续发送 95 帧（覆盖第 90 帧 AMF 裸周期 IDR `[9, 5]`），经 `TxPacer` 限突发发送、接收端 `str0m` 解包落盘为 `loopback_rx.h264`（全量 95 帧）和 `loopback_rx.h264.from90.h264`（仅从第 90 帧周期 IDR 切入）。
  5. 用 `C:\ProgramData\McpGatewayAgent\ffmpeg.exe` 独立解码上述两份接收端码流并导出首帧 RGB24 验证像素。
- **实测输出**：
  - 回环汇总：`LOOPBACK OK: encoder=hwram:h264_amf pt=Some(Pt(118)) sent=95 rx=95 rtp_pkts=387 max_burst=28022B`
  - 全量 95 帧解码：`ffmpeg -v error -stats -f h264 -i loopback_rx.h264 -f null -` -> **`frame=95`, `exit=0`，零错误**。
  - 首帧像素校验：`PIXEL[rx_f0.rgb]: len=6912000 (expected=6912000) nonzero_samples=230384/230400 (100.0%) meanRGB=(127.5,148.7,170.4)`（与采集源桌面 `(128.6,150.3,171.3)` 高度吻合，证实非黑帧）。
  - 第 90 帧周期 IDR 独立切入解码：`ffmpeg -v error -stats -f h264 -i loopback_rx.h264.from90.h264 -f null -` -> **`frame=5`, `exit=0`，零错误**；首帧像素 `len=6912000`, `nonzero_samples=230381/230400 (100.0%)`, `meanRGB=(129.6,149.7,167.7)`。

---

## 四、给阿一（发版经理）的接力信息

```text
tag:    streamer-v0.1.47
url:    https://github.com/AhYi8/omni-agent-remote/releases/download/streamer-v0.1.47/streamer-0.1.47.exe
sha256: 19b3d15a6f113be9efa8ddf6c195e33e649056f6105544d88cddcb5ba00ef2d3
branch: antigravity/fix-p2p-blackscreen
```

请阿一复核 `git diff origin/main..origin/antigravity/fix-p2p-blackscreen` 与 Release 资产 SHA256 后合入 `main`、更新 `Dockerfile` pin 并部署野草云。
