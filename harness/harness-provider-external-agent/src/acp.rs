//! ACP（Agent Client Protocol）stdio JSON-RPC 客户端运行时，握手失败自动降级 CLI。

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use harness_capability::agent_runtime::{
    AgentEventSink, AgentPermissionMode, AgentPermissionPolicy, AgentRunOutcome,
    AgentRuntimeDescriptor, AgentRuntimeEvent, AgentTaskRequest, ExternalAgentRuntime,
};
use harness_core::error::{Error, Result};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Child;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::cli::CliRuntime;
use crate::presets::CommandSpec;

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30 * 60);

pub struct AcpRuntime {
    descriptor: AgentRuntimeDescriptor,
    spec: CommandSpec,
    program: PathBuf,
    fallback: Option<Arc<CliRuntime>>,
    cancel: Arc<Mutex<HashMap<String, CancellationToken>>>,
}

impl AcpRuntime {
    pub fn new(
        descriptor: AgentRuntimeDescriptor,
        spec: CommandSpec,
        program: PathBuf,
        fallback: Option<Arc<CliRuntime>>,
    ) -> Self {
        Self {
            descriptor,
            spec,
            program,
            fallback,
            cancel: Arc::new(Mutex::new(HashMap::new())),
        }
    }
}

#[async_trait]
impl ExternalAgentRuntime for AcpRuntime {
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
            self.cancel
                .lock()
                .unwrap()
                .insert(request.run_id.clone(), token.clone());
        }
        let result = self.run_inner(&request, sink.clone(), token).await;
        self.cancel.lock().unwrap().remove(&request.run_id);
        match result {
            Ok(outcome) => Ok(outcome),
            Err(acp_error) => {
                if let Some(fallback) = &self.fallback {
                    sink(AgentRuntimeEvent::Status {
                        message: format!(
                            "ACP 会话未成功（{}），自动降级 CLI 适配器",
                            acp_error
                        ),
                    });
                    fallback.run(request, sink).await
                } else {
                    sink(AgentRuntimeEvent::Failed {
                        error: acp_error.to_string(),
                    });
                    Ok(AgentRunOutcome::failed(acp_error.to_string()))
                }
            }
        }
    }

    async fn cancel(&self, run_id: &str) -> Result<()> {
        if let Some(token) = self.cancel.lock().unwrap().get(run_id) {
            token.cancel();
        }
        if let Some(fallback) = &self.fallback {
            fallback.cancel(run_id).await?;
        }
        Ok(())
    }
}

impl AcpRuntime {
    async fn run_inner(
        &self,
        request: &AgentTaskRequest,
        sink: AgentEventSink,
        cancel: CancellationToken,
    ) -> Result<AgentRunOutcome> {
        use tokio::process::Command;
        let mut command = Command::new(&self.program);
        command
            .args(&self.spec.args)
            .current_dir(&request.workspace)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(windows)]
        {
            command.creation_flags(0x0800_0000);
        }
        let mut child = command.spawn().map_err(|e| {
            Error::Subagent(format!(
                "启动 ACP 运行时 `{}` 失败: {e}",
                self.descriptor.id
            ))
        })?;

        let timeout = request
            .timeout_secs
            .filter(|s| *s > 0)
            .map(Duration::from_secs)
            .unwrap_or(DEFAULT_TIMEOUT);
        let deadline = tokio::time::Instant::now() + timeout;

