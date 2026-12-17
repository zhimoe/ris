# Ris 实施计划

> 状态图例：`[ ]` 未开始，`[~]` 进行中，`[x]` 完成（含测试验证）。
> 验收原则：每一阶段必须 `cargo test` 通过后才进入下一阶段；涉及真实终端的里程碑用实际二进制验证。

## 里程碑总览

| 阶段 | 交付 | 依赖 | 状态 |
|---|---|---|---|
| **P0 调研与设计** | `RESEARCH.md` / `ARCHITECTURE.md` / `PLAN.md` | — | [x] |
| **P1 领域协议与模型接入** | `ris-protocol`、`ris-provider`（Anthropic、OpenAI Chat、Mock） | P0 | [x] |
| **P2 能力底座** | `ris-sandbox`、`ris-skills`、`ris-store`、`ris-mcp` | P1 | [x] |
| **P3 核心运行时** | `ris-core`：配置、策略、工具、上下文、Turn、Actor、回滚、Hooks、子代理 | P2 | [x] |
| **P4 终端体验** | `ris-tui`（ratatui）与 `ris-cli` 本地模式、无头 `run` | P3 | [x] |
| **P5 云与 Web** | `ris-server`（REST+SSE+Web UI）、`ris-client`、`ris attach` | P4 | [x] |
| **P6 端到端验证与打磨** | 全量测试、真实二进制冒烟、README、文档校准 | P5 | [x] |

---

## P1 领域协议与模型接入

**`ris-protocol`**
- [x] ID 类型（Session/Turn/Item/Entry/Request/Call）、`Message/ContentBlock`、`ToolSpec/ToolOutput/ToolPresentation`、`Usage/ModelInfo/StopReason`。
- [x] `Item/ItemKind/ItemStatus`、`SessionEntry/SessionEntryKind`、`SessionMeta/SessionSnapshot/SessionSummary`、`QueuedInput/QueueState`。
- [x] `AgentEvent/EventPayload`（含 flatten 的 JSON 形状）、`SubmitMode/SubmitRequest/SubmitOutcome`、`ApprovalRequest/ApprovalDecision`、`QuestionRequest/QuestionResponse`。
- [x] 序列化往返单测；JSON 形状快照测试（`type` 标签稳定）。
- **验收**：事件与快照可 JSON 往返；`seq` 等字段命名与 Web/TUI 约定一致。

**`ris-provider`**
- [x] `ModelProvider` trait、`StreamEvent`、`ProviderError`（可重试/上下文超限分类）、`ProviderRegistry`。
- [x] Anthropic Messages 适配器：请求映射（system/tools/thinking/tool_result/缓存断点/新版模型不发采样参数/refusal fallback 开关）、SSE 解析、usage/cache、停止原因、错误映射。
- [x] OpenAI Chat 适配器：兼容文本/图片/tool_calls/reasoning_content、usage 缓存扣减、流式 JSON 严格解析、`[DONE]`、错误映射。
- [x] Mock 适配器：脚本队列（文本/思考/工具/错误/usage）、默认回显；`mock-demo` 脚本。
- [x] 本地 mock HTTP 服务集成测试 SSE 解析（Anthropic + OpenAI 各覆盖流式文本+工具+usage）；请求体单测。
- **验收**：`cargo test -p ris-protocol -p ris-provider` 全绿；不依赖真实 API Key。

## P2 能力底座

**`ris-sandbox`**
- [x] `SandboxMode/NetworkPolicy/SandboxPolicy/ExecRequest/ExecOutput/SandboxInfo`。
- [x] Host、macOS Seatbelt（SQLite/文件写/网络策略）、Linux bwrap（检测降级）、Windows 简化实现（清洗环境/超时/进程树终止，声明 enforced=false）。
- [x] 超时/取消/输出上限/进程组终止；策略生成单测；macOS 实际执行测试（工作区内写成功、区外写失败/只读失败、禁网）。
- **验收**：本机 macOS 上真实 `sandbox-exec` 测试通过。

**`ris-skills`**
- [x] `SKILL.md` 发现（项目/用户/额外目录，项目优先）、frontmatter（name/description/可选 allowed-tools 等）、`use_skill` 参数替换（`$ARGUMENTS`、`$1`、`$ARGUMENTS[n]`、`$name`）、资源列表。
- [x] 指令文件层级发现（`AGENTS.override.md/AGENTS.md/RIS.md/CLAUDE.md`，根→cwd，预算）。
- **验收**：临时目录夹具测试发现顺序、参数展开、预算截断。

