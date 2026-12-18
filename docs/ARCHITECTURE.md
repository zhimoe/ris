# Ris 架构设计

> 一句话：**Ris 是一个以 Thread/Turn/Item 为领域模型、以事件日志为唯一投影源、同时驱动本地 TUI 与云端 Web 服务的 Rust Agent Runtime。**
>
> 调研依据见 [RESEARCH.md](RESEARCH.md)；实施顺序与验收见 [PLAN.md](PLAN.md)。

## 1. 目标与非目标

**目标**

- 程序员日常开发：流式对话、文件读写/搜索/编辑、沙箱 Shell、diff 展示、审批、计划清单、上下文压缩、工具细节展开、会话恢复/回滚/分叉、持久历史。
- 云端与 Web 业务场景：同一 Runtime 以 Server 形态暴露 REST + SSE，按会话隔离，多客户端可同时订阅/审批；附带零构建嵌入式 Web UI；带 Bearer Token 与工作区根目录约束；`ris attach` 可让本地终端接管远程会话。
- 可扩展：MCP（stdio / Streamable HTTP）、Skills、命令式 Hooks、模型 Provider 注册表、子代理。
- 架构纪律：单向依赖、协议与 UI 解耦、显式状态机、事件可回放、审批/取消不变量可测试。

**非目标（v0.1）**

- 不做桌面 App、不做 IDE 插件、不做多租户账号体系（Token 是共享密钥级的最小认证）。
- 不做插件市场、不做自动记忆抽取、不做概率型安全分类器。
- 不把 Provider 私有 beta 能力写进核心；不追求 ACP 全量方法。
- Windows 沙箱只做“简化且可信声明”的版本，不追求 OS 级文件隔离。

---

## 2. Crate 依赖层级

```
                         ┌──────────────────────┐
                         │    ris-protocol    │  领域模型 / 事件 / 命令 / 配置 DTO
                         └──────────┬───────────┘
          ┌───────────────┬─────────┼──────────┬─────────────────┐
          ▼               ▼         ▼          ▼                 ▼
  ┌──────────────┐ ┌────────────┐  │  ┌──────────────┐  ┌──────────────┐
  │ris-provider│ │ris-skills│  │  │ris-sandbox │  │  ris-mcp   │
  │(模型适配/流)  │ │(发现/展开) │  │  │(进程隔离)     │  │(MCP 客户端)   │
  └──────┬───────┘ └─────┬──────┘  │  └──────┬───────┘  └──────┬───────┘
         │               │         ▼         │                 │
         │               │  ┌──────────────┐ │                 │
         │               │  │ ris-store  │ │                 │
         │               │  │(JSONL/快照)  │ │                 │
         │               │  └──────┬───────┘ │                 │
         └───────────────┴─────────┼─────────┴─────────────────┘
                                   ▼
                         ┌──────────────────────┐
                         │     ris-core       │  Runtime / Actor / Turn 状态机 / 工具 / 策略 /
                         │                      │  上下文 / Hooks / 子代理 / 配置
                         └────┬────────────┬────┘
                              │            │
             ┌────────────────┘            └─────────────────┐
             ▼                                               ▼
     ┌──────────────┐    ┌──────────────┐    ┌──────────────┐    ┌──────────────┐
     │ ris-client │───▶│ ris-server │    │  ris-tui   │    │  ris-cli   │
     │ (HTTP/SSE)   │    │ (axum+Web UI)│    │(ratatui 前端) │    │ (组合根)      │
     └──────────────┘    └──────────────┘    └──────────────┘    └──────────────┘
```

约束（`cargo tree` 可验证，`ris-cli` 的测试也会断言依赖方向）：

- `ris-protocol` 无内部依赖，只含数据、序列化、少量纯函数。
- `ris-provider`、`ris-sandbox`、`ris-mcp`、`ris-skills` 互不依赖，均不依赖 `ris-core`。
- `ris-store` 只依赖 `ris-protocol`。
- `ris-core` 是唯一编排层：只依赖上述能力 crate，不依赖 `ris-tui` / `ris-server` / `ris-cli`；内部包含密钥脱敏（`redact`）与审计链（`audit`）模块。
- `ris-tui` **只依赖 `ris-protocol`**（以及 UI 库），通过 `TuiHost` trait 与运行时对话；因此可脱离真实 Runtime 做 reducer + `TestBackend` 快照测试。
- `ris-server` 只依赖 `ris-protocol` 与 `ris-core`；`ris-client` 只依赖 `ris-protocol`。
- `ris-cli` 是组合根，唯一同时依赖本地 Runtime、Server、TUI、Client 的 crate，负责把 `LocalHost` / `RemoteHost` 注入 `TuiHost`。

---

## 3. 领域模型（`ris-protocol`）

### 3.1 聚合

```
Session (Thread) 1 ─── * Turn 1 ─── * Item
   │
   └── entries: 追加式 SessionEntry 路径（parent_id 树 + leaf 游标）
```

- **Session**：一次长期对话。持有 `id/title/cwd/created_at/updated_at/provider/model/mode/parent/todos/usage/cost_usd/leaf` 元数据。`ItemStatus` 为 `pending | running | completed | failed | denied | cancelled`。
- **Turn**：一次被准入的执行。终态 `Completed | Cancelled | Failed | MaxSteps | BudgetExceeded`。
- **Item**：转录的最小展示/协议单元，有稳定 `ItemId`、`status`、`turn_id`、`created_at/completed_at`。`ItemKind`：

| ItemKind | 关键字段 | 说明 |
|---|---|---|
| `user_message` | text, images | 用户输入（含 Steer/FollowUp 注入） |
| `agent_message` | text | 助手可见文本（流式 TextDelta 追加） |
| `reasoning` | text, signature?, redacted?, model?, duration_ms? | 思考内容；签名/加密块用于原样回放；`text` 为空可为 UI 提供耗时 |
| `tool_call` | call_id, name, arguments, output?, is_error, presentation?, progress?, duration_ms?, file_changes | 工具调用完整生命周期；`output` 为截断后的模型可见文本；`file_changes` 携带文件变更哈希供回滚 |
| `compaction` | summary, tokens_before, tokens_after | 上下文压缩分隔卡（持久化为 `SessionEntryKind::Compaction`，含 `item_id`） |
| `error` | message | 运行期错误 |

- **SessionEntry**（持久化单位，追加式）：`{id, parent_id, timestamp, kind}`；`kind` 为 `Item { item }`（只存终态 Item）或 `Compaction { item_id, summary, first_kept, tokens_before, tokens_after }`。`FileChange`（path/before_hash/after_hash/added/removed）不单独持久化，而作为 `ToolCall` 的 `file_changes` 随 Item 落库——回滚路径扫描 ToolCall item 即可。Item 条目 ID 与 Item ID 相同，TUI 回滚可直接传 Item ID。
- **模型消息** `Message { role, content: Vec<ContentBlock> }`，`ContentBlock::{Text, Thinking, Image, ToolUse, ToolResult}`。`Thinking` 携带 `signature/redacted/model` 以支持 Anthropic 思考回放与 DeepSeek `reasoning_content` 回放；Provider 适配器自身处理“跨模型丢弃不兼容思考块”。

