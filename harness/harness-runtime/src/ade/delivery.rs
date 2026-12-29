//! ADE「尾」：把一次执行收敛成最小化可视审查单元，供人类验收。
//!
//! 验收不以模型自述为准，而是基于工作区真实改动（git 状态/内容哈希差异）、
//! Agent 事件摘要与验收标准核对。

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;

use harness_capability::agent_runtime::AgentRole;

use super::models::*;

/// 当前工作区变更指纹：路径 → 内容哈希（仅 git 可见的改动，忽略编排自身目录）。
/// 非 git 工作区退化为有界目录扫描，保证无 git 时也能核算真实改动。
pub fn snapshot_changes(workspace: &Path) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    if let Some(status) = run_git(workspace, &["status", "--porcelain", "--untracked-files=all"]) {
        for line in status.lines() {
            if line.len() < 4 {
                continue;
            }
            let path_part = line[3..].trim();
            let path = if let Some((_, new)) = path_part.split_once(" -> ") {
                new.trim()
            } else {
                path_part
            };
            let path = path.trim_matches('"');
            if path.starts_with(ADE_DIR_REL) || path.starts_with("target/") {
                continue;
            }
            let full = workspace.join(path);
            if full.is_file() {
                if let Ok(bytes) = std::fs::read(&full) {
                    out.insert(path.to_string(), blake3::hash(&bytes).to_hex().to_string());
                }
            } else if full.is_dir() {
                out.insert(format!("{path}/"), "dir".into());
            }
        }
        return out;
    }
    let mut count = 0usize;
    walk_snapshot(workspace, workspace, &mut out, &mut count, 0);
    out
}

fn walk_snapshot(
    root: &Path,
    dir: &Path,
    out: &mut BTreeMap<String, String>,
    count: &mut usize,
    depth: usize,
) {
    const SKIP_DIRS: [&str; 7] = [
        ".harness",
        ".harness-memory",
        ".git",
        "target",
        "node_modules",
        "dist",
        "ab-runs",
    ];
    if depth > 12 || *count >= 4000 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if *count >= 4000 {
            break;
        }
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if path.is_dir() {
            if SKIP_DIRS.iter().any(|skip| name == *skip) {
                continue;
            }
            walk_snapshot(root, &path, out, count, depth + 1);
        } else if path.is_file() {
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.len() > 2 * 1024 * 1024 {
                continue;
            }
            let rel = match path.strip_prefix(root) {
                Ok(rel) => rel.to_string_lossy().replace('\\', "/"),
                Err(_) => continue,
            };
            if rel.starts_with(ADE_DIR_REL) {
                continue;
            }
            if let Ok(bytes) = std::fs::read(&path) {
                *count += 1;
                out.insert(rel, blake3::hash(&bytes).to_hex().to_string());
            }
        }
    }
}

/// 两次指纹之间新增或内容变化的文件。
pub fn changed_between(before: &BTreeMap<String, String>, after: &BTreeMap<String, String>) -> Vec<String> {
    after
        .iter()
        .filter(|(path, hash)| before.get(*path).map(|old| old != *hash).unwrap_or(true))
        .map(|(path, _)| path.clone())
        .collect()
}

pub fn git_diff_excerpt(workspace: &Path, file: &str, max_chars: usize) -> String {
    let path = if file.ends_with('/') {
        file.trim_end_matches('/')
    } else {
        file
    };
    if let Some(diff) = run_git(workspace, &["diff", "HEAD", "--no-color", "--", path]) {
        let trimmed = diff.trim();
        if !trimmed.is_empty() {
            return truncate(trimmed, max_chars);
        }
    }
    if let Ok(content) = std::fs::read_to_string(workspace.join(path)) {
        return format!("（新文件或未纳入 git 的改动）\n{}", truncate(content.trim(), max_chars));
    }
    "（无法读取改动内容）".into()
}

