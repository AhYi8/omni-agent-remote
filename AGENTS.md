# omni-agent-remote — Agent 开发与发布规范

## 双人协作分工（Muse × Antigravity，2026-12-20 定）

按「层」分工，文件所有权如下；改对方文件前先打招呼，契约改动须双方确认。

| 区域 | 负责人 |
|---|---|
| `streamer/`（Rust 原生推流）、远程桌面前端（`remote.js`/`remote.css`，第 1 步拆出） | Antigravity |
| `gateway.py`（176 行入口）+ `gateway_*.py` 模块（common/tools/oauth/remote/auth/hosts/http/http_oauth/http_admin/http_mcp，第 2、5 步拆出）、`agent-src/` 分片 + `build_agent.py`（`agent.ps1` 为构建产物，第 3 步）/`agent.py` 客户端、安装/卸载脚本、后台控制台（`admin.html` 非远控部分）、Docker/部署/发版、文档 | Muse |
| 共同契约：WS 协议、DataChannel 消息、manifest 字段、MCP 工具清单（见 `docs/PROTOCOL.md`） | 双方确认后改 |

- **互审**：谁做完，另一方审查一遍再合入/上线。Antigravity 的提交由 Muse 独立核验
  （看 diff、查实机/生产状态，不轻信报告）；Muse 的提交同样派 Antigravity 审查
  （只读审查、报告问题，不直接改对方代码，问题由作者修）。审查结论记在合并提交或任务汇报里。
- **分支**：各自用 `claude/*`、`antigravity/*` 功能分支，合并前 rebase 到最新 `main`；
  `main` 只进验证过的提交。同时在 lenovo 操作时各用独立 `git worktree`，不共享工作目录。
- **发版经理只有 Muse**：`Dockerfile` 的版本 pin、网关版本号、生产部署只由 Muse 改。
  Antigravity 发 streamer 时：改 `streamer/Cargo.toml` 版本 → lenovo 本地
  `cargo test` + `--release` + `--version` 冒烟 → 算 sha256 → 建 `streamer-vX.Y.Z`
  GitHub Release → 把 `(tag, url, sha256, 改动摘要)` 交 Muse 更新 pin、部署野草云、
  核验 `manifest.json` 后再通知用户测试。Antigravity 不碰 `Dockerfile`。
- **静态文件约定（第 1 步）**：远控前端拆为仓库根目录 `remote.js`/`remote.css`，
  网关以 `GET /static/remote.js`、`GET /static/remote.css` 伺服（白名单两文件，
  `Cache-Control: no-store`，与 `admin.html` 一致）；`admin.html` 引用时带
  `?v=<gateway_version>` 防旧缓存连新 streamer。拆分单独部署验证、无回归再进下一步。
- **生产目录与仓库的差异（勿覆盖）**：野草云 `/opt/mcp-gateway-docker/` 的
  `docker-compose.yml`（host 网络、容器名 `mcp-gateway`）与 `mediamtx.yml`
  （`webrtcAdditionalHosts` 公网地址）是生产专属，部署时只同步代码文件，
  不用仓库版覆盖这两个文件。生产文件为 CRLF，同步时保持 CRLF 以免 manifest sha 无谓变化。

## 多 Agent 扩展预想（将来 DSH 等加入时照此办理）

当前是双人（Muse × Antigravity），规矩按「N 个 Agent」设计，新增 Agent
只需在下表登记一行，不改流程：

| Agent | 分支前缀 | 负责区域 | 审查搭档 |
|---|---|---|---|
| Muse | `claude/*` | 网关/客户端/部署发版（见上表） | Antigravity |
| Antigravity | `antigravity/*` | `streamer/`、远控前端 | Muse |
| DSH | `dsh/*` | `streamer/`、远控前端（与 Antigravity 同区，同一时间只派一家） | Muse |
| （预留）新 Agent | `<名字>/*` | 待定，登记时划定 | 任一已登记 Agent |

- **区域所有权**：每个文件/目录同一时间只有一个负责人；新 Agent 加入时先划
  区域再开工，区域重叠的先拆文件（模块化就是为这个）。改别人区域无论大小
  都走功能分支，且审查者必须包含受影响区域的负责人。
- **互审配对**：每个提交至少被一个非作者 Agent 审查后才能合入 `main`；
  审查只读报告、作者自己修。审查结论记在合并提交或汇报里。
- **契约冻结**：跨区域接口（WS 协议、DataChannel 消息、manifest 字段、
  MCP 工具清单）只写在 `docs/PROTOCOL.md` 与本文件；agent-src 分片顺序
  以 `agent-src/README.md` 为准，改顺序同样按契约改动处理。
  改契约须所有受影响区域的负责人确认，并在同一提交里更新文档。
- **发版经理唯一**：无论多少 Agent，`Dockerfile` pin、版本号、生产部署
  始终只有一人（当前 Muse）；其他人交 `(tag, url, sha256, 摘要)`。
