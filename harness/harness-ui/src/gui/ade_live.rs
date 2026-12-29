//! ADE 前端辅助状态：实时事件投影（Agent 状态/进度/工具与成果）、Agent 配置表单。

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use harness_capability::agent_runtime::{
    AgentProtocol, AgentRole, AgentRuntimeDescriptor, AgentRuntimeEvent, AgentRuntimeKind,
};
use harness_runtime::ade::{AdeEvent, AdeEventSink, AgentConfigEntry, TaskState};

const MAX_RECENT_EVENTS: usize = 120;

#[derive(Debug, Clone)]
pub struct LiveEvent {
    pub at: Instant,
    pub text: String,
}

#[derive(Debug, Clone)]
pub struct LiveTask {
    pub id: String,
    pub title: String,
    pub role: AgentRole,
    pub assignee: Option<String>,
    pub state: TaskState,
    pub started_at: Option<Instant>,
    pub finished_at: Option<Instant>,
    pub last_activity: Option<String>,
    pub last_event_at: Option<Instant>,
    pub tool_calls: u32,
    pub tool_names: Vec<String>,
    pub changed_files: Vec<String>,
    pub summary: Option<String>,
    pub error: Option<String>,
    pub attempts: u32,
    pub takeovers: Vec<String>,
}

impl LiveTask {
    fn pending(id: &str, title: &str, role: AgentRole) -> Self {
        Self {
            id: id.to_string(),
            title: title.to_string(),
            role,
            assignee: None,
            state: TaskState::Pending,
            started_at: None,
            finished_at: None,
            last_activity: None,
            last_event_at: None,
            tool_calls: 0,
            tool_names: Vec::new(),
            changed_files: Vec::new(),
            summary: None,
            error: None,
            attempts: 0,
            takeovers: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct AdeLiveState {
    pub run_id: Option<String>,
    pub title: String,
    pub status_label: String,
    pub started_at: Option<Instant>,
    pub finished_at: Option<Instant>,
    pub tasks: BTreeMap<String, LiveTask>,
    pub recent_events: Vec<LiveEvent>,
    pub delivery_units: usize,
    pub last_update: Option<Instant>,
}

impl AdeLiveState {
    pub fn reset(&mut self) {
        *self = Self {
            started_at: Some(Instant::now()),
            status_label: "准备中".into(),
            ..Self::default()
        };
    }

    pub fn looks_running(&self) -> bool {
        self.finished_at.is_none()
            && self.started_at.is_some()
            && matches!(
                self.status_label.as_str(),
                "准备中" | "执行中" | "已就绪，开始编排" | "待实施"
            )
    }

    pub fn done_count(&self) -> usize {
        self.tasks
            .values()
            .filter(|task| task.state == TaskState::Done)
            .count()
    }

    pub fn running_count(&self) -> usize {
        self.tasks
            .values()
            .filter(|task| task.state == TaskState::Running)
            .count()
    }

    pub fn failed_count(&self) -> usize {
        self.tasks
            .values()
            .filter(|task| matches!(task.state, TaskState::Failed | TaskState::Skipped))
            .count()
    }

    pub fn total_count(&self) -> usize {
        self.tasks.len()
    }

    fn push_event(&mut self, text: String) {
        self.recent_events.push(LiveEvent {
            at: Instant::now(),
            text,
        });
        if self.recent_events.len() > MAX_RECENT_EVENTS {
            let drop_count = self.recent_events.len() - MAX_RECENT_EVENTS;
            self.recent_events.drain(0..drop_count);
        }
    }

    fn task_mut(&mut self, task_id: &str, role: AgentRole) -> &mut LiveTask {
        self.tasks.entry(task_id.to_string()).or_insert_with(|| {
            LiveTask::pending(task_id, task_id, role)
        })
    }

    pub fn apply(&mut self, event: AdeEvent) {
        self.last_update = Some(Instant::now());
        match event {
            AdeEvent::RunCreated { run_id, title } => {
                self.reset();
                self.run_id = Some(run_id);
                self.title = title;
                self.push_event("运行已创建".into());
            }
            AdeEvent::ClarificationRequired { questions: q, .. } => {
                self.status_label = "待澄清".into();
                self.push_event(format!("需要澄清 {q} 个问题"));
            }
            AdeEvent::HeadReady { .. } => {
                self.status_label = "已就绪，开始编排".into();
                self.push_event("头部评审/技能绑定完成，开始编排".into());
            }
            AdeEvent::PlanReady { tasks, .. } => {
                self.status_label = "执行中".into();
                self.tasks.clear();
                for task in tasks {
                    let mut live = LiveTask::pending(&task.id, &task.title, task.role);
                    live.state = task.state;
                    live.assignee = task.assignee.clone();
                    live.summary = task.summary.clone();
                    live.error = task.error.clone();
                    live.changed_files = task.changed_files.clone();
                    live.attempts = task.attempts;
                    if !matches!(task.state, TaskState::Pending) {
                        live.last_activity = task
                            .summary
                            .as_deref()
                            .or(task.error.as_deref())
                            .map(|text| truncate(text, 120));
                    }
                    self.tasks.insert(task.id.clone(), live);
                }
                self.push_event(format!("工作单就绪，共 {} 个任务", self.tasks.len()));
            }
            AdeEvent::TaskFailover {
                task_id,
                from,
                to,
                reason,
                ..
            } => {
                let task = self.task_mut(&task_id, AgentRole::Coding);
                let note = format!("{from} → {to}：{}", truncate(&reason, 100));
                task.takeovers.push(note.clone());
                task.last_activity = Some(format!("{to} 接管任务"));
                task.last_event_at = Some(Instant::now());
                self.push_event(format!("任务 {task_id} 接管：{note}"));
            }
            AdeEvent::TaskStarted {
                task_id,
                runtime_id,
                role,
                ..
            } => {
                let now = Instant::now();
                let task = self.task_mut(&task_id, role);
                task.assignee = Some(runtime_id.clone());
                task.state = TaskState::Running;
                task.started_at = Some(now);
                task.finished_at = None;
                task.last_event_at = Some(now);
                task.attempts += 1;
                task.error = None;
                task.last_activity = Some(format!("由 {runtime_id} 开始执行（第 {} 次尝试）", task.attempts));
                self.push_event(format!("任务 {task_id} 开始：{runtime_id}"));
            }
            AdeEvent::Agent {
                task_id, event, ..
            } => {
                let now = Instant::now();
                let task = self.task_mut(&task_id, AgentRole::Coding);
                task.last_event_at = Some(now);
                match event {
                    AgentRuntimeEvent::SessionStarted { session_id, .. } => {
                        task.last_activity = Some(match session_id {
                            Some(id) => format!("会话已建立：{id}"),
                            None => "会话已建立".into(),
                        });
                    }
                    AgentRuntimeEvent::Status { message } => {
                        task.last_activity = Some(truncate(&message, 140));
                    }
                    AgentRuntimeEvent::TextDelta { text } => {
                        if let Some(line) = text
                            .lines()
                            .rev()
                            .find(|line| !line.trim().is_empty())
                        {
                            task.last_activity = Some(truncate(line.trim(), 140));
                        }
                    }
                    AgentRuntimeEvent::ReasoningDelta { .. } => {
                        task.last_activity = Some("模型思考中…".into());
                    }
                    AgentRuntimeEvent::ToolCall { name, input } => {
                        task.tool_calls += 1;
                        if !task.tool_names.contains(&name) {
                            task.tool_names.push(name.clone());
                        }
                        task.last_activity = Some(format!(
                            "调用工具 {name}：{}",
                            truncate(input.trim(), 80)
                        ));
                        self.push_event(format!("任务 {task_id} 调用工具 {name}"));
                    }
                    AgentRuntimeEvent::ToolResult {
                        name,
                        ok,
                        summary,
                    } => {
                        task.last_activity = Some(format!(
                            "工具 {name} {}：{}",
                            if ok { "成功" } else { "失败" },
                            truncate(summary.trim(), 80)
                        ));
                        if !ok {
                            self.push_event(format!(
                                "任务 {task_id} 工具 {name} 失败：{}",
                                truncate(summary.trim(), 80)
                            ));
                        }
                    }
                    AgentRuntimeEvent::Artifact { path, .. } => {
                        if !task.changed_files.contains(&path) {
                            task.changed_files.push(path.clone());
                        }
                        self.push_event(format!("任务 {task_id} 产出 {path}"));
                    }
                    AgentRuntimeEvent::Usage {
                        input_tokens,
                        output_tokens,
                    } => {
                        if task.last_activity.is_none() {
                            task.last_activity = Some(format!(
                                "模型用量 in={input_tokens} out={output_tokens}"
                            ));
                        }
                    }
                    AgentRuntimeEvent::Finished { summary, .. } => {
                        if !summary.trim().is_empty() {
                            task.last_activity = Some(truncate(summary.trim(), 140));
                        } else {
                            task.last_activity = Some("Agent 报告完成".into());
                        }
                    }
                    AgentRuntimeEvent::Failed { error } => {
                        task.error = Some(error.clone());
                        task.last_activity = Some(format!("Agent 报告失败：{}", truncate(&error, 120)));
                        self.push_event(format!(
                            "任务 {task_id} Agent 报告失败：{}",
                            truncate(&error, 100)
                        ));
                    }
                }
            }
            AdeEvent::TaskFinished {
                task_id,
                ok,
                summary,
                ..
            } => {
                let now = Instant::now();
                let task = self.task_mut(&task_id, AgentRole::Coding);
                task.state = if ok { TaskState::Done } else { TaskState::Failed };
                task.finished_at = Some(now);
                task.last_event_at = Some(now);
                if ok {
                    task.summary = Some(summary.clone());
                    task.last_activity = Some(if summary.trim().is_empty() {
                        "任务完成".into()
                    } else {
                        truncate(summary.trim(), 140)
                    });
                } else {
                    if task.error.is_none() {
                        task.error = Some(summary.trim().to_string());
                    }
                    task.last_activity = Some(format!("任务失败：{}", truncate(summary.trim(), 120)));
                }
                let state_label = task.state.label();
                self.push_event(format!("任务 {task_id} {state_label}"));
            }
            AdeEvent::DeliveryReady { units, .. } => {
                self.delivery_units = units;
                self.status_label = "待验收".into();
                self.push_event(format!("交付包就绪：{units} 个审查单元"));
            }
            AdeEvent::RunFinished { status, .. } => {
                self.status_label = status.label().to_string();
                self.finished_at = Some(Instant::now());
                self.push_event(format!("运行结束：{}", status.label()));
            }
            AdeEvent::ReviewUpdated { status, .. } => {
                self.status_label = status.label().to_string();
                self.push_event(format!("验收状态更新：{}", status.label()));
            }
        }
    }
}

pub fn make_live_sink(live: Arc<Mutex<AdeLiveState>>) -> AdeEventSink {
    Arc::new(move |event| {
        if let Ok(mut guard) = live.lock() {
            guard.apply(event);
        }
    })
}

fn truncate(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        text.to_string()
    } else {
        let mut out: String = text.chars().take(max_chars).collect();
        out.push('…');
        out
    }
}

/// 所有可选角色（key 与 provider 配置 serde 值一致）。
pub const ROLE_KEYS: [(&str, AgentRole); 5] = [
    ("planning", AgentRole::Planning),
    ("coding", AgentRole::Coding),
    ("testing", AgentRole::Testing),
    ("review", AgentRole::Review),
    ("integration", AgentRole::Integration),
];

pub fn role_key(role: AgentRole) -> &'static str {
    match role {
        AgentRole::Planning => "planning",
        AgentRole::Coding => "coding",
        AgentRole::Testing => "testing",
        AgentRole::Review => "review",
        AgentRole::Integration => "integration",
    }
}

/// Agent 新增/编辑表单缓冲。
#[derive(Debug, Clone)]
pub struct AdeAgentForm {
    pub editing_id: Option<String>,
    pub id: String,
    pub display_name: String,
    pub kind: String,
    pub protocol: String,
    pub command: String,
    pub args: String,
    pub prompt_delivery: String,
    pub resume_args: String,
    pub acp_command: String,
    pub acp_args: String,
    pub config_dir: String,
    pub enabled: bool,
    pub roles: BTreeSet<String>,
}

impl AdeAgentForm {
    pub fn blank() -> Self {
        let mut roles = BTreeSet::new();
        roles.insert("coding".into());
        roles.insert("testing".into());
        roles.insert("integration".into());
        Self {
            editing_id: None,
            id: String::new(),
            display_name: String::new(),
            kind: "custom".into(),
            protocol: "auto".into(),
            command: String::new(),
            args: String::new(),
            prompt_delivery: "stdin".into(),
            resume_args: String::new(),
            acp_command: String::new(),
            acp_args: String::new(),
            config_dir: String::new(),
            enabled: true,
            roles,
        }
    }

