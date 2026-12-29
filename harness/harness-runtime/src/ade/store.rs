//! ADE 运行记录持久化：`.harness/ade/runs/<run_id>/`。
//!
//! 目录布局（可追踪、可回溯）：
//! - `run.json`：需求、工作单、交付包与状态快照（原子写）；
//! - `context.md`：多 Agent 共享上下文的可读投影；
//! - `trace.jsonl`：追加式全过程留痕（任务派发、Agent 事件、审查决策）；
//! - `prompts/<task>.md`：下发给外部 Agent 的完整提示词快照。

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use harness_core::error::{Error, Result};

use super::models::{ADE_DIR_REL, AdeRun, ContextBundle, McpResourceRef, TraceRecord};

#[derive(Debug, Clone)]
pub struct AdeStore {
    workspace: PathBuf,
}

impl AdeStore {
    pub fn new(workspace: impl Into<PathBuf>) -> Self {
        Self {
            workspace: workspace.into(),
        }
    }

    pub fn workspace(&self) -> &Path {
        &self.workspace
    }

    pub fn ade_dir(&self) -> PathBuf {
        self.workspace.join(ADE_DIR_REL)
    }

    pub fn run_dir(&self, run_id: &str) -> PathBuf {
        self.ade_dir().join("runs").join(run_id)
    }

    pub fn ensure_run_dir(&self, run_id: &str) -> Result<PathBuf> {
        let dir = self.run_dir(run_id);
        fs::create_dir_all(dir.join("prompts"))?;
        Ok(dir)
    }

    pub fn save_run(&self, run: &AdeRun) -> Result<()> {
        let dir = self.ensure_run_dir(&run.run_id)?;
        atomic_write(
            &dir.join("run.json"),
            &serde_json::to_vec_pretty(run).map_err(Error::Serde)?,
        )
    }

    pub fn load_run(&self, run_id: &str) -> Result<AdeRun> {
        let path = self.run_dir(run_id).join("run.json");
        let bytes = fs::read(&path).map_err(|e| {
            Error::Runtime(format!("读取 ADE 运行 `{run_id}` 失败: {e}"))
        })?;
        serde_json::from_slice(&bytes).map_err(Error::Serde)
    }

    pub fn list_runs(&self) -> Vec<AdeRun> {
        let runs_dir = self.ade_dir().join("runs");
        let Ok(entries) = fs::read_dir(runs_dir) else {
            return Vec::new();
        };
        let mut runs: Vec<AdeRun> = entries
            .filter_map(|entry| entry.ok())
            .filter_map(|entry| fs::read(entry.path().join("run.json")).ok())
            .filter_map(|bytes| serde_json::from_slice::<AdeRun>(&bytes).ok())
            .collect();
        runs.sort_by(|a, b| b.updated_ms.cmp(&a.updated_ms));
        runs
    }

    pub fn write_context(&self, run_id: &str, bundle: &ContextBundle) -> Result<PathBuf> {
        let dir = self.ensure_run_dir(run_id)?;
        let path = dir.join("context.md");
        atomic_write(&path, render_context(bundle).as_bytes())?;
        Ok(path)
    }

    /// 写入本次运行拉取的完整 MCP 资源（提示词只放摘录，这里保存全文供引用）。
    pub fn write_mcp_resources(
        &self,
        run_id: &str,
        resources: &[McpResourceRef],
    ) -> Result<PathBuf> {
        let dir = self.ensure_run_dir(run_id)?;
        let path = dir.join("mcp-resources.json");
        let bytes = serde_json::to_vec_pretty(resources).map_err(Error::Serde)?;
        atomic_write(&path, &bytes)?;
        Ok(path)
    }

    pub fn write_prompt(&self, run_id: &str, task_id: &str, prompt: &str) -> Result<PathBuf> {
        let dir = self.ensure_run_dir(run_id)?;
        let path = dir.join("prompts").join(format!("{task_id}.md"));
        atomic_write(&path, prompt.as_bytes())?;
        Ok(path)
    }

