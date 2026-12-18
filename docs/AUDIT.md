# Ris 全仓工程化审计

2026-12-18 · 原始审计基线 `f5835cb` 及当时工作区 · 文档引用校准至 `90cbc53`

优先把会话目录、工作区信任、权限降级和回滚一致性转化为程序强制执行的约束。实施前须获得确认，以下修复和验收均为计划。

## 范围与证据

原审计覆盖 11 个 Rust crate、86 个已跟踪文件、约 3.28 万行，以及 README、架构文档、脚本、工作流和运行时提示词。采用静态调用链追踪、清单依赖检查、标识符引用扫描和测试交叉核对。原审计的 `cargo fmt --all -- --check` 通过。未执行类型检查、Clippy、测试、动态安全复现或性能基准。并发与平台风险需要回归测试验证，公开 API 候选需核实外部消费者。

**版本变化** — `20a6a61` 已纳入 CI、macOS 和 Windows 构建，`90cbc53` 隔离了压缩测试的全局 Skills 上下文。下文保留原编号，更新 P2-04 和受影响行号。未核实远端检查结果或分支保护设置。

| 等级 | 条目 | 判定 |
|---|---:|---|
| P0 | 4 | 可能越权执行、越界操作或严重数据损失 |
| P1 | 11 | 核心状态、权限、一致性或可靠性缺陷 |
| P2 | 11 | 工程约束、测试、架构和反馈风险，含 1 项部分落实 |
| P3 | 5 | 代码洁净度、文档和 Agent 指导 |

共 31 项。路径相对仓库根目录。每项验收均需同时满足文末的通用门禁。

## P0 · 优先阻断

### P0-01 会话 ID 可直接参与递归删除

- **位置** `crates/ris-protocol/src/ids.rs:9`、`crates/ris-protocol/src/ids.rs:41-62`、`crates/ris-server/src/lib.rs:261-265`、`crates/ris-store/src/jsonl.rs:27-28`、`crates/ris-store/src/jsonl.rs:200-206`
- **风险** 公开字符串、不可失败的解析和透明反序列化允许非法 ID。删除前仅检查拼接结果是否为目录，存储层缺少根目录约束。HTTP 的具体可达性取决于路由解码。
- **最小修复** 私有化 SessionId，统一校验构造、解析和反序列化。存储层独立约束路径组件、链接及目标会话身份。CLI 前缀仅用于查询。
- **验收** 非法 ID 经 HTTP 返回 400，经 Serde 和存储接口均被拒绝。临时目录外部哨兵不变，合法历史会话可加载及删除。

### P0-02 历史会话绕过当前工作区边界

- **位置** `crates/ris-core/src/runtime.rs:288-314`、`crates/ris-core/src/runtime.rs:382-405`、`crates/ris-core/src/runtime.rs:584`、`crates/ris-core/src/runtime.rs:601-619`、`README.md:399`
- **风险** 创建时验证 cwd，加载时直接以持久化 cwd 建立策略和沙箱。共享数据目录时可能暴露其他工作区的历史和执行环境。
- **最小修复** 引入校验后的工作区路径类型。创建、加载、列举、分叉、删除共用根目录检查，解析失败即拒绝。
- **验收** 两个工作区共享数据目录时不能跨区列举、查看、提交或删除。历史目录被替换为越界链接后拒绝加载。

### P0-03 项目配置可隐式启动宿主命令

- **位置** `crates/ris-core/src/config.rs:323`、`crates/ris-core/src/config.rs:477-485`、`crates/ris-core/src/runtime.rs:619`、`crates/ris-core/src/turn.rs:166-170`、`crates/ris-core/src/hooks.rs:143-174`、`README.md:409-413`
- **风险** 项目和用户配置直接合并。提交消息可触发项目定义的 Hook，执行路径独立于普通工具审批。未见项目可信状态校验。
- **最小修复** 保留配置来源，默认禁用未授权项目的可执行配置。信任绑定规范化路径和配置摘要。同步检查本地 MCP 启动入口。
- **验收** 未信任项目在交互、无头和 Plan 模式均不能自动启动项目 Hook 或本地 MCP。配置变化使授权失效，用户全局配置仍可用。

### P0-04 回滚缺少真实文件系统边界

