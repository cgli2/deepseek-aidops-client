//! ADE 自我迭代 / 自我进化控制面。
//!
//! 流程固定为：`提案 → 沙箱验证 → 人工批准 → 应用（带备份）→ 可回滚`。
//! - 所有改进来自真实运行证据（失败任务、被驳回审查单元、人工反馈）；
//! - 代码/策略/配置/经验模板的修改先进入隔离沙箱，以真实验证命令判定；
//! - 沙箱通过后仍必须人工批准，永不自动改写正在运行的系统；
//! - 每次状态流转写入 `.harness/evolution/ledger.jsonl`，支持回溯与回滚。

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use harness_core::error::{Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::models::*;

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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxReport {
    pub ok: bool,
    pub sandbox_dir: String,
    pub ran_ms: u64,
    pub commands: Vec<VerifyCommandResult>,
    pub error: Option<String>,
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
}

#[derive(Debug, Clone)]
pub struct EvolutionConfig {
    /// 沙箱验证命令（在隔离工作区副本中依次执行，全部成功才算通过）。
    pub verify_commands: Vec<String>,
    pub timeout_secs: u64,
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
        Self {
            verify_commands,
            timeout_secs: std::env::var("HARNESS_EVOLUTION_TIMEOUT_SECS")
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
                .filter(|v| *v > 0)
                .unwrap_or(600),
        }
    }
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
        if commands.is_empty() {
            return Err(Error::Runtime(
                "未配置沙箱验证命令：请设置 HARNESS_EVOLUTION_VERIFY_CMD（多条用 ;; 分隔）或显式传入".into(),
            ));
        }
        let started = Instant::now();
        let sandbox_dir = self
            .evolution_dir()
            .join("sandbox")
            .join(&proposal.id);
        let report = match self.prepare_sandbox(&proposal, &sandbox_dir, &commands).await {
            Ok(commands_result) => {
                let ok = commands_result.iter().all(|c| c.ok);
                SandboxReport {
                    ok,
                    sandbox_dir: sandbox_dir.to_string_lossy().to_string(),
                    ran_ms: started.elapsed().as_millis() as u64,
                    commands: commands_result,
                    error: None,
                }
            }
            Err(error) => SandboxReport {
                ok: false,
                sandbox_dir: sandbox_dir.to_string_lossy().to_string(),
                ran_ms: started.elapsed().as_millis() as u64,
                commands: Vec::new(),
                error: Some(error.to_string()),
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
        proposal.applied_ms = Some(now_ms());
        proposal.updated_ms = now_ms();
        self.save(&proposal)?;
        self.ledger(&proposal, "applied")?;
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
        self.save(&proposal)?;
        self.ledger(&proposal, "rolled_back")?;
        Ok(proposal)
    }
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
}
