# Ris

**Ris 是一个用 Rust 构建、同时支持 CLI 和 Cloud 的 Agent Runtime。** 它管理会话、模型调用、上下文、工具执行、审批与恢复。宿主选择模型和工具，客户端负责交互与展示。

| 场景 | 入口 | 执行位置 |
|---|---|---|
| CLI | `ris` 启动交互式 TUI，`ris run` 用于脚本和 CI | 默认在本地进程中运行 |
| Cloud | `ris serve` 提供 REST、SSE 和 Web UI，可通过 [Rust 客户端](crates/ris-client) 或 [TypeScript SDK](sdks/ts/README.md) 接入 | 服务端持有会话，客户端可断开后重新连接 |

用 `ris attach` 或 `ris run --remote`，终端也能操作 Cloud 上的会话。应用还可以通过 [RuntimeBuilder](crates/ris-core/tests/builder_and_presets.rs) 在进程内装配自己的 Agent，只开放业务需要的工具。

## 架构分层

依赖方向单向：`ris-protocol` 不依赖内部 crate，能力 crate 互不依赖，`ris-tui` 只依赖协议层，`ris-cli` 是唯一组合根。方框中的 `deps` 列出直接内部生产依赖；图内仅使用 ASCII 字符，避免非终端环境中中英文字符宽度不一致导致错位。

```text
L4  COMPOSITION ROOT
    +----------------------------------------------------------------------------+
    | ris-cli - binary entry, composition root; depends on all crates below      |
    +----------------------------------------------------------------------------+

L3  ENTRY POINTS AND TRANSPORTS
    +----------------------+   +----------------------+   +----------------------+
    | ris-tui              |   | ris-client           |   | ris-server           |
    | terminal UI          |   | HTTP / SSE client    |   | HTTP / SSE / Web UI  |
    | deps: protocol       |   | deps: protocol       |   | deps: core, protocol |
    +----------------------+   +----------------------+   +----------------------+

L2  ORCHESTRATION
    +----------------------------------------------------------------------------+
    | ris-core - runtime, actor, turn, tools, policy, context, audit             |
    | deps: protocol, provider, store, sandbox, mcp, skills                      |
    +----------------------------------------------------------------------------+

L1  CAPABILITIES
    +----------------+  +----------------+  +----------------+  +----------------+
    | ris-provider   |  | ris-store      |  | ris-sandbox    |  | ris-mcp        |
    | model adapters |  | JSONL / blobs  |  | process iso.   |  | MCP client     |
    | deps: protocol |  | deps: protocol |  | deps: none     |  | deps: none     |
    +----------------+  +----------------+  +----------------+  +----------------+

    +----------------+
    | ris-skills     |
    | skill loader   |
    | deps: none     |
    +----------------+

L0  PROTOCOL
    +----------------------------------------------------------------------------+
    | ris-protocol - domain model, events, commands, DTOs, schema rules          |
    | deps: none                                                                 |
    +----------------------------------------------------------------------------+
```

## 快速开始

在仓库根目录使用支持 Rust 2024 edition 的稳定版工具链。以下命令适用于 macOS 和 Linux。

```sh
cargo build --locked -p ris-cli
export PATH="$PWD/target/debug:$PATH"
ris run --provider mock --model mock --quiet "Hello, Ris"
```

内置的 `mock` 模型会回显输入，无需 API 密钥。要体验工具审批，运行 `ris --provider mock --model mock-demo`，输入 `demo`。允许写入后，示例会在当前工作区创建或更新 `ris-demo/hello.txt`。

### 使用真实模型

默认提供商为 Anthropic。通过环境变量 `ANTHROPIC_API_KEY` 提供密钥后，在目标项目中运行以下命令。

```sh
ris doctor
ris models
ris --mode plan
```

在终端界面输入任务。用 `Shift+Tab` 切换权限模式，`Ctrl+P` 打开命令面板，`/help` 查看快捷键。退出后用 `ris -c` 继续当前工作区最近的会话，或用 `ris --resume <ID>` 指定会话。

## CLI 自动化

```sh
ris run --mode plan --json "梳理模块依赖，指出循环依赖风险"
ris run --final-json --output-schema '{"type":"object","required":["summary"]}' \
  '阅读 README，返回一个 JSON 对象，用 summary 字段概括项目用途'
```

| 输出选项 | 标准输出 | 回合结束时的退出码 |
|---|---|---|
| 默认 | 流式文本 | 完成 0，取消 130，其他 1 |
| `--json` | 每行一个事件，适合跟踪进度 | 同默认 |
| `--final-json` | 一个 JSON 对象，包含状态、文本、结构化结果、用量和耗时 | 完成 0，失败 1，取消或中断 2，达到步数或预算上限 3 |

省略任务参数时，`ris run` 从标准输入读取。无头模式会拒绝需要人工审批的调用。用 `ris run --help` 查看工具预设、步数限制和远程选项。结构化输出支持的校验规则见 [Schema 实现](crates/ris-protocol/src/schema.rs)。

## Cloud 服务与远程终端

```sh
ris serve --bind 127.0.0.1:8787 --workspace-root .
```

打开 <http://127.0.0.1:8787>，或在另一个终端执行 `ris attach http://127.0.0.1:8787`。脚本可用 `ris run --remote http://127.0.0.1:8787 "总结项目结构"`。

服务端从 `RIS_SERVER_TOKEN` 读取共享令牌，命令行客户端使用 `RIS_TOKEN`。监听非回环地址时必须配置令牌。共享令牌不区分用户或租户。跨网络部署时，请在网关处理 TLS、身份验证和工作区隔离。

## 配置

`ris init` 在项目中生成 `.ris/config.toml` 和 `AGENTS.md` 模板。配置按内置默认值、用户配置、项目配置、环境变量、命令行参数的顺序覆盖。用户配置默认为 `~/.config/ris/config.toml`，可通过 `XDG_CONFIG_HOME` 或 `--config` 调整。

<details>
<summary>配置示例 · Anthropic、OpenAI 兼容服务与执行限制</summary>

按需保留提供商，并用 `--provider` 和 `--model` 指定账号可用的模型。末尾的 Hook 仅演示语法，可整段删除。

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
models = ["deepseek-chat"]
default_model = "deepseek-chat"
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

## 权限与数据

- 项目配置中的命令 Hook 和本地 stdio MCP 服务默认禁用。审查配置后可用 `--trust-project` 授权。配置内容变更后需要重新授权。
- 用 `ris doctor` 核对沙箱状态。Linux 依赖 bubblewrap，缺失时可能回退到宿主执行。Windows 后端不提供操作系统级文件或网络隔离。
- 会话和审计数据默认保存在 `~/.ris`，可通过 `RIS_HOME` 更改。用户输入和文件快照可能含有敏感信息，请限制数据目录的访问权限。
- `/rewind` 可恢复由 `write` 和 `edit` 记录的文件变更。Shell 命令及外部服务产生的副作用需要单独处理。

## 项目文档

[项目目标](docs/GOALS.md) · [架构](docs/ARCHITECTURE.md) · [实施计划](docs/PLAN.md) · [工程经验](docs/LESSONS.md) · [开发规范与验证命令](AGENTS.md)