- **位置** `crates/ris-core/src/runtime.rs:1034-1064`、`crates/ris-core/src/runtime.rs:1105-1121`、`crates/ris-core/src/runtime.rs:1151-1156`
- **风险** 词法检查无法识别中间目录的链接重定向。预检与恢复之间目录也可能发生变化，导致越界读取、写入或删除。
- **最小修复** 复用受限文件操作接口，以可信根目录为锚点逐级打开目录，操作时禁止跟随越界链接，覆盖创建、替换和删除。
- **验收** 分别在预检前及预检后替换中间目录，操作被拒绝且外部文件内容、权限及修改时间不变。正常回滚通过。

## P1 · 核心正确性与可靠性

### P1-01 同一路径多次修改的回滚目标错误

- **位置** `crates/ris-core/src/runtime.rs:1087-1101`、`crates/ris-core/tests/runtime.rs:866-888`
- **风险** 逆序遍历只在首次遇到路径时记录两个哈希，跨多次修改可能只撤销最后一次。
- **最小修复** 保留最新 after_hash 作为冲突检查值，持续更新目标为最早 before_hash。
- **验收** A → B → C → D 可分别恢复至各版本，覆盖创建、删除和重建。

### P1-02 回滚至空历史后重启会恢复旧记录

- **位置** `crates/ris-core/src/runtime.rs:585-597`、`crates/ris-core/src/runtime.rs:1085`、`crates/ris-store/src/jsonl.rs:131-137`
- **风险** 撤销首条消息产生合法空 leaf，存储和 Actor 初始化又将它改成最后一条记录。
- **最小修复** 分开表示合法空分支、元数据缺失及悬空游标，统一恢复入口。
- **验收** 回滚首条消息后重启仍为空，新消息没有被撤销的父节点。

### P1-03 Fork 未复制恢复文件所需的 Blob

- **位置** `crates/ris-core/src/runtime.rs:462-478`、`crates/ris-core/src/runtime.rs:1134-1140`、`crates/ris-store/src/jsonl.rs:210-236`
- **风险** 分叉仅复制活动历史，回滚却从新会话目录读取快照。
- **最小修复** 分叉时按引用去重复制并验证 Blob，复制失败不发布新会话。
- **验收** 修改后分叉，再删除父会话并重启，子会话仍能恢复文件。

### P1-04 持久化失败后内存继续推进

- **位置** `crates/ris-core/src/shared.rs:318-348`、`crates/ris-core/src/shared.rs:368-393`、`crates/ris-core/src/shared.rs:416-424`、`crates/ris-core/src/runtime.rs:918-922`
- **风险** 先修改内存，保存失败仍可能发布完成事件。模式变更失败也可能保留新权限。
- **最小修复** 构造候选状态，保存成功后提交并发布。部分写入导致状态不明时暂停副作用并报告恢复需求。
- **验收** 注入磁盘满、权限错误和元数据失败，API、事件、当前快照及重启结果一致，无虚假成功。

### P1-05 运行中降权未使旧执行计划失效

- **位置** `crates/ris-core/src/turn.rs:561`、`crates/ris-core/src/turn.rs:1241`、`crates/ris-core/src/turn.rs:1471-1474`、`crates/ris-core/src/turn.rs:1514-1520`、`crates/ris-core/src/runtime.rs:918-922`
- **风险** 批次使用准备阶段捕获的模式，重新评估仍复用旧策略。切至 Plan 后尚未启动的修改可能沿用旧权限。
- **最小修复** 将授权与启动按权限版本串行化，在审批返回和实际启动前校验当前策略，撤销过期计划。
- **验收** 在推理中、同批工具之间、等待审批时切至 Plan，降权完成后无新修改启动。

### P1-06 会话容量存在竞态和绕过路径

- **位置** `crates/ris-core/src/runtime.rs:362-393`、`crates/ris-core/src/runtime.rs:445-478`、`README.md:483`
- **风险** 创建的计数和插入之间有异步等待，加载和分叉缺少同一上限。
- **最小修复** 统一预留活动容量，创建失败及关闭时释放许可，复用已有句柄不重复扣减。
- **验收** 上限 2 时并发 20 个创建、加载及分叉请求，峰值不超过 2，超限返回 409，失败后容量可复用。

### P1-07 加载与删除缺少生命周期互斥

