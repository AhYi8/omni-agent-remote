# omni-agent-remote — Agent 开发与发布规范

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
  5. 更新 `Dockerfile` 中的 `STREAMER_EXE_URL`、`STREAMER_EXE_SHA256`、`STREAMER_VERSION`。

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

- **`agent.ps1` 必须保持 100% 纯 ASCII**（PS5.1 无 BOM 按 GBK 解析，非 ASCII 会导致客户端启动崩溃）；每次修改须递增 `$script:ClientVersion`，并同步更新 `tests/test_remote.py` 断言。
- `gateway.py` 本地改动后执行 `python -m py_compile gateway.py` 校验语法。
- `agent.ps1` 启动原生推流时会自动校验 `manifest.json` 的 `streamer_sha256` 并热更新 `streamer.exe`。
- 不要将密钥、密码或临时文件提交进仓库。