    pub fn from_agent(
        descriptor: Option<&AgentRuntimeDescriptor>,
        entry: Option<&AgentConfigEntry>,
    ) -> Self {
        let id = entry
            .map(|e| e.id.clone())
            .or_else(|| descriptor.map(|d| d.id.clone()))
            .unwrap_or_default();
        let mut form = Self::blank();
        form.editing_id = Some(id.clone());
        form.id = id;
        form.display_name = entry
            .and_then(|e| e.display_name.clone())
            .or_else(|| descriptor.map(|d| d.display_name.clone()))
            .unwrap_or_default();
        form.kind = entry
            .and_then(|e| e.kind.as_ref())
            .or_else(|| descriptor.map(|d| &d.kind))
            .map(kind_key)
            .unwrap_or("custom")
            .to_string();
        form.protocol = entry
            .and_then(|e| e.protocol)
            .map(protocol_key)
            .unwrap_or("auto")
            .to_string();
        form.command = entry.and_then(|e| e.command.clone()).unwrap_or_default();
        form.args = entry
            .and_then(|e| e.args.clone())
            .map(|args| args.join("\n"))
            .unwrap_or_default();
        form.prompt_delivery = entry
            .and_then(|e| e.prompt_delivery.clone())
            .unwrap_or_else(|| "stdin".into());
        form.resume_args = entry
            .and_then(|e| e.resume_args.clone())
            .map(|args| args.join("\n"))
            .unwrap_or_default();
        form.acp_command = entry.and_then(|e| e.acp_command.clone()).unwrap_or_default();
        form.acp_args = entry
            .and_then(|e| e.acp_args.clone())
            .map(|args| args.join("\n"))
            .unwrap_or_default();
        form.config_dir = entry.and_then(|e| e.config_dir.clone()).unwrap_or_default();
        form.enabled = entry.and_then(|e| e.enabled).unwrap_or(true);
        if let Some(roles) = entry.and_then(|e| e.roles.clone()) {
            form.roles.clear();
            for role in roles {
                form.roles.insert(role_key(role).to_string());
            }
        } else if let Some(descriptor) = descriptor {
            form.roles.clear();
            for role in &descriptor.roles {
                form.roles.insert(role_key(*role).to_string());
            }
        }
        form
    }

