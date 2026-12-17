# streamer — 原生推流组件

远程桌面的被控端推流进程，替代 ffmpeg 管线：换挡（码率/帧率）
热调不断流，用户无感。

## 复用 RustDesk 组件（不重复造轮子）

| 能力 | 组件 | 许可证 |
|---|---|---|
| DXGI 桌面捕获 + 编码调度 | [scrap](https://github.com/rustdesk/rustdesk/tree/master/libs/scrap)（git 依赖，钉 rev） | MIT |
| NVENC/QSV/AMF 硬件编码（VRAM 零拷贝优先） | [hwcodec](https://github.com/rustdesk-org/hwcodec)（经 scrap feature） | MIT/Apache |
| 键鼠注入 | [enigo](https://github.com/rustdesk/rustdesk/tree/master/libs/enigo) | MIT |
| 自适应算法 | 参考 RustDesk `video_qos.rs` 思路自写（`src/qos.rs`）：端到端延迟驱动、先降码率后降帧率、升档缓慢 | — |

本目录只写薄封装：捕获→编码→RTSP 推网关 MediaMTX（UDP 优先、
TCP 兜底/443 隧道）、QoS、stdin 控制通道。

## 控制通道（agent.ps1 对接）

stdin JSON 行：`{"cmd":"lag","ms":220}`、`{"cmd":"set","bitrate_kbps":1500,"fps":30}`、
`{"cmd":"input","events":[...]}`、`{"cmd":"stop"}`。
stdout JSON 行：`started` / `qos` / `status` / `error` / `stopped`。
启动失败或退出时 agent.ps1 自动回退 ffmpeg 管线。

## 构建

GitHub Actions `build-streamer.yml`（windows-2022 + vcpkg 原生依赖，
基线与上游 RustDesk 一致）。本地 Linux 只能编译 QoS/RTSP/协议层
（`cargo test`），捕获/编码为 Windows cfg。

注意：`vcpkg.json` 由上游裁剪（去掉 opus/libsodium/android 项、
overlay ports/triplets）。若 CI 中 ffmpeg 的 amf/nvcodec/qsv feature
构建失败，先恢复上游 overlay 配置再排查。

## 分发

构建产物 streamer.exe 经网关 `/downloads/` 分发（Dockerfile
`STREAMER_EXE_URL/SHA256/VERSION` 构建参数钉版），客户端连接后
后台预下载、SHA 校验，模式与 ffmpeg/windows-mcp.exe 一致。
