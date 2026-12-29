# ADE 多 Agent 协作与自我迭代重构方案（已落地首版）

> 状态：原方案全部落地（Phase 1 核心闭环 + P2 + P3 + P3+），已通过单元测试、Python CLI E2E 与本机真实 OpenCode ACP 端到端验证；§12 为可选扩展方向，非原方案待办。
> 目标：把 `deepseek-aidops-stable`（harness）从「单 Agent 桌面运行时」升级为
> **ADE（Agentic Development Environment）**：人类只管头尾，中间实施/测试/集成
> 交给 Codex / Claude Code / Qoder / WorkBuddy / OpenCode 等多 Agent；并让系统能基于
> 真实运行证据递归自我改进。

## 1. 决策基线

| 议题 | 决策 |
| --- | --- |
| 首期范围 | 全面并行分阶段（契约 → 适配/编排 → 头尾工作流/UI → 自我进化） |
| 外部 Agent 接入 | 标准协议（ACP）优先，握手失败或未提供时自动降级为受监督 CLI 子进程 |
| 自我迭代门槛 | 提案 → 沙箱验证 → **人工批准** → 应用（自动备份）→ 可回滚；永不自动改写运行中系统 |

## 2. 分层架构

```
┌──────────────────────────────────────────────────────────────────────┐
│ 头（人 + 平台）  需求规划澄清 → 专业评审 → 用户经验技能绑定          │
│                  harness-runtime::ade::head / models                 │
├──────────────────────────────────────────────────────────────────────┤
│ 中（多 Agent）   WorkOrder DAG → 能力路由 → 外部 Agent 运行时        │
│                  harness-runtime::ade::orchestrator                  │
│                  ▲ 只依赖 harness-capability::agent_runtime 接缝      │
│                  │                                                    │
│   Provider：harness-provider-external-agent                          │
│     ├─ detect/presets：探测 CLI + 只读原生配置目录 + .harness/agents.json │
│     ├─ acp：stdio JSON-RPC（initialize / session/new / session/prompt）│
│     └─ cli：受监督子进程 + stream-json 容错解析（超时/取消/重试）     │
├──────────────────────────────────────────────────────────────────────┤
│ 尾（人 + 平台）   DeliveryPackage → 最小审查单元（文件改动/验收核对/风险）│
│                  → 通过/驳回 → 返工任务 → 再收敛                     │
│                  harness-runtime::ade::delivery                      │
├──────────────────────────────────────────────────────────────────────┤
│ 自我迭代         证据 → 提案 → 隔离沙箱验证 → 人工批准 → 应用/回滚   │
│                  harness-runtime::ade::evolution                     │
│                  （支持 self_target=true 的 aidops-stable 自身改进）  │
└──────────────────────────────────────────────────────────────────────┘
```

## 3. 能力接缝（Definition）

`harness-capability/src/agent_runtime.rs`：

- `AgentRuntimeKind`：Codex / ClaudeCode / Qoder / WorkBuddy / OpenCode / Custom
- `AgentProtocol`：`Acp` / `Cli`
- `AgentRole`：规划 / 编码实施 / 测试验证 / 评审 / 集成
- `AgentRuntimeDescriptor`：可用性、协议、版本、原生配置目录、角色、说明
- `AgentTaskRequest` / `AgentRuntimeEvent` / `AgentRunOutcome`
- `trait ExternalAgentRuntime`：`descriptor`、`run`（流式事件 + 结果）、`cancel`
- `trait AgentRuntimeSet`：`descriptors`、`runtime(id)`、`select(role, preferred)`、`refresh`

Consumer（ADE 编排器 / UI / CLI）只依赖上述 trait，换 Provider 零改动。

## 4. 外部 Agent Provider

`harness-provider-external-agent`：