    pub fn append_trace(&self, record: &TraceRecord) -> Result<()> {
        let dir = self.ensure_run_dir(&record.run_id)?;
        let path = dir.join("trace.jsonl");
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)?;
        let line = serde_json::to_string(record).map_err(Error::Serde)?;
        writeln!(file, "{line}")?;
        Ok(())
    }

    pub fn read_trace(&self, run_id: &str) -> Vec<TraceRecord> {
        let path = self.run_dir(run_id).join("trace.jsonl");
        let Ok(text) = fs::read_to_string(path) else {
            return Vec::new();
        };
        text.lines()
            .filter_map(|line| serde_json::from_str::<TraceRecord>(line).ok())
            .collect()
    }

    pub fn next_trace_seq(&self, run_id: &str) -> u64 {
        self.read_trace(run_id)
            .last()
            .map(|record| record.seq + 1)
            .unwrap_or(1)
    }

    pub fn save_evolution_file(&self, relative: &str, bytes: &[u8]) -> Result<PathBuf> {
        let path = self.ade_dir().join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        atomic_write(&path, bytes)?;
        Ok(path)
    }
}

pub fn render_context(bundle: &ContextBundle) -> String {
    let mut out = String::new();
    out.push_str("# ADE 共享上下文\n\n");
    out.push_str(&format!("- 运行 ID：{}\n- 目标：{}\n\n", bundle.run_id, bundle.goal));
    if !bundle.constraints.is_empty() {
        out.push_str("## 约束\n\n");
        for item in &bundle.constraints {
            out.push_str(&format!("- {item}\n"));
        }
        out.push('\n');
    }
    if !bundle.acceptance.is_empty() {
        out.push_str("## 验收标准\n\n");
        for item in &bundle.acceptance {
            out.push_str(&format!("- {item}\n"));
        }
        out.push('\n');
    }
    if !bundle.skills.is_empty() {
        out.push_str("## 已绑定技能（用户经验模板）\n\n");
        for skill in &bundle.skills {
            out.push_str(&format!(
                "### {}（{}）\n\n来源：{}\n\n{}\n\n",
                skill.name, skill.skill_id, skill.source_path, skill.excerpt
            ));
        }
    }
    if !bundle.shared_facts.is_empty() {
        out.push_str("## 已确认事实\n\n");
        for fact in &bundle.shared_facts {
            out.push_str(&format!("- [{}] {}：{}\n", fact.source_task, fact.key, fact.value));
        }
        out.push('\n');
    }
    if !bundle.handoff_notes.is_empty() {
        out.push_str("## 上游交付与交接\n\n");
        for note in &bundle.handoff_notes {
            out.push_str(&format!("### 来自任务 {}\n\n{}\n\n", note.from_task, note.summary));
            if !note.changed_files.is_empty() {
                out.push_str(&format!("改动文件：{}\n\n", note.changed_files.join("、")));
            }
        }
    }
    if !bundle.artifacts.is_empty() {
        out.push_str("## 产物清单\n\n");
        for artifact in &bundle.artifacts {
            out.push_str(&format!("- {artifact}\n"));
        }
        out.push('\n');
    }
    if !bundle.mcp_resources.is_empty() {
        out.push_str("## MCP 资源（全文见 mcp-resources.json）\n\n");
        for resource in &bundle.mcp_resources {
            let excerpt: String = resource.excerpt.chars().take(1200).collect();
            out.push_str(&format!(
                "### [{}] {}（{}）\n\n{}\n\n",
                resource.server,
                if resource.name.is_empty() {
                    &resource.uri
                } else {
                    &resource.name
                },
                resource.uri,
                excerpt
            ));
        }
    }
    out
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!(
        "tmp-{}",
        std::process::id()
    ));
    fs::write(&tmp, bytes)?;
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        Error::Io(e)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ade::models::*;
    use harness_capability::agent_runtime::{AgentProtocol, AgentRole, AgentRuntimeKind};
    use harness_capability::agent_runtime::AgentRuntimeDescriptor;

    fn sample_run(id: &str) -> AdeRun {
        let req = Requirement {
            id: "req-1".into(),
            title: "demo".into(),
            raw: "实现 demo".into(),
            goals: vec!["实现 demo".into()],
            non_goals: vec![],
            constraints: vec![],
            acceptance: vec![AcceptanceCriterion {
                id: "ac-1".into(),
                text: "可编译".into(),
                verified: false,
                evidence: vec![],
            }],
            clarifications: vec![],
            expert_reviews: vec![],
            skills: vec![],
            status: RunStatus::ReadyForImplementation,
        };
        let work = WorkOrder {
            id: "wo-1".into(),
            requirement_id: "req-1".into(),
            goal: "实现 demo".into(),
            tasks: vec![],
            preferred_agents: vec![],
        };
        AdeRun {
            run_id: id.into(),
            title: "demo".into(),
            status: RunStatus::ReadyForImplementation,
            created_ms: now_ms(),
            updated_ms: now_ms(),
            requirement: req,
            work_order: work,
            delivery: None,
            merge_gate: None,
        }
    }

    #[test]
    fn run_roundtrip_and_trace_append() {
        let dir = tempfile::tempdir().unwrap();
        let store = AdeStore::new(dir.path());
        let run = sample_run("run-1");
        store.save_run(&run).unwrap();
        let loaded = store.load_run("run-1").unwrap();
        assert_eq!(loaded, run);
        let record = TraceRecord {
            seq: store.next_trace_seq("run-1"),
            ts_ms: now_ms(),
            run_id: "run-1".into(),
            task_id: Some("t1".into()),
            runtime_id: Some("codex".into()),
            kind: "task_dispatched".into(),
            detail: serde_json::json!({"msg": "go"}),
        };
        store.append_trace(&record).unwrap();
        let trace = store.read_trace("run-1");
        assert_eq!(trace.len(), 1);
        assert_eq!(trace[0].kind, "task_dispatched");
        assert_eq!(store.list_runs().len(), 1);
    }

    #[test]
    fn context_markdown_contains_skills_and_handoffs() {
        let bundle = ContextBundle {
            run_id: "r".into(),
            goal: "目标".into(),
            constraints: vec!["不要重构无关模块".into()],
            acceptance: vec!["测试通过".into()],
            skills: vec![SkillBinding {
                skill_id: "s1".into(),
                name: "交付经验".into(),
                source_path: "a.md".into(),
                reason: "命中".into(),
                excerpt: "先验证再交付".into(),
            }],
            shared_facts: vec![SharedFact {
                key: "入口".into(),
                value: "src/main.rs".into(),
                source_task: "t1".into(),
            }],
            handoff_notes: vec![HandoffNote {
                from_task: "t1".into(),
                summary: "完成修改".into(),
                artifacts: vec![],
                changed_files: vec!["src/main.rs".into()],
            }],
            artifacts: vec!["src/main.rs".into()],
            mcp_resources: vec![],
        };
        let md = render_context(&bundle);
        assert!(md.contains("交付经验"));
        assert!(md.contains("先验证再交付"));
        assert!(md.contains("src/main.rs"));
        assert!(md.contains("来自任务 t1"));
    }

    #[test]
    fn descriptor_is_used_in_models_roundtrip() {
        // 保证模型与外部 Agent 描述符可共同序列化（UI/持久化共用）。
        let d = AgentRuntimeDescriptor {
            id: "codex".into(),
            display_name: "Codex".into(),
            kind: AgentRuntimeKind::Codex,
            protocol: AgentProtocol::Cli,
            command: "codex".into(),
            available: true,
            version: None,
            config_dir: None,
            roles: vec![AgentRole::Coding],
            detail: String::new(),
        };
        let json = serde_json::to_string(&d).unwrap();
        assert!(json.contains("codex"));
    }
}
