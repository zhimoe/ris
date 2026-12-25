# Ris 踩坑记录与硬不变量

本文件只保留**代码无法一目了然、但一旦违背就会引入真实安全漏洞、数据损坏或体验回归**的踩坑经验与硬边界。修改对应模块前请先核对。

---

## 1. 安全、策略、污点与 OS 沙箱

- **`.git` 元数据是全模式硬拒绝边界**：即使在 `yolo` 或 `plan` 模式下，直接写工具（`write`/`edit`/`delete_file`/`move_file`/`apply_patch`，含工作区内符号链接指向 `.git/...`）和 Shell 写入（重定向、`tee`/`cp`/`mv`/`rm`/`dd`/`patch`/`sed -i`/`perl -i`/`awk -i`/`find -delete/-exec`、修改配置的 `git config`、`sh -c`/`eval` 嵌套、wrapper 如 `env`/`sudo`/`timeout`/`xargs`、Python/Node 解释器写入、`r\m .g"i"t` 引号/反斜杠混淆）都必须在 [shell_classify.rs](../crates/ris-core/src/shell_classify.rs) 和 [policy.rs](../crates/ris-core/src/policy.rs) 直接拒绝。OS 沙箱在 `workspace_write` 下同步将 `.git/config`、`.git/config.worktree`、`.git/hooks` 及 `~/.gitconfig`/`~/.config/git` 设为只读。只读查询（`git status`、`git diff`、`git config --list`、`cat .git/HEAD`）放行。
- **工作区文件写入必须经由 `SafeWorkspace`（防 TOCTOU 符号链接逃逸）**：路径预检后目录仍可能被替换为符号链接；`write`/`edit`/`delete_file`/`move_file`/`apply_patch` 与 `rewind` 必须经 [safe_fs.rs](../crates/ris-core/src/safe_fs.rs)（Unix 上 `openat(O_NOFOLLOW|O_DIRECTORY)` + `fstatat(AT_SYMLINK_NOFOLLOW)` + `renameat`/`unlinkat`）操作，禁止退回裸 `std::fs::write`/`rename`。
- **`PermissionMode::AcceptEdits` 与提示词必须严格同步**：`AcceptEdits` 只自动放行工作区文件编辑，对 `Exec`/`Network`/`External` 必须 `Ask`；修改策略矩阵后必须核对 [prompt.rs](../crates/ris-core/src/prompt.rs) 中的 `mode_prompts_match_policy_matrix` 测试（测试必须覆盖普通 `cargo test`，不能只测 `git reset --hard` 以免只命中 `destructive_command` 阶段）。
- **macOS Seatbelt 的三条隐坑**：
  1. Seatbelt SBPL 采用**后匹配规则覆盖先匹配规则（last-match wins）**，因此 `.git/config`、`.git/config.worktree`、`.git/hooks` 的 `(deny file-write*)` 必须写在 `(allow file-write* (subpath <workspace>))` **之后**。
  2. 当工作区位于 `/tmp` 或 `$TMPDIR`（常见于临时目录测试和云端沙箱）时，绝不能把 `/tmp`/`$TMPDIR` 整根放行写入，否则子进程可逃逸到兄弟目录；由 [sandbox/mod.rs](../crates/ris-core/src/sandbox/mod.rs) 的 `temp_root_allowed` + 独立 `ris-tmp-*` scratch 目录隔离。
  3. `HOME` 为符号链接时必须同时 deny 规范化路径与原始路径，否则凭据目录保护（`~/.ssh`、`~/.aws`、`~/.gnupg`、`~/.kube`、`~/.netrc`、`auth.json`）会被绕过。
- **Linux `bwrap` 与 Windows 边界**：容器环境安装了 `bwrap` 不等于可用（非特权容器/默认 seccomp 常禁止 user namespace）；Windows 明确不做原生 OS 文件/网络沙箱（`SandboxInfo.enforced = false` 如实上报，依赖应用层策略与审批）。
- **污点（Taint）追踪与 `<untrusted-data>` 边界**：
  - `web_fetch`、`web_search` 与外部 MCP 输出必须经 `frame_untrusted_data` 包裹并转义内部 `</untrusted-data>` 闭合标签，同时标记当前回合为 tainted。
  - 回合被污点标记后，`auto`/`accept-edits` 模式下外发网络、变更型外部工具及具网络出口/敏感环境变量风险的 Shell 必须重审；`web_search` 与沙箱内纯本地测试命令（如 `cargo test`/`git status`）或 `sandbox.network = false` 的非敏感本地命令不额外阻塞。
  - `web_fetch` 会话持续授权按公开 HTTPS **origin** 作用域隔离（带自定义 header/认证/非 GET-HEAD/私网主机退回精确签名）。