        let outcome = self
            .converse(&mut child, request, &sink, deadline, cancel)
            .await;
        match outcome {
            Ok(outcome) => {
                if outcome.ok {
                    let _ = child.kill().await;
                }
                Ok(outcome)
            }
            Err(error) => {
                let _ = child.kill().await;
                Err(error)
            }
        }
    }

    async fn converse(
        &self,
        child: &mut Child,
        request: &AgentTaskRequest,
        sink: &AgentEventSink,
        deadline: tokio::time::Instant,
        cancel: CancellationToken,
    ) -> Result<AgentRunOutcome> {
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| Error::Subagent("ACP stdin 不可用".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| Error::Subagent("ACP stdout 不可用".into()))?;
        let mut reader = BufReader::new(stdout).lines();

        sink(AgentRuntimeEvent::SessionStarted {
            runtime_id: self.descriptor.id.clone(),
            session_id: None,
        });
        sink(AgentRuntimeEvent::Status {
            message: "正在与 Agent 建立 ACP 会话".into(),
        });

        // 1. initialize
        send(
            &mut stdin,
            &json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": 1,
                    "clientCapabilities": {
                        "fs": { "readTextFile": false, "writeTextFile": false },
                        "terminal": false
                    }
                }
            }),
        )
        .await?;
        let _init = expect_response(&mut reader, 1, deadline, &cancel).await?;

        // 2. 建立或恢复会话：优先 ACP session/load 续跑，失败回退 session/new。
        let session_id = establish_session(
            &mut stdin,
            &mut reader,
            request.resume_session.as_deref(),
            &request.workspace,
            sink,
            deadline,
            &cancel,
        )
        .await?;
        sink(AgentRuntimeEvent::SessionStarted {
            runtime_id: self.descriptor.id.clone(),
            session_id: Some(session_id.clone()),
        });

        // 3. session/prompt
        send(
            &mut stdin,
            &json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "session/prompt",
                "params": {
                    "sessionId": session_id,
                    "prompt": [{ "type": "text", "text": request.prompt }]
                }
            }),
        )
        .await?;

        let mut accumulated = String::new();
        let mut artifacts: Vec<String> = Vec::new();
        let final_stop_reason: Option<String> = loop {
            let line = read_line(&mut reader, deadline, &cancel).await?;
            let Some(line) = line else {
                return Err(Error::Subagent("ACP 进程在响应前退出".into()));
            };
            let value: Value = match serde_json::from_str(&line) {
                Ok(v) => v,
                Err(_) => continue,
            };
            // 服务端请求（任意 id 类型）：权限请求按策略裁决，未知请求回错误避免阻塞。
            if value.get("method").is_some() {
                if value.get("id").is_some() {
                    answer_server_request(&mut stdin, &value, &request.permission, sink).await?;
                } else if value.get("method").and_then(Value::as_str) == Some("session/update") {
                    if let Some(update) = value.get("params").and_then(|p| p.get("update")) {
                        for event in map_update(update) {
                            if let AgentRuntimeEvent::TextDelta { text } = &event {
                                accumulated.push_str(text);
                            }
                            if let AgentRuntimeEvent::Artifact { path, .. } = &event {
                                if !artifacts.contains(path) {
                                    artifacts.push(path.clone());
                                }
                            }
                            sink(event);
                        }
                    }
                }
                continue;
            }
            // prompt 响应
            if value.get("id").and_then(Value::as_i64) == Some(3) {
                if let Some(error) = value.get("error") {
                    return Err(Error::Subagent(format!("ACP prompt 失败: {error}")));
                }
                break value
                    .get("result")
                    .and_then(|r| r.get("stopReason").or_else(|| r.get("stop_reason")))
                    .and_then(Value::as_str)
                    .map(ToString::to_string);
            }
        };

        let stop_reason = final_stop_reason.unwrap_or_else(|| "end_turn".into());
        let ok = !matches!(stop_reason.as_str(), "cancelled" | "error" | "refusal");
        let summary = accumulated.trim().to_string();
        if ok {
            sink(AgentRuntimeEvent::Finished {
                summary: summary.clone(),
                session_id: Some(session_id.clone()),
                artifacts: artifacts.clone(),
            });
        } else {
            sink(AgentRuntimeEvent::Failed {
                error: format!("ACP 会话结束原因: {stop_reason}"),
            });
        }
        Ok(AgentRunOutcome {
            ok,
            summary,
            session_id: Some(session_id),
            artifacts,
            exit_code: None,
            stderr_tail: if ok {
                String::new()
            } else {
                format!("stopReason={stop_reason}")
            },
        })
    }
}

async fn send(stdin: &mut tokio::process::ChildStdin, message: &Value) -> Result<()> {
    let mut line = serde_json::to_string(message)?;
    line.push('\n');
    stdin
        .write_all(line.as_bytes())
        .await
        .map_err(|e| Error::Subagent(format!("写入 ACP 请求失败: {e}")))?;
    stdin.flush().await?;
    Ok(())
}

async fn read_line(
    reader: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    deadline: tokio::time::Instant,
    cancel: &CancellationToken,
) -> Result<Option<String>> {
    tokio::select! {
        _ = tokio::time::sleep_until(deadline) => Err(Error::Subagent("ACP 会话超时".into())),
        _ = cancel.cancelled() => Err(Error::Subagent("ACP 会话已取消".into())),
        line = reader.next_line() => line.map_err(|e| Error::Subagent(format!("读取 ACP 输出失败: {e}"))),
    }
}

