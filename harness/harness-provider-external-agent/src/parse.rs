//! 异构 Agent CLI 输出 → 统一 `AgentRuntimeEvent` 的容错解析。
//!
//! 覆盖 Claude Code / Qoder 的 `stream-json`、Codex 的 `exec --json` 与
//! OpenCode 的 `run --format json`；无法识别的行退化为纯文本增量，保证健壮。

use harness_capability::agent_runtime::AgentRuntimeEvent;
use serde_json::Value;

#[derive(Debug, Default, Clone)]
pub struct ParsedLine {
    pub events: Vec<AgentRuntimeEvent>,
    pub session_id: Option<String>,
    pub summary_candidate: Option<String>,
    pub ok_hint: Option<bool>,
    pub failed: Option<String>,
}

pub fn parse_line(line: &str, runtime_id: &str) -> ParsedLine {
    let trimmed = line.trim();
    let mut out = ParsedLine::default();
    if trimmed.is_empty() {
        return out;
    }
    let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
        out.events.push(AgentRuntimeEvent::TextDelta {
            text: format!("{line}\n"),
        });
        return out;
    };
    parse_value(&value, runtime_id, &mut out);
    out
}

fn parse_value(value: &Value, runtime_id: &str, out: &mut ParsedLine) {
    let Some(obj) = value.as_object() else {
        return;
    };
    let kind = obj
        .get("type")
        .or_else(|| obj.get("event"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let subtype = obj.get("subtype").and_then(Value::as_str).unwrap_or_default();

    if let Some(session_id) = extract_session_id(obj) {
        out.session_id = Some(session_id.clone());
    }

    match (kind, subtype) {
        ("system", "init") => {
            let session_id = extract_session_id(obj);
            out.events.push(AgentRuntimeEvent::SessionStarted {
                runtime_id: runtime_id.to_string(),
                session_id,
            });
        }
        ("assistant", _) => parse_assistant(obj, out),
        ("user", _) => parse_tool_results(obj, out),
        ("result", _) | ("turn.completed", _) => {
            if kind == "result" {
                let is_error = obj.get("is_error").and_then(Value::as_bool).unwrap_or(false);
                let ok = !is_error && subtype != "error";
                out.ok_hint = Some(ok);
                if let Some(result) = obj.get("result").and_then(Value::as_str) {
                    out.summary_candidate = Some(result.to_string());
                }
                if let Some(session_id) = extract_session_id(obj) {
                    out.events.push(AgentRuntimeEvent::SessionStarted {
                        runtime_id: runtime_id.to_string(),
                        session_id: Some(session_id),
                    });
                }
            } else {
                parse_usage(obj, out);
            }
        }
        ("turn.started", _) => {}
        ("turn.failed", _) | ("error", _) => {
            let message = obj
                .get("error")
                .or_else(|| obj.get("message"))
                .map(stringify_message)
                .unwrap_or_else(|| "Agent 报告执行失败".to_string());
            out.failed = Some(message.clone());
            out.ok_hint = Some(false);
            out.events.push(AgentRuntimeEvent::Failed { error: message });
        }
        ("thread.started", _) => {
            let session_id = obj
                .get("thread_id")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            if session_id.is_some() {
                out.session_id = session_id.clone();
            }
            out.events.push(AgentRuntimeEvent::SessionStarted {
                runtime_id: runtime_id.to_string(),
                session_id,
            });
        }
        ("item.completed", _) | ("item.started", _) => parse_item(obj, kind, out),
        ("text", _) => {
            if let Some(part) = obj.get("part") {
                if let Some(text) = part.get("text").and_then(Value::as_str) {
                    out.events
                        .push(AgentRuntimeEvent::TextDelta { text: text.to_string() });
                    out.summary_candidate = Some(text.to_string());
                }
                if let Some(session) = part.get("sessionID").and_then(Value::as_str) {
                    out.session_id = Some(session.to_string());
                }
            }
        }
        ("reasoning", _) => {
            if let Some(text) = obj
                .get("part")
                .and_then(|p| p.get("text"))
                .and_then(Value::as_str)
            {
                out.events.push(AgentRuntimeEvent::ReasoningDelta {
                    text: text.to_string(),
                });
            }
        }
        ("tool_use", _) => {
            let part = obj.get("part").unwrap_or(value);
            let name = part
                .get("tool")
                .or_else(|| part.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("tool")
                .to_string();
            let input = part
                .get("state")
                .and_then(|s| s.get("input"))
                .or_else(|| part.get("input"))
                .map(|v| trim_json(v, 400))
                .unwrap_or_default();
            out.events.push(AgentRuntimeEvent::ToolCall { name, input });
            if let Some(state) = part.get("state") {
                let status = state.get("status").and_then(Value::as_str).unwrap_or("");
                if status == "completed" || status == "error" {
                    let output = state
                        .get("output")
                        .or_else(|| state.get("error"))
                        .map(|v| trim_json(v, 400))
                        .unwrap_or_default();
                    let name = part
                        .get("tool")
                        .or_else(|| part.get("name"))
                        .and_then(Value::as_str)
                        .unwrap_or("tool")
                        .to_string();
                    out.events.push(AgentRuntimeEvent::ToolResult {
                        name,
                        ok: status == "completed",
                        summary: output,
                    });
                }
            }
        }
        ("step_finish", _) | ("step-start", _) => {
            if kind == "step_finish" {
                if let Some(tokens) = obj.get("part").and_then(|p| p.get("tokens")) {
                    let input = tokens
                        .get("input")
                        .or_else(|| tokens.get("input_tokens"))
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    let output = tokens
                        .get("output")
                        .or_else(|| tokens.get("output_tokens"))
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    if input > 0 || output > 0 {
                        out.events.push(AgentRuntimeEvent::Usage {
                            input_tokens: input,
                            output_tokens: output,
                        });
                    }
                }
            }
        }
        _ => {
            // 未知结构化行：优先取常见文本字段，其次作为状态提示，避免吞掉信息。
            if let Some(text) = obj
                .get("text")
                .or_else(|| obj.get("message"))
                .or_else(|| obj.get("result"))
                .and_then(Value::as_str)
            {
                out.events.push(AgentRuntimeEvent::TextDelta {
                    text: format!("{text}\n"),
                });
            }
        }
    }
}

fn parse_assistant(obj: &serde_json::Map<String, Value>, out: &mut ParsedLine) {
    let Some(content) = obj
        .get("message")
        .and_then(|m| m.get("content"))
        .and_then(Value::as_array)
    else {
        if let Some(text) = obj
            .get("message")
            .and_then(|m| m.get("content"))
            .and_then(Value::as_str)
        {
            out.events.push(AgentRuntimeEvent::TextDelta {
                text: text.to_string(),
            });
            out.summary_candidate = Some(text.to_string());
        }
        return;
    };
    for item in content {
        let kind = item.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "text" => {
                if let Some(text) = item.get("text").and_then(Value::as_str) {
                    out.events.push(AgentRuntimeEvent::TextDelta {
                        text: text.to_string(),
                    });
                    out.summary_candidate = Some(text.to_string());
                }
            }
            "thinking" => {
                if let Some(text) = item
                    .get("thinking")
                    .or_else(|| item.get("text"))
                    .and_then(Value::as_str)
                {
                    out.events.push(AgentRuntimeEvent::ReasoningDelta {
                        text: text.to_string(),
                    });
                }
            }
            "tool_use" => {
                let name = item
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("tool")
                    .to_string();
                let input = item
                    .get("input")
                    .map(|v| trim_json(v, 400))
                    .unwrap_or_default();
                out.events.push(AgentRuntimeEvent::ToolCall { name, input });
            }
            _ => {}
        }
    }
}

fn parse_tool_results(obj: &serde_json::Map<String, Value>, out: &mut ParsedLine) {
    let Some(content) = obj
        .get("message")
        .and_then(|m| m.get("content"))
        .and_then(Value::as_array)
    else {
        return;
    };
    for item in content {
        if item.get("type").and_then(Value::as_str) != Some("tool_result") {
            continue;
        }
        let name = item
            .get("tool_use_id")
            .and_then(Value::as_str)
            .unwrap_or("tool")
            .to_string();
        let ok = !item
            .get("is_error")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let summary = item
            .get("content")
            .map(|v| trim_json(v, 400))
            .unwrap_or_default();
        out.events
            .push(AgentRuntimeEvent::ToolResult { name, ok, summary });
    }
}

fn parse_item(obj: &serde_json::Map<String, Value>, kind: &str, out: &mut ParsedLine) {
    let Some(item) = obj.get("item") else {
        return;
    };
    let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");
    let completed = kind == "item.completed";
    match item_type {
        "agent_message" | "message" => {
            if completed {
                if let Some(text) = item.get("text").and_then(Value::as_str) {
                    out.events.push(AgentRuntimeEvent::TextDelta {
                        text: text.to_string(),
                    });
                    out.summary_candidate = Some(text.to_string());
                }
            }
        }
        "reasoning" => {
            if completed {
                if let Some(text) = item.get("text").and_then(Value::as_str) {
                    out.events.push(AgentRuntimeEvent::ReasoningDelta {
                        text: text.to_string(),
                    });
                }
            }
        }
        "command_execution" => {
            let command = item
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            if !completed {
                out.events.push(AgentRuntimeEvent::ToolCall {
                    name: "shell".into(),
                    input: trim_text(&command, 400),
                });
            } else {
                let exit_code = item.get("exit_code").and_then(Value::as_i64).unwrap_or(0);
                let output = item
                    .get("aggregated_output")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                out.events.push(AgentRuntimeEvent::ToolResult {
                    name: "shell".into(),
                    ok: exit_code == 0,
                    summary: trim_text(output, 400),
                });
            }
        }
        "file_change" | "file_edit" => {
            if completed {
                if let Some(changes) = item.get("changes").and_then(Value::as_array) {
                    for change in changes {
                        if let Some(path) = change.get("path").and_then(Value::as_str) {
                            out.events.push(AgentRuntimeEvent::Artifact {
                                path: path.to_string(),
                                kind: "file_change".into(),
                            });
                        }
                    }
                }
            }
        }
        "error" => {
            if completed {
                let message = item
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("Agent 报告执行失败")
                    .to_string();
                out.failed = Some(message.clone());
                out.ok_hint = Some(false);
                out.events.push(AgentRuntimeEvent::Failed { error: message });
            }
        }
        _ => {}
    }
}

fn parse_usage(obj: &serde_json::Map<String, Value>, out: &mut ParsedLine) {
    if let Some(usage) = obj.get("usage") {
        let input = usage
            .get("input_tokens")
            .or_else(|| usage.get("input"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let output_tokens = usage
            .get("output_tokens")
            .or_else(|| usage.get("output"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        if input > 0 || output_tokens > 0 {
            out.events.push(AgentRuntimeEvent::Usage {
                input_tokens: input,
                output_tokens,
            });
        }
    }
}

fn extract_session_id(obj: &serde_json::Map<String, Value>) -> Option<String> {
    for key in ["session_id", "sessionId", "thread_id", "sessionID"] {
        if let Some(value) = obj.get(key).and_then(Value::as_str) {
            if !value.is_empty() {
                return Some(value.to_string());
            }
        }
    }
    None
}

fn stringify_message(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => trim_json(other, 400),
    }
}

fn trim_json(value: &Value, max_chars: usize) -> String {
    let text = match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    };
    trim_text(&text, max_chars)
}

fn trim_text(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= max_chars {
        trimmed.to_string()
    } else {
        let mut out: String = trimmed.chars().take(max_chars).collect();
        out.push('…');
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness_capability::agent_runtime::AgentRuntimeEvent;

    #[test]
    fn parses_claude_stream_json() {
        let init = parse_line(
            r#"{"type":"system","subtype":"init","session_id":"sess-1","cwd":"/w"}"#,
            "claude-code",
        );
        assert_eq!(init.session_id.as_deref(), Some("sess-1"));
        assert!(matches!(
            init.events[0],
            AgentRuntimeEvent::SessionStarted { .. }
        ));

        let assistant = parse_line(
            r#"{"type":"assistant","session_id":"sess-1","message":{"content":[{"type":"text","text":"hello"},{"type":"tool_use","name":"Read","input":{"path":"a.rs"}}]}}"#,
            "claude-code",
        );
        assert!(matches!(
            &assistant.events[0],
            AgentRuntimeEvent::TextDelta { text } if text == "hello"
        ));
        assert!(matches!(
            &assistant.events[1],
            AgentRuntimeEvent::ToolCall { name, .. } if name == "Read"
        ));

        let result = parse_line(
            r#"{"type":"result","subtype":"success","is_error":false,"result":"done","session_id":"sess-1"}"#,
            "claude-code",
        );
        assert_eq!(result.ok_hint, Some(true));
        assert_eq!(result.summary_candidate.as_deref(), Some("done"));
    }

    #[test]
    fn parses_codex_exec_json() {
        let started = parse_line(
            r#"{"type":"thread.started","thread_id":"thr-9"}"#,
            "codex",
        );
        assert_eq!(started.session_id.as_deref(), Some("thr-9"));
        let item = parse_line(
            r#"{"type":"item.completed","item":{"type":"agent_message","text":"已完成修改"}}"#,
            "codex",
        );
        assert_eq!(item.summary_candidate.as_deref(), Some("已完成修改"));
        let cmd = parse_line(
            r#"{"type":"item.completed","item":{"type":"command_execution","command":"cargo test","exit_code":0,"aggregated_output":"ok"}}"#,
            "codex",
        );
        assert!(matches!(
            &cmd.events[0],
            AgentRuntimeEvent::ToolResult { name, ok: true, .. } if name == "shell"
        ));
        let usage = parse_line(
            r#"{"type":"turn.completed","usage":{"input_tokens":12,"output_tokens":34}}"#,
            "codex",
        );
        assert!(matches!(
            usage.events[0],
            AgentRuntimeEvent::Usage {
                input_tokens: 12,
                output_tokens: 34
            }
        ));
    }

    #[test]
    fn parses_opencode_json_events() {
        let text = parse_line(
            r#"{"type":"text","part":{"text":"ok","sessionID":"oc-1"}}"#,
            "opencode",
        );
        assert!(matches!(&text.events[0], AgentRuntimeEvent::TextDelta { text } if text == "ok"));
        assert_eq!(text.session_id.as_deref(), Some("oc-1"));
        let tool = parse_line(
            r#"{"type":"tool_use","part":{"tool":"bash","state":{"status":"completed","input":{"command":"ls"},"output":"a.rs"}}}"#,
            "opencode",
        );
        assert!(matches!(
            &tool.events[0],
            AgentRuntimeEvent::ToolCall { name, .. } if name == "bash"
        ));
        assert!(matches!(
            &tool.events[1],
            AgentRuntimeEvent::ToolResult { ok: true, .. }
        ));
    }

    #[test]
    fn non_json_line_becomes_text_delta() {
        let parsed = parse_line("plain progress output", "custom");
        assert!(matches!(
            &parsed.events[0],
            AgentRuntimeEvent::TextDelta { text } if text.contains("plain progress")
        ));
    }

    #[test]
    fn failure_line_marks_failed() {
        let parsed = parse_line(
            r#"{"type":"turn.failed","error":{"message":"rate limited"}}"#,
            "codex",
        );
        assert_eq!(parsed.ok_hint, Some(false));
        assert!(parsed.failed.is_some());
    }
}