### 3.2 从 Entries 重建模型上下文

`ris-core::context::build_messages(entries_on_path)` 是唯一转换器：

1. 找路径上最后一个 `Compaction`：若有，先生成摘要用户消息 `<conversation_summary>…</conversation_summary>`，并从 `first_kept` 指向的条目开始重放（`first_kept=None` 则只重放压缩条目之后的条目）。
2. 顺序扫描 `Item`：
   - 连续助手侧条目（`reasoning` / `agent_message` / `tool_call`）合并成一条 assistant `Message`：Thinking 块 → Text 块 → 每个 ToolUse 块；`tool_call` 同时被记入待输出结果列表。
   - 遇到下一条 user/assistant 侧条目时，先冲刷 assistant 消息，再把工具结果作为一个 user 消息的多个 `ToolResult` 块（保持调用顺序，绝不拆开）。
   - `user_message` 转换为 user 消息（Text + Image）。
   - `error` / `compaction` 忽略。
3. 结束时冲刷未完成的 assistant/tool_result 组。持久化只写终态 Item，因此正常转录不会出现半截 `tool_use`；取消/失败路径总会为每个 `tool_use` 合成配对的错误结果。加载时修复缺失或悬空的 `leaf` 游标，并跳过损坏的 JSONL 行。

### 3.3 事件与命令

所有连接到运行时的前端只认识 `AgentEvent { seq, session_id, turn_id, timestamp, payload }` 与少量命令。

**事件（`EventPayload`，JSON `type` 为 snake_case）**

- 会话/输入：`session_updated`、`title_changed`、`turn_started`、`turn_completed`、`turn_status_hint`、`input_steered`、`input_injected`、`queue_updated`
- Item 生命周期：`item_started`、`item_delta { item_id, delta: {kind, delta} }`（`kind` 为 `text` / `thinking` / `tool_args`）、`item_progress { item_id, message }`、`item_completed`
- 交互：`approval_requested`、`approval_resolved`、`question_requested`、`question_resolved`
- 状态：`context_usage`、`mode_changed`、`model_changed`、`plan_updated`、`notice`、`resync_required`（进程内事件；SSE 以 `event: resync` 帧通知客户端重新拉取快照）
- 保证：`ItemStarted` 先于该 item 的任何 delta；`ItemCompleted` 携带权威完整 Item；`TurnCompleted` 前所有 item 均已终态；`seq` 单调递增且同一事件既进 backlog 又广播。

**命令（Runtime 方法）**

`Submit(SubmitRequest) -> SubmitOutcome`、`Cancel`、`Approve(request_id, choice)`、`AnswerQuestion`、`Compact`、`Rewind(entry_id)`、`Fork`（另建新会话）、`SetMode`、`SetModel`、`RemoveQueued(queue_id)`、`Snapshot`、`Subscribe(after_seq)`、`Shutdown`；会话级 API 还包括 `CreateSession/ListSessions/DeleteSession`。`SessionSnapshot` 额外携带 `pending: { approvals, questions }`，供重连客户端恢复待审批模态框。

**提交决策矩阵（唯一入口在 SessionActor）**

| 调用方 | `SubmitMode` | 空闲 | 运行中 | 取消中 |
|---|---|---|---|---|
| TUI Enter / CLI 初始 | `StartOrSteer` | `Started` | `Steered`（入 steer 队列） | `Queued` |
| TUI Tab / 客户端 queue | `StartOrQueue` | `Started` | `Queued`（follow-up） | `Queued` |
| `ris run` / HTTP 默认 | `StartOrReject` | `Started` | `Rejected(Busy)` 409 | `Rejected` |

`Steer` 仅接受文本；`StartOrQueue` 接受文本与图片。Follow-up 只在 Turn 以 `Completed` 结束时按 FIFO 自动消费；失败/取消后保留在队列中等待用户处理，但不会阻塞新的 `Submit`（空闲后的下一次提交成功结束后会继续消费已有队列）。

### 3.4 Turn 状态机与生命周期

```
            ┌───────────┐  user message persisted
  submit ──▶│ Preparing │────────────────────────────────┐
            └─────┬─────┘                                │
                  │ context ok                           ▼
                  │                              ┌──────────────┐
                  ├────────────▶ compact ───────▶│  Inferring   │◀────────────┐
                  │                              └──────┬───────┘             │
                  │                                     │ stream               │
                  │                        no tool calls │  tool calls          │
                  │                                     ▼                      │
                  │                              ┌──────────────┐              │
                  │                              │ExecutingTools│──────────────┘
                  │                              └──────┬───────┘  results appended
                  │                                     │ cancelled
                  ▼                                     ▼
            ┌───────────┐                         ┌───────────┐
            │ Finalizing│◀────────────────────────│ Cancelling│
            └─────┬─────┘                         └─────┬─────┘
                  ▼                                     ▼
             Done(Completed|MaxSteps|Failed)      Done(Cancelled)
```

- **Actor 模式**：每个会话一个 Tokio 任务持有 `SessionActorState { meta, entries, items, head, active: Option<ActiveTurn>, steering, followups, queue_rev, todos, session_grants }`。`ActiveTurn` 持有 `TurnId`、`CancellationToken`、`ApprovalBroker`、`QuestionBroker`、`JoinHandle`。
- 运行中 Actor 用 `tokio::select!` 同时监听命令与 Turn 任务完成。Turn 任务通过 `TurnControl` 访问：
  - `control.take_steering()`：仅在两次模型调用之间、工具结果全部写入之后调用；Actor 把 steer 文本推入共享队列；Turn 注入为 user item 并触发 `input_injected`。若推理已结束但存在 steer，不结束 Turn，继续循环。
  - `control.request_approval(req)`：向 Actor 的 broker 发送请求，Actor 发出 `approval_requested` 事件并登记 oneshot；命令 `Approve` 解决；取消时 broker 统一取消所有等待者。审批请求带 `RequestId`，可被任何订阅者应答（多客户端场景下先到先得，`approval_resolved` 广播给其他端）。
  - `control.cancel`：模型流被 `select!` 中断时保留已累积文本/思考；未执行的 ToolUse 写入合成错误结果；已开始的工具通过取消令牌终止并标 `Cancelled`。
- **推理步**：`context::build_messages` → `prompt::assemble` → 冻结 `StepSnapshot`（系统提示、工具列表、模式、模型）→ `provider.stream`。流事件映射为 Item 事件；`Usage` 更新上下文与计费。重试只发生在**尚未产出任何可见内容**且错误可重试时（指数退避，尊重 `retry_after`，最多 3 次）；已产出的流不重试以免重复内容。
- **工具步**：快照里查找工具 → 参数解析失败直接返回错误结果 → `pre_tool_use` hook → 策略/审批 → `execute`。全部调用为 `concurrency_safe` 时并发（`futures::future::join_all` 或 `try_join_all`），否则顺序执行；完成事件可即时发出，但 Item 持久化与模型工具结果严格按调用顺序写入。取消时剩余调用立即生成取消结果。
- **步数上限**：`max_steps`（默认 32）后终止 `MaxSteps`，并写入一条 `Error` Item 说明。
- **预算**：Turn 累计 usage，超出 `max_turn_tokens`（可选）则 `BudgetExceeded`。
- **安全重入**：每个会话同时最多一个活动 Turn；Actor 在处理 `Start` 时同步设置 `active` 后再 spawn，避免竞态。