pub fn build_delivery(
    workspace: &Path,
    run_id: &str,
    requirement: &Requirement,
    work_order: &WorkOrder,
) -> DeliveryPackage {
    let mut units: Vec<ReviewUnit> = Vec::new();
    let mut all_changed: Vec<(String, Option<String>, Option<String>)> = Vec::new();
    for task in &work_order.tasks {
        for file in &task.changed_files {
            if all_changed.iter().any(|(f, _, _)| f == file) {
                continue;
            }
            all_changed.push((
                file.clone(),
                task.assignee.clone(),
                Some(task.id.clone()),
            ));
        }
    }
    all_changed.sort_by(|a, b| a.0.cmp(&b.0));

    let mut unit_idx = 0usize;
    for (file, agent, task_id) in &all_changed {
        if unit_idx >= 60 {
            units.push(make_unit(
                &mut unit_idx,
                format!("其余改动文件（{} 个）", all_changed.len() - 60),
                ReviewUnitKind::Summary,
                "改动文件数量较多，已折叠其余文件；请通过执行痕迹查看完整清单。".into(),
                all_changed[60..].iter().map(|(f, _, _)| f.clone()).collect(),
                vec![],
                RiskLevel::Medium,
                None,
                None,
            ));
            break;
        }
        let diff = git_diff_excerpt(workspace, file, 2600);
        let risk = classify_file_risk(file, &diff);
        let evidence = work_order
            .tasks
            .iter()
            .filter(|t| t.changed_files.iter().any(|f| f == file))
            .filter_map(|t| {
                t.summary
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .map(|s| format!("任务 {}（{}）：{}", t.id, t.role.label(), truncate(s.trim(), 240)))
            })
            .collect();
        units.push(make_unit(
            &mut unit_idx,
            format!("文件改动：{file}"),
            ReviewUnitKind::FileDiff,
            diff,
            vec![file.clone()],
            evidence,
            risk,
            agent.clone(),
            task_id.clone(),
        ));
    }

    // 验收标准核对：聚合测试/集成任务的真实摘要作为证据。
    let test_tasks: Vec<&WorkTask> = work_order
        .tasks
        .iter()
        .filter(|t| matches!(t.role, AgentRole::Testing | AgentRole::Integration))
        .collect();
    let test_evidence: Vec<String> = test_tasks
        .iter()
        .filter_map(|t| {
            t.summary
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .map(|s| format!("[{} · {}] {}", t.id, t.role.label(), truncate(s.trim(), 400)))
        })
        .collect();
    let acceptance_lines: Vec<String> = requirement
        .acceptance
        .iter()
        .map(|criterion| {
            let matched = test_evidence.iter().any(|evidence| {
                let lower = evidence.to_lowercase();
                criterion
                    .text
                    .split_whitespace()
                    .filter(|w| w.chars().count() >= 2)
                    .any(|word| lower.contains(&word.to_lowercase()))
            });
            format!(
                "- {} {}（{}）",
                criterion.id,
                criterion.text,
                if matched { "已找到相关验证证据" } else { "待人工确认" }
            )
        })
        .collect();
    units.push(make_unit(
        &mut unit_idx,
        format!("验收标准核对（{} 项）", requirement.acceptance.len()),
        ReviewUnitKind::AcceptanceCheck,
        acceptance_lines.join("\n"),
        vec![],
        test_evidence.clone(),
        RiskLevel::Low,
        None,
        None,
    ));

    let failed_tasks: Vec<String> = work_order
        .tasks
        .iter()
        .filter(|t| matches!(t.state, TaskState::Failed | TaskState::Skipped))
        .map(|t| format!("{}（{}）", t.id, t.error.clone().unwrap_or_else(|| "未完成".into())))
        .collect();
    let retried = work_order.tasks.iter().any(|t| t.attempts > 1);
    let review_concerns: Vec<String> = requirement
        .expert_reviews
        .iter()
        .filter(|r| r.verdict != ReviewVerdict::Pass)
        .map(|r| format!("{}：{}", r.dimension, r.note))
        .collect();
    // 只有阻断级评审结论进入风险单元；非阻断提示展示在交付摘要中，避免噪声。
    let blocking_concerns: Vec<String> = requirement
        .expert_reviews
        .iter()
        .filter(|r| r.verdict == ReviewVerdict::Block)
        .map(|r| format!("{}：{}", r.dimension, r.note))
        .collect();
    let open_questions: Vec<String> = requirement
        .expert_reviews
        .iter()
        .filter(|r| {
            r.verdict == ReviewVerdict::Block
                && (r.dimension.starts_with("需求完整性") || r.dimension.starts_with("验收可测性"))
        })
        .map(|r| format!("{}：{}", r.dimension, r.note))
        .collect();
    if !failed_tasks.is_empty() || retried || !blocking_concerns.is_empty() {
        let mut lines = Vec::new();
        if !failed_tasks.is_empty() {
            lines.push(format!("未完成任务：{}", failed_tasks.join("；")));
        }
        if retried {
            lines.push("存在重试后的任务，请关注重试期间是否引入额外改动".into());
        }
        for concern in &blocking_concerns {
            lines.push(format!("头部评审阻断：{concern}"));
        }
        units.push(make_unit(
            &mut unit_idx,
            "风险与未完成项".into(),
            ReviewUnitKind::Risk,
            lines.join("\n"),
            vec![],
            vec![],
            if !failed_tasks.is_empty() {
                RiskLevel::High
            } else {
                RiskLevel::Medium
            },
            None,
            None,
        ));
    }

    let mut overview = String::new();
    overview.push_str(&format!("目标：{}\n", requirement.raw.lines().next().unwrap_or("").trim()));
    overview.push_str(&format!(
        "任务执行：{} 个任务，完成 {}，失败 {}，跳过 {}\n",
        work_order.tasks.len(),
        work_order.tasks.iter().filter(|t| t.state == TaskState::Done).count(),
        work_order.tasks.iter().filter(|t| t.state == TaskState::Failed).count(),
        work_order.tasks.iter().filter(|t| t.state == TaskState::Skipped).count(),
    ));
    for task in &work_order.tasks {
        overview.push_str(&format!(
            "- {}《{}》{} · {} · {}\n",
            task.id,
            task.title,
            task.role.label(),
            task.assignee.as_deref().unwrap_or("未分配"),
            task.state.label()
        ));
        if let Some(summary) = task.summary.as_deref().filter(|s| !s.trim().is_empty()) {
            overview.push_str(&format!("  摘要：{}\n", truncate(summary.trim(), 300)));
        }
    }
    if !test_evidence.is_empty() {
        overview.push_str(&format!("验证证据：{} 条\n", test_evidence.len()));
    }
    if !review_concerns.is_empty() {
        overview.push_str("评审提示：\n");
        for concern in &review_concerns {
            overview.push_str(&format!("- {concern}\n"));
        }
    }
    units.push(make_unit(
        &mut unit_idx,
        "交付摘要".into(),
        ReviewUnitKind::Summary,
        overview,
        vec![],
        vec![],
        if failed_tasks.is_empty() {
            RiskLevel::Low
        } else {
            RiskLevel::High
        },
        None,
        None,
    ));

    DeliveryPackage {
        run_id: run_id.to_string(),
        summary: format!(
            "{} 个审查单元（{} 个文件改动），待人工验收",
            units.len(),
            all_changed.len()
        ),
        units,
        acceptance: requirement.acceptance.clone(),
        test_evidence,
        open_questions,
        failed_tasks,
        generated_ms: now_ms(),
    }
}