- **并行隔离**：同一台机器上并行开发各用独立 `git worktree` + 各自的
  任务目录，不共享工作目录、不共用未提交改动。
- **构建产物不手改**：`agent.ps1` 由 `agent-src/` 分片经 `build_agent.py`
  生成；谁改分片谁重跑构建并一起提交，`tests/test_agent_build.py` 拦漂移。

## 构建与发布流程（禁止自动触发 GitHub Workflow）

- GitHub Actions（`.github/workflows/build-streamer.yml`、`docker.yml`）已改为仅手动 `workflow_dispatch`，日常发版**不要依赖或触发 CI**。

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
  5. 把 `(tag, url, sha256, 改动摘要)` 交 Muse，由 Muse 更新 `Dockerfile` 中的
     `STREAMER_EXE_URL`、`STREAMER_EXE_SHA256`、`STREAMER_VERSION` 并部署（见上方分工）。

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

## 交接：本地 Agent 暂代 Muse（2026-12-23，煤老板交代）

Muse 额度将尽，本地 Agent 暂接替其工作（网关/客户端/部署发版/审查核验，唯一发版经理）。以下为接手必读，均为已核实事实；与上文冲突时以本节为准。

### 当前状态（2026-12-23）
- 正式版 **v0.8.13** 已发布（2026-12-23，远程观看模式）：GitHub Release + GHCR `ghcr.io/ahyi8/omni-agent-remote:0.8.13`/`:latest`，匿名拉取验证 200。生产即此版，无待部署改动。
- 生产组件：gateway 0.8.13、Windows 客户端 0.6.24、Mac/Linux 客户端 0.2.7、Windows streamer 0.1.42、Mac streamer 0.1.42（双架构，固定自签证书，标识 `com.ahyi8.omni.streamer-mac`）、termrtc 0.1.2（Mac 标识 `com.ahyi8.omni.termrtc-mac`）。
- 入口：https://mcp.21zys.com （后台 /admin，MCP /mcp，清单 /downloads/manifest.json）。网关在野草云 Docker（`/opt/mcp-gateway-docker/`，容器 mcp-gateway + MediaMTX）。
- 设备：lenovo（家里 Windows，默认设备）、dell（第二台 Windows，仅出站 80/443，UU远程可人工兜底）、yy（Mac）、yecaoyun + tengxunyun（Linux 服务器）、agents（lenovo Docker 容器，Gemini/Dot 工作区）、muse-mine（Muse 自己的 VM）。dot-agent/muse-yy 为离线残留记录，可在后台吊销，无害。
- 近期已完成并经煤老板实测：网页终端三端 P2P 直连、手机触屏/键盘按钮/悬浮鼠标、桌面端隐藏手机控件、站内细滚动条、HUD 小胶囊+悬浮组件可拖动吸边、全屏键盘锁（Win 组合直达被控端；Win+L、Ctrl+Alt+Del 系统保留截不到）、⚙ 按钮层级修复、Mac 点「桌面文件」权限框冻屏修复、画质攻坚（原画 12M→24M、高清 6M→10M、物理分辨率采集、静止精修、1:1 显示）、远程观看模式（顶部双入口与控制中心即时切换不重连；观看时隐藏并拦截操控模块，保留画质/音频/全屏/缩放/截图等观看能力；启动取消、HTTP 释放队列、上传收尾与全屏锁键异步竞态加固；上传中途取消的半成品文件清理待后续 streamer 协议支持）。

### 分工与派活
- Antigravity：`streamer/` + 远控前端，攻坚专用（额度少）。经 lenovo 上 agy CLI 无头派活（`agy -p`，单次上限 60 分钟，超时读进度续跑不从零来）；核验 agy-dart 真生效（看真实工具调用），不只看启用状态。
- DSH：明确问题，`dsh/*` 分支，与 Antigravity 同区时同一时间只派一家。DSH 派活走网关 `dsh` 工具（prompt 已异步，勿改回同步——曾堵死客户端）。
- Gemini / Dot：agents 容器内 `/workspace-gemini`、`/workspace-dot`，分支 `gemini/*`、`dot/*`，只推分支不合 main 不部署。任务单写各自 `handoff/inbox/`，交付报告在 `handoff/outbox/`，验收后归档 `handoff/done/`；文件名 `YYYYMMDD-HHMM-主题.md`。Dot 交付只推 `dot/*` 分支（git bundle 会触发执行风险拦截）。
- agents 容器三挂载：`/HOME`（凭据/Rust/gh，HOME=/HOME）、`/workspace-gemini`、`/workspace-dot`；无 `/workspace` 软链，不要重建。宿主机数据在 `D:\ProgramFiles\Docker\Data\<容器名>`。容器发布 40123/udp 给 termrtc，注入 lenovo 局域网候选地址——lenovo 局域网 IP 变了要同步更新。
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
