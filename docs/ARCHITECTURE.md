# Ris 架构与契约

## 一个执行内核，两种宿主

```text
CLI     ris / ris -p / ris run ────────────────────┐
                                                   ▼
                                              AgentRuntime
                                                   ▲
Cloud   Web / SDK / ris attach ── HTTP/SSE ── ris serve
```

本地 CLI 与 Cloud 服务复用同一套执行内核（会话、回合调度、工具、权限策略、上下文恢复、持久化与审计）。连接远程会话时，工具在服务端工作区执行，终端仅负责交互展示。

## 模块分层与依赖边界

工作区按部署边界与重依赖隔离划分为 5 个 crate，生产依赖严格单向并由 [scripts/check-workspace.py](../scripts/check-workspace.py) 强制检查：

| 层 | Crate | 职责 | 允许内部生产依赖 |
|---|---|---|---|
| L0 | [ris-wire](../crates/ris-wire/src) | HTTP/SSE Wire DTO、事件、快照，及按 `client` feature 提供的 `RisClient` | 无 |
| L1 | [ris-core](../crates/ris-core/src) | 运行时、Actor、回合引擎、`/goal` 循环、工具、权限/污点/Shell 分类、流式脱敏、上下文压缩与 413 恢复、个人记忆、回退、审计、Provider、存储、OS 沙箱、MCP、Skills、Schema | `ris-wire`（仅 DTO） |
| L2 | [ris-tui](../crates/ris-tui/src) | 全屏终端界面（`ratatui`/`crossterm`），经 `TuiHost` 与本地/远程宿主通信 | `ris-wire`（仅 DTO） |
| L2 | [ris-server](../crates/ris-server/src) | HTTP/SSE、Prometheus `/metrics`、内嵌 Web UI 与 Mote 兼容层（`axum`） | `ris-wire`（仅 DTO）、`ris-core` |
| L3 | [ris-cli](../crates/ris-cli/src) | 组合根：CLI 入口、`LocalHost`/`RemoteHost`、交互登录、`ris acp`（ACP v1 stdio，预留 v2 扩展位）与 `ris serve` | 全部内部 crate |

## 执行与事件流

1. **提交与幂等**：本地调用方或 HTTP 接口提交 `SubmitRequest`（可带 `Idempotency-Key`）。同一会话内同键同文复用受理结果，同键异文返回冲突。
2. **会话 Actor**：[runtime.rs](../crates/ris-core/src/runtime.rs) 为每个常驻会话运行单 Actor 串行处理命令；空闲 Actor 在达到容量时按 LRU 回收，运行并发槽单独受控。
3. **回合引擎**：[turn.rs](../crates/ris-core/src/turn.rs) 构建稳定前缀的系统提示与工具列表，流式执行推理（带 `StreamRedactor`），并发执行只读工具、串行执行变更工具，并按原调用顺序回填结果。
4. **长程恢复与 `/goal`**：命中 413 时依次执行 L1 工具输出裁剪 → L2 结构化压缩 → L3 折半预算压缩；`LoopGuard` 阻断精确与语义死循环；[goal.rs](../crates/ris-core/src/goal.rs) 在外层驱动多轮验证闭环并向提示词与压缩检查点注入 `[Active Goal Ledger]`。
5. **事件与重连**：每会话事件带单调递增 `seq`，SSE 支持 `Last-Event-ID` 续传；超出重放窗口时发送 `resync` 通知客户端拉取新快照。

| `SubmitMode` | 会话忙时的行为 |
|---|---|
| `start_or_steer` | 在下一步边界注入补充输入 |
| `start_or_queue` | 加入后续队列，仅在前一回合成功后自动消费 |
| `enqueue` | 持久排队，前一回合取消、失败或服务重启后仍可调度 |
| `start_or_reject` | 拒绝提交（HTTP 409） |

## 持久化与恢复

[JsonlStore](../crates/ris-core/src/store/jsonl.rs) 将每个会话存放在 `<data_dir>/sessions/<id>/`：

- `session.jsonl`、`meta.json`：追加式历史树与分支游标 `leaf`（含 `leaf_authoritative` 标记）
- `runtime.json`：幂等记录、运行状态、队列与交互状态
- `events.jsonl`：持久事件与重连回放日志
- `blobs/`：按 SHA-256 寻址的文件版本快照（供 `/rewind` 与 `/fork` 使用）

回退（[rewind.rs](../crates/ris-core/src/rewind.rs)）支持无副作用预检（`rewind_preview`）及折叠恢复，全部工作区写入与删除均经 [safe_fs.rs](../crates/ris-core/src/safe_fs.rs) 执行。

## HTTP API 概览

非回环地址监听强制要求 Bearer 令牌（`RIS_SERVER_TOKEN` / `--token`）。所有响应自动附带 `X-Request-ID`、`X-Content-Type-Options: nosniff` 和 `X-Frame-Options: DENY`。

- **探针与观测**：`GET /healthz`、`GET /readyz`、`GET /metrics`（Bearer 保护）、`GET /v1/diagnostics`
- **目录与扩展**：`GET /v1/models`、`GET /v1/skills`、`GET /v1/mcp`
- **会话与回合**：`GET/POST /v1/sessions`、`GET /v1/sessions/search`、`GET/DELETE /v1/sessions/{id}`、`POST /v1/sessions/{id}/messages`、`GET /v1/sessions/{id}/events`、`POST /v1/sessions/{id}/cancel`、`GET /v1/sessions/{id}/runs`、`POST /v1/sessions/{id}/runs/{turn_id}/retry`
- **会话控制与检查**：`POST /v1/sessions/{id}/{mode,model,effort,rename,compact,fork,rewind,rewind/preview}`、`GET /v1/sessions/{id}/{usage,changes,queue}`、`GET/POST/DELETE /v1/sessions/{id}/goal`、`DELETE /v1/sessions/{id}/queue`、`PATCH/DELETE /v1/sessions/{id}/queue/{queue_id}`
- **审批、提问与产物**：`POST /v1/sessions/{id}/approvals/{request_id}`、`POST /v1/sessions/{id}/questions/{request_id}`、`/v1/sessions/{id}/artifacts*`
- **Mote 兼容层**：[compat_mote.rs](../crates/ris-server/src/compat_mote.rs) 在 `/api/v1/*` 暴露兼容路由（含 `POST /api/v1/sessions/{id}/prompt`、`GET /api/v1/sessions/{id}/state`、`GET /api/v1/capabilities` 等）。

关键安全边界、沙箱陷阱与恢复不变量见 [PITFALLS.md](PITFALLS.md)。
