<div align="center">

<img src="docs/logo.png" width="140" alt="Win Agent Remote logo">

# Win Agent Remote

**让任何 AI Agent 远程控制你的 Windows 电脑 · MCP 版**

给 Agent 一个 URL + token，它就能看屏幕、点鼠标、打字、执行命令、传文件——
哪怕它是没有持久工作区的沙盒 Agent。

[![License](https://img.shields.io/badge/License-AGPL--3.0--or--later-blue)](LICENSE)
[![Python](https://img.shields.io/badge/Python-stdlib%20only-brightgreen)](gateway.py)
[![Docker](https://img.shields.io/badge/Docker-零配置启动-blue)](#部署零配置)
[![GHCR](https://img.shields.io/badge/GHCR-ghcr.io%2Fahyi8%2Fwin--agent--remote-blue)](https://github.com/AhYi8/win-agent-remote/pkgs/container/win-agent-remote)

[界面](#界面) · [架构](#架构) · [核心特性](#核心特性) · [快速开始](#部署零配置) · [安全说明](#安全说明) · [License](#许可)

</div>

让任何支持远程 MCP（Streamable HTTP + Bearer token）的 Agent——包括没有持久
工作区的沙盒 Agent——用一个 URL + token 控制你的 Windows 电脑：桌面工具
（截屏、点击、输入、剪贴板等，来自
[Windows-MCP](https://pypi.org/project/windows-mcp/)）+ 命令执行。

每台电脑的注册凭证只保存在
网关服务器上，Agent 永远拿不到。

## 界面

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

- **统一入口**：一个 MCP 地址控制多台电脑，`device_id` 指定目标，`list_devices` 列出全部设备
- **新电脑一键接入**：后台生成安装命令，管理员运行即自动装好客户端 + Windows-MCP，后台隐藏、登录自启
- **细粒度权限**：token 可绑设备、设过期、IP 白名单、工具组开关（桌面/命令/文件/DSH/系统）+ 逐工具勾选
- **DSH 桥接**：电脑上装了 dsh-webapi 时自动探测，Agent 多一个 `dsh` 工具指挥本机 DSH Agent（status/workspaces/sessions/read/prompt），API Key 只存本机
- **文件传输与截屏直链**：upload/download 文件，截屏自动压缩并附直链
- **自动更新**：客户端与 Windows-MCP 连入时自动检查更新
- **管理后台**：设备状态、截屏、审计日志、Webhook 通知、一键总开关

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

## 部署（零配置）

```bash
docker run -d --name win-agent-remote -p 127.0.0.1:8766:8766 \
  -v ./state:/state ghcr.io/ahyi8/win-agent-remote:latest
docker logs win-agent-remote   # 首次启动会打印管理员密码和初始 token
```

- 零配置启动：不用写任何配置文件。首次启动自动生成管理员密码和
  一个 full token 并打印到日志；也可用环境变量 `ADMIN_PASSWORD` /
  `INITIAL_TOKEN` 指定。
- `-v ./state:/state` 可选但推荐：挂载后 token、已注册电脑等状态
  持久保存；不挂载也能跑，只是重启后状态清空。
- 准备一个域名，HTTPS 反代到 `http://127.0.0.1:8766`，反代需支持
  WebSocket 升级（`proxy_http_version 1.1`、
  `Upgrade`/`Connection: upgrade` 头、长超时），然后打开
  `https://<你的域名>/admin` 登录，在「电脑管理」生成安装命令，
  到 Windows 电脑上以管理员运行即可。
- 也可以用仓库里的 `docker-compose.yml`，或 `docker build` 自行构建。
  镜像由 GitHub Actions 在 push main / 打 tag 时自动构建推送到 GHCR
  （amd64 + arm64）。

## 安全说明

- full token 等于电脑遥控器，只给可信 Agent；readonly 只能看屏幕和状态。
- token 明文保存在网关服务器的 `state/tokens.json`（权限 600），登录管理
  后台即可查看、复制接入配置；这是为了方便分发做的取舍，服务器被攻破时
  token 会一并泄露，请务必守好服务器与后台密码，怀疑泄露立即撤销重建。
- token 可绑定单台设备；电脑可随时停用/吊销；网关有一键总开关。
- 全部调用写审计日志；鉴权失败有限速。
- OAuth-only 的 MCP 平台暂不支持（只支持 Bearer token）。

## 致谢

感谢 [linux.do](https://linux.do) 社区各位佬的公益站！

我的开源项目已链接认可 [LINUX DO](https://linux.do) 社区。

## 许可

AGPL-3.0-or-later（二次开发必须开源，包括网络服务形式）。`vendor/` 内含未修改的 Windows-MCP 0.9.1 wheel（MIT，
Copyright (c) 2025 JEOMON GEORGE），见 `vendor/README.md`。
