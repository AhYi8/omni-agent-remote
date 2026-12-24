# omni-agent-remote — Agent 开发与发布规范

## 团队分工（2026-12-23 煤老板定：阿一任总工程师）

团队共 7 人：阿一（Muse）、阿二（muse-ayi2）、阿三（muse-ayi3）、DSH、
Antigravity、Gemini、Dot。煤老板是老板兼产品：定方向、定优先级、真机验收、
决定正式发布。项目语境里「阿一」指 Muse 总工程师，「煤老板」指用户本人，
不要混淆（用户网名也叫阿一）。

| 成员 | 角色 | 负责区域 | 分支前缀 | 工作目录 |
|---|---|---|---|---|
| **阿一**（Muse，设备 muse-mine） | **总工程师**：定架构、拆任务划边界、审查所有交付、合入 `main`、部署与正式发版（唯一发版经理）、生产核验、向煤老板汇报 | `gateway.py`+`gateway_*.py`、`agent-src/`+`agent.py` 客户端、安装/卸载脚本、`admin.html` 非远控部分、Docker/部署/发版、契约与文档定稿 | `claude/*` | 自己的 VM `~/workspace/omni-repo` |
| **阿二**（muse-ayi2，同事的 Muse） | 网关与客户端功能开发：接阿一派的 gateway/客户端/后台功能与修复，自己写测试 | `gateway_*.py`、`agent.py`/`agent-src/`、`admin.html` 非远控部分（按任务单划界，与阿一同文件不并行改） | `ayi2/*` | agents 容器 `/workspace-muse-ayi2` |
| **阿三**（muse-ayi3，同事的 Muse） | 测试核验与文档运营：独立审查他人交付、跑全套测试、查实机/生产日志核验、发布说明与 README/发帖稿起草、issue 整理；也可接小修复 | `tests/`、文档与发布说明草案；小修复按任务单划界 | `ayi3/*` | agents 容器 `/workspace-muse-ayi3` |
| **DSH**（lenovo 本地） | 明确问题的快速修复、Windows 本地构建与实机验证 | `streamer/`、远控前端（与 Antigravity 同区，同一时间只派一家）；本地构建验证 | `dsh/*` | lenovo 独立 worktree |
| **Antigravity** | 攻坚专用（额度少）：远控画质/帧率/延迟等硬骨头 | `streamer/`（Rust 原生推流）、远控前端核心（`remote.js`/`remote.css` 的传输与输入部分） | `antigravity/*` | lenovo 独立 worktree |
| **Gemini** | 前端 UI 快活：界面、HUD/悬浮组件、后台页面美化与小交互修复 | `remote.js`/`remote.css` 的 UI 部分、`admin.html` 界面部分（按任务单划界） | `gemini/*` | agents 容器 `/workspace-gemini` |
| **Dot** | 性能测量与体验优化：先测量评估、再按任务单实施；网页终端体验 | 性能评估报告、终端前端与视频反馈相关（按任务单划界） | `dot/*` | agents 容器 `/workspace-dot` |

### 协作规矩

- **总工程师派活**：阿一拆任务、写任务单（目标、边界、不能碰的文件、验收标准）。
  **阿一、阿二、阿三商量做事不用考虑分工**（煤老板 2026-12-23 定）：上表只是
  默认归属，三人谁能做谁做、可以跨区，能做的先自己做，不叫 Gemini/Dot/DSH/
  Antigravity，除非三人完不成。阿一不包办所有开发，但对合入与上线质量负总责。
- **同文件同一时间只有一个负责人**：远控前端尤其注意——Antigravity 管传输/输入
  核心、Gemini 管 UI 表面、Dot 管测量/终端、DSH 管明确修复，四家不并行改
  同一文件；并行任务阿一先在任务单里划清边界，逐个审查合入。
- **只推分支，不合 main、不部署**（阿一除外）：阿二/阿三/Gemini/Dot 在各自
  工作目录克隆仓库、开自己的分支，交付只推分支 + 写交付报告；DSH/Antigravity
  同理。`main` 只进阿一审查验证过的提交，合并前 rebase 到最新 `main`。
- **互审**：每个提交至少被一个非作者审查后才能合入。阿三是默认审查/核验搭档；
  阿一的提交派阿三或 Antigravity 只读审查，阿二/DSH/Gemini/Dot 的提交由阿一
  审查（阿三可先过一遍测试与日志）。审查只读报告问题、作者自己修，不直接改
  对方代码；不轻信报告，看 diff、重跑测试、查实机/生产状态再下结论。
