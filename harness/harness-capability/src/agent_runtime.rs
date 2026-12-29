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
    pub resume_session: Option<String>,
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
    fn descriptor_roundtrip() {
        let d = descriptor("x", vec![AgentRole::Coding], true);
        let json = serde_json::to_string(&d).unwrap();
        let back: AgentRuntimeDescriptor = serde_json::from_str(&json).unwrap();
        assert_eq!(d, back);
    }
}