/// 应用审阅决策并推进运行状态。
pub fn decide_unit(run: &mut AdeRun, unit_id: &str, decision: ReviewDecision) -> bool {
    let Some(package) = run.delivery.as_mut() else {
        return false;
    };
    let Some(unit) = package.units.iter_mut().find(|u| u.id == unit_id) else {
        return false;
    };
    unit.decision = decision;
    run.updated_ms = now_ms();
    run.status = if package.rejected_units().is_empty() {
        if package.all_approved() {
            RunStatus::Completed
        } else {
            RunStatus::WaitingReview
        }
    } else {
        RunStatus::ChangesRequested
    };
    true
}

fn make_unit(
    idx: &mut usize,
    title: String,
    kind: ReviewUnitKind,
    summary: String,
    files: Vec<String>,
    evidence: Vec<String>,
    risk: RiskLevel,
    agent: Option<String>,
    task_id: Option<String>,
) -> ReviewUnit {
    *idx += 1;
    ReviewUnit {
        id: format!("unit-{idx:03}"),
        title,
        kind,
        summary: truncate(&summary, 3200),
        files,
        evidence,
        risk,
        agent,
        task_id,
        decision: ReviewDecision::Pending,
    }
}

fn classify_file_risk(file: &str, diff: &str) -> RiskLevel {
    let lower = file.to_lowercase();
    let lines = diff.lines().count();
    let sensitive = [
        "auth", "security", "secret", "token", "password", "payment", "migration", ".sql", "deploy",
        "dockerfile", "jenkins", "ci/", ".github",
    ];
    if sensitive.iter().any(|kw| lower.contains(kw)) {
        return RiskLevel::High;
    }
    if lines > 260 || lower.ends_with(".lock") || lower.contains("config") {
        return RiskLevel::Medium;
    }
    if lower.ends_with(".md") || lower.contains("test") || lower.contains("docs/") {
        return RiskLevel::Low;
    }
    if lines > 80 {
        return RiskLevel::Medium;
    }
    RiskLevel::Low
}