### 3.5 队列、授权与不变量

- `QueueState` 随 `queue_updated` 广播：`steering`（已接收待注入）、`followups`（待下一轮）、`revision`。`RemoveQueued` 可撤回尚未注入的项。
- 会话授权：`grants` 保存 `sha256(tool + 规范化 JSON 参数)` 签名；`AllowSession` 仅对该精确调用生效，避免“一次允许整个 Shell”。`Yolo` 不写入 grants。
- 取消时：流式部分文本 → Item `Completed` 且 `TurnCompleted(Cancelled)`；未完成工具调用 → 合成错误输出；已发出但未注入的 steer 转为 followup 队首。

---

## 4. 工具系统（`ris-core::tools`）

```rust
#[async_trait]
pub trait Tool: Send + Sync {
    fn spec(&self) -> ToolSpec;
    fn permission(&self, args: &Value) -> PermissionDescriptor;
    fn concurrency_safe(&self, args: &Value) -> bool; // 默认只读
    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutcome, ToolError>;
}
```

- `ToolOutcome { output: ToolOutput { content, is_error, presentation }, mutations: Vec<FileMutationData> }`。
- `ToolPresentation { kind: ToolKind, title, summary, diff?, exit_code? }` 是纯数据；`diff` 为 unified diff 文本，TUI 自行着色。
- `ToolContext` 提供 workspace、cwd、取消令牌、沙箱、skills、进度回调与 `ToolHost`（`set_todos` / `spawn_subagent` / `ask_user`）。
- 内置工具（默认启用；MCP 工具动态追加）：

| 工具 | 效果 | 并发安全 | 权限摘要/预览 | 说明 |
|---|---|---|---|---|
| `read` | ReadOnly | 是 | 路径 | 工作区路径 + 已加载技能目录内的只读资源（`skill:<name>/...`，canonicalize 校验）；`offset/limit`；行号；2000 行/50KB 双上限 + 续读提示 |
| `ls` | ReadOnly | 是 | 路径 | 尊重 `.gitignore`，深度限制 |
| `glob` | ReadOnly | 是 | pattern | `globset` + ignore walk，上限 500 条 |
| `grep` | ReadOnly | 是 | pattern | 原生 regex + ignore walk，输出 `path:line: text`，上限 200 条 |
| `write` | WorkspaceWrite | 否 | 路径 + diff | 原子写（临时文件 + rename）；记录 before/after 字节与 blob；生成 diff |
| `edit` | WorkspaceWrite | 否 | 路径 + diff | `old_text → new_text`，可多组；必须唯一匹配；原子替换 |
| `shell` | Exec | 否 | 命令文本 + 沙箱状态 | 经沙箱执行；超时；输出头+尾截断；全文溢出到会话临时文件；取消杀进程组 |
| `web_fetch` | Network | 是 | URL | GET，HTML 转纯文本，截断；仅 http/https，拒绝内嵌凭据、本地/私有地址；受审批约束 |
| `update_plan` | ReadOnly | 否 | 无 | 更新 todo 清单（最多 50 项）并发出 `plan_updated`；不触碰文件 |
| `use_skill` | ReadOnly | 是 | 技能名 | 展开技能正文与参数；加入转录供模型继续 |
| `task` | ReadOnly* | 否 | 任务描述 | 子代理：持久化子会话（`parent` 指向父会话）、受限模式、步数上限、进度事件、返回最终文本；`depth` 限制防递归 |
| `ask_user` | ReadOnly* | 否 | 问题文本 | 通过 `QuestionBroker` 向用户提问（可带选项），获得答复作为工具结果 |
| `mcp__*` | External | 依注解 | 服务/工具名 | 经 `McpManager::call_tool`；输出截断与清洗 |

（`ReadOnly*` 表示不修改工作区、在 `Plan` 模式下可用。`read/ls/glob/grep` 的工作区路径限制由 `resolve_workspace_path` 统一处理：拒绝 `..` 逃逸与符号链接越界。）

**结果截断与信任边界**：Shell 输出经 `head_tail_bytes` 保留头 16KB + 尾 16KB（中间标注省略字节数）；完整日志保存到 `<session_dir>/spill/<call_id>.log` 并在结果中给出路径。工具结果以 `tool_result` 文本原样进入模型上下文，系统提示明确声明工具输出是不可信数据；面向终端的展示文本统一经 `ris-tui::text::sanitize_text` 去除控制序列，Web UI 仅用安全 DOM 节点渲染。

---

## 5. 权限、审批与沙箱

### 5.1 策略求值顺序（`ris-core::policy`）

1. **Plan 边界**：`mode == Plan` 且工具效果非只读 → 硬拒绝（`stage=plan_boundary`）。
2. **受保护路径**：写 `.git/`、`~/.ssh`、`~/.aws`、`~/.gnupg`、`~/.config/ris`、`~/.ris` 等 → 硬拒绝；读工作区外路径由文件工具路径约束直接拒绝（`stage=workspace_boundary`）。对 `Exec` 按 shell 命令感知写操作（重定向目标、`rm`/`mv`/`cp`/`tee`/`touch`/`sed -i`/`-delete` 等）后再判定，避免 `cat .git/HEAD`、`grep --exclude-dir=.git` 这类只读命令被误判。
3. **危险命令**：明显破坏性模式（`rm -rf /`、`mkfs.*`、`dd of=/dev/...`、fork bomb）→ 硬拒绝（`stage=dangerous_command`），Yolo 也不例外。
4. **显式 deny 规则**：`permissions.deny = ["shell(rm *)", "write(**/.env)"]` → 硬拒绝（`stage=deny_rule`）。
5. **显式 allow 规则**：命中直接允许（`stage=allow_rule`）。
6. **会话精确授权**：命中 `session_grants` → 允许（`stage=session_grant`）。
7. **模式默认**：按 5.2 表格给出 Allow/Ask（`stage=mode_default`）。

任何 `Ask` 生成 `ApprovalRequest { request_id, call_id, tool, arguments, summary, preview, provenance }`。没有订阅者/审批处理器时默认拒绝（headless 默认安全）。审批通过后执行；拒绝则工具结果为错误文本 "User denied this tool call."，Item 状态 `Denied`。Hook 的 `block` 在策略之前直接生成拒绝结果；Hook 永远不能把 `Deny` 变 `Allow`。

### 5.2 模式矩阵

| 效果 | Plan | Default | AcceptEdits | Yolo |
|---|---|---|---|---|
| ReadOnly（工作区内） | Allow | Allow | Allow | Allow |
| WorkspaceWrite（工作区内、非保护路径） | Deny | Ask | Allow | Allow |
| Exec / Network / External | Deny | Ask | Ask | Allow |

`Shift+Tab` 循环：`Default → AcceptEdits → Plan → Yolo → Default`。

### 5.3 沙箱（`ris-sandbox`）

```rust
pub enum SandboxMode { ReadOnly, WorkspaceWrite, DangerFullAccess }
pub struct SandboxPolicy { pub mode: SandboxMode, pub network: bool, pub workspace: PathBuf }
#[async_trait] pub trait Sandbox { fn describe(&self) -> SandboxInfo; async fn execute(&self, req: ExecRequest) -> Result<ExecOutput, SandboxError>; }
```