- **流式凭据脱敏防跨块泄漏**：绝不能对单个 SSE delta 做无状态正则替换（秘钥会被拆成 `"sk-"` + `"..."` 逃逸）。[redact.rs](../crates/ris-core/src/redact.rs) 的 `StreamRedactor` 为思考流与正文流各自维护有界尾缓冲，超过 `16 KiB` 触发熔断输出 `[REDACTED]`，同时自动注册配置中的字面 API Key。
- **项目配置也是执行入口**：未信任项目中的命令 Hook、本地 stdio MCP 和新增/重指向 provider 连接配置默认禁用；信任记录绑定规范化工作区路径与 `.ris/config.toml` SHA-256 摘要，配置变更后必须重新授权（`ris trust` 或 `--trust-project`）。
- **个人记忆防泄露**：[memory.rs](../crates/ris-core/src/memory.rs)（`~/.config/ris/memories.json`，Unix `0600`，单条 ≤500 字，注入 ≤30 条 / 4 KiB）自动拒绝疑似 API Key、密码、私钥或验证码。

---

## 2. 引擎、LLM 与长程恢复

- **HTTP 413 必须无条件归类为 `ContextLengthExceeded`**：反向代理或网关返回的裸 413 响应体未必包含英文报错子串，[provider/error.rs](../crates/ris-core/src/provider/error.rs) 必须直接把状态码 `413` 归入上下文溢出。
- **三级 413 恢复顺序不可颠倒**：命中上下文溢出时依次尝试：
  1. **L1（零 LLM 成本）**：`prune_tool_results_aggressive` 就地裁剪早于最近 2 轮的大块成功工具输出并立即重试；
  2. **L2**：标准结构化压缩 `compact_session`；
  3. **L3**：折半输入预算兜底压缩 `compact_session_with_input_limit`（防止压缩器自身再撞 413）。
  - 压缩摘要失败**绝不静默回退为本地截断**，连续失败达到 `compact_max_failures`（默认 2）必须显式报错。
- **截断工具参数与 `max_output_tokens_boost` 回退**：触发 `MaxTokens` 且存在未完成或 `null` 工具参数时，启用 `max_output_tokens_boost`（默认 `8192`，上限受 provider max/32768 约束）并引导模型拆分为小块 `edit`/`apply_patch`（最多 3 次）；若上游拒绝提升后的上限，自动回退原预算重试。
- **子代理权限与 `FileStateCache` 隔离陷阱**：
  - `read_only = false` 的子代理在父会话为 `Default`（auto）模式时必须继承父级模式，绝不能落入 `_ => PermissionMode::Plan` 静默降权。
  - 子代理必须获得 `FileStateCache::snapshot_clone()` 独立副本，禁止与父会话共享同一 `Arc<FileStateCache>`，防止绕过先读后改或并发竞态。
  - `rewind` 完成后必须清空并重建 `FileStateCache`，否则后续合法编辑会误报外部修改冲突。
- **Prompt KV Cache 稳定性**：[prompt.rs](../crates/ris-core/src/prompt.rs) 将静态前缀（Identity、`# Project instructions`、`# Available skills`）放在最前，易变块（`## Environment`、日期、模式、`<personal_memory>`、`[Active Goal Ledger]`）放在尾部；工具列表严格按 `Built-in -> Eager MCP -> Deferred MCP` 分区，新发现的 deferred 工具只追加到尾部。
- **`/goal` 抗多轮压缩漂移**：[compaction.rs](../crates/ris-core/src/compaction.rs) 的 `build_post_compaction_restoration` 与 [turn.rs](../crates/ris-core/src/turn.rs) 的 `assemble_system` 均注入 `[Active Goal Ledger]`（目标、验收命令、里程碑、死胡同），防止多次压缩后丢失原始验收标准。验收命令始终经 `PolicyEngine` 与 `Sandbox` 执行，绝不私自提权。
- **语义循环保护**：[turn.rs](../crates/ris-core/src/turn.rs) 的 `LoopGuard` 同时检测 12 步滑动窗内 4 次精确重复、同一错误指纹（3 次提醒 / 5 次熔断）以及未通过校验命令前的单文件连续 5 次编辑振荡。

