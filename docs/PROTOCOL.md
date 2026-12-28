# omni-agent-remote 共同契约（PROTOCOL）

> 双人协作的冻结接口。改动本文件任何一节，须 Muse 与 Antigravity 双方确认，
> 并在同一提交里同步实现与测试。版本基线：streamer 0.1.33 / client 0.6.16 /
> gateway 0.6.0（2026-12-20）。

## 1. 设备 WS 通道（网关 ↔ 客户端）— Muse 维护

- 入口：`wss://<网关域名>/agent`，JSON 文本帧，`type` 字段判别。
- 客户端 → 网关：
  - `enroll`：一次性注册码换长期凭据（字段 `code`/`hostname`/`username`）。
  - `hello`：凭据上线（`host_id`/`credential`/`services`/`os`）。
  - `ping` → 网关回 `pong`（保活）。
  - `res`：对网关 `req` 的响应（按 `id` 配对）。
  - `stream_progress`：推流组件下载/启动进度（远控页展示）。
- 网关 → 客户端：
  - `enrolled` / `hello_ok`：注册/上线成功。
  - `req`：调用请求，`method` 取值：`mcp_call`/`tools_list`（桌面工具）、
    `exec`（命令）、`file_read`/`file_write`、`get_config`/`set_config`、`update`、
    远控类 `start_stream`/`stop_stream`/`stream_set`/`stream_status`/
     `stream_feedback`/`remote_input`/`webrtc_offer`、锁屏能力 `secure_status`/
    `enable_secure_helper`、`ping`；客户端以 `res` 回结果。`enable_secure_helper`
    只在被控机当前会话发起一次本机 UAC 确认，不具备后台静默提权能力。锁屏模式与
    普通推流复用同一个 `streamer.exe`，但由 SYSTEM 任务运行在受保护目录中。
  - `error`：协议错误（如期望 hello/enroll 却收到其它首帧）。
- RPC 并发与时限（任务 8）：网关 `req` 带 `deadline_ms`（= 网关侧超时）。
  客户端 `ping`/`stream_status` 走快速通道，不排在长命令后面；其余 RPC
  并发执行但有上限与有界队列，满了立即回 `res ok=false` 明确报错。
  请求在客户端队列里等超过 `deadline_ms` 时回过期错误且不执行。
  老客户端忽略 `deadline_ms`（串行行为不变）；老网关不带该字段时
  客户端不做过期丢弃。`hello`/`enroll` 的 `hostname`/`username`
  每次上线刷新设备记录（设备名不变）。
- tools/list：绑定 Linux 设备或无桌面工具权限的 Token 不请求桌面
  工具清单；桌面清单拉取短超时 + 缓存，失败短时负缓存，不阻塞
  本地工具清单返回。
- 443 中继隧道：`wss://<网关域名>/remote-tunnel`，首帧 `tunnel_hello`
  （`session_id` + 发布密钥），网关回 `tunnel_ok` 后转发 RTSP 字节流。
  仅 443 出站的电脑靠它推流，零配置自动回退。

## 2. manifest.json（GET /downloads/manifest.json）— Muse 维护

