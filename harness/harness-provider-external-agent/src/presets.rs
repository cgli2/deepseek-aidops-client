//! 内置外部 Agent 预设与工作区覆盖配置。
//!
//! 预设只描述「如何启动一个本机已安装的 Agent CLI」以及原生配置目录；
//! 登录态、模型、凭据完全复用各 Agent 自己的原生配置，不复制、不代管。

use std::path::{Path, PathBuf};

use harness_capability::agent_runtime::{AgentProtocol, AgentRole, AgentRuntimeKind};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptDelivery {
    /// 通过 stdin 写入完整任务文本后关闭输入。
    Stdin,
    /// 追加为命令行最后一个位置参数。
    ArgLast,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandSpec {
    pub program: String,
    pub args: Vec<String>,
    pub prompt_delivery: PromptDelivery,
    /// 续跑会话时追加的参数模板（`{session}` 会被替换为原生会话 ID）。
    #[serde(default)]
    pub resume_args: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentPreset {
    pub id: String,
    pub display_name: String,
    pub kind: AgentRuntimeKind,
    pub roles: Vec<AgentRole>,
    /// 优先尝试的协议（ACP 失败自动降级到 CLI）。
    pub preferred_protocol: AgentProtocol,
    pub acp: Option<CommandSpec>,
    pub cli: CommandSpec,
    /// 原生配置目录（相对用户主目录）。
    pub config_dir: Option<String>,
    pub env_override: String,
    /// 若本机存在这些 ACP 适配器可执行文件，则优先走 ACP 直连（握手失败回退 CLI）。
    #[serde(default)]
    pub acp_adapter_programs: Vec<String>,
    pub detail: String,
}

/// 工作区 / 用户配置覆盖项（`.harness/agents.json` 或 `~/.harness/agents.json`）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AgentOverride {
    pub id: String,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub args: Option<Vec<String>>,
    #[serde(default)]
    pub prompt_delivery: Option<PromptDelivery>,
    #[serde(default)]
    pub config_dir: Option<String>,
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub roles: Option<Vec<AgentRole>>,
    #[serde(default)]
    pub kind: Option<AgentRuntimeKind>,
    /// 追加的自定义 Agent（id 不在内置预设中时生效）。
    #[serde(default)]
    pub protocol: Option<AgentProtocol>,
    /// CLI 会话续跑参数模板（覆盖预设，如 ["--resume", "{session}"]）。
    #[serde(default)]
    pub resume_args: Option<Vec<String>>,
    /// ACP 直连命令与参数（覆盖或新增 ACP 入口，例如自定义 ACP 服务或适配器）。
    #[serde(default)]
    pub acp_command: Option<String>,
    #[serde(default)]
    pub acp_args: Option<Vec<String>>,
    #[serde(default)]
    pub acp_resume_args: Option<Vec<String>>,
}

pub fn builtin_presets() -> Vec<AgentPreset> {
    let stream_json_cli = |program: &str, verbose: bool| -> CommandSpec {
        let mut args = vec![
            "-p".into(),
            "--output-format".into(),
            "stream-json".into(),
        ];
        if verbose {
            args.push("--verbose".into());
        }
        args.extend([
            "--permission-mode".into(),
            "{permission}".into(),
        ]);
        CommandSpec {
            program: program.into(),
            args,
            prompt_delivery: PromptDelivery::Stdin,
            resume_args: vec!["--resume".into(), "{session}".into()],
        }
    };
    vec![
        AgentPreset {
            id: "codex".into(),
            display_name: "Codex CLI".into(),
            kind: AgentRuntimeKind::Codex,
            roles: vec![
                AgentRole::Planning,
                AgentRole::Coding,
                AgentRole::Testing,
                AgentRole::Review,
                AgentRole::Integration,
            ],
            preferred_protocol: AgentProtocol::Cli,
            acp: None,
            cli: CommandSpec {
                program: "codex".into(),
                args: vec![
                    "exec".into(),
                    "--json".into(),
                    "--skip-git-repo-check".into(),
                    "-s".into(),
                    "{permission}".into(),
                    "-".into(),
                ],
                prompt_delivery: PromptDelivery::Stdin,
                resume_args: vec![],
            },
            config_dir: Some(".codex".into()),
            env_override: "HARNESS_AGENT_CODEX_CMD".into(),
            acp_adapter_programs: vec!["codex-acp".into()],
            detail: "codex exec --json，复用 ~/.codex 登录态与模型配置；本机有 codex-acp 时优先 ACP".into(),
        },
        AgentPreset {
            id: "claude-code".into(),
            display_name: "Claude Code".into(),
            kind: AgentRuntimeKind::ClaudeCode,
            roles: vec![
                AgentRole::Planning,
                AgentRole::Coding,
                AgentRole::Testing,
                AgentRole::Review,
                AgentRole::Integration,
            ],
            preferred_protocol: AgentProtocol::Cli,
            acp: None,
            cli: stream_json_cli("claude", true),
            config_dir: Some(".claude".into()),
            env_override: "HARNESS_AGENT_CLAUDE_CMD".into(),
            acp_adapter_programs: vec!["claude-code-acp".into()],
            detail: "claude -p --output-format stream-json；本机有 claude-code-acp 时优先 ACP 直连".into(),
        },
        AgentPreset {
            id: "qoder".into(),
            display_name: "Qoder CLI".into(),
            kind: AgentRuntimeKind::Qoder,
            roles: vec![
                AgentRole::Planning,
                AgentRole::Coding,
                AgentRole::Testing,
                AgentRole::Review,
                AgentRole::Integration,
            ],
            preferred_protocol: AgentProtocol::Cli,
            acp: None,
            cli: stream_json_cli("qoder", false),
            config_dir: Some(".qoder".into()),
            env_override: "HARNESS_AGENT_QODER_CMD".into(),
            acp_adapter_programs: vec!["qoder-acp".into()],
            detail: "qoder -p --output-format stream-json（支持 --resume 续跑）；本机有 qoder-acp 时优先 ACP".into(),
        },
        AgentPreset {
            id: "workbuddy".into(),
            display_name: "WorkBuddy".into(),
            kind: AgentRuntimeKind::WorkBuddy,
            roles: vec![AgentRole::Coding, AgentRole::Testing, AgentRole::Integration],
            preferred_protocol: AgentProtocol::Cli,
            acp: None,
            cli: stream_json_cli("workbuddy", false),
            config_dir: Some(".workbuddy".into()),
            env_override: "HARNESS_AGENT_WORKBUDDY_CMD".into(),
            acp_adapter_programs: vec![],
            detail: "可通过 HARNESS_AGENT_WORKBUDDY_CMD / agents.json 指定 CLI 或 ACP 入口".into(),
        },
        AgentPreset {
            id: "opencode".into(),
            display_name: "OpenCode".into(),
            kind: AgentRuntimeKind::OpenCode,
            roles: vec![
                AgentRole::Planning,
                AgentRole::Coding,
                AgentRole::Testing,
                AgentRole::Review,
                AgentRole::Integration,
            ],
            preferred_protocol: AgentProtocol::Acp,
            acp: Some(CommandSpec {
                program: "opencode".into(),
                args: vec!["acp".into()],
                prompt_delivery: PromptDelivery::Stdin,
                resume_args: vec![],
            }),
            cli: CommandSpec {
                program: "opencode".into(),
                args: vec![
                    "run".into(),
                    "--format".into(),
                    "json".into(),
                    "{auto_approve}".into(),
                ],
                prompt_delivery: PromptDelivery::ArgLast,
                resume_args: vec!["--session".into(), "{session}".into()],
            },
            config_dir: Some(".config/opencode".into()),
            env_override: "HARNESS_AGENT_OPENCODE_CMD".into(),
            acp_adapter_programs: vec![],
            detail: "优先 ACP（opencode acp，支持 session/load 续跑），握手失败降级 opencode run --format json".into(),
        },
        AgentPreset {
            id: "codebuddy".into(),
            display_name: "CodeBuddy".into(),
            kind: AgentRuntimeKind::CodeBuddy,
            roles: vec![
                AgentRole::Planning,
                AgentRole::Coding,
                AgentRole::Testing,
                AgentRole::Review,
                AgentRole::Integration,
            ],
            preferred_protocol: AgentProtocol::Acp,
            acp: Some(CommandSpec {
                program: "codebuddy".into(),
                args: vec!["--acp".into()],
                prompt_delivery: PromptDelivery::Stdin,
                resume_args: vec![],
            }),
            cli: CommandSpec {
                program: "codebuddy".into(),
                args: vec![
                    "-p".into(),
                    "--output-format".into(),
                    "stream-json".into(),
                    "--verbose".into(),
                    "--permission-mode".into(),
                    "{permission}".into(),
                ],
                prompt_delivery: PromptDelivery::Stdin,
                resume_args: vec!["--resume".into(), "{session}".into()],
            },
            config_dir: Some(".codebuddy".into()),
            env_override: "HARNESS_AGENT_CODEBUDDY_CMD".into(),
            acp_adapter_programs: vec![],
            detail: "优先 ACP（codebuddy --acp），握手失败降级 codebuddy -p stream-json；复用 ~/.codebuddy 登录态与配置".into(),
        },
        AgentPreset {
            id: "dsh".into(),
            display_name: "DeepSeek Harness (dsh)".into(),
            kind: AgentRuntimeKind::DeepSeekHarness,
            roles: vec![
                AgentRole::Planning,
                AgentRole::Coding,
                AgentRole::Testing,
                AgentRole::Review,
                AgentRole::Integration,
            ],
            preferred_protocol: AgentProtocol::Acp,
            acp: Some(CommandSpec {
                program: "dsh".into(),
                args: vec!["--profile".into(), "acp".into()],
                prompt_delivery: PromptDelivery::Stdin,
                resume_args: vec![],
            }),
            cli: CommandSpec {
                program: "dsh".into(),
                args: vec![
                    "--profile".into(),
                    "headless".into(),
                    "--json".into(),
                    "-".into(),
                ],
                prompt_delivery: PromptDelivery::Stdin,
                resume_args: vec!["--session-id".into(), "{session}".into()],
            },
            config_dir: Some(".dsh".into()),
            env_override: "HARNESS_AGENT_DSH_CMD".into(),
            acp_adapter_programs: vec![],
            detail: "优先 ACP（dsh --profile acp），降级 dsh --profile headless --json -；复用 ~/.dsh 会话与凭据".into(),
        },
    ]
}

/// 读取覆盖配置：用户级 `~/.harness/agents.json` 后叠加工作区级 `.harness/agents.json`。
pub fn load_overrides(workspace: &Path, home: Option<&Path>) -> Vec<AgentOverride> {
    let mut out = Vec::new();
    if let Some(home) = home {
        out.extend(read_overrides(&home.join(".harness").join("agents.json")));
    }
    out.extend(read_overrides(
        &workspace.join(".harness").join("agents.json"),
    ));
    if let Ok(path) = std::env::var("HARNESS_AGENTS_CONFIG") {
        out.extend(read_overrides(Path::new(&path)));
    }
    out
}

fn read_overrides(path: &Path) -> Vec<AgentOverride> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let value: serde_json::Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    match value {
        serde_json::Value::Array(items) => items
            .into_iter()
            .filter_map(|v| serde_json::from_value::<AgentOverride>(v).ok())
            .collect(),
        serde_json::Value::Object(map) => map
            .get("agents")
            .and_then(|v| serde_json::from_value::<Vec<AgentOverride>>(v.clone()).ok())
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

pub fn config_dir_path(home: Option<&Path>, relative: &str) -> Option<PathBuf> {
    home.map(|h| h.join(relative))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_presets_cover_required_agents() {
        let ids: Vec<_> = builtin_presets().into_iter().map(|p| p.id).collect();
        for required in ["codex", "claude-code", "qoder", "workbuddy", "opencode"] {
            assert!(ids.iter().any(|id| id == required), "missing {required}");
        }
    }

    #[test]
    fn opencode_prefers_acp_with_cli_fallback() {
        let preset = builtin_presets()
            .into_iter()
            .find(|p| p.id == "opencode")
            .unwrap();
        assert_eq!(preset.preferred_protocol, AgentProtocol::Acp);
        assert!(preset.acp.is_some());
        assert_eq!(preset.cli.prompt_delivery, PromptDelivery::ArgLast);
    }

    #[test]
    fn codebuddy_and_dsh_are_default_agents() {
        let presets = builtin_presets();
        let codebuddy = presets.iter().find(|p| p.id == "codebuddy").expect("codebuddy preset");
        assert_eq!(codebuddy.kind, harness_capability::agent_runtime::AgentRuntimeKind::CodeBuddy);
        assert_eq!(codebuddy.preferred_protocol, AgentProtocol::Acp);
        let codebuddy_acp = codebuddy.acp.as_ref().expect("codebuddy acp");
        assert!(codebuddy_acp.args.iter().any(|a| a == "--acp"));
        assert_eq!(codebuddy.config_dir.as_deref(), Some(".codebuddy"));

        let dsh = presets.iter().find(|p| p.id == "dsh").expect("dsh preset");
        assert_eq!(dsh.kind, harness_capability::agent_runtime::AgentRuntimeKind::DeepSeekHarness);
        assert_eq!(dsh.display_name, "DeepSeek Harness (dsh)");
        let dsh_acp = dsh.acp.as_ref().expect("dsh acp");
        assert_eq!(dsh_acp.args, vec!["--profile", "acp"]);
        assert_eq!(dsh.cli.args, vec!["--profile", "headless", "--json", "-"]);
        assert_eq!(dsh.cli.resume_args, vec!["--session-id", "{session}"]);
        assert_eq!(dsh.config_dir.as_deref(), Some(".dsh"));
        assert_eq!(dsh.env_override, "HARNESS_AGENT_DSH_CMD");
    }

    #[test]
    fn cli_presets_use_permission_placeholder_and_resume_args() {
        let presets = builtin_presets();
        let qoder = presets.iter().find(|p| p.id == "qoder").unwrap();
        assert!(qoder.cli.args.iter().any(|a| a == "{permission}"));
        assert!(!qoder.cli.args.iter().any(|a| a == "--verbose"), "qoder CLI 不支持 --verbose");
        assert_eq!(qoder.cli.resume_args, vec!["--resume", "{session}"]);
        let claude = presets.iter().find(|p| p.id == "claude-code").unwrap();
        assert!(claude.cli.args.iter().any(|a| a == "--verbose"));
        let codex = presets.iter().find(|p| p.id == "codex").unwrap();
        assert!(codex.cli.args.contains(&"{permission}".to_string()));
        assert!(!codex.acp_adapter_programs.is_empty());
    }

    #[test]
    fn overrides_parse_from_workspace_file() {
        let dir = tempfile::tempdir().unwrap();
        let harness_dir = dir.path().join(".harness");
        std::fs::create_dir_all(&harness_dir).unwrap();
        std::fs::write(
            harness_dir.join("agents.json"),
            r#"[{"id":"workbuddy","command":"C:/wb/cli.exe","enabled":true}]"#,
        )
        .unwrap();
        let overrides = load_overrides(dir.path(), None);
        assert_eq!(overrides.len(), 1);
        assert_eq!(overrides[0].command.as_deref(), Some("C:/wb/cli.exe"));
    }
}