| Agent | 预设协议 | CLI 调用 | 原生配置目录（只读复用） |
| --- | --- | --- | --- |
| Codex | CLI（有 `codex-acp` 时优先 ACP） | `codex exec --json --skip-git-repo-check -s {permission} -`（stdin） | `~/.codex` |
| Claude Code | CLI（有 `claude-code-acp` 时优先 ACP） | `claude -p --output-format stream-json --verbose --permission-mode {permission}`，`--resume {session}` 续跑 | `~/.claude` |
| Qoder | CLI（有 `qoder-acp` 时优先 ACP） | `qoder -p --output-format stream-json --verbose --permission-mode {permission}`，`--resume {session}` 续跑 | `~/.qoder` |
| WorkBuddy | CLI（可用 agents.json 配 ACP） | `workbuddy -p --output-format stream-json ... --permission-mode {permission}` | `~/.workbuddy` |
| OpenCode | **ACP 优先** | `opencode acp`（session/load 续跑）→ 握手失败降级 `opencode run --format json -s {session}` | `~/.config/opencode` |
| CodeBuddy | **ACP 优先** | `codebuddy --acp` → 握手失败降级 `codebuddy -p --output-format stream-json --verbose --permission-mode {permission}`（`--resume {session}` 续跑） | `~/.codebuddy` |
| DeepSeek Harness (dsh) | **ACP 优先** | `dsh --profile acp` → 降级 `dsh --profile headless --json -`（`--session-id {session}` 续跑） | `~/.dsh`（`dsh` 兜底搜索 `~/.local/bin`） |

- 覆盖配置：`~/.harness/agents.json`、`<workspace>/.harness/agents.json`、`HARNESS_AGENTS_CONFIG`；
  支持 `enabled / command / args / prompt_delivery / roles / config_dir / display_name`，也可注册自定义 Agent。
- 环境变量覆盖命令：`HARNESS_AGENT_{CODEX|CLAUDE|QODER|WORKBUDDY|OPENCODE|CODEBUDDY|DSH}_CMD`（CLI）与
  `HARNESS_AGENT_*_ACP_CMD`（ACP 直连）；命令解析在 PATH 之外兜底 `~/.local/bin` 与 `~/.npm-global`。
- ACP 直连：内置 `opencode acp`；本机存在 `codex-acp` / `claude-code-acp` / `qoder-acp` 适配器时自动优先；
  任意 Agent 可通过 `.harness/agents.json` 的 `acp_command` / `acp_args` / `acp_resume_args` 接入 ACP 服务。
  握手失败或未安装 ACP 时自动降级 CLI。
- 会话续跑：ACP 走 `session/load`（失败回退 `session/new`）；CLI 追加 `resume_args`（占位符 `{session}`）。
  同任务重试与返工（同 Agent 且记录到 session_id）自动续跑。
- 权限策略透传：`AgentPermissionPolicy { mode: read_only|workspace_write|full_access,
  auto_approve_tools, allowed_tools, disallowed_tools }`；CLI 替换 `{permission}` 占位符
  （各产品映射不同参数值），ACP 对 `session/request_permission` 按策略裁决（只读仅放行
  读取/检索类工具，黑名单优先，未授权一律 cancelled）；未配置白名单时 fail closed。
- 输出解析：兼容 Claude/Qoder `stream-json`、Codex `exec --json`、OpenCode JSON 事件；未知行退化为文本增量。
- 监督：整体超时（默认 1800s，可用 `HARNESS_ADE_TASK_TIMEOUT_SECS` 配置）、取消、stderr 尾部归因、失败重试（默认 2 次，`HARNESS_ADE_MAX_ATTEMPTS`）。

## 5. ADE 工作流（人管头尾）

### 5.1 头：需求规划澄清 / 专业评审 / 技能绑定

