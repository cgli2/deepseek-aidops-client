//! 本机命令探测（PATH + 环境变量覆盖 + 原生配置目录），不修改任何外部产品文件。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use harness_capability::agent_runtime::{AgentProtocol, AgentRuntimeDescriptor};

use crate::presets::{
    AgentOverride, AgentPreset, CommandSpec, PromptDelivery, config_dir_path,
};

pub fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
}

/// 解析可执行文件：支持绝对路径、环境变量覆盖与 PATH 检索（Windows 识别 PATHEXT）。
pub fn resolve_program(program: &str) -> Option<PathBuf> {
    let program = program.trim().trim_matches('"');
    if program.is_empty() {
        return None;
    }
    let candidate = Path::new(program);
    if candidate.is_absolute() || program.contains('/') || program.contains('\\') {
        if executable_exists(candidate) {
            // Windows：npm 全局安装常同时存在无扩展 sh 脚本与 .cmd shim；
            // CreateProcess 无法直接启动 sh 脚本，显式路径无扩展名时优先同目录 .cmd/.exe。
            #[cfg(windows)]
            for ext in executable_extensions() {
                let alt = PathBuf::from(format!("{program}{ext}"));
                if executable_exists(&alt) {
                    return Some(alt);
                }
            }
            return Some(candidate.to_path_buf());
        }
        #[cfg(windows)]
        for ext in executable_extensions() {
            let alt = PathBuf::from(format!("{program}{ext}"));
            if executable_exists(&alt) {
                return Some(alt);
            }
        }
        return None;
    }
    let exts = executable_extensions();
    let mut search_dirs: Vec<PathBuf> = Vec::new();
    if let Some(path_var) = std::env::var_os("PATH") {
        search_dirs.extend(std::env::split_paths(&path_var));
    }
    // 常见用户级安装目录兜底：dsh 等 CLI 常装到 ~/.local/bin 但未必在 GUI 进程 PATH 中。
    if let Some(home) = home_dir() {
        for rel in [".local/bin", ".npm-global"] {
            let dir = home.join(rel);
            if dir.is_dir() && !search_dirs.iter().any(|existing| existing == &dir) {
                search_dirs.push(dir);
            }
        }
    }
    for dir in search_dirs {
        if let Some(found) = resolve_in_dir(&dir, program, &exts) {
            return Some(found);
        }
    }
    None
}

fn resolve_in_dir(dir: &Path, program: &str, exts: &[String]) -> Option<PathBuf> {
    let base = dir.join(program);
    if executable_exists(&base) {
        // Windows 上无扩展名文件可能是 sh 脚本，优先找 .exe/.cmd 等可执行扩展。
        #[cfg(windows)]
        {
            let has_exec_ext = base
                .extension()
                .and_then(|ext| ext.to_str())
                .map(|ext| {
                    exts.iter()
                        .any(|allowed| allowed.trim_start_matches('.') == ext.to_ascii_lowercase())
                })
                .unwrap_or(false);
            if has_exec_ext {
                return Some(base);
            }
        }
        #[cfg(not(windows))]
        return Some(base);
    }
    for ext in exts {
        let with_ext = dir.join(format!("{program}{ext}"));
        if executable_exists(&with_ext) {
            return Some(with_ext);
        }
    }
    None
}

fn executable_extensions() -> Vec<String> {
    #[cfg(windows)]
    {
        let mut exts = Vec::new();
        if let Ok(pathext) = std::env::var("PATHEXT") {
            exts.extend(
                pathext
                    .split(';')
                    .filter(|e| !e.is_empty())
                    .map(|e| e.to_ascii_lowercase()),
            );
        }
        if exts.is_empty() {
            exts = vec![
                ".com".into(),
                ".exe".into(),
                ".bat".into(),
                ".cmd".into(),
            ];
        }
        exts
    }
    #[cfg(not(windows))]
    {
        Vec::new()
    }
}

fn executable_exists(path: &Path) -> bool {
    path.is_file()
}