- **共同契约**：WS 协议、DataChannel 消息、manifest 字段、MCP 工具清单
  （见 `docs/PROTOCOL.md`）与 agent-src 分片顺序（见 `agent-src/README.md`）
  是契约，改动须阿一确认并在同一提交里更新文档。
- **发版经理只有阿一**（临时接替时见下节）：`Dockerfile` 的版本 pin、网关
  版本号、生产部署只由阿一改。做 streamer 的人（Antigravity/DSH）发版时：
  改 `streamer/Cargo.toml` 版本 → 本地 `cargo test` + `--release` +
  `--version` 冒烟 → 算 sha256 → 建 `streamer-vX.Y.Z` GitHub Release →
  把 `(tag, url, sha256, 改动摘要)` 交阿一更新 pin、部署野草云、核验
  `manifest.json` 后再通知煤老板测试。不碰 `Dockerfile`。
- **并行隔离**：同一台机器上并行开发各用独立 `git worktree` + 各自任务目录，
  不共享工作目录、不共用未提交改动；阿二/阿三/Gemini/Dot 的文件不混放、不代删。
- **构建产物不手改**：`agent.ps1` 由 `agent-src/` 分片经 `build_agent.py`
  生成；谁改分片谁重跑构建并一起提交，`tests/test_agent_build.py` 拦漂移。
- **静态文件约定**：远控前端为仓库根目录 `remote.js`/`remote.css`，网关以
  `GET /static/remote.js`、`GET /static/remote.css` 伺服（白名单两文件，
  `Cache-Control: no-store`）；`admin.html` 引用时带 `?v=<gateway_version>`
  防旧缓存连新 streamer。
- **生产目录与仓库的差异（勿覆盖）**：野草云 `/opt/mcp-gateway-docker/` 的
  `docker-compose.yml`（host 网络、容器名 `mcp-gateway`）与 `mediamtx.yml`
  （`webrtcAdditionalHosts` 公网地址）是生产专属，部署时只同步代码文件，
  不用仓库版覆盖这两个文件。生产文件为 CRLF，同步时保持 CRLF。

### 阿一不在时：临时接替（煤老板指定）

- 阿一额度耗尽/离线时，**由煤老板指定一人临时接替总工程师**（阿二、阿三或
  本地 Agent 均可），指定谁谁接；没被指定的人不自行接管。
- 临时接替者在本节与下文「交接」一节范围内，代行阿一职责：派活、审查、
  合入 `main`、部署、发版经理（Dockerfile pin/版本号/生产部署）。
- 接替者开工前必读本文件全文 + 核对生产版本与未合并分支；接替期间保持
  台账（合了什么、部署了什么、待煤老板测什么、风险是什么），写进交付报告。
- 红线不变：部署供测试 ≠ 正式发布，正式发布仍须煤老板实测通过并明确说发；
  禁区（证书/token/清理/装软件请批等）不因接替而放宽；不擅自改分工与本文件
  的团队结构（改分工须煤老板拍板）。
- 阿一回来后，接替者交还：汇报接替期间的合并/部署/发布/未决事项，阿一
  核验生产状态后恢复总工程师职责。无人被指定接替时，其他人只做自己分支的
  活，不合 `main`、不部署、不发版，等煤老板指定或阿一回来。

## 构建与发布流程（禁止自动触发 GitHub Workflow）

- GitHub Actions（`.github/workflows/build-streamer.yml`、`docker.yml`）已改为仅手动 `workflow_dispatch`，日常发版**不要依赖或触发 CI**。
- **煤老板定（2026-12-24）：Windows streamer 在 lenovo 本机编译，禁止用 GitHub Actions 编 Windows 版；macOS streamer 用 GitHub Actions（带缓存）编译。**

### 1. Rust 原生推流端（`streamer.exe`）— 本机 `lenovo` 编译
- 本地依赖位置：
  - `VCPKG_ROOT=D:\ProgramFiles\Environment\vcpkg`（已安装 15/15 依赖包）
  - `LIBCLANG_PATH=C:\Program Files\LLVM\bin`
