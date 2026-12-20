# Ris 调研报告：从七个 Agent Harness 中提炼架构与 TUI 语法

> 调研日期：2026-12-17。目标不是复刻某一个产品，而是回答三个问题：
> 1. 一个同时服务**终端里的程序员**与**云端 Web 业务**的 Rust Agent Runtime，最小而完整的核心契约是什么？
> 2. 工具、沙箱、审批、MCP、Skills、会话与上下文，各自应该放在哪一层、依赖谁？
> 3. 终端界面怎样把流式推理、工具调用、审批和排队讲清楚，同时不闪烁、不丢滚动位置、不被工具输出注入控制序列？

本报告基于对以下源码的**直接阅读**，而不是官方文档摘要。所有路径均相对于对应仓库根目录。

## 0. 调研快照与证据范围

| 对象 | 源码位置 | 快照 | 备注 |
|---|---|---|---|
| **pi** | `/Users/zhimoe/code/.tmp/agent-research/pi` | `8a4785a`（2026-12-17） | TypeScript：`agent` / `ai` / `tui` / `coding-agent` 等包 |
| **goose + oi-kit** | `/Users/zhimoe/code/.tmp/agent-research/goose` | `15bc94d`（2026-12-17） | Rust：`oi-kit-agent`、`oi-kit-context-management`、`oi-kit-providers`、`goose`、`goose-cli` |
| **codex-rs** | `/Users/zhimoe/code/.tmp/mote-research/codex/codex-rs` | `9b107f26`（2026-12-17） | Rust workspace：`protocol`、`core`、`app-server`、`tools`、`tui`、`sandboxing` 等 |
| **niya** | `/Users/zhimoe/code/niya` | `776441e` | Nim：`src/niya/{tui,viewport,agent,turn_runner,session,rewind,subagents,hooks}.nim` |
| **mote** | `/Users/zhimoe/code/mote` | `ed3a2c5` | Go：`internal/core/{engine,runtime}`、`internal/security`、`internal/store`、`internal/transport/tui` |
| **agy** | 本机二进制与 changelog 逆向笔记 `~/code/.tmp/mote-research/notes/agy.md` | — | 结论置信度中；仅采纳交互模式与双模型角色等有证据部分 |
| **Claude Code** | 反编译源码 `/Users/zhimoe/code/cc-src` 与笔记 `~/code/.tmp/mote-research/notes/claude-code.md` | v2.1.87 | 只采纳交互/恢复模式；不复制其单体实现 |

---

## 1. 七个参照系，七条路线

| 项目 | 核心抽象 | 最大优点 | 最该警惕的代价 |
|---|---|---|---|
| **pi** | `Agent` 回调式循环 + 转录里的 system 消息补丁 + 追加式 JSONL 会话树 | 内核极小；UI/Provider/会话完全解耦；流式 Tool Call 与队列语义清晰；会话可精确重放 | 权限与沙箱不在内核；扩展/UI 逻辑极重（`interactive-mode.ts` 约 7.5k 行）；事件触发即重绘 |
| **goose / oi-kit** | `StateMachine` + 有序 `Operation` 流水线 + 持久化消息即状态 | 把审批、压缩、子代理、重试、Steer 全部建模成可恢复操作；工具租约与上下文管理成熟 | 字符串化 `OperationNotes`、隐式顺序依赖、每步重载全量会话、双份压缩/派发路径 |
| **codex-rs** | Thread → Turn → Item，app-server 协议，TUI/exec 都是客户端 | 生命周期与事件不变量最完整；多客户端订阅、重连、审批恢复；单一工具策略管线；TUI 单元模型清晰 | 177 个 crate、约 270 万行 Rust；协议与特性开关爆炸；多套安全裁决器叠床架屋 |
| **niya** | 追加式 Pi JSONL + 文件快照 + 重写日志 + 后台 turn worker | 文件级 rewind 与崩溃恢复设计扎实；TUI 对 ANSI 注入、帧率、滚动锚点有真实修复经验 | `tui.nim` 近 4.5k 行且 slash 分发集中；前后端各自桥接交互；队列不可编辑 |
| **mote** | 分层 Go 内核 + 单一事件流 + 多传输（TUI/HTTP/SSE/ACP/RPC） | 依赖守卫、安全 choke point、SQLite 会话分支、云/Web 多传输意识 | 忙时提交语义分散在传输层；TUI 整屏重绘；压缩失败静默本地截断 |
| **agy** | 单 Go 二进制 + Web Hub/Remote；Planner/Executor 角色交接 | 可编辑队列 / Send Now、双屏 transcript、外置编辑器、会话分组 | 功能无节制扩张与命名漂移，交互一致性被稀释 |
| **Claude Code** | 显式 `State + transition` 循环 + 分层压缩 + 权限管线 | 失败恢复不变量、流式工具、队列优先级（now/next/later）、模态优先级 | 巨型单文件、全局可变状态、强 Provider 绑定、多压缩栈并存 |

