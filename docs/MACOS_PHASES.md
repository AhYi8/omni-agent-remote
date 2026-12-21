# macOS 远程控制后续阶段计划（Phase 2 ~ 4）

Phase 1 已完成并上线（2026-12-21，网关 0.7.2、streamer-mac 0.1.33-alpha）：
ScreenCaptureKit 采集 + VideoToolbox 硬编码 + CGEvent 键鼠注入 + 文本剪贴板 +
多显示器枚举 + P2P 直连，用户实测 60fps / RTT 20ms。

分工：streamer 与远控前端归 Antigravity；网关/客户端/部署发版归 Muse；
互审后合入 main，生产部署只由 Muse 执行（见 AGENTS.md）。

## Phase 2：体验对齐 Windows 全功能（高优先级）

执行顺序（2026-12-21 用户确认，Muse 审查后调整）：

1. **滚动手感修复**：`mac_input.rs` wheel 目前像素量放大 10 倍且离散无平滑，
   改为与浏览器 deltaY 等比（或按行单位）+ 平滑累积，对齐 Mac 本机手感。
2. **TCC 权限引导**：屏幕录制/辅助功能缺失时远控页状态徽标大白话提示 +
   一键打开「系统设置 → 隐私与安全性」对应页面指引。
3. **光标形状同步**：`NSCursor.currentSystemCursor` 匹配常见形状
   （箭头/工字/手型/十字/拉伸/禁用），经 P2P DataChannel 同步前端。
4. **图片剪贴板双向同步**：原生 `NSPasteboard` + `changeCount` 检测，
   PNG/TIFF ↔ BMP 与现有 DataChannel 分片协议对接。
5. **系统音频采集**：ScreenCaptureKit（macOS 13+）采集系统音频，
   复用 `ImaAdpcmEncoder` 经 DataChannel 发送；控制中心开关/音量，
   文案按平台动态切换（WASAPI / ScreenCaptureKit）。
6. **隐私屏**：先实测方案再实现——目标物理屏黑、远控画面可见；
   `NSWindowSharingNone` 方向相反，优先验证 SCContentFilter 排除遮罩窗口；
   断开/退出自动恢复。
7. **修饰键重映射 UI**：控制中心三行下拉（Win/Alt/Ctrl → ⌘/⌥/⌃），
   默认映射不变，localStorage 持久化，实时下发。
8. **文件传输与热切显示器验证**：`~/Downloads`/`~/Desktop` 路径、
   大文件拖拽、多屏坐标偏移联调。

验收：滚动顺滑；权限缺失有明确引导；光标形状正确切换；截图双向复制；
远端声音可听且开关/音量即时生效；隐私屏物理黑、远控可见、断开恢复；
修饰键改后即时生效且刷新保留。

## Phase 3：稳定性、兼容性与发版工程化（中优先级）

- 双架构正式发版：arm64 + x86_64（或 universal binary），正式 Release，
  Muse 更新 Dockerfile `STREAMER_MAC_*` pin 与 manifest。
- TCC 热恢复：评估稳定 bundle/identifier/签名，减少升级覆盖后重授权。
- 智能节能：静止 1.5s 降 2fps，输入/变化瞬间恢复。
- 分辨率热切与异常重建：显示器插拔、合盖/唤醒、锁屏/解锁后
  SCStream/VTCompressionSession 自动重建，无黑屏卡死。
- 可选：macOS 12.2 及以下 ffmpeg avfoundation 兜底。
- 可选：Apple Developer ID 签名 + 公证。

## Phase 4：macOS 专属增强（低优先级 / 长期）

- 双指手势与自然滚动开关、Mission Control 等手势快捷按钮。
- 原生快捷键与 IME 中文输入增强、多键盘布局适配。
- 登录界面/锁屏连接提示、Fast User Switching、休眠唤醒状态同步。
- Apple Silicon / Intel 核显画质调优（ProfileLevel、关键帧、HDR tone mapping）。
- macOS 单测补齐、PROTOCOL.md 与 README 补 macOS 远控说明与权限 FAQ。
