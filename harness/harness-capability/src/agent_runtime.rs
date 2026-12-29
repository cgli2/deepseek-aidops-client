//! 外部 Agent 运行时能力接缝（ADE 多 Agent 协作基座）。
//!
//! Definition 角色：只声明契约，不依赖任何具体外部产品（Codex / Claude Code /
//! Qoder / WorkBuddy / OpenCode）。Provider 层负责探测、协议协商（ACP 优先、CLI 降级）
//! 与进程监督；Consumer（ADE 编排器 / 工具 / UI）只依赖本文件的 trait。

use std::any::Any;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use harness_core::error::Result;

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentRuntimeKind {
    Codex,
    ClaudeCode,
    Qoder,
    WorkBuddy,
    CodeBuddy,
    #[serde(rename = "deepseek_harness")]
    DeepSeekHarness,
    OpenCode,
    Custom,
}

impl AgentRuntimeKind {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Codex => "Codex",
            Self::ClaudeCode => "Claude Code",
            Self::Qoder => "Qoder",
            Self::WorkBuddy => "WorkBuddy",
            Self::CodeBuddy => "CodeBuddy",
            Self::DeepSeekHarness => "DeepSeek Harness (dsh)",
            Self::OpenCode => "OpenCode",
            Self::Custom => "自定义 Agent",
        }
    }
}

/// 实际生效的接入协议：有标准协议走协议，没有则退化为受监督的 CLI 子进程。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentProtocol {
    Acp,
    Cli,
}

impl AgentProtocol {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Acp => "ACP",
            Self::Cli => "CLI",
        }
    }
}

/// ADE 任务角色。角色决定编排器如何为任务挑选外部 Agent。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentRole {
    Planning,
    Coding,
    Testing,
    Review,
    Integration,
}