客户端自更新与 streamer 热更新的唯一事实源。字段只增不改名（0.8.29 起
Windows 锁屏助手并入 streamer，旧 `secure_helper_*` 字段停止下发）：
`gateway_version`、`client_version`/`client_sha256`（agent.ps1）、
`mac_client_version`/`mac_client_sha256`（agent.py）、
`streamer_version`/`streamer_sha256`/`streamer_exe`/
`streamer_signature`/`streamer_public_key`（同一个 Windows streamer 同时承担普通推流和
SYSTEM 锁屏模式，升级必须携带 Ed25519 签名）、
`ffmpeg_version`/`ffmpeg_sha256`/`ffmpeg_exe`、
`windows_mcp_version`/`wheel`/`wheel_sha256`、
`windows_mcp_exe`/`windows_mcp_exe_version`/`windows_mcp_exe_sha256`、
`macos_mcp_version`/`macos_mcp_binary`/`macos_mcp_arm64_sha256`/`macos_mcp_x86_64_sha256`。
sha256 按生产文件字节计算（CRLF），改行尾等于改版本，禁止无谓转换。
`streamer_signature` 必须是 Ed25519 对
`v1|<streamer_version>|<streamer_sha256>|1` 的 base64 签名，
`streamer_public_key` 是 32 字节原始公钥的 base64；streamer 的 SYSTEM broker 在下载前
强制验签，失败会保留旧版本。发布签名的离线私钥不进入仓库或生产服务器，使用
`packaging/sign_streamer.py sign` 生成签名与公钥；`streamer.exe` 内置发布公钥，
SYSTEM broker 只信任内置发布公钥，不从配置覆盖。安装器校验
`manifest.streamer_public_key` 必须等于安装器内置的发布公钥，再校验 SHA256
并运行 `streamer.exe --version` 冒烟检查后才安装到受保护目录。轮换发布公钥时
须同步更新 streamer 内置值、Dockerfile pin 与安装脚本期望值。初始安装仍通过
OAR HTTPS 获取安装脚本，首次安装的信任仍依赖 OAR HTTPS 与发布 SHA256。
`streamer.exe` 普通模式接受推流参数，`--broker`/`--worker`/`--dump-state` 进入
SYSTEM 锁屏链路；SYSTEM 副本必须放在 `Program Files\McpGatewayAgentSecure\versions\`
且仅管理员可写，用户态副本仍在 `ProgramData\McpGatewayAgent\streamer.exe`。

## 3. MCP 工具清单 — Muse 维护

统一入口 `POST /mcp`（Bearer token），每工具带可选 `device_id`，
路由优先级：token 绑定 > `device_id` > 后台默认设备。
- 网关本地工具：`list_devices`、`gateway_status`、`ssh_exec`、`Drag`、
  `upload_file`、`download_file`、`dsh`、`list_dir`、`read_file`、`write_file`、
  `search_files`、`system_info`、`list_processes`、`list_windows`、
  `focus_window`、`open_url`、`http_get`、`file_ops`（move/copy/delete/mkdir）。
  `ssh_exec` 支持 `cwd` 参数。
- 桌面工具（转发 Windows-MCP / macOS-MCP）：`Snapshot`、`Screenshot`、`Scrape`、
  `Click`、`Move`、`Type`、`Shortcut`、`Scroll`、`App`、`PowerShell` 等上游工具名原样透传；
  网关在 tools/list 时瘦身其描述与 schema 噪音（功能不变）。后台 Token 配置提供
  「精简集」一键预设（本地工具+常用桌面工具），写入既有 allowed_tools，不新增字段。
- 工具分组（token 权限）：`desktop` / `command` / `files` / `dsh` / `system`；
  只读 token 仅限 `READONLY_TOOLS` 集合。Linux 设备只放行 `ssh_exec` 与文件/系统工具，
  桌面工具在网关拦截。新增工具必须同时登记分组与只读集合。

## 4. DataChannel DcEnvelope（浏览器 ↔ streamer）— Antigravity 维护

### 4.1 传输通道与编码

- 通道：WebRTC 有序可靠 DataChannel，名称固定为 `"input"`（浏览器侧 `createDataChannel("input", {ordered: true})`）。
- 帧格式：UTF-8 文本帧（JSON 对象），以 `"type"`（`snake_case`）区分消息类型。
- 历史兼容（仅浏览器 → streamer 键鼠输入）：当前浏览器 `remoteFlush()` 仍发送顶层 JSON 数组 `InputEvent[]`；streamer（`streamer/src/p2p.rs` `parse_dc_message`）优先按带 `"type"` 的 `DcEnvelope` 解析，失败时回退解析为 `Vec<InputEvent>`。

### 4.2 DataChannel 消息表（按代码实况）

| `type` | 方向 | 字段 | 用途与约束 |
|---|---|---|---|
| `input`（或顶层数组） | 浏览器 → streamer | `events: InputEvent[]`（或裸 `InputEvent[]`）。`InputEvent`: `type`（`"move"`/`"down"`/`"up"`/`"wheel"`/`"key_down"`/`"key_up"`/`"text"`）、`x?`、`y?`（像素坐标，streamer 叠加当前显示器 `origin_x`/`origin_y`）、`button?`（`"left"`/`"middle"`/`"right"`，默认 `"left"`）、`delta_x?`、`delta_y?`、`key?`、`text?` | 低延迟键鼠与 IME 文本注入（enigo）。 |
| `ping` | 浏览器 → streamer | `t: f64`（浏览器 `performance.now()`） | RTT 探测（浏览器每 2s 发一次）。 |
| `pong` | streamer → 浏览器 | `t: f64`（原样回传） | 响应 `ping`，浏览器计算 RTT 展示在 HUD。 |
| `force_idr` | 浏览器 → streamer | 无额外字段 | 请求编码器输出 IDR 关键帧（250ms 冷却防洪泛）。 |
| `config` | 浏览器 → streamer | `bitrate_kbps?: u32`、`fps?: u32`、`auto_qos?: bool`、`max_width?: u32`（`0` 为原画不缩放）、`power_save?: bool` | 免重启热切码率/帧率/QoS/最大宽度/智能节能（`max_width` 即时重建编码器在 Windows WGC 与 macOS SCStream 模式下生效；DXGI/GDI 下仅更新目标上限）。 |
| `privacy` | 双向 | `enabled: bool` | 开关被控端防窥隐私屏（Windows `WDA_EXCLUDEFROMCAPTURE` / macOS `SCContentFilter` 排除遮罩窗口）；P2P 断开时 streamer 自动关闭；macOS 侧回推权威开关状态。 |
| `monitor` | 浏览器 → streamer | `index: usize` | 热切换到指定索引显示器（Windows 切 WGC / macOS 切 ScreenCaptureKit 显示器，并同步输入坐标偏移）。 |
| `monitors` | streamer → 浏览器 | `list: [{index, name, x, y, width, height, primary}]`、`active: usize` | DataChannel 打开时及切屏成功后推送可用显示器列表与当前激活索引。 |
| `tcc` | streamer → 浏览器 | `screen_recording: bool`、`accessibility: bool` | macOS 端推送屏幕录制与辅助功能 TCC 授权状态（DC 打开时及状态变化时）。 |
| `modifier_map` | 浏览器 → streamer | `meta: "command"\|"option"\|"control"`、`alt: ...`、`control: ...` | macOS 修饰键实时重映射配置（默认 Win→Command、Alt→Option、Ctrl→Control），更新前自动释放已按下修饰键。 |
| `action` | 浏览器 → streamer | `name: string`（已实现：`"lock_screen"` / `"restart_explorer"` / `"force_idr"` / `"release_mods"` / `"open_tcc_screen_recording"` / `"open_tcc_accessibility"` / `"check_tcc"`） | 触发被控端快捷系统操作、刷新关键帧或打开 macOS 系统设置对应 TCC 权限页。 |
| `stats` | streamer → 浏览器 | `actual_fps: f64`、`target_fps: u32`、`bitrate_kbps: u32`、`enc_w: usize`、`enc_h: usize`、`capture: "dxgi"\|"wgc"\|"gdi"\|"sck"`、`encoder: string`、`capture_ms: u64`、`encode_ms: u64`、`idle: bool`、`power_save: bool` | 每 2s 推送一次实时采/编状态与节能状态供 HUD 展示；`idle=true` 表示静止节能降帧中（无键鼠输入且无画面变化超 1.5s，降到 2fps，输入/画面变化瞬间恢复）。 |
| `cursor` | streamer → 浏览器 | `shape: string`（CSS 光标名：`default`/`text`/`wait`/`crosshair`/`nwse-resize`/`nesw-resize`/`ew-resize`/`ns-resize`/`move`/`not-allowed`/`pointer`/`progress`/`help`） | 每 40ms 轮询宿主光标，仅变化时推送。 |
| `notice` | streamer → 浏览器 | `code: string`、`message: string`（已实现 `code`：`"secure_desktop"` / `"secure_desktop_unavailable"` / `"monitor_switch_failed"` / `"display_rebuilt"` / `"file_down_err"` / `"display_asleep"`） | 向远控页推送异常/受阻提示；Windows 锁屏由本机 SYSTEM 锁屏助手接管时继续输出真实安全桌面帧，助手缺失或协议不兼容时推 `secure_desktop_unavailable`，前端不再把旧帧显示为实时并停止自动清除该提示；解锁后真实帧恢复才清除。 |
| `clipboard` | 双向 | `text: string` | 文本剪贴板同步（streamer 每 400ms 轮询剪贴板序号，变化时推送；写回时更新序号防回环）。注：实际 `type` 名为 `clipboard` 而非 `clip`。 |
| `clip_img_start` | 双向 | `id: u32`、`total: usize`（完整 base64 长度） | 剪贴板图片分片开始（无单独 `clip_img` 类型；入站上限 12 MiB base64）。 |
| `clip_img_chunk` | 双向 | `id: u32`、`data: string`（每片 24 KiB base64 字符） | 剪贴板图片分片数据。浏览器 → streamer 为 32-bit BGRA DIB（40 字节头，无 BMP 文件头）；streamer → 浏览器为完整 BMP（含 14 字节文件头）。 |
| `clip_img_end` | 双向 | `id: u32` | 剪贴板图片分片结束，接收端重组并写入剪贴板或渲染预览。 |
| `file_list` | 浏览器 → streamer | `dir: "downloads" \| "desktop"`（其它值回退 `"downloads"`） | 请求列出被控端安全目录下的文件。 |
| `file_list_res` | streamer → 浏览器 | `dir: string`、`files: [{name: string, size: u64, mtime: u64}]` | 返回按 `mtime`（Unix 秒）降序的最多 40 个普通文件。 |
| `file_caps` | streamer → 浏览器 | `version: u32`（当前 `1`）、`cancel: bool`、`sha256: bool` | DataChannel 打开后由新版 streamer 主动通告文件能力；老版本两端都会忽略未知消息或字段。 |
| `file_up_start` | 浏览器 → streamer | `id: u32`、`name: string`、`size: u64`、`sha256?: string`（64 位十六进制） | 开始上传文件到被控端 `Downloads` 目录（单文件上限 100 MiB，文件名严格净化并自动防覆盖重命名）。先写入同目录 `.part` 临时文件；旧浏览器不带 `sha256` 时只核对大小。 |
| `file_up_chunk` | 浏览器 → streamer | `id: u32`、`data: string`（原始 16 KiB 分片后 base64） | 上传文件数据分片，streamer 流式落盘。 |
| `file_up_end` | 浏览器 → streamer | `id: u32` | 上传分片结束，核对声明大小与可选 SHA-256 后原子发布为最终文件。 |
| `file_up_cancel` | 浏览器 → streamer | `id: u32` | 取消指定上传并清理 `.part` 临时文件；取消、DataChannel/ICE 断开或 30 秒无新分片超时均不会留下半成品，streamer 启动时另会回收超过 24 小时的遗留临时文件。`sha256` 与 `file_up_cancel` 仅在新版 capability 通告后由新版前端发送，旧版按原 `start/chunk/end` 流程回退。 |
| `file_up_done` | streamer → 浏览器 | `id: u32`、`name: string`、`path: string`、`size: u64` | 上传成功回执（返回最终文件名、完整路径与实际写入字节数）。 |
| `file_up_err` | streamer → 浏览器 | `id: u32`、`error: string` | 上传开始/分片/结束/超时任一步失败回执。 |
| `file_down_req` | 浏览器 → streamer | `dir: "downloads" \| "desktop"`、`name: string` | 请求下载被控端安全目录下的指定普通文件（上限 100 MiB）；失败时返回 `notice`（`code: "file_down_err"`）。 |
| `file_down_start` | streamer → 浏览器 | `id: u32`、`name: string`、`size: u64` | 下载开始头信息。 |
| `file_down_chunk` | streamer → 浏览器 | `id: u32`、`data: string`（原始 16 KiB 分片后 base64） | 下载文件数据分片。 |
| `file_down_end` | streamer → 浏览器 | `id: u32` | 下载分片结束，浏览器合并触发保存。 |
| `audio`（控制） | 浏览器 → streamer | `enabled: bool` | 开关被控端 WASAPI 系统音频回环采集。 |
| `audio`（数据） | streamer → 浏览器 | `sr: u32`（`24000`）、`n: usize`（`960`）、`p: i32`、`i: usize`、`d: string`（base64） | 仅在开启且非静音时推送 ~40ms 单声道 24 kHz IMA-ADPCM 块（`p` 为起始 predictor，`i` 为 step index，`d` 为 480 字节 ADPCM 的 base64）。 |

### 4.3 观看权限服务端强制（capability / mode）

会话权限由网关签发、streamer 强制，前端拦截只是体验层：

- 字段：`capability` 是签发上限（`control` / `watch`），`mode` 是当前模式（`control` / `watch`），`mode_version` 是同一会话内单调递增的模式版本（新建会话为 1，每次实际切换 +1）。`capability=watch` 的会话 `mode` 恒为 `watch`，任何请求都不能升为 `control`；`capability=control` 的会话可在两模式间即时切换、不重连。服务端会话是唯一事实源：前端重连时只带 `session_id` 和上次已知 `mode` 作提示，不自行决定权限；拿到服务端确认前按 watch/只读处理，旧会话失效或 capability 无法确认时默认 watch、不得默认回到 control。`mode_version` 只在同一 `session_id` 内可比，前端只接受不小于已知的版本，旧重连/切换响应不得覆盖新切换；重连生成新会话时以新会话首次服务端响应重新建立基线。
- 多屏（多 session 并行）：不同设备可同时各开一个 session 并行（2/4/9/16 分屏），`mode`/`capability`/`mode_version` 每 session 独立、互不串扰。同一台设备只许一格：`POST /admin/api/remote/start` 可带 `pane_id`（分屏标识，≤64 字符字母数字 `-_`）与 `replace`；同设备已有 live session 且不是同 `pane_id` 重开、也不是 `replace=true` 时返回 409 `code=device_conflict`（带 `existing_session_id`/`existing_pane_id`，大白话说明先关原分屏），不再静默替换顶掉原分屏。同 `pane_id` 重开或 `replace=true` 替换该设备旧 session（单屏重开/孤儿会话恢复）。全局 live session 上限默认 16（`REMOTE_MAX_SESSIONS` 可调 1..64），超限返回 409 `code=session_limit`。`POST /admin/api/remote/list` 列 live 分屏（`session_id`/`host`/`device`/`pane_id`/`mode`/`capability`/`mode_version`/`channel`/过期时间，不含 publish/view key）；`start`/`status`/`mode` 响应带 `device`/`pane_id`，`start` 另带 `active_sessions`/`session_limit`。审计 `remote_*` 事件带 `device`/`session_id`/`pane_id`，冲突与超限分别记 `remote_start_conflict`/`remote_start_limit`。
- 签发与切换：`POST /admin/api/remote/start` 接受 `mode`（管理员会话 `capability` 恒为 `control`），响应带 `session_id` / `mode` / `capability` / `mode_version` / `permission_enforced`；`POST /admin/api/remote/status` 与 `POST /admin/api/remote/webrtc_offer` 响应同样带齐 `session_id` / `mode` / `capability` / `mode_version`，供重连恢复时对齐。切换走 `POST /admin/api/remote/mode`（管理员 Cookie + CSRF，体 `{"session_id","mode"}`），成功与只读升权被拒（403）响应都带齐上述四字段；只读会话请求 `control` 返回 403 且不递增 `mode_version`。网关记录是 HTTP 输入的权威，agent/streamer 副本是 DataChannel 的权威；`permission_enforced=false` 表示 agent/streamer 未确认（老版本），此时只有网关 HTTP 层强制，界面与审计不得声称 streamer 已强制。
- 网关到 agent：`start_stream` / `webrtc_offer` 参数带 `mode` + `capability` + `mode_version`；模式切换复用 `stream_set` 参数 `mode` + `capability` + `mode_version`，agent 回 `mode_applied`。agent 启动 streamer 时传 `--remote-mode` / `--remote-capability`，运行中经 stdin `{"cmd":"set","mode":...,"capability":...}` 更新。浏览器 DataChannel 永远不能改权限。
- HTTP 输入：`POST /admin/api/remote/input` 在 watch 下返回 403，事件不达 agent。唯一例外是纯安全释放批次（全部为 `key_up` / `up`），防止切观看时按键或鼠标键卡住；混合批次整体拒绝。
- DataChannel（watch 白名单）：允许 `ping`、`force_idr`、`config`、`audio`、`monitor`、`action:force_idr`、`action:check_tcc`；拒绝 `input`（安全释放除外，释放事件坐标被剥离以免移动光标）、`privacy`、`clipboard`、`clip_img_*`、`file_*`、`modifier_map`、其余 `action` 与未知类型。streamer 向 watch 观看者也不推送宿主剪贴板与文件负载（含切入 watch 前已排队的）。
- 审计：`remote_start` / `remote_mode` / `remote_stop` 记 `mode` + `capability`（及 `permission_enforced`）；被拒的 HTTP 输入记 `remote_input_denied`（每会话至多每 60 秒一条防刷日志），只读会话试图升权记 `remote_mode_denied`。审计只记谁（IP）/ 何时 / 类型 / 设备，不记输入内容。
- 兼容：老网关不发 `mode` 时 agent/streamer 默认 `control`（旧行为）；老 agent/streamer 收到新字段会忽略，网关以 `permission_enforced=false` 如实上报。临时只读分享链接尚未实现：当前同一设备只许一格、单 streamer 单 P2P，分享会话会与操控格冲突，待多观看者架构再做；本节的 watch capability 是其权限基础。

### 4.4 P2P 信令（Offer / Answer / ICE）经网关转发格式

- **ICE 策略（无 Trickle ICE）**：采用 Vanilla ICE，**无独立 ICE candidate 信令消息**。
  - 浏览器侧收集完 ICE candidate 后（STUN：`stun:stun.cloudflare.com:3478`、`stun:stun.l.google.com:19302`，`iceGatheringState === "complete"` 或超时 2500ms）将完整 SDP Offer 一次性提交。
  - streamer 侧（`str0m`）枚举本机可用 IPv4 host candidate 并并发探测 STUN（`stun.miwifi.com:3478`、`stun.cloudflare.com:3478`、`stun.l.google.com:19302`，超时 900ms）获取 srflx candidate，全部内嵌在 SDP Answer 中一次性返回。
- **第 1 跳（浏览器 ↔ 网关，HTTP JSON，需管理员 Cookie + `X-Admin-CSRF`）**：
  - 请求：`POST /admin/api/remote/webrtc_offer`，请求体 `{"session_id": string, "sdp": string}`（`sdp` 上限 65536 字节）。
  - 成功（200）：`{"ok": true, "sdp": string}`。
  - 失败（400/404/409/502/503）：`{"error": string}`。
- **第 2 跳（网关 ↔ `agent.ps1`，设备 WS `/agent` `req`/`res`）**：
  - 网关 → 客户端：`req` 帧 `method: "webrtc_offer"`, `params: {"sdp": string}`（超时 15s）。
  - 客户端 → 网关：`res` 帧 `result: {"ok": true, "sdp": string}` 或 `{"ok": false, "error": string}`（客户端等待 streamer 应答超时 9s）。
- **第 3 跳（`agent.ps1` ↔ `streamer.exe`，stdin/stdout JSON 行）**：
  - stdin：`{"cmd": "webrtc_offer", "sdp": string}`。
  - stdout 成功：`{"event": "webrtc_answer", "sdp": string}`（`p2p.rs` 内部超时 8s）。
  - stdout 失败：`{"event": "webrtc_error", "error": string}`。
  - stdout 状态日志事件：`{"event": "p2p", "state": "answering"|"new"|"checking"|"connected"|"completed"|"disconnected"}`。
- **失败回退**：信令或连接任意环节失败均为非致命；浏览器保持/回退到 MediaMTX WHEP 播放与 `POST /admin/api/remote/input`，streamer 在 P2P 断开后自动恢复 RTSP 推流。

### 4.4 可选三通道（split v1）

- 首先建立旧版有序可靠 `input`。Streamer 发送 `{"type":"dc_caps","version":1}`；仅新浏览器收到后才发起无序、零重传的 `motion-v1` 及有序可靠的 `bulk-v1`。两者打开后，浏览器在 `input` 发 `{"type":"dc_ready","version":1}`，streamer 核对两条通道后原样回复。浏览器获确认后才发送新格式。
- 未完成握手、对端旧版或附加通道关闭时，新操作使用旧版单通道；中断的二进制传输不跨通道续传。网关及 WHEP/HTTP 回退不变。
- 键盘、文本、鼠标按下与抬起均留在可靠 `input`。`motion-v1` 只接受 `{"type":"motion","seq":u32,"event":InputEvent}`，且事件只能为 `move` 或 `wheel`。按 u32 半区间规则去重、丢旧包，包括回绕。可靠鼠标按下/抬起仍携带坐标，所在的 `input` 批可带 `motion_seq`，淘汰比本批最后一个按下/抬起更旧的后到移动包；可靠事件本身不丢。丢包时可跳过移动或滚轮增量。
- `bulk-v1` 上头、尾、请求和回执仍为 §4.2 的 JSON；`clip_img_start.total` 改计原始字节（上限 9 MiB），剪贴板格式仍为 DIB/BMP。中间块为「1 字节类型 + 4 字节大端 u32 ID + 1 至 (16 KiB − 5 字节) 原始数据」：1=上传、2=下载、3=剪贴板图片。头、块、尾每次同通道；没有 base64 外壳。
- 两端均限制文件发送缓冲（高水位 128 KiB）；streamer 逐块读取，限制每轮写入量。各通道共享 SCTP 和网络链路，不承诺固定延迟。文件权限、落盘目录及中断后半成品清理不在此改动内。

## 5. 静态文件（第 1 步拆分后生效）

`GET /static/remote.js`、`GET /static/remote.css`：网关白名单伺服仓库根目录同名文件，
`Cache-Control: no-store`；`admin.html` 以 `?v=<gateway_version>` 引用防旧缓存。

## 6. 在线终端（浏览器 ↔ 网关 ↔ 客户端 PTY）— Muse 维护

参考形态：界面/会话管理参考 Termix，PTY 通道参考 ttyd，权限审计参考
JumpServer 思路；前端 xterm.js 本地打包（`vendor/xterm.js`，不走 CDN）。

- 浏览器 → 网关：`GET /admin/api/terminal/ws?device=<设备名>&csrf=<CSRF>`
  WebSocket，需管理员 Cookie + CSRF（WS 无法设请求头，故 CSRF 走查询串）。
  首帧 `{"type":"term_open","cols":n,"rows":n}`；之后
  `term_input`（`data` 为 base64 字节）、`term_resize`（`cols`/`rows`）、
  `term_close`。网关回 `term_ready`/`term_data`（base64）/`term_notice`/
  `term_exit`/`term_error`。
- 网关 → 客户端（设备 WS `/agent`）：`req` 方法 `term_open`
  （`session_id`/`cols`/`rows`，以 `res` 确认）；之后单向帧
  `term_input`/`term_resize`/`term_close`（带 `session_id`，无响应）。
- 客户端 → 网关：`term_data`（`session_id` + base64 输出分片，单片
  ≤32KiB）、`term_exit`（`session_id`/`code`）。
- 延迟与防堵：全链路 TCP_NODELAY（小帧回显不攒批）；网关向浏览器
  发送走每会话有界异步队列，慢浏览器不堵设备消息循环/心跳/RPC；
  `agent.py` 的 RPC 在串行工作线程执行，终端输入不排队等长命令。
- PTY 实现：Linux/macOS `agent.py` 用 `pty` 开登录 shell；
  Windows `agent.ps1` 用 ConPTY 开 PowerShell。输出走独立线程/泵，
  不阻塞 RPC 主循环与心跳；所有 WS 发送串行化防帧交错。
- 限流与上限：每设备最多 4 个终端、全网关 16 个；单会话输出
  8MiB/s 持续 + 8MiB 突发，超限丢弃并提示浏览器；输入单帧 ≤64KiB；
  浏览器半小时无输入自动关闭；设备断开即结束其全部终端。
- 权限与审计：终端仅管理员登录可用；token 工具组新增 `terminal`
  （伪工具名 `terminal`，预留给将来 MCP 终端工具，默认全开的旧 token
  不受影响，勾选了工具组的 token 需含 `terminal`）。审计只记
  `terminal_open`/`terminal_close`（设备/IP），不记终端内容。
- 静态文件：`GET /static/terminal.js`、`/static/xterm.js`、
  `/static/xterm.css`、`/static/xterm-addon-fit.js` 白名单伺服，
  `admin.html` 以 `?v=<gateway_version>` 引用。

### 6.1 终端 P2P 直连（浏览器 ↔ 客户端 DataChannel，网关只信令）

回显延迟优化：终端字节流可绕过网关中转，浏览器与设备 agent 建
WebRTC DataChannel 直连（同远控 P2P 的 Vanilla ICE：浏览器 STUN
收集后一次性 Offer，设备侧 host + STUN srflx 候选内嵌 Answer，
无 Trickle）。打洞失败/断开自动回退 6 节中转，界面标明直连/中转。

- 信令：`term_ready` 带 `session_id`；浏览器
  `POST /admin/api/terminal/webrtc_offer`（管理员 Cookie +
  `X-Admin-CSRF`，体 `{"session_id","sdp"}`，sdp ≤65536）→ 网关校验
  会话存活后以设备 WS `req` 方法 `term_webrtc_offer`
  （`session_id`/`sdp`，超时 20s）转发 → 客户端 `res`
  `{"ok":true,"sdp":answer}` 或 `{"ok":false,"error":...}`。
  审计记 `terminal_p2p`（设备/IP/通道结果），`terminal_close`
  带最终通道，不记内容。终端权限位不变。
- DataChannel：名称固定 `"terminal"`，有序可靠，**二进制帧即终端
  原始字节**（浏览器→设备为输入，设备→浏览器为 PTY 输出，单帧
  ≤16KiB 分片）。resize/关闭仍走中转 WS。切换规则：DC 打开后
  输入输出切直连，DC 关闭后切回中转；同一时刻输出只走一条路
  （agent 侧原子切换），不重复不丢序（切换瞬间在途帧除外）。
- 设备侧实现：`termrtc` 小型 Rust 组件（`termrtc/`，str0m 0.26
  与 streamer P2P 同栈同版本，ICE 收集逻辑同源），一进程一会话，
  agent 以 stdin/stdout JSON 行驱动（`offer`/`data`/`close` →
  `answer`/`open`/`data`/`state`/`closed`/`error`，data 为 base64）。
  agent 仍独占 PTY，helper 只搬字节。组件像 streamer 一样经
  manifest 预下载+sha256 校验（`termrtc_version`、
  `termrtc_<os>_<arch>`/`_sha256` 字段，只增不改名）；无对应平台
  组件时信令直接失败、保持中转。
- 平台进度：一期 Linux amd64（agents 容器）+ agent.py 通用接线
  （macOS 组件待构建发布后自动生效）；Windows agent.ps1 接线与
  组件为二期。