/// 环境变量覆盖值：允许「命令 + 固定参数」整体覆盖（如 `HARNESS_AGENT_QODER_CMD`）。
pub fn parse_command_override(value: &str) -> Option<CommandSpec> {
    let mut parts = split_command_line(value);
    if parts.is_empty() {
        return None;
    }
    let program = parts.remove(0);
    Some(CommandSpec {
        program,
        args: parts,
        prompt_delivery: PromptDelivery::Stdin,
        resume_args: Vec::new(),
    })
}

fn split_command_line(value: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    for ch in value.chars() {
        match ch {
            '"' | '\'' if quote.is_none() => quote = Some(ch),
            c if quote == Some(c) => quote = None,
            c if c.is_whitespace() && quote.is_none() => {
                if !current.is_empty() {
                    out.push(std::mem::take(&mut current));
                }
            }
            c => current.push(c),
        }
    }
    if !current.is_empty() {
        out.push(current);
    }
    out
}

pub fn probe_version(program: &Path) -> Option<String> {
    use std::sync::mpsc;
    let program = program.to_path_buf();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut cmd = std::process::Command::new(&program);
        cmd.arg("--version")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000);
        }
        let result = cmd.output().ok().map(|output| {
            let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if text.is_empty() {
                String::from_utf8_lossy(&output.stderr).trim().to_string()
            } else {
                text
            }
        });
        let _ = tx.send(result);
    });
    match rx.recv_timeout(Duration::from_millis(2000)) {
        Ok(Some(text)) => {
            let line = text.lines().next().unwrap_or("").trim().to_string();
            (!line.is_empty()).then_some(line)
        }
        _ => None,
    }
}

/// 带缓存的版本探测：避免每次刷新都同步等待 `--version`（例如 npm shim 启动较慢）。
///
/// 缓存键为实际解析出的可执行文件路径，TTL 10 分钟；探测失败结果同样缓存，
/// 防止反复阻塞在超时等待上。
pub fn probe_version_cached(program: &Path) -> Option<String> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, (Option<String>, Instant)>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let key = program.to_path_buf();
    if let Ok(guard) = cache.lock() {
        if let Some((value, at)) = guard.get(&key) {
            if at.elapsed() < Duration::from_secs(600) {
                return value.clone();
            }
        }
    }
    let value = probe_version(program);
    if let Ok(mut guard) = cache.lock() {
        guard.insert(key, (value.clone(), Instant::now()));
    }
    value
}

/// 生效配置：预设叠加覆盖后的命令与元信息。
#[derive(Debug, Clone)]
pub struct ResolvedAgent {
    pub preset: AgentPreset,
    pub cli: CommandSpec,
    pub acp: Option<CommandSpec>,
    pub cli_program: Option<PathBuf>,
    pub acp_program: Option<PathBuf>,
    pub enabled: bool,
}