**共同收敛出的结论**：强 Agent 的差距不在“多一个工具”，而在**契约**：会话与事件的领域模型、唯一的输入提交决策点、可恢复的审批/取消语义、上下文不变量、以及前端只消费投影而不参与决策。

---

## 2. 核心循环与状态模型

### 2.1 观察

- **pi** 把循环压缩成 `agent_start → turn_start → stream → tool execution → turn_end → agent_end`（`packages/agent/src/agent-loop.ts`）。`steer()` 在当前 assistant 轮及其工具结束后注入；`followUp()` 只在“否则就会停下”时消费。工具默认并发，但只要批次里有一个非并发安全工具，整批退化为串行；工具结果消息按 assistant 源顺序落库，即使完成顺序不同。
- **oi-kit** 的 `StateMachine` 每次从存储重载会话，按固定顺序扫描 `Operation`，第一个 `Applied` 的步骤胜出，返回声明式 `Effect`（`crates/oi-kit-agent/src/{machine.rs,operation.rs}`）。审批、压缩、steer、子代理都是“消息状态的一部分”，因此天然可恢复；代价是顺序隐式且每步重载。
- **codex-rs** 的 `Session` 常驻，每次采样前构造一个 `StepContext` 快照（模型、提示、可见工具、策略），把输入准入集中到 `turn_input.rs`，把工具调用结果通过 `FuturesOrdered` 按调用顺序写回历史（`core/src/session/turn.rs`）。工具并发由能力声明控制（只读持读锁，写持写锁）。
- **niya** 用后台 `turn_runner` 线程运行一轮，把 `AgentEvent` 与交互回调（审批/提问）桥接给 TUI；steer 只允许在工具批次之后注入，绝不在 `tool_use` 与 `tool_result` 之间插入。
- **Claude Code** 显式区分 `State` 与 `transition`，把失败恢复路径（压缩、超长续写、无效工具参数重试、取消）写成可测试的迁移；取消时保留已生成的半截文本并为未执行的调用合成 `tool_result`。

### 2.2 对 Ris 的取舍

1. **采用 Thread(Session) → Turn → Item 作为唯一领域模型**（codex 经验）。Turn 是一次被准入的执行；Item 是 UI 与协议的最小记录单元（用户消息、助手消息、推理、工具调用、压缩标记、错误），带稳定 ID 与显式生命周期。
2. **生命周期事件不可变且分三段**：`ItemStarted`（完整初始对象）→`ItemDelta`（仅文本/推理增量，可丢弃）→`ItemCompleted`（权威终态）。历史重建永远只依赖 Completed/持久化记录，不依赖拼 delta。
3. **显式 Turn 状态机**（Claude 经验、但用 Rust 枚举强制）：`Preparing → Inferring → ExecutingTools → (Inferring | Finalizing) → Done`；失败与取消有明确终态。操作不是散落在 `continue` 里的匿名分支。
4. **Steer 与 FollowUp 分离**（pi/niya/mote 一致）：Steer 只在步边界（工具结果全部落库后、下一次模型请求前）注入；模型若直接结束但有未消费 Steer，则继续下一轮推理而不是结束。FollowUp 仅在成功结束当前 Turn 后自动消费；失败/取消保留队列。两类队列分别建模、分别事件。
5. **不采用 oi-kit 的“每步重载全量会话”**：Actor 持有内存会话，每条 Completed 记录立即追加持久化；加载时只做一次路径重建与未配对工具调用修复。

---

## 3. 协议与多前端

### 3.1 观察