    pub fn to_entry(&self) -> std::result::Result<AgentConfigEntry, String> {
        let id = self.id.trim();
        if id.is_empty() {
            return Err("Agent id 不能为空".into());
        }
        if !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return Err("Agent id 仅支持字母、数字、- 和 _".into());
        }
        let roles: Vec<AgentRole> = ROLE_KEYS
            .iter()
            .filter(|(key, _)| self.roles.contains(*key))
            .map(|(_, role)| *role)
            .collect();
        if roles.is_empty() {
            return Err("至少选择一个角色".into());
        }
        let non_empty = |value: &str| {
            let trimmed = value.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        };
        let lines = |value: &str| -> Option<Vec<String>> {
            let items: Vec<String> = value
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(ToString::to_string)
                .collect();
            (!items.is_empty()).then_some(items)
        };
        Ok(AgentConfigEntry {
            id: id.to_string(),
            display_name: non_empty(&self.display_name),
            enabled: Some(self.enabled),
            command: non_empty(&self.command),
            args: lines(&self.args),
            prompt_delivery: Some(self.prompt_delivery.clone()),
            config_dir: non_empty(&self.config_dir),
            roles: Some(roles),
            kind: Some(parse_kind(&self.kind)),
            protocol: match self.protocol.as_str() {
                "cli" => Some(AgentProtocol::Cli),
                "acp" => Some(AgentProtocol::Acp),
                _ => None,
            },
            resume_args: lines(&self.resume_args),
            acp_command: non_empty(&self.acp_command),
            acp_args: lines(&self.acp_args),
            acp_resume_args: None,
        })
    }
}

