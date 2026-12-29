//! 轻量 MCP（Model Context Protocol）resources 客户端：从配置的 stdio MCP Server
//! 拉取资源摘录注入 ADE 共享上下文；完整内容写入运行目录 `mcp-resources.json`。
//!
//! 配置位置：`<workspace>/.harness/ade/mcp.json`（可用 `HARNESS_ADE_MCP_CONFIG` 覆盖）：
//! ```json
//! { "servers": [{ "name": "docs", "command": "python", "args": ["-I", "server.py"],
//!                 "resource_filters": ["mem://*"], "max_resources": 8 }] }
//! ```
//! 任何 Server 失败只产生告警并降级，不阻断 ADE 主流程。

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use harness_core::error::{Error, Result};

use super::models::{McpResourceRef, now_ms};

pub const MCP_CONFIG_REL: &str = ".harness/ade/mcp.json";

fn default_timeout() -> u64 {
    10
}

fn default_max_resources() -> usize {
    8
}

fn default_max_resource_chars() -> usize {
    2_000
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServerConfig {
    pub name: String,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default = "default_timeout")]
    pub timeout_secs: u64,
    #[serde(default = "default_max_resources")]
    pub max_resources: usize,
    #[serde(default = "default_max_resource_chars")]
    pub max_resource_chars: usize,
    /// 资源 URI 过滤：精确匹配或前缀通配（如 `mem://*`）；为空表示全部（受 max_resources 约束）。
    #[serde(default)]
    pub resource_filters: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpConfig {
    #[serde(default)]
    pub servers: Vec<McpServerConfig>,
}

