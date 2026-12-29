//! CLI 子进程运行时：受监督地启动本机 Agent CLI，解析流式输出为统一事件。

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use harness_capability::agent_runtime::{
    AgentEventSink, AgentPermissionMode, AgentRunOutcome, AgentRuntimeDescriptor,
    AgentRuntimeEvent, AgentRuntimeKind, AgentTaskRequest, ExternalAgentRuntime,
};
use harness_core::error::{Error, Result};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::parse::parse_line;
use crate::presets::{CommandSpec, PromptDelivery};

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30 * 60);

pub struct CliRuntime {
    descriptor: AgentRuntimeDescriptor,
    spec: CommandSpec,
    program: PathBuf,
    cancel: Arc<Mutex<HashMap<String, CancellationToken>>>,
}

impl CliRuntime {
    pub fn new(descriptor: AgentRuntimeDescriptor, spec: CommandSpec, program: PathBuf) -> Self {
        Self {
            descriptor,
            spec,
            program,
            cancel: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub(crate) fn build_args(&self, request: &AgentTaskRequest) -> Vec<String> {
        let permission = permission_value(&self.descriptor.kind, request.permission.mode);
        let allowed = request.permission.allowed_tools.join(",");
        let disallowed = request.permission.disallowed_tools.join(",");
        let auto_approve = request.permission.mode != AgentPermissionMode::ReadOnly
            && request.permission.auto_approve_tools;
        let session = request.resume_session.as_deref().map(str::trim).filter(|s| !s.is_empty());
        let mut args = Vec::new();
        let mut index = 0;
        while index < self.spec.args.len() {
            let arg = &self.spec.args[index];
            // 可选工具清单为空时，成对跳过 `--allowed-tools {allowed_tools}` 等参数，避免悬空 flag。
            let next_optional_empty = self
                .spec
                .args
                .get(index + 1)
                .map(|next| {
                    (next == "{allowed_tools}" && allowed.is_empty())
                        || (next == "{disallowed_tools}" && disallowed.is_empty())
                })
                .unwrap_or(false);
            if next_optional_empty && arg.starts_with("--") {
                index += 2;
                continue;
            }
            if let Some(expanded) = expand_arg(arg, permission, &allowed, &disallowed, auto_approve, session) {
                args.push(expanded);
            }
            index += 1;
        }
        if let Some(session) = session {
            for arg in &self.spec.resume_args {
                if let Some(expanded) = expand_arg(arg, permission, &allowed, &disallowed, auto_approve, Some(session)) {
                    args.push(expanded);
                }
            }
        }
        if let Some(model) = request.model.as_deref().filter(|m| !m.trim().is_empty()) {
            // 通用模型透传：多数 CLI 遵循 `--model`，未识别的命令可通过 .harness/agents.json 覆盖参数。
            args.push("--model".into());
            args.push(model.to_string());
        }
        if self.spec.prompt_delivery == PromptDelivery::ArgLast {
            // Windows 批处理 shim（.cmd/.bat）不接受含换行的参数（Rust std 报
            // "batch file arguments are invalid"）；此时把多行提示词压成单行。
            let prompt = if is_batch_program(&self.program) {
                request
                    .prompt
                    .replace("\r\n", " ")
                    .replace(['\n', '\r'], " ")
            } else {
                request.prompt.clone()
            };
            args.push(prompt);
        }
        args
    }
}

fn is_batch_program(program: &std::path::Path) -> bool {
    if !cfg!(windows) {
        return false;
    }
    program
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "cmd" | "bat"
            )
        })
        .unwrap_or(false)
}

/// 权限档位到各产品 CLI 参数的映射。
pub(crate) fn permission_value(kind: &AgentRuntimeKind, mode: AgentPermissionMode) -> &'static str {
    match kind {
        AgentRuntimeKind::Codex => match mode {
            AgentPermissionMode::ReadOnly => "read-only",
            AgentPermissionMode::WorkspaceWrite => "workspace-write",
            AgentPermissionMode::FullAccess => "danger-full-access",
        },
        AgentRuntimeKind::ClaudeCode | AgentRuntimeKind::CodeBuddy => match mode {
            AgentPermissionMode::ReadOnly => "default",
            AgentPermissionMode::WorkspaceWrite => "acceptEdits",
            AgentPermissionMode::FullAccess => "bypassPermissions",
        },
        AgentRuntimeKind::DeepSeekHarness => match mode {
            AgentPermissionMode::ReadOnly => "read-only",
            AgentPermissionMode::WorkspaceWrite => "workspace-write",
            AgentPermissionMode::FullAccess => "danger-full-access",
        },
        AgentRuntimeKind::Qoder
        | AgentRuntimeKind::WorkBuddy
        | AgentRuntimeKind::OpenCode
        | AgentRuntimeKind::Custom => match mode {
            AgentPermissionMode::ReadOnly => "default",
            AgentPermissionMode::WorkspaceWrite => "accept_edits",
            AgentPermissionMode::FullAccess => "bypass_permissions",
        },
    }
}