pub fn kind_key(kind: &AgentRuntimeKind) -> &'static str {
    match kind {
        AgentRuntimeKind::Codex => "codex",
        AgentRuntimeKind::ClaudeCode => "claude_code",
        AgentRuntimeKind::Qoder => "qoder",
        AgentRuntimeKind::WorkBuddy => "work_buddy",
        AgentRuntimeKind::CodeBuddy => "code_buddy",
        AgentRuntimeKind::DeepSeekHarness => "deepseek_harness",
        AgentRuntimeKind::OpenCode => "open_code",
        _ => "custom",
    }
}

pub fn kind_options() -> [(&'static str, &'static str); 8] {
    [
        ("custom", "自定义"),
        ("open_code", "OpenCode"),
        ("codex", "Codex"),
        ("claude_code", "Claude Code"),
        ("qoder", "Qoder"),
        ("work_buddy", "WorkBuddy"),
        ("code_buddy", "CodeBuddy"),
        ("deepseek_harness", "DeepSeek Harness (dsh)"),
    ]
}

fn parse_kind(value: &str) -> AgentRuntimeKind {
    match value {
        "codex" => AgentRuntimeKind::Codex,
        "claude_code" => AgentRuntimeKind::ClaudeCode,
        "qoder" => AgentRuntimeKind::Qoder,
        "work_buddy" => AgentRuntimeKind::WorkBuddy,
        "code_buddy" => AgentRuntimeKind::CodeBuddy,
        "deepseek_harness" => AgentRuntimeKind::DeepSeekHarness,
        "open_code" => AgentRuntimeKind::OpenCode,
        _ => AgentRuntimeKind::Custom,
    }
}