**`ris-store`**
- [x] `SessionStore` trait + `JsonlStore` + `MemoryStore`。
- [x] Header/Entry JSONL、原子 `meta.json`、leaf 游标、blob 存取、spill 文件、删除、列表摘要、损坏尾行容错。
- **验收**：追加后重新加载一致；fork/leaf 改变不影响已写条目；blob 内容寻址校验。

**`ris-mcp`**
- [x] stdio JSON-RPC 客户端（逐行、握手、tools/list、tools/call、resources/prompts、超时、stderr 日志、进程清理）。
- [x] Streamable HTTP 客户端（session id、JSON/SSE 响应解析）。
- [x] `McpManager` 连接池、工具名消毒（≤64 + 哈希后缀）、刷新；配置结构。
- [x] 集成测试：用 Node 或测试夹具脚本驱动 stdio 握手与调用；HTTP 路由测试。
- **验收**：`McpManager::connect_all` 后能列出并调用 mock 工具。

## P3 核心运行时（`ris-core`）

**配置与策略**
- [x] `Config` TOML 合并（默认→用户→项目→env→CLI 覆盖）、路径解析、Provider 构建（含凭据来源显示）。
- [x] `PolicyEngine`：四模式矩阵、allow/deny glob 规则、受保护路径、工作区边界、危险命令、会话精确授权、结构化 `PermissionProvenance`。
- **验收**：表驱动策略测试覆盖全部模式 × 效果 × 规则优先级。

**工具系统**
- [x] `Tool`/`ToolRegistry`/`ToolContext`/`ToolOutcome`/`ToolPresentation`、参数反序列化错误转为模型可纠正错误。
- [x] `read/ls/glob/grep`（工作区限制、ignore、上限与续读/截断提示）。
- [x] `write/edit`（原子写、精确匹配、diff 预计算、blob 快照、符号链接防护）。
- [x] `shell`（沙箱、超时、头尾截断、spill、取消杀进程组）、`web_fetch`（HTTP GET + 文本化 + SSRF 基础限制）。
- [x] `update_plan`、`use_skill`、`task`（子代理）、MCP 包装工具。
- **验收**：每类工具有单测（临时工作区）；输出上限与 diff 有断言。

**运行时**
- [x] `AgentRuntime`：会话创建/加载/列表/删除、`SessionHandle` 命令 API、`EventHub`（seq/backlog/广播/订阅重放）。
- [x] `SessionActor`：单一 Submit 决策矩阵、steer/followup 队列与 `queue_updated`、取消、会话授权、模式/模型切换、snapshot。
- [x] Turn 引擎：显式状态循环、流式 Item 事件、重试、工具批次（只读并发/其余串行）、确定性持久化顺序、取消不变量（部分文本 + 合成错误结果）、最大步数/预算、Hooks 调用点。
- [x] 上下文：entries→messages 重建（含 compaction）、提示装配、token 估算、自动/手动压缩（结构化摘要、切点保护、失败不静默截断）。
- [x] 回滚：文件目标折叠、哈希预检、原子恢复与 leaf 更新；沙箱排除声明。
- [x] 子代理循环（只读/继承、深度限制、进度事件、取消传播）。
- [x] 损坏会话修复（未配对 tool_use 合成结果）。
- **验收（脚本化 MockProvider 测试）**：
  - 纯文本回合；工具循环（write→read→answer）；只读工具并发且结果有序；
  - 审批 AllowOnce/AllowSession/Deny 与 provenance；Yolo 仍拒绝受保护路径；
  - 流中取消保留部分文本、工具中取消杀进程并合成结果；审批中取消；
  - 空闲/运行中/取消中 × 三种 `SubmitMode` 的决策矩阵与队列 revision；
  - Steer 在步边界注入并继续推理；FollowUp 仅成功后自动消费；
  - 压缩触发、`first_kept` 配对完整、摘要失败不产生 Compaction 条目、手动 `/compact`；
  - 回滚成功与冲突拒绝；fork；hooks block/context/stop；子代理只读；
  - 会话重载后 items 与上下文一致。

## P4 TUI 与 CLI

