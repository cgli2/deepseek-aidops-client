//! ADE 上下文共享：跨运行共享事实库 + 预算化提示词上下文（摘要/引用而非全量重放）。

use std::cmp::Reverse;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use harness_core::error::{Error, Result};

use super::head::tokenize;
use super::models::*;

pub const SHARED_FACTS_REL: &str = ".harness/ade/shared/facts.json";
const MAX_SHARED_FACTS: usize = 200;

fn default_version() -> u32 {
    1
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedFactStore {
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default)]
    pub facts: Vec<SharedFactRecord>,
}

impl Default for SharedFactStore {
    fn default() -> Self {
        Self {
            version: 1,
            facts: Vec::new(),
        }
    }
}

impl SharedFactStore {
    pub fn path(workspace: &Path) -> PathBuf {
        if let Ok(custom) = std::env::var("HARNESS_ADE_SHARED_FACTS") {
            let trimmed = custom.trim();
            if !trimmed.is_empty() {
                return PathBuf::from(trimmed);
            }
        }
        workspace.join(SHARED_FACTS_REL)
    }

    pub fn load(workspace: &Path) -> Result<Self> {
        let path = Self::path(workspace);
        if !path.is_file() {
            return Ok(Self::default());
        }
        let text = fs::read_to_string(&path)
            .map_err(|e| Error::Runtime(format!("读取共享事实库 {} 失败: {e}", path.display())))?;
        serde_json::from_str(&text).map_err(Error::Serde)
    }

    pub fn save(&self, workspace: &Path) -> Result<()> {
        let path = Self::path(workspace);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let bytes = serde_json::to_vec_pretty(self).map_err(Error::Serde)?;
        let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
        fs::write(&tmp, bytes)?;
        fs::rename(&tmp, &path).map_err(|e| {
            let _ = fs::remove_file(&tmp);
            Error::Io(e)
        })
    }

    /// 写入或合并事实：相同 key+value 合并证据；超过上限淘汰最久未更新的记录。
    pub fn upsert(&mut self, mut record: SharedFactRecord) -> bool {
        if record.key.trim().is_empty() || record.value.trim().is_empty() {
            return false;
        }
        if record.created_ms == 0 {
            record.created_ms = now_ms();
        }
        record.updated_ms = if record.updated_ms == 0 {
            now_ms()
        } else {
            record.updated_ms
        };
        if let Some(existing) = self
            .facts
            .iter_mut()
            .find(|fact| fact.key == record.key && fact.value == record.value)
        {
            existing.updated_ms = record.updated_ms;
            existing.source_run = record.source_run;
            if record.source_task.is_some() {
                existing.source_task = record.source_task;
            }
            for evidence in record.evidence {
                if !existing.evidence.contains(&evidence) {
                    existing.evidence.push(evidence);
                }
            }
            return true;
        }
        self.facts.push(record);
        if self.facts.len() > MAX_SHARED_FACTS {
            self.facts
                .sort_by(|a, b| b.updated_ms.cmp(&a.updated_ms));
            self.facts.truncate(MAX_SHARED_FACTS);
        }
        true
    }

    /// 按查询关键词相关性检索（无重合返回空，避免把无关历史灌入提示词）。
    pub fn search(&self, query: &str, limit: usize) -> Vec<SharedFactRecord> {
        let query_tokens = tokenize(query);
        if query_tokens.is_empty() || limit == 0 {
            return Vec::new();
        }
        let mut scored: Vec<(usize, &SharedFactRecord)> = self
            .facts
            .iter()
            .filter_map(|fact| {
                let fact_tokens = tokenize(&format!("{} {}", fact.key, fact.value));
                let score = query_tokens.intersection(&fact_tokens).count();
                (score > 0).then_some((score, fact))
            })
            .collect();
        scored.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| b.1.updated_ms.cmp(&a.1.updated_ms))
        });
        scored
            .into_iter()
            .take(limit)
            .map(|(_, fact)| fact.clone())
            .collect()
    }
}