1. `create_requirement(raw, workspace)` 确定性解析 Markdown 小节：目标 / 非目标 / 约束 / 验收标准。
2. 规划澄清：缺验收标准、描述过短、未限定范围时生成最多 3 个问题（带建议默认选项）；未回答前**不派发任何 Agent**。
3. 专业评审：五维度（需求完整性 / 验收可测性 / 风险与边界 / 技能匹配 / 执行可行性），区分通过 / 有风险 / 阻断。
4. 技能绑定：只读扫描 `extensions/skill-packs/**/SKILL.md`、`.harness-memory/skills/**`、
   `.harness/experience-templates/*.md`，按关键词重合 + 基线模板打分绑定，注入共享上下文与任务提示词。
   - 基线模板：`harness/extensions/skill-packs/ade-delivery-experience/SKILL.md`
     （固化「头尾管控 / 事实优先 / 验证证据 / 机制门禁 / 彻底方案 / 可回溯」）。
   - 被驳回经验可经自我进化固化为新模板，后续运行自动命中。

### 5.2 中：多 Agent 委托与监督

- 默认工作单 DAG：`t1 实施(Coding) → t2 测试验证(Testing) → t3 集成自查(Integration)`。
- 能力路由：`AgentRuntimeSet::select(role, preferred)`；`HARNESS_ADE_PREFERRED_AGENTS` 指定优先顺序。
- 写类任务（编码/集成）串行，只读类（测试/评审/规划）可并行，避免并发写同一工作区。
- 共享上下文：`context.md` + 提示词快照 `prompts/<task>.md`；每任务完成后交接摘要、改动文件、产物自动进入共享上下文与下游提示词。
- 变更归因：任务前后对工作区 git 可见改动做内容哈希指纹对比，产出真实 `changed_files`（不把用户既有未提交改动算到 Agent 头上）。
- 失败处理：重试后仍失败 → 任务标记 Failed，后继任务 Skipped，交付包出现高风险单元；缺少可用 Agent 时给出明确安装/配置指引。

### 5.3 尾：最小化可视审查单元

- `FileDiff`：按文件聚合真实 diff 摘要 + 风险分级（敏感路径/大改动为 High/Medium）。
- `AcceptanceCheck`：逐条验收标准 + 自动匹配的测试/集成证据（无证据标注「待人工确认」）。
- `Risk`：失败/跳过/重试/头部阻断项（无问题时不出现）。
- `Summary`：目标、任务执行表、验证证据、评审提示。
- 人工决策：通过 / 驳回（带原因）；全部通过 → `Completed`；任一驳回 → `ChangesRequested`，
  `rework()` 自动追加返工任务并重新执行、重建审查单元。

## 6. 留痕与持久化

`.harness/ade/runs/<run_id>/`：

- `run.json`：需求、评审、技能、工作单、交付包、状态（原子写）
- `context.md`：共享上下文可读投影
- `trace.jsonl`：`run_created / clarifications_answered / task_dispatched / agent_event / task_finished / task_failed / rework_created / review_decision / delivery_ready`
- `prompts/<task>.md`：下发给外部 Agent 的完整提示词快照

## 7. 自我迭代 / 递归改进

`.harness/evolution/`：

- `proposals/<id>.json`：提案状态机 `Proposed → SandboxVerified → Approved → Applied → RolledBack`（或 `Rejected`）
- `sandbox/<id>/`：隔离工作区副本（跳过 target/node_modules/.git/.harness 等），先写补丁再执行验证命令
- `backups/<id>/`：应用前原文件备份
- `ledger.jsonl`：每次流转留痕（为何改、证据、谁批准、验证了什么）

强制门槛：

1. 未通过沙箱验证（真实命令全部退出 0）不能批准；
2. 未人工批准不能应用；
3. 应用自动备份，可随时回滚；
4. 所有补丁路径做越界校验（禁止绝对路径与 `..`）。

来源：

- `EvolutionEngine::propose_from_run(run)`：
  - 失败任务 → 配置修复提案（配置/可用性）；
  - 被驳回审查单元 → 自动生成 `.harness/experience-templates/<run_id>.md` 经验模板补丁
    （低风险，批准应用后下次需求自动绑定，形成闭环）。
- `EvolutionEngine::propose_self_iteration(...)`：显式 `self_target=true`，用于 aidops-stable 自身代码/配置/技能改进。
- 验证命令配置：`HARNESS_EVOLUTION_VERIFY_CMD`（多条用 `;;` 分隔），如
  `cargo test -p harness-runtime --lib ade::`。