pub fn resolve_agent(preset: AgentPreset, overrides: &[AgentOverride], _home: Option<&Path>) -> ResolvedAgent {
    let mut merged = preset;
    let mut enabled = true;
    let mut force_cli = false;
    for item in overrides {
        if item.id != merged.id {
            continue;
        }
        if let Some(value) = item.enabled {
            enabled = value;
        }
        if let Some(name) = &item.display_name {
            merged.display_name = name.clone();
        }
        if let Some(roles) = &item.roles {
            merged.roles = roles.clone();
        }
        if let Some(kind) = &item.kind {
            merged.kind = kind.clone();
        }
        if let Some(protocol) = item.protocol {
            merged.preferred_protocol = protocol;
            if protocol == AgentProtocol::Cli {
                force_cli = true;
            }
        }
        if let Some(command) = &item.command {
            merged.cli.program = command.clone();
            if item.acp_command.is_none() {
                if let Some(acp) = merged.acp.as_mut() {
                    acp.program = command.clone();
                }
            }
        }
        if let Some(args) = &item.args {
            merged.cli.args = args.clone();
        }
        if let Some(delivery) = item.prompt_delivery {
            merged.cli.prompt_delivery = delivery;
        }
        if let Some(resume_args) = &item.resume_args {
            merged.cli.resume_args = resume_args.clone();
        }
        if let Some(dir) = &item.config_dir {
            merged.config_dir = Some(dir.clone());
        }
        if let Some(acp_command) = &item.acp_command {
            merged.acp = Some(CommandSpec {
                program: acp_command.clone(),
                args: item.acp_args.clone().unwrap_or_default(),
                prompt_delivery: PromptDelivery::Stdin,
                resume_args: item.acp_resume_args.clone().unwrap_or_default(),
            });
            if !force_cli {
                merged.preferred_protocol = AgentProtocol::Acp;
            }
        } else if let Some(acp) = merged.acp.as_mut() {
            if let Some(args) = &item.acp_args {
                acp.args = args.clone();
            }
            if let Some(resume_args) = &item.acp_resume_args {
                acp.resume_args = resume_args.clone();
            }
        }
    }

    // 环境变量覆盖：CLI（HARNESS_AGENT_<ID>_CMD）与 ACP（HARNESS_AGENT_<ID>_ACP_CMD）。
    let mut cli = merged.cli.clone();
    if let Some(value) = std::env::var(&merged.env_override)
        .ok()
        .as_deref()
        .and_then(parse_command_override)
    {
        let keep_resume = cli.resume_args.clone();
        cli = value;
        if cli.resume_args.is_empty() {
            cli.resume_args = keep_resume;
        }
    }
    let acp_env_key = if let Some(stem) = merged.env_override.strip_suffix("_CMD") {
        format!("{stem}_ACP_CMD")
    } else {
        format!("{}_ACP_CMD", merged.env_override)
    };
    if let Some(spec) = std::env::var(&acp_env_key)
        .ok()
        .as_deref()
        .and_then(parse_command_override)
    {
        merged.acp = Some(spec);
        if !force_cli {
            merged.preferred_protocol = AgentProtocol::Acp;
        }
    }

    // 本机存在外部 ACP 适配器（如 codex-acp / claude-code-acp）时优先 ACP 直连。
    if merged.acp.is_none() && !force_cli {
        for adapter in &merged.acp_adapter_programs {
            if resolve_program(adapter).is_some() {
                merged.acp = Some(CommandSpec {
                    program: adapter.clone(),
                    args: vec![],
                    prompt_delivery: PromptDelivery::Stdin,
                    resume_args: vec![],
                });
                merged.preferred_protocol = AgentProtocol::Acp;
                break;
            }
        }
    }
    if force_cli {
        merged.acp = None;
        merged.preferred_protocol = AgentProtocol::Cli;
    }

    let cli_program = resolve_program(&cli.program);
    let acp = merged
        .acp
        .clone()
        .filter(|spec| resolve_program(&spec.program).is_some());
    let acp_program = acp.as_ref().and_then(|spec| resolve_program(&spec.program));
    ResolvedAgent {
        preset: merged,
        cli,
        acp,
        cli_program,
        acp_program,
        enabled,
    }
}

