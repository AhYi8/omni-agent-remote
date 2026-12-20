# agent-src — Windows 客户端源码分片

`agent.ps1` 是构建产物，不要直接改。改这里的分片，然后：

```bash
python3 build_agent.py          # 重新生成 agent.ps1
python3 tests/test_agent_build.py
```

分片按文件名顺序逐字拼接（01 → 10），产物与分片必须一起提交；
`build_agent.py --check` 会拦住任何一边单独改动的漂移。

| 分片 | 内容 |
|---|---|
| `01-header.ps1` | 参数、日志、配置读写、`$script:ClientVersion` |
| `02-websocket.ps1` | WebSocket 收发 |
| `03-windows-mcp.ps1` | 本地 Windows-MCP JSON-RPC |
| `04-exec.ps1` | 命令执行 |
| `05-dispatch.ps1` | 请求分发（含 DSH 桥） |
| `06-remote-download.ps1` | ffmpeg/streamer 预下载与进度 |
| `07-remote-relay.ps1` | 443 中继桥 |
| `08-remote-stream.ps1` | 推流档位、ffmpeg/原生 streamer 启动 |
| `09-remote-monitor.ps1` | 监控 runspace、状态/反馈、键鼠输入 |
| `10-update-main.ps1` | 自更新、主循环 |

硬约束：分片与产物都必须 100% 纯 ASCII（PS5.1 无 BOM 按 GBK 解析）；
改客户端行为须递增 `01-header.ps1` 里的 `$script:ClientVersion`
并同步 `tests/test_remote.py` 断言。纯搬移/注释改动不用升版本。