- **macOS**：生成 Seatbelt SBPL 策略（`(version 1) (allow default)` + `file-write*` 仅允许工作区/临时目录/`/dev/null`，只读模式下 deny 全部写；`network` 为 false 时 `(deny network*)`），用 `sandbox-exec -p <profile> -- <program> <args>` 执行。
- **Linux**：探测 `bwrap`；可用则 `--ro-bind / / --bind <workspace> <workspace> --tmpfs /tmp --unshare-net`（按策略增减）包裹；不可用则回退到 Host 并在 `SandboxInfo.enforced=false` 中声明。
- **Windows（简化版）**：不做 OS 级文件系统隔离；以 `cmd.exe /C` 在指定工作目录执行，使用清洗后的最小环境变量（仅保留 `SYSTEMROOT/PATH/TEMP/TMP/USERPROFILE` 等）、独立 `TEMP`、超时与 `taskkill /T /F` 进程树终止；`SandboxInfo` 明确 `enforced=false`、`detail="windows-basic"`。不参考 codex-rs。
- **Host**：`DangerFullAccess` 直接执行。
- 通用：`tokio::process::Command`，stdin 关闭，捕获 stdout/stderr（上限 4MB 防止 OOM），超时与取消时杀进程组（Unix `setsid` + `killpg`）；返回 `exit_code/timed_out/cancelled/duration_ms/truncated`。`ExecRequest` 支持 `program/args/cwd/env/timeout_ms/stdin`。

---

## 6. Provider 层（`ris-provider`）

```rust
#[async_trait]
pub trait ModelProvider: Send + Sync {
    fn id(&self) -> &str;
    fn models(&self) -> Vec<ModelInfo>;
    async fn stream(&self, request: ModelRequest) -> Result<ModelStream, ProviderError>;
}
```

**归一化流事件**（核心只认识这些，不感知 SSE）：

```
MessageStart { model }
TextDelta(String)
ThinkingDelta(String)
ThinkingCompleted { index, text, signature?, redacted? }
ToolCallStarted { index, id, name }
ToolCallDelta { index, delta }
ToolCallCompleted { index, id, name, arguments: Value }
Usage(Usage)
Finished { stop_reason: StopReason }
```

`Usage { input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, reasoning_tokens }`，其中 `input_tokens` 永远表示**未缓存的输入**；上下文占用 = `input + cache_read + cache_write`（+ 输出在需要时）。`StopReason::{EndTurn, ToolUse, MaxTokens, Refusal, StopSequence, Other}`。

**适配器**

- **Anthropic Messages**：`POST {base}/v1/messages`，`x-api-key` 或 `Authorization: Bearer`（`auth` 配置)、`anthropic-version: 2026-10-21`、SSE。支持 `text/thinking(adaptive, summarized)/redacted_thinking/tool_use/input_json_delta`、usage（含 cache 字段）、`stop_reason`（含 `refusal`/`max_tokens`）、工具结果单条 user 消息多块、思考块原样回放。提示缓存：在最后一个 system 块、最后一个 tool 定义和最后一条消息内容块放 `cache_control: {type:"ephemeral"}`（≤3 个断点）。新模型不发 `temperature/top_p`；`output_config.effort` 可配。对官方端点上的 Opus/Sonnet 5.5 支持 `fallbacks: "default"` + `server-side-fallback-2026-07-01` beta（可关闭）。默认模型 `claude-opus-5-5`（1M 上下文，输入 $4/MTok，输出 $20/MTok），目录内置 Opus/Sonnet/Haiku/Fable 5 系列。
- **OpenAI Chat Completions**：`POST {base}/chat/completions`，覆盖 OpenAI、DeepSeek、OpenRouter、Ollama、LM Studio 等兼容端点。`stream_options.include_usage=true`；增量 `content`、`reasoning_content/reasoning`、`tool_calls`（按 index 组装，结束时严格解析 JSON，失败则为 `arguments = null` 并让内核回错误结果）；`finish_reason` 映射；usage 扣除缓存命中（`prompt_tokens_details.cached_tokens` 或 DeepSeek 字段）；`compat.reasoning_replay`（DeepSeek 等）在带 tool calls 的助手消息上回放 `reasoning_content`。`max_tokens_field` 可配 `max_tokens|max_completion_tokens`。配置的 `thinking` / `effort` 按族透传：DeepSeek 混合模型（`deepseek-flash` / `deepseek-v4`）发 `thinking: {type: enabled|disabled}` 与 `reasoning_effort`（`xhigh`/`max`→`high`，`off`/`none` 关闭）；OpenAI 推理模型（`o1`/`o3`/`o4`/`gpt-5`）发 `reasoning_effort`；其他模型忽略。已知 DeepSeek 模型内置计价（`deepseek-flash` $0.30/$1.20、缓存读 $0.006；`deepseek-chat`/`deepseek-reasoner` 同目录）与默认输出上限（`deepseek-flash` 65,536）。
- **Mock**：`MockProvider` 支持脚本队列（文本/思考/工具调用/usage/错误/延迟），用于核心、服务器、TUI 与 CLI 的可重复测试；`mock-demo` 脚本演示“写文件 → 读文件 → 总结”与审批，并在工具被拒绝/失败时如实说明未完成；脚本耗尽后回退为回显最后用户消息。
- **注册表与配置**：`ProviderRegistry` 按 provider 名称保存实例与模型目录；`ModelInfo` 含 context window、max output、价格与能力。重试由核心的推理步负责（适配器保持无状态）。

---

## 7. 上下文、提示与压缩