- 编译与检查命令（在 `streamer/` 目录下）：
  ```powershell
  $env:VCPKG_ROOT = "D:\ProgramFiles\Environment\vcpkg"
  $env:LIBCLANG_PATH = "C:\Program Files\LLVM\bin"
  cargo check --target x86_64-pc-windows-msvc
  cargo test --target x86_64-pc-windows-msvc
  cargo build --release --target x86_64-pc-windows-msvc
  ```
- 发布步骤：
  1. 修改 `streamer/` 并递增 `streamer/Cargo.toml` 版本号。
  2. 本地运行 `cargo build --release --target x86_64-pc-windows-msvc` 与 `--version` 冒烟测试。
  3. 计算 `streamer.exe` 的 SHA256，生成 `streamer.exe.sha256`。
  4. `gh release create streamer-vX.Y.Z dist/streamer.exe dist/streamer.exe.sha256 ...` 上传 Release。
  5. 把 `(tag, url, sha256, 改动摘要)` 交阿一（或煤老板指定的临时接替者），由其更新 `Dockerfile` 中的
     `STREAMER_EXE_URL`、`STREAMER_EXE_SHA256`、`STREAMER_VERSION` 并部署（见上方分工）。

### 1b. macOS 推流端（`streamer-mac`）— GitHub Actions 编译（带缓存）
- 手动触发 `.github/workflows/build-streamer-mac.yml`（workflow_dispatch），双架构 arm64+x86_64，固定自签证书标识 `com.ahyi8.omni.streamer-mac`，Release `streamer-mac-vX.Y.Z`。
- 构建完把 `(tag, 双架构 url, sha256)` 交阿一更新 Dockerfile `STREAMER_MAC_*` 并部署。

### 2. Docker 镜像与生产部署 — 野草云本地构建并推 DockerHub
- 生产目录：野草云 `/opt/mcp-gateway-docker/`（非 git 仓库，使用 `scp` 同步改动文件）。
- 服务器 SSH 凭据读取环境变量 `YCY_SSH_IP`、`YCY_SSH_PWD`（**严禁打印密码**）。
- 部署步骤：
  1. `scp` 上传变动文件（`Dockerfile`、`admin.html`、`gateway.py`、`agent.ps1` 等）并确保权限 `644`。
  2. 若 `gyan.dev` 不可达，可先复用旧容器缓存：`docker cp mcp-gateway:/app/vendor/ffmpeg.exe vendor/ffmpeg.exe` 与 `ffmpeg-version.txt`，并使用 `--build-arg FFMPEG_ZIP_URL=''` 构建。
  3. 在野草云构建镜像并重启：
     ```bash
     cd /opt/mcp-gateway-docker
     docker compose build mcp-gateway
     docker compose up -d mcp-gateway
     ```
  4. 按需推送构建好的镜像至 **DockerHub**（`docker push <dockerhub-user>/mcp-gateway:<tag>`）。
  5. 验证 `https://mcp.21zys.com/downloads/manifest.json` 中的版本号与 SHA256 与本次发布一致。

## 项目硬性约束

- **`agent.ps1` 必须保持 100% 纯 ASCII**（PS5.1 无 BOM 按 GBK 解析，非 ASCII 会导致客户端启动崩溃）；它是 `agent-src/` 分片的构建产物（`python3 build_agent.py`），不要直接改。改客户端行为须递增 `agent-src/01-header.ps1` 的 `$script:ClientVersion` 并同步更新 `tests/test_remote.py` 断言；纯搬移/注释不升版本。
- `gateway.py` 本地改动后执行 `python -m py_compile gateway.py` 校验语法。
- `agent.ps1` 启动原生推流时会自动校验 `manifest.json` 的 `streamer_sha256` 并热更新 `streamer.exe`。
- 不要将密钥、密码或临时文件提交进仓库。

## 交接：现状与临时接替必读（2026-12-23，煤老板交代）

阿一（Muse，总工程师）额度可能耗尽；不在时由煤老板指定一人临时接替（见上文「临时接替」）。以下为接手必读的已核实事实；与上文冲突时以本节的现状为准，分工以「团队分工」一节为准。

