//! ADE 自我迭代 / 自我进化控制面。
//!
//! 流程固定为：`提案 → 沙箱验证 → 人工批准 → 应用（带备份）→ 可回滚`。
//! - 所有改进来自真实运行证据（失败任务、被驳回审查单元、人工反馈）；
//! - 代码/策略/配置/经验模板的修改先进入隔离沙箱，以真实验证命令判定；
//! - 沙箱通过后仍必须人工批准，永不自动改写正在运行的系统；
//! - 每次状态流转写入 `.harness/evolution/ledger.jsonl`，支持回溯与回滚。

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use harness_core::error::{Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::models::*;
use super::eval::{load_corpus, run_corpus, EvalReport, EvalRunOptions};
use crate::monitoring::event::{AgentEventEnvelope, EventKind, Severity};
use crate::monitoring::incident::{read_wal, quality_report, IncidentBook};

const EVOLUTION_DIR_REL: &str = ".harness/evolution";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvolutionStage {
    Proposed,
    SandboxVerified,
    Approved,
    Applied,
    Rejected,
    RolledBack,
}

impl EvolutionStage {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Proposed => "待验证",
            Self::SandboxVerified => "沙箱已验证·待批准",
            Self::Approved => "已批准·待应用",
            Self::Applied => "已应用",
            Self::Rejected => "已拒绝",
            Self::RolledBack => "已回滚",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvolutionTarget {
    Prompt,
    Skill,
    Config,
    Code,
}

impl EvolutionTarget {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Prompt => "提示词",
            Self::Skill => "经验技能",
            Self::Config => "配置",
            Self::Code => "代码",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvolutionRisk {
    Low,
    Medium,
    High,
}

impl EvolutionRisk {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Low => "低",
            Self::Medium => "中",
            Self::High => "高",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvolutionPatchFile {
    pub path: String,
    pub content: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifyCommandResult {
    pub command: String,
    pub cwd: String,
    pub exit_code: Option<i32>,
    pub ok: bool,
    pub output_tail: String,
    pub duration_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SandboxReport {
    pub ok: bool,
    pub sandbox_dir: String,
    pub ran_ms: u64,
    pub commands: Vec<VerifyCommandResult>,
    pub error: Option<String>,
    /// 评测语料执行报告（语料存在或门禁要求时提供）。
    #[serde(default)]
    pub eval: Option<EvalReport>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HumanApproval {
    pub approver: String,
    pub note: String,
    pub approved_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupRecord {
    pub path: String,
    pub backup_path: Option<String>,
    pub existed: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvolutionProposal {
    pub id: String,
    pub title: String,
    pub rationale: String,
    pub target: EvolutionTarget,
    pub risk: EvolutionRisk,
    #[serde(default)]
    pub evidence: Vec<String>,
    #[serde(default)]
    pub source_run_id: Option<String>,
    /// 证据来源引用（如 monitoring:incident:<id> / monitoring:metric:<session>:<kind>），用于去重与追溯。
    #[serde(default)]
    pub source_ref: Option<String>,
    pub patch_summary: String,
    #[serde(default)]
    pub patches: Vec<EvolutionPatchFile>,
    #[serde(default)]
    pub verification_plan: Vec<String>,
    /// true 表示目标是 aidops-stable 自身（递归自我改进）。
    #[serde(default)]
    pub self_target: bool,
    pub stage: EvolutionStage,
    pub created_ms: u64,
    pub updated_ms: u64,
    #[serde(default)]
    pub sandbox: Option<SandboxReport>,
    #[serde(default)]
    pub approval: Option<HumanApproval>,
    #[serde(default)]
    pub backups: Vec<BackupRecord>,
    #[serde(default)]
    pub applied_ms: Option<u64>,
    #[serde(default)]
    pub rollback_ms: Option<u64>,
    #[serde(default)]
    pub rejection_reason: Option<String>,
    /// 应用后的监控复验进度（未应用时为空）。
    #[serde(default)]
    pub followup: Option<EvolutionFollowUp>,
}

#[derive(Debug, Clone)]
pub struct EvolutionConfig {
    /// 沙箱验证命令（在隔离工作区副本中依次执行，全部成功才算通过）。
    pub verify_commands: Vec<String>,
    pub timeout_secs: u64,
    /// 是否要求评测语料非空（环境变量 `HARNESS_EVAL_GATE_REQUIRED`）。
    pub eval_required: bool,
    /// 评测语料最低通过率（环境变量 `HARNESS_EVAL_MIN_PASS_RATE`，默认 1.0）。
    pub eval_min_pass_rate: f64,
}

impl Default for EvolutionConfig {
    fn default() -> Self {
        let verify_commands = std::env::var("HARNESS_EVOLUTION_VERIFY_CMD")
            .ok()
            .map(|raw| {
                raw.split(";;")
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        let eval_options = EvalRunOptions::from_env();
        Self {
            verify_commands,
            timeout_secs: std::env::var("HARNESS_EVOLUTION_TIMEOUT_SECS")
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
                .filter(|v| *v > 0)
                .unwrap_or(600),
            eval_required: eval_options.require_cases,
            eval_min_pass_rate: eval_options.min_pass_rate,
        }
    }
}

impl EvolutionConfig {
    fn eval_options(&self) -> EvalRunOptions {
        EvalRunOptions {
            min_pass_rate: self.eval_min_pass_rate,
            require_cases: self.eval_required,
            timeout_secs: None,
        }
    }
}

/// 会话级监控指标摘要（来自 self-monitor WAL）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SessionMonitoringMetrics {
    pub session_id: String,
    pub total_events: u64,
    pub incidents: u32,
    /// S0..S3 事件分布。
    pub severity_hist: [u32; 4],
    pub max_repeat: u32,
    pub tap_dropped: u64,
    pub delivery_judged: u32,
    /// 验收标准未全部给出证据的交付判定次数。
    pub delivery_evidence_gaps: u32,
}

/// 监控接入报告：扫描范围、指标与自动生成的演进提案。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct MonitoringIngestReport {
    pub scanned_files: usize,
    pub processed_files: usize,
    pub skipped_files: Vec<String>,
    pub sessions: Vec<SessionMonitoringMetrics>,
    pub incidents: usize,
    pub created_proposals: Vec<String>,
    #[serde(default)]
    pub followup_updates: Vec<FollowUpUpdate>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FollowUpStatus {
    Pending,
    Improved,
    NotImproved,
    Inconclusive,
}

impl FollowUpStatus {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Pending => "待观察",
            Self::Improved => "已改善",
            Self::NotImproved => "未改善",
            Self::Inconclusive => "无法判定",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct MonitoringBaseline {
    pub captured_ms: u64,
    pub total_events: u64,
    pub incidents: u32,
    pub tap_dropped: u64,
    pub delivery_evidence_gaps: u32,
    pub severe_signals: u32,
    pub max_repeat: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct FollowUpObservation {
    pub evaluated_ms: u64,
    pub new_events: u64,
    pub new_incidents: u32,
    pub new_tap_dropped: u64,
    pub new_delivery_judged: u32,
    pub new_delivery_evidence_gaps: u32,
    pub new_severe_signals: u32,
    pub new_max_repeat: u32,
}

/// 提案应用后的监控复验记录：对比应用后窗口的监控指标是否改善。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvolutionFollowUp {
    pub created_ms: u64,
    #[serde(default)]
    pub target_session: Option<String>,
    /// incident / delivery_evidence_gap / tap_overflow / severe_signals / general
    pub kind: String,
    pub baseline: MonitoringBaseline,
    pub status: FollowUpStatus,
    #[serde(default)]
    pub evaluated_ms: Option<u64>,
    pub summary: String,
    #[serde(default)]
    pub observation: Option<FollowUpObservation>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FollowUpUpdate {
    pub proposal_id: String,
    pub title: String,
    pub status: FollowUpStatus,
    pub summary: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
struct WindowMetrics {
    total_events: u64,
    incidents: u32,
    tap_dropped: u64,
    delivery_judged: u32,
    delivery_evidence_gaps: u32,
    severe_signals: u32,
    max_repeat: u32,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct MonitoringIngestState {
    files: BTreeMap<String, u64>,
}

pub struct EvolutionEngine {
    workspace: PathBuf,
    config: EvolutionConfig,
}

impl EvolutionEngine {
    pub fn new(workspace: impl Into<PathBuf>) -> Self {
        Self {
            workspace: workspace.into(),
            config: EvolutionConfig::default(),
        }
    }

    pub fn with_config(mut self, config: EvolutionConfig) -> Self {
        self.config = config;
        self
    }

    pub fn workspace(&self) -> &Path {
        &self.workspace
    }

    pub fn evolution_dir(&self) -> PathBuf {
        self.workspace.join(EVOLUTION_DIR_REL)
    }

    pub fn proposals_dir(&self) -> PathBuf {
        self.evolution_dir().join("proposals")
    }

    pub fn proposal_path(&self, id: &str) -> PathBuf {
        self.proposals_dir().join(format!("{id}.json"))
    }

    pub fn list(&self) -> Vec<EvolutionProposal> {
        let Ok(entries) = fs::read_dir(self.proposals_dir()) else {
            return Vec::new();
        };
        let mut items: Vec<EvolutionProposal> = entries
            .filter_map(|e| e.ok())
            .filter_map(|e| fs::read(e.path()).ok())
            .filter_map(|bytes| serde_json::from_slice::<EvolutionProposal>(&bytes).ok())
            .collect();
        items.sort_by(|a, b| b.updated_ms.cmp(&a.updated_ms));
        items
    }

    pub fn load(&self, id: &str) -> Result<EvolutionProposal> {
        let path = self.proposal_path(id);
        let bytes = fs::read(&path)
            .map_err(|e| Error::Runtime(format!("读取演进提案 `{id}` 失败: {e}")))?;
        serde_json::from_slice(&bytes).map_err(Error::Serde)
    }

    fn save(&self, proposal: &EvolutionProposal) -> Result<()> {
        fs::create_dir_all(self.proposals_dir())?;
        write_atomic(
            &self.proposal_path(&proposal.id),
            &serde_json::to_vec_pretty(proposal).map_err(Error::Serde)?,
        )
    }

    fn ledger(&self, proposal: &EvolutionProposal, event: &str) -> Result<()> {
        fs::create_dir_all(self.evolution_dir())?;
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.evolution_dir().join("ledger.jsonl"))?;
        use std::io::Write;
        let entry = json!({
            "ts_ms": now_ms(),
            "proposal_id": proposal.id,
            "event": event,
            "stage": proposal.stage,
            "target": proposal.target,
            "risk": proposal.risk,
            "self_target": proposal.self_target,
            "source_run_id": proposal.source_run_id,
        });
        writeln!(file, "{entry}")?;
        Ok(())
    }

    /// 手工发起一个演进提案（含可选补丁）。
    pub fn propose(
        &self,
        title: &str,
        rationale: &str,
        target: EvolutionTarget,
        risk: EvolutionRisk,
        evidence: Vec<String>,
        patches: Vec<EvolutionPatchFile>,
        self_target: bool,
    ) -> Result<EvolutionProposal> {
        let id = format!(
            "evo-{}-{}",
            now_ms(),
            uuid::Uuid::new_v4().simple().to_string()[..6].to_string()
        );
        let patch_summary = if patches.is_empty() {
            "仅提案，无补丁".into()
        } else {
            format!(
                "修改 {} 个文件：{}",
                patches.len(),
                patches
                    .iter()
                    .map(|p| p.path.as_str())
                    .collect::<Vec<_>>()
                    .join("、")
            )
        };
        let proposal = EvolutionProposal {
            id,
            title: title.trim().to_string(),
            rationale: rationale.trim().to_string(),
            target,
            risk,
            evidence,
            source_run_id: None,
            source_ref: None,
            patch_summary,
            patches,
            verification_plan: vec![
                "在隔离沙箱中应用补丁并执行验证命令".into(),
                "人工核对证据与风险后批准".into(),
            ],
            self_target,
            stage: EvolutionStage::Proposed,
            created_ms: now_ms(),
            updated_ms: now_ms(),
            sandbox: None,
            approval: None,
            backups: vec![],
            applied_ms: None,
            rollback_ms: None,
            rejection_reason: None,
            followup: None,
        };
        self.save(&proposal)?;
        self.ledger(&proposal, "proposed")?;
        Ok(proposal)
    }

    /// 递归自我改进提案：目标是 aidops-stable 自身（代码/配置/技能）。
    pub fn propose_self_iteration(
        &self,
        goal: &str,
        rationale: &str,
        target: EvolutionTarget,
        evidence: Vec<String>,
        patches: Vec<EvolutionPatchFile>,
    ) -> Result<EvolutionProposal> {
        self.propose(
            goal,
            rationale,
            target,
            EvolutionRisk::Medium,
            evidence,
            patches,
            true,
        )
    }

    /// 从一次 ADE 运行的真实结果中自动提炼改进提案（失败配置 / 驳回经验固化）。
    pub fn propose_from_run(&self, run: &AdeRun) -> Result<Vec<EvolutionProposal>> {
        let mut created = Vec::new();
        let existing: Vec<EvolutionProposal> = self.list();

        let failed: Vec<&WorkTask> = run
            .work_order
            .tasks
            .iter()
            .filter(|t| t.state == TaskState::Failed)
            .collect();
        if !failed.is_empty() {
            let title = "修复外部 Agent 执行失败与可用性".to_string();
            let duplicate = existing.iter().any(|p| {
                p.source_run_id.as_deref() == Some(run.run_id.as_str()) && p.title == title
            });
            if !duplicate {
                let mut evidence: Vec<String> = failed
                    .iter()
                    .map(|t| {
                        format!(
                            "任务 {} 失败（{} 次尝试）：{}",
                            t.id,
                            t.attempts,
                            t.error.clone().unwrap_or_default()
                        )
                    })
                    .collect();
                evidence.push("建议：检查 .harness/agents.json 与外部 Agent 登录态/权限，必要时调整任务超时或角色匹配".into());
                let mut proposal = self.propose(
                    &title,
                    "ADE 执行出现失败任务，说明外部 Agent 接入或任务配置存在缺口。",
                    EvolutionTarget::Config,
                    EvolutionRisk::Medium,
                    evidence,
                    vec![],
                    false,
                )?;
                proposal.source_run_id = Some(run.run_id.clone());
                self.save(&proposal)?;
                self.ledger(&proposal, "proposed_from_run")?;
                created.push(proposal);
            }
        }

        let rejected: Vec<ReviewUnit> = run
            .delivery
            .as_ref()
            .map(|pkg| pkg.rejected_units().into_iter().cloned().collect())
            .unwrap_or_default();
        if !rejected.is_empty() {
            let title = format!("固化审查驳回经验：{}", run.title);
            let duplicate = existing.iter().any(|p| {
                p.source_run_id.as_deref() == Some(run.run_id.as_str()) && p.title == title
            });
            if !duplicate && run.run_id.chars().all(|c| c != '/' && c != '\\') {
                let mut lines = String::new();
                lines.push_str(&format!(
                    "---\nname: experience-{}\ndescription: 来自 ADE 运行 {} 的人工审查驳回经验，后续同类需求自动注入\n---\n\n",
                    run.run_id, run.run_id
                ));
                lines.push_str(&format!("# 审查驳回经验：{}\n\n", run.title));
                lines.push_str("## 触发场景\n\n");
                lines.push_str(&format!("{}- {}\n\n", "", run.title));
                lines.push_str("## 必须遵守\n\n");
                for unit in &rejected {
                    let reason = match &unit.decision {
                        ReviewDecision::Rejected { reason, .. } => reason.as_str(),
                        _ => "",
                    };
                    lines.push_str(&format!(
                        "- 【{}】{}：{}（驳回原因：{}）\n",
                        unit.kind.label(),
                        unit.title,
                        truncate(unit.summary.trim(), 200),
                        reason
                    ));
                }
                let patch_path = format!(".harness/experience-templates/{}.md", run.run_id);
                let patch = EvolutionPatchFile {
                    path: patch_path.clone(),
                    content: lines,
                };
                let evidence = rejected
                    .iter()
                    .map(|u| format!("被驳回单元 {}：{}", u.id, u.title))
                    .collect();
                let mut proposal = self.propose(
                    &title,
                    "把人工审查驳回原因沉淀为可复用的经验技能，避免后续同类需求重复踩坑。",
                    EvolutionTarget::Skill,
                    EvolutionRisk::Low,
                    evidence,
                    vec![patch],
                    false,
                )?;
                proposal.source_run_id = Some(run.run_id.clone());
                self.save(&proposal)?;
                self.ledger(&proposal, "proposed_from_run")?;
                created.push(proposal);
            }
        }
        Ok(created)
    }

    pub fn monitoring_state_path(&self) -> PathBuf {
        self.evolution_dir().join("monitoring-ingest.json")
    }

    fn load_monitoring_state(&self) -> MonitoringIngestState {
        fs::read(self.monitoring_state_path())
            .ok()
            .and_then(|bytes| serde_json::from_slice::<MonitoringIngestState>(&bytes).ok())
            .unwrap_or_default()
    }

    fn save_monitoring_state(&self, state: &MonitoringIngestState) -> Result<()> {
        fs::create_dir_all(self.evolution_dir())?;
        write_atomic(
            &self.monitoring_state_path(),
            &serde_json::to_vec_pretty(state).map_err(Error::Serde)?,
        )
    }

    fn propose_from_monitoring(
        &self,
        source_ref: &str,
        title: &str,
        rationale: &str,
        target: EvolutionTarget,
        risk: EvolutionRisk,
        evidence: Vec<String>,
        patches: Vec<EvolutionPatchFile>,
    ) -> Result<Option<EvolutionProposal>> {
        if self
            .list()
            .iter()
            .any(|proposal| proposal.source_ref.as_deref() == Some(source_ref))
        {
            return Ok(None);
        }
        let mut proposal = self.propose(title, rationale, target, risk, evidence, patches, false)?;
        proposal.source_ref = Some(source_ref.to_string());
        self.save(&proposal)?;
        self.ledger(&proposal, "proposed_from_monitoring")?;
        Ok(Some(proposal))
    }

    /// 扫描 `<workspace>/.harness/self-monitor/spool/**/events-*.jsonl` 的监控事故与质量指标，
    /// 自动生成去重的演进提案（仅提案，仍需沙箱验证与人工批准）。
    ///
    /// 增量策略：未变化的 WAL 文件按大小跳过；即使重扫，也以 `source_ref` 去重保证不重复提案。
    pub fn ingest_monitoring(&self) -> Result<MonitoringIngestReport> {
        let spool_root = self.workspace.join(".harness/self-monitor/spool");
        let mut report = MonitoringIngestReport::default();
        let mut state = self.load_monitoring_state();
        let mut event_files = Vec::new();
        collect_monitoring_files(&spool_root, &mut event_files);
        event_files.sort();

        let mut events_by_session: BTreeMap<String, Vec<AgentEventEnvelope>> = BTreeMap::new();
        let mut seen_event_ids: HashSet<String> = HashSet::new();
        for path in event_files {
            report.scanned_files += 1;
            let key = path.to_string_lossy().to_string();
            let len = fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
            if state.files.get(&key) == Some(&len) {
                continue;
            }
            match read_wal(&path) {
                Ok((events, partial)) => {
                    if partial > 0 {
                        report
                            .skipped_files
                            .push(format!("{key}（末尾截断行已忽略）"));
                    }
                    report.processed_files += 1;
                    for event in events {
                        if !event.event_id.is_empty() && !seen_event_ids.insert(event.event_id.clone()) {
                            continue;
                        }
                        events_by_session
                            .entry(event.session_id.clone())
                            .or_default()
                            .push(event);
                    }
                    state.files.insert(key, len);
                }
                Err(error) => {
                    report.skipped_files.push(format!("{key}: {error}"));
                }
            }
        }
        if report.processed_files == 0 {
            return Ok(report);
        }

        let mut created: Vec<String> = Vec::new();
        for (session_id, events) in events_by_session {
            let quality = quality_report(&events);
            let book = IncidentBook::fold(&events);
            let mut delivery_judged = 0u32;
            let mut delivery_evidence_gaps = 0u32;
            for event in &events {
                if let EventKind::DeliveryJudged {
                    criteria, evidenced, ..
                } = &event.kind
                {
                    delivery_judged += 1;
                    if *criteria > 0 && evidenced < criteria {
                        delivery_evidence_gaps += 1;
                    }
                }
            }
            let metrics = SessionMonitoringMetrics {
                session_id: session_id.clone(),
                total_events: quality.total_events,
                incidents: quality.incidents,
                severity_hist: quality.severity_hist,
                max_repeat: quality.max_repeat,
                tap_dropped: quality.tap_dropped,
                delivery_judged,
                delivery_evidence_gaps,
            };
            report.incidents += book.incidents.len();
            report.sessions.push(metrics.clone());

            // 1) 事故 → 经验模板补丁（低风险，可沙箱验证后经人工批准生效）。
            for incident in book.incidents.iter().take(8) {
                let source_ref = format!("monitoring:incident:{}", incident.incident_id);
                let hash = short_hash(&incident.incident_id);
                let patch_path = format!(".harness/experience-templates/monitoring-incident-{hash}.md");
                let content = format!(
                    "---\nname: experience-monitoring-incident-{hash}\ndescription: 监控事故复盘经验：{}；出现重复结论、空转或停滞时按此清单收敛\n---\n\n\
                     # 监控事故复盘经验\n\n\
                     ## 事故证据\n\n\
                     - 事故 ID：{}\n\
                     - 会话：{}\n\
                     - 触发止血序号：{}\n\
                     - 原因：{}\n\
                     - 最大重复结论次数：{}\n\
                     - 事故窗口异常事件数：{}\n\
                     - 时间戳(ms)：{}\n\n\
                     ## 预防要求\n\n\
                     - 同一结论重复且没有新证据时立即停止复述，改为提出可验证的新动作或明确阻塞；\n\
                     - 每个进展必须伴随工具结果、文件改动或验证输出等新证据；\n\
                     - 进入停滞窗口时先切换到新假设或请求澄清，不要无限重试同一动作。\n",
                    truncate(&incident.reason, 60),
                    incident.incident_id,
                    incident.session_id,
                    incident.terminated_seq,
                    incident.reason,
                    incident.max_repeat,
                    incident.anomaly_count,
                    incident.ts_ms,
                );
                let evidence = vec![
                    format!(
                        "事故 {}：{}（会话 {}，重复{}次，异常事件{}条）",
                        incident.incident_id,
                        incident.reason,
                        incident.session_id,
                        incident.max_repeat,
                        incident.anomaly_count
                    ),
                    format!("会话 {} 共 {} 条监控事件", metrics.session_id, metrics.total_events),
                ];
                if let Some(proposal) = self.propose_from_monitoring(
                    &source_ref,
                    &format!("固化监控事故经验：{}", truncate(&incident.reason, 40)),
                    "监控事故反映重复空转/停滞行为，把复盘结论固化为经验模板以减少再次发生。",
                    EvolutionTarget::Skill,
                    EvolutionRisk::Low,
                    evidence,
                    vec![EvolutionPatchFile {
                        path: patch_path,
                        content,
                    }],
                )? {
                    created.push(proposal.id);
                }
            }

            // 2) 交付证据缺口 → 经验模板补丁。
            if metrics.delivery_evidence_gaps > 0 {
                let source_ref = format!(
                    "monitoring:metric:{}:delivery_evidence_gap",
                    metrics.session_id
                );
                let hash = short_hash(&metrics.session_id);
                let patch_path =
                    format!(".harness/experience-templates/monitoring-delivery-evidence-{hash}.md");
                let content = format!(
                    "---\nname: experience-monitoring-delivery-evidence-{hash}\ndescription: 交付证据补全经验：验收标准必须逐条附带可复核证据，避免无证据虚报完成\n---\n\n\
                     # 交付证据补全经验\n\n\
                     ## 监控观测\n\n\
                     - 会话：{}\n\
                     - 交付判定 {} 次，其中 {} 次存在验收项证据缺口\n\
                     - 最大重复结论次数：{}\n\n\
                     ## 要求\n\n\
                     - 每条验收标准都必须给出可复核证据（命令输出、测试结果、文件差异或读回值）；\n\
                     - 无证据的验收项必须标注未验证，不得声称完成；\n\
                     - 交付前逐条核对验收标准与证据对应关系。\n",
                    metrics.session_id,
                    metrics.delivery_judged,
                    metrics.delivery_evidence_gaps,
                    metrics.max_repeat,
                );
                let evidence = vec![
                    format!(
                        "会话 {} 交付判定 {} 次，其中 {} 次验收项缺少证据",
                        metrics.session_id, metrics.delivery_judged, metrics.delivery_evidence_gaps
                    ),
                    format!("严重度分布 S0/S1/S2/S3 = {:?}", metrics.severity_hist),
                ];
                if let Some(proposal) = self.propose_from_monitoring(
                    &source_ref,
                    &format!("补全交付证据：会话 {}", truncate(&metrics.session_id, 24)),
                    "监控指标显示存在验收项证据缺口，需要把证据纪律固化为经验模板。",
                    EvolutionTarget::Skill,
                    EvolutionRisk::Low,
                    evidence,
                    vec![EvolutionPatchFile {
                        path: patch_path,
                        content,
                    }],
                )? {
                    created.push(proposal.id);
                }
            }

            // 3) 采集溢出 → 配置类提案（需人工补充补丁）。
            if metrics.tap_dropped > 0 {
                let source_ref = format!("monitoring:metric:{}:tap_overflow", metrics.session_id);
                let evidence = vec![
                    format!(
                        "会话 {} 事件采集溢出丢弃累计 {} 条（事件总数 {}）",
                        metrics.session_id, metrics.tap_dropped, metrics.total_events
                    ),
                    "建议：排查高频事件来源或提高采集容量，避免监控盲区".into(),
                ];
                if let Some(proposal) = self.propose_from_monitoring(
                    &source_ref,
                    &format!("监控采集溢出：会话 {}", truncate(&metrics.session_id, 24)),
                    "采集队列溢出会导致监控盲区，需要调整采集配置或降低事件噪声。",
                    EvolutionTarget::Config,
                    EvolutionRisk::Medium,
                    evidence,
                    Vec::new(),
                )? {
                    created.push(proposal.id);
                }
            }

            // 4) 高危信号（S0/S1）→ 提示词/策略复盘提案。
            let severe = metrics.severity_hist[0] + metrics.severity_hist[1];
            if severe > 0 {
                let source_ref = format!("monitoring:metric:{}:severe_signals", metrics.session_id);
                let evidence = vec![
                    format!(
                        "会话 {} 出现 S0={} 条、S1={} 条高危监控信号",
                        metrics.session_id, metrics.severity_hist[0], metrics.severity_hist[1]
                    ),
                    format!(
                        "事故 {} 起，最大重复结论 {} 次，交付证据缺口 {} 次",
                        metrics.incidents, metrics.max_repeat, metrics.delivery_evidence_gaps
                    ),
                ];
                if let Some(proposal) = self.propose_from_monitoring(
                    &source_ref,
                    &format!("高危监控信号复盘：会话 {}", truncate(&metrics.session_id, 24)),
                    "出现高危监控信号，需要人工复核根因并决定提示词或策略调整。",
                    EvolutionTarget::Prompt,
                    EvolutionRisk::High,
                    evidence,
                    Vec::new(),
                )? {
                    created.push(proposal.id);
                }
            }
        }

        self.save_monitoring_state(&state)?;
        report.created_proposals = created;
        if let Ok(updates) = self.evaluate_followups() {
            report.followup_updates = updates;
        }
        Ok(report)
    }

    fn scan_monitoring_events(&self) -> Vec<AgentEventEnvelope> {
        let mut dirs = Vec::new();
        collect_monitoring_files(
            &self.workspace.join(".harness/self-monitor/spool"),
            &mut dirs,
        );
        dirs.sort();
        let mut seen = HashSet::new();
        let mut events = Vec::new();
        for path in dirs {
            if let Ok((batch, _)) = read_wal(&path) {
                for event in batch {
                    if !event.event_id.is_empty() && !seen.insert(event.event_id.clone()) {
                        continue;
                    }
                    events.push(event);
                }
            }
        }
        events
    }

    fn monitoring_window(
        events: &[AgentEventEnvelope],
        since_ms: Option<u64>,
        session: Option<&str>,
    ) -> WindowMetrics {
        let filtered: Vec<AgentEventEnvelope> = events
            .iter()
            .filter(|event| {
                since_ms.map(|since| event.ts_ms > since).unwrap_or(true)
                    && session.map(|id| event.session_id == id).unwrap_or(true)
            })
            .cloned()
            .collect();
        let book = IncidentBook::fold(&filtered);
        let mut metrics = WindowMetrics {
            total_events: filtered.len() as u64,
            incidents: book.incidents.len() as u32,
            ..WindowMetrics::default()
        };
        for event in &filtered {
            if matches!(event.severity, Some(Severity::S0) | Some(Severity::S1)) {
                metrics.severe_signals += 1;
            }
            match &event.kind {
                EventKind::RepeatedConclusion { repeat_count, .. } => {
                    metrics.max_repeat = metrics.max_repeat.max(*repeat_count);
                }
                EventKind::TapOverflow { dropped_total } => {
                    metrics.tap_dropped = metrics.tap_dropped.saturating_add(*dropped_total);
                }
                EventKind::DeliveryJudged {
                    criteria, evidenced, ..
                } => {
                    metrics.delivery_judged += 1;
                    if *criteria > 0 && evidenced < criteria {
                        metrics.delivery_evidence_gaps += 1;
                    }
                }
                _ => {}
            }
        }
        metrics
    }

    fn monitoring_baseline(&self) -> MonitoringBaseline {
        let events = self.scan_monitoring_events();
        let all = Self::monitoring_window(&events, None, None);
        MonitoringBaseline {
            captured_ms: now_ms(),
            total_events: all.total_events,
            incidents: all.incidents,
            tap_dropped: all.tap_dropped,
            delivery_evidence_gaps: all.delivery_evidence_gaps,
            severe_signals: all.severe_signals,
            max_repeat: all.max_repeat,
        }
    }

    /// 按应用后的新监控事件复验已应用提案：改善/未改善/仍待观察。
    pub fn evaluate_followups(&self) -> Result<Vec<FollowUpUpdate>> {
        let events = self.scan_monitoring_events();
        let mut updates = Vec::new();
        for mut proposal in self.list() {
            if proposal.stage != EvolutionStage::Applied {
                continue;
            }
            let Some(mut followup) = proposal.followup.clone() else {
                continue;
            };
            if followup.status != FollowUpStatus::Pending {
                continue;
            }
            let post = Self::monitoring_window(
                &events,
                Some(followup.created_ms),
                followup.target_session.as_deref(),
            );
            if post.total_events == 0 {
                continue;
            }
            let (status, summary) = match followup.kind.as_str() {
                "incident" => {
                    if post.incidents == 0 {
                        (
                            FollowUpStatus::Improved,
                            format!(
                                "应用后窗口 {} 条新事件未再发生事故",
                                post.total_events
                            ),
                        )
                    } else {
                        (
                            FollowUpStatus::NotImproved,
                            format!(
                                "应用后窗口 {} 条新事件仍发生 {} 起事故",
                                post.total_events, post.incidents
                            ),
                        )
                    }
                }
                "tap_overflow" => {
                    if post.tap_dropped == 0 {
                        (
                            FollowUpStatus::Improved,
                            format!(
                                "应用后窗口 {} 条新事件未再出现采集溢出",
                                post.total_events
                            ),
                        )
                    } else {
                        (
                            FollowUpStatus::NotImproved,
                            format!(
                                "应用后窗口仍采集溢出 {} 条",
                                post.tap_dropped
                            ),
                        )
                    }
                }
                "delivery_evidence_gap" => {
                    if post.delivery_judged == 0 {
                        continue;
                    }
                    if post.delivery_evidence_gaps == 0 {
                        (
                            FollowUpStatus::Improved,
                            format!(
                                "应用后窗口 {} 次交付判定均无证据缺口",
                                post.delivery_judged
                            ),
                        )
                    } else {
                        (
                            FollowUpStatus::NotImproved,
                            format!(
                                "应用后窗口 {} 次交付判定中仍有 {} 次证据缺口",
                                post.delivery_judged, post.delivery_evidence_gaps
                            ),
                        )
                    }
                }
                "severe_signals" => {
                    if post.severe_signals == 0 {
                        (
                            FollowUpStatus::Improved,
                            format!(
                                "应用后窗口 {} 条新事件未再出现 S0/S1 高危信号",
                                post.total_events
                            ),
                        )
                    } else {
                        (
                            FollowUpStatus::NotImproved,
                            format!(
                                "应用后窗口仍出现 {} 条 S0/S1 高危信号",
                                post.severe_signals
                            ),
                        )
                    }
                }
                _ => {
                    if post.incidents == 0 && post.severe_signals == 0 {
                        (
                            FollowUpStatus::Improved,
                            format!(
                                "应用后窗口 {} 条新事件无新增事故与高危信号",
                                post.total_events
                            ),
                        )
                    } else {
                        (
                            FollowUpStatus::NotImproved,
                            format!(
                                "应用后窗口出现 {} 起事故、{} 条高危信号",
                                post.incidents, post.severe_signals
                            ),
                        )
                    }
                }
            };
            let evaluated_ms = now_ms();
            followup.evaluated_ms = Some(evaluated_ms);
            followup.status = status;
            followup.summary = summary.clone();
            followup.observation = Some(FollowUpObservation {
                evaluated_ms,
                new_events: post.total_events,
                new_incidents: post.incidents,
                new_tap_dropped: post.tap_dropped,
                new_delivery_judged: post.delivery_judged,
                new_delivery_evidence_gaps: post.delivery_evidence_gaps,
                new_severe_signals: post.severe_signals,
                new_max_repeat: post.max_repeat,
            });
            proposal.followup = Some(followup.clone());
            proposal.updated_ms = evaluated_ms;
            self.save(&proposal)?;
            self.ledger(
                &proposal,
                match status {
                    FollowUpStatus::Improved => "followup_improved",
                    FollowUpStatus::NotImproved => "followup_not_improved",
                    _ => "followup_inconclusive",
                },
            )?;
            updates.push(FollowUpUpdate {
                proposal_id: proposal.id.clone(),
                title: proposal.title.clone(),
                status,
                summary,
            });
        }
        Ok(updates)
    }

    /// 在隔离沙箱副本中应用补丁并运行验证命令。
    pub async fn validate(
        &self,
        proposal_id: &str,
        commands: Option<&[String]>,
    ) -> Result<EvolutionProposal> {
        let mut proposal = self.load(proposal_id)?;
        if !matches!(proposal.stage, EvolutionStage::Proposed) {
            return Err(Error::Runtime(format!(
                "提案 `{proposal_id}` 当前状态为 {}，只有待验证提案可执行沙箱验证",
                proposal.stage.label()
            )));
        }
        let commands: Vec<String> = commands
            .map(|list| list.to_vec())
            .filter(|list| !list.is_empty())
            .unwrap_or_else(|| self.config.verify_commands.clone());
        let corpus = load_corpus(&self.workspace)?;
        let has_cases = corpus
            .as_ref()
            .map(|c| !c.enabled_cases().is_empty())
            .unwrap_or(false);
        if self.config.eval_required && !has_cases {
            return Err(Error::Runtime(
                "评测语料门禁要求至少一条启用的语料：请在 .harness/eval/corpus.json 配置用例".into(),
            ));
        }
        if commands.is_empty() && !has_cases && !self.config.eval_required {
            return Err(Error::Runtime(
                "未配置沙箱验证命令或评测语料：请设置 HARNESS_EVOLUTION_VERIFY_CMD 或提供 .harness/eval/corpus.json".into(),
            ));
        }
        let started = Instant::now();
        let sandbox_dir = self
            .evolution_dir()
            .join("sandbox")
            .join(&proposal.id);
        let report = match self.prepare_sandbox(&proposal, &sandbox_dir, &commands).await {
            Ok(commands_result) => {
                let commands_ok = commands_result.iter().all(|c| c.ok);
                let eval_report = if commands_ok && corpus.is_some() {
                    Some(
                        run_corpus(
                            corpus.as_ref(),
                            &sandbox_dir,
                            &self.config.eval_options(),
                        )
                        .await,
                    )
                } else if commands_ok && self.config.eval_required {
                    Some(
                        run_corpus(None, &sandbox_dir, &self.config.eval_options()).await,
                    )
                } else {
                    None
                };
                let eval_ok = eval_report
                    .as_ref()
                    .map(|report| report.ok)
                    .unwrap_or(true);
                SandboxReport {
                    ok: commands_ok && eval_ok,
                    sandbox_dir: sandbox_dir.to_string_lossy().to_string(),
                    ran_ms: started.elapsed().as_millis() as u64,
                    commands: commands_result,
                    error: None,
                    eval: eval_report,
                }
            }
            Err(error) => SandboxReport {
                ok: false,
                sandbox_dir: sandbox_dir.to_string_lossy().to_string(),
                ran_ms: started.elapsed().as_millis() as u64,
                commands: Vec::new(),
                error: Some(error.to_string()),
                eval: None,
            },
        };
        let ok = report.ok;
        proposal.sandbox = Some(report);
        proposal.stage = if ok {
            EvolutionStage::SandboxVerified
        } else {
            EvolutionStage::Proposed
        };
        proposal.updated_ms = now_ms();
        self.save(&proposal)?;
        self.ledger(&proposal, if ok { "sandbox_verified" } else { "sandbox_failed" })?;
        Ok(proposal)
    }

    async fn prepare_sandbox(
        &self,
        proposal: &EvolutionProposal,
        sandbox_dir: &Path,
        commands: &[String],
    ) -> Result<Vec<VerifyCommandResult>> {
        if sandbox_dir.exists() {
            fs::remove_dir_all(sandbox_dir)?;
        }
        copy_workspace_filtered(&self.workspace, sandbox_dir)?;
        for patch in &proposal.patches {
            let target = safe_join(sandbox_dir, &patch.path)?;
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(&target, patch.content.as_bytes())?;
        }
        let mut results = Vec::new();
        for command in commands {
            let result = run_shell_command(command, sandbox_dir, self.config.timeout_secs).await;
            let ok = result.ok;
            results.push(result);
            if !ok {
                break;
            }
        }
        Ok(results)
    }

    /// 人工批准：仅沙箱验证通过的提案可被批准。
    pub fn approve(&self, proposal_id: &str, approver: &str, note: &str) -> Result<EvolutionProposal> {
        let mut proposal = self.load(proposal_id)?;
        if proposal.stage != EvolutionStage::SandboxVerified {
            return Err(Error::Runtime(format!(
                "提案 `{proposal_id}` 尚未通过沙箱验证（当前：{}），不能批准",
                proposal.stage.label()
            )));
        }
        proposal.approval = Some(HumanApproval {
            approver: if approver.trim().is_empty() {
                "human".into()
            } else {
                approver.trim().to_string()
            },
            note: note.trim().to_string(),
            approved_ms: now_ms(),
        });
        proposal.stage = EvolutionStage::Approved;
        proposal.updated_ms = now_ms();
        self.save(&proposal)?;
        self.ledger(&proposal, "approved")?;
        Ok(proposal)
    }

    pub fn reject(&self, proposal_id: &str, reason: &str) -> Result<EvolutionProposal> {
        let mut proposal = self.load(proposal_id)?;
        if matches!(proposal.stage, EvolutionStage::Applied | EvolutionStage::RolledBack) {
            return Err(Error::Runtime("已应用/已回滚的提案不能再拒绝".into()));
        }
        proposal.rejection_reason = Some(reason.trim().to_string());
        proposal.stage = EvolutionStage::Rejected;
        proposal.updated_ms = now_ms();
        self.save(&proposal)?;
        self.ledger(&proposal, "rejected")?;
        Ok(proposal)
    }

    /// 应用已获人工批准的提案：先备份原文件再原子写入。
    pub fn apply(&self, proposal_id: &str) -> Result<EvolutionProposal> {
        let mut proposal = self.load(proposal_id)?;
        if proposal.stage != EvolutionStage::Approved || proposal.approval.is_none() {
            return Err(Error::Runtime(format!(
                "提案 `{proposal_id}` 未获得人工批准（当前：{}），禁止应用",
                proposal.stage.label()
            )));
        }
        let backup_root = self.evolution_dir().join("backups").join(&proposal.id);
        let mut backups = Vec::new();
        for patch in &proposal.patches {
            let target = safe_join(&self.workspace, &patch.path)?;
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            let existed = target.is_file();
            let backup_path = if existed {
                let backup = safe_join(&backup_root, &patch.path)?;
                if let Some(parent) = backup.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::copy(&target, &backup)?;
                Some(backup.to_string_lossy().to_string())
            } else {
                None
            };
            write_atomic(&target, patch.content.as_bytes())?;
            backups.push(BackupRecord {
                path: patch.path.clone(),
                backup_path,
                existed,
            });
        }
        proposal.backups = backups;
        proposal.stage = EvolutionStage::Applied;
        let applied_ms = now_ms();
        proposal.applied_ms = Some(applied_ms);
        proposal.updated_ms = applied_ms;
        // 应用即登记监控复验：记录当前监控基线，等待后续新事件评估是否改善。
        let (target_session, kind) = followup_target(&proposal);
        let baseline = self.monitoring_baseline();
        proposal.followup = Some(EvolutionFollowUp {
            created_ms: baseline.captured_ms,
            target_session,
            kind,
            baseline,
            status: FollowUpStatus::Pending,
            evaluated_ms: None,
            summary: "已应用，等待应用后的监控事件复验".into(),
            observation: None,
        });
        self.save(&proposal)?;
        self.ledger(&proposal, "applied")?;
        self.ledger(&proposal, "followup_pending")?;
        Ok(proposal)
    }

    /// 回滚已应用提案：恢复备份或删除新建文件。
    pub fn rollback(&self, proposal_id: &str) -> Result<EvolutionProposal> {
        let mut proposal = self.load(proposal_id)?;
        if proposal.stage != EvolutionStage::Applied {
            return Err(Error::Runtime(format!(
                "只有已应用提案可回滚（当前：{}）",
                proposal.stage.label()
            )));
        }
        for backup in proposal.backups.iter().rev() {
            let target = safe_join(&self.workspace, &backup.path)?;
            if backup.existed {
                if let Some(path) = &backup.backup_path {
                    fs::copy(path, &target)?;
                }
            } else if target.exists() {
                let _ = fs::remove_file(&target);
            }
        }
        proposal.stage = EvolutionStage::RolledBack;
        proposal.rollback_ms = Some(now_ms());
        proposal.updated_ms = now_ms();
        if let Some(followup) = proposal.followup.as_mut() {
            if followup.status == FollowUpStatus::Pending {
                followup.status = FollowUpStatus::Inconclusive;
                followup.summary = "提案已回滚，停止复验".into();
            }
        }
        self.save(&proposal)?;
        self.ledger(&proposal, "rolled_back")?;
        Ok(proposal)
    }
}

fn followup_target(proposal: &EvolutionProposal) -> (Option<String>, String) {
    match proposal.source_ref.as_deref() {
        Some(reference) if reference.starts_with("monitoring:incident:") => {
            let rest = &reference["monitoring:incident:".len()..];
            let session = rest
                .rsplit_once('#')
                .map(|(session, _)| session)
                .unwrap_or(rest);
            (Some(session.to_string()), "incident".into())
        }
        Some(reference) if reference.starts_with("monitoring:metric:") => {
            let rest = &reference["monitoring:metric:".len()..];
            match rest.rsplit_once(':') {
                Some((session, kind)) => (Some(session.to_string()), kind.to_string()),
                None => (None, "general".into()),
            }
        }
        _ => (None, "general".into()),
    }
}

fn collect_monitoring_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_monitoring_files(&path, out);
        } else if path.is_file() {
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
            if name.starts_with("events-") && name.ends_with(".jsonl") {
                out.push(path);
            }
        }
    }
}

fn short_hash(text: &str) -> String {
    blake3::hash(text.as_bytes()).to_hex().to_string()[..8].to_string()
}

fn safe_join(root: &Path, relative: &str) -> Result<PathBuf> {
    let rel = Path::new(relative);
    if rel.is_absolute()
        || rel
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(Error::Runtime(format!("拒绝越界路径: {relative}")));
    }
    Ok(root.join(rel))
}

fn copy_workspace_filtered(src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir_all(dst)?;
    let skip_dirs = [
        "target",
        "node_modules",
        ".git",
        "dist",
        ".harness",
        ".harness-memory",
        "ab-runs",
    ];
    copy_dir_recursive(src, dst, &skip_dirs, 0)?;
    Ok(())
}

fn copy_dir_recursive(src: &Path, dst: &Path, skip_dirs: &[&str], depth: usize) -> Result<()> {
    if depth > 24 {
        return Ok(());
    }
    for entry in fs::read_dir(src)?.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if path.is_dir() {
            if skip_dirs.iter().any(|skip| name == *skip) {
                continue;
            }
            let target = dst.join(&name);
            fs::create_dir_all(&target)?;
            copy_dir_recursive(&path, &target, skip_dirs, depth + 1)?;
        } else if path.is_file() {
            // 跳过超大二进制，避免沙箱复制拖垮磁盘
            if entry.metadata().map(|m| m.len() > 8 * 1024 * 1024).unwrap_or(false) {
                continue;
            }
            let target = dst.join(&name);
            fs::copy(&path, &target)?;
        }
    }
    Ok(())
}

async fn run_shell_command(command: &str, cwd: &Path, timeout_secs: u64) -> VerifyCommandResult {
    use tokio::process::Command;
    let started = Instant::now();
    let mut cmd = if cfg!(windows) {
        let mut cmd = Command::new("cmd");
        cmd.arg("/C").arg(command);
        cmd
    } else {
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg(command);
        cmd
    };
    cmd.current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .env("HARNESS_EVOLUTION_SANDBOX", "1");
    #[cfg(windows)]
    {
        cmd.creation_flags(0x0800_0000);
    }
    let output = tokio::time::timeout(
        Duration::from_secs(timeout_secs.max(1)),
        cmd.output(),
    )
    .await;
    match output {
        Ok(Ok(result)) => {
            let mut text = String::from_utf8_lossy(&result.stdout).to_string();
            if !result.stderr.is_empty() {
                text.push_str("\n[stderr]\n");
                text.push_str(&String::from_utf8_lossy(&result.stderr));
            }
            VerifyCommandResult {
                command: command.to_string(),
                cwd: cwd.to_string_lossy().to_string(),
                exit_code: result.status.code(),
                ok: result.status.success(),
                output_tail: tail_chars(text.trim(), 2000),
                duration_ms: started.elapsed().as_millis() as u64,
            }
        }
        Ok(Err(error)) => VerifyCommandResult {
            command: command.to_string(),
            cwd: cwd.to_string_lossy().to_string(),
            exit_code: None,
            ok: false,
            output_tail: format!("启动验证命令失败: {error}"),
            duration_ms: started.elapsed().as_millis() as u64,
        },
        Err(_) => VerifyCommandResult {
            command: command.to_string(),
            cwd: cwd.to_string_lossy().to_string(),
            exit_code: None,
            ok: false,
            output_tail: format!("验证命令超时（{timeout_secs} 秒）"),
            duration_ms: started.elapsed().as_millis() as u64,
        },
    }
}

fn tail_chars(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_string();
    }
    text.chars().skip(count - max_chars).collect()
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

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    fs::write(&tmp, bytes)?;
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        Error::Io(e)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ade::head::create_requirement;
    use harness_capability::agent_runtime::AgentRole;

    fn verify_cmd() -> Vec<String> {
        if cfg!(windows) {
            vec!["findstr verified mode.txt".to_string()]
        } else {
            vec!["grep -q verified mode.txt".to_string()]
        }
    }

    fn temp_workspace() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("mode.txt"), "old\n").unwrap();
        dir
    }

    fn engine(workspace: &Path) -> EvolutionEngine {
        EvolutionEngine::new(workspace).with_config(EvolutionConfig {
            verify_commands: verify_cmd(),
            timeout_secs: 10,
            eval_required: false,
            eval_min_pass_rate: 1.0,
        })
    }

    #[tokio::test]
    async fn evolution_requires_sandbox_and_human_approval_then_supports_rollback() {
        let dir = temp_workspace();
        let engine = engine(dir.path());
        let proposal = engine
            .propose_self_iteration(
                "升级验证模式",
                "验证模式需要从 old 变为 verified",
                EvolutionTarget::Config,
                vec!["evidence: mode.txt contains old".into()],
                vec![EvolutionPatchFile {
                    path: "mode.txt".into(),
                    content: "verified\n".into(),
                }],
            )
            .unwrap();
        assert_eq!(proposal.stage, EvolutionStage::Proposed);

        // 未验证不可批准、不可应用
        assert!(engine.approve(&proposal.id, "tester", "ok").is_err());
        assert!(engine.apply(&proposal.id).is_err());

        let validated = engine.validate(&proposal.id, None).await.unwrap();
        assert_eq!(validated.stage, EvolutionStage::SandboxVerified);
        let report = validated.sandbox.as_ref().unwrap();
        assert!(report.ok, "sandbox report: {report:?}");
        // 沙箱改动不污染真实工作区
        assert_eq!(
            fs::read_to_string(dir.path().join("mode.txt")).unwrap().trim(),
            "old"
        );
        assert_eq!(
            fs::read_to_string(Path::new(&report.sandbox_dir).join("mode.txt"))
                .unwrap()
                .trim(),
            "verified"
        );

        // 仍未批准不可应用
        assert!(engine.apply(&proposal.id).is_err());

        let approved = engine.approve(&proposal.id, "tester", "证据充分").unwrap();
        assert_eq!(approved.stage, EvolutionStage::Approved);
        let applied = engine.apply(&proposal.id).unwrap();
        assert_eq!(applied.stage, EvolutionStage::Applied);
        assert_eq!(
            fs::read_to_string(dir.path().join("mode.txt")).unwrap().trim(),
            "verified"
        );
        assert!(applied.backups.iter().all(|b| b.existed));

        let rolled = engine.rollback(&proposal.id).unwrap();
        assert_eq!(rolled.stage, EvolutionStage::RolledBack);
        assert_eq!(
            fs::read_to_string(dir.path().join("mode.txt")).unwrap().trim(),
            "old"
        );
        // 账本留痕
        let ledger = fs::read_to_string(dir.path().join(".harness/evolution/ledger.jsonl")).unwrap();
        for event in ["proposed", "sandbox_verified", "approved", "applied", "rolled_back"] {
            assert!(ledger.contains(event), "ledger missing {event}: {ledger}");
        }
    }

    #[tokio::test]
    async fn failed_verification_keeps_proposal_unverified() {
        let dir = temp_workspace();
        let engine = engine(dir.path());
        let proposal = engine
            .propose(
                "坏补丁",
                "文件内容不满足验证命令",
                EvolutionTarget::Config,
                EvolutionRisk::Low,
                vec![],
                vec![EvolutionPatchFile {
                    path: "mode.txt".into(),
                    content: "broken\n".into(),
                }],
                false,
            )
            .unwrap();
        let validated = engine.validate(&proposal.id, None).await.unwrap();
        assert_eq!(validated.stage, EvolutionStage::Proposed);
        assert!(!validated.sandbox.as_ref().unwrap().ok);
        assert!(engine.approve(&proposal.id, "tester", "").is_err());
    }

    #[test]
    fn proposal_from_rejected_run_generates_experience_patch() {
        let dir = temp_workspace();
        let engine = EvolutionEngine::new(dir.path());
        let requirement = create_requirement("## 目标\n导出功能\n## 验收标准\n- 可导出\n- 可关闭\n## 约束\n- 不改无关模块", dir.path());
        let order = WorkOrder {
            id: "wo".into(),
            requirement_id: requirement.id.clone(),
            goal: "导出".into(),
            tasks: vec![WorkTask {
                id: "t1".into(),
                title: "实施".into(),
                role: AgentRole::Coding,
                depends_on: vec![],
                instruction: "写".into(),
                expected_output: "完成".into(),
                state: TaskState::Done,
                assignee: Some("codex".into()),
                attempts: 1,
                summary: Some("done".into()),
                artifacts: vec![],
                changed_files: vec!["src/x.rs".into()],
                error: None,
                started_ms: None,
                finished_ms: None,
                permission: harness_capability::agent_runtime::AgentPermissionPolicy::default(),
                session_id: None,
                resume_from: None,
            }],
            preferred_agents: vec![],
        };
        let delivery = DeliveryPackage {
            run_id: "run-demo".into(),
            summary: "1 个单元".into(),
            units: vec![ReviewUnit {
                id: "unit-001".into(),
                title: "文件改动：src/x.rs".into(),
                kind: ReviewUnitKind::FileDiff,
                summary: "diff".into(),
                files: vec!["src/x.rs".into()],
                evidence: vec![],
                risk: RiskLevel::Low,
                agent: Some("codex".into()),
                task_id: Some("t1".into()),
                decision: ReviewDecision::Rejected {
                    reason: "改动范围过大".into(),
                    decided_ms: now_ms(),
                },
                hunk: None,
            }],
            acceptance: requirement.acceptance.clone(),
            test_evidence: vec![],
            open_questions: vec![],
            failed_tasks: vec![],
            generated_ms: now_ms(),
        };
        let run = AdeRun {
            run_id: "run-demo".into(),
            title: "导出功能".into(),
            status: RunStatus::ChangesRequested,
            created_ms: now_ms(),
            updated_ms: now_ms(),
            requirement,
            work_order: order,
            delivery: Some(delivery),
            merge_gate: None,
        };
        let created = engine.propose_from_run(&run).unwrap();
        assert_eq!(created.len(), 1);
        let proposal = &created[0];
        assert_eq!(proposal.target, EvolutionTarget::Skill);
        assert_eq!(proposal.risk, EvolutionRisk::Low);
        assert_eq!(proposal.patches.len(), 1);
        assert!(proposal.patches[0]
            .path
            .starts_with(".harness/experience-templates/"));
        assert!(proposal.patches[0].content.contains("改动范围过大"));
        // 同一运行重复提炼不重复生成
        let again = engine.propose_from_run(&run).unwrap();
        assert!(again.is_empty());
    }

    #[tokio::test]
    async fn ingest_monitoring_generates_deduped_proposals_and_validates_in_sandbox() {
        use crate::monitoring::event::{AgentEventEnvelope, EventClass, EventKind, Severity};
        let dir = temp_workspace();
        let spool = dir.path().join(".harness/self-monitor/spool/turn-mon");
        fs::create_dir_all(&spool).unwrap();
        let write_event = |seq: u64, class: EventClass, kind: EventKind, severity: Option<Severity>, id: &str| {
            let mut event = AgentEventEnvelope::new("sess-mon", class, kind, now_ms());
            event.seq = seq;
            event.event_id = id.to_string();
            event.severity = severity;
            event
        };
        let events = vec![
            write_event(
                1,
                EventClass::Anomaly,
                EventKind::RepeatedConclusion {
                    fingerprint: "same-conclusion".into(),
                    repeat_count: 3,
                },
                Some(Severity::S2),
                "ev-1",
            ),
            write_event(
                2,
                EventClass::Mitigation,
                EventKind::GuardTerminated {
                    reason: "no progress loop".into(),
                },
                Some(Severity::S1),
                "ev-2",
            ),
            write_event(
                3,
                EventClass::ControlFlow,
                EventKind::DeliveryJudged {
                    outcome: "PartialDelivery".into(),
                    criteria: 3,
                    evidenced: 1,
                },
                None,
                "ev-3",
            ),
            write_event(
                4,
                EventClass::Health,
                EventKind::TapOverflow { dropped_total: 7 },
                Some(Severity::S0),
                "ev-4",
            ),
        ];
        let wal_path = spool.join("events-000001.jsonl");
        let mut content = String::new();
        for event in &events {
            content.push_str(&serde_json::to_string(event).unwrap());
            content.push('\n');
        }
        fs::write(&wal_path, content).unwrap();

        let engine = engine(dir.path());
        let report = engine.ingest_monitoring().unwrap();
        assert_eq!(report.scanned_files, 1);
        assert_eq!(report.processed_files, 1);
        assert_eq!(report.incidents, 1);
        assert_eq!(report.sessions.len(), 1);
        let metrics = &report.sessions[0];
        assert_eq!(metrics.session_id, "sess-mon");
        assert_eq!(metrics.total_events, 4);
        assert_eq!(metrics.max_repeat, 3);
        assert_eq!(metrics.tap_dropped, 7);
        assert_eq!(metrics.delivery_evidence_gaps, 1);
        assert_eq!(metrics.severity_hist, [1, 1, 1, 0]);
        // 事故经验 + 交付证据 + 采集溢出 + 高危信号
        assert_eq!(report.created_proposals.len(), 4, "{report:?}");

        let proposals = engine.list();
        let lookup = |suffix: &str| {
            proposals
                .iter()
                .find(|p| p.source_ref.as_deref().is_some_and(|r| r.ends_with(suffix)))
                .unwrap_or_else(|| panic!("missing proposal for {suffix}: {proposals:?}"))
        };
        let incident = lookup("monitoring:incident:sess-mon#2");
        assert_eq!(incident.target, EvolutionTarget::Skill);
        assert_eq!(incident.risk, EvolutionRisk::Low);
        assert_eq!(incident.patches.len(), 1);
        assert!(incident.patches[0].path.contains("monitoring-incident-"));
        assert!(incident.patches[0].content.contains("no progress loop"));
        assert!(incident.evidence.iter().any(|e| e.contains("no progress loop")));

        let gap = lookup(":delivery_evidence_gap");
        assert_eq!(gap.target, EvolutionTarget::Skill);
        assert!(gap.patches[0].path.contains("monitoring-delivery-evidence-"));

        let overflow = lookup(":tap_overflow");
        assert_eq!(overflow.target, EvolutionTarget::Config);
        assert_eq!(overflow.risk, EvolutionRisk::Medium);
        assert!(overflow.patches.is_empty());

        let severe = lookup(":severe_signals");
        assert_eq!(severe.target, EvolutionTarget::Prompt);
        assert_eq!(severe.risk, EvolutionRisk::High);

        // 用检查补丁文件的验证命令：沙箱应应用经验模板补丁并通过验证，进入待批准
        let patch_path = &incident.patches[0].path;
        let check_cmd = if cfg!(windows) {
            format!(
                "if not exist {} exit /b 1",
                patch_path.replace('/', "\\")
            )
        } else {
            format!("test -f \"{patch_path}\"")
        };
        let validated = engine
            .validate(&incident.id, Some(&[check_cmd]))
            .await
            .unwrap();
        assert_eq!(validated.stage, EvolutionStage::SandboxVerified, "{:?}", validated.sandbox);

        // 未变化文件不重复扫描；清空状态后重扫也因 source_ref 去重不再新建
        let second = engine.ingest_monitoring().unwrap();
        assert_eq!(second.processed_files, 0);
        assert!(second.created_proposals.is_empty());
        let _ = fs::remove_file(engine.monitoring_state_path());
        let third = engine.ingest_monitoring().unwrap();
        assert_eq!(third.processed_files, 1);
        assert!(third.created_proposals.is_empty());
    }

    #[tokio::test]
    async fn eval_corpus_gates_sandbox_and_required_empty_corpus_fails() {
        use super::super::eval::{save_corpus, EvalCase, EvalCorpus};
        let dir = temp_workspace();
        let corpus_case_ok = if cfg!(windows) {
            "if not exist patched.txt exit /b 1"
        } else {
            "test -f patched.txt"
        };
        let corpus_case_fail = if cfg!(windows) { "exit /b 1" } else { "exit 1" };
        let make_corpus = |command: &str| EvalCorpus {
            version: 1,
            description: "sandbox eval".into(),
            cases: vec![EvalCase {
                id: "c1".into(),
                title: "c1".into(),
                description: String::new(),
                command: command.into(),
                expect_exit_code: 0,
                timeout_secs: 10,
                enabled: true,
                category: String::new(),
                tags: vec![],
            }],
        };
        save_corpus(dir.path(), &make_corpus(corpus_case_ok)).unwrap();
        let engine = EvolutionEngine::new(dir.path()).with_config(EvolutionConfig {
            verify_commands: vec![],
            timeout_secs: 10,
            eval_required: true,
            eval_min_pass_rate: 1.0,
        });
        let pass_proposal = engine
            .propose(
                "新增文件",
                "评测语料应通过",
                EvolutionTarget::Code,
                EvolutionRisk::Low,
                vec![],
                vec![EvolutionPatchFile {
                    path: "patched.txt".into(),
                    content: "ok\n".into(),
                }],
                false,
            )
            .unwrap();
        let validated = engine.validate(&pass_proposal.id, None).await.unwrap();
        assert_eq!(validated.stage, EvolutionStage::SandboxVerified, "{:?}", validated.sandbox);
        let report = validated.sandbox.as_ref().unwrap();
        let eval = report.eval.as_ref().expect("eval report");
        assert!(eval.ok && eval.passed == 1 && eval.total == 1, "{eval:?}");
        assert!(report.commands.is_empty());

        save_corpus(dir.path(), &make_corpus(corpus_case_fail)).unwrap();
        let fail_proposal = engine
            .propose(
                "另一个文件",
                "评测语料应失败",
                EvolutionTarget::Code,
                EvolutionRisk::Low,
                vec![],
                vec![EvolutionPatchFile {
                    path: "other.txt".into(),
                    content: "x\n".into(),
                }],
                false,
            )
            .unwrap();
        let failed = engine.validate(&fail_proposal.id, None).await.unwrap();
        assert_eq!(failed.stage, EvolutionStage::Proposed);
        let report = failed.sandbox.as_ref().unwrap();
        assert!(!report.ok);
        assert!(report.eval.as_ref().is_some_and(|eval| !eval.ok && eval.failed == 1));

        // eval_required 且语料缺失 → 直接拒绝验证
        let _ = fs::remove_file(super::super::eval::corpus_path(dir.path()));
        let missing_proposal = engine
            .propose(
                "无语料",
                "缺少语料应拒绝",
                EvolutionTarget::Code,
                EvolutionRisk::Low,
                vec![],
                vec![],
                false,
            )
            .unwrap();
        assert!(engine.validate(&missing_proposal.id, None).await.is_err());
    }

    #[test]
    fn merge_conflict_of_new_skill_is_bindable_after_include() {
        // 经验模板目录下的普通 md 必须能被 skill 绑定扫描到（由 head 测试覆盖格式）。
        let dir = temp_workspace();
        let engine = EvolutionEngine::new(dir.path());
        let proposal = engine
            .propose(
                "经验",
                "r",
                EvolutionTarget::Skill,
                EvolutionRisk::Low,
                vec![],
                vec![EvolutionPatchFile {
                    path: ".harness/experience-templates/demo.md".into(),
                    content: "---\nname: demo\ndescription: 导出 校验\n---\n# Demo\n".to_string(),
                }],
                false,
            )
            .unwrap();
        assert!(proposal.patches[0].path.contains("experience-templates"));
    }
    #[tokio::test]
    async fn followup_tracks_post_apply_monitoring_improvement_and_regression() {
        use crate::monitoring::event::{AgentEventEnvelope, EventClass, EventKind, Severity};
        let dir = temp_workspace();
        let spool = dir.path().join(".harness/self-monitor/spool/turn-fu");
        fs::create_dir_all(&spool).unwrap();
        let write_events = |path: &Path, events: Vec<AgentEventEnvelope>| {
            let mut content = String::new();
            for event in &events {
                content.push_str(&serde_json::to_string(event).unwrap());
                content.push('\n');
            }
            fs::write(path, content).unwrap();
        };
        let make_event = |id: &str, seq: u64, ts: u64, session: &str, class: EventClass, kind: EventKind, severity: Option<Severity>| {
            let mut event = AgentEventEnvelope::new(session, class, kind, ts);
            event.event_id = id.into();
            event.seq = seq;
            event.severity = severity;
            event
        };
        // 基线：会话 sess-fu 发生一次事故
        write_events(
            &spool.join("events-000001.jsonl"),
            vec![
                make_event(
                    "b1",
                    1,
                    1_000,
                    "sess-fu",
                    EventClass::Anomaly,
                    EventKind::RepeatedConclusion {
                        fingerprint: "same".into(),
                        repeat_count: 3,
                    },
                    Some(Severity::S2),
                ),
                make_event(
                    "b2",
                    2,
                    1_001,
                    "sess-fu",
                    EventClass::Mitigation,
                    EventKind::GuardTerminated {
                        reason: "no progress".into(),
                    },
                    Some(Severity::S1),
                ),
            ],
        );
        let engine = EvolutionEngine::new(dir.path()).with_config(EvolutionConfig {
            verify_commands: vec!["echo ok".into()],
            timeout_secs: 10,
            eval_required: false,
            eval_min_pass_rate: 1.0,
        });
        let ingest = engine.ingest_monitoring().unwrap();
        let incident_proposal = engine
            .list()
            .into_iter()
            .find(|p| {
                p.source_ref
                    .as_deref()
                    .is_some_and(|r| r.starts_with("monitoring:incident:sess-fu#"))
            })
            .expect("incident proposal");
        assert!(ingest.incidents >= 1);
        let validated = engine.validate(&incident_proposal.id, None).await.unwrap();
        assert_eq!(validated.stage, EvolutionStage::SandboxVerified, "{:?}", validated.sandbox);
        engine.approve(&incident_proposal.id, "tester", "ok").unwrap();
        let applied = engine.apply(&incident_proposal.id).unwrap();
        let followup = applied.followup.as_ref().expect("followup created on apply");
        assert_eq!(followup.status, FollowUpStatus::Pending);
        assert_eq!(followup.target_session.as_deref(), Some("sess-fu"));
        assert_eq!(followup.kind, "incident");
        assert_eq!(followup.baseline.incidents, 1);

        // 应用后窗口：同一会话只有正常事件，无新事故 → 已改善
        let post_ts = followup.created_ms + 10_000;
        write_events(
            &spool.join("events-000002.jsonl"),
            vec![
                make_event(
                    "p1",
                    1,
                    post_ts,
                    "sess-fu",
                    EventClass::ControlFlow,
                    EventKind::TurnStarted,
                    None,
                ),
                make_event(
                    "p2",
                    2,
                    post_ts + 1,
                    "sess-fu",
                    EventClass::ControlFlow,
                    EventKind::TurnFinished,
                    None,
                ),
            ],
        );
        let ingest2 = engine.ingest_monitoring().unwrap();
        assert_eq!(ingest2.followup_updates.len(), 1, "{:?}", ingest2.followup_updates);
        assert_eq!(ingest2.followup_updates[0].status, FollowUpStatus::Improved);
        let reloaded = engine.load(&incident_proposal.id).unwrap();
        let followup = reloaded.followup.as_ref().unwrap();
        assert_eq!(followup.status, FollowUpStatus::Improved);
        let observation = followup.observation.as_ref().unwrap();
        assert_eq!(observation.new_events, 2);
        assert_eq!(observation.new_incidents, 0);
        let ledger = fs::read_to_string(dir.path().join(".harness/evolution/ledger.jsonl")).unwrap();
        assert!(ledger.contains("followup_pending"));
        assert!(ledger.contains("followup_improved"));

        // 另一个会话：应用后仍发生事故 → 未改善
        write_events(
            &spool.join("events-bad-1.jsonl"),
            vec![
                make_event(
                    "bad1",
                    1,
                    2_000,
                    "sess-bad",
                    EventClass::Anomaly,
                    EventKind::RepeatedConclusion {
                        fingerprint: "x".into(),
                        repeat_count: 4,
                    },
                    Some(Severity::S2),
                ),
                make_event(
                    "bad2",
                    2,
                    2_001,
                    "sess-bad",
                    EventClass::Mitigation,
                    EventKind::GuardTerminated {
                        reason: "stuck".into(),
                    },
                    Some(Severity::S1),
                ),
            ],
        );
        engine.ingest_monitoring().unwrap();
        let bad_proposal = engine
            .list()
            .into_iter()
            .find(|p| {
                p.source_ref
                    .as_deref()
                    .is_some_and(|r| r.starts_with("monitoring:incident:sess-bad#"))
            })
            .expect("bad incident proposal");
        engine.validate(&bad_proposal.id, None).await.unwrap();
        engine.approve(&bad_proposal.id, "tester", "ok").unwrap();
        let bad_applied = engine.apply(&bad_proposal.id).unwrap();
        let bad_followup = bad_applied.followup.as_ref().unwrap();
        let bad_post_ts = bad_followup.created_ms + 10_000;
        write_events(
            &spool.join("events-bad-2.jsonl"),
            vec![
                make_event(
                    "badp1",
                    1,
                    bad_post_ts,
                    "sess-bad",
                    EventClass::Anomaly,
                    EventKind::RepeatedConclusion {
                        fingerprint: "x".into(),
                        repeat_count: 4,
                    },
                    Some(Severity::S2),
                ),
                make_event(
                    "badp2",
                    2,
                    bad_post_ts + 1,
                    "sess-bad",
                    EventClass::Mitigation,
                    EventKind::GuardTerminated {
                        reason: "stuck again".into(),
                    },
                    Some(Severity::S1),
                ),
            ],
        );
        let ingest3 = engine.ingest_monitoring().unwrap();
        assert!(ingest3
            .followup_updates
            .iter()
            .any(|u| u.proposal_id == bad_proposal.id && u.status == FollowUpStatus::NotImproved));
        let bad_reloaded = engine.load(&bad_proposal.id).unwrap();
        assert_eq!(
            bad_reloaded.followup.as_ref().unwrap().status,
            FollowUpStatus::NotImproved
        );
        let ledger = fs::read_to_string(dir.path().join(".harness/evolution/ledger.jsonl")).unwrap();
        assert!(ledger.contains("followup_not_improved"));
    }

}