- codex 把 `protocol`（内部事件）与 `app-server-protocol`（外部 JSON-RPC）分开；TUI、exec 都通过 app-server 客户端访问核心，嵌入模式也走同一套语义。线程订阅区分 Owned/Observed；重连以快照+回放对账，客户端在历史确认前不自动重发不确定输入。
- mote 用一套 `protocol.Event` 同时喂 TUI/headless/ACP/HTTP/SSE/WS，并有 512 事件环 + 128 队列用于重连；但 TUI/headless 绕过回放、各传输层自行判忙，造成语义漂移（其演进计划 M1/M6 正在修）。
- niya 的 `session_ops.nim` + `runtime_factory.nim` 让 TUI 之外的 ACP/HTTP/SDK 复用运行时；`turn_runner` 隔离阻塞 I/O。

### 3.2 对 Ris 的取舍

- **一个 `AgentRuntime` + 每会话一个 Actor**，所有入口（本地 TUI、headless CLI、HTTP/SSE Server、Web UI、未来 ACP）共用同一组命令：`Submit / Steer / Cancel / Approve / Answer / Compact / Rewind / Fork / SetMode / SetModel`。
- **每个会话一条带单调 `seq` 的事件日志**：内存环形缓冲（默认 2048）+ `broadcast` 给实时订阅者。重连时先订阅、再回放 backlog 中 `seq > after_seq` 的事件，客户端按 `seq` 去重；缓冲已被覆盖则发 `resync_required`，客户端改拉快照。这同时服务 TUI、SSE 与测试。
- **不做上百个 RPC 方法**：命令面收敛为少量动词；事件采用 `Item` 生命周期加少量状态事件，未来扩展走 `Notice`/能力协商。避免 codex 的协议膨胀。
- **提交决策唯一化**：`SessionActor` 在自身信箱中判定 `Submitted → Started | Steered | Queued | Rejected` 并返回回执（含 `turn_id` / `queue_id`）；TUI、CLI、HTTP 只选择 `SubmitMode`。

---

## 4. 工具、权限、沙箱与审批

### 4.1 观察

- **codex**：`ToolExecutor` 分离模型规范与执行；每步构造 `ToolRouter`；`ToolOrchestrator` 是唯一策略管线（审批→沙箱→执行→拒绝分类→升级重试）；并发凭能力加读写锁；审批结果可记忆为会话/前缀规则。
- **oi-kit**：`ToolProvider` 统一返回 MCP `CallToolResult`；工具定义在整次推理期间必须稳定；`ExtensionLease` 是广告工具目录的快照，审批后执行时若配置已变仍按当时广告的租约执行，避免 TOCTOU。
- **mote**：`Engine.ExecuteToolGate` 是唯一 choke point：hook → 只读判定 → 策略 → 污点再审批 → 审批事件 → 审计 → 执行 → 脱敏 → 溢出落盘 → `<untrusted-data>` 包裹 → 后置 hook。PLAN 是硬只读边界；`yolo` 仍拦截受保护路径/凭据访问。
- **pi**：工具先串行 preflight（参数校验、hook），再并发执行；按文件规范路径串行化写操作；输出限制 2000 行/50KB，保留头部并给出续读提示，Bash 保留尾部并将全文溢出到临时文件；edit 在写入前计算并返回 diff。
- **niya**：shell 输出溢出到私有文件；子代理只读权限传播并剥离写工具；工具结果在发给模型时做污点包裹并转义闭合标签；凭据在所有外部文本与报告里脱敏。

### 4.2 对 Ris 的取舍

1. **工具契约**：`Tool { spec, permission(args), concurrency_safe(args), execute(args, ctx) }`。`ToolOutcome` 分离 `content`（给模型）、`presentation`（给 UI：kind/title/summary/diff/exit_code）与 `mutations`（给快照）。UI 方法绝不进入工具契约。
2. **一步一快照**：每次模型请求冻结 `StepSnapshot { model, system, tools, mode, policy }`；本轮工具调用只能解析快照中广告过的工具，执行用同一份快照。
3. **单一策略管线**：`hooks.pre_tool → 工具参数校验 → PolicyEngine（模式+allow/deny 规则+受保护路径+危险命令+会话授权）→ 审批 Broker → Sandbox 执行 → post_tool hook → 结果截断/脱敏 → 污点标记`。Hook 只能拒绝或升级审批，不能越过显式 deny。
4. **权限模式只保留四个**：`Plan`（硬只读）、`Default`（读自动，写/执行/网络/外部询问）、`AcceptEdits`（工作区写自动，其余询问）、`Yolo`（除硬拒绝外全部放行）。规则 `allow/deny`、会话级精确授权与结构化 provenance 让审批可解释。
5. **并发规则**：一批调用全部 `concurrency_safe`（只读）才并发；否则按顺序串行。结果按调用顺序写入持久化记录和模型历史。这是“足够好且不变量最少”的起点，能力锁留作后续优化。
6. **输出纪律**：读头部 + 续读提示；shell 保留尾部和全文溢出路径；写/改工具在落盘前生成 diff；所有输出有明确截断说明。单文件修改天然串行。
7. **沙箱**：`ris-sandbox` 只做进程隔离与资源约束：macOS Seatbelt（`sandbox-exec`）、Linux `bwrap`（不可用则降级并明确标注）、Windows 简化版（工作目录约束 + 清洗环境 + 超时/进程树终止，不做 OS 级文件隔离并在 `describe()` 中如实声明）、Host 直通。文件工具的工作区边界与符号链接逃逸由内核路径解析负责，不依赖 OS 沙箱。