pub fn describe(resolved: &ResolvedAgent, home: Option<&Path>) -> AgentRuntimeDescriptor {
    let (program, protocol, available) = match (&resolved.acp_program, &resolved.cli_program) {
        (Some(acp), _) => (acp.clone(), harness_capability::agent_runtime::AgentProtocol::Acp, resolved.enabled),
        (None, Some(cli)) => (cli.clone(), harness_capability::agent_runtime::AgentProtocol::Cli, resolved.enabled),
        (None, None) => (
            PathBuf::from(&resolved.cli.program),
            harness_capability::agent_runtime::AgentProtocol::Cli,
            false,
        ),
    };
    let version = if available {
        resolved
            .cli_program
            .as_deref()
            .or(resolved.acp_program.as_deref())
            .and_then(probe_version)
    } else {
        None
    };
    let config_dir = resolved
        .preset
        .config_dir
        .as_deref()
        .and_then(|relative| config_dir_path(home, relative));
    let detail = if available {
        resolved.preset.detail.clone()
    } else if resolved.enabled {
        format!("未在本机发现 `{}`（已安装后刷新即可接入）", resolved.cli.program)
    } else {
        "已在 .harness/agents.json 中禁用".into()
    };
    AgentRuntimeDescriptor {
        id: resolved.preset.id.clone(),
        display_name: resolved.preset.display_name.clone(),
        kind: resolved.preset.kind.clone(),
        protocol,
        command: program.to_string_lossy().to_string(),
        available,
        version,
        config_dir,
        roles: resolved.preset.roles.clone(),
        detail,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_command_line_handles_quotes() {
        assert_eq!(
            split_command_line("\"C:/Program Files/x/cli.exe\" run --fast"),
            vec!["C:/Program Files/x/cli.exe", "run", "--fast"]
        );
    }

    #[test]
    fn resolve_program_finds_existing_absolute_path() {
        let exe = std::env::current_exe().unwrap();
        assert!(resolve_program(&exe.to_string_lossy()).is_some());
    }

    #[test]
    fn resolve_in_dir_finds_windows_shim_or_unix_binary() {
        let dir = tempfile::tempdir().unwrap();
        let exts = executable_extensions();
        std::fs::write(dir.path().join("dsh"), "#!/bin/sh\n").unwrap();
        std::fs::write(dir.path().join("dsh.cmd"), "@echo off\n").unwrap();
        let found = resolve_in_dir(dir.path(), "dsh", &exts).unwrap();
        if cfg!(windows) {
            assert_eq!(found.extension().and_then(|e| e.to_str()), Some("cmd"));
        } else {
            assert_eq!(found.file_name().and_then(|n| n.to_str()), Some("dsh"));
        }
        assert!(resolve_in_dir(dir.path(), "missing-tool", &exts).is_none());
    }

    #[test]
    fn resolve_program_prefers_executable_shim_extension() {
        let dir = tempfile::tempdir().unwrap();
        let shim_base = dir.path().join("mytool");
        std::fs::write(&shim_base, "#!/bin/sh\necho hi\n").unwrap();
        std::fs::write(dir.path().join("mytool.cmd"), "@echo hi\n").unwrap();
        let resolved = resolve_program(&shim_base.to_string_lossy()).unwrap();
        if cfg!(windows) {
            assert_eq!(
                resolved.extension().and_then(|e| e.to_str()),
                Some("cmd"),
                "resolved={}",
                resolved.display()
            );
        } else {
            assert_eq!(resolved, shim_base);
        }
    }

    #[test]
    fn override_acp_command_enables_acp_protocol() {
        let preset = crate::presets::builtin_presets()
            .into_iter()
            .find(|p| p.id == "workbuddy")
            .unwrap();
        let exe = std::env::current_exe().unwrap();
        let overrides = vec![AgentOverride {
            id: "workbuddy".into(),
            acp_command: Some(exe.to_string_lossy().to_string()),
            acp_args: Some(vec!["--acp".into()]),
            ..Default::default()
        }];
        let resolved = resolve_agent(preset, &overrides, None);
        assert!(resolved.acp_program.is_some());
        let descriptor = describe(&resolved, None);
        assert_eq!(descriptor.protocol, harness_capability::agent_runtime::AgentProtocol::Acp);
        assert!(descriptor.available);
    }

    #[test]
    fn protocol_cli_override_disables_acp() {
        let preset = crate::presets::builtin_presets()
            .into_iter()
            .find(|p| p.id == "opencode")
            .unwrap();
        let overrides = vec![AgentOverride {
            id: "opencode".into(),
            protocol: Some(harness_capability::agent_runtime::AgentProtocol::Cli),
            command: Some(std::env::current_exe().unwrap().to_string_lossy().to_string()),
            ..Default::default()
        }];
        let resolved = resolve_agent(preset, &overrides, None);
        assert!(resolved.acp.is_none());
        assert_eq!(
            describe(&resolved, None).protocol,
            harness_capability::agent_runtime::AgentProtocol::Cli
        );
    }

    #[test]
    fn disabled_override_marks_agent_unavailable() {
        let preset = crate::presets::builtin_presets().pop().unwrap();
        let overrides = vec![AgentOverride {
            id: preset.id.clone(),
            enabled: Some(false),
            ..Default::default()
        }];
        let resolved = resolve_agent(preset, &overrides, None);
        assert!(!resolved.enabled);
        let descriptor = describe(&resolved, None);
        assert!(!descriptor.available);
    }
}
