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
use crate::lha::ContractLock;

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

/// AST 公共契约门禁报告（复用 LHA `ContractLock`，覆盖 Rust / TypeScript / TSX）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ContractGateReport {
    /// 是否实际完成契约比对（基线或候选采集失败时为 false 并在 error 说明）。
    pub checked: bool,
    pub compatible: bool,
    pub removed: Vec<String>,
    pub changed: Vec<String>,
    pub added: usize,
    pub error: Option<String>,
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
    /// 同文件多处并发修改经三方合并自动裁决成功的路径。
    #[serde(default)]
    pub resolved_overlaps: Vec<String>,
    /// AST 公共契约锁兼容检查结果。
    #[serde(default)]
    pub contracts: Option<ContractGateReport>,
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
    /// 隔离 worktree 路径：同文件并发修改时读取该任务的最终文件做三方合并。
    pub worktree_path: Option<PathBuf>,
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
        if path.is_empty()
            || path.starts_with(".harness/")
            || path.starts_with(".harness-memory/")
            || path.starts_with("target/")
            || path.starts_with("__pycache__/")
            || path.starts_with(".pytest_cache/")
            || path.starts_with(".mypy_cache/")
            || path.starts_with("node_modules/")
        {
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

fn apply_patch_excluding(
    workspace: &Path,
    patch_path: &Path,
    excludes: &[String],
) -> std::result::Result<(), String> {
    let patch_arg = patch_path.to_string_lossy().to_string();
    let mut args: Vec<String> = vec!["apply".into(), "--whitespace=nowarn".into()];
    for exclude in excludes {
        args.push(format!("--exclude={exclude}"));
    }
    args.push(patch_arg);
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let output = git_cmd(workspace, &arg_refs)?;
    if output.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_string())
    }
}

fn base_file_content(workspace: &Path, base_commit: &str, file: &str) -> Option<String> {
    let output = git_cmd(workspace, &["show", &format!("{base_commit}:{file}")]).ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).to_string())
}

/// 使用 `git merge-file` 做三方文本合并；仅在无冲突时返回合并内容。
fn merge_three_way(
    ours: &str,
    base: &str,
    theirs: &str,
) -> std::result::Result<String, String> {
    let dir = std::env::temp_dir().join(format!(
        "ade-merge-{}-{}",
        std::process::id(),
        now_ms()
    ));
    fs::create_dir_all(&dir).map_err(|e| format!("创建三方合并临时目录失败: {e}"))?;
    let ours_path = dir.join("ours.txt");
    let base_path = dir.join("base.txt");
    let theirs_path = dir.join("theirs.txt");
    let write_all = |path: &Path, content: &str| -> std::result::Result<(), String> {
        fs::write(path, content).map_err(|e| format!("写入合并输入失败: {e}"))
    };
    let result = (|| {
        write_all(&ours_path, ours)?;
        write_all(&base_path, base)?;
        write_all(&theirs_path, theirs)?;
        let mut cmd = Command::new("git");
        cmd.arg("merge-file")
            .arg("-p")
            .arg(&ours_path)
            .arg(&base_path)
            .arg(&theirs_path);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000);
        }
        let output = cmd
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("执行 git merge-file 失败: {e}"))?;
        if output.status.success() {
            Ok(String::from_utf8_lossy(&output.stdout).to_string())
        } else if output.status.code().is_some_and(|code| code > 0 && code < 128) {
            Err(format!(
                "自动三方合并存在 {} 处冲突",
                output.status.code().unwrap_or(1)
            ))
        } else {
            Err(format!(
                "git merge-file 失败: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ))
        }
    })();
    let _ = fs::remove_dir_all(&dir);
    result
}

