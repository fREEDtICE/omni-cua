---
layer: K0
authority: constitution
---

# 00. 分层知识库治理与冲突仲裁规范

> 版本：`v1.0`  
> 定位：本仓库所有文档、契约、代码与 AI Coding Agent / Review 流程的**元规范（宪法层）**。

---

## 1. 核心理念：分层权威与单向约束

本仓库的所有知识与产物按**稳定性**与**权威等级**划分为 **K0–K4 五层**（Knowledge Authority Layers），**数字越低权威越高**：
- **底层是地基**：记录愿景、架构边界、领域红线与稳定契约，变动极少；
- **上层是实现**：变动频繁，必须严格服从并兑现底层知识；
- **单向约束**：修改代码或验证时，必须以底层为标尺，严禁逆向削弱底层。

> **术语边界说明**：
> - **`K0–K4`**：本仓库文档与代码的**知识权威治理层**（本文定义）；
> - **`L1 / L2 / L3`**：`omni-cua` 的**三层增量视觉加速体系**（L1 瓦片差分门控 / L2 Prefix KV Cache / L3 ViT Patch 级增量，见 `docs/01-architecture-design.md` §3）。

| 层级 | 名称 | 对应仓库资产 | 变动频率 | 变更门禁 |
| :--- | :--- | :--- | :--- | :--- |
| **K0** | 宪法与愿景层 | `docs/00-knowledge-governance.md`<br>`AGENTS.md` | 极低 | 核心决策者显式审批 |
| **K1** | 架构与工程治理层 | `docs/01-architecture-design.md`<br>`docs/03-engineering-harness.md` | 低 | 架构评审 |
| **K2** | 契约与验收基线层 | `docs/02-e2e-test-plan.md`<br>`crates/omni-cua-protocol/**`<br>`contracts/**` | 中（按里程碑/Wave） | **编码与 Review 的直接标尺** |
| **K3** | 实现与验证层 | 其余 `crates/**`、`tests/**`、`scripts/**`、`.agents/**`、`.github/**`、`.githooks/**` | 高（按 PR） | 必须 100% 服从 K0–K2 |
| **K4** | 经验与待办层 | `docs/BACKLOG.md`、排障记录、复盘 | 极高 | 仅作参考，严禁覆盖 K0–K2 |

---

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

核心文档固定层级锁定如下（`scripts/check-knowledge-layers.sh` 机械校验）：
- `docs/00-*.md` → `K0 / constitution`
- `docs/01-*.md`、`docs/03-*.md` → `K1 / architecture`
- `docs/02-*.md` → `K2 / contract`
- `docs/BACKLOG.md` → `K4 / reference`

---

## 4. 机械门禁与对抗审查联动

1. **机械门禁（`scripts/check-knowledge-layers.sh`）**：接入 `scripts/verify-fast.sh`、`scripts/verify-all.sh`、`.githooks/pre-commit` 与 `.github/workflows/ci.yml`，校验所有 `docs/**/*.md` Frontmatter 合法性，并拦截 `K0–K2` 与 `K3` 混改（含对比基准提交 `BASE_REF` 原始层级，防止同 PR 将 `K2` 降级为 `K3` 逃逸）。
2. **独立对抗 Review（`omni-cua-pr-gate`）**：Red-Team Reviewer 必须执行**知识层级倒挂审计**，任何削弱 K0–K2 迁就实现的改动一律判 **`BLOCK`**。
