# Repository Agent Guidance

确定性约束由代码与 CI 强制执行；模型只负责任务判断。修改安全、沙箱、污点、引擎恢复、存储/回退或 TUI 代码前，先核对 [docs/PITFALLS.md](docs/PITFALLS.md)。

## 六项判断原则

1. **明确目标、授权与兼容要求**：先确认要解决的问题、允许的副作用范围以及协议/数据兼容约束，再开始修改。
2. **选择解决根因的最小改动**：定位实际调用链与失败条件；避免绕开约束或扩大无关改动。
3. **说明一致性、安全与维护取舍**：涉及持久化、回滚、权限、并发、路径隔离或跨平台行为时，在变更说明中写明取舍与失败模式。
4. **确认影响结果的业务歧义**：若需求存在会改变行为结果的歧义，先向用户澄清；不要基于猜测实现重大行为变化。
5. **依据失败信息调整方案**：读取真实错误与测试输出，修正根因；不要重复同一失败调用或伪造通过结果。
6. **交付时报告真实验证结果与剩余风险**：列出实际运行过的命令/测试、结果，以及未覆盖或已声明的限制。

## 架构边界与硬不变量

- **5-Crate 单向依赖**：`ris-wire`（L0）← `ris-core`（L1）← `ris-server`（L2）；`ris-tui`（L2）仅依赖 `ris-wire` DTO；`ris-cli`（L3）为唯一组合根。由 `python3 scripts/check-workspace.py` 强制校验。
- **测试耦合文档**：`crates/ris-core/src/config.rs` 直接解析 [README.md](README.md) 中的 TOML 配置示例，修改 README 配置块后必须运行 `cargo test`。
- **明确非目标**：Windows 不做原生 OS 文件/网络沙箱；多租户认证与租户隔离由外层网关承担，不在单实例 `ris serve` 内实现。

## 验证门禁

提交前运行全部五项检查（未获明确授权不要提交或推送）：

```bash
cargo fmt --all -- --check
python3 scripts/check-workspace.py
cargo check --workspace --all-targets --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
```

## 文档索引

- [docs/PITFALLS.md](docs/PITFALLS.md)：踩坑记录与安全/沙箱/引擎/存储/TUI 硬不变量
- [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)：模块边界、执行与持久化模型、HTTP/SSE 与 Mote 兼容契约
- [README.md](README.md)：项目概览、快速开始、日常工作流与配置示例