---

## 5. 上下文与压缩

### 5.1 观察

- pi：在 `contextTokens > contextWindow - reserveTokens` 时触发（默认 reserve 16k、keep 20k）；信任最近一次有效 usage，尾部用估算补齐；切点回退到安全消息边界，不把 `tool_use` 与 `tool_result` 切开；结构化摘要包含文件操作，重复压缩使用“更新已有摘要”提示。
- niya：按 provider 上报 token 触发；保留预算随上报值缩放；预算内逐字携带用户消息；压缩保留 assistant 调用 + 工具结果成对。
- oi-kit：结构化摘要字段（用户意图、技术概念、文件、错误与修复、待办、当前工作、下一步），宽松反序列化并在失败时回退原文；不删除历史，只翻转 `agent_visible`；失败会 `abandon` 恢复。
- mote：明确把“压缩失败后静默写本地截断摘要”识别为缺陷，计划改为结构化摘要 + 熔断。

### 5.2 对 Ris 的取舍

- **Token 统计双轨**：provider 上报的 context tokens 为准；没有时用语言感知估算（CJK 每字约 1 token，ASCII 约 4 字节/token，代码略高）。展示层显示二者来源状态。
- **触发**：`estimated_or_reported > context_window * compact_threshold`（默认 0.80）或手动 `/compact`。硬上限前若压缩失败，返回明确错误而不是悄悄截断。
- **切点**：从尾部向前保留约 `keep_ratio`（默认 0.25）的完整消息组，切点只落在 message 边界，保证 assistant 的 `tool_use` 与后续 `tool_result` 不分离；steering/最近用户目标保留在摘要中。
- **摘要**：单独一次模型调用（不走工具），提示要求固定小节：目标、已完成、关键决策、文件与改动、错误与修复、待办与下一步；输出附在 `<conversation_summary>` 中并标为 checkpoint。失败最多重试一次，仍失败则本次不压缩并上报错误事件。
- **原始历史永不删除**：压缩以 `Compaction` 条目追加到会话；上下文重建 = 最新摘要 + `first_kept` 之后的条目。

---

## 6. 会话、分支与文件回滚

- pi 的会话是追加式 JSONL 树：条目 `id/parentId/type`，活动叶子决定上下文；`/tree` 移动叶子、`/fork` 复制路径、`/clone` 复制分支；system 消息补丁与压缩检查点都是普通条目。
- niya 的 rewind 最成熟：写/改工具返回前后字节，按 SHA-256 存入内容寻址 blob 与 `index.jsonl`；rewind 计算当前路径与目标路径的 LCA，折叠出每文件最终目标 blob；写前校验 `expectHash` 以保护用户后续修改；先写 journal，中途失败保留原分支游标并可按文件恢复。
- mote 的 store 把消息树、blob、快照事务、队列、事件游标、审计与 FTS 放在一起；rewind 先验证后整体回滚。

**Ris 方案**：`ris-store` 提供 `SessionStore` trait（`JsonlStore` 与 `MemoryStore`）。每个会话由 `<id>.jsonl`（头部 + `SessionEntry` 追加）与 `<id>.meta.json`（原子替换：标题、cwd、模型、模式、leaf、用量、todos）组成；文件内容按 SHA-256 存入 `<session>.blobs/`。写/改工具产生的 `FileChanges` 作为条目挂在路径上；rewind 只回退到用户消息之前，文件恢复使用内容寻址 blob 并在覆盖前校验当前文件哈希等于记录的 `after_hash`，全部预检通过才执行；冲突则拒绝并列出文件，绝不破坏用户后续修改。Shell/MCP 的副作用不纳入精确回滚，UI 文案明确说明。