### 当前状态（2026-12-23）
- 正式版 **v0.8.14** 已发布（2026-12-24，任务1/4/5/6/7/8：诊断、文件原子落盘、通道拆分、断线自恢复、观看权限服务端强制、RPC可靠性；煤老板实测通过）：GitHub Release + GHCR `ghcr.io/ahyi8/omni-agent-remote:0.8.13`/`:latest`，匿名拉取验证 200。生产即此版，无待部署改动。
- 生产组件：gateway 0.8.14、Windows 客户端 0.6.26、Mac/Linux 客户端 0.2.9、Windows streamer 0.1.43、Mac streamer 0.1.43（双架构，固定自签证书，标识 `com.ahyi8.omni.streamer-mac`）、termrtc 0.1.2（Mac 标识 `com.ahyi8.omni.termrtc-mac`）。
- 入口：https://mcp.21zys.com （后台 /admin，MCP /mcp，清单 /downloads/manifest.json）。网关在野草云 Docker（`/opt/mcp-gateway-docker/`，容器 mcp-gateway + MediaMTX）。
- 设备：lenovo（家里 Windows，默认设备）、dell（第二台 Windows，仅出站 80/443，UU远程可人工兜底）、yy（Mac）、yecaoyun + tengxunyun（Linux 服务器）、agents（lenovo Docker 容器，Gemini/Dot 与同事两个 Muse 的工作区）、muse-mine（Muse 自己的 VM）、muse-ayi2 + muse-ayi3（同事的两个 Muse，2026-12-23 当次检查 ayi3 在线、ayi2 离线，状态会变、需复查）。dot-agent/muse-yy 为离线残留记录，可在后台吊销，无害。
- 近期已完成并经煤老板实测：网页终端三端 P2P 直连、手机触屏/键盘按钮/悬浮鼠标、桌面端隐藏手机控件、站内细滚动条、HUD 小胶囊+悬浮组件可拖动吸边、全屏键盘锁（Win 组合直达被控端；Win+L、Ctrl+Alt+Del 系统保留截不到）、⚙ 按钮层级修复、Mac 点「桌面文件」权限框冻屏修复、画质攻坚（原画 12M→24M、高清 6M→10M、物理分辨率采集、静止精修、1:1 显示）、远程观看模式（顶部双入口与控制中心即时切换不重连；观看时隐藏并拦截操控模块，保留画质/音频/全屏/缩放/截图等观看能力；启动取消、HTTP 释放队列、上传收尾与全屏锁键异步竞态加固；上传中途取消的半成品文件清理待后续 streamer 协议支持）。

### 分工与派活（渠道细节，分工表见文首「团队分工」）
- 阿一总工程师派活审查合入部署发版；阿二做网关/客户端功能（`ayi2/*`，`/workspace-muse-ayi2`），阿三做测试核验与文档运营（`ayi3/*`，`/workspace-muse-ayi3`）；两人各带 `handoff/{inbox,outbox,done}` 与 README，规矩同 Gemini/Dot，只推分支不合 main 不部署（被指定临时接替时除外）。
- Antigravity 攻坚专用（额度少）：经 lenovo 上 agy CLI 无头派活（`agy -p`，单次上限 60 分钟，超时读进度续跑不从零来）；核验 agy-dart 真生效（看真实工具调用），不只看启用状态。
- DSH 做明确问题与 Windows 本地构建验证，`dsh/*` 分支，与 Antigravity 同区时同一时间只派一家。DSH 派活走网关 `dsh` 工具（prompt 已异步，勿改回同步——曾堵死客户端）。
- Gemini 做前端 UI 快活、Dot 做性能测量/终端体验：agents 容器内 `/workspace-gemini`、`/workspace-dot`，分支 `gemini/*`、`dot/*`，只推分支不合 main 不部署。任务单写各自 `handoff/inbox/`，交付报告在 `handoff/outbox/`，验收后归档 `handoff/done/`；文件名 `YYYYMMDD-HHMM-主题.md`。Dot 交付只推 `dot/*` 分支（git bundle 会触发执行风险拦截）。
- agents 容器五挂载：`/HOME`（凭据/Rust/gh，HOME=/HOME）、`/workspace-gemini`、`/workspace-dot`、`/workspace-muse-ayi2`（宿主 `D:\ProgramFiles\Docker\Data\MuseAyi2`）、`/workspace-muse-ayi3`（宿主 `D:\ProgramFiles\Docker\Data\MuseAyi3`）；均为持久挂载，容器重建不丢；无 `/workspace` 软链，不要重建。宿主机数据在 `D:\ProgramFiles\Docker\Data\<容器名>`。容器发布 40123/udp 给 termrtc，注入 lenovo 局域网候选地址——lenovo 局域网 IP 变了要同步更新。
- 派活后 **5 分钟查一次**，没进展静默，交付/失败/需用户操作立即报告。并行任务先划边界（同文件不并行改），逐个审查合入。

