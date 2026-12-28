---
layer: K4
authority: reference
---

# 验证零警告时，单独检查 cargo-deny 的诊断

**适用** 汇报 `verify-all.sh` 结果时，尤其是只看了日志末尾或只搜索了 `warning:` 的场景。

**判断** [依赖策略](../../deny.toml)将多版本依赖设为 `warn`。即使脚本正常退出，仍可能出现 `warning[duplicate]`，仅搜索带冒号的警告会漏掉它。

**下一次** 同时检查退出码和完整的标准输出、标准错误，查找 `warning` 后核实具体诊断。用相同工具链在未应用补丁的目标提交上运行 `cargo deny --all-features check bans sources licenses`，分清新增和存量警告。两者都计入交付报告。

**去向** 可在 PR 汇报前增加依赖诊断核对。验证时用真实的重复版本诊断和普通文本中含有 warning 的行做对照，避免把命令回显计为警告。复用本轮输出，无需常规重复构建。

**状态** 观察中

## 证据

- `8fbbcb8` 主线应用复盘补丁后全量脚本退出码为 0。未应用补丁时独立运行依赖检查，同样报告 base64、bitflags、miniz_oxide、windows-sys 四项多版本警告。