---

## 7. 扩展机制：Skills、MCP、Hooks

- **Skills（pi / oi-kit / codex 共识）**：`SKILL.md` + frontmatter（name/description）；系统提示只放名称、描述、路径（渐进披露）；模型通过 `use_skill` 工具按需加载正文，或用户用 `/skill:name` 显式展开；支持 `$ARGUMENTS`、`$1`、`$ARGUMENTS[n]` 与命名参数替换；正文中的相对资源路径保持可读。指令文件按目录层级发现 `AGENTS.override.md → AGENTS.md → RIS.md → CLAUDE.md`，由近到远拼装并有大小预算。
- **MCP**：oi-kit/codex 都把 MCP 工具纳入统一策略管线，并强调长连接、`tools/list_changed`、工具名消毒与冲突后缀。Ris 实现 stdio 与 Streamable HTTP 两种传输、握手、`tools/list`、`tools/call`、`resources/list|read`、`prompts/list|get`；工具名规范化为 `mcp__<server>__<tool>`（≤64 字符，超长加哈希后缀）；MCP 工具默认 `External` 效果，需要审批；工具列表在会话步骤快照中冻结。全部工具仍走同一审批/截断/展示管线。
- **Hooks**：采用命令式 hook，事件为 `session_start / user_prompt_submit / pre_tool_use / post_tool_use / post_tool_use_failure / pre_compact / post_compact / stop / subagent_stop`。stdin 传 JSON（session/turn/tool/args/workspace），环境变量使用白名单而非整份继承；退出码 0 放行，2 拒绝（或输出 `{"decision":"block","reason":"..."}`），其他码视为 hook 失败（策略事件 fail-open 但记录 Notice）。`stop` hook 可阻止结束并注入反馈，最多连续 8 次。Hook 不能批准被策略拒绝的调用。

---

## 8. TUI 展示逻辑：把四家经验落成一套“语法”

### 8.1 四家拆解

**niya（Nim）**
- 布局：全屏 alt-screen；顶部/主体是带分段索引的 transcript（上限 20k 行，最旧裁剪时保持段索引一致），底部固定 dock（多行编辑 + 状态行 + 活动/排队条）。右侧预留一列避免终端自动换行；可选文件预览分栏/浮层。
- 展示：user 消息整行底色条；assistant markdown + 流式代码块增量渲染；thinking 行显示耗时 + 末行预览；只读工具按类别合并成一行摘要（“Explored 2 files, 1 search”），`Ctrl+O` 展开，shell 输出上限 40 行，diff 着色，错误首行常显。
- 交互：Enter 提交/steer，Alt+Enter/Ctrl+J 换行，FollowUp 键排队，Shift+Tab 切模式，Esc/Ctrl+C 取消，Ctrl+O 展开，Ctrl+L 重绘，Ctrl+R 持久历史增量搜索，Ctrl+G 外部编辑器，`/` 与 `@` 补全，`!shell`，大粘贴折叠为原子占位符。审批/提问复用可搜索选项组件，审批提供 once/session/deny。
- 稳定性：状态更新只标脏，≥17ms 帧间隔；滚轮合并；逐行差量 + 同步输出包裹；每行独立可绘制：只保留 SGR 与 OSC 8，去掉光标/清屏/模式指令，tab 展开，样式与链接在行尾关闭；滚动锚点独立于尾部更新。

**mote（Go）**
- 布局：body viewport / modal → 自动补全 → 状态行 → 实时步骤清单（todo，最多显示 7 条）→ 图片行 → 输入 → 底部快捷键。
- 展示：user `❯` 行；assistant markdown；thinking 行含耗时/活动摘要/预览；工具按类别合并为活动摘要（explored/ran/edited，含耗时与失败数），`Ctrl+O` 展开为带左竖线的块与 diff；`update_plan` 清单紧贴输入框上方。
- 交互：Enter 提交/steer、Tab 排队、`/` 菜单 + Tab 补全、`Ctrl+T` 思考、`Shift+Tab` 模式、`Ctrl+C` 取消/清空/双击退出、审批 modal 内 `y/a/n/f`（可带反馈拒绝）、picker 复用于 `/resume` `/rewind` `/search` `/agents`。