### 部署与发布规矩
- 部署前：核对生产版本 + 未合并分支（曾有并行部署覆盖生产事故）。只同步代码文件（保持 CRLF、644），**绝不覆盖生产 `docker-compose.yml` 与 `mediamtx.yml`**。构建复用 ffmpeg 缓存 `--build-arg FFMPEG_ZIP_URL=''`。部署后验证 manifest/healthz/设备在线。
- **部署供测试 ≠ 正式发布**：先部署、煤老板实测通过并明确说发布，才打 Release + GHCR。让他复测前先查日志确认真走新版本/新路径（曾多次静默走旧路径烧测试轮次），更新好主动通知，不要等他问。
- 不轻信任何 Agent 报告：独立看 diff、重跑测试、核对 Release 资产 sha256、查实机日志，再下结论。一次调用失败不等于设备离线，换第二条路径核实再报。
- 测试：Python 9 套 + JS 6~7 套须全绿；`?v=` 缓存版本与 gateway VERSION 自动对齐（测试已改为自动跟随，勿写死）。
- Mac 签名证书私钥在 GitHub Secrets，**不要删**（丢了要换证 + 所有 Mac 删权限重加）；到期前续期。更新 streamer-mac 保持同一标识，否则 TCC 屏幕录制/辅助功能权限失效。

### 禁区（硬边界）
- mcp.21zys.com 的证书/站点/反代煤老板自管，**勿碰**（除非他当次明确授权具体改动）。
- token 明文存储是煤老板决定（state 文件 600），不要改回哈希；token/密码值不入聊天、记忆、日志、仓库。后台管理员密码是煤老板自己的，不要索要、不要提议改。
- lenovo 旧 SSH 隧道长期保留救急，不要删。只授权 lenovo 本机，不碰家里局域网其他设备。别把云服务器和本地电脑整坏；客户端必须隐藏运行，永不弹空白控制台。
- 用户配什么快捷键就是什么：不要用替代键（如 Alt+V 代 Win+V），全屏锁键截全部 Win 组合。
- lenovo 装软件：一步一步先请批（装哪、要什么权限、加不加 PATH/环境变量），主体放 `D:\ProgramFiles`，Rust 项目放 `D:\ProgramFiles\Code\Rust`。他说「教我配置」只教方法不代配。
- 清理范围：Administrator/ayi 用户目录永不列入清理；只清 D 盘删除后的系统层失效文件；勿动 ProgramData\Lenovo、Package Cache、Winstep、系统 CLSID、Recovery/pagefile。删除逐项批准。

### 未决事项（等煤老板拍板，勿催勿擅自开工）
- 自动弹键盘（被控端焦点检测 Win UIA / Mac AX）：手动键盘已上线，自动版排队。
- Windows 睡眠唤醒真机复测：代码已上线，无可供睡眠的 Windows 设备，远程关屏测试方案已提未用。
- Linux DO 发帖稿更新到新版再发（旧稿 v0.8.7 已过时）。
- Freefall 是否集成、parallel-mcp 是否引入、dsh-im 改 Muse 专属、本地反控任务投递箱：均未选。
- dsh-webapi 绑定改回 127.0.0.1：煤老板自己改，改完帮他核验连通。
- 画质下一步：色彩格式（4:2:0）是剩余大头，攻坚前先报方案。

### 与煤老板沟通
- 中文，叫他「煤老板」，直接干活少废话；慢任务给 interim 进展，别沉默。
- 普通用户看的文字（界面/日志/更新日志/发帖）只写大白话，核心功能靠前，不堆术语。
- 推荐开源工具先实时搜索核实星数/版本，不凭记忆；万星级优先，星少别推；先找成熟参考，不重复造轮子。偏好开源免费本地自托管、少依赖、界面现代、局域网隐私。
- 方案选择是他的：先给多种可行方案让他选，选完执行不反复。来源写可点击链接、来源名作链接文字。
- 他质疑「你确定…？」时用实测回答或直说不确定，错了当场更正不辩护。路径/版本先实机确认再说，不猜。