- **位置** `crates/ris-core/src/runtime.rs:382-394`、`crates/ris-core/src/runtime.rs:436-442`、`crates/ris-core/src/runtime.rs:673`
- **风险** 加载先启动 Actor 再去重，删除先移出注册表再等待关闭，期间可重新加载。
- **最小修复** 按 SessionId 串行化 Loading、Active、Closing、Deleted 的转换，删除失败显式恢复状态。
- **验收** 使用同步屏障并发加载、提交和删除，每个 ID 最多一个有效 Actor，删除后无活动句柄。

### P1-08 序号分配和事件广播顺序可能不同

- **位置** `crates/ris-core/src/shared.rs:58-70`、`crates/ris-core/src/shared.rs:96-113`、`crates/ris-server/src/lib.rs:455-469`、`README.md:688`
- **风险** 锁内编号、锁外广播可能造成逆序，订阅端按游标丢弃迟到事件。本地 Lagged 直接跳过，可能遗漏审批或终态。
- **最小修复** 在同一临界区编号、写回放缓冲并同步广播。所有消费者遇到缺口均回放或要求重同步。
- **验收** 多生产者下实时序列与回放一致。慢消费者可恢复或显式收到重同步信号。

### P1-09 JSONL 损坏被当作正常历史

- **位置** `crates/ris-store/src/jsonl.rs:92-97`、`crates/ris-store/src/jsonl.rs:113-137`、`crates/ris-store/src/lib.rs:82-101`
- **风险** 打开失败统一映射为不存在，读错误提前结束，坏行被跳过。循环和缺失父节点返回不完整路径。
- **最小修复** 区分 I/O、缺失、末尾半行及中间损坏。校验历史结构，显式恢复前保留原始文件。
- **验收** 权限错误、截断、中间坏行、重复 ID、缺失父节点和环均可区分，损坏历史不会被静默续写。

### P1-10 文件恢复和会话游标缺少统一提交边界

- **位置** `crates/ris-core/src/runtime.rs:1057-1064`、`crates/ris-core/src/runtime.rs:1149-1187`
- **风险** 文件恢复后更新元数据失败会留下不一致，补偿错误被忽略。Windows 先删除再重命名存在丢失窗口。
- **最小修复** 将元数据提交纳入补偿，保留替换前备份，记录失败路径和恢复计划。
- **验收** 逐步注入文件写入、重命名、元数据及补偿失败。结果完整提交或恢复原状，无法恢复时报告明确的受损状态。

### P1-11 审计链的并发写入和完整性承诺

- **位置** `crates/ris-core/src/audit.rs:70-79`、`crates/ris-core/src/audit.rs:107-141`、`crates/ris-core/src/audit.rs:310-331`、`README.md:711`
- **风险** 多进程各自维护链尾可能重复编号，序列化失败静默返回。仅检查现存链无法识别合法前缀被截短。
- **最小修复** 单写入者或跨进程锁内同步链尾，显式记录失败。收窄文档保证，若需发现尾删则维护独立可信检查点。
- **验收** 两进程并发追加后校验通过；中间篡改、尾部截断和写入失败的行为分别符合文档。

## P2 · 工程约束与反馈闭环

### P2-01 提交结果可表达非法状态

- **位置** `crates/ris-protocol/src/command.rs:78-95`
- **风险** 结果类型加三个独立可选字段，允许 Started 缺少 turn_id 或同时携带互斥字段。
- **最小修复** 使用以 result 为标签的枚举。Started 持有 TurnId，Steered 和 Queued 持有 QueueId，Rejected 持有 reason。严格反序列化并保留合法 JSON 格式。
- **验收** 非法组合无法构造，缺失或冲突字段被拒绝，合法协议快照与旧客户端兼容。

### P2-02 无效审批和提问响应返回成功

- **位置** `crates/ris-core/src/shared.rs:643-644`、`crates/ris-core/src/shared.rs:737-738`、`crates/ris-core/src/runtime.rs:898-916`、`crates/ris-server/src/lib.rs:302-343`
- **风险** Actor 忽略 resolve 返回值，无活动 Turn 时仍回成功。
- **最小修复** 传递领域错误，区分不存在和已失效，映射到 404 或 409。
- **验收** 错误 ID、重复提交、跨会话和取消后响应均不返回成功，每个请求最多消费一次。