**Claude Code / agy（逆向笔记，中等置信度）**
- Claude：双屏（实时流 vs `Ctrl+O` 冻结 transcript 浏览）；`now/next/later` 队列优先级（`now` 会中断当前轮）；Esc 把可编辑队列弹回输入框；工具可按类型声明 `interruptBehavior`；审批组件按工具定制并支持 `Ctrl+E` 解释；部分助手文本在取消时落库并为未执行工具补合成结果；`Ctrl+G` 外置编辑器、粘贴占位符、Vim/组合键绑定。
- agy：底部提示符 + 状态行（上下文百分比/配额）；可编辑队列卡片带 “Send Now”；`Esc Esc` 进入 transcript 浏览，支持搜索、按用户消息跳转、复制、diff、把消息恢复到输入框；`/resume` 按工作区聚合。

**pi / codex 的工程实现**
- pi：组件返回定宽 ANSI 行，容器按子组件身份缓存行；帧调度按中位渲染耗时自适应 16–100ms 合并；助手消息的 markdown 按已完成块缓存；工具卡片随着参数流出现即创建并原地更新；展开状态全局记忆；队列提示显示在编辑器上方并支持“全部取回编辑”。
- codex：`ChatWidget` = 已提交 transcript 单元 + 一个可变活动单元；流式文本分“已稳定 markdown”和“可变尾部”，表格/未闭合代码块回退到可变区；连续只读工具合并成一个活动单元；审批选项由服务端可用决策生成；模态有延迟 FIFO，避免打断正在输入的界面；输入区把 queued / pending steer / rejected steer 分开显示。

### 8.2 Ris 的 TUI 语法（最终采纳）

**视觉系统（Aurora 主题，自绘整屏背景，不依赖终端配色）**
- 背景 `#0B0E14`，面板 `#111624`，用户块 `#151C2E`，浮层 `#141A29`，边框 `#2A3348`；主文字 `#E6EAF2`，弱文字 `#8C96AC`；主强调紫 `#A78BFA`，信息青 `#67E8F9`，成功绿 `#34D399`，警告琥珀 `#FBBF24`，错误玫红 `#FB7185`。Rust 代码/行内代码用青色，diff 用绿/红/青。

**布局**
```
┌ header: ✦ ris │ session title                                                    ┐
│ transcript (composer 渲染, 左侧 2 col gutter, 右侧可选 sidebar 30 col)               │
│   ▌ You                                                                    │
│   ✦ Ris                                                                  │
│   ✻ Thinking · 2.1s        (Ctrl+T 展开)                                  │
│   ✓ Read  src/main.rs · 120 lines · 0.2s   (Ctrl+O 展开输出)              │
│   ⠋ Shell  cargo test · 3.4s                                               │
│   ── Context compacted · 48.2k → 9.1k ──                                   │
│                                                                             │
│ [queued follow-ups strip: ⏳ 2 queued · last: "add tests"]                  │
│ [plan strip: ▣ Plan 2/5  ✓ scaffold  ◐ core  ○ tests]                      │
│ ⠋ Thinking · 12.3s                                      ctx 23% · 1.2k tok │
│ ╭─────────────────────────────────────────────────────────────────────────╮ │
│ │ Ask Ris…                                                              │ │
│ ╰─────────────────────────────────────────────────────────────────────────╯ │
│ Enter send · Tab queue · Ctrl+P commands · Ctrl+O details · F1 help        │
│ ● default · model · ~/project (main)          ctx 12% · ↑12k ↓3.4k tok │
└─────────────────────────────────────────────────────────────────────────────┘
```
- 底部统一 statusline（与 mote/jig 同构）：左侧 `● mode · model[:effort] · cwd (branch)`，右侧 `ctx N% · ↑in ↓out tok`（不显示成本），窄屏按 hint→用量→分支/长 cwd 顺序降级；header 只保留品牌与 session 标题。
- 宽 ≥ 104 列时显示右侧 sidebar（`Ctrl+B` 开关）：Session（id、cwd、branch）、Context 用量条、Plan 完整清单、Queue 列表、Modified files（来自 FileChanges/工具展示）。窄屏自动隐藏，信息在 statusline / strip 中降级显示。
- 空会话显示欢迎卡：品牌、cwd、模型、三个入门提示。

