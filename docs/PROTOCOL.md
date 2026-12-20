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
    `stream_feedback`/`remote_input`/`webrtc_offer`、`ping`；客户端以 `res` 回结果。
  - `error`：协议错误（如期望 hello/enroll 却收到其它首帧）。
- 443 中继隧道：`wss://<网关域名>/remote-tunnel`，首帧 `tunnel_hello`
  （`session_id` + 发布密钥），网关回 `tunnel_ok` 后转发 RTSP 字节流。
  仅 443 出站的电脑靠它推流，零配置自动回退。

## 2. manifest.json（GET /downloads/manifest.json）— Muse 维护

客户端自更新与 streamer 热更新的唯一事实源。字段只增不改名：
`gateway_version`、`client_version`/`client_sha256`（agent.ps1）、
`mac_client_version`/`mac_client_sha256`（agent.py）、
`streamer_version`/`streamer_sha256`/`streamer_exe`、
`ffmpeg_version`/`ffmpeg_sha256`/`ffmpeg_exe`、
`windows_mcp_version`/`wheel`/`wheel_sha256`、
`windows_mcp_exe`/`windows_mcp_exe_version`/`windows_mcp_exe_sha256`、
`macos_mcp_version`/`macos_mcp_binary`/`macos_mcp_arm64_sha256`/`macos_mcp_x86_64_sha256`。
sha256 按生产文件字节计算（CRLF），改行尾等于改版本，禁止无谓转换。

## 3. MCP 工具清单 — Muse 维护

统一入口 `POST /mcp`（Bearer token），每工具带可选 `device_id`，
路由优先级：token 绑定 > `device_id` > 后台默认设备。
- 网关本地工具：`list_devices`、`gateway_status`、`ssh_exec`、`Drag`、
  `upload_file`、`download_file`、`dsh`、`list_dir`、`read_file`、`write_file`、
  `search_files`、`system_info`、`list_processes`、`list_windows`、
  `focus_window`、`open_url`、`http_get`。
- 桌面工具（转发 Windows-MCP / macOS-MCP）：`Snapshot`、`Screenshot`、`Scrape`、
  `Click`、`Move`、`Type`、`Shortcut`、`Scroll`、`App`、`PowerShell` 等上游工具名原样透传。
- 工具分组（token 权限）：`desktop` / `command` / `files` / `dsh` / `system`；
  只读 token 仅限 `READONLY_TOOLS` 集合。Linux 设备只放行 `ssh_exec` 与文件/系统工具，
  桌面工具在网关拦截。新增工具必须同时登记分组与只读集合。

## 4. DataChannel DcEnvelope（浏览器 ↔ streamer）— Antigravity 维护

> 待 Antigravity 起草：`config` / `monitor` / `action` / `stats` / `clip` /
> `clip_img` / `file_list` / `file_up` / `file_down` / `audio` 各类型的字段与方向，
> 以及 P2P 信令（offer/answer/ICE）经网关转发的消息格式。

## 5. 静态文件（第 1 步拆分后生效）

`GET /static/remote.js`、`GET /static/remote.css`：网关白名单伺服仓库根目录同名文件，
`Cache-Control: no-store`；`admin.html` 以 `?v=<gateway_version>` 引用防旧缓存。