### P2-03 Workspace 缺少统一 lint 策略

- **位置** `Cargo.toml:1-9`、`crates/ris-core/Cargo.toml:1-7`、`README.md:724-726`
- **风险** CI 已拒绝警告，但没有统一声明额外 lint 或检查成员继承。
- **最小修复** 增加 workspace.lints 和成员继承检查。优先拒绝 unused_must_use、unreachable_pub、unexpected_cfgs、unsafe_op_in_unsafe_fn，以及 Clippy 的 await_holding_lock、let_underscore_future、dbg_macro、todo。生产代码逐步收紧 unwrap_used 和 expect_used，底层 unsafe 注明安全前提。
- **验收** 新成员未继承策略或违规样例均能触发 CI 失败，局部豁免有原因和范围。

### P2-04 CI 门禁覆盖与合并约束（部分落实）

- **位置** `.github/workflows/ci.yml:15-41`、`.github/workflows/build-macos.yml:17-36`、`.github/workflows/cross-windows.yml:27-46`、`scripts/build-windows.sh:97-107`
- **风险** 原审计仅见 Windows 交叉构建。当前已配置 Ubuntu/macOS 的 fmt、Clippy、测试和缓存，另有双平台构建。尚无独立 cargo check 步骤，无法从仓库确认失败检查是否阻止合并。
- **最小修复** 复用现有 CI 补齐独立类型检查和依赖边界检查，核对必需检查设置，避免重复创建工作流。
- **验收** PR 各检查结果可见，失败时阻止合并，平台构建产物通过相应校验。

### P2-05 依赖方向缺少机械检查

- **位置** `Cargo.toml:43-53`、`crates/ris-cli/Cargo.toml:12-21`、`crates/ris-server/Cargo.toml:8-10`、`crates/ris-server/src/lib.rs:55`
- **风险** 清单中未见内部生产依赖环。Server 直接匹配存储错误，HTTP 层依赖存储细节。CLI 组装职责使其依赖全部内部库。
- **最小修复** Core 转换存储错误，用 cargo metadata 检查下列允许边，开发依赖单独处理。
- **验收** 人为加入越层边时输出来源、目标及违反的规则，循环依赖被构建或图检查拒绝。

| 来源 | 建议允许的内部生产依赖 |
|---|---|
| protocol、sandbox、skills、mcp | 无 |
| provider、store、client、tui | protocol |
| core | protocol、provider、sandbox、mcp、skills、store |
| server | core、protocol |
| cli | 应用组装需要的内部 crate |

### P2-06 模块职责集中

- **位置** `crates/ris-tui/src/render.rs:1`、`crates/ris-tui/src/app.rs:1`、`crates/ris-core/src/turn.rs:1`、`crates/ris-core/src/tools/fs.rs:1`、`crates/ris-core/src/config.rs:1`、`crates/ris-core/src/runtime.rs:1`
- **风险** 上述模块分别约 2220、2039、1760、1288、1263、1220 行。推理、策略、执行、回滚和生命周期混合，局部改动需理解多个状态转换。
- **最小修复** 优先隔离 runtime 的 rewind、registry，turn 的 inference、tool_execution、subagent 和 config 的 merge。保持接口稳定，按职责逐步抽取。
- **验收** 新模块默认私有，协议和行为测试不变，回滚可独立注入存储与文件系统错误。

### P2-07 取消测试依赖固定延迟

- **位置** `crates/ris-core/tests/runtime.rs:603-621`、`crates/ris-sandbox/src/exec.rs:331-347`
- **风险** 固定等待不能证明目标已启动，外层任务结束也不能证明后代进程退出。
- **最小修复** 用子进程就绪信号替代固定启动延迟，取消后检查进程树，保留有界超时。
- **验收** 不同并发度下重复运行均无残留进程，取消前可证实目标已启动。

### P2-08 测试名称与断言覆盖不符

- **位置** `crates/ris-store/src/lib.rs:239-251`、`crates/ris-core/tests/runtime.rs:867`、`crates/ris-core/tests/runtime.rs:1226-1230`、`crates/ris-cli/tests/cli.rs:434-442`
- **风险** 循环检测测试只构造正常链，部分 Turn 终态被忽略，JSONL 辅助函数跳过坏行。
- **最小修复** 增加环、重复节点和断链样本，统一断言预期 Turn 终态，严格解析全部输出行并报行号。
- **验收** 破坏环检测、插入非法 JSONL 或返回意外 Failed 均使相应测试有界失败并给出原因。

