//! ADE（Agentic Development Environment）领域模型。
//!
//! 人类只负责「头」与「尾」：
//! - 头：需求规划澄清、专业评审、技能绑定；
//! - 尾：总结性最小审查单元验收；
//! 中间的实施、测试、集成由外部 Agent 执行，全过程留痕可回溯。

use std::time::{SystemTime, UNIX_EPOCH};

use harness_capability::agent_runtime::{AgentPermissionPolicy, AgentRole, AgentRuntimeEvent};
use serde::{Deserialize, Serialize};

use super::isolation::MergeGateReport;

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub const ADE_DIR_REL: &str = ".harness/ade";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    /// 头部信息不足，等待用户澄清。
    NeedsClarification,
    /// 头部通过，准备/已开始执行。
    ReadyForImplementation,
    Running,
    /// 执行完成，等待人工验收最小审查单元。
    WaitingReview,
    /// 存在被驳回的审查单元，需要返工。
    ChangesRequested,
    Completed,
    Failed,
}

impl RunStatus {
    pub fn label(&self) -> &'static str {
        match self {
            Self::NeedsClarification => "待澄清",
            Self::ReadyForImplementation => "待实施",
            Self::Running => "执行中",
            Self::WaitingReview => "待验收",
            Self::ChangesRequested => "需返工",
            Self::Completed => "已完成",
            Self::Failed => "执行失败",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewVerdict {
    Pass,
    Concern,
    Block,
}

impl ReviewVerdict {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Pass => "通过",
            Self::Concern => "有风险",
            Self::Block => "阻断",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClarificationQuestion {
    pub id: String,
    pub question: String,
    pub why: String,
    pub options: Vec<String>,
    pub answer: Option<String>,
}

impl ClarificationQuestion {
    pub fn is_answered(&self) -> bool {
        self.answer
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcceptanceCriterion {
    pub id: String,
    pub text: String,
    #[serde(default)]
    pub verified: bool,
    #[serde(default)]
    pub evidence: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExpertReviewNote {
    /// 评审维度（中文展示）：需求完整性 / 验收可测性 / 风险与边界 / 技能匹配 / 执行可行性。
    pub dimension: String,
    pub verdict: ReviewVerdict,
    pub note: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillBinding {
    pub skill_id: String,
    pub name: String,
    pub source_path: String,
    pub reason: String,
    pub excerpt: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Requirement {
    pub id: String,
    pub title: String,
    pub raw: String,
    pub goals: Vec<String>,
    pub non_goals: Vec<String>,
    pub constraints: Vec<String>,
    pub acceptance: Vec<AcceptanceCriterion>,
    pub clarifications: Vec<ClarificationQuestion>,
    pub expert_reviews: Vec<ExpertReviewNote>,
    pub skills: Vec<SkillBinding>,
    pub status: RunStatus,
}

impl Requirement {
    pub fn unanswered_questions(&self) -> Vec<&ClarificationQuestion> {
        self.clarifications
            .iter()
            .filter(|q| !q.is_answered())
            .collect()
    }

    pub fn review_blocked(&self) -> bool {
        self.expert_reviews
            .iter()
            .any(|r| r.verdict == ReviewVerdict::Block)
    }

    pub fn head_ready(&self) -> bool {
        self.unanswered_questions().is_empty() && !self.review_blocked()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedFact {
    pub key: String,
    pub value: String,
    pub source_task: String,
}

/// 跨运行共享事实记录（持久化到 `.harness/ade/shared/facts.json`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedFactRecord {
    pub key: String,
    pub value: String,
    pub source_run: String,
    #[serde(default)]
    pub source_task: Option<String>,
    #[serde(default)]
    pub evidence: Vec<String>,
    pub created_ms: u64,
    pub updated_ms: u64,
}

/// MCP 资源引用：提示词只放摘录，完整内容落运行目录 `mcp-resources.json`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpResourceRef {
    pub server: String,
    pub uri: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub mime_type: String,
    pub excerpt: String,
    pub chars: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoffNote {
    pub from_task: String,
    pub summary: String,
    pub artifacts: Vec<String>,
    pub changed_files: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextBundle {
    pub run_id: String,
    pub goal: String,
    pub constraints: Vec<String>,
    pub acceptance: Vec<String>,
    pub skills: Vec<SkillBinding>,
    pub shared_facts: Vec<SharedFact>,
    pub handoff_notes: Vec<HandoffNote>,
    pub artifacts: Vec<String>,
    /// MCP 资源摘录（跨运行/外部知识共享）。
    #[serde(default)]
    pub mcp_resources: Vec<McpResourceRef>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskState {
    Pending,
    Running,
    Done,
    Failed,
    Skipped,
}

impl TaskState {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Pending => "待执行",
            Self::Running => "执行中",
            Self::Done => "已完成",
            Self::Failed => "失败",
            Self::Skipped => "已跳过",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkTask {
    pub id: String,
    pub title: String,
    pub role: AgentRole,
    #[serde(default)]
    pub depends_on: Vec<String>,
    pub instruction: String,
    pub expected_output: String,
    pub state: TaskState,
    #[serde(default)]
    pub assignee: Option<String>,
    #[serde(default)]
    pub attempts: u32,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub artifacts: Vec<String>,
    #[serde(default)]
    pub changed_files: Vec<String>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub started_ms: Option<u64>,
    #[serde(default)]
    pub finished_ms: Option<u64>,
    /// 透传给外部 Agent 的权限策略（CLI 权限开关 / ACP 权限请求裁决）。
    #[serde(default)]
    pub permission: AgentPermissionPolicy,
    /// 该任务执行产生的原生会话 ID，供返工/重试续跑。
    #[serde(default)]
    pub session_id: Option<String>,
    /// 续跑来源任务：同 Agent 且会话可用时自动传入 resume_session。
    #[serde(default)]
    pub resume_from: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkOrder {
    pub id: String,
    pub requirement_id: String,
    pub goal: String,
    pub tasks: Vec<WorkTask>,
    pub preferred_agents: Vec<String>,
}

impl WorkOrder {
    pub fn task(&self, id: &str) -> Option<&WorkTask> {
        self.tasks.iter().find(|task| task.id == id)
    }

    pub fn task_mut(&mut self, id: &str) -> Option<&mut WorkTask> {
        self.tasks.iter_mut().find(|task| task.id == id)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewUnitKind {
    FileDiff,
    AcceptanceCheck,
    Risk,
    Summary,
}

impl ReviewUnitKind {
    pub fn label(&self) -> &'static str {
        match self {
            Self::FileDiff => "文件改动",
            Self::AcceptanceCheck => "验收核对",
            Self::Risk => "风险提示",
            Self::Summary => "交付摘要",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RiskLevel {
    Low,
    Medium,
    High,
}

impl RiskLevel {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Low => "低",
            Self::Medium => "中",
            Self::High => "高",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewDecision {
    Pending,
    Approved { note: String, decided_ms: u64 },
    Rejected { reason: String, decided_ms: u64 },
}

impl ReviewDecision {
    pub fn is_pending(&self) -> bool {
        matches!(self, Self::Pending)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffLineKind {
    Context,
    Added,
    Removed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffLine {
    pub kind: DiffLineKind,
    pub text: String,
}

/// 单个 diff hunk 的结构化视图（供前端彩色渲染与精确定位）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewHunk {
    pub file: String,
    pub header: String,
    pub old_start: u32,
    pub new_start: u32,
    #[serde(default)]
    pub lines: Vec<DiffLine>,
    #[serde(default)]
    pub truncated: bool,
}

/// 最小化可视审查单元：人只看这个列表做验收。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewUnit {
    pub id: String,
    pub title: String,
    pub kind: ReviewUnitKind,
    pub summary: String,
    #[serde(default)]
    pub files: Vec<String>,
    #[serde(default)]
    pub evidence: Vec<String>,
    pub risk: RiskLevel,
    /// 产出该单元的 Agent 运行时（可回溯）。
    #[serde(default)]
    pub agent: Option<String>,
    #[serde(default)]
    pub task_id: Option<String>,
    pub decision: ReviewDecision,
    /// hunk 级审查单元的结构化 diff（文件级回退单元为空）。
    #[serde(default)]
    pub hunk: Option<ReviewHunk>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryPackage {
    pub run_id: String,
    pub summary: String,
    pub units: Vec<ReviewUnit>,
    pub acceptance: Vec<AcceptanceCriterion>,
    pub test_evidence: Vec<String>,
    pub open_questions: Vec<String>,
    pub failed_tasks: Vec<String>,
    pub generated_ms: u64,
}

impl DeliveryPackage {
    pub fn pending_units(&self) -> Vec<&ReviewUnit> {
        self.units.iter().filter(|u| u.decision.is_pending()).collect()
    }

    pub fn rejected_units(&self) -> Vec<&ReviewUnit> {
        self.units
            .iter()
            .filter(|u| matches!(u.decision, ReviewDecision::Rejected { .. }))
            .collect()
    }

    pub fn all_approved(&self) -> bool {
        !self.units.is_empty()
            && self
                .units
                .iter()
                .all(|u| matches!(u.decision, ReviewDecision::Approved { .. }))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TraceRecord {
    pub seq: u64,
    pub ts_ms: u64,
    pub run_id: String,
    #[serde(default)]
    pub task_id: Option<String>,
    #[serde(default)]
    pub runtime_id: Option<String>,
    pub kind: String,
    pub detail: serde_json::Value,
}

impl TraceRecord {
    pub fn agent_event(
        seq: u64,
        run_id: &str,
        task_id: &str,
        runtime_id: &str,
        event: &AgentRuntimeEvent,
    ) -> Self {
        Self {
            seq,
            ts_ms: now_ms(),
            run_id: run_id.to_string(),
            task_id: Some(task_id.to_string()),
            runtime_id: Some(runtime_id.to_string()),
            kind: "agent_event".into(),
            detail: serde_json::to_value(event).unwrap_or(serde_json::Value::Null),
        }
    }
}

/// 一次 ADE 运行的全部持久状态。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AdeRun {
    pub run_id: String,
    pub title: String,
    pub status: RunStatus,
    pub created_ms: u64,
    pub updated_ms: u64,
    pub requirement: Requirement,
    pub work_order: WorkOrder,
    #[serde(default)]
    pub delivery: Option<DeliveryPackage>,
    /// 最近一次并行写入合并门禁报告（未触发并行写入时为空）。
    #[serde(default)]
    pub merge_gate: Option<MergeGateReport>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AdeEvent {
    RunCreated {
        run_id: String,
        title: String,
    },
    ClarificationRequired {
        run_id: String,
        questions: usize,
    },
    HeadReady {
        run_id: String,
    },
    /// 工作单就绪（任务清单与角色），供实时监控展示待执行/进行中/完成状态。
    PlanReady {
        run_id: String,
        tasks: Vec<WorkTask>,
    },
    /// 任务从失败/卡死的 Agent 切换给另一个可用 Agent 接管。
    TaskFailover {
        run_id: String,
        task_id: String,
        from: String,
        to: String,
        reason: String,
    },
    TaskStarted {
        run_id: String,
        task_id: String,
        runtime_id: String,
        role: AgentRole,
    },
    Agent {
        run_id: String,
        task_id: String,
        event: AgentRuntimeEvent,
    },
    TaskFinished {
        run_id: String,
        task_id: String,
        ok: bool,
        summary: String,
    },
    DeliveryReady {
        run_id: String,
        units: usize,
    },
    RunFinished {
        run_id: String,
        status: RunStatus,
    },
    ReviewUpdated {
        run_id: String,
        status: RunStatus,
    },
}

pub type AdeEventSink = std::sync::Arc<dyn Fn(AdeEvent) + Send + Sync>;