/// 把同文件并发改动合并进主工作区：base=基线，ours=当前主工作区，theirs=该任务隔离 worktree 版本。
fn merge_overlapping_file(
    workspace: &Path,
    base_commit: &str,
    file: &str,
    patch: &MergePatch,
) -> std::result::Result<(), String> {
    let base = base_file_content(workspace, base_commit, file);
    let ours_path = workspace.join(file);
    let ours = if ours_path.is_file() {
        Some(
            fs::read_to_string(&ours_path)
                .map_err(|e| format!("读取主工作区文件失败: {e}"))?,
        )
    } else {
        None
    };
    let theirs = match &patch.worktree_path {
        Some(worktree) => {
            let path = worktree.join(file);
            if path.is_file() {
                Some(
                    fs::read_to_string(&path)
                        .map_err(|e| format!("读取隔离版本失败: {e}"))?,
                )
            } else {
                None
            }
        }
        None => {
            return Err("缺少隔离 worktree 路径，无法自动三方合并".into());
        }
    };
    // 统一按 LF 做三方合并，避免 Windows core.autocrlf 造成整文件行尾差异误判冲突；
    // 合并结果沿用主工作区既有换行风格。
    let crlf_style = ours.as_deref().is_some_and(|text| text.contains("\r\n"));
    let normalize = |text: String| text.replace("\r\n", "\n");
    let restore = |text: String| {
        if crlf_style {
            text.replace('\n', "\r\n")
        } else {
            text
        }
    };
    let ours = ours.map(normalize);
    let base = base.map(normalize);
    let theirs = theirs.map(normalize);
    match (ours, base, theirs) {
        (Some(ours_text), Some(base_text), Some(theirs_text)) => {
            if ours_text == theirs_text {
                return Ok(());
            }
            let merged = merge_three_way(&ours_text, &base_text, &theirs_text)?;
            fs::write(&ours_path, restore(merged))
                .map_err(|e| format!("写回合并结果失败: {e}"))
        }
        (None, None, Some(theirs_text)) => {
            if let Some(parent) = ours_path.parent() {
                fs::create_dir_all(parent).map_err(|e| format!("创建目录失败: {e}"))?;
            }
            fs::write(&ours_path, restore(theirs_text))
                .map_err(|e| format!("写入合并结果失败: {e}"))
        }
        (Some(ours_text), None, Some(theirs_text)) => {
            if ours_text == theirs_text {
                Ok(())
            } else {
                Err("多个任务同时新增同一文件且内容不一致".into())
            }
        }
        (Some(_), Some(_), None) => Err("一方删除文件而另一方修改文件".into()),
        (Some(_), None, None) => Err("一方新增文件而另一方删除该文件".into()),
        (None, Some(_), None) => Ok(()),
        (None, Some(_), Some(theirs_text)) => {
            if let Some(parent) = ours_path.parent() {
                fs::create_dir_all(parent).map_err(|e| format!("创建目录失败: {e}"))?;
            }
            fs::write(&ours_path, restore(theirs_text))
                .map_err(|e| format!("写入合并结果失败: {e}"))
        }
        (None, None, None) => Ok(()),
    }
}

/// 回滚到基线：按“实际已写入的改动文件”恢复，避免触碰用户未跟踪文件。
fn revert_to_base(
    workspace: &Path,
    base_commit: &str,
    applied_files: &[String],
    issues: &mut Vec<GateIssue>,
) {
    for file in applied_files {
        if file.ends_with('/') {
            let dir = workspace.join(file.trim_end_matches('/'));
            if dir.exists() {
                let _ = fs::remove_dir_all(&dir);
            }
            continue;
        }
        let tracked = git_cmd(
            workspace,
            &["cat-file", "-e", &format!("{base_commit}:{file}")],
        )
        .map(|output| output.status.success())
        .unwrap_or(false);
        if tracked {
            let output = git_cmd(workspace, &["checkout", base_commit, "--", file]);
            if !output
                .map(|output| output.status.success())
                .unwrap_or(false)
            {
                issues.push(GateIssue {
                    kind: "revert_failed".into(),
                    detail: format!("无法从基线恢复已跟踪文件: {file}"),
                });
            }
        } else {
            let path = workspace.join(file);
            if path.is_file() {
                let _ = fs::remove_file(&path);
            }
        }
    }
}