fn run_git(workspace: &Path, args: &[&str]) -> Option<String> {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(workspace).args(args);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let output = cmd.output().ok()?;
    if !output.status.success() && output.stdout.is_empty() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).to_string())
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ade::head::create_requirement;
    use crate::ade::head::answer_all_with_defaults;
    use harness_capability::agent_runtime::AgentRole;

    fn sample_tasks() -> WorkOrder {
        WorkOrder {
            id: "wo-1".into(),
            requirement_id: "req-1".into(),
            goal: "demo".into(),
            tasks: vec![
                WorkTask {
                    id: "t1".into(),
                    title: "实施".into(),
                    role: AgentRole::Coding,
                    depends_on: vec![],
                    instruction: "改代码".into(),
                    expected_output: "完成".into(),
                    state: TaskState::Done,
                    assignee: Some("codex".into()),
                    attempts: 1,
                    summary: Some("已实现导出按钮".into()),
                    artifacts: vec![],
                    changed_files: vec!["src/export.rs".into()],
                    error: None,
                    started_ms: None,
                    finished_ms: None,
                    permission: harness_capability::agent_runtime::AgentPermissionPolicy::default(),
                    session_id: None,
                    resume_from: None,
                },
                WorkTask {
                    id: "t2".into(),
                    title: "测试".into(),
                    role: AgentRole::Testing,
                    depends_on: vec!["t1".into()],
                    instruction: "跑测试".into(),
                    expected_output: "通过".into(),
                    state: TaskState::Done,
                    assignee: Some("qoder".into()),
                    attempts: 1,
                    summary: Some("cargo test 全部通过，覆盖导出按钮".into()),
                    artifacts: vec![],
                    changed_files: vec![],
                    error: None,
                    started_ms: None,
                    finished_ms: None,
                    permission: harness_capability::agent_runtime::AgentPermissionPolicy::default(),
                    session_id: None,
                    resume_from: None,
                },
            ],
            preferred_agents: vec![],
        }
    }

    #[test]
    fn delivery_builds_review_units_from_changes() {
        let dir = tempfile::tempdir().unwrap();
        let mut req = create_requirement(
            "## 目标\n增加导出按钮\n## 验收标准\n- 导出按钮可点击\n- 导出文件正确\n## 约束\n- 不改无关页面",
            dir.path(),
        );
        answer_all_with_defaults(&mut req);
        let order = sample_tasks();
        let pkg = build_delivery(dir.path(), "run-1", &req, &order);
        assert!(pkg
            .units
            .iter()
            .any(|u| u.kind == ReviewUnitKind::FileDiff && u.files == vec!["src/export.rs"]));
        assert!(pkg
            .units
            .iter()
            .any(|u| u.kind == ReviewUnitKind::AcceptanceCheck));
        assert!(pkg.units.iter().any(|u| u.kind == ReviewUnitKind::Summary));
        // 任务全部成功、评审无阻断/关注时不应出现风险单元
        assert!(!pkg.units.iter().any(|u| u.kind == ReviewUnitKind::Risk));
        assert_eq!(pkg.units.iter().filter(|u| u.decision.is_pending()).count(), pkg.units.len());
    }

    #[test]
    fn failed_task_surfaces_risk_unit() {
        let dir = tempfile::tempdir().unwrap();
        let mut req = create_requirement(
            "## 目标\n增加导出按钮\n## 验收标准\n- 导出按钮可点击\n- 导出文件正确\n## 约束\n- 不改无关页面",
            dir.path(),
        );
        answer_all_with_defaults(&mut req);
        let mut order = sample_tasks();
        order.tasks[1].state = TaskState::Failed;
        order.tasks[1].error = Some("超时".into());
        let pkg = build_delivery(dir.path(), "run-1", &req, &order);
        let risk = pkg
            .units
            .iter()
            .find(|u| u.kind == ReviewUnitKind::Risk)
            .expect("risk unit");
        assert_eq!(risk.risk, RiskLevel::High);
        assert!(!pkg.failed_tasks.is_empty());
    }

    #[test]
    fn review_decisions_drive_run_status() {
        let dir = tempfile::tempdir().unwrap();
        let mut req = create_requirement(
            "## 目标\n增加导出按钮\n## 验收标准\n- 导出按钮可点击\n- 导出文件正确\n## 约束\n- 不改无关页面",
            dir.path(),
        );
        answer_all_with_defaults(&mut req);
        let order = sample_tasks();
        let pkg = build_delivery(dir.path(), "run-1", &req, &order);
        let mut run = AdeRun {
            run_id: "run-1".into(),
            title: req.title.clone(),
            status: RunStatus::WaitingReview,
            created_ms: now_ms(),
            updated_ms: now_ms(),
            requirement: req,
            work_order: order,
            delivery: Some(pkg.clone()),
            merge_gate: None,
        };
        let first = pkg.units[0].id.clone();
        assert!(decide_unit(
            &mut run,
            &first,
            ReviewDecision::Rejected {
                reason: "不符合预期".into(),
                decided_ms: now_ms()
            }
        ));
        assert_eq!(run.status, RunStatus::ChangesRequested);
        for unit in &pkg.units {
            decide_unit(
                &mut run,
                &unit.id,
                ReviewDecision::Approved {
                    note: String::new(),
                    decided_ms: now_ms(),
                },
            );
        }
        assert_eq!(run.status, RunStatus::Completed);
    }
}
