//! 并行写入隔离（git worktree）与合并门禁。
//!
//! 多个独立写任务并行时，每个任务在独立 worktree + 分支上执行；完成后把改动打包成
//! 补丁，依次通过合并门禁后才落到主工作区：
//! 1. 基线漂移检查（主工作区 HEAD 未被移动）；
//! 2. 写集冲突检查（不同任务修改同一路径直接拒绝）；
//! 3. 补丁应用（任一失败则回滚已应用补丁）；
//! 4. 合并门禁命令（`HARNESS_ADE_MERGE_GATE_CMD`，多条用 `;;` 分隔）；
//! 5. 评测语料门禁（`.harness/eval/corpus.json`，见 `ade::eval`）。
//!
//! 门禁失败时主工作区保持原状，任务标记失败并保留隔离 worktree 便于排查。

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

use serde::{Deserialize, Serialize};

use super::eval::{load_corpus, run_corpus, run_shell_command, EvalReport, EvalRunOptions};
use super::models::now_ms;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IsolatedWorktree {
    pub task_id: String,
    pub branch: String,
    pub path: String,
    pub base_commit: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateIssue {
    /// overlap / drift / missing_patch / apply_conflict / gate_command_failed / eval_failed / revert_failed
    pub kind: String,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateCommandOutcome {
    pub command: String,
    pub ok: bool,
    pub exit_code: Option<i32>,
    pub output_tail: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct MergeGateReport {
    pub ok: bool,
    pub base_commit: String,
    pub isolated_tasks: usize,
    pub merged_tasks: Vec<String>,
    pub issues: Vec<GateIssue>,
    pub gate_commands: Vec<GateCommandOutcome>,
    pub eval: Option<EvalReport>,
    pub ran_ms: u64,
}

impl MergeGateReport {
    pub fn failure_summary(&self) -> String {
        if self.issues.is_empty() {
            return "合并门禁未通过".into();
        }
        let details: Vec<String> = self
            .issues
            .iter()
            .map(|issue| format!("{}: {}", issue.kind, issue.detail))
            .collect();
        format!("合并门禁失败：{}", details.join("；"))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergePatch {
    pub task_id: String,
    pub patch_path: PathBuf,
    pub changed_files: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeChange {
    pub changed_files: Vec<String>,
    pub patch: Option<String>,
}

fn git_cmd(cwd: &Path, args: &[&str]) -> std::result::Result<std::process::Output, String> {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(cwd).args(args);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    cmd.stdin(Stdio::null())
        .output()
        .map_err(|e| format!("执行 git 失败: {e}"))
}

fn git_stdout(cwd: &Path, args: &[&str]) -> Option<String> {
    let output = git_cmd(cwd, args).ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// 保留原始换行/尾随空格的 stdout（补丁内容需要精确字节，不能 trim）。
fn git_stdout_raw(cwd: &Path, args: &[&str]) -> Option<String> {
    let output = git_cmd(cwd, args).ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).to_string())
}

pub fn git_available() -> bool {
    Command::new("git")
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

/// 仅当工作区本身是 git 仓库根目录时才启用 worktree 隔离（子目录/非 git 仓库回退串行）。
pub fn is_git_workspace(workspace: &Path) -> bool {
    if !git_available() {
        return false;
    }
    let inside = git_stdout(workspace, &["rev-parse", "--is-inside-work-tree"])
        .map(|v| v == "true")
        .unwrap_or(false);
    if !inside {
        return false;
    }
    let Some(toplevel) = git_stdout(workspace, &["rev-parse", "--show-toplevel"]) else {
        return false;
    };
    match (fs::canonicalize(&toplevel), fs::canonicalize(workspace)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

pub fn head_commit(workspace: &Path) -> Option<String> {
    git_stdout(workspace, &["rev-parse", "HEAD"]).filter(|value| !value.is_empty())
}

/// 主工作区是否存在已跟踪文件的未提交改动（worktree 基于 HEAD，会缺失这些改动，故需回退串行）。
pub fn tracked_clean(workspace: &Path) -> bool {
    git_stdout(workspace, &["status", "--porcelain", "--untracked-files=no"])
        .map(|out| out.trim().is_empty())
        .unwrap_or(false)
}

fn sanitize_segment(raw: &str) -> String {
    let mut out = String::new();
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            out.push(ch);
        } else {
            out.push('-');
        }
    }
    let trimmed = out.trim_matches('-').to_string();
    if trimmed.is_empty() {
        "task".into()
    } else {
        trimmed
    }
}

fn branch_exists(workspace: &Path, branch: &str) -> bool {
    git_cmd(
        workspace,
        &["rev-parse", "--verify", "--quiet", &format!("refs/heads/{branch}")],
    )
    .map(|output| output.status.success())
    .unwrap_or(false)
}

pub fn worktree_root(workspace: &Path, run_id: &str) -> PathBuf {
    workspace
        .join(".harness")
        .join("ade")
        .join("worktrees")
        .join(sanitize_segment(run_id))
}

/// 为写任务创建独立 worktree + 分支。
pub fn create_worktree(
    workspace: &Path,
    run_id: &str,
    task_id: &str,
) -> std::result::Result<IsolatedWorktree, String> {
    let base_commit = head_commit(workspace).ok_or_else(|| "无法读取主工作区 HEAD".to_string())?;
    let path = worktree_root(workspace, run_id).join(sanitize_segment(task_id));
    if path.exists() {
        let _ = fs::remove_dir_all(&path);
    }
    let _ = git_cmd(workspace, &["worktree", "prune"]);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("创建工作区目录失败: {e}"))?;
    }
    let mut branch = format!(
        "ade/{}/{}",
        sanitize_segment(run_id),
        sanitize_segment(task_id)
    );
    if branch_exists(workspace, &branch) {
        branch = format!("{branch}-{}", now_ms());
    }
    let path_string = path.to_string_lossy().to_string();
    let output = git_cmd(
        workspace,
        &[
            "worktree",
            "add",
            "-b",
            &branch,
            &path_string,
            &base_commit,
        ],
    )?;
    if !output.status.success() {
        return Err(format!(
            "git worktree add 失败: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(IsolatedWorktree {
        task_id: task_id.to_string(),
        branch,
        path: path_string,
        base_commit,
    })
}

/// 在 worktree 内暂存全部改动，生成相对基线的完整二进制补丁并列出改动文件。
pub fn capture_worktree_change(
    worktree: &IsolatedWorktree,
) -> std::result::Result<WorktreeChange, String> {
    let path = Path::new(&worktree.path);
    let add = git_cmd(path, &["add", "-A"])?;
    if !add.status.success() {
        return Err(format!(
            "worktree git add 失败: {}",
            String::from_utf8_lossy(&add.stderr).trim()
        ));
    }
    let status = git_stdout(path, &["status", "--porcelain"]).unwrap_or_default();
    let changed_files = parse_status_paths(&status);
    let patch = git_stdout_raw(path, &["diff", "--cached", "--binary", &worktree.base_commit])
        .unwrap_or_default();
    Ok(WorktreeChange {
        changed_files,
        patch: (!patch.trim().is_empty()).then_some(patch),
    })
}

fn parse_status_paths(status: &str) -> Vec<String> {
    let mut paths = Vec::new();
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
        if path.is_empty() || path.starts_with(".harness/") || path.starts_with("target/") {
            continue;
        }
        if !paths.contains(&path.to_string()) {
            paths.push(path.to_string());
        }
    }
    paths
}

/// 清理 worktree 与临时分支（合并成功或任务未产出补丁时调用）。
pub fn cleanup_worktree(workspace: &Path, worktree: &IsolatedWorktree) {
    let _ = git_cmd(workspace, &["worktree", "remove", "--force", &worktree.path]);
    let path = Path::new(&worktree.path);
    if path.exists() {
        let _ = fs::remove_dir_all(path);
    }
    let _ = git_cmd(workspace, &["branch", "-D", &worktree.branch]);
    let _ = git_cmd(workspace, &["worktree", "prune"]);
}

fn apply_patch(workspace: &Path, patch_path: &Path) -> std::result::Result<(), String> {
    let output = git_cmd(
        workspace,
        &[
            "apply",
            "--whitespace=nowarn",
            &patch_path.to_string_lossy(),
        ],
    )?;
    if output.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_string())
    }
}

fn revert_patch(workspace: &Path, patch_path: &Path) -> std::result::Result<(), String> {
    let output = git_cmd(
        workspace,
        &[
            "apply",
            "-R",
            "--whitespace=nowarn",
            &patch_path.to_string_lossy(),
        ],
    )?;
    if output.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_string())
    }
}

