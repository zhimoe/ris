# Ris

**Ris** 是一个用 Rust 编写的 Agent Runtime + 编码/通用任务 CLI。它同时提供：

- **终端 TUI**（ratatui）：面向程序员日常开发的全屏交互体验 —— 流式 Markdown、可折叠思考与工具卡、diff 预览、审批模态框、计划清单、上下文与队列面板、会话切换/回滚/分叉。
- **无头 CLI**：`ris run` 支持文本流式或 JSONL 事件流输出，可用于脚本、CI 与自动化。
- **云端与 Web 服务**：同一个 Runtime 通过 `ris serve` 暴露 REST + SSE API 和零构建嵌入式 Web UI；`ris attach` / `ris run --remote` 让本地终端连接远程会话。
- **可扩展底座**：Provider 注册表（Anthropic / OpenAI 兼容 / Mock）、MCP（stdio 与 Streamable HTTP）、Skills、指令文件、Hooks、子代理、会话持久化与文件级回滚。

> 设计来源与调研笔记见 [docs/RESEARCH.md](docs/RESEARCH.md)，架构细节见 [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)，实施计划见 [docs/PLAN.md](docs/PLAN.md)。

---

## 目录

1. [核心特性](#核心特性)
2. [架构分层](#架构分层)
3. [快速开始](#快速开始)
4. [TUI 使用](#tui-使用)
5. [CLI 命令](#cli-命令)
6. [配置参考](#配置参考)
7. [Provider 接入](#provider-接入)
8. [Server、Web UI 与远程客户端](#serverweb-ui-与远程客户端)
9. [MCP、Skills、指令文件与 Hooks](#mcpskills指令文件与-hooks)
10. [权限、审批与沙箱](#权限审批与沙箱)
11. [运行时语义](#运行时语义)
12. [测试与验证](#测试与验证)
13. [已知限制与后续演进](#已知限制与后续演进)

---

## 核心特性

- **单一领域模型**：`Session → Turn → Item`；所有 UI（TUI / Web / CLI / 远程客户端）都消费同一份 `AgentEvent` 事件流和 `SessionSnapshot` 快照。
- **追加式会话树**：`session.jsonl` + 原子 `meta.json` + `leaf` 游标（区分合法空分支、旧版缺失游标与悬空游标）；支持分支、`fork`、按消息回滚对话与文件，损坏/截断历史被显式拒绝而非静默续写。
- **显式 Turn 状态机**：流式推理、工具批次、取消不变量、重试与退避、最大步数/Token 预算、压缩失败显式报错而非静默截断。
- **可控并发输入**：运行中输入可按 `StartOrSteer`（步边界注入）或 `StartOrQueue`（后续队列）处理；`StartOrReject` 保证 HTTP 忙时返回 409。
- **精确会话授权**：`AllowSession` 只放行本次调用的规范化签名，不会“一次允许整个 Shell”。
- **硬性安全边界**：Plan 只读边界、受保护路径、危险命令、显式 deny 规则在 Yolo 模式下仍然生效。
- **平台沙箱**：macOS Seatbelt（真实文件/网络隔离）、Linux bubblewrap（不可用时诚实降级并声明 `enforced=false`）、Windows 简化版（工作目录 + 清洗环境 + 超时 + 进程树终止，声明非 OS 隔离）。
- **上下文压缩**：接近阈值时生成结构化摘要检查点（目标/进度/决策/文件/错误/待办/下一步），保留最近用户消息边界；手动 `/compact` 同样可用。
- **文件回滚**：`write`/`edit` 记录修改前后内容哈希（内容寻址 blob）；回滚折叠同一路径的多次修改并以最新 `after_hash` 校验当前文件，预检/应用均以工作区为锚点逐级 `openat`（`O_NOFOLLOW`），拒绝中间目录或文件链接逃逸；文件写入与元数据游标作为一个提交边界，失败时补偿并明确报告受损状态。
- **多 Provider 归一化流**：Anthropic Messages（adaptive thinking、prompt caching、server-side refusal fallback）、OpenAI Chat Completions（OpenAI / DeepSeek / OpenRouter / Ollama / LM Studio，支持 DeepSeek `thinking` / `reasoning_effort` 透传与模型计价）以及可离线运行的 Mock Provider。
- **MCP**：自实现 stdio（逐行 JSON-RPC）与 Streamable HTTP（JSON/SSE）客户端；工具名 `mcp__<server>__<tool>` 消毒与 64 字符限制；分页、超时、资源与提示列表。
- **远程与 Web**：Bearer Token（`/v1/*` 鉴权 + 常量时间比较）、loopback/非 loopback 绑定保护、2MB 请求体限制、SSE 回放/去重/心跳/失步 `resync`、嵌入式单文件 Web UI。
- **终端安全**：外部文本在渲染前清除 ANSI/控制序列；Web UI 使用安全 DOM 构建，不将未信任文本注入 `innerHTML`。
- **密钥脱敏**：工具输出在进入事件流、会话 JSONL、模型上下文与审计日志前统一脱敏（`sk-*`、`Bearer`、常见 API key/password 赋值、GitHub/AWS/Google/Token 前缀、PEM 私钥等），不会落盘或广播明文。
- **可验证审计链**：`<data_dir>/audit/audit.log` 记录 turn/tool/approval/mode 等事件，采用 SHA-256 哈希链防篡改；多进程/多线程追加通过文件锁串行化并按需读取链尾；`ris audit verify` 校验链完整性，`ris audit list --json` 查询（详情同样脱敏）。详见下文完整性范围说明。

---

## 架构分层

依赖方向严格单向：`ris-protocol` 无内部依赖；能力 crate 互不依赖；`ris-tui` 仅依赖协议层；`ris-cli` 是唯一组合根。

```
                          ┌──────────────────────┐
                          │    ris-protocol    │  领域模型 / 事件 / 命令 / DTO
                          └──────────┬───────────┘
        ┌──────────────┬───────────┼────────────┬──────────────┐
        ▼              ▼           ▼            ▼              ▼
 ┌──────────────┐ ┌───────────┐ ┌───────────┐ ┌───────────┐ ┌──────────────┐
 │ris-provider│ │ris-skills│ │ris-sandbox│ │ ris-mcp │ │  ris-store │
 │ 模型适配/流   │ │ 发现/展开  │ │ 进程隔离   │ │ MCP 客户端 │ │ JSONL/快照   │
 └──────┬───────┘ └─────┬─────┘ └─────┬─────┘ └─────┬─────┘ └──────┬───────┘
        └───────────────┴─────────────┼─────────────┴──────────────┘
                                      ▼
                          ┌──────────────────────┐
                          │     ris-core       │  Runtime / Actor / Turn 状态机 /
                          │                      │  工具 / 策略 / 上下文 / Hooks / 子代理
                          └──────┬────────┬──────┘
                                 │        │
               ┌─────────────────┘        └────────────────┐
               ▼                                           ▼
      ┌────────────────┐   ┌───────────────┐   ┌──────────────┐   ┌──────────────┐
      │  ris-client  │──▶│ ris-server  │   │  ris-tui   │   │  ris-cli   │
      │   HTTP/SSE     │   │ axum + Web UI │   │  ratatui     │   │   组合根     │
      └────────────────┘   └───────────────┘   └──────────────┘   └──────────────┘
```

| Crate | 职责 | 主要内部依赖 |
|---|---|---|
| `ris-protocol` | ID、消息/内容块、`Item`、`SessionEntry`、`AgentEvent`、命令与 DTO、Token 估算 | 无 |
| `ris-provider` | `ModelProvider` trait、Anthropic / OpenAI Chat / Mock 适配器、SSE 解码、模型目录 | protocol |
| `ris-skills` | `SKILL.md` 发现与参数展开、`AGENTS.md` 等指令文件层级 | protocol |
| `ris-sandbox` | 沙箱策略、macOS Seatbelt / Linux bwrap / Windows 简化 / Host 执行后端 | protocol |
| `ris-mcp` | MCP stdio 与 Streamable HTTP 客户端、连接池、工具注册与 mock server | protocol |
| `ris-store` | `SessionStore` trait、`JsonlStore`、`MemoryStore`、blob/spill | protocol |
| `ris-core` | 配置、策略引擎、工具系统、上下文/压缩、Turn 引擎、Actor、回滚/fork、子代理、Hooks | protocol + 上述能力 crate |
| `ris-tui` | `TuiHost` 抽象、纯 reducer `App`、编辑器、Markdown、Aurora 主题、渲染缓存 | **仅 protocol** |
| `ris-client` | `RisClient` REST 封装与 SSE `EventStream` | protocol |
| `ris-server` | axum 路由、鉴权中间件、SSE 中心、嵌入式 Web UI | protocol + core |
| `ris-cli` | `ris` 二进制：TUI、无头 run、serve/attach、会话/MCP/Skills/doctor/init | 全部 |

---

## 快速开始

### 构建

需要 Rust 工具链（edition 2024；本项目在 `rustc 1.100.0` 上开发与验证）。

```bash
git clone <repo> ris && cd ris
cargo build --release -p ris-cli
# 产物：target/release/ris
export PATH="$PWD/target/release:$PATH"
```

#### 交叉编译 Windows 可执行文件（Zig）

项目内置了 Zig 交叉编译到 Windows x86-64 PE 的脚本、Cargo alias 和 CI workflow：

```bash
# 一次性准备（macOS/Linux 上交叉编译 Windows 需要）
cargo install cargo-zigbuild --locked
rustup target add x86_64-pc-windows-gnu

# 构建（默认 release）
./scripts/build-windows.sh
# 等价于：cargo win64

# 调试构建
./scripts/build-windows.sh --debug
```

产物：

```text
target/x86_64-pc-windows-gnu/release/ris.exe   # PE32+ console x86-64
```

说明：

- 依赖环境：`zig`（在 Zig 0.17.1 上验证）、`cargo-zigbuild`（0.25.0 验证）、Rust target `x86_64-pc-windows-gnu`。
- 选择 GNU target 是因为 Zig 自带 MinGW 头文件与库，可直接交叉编译 `reqwest → rustls → aws-lc-sys` 的原生 C 代码；`x86_64-pc-windows-msvc` 需要额外的 Windows SDK 头文件（可用 `xwin`/`cargo-xwin`），当前脚本会明确拒绝并提示。
- 脚本会检查产物是否为 PE（`MZ` magic）；`.github/workflows/cross-windows.yml` 在 CI 中执行同样构建、校验 PE 并上传 `ris-windows-x64` artifact。
- 交叉编译验证的是 Windows 可执行产物；真实 Windows 运行时行为（尤其简化版 Windows 沙箱）仍建议在 Windows 机器或 CI runner 上做冒烟测试。

#### 平台构建与测试 CI

- `.github/workflows/ci.yml`：在 Ubuntu x86-64 与 macOS（`macos-latest`，Apple Silicon / arm64）上运行 `cargo fmt --check`、`cargo clippy --workspace --all-targets -- -D warnings` 与 `cargo test --workspace`。macOS 任务同时覆盖 Seatbelt 沙箱测试；测试大量使用 Unix shell 命令，因此不在 Windows 上运行。
- `.github/workflows/build-macos.yml`：在 Apple Silicon runner 上以 `aarch64-apple-darwin` 构建 release 版 `ris-cli`，校验产物为 Mach-O arm64 后上传 `ris-macos-arm64` artifact。
- `.github/workflows/cross-windows.yml`：在 Ubuntu 上用 Zig + `cargo-zigbuild` 交叉编译 Windows x86-64 `ris.exe`，校验 PE 后上传 `ris-windows-x64` artifact。

### 不需要 API Key：离线体验

Mock Provider 内置两个模型：

- `mock`：回显最后一条用户消息；
- `mock-demo`：按脚本执行「写文件 → 读文件 → 总结」，在 `default` 模式下触发真实审批流程。

```bash
# 1) 无头运行：默认模式下审批自动拒绝（明确说明未写入）
ris run --provider mock --model mock-demo "demo"

# 2) 无头运行并允许写入
ris run --provider mock --model mock-demo --yolo "demo"
cat ris-demo/hello.txt

# 3) 启动全屏 TUI，按 1 允许写入
ris --provider mock --model mock-demo
```

TUI 中输入 `demo` 回车 → 出现审批模态框（显示工具、参数与策略来源）→ 按 `1` 允许一次 → 观察流式文本、工具卡、diff 与侧栏文件列表。

### 接入真实模型

Anthropic 为默认 Provider，默认模型 `claude-opus-5-5`：

```bash
export ANTHROPIC_API_KEY=sk-ant-...
ris                      # 本地 TUI
ris run "总结这个仓库的模块结构"
```

OpenAI 或 DeepSeek 可在项目 `.ris/config.toml`（或用户 `~/.config/ris/config.toml`）声明：

```toml
[model]
provider = "deepseek"
name = "deepseek-chat"

[providers.deepseek]
kind = "openai_chat"
base_url = "https://api.deepseek.com/v1"
api_key_env = "DEEPSEEK_API_KEY"
default_model = "deepseek-chat"
models = ["deepseek-chat"]
reasoning_replay = true
thinking = true                     # deepseek-flash/v4 混合模型：true=enabled
# effort = "high"                   # low | medium | high | xhigh | max | off
```

```bash
export DEEPSEEK_API_KEY=sk-...
ris models              # 查看已配置 Provider / 模型 / 价格 / 上下文窗口
ris doctor              # 诊断配置、凭据来源、沙箱、MCP、Skills
```

本地 OpenAI 兼容服务（Ollama / LM Studio）当 `base_url` 含 `localhost` 或 `127.0.0.1` 时可不填 Key；务必设置 `models = ["模型名"]`。

首次在项目中使用可执行 `ris init`，生成带注释的 `.ris/config.toml` 与 `AGENTS.md` 模板。

---

## TUI 使用

### 布局

- **Header**：工作区与分支、当前 Provider/模型、权限模式徽标、上下文占用与成本。
- **Transcript**：用户消息、助手 Markdown、可折叠思考块、工具卡（参数摘要、状态、耗时、diff/输出）、压缩分隔卡、错误消息。
- **Sidebar**（`Ctrl+B` 开关）：会话信息、上下文进度、待办计划、输入队列、已修改文件。
- **Dock**：活动状态/spinner、队列提示、计划条、slash 命令补全、多行输入框、上下文提示。
- **浮层**：审批、提问、命令面板、会话选择、模型选择、模式选择、回滚选择、队列管理、历史搜索、帮助/状态信息。

### 快捷键

| 按键 | 作用 |
|---|---|
| `Enter` | 发送；运行中发送为「步边界 steer」 |
| `Tab` | 运行中：加入 follow-up 队列；空闲时：补全 slash 命令 |
| `Shift+Enter` / `Ctrl+J` | 输入换行 |
| `Esc` | 关闭浮层；运行中无浮层时取消当前 Turn |
| `Ctrl+C` | 取消运行 / 清空输入 / 连按两次退出 |
| `Ctrl+P` | 命令面板（搜索 slash 命令与操作） |
| `Shift+Tab` | 循环权限模式：Default → Accept edits → Plan → Yolo → Default |
| `Ctrl+O` | 展开/折叠工具输出与 diff |
| `Ctrl+T` | 展开/折叠思考内容 |
| `Ctrl+B` | 切换侧栏 |
| `Ctrl+R` | 搜索输入历史（持久化于 `<data_dir>/history.jsonl`） |
| `PgUp` / `PgDn`、`Shift+↑/↓`、鼠标滚轮 | 滚动转录；上滚冻结跟随并显示新输出提示，回到底部恢复跟随 |
| `F1` | 帮助（快捷键、slash 命令、审批键位） |
| 编辑器 | `Ctrl+A/E` 行首/行尾，`Ctrl+K/U` 删除到行尾/行首，`Ctrl+W` 删词，`Alt+B/F` 按词移动 |

### 审批与提问

审批模态框选项：

- `1` 或 `y`：仅本次允许；
- `2` 或 `s`：本会话内允许这个**精确调用**（工具 + 规范化参数签名一致才命中）；
- `3` 或 `n` 或 `Esc`：拒绝（工具返回 `User denied this tool call.`）。

模态框展示策略来源（例如 `mode_default`、`allow_rule`、`protected_path` 等），多个审批/提问按 FIFO 排队展示；重连或切换会话时快照中的 `pending` 请求会恢复弹出。`ask_user` 工具触发提问模态框（可选预设选项或自由输入）。

### Slash 命令

| 命令 | 说明 |
|---|---|
| `/help` | 显示快捷键、命令与审批说明 |
| `/new` | 新建会话 |
| `/sessions` | 浏览并切换会话 |
| `/model [provider/model]` | 切换模型（不带参数打开选择器） |
| `/mode [plan\|default\|accept-edits\|yolo]` | 切换权限模式 |
| `/plan` | 进入只读 Plan 模式 |
| `/compact` | 摘要并压缩当前上下文 |
| `/rewind` | 选择一条用户消息，回滚对话与文件到该消息之前 |
| `/fork` | 将当前会话分叉为新会话 |
| `/queue` | 查看或移除排队输入（也可在侧栏/Dock 查看） |
| `/status` | 显示会话、模型、模式、上下文、队列等状态 |
| `/quit` | 退出 |

---

## CLI 命令

全局参数适用于所有子命令：`--provider`、`--model`、`--mode`、`--yolo`、`--trust-project`、`--cwd`、`--config`、`--api-key`、`--base-url`、`--data-dir`、`--sandbox`、`-c/--continue`、`--resume [ID]`、`--verbose`。

```bash
# TUI（无子命令）
ris [--provider mock --model mock-demo]
ris -c                         # 继续当前工作区最近会话
ris --resume <session-id-prefix>

# 无头执行
ris run [PROMPT]...            # 无 PROMPT 时从 stdin 读取
  --format text|json             # text：流式文本 + 工具摘要；json：JSONL AgentEvent
  --json                         # 等价 --format json
  --quiet                        # 仅输出助手文本
  --max-steps N
  --remote URL [--token T]       # 对远程 Ris Server 执行
  --resume [ID]                  # 继续已有会话（支持 ID 前缀；本地/远程）
  -c, --continue                 # 继续最近会话
```

`ris run` 在无头模式下对审批默认**拒绝**（安全），并自动以非交互说明回答 `ask_user`。使用 `--yolo`、`--mode accept-edits` 或 allow 规则可放行相应操作。`--resume [ID]`（支持 ID 前缀）与 `-c`/`--continue` 会加载已有会话并继续追加，不再新建会话；本地与 `--remote` 均支持。退出码：完成 `0`，失败/错误 `1`，取消 `130`。

```bash
# 会话管理（ID 支持唯一前缀）
ris sessions list
ris sessions show <id> [--json]
ris sessions export <id> [-o session.md]
ris sessions delete <id>

# 审计链（<data_dir>/audit/audit.log）
ris audit verify [--file PATH]                     # 校验 SHA-256 哈希链
ris audit list [--limit N] [--json] [--file PATH]  # 查看最近审计事件

# 模型与诊断
ris models
ris doctor
ris init [--force]

# 扩展
ris mcp list
ris mcp test [server-name]
ris skills list
ris skills show <name> --args "prod env=eu"

# 隐藏测试命令
ris debug-mcp-server           # 内置 mock MCP stdio 服务器（用于测试/演示）
```

数据目录默认 `$RIS_HOME` 或 `~/.ris`，结构：

```
<data_dir>/
  history.jsonl
  sessions/<session-id>/
    session.jsonl      # 第 1 行 SessionHeader，之后每行一个 SessionEntry（已脱敏）
    meta.json          # 原子写入的会话元数据与 leaf 游标
    blobs/<sha256>     # 内容寻址的文件快照
    spill/<name>       # 工具超长输出全文
  audit/audit.log      # 追加式 SHA-256 哈希链审计日志（已脱敏）
```

---

## 配置参考

配置合并顺序（后者覆盖前者）：**内置默认值 → 用户配置 `$XDG_CONFIG_HOME/ris/config.toml`（默认 `~/.config/ris/config.toml`）→ 项目配置 `<workspace>/.ris/config.toml` → 环境变量 → CLI 参数**。`--config FILE` 会替换用户配置文件路径。

**项目配置可信边界**：项目 `.ris/config.toml` 中的可执行配置（`[[hooks]]` 与带 `command` 的本地 stdio `[mcp.servers.<name>]`）默认**禁用**（交互、无头、Plan/Yolo 模式一致），并在启动警告/`doctor` 中提示；用户全局配置不受影响。使用 `--trust-project` 显式授权当前工作区后，信任记录按**规范化工作区路径 + `.ris/config.toml` 的 SHA-256 摘要**写入 `<data_dir>/trusted_projects.json`；项目配置任意改动都会使授权失效，需要重新授权。

```toml
[model]
provider = "anthropic"
name = "claude-opus-5-5"
# max_output_tokens = 32768

[providers.anthropic]
kind = "anthropic"                  # anthropic | openai_chat | mock
api_key_env = "ANTHROPIC_API_KEY"
# api_key = "..."                   # 不推荐；优先使用环境变量
# base_url = "https://api.anthropic.com"
# auth = "x-api-key"                # x-api-key | bearer
# models = ["claude-opus-5-5", "claude-sonnet-5-5"]
# context_window = 1000000
max_output_tokens = 32768
thinking = true                     # false 关闭 adaptive thinking
# effort = "high"                   # low | medium | high | xhigh | max
refusal_fallback = true             # 官方端点 + 支持的模型启用 server-side fallback

[providers.openai]
kind = "openai_chat"
base_url = "https://api.openai.com/v1"
api_key_env = "OPENAI_API_KEY"
default_model = "gpt-5"
models = ["gpt-5"]
context_window = 128000
max_tokens_field = "max_tokens"     # max_tokens | max_completion_tokens
# reasoning_replay = false
# [providers.openai.headers]
# "X-Custom" = "value"

[providers.deepseek]
kind = "openai_chat"
base_url = "https://api.deepseek.com/v1"
api_key_env = "DEEPSEEK_API_KEY"
default_model = "deepseek-chat"
models = ["deepseek-chat"]
reasoning_replay = true

[permissions]
mode = "default"                    # plan | default | accept-edits | yolo
allow = ["shell(git status*)", "shell(cargo test*)"]
deny = ["shell(rm -rf /*)", "shell(curl * | sh)", "write(**/.env)"]

[sandbox]
mode = "workspace_write"            # read_only | workspace_write | danger_full_access
network = false
# extra_writable = ["/tmp/build-cache"]

[agent]
max_steps = 32
auto_compact = true
compact_threshold = 0.8             # 0.3–0.98
keep_ratio = 0.25                   # 压缩时保留末尾比例 0.05–0.7
max_turn_tokens = 0                 # 0 = 不限制
max_depth = 2                       # 子代理最大嵌套深度 0–5

[skills]
# extra_dirs = ["~/shared-skills"]

[ui]
sidebar = true
mouse = true

[server]
bind = "127.0.0.1:8787"
workspace_root = "."                # 所有会话 cwd 必须位于此目录内
# token = "..."                     # 直接写 token（不推荐）
# token_env = "RIS_SERVER_TOKEN"  # 默认环境变量名
# cors_origin = "https://app.example.com"
max_sessions = 64                   # 内存中活动会话句柄上限

[mcp.servers.filesystem]
command = "npx"
args = ["-y", "@modelcontextprotocol/server-filesystem", "."]
# deferred = true                     # 延迟加载工具 schema（按需通过 mcp_search_tools 发现）

[[hooks]]
event = "pre_tool_use"
matcher = "shell"                   # 正则，匹配 tool_name
command = "python3 ~/.ris/hooks/check_shell.py"
timeout_ms = 5000
```

### 环境变量

| 变量 | 作用 |
|---|---|
| `RIS_HOME` | 数据目录（会话、历史）；默认 `~/.ris` |
| `RIS_PROVIDER` | 选择 Provider（覆盖配置文件） |
| `RIS_MODEL` | 选择模型（覆盖配置文件） |
| `RIS_API_KEY` | 所选 Provider 的 API Key（当 Provider 未显式配置 key/key_env 时生效） |
| `RIS_BASE_URL` | 所选 Provider 的 Base URL |
| `RIS_MODE` | 权限模式（`plan` / `default` / `accept-edits` / `yolo`） |
| `RIS_SERVER_TOKEN` | `ris serve` 的 Bearer Token（或 `[server].token_env` 指定的变量） |
| `RIS_TOKEN` | 客户端（`attach` / `run --remote`）Bearer Token（也可 `--token`） |
| `XDG_CONFIG_HOME` | 决定用户配置目录 `$XDG_CONFIG_HOME/ris` |

`ris doctor` 会打印最终合并后的配置路径、模型、模式、沙箱、各 Provider 凭据来源（不显示密钥）、MCP 与 Skills 统计。

---

## Provider 接入

### Anthropic Messages

- 端点：`POST {base_url}/v1/messages`，`x-api-key` 或 `Authorization: Bearer`。
- 协议头 `anthropic-version: 2026-10-21`；流式 SSE。
- 支持文本、思考（`adaptive` + summarized）、redacted thinking、工具调用与多块工具结果、usage/cache 字段、`stop_reason`（含 `refusal` / `max_tokens`）。
- Prompt caching：在最后一个 system 块、最后一个工具定义、最后一条消息内容块设置 `cache_control: {type: "ephemeral"}`。
- `thinking = true` 时发送 adaptive thinking；`effort` 映射到 `output_config.effort`。
- 对官方端点且支持 fallback 的模型，`refusal_fallback = true` 时启用 `fallbacks: "default"` 与对应 beta 头；可关闭。
- 内置模型目录：`claude-opus-5-5`（默认，1M 上下文，$4/$20 每百万 token）、`claude-sonnet-5-5`、`claude-haiku-5-5`、`claude-fable-5-2`、`claude-opus-5`、`claude-sonnet-5`。未知模型 ID 也可使用，上下文窗口估算为 200k，可用 `context_window` 覆盖。

### OpenAI Chat Completions（兼容层）

- 端点：`POST {base_url}/chat/completions`，覆盖 OpenAI、DeepSeek、OpenRouter、Ollama、LM Studio 等。
- `stream_options.include_usage = true`；解析增量 `content`、`reasoning_content`/`reasoning`、`tool_calls`；结束时严格解析工具参数 JSON（失败则回传工具参数错误供模型纠正）。
- 归一化 usage：缓存命中从输入中扣减（`prompt_tokens_details.cached_tokens` 或 DeepSeek 字段）。
- `reasoning_replay = true`（DeepSeek 默认开启）在带工具调用的助手消息上回放 `reasoning_content`。
- **推理档位透传**：对 DeepSeek 混合推理模型（`deepseek-flash` / `deepseek-v4` 等），`thinking = true` + `effort = "high"` 会发送 `thinking: {"type":"enabled"}` 与 `reasoning_effort: "high"`；`thinking = false` 或 `effort = "off"` 发送 `thinking: {"type":"disabled"}`；`xhigh`/`max` 归一化为 `high`；旧版 `deepseek-chat`/`deepseek-reasoner` 别名不发送这些字段。OpenAI 推理模型（`o1`/`o3`/`o4`/`gpt-5` 系列）在配置 `effort` 时发送 `reasoning_effort`，其他模型不发送。`ris models` 与 `ris doctor` 会展示每个 Provider 最终生效的 `thinking` 与 `effort`。
- 本地端点（URL 含 `localhost`/`127.0.0.1`）允许无 Key。
- `models` 不填时默认只有 `default_model`（默认 `gpt-5`）；自定义模型请显式列出。
- **默认输出上限与计价**：`deepseek-flash` / `deepseek-v4` 未显式配置 `max_output_tokens` 时默认 65,536；内置 `deepseek-flash`（$0.30/$1.20，缓存读 $0.006 每百万 token）、`deepseek-chat`、`deepseek-reasoner` 计价，`cost_usd` 与 `ris models` 会显示真实价格，其他未知 OpenAI 兼容模型价格为 0，可在 `max_output_tokens` 中显式覆盖输出上限。

### Mock

- `mock`：回显最后一条用户消息；
- `mock-demo`：状态化演示脚本（写文件 → 读文件 → 总结）；工具被拒绝或失败时，最终回答如实说明未完成以及如何允许。

---

## Server、Web UI 与远程客户端

### 启动 Server

```bash
# 本地开发（默认 127.0.0.1:8787，无 token 时仅允许 loopback）
ris serve --provider mock --model mock-demo

# 对公网/容器暴露：必须配置 token
export RIS_SERVER_TOKEN="$(openssl rand -hex 32)"
ris serve \
  --bind 0.0.0.0:8787 \
  --workspace-root /srv/ris-workspace \
  --provider anthropic
```

- 绑定非 loopback 地址且未配置 Token 时，`serve` 直接拒绝启动。
- 配置 Token 后，所有 `/v1/*` 请求需 `Authorization: Bearer <token>`（常量时间比较）；`GET /` 与 `GET /healthz` 公开，Web UI 在页面底部输入 Token 后调用 API。
- `--cors-origin <ORIGIN>` 可允许指定来源的浏览器跨域调用；默认同源。
- 请求体上限 2MB；`server.max_sessions` 以许可量统一预留创建、加载与分叉的活动会话容量（并发下不超限），超出返回 409；删除/关闭或失败会释放许可。
- 会话 `cwd`（创建时传 `cwd`）必须 canonicalize 后位于 `workspace_root` 内，`..` 或绝对路径越界返回 400；加载、列举、分叉、删除复用同一工作区根校验，共享数据目录时不同工作区无法跨区列举/查看/提交/删除，历史目录被替换为越界链接时拒绝加载。
- 会话 ID 仅允许 ASCII 字母数字、`_`、`-`，且以字母数字开头（最长 128 字节）；非法 ID 经 HTTP 返回 400，经 Serde/存储接口同样被拒绝。

### 嵌入式 Web UI

打开 `http://<bind>/`：

- 左侧会话列表：新建、切换、删除；底部连接状态与 Token 输入；
- Header：会话标题、模式选择（plan/default/accept-edits/yolo）、模型选择、上下文条、成本、Compact 与 Fork；
- Transcript：用户/助手消息（安全 DOM Markdown）、思考块、工具卡（参数摘要、状态、耗时、可展开 diff/输出）、错误、压缩分隔卡；
- 审批与提问模态框：允许一次 / 本会话精确允许 / 拒绝；
- 输入区：发送、取消当前 Turn、Queue（follow-up）、待办与队列条（可移除排队项）；
- 使用 `fetch` + `ReadableStream` 消费 SSE 并携带 `Authorization` 头；断线后自动重连，收到 `resync` 或重连时重新拉取快照并从 `last_seq` 继续订阅。

### HTTP / SSE API

| 方法 & 路径 | 说明 |
|---|---|
| `GET /` | 嵌入式 Web UI（公开） |
| `GET /healthz` | `{status:"ok", name:"ris", version}`（公开） |
| `GET /v1/models` | 可用 Provider/模型目录与默认选择 |
| `GET /v1/sessions` | 会话摘要列表 |
| `POST /v1/sessions` | 创建会话：`{title?, cwd?, provider?, model?, mode?}`，返回 `SessionSnapshot` |
| `GET /v1/sessions/{id}` | 快照：meta、items、queue、running、context、last_seq、pending 审批/提问 |
| `DELETE /v1/sessions/{id}` | 删除会话 |
| `POST /v1/sessions/{id}/messages` | `{text, images?, mode?, client_id?}`；`mode` 默认 `start_or_steer`；响应为严格合取对象 `{result:"started",turn_id}` / `{result:"steered",queue_id}` / `{result:"queued",queue_id}` / `{result:"rejected",reason}`（缺失/冲突字段被 Serde 拒绝）；`Started` 返回 200，`Steered`/`Queued` 返回 202，`Rejected` 返回 409 |
| `GET /v1/sessions/{id}/events?after_seq=N` | SSE 流：`event: agent` + `id: <seq>` + `data: AgentEvent`；支持 `Last-Event-ID`；心跳 15s；失步时发 `event: resync` |
| `POST /v1/sessions/{id}/cancel` | 取消当前 Turn |
| `POST /v1/sessions/{id}/approvals/{request_id}` | `{ "choice": "allow_once" \| "allow_session" \| "deny" }`；未知 ID/跨会话返回 404，重复提交/已取消/已失效返回 409，每个请求最多消费一次 |
| `POST /v1/sessions/{id}/questions/{request_id}` | `{ "answer": "..." }`；错误语义同上 |
| `POST /v1/sessions/{id}/mode` | `{ "mode": "plan" \| "default" \| "accept_edits" \| "yolo" }` |
| `POST /v1/sessions/{id}/model` | `{ "provider": "...", "model": "..." }` |
| `POST /v1/sessions/{id}/compact` | 触发手动压缩 |
| `POST /v1/sessions/{id}/rewind` | `{ "entry_id": "..." }`（Item ID 与 Entry ID 一致） |
| `POST /v1/sessions/{id}/fork` | 分叉当前会话并返回新会话快照 |
| `DELETE /v1/sessions/{id}/queue/{queue_id}` | 移除排队项 |

SSE 语义：事件序号分配、写入回放缓冲与广播在同一临界区完成，因此实时序号与回放一致；服务端先注册订阅再回放 `seq > after_seq` 的 backlog，随后推送实时事件并去重；消费者遇到广播 `Lagged` 会先从保持的回放缓冲补齐，若缺口早于最旧缓冲则发送 `event: resync`（本地订阅合成 `ResyncRequired` 事件），客户端重新拉取快照并从快照 `last_seq` 重新订阅，避免漏事件或重复展示；无头 `ris run` 收到 resync 也会刷新快照并重新订阅。

示例：

```bash
TOKEN=test-token
BASE=http://127.0.0.1:8787

SID=$(curl -s -X POST "$BASE/v1/sessions" \
  -H "Authorization: Bearer $TOKEN" -H 'content-type: application/json' \
  -d '{"mode":"default"}' | jq -r .meta.id)

curl -N "$BASE/v1/sessions/$SID/events?after_seq=0" \
  -H "Authorization: Bearer $TOKEN" &
```

### 远程 TUI 与远程无头执行

```bash
ris attach http://server:8787 --token "$RIS_TOKEN"
ris run --remote http://server:8787 --token "$RIS_TOKEN" "修复测试失败"
```

`ris-client` 与 `ris-tui` 的 `TuiHost` 解耦：本地 TUI 使用 `LocalHost`（直接调用 Runtime），远程 TUI 使用 `RemoteHost`（HTTP + SSE），两者行为一致；同一会话重新订阅时会取消旧的转发任务。

### 部署建议

- 使用反向代理（Caddy/Nginx）终止 TLS，并仅暴露 `ris serve` 的端口。
- 容器内仅挂载工作区目录为可写卷；`--workspace-root` 指向该卷。
- 设置强随机 `RIS_SERVER_TOKEN`；不要将 `[providers.*].api_key` 明文写入镜像，使用环境变量或 `api_key_env`。
- Linux 镜像安装 `bubblewrap`（如 `apt-get install -y bubblewrap ca-certificates`）以启用真实进程沙箱；缺少 `bwrap` 时 Ris 会回退到 Host 并在 `doctor`/工具状态中声明未强制执行。
- 参考 `Dockerfile` 草案：

```dockerfile
FROM rust:1 AS build
WORKDIR /src
COPY . .
RUN cargo build --release -p ris-cli

FROM debian:bookworm-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates bubblewrap \
    && rm -rf /var/lib/apt/lists/*
COPY --from=build /src/target/release/ris /usr/local/bin/ris
WORKDIR /workspace
EXPOSE 8787
ENV RIS_SERVER_TOKEN=change-me
ENTRYPOINT ["ris", "serve", "--bind", "0.0.0.0:8787", "--workspace-root", "/workspace"]
```

---

## MCP、Skills、指令文件与 Hooks

### MCP

在用户配置或项目 `.ris/config.toml` 中声明：

```toml
[mcp.servers.filesystem]
command = "npx"
args = ["-y", "@modelcontextprotocol/server-filesystem", "."]
# enabled = true
# timeout_ms = 120000

[mcp.servers.docs]
url = "https://mcp.example.com/mcp"
[mcp.servers.docs.headers]
Authorization = "Bearer ${DOCS_TOKEN}"
```

- stdio：换行分隔 JSON-RPC 2.0；`initialize` → `notifications/initialized` → 分页 `tools/list` / `resources/list` / `prompts/list`；stderr 记入日志。
- Streamable HTTP：`POST` 携带 `Accept: application/json, text/event-stream`，处理 `mcp-session-id` 与 JSON/SSE 响应，关闭时 `DELETE`。
- 工具暴露为 `mcp__<server>__<tool>`（超过 64 字符时附加稳定哈希后缀）；默认 `External` 效果需要审批；支持 `readOnlyHint` 判断并发安全。
- **延迟工具发现**：为某个 server 配置 `deferred = true`（或 `exposure = "deferred"`）后，其工具 schema 默认不注入请求，仅提供一个只读元工具 `mcp_search_tools(query?, server?)`；匹配到的工具 schema 返回给模型并在当前会话内变为可调用（子代理继承父会话已发现集合），显著降低多 MCP 工具场景的上下文占用。
- 验证：`ris mcp list`、`ris mcp test [server]`。

### Skills

技能目录扫描顺序（同名时前面优先）：项目 `.ris/skills`、`.agents/skills` → 用户 `~/.ris/skills`、`~/.agents/skills` → `[skills].extra_dirs`。每个技能是包含 `SKILL.md` 的目录（支持嵌套），frontmatter 使用简单 YAML 子集：

```markdown
---
name: deploy
description: Deploy the service
allowed-tools: [shell, read]
---
# Deploy
Deploy $1 to $env with $ARGUMENTS. See scripts/run.sh.
```

参数展开支持 `$ARGUMENTS`、`$1..$9`、`$ARGUMENTS[n]`、`$name`（由 `key=value` 或位置参数推导）。系统提示只注入技能名、描述与路径；模型匹配任务后调用 `use_skill` 工具按需加载正文与附带资源列表。`read` 工具除工作区外，还允许只读访问已发现技能目录内的 `references/`、`scripts/`、assets 等资源（canonicalize 后校验前缀，`..` 与符号链接逃逸仍被拒绝）；写入工具仍限制在工作区内。`disable-model-invocation: true` 的技能不出现在目录中，但仍可通过名称加载。使用 `ris skills list` / `ris skills show <name> --args "..."` 检查。

### 指令文件

从工作区根到 `cwd` 的每一级目录，按顺序查找第一个存在的文件：`AGENTS.override.md` → `AGENTS.md` → `RIS.md` → `CLAUDE.md`；单文件上限 64KB，总预算受控并注明截断；注入系统提示的项目指令区。

### Hooks

```toml
[[hooks]]
event = "pre_tool_use"          # user_prompt_submit | pre_tool_use | post_tool_use |
matcher = "shell|write"         # post_tool_use_failure | stop | subagent_stop
command = "python3 ~/.ris/hooks/check.py"
timeout_ms = 10000
```

- 在 workspace 中执行 `/bin/sh -c <command>`（Windows `cmd /C`），stdin 输入 JSON 事件字段：`hook_event_name`、`session_id`、`cwd`、`workspace` 以及事件特定字段（`prompt`、`tool_name`、`tool_input`、`tool_output`、`is_error`、`turn_id`、`last_assistant_message` 等）；环境变量为白名单 + `RIS_HOOK_EVENT`、`RIS_WORKSPACE`。
- 退出码 `0`：可选解析 stdout JSON：`{"decision":"block","reason":"..."}` 阻止；`{"additional_context":"..."}` 注入额外上下文；
- 退出码 `2`：阻止（stderr 优先，其次 stdout 作为原因）；
- 其他非零码 / 超时 / 启动失败：发出 `Notice(Warn)` 并放行（fail-open，避免 hook 故障锁死 Agent）。
- 已接入事件：`user_prompt_submit`（阻止会生成 Error Item 并失败 Turn）、`pre_tool_use`（阻止生成拒绝的工具结果）、`post_tool_use` / `post_tool_use_failure`（仅注入上下文或警告）、`stop`（阻止时把原因作为反馈注入并继续推理，最多连续 8 次）、`subagent_stop`。
- `post_tool_use*` 不能反转工具结果；hook 不能把策略的 `Deny` 变为 `Allow`。

示例 `pre_tool_use` 脚本：

```python
#!/usr/bin/env python3
import json, sys
payload = json.load(sys.stdin)
cmd = (payload.get("tool_input") or {}).get("command", "")
if "rm -rf /" in cmd:
    print(json.dumps({"decision": "block", "reason": "refusing destructive command"}))
    sys.exit(0)
```

---

## 权限、审批与沙箱

### 策略求值顺序（`ris-core::policy`）

1. **Plan 边界**：`mode == plan` 且工具非只读 → `Deny`；
2. **受保护路径**：写 `.git/`、`~/.ssh`、`~/.aws`、`~/.gnupg`、`~/.ris`、`~/.config/ris`、`~/.config/gh` 等 → `Deny`；对 shell 命令按写操作感知（重定向、`rm`/`mv`/`cp`/`tee`/`touch`/`sed -i`/`-delete` 等）判定，只读命令如 `cat .git/HEAD`、`grep --exclude-dir=.git` 不再误伤；
3. **危险命令**：破坏性 Shell 模式（如 `rm -rf /`、`mkfs.*`、`dd of=/dev/...`、fork bomb）→ `Deny`；
4. **显式 deny 规则**：如 `shell(rm *)`、`write(**/.env)` → `Deny`；
5. **显式 allow 规则** → `Allow`；
6. **会话精确授权**（规范化参数哈希一致） → `Allow`；
7. **模式默认**：按下表给出 `Allow` / `Ask`。

规则语法：`tool` 或 `tool(glob)`，工具名与目标值（shell 命令文本、文件相对路径、URL、技能名等）支持 glob；`deny` 规则在用户配置与项目配置间累加。

### 模式矩阵

| 效果 | Plan | Default | AcceptEdits | Yolo |
|---|---|---|---|---|
| ReadOnly | Allow | Allow | Allow | Allow |
| WorkspaceWrite | Deny | Ask | Allow | Allow |
| Exec / Network / External | Deny | Ask | Ask | Allow |

任何 `Ask` 生成带 `PermissionProvenance { stage, rule, detail }` 的 `ApprovalRequest`；无人应答（无头模式）默认拒绝。拒绝的工具结果为错误文本，Item 状态 `Denied`。`Shift+Tab` 顺序：Default → AcceptEdits → Plan → Yolo → Default。

### 沙箱后端

| 平台 | 实现 | 隔离 |
|---|---|---|
| macOS | `sandbox-exec -p <SBPL>`：写限制在工作区/临时目录/额外允许目录（含 Darwin 每用户临时目录 `DARWIN_USER_TEMP_DIR`，保证 `xcrun`/Apple Python 缓存可写），只读模式禁止写，`network=false` 禁止网络 | 真实强制（`enforced=true`） |
| Linux | `bwrap`：只读绑定根、可写绑定工作区、独立 `/tmp`、按策略 `--unshare-net`；找不到 `bwrap` 时回退 Host 并声明 `enforced=false` | 可用时强制 |
| Windows | 简化版：工作目录、清洗后的最小环境、独立 TEMP、超时与 `taskkill /T /F` 进程树终止 | **非 OS 级隔离**（`enforced=false`, `detail="windows-basic"`） |
| Host | `danger_full_access` 时直接执行 | 无 |

Shell 工具默认超时 120s（工具参数可调），输出采集上限 4MB，返回给模型前截断为头 16KB + 尾 16KB，完整内容写入会话 `spill/`；Unix 上使用 `setsid` + 进程组终止保证超时/取消不会遗留子进程；超时/取消后显式等待回收子进程，并中止/回收读取任务，读取错误与输出截断分别报告（`read_error` / `truncated`）。Hooks 输出上限 256KiB，超时同样清理整个进程组。

---

## 运行时语义

### 事件与提交

- `AgentEvent { seq, session_id, turn_id, timestamp, payload }`；`seq` 每会话单调递增；序号分配、回放缓冲（4096）写入与广播（2048）在同一临界区完成，保证并发生产者下实时投递顺序与回放一致；消费者遇到广播 lag 先从回放缓冲恢复，超出缓冲则显式收到 `ResyncRequired` 信号。
- `SubmitMode`：

| 调用方 | `SubmitMode` | 空闲 | 运行中 | 取消中 |
|---|---|---|---|---|
| TUI Enter / `run` | `StartOrSteer` | Started | Steered | Queued |
| TUI Tab / Web Queue | `StartOrQueue` | Started | Queued（follow-up） | Queued |
| HTTP 需要严格拒绝时 | `StartOrReject` | Started | Rejected（409） | Rejected |

- **Steer** 只在两次模型调用之间、工具结果全部落库后注入，并发送 `input_injected`；**Follow-up** 仅在 Turn 以 `Completed` 结束时按 FIFO 自动消费；失败/取消后保留在队列中，不阻塞下一次提交。
- 取消不变量：流式已产生文本保留并完成 Item；未执行的 `tool_use` 合成取消/错误结果，保证请求中 `tool_use`/`tool_result` 严格配对；审批等待者被统一取消。
- 持久化语义：Item/压缩条目与元数据先构造候选状态，`append_entry`/`update_meta` 成功后才提交内存并发布事件；写入失败（磁盘满、权限错误等）不回滚内存伪造成功，Turn 以失败终态结束并标记持久化暂停，后续修改被拒绝直到重启/修复存储。审批与提问响应错误 ID/跨会话返回 `NotFound`（404），重复/取消/失效返回 `Conflict`（409）。
- **Turn 耗时观测**：`TurnCompletedInfo`（`turn_completed` 事件/JSONL）包含 `duration_ms`、`model_ms`（含重试退避的模型等待）与 `tool_ms`（工具批次执行）；审计日志 `turn_completed` 条目 detail 同样记录这三项，便于区分模型与工具耗时。
- 权限切换：模式变更与工具授权/启动通过 `mode_gate` 串行化并递增策略版本；等待审批期间的模式变更会取消待定审批，审批返回或实际启动前重新按当前模式求值，切至 Plan 后同批后续工具和旧审批均不会启动新的修改。

### 工具与压缩

- 内置工具：`read`、`ls`、`glob`、`grep`、`write`、`edit`、`shell`、`web_fetch`、`update_plan`、`use_skill`、`task`、`ask_user` 及动态 MCP 工具（启用延迟发现的 server 额外提供 `mcp_search_tools`）。
- `edit` 在精确匹配失败时返回行号、最近匹配上下文与空白/行尾差异提示；文件使用 CRLF 而 `old_text` 使用 LF（或相反）时自动按文件行尾风格转换后应用；替换文本与原文本完全相同按无变更成功返回。`shell` 对超时（提示收窄范围或调整 `timeout_ms`）、命令不存在（127/126）和沙箱写拒绝附带 `[hint]` 恢复建议。
- 只读工具批次可并发（`join_all`），其余顺序执行；完成事件可即时发出，但持久化与模型工具结果严格按调用顺序。
- 自动压缩触发条件：估算上下文 > `context_window * compact_threshold`（默认 0.8）。摘要使用独立无工具模型调用（2 次尝试）；失败时持久化 Error Item 并告警，最多重试两轮压缩；若仍 > 98% 则 Turn 以明确错误失败。模型返回上下文超限时先尝试一次紧急压缩。手动 `/compact` 走同一摘要流程。
- 推理重试只发生在尚未产出任何可见内容且错误可重试时（最多 4 次尝试，指数退避并尊重 `retry_after`）；已有流式输出的回合不重试，避免重复内容。
- **输出上限续写**：若模型以 `MaxTokens`（截断）结束，Turn 会自动追加内部续写提示继续生成（最多 3 次，不写入持久转录），合并最终文本；达到续写上限后保留部分输出并以 `Completed` 结束并提示，截断产生的未完成工具调用不会被执行；只有在完全没有任何可见输出时才以明确错误失败。默认输出上限随模型能力选择（如 `deepseek-flash` 65,536），也可通过 `[providers.<id>].max_output_tokens` 或 `[model].max_output_tokens` 覆盖。

### 密钥脱敏与审计链

- **工具输出脱敏**：工具（Shell / 文件读取 / MCP 等）的结果在进入模型上下文、`ItemCompleted` 事件、会话 JSONL、TUI/Web/SSE 输出之前统一经 `ris-core::redact::redact_secrets` 处理。覆盖 `sk-*`、`Bearer <token>`、`api_key/password/secret/token` 等赋值、`ghp_*`/`github_pat_*`/`xox*-*`/`AKIA*`/`AIza*` 与 PEM 私钥块，替换为 `[REDACTED]`；文件 `mutations` 的原始字节不脱敏，真实磁盘文件不会被改写；用户消息内容保持原样。
- **审计日志**：每次 runtime 事件（Turn 开始/完成、工具调用开始/结束与状态、审批请求/决议、提问、模式/模型切换、计划更新、错误、压缩）追加写入 `<data_dir>/audit/audit.log`（JSONL），每条包含 `seq`、时间戳、session/turn、action、tool、status、脱敏 detail、`prev_hash` 与 `hash`（`sha256(JSON(entry with hash=""))`，首条 `prev_hash` 为 64 个 0）。追加由进程内互斥锁 + 跨进程文件锁（`audit.lock`）串行化，并在锁内按需读取链尾确定下一条 `seq`/`prev_hash`；读写/序列化/锁失败显式记录错误并返回，不推进链。`ris audit verify` 校验序号、链接与哈希，篡改任意字段或删除中间条目都会报错；`ris audit list --json` 可检索。**完整性范围**：仅校验现存链，尾部截断（删除最后 N 条）仍是一条更短但自洽的链，无法发现；如需检测尾删需外部可信检查点，当前实现不维护。

### 会话、回滚、Fork 与子代理

- 会话生命周期：加载/删除按 `SessionId` 互斥串行化（每个 ID 最多一个有效 Actor，删除失败会显式恢复状态）；活动会话数不超过 `server.max_sessions`。
- 会话 ID 统一校验（非空、≤128 字节 ASCII 字母数字/`_`/`-`、以字母数字开头），防止路径穿越与隐藏文件；存储层额外校验路径组件、禁止符号链接逃逸，删除前确认目标是合法会话目录。CLI 前缀匹配只用于查询。
- `fork` 创建新会话并复制当前活动路径条目及其引用的全部 blob（去重并校验 SHA-256），复制或写入失败会清理未发布的新会话；父会话删除后子会话仍可回滚文件。
- `rewind(entry_id)` 把 leaf 移回目标条目之前（合法空分支会持久化并跨重启保留）；对丢弃路径上的文件变更按时间倒序折叠：最新 `after_hash` 作为冲突校验值，目标持续更新至最早 `before_hash`（正确处理 A→B→C→D、创建、删除与重建）。预检与应用阶段均以可信工作区根为锚点逐级打开目录并禁止跟随符号链接；任何越界链接、预检后替换、当前哈希不匹配或 blob 缺失都会整体拒绝。文件写入与元数据提交纳入同一补偿边界：保留替换前备份，失败时回滚文件并恢复旧元数据；补偿失败会返回明确的“工作区可能受损”错误，列出失败路径与恢复计划。无法追踪的 Shell 副作用不回滚，并在通知中说明。
- 子代理通过 `task` 工具启动，运行在持久化的子会话中（`parent` 指向父会话）：默认模式/Plan 只读，AcceptEdits 可编辑文件，Yolo 拥有完整工具；不弹审批，Ask 类调用在子会话中被拒绝；`[agent].max_depth` 限制嵌套深度；进度通过 `ItemProgress` 回传父工具项；完成后触发 `subagent_stop` hook。

---

## 测试与验证

```bash
cargo fmt --all -- --check
python3 scripts/check-workspace.py
cargo check --workspace --all-targets --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
```

`scripts/check-workspace.py` 校验所有成员继承 `[workspace.lints]`，并用 `cargo metadata` 检查内部生产依赖方向（`protocol/sandbox/skills/mcp` 无内部依赖，`provider/store/client/tui` 仅依赖 `protocol`，`core` 仅依赖其能力 crate，`server` 仅依赖 `core`+`protocol`，`cli` 为组合根；开发依赖单独处理，循环依赖被拒绝）。

当前测试覆盖 11 个 crate 的单元 + 集成测试：

- **protocol / provider**：序列化形状、请求体与 SSE 解析（本地 mock HTTP 服务）、Anthropic/OpenAI 流式文本+工具+思考+usage/cache、DeepSeek `thinking`/`reasoning_effort` 与 OpenAI `reasoning_effort` 请求体、错误分类与重试字段、MockProvider 脚本。
- **sandbox**：策略生成；macOS 上真实 `sandbox-exec` 测试工作区写成功、工作区外写失败、只读模式写失败、禁网；超时/取消杀进程组。
- **skills / store / mcp**：发现优先级、参数展开、指令层级、JSONL 往返、截断尾行/中间坏行/权限错误/重复 ID/缺失父节点/环的区分与拒绝续写、空 leaf 与旧版游标恢复、符号链接/非会话目录删除防护、blob/spill、stdio 握手与工具调用、HTTP JSON/SSE 响应。
- **core**：纯文本回合、工具循环、审批（allow once / session / deny，未知/重复/跨会话错误）、steer/followup 队列与移除、流中取消（就绪信号 + 进程回收）、工具中取消杀进程、压缩成功与失败显式报错、回滚（重复修改多版本、回滚至空分支重启、符号链接中间目录拒绝、补偿失败受损状态）、分叉复制 blob 后删父回滚、子代理持久化子会话、hooks block/stop 与输出上限/超时进程组回收、Plan 只读边界与运行中降权、模式/模型切换、事件回放、fork、并发生产者事件顺序与 lag 恢复/重同步、限流并发创建/加载/删除生命周期、持久化故障注入、共享数据目录跨工作区隔离、`MaxTokens` 自动续写与续写上限、DeepSeek 计价与输出上限、技能资源只读访问、shell 受保护路径读写区分、工具输出密钥脱敏（模型/事件/快照/JSONL/审计全链路）与哈希链并发追加/篡改/尾截断文档行为。
- **tui**：reducer 键位/事件、TestBackend 渲染（用户/流式/工具/diff/审批/侧栏/队列/帮助/窄屏）、滚动缓存与不越界断言。
- **server / client / cli**：鉴权与公开页面、workspace_root 越界拒绝、创建→消息→SSE→审批→完成、409 忙冲突、SSE 回放与实时投递、回滚/fork/模式/模型/队列 HTTP 接口、`ris run` 文本与 JSONL、mock-demo 拒绝诚实性与 yolo 写入、`run --resume/-c` 会话续跑（ID 前缀/最近会话/缺失报错）、`audit verify/list` 与篡改检测、会话前缀操作、MCP CLI 端到端、init/doctor/skills/serve 保护、环境变量覆盖配置。

交叉目标编译检查：

```bash
# 仅语法/类型隔离检查（sandbox crate）
cargo check -p ris-sandbox --target x86_64-pc-windows-msvc
cargo check -p ris-sandbox --target x86_64-unknown-linux-musl

# 完整 CLI 的 Windows x86-64 exe 交叉编译（Zig + cargo-zigbuild）
./scripts/build-windows.sh
cargo win64
```

CI 工作流（push/PR 时触发）：

- `.github/workflows/ci.yml`：Ubuntu x86-64 与 macOS arm64 上执行 fmt、workspace 策略检查（lint 继承与依赖边界）、`cargo check`、clippy 与全部 workspace 测试；
- `.github/workflows/build-macos.yml`：构建并上传 macOS arm64 `ris` 可执行文件；
- `.github/workflows/cross-windows.yml`：Zig 交叉编译并上传 Windows x64 `ris.exe`。

真实终端与浏览器验证已完成：本地 TUI（tmux：审批、工具卡展开、思考展开、slash 补全、状态浮层、退出清理）、远程 TUI（`ris attach`）、真实浏览器 Web UI（token 连接、审批模态框、工具 diff、模式切换与响应式布局）。

---

## 已知限制与后续演进

- **认证模型**：当前是共享 Bearer Token 级别的最小认证，不含多租户账号/RBAC/OAuth；公网部署请依赖 TLS 反向代理与强随机 Token。
- **Windows 沙箱**：只做简化可信声明版本，不提供 OS 级文件系统/网络隔离。
- **Linux 沙箱**：依赖 `bwrap`；缺失时回退 Host 并明确声明 `enforced=false`。
- **图片输入**：协议与 Provider 支持 `InputImage`，但当前 TUI/Web UI 输入框仅支持文本；图片附件可通过 HTTP API 直接提交。
- **持久化恢复**：不保存进行中 Turn 的审批等待现场；进程崩溃后重新加载会话时，截断尾行、中间坏行、重复 ID、缺失父节点、环或悬空权威 leaf 会分别作为 `Truncated`/`Corrupt` 错误显式拒绝加载与续写（不会静默跳过或覆盖原始文件；需手动备份后修复），旧版元数据缺少游标时会一次性修复到最后一条记录；损坏历史不会被静默续写，未完成的 Turn 不会恢复。
- **回滚范围**：仅覆盖 `write`/`edit` 记录的文件变更；Shell 命令产生的副作用不可回滚并在通知中说明。回滚以工作区路径内的普通文件为边界，遇到符号链接或非普通文件会拒绝；Unix 下通过 `openat(O_NOFOLLOW)` 逐级打开目录，非 Unix 平台使用等价的逐步 `symlink_metadata` 检查与原子重命名，无法完全消除 TOCTOU 竞态。
- **MCP**：未实现 OAuth 授权流程；支持通过 `deferred = true`（或 `exposure = "deferred"`）按 server 启用延迟工具发现；用户全局配置中的 stdio server 视为可信，项目 `.ris/config.toml` 中的本地 stdio MCP server 需要 `--trust-project` 授权且绑定配置摘要。
- **Hooks**：已接入 6 类事件（见上文），未提供 `session_start` / `pre_compact` / `post_compact` 事件；项目 Hook 需 `--trust-project` 授权，输出上限 256KiB，超时会终止整个进程组。
- **存储**：`JsonlStore` 适合单机与中小规模部署；多实例共享存储需要替换为数据库/对象存储实现（`SessionStore` trait 已抽象）。
- **审计尾删**：哈希链只能发现中间篡改/删改与重算不一致；删除日志末尾若干条仍可通过 `audit verify`，若需发现尾删需维护独立可信检查点。
- **可演进方向**：Turn 级检查点恢复、SQLite/S3 存储、能力锁级工具并发、Worktree 子代理、Web 端图片上传与多用户鉴权、MCP OAuth、ACP 前端接入。

---

## 文档

- [docs/RESEARCH.md](docs/RESEARCH.md)：对 niya、mote、codex-rs、goose/oi-kit、pi、agy、Claude Code 的调研与 Ris 的 TUI 语法提炼。
- [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)：Crate 分层、领域模型、事件/命令、Turn 状态机、工具/权限/沙箱、Provider、上下文压缩、持久化与回滚、MCP、Hooks、Server/TUI/CLI 与安全模型。
- [docs/PLAN.md](docs/PLAN.md)：分阶段实施计划与验收状态。
