//! Agent 配置管理：读写 `<workspace>/.harness/agents.json` 的覆盖/自定义 Agent 条目。
//!
//! 字段与外部 Agent Provider 的配置覆盖契约保持一致；UI 通过本模块增删改条目后
//! 调用 `AgentRuntimeSet::refresh()` 即可热更新 Agent 舰队。

use std::fs;
use std::path::{Path, PathBuf};

use harness_capability::agent_runtime::{AgentProtocol, AgentRole, AgentRuntimeKind};
use harness_core::error::{Error, Result};
use serde::{Deserialize, Serialize};

pub const AGENTS_CONFIG_REL: &str = ".harness/agents.json";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct AgentConfigEntry {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_delivery: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub roles: Option<Vec<AgentRole>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<AgentRuntimeKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol: Option<AgentProtocol>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_args: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp_command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp_args: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp_resume_args: Option<Vec<String>>,
}

pub fn agents_config_path(workspace: &Path) -> PathBuf {
    workspace.join(AGENTS_CONFIG_REL)
}

pub fn load_entries(workspace: &Path) -> Result<Vec<AgentConfigEntry>> {
    let path = agents_config_path(workspace);
    if !path.is_file() {
        return Ok(Vec::new());
    }
    let text = fs::read_to_string(&path)
        .map_err(|e| Error::Runtime(format!("读取 Agent 配置 {} 失败: {e}", path.display())))?;
    let value: serde_json::Value = serde_json::from_str(&text).map_err(Error::Serde)?;
    let entries = match value {
        serde_json::Value::Array(items) => {
            serde_json::from_value::<Vec<AgentConfigEntry>>(serde_json::Value::Array(items))
                .map_err(Error::Serde)?
        }
        serde_json::Value::Object(map) => map
            .get("agents")
            .cloned()
            .map(serde_json::from_value::<Vec<AgentConfigEntry>>)
            .transpose()
            .map_err(Error::Serde)?
            .unwrap_or_default(),
        _ => {
            return Err(Error::Runtime(
                "agents.json 格式应为数组或 {\"agents\": [...]}".into(),
            ))
        }
    };
    Ok(entries)
}

pub fn save_entries(workspace: &Path, entries: &[AgentConfigEntry]) -> Result<()> {
    let path = agents_config_path(workspace);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let bytes = serde_json::to_vec_pretty(entries).map_err(Error::Serde)?;
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    fs::write(&tmp, bytes)?;
    fs::rename(&tmp, &path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        Error::Io(e)
    })
}

/// 新增或覆盖同 id 的配置条目（返回最新列表）。
pub fn upsert_entry(workspace: &Path, entry: AgentConfigEntry) -> Result<Vec<AgentConfigEntry>> {
    if entry.id.trim().is_empty() {
        return Err(Error::Runtime("Agent id 不能为空".into()));
    }
    let mut entries = load_entries(workspace)?;
    if let Some(existing) = entries.iter_mut().find(|item| item.id == entry.id) {
        *existing = entry;
    } else {
        entries.push(entry);
    }
    save_entries(workspace, &entries)?;
    Ok(entries)
}

/// 删除配置条目（自定义 Agent 移除；内置 Agent 则恢复默认配置）。
pub fn remove_entry(workspace: &Path, id: &str) -> Result<Vec<AgentConfigEntry>> {
    let mut entries = load_entries(workspace)?;
    entries.retain(|item| item.id != id);
    save_entries(workspace, &entries)?;
    Ok(entries)
}

/// 启用/禁用指定 Agent（不存在则仅写入 enabled 字段）。
pub fn set_enabled(workspace: &Path, id: &str, enabled: bool) -> Result<Vec<AgentConfigEntry>> {
    if id.trim().is_empty() {
        return Err(Error::Runtime("Agent id 不能为空".into()));
    }
    let mut entries = load_entries(workspace)?;
    if let Some(existing) = entries.iter_mut().find(|item| item.id == id) {
        existing.enabled = Some(enabled);
    } else {
        entries.push(AgentConfigEntry {
            id: id.to_string(),
            enabled: Some(enabled),
            ..AgentConfigEntry::default()
        });
    }
    save_entries(workspace, &entries)?;
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str) -> AgentConfigEntry {
        AgentConfigEntry {
            id: id.into(),
            display_name: Some(format!("{id} agent")),
            enabled: Some(true),
            command: Some("python".into()),
            args: Some(vec!["-I".into(), "agent.py".into()]),
            prompt_delivery: Some("stdin".into()),
            roles: Some(vec![AgentRole::Coding, AgentRole::Testing]),
            protocol: Some(AgentProtocol::Cli),
            ..AgentConfigEntry::default()
        }
    }

    #[test]
    fn upsert_remove_and_enable_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        assert!(load_entries(dir.path()).unwrap().is_empty());
        let entries = upsert_entry(dir.path(), entry("a")).unwrap();
        assert_eq!(entries.len(), 1);
        let entries = upsert_entry(dir.path(), entry("b")).unwrap();
        assert_eq!(entries.len(), 2);
        let mut updated = entry("a");
        updated.display_name = Some("updated".into());
        updated.roles = Some(vec![AgentRole::Review]);
        let entries = upsert_entry(dir.path(), updated).unwrap();
        let a = entries.iter().find(|e| e.id == "a").unwrap();
        assert_eq!(a.display_name.as_deref(), Some("updated"));
        assert_eq!(a.roles, Some(vec![AgentRole::Review]));

        let entries = set_enabled(dir.path(), "b", false).unwrap();
        assert_eq!(
            entries.iter().find(|e| e.id == "b").unwrap().enabled,
            Some(false)
        );
        let entries = remove_entry(dir.path(), "a").unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].id, "b");

        // 文件可被外部按数组格式读取
        let raw: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(agents_config_path(dir.path())).unwrap()).unwrap();
        assert!(raw.is_array());
    }

    #[test]
    fn loads_object_with_agents_field() {
        let dir = tempfile::tempdir().unwrap();
        let path = agents_config_path(dir.path());
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            r#"{"agents":[{"id":"custom","command":"echo","port":1}]}"#,
        )
        .unwrap();
        let entries = load_entries(dir.path()).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].id, "custom");
    }
}