---

## 3. 持久化、队列、回退与审计

- **两步提交的崩溃窗口**：存储层在会话锁内先追加 `events.jsonl` 再原子替换 `runtime.json`。两步之间进程崩溃时事件可能领先于运行状态；客户端应结合 `Idempotency-Key` 与 `/v1/sessions/{id}/runs` 核对状态，避免盲目重复外部副作用。
- **重启与模式变更使审批失效**：服务重启或权限模式变更后，待处理的旧审批立即失效并丢弃；中断且存在未知外部副作用的回合记为 `interrupted`，**禁止自动重放**，需显式调用 `/runs/{turn_id}/retry`（必要时传 `confirm_side_effects=true`）。
- **回退与分叉完整生命周期**：
  - 同一文件经历 A → B → C 时，`fold_file_changes` 用最新版本 C 校验磁盘冲突，用最早修改前版本 A 恢复内容；元数据提交失败时执行补偿，补偿失败必须在错误中列出受损路径。
  - 回到首条消息之前产生合法空分支，由 `SessionMeta.leaf_authoritative` 区分“显式空分支”与“旧格式缺少游标”。
  - `fork_session` 必须校验并复制父会话引用的全部快照 blob，确保父会话删除后子会话仍可无损回退。
- **审计校验边界**：`ris audit verify` 校验现存哈希链完整性，但删除末尾若干条后剩余记录仍可通过校验；防尾部截断需要外部独立保存检查点。
- **Mote 兼容层语义边界**：[compat_mote.rs](../crates/ris-server/src/compat_mote.rs) 省略提交模式时默认 `StartOrReject`（忙返回 409，而非 `StartOrSteer`），`enqueue` 映射为持久 `SubmitMode::Enqueue`，权限 `auto` 映射为 `PermissionMode::Default`（绝不映射到 `Yolo`）。

---

## 4. TUI、CLI 与跨平台终端

- **终端安全符号集（与 Mote 共享硬规则）**：行首状态与思考图标（`✧`/`✦`、`⣾⣷⣯⣟⡿⢿⣻⣽`/`◌`、`✓`/`✗`/`⊘`/`!`）必须满足 Unicode `EAW=N` 且非 Emoji，**严禁**使用 `EAW=A` 歧义宽度字符（`◈`/`★`/`☆`/`●`/`○`/`◆`）或每行叠加双图标，避免 CJK 终端错位撕裂。运行中 spinner 必须严格保持 8 点盲文空白点位顺时针轮转顺序 `⣾ ⣷ ⣯ ⣟ ⡿ ⢿ ⣻ ⣽`（不可乱序，且禁用缺底行的 6 点盲文 `⠋..⠏` 以免相对 ASCII 视觉偏高）。
- **历史重绘与控制序列过滤**：[text.rs](../crates/ris-tui/src/text.rs) 必须在入历史、渲染和工具展开前剥离外部 CSI/OSC/控制序列，防止 Shell 输出里的清屏序列在滚回历史时清空物理屏幕。
- **会话切换与同会话重同步状态区分**：切换到不同会话时必须清空 `expanded_turns` 与 `expanded_items`（防止状态泄漏到新会话）；同会话快照重同步时保留用户当前滚动位置，不强制跳回底部。
- **斜杠命令精确匹配与忙时守卫**：[command.rs](../crates/ris-tui/src/command.rs) 将精确匹配排在前缀匹配之前（避免 `/mode` 被 `/model` 劫持）；`/mode`/`/status`/`/goal status|stop`/`/effort`/`/changes` 等可在回合运行中执行，而 `/new`/`/clear`/`/sessions`/`/resume` 在运行中拒绝静默切换，避免丢弃活跃回合。
- **CLI 参数与退休子命令约定**：根命令禁止增加吞噬未知词的自由位置参数，否则 `ris login` / `ris logout` 等已退休命令无法以退出码 `2` 被 Clap 拒绝（无头快捷入口统一使用 `-p`/`--print`）；所有公开参数必须提供帮助文案并在 40 列窄终端下通过 [help.rs](../crates/ris-cli/src/help.rs) 折行测试。
- **多行粘贴、输入法与退出恢复**：启用 Bracketed Paste 并保留旧终端快速回车/反斜杠续行兜底，确保多行粘贴与中文选词不误提交；正常与异常退出均恢复终端模式、光标与鼠标追踪。
