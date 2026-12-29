//! ADE 多 Agent 编排器：任务 DAG 派发、共享上下文、监督重试、全过程留痕与交付收敛。
//!
//! 约束：
//! - 只依赖 `AgentRuntimeSet` 能力接缝，不依赖具体外部 Agent Provider；
//! - 写类任务（编码/集成）串行执行，避免并发写同一工作区；只读类任务（测试/评审/规划）允许并行；
//! - 每次任务派发前后快照工作区变更指纹，确保审查单元对应真实改动。

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::future::join_all;
use harness_capability::agent_runtime::{
    AgentEventSink, AgentPermissionMode, AgentPermissionPolicy, AgentRole, AgentRuntimeEvent,
    AgentRuntimeSet, AgentTaskRequest, ExternalAgentRuntime,
};
use harness_core::error::{Error, Result};
use serde_json::json;

use super::context::{
    record_shared_fact, render_task_context, ContextBudget, SharedFactStore,
};
use super::delivery::{build_delivery, changed_between, decide_unit, snapshot_changes};
use super::eval::EvalRunOptions;
use super::head::{answer_clarification, create_requirement, re_evaluate};
use super::isolation::{
    capture_worktree_change, cleanup_worktree, create_worktree, head_commit, is_git_workspace,
    run_merge_gate, tracked_clean, IsolatedWorktree, MergeGateReport, MergePatch,
};
use super::models::*;
use super::store::AdeStore;

const DEFAULT_TASK_TIMEOUT_SECS: u64 = 30 * 60;
const DEFAULT_MAX_ATTEMPTS: u32 = 2;

/// 任务执行结果（并发安全，不与 `AdeRun` 共享可变借用）。
#[derive(Debug, Clone)]
struct TaskResult {
    task_id: String,
    state: TaskState,
    assignee: Option<String>,
    attempts: u32,
    summary: Option<String>,
    error: Option<String>,
    artifacts: Vec<String>,
    changed_files: Vec<String>,
    started_ms: Option<u64>,
    finished_ms: Option<u64>,
    session_id: Option<String>,
}

pub struct AdeOrchestrator {
    workspace: PathBuf,
    runtimes: Arc<dyn AgentRuntimeSet>,
    task_timeout_secs: u64,
    max_attempts: u32,
    default_permission: AgentPermissionPolicy,
    /// 并行写入合并门禁命令（`HARNESS_ADE_MERGE_GATE_CMD`，多条用 `;;` 分隔）。
    merge_gate_commands: Vec<String>,
    /// 评测语料门禁选项（`HARNESS_EVAL_GATE_REQUIRED` / `HARNESS_EVAL_MIN_PASS_RATE`）。
    eval_options: EvalRunOptions,
    /// 任务级无进展（卡死/失联）判定秒数（`HARNESS_ADE_IDLE_TIMEOUT_SECS`，默认 300）。
    idle_timeout_secs: u64,
}