fn expand_arg(
    arg: &str,
    permission: &str,
    allowed: &str,
    disallowed: &str,
    auto_approve: bool,
    session: Option<&str>,
) -> Option<String> {
    if arg == "{auto_approve}" {
        return auto_approve.then(|| "--auto".to_string());
    }
    if arg == "{allowed_tools}" && allowed.is_empty() {
        return None;
    }
    if arg == "{disallowed_tools}" && disallowed.is_empty() {
        return None;
    }
    let auto_approve_value = if auto_approve { "--auto" } else { "" };
    let mut out = arg
        .replace("{permission}", permission)
        .replace("{allowed_tools}", allowed)
        .replace("{disallowed_tools}", disallowed)
        .replace("{auto_approve}", auto_approve_value);
    if let Some(session) = session {
        out = out.replace("{session}", session);
    }
    Some(out)
}

#[async_trait]
impl ExternalAgentRuntime for CliRuntime {
    fn descriptor(&self) -> AgentRuntimeDescriptor {
        self.descriptor.clone()
    }

    async fn run(
        &self,
        request: AgentTaskRequest,
        sink: AgentEventSink,
    ) -> Result<AgentRunOutcome> {
        let token = CancellationToken::new();
        {
            let mut map = self.cancel.lock().unwrap();
            map.insert(request.run_id.clone(), token.clone());
        }
        let result = self.run_inner(&request, sink, token.clone()).await;
        {
            let mut map = self.cancel.lock().unwrap();
            map.remove(&request.run_id);
        }
        result
    }

    async fn cancel(&self, run_id: &str) -> Result<()> {
        if let Some(token) = self.cancel.lock().unwrap().get(run_id) {
            token.cancel();
        }
        Ok(())
    }
}

impl CliRuntime {
    async fn run_inner(
        &self,
        request: &AgentTaskRequest,
        sink: AgentEventSink,
        cancel: CancellationToken,
    ) -> Result<AgentRunOutcome> {
        use tokio::process::Command;
        let mut command = Command::new(&self.program);
        // ArgLast 模式提示词随命令行传入，stdin 必须关闭（null），否则部分 CLI（如 OpenCode）
        // 会持续等待 stdin EOF 而卡死到超时。
        let stdin = if self.spec.prompt_delivery == PromptDelivery::Stdin {
            Stdio::piped()
        } else {
            Stdio::null()
        };
        command
            .args(self.build_args(request))
            .current_dir(&request.workspace)
            .stdin(stdin)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(windows)]
        {
            command.creation_flags(0x0800_0000);
        }
        let mut child = command.spawn().map_err(|e| {
            Error::Subagent(format!(
                "启动外部 Agent `{}` 失败: {e}",
                self.descriptor.id
            ))
        })?;

        if self.spec.prompt_delivery == PromptDelivery::Stdin {
            if let Some(mut stdin) = child.stdin.take() {
                let prompt = request.prompt.clone();
                // 写失败说明对端已退出，交给后续 exit 状态归因。
                let _ = stdin.write_all(prompt.as_bytes()).await;
                let _ = stdin.shutdown().await;
            }
        }

