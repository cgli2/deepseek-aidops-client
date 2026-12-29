//! ADE「尾」：把一次执行收敛成最小化可视审查单元，供人类验收。
//!
//! 验收不以模型自述为准，而是基于工作区真实改动（git 状态/内容哈希差异）、
//! Agent 事件摘要与验收标准核对。

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;

use harness_capability::agent_runtime::AgentRole;

use super::models::*;

const MAX_REVIEW_UNITS: usize = 80;
const MAX_HUNKS_PER_FILE: usize = 10;
const MAX_HUNK_LINES: usize = 120;

#[derive(Debug, Clone)]
struct ParsedHunk {
    header: String,
    old_start: u32,
    new_start: u32,
    lines: Vec<DiffLine>,
    added: usize,
    removed: usize,
    truncated: bool,
}

fn parse_hunk_range(token: &str, sign: char) -> u32 {
    token
        .strip_prefix(sign)
        .and_then(|rest| rest.split(',').next())
        .and_then(|value| value.parse::<u32>().ok())
        .unwrap_or(0)
}

/// 解析 unified diff 为 hunk 列表（用于生成 hunk 级最小审查单元）。
fn parse_diff_hunks(diff: &str) -> Vec<ParsedHunk> {
    let mut hunks: Vec<ParsedHunk> = Vec::new();
    let mut current: Option<ParsedHunk> = None;
    for line in diff.lines() {
        if line.starts_with("@@") {
            if let Some(hunk) = current.take() {
                hunks.push(hunk);
            }
            let mut old_start = 0;
            let mut new_start = 0;
            for token in line.split_whitespace() {
                if token.starts_with('-') {
                    old_start = parse_hunk_range(token, '-');
                } else if token.starts_with('+') {
                    new_start = parse_hunk_range(token, '+');
                }
            }
            current = Some(ParsedHunk {
                header: line.to_string(),
                old_start,
                new_start,
                lines: Vec::new(),
                added: 0,
                removed: 0,
                truncated: false,
            });
            continue;
        }
        let Some(hunk) = current.as_mut() else {
            continue;
        };
        if line.starts_with("diff --git ") || line.starts_with("index ") {
            if let Some(done) = current.take() {
                hunks.push(done);
            }
            continue;
        }
        if line.starts_with('\\') {
            continue;
        }
        let (kind, text) = if let Some(rest) = line.strip_prefix('+') {
            (DiffLineKind::Added, rest)
        } else if let Some(rest) = line.strip_prefix('-') {
            (DiffLineKind::Removed, rest)
        } else if let Some(rest) = line.strip_prefix(' ') {
            (DiffLineKind::Context, rest)
        } else if line.is_empty() {
            (DiffLineKind::Context, "")
        } else {
            continue;
        };
        match kind {
            DiffLineKind::Added => hunk.added += 1,
            DiffLineKind::Removed => hunk.removed += 1,
            DiffLineKind::Context => {}
        }
        if hunk.lines.len() < MAX_HUNK_LINES {
            hunk.lines.push(DiffLine {
                kind,
                text: text.to_string(),
            });
        } else {
            hunk.truncated = true;
        }
    }
    if let Some(hunk) = current.take() {
        hunks.push(hunk);
    }
    hunks
}

fn synthetic_new_file_hunk(file: &str, content: &str) -> ReviewHunk {
    let all_lines: Vec<&str> = content.lines().collect();
    let total = all_lines.len();
    let truncated = total > MAX_HUNK_LINES;
    let lines: Vec<DiffLine> = all_lines
        .iter()
        .take(MAX_HUNK_LINES)
        .map(|line| DiffLine {
            kind: DiffLineKind::Added,
            text: (*line).to_string(),
        })
        .collect();
    ReviewHunk {
        file: file.to_string(),
        header: format!("@@ -0,0 +1,{total} @@"),
        old_start: 0,
        new_start: 1,
        lines,
        truncated,
    }
}

fn render_hunk_text(hunk: &ReviewHunk) -> String {
    let mut out = String::new();
    out.push_str(&hunk.header);
    out.push('\n');
    for line in &hunk.lines {
        let prefix = match line.kind {
            DiffLineKind::Added => '+',
            DiffLineKind::Removed => '-',
            DiffLineKind::Context => ' ',
        };
        out.push(prefix);
        out.push_str(&line.text);
        out.push('\n');
    }
    if hunk.truncated {
        out.push_str("…（hunk 行数过多，已截断，完整 diff 见 trace 与 git diff）\n");
    }
    out
}

fn is_ignored_change_path(path: &str) -> bool {
    const IGNORED_PREFIXES: [&str; 8] = [
        ".harness/",
        ".harness-memory/",
        "target/",
        "__pycache__/",
        ".pytest_cache/",
        ".mypy_cache/",
        ".ruff_cache/",
        "node_modules/",
    ];
    IGNORED_PREFIXES.iter().any(|prefix| path.starts_with(prefix))
}

