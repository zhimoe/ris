# Ris

**Ris 是一个用 Rust 构建、同时支持本地 CLI 与 Cloud 服务的通用 Agent Runtime。** 终端 TUI、无头脚本与 HTTP/SSE 服务端共享同一套执行内核、工具注册表、权限策略、上下文恢复与持久化存储。

## 核心能力

- **一核多端**：交互式 TUI（`ris`）、无头脚本（`ris -p` / `ris run`）、HTTP/SSE 与 Web UI（`ris serve`）、远程终端接入（`ris attach` / `ris run --remote`）、进程内嵌入（`RuntimeBuilder`）以及 Rust / TypeScript 客户端 SDK。
- **面向长程编码与自动化**：`/goal` 自主验证闭环与抗压缩 Goal Ledger、三级渐进式 413 溢出恢复（L1 工具输出裁剪 → L2 压缩 → L3 折半预算压缩）、截断工具参数自愈与 `max_output_tokens_boost` 回退、语义死循环保护、以及 `FileStateCache` 先读后改检查。
- **纵深防御安全边界**：macOS Seatbelt 与 Linux `bwrap` 子进程沙箱、全模式（含 `yolo`）硬拒绝 `.git` 元数据写入（含符号链接与嵌套 Shell 检测）、`SafeWorkspace`（`O_NOFOLLOW`）文件操作、污点感知重审、流式凭据脱敏与跨会话哈希链审计。
- **开箱即用的工具与工作流**：`read`（含图片与 JSON `select`）、`write`、`edit`、`apply_patch`、`delete_file`、`move_file`、`ls`/`glob`/`grep`、`git_status`/`git_diff`/`git_log`、前后台 `shell`、`web_fetch`/`web_search`、跨会话个人记忆 `memory`、`search_sessions`、`publish_artifact`、`task` 子代理、Skills 与 MCP；TUI 支持 `@file` 补全与展开、`!cmd` 本地 Shell、`/effort`、`/changes`、`/diff`、`/rewind` 预检、两级点击展开与自动 Turn 卷叠。

## 快速开始

需要支持 Rust 2024 edition 的稳定版工具链：

```sh
cargo build --locked -p ris-cli
export PATH="$PWD/target/debug:$PATH"

# 零密钥体验（内置 mock）
ris -m mock/mock -p "Hello, Ris"

# 配置真实模型（支持 DeepSeek、OpenAI、Gemini、Anthropic、OpenRouter、Ollama 及自定义服务）
ris auth login openai
ris doctor
ris
```

### 日常工作流

```sh
# 交互式 TUI（内置 /help、/goal、/effort、/mode、/plan、/changes、/diff、/review、/rewind、/memory）
ris
ris -c                                 # 继续当前工作区最近会话
ris -m openai/gpt-6.3-astra --effort high

# 无头脚本与 CI 自动化
ris -p "总结 @README.md 的核心模块"
ris run --mode plan --json "梳理依赖风险"
ris run --final-json --output-file summary.json --output-schema '{"type":"object","required":["summary"]}' "返回摘要 JSON"
ris run --goal --verify "cargo test --workspace" --cycles 6 "修复鉴权测试"
ris run --image screen.png "描述这张截图里的问题"

# Cloud 服务与远程接入
ris serve --bind 127.0.0.1:8787 --workspace-root .
ris attach http://127.0.0.1:8787
ris run --remote http://127.0.0.1:8787 "总结项目结构"
```

TUI 内输入 `/` 浏览命令（`Tab` 补全 `/cmd` 或 `@file`），`!cmd` 直接运行本地 Shell（Plan 模式下禁用），`Ctrl+P` 打开命令面板，`Shift+Tab` 切换模式，`Ctrl+O`/`Ctrl+T` 展开工具与思考，`Esc` 停止当前回合或 `/goal`。

## 配置与凭据

`ris init` 在项目根目录生成 `.ris/config.toml` 和 `AGENTS.md`。配置覆盖顺序：内置默认 → 用户配置（`~/.config/ris/config.toml`）→ 项目配置（`.ris/config.toml`）→ 环境变量 → CLI 参数。凭据保存在配置同目录的 `auth.json`（Unix `0600`），环境变量优先于磁盘密钥。

<details>
<summary>配置示例 · Provider、权限、沙箱与 Hook</summary>

```toml
[providers.anthropic]
kind = "anthropic"
api_key_env = "ANTHROPIC_API_KEY"

[providers.openai]
kind = "openai_chat"
base_url = "https://api.openai.com/v1"
api_key_env = "OPENAI_API_KEY"

[providers.deepseek]
kind = "openai_chat"
base_url = "https://api.deepseek.com/v1"
api_key_env = "DEEPSEEK_API_KEY"
models = ["deepseek-flash"]
default_model = "deepseek-flash"
reasoning_replay = true

[permissions]
mode = "default"

[sandbox]
mode = "workspace_write"
network = false

[agent]
max_steps = 32

[server]
bind = "127.0.0.1:8787"
max_sessions = 64

[[hooks]]
event = "pre_tool_use"
matcher = "^shell$"
command = "true"
```

</details>

## 安全边界

- **未信任项目隔离**：项目配置中的 Hook、本地 stdio MCP 和新增/改向 provider 连接配置默认禁用；审查后通过 `ris trust` 或 `--trust-project` 授权（绑定配置 SHA-256 摘要，变更后自动失效）。
- **服务边界**：`ris serve` 监听非回环地址时必须设置共享令牌（`RIS_SERVER_TOKEN` / `--token`）。多租户认证、TLS 与租户隔离由外层网关承担。
- **平台沙箱**：macOS 使用 Seatbelt、Linux 使用 `bwrap`；Windows 明确不提供原生 OS 文件/网络沙箱（`ris doctor` 如实报告状态）。
- **数据目录**：会话与审计默认保存在 `~/.ris`（可用 `RIS_HOME` 覆盖）；个人记忆保存在 `~/.config/ris/memories.json`（`0600`）。

## 文档导航

| 文档 | 说明 |
|---|---|
| [AGENTS.md](AGENTS.md) | 贡献者与 AI 代理工程规范、依赖边界与验证门禁 |
| [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) | 模块分层、执行流、持久化与 HTTP/SSE/Mote 兼容契约 |
| [docs/PITFALLS.md](docs/PITFALLS.md) | 踩坑记录与安全/沙箱/恢复/存储/TUI 硬不变量 |
| [sdks/ts/README.md](sdks/ts/README.md) | TypeScript 客户端 SDK |
| [Agent 工具和协议](docs/AGENT_TOOLS.md) | Responses、浏览器、PTY、结构化搜索、A2A 和回退边界 |