        sink(AgentRuntimeEvent::SessionStarted {
            runtime_id: self.descriptor.id.clone(),
            session_id: None,
        });
        sink(AgentRuntimeEvent::Status {
            message: format!("已启动 {}", self.descriptor.display_name),
        });
        if request.resume_session.is_some() && self.spec.resume_args.is_empty() {
            sink(AgentRuntimeEvent::Status {
                message: "该 Agent CLI 未配置 resume_args，将按新会话执行".into(),
            });
        }

        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| Error::Subagent("stdout 不可用".into()))?;
        let stderr = child.stderr.take();
        let stderr_task = stderr.map(|stderr| {
            tokio::spawn(async move {
                let mut reader = BufReader::new(stderr).lines();
                let mut tail: Vec<String> = Vec::new();
                while let Ok(Some(line)) = reader.next_line().await {
                    if line.trim().is_empty() {
                        continue;
                    }
                    tail.push(line);
                    if tail.len() > 120 {
                        tail.remove(0);
                    }
                }
                tail.join("\n")
            })
        });

        let timeout = request
            .timeout_secs
            .filter(|s| *s > 0)
            .map(Duration::from_secs)
            .unwrap_or(DEFAULT_TIMEOUT);
        let deadline = tokio::time::sleep(timeout);
        tokio::pin!(deadline);

        let mut reader = BufReader::new(stdout).lines();
        let mut session_id: Option<String> = None;
        let mut summary: Option<String> = None;
        let mut text_accum = String::new();
        let mut artifacts: Vec<String> = Vec::new();
        let mut failed: Option<String> = None;
        let mut ok_hint: Option<bool> = None;
        let mut cancelled = false;
        let mut timed_out = false;

        loop {
            tokio::select! {
                _ = &mut deadline => {
                    timed_out = true;
                    let _ = child.kill().await;
                    break;
                }
                _ = cancel.cancelled() => {
                    cancelled = true;
                    let _ = child.kill().await;
                    break;
                }
                line = reader.next_line() => {
                    match line {
                        Ok(Some(line)) => {
                            let parsed = parse_line(&line, &self.descriptor.id);
                            if let Some(id) = parsed.session_id {
                                session_id = Some(id);
                            }
                            if let Some(text) = parsed.summary_candidate {
                                summary = Some(text);
                            }
                            if let Some(ok) = parsed.ok_hint {
                                ok_hint = Some(ok);
                            }
                            if let Some(err) = parsed.failed {
                                failed = Some(err);
                            }
                            for event in parsed.events {
                                if let AgentRuntimeEvent::TextDelta { text } = &event {
                                    text_accum.push_str(text);
                                }
                                if let AgentRuntimeEvent::Artifact { path, .. } = &event {
                                    if !artifacts.contains(path) {
                                        artifacts.push(path.clone());
                                    }
                                }
                                sink(event);
                            }
                        }
                        Ok(None) => break,
                        Err(error) => {
                            failed = Some(format!("读取 Agent 输出失败: {error}"));
                            break;
                        }
                    }
                }
            }
        }

        let exit_code = if timed_out || cancelled {
            None
        } else {
            let waited: Option<i32> = tokio::select! {
                _ = &mut deadline => {
                    timed_out = true;
                    let _ = child.kill().await;
                    None
                }
                status = child.wait() => match status {
                    Ok(status) => status.code(),
                    Err(error) => {
                        failed.get_or_insert_with(|| format!("等待 Agent 退出失败: {error}"));
                        Some(-1)
                    }
                }
            };
            waited
        };
        let stderr_tail = match stderr_task {
            Some(task) => tokio::time::timeout(Duration::from_secs(2), task)
                .await
                .ok()
                .and_then(|r| r.ok())
                .unwrap_or_default(),
            None => String::new(),
        };

        let session_id = session_id.or_else(|| request.resume_session.clone());
        let summary_text = summary.unwrap_or_else(|| text_accum.trim().to_string());
        let ok = !timed_out
            && !cancelled
            && failed.is_none()
            && ok_hint != Some(false)
            && exit_code.unwrap_or(0) == 0;
        if timed_out {
            failed = Some(format!("执行超时（{} 秒）", timeout.as_secs()));
        } else if cancelled {
            failed = Some("执行已被取消".into());
        } else if !ok && failed.is_none() {
            failed = Some(format!(
                "Agent 以非零状态退出（code={:?}）{}",
                exit_code,
                if stderr_tail.is_empty() {
                    String::new()
                } else {
                    format!(": {}", tail_chars(&stderr_tail, 400))
                }
            ));
        }

        if let Some(error) = &failed {
            sink(AgentRuntimeEvent::Failed {
                error: error.clone(),
            });
        } else {
            sink(AgentRuntimeEvent::Finished {
                summary: summary_text.clone(),
                session_id: session_id.clone(),
                artifacts: artifacts.clone(),
            });
        }

        Ok(AgentRunOutcome {
            ok,
            summary: summary_text,
            session_id,
            artifacts,
            exit_code,
            stderr_tail: if failed.is_some() {
                failed.unwrap_or_default()
            } else {
                stderr_tail
            },
        })
    }
}