pub fn config_path(workspace: &Path) -> PathBuf {
    if let Ok(custom) = std::env::var("HARNESS_ADE_MCP_CONFIG") {
        let trimmed = custom.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    workspace.join(MCP_CONFIG_REL)
}

pub fn load_config(workspace: &Path) -> Result<Option<McpConfig>> {
    let path = config_path(workspace);
    if !path.is_file() {
        return Ok(None);
    }
    let text = fs::read_to_string(&path)
        .map_err(|e| Error::Runtime(format!("读取 MCP 配置 {} 失败: {e}", path.display())))?;
    let config: McpConfig = serde_json::from_str(&text).map_err(Error::Serde)?;
    Ok(Some(config))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceDescriptor {
    pub uri: String,
    pub name: String,
    pub mime_type: String,
}

/// 解析 `resources/list` 响应中的 resources 数组。
pub fn parse_resources_list(response: &Value) -> Vec<ResourceDescriptor> {
    response
        .get("result")
        .and_then(|result| result.get("resources"))
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    let uri = item.get("uri").and_then(Value::as_str)?.to_string();
                    let name = item
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or(&uri)
                        .to_string();
                    let mime_type = item
                        .get("mimeType")
                        .or_else(|| item.get("mime_type"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    Some(ResourceDescriptor {
                        uri,
                        name,
                        mime_type,
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

pub fn filter_resources(
    resources: Vec<ResourceDescriptor>,
    filters: &[String],
    max: usize,
) -> Vec<ResourceDescriptor> {
    resources
        .into_iter()
        .filter(|resource| {
            filters.is_empty()
                || filters.iter().any(|filter| {
                    let filter = filter.trim();
                    if let Some(prefix) = filter.strip_suffix('*') {
                        resource.uri.starts_with(prefix)
                    } else {
                        resource.uri == filter
                    }
                })
        })
        .take(max.max(1))
        .collect()
}

/// 解析 `resources/read` 响应中的文本内容（忽略二进制 blob）。
pub fn parse_resource_text(response: &Value) -> String {
    let Some(contents) = response
        .get("result")
        .and_then(|result| result.get("contents"))
        .and_then(Value::as_array)
    else {
        return String::new();
    };
    let mut out = String::new();
    for content in contents {
        if let Some(text) = content.get("text").and_then(Value::as_str) {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(text);
        }
    }
    out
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

async fn send(stdin: &mut tokio::process::ChildStdin, message: &Value) -> Result<()> {
    let mut line = serde_json::to_string(message)?;
    line.push('\n');
    stdin
        .write_all(line.as_bytes())
        .await
        .map_err(|e| Error::Runtime(format!("写入 MCP 请求失败: {e}")))?;
    stdin.flush().await?;
    Ok(())
}

async fn read_response(
    reader: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    stdin: &mut tokio::process::ChildStdin,
    id: i64,
) -> Result<Value> {
    loop {
        let Some(line) = reader
            .next_line()
            .await
            .map_err(|e| Error::Runtime(format!("读取 MCP 输出失败: {e}")))?
        else {
            return Err(Error::Runtime("MCP 进程提前退出".into()));
        };
        let Ok(value) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if value.get("method").is_some() {
            // 服务端请求/通知：请求回错误避免阻塞，通知忽略。
            if let Some(request_id) = value.get("id") {
                let response = json!({
                    "jsonrpc": "2.0",
                    "id": request_id,
                    "error": { "code": -32601, "message": "client does not implement server requests" }
                });
                let _ = send(stdin, &response).await;
            }
            continue;
        }
        if value.get("id").and_then(Value::as_i64) == Some(id) {
            if let Some(error) = value.get("error") {
                return Err(Error::Runtime(format!("MCP 错误响应: {error}")));
            }
            return Ok(value);
        }
    }
}

async fn fetch_server(
    workspace: &Path,
    server: &McpServerConfig,
) -> Result<Vec<McpResourceRef>> {
    use tokio::process::Command;
    let mut command = Command::new(&server.command);
    command
        .args(&server.args)
        .current_dir(workspace)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    for (key, value) in &server.env {
        command.env(key, value);
    }
    #[cfg(windows)]
    {
        command.creation_flags(0x0800_0000);
    }
    let mut child = command
        .spawn()
        .map_err(|e| Error::Runtime(format!("启动 MCP Server `{}` 失败: {e}", server.name)))?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| Error::Runtime("MCP stdin 不可用".into()))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| Error::Runtime("MCP stdout 不可用".into()))?;
    let mut reader = BufReader::new(stdout).lines();

    let exchange = async {
        send(
            &mut stdin,
            &json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2024-11-05",
                    "capabilities": {},
                    "clientInfo": { "name": "aidops-ade", "version": env!("CARGO_PKG_VERSION") }
                }
            }),
        )
        .await?;
        let _init = read_response(&mut reader, &mut stdin, 1).await?;
        send(
            &mut stdin,
            &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        )
        .await?;
        send(
            &mut stdin,
            &json!({ "jsonrpc": "2.0", "id": 2, "method": "resources/list", "params": {} }),
        )
        .await?;
        let list = read_response(&mut reader, &mut stdin, 2).await?;
        let resources = filter_resources(
            parse_resources_list(&list),
            &server.resource_filters,
            server.max_resources,
        );
        let mut refs = Vec::new();
        for (index, resource) in resources.into_iter().enumerate() {
            let request_id = 3 + index as i64;
            send(
                &mut stdin,
                &json!({
                    "jsonrpc": "2.0",
                    "id": request_id,
                    "method": "resources/read",
                    "params": { "uri": resource.uri }
                }),
            )
            .await?;
            let response = match read_response(&mut reader, &mut stdin, request_id).await {
                Ok(response) => response,
                Err(_) => continue,
            };
            let text = parse_resource_text(&response);
            if text.trim().is_empty() {
                continue;
            }
            refs.push(McpResourceRef {
                server: server.name.clone(),
                uri: resource.uri,
                name: resource.name,
                mime_type: resource.mime_type,
                excerpt: truncate_chars(text.trim(), server.max_resource_chars.max(64)),
                chars: text.chars().count(),
            });
        }
        Ok::<Vec<McpResourceRef>, Error>(refs)
    };
    let result = tokio::time::timeout(
        Duration::from_secs(server.timeout_secs.max(1)),
        exchange,
    )
    .await;
    let _ = child.kill().await;
    match result {
        Ok(Ok(refs)) => Ok(refs),
        Ok(Err(error)) => Err(error),
        Err(_) => Err(Error::Runtime(format!(
            "MCP Server `{}` 超时（{} 秒）",
            server.name, server.timeout_secs
        ))),
    }
}

/// 拉取所有配置 MCP Server 的资源摘录；失败服务器只记入告警列表。
pub async fn load_mcp_resources(workspace: &Path) -> (Vec<McpResourceRef>, Vec<String>) {
    let config = match load_config(workspace) {
        Ok(Some(config)) => config,
        Ok(None) => return (Vec::new(), Vec::new()),
        Err(error) => {
            return (
                Vec::new(),
                vec![format!("MCP 配置加载失败: {error}（{}）", now_ms())],
            );
        }
    };
    let mut resources = Vec::new();
    let mut warnings = Vec::new();
    for server in &config.servers {
        if server.name.trim().is_empty() || server.command.trim().is_empty() {
            warnings.push("忽略缺少 name/command 的 MCP Server 配置".into());
            continue;
        }
        match fetch_server(workspace, server).await {
            Ok(mut refs) => resources.append(&mut refs),
            Err(error) => warnings.push(format!("MCP Server `{}` 不可用: {error}", server.name)),
        }
    }
    (resources, warnings)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_filters_resources() {
        let response = json!({
            "result": { "resources": [
                {"uri": "mem://docs/a", "name": "A", "mimeType": "text/plain"},
                {"uri": "mem://docs/b", "name": "B"},
                {"uri": "file:///c", "name": "C"}
            ]}
        });
        let resources = parse_resources_list(&response);
        assert_eq!(resources.len(), 3);
        let filtered = filter_resources(resources, &["mem://docs/*".into()], 8);
        assert_eq!(filtered.len(), 2);
        assert!(filtered.iter().all(|r| r.uri.starts_with("mem://docs/")));
        let maxed = filter_resources(parse_resources_list(&response), &[], 2);
        assert_eq!(maxed.len(), 2);
    }

    #[test]
    fn parses_resource_read_text() {
        let response = json!({
            "result": { "contents": [
                {"uri": "mem://a", "mimeType": "text/plain", "text": "hello"},
                {"uri": "mem://b", "blob": "AAAA"}
            ]}
        });
        assert_eq!(parse_resource_text(&response), "hello");
    }

    #[test]
    fn config_roundtrip_and_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path().join(".harness/ade");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::write(
            config_dir.join("mcp.json"),
            r#"{"servers":[{"name":"docs","command":"python","args":["-I","srv.py"],"resource_filters":["mem://*"]}]}"#,
        )
        .unwrap();
        let config = load_config(dir.path()).unwrap().unwrap();
        assert_eq!(config.servers.len(), 1);
        let server = &config.servers[0];
        assert_eq!(server.timeout_secs, 10);
        assert_eq!(server.max_resources, 8);
        assert_eq!(server.max_resource_chars, 2000);
    }
}