### P2-09 缺少持久化与故障恢复组合测试

- **位置** `crates/ris-core/tests/runtime.rs:846-888`、`crates/ris-core/tests/runtime.rs:1189-1230`、`crates/ris-server/tests/api.rs:373`、`crates/ris-store/src/lib.rs:254-269`
- **风险** 正常流程覆盖无法验证重启、共享目录、部分写入及并发交错。脚本化 Provider 可保留，未发现需要全面移除 Mock 的依据。
- **最小修复** 采用真实临时目录、JsonlStore 和 HTTP Server，故障适配器只替换目标失败点。
- **验收** 自动覆盖回滚重启、多次修改、分叉删父、写失败、并发创删、权限降级、SSE 慢消费者及跨区加载八组场景，断言见对应 P0/P1 项。

### P2-10 异步路径存在同步磁盘操作

- **位置** `crates/ris-store/src/jsonl.rs:86-96`、`crates/ris-store/src/jsonl.rs:142-170`、`crates/ris-core/src/audit.rs:70-79`、`crates/ris-core/src/audit.rs:125-134`、`crates/ris-core/src/runtime.rs:1118-1121`
- **风险** 审计初始化读取整份日志，追加重复打开文件，会话加载和回滚同步读取，可能阻塞执行线程。尚无实测耗时。
- **最小修复** 先测量，再把阻塞操作移到受控线程。审计使用串行写入者并按需读取链尾。
- **验收** 固定数据集对比启动、列表、保存、事件投递的 P50/P95、峰值内存及异步心跳延迟，记录前后结果。

### P2-11 外部任务回收和取消不完整

- **位置** `crates/ris-sandbox/src/exec.rs:183-200`、`crates/ris-sandbox/src/exec.rs:236-244`、`crates/ris-core/src/hooks.rs:183-191`、`crates/ris-core/src/turn.rs:733`、`crates/ris-core/src/turn.rs:932`
- **风险** 超时丢弃读取任务句柄可能留下后台任务，Hook 收集完整输出，重试等待延迟取消。
- **最小修复** 超时后显式终止并等待回收，限制 Hook 输出并清理进程树，重试等待同时监听取消，区分截断和读取异常。
- **验收** 大输出、后代持有管道、Hook 超时和长退避下均可及时取消，重复执行后无持续增长的进程、任务或内存。

## P3 · 代码洁净度、文档与 Agent 判断

### P3-01 占位死代码和 lint 豁免

- **位置** `crates/ris-core/src/runtime.rs:1217-1220`、`crates/ris-mcp/src/manager.rs:356-359`、`crates/ris-sandbox/src/exec.rs:300-303`、`crates/ris-core/src/turn.rs:640`
- **风险** _default_retry_base、_duration_default、_assert_mode_used 及 dead_code 豁免掩盖无用定义。turn 字段用途仍待核实。
- **最小修复** 删除确认无用的函数和导入，逐项复核局部豁免。
- **验收** 无新增警告，剩余豁免均说明理由且范围最小。

### P3-02 公开 API 缺少仓库内引用

- **风险** 标识符扫描得到下列候选，可能增加兼容负担并诱导误用。未确认外部、宏生成或特性条件下的使用情况。
- **最小修复** 核对消费者和兼容承诺，内部接口先降为 pub(crate) 或私有，再由编译器辅助判定。外部 API 需要迁移策略。
- **验收** 保留的公开接口有消费者、明确扩展用途或兼容说明，收紧后所有目标通过检查。