/// 记录一条跨运行事实（合并写入）。
pub fn record_shared_fact(workspace: &Path, record: SharedFactRecord) -> Result<()> {
    let mut store = SharedFactStore::load(workspace)?;
    if store.upsert(record) {
        store.save(workspace)?;
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContextBudget {
    pub max_chars: usize,
}

impl Default for ContextBudget {
    fn default() -> Self {
        Self { max_chars: 12_000 }
    }
}

impl ContextBudget {
    pub fn from_env() -> Self {
        let max_chars = std::env::var("HARNESS_ADE_CONTEXT_BUDGET")
            .ok()
            .and_then(|value| value.trim().parse::<usize>().ok())
            .map(|value| value.clamp(1_200, 200_000))
            .unwrap_or(Self::default().max_chars);
        Self { max_chars }
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        text.to_string()
    } else {
        let mut out: String = text.chars().take(max_chars).collect();
        out.push('…');
        out
    }
}

fn try_push(out: &mut String, used: &mut usize, budget: usize, block: &str, truncated: &mut bool) -> bool {
    let len = block.chars().count();
    if *used + len <= budget {
        out.push_str(block);
        *used += len;
        true
    } else {
        *truncated = true;
        false
    }
}

/// 渲染**软上下文**（技能/共享事实/交接/MCP/产物），按字符预算做摘要/引用裁剪。
///
/// 硬约束（目标/约束/验收标准）由调用方始终完整注入，不参与裁剪。
pub fn render_task_context(
    requirement: &Requirement,
    work_order: &WorkOrder,
    context: &ContextBundle,
    task: &WorkTask,
    budget_chars: usize,
) -> String {
    let budget = budget_chars.max(1_200);
    let mut out = String::new();
    let mut used = 0usize;
    let mut truncated = false;

    // 1. 技能：优先正文摘录，预算不足时退化为路径引用。
    if !context.skills.is_empty() {
        let _ = try_push(
            &mut out,
            &mut used,
            budget,
            "## 已绑定用户经验技能（必须遵循）\n\n",
            &mut truncated,
        );
        let total = context.skills.len();
        for (index, skill) in context.skills.iter().enumerate() {
            let remaining = budget.saturating_sub(used);
            let slots = total.saturating_sub(index).max(1);
            let per_skill = (remaining.saturating_sub(120) / slots).min(900).max(120);
            if remaining > 160 {
                let excerpt = truncate_chars(skill.excerpt.trim(), per_skill);
                let block = format!(
                    "### {}（{}）\n来源：{}\n{}\n\n",
                    skill.name, skill.skill_id, skill.source_path, excerpt
                );
                if try_push(&mut out, &mut used, budget, &block, &mut truncated) {
                    continue;
                }
            }
            let reference = format!(
                "- {}（{}）：完整内容引用 {}（上下文预算省略正文）\n",
                skill.name, skill.skill_id, skill.source_path
            );
            let _ = try_push(&mut out, &mut used, budget, &reference, &mut truncated);
        }
        out.push('\n');
    }

    // 2. 共享事实（跨运行 + 上游结论）：按相关性排序，超预算引用 facts.json。
    if !context.shared_facts.is_empty() {
        let _ = try_push(
            &mut out,
            &mut used,
            budget,
            "## 共享事实（跨运行与上游结论）\n\n",
            &mut truncated,
        );
        let query = format!(
            "{} {} {}",
            requirement.raw, task.title, task.instruction
        );
        let query_tokens = tokenize(&query);
        let mut facts: Vec<&SharedFact> = context.shared_facts.iter().collect();
        facts.sort_by_key(|fact| {
            let tokens = tokenize(&format!("{} {}", fact.key, fact.value));
            Reverse(query_tokens.intersection(&tokens).count())
        });
        let total = facts.len();
        let mut emitted = 0usize;
        for fact in facts {
            let line = format!(
                "- [{}] {}：{}\n",
                fact.source_task,
                fact.key,
                truncate_chars(fact.value.trim(), 280)
            );
            if try_push(&mut out, &mut used, budget, &line, &mut truncated) {
                emitted += 1;
            } else {
                break;
            }
        }
        if emitted < total {
            truncated = true;
            let _ = try_push(
                &mut out,
                &mut used,
                budget,
                &format!(
                    "- 其余 {} 条事实引用 .harness/ade/shared/facts.json（摘要省略）\n",
                    total - emitted
                ),
                &mut truncated,
            );
        }
        out.push('\n');
    }

    // 3. 上游交接：直接依赖优先，其余摘要限长，超出引用 context.md。
    let dependency_ids: HashSet<&str> = task.depends_on.iter().map(String::as_str).collect();
    let direct: Vec<&WorkTask> = task
        .depends_on
        .iter()
        .filter_map(|dep| work_order.task(dep))
        .filter(|dep| {
            dep.summary
                .as_deref()
                .is_some_and(|summary| !summary.trim().is_empty())
        })
        .collect();
    if !direct.is_empty() {
        let _ = try_push(
            &mut out,
            &mut used,
            budget,
            "## 直接上游交接\n\n",
            &mut truncated,
        );
        let total = direct.len();
        let mut emitted = 0usize;
        for dep in direct {
            let remaining = budget.saturating_sub(used);
            let limit = if total == 1 {
                remaining.min(1_200).saturating_sub(80).max(160)
            } else {
                520.min(remaining.saturating_sub(80)).max(160)
            };
            let summary = truncate_chars(
                dep.summary.as_deref().unwrap_or_default().trim(),
                limit,
            );
            let mut block = format!("### {}（{}）\n{}\n", dep.id, dep.role.label(), summary);
            if !dep.changed_files.is_empty() {
                block.push_str(&format!(
                    "改动文件：{}\n",
                    dep.changed_files.join("、")
                ));
            }
            block.push('\n');
            if try_push(&mut out, &mut used, budget, &block, &mut truncated) {
                emitted += 1;
            } else {
                break;
            }
        }
        if emitted < total {
            truncated = true;
            let _ = try_push(
                &mut out,
                &mut used,
                budget,
                &format!("其余 {} 条直接上游交接见 context.md（引用省略）\n\n", total - emitted),
                &mut truncated,
            );
        }
    }
    let other_handoffs: Vec<&HandoffNote> = context
        .handoff_notes
        .iter()
        .filter(|note| !dependency_ids.contains(note.from_task.as_str()))
        .collect();
    if !other_handoffs.is_empty() {
        let _ = try_push(
            &mut out,
            &mut used,
            budget,
            "## 上游交接（其余）\n\n",
            &mut truncated,
        );
        let total = other_handoffs.len();
        let mut emitted = 0usize;
        for note in other_handoffs {
            let summary = truncate_chars(note.summary.trim(), 480);
            let mut block = format!("- [{}] {}", note.from_task, summary);
            if !note.changed_files.is_empty() {
                block.push_str(&format!("（改动：{}）", note.changed_files.join("、")));
            }
            block.push('\n');
            if try_push(&mut out, &mut used, budget, &block, &mut truncated) {
                emitted += 1;
            } else {
                break;
            }
        }
        if emitted < total {
            truncated = true;
            let _ = try_push(
                &mut out,
                &mut used,
                budget,
                &format!("- 其余 {} 条交接摘要引用 context.md（省略）\n", total - emitted),
                &mut truncated,
            );
        }
        out.push('\n');
    }

    // 4. MCP 资源：只放摘录，全文在 mcp-resources.json。
    if !context.mcp_resources.is_empty() {
        let _ = try_push(
            &mut out,
            &mut used,
            budget,
            "## MCP 资源摘录\n\n",
            &mut truncated,
        );
        let total = context.mcp_resources.len();
        let mut emitted = 0usize;
        for resource in &context.mcp_resources {
            let remaining = budget.saturating_sub(used);
            if remaining > 180 {
                let limit = remaining.saturating_sub(100).min(600).max(120);
                let excerpt = truncate_chars(resource.excerpt.trim(), limit);
                let block = format!(
                    "### [{}] {}（{}）\n{}\n\n",
                    resource.server,
                    if resource.name.is_empty() {
                        &resource.uri
                    } else {
                        &resource.name
                    },
                    resource.uri,
                    excerpt
                );
                if try_push(&mut out, &mut used, budget, &block, &mut truncated) {
                    emitted += 1;
                    continue;
                }
            }
            let reference = format!(
                "- [{}] {}（{}）：完整内容引用运行目录 mcp-resources.json（摘录省略）\n",
                resource.server,
                if resource.name.is_empty() {
                    &resource.uri
                } else {
                    &resource.name
                },
                resource.uri
            );
            if try_push(&mut out, &mut used, budget, &reference, &mut truncated) {
                emitted += 1;
            }
        }
        if emitted < total {
            truncated = true;
            let _ = try_push(
                &mut out,
                &mut used,
                budget,
                &format!("- 其余 {} 个 MCP 资源引用 mcp-resources.json（省略）\n", total - emitted),
                &mut truncated,
            );
        }
        out.push('\n');
    }

    // 5. 产物清单：只放引用。
    if !context.artifacts.is_empty() {
        let _ = try_push(
            &mut out,
            &mut used,
            budget,
            "## 产物引用\n\n",
            &mut truncated,
        );
        let total = context.artifacts.len();
        let mut emitted = 0usize;
        for artifact in &context.artifacts {
            let line = format!("- {artifact}\n");
            if try_push(&mut out, &mut used, budget, &line, &mut truncated) {
                emitted += 1;
            } else {
                break;
            }
        }
        if emitted < total {
            truncated = true;
            let _ = try_push(
                &mut out,
                &mut used,
                budget,
                &format!("- 其余 {} 个产物引用 context.md（省略）\n", total - emitted),
                &mut truncated,
            );
        }
        out.push('\n');
    }

    if truncated {
        out.push_str(&format!(
            "\n> 上下文已按预算（{budget} 字符）做摘要/引用裁剪；完整内容见运行目录 context.md、mcp-resources.json 与 .harness/ade/shared/facts.json。\n"
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fact(key: &str, value: &str, run: &str, at: u64) -> SharedFactRecord {
        SharedFactRecord {
            key: key.into(),
            value: value.into(),
            source_run: run.into(),
            source_task: Some("t1".into()),
            evidence: vec![],
            created_ms: at,
            updated_ms: at,
        }
    }

    #[test]
    fn shared_store_upsert_dedupe_and_search() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = SharedFactStore::load(dir.path()).unwrap();
        assert!(store.upsert(fact("导出开关", "src/export.rs 已实现开关", "run-1", 100)));
        // 相同 key+value 合并证据而不是重复追加
        let mut again = fact("导出开关", "src/export.rs 已实现开关", "run-2", 200);
        again.evidence = vec!["trace:run-2".into()];
        assert!(store.upsert(again));
        assert_eq!(store.facts.len(), 1);
        assert_eq!(store.facts[0].updated_ms, 200);
        assert_eq!(store.facts[0].evidence, vec!["trace:run-2"]);
        store.upsert(fact("数据库迁移", "先备份再迁移", "run-3", 300));
        store.save(dir.path()).unwrap();

        let loaded = SharedFactStore::load(dir.path()).unwrap();
        let hits = loaded.search("给导出功能增加开关", 5);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].key, "导出开关");
        assert!(loaded.search("完全无关的词汇", 5).is_empty());
    }

    fn sample_requirement() -> Requirement {
        Requirement {
            id: "req".into(),
            title: "目标".into(),
            raw: "实现超大上下文任务的摘要引用".into(),
            goals: vec!["实现超大上下文任务".into()],
            non_goals: vec![],
            constraints: vec!["不得跳过验证".into()],
            acceptance: vec![AcceptanceCriterion {
                id: "ac-1".into(),
                text: "提示词受预算约束".into(),
                verified: false,
                evidence: vec![],
            }],
            clarifications: vec![],
            expert_reviews: vec![],
            skills: vec![],
            status: RunStatus::ReadyForImplementation,
        }
    }

    fn sample_task() -> WorkTask {
        WorkTask {
            id: "t1".into(),
            title: "实施".into(),
            role: harness_capability::agent_runtime::AgentRole::Coding,
            depends_on: vec![],
            instruction: "实现上下文预算".into(),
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
            permission: Default::default(),
            session_id: None,
            resume_from: None,
        }
    }

    #[test]
    fn render_task_context_respects_budget_and_uses_references() {
        let requirement = sample_requirement();
        let task = sample_task();
        let order = WorkOrder {
            id: "wo".into(),
            requirement_id: "req".into(),
            goal: "g".into(),
            tasks: vec![task.clone()],
            preferred_agents: vec![],
        };
        let big = "压".repeat(4000);
        let context = ContextBundle {
            run_id: "run-budget".into(),
            goal: "g".into(),
            constraints: vec![],
            acceptance: vec![],
            skills: (0..6)
                .map(|i| SkillBinding {
                    skill_id: format!("skill-{i}"),
                    name: format!("技能{i}"),
                    source_path: format!(".harness/skills/{i}.md"),
                    reason: "test".into(),
                    excerpt: format!("{big}{i}"),
                })
                .collect(),
            shared_facts: (0..80)
                .map(|i| SharedFact {
                    key: format!("事实{i}"),
                    value: format!("{big}"),
                    source_task: format!("run-{i}"),
                })
                .collect(),
            handoff_notes: (0..40)
                .map(|i| HandoffNote {
                    from_task: format!("h{i}"),
                    summary: format!("{big}"),
                    artifacts: vec![],
                    changed_files: vec![format!("src/f{i}.rs")],
                })
                .collect(),
            artifacts: (0..200).map(|i| format!("src/a{i}.rs")).collect(),
            mcp_resources: (0..20)
                .map(|i| McpResourceRef {
                    server: "fake".into(),
                    uri: format!("mem://doc/{i}"),
                    name: format!("资源{i}"),
                    mime_type: "text/plain".into(),
                    excerpt: format!("{big}"),
                    chars: 4000,
                })
                .collect(),
        };
        let rendered = render_task_context(&requirement, &order, &context, &task, 2_500);
        // 软上下文受预算约束（允许裁剪说明尾巴）
        assert!(rendered.chars().count() <= 2_500 + 500, "len={}", rendered.chars().count());
        assert!(rendered.contains("上下文已按预算"));
        assert!(rendered.contains("引用"));
        // 至少保留部分正文而不是全部搬运
        assert!(!rendered.contains(&"压".repeat(3000)));
    }

    #[test]
    fn render_task_context_keeps_direct_upstream_first() {
        let requirement = sample_requirement();
        let mut task = sample_task();
        task.depends_on = vec!["t0".into()];
        let upstream = WorkTask {
            id: "t0".into(),
            title: "上游".into(),
            role: harness_capability::agent_runtime::AgentRole::Coding,
            depends_on: vec![],
            instruction: "u".into(),
            expected_output: "e".into(),
            state: TaskState::Done,
            assignee: Some("codex".into()),
            attempts: 1,
            summary: Some("上游已完成关键实现".into()),
            artifacts: vec![],
            changed_files: vec!["src/core.rs".into()],
            error: None,
            started_ms: None,
            finished_ms: None,
            permission: Default::default(),
            session_id: None,
            resume_from: None,
        };
        let order = WorkOrder {
            id: "wo".into(),
            requirement_id: "req".into(),
            goal: "g".into(),
            tasks: vec![upstream, task.clone()],
            preferred_agents: vec![],
        };
        let context = ContextBundle {
            run_id: "r".into(),
            goal: "g".into(),
            constraints: vec![],
            acceptance: vec![],
            skills: vec![],
            shared_facts: vec![],
            handoff_notes: vec![HandoffNote {
                from_task: "t0".into(),
                summary: "上游已完成关键实现".into(),
                artifacts: vec![],
                changed_files: vec!["src/core.rs".into()],
            }],
            artifacts: vec![],
            mcp_resources: vec![],
        };
        let rendered = render_task_context(&requirement, &order, &context, &task, 4_000);
        assert!(rendered.contains("## 直接上游交接"));
        assert!(rendered.contains("上游已完成关键实现"));
        assert!(rendered.contains("src/core.rs"));
    }
}