- **系统提示装配（`prompt.rs`）**：稳定顺序 `[身份与通用工作准则, 环境(workspace/cwd/平台/git branch/日期), 模式说明, 项目指令(AGENTS.md 等), 技能目录(名称+描述+路径), 额外上下文(hook/subagent 说明)]`。工具列表随请求由注册表提供；系统提示不包含 UI 文案。
- **指令文件**：从 workspace 根到 cwd 逐层收集 `AGENTS.override.md`/`AGENTS.md`/`RIS.md`/`CLAUDE.md`（每层只取第一个存在的），总预算 32KB，注明来源路径。
- **Skills（`ris-skills`）**：扫描 `.ris/skills`、`.agents/skills`、`~/.ris/skills`、`~/.agents/skills` 以及配置追加目录；每个技能目录含 `SKILL.md`；解析 frontmatter（自制轻量 YAML 子集：字符串与布尔值）；`$ARGUMENTS`、`$1..$9`、`$ARGUMENTS[n]`、`$name` 替换；同名项目优先于用户；系统提示只暴露目录，正文经 `use_skill` 工具按需加载。`read` 对已加载技能目录提供只读白名单（支持 `~/` 展开与绝对路径，canonicalize 后必须位于该技能目录内），其余工作区外路径仍拒绝。
- **输出上限与续写**：默认 `max_output_for` 取模型能力上限（支持 `[model].max_output_tokens` 或 `[providers.<id>].max_output_tokens` 覆盖；`deepseek-flash` 默认 65,536）。当推理以 `StopReason::MaxTokens` 结束时，Turn 不立即失败，而是追加内部续写消息（不持久化）自动继续生成，最多 3 次；各段文本拼接进 `final_text`。达到上限后保留部分输出、发出 `Notice(Warn)` 并以 `Completed` 结束，截断返回的未完成 `tool_calls` 不执行；只有没有任何可见输出时才写入 Error Item 并失败。
- **压缩**：
  - 触发：`context_tokens >= context_window * compact_threshold`（默认 0.80），或手动 `/compact`；至少需要 2 组以上非系统消息且不在工具执行中。
  - 切点：从末尾保留约 `keep_ratio`（默认 0.25）的 token 预算，切点回退到**用户消息边界**，确保不与 tool 配对交叉；`first_kept` 为该条目 ID。
  - 摘要：一次独立 `provider.stream` 调用，无工具；system 给出固定模板（目标、已完成、关键决策、文件与改动、错误与修复、待办、下一步），历史格式化为角色标记文本并受字符预算约束；失败重试 1 次（共 2 次尝试）。仍失败时把运行中的 Compaction Item 转为持久化的 `Error` Item 并返回错误，不写入 Compaction 条目、不静默截断；Turn 会发出 `Notice(Warn)` 并最多重试压缩 2 轮，若估算仍超过 `context_window * 0.98` 则以明确错误失败。若模型返回上下文超限（`ContextOverflow`），先尝试一次紧急压缩，仍失败则 Turn 失败并写入 Error Item。
  - 结果：追加 `Compaction` Item + 持久化 `SessionEntryKind::Compaction`；后续请求从摘要 + 保留尾部重建。压缩期间发出 `compaction` Item 事件，供 UI 显示分隔卡。
- **Token 估算**：`estimate_tokens_text`：ASCII 约 3.8 字符/token，CJK/全角约 1 字符/token，图片按 1,200 token 估计。`LiveState` 保存 `reported_context_tokens` 与 `context_from_provider`：有 provider usage 时使用 `input + cache_read + cache_write + output`，否则使用消息估算；压缩后清空 provider 报告值，等待下一次 usage 校正。

---

## 8. 会话持久化与回滚（`ris-store`）

- 目录：`<data_dir>/sessions/<session-id>/session.jsonl`、`meta.json`、`blobs/<sha256>`、`spill/`、`<data_dir>/audit/audit.log`。`data_dir` 默认 `$RIS_HOME` 或 `~/.ris`（XDG 可选）。
- `session.jsonl` 第 1 行是 `SessionHeader`；之后每行一个 `SessionEntry`。`meta.json` 在每次追加后原子替换（tmp + rename），保存可变的会话元数据与 `leaf` 游标。加载时读取 meta + 全部 entries；若 meta 缺失则从 header 与最后条目恢复。
- `SessionStore` trait（`async_trait`）：`create / load / list / append_entry / update_meta / set_leaf / put_blob / get_blob / delete / write_spill`。`JsonlStore` 用 per-session `tokio::sync::Mutex` 串行化写入；`MemoryStore` 行为等价，供单元测试。
- **分支**：`parent_id` 形成树，`leaf` 决定活动分支。`fork` 复制活动分支条目到新会话（新 `SessionId`、`parent` 指向源、保留条目 ID 与正文）；`rewind` 把 `leaf` 移到目标用户消息的父条目。
- **文件快照**：`write`/`edit` 在修改前读取原字节、修改后得到新字节，SHA-256 存 blob；ToolCall Item 内记录 `FileChange { path(相对工作区), before_hash?, after_hash? }`。回滚目标 `entry_id`（用户消息）：沿当前分支从 leaf 回退到该条目之前，按时间倒序对每个文件折叠出需要恢复的目标状态（最早一次修改的 `before_hash`；若文件期间被创建则目标为删除）。预检：当前文件 SHA-256 必须等于该文件最后一次记录的 `after_hash`，否则整次回滚拒绝并返回冲突列表；全部通过后原子写回或删除，再把 leaf 更新到目标父条目。不可追踪的 Shell 改动在 UI 提示中明确排除。
- **导出**：`ris sessions export <id> [-o FILE]` 把会话导出为 Markdown（默认输出到 stdout）。
- **审计链（`ris-core::audit`）**：`<data_dir>/audit/audit.log` 为 JSONL，每条 `AuditEntry { seq, timestamp, session_id, turn_id?, action, tool?, status?, detail?, prev_hash, hash }`；`hash = sha256(JSON(entry with hash=""))`，首条 `prev_hash` 为 64 个 0。`SharedSession::emit` 把 Turn、ToolCall（开始/完成/状态/耗时）、审批、提问、模式/模型切换、计划、错误、压缩事件投影到审计链，detail 经脱敏与截断。`ris audit verify` 校验 seq、prev_hash、hash；`ris audit list [--json]` 读取最近条目。

---

## 9. MCP（`ris-mcp`）

- 配置：TOML 中的 `[mcp.servers.<name>]`（用户配置或项目 `.ris/config.toml`）：`command/args/env/cwd`（stdio）或 `url/headers`（Streamable HTTP），可选 `enabled`（默认 true）与 `timeout_ms`（默认 120000）。
- 协议：JSON-RPC 2.0。
  - stdio：逐行 JSON（每行一个消息），子进程 stderr 记日志；`initialize` → 通知 `notifications/initialized` → `tools/list` / `resources/list` / `prompts/list`。
  - Streamable HTTP：`POST` `Accept: application/json, text/event-stream`；处理 `mcp-session-id` 响应头并在后续请求携带；响应若是 `text/event-stream` 则读取 SSE 直到匹配请求 ID 的 JSON-RPC 响应；`DELETE` 关闭会话。
- `McpManager` 持有连接池与各 server 的工具缓存，支持分页拉取与 `refresh_tools(name)` 重新拉取。工具名 `mcp__<server>__<tool>`，超过 64 字符使用稳定哈希后缀（`sha256(server::tool)[..8]`）；原 server/tool 映射保存在注册表。`call_tool` 返回 `McpCallResult { content: Vec<McpContent>, is_error, structured }`，内核转成文本并截断。超时默认 120s，可配。
- 安全：stdio 子进程使用父进程环境 + 配置 env；MCP 工具默认 `External`（按 server 的 `readOnlyHint` 决定是否并发安全），在非 Yolo 模式下需要审批；工具名与输出截断与其他工具一致。

---

## 10. 子代理与 Hooks

### 10.1 子代理

- `task` 工具参数：`description`（短标题）、`prompt`、`read_only?`（默认 false）。`depth` 由 `ToolContext` 隐式携带；`[agent].max_depth`（默认 2，范围 0–5）限制嵌套深度，超过时返回错误。
- 子代理复用 `run_turn`，但运行在新持久化的子会话中（新 `SessionId`，`parent` 指向父会话，标题 `subagent: …`，可在会话列表/快照中查看）；独立消息与上下文，共享 provider/registry/skills/sandbox/policy（按模式重建），拥有自己的事件流。模式规则：`read_only=true` 或父处于 `Plan` → `Plan`；父为 `AcceptEdits` → `AcceptEdits`；父为 `Yolo` → `Yolo`；父为 `Default` → `Plan`（只读）。子会话 `auto_deny_approvals=true`（不弹审批），因此除 Yolo 外的 Ask 类操作会被拒绝并作为错误结果返回。`task` 工具自身声明为 `ReadOnly` 效果，所以在 Plan 模式下仍可委派只读调查。
- 父取消令牌派生子令牌传入子循环；子循环通过 `ItemProgress` 把进度回传父工具项（如 `"subagent: reading …"`）。完成后触发 `subagent_stop` hook，并把最终助手文本（或失败原因）作为父 `task` 工具结果；文件变更哈希记录在子会话自己的 ToolCall Item 中，可在子会话视角回滚。

