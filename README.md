<div align="center">

<img src="docs/logo.png" width="140" alt="Omni Agent Remote logo">

# Omni Agent Remote

**面向 AI Agent 的跨平台设备操控中心（Windows / Linux / macOS）· MCP 网关 / P2P 远控 / SSH 终端**

给 Agent 一个 URL + token，它就能看屏幕、点鼠标、打字、执行命令、传文件——
哪怕它是没有持久工作区的沙盒 Agent。

[![License](https://img.shields.io/badge/License-AGPL--3.0--or--later-blue)](LICENSE)
[![Python](https://img.shields.io/badge/Python-stdlib%20only-brightgreen)](gateway.py)
[![Docker](https://img.shields.io/badge/Docker-零配置启动-blue)](#部署零配置)
[![GHCR](https://img.shields.io/badge/GHCR-ghcr.io%2Fahyi8%2Fomni--agent--remote-blue)](https://github.com/AhYi8/omni-agent-remote/pkgs/container/omni-agent-remote)

[界面](#界面) · [架构](#架构) · [核心特性](#核心特性) · [快速开始](#部署零配置) · [安全说明](#安全说明) · [License](#许可)

</div>

让任何支持远程 MCP（Streamable HTTP + Bearer token）的 Agent——包括没有持久
工作区的沙盒 Agent——用一个 URL + token 控制你的 Windows 电脑：桌面工具
（截屏、点击、输入、剪贴板等，来自
[Windows-MCP](https://pypi.org/project/windows-mcp/)）+ 命令执行。

每台电脑的注册凭证只保存在
网关服务器上，Agent 永远拿不到。

## 界面

![远程桌面（P2P 直连）](docs/screenshots/remote-p2p.jpg)

| 概览 | 电脑管理 |
| --- | --- |
| ![概览](docs/screenshots/overview.jpg) | ![电脑管理](docs/screenshots/devices.jpg) |

| Token 管理 | 审计日志 |
| --- | --- |
| ![Token 管理](docs/screenshots/tokens.jpg) | ![审计日志](docs/screenshots/audit.jpg) |

| 工具测试 | 接入说明 |
| --- | --- |
| ![工具测试](docs/screenshots/tools.jpg) | ![接入说明](docs/screenshots/access.jpg) |

![设置](docs/screenshots/settings.jpg)

## 核心特性

- **在线终端（v0.8.0 新增，v0.8.7 完善）**：后台选一台设备就能打开真终端敲命令，像坐在它跟前一样——多标签、复制粘贴、窗口大小自动跟随，vim/top 这类全屏程序也能用。能直连时浏览器和设备点对点直达，打字几乎没延迟；直连不上自动走服务器中转，界面会标明走的哪条路；断线保留输出一键新开，常用命令片段只填入不自动执行
- **手机也能远控**：手机浏览器打开后台就能触屏操控电脑——点按、拖动、长按右键、双指滚动缩放，全屏自动横屏，还有键盘按钮和悬浮鼠标
- **黑屏/睡眠自动唤醒**：电脑显示器睡了、黑屏了，连远控会自动唤醒，不用先跑去动一下鼠标（Windows / macOS）
- **画面状态看实测**：远控顶部的帧率、码率、延迟显示的是当前线路的真实测量值，不是预设数字
- **统一入口**：一个 MCP 地址控制多台电脑，`device_id` 指定目标，`list_devices` 列出全部设备
- **新电脑一键接入**：后台生成安装命令，管理员运行即自动装好客户端 + Windows-MCP，后台隐藏、登录自启
- **细粒度权限**：token 可绑设备、设过期、IP 白名单、工具组开关（桌面/命令/文件/DSH/系统）+ 逐工具勾选
- **OAuth 2.1 接入**：Gemini 自定义连接器、ChatGPT 这类只认 OAuth 登录、没地方填 token 的平台也能连——在平台里填 MCP 地址，跳转到网关授权页输管理员密码同意即可，会自动生成一把专用 token（权限/绑设备可选，后台可撤销）
- **DSH 桥接**：电脑上装了 dsh-webapi 时自动探测，Agent 多一个 `dsh` 工具指挥本机 DSH Agent（status/workspaces/sessions/read/prompt），API Key 只存本机；派活是异步的，任务发出去立刻返回，电脑不会因为等 DSH 干活而掉线
- **文件传输与截屏直链**：upload/download 文件，截屏自动压缩并附直链
- **自动更新**：客户端与 Windows-MCP 连入时自动检查更新
- **管理后台**：设备状态、截屏、审计日志、Webhook 通知、一键总开关
- **远程桌面（网页版）**：后台选电脑就能看实时画面并直接操控——鼠标移动/点击/拖拽/滚轮、键盘和组合键都行，60 帧推流，像用向日葵一样（支持 Windows / macOS 电脑）；新增「远程观看」模式：只看画面和声音，键鼠、触摸、文字输入、上传下载等操控全部拦住；顶部「连接并操控 / 远程观看」和控制中心都能在已连接时直接切换，不重连、不断画面；原画档码率翻倍、按屏幕物理分辨率采集，文字边缘更清楚，画面静止时还会自动精修；状态小胶囊和控制中心可拖动吸边、记住位置，不挡画面，打开控制面板时设置按钮也不会被盖住；全屏锁键后 Win 等系统组合键也能发到被控电脑（Win+L、Ctrl+Alt+Del 系统保留除外）；在 Mac 上点「桌面文件」弹权限框时画面不会再冻住，允许后文件列表正常打开
- **多屏操控**：1 / 2 / 4 / 9 / 16 分屏，每一格都是独立的完整远程会话，多台电脑一个画面同时看、同时控；键盘和声音只给当前聚焦的那一格，点未聚焦的格子第一下只切焦点、不会误点到远程电脑；同一台设备不会被两格同时打开。后台「多屏中控」支持整容器全屏，鼠标停在顶部边缘约 1.5 秒唤出工具栏

## 架构

```
Agent ──HTTPS /mcp + Bearer token──▶ 网关（Docker，127.0.0.1:8766）
                                        └─ WebSocket 客户端（新电脑，wss 443 出站）
```

- **统一入口**：每个工具都带可选 `device_id` 参数指定控制哪台电脑；
  `list_devices` 列出全部设备；不传走管理后台设置的默认设备。
- **新电脑一键接入（Windows + macOS）**：后台「电脑管理」生成一次性安装命令，
  同时给出 Windows / macOS 两条。Windows 管理员运行，自动装客户端 +
  Windows-MCP 单文件 exe；macOS 终端运行（无需 sudo），自动装客户端 +
  macOS-MCP 单文件二进制（arm64/x86_64），launchd 登录自启，装完需在
  系统设置里给 macos-mcp 授予「辅助功能 + 屏幕录制」权限。桌面 MCP 本体
  都由网关 `/downloads/` 提供，不经 PyPI/GitHub 下载。只需能出站访问
  网关 443，不用开端口、不用 sshd。
- **一键卸载**：Windows `irm https://<你的域名>/uninstall.ps1 | iex`（管理员）；
  macOS `curl -fsSL https://<你的域名>/uninstall.sh | bash`。注销主机并清掉本地部署。
- **管理后台**：`/admin`，含设备状态、截屏、默认设备、电脑停用/吊销、
  Token 管理（full/readonly、可绑定单台设备、可设过期与 IP 白名单）、审计日志、工具测试、接入说明。
- **文件传输**：`upload_file` / `download_file`（base64，单文件上限 10MB，
  下载附 1 小时有效的直链）；截屏默认压缩到 1600 宽 JPEG 并附直链，
  可用 `max_width`/`quality` 调整。
- **Webhook 通知**：设置页填地址，电脑上下线时 POST JSON 通知。
- 网关本体零依赖（Python 标准库）；Windows 客户端单文件 PowerShell、macOS 客户端单文件 Python，均零依赖。

## 部署

整体流程：服务器上跑一个 Docker Compose（网关 + 媒体转发两个容器），
配好域名反代，然后在后台生成安装命令、到每台电脑上运行一次，设备就
注册上线了，之后远程桌面和 MCP 工具都能用，加设备不用再改任何配置。

部署者需要自己准备三件事（只用 MCP 工具、不开远程桌面时，后两件不用）：

1. **域名 + HTTPS 反代**：域名反代到 `http://127.0.0.1:8766`，反代必须
   支持 WebSocket 升级（`proxy_http_version 1.1`、
   `Upgrade`/`Connection: upgrade` 头、长超时）；要用远程桌面，再多加
   一条 `/remote/` 转发到 `http://127.0.0.1:8889/`。
2. **放行端口**（远程桌面用）：服务器防火墙放行 `8554/tcp`、
   `8000/udp`、`8001/udp`（电脑推流）和 `8189/udp`、`8189/tcp`
   （画面传输）。被控电脑所在网络只放行 443 时不用配置，会自动经
   443 中继；但观看的浏览器仍需能连 8189。
3. **填公网地址**（远程桌面用）：`docker-compose.yml` 里取消注释
   `MTX_WEBRTCADDITIONALHOSTS` 并填你的公网域名或 IP，不填画面连不上。

### 零配置启动（只用 MCP 工具时一个容器就够）

```bash
docker run -d --name omni-agent-remote -p 127.0.0.1:8766:8766 \
  -v ./state:/state ghcr.io/ahyi8/omni-agent-remote:latest
docker logs omni-agent-remote   # 首次启动会打印管理员密码和初始 token
```

- 零配置启动：不用写任何配置文件。首次启动自动生成管理员密码和
  一个 full token 并打印到日志；也可用环境变量 `ADMIN_PASSWORD` /
  `INITIAL_TOKEN` 指定。
- `-v ./state:/state` 可选但推荐：挂载后 token、已注册电脑等状态
  持久保存；不挂载也能跑，只是重启后状态清空。
- 反代配好后打开 `https://<你的域名>/admin` 登录，在「电脑管理」
  生成安装命令，到目标电脑上运行即可（Windows 需管理员权限，
  macOS / Linux 一条命令）。
- 也可以用仓库里的 `docker-compose.yml`，或 `docker build` 自行构建。
  镜像由 GitHub Actions 在 push main / 打 tag 时自动构建推送到 GHCR
  （amd64 + arm64）。

## 远程桌面（网页版）

后台登录后进「远程桌面」页，选一台在线的 Windows 电脑点「连接并操控」，
就能在浏览器里看它的实时画面并直接操作：鼠标移动、点击、拖拽、右键、
滚轮、打字、Ctrl+C 这类组合键都可以。点「断开」就停推流。

- 画面最高 60 帧推流，办公操作流畅；看视频也能看，但延迟和专业
  远控软件还有差距。连接时先以低帧率快速出画面，再自动往上调；
  推不动时自动降帧率/码率保流畅。分辨率全程固定不变（老 Intel
  核显 1280 宽、其他 1600 宽），调档时画面不断、不黑屏，后台会
  显示当前档位，不用手动设置。
- 已登录用户的 Windows 锁屏界面：同一个 `streamer.exe` 另有一份受保护的 SYSTEM 模式副本，由 SYSTEM 任务以 `--broker` 启动并接管锁屏画面和键鼠，可在被控端输入密码解锁。普通权限安装不会获得该能力，后台会显示“锁屏控制未启用”并提供管理员确认入口。UAC 授权弹窗仍不在支持范围。
- 只有登录后台的人能连；每次连接都是随机密钥、2 小时自动过期，
  谁连了哪台电脑都记在审计日志里。
- 部署前提（compose、反代、放行端口、填公网地址）见上文「部署」一节。
  推流 UDP 不通会自动改 TCP。被控电脑所在网络只放行 443
  （如公司网络）时不用做任何配置：
  客户端会自动探测推流端口，不通就把画面经 443 通道中继（从较低
  画质档位起步保流畅，后台会显示当前通道和档位）。注意观看的浏览器所在网络仍需
  能连 UDP 或 TCP 8189 接收画面，严格只放 443 的网络里看不了。
  浏览器连不上画面时，多半是 8189 没放行，或 `docker-compose.yml` 里
  `MTX_WEBRTCADDITIONALHOSTS` 没填你的公网域名/IP（取消注释填上即可）。
- 电脑端推流优先用原生推流组件（复用 RustDesk 的桌面捕获与显卡硬编，
  约 2MB，随客户端更新自动预下载并校验）：调档时只热调码率/帧率、
  不断流，换挡无感。原生组件不可用时自动回退 ffmpeg 推流兜底
  （网关镜像构建时可带上，见 Dockerfile 里 `FFMPEG_ZIP_URL` 说明）。

### macOS 被控端说明与权限排查（大白话版）

Mac 电脑装好客户端后，画面采集用系统自带的 ScreenCaptureKit
（macOS 12.3 及以上都支持，Intel / Apple 芯片都行，客户端会自动
下载对应架构的推流组件），不出画面、点不动多半就是下面两个权限：

- **Q：连上了但一直黑屏 / 没画面？**
  多半是「屏幕录制」权限没给。打开 系统设置 → 隐私与安全性 →
  屏幕录制，把 streamer-mac 打上勾，然后断开远控重新连一次
  （这个权限勾完必须重启应用才生效，重连就相当于重启了）。
- **Q：能看到画面，但鼠标键盘点不动？**
  「辅助功能」权限没给。系统设置 → 隐私与安全性 → 辅助功能，
  勾上 streamer-mac 就行，这个不用重连，远控页顶部的徽标几秒内
  会自动变绿。也可以直接点远控页里的「打开系统设置」按钮跳过去。
- **Q：不知道缺哪个权限？**
  看远控页顶部的状态徽标，缺什么它会用大白话提示，点按钮直达
  对应的系统设置页面。
- **Q：升级客户端后要重新授权吗？**
  正常升级不用——签名身份不变，系统会保留授权。万一 macOS 偶尔
  要求重新勾选，按徽标提示再勾一次即可，勾完断开重连。
- **Q：画面为什么有时会自动降帧？**
  智能节能：画面静止 1.5 秒且没人操作时自动降到 2 帧/秒省电，
  一动鼠标键盘或画面有变化瞬间恢复满帧，无感知。
- **Q：插拔显示器、改分辨率、合盖再开盖后画面不动了？**
  推流端会自动检测并重建画面（几秒内恢复，远控页会提示「显示器
  配置变化，画面已自动恢复推流」），不用重连。多显示器可在远控页
  直接切换。若长时间黑屏，断开重连一次。

## 安全说明

- full token 等于电脑遥控器，只给可信 Agent；readonly 只能看屏幕和状态。
- token 明文保存在网关服务器的 `state/tokens.json`（权限 600），登录管理
  后台即可查看、复制接入配置；这是为了方便分发做的取舍，服务器被攻破时
  token 会一并泄露，请务必守好服务器与后台密码，怀疑泄露立即撤销重建。
- token 可绑定单台设备；电脑可随时停用/吊销；网关有一键总开关。
- 全部调用写审计日志；鉴权失败有限速。
- OAuth 接入（Gemini/ChatGPT 等）：网关自带 OAuth 2.1 授权服务（动态注册 +
  授权码 + PKCE），授权页必须输管理员密码或已有 token 才会放行，任何人
  登记客户端都拿不到权限；发出的令牌绑定一把专用 token，后台撤销它
  即可断开对应平台。

## 致谢

感谢 [linux.do](https://linux.do) 社区各位佬的公益站！

我的开源项目已链接认可 [LINUX DO](https://linux.do) 社区。

## 许可

AGPL-3.0-or-later（二次开发必须开源，包括网络服务形式）。`vendor/` 内含未修改的 Windows-MCP 0.9.1 wheel（MIT，
Copyright (c) 2025 JEOMON GEORGE），见 `vendor/README.md`。