/// 当前工作区变更指纹：路径 → 内容哈希（仅 git 可见的改动，忽略编排自身目录与缓存产物）。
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
            if is_ignored_change_path(path) {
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
    const SKIP_DIRS: [&str; 11] = [
        ".harness",
        ".harness-memory",
        ".git",
        "target",
        "node_modules",
        "dist",
        "ab-runs",
        "__pycache__",
        ".pytest_cache",
        ".mypy_cache",
        ".ruff_cache",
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
            if is_ignored_change_path(&rel) {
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

fn git_diff_raw(workspace: &Path, file: &str) -> Option<String> {
    let path = if file.ends_with('/') {
        file.trim_end_matches('/')
    } else {
        file
    };
    let diff = run_git(workspace, &["diff", "HEAD", "--no-color", "--", path])?;
    let trimmed = diff.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(diff)
    }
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
    let mut overflow_units = 0usize;
    for (file, agent, task_id) in &all_changed {
        let evidence: Vec<String> = work_order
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
        // 优先按 diff hunk 切分最小审查单元；无 hunk 时回退文件级。
        let mut hunks: Vec<ReviewHunk> = Vec::new();
        if let Some(raw_diff) = git_diff_raw(workspace, file) {
            for parsed in parse_diff_hunks(&raw_diff) {
                hunks.push(ReviewHunk {
                    file: file.clone(),
                    header: parsed.header,
                    old_start: parsed.old_start,
                    new_start: parsed.new_start,
                    lines: parsed.lines,
                    truncated: parsed.truncated,
                });
            }
        }
        if hunks.is_empty() {
            let path = if file.ends_with('/') {
                file.trim_end_matches('/')
            } else {
                file
            };
            if let Ok(content) = std::fs::read_to_string(workspace.join(path)) {
                if !content.trim().is_empty() {
                    hunks.push(synthetic_new_file_hunk(file, &content));
                }
            }
        }
        if hunks.is_empty() {
            let diff = git_diff_excerpt(workspace, file, 2600);
            let risk = classify_file_risk(file, &diff);
            if units.len() >= MAX_REVIEW_UNITS {
                overflow_units += 1;
                continue;
            }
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
            continue;
        }
        let total_hunks = hunks.len();
        for (index, hunk) in hunks.into_iter().take(MAX_HUNKS_PER_FILE).enumerate() {
            if units.len() >= MAX_REVIEW_UNITS {
                overflow_units += 1;
                continue;
            }
            let hunk_text = render_hunk_text(&hunk);
            let risk = classify_file_risk(file, &hunk_text);
            let mut unit = make_unit(
                &mut unit_idx,
                format!("文件改动：{file} · Hunk #{}（{}）", index + 1, hunk.header),
                ReviewUnitKind::FileDiff,
                truncate(&hunk_text, 2400),
                vec![file.clone()],
                evidence.clone(),
                risk,
                agent.clone(),
                task_id.clone(),
            );
            unit.hunk = Some(hunk);
            units.push(unit);
        }
        if total_hunks > MAX_HUNKS_PER_FILE {
            if units.len() >= MAX_REVIEW_UNITS {
                overflow_units += 1;
            } else {
                units.push(make_unit(
                    &mut unit_idx,
                    format!(
                        "文件改动：{file} · 其余 {} 个 hunk 聚合",
                        total_hunks - MAX_HUNKS_PER_FILE
                    ),
                    ReviewUnitKind::Summary,
                    format!(
                        "该文件共有 {total_hunks} 个 hunk，前 {MAX_HUNKS_PER_FILE} 个已逐 hunk 展示，其余通过 git diff 与执行痕迹查看。"
                    ),
                    vec![file.clone()],
                    evidence,
                    classify_file_risk(file, ""),
                    agent.clone(),
                    task_id.clone(),
                ));
            }
        }
    }
    if overflow_units > 0 {
        units.push(make_unit(
            &mut unit_idx,
            format!("其余审查单元已聚合（{overflow_units} 个）"),
            ReviewUnitKind::Summary,
            "审查单元数量超过上限，已折叠其余 hunk/文件；请通过完整 diff 与执行痕迹查看。".into(),
            vec![],
            vec![],
            RiskLevel::Medium,
            None,
            None,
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
        hunk: None,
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
    #[test]
    fn ignored_change_paths_exclude_caches_and_runtime_dirs() {
        assert!(is_ignored_change_path(".harness/ade/runs/x/run.json"));
        assert!(is_ignored_change_path(".harness-memory/skills/sp-plan.json"));
        assert!(is_ignored_change_path("__pycache__/calculator.cpython-311.pyc"));
        assert!(is_ignored_change_path(".pytest_cache/v/cache/lastfailed"));
        assert!(is_ignored_change_path("target/debug/x"));
        assert!(!is_ignored_change_path("calculator.py"));
        assert!(!is_ignored_change_path("src/main.rs"));
    }

    #[test]
    fn parse_diff_hunks_splits_headers_and_lines() {
        let diff = "diff --git a/a.txt b/a.txt\nindex 111..222 100644\n--- a/a.txt\n+++ b/a.txt\n@@ -1,3 +1,3 @@\n line1\n-old\n+new\n line3\n@@ -10,2 +10,2 @@\n line10\n-old10\n+new10\n";
        let hunks = parse_diff_hunks(diff);
        assert_eq!(hunks.len(), 2);
        assert_eq!(hunks[0].old_start, 1);
        assert_eq!(hunks[0].new_start, 1);
        assert_eq!(hunks[0].lines.len(), 4);
        assert!(hunks[0]
            .lines
            .iter()
            .any(|line| line.kind == DiffLineKind::Added && line.text == "new"));
        assert_eq!(hunks[1].old_start, 10);
    }

    #[test]
    fn new_file_hunk_is_added_lines() {
        let hunk = synthetic_new_file_hunk("src/new.rs", "pub fn a() {}\npub fn b() {}\n");
        assert_eq!(hunk.old_start, 0);
        assert_eq!(hunk.new_start, 1);
        assert_eq!(hunk.lines.len(), 2);
        assert!(hunk
            .lines
            .iter()
            .all(|line| line.kind == DiffLineKind::Added));
        assert!(hunk.header.contains("+1,2"));
    }

}