pub fn protocol_key(protocol: AgentProtocol) -> &'static str {
    match protocol {
        AgentProtocol::Cli => "cli",
        AgentProtocol::Acp => "acp",
    }
}

/// ADE 面板的纯 UI 辅助状态（不参与持久化）。
#[derive(Default)]
pub struct AdeUiState {
    pub live: Arc<Mutex<AdeLiveState>>,
    pub agent_form: Option<AdeAgentForm>,
    pub agent_form_error: String,
    pub agent_overrides: Vec<AgentConfigEntry>,
    /// 审查单过滤：all / pending / approved / rejected
    pub review_filter: String,
    /// 后台 Agent 探测完成信号（避免在 UI 线程同步执行 `--version` 探测）。
    pub agents_refresh_rx: Option<std::sync::mpsc::Receiver<()>>,
    /// 后台探测完成后的提示文案。
    pub agents_refresh_note: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness_runtime::ade::{AdeEvent, TaskState, WorkTask};
    use harness_capability::agent_runtime::AgentRuntimeDescriptor;

    #[test]
    fn agent_form_roundtrip_and_validation() {
        let descriptor = AgentRuntimeDescriptor {
            id: "demo".into(),
            display_name: "Demo".into(),
            kind: AgentRuntimeKind::OpenCode,
            protocol: AgentProtocol::Acp,
            command: "opencode".into(),
            available: true,
            version: None,
            config_dir: None,
            roles: vec![AgentRole::Coding, AgentRole::Testing],
            detail: String::new(),
        };
        let entry = AgentConfigEntry {
            id: "demo".into(),
            display_name: Some("Demo".into()),
            enabled: Some(true),
            command: Some("opencode".into()),
            args: Some(vec!["run".into(), "--format".into(), "json".into()]),
            prompt_delivery: Some("arg_last".into()),
            config_dir: None,
            roles: Some(vec![AgentRole::Coding]),
            kind: Some(AgentRuntimeKind::OpenCode),
            protocol: Some(AgentProtocol::Cli),
            resume_args: Some(vec!["--session".into(), "{session}".into()]),
            acp_command: None,
            acp_args: None,
            acp_resume_args: None,
        };
        let form = AdeAgentForm::from_agent(Some(&descriptor), Some(&entry));
        assert_eq!(form.id, "demo");
        assert_eq!(form.protocol, "cli");
        assert_eq!(form.prompt_delivery, "arg_last");
        assert_eq!(form.args, "run\n--format\njson");
        let back = form.to_entry().unwrap();
        assert_eq!(back.id, "demo");
        assert_eq!(back.roles, Some(vec![AgentRole::Coding]));
        assert_eq!(back.protocol, Some(AgentProtocol::Cli));
        assert_eq!(back.kind, Some(AgentRuntimeKind::OpenCode));

        let mut blank = AdeAgentForm::blank();
        assert!(blank.to_entry().is_err(), "空 id 应校验失败");
        blank.id = "my agent".into();
        assert!(blank.to_entry().is_err(), "非法 id 应校验失败");
        blank.id = "my_agent".into();
        blank.roles.clear();
        assert!(blank.to_entry().is_err(), "未选角色应校验失败");
        blank.roles.insert("coding".into());
        let entry = blank.to_entry().unwrap();
        assert_eq!(entry.id, "my_agent");
        assert_eq!(entry.protocol, None); // auto

        // CodeBuddy 与 DeepSeek Harness 应出现在类型选项中并可往返
        let keys: Vec<&str> = kind_options().iter().map(|(key, _)| *key).collect();
        assert!(keys.contains(&"code_buddy") && keys.contains(&"deepseek_harness"));
        let mut form = AdeAgentForm::blank();
        form.id = "cb".into();
        form.kind = "code_buddy".into();
        let entry = form.to_entry().unwrap();
        assert_eq!(entry.kind, Some(AgentRuntimeKind::CodeBuddy));
        let mut form = AdeAgentForm::blank();
        form.id = "dsh".into();
        form.kind = "deepseek_harness".into();
        let entry = form.to_entry().unwrap();
        assert_eq!(entry.kind, Some(AgentRuntimeKind::DeepSeekHarness));
    }