**消息与工具单元**
- **User**：`#151C2E` 背景块，紫色左竖条 `▌`，标签 `You` 弱化；文本按宽度换行，保留换行；图片显示 `[image: mime]` 占位（本期不做终端图像协议）。
- **Ris**：紫色 `✦ Ris`，Markdown 渲染（标题、列表、引用、行内代码/粗体/斜体/链接文本、围栏代码块带 `│` 左边框与语言标签、简单表格），流式追加 `▍` 光标；完成后去掉。块级缓存按 item 版本 + 宽度失效。
- **Thinking**：默认单行 `✻ Thinking · 2.1s`，运行中末尾附最近一行摘要；`Ctrl+T` 展开为弱化斜体全文。签名/加密推理对用户不可见。
- **Tool Call**：一行卡片头，图标按 `ToolPresentation.kind`：`read ⌖`、`edit/write ✎`、`shell ❯`、`search ⌕`、`task ◈`、`fetch ↗`、`mcp ⬡`、`skill ✦`、`other ⚙`。状态 glyph：运行中 braille spinner（仅运行中的 item 每帧重渲染）、成功 `✓`、失败 `✗`、拒绝 `⊘`、取消 `○`、排队 `…`。折叠行包含工具名、摘要（路径/命令）、diff 统计 `+12 −3`、耗时；错误时折叠状态也追加首行错误。`Ctrl+O` 全局展开：参数摘要 + 输出（上限 400 行，附 `… +N lines`）/ diff 着色（`+`/`-`/`@@`/文件头）。
- **Compaction**：分隔线卡片，展开可见结构化摘要。
- **Error/Notice**：Error 为玫红块；Notice 以 2 秒 toast 出现在输入框上方（不污染 transcript，除非运行时写入 Item）。

**实时与滚动**
- 用户上滚后 `follow=false`：新 delta 不改变视口；header/右下显示 `↓ new output` 提示；滚回底部自动恢复跟随。Pager 键、`Shift+↑/↓`、鼠标滚轮都可用；触控板只接受精确纵向滚轮码，忽略横向码（niya 教训）。
- 帧调度：状态更新只标脏；事件循环以 33ms tick 合并流式更新；键盘输入/审批弹出可立即绘制；Ratatui 双缓冲负责终端差量 + 同步输出；所有外部文本在进入渲染缓存前经 `sanitize_text` 去除 C0/C1 控制字符与 CSI/OSC 序列、展开 tab；渲染只产生结构化的 `Span`，绝不向终端写回工具输出的转义字节。
- 流式期间对运行中的 item 重新渲染 markdown；已完成 item 缓存。滚动计算在包裹后的行上进行，宽字符用 `unicode-width`，绝不切半个宽字符。

**交互与键位（默认集）**

| 场景 | 键位 | 语义 |
|---|---|---|
| 输入框 | `Enter` | 空闲提交；运行中作为 Steer（步边界注入，且不会打断当前工具） |
| 输入框 | `Tab`（运行中） | 加入 FollowUp 队列，当前轮成功结束后自动执行 |
| 输入框 | `Shift+Enter` / `Ctrl+J` | 换行 |
| 任意 | `Esc` | 关闭浮层；无浮层且运行中则取消 Turn；空闲时清空 slash 菜单 |
| 任意 | `Ctrl+C` | 运行中取消；空闲有文本/浮层则清空/关闭；空闲空白时 1.5s 内双击退出 |
| 任意 | `Ctrl+P` | 命令面板（模糊过滤全部 slash 命令） |
| 任意 | `Shift+Tab` | 模式循环 Default → AcceptEdits → Plan → Yolo → Default（toast 说明） |
| 任意 | `Ctrl+O` / `Ctrl+T` / `Ctrl+B` / `F1` | 展开工具细节 / 展开思考 / 侧栏 / 帮助 |
| 浮层 | `↑↓` `Enter` `Esc`；审批 `1/2/3` 或 `y/s/n` | 选择/确认/关闭；审批：允许一次 / 本会话精确授权 / 拒绝 |
| 输入框 | `Ctrl+R` | 持久历史搜索浮层；`↑/↓` 在空输入时翻阅历史 |
| 浮层 | `/` 自动补全 | 输入 `/` 弹出命令列表，`↑↓` 选择，`Tab` 补全，`Enter` 执行 |

slash 命令：`/help`、`/new`、`/sessions`、`/model`、`/mode`、`/plan`、`/compact`、`/rewind`、`/fork`、`/queue`、`/status`、`/quit`。

**浮层优先级**
审批/提问浮层最高（收到请求若已有其他浮层则进入 FIFO 延迟队列，关闭当前浮层后立即弹出）；其次是用户打开的检测器（命令面板/会话/模型/回滚/队列/历史/帮助）；再次是 slash 补全。浮层渲染用 `Clear` + 居中浮层，不退出 alt-screen、不切回 cooked mode（避免 niya 的 suspend/resume 缓存问题），浮层关闭时保留底层 transcript 作为背景。

