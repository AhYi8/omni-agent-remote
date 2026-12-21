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