- **监控自动接入**：`MonitorTurn` 回合结束后自动调用 `EvolutionEngine::ingest_monitoring()`，
  也可用 CLI `ade evolve ingest-monitoring` 或 UI「扫描监控事故/指标」手动触发。
  扫描 `.harness/self-monitor/spool/**/events-*.jsonl`（按文件长度增量 + `source_ref` 去重）：
  - `GuardTerminated` 事故 → 经验模板补丁（目标 Skill，低风险）；
  - `DeliveryJudged` 验收证据缺口 → 交付证据补丁（目标 Skill，低风险）；
  - `TapOverflow` 采集溢出 → 配置提案（目标 Config，中风险）；
  - S0/S1 高危信号 → 复盘提案（目标 Prompt，高风险）。
  提案均停在 `Proposed`，仍需沙箱验证与人工批准。

## 8. 使用入口

- CLI（无 GUI，自动 Headless）：
  ```
  aidops-desktop ade agents [--json]
  aidops-desktop ade start "## 目标\n...\n## 验收标准\n- ...\n## 约束\n- ..." [--auto-answer] [--json] [--permission read_only|workspace_write|full_access]
  aidops-desktop ade answer <run_id> --defaults | <qid=answer...>
  aidops-desktop ade runs [--json]
  aidops-desktop ade show <run_id>
  aidops-desktop ade review <run_id> <unit_id> <approve|reject> [备注...]
  aidops-desktop ade rework <run_id> [说明...]
  aidops-desktop ade evolve list | from-run <run_id> | propose ... | validate <id> [--cmd ...] | approve <id> | apply <id> | rollback <id> | ingest-monitoring [--json]
  aidops-desktop ade eval list [--json]
  aidops-desktop ade eval run [--json]
  aidops-desktop ade trace <run_id> [--task <task_id>] [--limit <n>] [--json]
  aidops-desktop ade facts [--json]
  aidops-desktop ade evolve followups [--json]
  ```
- GUI：侧栏「ADE 工作台」四个页签：任务台（头）/ 执行与验收（中/尾）/ Agent 舰队 / 自我进化。

## 9. P2 已完成项

- 监控事故与质量指标自动接入 `EvolutionEngine`（增量扫描 + `source_ref` 去重 + 可沙箱验证的经验补丁）。
- 外部 Agent ACP 直连（适配器探测 / agents.json ACP 配置 / ACP 优先与 CLI 降级）。
- 会话续跑（ACP `session/load`、CLI `resume_args`，编排器重试/返工自动续跑同 Agent 会话）。
- 权限策略透传（只读/工作区写入/完全访问 + 自动审批开关 + 工具白/黑名单；CLI 参数与 ACP 权限裁决）。

## 10. P3 已完成项

### 10.1 并行写入隔离（git worktree）与合并门禁

- 当一批就绪任务中存在多个任务且包含写角色（编码/集成）时，每个写任务在独立
  `git worktree` + 分支（`ade/<run>/<task>`，位于 `.harness/ade/worktrees/`）中执行；
  只读任务仍可直接并行。
- 不满足隔离条件（工作区非 git 仓库根、存在已跟踪未提交改动、无法读取 HEAD、worktree 创建失败）
  时自动回退串行执行并写入 trace（`parallel_write_fallback`），不中断任务。
- 隔离任务完成后：捕获相对基线的完整补丁（`patches/<task>.patch`）并进入合并门禁：
  1. 基线漂移检查（主工作区 HEAD 必须等于执行前基线）；
  2. 写集冲突检查（多个并行任务修改同一路径直接拒绝）；
  3. 补丁应用（任一失败则按逆序回滚已应用补丁）；
  4. 合并门禁命令（`HARNESS_ADE_MERGE_GATE_CMD`，多条用 `;;` 分隔）；
  5. 评测语料门禁（`.harness/eval/corpus.json`）。
