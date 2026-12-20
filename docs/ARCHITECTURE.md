# Ris 架构

## 一个执行内核，两种宿主

```text
CLI     ris / ris run ─────────────────────────────┐
                                                   ▼
                                              AgentRuntime
                                                   ▲
Cloud   Web / SDK / ris attach ── HTTP/SSE ── ris serve
```

图中两条路径复用同一套运行时实现。每次本地启动和每个服务进程各自创建实例。连接远程会话时，工具在服务端工作区执行，终端只发送命令并接收状态。切换客户端不涉及复制本地会话目录或迁移进程。

- **运行时**以 Session 管理历史和权限，以 Turn 表示一次执行，以 Item 记录消息、工具调用等内容。模型提出工具调用，运行时检查策略、调度执行并保存结果。
- **宿主**通过 `RuntimeBuilder` 选择模型、存储、工具和上下文来源。CLI 默认面向本地工作区，Cloud 服务可按业务限制可用能力。身份、租户和工作区调度由部署方处理。
- **客户端**从 `SessionSnapshot` 建立视图，再处理 `AgentEvent`。折叠、滚动和输入草稿属于界面。审批是否有效、任务能否启动、队列如何消费由运行时判断。

## 模块边界

| 模块 | 职责 |
|---|---|
| [ris-protocol](../crates/ris-protocol/src) | 定义会话、消息、命令、事件、快照和结构化输出校验规则 |
| [ris-core](../crates/ris-core/src) | 组装运行时，调度会话和回合，管理上下文、工具、权限、回退和审计 |
| [ris-provider](../crates/ris-provider/src) · [ris-store](../crates/ris-store/src) | 归一化模型响应流，提供文件和内存两种存储实现 |
| [ris-sandbox](../crates/ris-sandbox/src) · [ris-mcp](../crates/ris-mcp/src) · [ris-skills](../crates/ris-skills/src) | 执行子进程，连接 MCP 服务，发现技能和项目指令 |
| [ris-server](../crates/ris-server/src) · [ris-client](../crates/ris-client/src) | 提供 HTTP、SSE 和内嵌 Web 页面，封装远程请求与订阅 |
| [ris-tui](../crates/ris-tui/src) · [ris-cli](../crates/ris-cli/src) | 终端界面通过 TuiHost 发送命令，CLI 负责连接本地运行时或远程客户端 |

工作区内部，TUI 和 Rust 客户端只依赖协议层。服务端依赖核心与协议层。完整的生产依赖约束由 [工作区检查脚本](../scripts/check-workspace.py) 执行。

## 从提交到完成

1. [HTTP 路由](../crates/ris-server/src/lib.rs) 或本地调用方提交 [SubmitRequest](../crates/ris-protocol/src/command.rs)。远程重试可携带 `Idempotency-Key`。在同一会话中，相同键和相同请求复用受理结果，复用键但改变请求内容会产生冲突。未指定显式键时，运行时可使用 `client_id`。
2. [Session Actor](../crates/ris-core/src/runtime.rs) 串行处理本会话的命令。空闲时启动回合，忙时根据下表处理。常驻会话容量与运行并发分别控制，达到容量时可回收空闲 Actor。
3. [回合引擎](../crates/ris-core/src/turn.rs) 从活动分支构建上下文，流式接收文本和工具请求。只读调用可并发，修改操作串行执行。模型按原调用顺序收到工具结果。上下文接近上限时可生成摘要检查点。
4. 客户端按会话内的 `seq` 消费事件。重连时从快照的 `last_seq` 继续订阅。收到 SSE `resync` 后重新获取快照，再用新游标订阅。运行记录可通过 `GET /v1/sessions/{id}/runs` 查询。

| 提交模式 | 会话忙时的行为 |
|---|---|
| `start_or_steer` | 在当前回合的步骤边界注入补充输入 |
| `start_or_queue` | 加入后续队列，当前回合成功后自动消费 |
| `enqueue` | 持久排队，前一回合取消、失败或服务重启后仍可调度 |
| `start_or_reject` | 拒绝提交，HTTP 返回 409 |