**取消不变量（UI 与内核共同保证）**
- 取消流式推理：保留已输出文本为部分助手消息（Item Completed 标 `partial`，状态字段由 `TurnCompleted=Cancelled` 说明）；未执行的 ToolUse 合成错误 `tool_result`（“Tool call cancelled by user”），会话永远不出现半截 `tool_use` 配对。
- 取消等待审批：关闭审批浮层，审批收到取消，工具项标 `Cancelled`。
- Steer 只在工具结果全部落库后注入；取消后未消费的 Steer 转为 FollowUp 队列，不丢失用户输入。

---

## 9. 明确要避开的反模式

| 反模式 | 出处 | Ris 的对策 |
|---|---|---|
| 传输层各自判忙 / 各自实现队列 | mote 现状 | Actor 内唯一 `Submit` 决策，所有前端只选模式 |
| 字符串化的隐藏操作状态、隐式步骤顺序 | oi-kit | 强类型 `SessionEntry` / `Item` + 显式 Turn 状态机 |
| 每步全量重载会话、每事件重绘全屏 | oi-kit / mote | Actor 持有内存态；TUI 缓存已完成单元，只重渲染活动项 |
| 协议/功能面爆炸 | codex、agy | 少量核心动词 + 通用 `Item`/`Notice`；高级能力以工具/技能形态出现 |
| 多套压缩、多套工具派发、多套安全裁决器 | codex / oi-kit | 单一 `compact_context`、单一策略管线、单一工具执行器 |
| 压缩失败静默退化为本地截断 | mote | 明确失败事件 + 熔断；绝不静默改写上下文 |
| 未转义的外部输出直接进终端 | niya（已修） | 渲染只产出结构化 Span；外部文本先清洗控制字符 |
| 未转义闭合标签的污点包裹 | mote | 对 `</untrusted-data>` 等做大小写不敏感转义 |
| 巨型 UI reducer / 巨型 key handler | Claude / niya / mote | `App` 拆分为状态、reducer、actions、render 模块；浮层与组件分文件 |
| 用 UI 回调绑定工具实现 | 多家 | `ToolPresentation` 纯数据；TUI 只按 kind 渲染 |
| 把 Provider 专属字段写进核心 | Claude / pi compat 泥潭 | 归一化为 `ContentBlock` / `StreamEvent`；兼容开关留在 adapter 配置 |

---

## 10. 证据索引（抽查路径）

- pi 循环与队列：`packages/agent/src/agent-loop.ts`、`agent.ts`；工具与输出：`packages/coding-agent/src/core/tools/{edit,bash,truncate}.ts`；TUI 调度：`packages/tui/src/tui.ts`、`tui-alt-screen.ts`、`coding-agent/src/modes/interactive/`。
- oi-kit：`crates/oi-kit-agent/src/{machine.rs,operation.rs,tool.rs,tool_approval.rs,steer.rs,tool_call_state.rs,compaction/mod.rs,mcp/lease.rs}`；上下文：`crates/oi-kit-context-management/src/{summarize.rs,structured.rs,model.rs}`。
- codex：`protocol/src/{items.rs,protocol.rs}`、`app-server-protocol/src/protocol/v2/{turn.rs,item.rs,notification.rs}`、`core/src/session/{turn.rs,turn_input.rs}`、`core/src/tools/{router.rs,orchestrator.rs,parallel.rs}`、`tui/src/chatwidget/`、`tui/src/bottom_pane/approval_overlay.rs`。
- niya：`src/niya/{tui.nim,viewport.nim,markdown.nim,terminal_io.nim,turn_runner.nim,agent.nim,file_snapshots.nim,rewind.nim,subagents.nim,hooks.nim,goal.nim}`；经验：`docs/lessons/{tui-rendering.md,runtime-defects.md}`。
- mote：`internal/core/engine/{gate.go,run.go}`、`internal/security/`、`internal/store/`、`internal/transport/tui/{tui.go,render.go,steps.go,ask_modal.go}`、`docs/plans/2026-12-17-harness-evolution.md`。
- agy / Claude Code：`~/code/.tmp/mote-research/notes/agy.md` §3、`claude-code.md` §2 与 `/Users/zhimoe/code/cc-src/claude-code-src/`。
