---
layer: K0
authority: constitution
---

# 00. 知识分层、定稿与冲突处理

本规范约束仓库文档、契约、实现、自动检查和审查流程。架构版本、软件版本和契约版本分别管理。

---

## 1. 权威层级

数字越小，权威越高。决定适用规则时，先看文档覆盖的版本和范围，再按层级处理冲突。HLD、LLD 描述设计粒度，K0～K4 描述权威。设计稿移入正式目录并通过对应评审后，才具有该层的约束力。

| 层级 | 负责的问题 | 文件与目录 | 生效条件 |
|---|---|---|---|
| K0 · 治理 | 决策权限、协作纪律与冲突处理 | 本文、[AGENTS.md](../AGENTS.md) | 核心决策者显式审批 |
| K1 · 架构与工程规范 | 系统职责、设计边界、模块内部设计与工程约束 | [总体设计](01-architecture-design.md)、定稿的 `docs/architecture/` 模块设计、[工程规范](03-engineering-harness.md) | 架构评审通过 |
| K2 · 契约与验收 | 版本化的可观察行为、类型、协议快照与通过条件 | [端到端验收基线](02-e2e-test-plan.md)、定稿的 `docs/contracts/` 协议文档、`crates/omni-cua-protocol/`、`contracts/` | 独立契约评审 |
| K3 · 实现与验证 | 实现、测试、检查脚本与自动化 | 其余 `crates/`、`tests/`、`scripts/`、`.agents/`、`.github/`、`.githooks/` 等 | 工程门禁和独立审查 |
| K4 · 参考 | 评审稿、实施计划、待办与历史记录 | `docs/plans/`、`docs/archive/`、[待办](BACKLOG.md)、排障与复盘记录 | 仅供参考 |

### 1.1 从评审稿到正式文档

- **总体架构设计（HLD）。** 评审稿放在 `docs/plans/`。定稿时以 `docs/01-architecture-design.md` 作为唯一正式入口，标记版本和适用范围。前一版移入 `docs/archive/` 并标为 K4，保留历史内容与版本说明。同步更新入口、图示和引用，避免两份正文并列。
- **模块详细设计（LLD）。** 评审通过后以 K1 归入 `docs/architecture/`，由总体设计索引。模块文档细化已确定的职责和依赖。若需改变跨模块边界，先修订总体设计。未定稿的专题在索引中注明范围，不建立空文档。
- **公开协议与验收。** 总体设计中的调用示例解释交互语义。对外字段、兼容性、错误与验收要求以相应版本的 K2 为准。需要演进时独立更新契约、快照和验收依据，不能依靠示例改变已发布行为。
- **实现与使用说明。** 新版 HLD 定稿后，旧版本仍按原有 K2 验收，直到对应契约正式切换。新设计与旧契约不一致时，不得把新设计直接套入旧版接口，也不得用旧实现否定新架构。README 说明当前可用范围并链接正式设计，计划与历史记录保持 K4。

## 2. 三条不可违背的铁律

1. **单向权威（冲突以底层为准）**：当实现代码或测试断言与 K0–K2 矛盾时，默认判定 K3 实现存在缺陷，必须修正 K3 以对齐底层。
2. **严禁实现倒逼底层（Zero Reverse-Mutation）**：在编码、修 Bug、跑测试过程中，**绝对不允许**因为代码漏写、实现不一致或测试失败，而反向修改 `docs/00`–`03`、`crates/omni-cua-protocol` 或 `contracts/` 契约快照来凑“绿灯”。
3. **合法演进必须走独立通道**：若确有充分证据证明底层存在逻辑漏洞、OS 物理限制或需求演进：
   - 必须先停止编码，明确上报冲突点与根因；
   - 优先拆分为**独立的底层变更 PR**（先合入 K0–K2，再基于新基线做 K3 实现）；
   - 若极少数场景经维护者批准必须同 PR 协同演进，本地须显式设置 `ALLOW_LAYER_COCHANGE=1`，CI 须由维护者打上 `allow-layer-cochange` PR 标签并在 PR 描述中逐项说明理由。

---

## 3. 文档元数据规范

`docs/` 目录下所有 Markdown 文件（任意深度）必须在文件顶部声明闭合 YAML Frontmatter：

```yaml
---
layer: K0 | K1 | K2 | K3 | K4
authority: constitution | architecture | contract | implementation | reference
---
```

`scripts/check-knowledge-layers.sh` 校验所有文档的层级配对，并对以下核心路径锁定层级。其他目录的归属由第 1 节规定，评审时按实际内容和路径核对。
- `docs/00-*.md` → `K0 / constitution`
- `docs/01-*.md`、`docs/03-*.md` → `K1 / architecture`
- `docs/02-*.md` → `K2 / contract`
- `docs/BACKLOG.md` → `K4 / reference`

---

## 4. 机械门禁与对抗审查联动

1. **机械门禁（`scripts/check-knowledge-layers.sh`）**：接入 `scripts/verify-fast.sh`、`scripts/verify-all.sh`、`.githooks/pre-commit` 与 `.github/workflows/ci.yml`，校验所有 `docs/**/*.md` Frontmatter 合法性，并拦截 `K0–K2` 与 `K3` 混改（含对比基准提交 `BASE_REF` 原始层级，防止同 PR 将 `K2` 降级为 `K3` 逃逸）。
2. **独立对抗 Review（`omni-cua-pr-gate`）**：Red-Team Reviewer 必须执行**知识层级倒挂审计**，任何削弱 K0–K2 迁就实现的改动一律判 **`BLOCK`**。