| 位置 | 候选定义 |
|---|---|
| `crates/ris-core/src/config.rs:1110` | parse_provider_list_from_catalog |
| `crates/ris-core/src/shared.rs:300` | replace_item_local |
| `crates/ris-core/src/tools/mod.rs:232` | human_bytes |
| `crates/ris-server/src/lib.rs:503` | server_runtime_config |
| `crates/ris-tui/src/theme.rs:61` | status_style |
| `crates/ris-tui/src/editor.rs:349` | layout_editor |
| `crates/ris-tui/src/text.rs:380` | styled_chars |
| `crates/ris-tui/src/text.rs:384` | push_fg |
| `crates/ris-provider/src/error.rs:74` | is_retryable_any |
| `crates/ris-provider/src/openai_chat.rs:663` | error_from_body |
| `crates/ris-mcp/src/manager.rs:183` | server_names |
| `crates/ris-mcp/src/manager.rs:242` | call_tool_remote |

### P3-03 注释重复操作或夸大保证

- **位置** `crates/ris-core/src/turn.rs:139-141`、`crates/ris-core/src/turn.rs:1471-1473`、`crates/ris-core/src/shared.rs:68`、`crates/ris-core/src/runtime.rs:585`、`crates/ris-core/src/runtime.rs:1087-1089`、`crates/ris-core/src/runtime.rs:1149`
- **风险** 装饰性分隔和步骤复述增加噪音。审批重评估、丢事件恢复及补偿注释未说明限制。
- **最小修复** 去除操作复述，保留哈希含义、锁顺序、权限优先级和平台差异等设计原因，随实现修正保证。
- **验收** 每条关键注释能解释约束来源、失败条件或设计取舍，与对应回归测试一致。

### P3-04 README、配置和 API 契约偏差

- **风险** 下表中的行为差异可能导致调用方高估隔离、恢复和审计保证。
- **最小修复** 用实际解析器校验 README 配置，使用测试 Server 回放 API 示例，补充错误码和恢复限制。
- **验收** 表中每条承诺都有自动化验证或明确的限制说明，示例与真实协议兼容。

| 文档 | 实现或测试 | 差异 |
|---|---|---|
| `README.md:399` | `crates/ris-core/src/runtime.rs:584` | 历史 cwd 未统一验证 |
| `README.md:403` | `crates/ris-core/src/runtime.rs:382-393` | 加载未限制活动数量 |
| `README.md:483` | `crates/ris-core/src/runtime.rs:445-478` | Fork 未统一限制容量 |
| `README.md:511-512` | `crates/ris-core/src/runtime.rs:898-916` | 无效审批与回答缺少失败语义 |
| `README.md:688` | `crates/ris-core/src/shared.rs:96-113` | 并发实时投递可能逆序 |
| `README.md:711` | `crates/ris-core/src/audit.rs:310-331` | 缺少独立尾删检测 |
| `README.md:734` | `crates/ris-core/tests/runtime.rs:846-888` | 回滚测试覆盖范围需说明 |

### P3-05 提示词重复承担可执行约束

- **位置** `crates/ris-core/src/prompt.rs:18-42`、`crates/ris-core/src/policy.rs:154-166`、`crates/ris-core/src/turn.rs:1349-1378`、`crates/ris-core/src/turn.rs:1645-1652`
- **风险** 已跟踪文件中未发现独立 AGENTS.md、SKILL.md、Rules 或 Review 提示词。Runtime 提示词中的权限、并发及子代理描述可能与实际能力漂移。
- **最小修复** 将可判定条件交给下表组件，模式说明由实际能力生成，提示词保留任务判断。
- **验收** 即使模型忽略提示词，越权、越界、并发冲突和过期审批也会被程序阻断。

## Agent 规则分工

| 规则 | 确定性执行位置 | 留给模型的判断 |
|---|---|---|
| 修改前读取 | 文件版本或内容哈希前置条件 | 修改范围 |
| 只读并发、修改串行 | 工具效果描述与调度器 | 任务依赖 |
| Plan 禁写、路径隔离 | 策略引擎、沙箱、受限文件接口 | 目标和方案 |
| 子代理不得越权 | 派生权限及能力集合 | 是否委派 |
| 凭据保护 | 访问控制、脱敏、回归测试 | 内容必要性 |
| 拒绝后不得绕过 | 审批状态机 | 说明限制及可行方案 |
| 避免重复失败 | 调用签名、重试预算 | 分析原因和调整策略 |
| 验证和如实报告 | CI、工具执行记录 | 补充业务测试、解释剩余风险 |
| 格式、分层、废弃接口 | rustfmt、依赖图、编译器和 Clippy | 架构取舍和迁移 |

