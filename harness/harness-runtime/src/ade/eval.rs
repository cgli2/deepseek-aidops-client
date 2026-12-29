//! 评测语料（Evaluation Corpus）与门禁。
//!
//! 语料存放在 `<workspace>/.harness/eval/corpus.json`（可用 `HARNESS_EVAL_CORPUS` 覆盖），
//! 由一组可执行用例组成；沙箱验证（演进提案）与并行合并门禁都会在同一候选工作区执行语料：
//! - 任意启用用例失败 → 门禁不通过；
//! - `HARNESS_EVAL_GATE_REQUIRED=1` 时要求语料至少有一条启用用例（防止空语料假通过）；
//! - `HARNESS_EVAL_MIN_PASS_RATE` 可配置最低通过率（默认 1.0，即全部通过）。

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use harness_core::error::{Error, Result};
use serde::{Deserialize, Serialize};

pub const EVAL_CORPUS_REL: &str = ".harness/eval/corpus.json";

fn default_enabled() -> bool {
    true
}

fn default_timeout_secs() -> u64 {
    120
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvalCase {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub description: String,
    pub command: String,
    /// 期望退出码，默认 0。
    #[serde(default)]
    pub expect_exit_code: i32,
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    #[serde(default)]
    pub category: String,
    #[serde(default)]
    pub tags: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvalCorpus {
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub cases: Vec<EvalCase>,
}

fn default_version() -> u32 {
    1
}

impl Default for EvalCorpus {
    fn default() -> Self {
        Self {
            version: 1,
            description: String::new(),
            cases: Vec::new(),
        }
    }
}

impl EvalCorpus {
    pub fn enabled_cases(&self) -> Vec<&EvalCase> {
        self.cases.iter().filter(|case| case.enabled).collect()
    }

    pub fn validate(&self) -> Result<()> {
        let mut seen = std::collections::HashSet::new();
        for case in &self.cases {
            if case.id.trim().is_empty() {
                return Err(Error::Runtime("评测语料用例缺少 id".into()));
            }
            if !seen.insert(case.id.as_str()) {
                return Err(Error::Runtime(format!("评测语料用例 id 重复: {}", case.id)));
            }
            if case.command.trim().is_empty() {
                return Err(Error::Runtime(format!(
                    "评测语料用例 `{}` 缺少 command",
                    case.id
                )));
            }
            if case.timeout_secs == 0 {
                return Err(Error::Runtime(format!(
                    "评测语料用例 `{}` 的 timeout_secs 不能为 0",
                    case.id
                )));
            }
        }
        Ok(())
    }

    /// 解析语料 JSON：兼容 `{ "cases": [...] }` 与裸数组两种写法。
    pub fn parse(text: &str) -> Result<Self> {
        let value: serde_json::Value = serde_json::from_str(text).map_err(Error::Serde)?;
        let corpus = match value {
            serde_json::Value::Array(items) => {
                let cases: Vec<EvalCase> = serde_json::from_value(serde_json::Value::Array(items))
                    .map_err(Error::Serde)?;
                EvalCorpus {
                    version: 1,
                    description: String::new(),
                    cases,
                }
            }
            other => serde_json::from_value::<EvalCorpus>(other).map_err(Error::Serde)?,
        };
        corpus.validate()?;
        Ok(corpus)
    }
}

pub fn corpus_path(workspace: &Path) -> PathBuf {
    if let Ok(path) = std::env::var("HARNESS_EVAL_CORPUS") {
        let trimmed = path.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    workspace.join(EVAL_CORPUS_REL)
}

/// 加载工作区评测语料；不存在返回 `Ok(None)`，存在但格式非法返回错误。
pub fn load_corpus(workspace: &Path) -> Result<Option<EvalCorpus>> {
    let path = corpus_path(workspace);
    if !path.is_file() {
        return Ok(None);
    }
    let text = fs::read_to_string(&path)
        .map_err(|e| Error::Runtime(format!("读取评测语料 {} 失败: {e}", path.display())))?;
    let corpus = EvalCorpus::parse(&text)?;
    Ok(Some(corpus))
}

pub fn save_corpus(workspace: &Path, corpus: &EvalCorpus) -> Result<PathBuf> {
    corpus.validate()?;
    let path = corpus_path(workspace);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let bytes = serde_json::to_vec_pretty(corpus).map_err(Error::Serde)?;
    fs::write(&path, bytes)?;
    Ok(path)
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EvalRunOptions {
    pub min_pass_rate: f64,
    pub require_cases: bool,
    pub timeout_secs: Option<u64>,
}

impl Default for EvalRunOptions {
    fn default() -> Self {
        Self {
            min_pass_rate: 1.0,
            require_cases: false,
            timeout_secs: None,
        }
    }
}

impl EvalRunOptions {
    pub fn from_env() -> Self {
        let require_cases = env_flag("HARNESS_EVAL_GATE_REQUIRED");
        let min_pass_rate = std::env::var("HARNESS_EVAL_MIN_PASS_RATE")
            .ok()
            .and_then(|v| v.trim().parse::<f64>().ok())
            .filter(|v| v.is_finite())
            .map(|v| v.clamp(0.0, 1.0))
            .unwrap_or(1.0);
        let timeout_secs = std::env::var("HARNESS_EVAL_TIMEOUT_SECS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|v| *v > 0);
        Self {
            min_pass_rate,
            require_cases,
            timeout_secs,
        }
    }
}

pub fn env_flag(name: &str) -> bool {
    std::env::var(name)
        .map(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvalCaseResult {
    pub id: String,
    pub title: String,
    pub category: String,
    pub command: String,
    pub expected_ok: bool,
    pub exit_code: Option<i32>,
    pub output_tail: String,
    pub duration_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvalReport {
    pub corpus_found: bool,
    pub total: usize,
    pub passed: usize,
    pub failed: usize,
    pub disabled: usize,
    pub pass_rate: f64,
    pub min_pass_rate: f64,
    pub require_cases: bool,
    pub ok: bool,
    pub ran_ms: u64,
    pub error: Option<String>,
    pub cases: Vec<EvalCaseResult>,
}

impl Default for EvalReport {
    fn default() -> Self {
        Self {
            corpus_found: false,
            total: 0,
            passed: 0,
            failed: 0,
            disabled: 0,
            pass_rate: 1.0,
            min_pass_rate: 1.0,
            require_cases: false,
            ok: true,
            ran_ms: 0,
            error: None,
            cases: Vec::new(),
        }
    }
}

impl EvalReport {
    pub fn summary(&self) -> String {
        if !self.corpus_found {
            return if self.require_cases {
                "评测语料门禁失败：未找到语料且策略要求非空".into()
            } else {
                "未配置评测语料".into()
            };
        }
        format!(
            "评测语料：通过 {}/{}（通过率 {:.0}%，阈值 {:.0}%，禁用 {}）{}",
            self.passed,
            self.total,
            self.pass_rate * 100.0,
            self.min_pass_rate * 100.0,
            self.disabled,
            if self.ok { " · 通过" } else { " · 未通过" }
        )
    }
}

/// 在 `run_dir`（候选工作区或隔离沙箱）中执行语料。
///
/// `corpus == None` 表示未配置语料：除非 `require_cases`，否则视为通过（但不产生用例证据）。
pub async fn run_corpus(
    corpus: Option<&EvalCorpus>,
    run_dir: &Path,
    options: &EvalRunOptions,
) -> EvalReport {
    let started = Instant::now();
    let mut report = EvalReport {
        corpus_found: corpus.is_some(),
        min_pass_rate: options.min_pass_rate,
        require_cases: options.require_cases,
        ..EvalReport::default()
    };
    let Some(corpus) = corpus else {
        if options.require_cases {
            report.ok = false;
            report.error = Some(format!(
                "评测语料为空：需要 {}（或 HARNESS_EVAL_CORPUS）中至少一条启用用例",
                EVAL_CORPUS_REL
            ));
        }
        report.ran_ms = started.elapsed().as_millis() as u64;
        return report;
    };
    report.disabled = corpus.cases.iter().filter(|case| !case.enabled).count();
    let enabled: Vec<&EvalCase> = corpus.enabled_cases();
    report.total = enabled.len();
    if enabled.is_empty() {
        if options.require_cases {
            report.ok = false;
            report.error = Some("评测语料为空或全部用例已禁用".into());
        }
        report.ran_ms = started.elapsed().as_millis() as u64;
        return report;
    }
    for case in enabled {
        let timeout = options
            .timeout_secs
            .unwrap_or(case.timeout_secs)
            .max(1);
        let outcome = run_shell_command(&case.command, run_dir, timeout).await;
        let expected_ok = outcome.exit_code == Some(case.expect_exit_code);
        if expected_ok {
            report.passed += 1;
        } else {
            report.failed += 1;
        }
        report.cases.push(EvalCaseResult {
            id: case.id.clone(),
            title: case.title.clone(),
            category: case.category.clone(),
            command: case.command.clone(),
            expected_ok,
            exit_code: outcome.exit_code,
            output_tail: outcome.output_tail,
            duration_ms: outcome.duration_ms,
        });
    }
    report.pass_rate = if report.total == 0 {
        1.0
    } else {
        report.passed as f64 / report.total as f64
    };
    report.ok = report.pass_rate + 1e-9 >= options.min_pass_rate
        && (!options.require_cases || report.total > 0);
    if !report.ok && report.error.is_none() {
        let failed_ids: Vec<&str> = report
            .cases
            .iter()
            .filter(|case| !case.expected_ok)
            .map(|case| case.id.as_str())
            .collect();
        report.error = Some(format!(
            "评测语料门禁未通过：失败用例 {}（通过 {}/{}，阈值 {:.0}%）",
            failed_ids.join("、"),
            report.passed,
            report.total,
            options.min_pass_rate * 100.0
        ));
    }
    report.ran_ms = started.elapsed().as_millis() as u64;
    report
}

/// 从工作区加载语料并在 `run_dir` 中执行；语料格式非法时返回 `EvalReport{ok:false}`。
pub async fn run_corpus_in_workspace(
    workspace: &Path,
    run_dir: &Path,
    options: &EvalRunOptions,
) -> EvalReport {
    match load_corpus(workspace) {
        Ok(corpus) => run_corpus(corpus.as_ref(), run_dir, options).await,
        Err(error) => EvalReport {
            corpus_found: true,
            ok: false,
            min_pass_rate: options.min_pass_rate,
            require_cases: options.require_cases,
            error: Some(format!("评测语料加载失败: {error}")),
            pass_rate: 0.0,
            ..EvalReport::default()
        },
    }
}

pub(crate) struct ShellOutcome {
    pub exit_code: Option<i32>,
    pub output_tail: String,
    pub duration_ms: u64,
}

pub(crate) async fn run_shell_command(
    command: &str,
    cwd: &Path,
    timeout_secs: u64,
) -> ShellOutcome {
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
        .env("HARNESS_EVAL_SANDBOX", "1");
    #[cfg(windows)]
    {
        cmd.creation_flags(0x0800_0000);
    }
    match tokio::time::timeout(Duration::from_secs(timeout_secs.max(1)), cmd.output()).await {
        Ok(Ok(output)) => {
            let mut text = String::from_utf8_lossy(&output.stdout).to_string();
            if !output.stderr.is_empty() {
                text.push_str("\n[stderr]\n");
                text.push_str(&String::from_utf8_lossy(&output.stderr));
            }
            ShellOutcome {
                exit_code: output.status.code(),
                output_tail: tail_chars(text.trim(), 2000),
                duration_ms: started.elapsed().as_millis() as u64,
            }
        }
        Ok(Err(error)) => ShellOutcome {
            exit_code: None,
            output_tail: format!("启动评测命令失败: {error}"),
            duration_ms: started.elapsed().as_millis() as u64,
        },
        Err(_) => ShellOutcome {
            exit_code: None,
            output_tail: format!("评测命令超时（{timeout_secs} 秒）"),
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

#[cfg(test)]
mod tests {
    use super::*;

    fn corpus_with(commands: &[(&str, &str, i32)]) -> EvalCorpus {
        EvalCorpus {
            version: 1,
            description: "test".into(),
            cases: commands
                .iter()
                .enumerate()
                .map(|(idx, (id, command, expect))| EvalCase {
                    id: (*id).to_string(),
                    title: format!("case {idx}"),
                    description: String::new(),
                    command: (*command).to_string(),
                    expect_exit_code: *expect,
                    timeout_secs: 10,
                    enabled: true,
                    category: "unit".into(),
                    tags: vec![],
                })
                .collect(),
        }
    }

    fn ok_cmd() -> &'static str {
        "echo ok"
    }

    fn fail_cmd() -> &'static str {
        if cfg!(windows) {
            "exit /b 1"
        } else {
            "exit 1"
        }
    }

    #[test]
    fn parse_accepts_object_and_bare_array() {
        let object = r#"{"version":1,"cases":[{"id":"c1","title":"t","command":"echo hi"}]}"#;
        let parsed = EvalCorpus::parse(object).unwrap();
        assert_eq!(parsed.cases.len(), 1);
        assert!(parsed.cases[0].enabled);
        assert_eq!(parsed.cases[0].timeout_secs, 120);
        assert_eq!(parsed.cases[0].expect_exit_code, 0);

        let array = r#"[{"id":"c2","title":"t2","command":"echo hi"}]"#;
        let parsed = EvalCorpus::parse(array).unwrap();
        assert_eq!(parsed.cases.len(), 1);
    }

    #[test]
    fn validate_rejects_duplicate_and_empty() {
        let mut corpus = corpus_with(&[("a", "echo a", 0), ("a", "echo b", 0)]);
        assert!(corpus.validate().is_err());
        corpus.cases[1].id = "b".into();
        corpus.cases[1].command.clear();
        assert!(corpus.validate().is_err());
    }

    #[tokio::test]
    async fn runs_passing_and_failing_cases() {
        let dir = tempfile::tempdir().unwrap();
        let corpus = corpus_with(&[("ok", ok_cmd(), 0)]);
        let report = run_corpus(Some(&corpus), dir.path(), &EvalRunOptions::default()).await;
        assert!(report.ok, "{report:?}");
        assert_eq!(report.passed, 1);
        assert_eq!(report.total, 1);

        let corpus = corpus_with(&[("ok", ok_cmd(), 0), ("bad", fail_cmd(), 0)]);
        let report = run_corpus(Some(&corpus), dir.path(), &EvalRunOptions::default()).await;
        assert!(!report.ok);
        assert_eq!(report.passed, 1);
        assert_eq!(report.failed, 1);
        assert!(report.error.unwrap().contains("bad"));
    }

    #[tokio::test]
    async fn missing_or_empty_corpus_respects_require_cases() {
        let dir = tempfile::tempdir().unwrap();
        let permissive = run_corpus(None, dir.path(), &EvalRunOptions::default()).await;
        assert!(permissive.ok);
        assert!(!permissive.corpus_found);

        let strict_options = EvalRunOptions {
            require_cases: true,
            ..EvalRunOptions::default()
        };
        let strict = run_corpus(None, dir.path(), &strict_options).await;
        assert!(!strict.ok);
        assert!(strict.error.is_some());

        let mut corpus = corpus_with(&[("disabled", ok_cmd(), 0)]);
        corpus.cases[0].enabled = false;
        let disabled = run_corpus(Some(&corpus), dir.path(), &strict_options).await;
        assert!(!disabled.ok);
        assert_eq!(disabled.disabled, 1);
    }

    #[tokio::test]
    async fn min_pass_rate_threshold_is_enforced() {
        let dir = tempfile::tempdir().unwrap();
        let corpus = corpus_with(&[("ok", ok_cmd(), 0), ("bad", fail_cmd(), 0)]);
        let options = EvalRunOptions {
            min_pass_rate: 0.5,
            require_cases: false,
            timeout_secs: None,
        };
        let report = run_corpus(Some(&corpus), dir.path(), &options).await;
        assert!(report.ok, "达到 50% 阈值应通过: {report:?}");
        assert!((report.pass_rate - 0.5).abs() < 1e-9);
        // 默认阈值 1.0 时任何失败都不通过
        let strict = run_corpus(Some(&corpus), dir.path(), &EvalRunOptions::default()).await;
        assert!(!strict.ok);
    }

    #[tokio::test]
    async fn expect_exit_code_is_honored() {
        let dir = tempfile::tempdir().unwrap();
        let corpus = corpus_with(&[("nonzero", fail_cmd(), 1)]);
        let report = run_corpus(Some(&corpus), dir.path(), &EvalRunOptions::default()).await;
        assert!(report.ok, "{report:?}");
        assert_eq!(report.passed, 1);
        assert_eq!(report.cases[0].exit_code, Some(1));
    }

    #[test]
    fn corpus_roundtrip_and_paths() {
        let dir = tempfile::tempdir().unwrap();
        let corpus = corpus_with(&[("c1", ok_cmd(), 0)]);
        let path = save_corpus(dir.path(), &corpus).unwrap();
        assert_eq!(path, dir.path().join(EVAL_CORPUS_REL));
        let loaded = load_corpus(dir.path()).unwrap().unwrap();
        assert_eq!(loaded, corpus);
        assert!(load_corpus(&dir.path().join("missing")).unwrap().is_none());
    }
}
