# Agent 工具和协议

## 模型

已有 Chat Completions 配置保持不变。在用户配置中选择 Responses 协议，例如

```toml
[providers.responses]
kind = "openai_responses"
base_url = "https://api.openai.com/v1"
api_key_env = "OPENAI_API_KEY"
models = ["gpt-5"]
default_model = "gpt-5"
```

用 `ris -m responses/gpt-5` 选择。也接受以 `/responses` 结尾的地址。适配器使用 SSE 和 `store=false`，发送本地历史、图片、函数和函数结果，按模型回放加密推理，统计缓存及推理 token。未收到完成事件的连接按中断处理。没有接入 OpenAI 托管工具或服务端会话。

## 工作区与回退

- 访问明确路径时按目录加载 AGENTS.override.md、AGENTS.md、RIS.md、CLAUDE.md，每层取首个命中。目录指令在策略放行后按首次出现顺序缓存于会话中（跨回合保留且不重排以保持 KV 缓存稳定），上限 32 KiB。第一次直接修改遇到新规则时，先让模型读取规则，再重新发起修改。Shell 脚本内部访问的路径无法提前推断。
- 子代理通过文件工具和前台 Shell 产生的变更进入父会话。回退仍使用内容哈希校验，文件在命令结束后另有修改会触发冲突。
- 前台 Shell 在命令前后比较常规文件，单文件上限 4 MiB，总计 32 MiB，最多 10000 个文件。超限或扫描失败会在工具输出提示无法回退该命令。排除符号链接、Ris 数据目录、.git、.ris、.ris-data、.env 前缀、常见凭据和构建目录等，完整列表见 [checkpoint.rs](../crates/ris-core/src/checkpoint.rs)。
- 快照只能识别内容差异。命令运行期间，其他进程或用户对同一工作区的修改也可能被计入。建议单独工作区，先用 `/rewind preview` 检查。文件权限、目录、后台任务、PTY、验证命令及外部副作用不在该快照范围内。
- `/goal` 保存周期与最终状态。重启后重新加载会话时，未完成目标标为 blocked，检查现场后显式重启。连续相同的验证失败达到 `max(3, no_progress_limit)` 次会停止，即便每轮都改了文件。无进展保护独立生效。

## Skills

项目和用户目录依次发现 .ris/skills、.agents/skills、.claude/skills 和 .codex/skills。支持多行 YAML 描述和列表。标记 `disable-model-invocation: true` 的 Skill 不进入模型目录，模型按名调用也会被拒绝。用户仍可用 `ris skills show` 查看。实验性 `allowed-tools` 支持空格、逗号及 YAML 列表，作为工具声明提供给模型，不自动授予权限或覆盖权限规则。Skill 文件本身不承担保密功能。

## 终端与代码工具

- Unix 下 `shell({"command":"python3 -i","pty":true})` 启动 120 × 32 终端。用返回的 task_id 调用 `write_stdin({"task_id":"bg_1","chars":"print(42)\n"})`，通过 shell_output 和 shell_kill 查看及终止。输入会进入工具历史，不要传入口令。交互程序会解释输入，需按执行程序本身的权限风险审批。
- `git_inspect` 支持 branches、worktrees、show、blame、changed_files、diff_base。revision 默认 HEAD。diff_base 使用指定分支与 HEAD 的共同祖先，changed_files 比较指定版本与工作区。未跟踪文件用 git_status。保留 Git 元数据写保护。
- 在 PATH 安装 ast-grep 后调用 `ast_search({"language":"rust","pattern":"Some($X)","path":"src"})`，返回文件、从 1 开始的行列、匹配文本和截断标记。仅查询，使用内置语言解析器。

## 浏览器

在 PATH 安装 agent-browser 和可用的 Chromium/Chrome。允许沙箱网络，并在配置中设置 `[sandbox].browser_domains` 或启动 Ris 前通过环境变量明确授权主机，例如 `RIS_BROWSER_DOMAINS=127.0.0.1,localhost ris`。列表不含协议和端口，授权涉及这些主机的所有端口。仅授权受信任主机，域名限制无法代替网络隔离。默认不连接个人 Chrome。

调用 `browser` 时先用 `{"action":"open","url":"http://127.0.0.1:3000"}`，然后 snapshot、click、fill、press、scroll、wait、console、errors、network、screenshot 或 close。截图直接返回模型，文本按不可信内容处理。会话按 Ris session 分开，空闲 3 分钟退出。沙箱可能禁止启动浏览器，工具不会自动放宽策略。不要提交敏感输入。

## A2A 1.0 文本接口

通过 `[server].a2a_base_url`、`ris serve --a2a-base-url http://127.0.0.1:8787` 或环境变量 `RIS_A2A_BASE_URL=http://127.0.0.1:8787` 启动 `ris serve`。默认关闭。公开发现路径为 `/.well-known/agent-card.json`，JSON-RPC 入口为 `/v1/a2a`，沿用服务端 Bearer 认证和工作区权限。仅向可信调用者授权，服务没有租户隔离。

```json
{"jsonrpc":"2.0","id":1,"method":"SendMessage","params":{"message":{"role":"ROLE_USER","messageId":"example-1","parts":[{"text":"列出项目结构"}]},"configuration":{"returnImmediately":true}}}
```

默认等待完成或需要交互。每个 turn 对应一个任务。用 GetTask、CancelTask 和 `params.id` 查询或取消，后续消息可带 message.contextId。仅同一上下文内通过 messageId 去重，无 contextId 的请求会创建新会话。需要审批或回答问题时用 Ris 原生接口处理。不含跨服务客户端、文件、流式订阅及推送。