/// 构造 ACP 会话建立请求：有 resume 时优先 session/load（恢复），否则 session/new。
pub fn build_session_request(resume_session: Option<&str>, workspace: &std::path::Path) -> (String, Value) {
    match resume_session.map(str::trim).filter(|s| !s.is_empty()) {
        Some(session_id) => (
            "session/load".into(),
            json!({
                "sessionId": session_id,
                "cwd": workspace.to_string_lossy(),
                "mcpServers": []
            }),
        ),
        None => (
            "session/new".into(),
            json!({
                "cwd": workspace.to_string_lossy(),
                "mcpServers": []
            }),
        ),
    }
}

async fn establish_session(
    stdin: &mut tokio::process::ChildStdin,
    reader: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    resume_session: Option<&str>,
    workspace: &std::path::Path,
    sink: &AgentEventSink,
    deadline: tokio::time::Instant,
    cancel: &CancellationToken,
) -> Result<String> {
    if let Some(resume_id) = resume_session.map(str::trim).filter(|s| !s.is_empty()) {
        let (method, params) = build_session_request(Some(resume_id), workspace);
        send(
            stdin,
            &json!({"jsonrpc": "2.0", "id": 2, "method": method, "params": params}),
        )
        .await?;
        match expect_outcome(reader, 2, deadline, cancel).await? {
            Ok(value) => {
                let id = value
                    .get("result")
                    .and_then(|r| r.get("sessionId").or_else(|| r.get("session_id")))
                    .and_then(Value::as_str)
                    .map(ToString::to_string)
                    .unwrap_or_else(|| resume_id.to_string());
                sink(AgentRuntimeEvent::Status {
                    message: format!("ACP 已恢复会话 {id}"),
                });
                return Ok(id);
            }
            Err(error) => {
                sink(AgentRuntimeEvent::Status {
                    message: format!("ACP 会话恢复失败（{error}），改为新建会话"),
                });
            }
        }
    }
    let (method, params) = build_session_request(None, workspace);
    send(
        stdin,
        &json!({"jsonrpc": "2.0", "id": 2, "method": method, "params": params}),
    )
    .await?;
    let session = expect_response(reader, 2, deadline, cancel).await?;
    session
        .get("result")
        .and_then(|r| r.get("sessionId").or_else(|| r.get("session_id")))
        .and_then(Value::as_str)
        .map(ToString::to_string)
        .ok_or_else(|| Error::Subagent("ACP session/new 未返回 sessionId".into()))
}

async fn expect_outcome(
    reader: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    id: i64,
    deadline: tokio::time::Instant,
    cancel: &CancellationToken,
) -> Result<std::result::Result<Value, String>> {
    loop {
        let Some(line) = read_line(reader, deadline, cancel).await? else {
            return Err(Error::Subagent("ACP 进程在握手阶段退出".into()));
        };
        let Ok(value) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if value.get("id").and_then(Value::as_i64) == Some(id) && value.get("method").is_none() {
            if let Some(error) = value.get("error") {
                return Ok(Err(error.to_string()));
            }
            return Ok(Ok(value));
        }
    }
}

async fn expect_response(
    reader: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    id: i64,
    deadline: tokio::time::Instant,
    cancel: &CancellationToken,
) -> Result<Value> {
    match expect_outcome(reader, id, deadline, cancel).await? {
        Ok(value) => Ok(value),
        Err(error) => Err(Error::Subagent(format!("ACP 握手被拒绝: {error}"))),
    }
}

/// 根据权限策略生成 ACP 权限请求响应，返回 `(响应 JSON, 目标工具描述, 是否放行)`。
pub fn permission_response(
    params: &Value,
    policy: &AgentPermissionPolicy,
    request_id: &Value,
) -> (Value, String, bool) {
    let target = describe_permission_target(params);
    let allowed = policy.allows_tool(&target);
    let cancelled = json!({
        "jsonrpc": "2.0",
        "id": request_id,
        "result": { "outcome": { "outcome": "cancelled" } }
    });
    if !allowed {
        return (cancelled, target, false);
    }
    let Some(options) = params.get("options").and_then(Value::as_array) else {
        return (cancelled, target, false);
    };
    let pick = |predicate: &dyn Fn(&str) -> bool| -> Option<Value> {
        options
            .iter()
            .find(|option| {
                option
                    .get("kind")
                    .and_then(Value::as_str)
                    .is_some_and(predicate)
            })
            .and_then(|option| option.get("optionId"))
            .cloned()
    };
    let option_id = pick(&|kind| kind == "allow_once")
        .or_else(|| pick(&|kind| kind == "allow_always"))
        .or_else(|| pick(&|kind| kind.starts_with("allow")))
        .or_else(|| {
            if policy.mode == AgentPermissionMode::FullAccess {
                options.first().and_then(|option| option.get("optionId")).cloned()
            } else {
                None
            }
        });
    match option_id {
        Some(option_id) => (
            json!({
                "jsonrpc": "2.0",
                "id": request_id,
                "result": { "outcome": { "outcome": "selected", "optionId": option_id } }
            }),
            target,
            true,
        ),
        None => (cancelled, target, false),
    }
}