队列修改可携带 `expected_revision` 检测并发冲突。原生接口使用 `/v1`。[Mote 适配层](../crates/ris-server/src/compat_mote.rs) 提供 `/api/v1`，省略提交模式时忙则拒绝，权限值 `auto` 映射为默认审批模式。

## TUI 如何连接两种宿主

[TuiHost](../crates/ris-tui/src/host.rs) 定义提交、取消、审批、加载快照和订阅等操作。[LocalHost](../crates/ris-cli/src/local_host.rs) 调用本地运行时，[RemoteHost](../crates/ris-cli/src/remote_host.rs) 通过 Rust 客户端访问服务端，连接中断时携带游标重连。

1. [事件循环](../crates/ris-tui/src/lib.rs) 同时接收终端输入、运行时事件、异步操作结果和时钟信号。按键和粘贴可触发立即绘制，常规更新按 33 ms 时钟合并，错过的时钟信号会跳过。
2. [App](../crates/ris-tui/src/app.rs) 将输入转换为命令，忽略其他会话的事件，在收到 `ResyncRequired` 时请求新快照。快照中的待处理请求用于重建交互界面。
3. [渲染层](../crates/ris-tui/src/render.rs) 按条目版本、宽度、展开状态和动画帧缓存行。上滚阅读时停止自动跟随，回到底部恢复。缓存命中后仍会复制并汇总历史行，长会话的绘制成本需要单独测量。

相关故障案例与回归方法见 [工程经验](LESSONS.md)。

## 持久化与恢复

[JsonlStore](../crates/ris-store/src/jsonl.rs) 将每个会话保存在数据目录的 `sessions/<id>/` 下。

| 文件 | 用途 |
|---|---|
| `session.jsonl`、`meta.json` | 追加式历史树和当前分支游标 `leaf` |
| `runtime.json` | 幂等记录、运行状态、队列和交互状态 |
| `events.jsonl` | 持久事件与重连回放 |
| `blobs/` | 按内容摘要引用的文件版本 |

提交时，存储层在会话锁内先追加事件，再以重命名替换运行状态文件。两步之间发生故障时，事件可能领先于运行状态。调用方应检查受理结果和运行记录，避免直接重复外部操作。历史截断、损坏或权威游标悬空时，先备份并修复数据再续写。

重启后旧审批失效。中断任务可通过 `POST /v1/sessions/{id}/runs/{turn_id}/retry` 显式重试。若外部写入结果未知，先核对实际状态，再决定是否传入 `confirm_side_effects=true`。重试会建立关联原回合的新记录。

[回退](../crates/ris-core/src/rewind.rs) 将同一路径的多次修改折叠为一次恢复，用最新版本校验冲突，用最早的修改前版本恢复内容。文件替换或游标提交失败时尝试补偿。补偿失败后应按错误报告核查受影响路径。分叉会复制所引用的快照，父会话删除后仍可恢复。

## 权限与扩展

- 宿主通过 `RuntimeBuilder` 注入模型、存储和工具，选择 `minimal`、`coding`、`research`、`office` 或 `custom` 预设。业务工具注入示例见 [宿主测试](../crates/ris-core/tests/builder_and_presets.rs)。
- [权限策略](../crates/ris-core/src/policy.rs) 在工具启动前检查当前模式和规则。Plan 限制修改，Yolo 仍受硬性拒绝规则约束。会话授权只匹配相同工具和规范化参数。模式变化使待处理的旧审批失效。
- [工作区文件操作](../crates/ris-core/src/safe_fs.rs) 在 Unix 上逐级打开目录并拒绝跟随符号链接。其他平台逐级检查路径，检查与使用之间仍存在竞态。子进程隔离能力取决于平台和实际启用的沙箱后端。
- 上传的输入文件和显式发布的输出文件按会话管理。下载使用已保存的内容快照，调用方可按摘要核对内容。跨会话访问、重启下载和配额行为见 [文件契约测试](../crates/ris-server/tests/artifacts_contract.rs)。
