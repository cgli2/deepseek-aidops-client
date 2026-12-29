//! harness-provider-external-agent：外部 Agent 运行时 Provider。
//!
//! 统一接入 Codex CLI / Claude Code / Qoder CLI / WorkBuddy / OpenCode：
//! - 自动探测本机命令与原生配置目录（只读复用登录态与模型配置）；
//! - 标准协议（ACP）优先，握手失败或未提供时自动降级为受监督 CLI 子进程；
//! - 输出解析为统一 `AgentRuntimeEvent` 事件流，供 ADE 编排器追踪与监督。

pub mod acp;
pub mod cli;
pub mod detect;
pub mod parse;
pub mod presets;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use harness_capability::agent_runtime::{
    AgentProtocol, AgentRole, AgentRuntimeDescriptor, AgentRuntimeKind, AgentRuntimeSet,
    ExternalAgentRuntime,
};

use crate::acp::AcpRuntime;
use crate::cli::CliRuntime;
use crate::detect::{ResolvedAgent, describe, home_dir, resolve_agent};
use crate::presets::{AgentOverride, AgentPreset, builtin_presets, load_overrides};

/// 工作区级外部 Agent 注册表（实现 `AgentRuntimeSet` 服务）。
pub struct ExternalAgentProvider {
    workspace: RwLock<PathBuf>,
    descriptors: RwLock<Vec<AgentRuntimeDescriptor>>,
    runtimes: RwLock<HashMap<String, Arc<dyn ExternalAgentRuntime>>>,
}

impl ExternalAgentProvider {
    /// 探测当前工作区可用的外部 Agent。覆盖配置来自 `~/.harness/agents.json`、
    /// `<workspace>/.harness/agents.json` 与 `HARNESS_AGENTS_CONFIG`。
    pub fn discover(workspace: &Path) -> Arc<Self> {
        let home = home_dir();
        let overrides = load_overrides(workspace, home.as_deref());
        let mut presets = builtin_presets();
        let custom_overrides: Vec<AgentOverride> = overrides
            .iter()
            .filter(|o| o.enabled != Some(false) && !presets.iter().any(|p| p.id == o.id))
            .cloned()
            .collect();
        for custom in &custom_overrides {
            if custom.command.is_none() && custom.acp_command.is_none() {
                continue;
            }
            presets.push(custom_preset(custom));
        }
        let resolved: Vec<ResolvedAgent> = presets
            .into_iter()
            .map(|preset| resolve_agent(preset, &overrides, home.as_deref()))
            .collect();
        let versions = probe_versions(&resolved);
        let mut descriptors = Vec::with_capacity(resolved.len());
        let mut runtimes: HashMap<String, Arc<dyn ExternalAgentRuntime>> = HashMap::new();
        for (resolved, version) in resolved.into_iter().zip(versions) {
            let mut descriptor = describe(&resolved, home.as_deref());
            if descriptor.version.is_none() {
                descriptor.version = version;
            }
            if descriptor.available {
                if let Some(runtime) = build_runtime(&resolved, &descriptor) {
                    runtimes.insert(descriptor.id.clone(), runtime);
                }
            }
            descriptors.push(descriptor);
        }
        Arc::new(Self {
            workspace: RwLock::new(workspace.to_path_buf()),
            descriptors: RwLock::new(descriptors),
            runtimes: RwLock::new(runtimes),
        })
    }

    pub fn workspace(&self) -> PathBuf {
        self.workspace.read().unwrap().clone()
    }
}

impl AgentRuntimeSet for ExternalAgentProvider {
    fn descriptors(&self) -> Vec<AgentRuntimeDescriptor> {
        self.descriptors.read().unwrap().clone()
    }

    fn runtime(&self, id: &str) -> Option<Arc<dyn ExternalAgentRuntime>> {
        self.runtimes.read().unwrap().get(id).cloned()
    }

    fn refresh(&self) {
        let workspace = self.workspace.read().unwrap().clone();
        let refreshed = Self::discover(&workspace);
        *self.descriptors.write().unwrap() = refreshed.descriptors();
        *self.runtimes.write().unwrap() = refreshed.runtimes.read().unwrap().clone();
    }

    fn set_workspace(&self, workspace: &Path) {
        if self.workspace.read().unwrap().as_path() != workspace {
            *self.workspace.write().unwrap() = workspace.to_path_buf();
        }
    }

    fn current_workspace(&self) -> Option<PathBuf> {
        Some(self.workspace.read().unwrap().clone())
    }
}

fn custom_preset(custom: &AgentOverride) -> AgentPreset {
    let roles = custom
        .roles
        .clone()
        .unwrap_or_else(|| vec![AgentRole::Coding, AgentRole::Testing, AgentRole::Integration]);
    let acp = custom.acp_command.clone().map(|program| presets::CommandSpec {
        program,
        args: custom.acp_args.clone().unwrap_or_default(),
        prompt_delivery: presets::PromptDelivery::Stdin,
        resume_args: custom.acp_resume_args.clone().unwrap_or_default(),
    });
    let preferred_protocol = custom.protocol.unwrap_or(if acp.is_some() {
        AgentProtocol::Acp
    } else {
        AgentProtocol::Cli
    });
    AgentPreset {
        id: custom.id.clone(),
        display_name: custom
            .display_name
            .clone()
            .unwrap_or_else(|| custom.id.clone()),
        kind: custom.kind.clone().unwrap_or(AgentRuntimeKind::Custom),
        roles,
        preferred_protocol,
        acp,
        cli: presets::CommandSpec {
            program: custom.command.clone().unwrap_or_default(),
            args: custom.args.clone().unwrap_or_default(),
            prompt_delivery: custom.prompt_delivery.unwrap_or(presets::PromptDelivery::Stdin),
            resume_args: custom.resume_args.clone().unwrap_or_default(),
        },
        config_dir: custom.config_dir.clone(),
        env_override: format!(
            "HARNESS_AGENT_{}_CMD",
            custom
                .id
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_uppercase() } else { '_' })
                .collect::<String>()
        ),
        acp_adapter_programs: vec![],
        detail: "来自 .harness/agents.json 的自定义外部 Agent".into(),
    }
}