fn describe_permission_target(params: &Value) -> String {
    let tool_call = params.get("toolCall").or_else(|| params.get("tool_call"));
    let candidates = [
        tool_call.and_then(|t| t.get("title")),
        tool_call.and_then(|t| t.get("name")),
        params.get("title"),
        params.get("tool"),
    ];
    for candidate in candidates.into_iter().flatten() {
        if let Some(text) = candidate.as_str() {
            if !text.trim().is_empty() {
                return text.trim().to_string();
            }
        }
    }
    tool_call
        .and_then(|t| t.get("toolCallId"))
        .and_then(Value::as_str)
        .unwrap_or("unknown_tool")
        .to_string()
}

async fn answer_server_request(
    stdin: &mut tokio::process::ChildStdin,
    value: &Value,
    policy: &AgentPermissionPolicy,
    sink: &AgentEventSink,
) -> Result<()> {
    let id = value.get("id").cloned().unwrap_or(Value::Null);
    let method = value.get("method").and_then(Value::as_str).unwrap_or("");
    if method == "session/request_permission" {
        let params = value.get("params").cloned().unwrap_or(Value::Null);
        let (response, target, allowed) = permission_response(&params, policy, &id);
        sink(AgentRuntimeEvent::Status {
            message: format!(
                "ACP 权限请求：{target} → {}（策略：{}）",
                if allowed { "允许" } else { "拒绝" },
                policy.mode.label()
            ),
        });
        send(stdin, &response).await?;
    } else {
        let response = json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": -32601, "message": format!("unsupported method: {method}") }
        });
        send(stdin, &response).await?;
    }
    Ok(())
}