impl AdeOrchestrator {
    pub fn new(workspace: impl Into<PathBuf>, runtimes: Arc<dyn AgentRuntimeSet>) -> Self {
        let task_timeout_secs = std::env::var("HARNESS_ADE_TASK_TIMEOUT_SECS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|v| *v > 0)
            .unwrap_or(DEFAULT_TASK_TIMEOUT_SECS);
        let max_attempts = std::env::var("HARNESS_ADE_MAX_ATTEMPTS")
            .ok()
            .and_then(|v| v.parse::<u32>().ok())
            .filter(|v| *v > 0)
            .unwrap_or(DEFAULT_MAX_ATTEMPTS);
        let default_permission = std::env::var("HARNESS_ADE_PERMISSION_MODE")
            .ok()
            .and_then(|value| AgentPermissionMode::parse(&value))
            .map(AgentPermissionPolicy::with_mode)
            .unwrap_or_default();
        let merge_gate_commands = std::env::var("HARNESS_ADE_MERGE_GATE_CMD")
            .ok()
            .map(|raw| {
                raw.split(";;")
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        let idle_timeout_secs = std::env::var("HARNESS_ADE_IDLE_TIMEOUT_SECS")
            .ok()
            .and_then(|value| value.trim().parse::<u64>().ok())
            .filter(|value| *value > 0)
            .unwrap_or(300);
        Self {
            workspace: workspace.into(),
            runtimes,
            task_timeout_secs,
            max_attempts,
            default_permission,
            merge_gate_commands,
            eval_options: EvalRunOptions::from_env(),
            idle_timeout_secs,
        }
    }

    /// 覆盖任务级无进展超时秒数（用于卡死检测与自动接管）。
    pub fn with_idle_timeout(mut self, idle_timeout_secs: u64) -> Self {
        self.idle_timeout_secs = idle_timeout_secs.max(1);
        self
    }

    /// 按角色列出所有可用 Agent（优先 preferred 顺序），用于失败/卡死时自动接管。
    fn candidate_runtimes(
        &self,
        role: AgentRole,
        preferred: &[String],
    ) -> Vec<Arc<dyn ExternalAgentRuntime>> {
        let descriptors = self.runtimes.descriptors();
        let mut ordered = Vec::new();
        for id in preferred {
            if let Some(found) = descriptors.iter().find(|d| &d.id == id) {
                if !ordered.iter().any(|d: &harness_capability::agent_runtime::AgentRuntimeDescriptor| d.id == found.id) {
                    ordered.push(found.clone());
                }
            }
        }
        for descriptor in descriptors {
            if !ordered.iter().any(|d| d.id == descriptor.id) {
                ordered.push(descriptor);
            }
        }
        ordered
            .into_iter()
            .filter(|descriptor| descriptor.available && descriptor.roles.contains(&role))
            .filter_map(|descriptor| self.runtimes.runtime(&descriptor.id))
            .collect()
    }

    pub fn with_limits(mut self, task_timeout_secs: u64, max_attempts: u32) -> Self {
        self.task_timeout_secs = task_timeout_secs.max(1);
        self.max_attempts = max_attempts.max(1);
        self
    }

    /// 覆盖默认权限策略（透传给所有派发任务；单任务可在工作单中单独指定）。
    pub fn with_permission(mut self, permission: AgentPermissionPolicy) -> Self {
        self.default_permission = permission;
        self
    }

    pub fn workspace(&self) -> &PathBuf {
        &self.workspace
    }

    pub fn runtimes(&self) -> Arc<dyn AgentRuntimeSet> {
        self.runtimes.clone()
    }

    pub fn store(&self) -> AdeStore {
        AdeStore::new(&self.workspace)
    }

    fn default_sink() -> AdeEventSink {
        Arc::new(|_| {})
    }

    /// 从原始需求创建运行：完成头部（澄清/评审/技能绑定）。
    /// 若头部未就绪（待澄清或评审阻断），运行停在 `NeedsClarification`，不会派发任何 Agent。
    pub async fn start(&self, raw_requirement: &str, sink: Option<AdeEventSink>) -> Result<AdeRun> {
        let sink = sink.unwrap_or_else(Self::default_sink);
        let store = self.store();
        let requirement = create_requirement(raw_requirement, &self.workspace);
        let run_id = new_run_id();
        let work_order = if requirement.head_ready() {
            self.build_plan(&requirement)
        } else {
            empty_order(&requirement)
        };
        let mut run = AdeRun {
            run_id: run_id.clone(),
            title: requirement.title.clone(),
            status: requirement.status,
            created_ms: now_ms(),
            updated_ms: now_ms(),
            requirement,
            work_order,
            delivery: None,
            merge_gate: None,
        };
        store.save_run(&run)?;
        store.append_trace(&TraceRecord {
            seq: 1,
            ts_ms: now_ms(),
            run_id: run_id.clone(),
            task_id: None,
            runtime_id: None,
            kind: "run_created".into(),
            detail: json!({
                "title": run.title,
                "status": run.status,
                "clarifications": run.requirement.clarifications.len(),
                "skills": run.requirement.skills.len(),
            }),
        })?;
        sink(AdeEvent::RunCreated {
            run_id: run_id.clone(),
            title: run.title.clone(),
        });
        if run.status == RunStatus::NeedsClarification {
            sink(AdeEvent::ClarificationRequired {
                run_id,
                questions: run.requirement.unanswered_questions().len(),
            });
            return Ok(run);
        }
        sink(AdeEvent::HeadReady {
            run_id: run.run_id.clone(),
        });
        self.execute(&mut run, sink).await?;
        Ok(run)
    }

    /// 回答澄清问题；若头部因此就绪则自动进入实施执行。
    pub async fn answer_clarifications(
        &self,
        run_id: &str,
        answers: &[(String, String)],
        sink: Option<AdeEventSink>,
    ) -> Result<AdeRun> {
        let sink = sink.unwrap_or_else(Self::default_sink);
        let store = self.store();
        let mut run = store.load_run(run_id)?;
        for (question_id, answer) in answers {
            answer_clarification(&mut run.requirement, question_id, answer);
        }
        re_evaluate(&mut run.requirement, &self.workspace);
        run.updated_ms = now_ms();
        store.append_trace(&TraceRecord {
            seq: store.next_trace_seq(run_id),
            ts_ms: now_ms(),
            run_id: run_id.to_string(),
            task_id: None,
            runtime_id: None,
            kind: "clarifications_answered".into(),
            detail: json!({
                "answers": answers.len(),
                "status": run.requirement.status,
                "unanswered": run.requirement.unanswered_questions().len(),
            }),
        })?;
        if !run.requirement.head_ready() {
            run.status = RunStatus::NeedsClarification;
            store.save_run(&run)?;
            sink(AdeEvent::ClarificationRequired {
                run_id: run_id.to_string(),
                questions: run.requirement.unanswered_questions().len(),
            });
            return Ok(run);
        }
        run.status = RunStatus::ReadyForImplementation;
        if run.work_order.tasks.is_empty() {
            run.work_order = self.build_plan(&run.requirement);
        }
        store.save_run(&run)?;
        sink(AdeEvent::HeadReady {
            run_id: run_id.to_string(),
        });
        self.execute(&mut run, sink).await?;
        Ok(run)
    }

    /// 构建默认实施工作单：实施 → 测试验证 → 集成自查。
    pub fn build_plan(&self, requirement: &Requirement) -> WorkOrder {
        let preferred_agents = std::env::var("HARNESS_ADE_PREFERRED_AGENTS")
            .ok()
            .map(|raw| {
                raw.split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        let goal = requirement
            .goals
            .first()
            .cloned()
            .unwrap_or_else(|| requirement.title.clone());
        let tasks = vec![
            WorkTask {
                id: "t1".into(),
                title: "实施需求改动".into(),
                role: AgentRole::Coding,
                depends_on: vec![],
                instruction: format!(
                    "请根据需求目标在目标工作区完成实现：{goal}\n\
                     - 严格遵循需求约束与已绑定经验技能；\n\
                     - 改动保持最小必要范围，不重构无关模块；\n\
                     - 如需依赖未安装或不可用，请如实说明，不要伪造结果。"
                ),
                expected_output:
                    "完成代码改动，并在最终消息中说明：改动文件、实现要点、验证方式、未解决风险。".into(),
                state: TaskState::Pending,
                assignee: None,
                attempts: 0,
                summary: None,
                artifacts: vec![],
                changed_files: vec![],
                error: None,
                started_ms: None,
                finished_ms: None,
                permission: self.default_permission.clone(),
                session_id: None,
                resume_from: None,
            },
            WorkTask {
                id: "t2".into(),
                title: "测试与验证".into(),
                role: AgentRole::Testing,
                depends_on: vec!["t1".into()],
                instruction:
                    "针对 t1 的实施改动执行验证：运行相关编译/测试/检查命令，确认满足每条验收标准；\n\
                     - 发现失败时先修复再重跑，并记录真实命令与输出要点；\n\
                     - 不要通过跳过、删除或弱化测试来制造通过。"
                        .into(),
                expected_output: "列出实际执行的验证命令、结果（通过/失败）、失败修复说明与覆盖的验收标准。".into(),
                state: TaskState::Pending,
                assignee: None,
                attempts: 0,
                summary: None,
                artifacts: vec![],
                changed_files: vec![],
                error: None,
                started_ms: None,
                finished_ms: None,
                permission: self.default_permission.clone(),
                session_id: None,
                resume_from: None,
            },
            WorkTask {
                id: "t3".into(),
                title: "集成与自查".into(),
                role: AgentRole::Integration,
                depends_on: vec!["t2".into()],
                instruction:
                    "作为集成交付前最后一道自查：核对全部验收标准是否满足、改动是否超出约束范围、\n\
                     是否存在未处理风险；只做必要的小修补，不要提交或推送 git。"
                        .into(),
                expected_output: "逐条给出验收标准核对结论、遗留风险与是否建议交付。".into(),
                state: TaskState::Pending,
                assignee: None,
                attempts: 0,
                summary: None,
                artifacts: vec![],
                changed_files: vec![],
                error: None,
                started_ms: None,
                finished_ms: None,
                permission: self.default_permission.clone(),
                session_id: None,
                resume_from: None,
            },
        ];
        WorkOrder {
            id: format!("wo-{}", now_ms()),
            requirement_id: requirement.id.clone(),
            goal,
            tasks,
            preferred_agents,
        }
    }

    /// 按依赖执行工作单中所有 `Pending` 任务，收敛交付包并持久化。
    pub async fn execute(&self, run: &mut AdeRun, sink: AdeEventSink) -> Result<()> {
        let store = self.store();
        let run_id = run.run_id.clone();
        run.status = RunStatus::Running;
        run.updated_ms = now_ms();
        store.save_run(run)?;
        sink(AdeEvent::PlanReady {
            run_id: run_id.clone(),
            tasks: run.work_order.tasks.clone(),
        });

        let seq = Arc::new(AtomicU64::new(store.next_trace_seq(&run_id)));
        let trace_lock = Arc::new(Mutex::new(()));
        let mut context = build_context_bundle(run);
        // 跨运行共享事实：按当前需求相关性检索（引用摘要，不重放全量历史）。
        if let Ok(fact_store) = SharedFactStore::load(&self.workspace) {
            let query = format!(
                "{} {}",
                run.requirement.raw,
                run.requirement.goals.join(" ")
            );
            for record in fact_store.search(&query, 20) {
                if !context
                    .shared_facts
                    .iter()
                    .any(|fact| fact.key == record.key && fact.value == record.value)
                {
                    context.shared_facts.push(SharedFact {
                        key: record.key,
                        value: truncate(&record.value, 300),
                        source_task: format!(
                            "{}:{}",
                            record.source_run,
                            record.source_task.as_deref().unwrap_or("run")
                        ),
                    });
                }
            }
        }
        // MCP 资源：拉取摘录注入上下文，全文写入运行目录 mcp-resources.json。
        let (mcp_resources, mcp_warnings) =
            super::mcp::load_mcp_resources(&self.workspace).await;
        if !mcp_resources.is_empty() || !mcp_warnings.is_empty() {
            trace_event(
                &store,
                &seq,
                &trace_lock,
                &run_id,
                None,
                "mcp_resources_loaded",
                json!({
                    "resources": mcp_resources.len(),
                    "warnings": mcp_warnings,
                }),
            );
            if !mcp_resources.is_empty() {
                let _ = store.write_mcp_resources(&run_id, &mcp_resources);
            }
        }
        context.mcp_resources = mcp_resources;
        store.write_context(&run_id, &context)?;

        loop {
            skip_blocked_tasks(&mut run.work_order);
            let ready: Vec<WorkTask> = run
                .work_order
                .tasks
                .iter()
                .filter(|task| task.state == TaskState::Pending && deps_done(&run.work_order, task))
                .cloned()
                .collect();
            if ready.is_empty() {
                break;
            }
            let has_write = ready.iter().any(|task| is_write_role(task.role));
            let mut merge_gate_report: Option<MergeGateReport> = None;
            let results: Vec<TaskResult> = if ready.len() > 1 && has_write {
                // 并行写任务：独立 git worktree 隔离执行 + 合并门禁；不满足条件时安全回退串行。
                let isolatable = is_git_workspace(&self.workspace)
                    && tracked_clean(&self.workspace)
                    && head_commit(&self.workspace).is_some();
                if !isolatable {
                    trace_event(
                        &store,
                        &seq,
                        &trace_lock,
                        &run_id,
                        None,
                        "parallel_write_fallback",
                        json!({
                            "reason": "工作区不是 git 仓库根，或存在已跟踪未提交改动/无法读取 HEAD",
                            "tasks": ready.iter().map(|t| t.id.clone()).collect::<Vec<_>>(),
                        }),
                    );
                    self.run_batch_sequential(
                        &run_id,
                        &run.requirement,
                        &run.work_order,
                        &context,
                        ready,
                        &seq,
                        &trace_lock,
                        &sink,
                    )
                    .await
                } else {
                    let base_commit = head_commit(&self.workspace).unwrap_or_default();
                    let mut worktrees: Vec<(String, IsolatedWorktree)> = Vec::new();
                    let mut creation_error: Option<String> = None;
                    for task in ready.iter().filter(|task| is_write_role(task.role)) {
                        match create_worktree(&self.workspace, &run_id, &task.id) {
                            Ok(worktree) => {
                                trace_event(
                                    &store,
                                    &seq,
                                    &trace_lock,
                                    &run_id,
                                    Some(task.id.clone()),
                                    "worktree_created",
                                    json!({
                                        "path": worktree.path,
                                        "branch": worktree.branch,
                                        "base_commit": worktree.base_commit,
                                    }),
                                );
                                worktrees.push((task.id.clone(), worktree));
                            }
                            Err(error) => {
                                creation_error = Some(error);
                                break;
                            }
                        }
                    }
                    match creation_error {
                        Some(error) => {
                            for (_, worktree) in &worktrees {
                                cleanup_worktree(&self.workspace, worktree);
                            }
                            trace_event(
                                &store,
                                &seq,
                                &trace_lock,
                                &run_id,
                                None,
                                "parallel_write_fallback",
                                json!({ "reason": format!("创建隔离 worktree 失败: {error}") }),
                            );
                            self.run_batch_sequential(
                                &run_id,
                                &run.requirement,
                                &run.work_order,
                                &context,
                                ready,
                                &seq,
                                &trace_lock,
                                &sink,
                            )
                            .await
                        }
                        None => {
                            let (results, report) = self
                                .run_isolated_batch(
                                    &run_id,
                                    &run.requirement,
                                    &run.work_order,
                                    &ready,
                                    &worktrees,
                                    &base_commit,
                                    &context,
                                    &store,
                                    &seq,
                                    &trace_lock,
                                    &sink,
                                )
                                .await;
                            merge_gate_report = report;
                            results
                        }
                    }
                }
            } else if ready.len() > 1 {
                // 纯只读任务（测试/评审/规划）并行，直接在主工作区执行。
                let futures = ready.into_iter().map(|task| {
                    let harness = self;
                    let run_id = run_id.clone();
                    let requirement = run.requirement.clone();
                    let order = run.work_order.clone();
                    let context = context.clone();
                    let seq = seq.clone();
                    let trace_lock = trace_lock.clone();
                    let sink = sink.clone();
                    async move {
                        harness
                            .run_single_task(
                                &run_id,
                                &requirement,
                                &order,
                                &context,
                                &task,
                                &seq,
                                &trace_lock,
                                &sink,
                                &harness.workspace,
                                None,
                            )
                            .await
                    }
                });
                join_all(futures).await
            } else {
                self.run_batch_sequential(
                    &run_id,
                    &run.requirement,
                    &run.work_order,
                    &context,
                    ready,
                    &seq,
                    &trace_lock,
                    &sink,
                )
                .await
            };
            if merge_gate_report.is_some() {
                run.merge_gate = merge_gate_report;
            }

            for result in results {
                apply_task_result(run, &mut context, &result);
                if result.state == TaskState::Done {
                    self.record_task_fact(run, &result);
                }
                store.write_context(&run_id, &context)?;
                sink(AdeEvent::TaskFinished {
                    run_id: run_id.clone(),
                    task_id: result.task_id.clone(),
                    ok: result.state == TaskState::Done,
                    summary: result
                        .summary
                        .clone()
                        .or_else(|| result.error.clone())
                        .unwrap_or_default(),
                });
            }
            run.updated_ms = now_ms();
            store.save_run(run)?;
        }

        skip_blocked_tasks(&mut run.work_order);
        let package = build_delivery(&self.workspace, &run_id, &run.requirement, &run.work_order);
        let had_failure = run
            .work_order
            .tasks
            .iter()
            .any(|t| matches!(t.state, TaskState::Failed | TaskState::Skipped));
        let any_done = run
            .work_order
            .tasks
            .iter()
            .any(|t| t.state == TaskState::Done);
        run.status = if !any_done && had_failure {
            RunStatus::Failed
        } else {
            RunStatus::WaitingReview
        };
        let units = package.units.len();
        run.delivery = Some(package);
        run.updated_ms = now_ms();
        let trace_seq = seq.fetch_add(1, Ordering::SeqCst);
        let _guard = trace_lock.lock().unwrap();
        store.append_trace(&TraceRecord {
            seq: trace_seq,
            ts_ms: now_ms(),
            run_id: run_id.clone(),
            task_id: None,
            runtime_id: None,
            kind: "delivery_ready".into(),
            detail: json!({
                "status": run.status,
                "units": units,
                "failed": run.work_order.tasks.iter().filter(|t| t.state == TaskState::Failed).count(),
            }),
        })?;
        drop(_guard);
        store.save_run(run)?;
        sink(AdeEvent::DeliveryReady {
            run_id: run_id.clone(),
            units,
        });
        sink(AdeEvent::RunFinished {
            run_id,
            status: run.status,
        });
        Ok(())
    }

    fn record_task_fact(&self, run: &AdeRun, result: &TaskResult) {
        let Some(summary) = result
            .summary
            .as_deref()
            .map(str::trim)
            .filter(|summary| !summary.is_empty())
        else {
            return;
        };
        let title = run
            .work_order
            .task(&result.task_id)
            .map(|task| task.title.as_str())
            .unwrap_or(result.task_id.as_str());
        let mut evidence = result.changed_files.clone();
        evidence.extend(result.artifacts.iter().cloned());
        let record = SharedFactRecord {
            key: format!("任务结论：{} / {}", run.title, title),
            value: truncate(summary, 600),
            source_run: run.run_id.clone(),
            source_task: Some(result.task_id.clone()),
            evidence,
            created_ms: now_ms(),
            updated_ms: now_ms(),
        };
        if let Err(error) = record_shared_fact(&self.workspace, record) {
            tracing::warn!(%error, "记录跨运行共享事实失败");
        }
    }

    /// 人工验收：通过/驳回某个最小审查单元，并推进运行状态。
    pub fn decide(
        &self,
        run_id: &str,
        unit_id: &str,
        decision: ReviewDecision,
        sink: Option<AdeEventSink>,
    ) -> Result<AdeRun> {
        let sink = sink.unwrap_or_else(Self::default_sink);
        let store = self.store();
        let mut run = store.load_run(run_id)?;
        if run.delivery.is_none() {
            return Err(Error::Runtime(format!("运行 `{run_id}` 尚未产出交付包")));
        }
        let unit_snapshot = run
            .delivery
            .as_ref()
            .and_then(|package| package.units.iter().find(|unit| unit.id == unit_id))
            .cloned();
        if !decide_unit(&mut run, unit_id, decision.clone()) {
            return Err(Error::Runtime(format!("审查单元 `{unit_id}` 不存在")));
        }
        if let Some(unit) = unit_snapshot {
            let (key, value) = match &decision {
                ReviewDecision::Approved { note, .. } => (
                    format!("验收通过：{}", unit.title),
                    format!(
                        "文件：{}{}",
                        if unit.files.is_empty() {
                            "（无）".to_string()
                        } else {
                            unit.files.join("、")
                        },
                        if note.trim().is_empty() {
                            String::new()
                        } else {
                            format!("；备注：{note}")
                        }
                    ),
                ),
                ReviewDecision::Rejected { reason, .. } => (
                    format!("验收驳回：{}", unit.title),
                    format!("原因：{reason}；摘要：{}", truncate(&unit.summary, 200)),
                ),
                ReviewDecision::Pending => (String::new(), String::new()),
            };
            if !key.is_empty() {
                let record = SharedFactRecord {
                    key,
                    value,
                    source_run: run_id.to_string(),
                    source_task: unit.task_id.clone(),
                    evidence: vec![format!("unit:{unit_id}")],
                    created_ms: now_ms(),
                    updated_ms: now_ms(),
                };
                if let Err(error) = record_shared_fact(&self.workspace, record) {
                    tracing::warn!(%error, "记录验收共享事实失败");
                }
            }
        }
        store.append_trace(&TraceRecord {
            seq: store.next_trace_seq(run_id),
            ts_ms: now_ms(),
            run_id: run_id.to_string(),
            task_id: None,
            runtime_id: None,
            kind: "review_decision".into(),
            detail: json!({ "unit_id": unit_id, "decision": decision, "status": run.status }),
        })?;
        store.save_run(&run)?;
        sink(AdeEvent::ReviewUpdated {
            run_id: run_id.to_string(),
            status: run.status,
        });
        Ok(run)
    }

    /// 针对被驳回的审查单元创建返工任务并重新执行。
    pub async fn rework(
        &self,
        run_id: &str,
        note: &str,
        sink: Option<AdeEventSink>,
    ) -> Result<AdeRun> {
        let sink = sink.unwrap_or_else(Self::default_sink);
        let store = self.store();
        let mut run = store.load_run(run_id)?;
        let rejected: Vec<String> = run
            .delivery
            .as_ref()
            .map(|pkg| {
                pkg.rejected_units()
                    .into_iter()
                    .map(|unit| {
                        let reason = match &unit.decision {
                            ReviewDecision::Rejected { reason, .. } => reason.as_str(),
                            _ => "",
                        };
                        format!("- {}（{}）：{}｜驳回原因：{}", unit.title, unit.kind.label(), unit.summary, reason)
                    })
                    .collect()
            })
            .unwrap_or_default();
        if rejected.is_empty() && note.trim().is_empty() {
            return Err(Error::Runtime("没有需要返工的驳回项".into()));
        }
        let next_idx = run.work_order.tasks.len() + 1;
        let task_id = format!("t{next_idx}");
        let instruction = format!(
            "根据人工审查意见进行返工修正：\n{}\n{}",
            rejected.join("\n"),
            if note.trim().is_empty() {
                String::new()
            } else {
                format!("补充说明：{}", note.trim())
            }
        );
        // 优先续跑最近一次完成的编码任务会话（同 Agent 才会真正使用）。
        let resume_from = run
            .work_order
            .tasks
            .iter()
            .rev()
            .find(|task| task.state == TaskState::Done && task.role == AgentRole::Coding)
            .map(|task| task.id.clone());
        let rework_permission = run
            .work_order
            .tasks
            .iter()
            .rev()
            .find(|task| task.state == TaskState::Done && task.role == AgentRole::Coding)
            .map(|task| task.permission.clone())
            .unwrap_or_else(|| self.default_permission.clone());
        run.work_order.tasks.push(WorkTask {
            id: task_id.clone(),
            title: "返工：按审查意见修正".into(),
            role: AgentRole::Coding,
            depends_on: vec![],
            instruction,
            expected_output: "完成修正并说明改动文件、验证结果与对每条审查意见的处理。".into(),
            state: TaskState::Pending,
            assignee: None,
            attempts: 0,
            summary: None,
            artifacts: vec![],
            changed_files: vec![],
            error: None,
            started_ms: None,
            finished_ms: None,
            permission: rework_permission,
            session_id: None,
            resume_from,
        });
        run.delivery = None;
        run.status = RunStatus::Running;
        run.updated_ms = now_ms();
        store.append_trace(&TraceRecord {
            seq: store.next_trace_seq(run_id),
            ts_ms: now_ms(),
            run_id: run_id.to_string(),
            task_id: Some(task_id),
            runtime_id: None,
            kind: "rework_created".into(),
            detail: json!({ "rejected_units": rejected.len(), "note": note }),
        })?;
        store.save_run(&run)?;
        sink(AdeEvent::RunCreated {
            run_id: run_id.to_string(),
            title: run.title.clone(),
        });
        self.execute(&mut run, sink).await?;
        Ok(run)
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_batch_sequential(
        &self,
        run_id: &str,
        requirement: &Requirement,
        work_order: &WorkOrder,
        context: &ContextBundle,
        ready: Vec<WorkTask>,
        seq: &Arc<AtomicU64>,
        trace_lock: &Arc<Mutex<()>>,
        sink: &AdeEventSink,
    ) -> Vec<TaskResult> {
        let mut out = Vec::new();
        for task in ready {
            out.push(
                self.run_single_task(
                    run_id,
                    requirement,
                    work_order,
                    context,
                    &task,
                    seq,
                    trace_lock,
                    sink,
                    &self.workspace,
                    None,
                )
                .await,
            );
        }
        out
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_isolated_batch(
        &self,
        run_id: &str,
        requirement: &Requirement,
        work_order: &WorkOrder,
        ready: &[WorkTask],
        worktrees: &[(String, IsolatedWorktree)],
        base_commit: &str,
        context: &ContextBundle,
        store: &AdeStore,
        seq: &Arc<AtomicU64>,
        trace_lock: &Arc<Mutex<()>>,
        sink: &AdeEventSink,
    ) -> (Vec<TaskResult>, Option<MergeGateReport>) {
        let futures = ready.iter().cloned().map(|task| {
            let harness = self;
            let run_id = run_id.to_string();
            let requirement = requirement.clone();
            let order = work_order.clone();
            let context = context.clone();
            let seq = seq.clone();
            let trace_lock = trace_lock.clone();
            let sink = sink.clone();
            let worktree = worktrees
                .iter()
                .find(|(task_id, _)| task_id == &task.id)
                .map(|(_, worktree)| worktree.clone());
            async move {
                let execution_workspace = worktree
                    .as_ref()
                    .map(|worktree| PathBuf::from(&worktree.path))
                    .unwrap_or_else(|| harness.workspace.clone());
                harness
                    .run_single_task(
                        &run_id,
                        &requirement,
                        &order,
                        &context,
                        &task,
                        &seq,
                        &trace_lock,
                        &sink,
                        &execution_workspace,
                        worktree.as_ref(),
                    )
                    .await
            }
        });
        let mut results = join_all(futures).await;

        let mut gate_patches: Vec<MergePatch> = Vec::new();
        let mut pending_merge: Vec<(usize, IsolatedWorktree)> = Vec::new();
        for (index, result) in results.iter_mut().enumerate() {
            let Some((_, worktree)) = worktrees
                .iter()
                .find(|(task_id, _)| task_id == &result.task_id)
            else {
                continue;
            };
            if result.state != TaskState::Done {
                cleanup_worktree(&self.workspace, worktree);
                continue;
            }
            match capture_worktree_change(worktree) {
                Ok(change) => {
                    if let Some(patch) = change.patch {
                        let patch_path = store
                            .run_dir(run_id)
                            .join("patches")
                            .join(format!("{}.patch", result.task_id));
                        let write_result = patch_path
                            .parent()
                            .map(|parent| fs::create_dir_all(parent).map_err(|e| e.to_string()))
                            .unwrap_or(Ok(()))
                            .and_then(|_| {
                                fs::write(&patch_path, patch.as_bytes()).map_err(|e| e.to_string())
                            });
                        match write_result {
                            Ok(()) => {
                                result.changed_files = change.changed_files;
                                gate_patches.push(MergePatch {
                                    task_id: result.task_id.clone(),
                                    patch_path,
                                    changed_files: result.changed_files.clone(),
                                    worktree_path: Some(PathBuf::from(&worktree.path)),
                                });
                                pending_merge.push((index, worktree.clone()));
                            }
                            Err(error) => {
                                result.state = TaskState::Failed;
                                result.error = Some(format!("保存隔离补丁失败: {error}"));
                                result.changed_files.clear();
                                cleanup_worktree(&self.workspace, worktree);
                            }
                        }
                    } else if change.changed_files.is_empty() {
                        result.changed_files.clear();
                        cleanup_worktree(&self.workspace, worktree);
                    } else {
                        result.state = TaskState::Failed;
                        result.error = Some("隔离执行产生了文件改动但无法生成合并补丁".into());
                        result.changed_files.clear();
                        cleanup_worktree(&self.workspace, worktree);
                    }
                }
                Err(error) => {
                    result.state = TaskState::Failed;
                    result.error = Some(format!("捕获隔离改动失败: {error}"));
                    result.changed_files.clear();
                    cleanup_worktree(&self.workspace, worktree);
                }
            }
        }
        if gate_patches.is_empty() {
            return (results, None);
        }
        let report = run_merge_gate(
            &self.workspace,
            base_commit,
            &gate_patches,
            &self.merge_gate_commands,
            &self.eval_options,
        )
        .await;
        trace_event(
            store,
            seq,
            trace_lock,
            run_id,
            None,
            "merge_gate",
            json!({
                "ok": report.ok,
                "base_commit": base_commit,
                "isolated_tasks": report.isolated_tasks,
                "merged_tasks": report.merged_tasks,
                "issues": report.issues,
                "resolved_overlaps": report.resolved_overlaps,
                "contracts": report.contracts,
                "gate_commands": report.gate_commands,
                "eval": report.eval.as_ref().map(|eval| json!({
                    "ok": eval.ok,
                    "passed": eval.passed,
                    "total": eval.total,
                    "error": eval.error,
                })),
            }),
        );
        if report.ok {
            for (_, worktree) in &pending_merge {
                cleanup_worktree(&self.workspace, worktree);
            }
        } else {
            let failure = report.failure_summary();
            for (index, worktree) in &pending_merge {
                if let Some(result) = results.get_mut(*index) {
                    result.state = TaskState::Failed;
                    result.error =
                        Some(format!("{failure}（隔离 worktree 保留：{}）", worktree.path));
                    result.changed_files.clear();
                    result.artifacts.clear();
                }
            }
        }
        (results, Some(report))
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_single_task(
        &self,
        run_id: &str,
        requirement: &Requirement,
        work_order: &WorkOrder,
        context: &ContextBundle,
        task: &WorkTask,
        seq: &Arc<AtomicU64>,
        trace_lock: &Arc<Mutex<()>>,
        sink: &AdeEventSink,
        execution_workspace: &Path,
        worktree: Option<&IsolatedWorktree>,
    ) -> TaskResult {
        let store = self.store();
        let started_ms = now_ms();
        let candidates = self.candidate_runtimes(task.role, &work_order.preferred_agents);
        if candidates.is_empty() {
            return TaskResult {
                task_id: task.id.clone(),
                state: TaskState::Failed,
                assignee: None,
                attempts: 0,
                summary: None,
                error: Some(format!(
                    "未找到可用的「{}」外部 Agent：请安装 codex / claude / qoder / opencode，或在 .harness/agents.json 中配置后刷新",
                    task.role.label()
                )),
                artifacts: vec![],
                changed_files: vec![],
                started_ms: Some(started_ms),
                finished_ms: Some(now_ms()),
                session_id: None,
            };
        }
        let total_attempts = self.max_attempts.max(candidates.len() as u32);
        let task_before = snapshot_changes(execution_workspace);
        let mut attempts = 0u32;
        let mut candidate_index = 0usize;
        let mut last_error: Option<String> = None;
        let mut runtime_id: Option<String> = None;
        let mut last_session: Option<String> = None;
        let mut prev_runtime_id: Option<String> = None;
        let mut prev_failure_reason: Option<String> = None;

        while attempts < total_attempts {
            let runtime = candidates[candidate_index % candidates.len()].clone();
            candidate_index += 1;
            attempts += 1;
            let descriptor = runtime.descriptor();

            // 失败/卡死后切换到另一个可用 Agent：广播接管事件并留痕。
            if let Some(previous) = prev_runtime_id.as_deref() {
                if previous != descriptor.id {
                    let reason = prev_failure_reason
                        .clone()
                        .unwrap_or_else(|| "上一执行者失败".into());
                    trace_event(
                        &store,
                        seq,
                        trace_lock,
                        run_id,
                        Some(task.id.clone()),
                        "agent_takeover",
                        json!({
                            "from": previous,
                            "to": descriptor.id,
                            "reason": reason,
                            "attempt": attempts,
                        }),
                    );
                    sink(AdeEvent::TaskFailover {
                        run_id: run_id.to_string(),
                        task_id: task.id.clone(),
                        from: previous.to_string(),
                        to: descriptor.id.clone(),
                        reason: reason.clone(),
                    });
                }
            }
            runtime_id = Some(descriptor.id.clone());

            let mut prompt = build_task_prompt(
                requirement,
                work_order,
                context,
                task,
                run_id,
                execution_workspace,
            );
            if attempts > 1 {
                let previous = prev_runtime_id
                    .as_deref()
                    .unwrap_or(&descriptor.id);
                let reason = prev_failure_reason
                    .as_deref()
                    .unwrap_or("上一执行者未完成");
                prompt.push_str(&format!(
                    "\n## 接管说明\n\n上一执行者 `{previous}` 在本次任务中失败或卡住（{reason}），由你接手继续推进。工作区可能已存在部分改动，请先检查当前状态与已有产物，在保留有效成果的基础上继续完成，避免重复劳动或覆盖已完成内容。\n"
                ));
            }
            if let Err(error) = store.write_prompt(run_id, &task.id, &prompt) {
                return TaskResult {
                    task_id: task.id.clone(),
                    state: TaskState::Failed,
                    assignee: runtime_id.clone(),
                    attempts,
                    summary: None,
                    error: Some(format!("写入提示词快照失败: {error}")),
                    artifacts: vec![],
                    changed_files: vec![],
                    started_ms: Some(started_ms),
                    finished_ms: Some(now_ms()),
                    session_id: None,
                };
            }
            {
                let _guard = trace_lock.lock().unwrap();
                let _ = store.append_trace(&TraceRecord {
                    seq: seq.fetch_add(1, Ordering::SeqCst),
                    ts_ms: now_ms(),
                    run_id: run_id.to_string(),
                    task_id: Some(task.id.clone()),
                    runtime_id: Some(descriptor.id.clone()),
                    kind: "task_dispatched".into(),
                    detail: json!({
                        "attempt": attempts,
                        "role": task.role,
                        "protocol": descriptor.protocol,
                        "title": task.title,
                        "workspace": execution_workspace.to_string_lossy(),
                        "worktree": worktree.map(|worktree| worktree.branch.clone()),
                        "takeover": attempts > 1,
                    }),
                });
            }
            sink(AdeEvent::TaskStarted {
                run_id: run_id.to_string(),
                task_id: task.id.clone(),
                runtime_id: descriptor.id.clone(),
                role: task.role,
            });

            let context_path = store.run_dir(run_id).join("context.md");
            let resume_session = last_session.clone().or_else(|| {
                task.resume_from
                    .as_deref()
                    .and_then(|id| work_order.task(id))
                    .filter(|prev| prev.assignee.as_deref() == Some(descriptor.id.as_str()))
                    .and_then(|prev| prev.session_id.clone())
            });
            let request = AgentTaskRequest {
                run_id: run_id.to_string(),
                task_id: task.id.clone(),
                title: task.title.clone(),
                prompt,
                workspace: execution_workspace.to_path_buf(),
                context_files: vec![context_path],
                model: None,
                timeout_secs: Some(self.task_timeout_secs),
                resume_session,
                permission: task.permission.clone(),
            };
            let request_resume_session = request.resume_session.clone();
            let (progress_tx, mut progress_rx) = tokio::sync::watch::channel(tokio::time::Instant::now());
            let agent_sink: AgentEventSink = {
                let store = store.clone();
                let run_id = run_id.to_string();
                let task_id = task.id.clone();
                let runtime_id = descriptor.id.clone();
                let seq = seq.clone();
                let trace_lock = trace_lock.clone();
                let outer_sink = sink.clone();
                Arc::new(move |event: AgentRuntimeEvent| {
                    let _ = progress_tx.send(tokio::time::Instant::now());
                    let traceable = !matches!(
                        event,
                        AgentRuntimeEvent::TextDelta { .. } | AgentRuntimeEvent::ReasoningDelta { .. }
                    );
                    if traceable {
                        let _guard = trace_lock.lock().unwrap();
                        let record = TraceRecord {
                            seq: seq.fetch_add(1, Ordering::SeqCst),
                            ts_ms: now_ms(),
                            run_id: run_id.clone(),
                            task_id: Some(task_id.clone()),
                            runtime_id: Some(runtime_id.clone()),
                            kind: "agent_event".into(),
                            detail: serde_json::to_value(&event).unwrap_or(serde_json::Value::Null),
                        };
                        let _ = store.append_trace(&record);
                    }
                    outer_sink(AdeEvent::Agent {
                        run_id: run_id.clone(),
                        task_id: task_id.clone(),
                        event: event.clone(),
                    });
                })
            };

            let mut run_future = Box::pin(runtime.run(request, agent_sink));
            let idle = Duration::from_secs(self.idle_timeout_secs.max(1));
            enum WaitOutcome {
                Finished(harness_core::error::Result<harness_capability::agent_runtime::AgentRunOutcome>),
                Stalled,
            }
            let waited = async {
                let mut last = tokio::time::Instant::now();
                loop {
                    let deadline = last + idle;
                    tokio::select! {
                        result = &mut run_future => break WaitOutcome::Finished(result),
                        changed = progress_rx.changed() => {
                            if changed.is_ok() {
                                last = tokio::time::Instant::now();
                            } else {
                                tokio::time::sleep_until(deadline).await;
                                break WaitOutcome::Stalled;
                            }
                        }
                        _ = tokio::time::sleep_until(deadline) => break WaitOutcome::Stalled,
                    }
                }
            }
            .await;

            let outcome = match waited {
                WaitOutcome::Stalled => {
                    let _ = runtime.cancel(run_id).await;
                    drop(run_future);
                    let reason = format!(
                        "Agent `{}` 在 {} 秒内无任何进展（判定卡死/失联），已中止并尝试接管",
                        descriptor.id, self.idle_timeout_secs
                    );
                    trace_event(
                        &store,
                        seq,
                        trace_lock,
                        run_id,
                        Some(task.id.clone()),
                        "task_stalled",
                        json!({
                            "runtime_id": descriptor.id,
                            "idle_timeout_secs": self.idle_timeout_secs,
                            "attempt": attempts,
                            "reason": reason,
                        }),
                    );
                    prev_runtime_id = Some(descriptor.id.clone());
                    prev_failure_reason = Some(reason.clone());
                    last_error = Some(reason);
                    if attempts < total_attempts {
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    }
                    continue;
                }
                WaitOutcome::Finished(result) => result,
            };
            drop(run_future);
            let after = snapshot_changes(execution_workspace);
            let mut changed = changed_between(&task_before, &after);
            let mut artifacts: Vec<String> = Vec::new();
            match &outcome {
                Ok(out) => {
                    for artifact in &out.artifacts {
                        if !artifacts.contains(artifact) {
                            artifacts.push(artifact.clone());
                        }
                        if !changed.contains(artifact)
                            && execution_workspace.join(artifact).is_file()
                            && !artifact.starts_with(ADE_DIR_REL)
                        {
                            changed.push(artifact.clone());
                        }
                    }
                }
                Err(error) => {
                    last_error = Some(format!("外部 Agent 调用失败: {error}"));
                }
            }
            if let Ok(out) = outcome {
                let session_id = out
                    .session_id
                    .clone()
                    .or_else(|| request_resume_session.clone());
                if session_id.is_some() {
                    last_session = session_id.clone();
                }
                if out.ok {
                    let _guard = trace_lock.lock().unwrap();
                    let _ = store.append_trace(&TraceRecord {
                        seq: seq.fetch_add(1, Ordering::SeqCst),
                        ts_ms: now_ms(),
                        run_id: run_id.to_string(),
                        task_id: Some(task.id.clone()),
                        runtime_id: Some(descriptor.id.clone()),
                        kind: "task_finished".into(),
                        detail: json!({
                            "ok": true,
                            "attempt": attempts,
                            "changed_files": changed,
                            "artifacts": artifacts,
                            "session_id": session_id,
                        }),
                    });
                    return TaskResult {
                        task_id: task.id.clone(),
                        state: TaskState::Done,
                        assignee: runtime_id,
                        attempts,
                        summary: Some(out.summary),
                        error: None,
                        artifacts,
                        changed_files: changed,
                        started_ms: Some(started_ms),
                        finished_ms: Some(now_ms()),
                        session_id,
                    };
                } else {
                    let message = if out.stderr_tail.trim().is_empty() {
                        format!("Agent 返回失败（exit_code={:?}）", out.exit_code)
                    } else {
                        out.stderr_tail.clone()
                    };
                    last_error = Some(message);
                }
            }
            prev_runtime_id = Some(descriptor.id.clone());
            prev_failure_reason = last_error.clone();
            if attempts < total_attempts {
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
        }
        let error = last_error.unwrap_or_else(|| "未知失败".into());
        {
            let _guard = trace_lock.lock().unwrap();
            let _ = store.append_trace(&TraceRecord {
                seq: seq.fetch_add(1, Ordering::SeqCst),
                ts_ms: now_ms(),
                run_id: run_id.to_string(),
                task_id: Some(task.id.clone()),
                runtime_id: runtime_id.clone(),
                kind: "task_failed".into(),
                detail: json!({ "attempts": attempts, "error": error }),
            });
        }
        TaskResult {
            task_id: task.id.clone(),
            state: TaskState::Failed,
            assignee: runtime_id,
            attempts,
            summary: None,
            error: Some(error),
            artifacts: vec![],
            changed_files: vec![],
            started_ms: Some(started_ms),
            finished_ms: Some(now_ms()),
            session_id: last_session,
        }
    }
}

fn is_write_role(role: AgentRole) -> bool {
    matches!(role, AgentRole::Coding | AgentRole::Integration)
}

fn trace_event(
    store: &AdeStore,
    seq: &Arc<AtomicU64>,
    trace_lock: &Arc<Mutex<()>>,
    run_id: &str,
    task_id: Option<String>,
    kind: &str,
    detail: serde_json::Value,
) {
    let _guard = trace_lock.lock().unwrap();
    let _ = store.append_trace(&TraceRecord {
        seq: seq.fetch_add(1, Ordering::SeqCst),
        ts_ms: now_ms(),
        run_id: run_id.to_string(),
        task_id,
        runtime_id: None,
        kind: kind.to_string(),
        detail,
    });
}

fn new_run_id() -> String {
    format!("run-{}-{}", now_ms(), uuid::Uuid::new_v4().simple().to_string()[..6].to_string())
}

fn empty_order(requirement: &Requirement) -> WorkOrder {
    WorkOrder {
        id: format!("wo-{}", now_ms()),
        requirement_id: requirement.id.clone(),
        goal: requirement.title.clone(),
        tasks: vec![],
        preferred_agents: vec![],
    }
}

fn deps_done(order: &WorkOrder, task: &WorkTask) -> bool {
    task.depends_on.iter().all(|dep| {
        order
            .task(dep)
            .map(|t| t.state == TaskState::Done)
            .unwrap_or(false)
    })
}

fn skip_blocked_tasks(order: &mut WorkOrder) {
    loop {
        let mut to_skip = Vec::new();
        for task in &order.tasks {
            if task.state != TaskState::Pending {
                continue;
            }
            let all_terminal = task.depends_on.iter().all(|dep| {
                order
                    .task(dep)
                    .map(|t| !matches!(t.state, TaskState::Pending | TaskState::Running))
                    .unwrap_or(true)
            });
            let any_failed = task.depends_on.iter().any(|dep| {
                order
                    .task(dep)
                    .map(|t| matches!(t.state, TaskState::Failed | TaskState::Skipped))
                    .unwrap_or(true)
            });
            if all_terminal && any_failed {
                to_skip.push(task.id.clone());
            }
        }
        if to_skip.is_empty() {
            break;
        }
        for id in to_skip {
            if let Some(task) = order.task_mut(&id) {
                task.state = TaskState::Skipped;
                task.error = Some("前置任务未成功完成".into());
            }
        }
    }
}

fn build_context_bundle(run: &AdeRun) -> ContextBundle {
    let mut artifacts = Vec::new();
    for task in &run.work_order.tasks {
        for artifact in task.artifacts.iter().chain(task.changed_files.iter()) {
            if !artifacts.contains(artifact) {
                artifacts.push(artifact.clone());
            }
        }
    }
    ContextBundle {
        run_id: run.run_id.clone(),
        goal: run
            .requirement
            .goals
            .first()
            .cloned()
            .unwrap_or_else(|| run.title.clone()),
        constraints: run.requirement.constraints.clone(),
        acceptance: run
            .requirement
            .acceptance
            .iter()
            .map(|c| format!("{} {}", c.id, c.text))
            .collect(),
        skills: run.requirement.skills.clone(),
        shared_facts: Vec::new(),
        handoff_notes: Vec::new(),
        artifacts,
        mcp_resources: Vec::new(),
    }
}

fn apply_task_result(run: &mut AdeRun, context: &mut ContextBundle, result: &TaskResult) {
    if let Some(task) = run.work_order.task_mut(&result.task_id) {
        task.state = result.state;
        task.assignee = result.assignee.clone();
        task.attempts = result.attempts;
        task.summary = result.summary.clone();
        task.error = result.error.clone();
        task.artifacts = result.artifacts.clone();
        task.changed_files = result.changed_files.clone();
        task.started_ms = result.started_ms;
        task.finished_ms = result.finished_ms;
        if result.session_id.is_some() {
            task.session_id = result.session_id.clone();
        }
    }
    if result.state == TaskState::Done {
        let summary = result.summary.clone().unwrap_or_default();
        context.handoff_notes.push(HandoffNote {
            from_task: result.task_id.clone(),
            summary: summary.clone(),
            artifacts: result.artifacts.clone(),
            changed_files: result.changed_files.clone(),
        });
        if !summary.trim().is_empty() {
            context.shared_facts.push(SharedFact {
                key: format!("任务 {} 结论", result.task_id),
                value: truncate(summary.trim(), 600),
                source_task: result.task_id.clone(),
            });
        }
        for artifact in result.artifacts.iter().chain(result.changed_files.iter()) {
            if !context.artifacts.contains(artifact) {
                context.artifacts.push(artifact.clone());
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn build_task_prompt(
    requirement: &Requirement,
    work_order: &WorkOrder,
    context: &ContextBundle,
    task: &WorkTask,
    run_id: &str,
    execution_workspace: &Path,
) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "# ADE 委托任务（{} / {}）\n\n你是 ADE 编排器委托的执行者，角色：{}。请直接在工作区实施并给出可验证结果。\n\n执行工作区（所有文件改动必须落在这里）：`{}`\n\n",
        run_id,
        task.id,
        task.role.label(),
        execution_workspace.display()
    ));
    out.push_str("## 需求目标\n\n");
    for goal in &requirement.goals {
        out.push_str(&format!("- {goal}\n"));
    }
    if !requirement.non_goals.is_empty() {
        out.push_str("\n## 非目标（不要做）\n\n");
        for item in &requirement.non_goals {
            out.push_str(&format!("- {item}\n"));
        }
    }
    if !requirement.constraints.is_empty() {
        out.push_str("\n## 约束\n\n");
        for item in &requirement.constraints {
            out.push_str(&format!("- {item}\n"));
        }
    }
    out.push_str("\n## 验收标准\n\n");
    for item in &requirement.acceptance {
        out.push_str(&format!("- {} {}\n", item.id, item.text));
    }
    out.push('\n');
    out.push_str(&render_task_context(
        requirement,
        work_order,
        context,
        task,
        ContextBudget::from_env().max_chars,
    ));
    out.push_str(&format!(
        "\n## 当前任务：{}（{}）\n\n{}\n\n## 期望输出\n\n{}\n",
        task.title,
        task.role.label(),
        task.instruction,
        task.expected_output
    ));
    out.push_str(
        "\n## 执行纪律\n\n\
         - 只修改与当前需求直接相关的文件；不要提交或推送 git；\n\
         - 不要修改 `.harness/ade/` 下的编排记录；\n\
         - 不得伪造验证结果；未执行的命令要明确标注未执行；\n\
         - 最终消息请用中文给出：改动文件、实现/验证结果、对验收标准的核对、遗留风险。\n",
    );
    out
}

fn truncate(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        text.to_string()
    } else {
        let mut out: String = text.chars().take(max_chars).collect();
        out.push('…');
        out
    }
}

/// 供 UI/CLI 使用的跳转辅助：当前工作区默认存储。
pub fn default_store(workspace: &std::path::Path) -> AdeStore {
    AdeStore::new(workspace)
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use harness_capability::agent_runtime::{
        AgentProtocol, AgentRunOutcome, AgentRuntimeDescriptor, AgentRuntimeKind,
        ExternalAgentRuntime,
    };
    use std::collections::HashMap;
    use std::sync::atomic::AtomicUsize;

    struct MockRuntime {
        id: String,
        role: AgentRole,
        mode: MockMode,
        calls: Arc<AtomicUsize>,
    }

    #[derive(Clone, Copy)]
    enum MockMode {
        WriteFile,
        Fail,
        SummaryOnly,
        WritePerTask,
        WriteShared,
        WriteSharedDisjoint,
        Hang,
    }

    #[async_trait]
    impl ExternalAgentRuntime for MockRuntime {
        fn descriptor(&self) -> AgentRuntimeDescriptor {
            AgentRuntimeDescriptor {
                id: self.id.clone(),
                display_name: self.id.clone(),
                kind: AgentRuntimeKind::Custom,
                protocol: AgentProtocol::Cli,
                command: self.id.clone(),
                available: true,
                version: None,
                config_dir: None,
                roles: vec![self.role],
                detail: String::new(),
            }
        }

        async fn run(
            &self,
            request: AgentTaskRequest,
            sink: AgentEventSink,
        ) -> Result<AgentRunOutcome> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            sink(AgentRuntimeEvent::SessionStarted {
                runtime_id: self.id.clone(),
                session_id: Some("mock-session".into()),
            });
            match self.mode {
                MockMode::Fail => {
                    sink(AgentRuntimeEvent::Failed {
                        error: "mock failure".into(),
                    });
                    Ok(AgentRunOutcome {
                        ok: false,
                        summary: String::new(),
                        session_id: None,
                        artifacts: vec![],
                        exit_code: Some(1),
                        stderr_tail: "mock failure".into(),
                    })
                }
                MockMode::WriteFile => {
                    let dir = request.workspace.join("src");
                    std::fs::create_dir_all(&dir).unwrap();
                    let file = dir.join("feature.rs");
                    std::fs::write(&file, "pub fn feature() -> bool { true }\n").unwrap();
                    sink(AgentRuntimeEvent::TextDelta {
                        text: "已实现并验证".into(),
                    });
                    sink(AgentRuntimeEvent::Artifact {
                        path: "src/feature.rs".into(),
                        kind: "file_change".into(),
                    });
                    Ok(AgentRunOutcome {
                        ok: true,
                        summary: "已实现 src/feature.rs，验证命令：无（模拟）".into(),
                        session_id: Some("mock-session".into()),
                        artifacts: vec!["src/feature.rs".into()],
                        exit_code: Some(0),
                        stderr_tail: String::new(),
                    })
                }
                MockMode::SummaryOnly => Ok(AgentRunOutcome {
                    ok: true,
                    summary: "验收标准已核对通过".into(),
                    session_id: None,
                    artifacts: vec![],
                    exit_code: Some(0),
                    stderr_tail: String::new(),
                }),
                MockMode::WritePerTask => {
                    let dir = request.workspace.join("src");
                    std::fs::create_dir_all(&dir).unwrap();
                    let file = dir.join(format!("{}.rs", request.task_id));
                    std::fs::write(&file, format!("// task {}\n", request.task_id)).unwrap();
                    sink(AgentRuntimeEvent::TextDelta {
                        text: format!("已实现 src/{}.rs", request.task_id),
                    });
                    Ok(AgentRunOutcome {
                        ok: true,
                        summary: format!("已实现 src/{}.rs", request.task_id),
                        session_id: Some("mock-session".into()),
                        artifacts: vec![],
                        exit_code: Some(0),
                        stderr_tail: String::new(),
                    })
                }
                MockMode::Hang => {
                    loop {
                        tokio::time::sleep(Duration::from_secs(3600)).await;
                    }
                }
                MockMode::WriteSharedDisjoint => {
                    let path = request.workspace.join("shared.txt");
                    let content = std::fs::read_to_string(&path).unwrap_or_default();
                    let content = if request.task_id == "t1" {
                        content.replacen("line 02", "line 02 BY_T1", 1)
                    } else {
                        content.replacen("line 18", "line 18 BY_T2", 1)
                    };
                    std::fs::write(&path, content).unwrap();
                    Ok(AgentRunOutcome {
                        ok: true,
                        summary: format!("已修改 shared.txt（{}）", request.task_id),
                        session_id: None,
                        artifacts: vec![],
                        exit_code: Some(0),
                        stderr_tail: String::new(),
                    })
                }
                MockMode::WriteShared => {
                    let dir = request.workspace.join("src");
                    std::fs::create_dir_all(&dir).unwrap();
                    std::fs::write(
                        dir.join("shared.rs"),
                        format!("// changed by {}\n", request.task_id),
                    )
                    .unwrap();
                    Ok(AgentRunOutcome {
                        ok: true,
                        summary: format!("已修改 src/shared.rs（{}）", request.task_id),
                        session_id: None,
                        artifacts: vec![],
                        exit_code: Some(0),
                        stderr_tail: String::new(),
                    })
                }
            }
        }
    }

    struct MockSet {
        runtimes: HashMap<String, Arc<dyn ExternalAgentRuntime>>,
    }

    impl AgentRuntimeSet for MockSet {
        fn descriptors(&self) -> Vec<AgentRuntimeDescriptor> {
            self.runtimes
                .values()
                .map(|runtime| runtime.descriptor())
                .collect()
        }

        fn runtime(&self, id: &str) -> Option<Arc<dyn ExternalAgentRuntime>> {
            self.runtimes.get(id).cloned()
        }
    }

    fn mock_set(mode: MockMode) -> (Arc<MockSet>, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let mut runtimes: HashMap<String, Arc<dyn ExternalAgentRuntime>> = HashMap::new();
        for (id, role) in [
            ("codex", AgentRole::Coding),
            ("qoder", AgentRole::Testing),
            ("opencode", AgentRole::Integration),
        ] {
            runtimes.insert(
                id.into(),
                Arc::new(MockRuntime {
                    id: id.into(),
                    role,
                    mode,
                    calls: calls.clone(),
                }),
            );
        }
        (Arc::new(MockSet { runtimes }), calls)
    }

    fn ready_requirement_text() -> &'static str {
        "## 目标\n给导出功能增加开关\n## 验收标准\n- 导出开关可切换\n- 关闭开关后不导出\n## 约束\n- 不要修改无关模块"
    }

    #[tokio::test]
    async fn start_executes_dag_and_builds_delivery() {
        let dir = tempfile::tempdir().unwrap();
        let (set, calls) = mock_set(MockMode::WriteFile);
        let orchestrator = AdeOrchestrator::new(dir.path(), set).with_limits(5, 1);
        let run = orchestrator.start(ready_requirement_text(), None).await.unwrap();
        assert_eq!(run.status, RunStatus::WaitingReview);
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        let tasks = &run.work_order.tasks;
        assert_eq!(tasks.len(), 3);
        assert!(tasks.iter().all(|t| t.state == TaskState::Done));
        assert_eq!(tasks[0].assignee.as_deref(), Some("codex"));
        assert_eq!(tasks[1].assignee.as_deref(), Some("qoder"));
        assert_eq!(tasks[2].assignee.as_deref(), Some("opencode"));
        assert!(tasks[0].changed_files.contains(&"src/feature.rs".to_string()));
        let delivery = run.delivery.as_ref().unwrap();
        assert!(delivery.units.iter().any(|u| u.title.contains("src/feature.rs")));
        let trace = orchestrator.store().read_trace(&run.run_id);
        assert!(trace.iter().any(|t| t.kind == "run_created"));
        assert!(trace.iter().any(|t| t.kind == "task_dispatched"));
        assert!(trace.iter().any(|t| t.kind == "task_finished"));
        assert!(trace.iter().any(|t| t.kind == "delivery_ready"));
        // 提示词快照落盘
        assert!(orchestrator.store().run_dir(&run.run_id).join("prompts/t1.md").is_file());
        assert!(orchestrator.store().run_dir(&run.run_id).join("context.md").is_file());
        // 共享上下文包含上游交接（t2 的交接记录）
        let context_md = std::fs::read_to_string(orchestrator.store().run_dir(&run.run_id).join("context.md")).unwrap();
        assert!(context_md.contains("来自任务 t1"));
    }

    #[tokio::test]
    async fn short_requirement_stops_at_clarification_then_resumes() {
        let dir = tempfile::tempdir().unwrap();
        let (set, calls) = mock_set(MockMode::WriteFile);
        let orchestrator = AdeOrchestrator::new(dir.path(), set).with_limits(5, 1);
        let run = orchestrator.start("做个导出", None).await.unwrap();
        assert_eq!(run.status, RunStatus::NeedsClarification);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert!(!run.requirement.clarifications.is_empty());

        // 按默认选项回答所有问题（补齐验收与范围约束后头部才可通过）
        let answers: Vec<(String, String)> = run
            .requirement
            .clarifications
            .iter()
            .map(|q| (q.id.clone(), q.options.first().cloned().unwrap_or_default()))
            .collect();
        let resumed = orchestrator
            .answer_clarifications(&run.run_id, &answers, None)
            .await
            .unwrap();
        assert_eq!(resumed.status, RunStatus::WaitingReview);
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn failing_agent_marks_task_failed_and_dependents_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let (set, _) = mock_set(MockMode::Fail);
        let orchestrator = AdeOrchestrator::new(dir.path(), set).with_limits(5, 1);
        let run = orchestrator.start(ready_requirement_text(), None).await.unwrap();
        assert_eq!(run.status, RunStatus::Failed);
        assert_eq!(run.work_order.tasks[0].state, TaskState::Failed);
        assert_eq!(run.work_order.tasks[1].state, TaskState::Skipped);
        assert_eq!(run.work_order.tasks[2].state, TaskState::Skipped);
        let delivery = run.delivery.as_ref().unwrap();
        assert!(delivery.units.iter().any(|u| u.kind == ReviewUnitKind::Risk));
    }

    #[tokio::test]
    async fn review_reject_and_rework_creates_new_task() {
        let dir = tempfile::tempdir().unwrap();
        let (set, calls) = mock_set(MockMode::WriteFile);
        let orchestrator = AdeOrchestrator::new(dir.path(), set).with_limits(5, 1);
        let run = orchestrator.start(ready_requirement_text(), None).await.unwrap();
        let unit_id = run.delivery.as_ref().unwrap().units[0].id.clone();
        let updated = orchestrator
            .decide(
                &run.run_id,
                &unit_id,
                ReviewDecision::Rejected {
                    reason: "改动范围过大".into(),
                    decided_ms: now_ms(),
                },
                None,
            )
            .unwrap();
        assert_eq!(updated.status, RunStatus::ChangesRequested);
        let reworked = orchestrator
            .rework(&run.run_id, "请缩小改动范围", None)
            .await
            .unwrap();
        assert_eq!(reworked.work_order.tasks.len(), 4);
        assert_eq!(reworked.work_order.tasks[3].state, TaskState::Done);
        assert_eq!(calls.load(Ordering::SeqCst), 4);
        assert_eq!(reworked.status, RunStatus::WaitingReview);
    }

    #[tokio::test]
    async fn approving_all_units_completes_run() {
        let dir = tempfile::tempdir().unwrap();
        let (set, _) = mock_set(MockMode::WriteFile);
        let orchestrator = AdeOrchestrator::new(dir.path(), set).with_limits(5, 1);
        let run = orchestrator.start(ready_requirement_text(), None).await.unwrap();
        let unit_ids: Vec<String> = run
            .delivery
            .as_ref()
            .unwrap()
            .units
            .iter()
            .map(|u| u.id.clone())
            .collect();
        let mut last = run;
        for unit_id in unit_ids {
            last = orchestrator
                .decide(
                    &last.run_id,
                    &unit_id,
                    ReviewDecision::Approved {
                        note: "ok".into(),
                        decided_ms: now_ms(),
                    },
                    None,
                )
                .unwrap();
        }
        assert_eq!(last.status, RunStatus::Completed);
    }

    #[tokio::test]
    async fn missing_runtime_fails_clearly() {
        let dir = tempfile::tempdir().unwrap();
        let empty = Arc::new(MockSet {
            runtimes: HashMap::new(),
        });
        let orchestrator = AdeOrchestrator::new(dir.path(), empty).with_limits(5, 1);
        let run = orchestrator.start(ready_requirement_text(), None).await.unwrap();
        assert_eq!(run.status, RunStatus::Failed);
        assert!(run.work_order.tasks[0]
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("未找到可用"));
    }

    #[test]
    fn summary_only_mock_compiles() {
        let (set, _) = mock_set(MockMode::SummaryOnly);
        assert!(set.runtime("codex").is_some());
    }
    struct RecordingRuntime {
        id: String,
        calls: Arc<AtomicUsize>,
        permissions: Arc<Mutex<Vec<AgentPermissionPolicy>>>,
        resumes: Arc<Mutex<Vec<Option<String>>>>,
    }

    #[async_trait]
    impl ExternalAgentRuntime for RecordingRuntime {
        fn descriptor(&self) -> AgentRuntimeDescriptor {
            AgentRuntimeDescriptor {
                id: self.id.clone(),
                display_name: self.id.clone(),
                kind: AgentRuntimeKind::Custom,
                protocol: AgentProtocol::Cli,
                command: self.id.clone(),
                available: true,
                version: None,
                config_dir: None,
                roles: vec![
                    AgentRole::Planning,
                    AgentRole::Coding,
                    AgentRole::Testing,
                    AgentRole::Review,
                    AgentRole::Integration,
                ],
                detail: String::new(),
            }
        }

        async fn run(
            &self,
            request: AgentTaskRequest,
            sink: AgentEventSink,
        ) -> Result<AgentRunOutcome> {
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            self.permissions.lock().unwrap().push(request.permission.clone());
            self.resumes.lock().unwrap().push(request.resume_session.clone());
            let dir = request.workspace.join("src");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("rec.rs"), format!("// call {call}\n")).unwrap();
            sink(AgentRuntimeEvent::TextDelta {
                text: format!("recorded call {call}"),
            });
            Ok(AgentRunOutcome {
                ok: true,
                summary: format!("recorded call {call}"),
                session_id: Some("rec-sess".into()),
                artifacts: vec![],
                exit_code: Some(0),
                stderr_tail: String::new(),
            })
        }
    }

    struct RecordingSet {
        runtime: Arc<RecordingRuntime>,
    }

    impl AgentRuntimeSet for RecordingSet {
        fn descriptors(&self) -> Vec<AgentRuntimeDescriptor> {
            vec![self.runtime.descriptor()]
        }

        fn runtime(&self, id: &str) -> Option<Arc<dyn ExternalAgentRuntime>> {
            (id == self.runtime.id).then(|| self.runtime.clone() as Arc<dyn ExternalAgentRuntime>)
        }
    }

    #[tokio::test]
    async fn permission_and_resume_pass_through_to_agent_requests() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = Arc::new(RecordingRuntime {
            id: "rec".into(),
            calls: Arc::new(AtomicUsize::new(0)),
            permissions: Arc::new(Mutex::new(Vec::new())),
            resumes: Arc::new(Mutex::new(Vec::new())),
        });
        let set = Arc::new(RecordingSet {
            runtime: runtime.clone(),
        });
        let orchestrator = AdeOrchestrator::new(dir.path(), set)
            .with_limits(5, 1)
            .with_permission(AgentPermissionPolicy::with_mode(AgentPermissionMode::ReadOnly));
        let run = orchestrator.start(ready_requirement_text(), None).await.unwrap();
        assert_eq!(run.status, RunStatus::WaitingReview);
        {
            let permissions = runtime.permissions.lock().unwrap();
            assert_eq!(permissions.len(), 3);
            assert!(permissions.iter().all(|p| p.mode == AgentPermissionMode::ReadOnly));
            let resumes = runtime.resumes.lock().unwrap();
            assert!(resumes.iter().all(|session| session.is_none()));
        }
        assert!(run
            .work_order
            .tasks
            .iter()
            .all(|task| task.session_id.as_deref() == Some("rec-sess")));

        let unit_id = run.delivery.as_ref().unwrap().units[0].id.clone();
        orchestrator
            .decide(
                &run.run_id,
                &unit_id,
                ReviewDecision::Rejected {
                    reason: "需要修正".into(),
                    decided_ms: now_ms(),
                },
                None,
            )
            .unwrap();
        let reworked = orchestrator.rework(&run.run_id, "请修正", None).await.unwrap();
        assert_eq!(reworked.work_order.tasks.len(), 4);
        assert_eq!(
            reworked.work_order.tasks.last().unwrap().permission.mode,
            AgentPermissionMode::ReadOnly
        );
        let resumes = runtime.resumes.lock().unwrap();
        assert_eq!(resumes.len(), 4);
        assert_eq!(resumes[3].as_deref(), Some("rec-sess"));
    }

    fn git_run(cwd: &std::path::Path, args: &[&str]) {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(cwd)
            .args(args)
            .output()
            .expect("run git");
        assert!(
            output.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn init_git_workspace() -> Option<tempfile::TempDir> {
        if !crate::ade::isolation::git_available() {
            return None;
        }
        let dir = tempfile::tempdir().unwrap();
        git_run(dir.path(), &["init"]);
        std::fs::write(dir.path().join("base.txt"), "base\n").unwrap();
        git_run(dir.path(), &["add", "."]);
        git_run(
            dir.path(),
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-m",
                "init",
            ],
        );
        Some(dir)
    }

    fn parallel_work_order() -> WorkOrder {
        let task = |id: &str| WorkTask {
            id: id.into(),
            title: format!("并行任务 {id}"),
            role: AgentRole::Coding,
            depends_on: vec![],
            instruction: format!("实现 {id}"),
            expected_output: "完成".into(),
            state: TaskState::Pending,
            assignee: None,
            attempts: 0,
            summary: None,
            artifacts: vec![],
            changed_files: vec![],
            error: None,
            started_ms: None,
            finished_ms: None,
            permission: AgentPermissionPolicy::default(),
            session_id: None,
            resume_from: None,
        };
        WorkOrder {
            id: "wo-par".into(),
            requirement_id: "req-par".into(),
            goal: "并行实现两个独立模块".into(),
            tasks: vec![task("t1"), task("t2")],
            preferred_agents: vec![],
        }
    }

    fn parallel_run(work_order: WorkOrder) -> AdeRun {
        let requirement = Requirement {
            id: "req-par".into(),
            title: "并行实现".into(),
            raw: "## 目标\n并行实现两个独立模块\n## 验收标准\n- 两个模块都实现\n- 无冲突合并\n## 约束\n- 不改无关模块".into(),
            goals: vec!["并行实现两个独立模块".into()],
            non_goals: vec![],
            constraints: vec!["不改无关模块".into()],
            acceptance: vec![
                AcceptanceCriterion {
                    id: "ac-1".into(),
                    text: "两个模块都实现".into(),
                    verified: false,
                    evidence: vec![],
                },
                AcceptanceCriterion {
                    id: "ac-2".into(),
                    text: "无冲突合并".into(),
                    verified: false,
                    evidence: vec![],
                },
            ],
            clarifications: vec![],
            expert_reviews: vec![],
            skills: vec![],
            status: RunStatus::ReadyForImplementation,
        };
        AdeRun {
            run_id: "run-par".into(),
            title: "并行实现".into(),
            status: RunStatus::ReadyForImplementation,
            created_ms: now_ms(),
            updated_ms: now_ms(),
            requirement,
            work_order,
            delivery: None,
            merge_gate: None,
        }
    }

    fn write_passing_corpus(workspace: &std::path::Path) {
        let check_t1 = if cfg!(windows) {
            "if not exist src\\t1.rs exit /b 1"
        } else {
            "test -f src/t1.rs"
        };
        let corpus = crate::ade::EvalCorpus {
            version: 1,
            description: "merge gate corpus".into(),
            cases: vec![crate::ade::EvalCase {
                id: "merged-t1".into(),
                title: "合并后 t1 文件存在".into(),
                description: String::new(),
                command: check_t1.into(),
                expect_exit_code: 0,
                timeout_secs: 10,
                enabled: true,
                category: String::new(),
                tags: vec![],
            }],
        };
        crate::ade::save_corpus(workspace, &corpus).unwrap();
    }

    #[tokio::test]
    async fn parallel_write_tasks_use_worktrees_and_pass_merge_gate() {
        let Some(dir) = init_git_workspace() else {
            return;
        };
        write_passing_corpus(dir.path());
        let (set, calls) = mock_set(MockMode::WritePerTask);
        let orchestrator = AdeOrchestrator::new(dir.path(), set).with_limits(5, 1);
        let mut run = parallel_run(parallel_work_order());
        orchestrator
            .execute(&mut run, Arc::new(|_| {}))
            .await
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(run.status, RunStatus::WaitingReview);
        assert!(run.work_order.tasks.iter().all(|t| t.state == TaskState::Done));
        assert!(dir.path().join("src/t1.rs").is_file());
        assert!(dir.path().join("src/t2.rs").is_file());
        let report = run.merge_gate.as_ref().expect("merge gate report");
        assert!(report.ok, "{report:?}");
        assert_eq!(report.merged_tasks, vec!["t1", "t2"]);
        let eval = report.eval.as_ref().expect("eval report");
        assert!(eval.ok && eval.passed == 1, "{eval:?}");
        // worktree 已清理
        assert!(!dir
            .path()
            .join(".harness/ade/worktrees/run-par/t1")
            .exists());
        assert!(!dir
            .path()
            .join(".harness/ade/worktrees/run-par/t2")
            .exists());
        let trace = orchestrator.store().read_trace("run-par");
        assert!(trace.iter().any(|t| t.kind == "worktree_created"));
        assert!(trace.iter().any(|t| t.kind == "merge_gate"));
    }

    #[tokio::test]
    async fn parallel_write_overlap_fails_gate_and_keeps_main_untouched() {
        let Some(dir) = init_git_workspace() else {
            return;
        };
        let (set, _) = mock_set(MockMode::WriteShared);
        let orchestrator = AdeOrchestrator::new(dir.path(), set).with_limits(5, 1);
        let mut run = parallel_run(parallel_work_order());
        orchestrator
            .execute(&mut run, Arc::new(|_| {}))
            .await
            .unwrap();
        assert_eq!(run.status, RunStatus::Failed);
        assert!(run.work_order.tasks.iter().all(|t| t.state == TaskState::Failed));
        assert!(run
            .work_order
            .tasks
            .iter()
            .all(|t| t.error.as_deref().unwrap_or_default().contains("合并门禁失败")));
        assert!(!dir.path().join("src/shared.rs").exists());
        let report = run.merge_gate.as_ref().unwrap();
        assert!(!report.ok);
        assert!(report
            .issues
            .iter()
            .any(|issue| issue.kind == "overlap_conflict"));
        // 失败时为排查保留隔离 worktree
        assert!(dir.path().join(".harness/ade/worktrees/run-par/t1").exists());
    }

    #[tokio::test]
    async fn parallel_write_eval_failure_reverts_and_marks_failed() {
        let Some(dir) = init_git_workspace() else {
            return;
        };
        let failing = if cfg!(windows) { "exit /b 1" } else { "exit 1" };
        let corpus = crate::ade::EvalCorpus {
            version: 1,
            description: "failing corpus".into(),
            cases: vec![crate::ade::EvalCase {
                id: "fail".into(),
                title: "always fail".into(),
                description: String::new(),
                command: failing.into(),
                expect_exit_code: 0,
                timeout_secs: 10,
                enabled: true,
                category: String::new(),
                tags: vec![],
            }],
        };
        crate::ade::save_corpus(dir.path(), &corpus).unwrap();
        let (set, _) = mock_set(MockMode::WritePerTask);
        let orchestrator = AdeOrchestrator::new(dir.path(), set).with_limits(5, 1);
        let mut run = parallel_run(parallel_work_order());
        orchestrator
            .execute(&mut run, Arc::new(|_| {}))
            .await
            .unwrap();
        assert_eq!(run.status, RunStatus::Failed);
        assert!(run.work_order.tasks.iter().all(|t| t.state == TaskState::Failed));
        assert!(!dir.path().join("src/t1.rs").exists());
        assert!(!dir.path().join("src/t2.rs").exists());
        let report = run.merge_gate.as_ref().unwrap();
        assert!(!report.ok);
        assert!(report.issues.iter().any(|issue| issue.kind == "eval_failed"));
        assert!(report.eval.as_ref().is_some_and(|eval| !eval.ok));
    }

    #[tokio::test]
    async fn parallel_write_falls_back_to_sequential_without_git() {
        let dir = tempfile::tempdir().unwrap();
        let (set, calls) = mock_set(MockMode::WritePerTask);
        let orchestrator = AdeOrchestrator::new(dir.path(), set).with_limits(5, 1);
        let mut run = parallel_run(parallel_work_order());
        orchestrator
            .execute(&mut run, Arc::new(|_| {}))
            .await
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(run.work_order.tasks.iter().all(|t| t.state == TaskState::Done));
        assert!(run.merge_gate.is_none());
        assert!(dir.path().join("src/t1.rs").is_file());
        assert!(dir.path().join("src/t2.rs").is_file());
    }

    #[tokio::test]
    async fn parallel_write_same_file_disjoint_edits_auto_merge_in_orchestrator() {
        let Some(dir) = init_git_workspace() else {
            return;
        };
        let lines: Vec<String> = (1..=20).map(|n| format!("line {n:02}")).collect();
        std::fs::write(dir.path().join("shared.txt"), lines.join("\n") + "\n").unwrap();
        git_run(dir.path(), &["add", "."]);
        git_run(
            dir.path(),
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-m",
                "add shared",
            ],
        );
        let (set, _) = mock_set(MockMode::WriteSharedDisjoint);
        let orchestrator = AdeOrchestrator::new(dir.path(), set).with_limits(10, 1);
        let mut run = parallel_run(parallel_work_order());
        orchestrator
            .execute(&mut run, Arc::new(|_| {}))
            .await
            .unwrap();
        assert_eq!(run.status, RunStatus::WaitingReview);
        assert!(run.work_order.tasks.iter().all(|t| t.state == TaskState::Done));
        let merged = std::fs::read_to_string(dir.path().join("shared.txt")).unwrap();
        assert!(merged.contains("BY_T1"), "{merged}");
        assert!(merged.contains("BY_T2"), "{merged}");
        let report = run.merge_gate.as_ref().expect("merge gate");
        assert!(report.ok, "{report:?}");
        assert!(report.resolved_overlaps.contains(&"shared.txt".to_string()));
    }

    struct OrderedSet {
        runtimes: Vec<Arc<dyn ExternalAgentRuntime>>,
    }

    impl AgentRuntimeSet for OrderedSet {
        fn descriptors(&self) -> Vec<AgentRuntimeDescriptor> {
            self.runtimes.iter().map(|runtime| runtime.descriptor()).collect()
        }

        fn runtime(&self, id: &str) -> Option<Arc<dyn ExternalAgentRuntime>> {
            self.runtimes
                .iter()
                .find(|runtime| runtime.descriptor().id == id)
                .cloned()
        }
    }

    fn ordered_runtime(id: &str, mode: MockMode, calls: &Arc<AtomicUsize>) -> Arc<dyn ExternalAgentRuntime> {
        Arc::new(MockRuntime {
            id: id.into(),
            role: AgentRole::Coding,
            mode,
            calls: calls.clone(),
        })
    }

    /// 仅使用 Coding 角色的单任务工作单（快速验证接管逻辑）。
    fn single_coding_run() -> AdeRun {
        let mut order = parallel_work_order();
        order.tasks.truncate(1);
        parallel_run(order)
    }

    #[tokio::test]
    async fn failed_agent_is_taken_over_by_backup_agent() {
        let dir = tempfile::tempdir().unwrap();
        let primary_calls = Arc::new(AtomicUsize::new(0));
        let backup_calls = Arc::new(AtomicUsize::new(0));
        let set = Arc::new(OrderedSet {
            runtimes: vec![
                ordered_runtime("primary", MockMode::Fail, &primary_calls),
                ordered_runtime("backup", MockMode::WriteFile, &backup_calls),
            ],
        });
        let orchestrator = AdeOrchestrator::new(dir.path(), set)
            .with_limits(5, 1)
            .with_idle_timeout(5);
        let mut run = single_coding_run();
        orchestrator
            .execute(&mut run, Arc::new(|_| {}))
            .await
            .unwrap();
        assert_eq!(run.work_order.tasks[0].state, TaskState::Done);
        assert_eq!(run.work_order.tasks[0].assignee.as_deref(), Some("backup"));
        assert_eq!(run.work_order.tasks[0].attempts, 2);
        assert_eq!(primary_calls.load(Ordering::SeqCst), 1);
        assert_eq!(backup_calls.load(Ordering::SeqCst), 1);
        assert!(dir.path().join("src/feature.rs").is_file());
        let trace = orchestrator.store().read_trace("run-par");
        assert!(trace.iter().any(|record| record.kind == "agent_takeover"));
        // 接管提示词写入后续 Agent 的提示词快照
        let prompt = std::fs::read_to_string(
            orchestrator.store().run_dir("run-par").join("prompts/t1.md"),
        )
        .unwrap();
        assert!(prompt.contains("接管说明"));
        assert!(prompt.contains("primary"));
    }

    #[tokio::test]
    async fn stalled_agent_is_aborted_and_taken_over_by_backup_agent() {
        let dir = tempfile::tempdir().unwrap();
        let primary_calls = Arc::new(AtomicUsize::new(0));
        let backup_calls = Arc::new(AtomicUsize::new(0));
        let set = Arc::new(OrderedSet {
            runtimes: vec![
                ordered_runtime("stalled", MockMode::Hang, &primary_calls),
                ordered_runtime("backup", MockMode::WriteFile, &backup_calls),
            ],
        });
        let orchestrator = AdeOrchestrator::new(dir.path(), set)
            .with_limits(5, 1)
            .with_idle_timeout(1);
        let mut run = single_coding_run();
        orchestrator
            .execute(&mut run, Arc::new(|_| {}))
            .await
            .unwrap();
        assert_eq!(run.work_order.tasks[0].state, TaskState::Done);
        assert_eq!(run.work_order.tasks[0].assignee.as_deref(), Some("backup"));
        assert_eq!(run.work_order.tasks[0].attempts, 2);
        assert_eq!(backup_calls.load(Ordering::SeqCst), 1);
        let trace = orchestrator.store().read_trace("run-par");
        assert!(trace.iter().any(|record| record.kind == "task_stalled"));
        assert!(trace.iter().any(|record| record.kind == "agent_takeover"));
        let stalled = trace
            .iter()
            .find(|record| record.kind == "task_stalled")
            .unwrap();
        assert_eq!(stalled.detail["runtime_id"], "stalled");
        let takeover = trace
            .iter()
            .find(|record| record.kind == "agent_takeover")
            .unwrap();
        assert_eq!(takeover.detail["from"], "stalled");
        assert_eq!(takeover.detail["to"], "backup");
    }

    #[tokio::test]
    async fn all_agents_failed_or_stalled_fails_task_after_trying_all() {
        let dir = tempfile::tempdir().unwrap();
        let calls_a = Arc::new(AtomicUsize::new(0));
        let calls_b = Arc::new(AtomicUsize::new(0));
        let set = Arc::new(OrderedSet {
            runtimes: vec![
                ordered_runtime("a", MockMode::Fail, &calls_a),
                ordered_runtime("b", MockMode::Fail, &calls_b),
            ],
        });
        let orchestrator = AdeOrchestrator::new(dir.path(), set)
            .with_limits(5, 1)
            .with_idle_timeout(2);
        let mut run = single_coding_run();
        orchestrator
            .execute(&mut run, Arc::new(|_| {}))
            .await
            .unwrap();
        assert_eq!(run.work_order.tasks[0].state, TaskState::Failed);
        assert_eq!(run.work_order.tasks[0].attempts, 2);
        assert_eq!(calls_a.load(Ordering::SeqCst), 1);
        assert_eq!(calls_b.load(Ordering::SeqCst), 1);
    }

}