建议仓库级指导仅保留六项判断原则：明确目标、授权和兼容要求；选择解决根因的最小改动；说明一致性、安全和维护取舍；确认影响结果的业务歧义；依据失败信息调整方案；交付时报告真实验证结果和剩余风险。

## 运行时不变量与日志

| 编号 | 必须始终成立 | 强制位置 |
|---|---|---|
| INV-01 | 会话 ID 仅指向合法会话目录 | Protocol、Store |
| INV-02 | 会话 cwd 属于当前授权工作区 | Runtime |
| INV-03 | 每个会话最多一个有效 Actor | 注册表 |
| INV-04 | 活动数量不超过上限 | 注册表 |
| INV-05 | 同会话发布序号严格递增 | EventHub |
| INV-06 | 撤销授权后不能启动新修改 | PolicyEngine |
| INV-07 | 持久化失败不发布提交成功 | SharedSession |
| INV-08 | 非空 leaf 有效，合法空 leaf 保留 | Store |
| INV-09 | 活动历史无环且父链完整 | Store |
| INV-10 | 回滚成功后文件匹配目标版本 | Rewind |
| INV-11 | 分叉会话能独立恢复快照 | Fork |
| INV-12 | 每个审批请求最多消费一次 | 审批注册表 |
| INV-13 | 取消完成后无残留受管执行资源 | Sandbox |
| INV-14 | 未授权项目配置不能启动宿主命令 | Config、Hooks |

生产约束以返回 Result 的运行时检查实现，debug_assert! 仅作开发辅助。复用 tracing，按事件携带 session_id、turn_id、request_id、item_id、operation、phase、error_kind、policy_stage、retry_attempt、duration_ms。覆盖持久化和补偿失败、容量拒绝、权限变动、无效审批、事件缺口及回收异常。日志禁止记录密钥、完整敏感参数和未经脱敏的外部输出。

## 每批验证与反馈

每批先建立回归用例，适用时确认修复前失败。修改限定于一个主题，保留用户改动。每批必须跑通以下命令，检查差异并报告文件、结果、兼容性影响和剩余风险。未获授权不提交、不推送。

```bash
cargo fmt --all -- --check
cargo check --workspace --all-targets --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
```

| 时机 | 反馈内容 |
|---|---|
| 每次 PR | 格式、类型、Clippy、依赖边界、配置示例及 Workspace 测试 |
| 平台相关改动 | Ubuntu、macOS 测试和 Windows 构建，补充 Windows 特有行为测试 |
| PR 及定时 | 依赖漏洞、许可证及禁止依赖 |
| 核心变更及定时 | 并发压力、故障注入、进程回收、启动与存储基准 |

先记录各 crate 冷构建、增量构建及测试耗时。复用现有缓存和平台矩阵，本地先运行受影响 crate 再跑完整门禁。大规模压力场景独立调度，依据实测决定是否引入 cargo-nextest。

## 实施批次（待确认）

| 批次 | 主题 | 关联条目 |
|---|---|---|
| 00 | 验证基线，补齐现有 CI | P2-03、P2-04 |
| 01 | 会话 ID 与工作区隔离 | P0-01、P0-02 |
| 02 | 项目配置可信边界 | P0-03 |
| 03 | 回滚安全、恢复及分叉 | P0-04、P1-01、P1-02、P1-03、P1-10 |
| 04 | 持久化和损坏恢复 | P1-04、P1-09 |
| 05 | 权限切换与审批状态机 | P1-05、P2-02 |
| 06 | Actor 生命周期和事件顺序 | P1-06、P1-07、P1-08 |
| 07 | 审计链、进程回收及取消 | P1-11、P2-11 |
| 08 | 协议类型及依赖边界 | P2-01、P2-05 |
| 09 | 集成测试、故障注入与性能 | P2-07、P2-08、P2-09、P2-10 |
| 10 | 模块拆分及公开 API 收敛 | P2-06、P3-01、P3-02 |
| 11 | 注释、文档及 Agent 规则 | P3-03、P3-04、P3-05 |

## 实施进展（2026-12-18 续作）

在 agy 已完成批次 00–02 的基础上，本次继续完成了以下修复与回归测试：