/// 把 ACP `session/update` 的 update 对象映射为统一事件。
pub fn map_update(update: &Value) -> Vec<AgentRuntimeEvent> {
    let kind = update
        .get("sessionUpdate")
        .or_else(|| update.get("session_update"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    match kind {
        "agent_message_chunk" => {
            let text = update
                .get("content")
                .and_then(|c| c.get("text"))
                .or_else(|| update.get("text"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            vec![AgentRuntimeEvent::TextDelta {
                text: text.to_string(),
            }]
        }
        "agent_thought_chunk" => {
            let text = update
                .get("content")
                .and_then(|c| c.get("text"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            vec![AgentRuntimeEvent::ReasoningDelta {
                text: text.to_string(),
            }]
        }
        "tool_call" => {
            let name = update
                .get("title")
                .or_else(|| update.get("name"))
                .or_else(|| update.get("toolCallId"))
                .and_then(Value::as_str)
                .unwrap_or("tool")
                .to_string();
            let input = update
                .get("rawInput")
                .map(|v| trim_json(v, 400))
                .unwrap_or_default();
            vec![AgentRuntimeEvent::ToolCall { name, input }]
        }
        "tool_call_update" => {
            let status = update
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if matches!(status, "completed" | "failed") {
                let name = update
                    .get("title")
                    .or_else(|| update.get("toolCallId"))
                    .and_then(Value::as_str)
                    .unwrap_or("tool")
                    .to_string();
                let summary = update
                    .get("content")
                    .map(|v| trim_json(v, 400))
                    .unwrap_or_default();
                vec![AgentRuntimeEvent::ToolResult {
                    name,
                    ok: status == "completed",
                    summary,
                }]
            } else {
                Vec::new()
            }
        }
        "plan" => vec![AgentRuntimeEvent::Status {
            message: "Agent 更新了执行计划".into(),
        }],
        _ => Vec::new(),
    }
}

fn trim_json(value: &Value, max_chars: usize) -> String {
    let text = value
        .as_str()
        .map(ToString::to_string)
        .unwrap_or_else(|| value.to_string());
    if text.chars().count() <= max_chars {
        text
    } else {
        let mut out: String = text.chars().take(max_chars).collect();
        out.push('…');
        out
    }
}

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
    use crate::presets::PromptDelivery;

    #[test]
    fn maps_message_and_thought_chunks() {
        let events = map_update(&json!({
            "sessionUpdate": "agent_message_chunk",
            "content": { "type": "text", "text": "hi" }
        }));
        assert!(matches!(&events[0], AgentRuntimeEvent::TextDelta { text } if text == "hi"));
        let events = map_update(&json!({
            "sessionUpdate": "agent_thought_chunk",
            "content": { "type": "text", "text": "thinking" }
        }));
        assert!(matches!(&events[0], AgentRuntimeEvent::ReasoningDelta { text } if text == "thinking"));
    }

    #[test]
    fn maps_tool_call_lifecycle() {
        let call = map_update(&json!({
            "sessionUpdate": "tool_call",
            "title": "read_file",
            "rawInput": { "path": "a.rs" }
        }));
        assert!(matches!(&call[0], AgentRuntimeEvent::ToolCall { name, .. } if name == "read_file"));
        let done = map_update(&json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "t1",
            "status": "completed",
            "content": "ok"
        }));
        assert!(matches!(&done[0], AgentRuntimeEvent::ToolResult { ok: true, .. }));
    }

    #[test]
    fn acp_runtime_without_fallback_reports_failed_outcome() {
        // 用不存在的二进制验证失败路径不会 panic（外层降级逻辑由 fallback 测试覆盖）。
        let rt = AcpRuntime::new(
            AgentRuntimeDescriptor {
                id: "acp-test".into(),
                display_name: "ACP Test".into(),
                kind: harness_capability::agent_runtime::AgentRuntimeKind::Custom,
                protocol: harness_capability::agent_runtime::AgentProtocol::Acp,
                command: "definitely-not-a-binary".into(),
                available: false,
                version: None,
                config_dir: None,
                roles: vec![],
                detail: String::new(),
            },
            CommandSpec {
                program: "definitely-not-a-binary".into(),
                args: vec![],
                prompt_delivery: PromptDelivery::Stdin,
                resume_args: vec![],
            },
            PathBuf::from("definitely-not-a-binary"),
            None,
        );
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let outcome = runtime.block_on(async {
            rt.run(
                AgentTaskRequest {
                    run_id: "r".into(),
                    task_id: "t".into(),
                    title: "t".into(),
                    prompt: "p".into(),
                    workspace: std::env::temp_dir(),
                    context_files: vec![],
                    model: None,
                    timeout_secs: Some(2),
                    resume_session: None,
                    permission: AgentPermissionPolicy::default(),
                },
                Arc::new(|_| {}),
            )
            .await
            .unwrap()
        });
        assert!(!outcome.ok);
    }
    #[test]
    fn session_request_prefers_load_when_resuming() {
        let cwd = std::path::Path::new("/work/space");
        let (method, params) = build_session_request(None, cwd);
        assert_eq!(method, "session/new");
        assert_eq!(params["cwd"], "/work/space");
        let (method, params) = build_session_request(Some("sess-9"), cwd);
        assert_eq!(method, "session/load");
        assert_eq!(params["sessionId"], "sess-9");
        assert_eq!(params["cwd"], "/work/space");
    }

    #[test]
    fn permission_response_enforces_mode_and_lists() {
        let params = json!({
            "toolCall": { "toolCallId": "t1", "title": "write_file" },
            "options": [
                { "optionId": "allow", "kind": "allow_once" },
                { "optionId": "always", "kind": "allow_always" },
                { "optionId": "reject", "kind": "reject_once" }
            ]
        });
        let ws = AgentPermissionPolicy::with_mode(AgentPermissionMode::WorkspaceWrite);
        let (response, target, allowed) = permission_response(&params, &ws, &json!("perm-1"));
        assert!(allowed);
        assert_eq!(target, "write_file");
        assert_eq!(response["result"]["outcome"]["outcome"], "selected");
        assert_eq!(response["result"]["outcome"]["optionId"], "allow");

        let read_only = AgentPermissionPolicy::with_mode(AgentPermissionMode::ReadOnly);
        let (response, _, allowed) = permission_response(&params, &read_only, &json!(7));
        assert!(!allowed);
        assert_eq!(response["result"]["outcome"]["outcome"], "cancelled");

        let read_params = json!({
            "toolCall": { "title": "read_file" },
            "options": [{ "optionId": "allow", "kind": "allow_once" }]
        });
        let (_, _, allowed) = permission_response(&read_params, &read_only, &json!(8));
        assert!(allowed);

        let mut deny_writes = AgentPermissionPolicy::with_mode(AgentPermissionMode::FullAccess);
        deny_writes.disallowed_tools = vec!["write_file".into()];
        let (response, _, allowed) = permission_response(&params, &deny_writes, &json!(9));
        assert!(!allowed);
        assert_eq!(response["result"]["outcome"]["outcome"], "cancelled");
    }

}