- 门禁通过：改动保留在主工作区、清理 worktree/分支、进入交付审查单元；
  门禁失败：主工作区回滚到合并前状态，受影响任务标记失败并在交付包产生高风险单元，
  隔离 worktree 保留便于排查；门禁报告写入 `run.json` 的 `merge_gate` 及 `trace.jsonl`。

### 10.2 评测语料门禁

- 语料文件：`<workspace>/.harness/eval/corpus.json`（可用 `HARNESS_EVAL_CORPUS` 覆盖），
  模板见 `harness/extensions/eval/corpus-template.json`。
  结构：`{ "version": 1, "cases": [{ "id", "title", "command", "expect_exit_code",
  "timeout_secs", "enabled", "category", "tags" }] }`（也兼容裸数组）。
- 执行与判定：启用用例在候选工作区顺序执行；默认要求通过率 100%；
  `HARNESS_EVAL_MIN_PASS_RATE` 可下调阈值，`HARNESS_EVAL_GATE_REQUIRED=1` 要求至少一条启用用例
  （防止空语料假通过）。
- 接入点：
  - 演进提案沙箱验证（`EvolutionEngine::validate`）：验证命令与语料同时作为通过条件，
    结果写入 `SandboxReport.eval`；语料为空且要求非空时直接拒绝验证；
  - 并行写入合并门禁（`run_merge_gate`）：应用补丁后执行语料，失败则回滚；
  - CLI：`ade eval list [--json]`、`ade eval run [--json]`（门禁失败返回非零退出码）。
- UI：演进提案卡片展示沙箱语料通过数；运行详情展示并行合并门禁结论与评测摘要，
  「自我进化」页提供「运行评测语料」按钮。

## 11. P3+ 已完成项

### 11.1 上下文共享增强（跨运行事实库 + MCP 资源 + 预算裁剪）

- 跨运行共享事实库 `.harness/ade/shared/facts.json`（`SharedFactStore`）：`key/value/source_run/source_task/evidence`
  去重合并、上限淘汰、按需求/任务相关性检索；任务完成结论、验收通过/驳回结论自动写入，
  新运行开始时相关事实注入共享上下文与提示词；CLI `ade facts [--json]` 可查看。
- MCP resources 客户端（`ade::mcp`）：`<workspace>/.harness/ade/mcp.json`（`HARNESS_ADE_MCP_CONFIG` 可覆盖）
  配置 stdio MCP Server、URI 过滤、数量/字符/超时上限；拉取 `resources/list` + `resources/read`
  文本摘录注入上下文，完整内容写入 `runs/<run_id>/mcp-resources.json`；单 Server 失败只告警降级。
- 上下文预算（`ade::context`）：`HARNESS_ADE_CONTEXT_BUDGET`（默认 12000 字符）约束软上下文；
  技能/共享事实/上游交接/MCP 资源/产物只放摘要与引用（预算不足时给出路径/文件引用），
  硬约束（目标/约束/验收标准）始终完整注入；完整内容保留在 `context.md`、`mcp-resources.json`
  与 `shared/facts.json`，避免超长上下文全量重放。

### 11.2 审查单元增强（hunk 级 + diff 可视化 + 痕迹跳转）

- `delivery` 解析 unified diff 为逐 hunk 审查单元（`ReviewUnit.hunk` 含文件、hunk 头、新旧起始行、
  逐行 `DiffLineKind` 上下文/新增/删除、截断标记）；新文件合成新增行 hunk；单文件 hunk 与总单元数设上限，
  超出聚合为摘要单元；无 diff hunk 时回退文件级单元。
- 前端 ADE 工作台：hunk 单元按新增/删除/上下文着色彩色渲染 diff；任务行与审查单元提供
  「查看痕迹 / 痕迹」按钮打开执行痕迹窗口（按任务过滤、显示 seq/kind/task/runtime/detail）。
- CLI：`ade trace <run_id> [--task <id>] [--limit n] [--json]` 读取 `trace.jsonl` 并过滤输出。

### 11.3 监控复验闭环