    #[test]
    fn live_state_projects_progress_tools_and_takeover() {
        let mut live = AdeLiveState::default();
        live.apply(AdeEvent::RunCreated {
            run_id: "r1".into(),
            title: "demo".into(),
        });
        let task = WorkTask {
            id: "t1".into(),
            title: "实施".into(),
            role: AgentRole::Coding,
            depends_on: vec![],
            instruction: "do".into(),
            expected_output: "done".into(),
            state: TaskState::Pending,
            assignee: None,
            attempts: 0,
            summary: None,
            artifacts: vec![],
            changed_files: vec![],
            error: None,
            started_ms: None,
            finished_ms: None,
            permission: Default::default(),
            session_id: None,
            resume_from: None,
        };
        live.apply(AdeEvent::PlanReady {
            run_id: "r1".into(),
            tasks: vec![task],
        });
        assert_eq!(live.total_count(), 1);
        assert_eq!(live.tasks["t1"].state, TaskState::Pending);
        live.apply(AdeEvent::TaskStarted {
            run_id: "r1".into(),
            task_id: "t1".into(),
            runtime_id: "primary".into(),
            role: AgentRole::Coding,
        });
        assert_eq!(live.tasks["t1"].assignee.as_deref(), Some("primary"));
        assert_eq!(live.tasks["t1"].state, TaskState::Running);
        assert_eq!(live.running_count(), 1);
        live.apply(AdeEvent::Agent {
            run_id: "r1".into(),
            task_id: "t1".into(),
            event: AgentRuntimeEvent::ToolCall {
                name: "bash".into(),
                input: "ls".into(),
            },
        });
        assert_eq!(live.tasks["t1"].tool_calls, 1);
        assert_eq!(live.tasks["t1"].tool_names, vec!["bash"]);
        // 卡死/失败后自动接管
        live.apply(AdeEvent::TaskFailover {
            run_id: "r1".into(),
            task_id: "t1".into(),
            from: "primary".into(),
            to: "backup".into(),
            reason: "stalled".into(),
        });
        live.apply(AdeEvent::TaskStarted {
            run_id: "r1".into(),
            task_id: "t1".into(),
            runtime_id: "backup".into(),
            role: AgentRole::Coding,
        });
        assert_eq!(live.tasks["t1"].assignee.as_deref(), Some("backup"));
        assert_eq!(live.tasks["t1"].attempts, 2);
        assert_eq!(live.tasks["t1"].takeovers.len(), 1);
        assert!(live.tasks["t1"].takeovers[0].contains("primary → backup"));
        live.apply(AdeEvent::TaskFinished {
            run_id: "r1".into(),
            task_id: "t1".into(),
            ok: true,
            summary: "完成".into(),
        });
        assert_eq!(live.tasks["t1"].state, TaskState::Done);
        assert_eq!(live.done_count(), 1);
        live.apply(AdeEvent::RunFinished {
            run_id: "r1".into(),
            status: harness_runtime::ade::RunStatus::WaitingReview,
        });
        assert_eq!(live.status_label, "待验收");
        assert!(!live.looks_running());
    }
}