fn tail_chars(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_string();
    }
    text.chars().skip(count - max_chars).collect()
}

/// 测试与本地预留的通用事件通道辅助。
#[allow(dead_code)]
pub(crate) async fn collect_events(
    mut rx: mpsc::UnboundedReceiver<AgentRuntimeEvent>,
) -> Vec<AgentRuntimeEvent> {
    let mut out = Vec::new();
    while let Some(event) = rx.recv().await {
        out.push(event);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness_capability::agent_runtime::AgentPermissionPolicy;
    use crate::detect::home_dir;

    fn make_runtime(program: &str, args: Vec<&str>, delivery: PromptDelivery) -> Option<CliRuntime> {
        make_runtime_full(
            AgentRuntimeKind::Custom,
            program,
            args,
            delivery,
            vec![],
        )
    }

    fn make_runtime_full(
        kind: AgentRuntimeKind,
        program: &str,
        args: Vec<&str>,
        delivery: PromptDelivery,
        resume_args: Vec<&str>,
    ) -> Option<CliRuntime> {
        let resolved = crate::detect::resolve_program(program)?;
        let descriptor = AgentRuntimeDescriptor {
            id: "test".into(),
            display_name: "Test".into(),
            kind,
            protocol: harness_capability::agent_runtime::AgentProtocol::Cli,
            command: resolved.to_string_lossy().to_string(),
            available: true,
            version: None,
            config_dir: home_dir(),
            roles: vec![harness_capability::agent_runtime::AgentRole::Coding],
            detail: String::new(),
        };
        Some(CliRuntime::new(
            descriptor,
            CommandSpec {
                program: program.into(),
                args: args.into_iter().map(ToString::to_string).collect(),
                prompt_delivery: delivery,
                resume_args: resume_args.into_iter().map(ToString::to_string).collect(),
            },
            resolved,
        ))
    }

    fn request(workspace: PathBuf, prompt: &str) -> AgentTaskRequest {
        AgentTaskRequest {
            run_id: "run-1".into(),
            task_id: "task-1".into(),
            title: "t".into(),
            prompt: prompt.into(),
            workspace,
            context_files: vec![],
            model: None,
            timeout_secs: Some(10),
            resume_session: None,
            permission: AgentPermissionPolicy::default(),
        }
    }

    #[tokio::test]
    async fn cli_runtime_runs_real_process_and_streams_events() {
        let runtime = make_runtime("cmd", vec!["/C", "echo", "hello-agent"], PromptDelivery::ArgLast);
        let Some(runtime) = runtime else { return };
        let dir = tempfile::tempdir().unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_clone = seen.clone();
        let sink: AgentEventSink = Arc::new(move |event| {
            seen_clone.lock().unwrap().push(event);
        });
        let outcome = runtime.run(request(dir.path().to_path_buf(), "ignored"), sink).await.unwrap();
        assert!(outcome.ok, "stderr={}", outcome.stderr_tail);
        assert!(outcome.summary.contains("hello-agent"));
        assert!(seen
            .lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, AgentRuntimeEvent::Finished { .. })));
    }

    #[tokio::test]
    async fn cli_runtime_reports_timeout() {
        let runtime = if cfg!(windows) {
            // ping 带 -n 6 ≈ 5 秒，超时设为 1 秒
            make_runtime("cmd", vec!["/C", "ping", "-n", "6", "127.0.0.1"], PromptDelivery::Stdin)
        } else {
            make_runtime("sh", vec!["-c", "sleep 5"], PromptDelivery::Stdin)
        };
        let Some(runtime) = runtime else { return };
        let dir = tempfile::tempdir().unwrap();
        let mut req = request(dir.path().to_path_buf(), "ignored");
        req.timeout_secs = Some(1);
        let outcome = runtime
            .run(req, Arc::new(|_| {}))
            .await
            .unwrap();
        assert!(!outcome.ok);
        assert!(outcome.stderr_tail.contains("超时"), "{}", outcome.stderr_tail);
    }
    #[test]
    fn build_args_expands_permission_and_resume_placeholders() {
        let rt = make_runtime_full(
            AgentRuntimeKind::Qoder,
            "cmd",
            vec!["-p", "--permission-mode", "{permission}", "--allowed-tools", "{allowed_tools}"],
            PromptDelivery::Stdin,
            vec!["--resume", "{session}"],
        );
        let Some(rt) = rt else { return };
        let dir = tempfile::tempdir().unwrap();
        let mut req = request(dir.path().to_path_buf(), "do it");
        req.permission = AgentPermissionPolicy {
            mode: AgentPermissionMode::ReadOnly,
            auto_approve_tools: false,
            allowed_tools: vec!["read_file".into()],
            disallowed_tools: vec![],
        };
        req.resume_session = Some("sess-42".into());
        let args = rt.build_args(&req);
        assert_eq!(
            args,
            vec![
                "-p",
                "--permission-mode",
                "default",
                "--allowed-tools",
                "read_file",
                "--resume",
                "sess-42"
            ]
        );

        let codex = make_runtime_full(
            AgentRuntimeKind::Codex,
            "cmd",
            vec!["exec", "-s", "{permission}", "-"],
            PromptDelivery::Stdin,
            vec![],
        );
        if let Some(codex) = codex {
            let mut req = request(dir.path().to_path_buf(), "p");
            req.permission = AgentPermissionPolicy::with_mode(AgentPermissionMode::FullAccess);
            let args = codex.build_args(&req);
            assert!(args.contains(&"danger-full-access".to_string()), "{args:?}");
            assert!(!args.iter().any(|a| a.contains("{session}")));
        }
        assert_eq!(
            permission_value(&AgentRuntimeKind::ClaudeCode, AgentPermissionMode::WorkspaceWrite),
            "acceptEdits"
        );
    }

    #[test]
    fn build_args_flattens_multiline_prompt_for_windows_batch_shim() {
        let rt = CliRuntime::new(
            AgentRuntimeDescriptor {
                id: "batch".into(),
                display_name: "Batch".into(),
                kind: AgentRuntimeKind::Custom,
                protocol: harness_capability::agent_runtime::AgentProtocol::Cli,
                command: "tool.cmd".into(),
                available: true,
                version: None,
                config_dir: None,
                roles: vec![],
                detail: String::new(),
            },
            CommandSpec {
                program: "tool.cmd".into(),
                args: vec!["run".into()],
                prompt_delivery: PromptDelivery::ArgLast,
                resume_args: vec![],
            },
            PathBuf::from("tool.cmd"),
        );
        let dir = tempfile::tempdir().unwrap();
        let req = request(dir.path().to_path_buf(), "line1\nline2\r\nline3");
        let args = rt.build_args(&req);
        let last = args.last().unwrap();
        if cfg!(windows) {
            assert!(!last.contains('\n') && !last.contains('\r'), "{last:?}");
            assert!(last.contains("line1 line2"));
        } else {
            assert!(last.contains('\n'));
        }
    }

    #[test]
    fn build_args_expands_auto_approve_only_for_writable_policy() {
        let rt = make_runtime_full(
            AgentRuntimeKind::OpenCode,
            "cmd",
            vec!["run", "--format", "json", "{auto_approve}"],
            PromptDelivery::Stdin,
            vec![],
        );
        let Some(rt) = rt else { return };
        let dir = tempfile::tempdir().unwrap();
        let mut req = request(dir.path().to_path_buf(), "p");
        req.permission = AgentPermissionPolicy::with_mode(AgentPermissionMode::WorkspaceWrite);
        let args = rt.build_args(&req);
        assert!(args.contains(&"--auto".to_string()), "{args:?}");
        req.permission = AgentPermissionPolicy::with_mode(AgentPermissionMode::ReadOnly);
        let args = rt.build_args(&req);
        assert!(!args.iter().any(|a| a == "--auto"), "{args:?}");
    }

    #[test]
    fn build_args_skips_empty_optional_tool_placeholders() {
        let rt = make_runtime_full(
            AgentRuntimeKind::Custom,
            "cmd",
            vec!["run", "{allowed_tools}", "--permission-mode", "{permission}"],
            PromptDelivery::Stdin,
            vec![],
        );
        let Some(rt) = rt else { return };
        let dir = tempfile::tempdir().unwrap();
        let req = request(dir.path().to_path_buf(), "p");
        let args = rt.build_args(&req);
        assert_eq!(args[0], "run");
        assert!(args.contains(&"--permission-mode".to_string()));
        assert!(!args.iter().any(|a| a == "{allowed_tools}" || a.is_empty()));
    }

}