- `EvolutionProposal.followup`：提案 `apply` 成功时记录应用时刻的监控基线（事件总数/事故/采集溢出/
  交付证据缺口/高危信号/最大重复）与来源目标（incident / tap_overflow / delivery_evidence_gap /
  severe_signals / general），状态 `Pending`。
- `EvolutionEngine::evaluate_followups()`：扫描应用后时间窗口的监控事件（按目标会话过滤），与基线对比给出
  `Improved / NotImproved`（交付判定无新数据时继续等待），记录观测值与结论并写 ledger
  （`followup_pending / followup_improved / followup_not_improved`）。
- `ingest_monitoring()` 末尾自动调用复验评估（`MonitoringIngestReport.followup_updates`）；
  rollback 会把待观察复验标记为终止；CLI `ade evolve followups [--json]`；
  UI 提案卡片展示复验状态/观测值，并提供「复验检查」按钮。

### 11.4 合并门禁增强（AST 契约锁 + 并发写自动裁决）

- 合并门禁接入 LHA `ContractLock`（Rust / TypeScript / TSX）：应用补丁前后各采集公共契约快照，
  删除或变更公共签名（`contract_break`）或引入语法错误（`contract_capture_failed`）直接回滚失败；
  基线采集失败时降级为告警跳过强制；`HARNESS_ADE_CONTRACT_GATE=0` 可关闭；结果写入
  `MergeGateReport.contracts` 与 `trace.jsonl`。
- 并发写同文件自动裁决：不同任务修改同一路径不再一律拒绝，而是逐文件三方合并
  （base=基线 blob、ours=主工作区当前内容、theirs=任务隔离 worktree 版本，`git merge-file` 并统一
  LF 归一化处理 Windows CRLF）；无冲突则自动合并并记录 `resolved_overlaps`，存在冲突/一方删除一方修改
  才判 `overlap_conflict` 并回滚；回滚按实际写入文件从基线恢复，不触碰用户未跟踪文件。

## 12. 实时监督与 Agent 舰队管理（体验补强）

- **ADE 工作台重做**：五页签（任务台 / 执行监控 / 审查验收 / Agent 舰队 / 自我进化），卡片 + 双列布局、
  状态胶囊、进度条与事件流；彩色 hunk diff、按任务过滤的执行痕迹窗口。
- **实时观测**：编排器通过 `AdeEventSink` 推送 `RunCreated / PlanReady / TaskStarted / Agent /
  TaskFailover / TaskFinished / DeliveryReady / RunFinished`；前端实时投影每个任务执行 Agent、
  状态、耗时、最近活动时间、工具调用次数与工具名、改动文件/产物、摘要/错误与接管记录，运行中自动重绘。
- **Agent 舰队管理**：`.harness/agents.json` 增/改/删/启停（运行期 `ade::agent_config`），支持自定义
  Agent 类型/协议（自动/CLI/ACP）/命令/参数/提示词传递/续跑参数/ACP 命令/配置目录/角色；保存后
  `AgentRuntimeSet::set_workspace + refresh` 热更新；Provider 工作区随当前项目切换自动重载。
- **失败/卡死自动接管**：任务级空闲看门狗（`HARNESS_ADE_IDLE_TIMEOUT_SECS`，默认 300s）监听 Agent 事件
  心跳；超时判定卡死 → `runtime.cancel` 中止并丢弃执行 → 切换下一个可用 Agent 继续（工作区与上下文保留，
  提示词自动附加接管说明）；执行失败同样切换；按角色候选数扩展总尝试次数；每次派发/卡死/接管写入 trace
  （`task_dispatched / task_stalled / agent_takeover`），并实时推送 `TaskFailover` 事件。

## 13. 后续可扩展方向（非原方案待办）

- 跨运行共享事实的更细粒度置信度衰减与冲突裁决；
- MCP tools（而不仅是 resources）接入与按角色授权；
- 合并冲突的人工辅助裁决界面与按文件回滚；
- 评测语料按变更范围智能选择（相关用例优先）与基线漂移检测。