fn contract_gate_enabled() -> bool {
    std::env::var("HARNESS_ADE_CONTRACT_GATE")
        .map(|value| {
            !matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "0" | "false" | "off" | "no"
            )
        })
        .unwrap_or(true)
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

    // 2. 应用补丁：首次出现路径普通应用；同文件并发修改尝试 `git apply --3way` 自动裁决，
    //    无法自动合并时才判定冲突并回滚。
    let baseline_contracts = if contract_gate_enabled() {
        match ContractLock::capture(workspace) {
            Ok(snapshot) => Some(snapshot),
            Err(error) => {
                report.contracts = Some(ContractGateReport {
                    checked: false,
                    compatible: true,
                    error: Some(format!("基线契约锁采集失败（跳过强制检查）: {error}")),
                    ..ContractGateReport::default()
                });
                None
            }
        }
    } else {
        None
    };
    let mut applied_files: Vec<String> = Vec::new();
    let mut touched_paths: Vec<String> = Vec::new();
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
        let overlaps: Vec<String> = patch
            .changed_files
            .iter()
            .filter(|file| touched_paths.contains(file))
            .cloned()
            .collect();
        let non_overlaps: Vec<String> = patch
            .changed_files
            .iter()
            .filter(|file| !touched_paths.contains(file))
            .cloned()
            .collect();
        // 非重叠文件：整补丁排除重叠文件后普通应用。
        if !non_overlaps.is_empty() || patch.changed_files.is_empty() {
            if let Err(error) = apply_patch_excluding(workspace, &patch.patch_path, &overlaps) {
                report.issues.push(GateIssue {
                    kind: "apply_conflict".into(),
                    detail: format!("任务 {} 补丁应用冲突: {error}", patch.task_id),
                });
                apply_failed = true;
                break;
            }
            for file in &non_overlaps {
                if !applied_files.contains(file) {
                    applied_files.push(file.clone());
                }
            }
        }
        // 重叠文件：逐文件三方合并自动裁决，无法自动合并且产生冲突才失败。
        let mut overlap_failure: Option<(String, String)> = None;
        for file in &overlaps {
            match merge_overlapping_file(workspace, base_commit, file, patch) {
                Ok(()) => {
                    if !applied_files.contains(file) {
                        applied_files.push(file.clone());
                    }
                    if !report.resolved_overlaps.contains(file) {
                        report.resolved_overlaps.push(file.clone());
                    }
                }
                Err(error) => {
                    overlap_failure = Some((file.clone(), error));
                    break;
                }
            }
        }
        if let Some((file, error)) = overlap_failure {
            report.issues.push(GateIssue {
                kind: "overlap_conflict".into(),
                detail: format!(
                    "任务 {} 与既有改动在路径 `{file}` 上自动合并失败: {error}",
                    patch.task_id
                ),
            });
            apply_failed = true;
            break;
        }
        for file in &patch.changed_files {
            if !touched_paths.contains(file) {
                touched_paths.push(file.clone());
            }
        }
    }
    if apply_failed {
        revert_to_base(workspace, base_commit, &applied_files, &mut report.issues);
        report.ran_ms = started.elapsed().as_millis() as u64;
        return report;
    }

    // 3. AST 公共契约锁：阻止删除/变更既有公共签名（编译与测试门禁仍为最终裁决）。
    if let Some(baseline) = baseline_contracts {
        match ContractLock::capture(workspace) {
            Ok(candidate) => {
                let diff = ContractLock::compare(&baseline, &candidate);
                let compatible = diff.compatible();
                report.contracts = Some(ContractGateReport {
                    checked: true,
                    compatible,
                    removed: diff.removed.clone(),
                    changed: diff.changed.clone(),
                    added: diff.added.len(),
                    error: None,
                });
                if !compatible {
                    report.issues.push(GateIssue {
                        kind: "contract_break".into(),
                        detail: format!(
                            "公共契约破坏：移除 [{}]、签名变更 [{}]",
                            diff.removed.join("、"),
                            diff.changed.join("、")
                        ),
                    });
                    revert_to_base(workspace, base_commit, &applied_files, &mut report.issues);
                    report.ran_ms = started.elapsed().as_millis() as u64;
                    return report;
                }
            }
            Err(error) => {
                report.contracts = Some(ContractGateReport {
                    checked: true,
                    compatible: false,
                    error: Some(error.to_string()),
                    ..ContractGateReport::default()
                });
                report.issues.push(GateIssue {
                    kind: "contract_capture_failed".into(),
                    detail: format!("候选契约锁采集失败（可能引入语法错误）: {error}"),
                });
                revert_to_base(workspace, base_commit, &applied_files, &mut report.issues);
                report.ran_ms = started.elapsed().as_millis() as u64;
                return report;
            }
        }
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
            revert_to_base(workspace, base_commit, &applied_files, &mut report.issues);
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
                    revert_to_base(workspace, base_commit, &applied_files, &mut report.issues);
                    report.ran_ms = started.elapsed().as_millis() as u64;
                    return report;
                }
                report.eval = Some(eval);
            } else if !has_cases && eval_options.require_cases {
                report.issues.push(GateIssue {
                    kind: "eval_failed".into(),
                    detail: "评测语料为空".into(),
                });
                revert_to_base(workspace, base_commit, &applied_files, &mut report.issues);
                report.ran_ms = started.elapsed().as_millis() as u64;
                return report;
            }
        }
        Err(error) => {
            report.issues.push(GateIssue {
                kind: "eval_failed".into(),
                detail: format!("评测语料加载失败: {error}"),
            });
            revert_to_base(workspace, base_commit, &applied_files, &mut report.issues);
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
                worktree_path: Some(PathBuf::from(&wt1.path)),
            },
            MergePatch {
                task_id: "t2".into(),
                patch_path: p2,
                changed_files: c2.changed_files,
                worktree_path: Some(PathBuf::from(&wt2.path)),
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
                worktree_path: Some(PathBuf::from(&wt3.path)),
            },
            MergePatch {
                task_id: "t2".into(),
                patch_path: p4,
                changed_files: c4.changed_files,
                worktree_path: Some(PathBuf::from(&wt4.path)),
            },
        ];
        let report = run_merge_gate(dir.path(), &base2, &conflict, &[], &options).await;
        assert!(!report.ok);
        assert!(report
            .issues
            .iter()
            .any(|issue| issue.kind == "overlap_conflict"));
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
            worktree_path: Some(PathBuf::from(&wt.path)),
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
    #[tokio::test]
    async fn merge_gate_auto_resolves_same_file_disjoint_edits() {
        if !git_available() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        git_ok(dir.path(), &["init"]);
        let base_lines: Vec<String> = (1..=24)
            .map(|n| format!("line {n:02}"))
            .collect();
        fs::write(dir.path().join("note.txt"), base_lines.join("\n") + "\n").unwrap();
        git_ok(dir.path(), &["add", "."]);
        git_ok(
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
        let base = head_commit(dir.path()).unwrap();
        let wt1 = create_worktree(dir.path(), "run-auto", "t1").unwrap();
        let wt2 = create_worktree(dir.path(), "run-auto", "t2").unwrap();
        let wt1_content = fs::read_to_string(Path::new(&wt1.path).join("note.txt"))
            .unwrap()
            .replacen("line 02", "line 02 CHANGED BY T1", 1);
        fs::write(Path::new(&wt1.path).join("note.txt"), wt1_content).unwrap();
        let wt2_content = fs::read_to_string(Path::new(&wt2.path).join("note.txt"))
            .unwrap()
            .replacen("line 23", "line 23 CHANGED BY T2", 1);
        fs::write(Path::new(&wt2.path).join("note.txt"), wt2_content).unwrap();
        let c1 = capture_worktree_change(&wt1).unwrap();
        let c2 = capture_worktree_change(&wt2).unwrap();
        let p1 = dir.path().join(".harness/patches/auto-t1.patch");
        let p2 = dir.path().join(".harness/patches/auto-t2.patch");
        fs::create_dir_all(p1.parent().unwrap()).unwrap();
        fs::write(&p1, c1.patch.unwrap()).unwrap();
        fs::write(&p2, c2.patch.unwrap()).unwrap();
        let patches = vec![
            MergePatch {
                task_id: "t1".into(),
                patch_path: p1,
                changed_files: c1.changed_files,
                worktree_path: Some(PathBuf::from(&wt1.path)),
            },
            MergePatch {
                task_id: "t2".into(),
                patch_path: p2,
                changed_files: c2.changed_files,
                worktree_path: Some(PathBuf::from(&wt2.path)),
            },
        ];
        let report = run_merge_gate(
            dir.path(),
            &base,
            &patches,
            &[],
            &EvalRunOptions::default(),
        )
        .await;
        assert!(report.ok, "{report:?}");
        assert_eq!(report.resolved_overlaps, vec!["note.txt"]);
        let merged = fs::read_to_string(dir.path().join("note.txt")).unwrap();
        assert!(merged.contains("CHANGED BY T1"));
        assert!(merged.contains("CHANGED BY T2"));
        assert!(report.contracts.as_ref().is_some_and(|c| c.checked && c.compatible));
        cleanup_worktree(dir.path(), &wt1);
        cleanup_worktree(dir.path(), &wt2);
    }

    #[tokio::test]
    async fn merge_gate_contract_lock_blocks_public_signature_break() {
        if !git_available() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        git_ok(dir.path(), &["init"]);
        fs::write(
            dir.path().join("api.rs"),
            "pub fn value(input: u8) -> u8 { input + 1 }\n",
        )
        .unwrap();
        git_ok(dir.path(), &["add", "."]);
        git_ok(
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
        let base = head_commit(dir.path()).unwrap();
        let wt = create_worktree(dir.path(), "run-contract", "t1").unwrap();
        fs::write(
            Path::new(&wt.path).join("api.rs"),
            "pub fn value(input: u16) -> u16 { input + 1 }\n",
        )
        .unwrap();
        let change = capture_worktree_change(&wt).unwrap();
        let patch_path = dir.path().join(".harness/patches/contract.patch");
        fs::create_dir_all(patch_path.parent().unwrap()).unwrap();
        fs::write(&patch_path, change.patch.unwrap()).unwrap();
        let patches = vec![MergePatch {
            task_id: "t1".into(),
            patch_path,
            changed_files: change.changed_files,
            worktree_path: Some(PathBuf::from(&wt.path)),
        }];
        let report = run_merge_gate(
            dir.path(),
            &base,
            &patches,
            &[],
            &EvalRunOptions::default(),
        )
        .await;
        assert!(!report.ok, "{report:?}");
        assert!(report
            .issues
            .iter()
            .any(|issue| issue.kind == "contract_break"));
        let contracts = report.contracts.as_ref().expect("contract report");
        assert!(contracts.checked && !contracts.compatible);
        assert!(!contracts.changed.is_empty());
        // 回滚到基线
        assert_eq!(
            fs::read_to_string(dir.path().join("api.rs")).unwrap().trim(),
            "pub fn value(input: u8) -> u8 { input + 1 }"
        );
        cleanup_worktree(dir.path(), &wt);
    }

}