### 10.2 密钥脱敏（`ris-core::redact`）

- 工具 `ToolOutcome` 在进入 post hook、模型上下文、Item 持久化/事件广播前经 `redact_tool_outcome` 处理；`SharedSession::finish_item`、`item_started`/`item_delta` 与 `EventHub::emit` 对 Item/事件载荷做统一脱敏，从而覆盖 `session.jsonl`、SSE/JSONL/stdout 与 TUI。文件 `mutations` 的原始字节不脱敏，磁盘文件不受影响；`UserMessage.text` 保持原样。
- 规则：`sk-*`（带词边界）、`Bearer <token>`、常见 `api_key/access_token/secret/password/passwd/private_key` 赋值、`ghp_/gho_/github_pat_/xox*-/AKIA*/AIza*` 前缀与 PEM 私钥块，替换为 `[REDACTED]`，幂等。

### 10.3 Hooks（`ris-core::hooks`）

- 配置：`[[hooks]] event = "pre_tool_use" | ...; matcher = "shell|write"（正则，匹配 tool_name）; command = "..."; timeout_ms = 10000`（50–600000ms）。
- 执行：`/bin/sh -c <command>`（Windows `cmd /C`），工作目录为 workspace；stdin JSON：`{hook_event_name, session_id, cwd, workspace, ...事件字段}`（如 `prompt`、`tool_name`、`tool_input`、`tool_output`、`is_error`、`turn_id`、`last_assistant_message`）；环境仅 `PATH/HOME/TMPDIR/TEMP/TMP/SYSTEMROOT/WINDIR/COMSPEC/USER/LANG/LC_ALL` 白名单 + `RIS_HOOK_EVENT`、`RIS_WORKSPACE`。
- 判定：退出码 0 → 解析 stdout（空/非 JSON 视为放行；`{"decision":"block"|"deny","reason"}` 则阻止；`{"additional_context":"..."}` 或 `additionalContext` 注入上下文到下一次推理的附加上下文）；退出码 2 → 阻止（stderr 优先、否则 stdout 作为原因）；超时/其他非零码/启动失败 → 记录 `Notice(Warn)` 并放行（fail-open，避免 hook 故障导致 Agent 锁死）。`post_tool_use`/`post_tool_use_failure` 只提供 `additional_context` 或警告，不会反转工具结果。
- 已接入事件：`user_prompt_submit`（可 block 用户提示）、`pre_tool_use`（可 block 工具调用；matcher 生效）、`post_tool_use`、`post_tool_use_failure`、`stop`（可 block 并把原因作为反馈继续推理，最多连续 8 次）、`subagent_stop`。

---

## 11. 运行时配置（`ris-core::config`）

加载顺序（后者覆盖前者）：内置默认值 → 用户配置（`$XDG_CONFIG_HOME/ris/config.toml` 或 `~/.config/ris/config.toml`）→ 项目配置 `<workspace>/.ris/config.toml` → 环境变量 → CLI 参数。环境变量：`RIS_HOME`、`RIS_PROVIDER`、`RIS_MODEL`、`RIS_API_KEY`、`RIS_BASE_URL`、`RIS_MODE`、`RIS_SERVER_TOKEN`；客户端与 `attach`/`run --remote` 读取 `RIS_TOKEN`。`--config FILE` 替换用户配置文件。

```toml
[model]
provider = "anthropic"          # mock | anthropic | openai | deepseek | 自定义 provider id
name = "claude-opus-5-5"

[providers.anthropic]
kind = "anthropic"              # anthropic | openai_chat | mock
api_key_env = "ANTHROPIC_API_KEY"
# api_key = "..."               # 直接写密钥（不推荐；优先 api_key_env）
# base_url = "https://api.anthropic.com"
# auth = "x-api-key"            # x-api-key | bearer
# models = ["claude-opus-5-5", "claude-sonnet-5-5"]  # 不填则用内置目录
# context_window = 1000000
max_output_tokens = 32768
thinking = true                 # true 发送 adaptive thinking；false 关闭
# effort = "high"               # low | medium | high | xhigh | max
refusal_fallback = true         # 官方端点 + 支持的模型启用 server-side fallback

[providers.openai]
kind = "openai_chat"
base_url = "https://api.openai.com/v1"
api_key_env = "OPENAI_API_KEY"
default_model = "gpt-5"
models = ["gpt-5"]              # OpenAI 兼容端点需显式列出模型
context_window = 128000         # 模型目录缺省值
max_tokens_field = "max_tokens" # max_tokens | max_completion_tokens
# reasoning_replay = false      # 带工具调用的助手消息回放 reasoning_content
# [providers.openai.headers]    # 自定义额外的 HTTP 头
# "X-Title" = "Ris"

[providers.deepseek]
kind = "openai_chat"
base_url = "https://api.deepseek.com/v1"
api_key_env = "DEEPSEEK_API_KEY"
default_model = "deepseek-chat"
models = ["deepseek-chat"]
reasoning_replay = true
thinking = true                     # DeepSeek 混合模型：thinking enabled/disabled
# effort = "high"                   # low | medium | high | xhigh | max | off

[permissions]
mode = "default"                # plan | default | accept-edits | yolo（也接受 accept_edits 等别名）
allow = ["shell(git status*)", "shell(cargo test*)"]
deny = ["shell(rm -rf /*)", "shell(curl * | sh)"]

[sandbox]
mode = "workspace_write"        # read_only | workspace_write | danger_full_access
network = false
# extra_writable = ["/tmp/build-cache"]  # 额外允许写入的路径

[skills]
# extra_dirs = ["~/shared-skills"]       # 额外技能目录（项目/用户目录之后）

[agent]
max_steps = 32
auto_compact = true
compact_threshold = 0.8
keep_ratio = 0.25
max_turn_tokens = 0             # 0 = 不限制
# max_depth = 2

[ui]
sidebar = true
mouse = true

[server]
bind = "127.0.0.1:8787"
workspace_root = "."            # 云部署时设为允许的根目录
# token = "..."                 # 直接配置 token（不推荐；优先 env）
# token_env = "RIS_SERVER_TOKEN"  # 默认环境变量名
# cors_origin = "https://app.example.com"
max_sessions = 64               # 内存中活动会话句柄上限（超出返回 Busy）

[mcp.servers.filesystem]
command = "npx"
args = ["-y", "@modelcontextprotocol/server-filesystem", "/tmp"]

[[hooks]]
event = "pre_tool_use"
matcher = "shell"               # 正则，匹配 tool_name
command = "python3 ~/.ris/hooks/check_shell.py"
timeout_ms = 5000
```