**`ris-tui`**
- [x] `TuiHost` trait、`TuiAction/ActionResult`、异步 host 动作桥。
- [x] `App` reducer：会话快照、事件投影（item start/delta/complete、queue、usage、plan、审批、问题、通知）、浮层栈与延迟审批 FIFO、toast、spinner。
- [x] `Editor`：多行、光标移动、粘贴、历史（文件持久化）、Ctrl+R 搜索、slash 补全。
- [x] 渲染：Aurora 主题；header、transcript（user/assistant markdown/thinking/tool 卡/diff/compaction/error）、sidebar、dock（queue/todo/activity/input/hint）；空状态；全部浮层（审批、命令面板、会话、模型、rewind、队列、历史、帮助）。
- [x] `text.rs`：控制序列清洗、宽度感知换行、截断、耗时/相对时间；`RenderCache` 按 item rev/width/开关缓存。
- [x] 真实事件循环：crossterm EventStream + host 事件通道 + 33ms tick；协议恢复；鼠标捕获与退出清理。
- [x] 测试：reducer 键位/事件、TestBackend 关键帧断言（用户/流式/工具/diff/审批/侧栏/队列/帮助）、80×24 不越界。
- **验收**：`cargo test -p ris-tui` 全绿；PTY 中可启动、输入、接收 mock-demo 流、审批、滚动、退出。

**`ris-cli`**
- [x] clap 全局与子命令；配置加载与 Provider 组装（含 mock/mock-demo）。
- [x] `ris` TUI 启动（`-c/--resume/--session`、初始 prompt）；
- [x] `ris run`（text/json 流式输出、stdin 输入、审批默认拒绝、退出码）；
- [x] `sessions list/show/delete/export`、`models`、`mcp list/test`、`skills list/show`、`doctor`、`init`、`debug-mcp-server`。
- [x] `LocalHost` 实现 TuiHost（订阅转发、所有命令）。
- **验收**：`ris run --provider mock "hello"` 输出文本且退出 0；`ris run --provider mock-demo --mode yolo` 写文件并完成；`ris doctor` 可读输出。

## P5 Server / Client / Web

**`ris-server`**
- [x] `ServerState`、鉴权中间件（loopback 无 token 允许；非 loopback 无 token 拒绝启动）、CORS 可选、请求体限制。
- [x] 全部 `/v1` 路由与错误码映射（Busy 409、NotFound 404、BadRequest 400、Unauthorized 401）。
- [x] SSE：预订阅 + backlog 回放 + 去重 + 心跳 + `resync_required` + `Last-Event-ID`。
- [x] 嵌入式 Web UI：会话侧栏、transcript、工具卡、审批操作、模型/模式切换、上下文条、队列提示、鉴权 token 输入、SSE 自动重连与快照对账。
- [x] 测试：鉴权、workspace_root 越界、创建会话、消息 → SSE → 审批 → 完成、事件回放、重连 gap、模型/模式切换。
- **验收**：`cargo test -p ris-server` 全绿；实际启动后浏览器/curl 可用。

**`ris-client` 与远程 TUI**
- [x] `RisClient` REST 方法 + SSE 流解析（增量帧、重连、错误）。
- [x] `RemoteHost` 实现 `TuiHost`；`ris attach URL`。
- [x] `ris run --remote URL`。
- **验收**：启动本地 server（mock provider），通过 client 走完创建→发送→事件→审批→快照流程；TUI attach 可交互。

## P6 验证与文档

- [x] `cargo fmt --check`、`cargo clippy --workspace --all-targets`（无错误）。
- [x] `cargo test --workspace` 全绿。
- [x] 真实二进制端到端脚本：`ris run`（mock/mock-demo）、`ris serve` + curl SSE + Web UI 资源获取、`ris attach`/PTY 冒烟、`ris mcp test`。
- [x] README（中文）：安装、配置、CLI/TUI 用法、Server/Cloud 部署、MCP/Skills/Hooks、架构图、限制。
- [x] 更新 PLAN 状态与 ARCHITECTURE 中与实现不一致的细节。
- [x] 全量代码复查一次：安全边界、取消配对、滚动缓存、SSE 去重。

---

## 风险与缓解

| 风险 | 缓解 |
|---|---|
| 范围过大导致半成品 | 按 crate 自底向上，每层测试通过再上移；先打通 Mock 全链路，再接真实 Provider |
| TUI 渲染卡顿/滚动错位 | 单 Item 行缓存 + 平面行数组；视口只渲染可见行；scroll_top 直接计算；TestBackend 回归 |
| 流式/取消产生非法 tool 配对 | 上下文重建唯一入口 + 加载修复 + 取消合成结果 + 表驱动核心测试 |
| SSE 重连漏事件/重复 | 先订阅后读 backlog + seq 去重 + gap 发 resync_required + 集成测试 |
| 真实 API 无凭据无法联测 | Mock HTTP 服务器验证 wire 解析；MockProvider 验证运行时；真实 Provider 请求体做单测快照 |
| 跨平台编译 | Windows/Linux 分支用 `cfg` 隔离；`cargo check --target` 可选验证（本机无交叉链接器时只做语法隔离） |