- **批次 00/08（P2-03、P2-04、P2-05、P2-01）**：`scripts/check-workspace.py` 增加内部生产依赖方向与环检查（`cargo metadata`）；`ris-server` 移除对 `ris-store` 的直接依赖，由 `ris-core` 将存储错误映射为领域错误；`SubmitOutcome` 改为带 `result` 标签的严格枚举并保留旧 JSON 形状；CI 保留 fmt/check/clippy/test + 策略脚本。远端分支保护/必需检查设置无法从仓库核实，仍需仓库管理员确认。
- **批次 03（P0-04、P1-01、P1-02、P1-03、P1-10）**：新增私有 `safe_fs`（Unix 以工作区根 fd 为锚点逐级 `openat(O_NOFOLLOW)`，Windows 等使用逐步 `symlink_metadata` + 原子重命名）与 `rewind` 模块；折叠多次修改（最早 `before_hash` 为目标、最新 `after_hash` 为冲突校验）；`SessionMeta.leaf_authoritative` 区分合法空分支、旧版缺失游标与悬空游标；分叉复制并校验全部引用 blob、失败清理未发布会话；回滚文件与元数据纳入统一补偿边界，补偿失败返回明确受损状态与恢复计划。已覆盖重复修改多版本、回滚至空分支重启、分叉删父重启回滚、符号链接中间目录/文件拒绝且外部文件内容/权限/mtime 不变、写/元数据/补偿故障注入。
- **批次 04（P1-04、P1-09）**：Item/压缩/元数据先构造候选后持久化，失败不发布成功并暂停后续持久化副作用，Turn 以失败终态结束；`StoreError` 区分 `Io`/`Truncated`/`Corrupt`，加载严格校验头部、重复 ID、缺失父节点、环、悬空游标及会话身份；损坏/截断历史拒绝续写；旧版无游标元数据一次性修复。故障注入测试验证 API/事件/快照/重启一致。
- **批次 05（P1-05、P2-02）**：`mode_gate` + `policy_version` 串行化模式切换与工具授权/启动，模式切换取消待定审批；推理中、同批工具间、等待审批时切换 Plan 均阻止后续修改；审批/提问未知或跨会话 ID 返回 404，重复/取消/失效返回 409，每个请求最多消费一次；同时修正了首个推理步骤前误消费 steering 的竞态。
- **批次 06（P1-06、P1-07、P1-08）**：活动会话容量以 `OwnedSemaphorePermit` 统一预留给创建/加载/分叉，失败/删除/关闭释放；按 SessionId 生命周期互斥串行化加载/删除，删除失败显式恢复 Actor；事件序号分配、回放缓冲写入与广播在同一临界区完成，消费者遇到 lag 从缓冲恢复或收到显式 `ResyncRequired`（服务端 SSE 与无头 CLI 均处理重同步）。
- **批次 07（P1-11、P2-11）**：审计追加使用进程内互斥 + 跨进程文件锁并锁内按需读取链尾，失败显式返回/记录；文档明确尾截断无法由现存链校验发现，需外部可信检查点。沙箱超时/取消显式回收子进程与中止读取任务，区分截断与读取错误；Hooks 输出上限 256KiB、超时清理整个进程组；推理退避等待可被取消。取消测试改用就绪信号并校验进程树回收。
- **批次 08/09/10/11 其余项**：`JsonlStore` 阻塞磁盘操作移至 `spawn_blocking` 并增加异步心跳不被阻塞的回归测试；删除确认无用的死代码/占位函数与未使用公开 API；README 更新信任边界、错误码、恢复限制、审计完整性范围与实际测试命令，并新增由真实解析器校验 README 配置示例的测试；新增仓库根 `AGENTS.md`（六项判断原则与确定性执行边界），模式提示词与实际策略矩阵添加一致性测试。

**仍为部分落实/待后续**：P2-04 远端必需检查与分支保护需在 GitHub 设置中核对；P2-06 已抽取 `rewind`/`safe_fs`，runtime 注册表、turn 推理/工具执行/子代理、config merge 的进一步拆分保留为后续渐进重构；P2-10 已完成阻塞 I/O 迁移与心跳延迟回归，完整的固定数据集 P50/P95/内存对比基准尚未形成正式记录；P2-09 的 SSE 慢消费者覆盖位于 EventHub/SSE 重同步逻辑层，HTTP 大事件量压力场景未单独压测。