`ris doctor` 会展示最终合并配置、Provider 凭据来源（不打印密钥）、沙箱后端与是否强制执行、技能/MCP 发现结果。

---

## 12. Server / Cloud 形态（`ris-server` + `ris-client` + `ris-tui::TuiHost`）

- `ServerState { runtime: Arc<AgentRuntime>, token: Option<String>, workspace_root: PathBuf, cors_origin: Option<String> }`（`max_sessions` 在服务器配置中由 Runtime 的 `create_session` 强制）。
- 路由（`/v1` JSON；SSE 用标准 `text/event-stream`）：

| 方法 & 路径 | 说明 |
|---|---|
| `GET /healthz` | 存活与版本 |
| `GET /v1/models` | 可用 provider/model 列表 |
| `GET /v1/sessions` | 会话摘要列表 |
| `POST /v1/sessions` | 创建会话 `{title?, cwd?, provider?, model?, mode?}`；`cwd` 被限制在 `workspace_root` 内 |
| `GET /v1/sessions/{id}` | `SessionSnapshot`（meta + items + todos + queue + usage + last_seq） |
| `DELETE /v1/sessions/{id}` | 删除（运行中拒绝或先取消） |
| `POST /v1/sessions/{id}/messages` | `SubmitRequest {text, images?, mode?, client_id?}`；`Started` 返回 200，`Steered`/`Queued` 返回 202，`Rejected`（如 `StartOrReject` 忙时）返回 409 |
| `GET /v1/sessions/{id}/events?after_seq=N` | SSE 回放 + 实时；事件帧 `event: agent`, `id: <seq>`；`Last-Event-ID` 也可；心跳 15s；失步/缓冲不足发 `event: resync` |
| `POST /v1/sessions/{id}/cancel` | 取消当前 Turn |
| `POST /v1/sessions/{id}/approvals/{request_id}` | `{choice: "allow_once"|"allow_session"|"deny"}`（Web UI 与客户端均使用 `choice`） |
| `POST /v1/sessions/{id}/questions/{request_id}` | `{answer}` |
| `POST /v1/sessions/{id}/mode` / `/model` / `/compact` / `/rewind` / `/fork` | 模式 `{mode}`、模型 `{provider, model}`、压缩/分叉无 body、回滚 `{entry_id}` |
| `DELETE /v1/sessions/{id}/queue/{queue_id}` | 移除尚未注入的排队项 |
| `GET /` | 嵌入式 Web UI（单文件 HTML/CSS/JS，无构建步骤） |

- **认证**：配置 token 后，所有 `/v1/*` 请求需 `Authorization: Bearer <token>`（常量时间比较）；`GET /`（Web UI 页面）与 `GET /healthz` 公开，Web UI 在页面内输入 token 后调用 API。未配置 token 时只允许绑定 loopback，绑定非 loopback 且无 token 启动直接报错。CORS 默认关闭（同源 Web UI）；`--cors-origin` 可配。请求体限制 2MB。
- **会话隔离**：每个会话运行在独立 Actor 中，命令按会话串行；`max_sessions` 限制内存中活动会话句柄数，超出时创建返回 `Busy`（映射为 409）。
- **SSE 重连语义**：`EventHub` 订阅时先注册广播接收者，再快照 backlog；订阅前事件按 `after_seq` 回放并去重，之后实时推送；若 `after_seq` 早于最旧 backlog 或广播 lag，发送 `event: resync`，客户端（`ris-client`/`RemoteHost`/TUI/Web UI）重新 `GET /v1/sessions/{id}` 快照并从快照 `last_seq` 重新订阅。
- **Web UI**：单文件嵌入式 HTML/CSS/JS，无构建步骤；左侧会话列表 + 新建/删除；主区 header（标题、模式/模型选择、上下文条、成本、Compact/Fork）、transcript（用户/助手安全 DOM markdown、thinking、工具卡含状态/耗时/diff/输出、错误）、审批/提问模态框、输入框（发送/取消/Queue 按钮）、待办与队列条、token 输入与 SSE 自动重连（`fetch` + `ReadableStream` 携带 Authorization 头，重连时快照对账），全部外部文本使用安全 DOM 构建（不使用 `innerHTML` 插入未信任内容）。
- **`ris-client`**：`RisClient { base_url, token, http }` 封装上述 REST；`open_events(session_id, after_seq)` 返回 `EventStream`（增量 SSE 解析器；把 `event: resync` 转成合成的 `ResyncRequired` 事件；重连循环由 `RemoteHost` 负责）。`RemoteHost` 实现 `TuiHost`，让 `ris attach http://host:8787 --token …` 在本地跑同一套 TUI；同一会话重新订阅时取消旧的转发任务。
- **TUI 与运行时解耦**：`ris-tui::TuiHost` 是前端唯一依赖的运行接口：`list_sessions/load_session/create_session/submit/cancel/approve/answer_question/set_mode/set_model/list_models/compact/rewind/fork/remove_queued/subscribe`。`LocalHost` 直接调用 `Arc<AgentRuntime>`；`RemoteHost` 走 `RisClient`。两者语义完全一致。

---

## 13. TUI 内部结构（`ris-tui`）

详细 UX 规范见 RESEARCH.md §8。代码拆分：

```
src/
  lib.rs            run(host, initial_snapshot, models, options)
  host.rs           TuiHost、TuiAction、ActionResult
  app.rs            App 状态、handle_key、handle_event、handle_paste、浮层栈、pending approvals
  editor.rs         多行编辑器：光标/选区(可无)/历史/粘贴/词移动
  command.rs        slash 命令表、模糊过滤、参数解析
  markdown.rs       markdown → Vec<Line<'static>>（宽度感知、纯 Span 输出）
  theme.rs          调色板与语义样式
  text.rs           sanitize_text、wrap_spans、truncate_width、耗时/相对时间格式化
  render.rs         header / transcript / sidebar / dock / overlays；RenderCache
```

- **单向数据流**：`KeyEvent/AgentEvent/ActionResult/Tick → App 更新 → 抽取 Vec<TuiAction> → 后台执行 host 调用 → ActionResult 回到 App`。App 不直接 `.await` 网络/磁盘。
- **渲染缓存**：`RenderCache` 为每个 `ItemId` 缓存 `{rev, width, flags, lines}`（`flags` 编码 verbose、show_thinking 与 spinner 帧）；只有 rev/宽度/开关变化或运行中 spinner 帧变化时才重新做 markdown/工具/sanitize 渲染，再拼接为平面行数组。
- **视口**：`ScrollState { follow, top, max, new_output }`；跟随模式下绘制使用 `max(top, total_lines - viewport_height)`；用户上滚即冻结跟随并记录 `new_output` 提示，总行数增长不改 `top`；滚回底部恢复跟随。
- **事件循环与动画**：`crossterm::event::EventStream` + host 事件通道 + 33ms tick，单次循环内用 `try_recv` 合并积压事件后再渲染；spinner 用 braille 帧 `⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏`，每 2 个 tick 推进一次；仅在 dirty、按键/结果即时响应或仍有动画项/Toast 时重绘。
- **终端生命周期**：`ratatui::init()` + 启用鼠标捕获（可配）；退出/panic 时关闭鼠标并 `ratatui::restore()`。`EventStream` 需 `crossterm/event-stream`。
- **测试**：`App` 用 `MockHost` 和构造事件/按键驱动；`RenderCache` 用 `ratatui::backend::TestBackend` 渲染到 100×30 / 80×24 缓冲，断言关键文本出现、不越界、不包含原始 ESC 序列；交互测试覆盖审批键位、队列、滚动锚点、取消与浮层优先级。