fn build_runtime(
    resolved: &ResolvedAgent,
    descriptor: &AgentRuntimeDescriptor,
) -> Option<Arc<dyn ExternalAgentRuntime>> {
    let cli = resolved.cli_program.as_ref().map(|program| {
        Arc::new(CliRuntime::new(
            AgentRuntimeDescriptor {
                protocol: AgentProtocol::Cli,
                command: program.to_string_lossy().to_string(),
                ..descriptor.clone()
            },
            resolved.cli.clone(),
            program.clone(),
        ))
    });
    match (&resolved.acp, &resolved.acp_program) {
        (Some(spec), Some(program)) => Some(Arc::new(AcpRuntime::new(
            AgentRuntimeDescriptor {
                protocol: AgentProtocol::Acp,
                command: program.to_string_lossy().to_string(),
                ..descriptor.clone()
            },
            spec.clone(),
            program.clone(),
            cli,
        ))),
        _ => cli.map(|runtime| runtime as Arc<dyn ExternalAgentRuntime>),
    }
}

fn probe_versions(resolved: &[ResolvedAgent]) -> Vec<Option<String>> {
    std::thread::scope(|scope| {
        let handles: Vec<_> = resolved
            .iter()
            .map(|item| {
                let program = item
                    .cli_program
                    .clone()
                    .or_else(|| item.acp_program.clone());
                scope.spawn(move || {
                    if !item.enabled {
                        return None;
                    }
                    program.as_deref().and_then(detect::probe_version_cached)
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| handle.join().unwrap_or(None))
            .collect()
    })
}

pub use detect::resolve_program;

#[cfg(test)]
mod tests {
    use super::*;
    use harness_capability::agent_runtime::AgentRuntimeSet;

    #[test]
    fn discover_lists_all_builtin_agents() {
        let dir = tempfile::tempdir().unwrap();
        let provider = ExternalAgentProvider::discover(dir.path());
        let descriptors = provider.descriptors();
        let ids: Vec<_> = descriptors.iter().map(|d| d.id.as_str()).collect();
        for required in [
            "codex",
            "claude-code",
            "qoder",
            "workbuddy",
            "opencode",
            "codebuddy",
            "dsh",
        ] {
            assert!(ids.contains(&required), "missing {required} in {ids:?}");
        }
        // 未安装的 Agent 不可选中，但描述符仍可见（便于 UI 提示安装）。
        assert!(provider.runtime("workbuddy").is_none() || provider.descriptors().iter().any(|d| d.id == "workbuddy" && d.available));
    }

    #[test]
    fn workspace_override_registers_custom_agent() {
        let dir = tempfile::tempdir().unwrap();
        let harness = dir.path().join(".harness");
        std::fs::create_dir_all(&harness).unwrap();
        std::fs::write(
            harness.join("agents.json"),
            r#"[{"id":"my-agent","command":"echo","args":["hi"],"roles":["coding"]}]"#,
        )
        .unwrap();
        let provider = ExternalAgentProvider::discover(dir.path());
        let descriptor = provider
            .descriptors()
            .into_iter()
            .find(|d| d.id == "my-agent")
            .expect("custom agent registered");
        assert_eq!(descriptor.kind, AgentRuntimeKind::Custom);
        assert_eq!(descriptor.roles, vec![AgentRole::Coding]);
    }

    #[test]
    fn custom_acp_agent_registers_with_acp_protocol() {
        let dir = tempfile::tempdir().unwrap();
        let harness = dir.path().join(".harness");
        std::fs::create_dir_all(&harness).unwrap();
        let exe = std::env::current_exe().unwrap();
        std::fs::write(
            harness.join("agents.json"),
            serde_json::json!([{
                "id": "my-acp",
                "display_name": "My ACP",
                "acp_command": exe.to_string_lossy(),
                "acp_args": ["--acp"],
                "roles": ["coding"]
            }])
            .to_string(),
        )
        .unwrap();
        let provider = ExternalAgentProvider::discover(dir.path());
        let descriptor = provider
            .descriptors()
            .into_iter()
            .find(|d| d.id == "my-acp")
            .expect("custom acp agent registered");
        assert_eq!(descriptor.protocol, AgentProtocol::Acp);
        assert!(descriptor.available);
        assert!(provider.runtime("my-acp").is_some());
    }

    #[test]
    fn disabled_override_removes_runtime() {
        let dir = tempfile::tempdir().unwrap();
        let harness = dir.path().join(".harness");
        std::fs::create_dir_all(&harness).unwrap();
        std::fs::write(
            harness.join("agents.json"),
            r#"[{"id":"qoder","enabled":false}]"#,
        )
        .unwrap();
        let provider = ExternalAgentProvider::discover(dir.path());
        assert!(provider.runtime("qoder").is_none());
        let descriptor = provider
            .descriptors()
            .into_iter()
            .find(|d| d.id == "qoder")
            .unwrap();
        assert!(!descriptor.available);
    }
}