impl AgentRole {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Planning => "规划",
            Self::Coding => "编码实施",
            Self::Testing => "测试验证",
            Self::Review => "评审",
            Self::Integration => "集成",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentRuntimeDescriptor {
    pub id: String,
    pub display_name: String,
    pub kind: AgentRuntimeKind,
    pub protocol: AgentProtocol,
    pub command: String,
    pub available: bool,
    pub version: Option<String>,
    /// 原生配置/登录态目录（只读复用，不复制凭据）。
    pub config_dir: Option<PathBuf>,
    pub roles: Vec<AgentRole>,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentTaskRequest {
    pub run_id: String,
    pub task_id: String,
    pub title: String,
    pub prompt: String,
    pub workspace: PathBuf,
    /// 共享上下文文件（编排器落盘的 context bundle / 前置任务产物）。
    pub context_files: Vec<PathBuf>,
    pub model: Option<String>,
    pub timeout_secs: Option<u64>,
    /// 续跑既有会话的原生会话 ID（ACP 走 session/load，CLI 走 --resume 等参数）。
    pub resume_session: Option<String>,
    /// 权限策略：透传为 CLI 权限开关或 ACP 权限请求裁决。
    #[serde(default)]
    pub permission: AgentPermissionPolicy,
}

/// 外部 Agent 权限档位（跨产品统一语义）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentPermissionMode {
    /// 只读：仅允许读取/检索类工具，写操作与命令执行需被拒绝。
    ReadOnly,
    /// 工作区写入：允许在目标工作区内编辑与执行必要命令（默认）。
    WorkspaceWrite,
    /// 完全访问：跳过大部分限制，仅用于显式授权的高风险任务。
    FullAccess,
}

impl AgentPermissionMode {
    pub fn label(&self) -> &'static str {
        match self {
            Self::ReadOnly => "只读",
            Self::WorkspaceWrite => "工作区写入",
            Self::FullAccess => "完全访问",
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::ReadOnly => "read_only",
            Self::WorkspaceWrite => "workspace_write",
            Self::FullAccess => "full_access",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "read_only" | "readonly" | "read-only" => Some(Self::ReadOnly),
            "workspace_write" | "workspace-write" | "write" => Some(Self::WorkspaceWrite),
            "full_access" | "full-access" | "full" | "bypass" => Some(Self::FullAccess),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentPermissionPolicy {
    pub mode: AgentPermissionMode,
    /// ACP 权限请求到达时是否在策略边界内自动放行；false 时未命中白名单的请求一律拒绝（fail closed）。
    #[serde(default = "default_auto_approve")]
    pub auto_approve_tools: bool,
    /// 显式允许的工具名（大小写不敏感，支持子串匹配，如 "read"）。
    #[serde(default)]
    pub allowed_tools: Vec<String>,
    /// 显式禁止的工具名（优先级高于允许列表与自动放行）。
    #[serde(default)]
    pub disallowed_tools: Vec<String>,
}

fn default_auto_approve() -> bool {
    true
}

impl Default for AgentPermissionPolicy {
    fn default() -> Self {
        Self {
            mode: AgentPermissionMode::WorkspaceWrite,
            auto_approve_tools: true,
            allowed_tools: Vec::new(),
            disallowed_tools: Vec::new(),
        }
    }
}

impl AgentPermissionPolicy {
    pub fn with_mode(mode: AgentPermissionMode) -> Self {
        Self {
            mode,
            ..Self::default()
        }
    }

    /// 判定是否允许某个工具执行。
    ///
    /// 规则顺序：黑名单 → 白名单（非空时仅放行命中项）→ 只读模式仅放行读取/检索类工具 →
    /// 其余按 `auto_approve_tools` 放行。
    pub fn allows_tool(&self, tool: &str) -> bool {
        let tool_lower = tool.to_lowercase();
        let matches = |list: &[String]| {
            list.iter().any(|entry| {
                let entry = entry.trim().to_lowercase();
                !entry.is_empty()
                    && (tool_lower.contains(&entry) || entry.contains(&tool_lower))
            })
        };
        if matches(&self.disallowed_tools) {
            return false;
        }
        if !self.allowed_tools.is_empty() {
            return matches(&self.allowed_tools);
        }
        if self.mode == AgentPermissionMode::ReadOnly {
            const READ_ONLY_HINTS: [&str; 12] = [
                "read", "search", "grep", "glob", "list", "ls", "view", "find", "cat", "diff",
                "status", "log",
            ];
            return READ_ONLY_HINTS.iter().any(|hint| tool_lower.contains(hint));
        }
        self.auto_approve_tools
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentRuntimeEvent {
    SessionStarted {
        runtime_id: String,
        session_id: Option<String>,
    },
    Status {
        message: String,
    },
    TextDelta {
        text: String,
    },
    ReasoningDelta {
        text: String,
    },
    ToolCall {
        name: String,
        input: String,
    },
    ToolResult {
        name: String,
        ok: bool,
        summary: String,
    },
    Artifact {
        path: String,
        kind: String,
    },
    Usage {
        input_tokens: u64,
        output_tokens: u64,
    },
    Finished {
        summary: String,
        session_id: Option<String>,
        artifacts: Vec<String>,
    },
    Failed {
        error: String,
    },
}

pub type AgentEventSink = Arc<dyn Fn(AgentRuntimeEvent) + Send + Sync>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentRunOutcome {
    pub ok: bool,
    pub summary: String,
    pub session_id: Option<String>,
    pub artifacts: Vec<String>,
    pub exit_code: Option<i32>,
    pub stderr_tail: String,
}

impl AgentRunOutcome {
    pub fn failed(message: impl Into<String>) -> Self {
        Self {
            ok: false,
            summary: String::new(),
            session_id: None,
            artifacts: Vec::new(),
            exit_code: None,
            stderr_tail: message.into(),
        }
    }
}

/// 外部 Agent 运行时（Provider 实现）。
#[async_trait]
pub trait ExternalAgentRuntime: Any + Send + Sync {
    fn descriptor(&self) -> AgentRuntimeDescriptor;

    /// 执行一次委托任务；过程事件实时经 `sink` 上报，便于编排器追踪与监督。
    async fn run(&self, request: AgentTaskRequest, sink: AgentEventSink)
    -> Result<AgentRunOutcome>;

    /// 取消运行中的任务（默认无状态实现保持兼容）。
    async fn cancel(&self, _run_id: &str) -> Result<()> {
        Ok(())
    }
}

/// 外部 Agent 运行时集合（Provider 注册进 AppContext 的服务）。
pub trait AgentRuntimeSet: Any + Send + Sync {
    fn descriptors(&self) -> Vec<AgentRuntimeDescriptor>;

    fn runtime(&self, id: &str) -> Option<Arc<dyn ExternalAgentRuntime>>;

    /// 按角色挑选可用运行时：优先 `preferred` 中的 id，其次按描述符顺序。
    fn select(&self, role: AgentRole, preferred: &[String]) -> Option<Arc<dyn ExternalAgentRuntime>> {
        for id in preferred {
            if let Some(runtime) = self.runtime(id) {
                if runtime.descriptor().available && runtime.descriptor().roles.contains(&role) {
                    return Some(runtime);
                }
            }
        }
        self.descriptors()
            .into_iter()
            .filter(|d| d.available && d.roles.contains(&role))
            .find_map(|d| self.runtime(&d.id))
    }

    /// 重新探测环境（例如用户刚刚安装了某个 CLI）。
    fn refresh(&self) {}

    /// 仅切换配置所属工作区（不隐式探测，调用方需随后显式 `refresh()`；默认无操作）。
    fn set_workspace(&self, _workspace: &std::path::Path) {}

    /// 当前配置所属工作区（默认未知；用于判断是否需要切换并刷新）。
    fn current_workspace(&self) -> Option<std::path::PathBuf> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn descriptor(id: &str, roles: Vec<AgentRole>, available: bool) -> AgentRuntimeDescriptor {
        AgentRuntimeDescriptor {
            id: id.into(),
            display_name: id.into(),
            kind: AgentRuntimeKind::Custom,
            protocol: AgentProtocol::Cli,
            command: id.into(),
            available,
            version: None,
            config_dir: None,
            roles,
            detail: String::new(),
        }
    }

    #[test]
    fn role_labels_are_human_readable() {
        assert_eq!(AgentRole::Coding.label(), "编码实施");
        assert_eq!(AgentProtocol::Acp.label(), "ACP");
    }

    #[test]
    fn permission_policy_enforces_blacklist_whitelist_and_readonly() {
        let read_only = AgentPermissionPolicy::with_mode(AgentPermissionMode::ReadOnly);
        assert!(read_only.allows_tool("read_file"));
        assert!(read_only.allows_tool("search"));
        assert!(!read_only.allows_tool("write_file"));
        assert!(!read_only.allows_tool("shell"));

        let mut whitelist = AgentPermissionPolicy::with_mode(AgentPermissionMode::WorkspaceWrite);
        whitelist.allowed_tools = vec!["write_file".into()];
        assert!(whitelist.allows_tool("write_file"));
        assert!(!whitelist.allows_tool("shell"));

        let mut blacklist = AgentPermissionPolicy::with_mode(AgentPermissionMode::FullAccess);
        blacklist.disallowed_tools = vec!["rm_rf".into()];
        assert!(!blacklist.allows_tool("rm_rf"));
        assert!(blacklist.allows_tool("write_file"));

        let mut no_auto = AgentPermissionPolicy::with_mode(AgentPermissionMode::WorkspaceWrite);
        no_auto.auto_approve_tools = false;
        assert!(!no_auto.allows_tool("write_file"));
    }

    #[test]
    fn permission_mode_roundtrip() {
        for mode in [
            AgentPermissionMode::ReadOnly,
            AgentPermissionMode::WorkspaceWrite,
            AgentPermissionMode::FullAccess,
        ] {
            assert_eq!(AgentPermissionMode::parse(mode.as_str()), Some(mode));
        }
        let policy = AgentPermissionPolicy::with_mode(AgentPermissionMode::ReadOnly);
        let json = serde_json::to_string(&policy).unwrap();
        let back: AgentPermissionPolicy = serde_json::from_str(&json).unwrap();
        assert_eq!(policy, back);
        // 旧请求缺省 permission 时回退默认工作区写入策略
        let request: AgentTaskRequest = serde_json::from_str(
            r#"{"run_id":"r","task_id":"t","title":"x","prompt":"p","workspace":"/tmp","context_files":[],"model":null,"timeout_secs":null,"resume_session":null}"#,
        )
        .unwrap();
        assert_eq!(request.permission.mode, AgentPermissionMode::WorkspaceWrite);
    }

    #[test]
    fn descriptor_roundtrip() {
        let d = descriptor("x", vec![AgentRole::Coding], true);
        let json = serde_json::to_string(&d).unwrap();
        let back: AgentRuntimeDescriptor = serde_json::from_str(&json).unwrap();
        assert_eq!(d, back);
    }
}