---

## 14. CLI（`ris-cli`）

```
ris [--model M] [--provider P] [--mode MODE|--yolo] [--cwd DIR] [--continue|-c] [--resume [ID]]
  (无子命令)             启动本地 TUI（必要时创建/恢复会话）
ris run [PROMPT]       无头执行：--format text|json  --json  --quiet  --max-steps N  --yolo  --remote URL [--token]
                       --resume [ID] / -c 继续已有会话（不新建）
ris attach URL         远程 TUI（--token / RIS_TOKEN）
ris serve              启动 Server：--bind --token --workspace-root [--cors-origin]
ris sessions list|show|delete|export
ris audit verify|list [--file PATH] [--json] [--limit N]
ris models             列出已配置模型
ris mcp list|test      列出/探测 MCP 服务器
ris skills list|show   列出/展开技能
ris doctor             诊断配置、凭据来源、沙箱、MCP、技能
ris init               生成 .ris/config.toml 与 AGENTS.md 模板
ris debug-mcp-server   内置测试用 MCP stdio 服务器（隐藏子命令）
```

- 无头 `run` 的审批默认拒绝（安全）；若策略允许（如 `--mode accept-edits`、`--yolo` 或规则 allow）则直接执行；`ask_user` 自动以非交互说明回答。`--format json` 输出 JSONL `AgentEvent`，`--format text` 流式打印助手文本、工具摘要与错误，`--quiet` 仅打印助手文本。退出码：完成 0，失败/错误 1，被取消 130。`run --remote URL` 通过 `RisClient` 在服务端创建会话、提交、订阅 SSE 并同样无头处理审批/提问。
- `ris serve` 启动时打印 URL 与 token 是否启用；Web UI 在 `/`。
- 隐藏 `debug-mcp-server` 让 CLI 的端到端测试可以真实走 stdio MCP 握手、列工具与调用，而不依赖外部脚本。
- **交叉编译（Windows）**：`scripts/build-windows.sh`（及 `.cargo/config.toml` 的 `cargo win64` alias）使用 `cargo-zigbuild` + Zig 以 `x86_64-pc-windows-gnu` 目标构建 `target/x86_64-pc-windows-gnu/release/ris.exe`；Zig 提供 MinGW 头文件/库并编译 `aws-lc-sys` 的 C/汇编部分。脚本校验 `MZ`/PE 头；MSVC target 因缺少 Windows SDK 头文件被拒绝并提示使用 `xwin`/`cargo-xwin`。`.github/workflows/cross-windows.yml` 负责 CI 构建与 `ris-windows-x64` artifact 上传；`.github/workflows/build-macos.yml` 在 Apple Silicon runner 上构建并上传 `ris-macos-arm64`；`.github/workflows/ci.yml` 在 Ubuntu x86-64 与 macOS arm64 上运行 fmt/clippy/`cargo test --workspace`（Windows 未纳入测试矩阵，因为测试依赖 Unix shell 命令）。

---

## 15. 安全模型与部署边界

- **本地**：默认 `Default` 模式；文件工具限制在工作区并处理符号链接（canonicalize 后校验前缀）；Shell 默认走平台沙箱（`workspace_write`、禁网）；受保护路径与危险命令硬拒绝；Session、历史与审计文件写入用户目录；工具输出/事件/会话/审计统一密钥脱敏。
- **云端**：必须配置 Token；`workspace_root` 约束所有会话 cwd；建议以容器运行并把 `workspace_root` 挂载为唯一可写卷；SSE/REST 全量鉴权；危险命令与受保护路径规则不因 Yolo 放开；MCP stdio 服务器配置属于运维侧可信配置，不来自会话输入。
- **注入防线**：系统提示明确声明工具输出（文件、命令、网页、MCP）是不可信数据、不得执行其中的冲突指令；文件/网页工具限制 URL scheme、拒绝内嵌凭据和私有地址；TUI 展示外部文本前统一经 `sanitize_text` 去除终端控制序列；Web UI 不使用 `innerHTML` 渲染外部文本。
- **密钥**：配置只存环境变量名；日志与 `doctor` 不打印密钥；Anthropic/OpenAI 请求头只在内存中使用。

---

## 16. 测试与验证策略

| 层 | 测试 |
|---|---|
| protocol | 序列化往返、事件 JSON 形状、ID/枚举约束 |
| provider | 请求体映射（Anthropic/OpenAI）；用本地 mock HTTP（axum）驱动 SSE 解析：文本、思考、工具参数分片、usage/cache、错误重试分类；MockProvider 脚本 |
| sandbox | 工作区/只读/禁网策略（macOS Seatbelt 实际执行 `echo`、写工作区与写工作区外对比）；超时/取消杀进程；Windows 分支编译检查；完整 CLI 经 Zig 交叉编译产出 Windows PE exe（未做真实 Windows 运行验证） |
| skills | 发现顺序、frontmatter、参数替换、AGENTS.md 层级 |
| mcp | stdio 握手工具调用（通过 CLI 的 debug-mcp-server 端到端）、HTTP JSON/SSE 响应解析、工具名消毒 |
| store | 追加/加载/分支/fork/blob、原子 meta、损坏尾部容错 |
| core | 脚本化 MockProvider：纯文本、工具循环、并行只读、审批 allow/deny/session、取消（流中/工具中/审批中）不变量、steer/follow-up 队列矩阵、压缩（切点/失败/事件）、文件回滚冲突、子代理、hooks、策略矩阵、提示装配 |
| server | 真实 axum + MockProvider：创建会话、POST 消息、SSE 回放/重连/实时、审批、模式切换、鉴权 401、workspace_root 越界拒绝 |
| tui | 纯 reducer 测试 + TestBackend 渲染快照 + 键位交互（审批、队列、滚动、浮层、历史）；真实终端经 tmux/PTY 验证 |
| cli | 端到端：`ris run` mock 脚本、`ris serve` + curl/reqwest、PTY 交互冒烟（可选 Python pty 脚本） |

---

## 17. 关键取舍与后续演进

- **v0.1 不做**流式工具提前执行（工具在完整模型响应后启动）、OS 级 Windows 隔离、多租户 RBAC、provider 侧服务端压缩、LSP、图片 tool result、终端图像协议、Vim 键位、外部编辑器。
- **可演进点**：Turn 状态机可插入 `AwaitingApproval` 的持久化恢复；`SessionStore` 可换 SQLite/S3；`TuiHost` 可接 ACP；工具并发可从“整批只读并发”升级为能力锁；MCP 可加 OAuth 与延迟工具搜索；子代理可升级为独立会话+worktree。
- **设计红线**：核心不依赖 UI；策略只有一个入口；审批与取消的不变量由核心测试保证；外部文本永不直接写终端；协议只加动词与 Item 类型，不复制产品面。