fn revert_all(workspace: &Path, applied: &[&MergePatch], issues: &mut Vec<GateIssue>) {
    for patch in applied.iter().rev() {
        if let Err(error) = revert_patch(workspace, &patch.patch_path) {
            issues.push(GateIssue {
                kind: "revert_failed".into(),
                detail: format!("任务 {} 回滚失败: {error}", patch.task_id),
            });
        }
    }
}

/// 执行合并门禁：只有全部检查通过才把补丁保留在主工作区，否则回滚到合并前状态。
pub async fn run_merge_gate(
    workspace: &Path,
    base_commit: &str,
    patches: &[MergePatch],
    gate_commands: &[String],
    eval_options: &EvalRunOptions,
) -> MergeGateReport {
    let started = Instant::now();
    let mut report = MergeGateReport {
        base_commit: base_commit.to_string(),
        isolated_tasks: patches.len(),
        ..MergeGateReport::default()
    };
    if patches.is_empty() {
        report.ok = true;
        report.ran_ms = started.elapsed().as_millis() as u64;
        return report;
    }

    // 1. 基线漂移：主工作区 HEAD 已变化时拒绝合并（避免把基于旧基线的补丁覆盖到新提交上）。
    match head_commit(workspace) {
        Some(current) if current == base_commit => {}
        Some(current) => {
            report.issues.push(GateIssue {
                kind: "drift".into(),
                detail: format!("主工作区 HEAD 已变化（{} → {}）", base_commit, current),
            });
            report.ran_ms = started.elapsed().as_millis() as u64;
            return report;
        }
        None => {
            report.issues.push(GateIssue {
                kind: "drift".into(),
                detail: "无法读取主工作区 HEAD".into(),
            });
            report.ran_ms = started.elapsed().as_millis() as u64;
            return report;
        }
    }

    // 2. 写集冲突：不同并行任务修改同一路径直接拒绝，避免静默覆盖。
    let mut owners: std::collections::BTreeMap<&str, Vec<&str>> =
        std::collections::BTreeMap::new();
    for patch in patches {
        for file in &patch.changed_files {
            owners.entry(file.as_str()).or_default().push(&patch.task_id);
        }
    }
    for (file, tasks) in &owners {
        if tasks.len() > 1 {
            report.issues.push(GateIssue {
                kind: "overlap".into(),
                detail: format!("路径 `{file}` 被多个并行任务同时修改：{}", tasks.join("、")),
            });
        }
    }
    if !report.issues.is_empty() {
        report.ran_ms = started.elapsed().as_millis() as u64;
        return report;
    }

    // 3. 应用补丁（失败则回滚已应用部分）。
    let mut applied: Vec<&MergePatch> = Vec::new();
    let mut apply_failed = false;
    for patch in patches {
        if !patch.patch_path.is_file() {
            report.issues.push(GateIssue {
                kind: "missing_patch".into(),
                detail: format!("任务 {} 的补丁文件不存在", patch.task_id),
            });
            apply_failed = true;
            break;
        }
        if let Err(error) = apply_patch(workspace, &patch.patch_path) {
            report.issues.push(GateIssue {
                kind: "apply_conflict".into(),
                detail: format!("任务 {} 补丁应用冲突: {error}", patch.task_id),
            });
            apply_failed = true;
            break;
        }
        applied.push(patch);
    }
    if apply_failed {
        revert_all(workspace, &applied, &mut report.issues);
        report.ran_ms = started.elapsed().as_millis() as u64;
        return report;
    }

    // 4. 合并门禁验证命令。
    for command in gate_commands {
        let command = command.trim();
        if command.is_empty() {
            continue;
        }
        let outcome = run_shell_command(command, workspace, 600).await;
        let ok = outcome.exit_code == Some(0);
        report.gate_commands.push(GateCommandOutcome {
            command: command.to_string(),
            ok,
            exit_code: outcome.exit_code,
            output_tail: outcome.output_tail.clone(),
        });
        if !ok {
            report.issues.push(GateIssue {
                kind: "gate_command_failed".into(),
                detail: format!("门禁命令失败（exit={:?}）：{command}", outcome.exit_code),
            });
            revert_all(workspace, &applied, &mut report.issues);
            report.ran_ms = started.elapsed().as_millis() as u64;
            return report;
        }
    }

    // 5. 评测语料门禁。
    match load_corpus(workspace) {
        Ok(corpus) => {
            let has_cases = corpus
                .as_ref()
                .map(|c| !c.enabled_cases().is_empty())
                .unwrap_or(false);
            if corpus.is_some() || eval_options.require_cases {
                let eval = run_corpus(corpus.as_ref(), workspace, eval_options).await;
                if !eval.ok {
                    report.issues.push(GateIssue {
                        kind: "eval_failed".into(),
                        detail: eval
                            .error
                            .clone()
                            .unwrap_or_else(|| eval.summary()),
                    });
                    report.eval = Some(eval);
                    revert_all(workspace, &applied, &mut report.issues);
                    report.ran_ms = started.elapsed().as_millis() as u64;
                    return report;
                }
                report.eval = Some(eval);
            } else if !has_cases && eval_options.require_cases {
                report.issues.push(GateIssue {
                    kind: "eval_failed".into(),
                    detail: "评测语料为空".into(),
                });
                revert_all(workspace, &applied, &mut report.issues);
                report.ran_ms = started.elapsed().as_millis() as u64;
                return report;
            }
        }
        Err(error) => {
            report.issues.push(GateIssue {
                kind: "eval_failed".into(),
                detail: format!("评测语料加载失败: {error}"),
            });
            revert_all(workspace, &applied, &mut report.issues);
            report.ran_ms = started.elapsed().as_millis() as u64;
            return report;
        }
    }

    report.ok = true;
    report.merged_tasks = patches.iter().map(|p| p.task_id.clone()).collect();
    report.ran_ms = started.elapsed().as_millis() as u64;
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ade::eval::{EvalCase, EvalCorpus};

    fn git_ok(cwd: &Path, args: &[&str]) {
        let output = git_cmd(cwd, args).unwrap();
        assert!(
            output.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn init_repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        git_ok(dir.path(), &["init"]);
        fs::write(dir.path().join("base.txt"), "base\n").unwrap();
        git_ok(dir.path(), &["add", "."]);
        git_ok(
            dir.path(),
            &["-c", "user.name=test", "-c", "user.email=test@example.com", "commit", "-m", "init"],
        );
        dir
    }

    fn write_case(script: &str) -> EvalCase {
        EvalCase {
            id: "case".into(),
            title: "case".into(),
            description: String::new(),
            command: script.into(),
            expect_exit_code: 0,
            timeout_secs: 10,
            enabled: true,
            category: String::new(),
            tags: vec![],
        }
    }

    #[test]
    fn worktree_lifecycle_captures_patch_and_cleans_up() {
        if !git_available() {
            return;
        }
        let dir = init_repo();
        let wt = create_worktree(dir.path(), "run-1", "t1").unwrap();
        assert!(Path::new(&wt.path).is_dir());
        fs::write(Path::new(&wt.path).join("new.txt"), "from wt\n").unwrap();
        let change = capture_worktree_change(&wt).unwrap();
        assert_eq!(change.changed_files, vec!["new.txt"]);
        assert!(change
            .patch
            .as_deref()
            .unwrap()
            .contains("from wt"));
        // 主工作区未受影响
        assert!(!dir.path().join("new.txt").exists());
        cleanup_worktree(dir.path(), &wt);
        assert!(!Path::new(&wt.path).exists());
    }

    #[tokio::test]
    async fn merge_gate_merges_disjoint_patches_and_rejects_overlap() {
        if !git_available() {
            return;
        }
        let dir = init_repo();
        let base = head_commit(dir.path()).unwrap();
        let wt1 = create_worktree(dir.path(), "run-1", "t1").unwrap();
        let wt2 = create_worktree(dir.path(), "run-1", "t2").unwrap();
        fs::write(Path::new(&wt1.path).join("a.txt"), "a\n").unwrap();
        fs::write(Path::new(&wt2.path).join("b.txt"), "b\n").unwrap();
        let c1 = capture_worktree_change(&wt1).unwrap();
        let c2 = capture_worktree_change(&wt2).unwrap();
        let p1 = dir.path().join(".harness/patches/t1.patch");
        let p2 = dir.path().join(".harness/patches/t2.patch");
        fs::create_dir_all(p1.parent().unwrap()).unwrap();
        fs::write(&p1, c1.patch.unwrap()).unwrap();
        fs::write(&p2, c2.patch.unwrap()).unwrap();
        let patches = vec![
            MergePatch {
                task_id: "t1".into(),
                patch_path: p1,
                changed_files: c1.changed_files,
            },
            MergePatch {
                task_id: "t2".into(),
                patch_path: p2,
                changed_files: c2.changed_files,
            },
        ];
        let options = EvalRunOptions::default();
        let report = run_merge_gate(dir.path(), &base, &patches, &[], &options).await;
        assert!(report.ok, "{report:?}");
        assert_eq!(report.merged_tasks, vec!["t1", "t2"]);
        assert!(dir.path().join("a.txt").exists());
        assert!(dir.path().join("b.txt").exists());
        cleanup_worktree(dir.path(), &wt1);
        cleanup_worktree(dir.path(), &wt2);

        // 写集冲突：两个任务修改同一文件
        let wt3 = create_worktree(dir.path(), "run-2", "t1").unwrap();
        let wt4 = create_worktree(dir.path(), "run-2", "t2").unwrap();
        fs::write(Path::new(&wt3.path).join("same.txt"), "one\n").unwrap();
        fs::write(Path::new(&wt4.path).join("same.txt"), "two\n").unwrap();
        let c3 = capture_worktree_change(&wt3).unwrap();
        let c4 = capture_worktree_change(&wt4).unwrap();
        let p3 = dir.path().join(".harness/patches/t3.patch");
        let p4 = dir.path().join(".harness/patches/t4.patch");
        fs::write(&p3, c3.patch.unwrap()).unwrap();
        fs::write(&p4, c4.patch.unwrap()).unwrap();
        let base2 = head_commit(dir.path()).unwrap();
        let conflict = vec![
            MergePatch {
                task_id: "t1".into(),
                patch_path: p3,
                changed_files: c3.changed_files,
            },
            MergePatch {
                task_id: "t2".into(),
                patch_path: p4,
                changed_files: c4.changed_files,
            },
        ];
        let report = run_merge_gate(dir.path(), &base2, &conflict, &[], &options).await;
        assert!(!report.ok);
        assert!(report.issues.iter().any(|issue| issue.kind == "overlap"));
        assert!(!dir.path().join("same.txt").exists());
        cleanup_worktree(dir.path(), &wt3);
        cleanup_worktree(dir.path(), &wt4);
    }

    #[tokio::test]
    async fn merge_gate_eval_failure_reverts_applied_patches() {
        if !git_available() {
            return;
        }
        let dir = init_repo();
        let base = head_commit(dir.path()).unwrap();
        let wt = create_worktree(dir.path(), "run-3", "t1").unwrap();
        fs::write(Path::new(&wt.path).join("new.txt"), "content\n").unwrap();
        let change = capture_worktree_change(&wt).unwrap();
        let patch_path = dir.path().join(".harness/patches/t1.patch");
        fs::create_dir_all(patch_path.parent().unwrap()).unwrap();
        fs::write(&patch_path, change.patch.unwrap()).unwrap();
        // 必败评测语料
        let corpus = EvalCorpus {
            version: 1,
            description: String::new(),
            cases: vec![write_case(if cfg!(windows) { "exit /b 1" } else { "exit 1" })],
        };
        super::super::eval::save_corpus(dir.path(), &corpus).unwrap();
        let patches = vec![MergePatch {
            task_id: "t1".into(),
            patch_path,
            changed_files: change.changed_files,
        }];
        let report = run_merge_gate(
            dir.path(),
            &base,
            &patches,
            &[],
            &EvalRunOptions::default(),
        )
        .await;
        assert!(!report.ok);
        assert!(report.issues.iter().any(|issue| issue.kind == "eval_failed"));
        assert!(report.eval.as_ref().is_some_and(|eval| !eval.ok));
        // 回滚后主工作区不应残留补丁文件
        assert!(!dir.path().join("new.txt").exists());
        cleanup_worktree(dir.path(), &wt);
    }
}
