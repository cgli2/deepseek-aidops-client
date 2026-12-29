//! ADE 工作台（重做版）：任务台 / 执行监控 / 审查验收 / Agent 舰队 / 自我进化。
//!
//! 人类只管头尾：需求澄清评审与技能绑定 → 多 Agent 实时编排与交接监督 → 最小审查单元验收；
//! Agent 舰队支持增删改、启停与重新探测；任务卡实时展示执行 Agent、进度、工具调用与产物。

use std::path::PathBuf;
use std::time::{Duration, Instant};

use harness_capability::agent_runtime::{AgentPermissionMode, AgentPermissionPolicy};
use harness_runtime::ade::{
    load_corpus, remove_entry as remove_agent_entry, run_corpus, set_enabled as set_agent_enabled,
    upsert_entry as upsert_agent_entry, AdeOrchestrator, AdeRun, AdeStore, AgentConfigEntry,
    DiffLineKind, EvalRunOptions, EvolutionEngine, EvolutionPatchFile, EvolutionStage,
    EvolutionTarget, FollowUpStatus, ReviewDecision, ReviewVerdict, RunStatus, TaskState,
};

use super::ade_live::{make_live_sink, AdeAgentForm, AdeLiveState, LiveTask, ROLE_KEYS};
use super::fonts::{FONT_BODY, FONT_CAPTION, FONT_CODE, FONT_DISPLAY, FONT_SECONDARY, FONT_TITLE, FONT_UI};
use super::theme::Palette;
use super::*;

enum AdeAction {
    Start {
        raw: String,
        auto_answer: bool,
        permission: AgentPermissionMode,
    },
    Answer {
        run_id: String,
        answers: Vec<(String, String)>,
    },
    Decide {
        run_id: String,
        unit_id: String,
        decision: ReviewDecision,
    },
    Rework {
        run_id: String,
        note: String,
    },
    SaveAgent {
        entry: AgentConfigEntry,
        display_name: Option<String>,
    },
    DeleteAgent {
        id: String,
        custom: bool,
    },
    SetAgentEnabled {
        id: String,
        enabled: bool,
    },
    Validate {
        proposal_id: String,
    },
    Approve {
        proposal_id: String,
        note: String,
    },
    Reject {
        proposal_id: String,
        reason: String,
    },
    Apply {
        proposal_id: String,
    },
    Rollback {
        proposal_id: String,
    },
    ProposeFromRun {
        run_id: String,
    },
    NewSelfProposal {
        note: String,
    },
    IngestMonitoring,
    RunEval,
    EvaluateFollowups,
    RefreshAgents,
}

// ───────────────────────────── 通用视觉组件 ─────────────────────────────

fn card(pal: &Palette) -> egui::Frame {
    egui::Frame::none()
        .fill(pal.card_bg)
        .stroke(egui::Stroke::new(1.0, pal.card_border))
        .rounding(egui::Rounding::same(10.0))
        .inner_margin(egui::Margin::same(12.0))
}

fn pill(ui: &mut egui::Ui, pal: &Palette, text: &str, color: egui::Color32) {
    widgets::badge_pill(ui, text, color, pal.field, pal.card_border);
}

fn empty_state(ui: &mut egui::Ui, pal: &Palette, title: &str, hint: &str) {
    ui.vertical_centered(|ui| {
        ui.add_space(24.0);
        ui.label(egui::RichText::new(title).size(FONT_TITLE).color(pal.dim));
        ui.add_space(4.0);
        ui.label(egui::RichText::new(hint).size(FONT_SECONDARY).color(pal.dim));
        ui.add_space(24.0);
    });
}

fn section_title(ui: &mut egui::Ui, pal: &Palette, title: &str, subtitle: &str) {
    ui.label(egui::RichText::new(title).size(FONT_TITLE).color(pal.text));
    if !subtitle.is_empty() {
        ui.label(
            egui::RichText::new(subtitle)
                .size(FONT_SECONDARY)
                .color(pal.dim),
        );
    }
}

fn state_color(pal: &Palette, state: TaskState) -> egui::Color32 {
    match state {
        TaskState::Done => pal.success,
        TaskState::Failed => pal.err_text,
        TaskState::Running => pal.accent,
        TaskState::Skipped => pal.dim,
        TaskState::Pending => pal.dim,
    }
}

fn run_status_color(pal: &Palette, status: RunStatus) -> egui::Color32 {
    match status {
        RunStatus::Completed => pal.success,
        RunStatus::Failed => pal.err_text,
        RunStatus::Running => pal.accent,
        RunStatus::WaitingReview => pal.warn,
        RunStatus::ChangesRequested => pal.warn,
        RunStatus::NeedsClarification => pal.warn,
        RunStatus::ReadyForImplementation => pal.info,
    }
}

fn risk_color(pal: &Palette, risk: harness_runtime::ade::RiskLevel) -> egui::Color32 {
    match risk {
        harness_runtime::ade::RiskLevel::Low => pal.success,
        harness_runtime::ade::RiskLevel::Medium => pal.warn,
        harness_runtime::ade::RiskLevel::High => pal.err_text,
    }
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

fn fmt_duration(duration: Duration) -> String {
    let secs = duration.as_secs();
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m{:02}s", secs / 60, secs % 60)
    } else {
        format!("{}h{:02}m", secs / 3600, (secs % 3600) / 60)
    }
}

fn ago(at: Instant) -> String {
    let secs = at.elapsed().as_secs_f32();
    if secs < 1.0 {
        "刚刚".into()
    } else if secs < 60.0 {
        format!("{:.0} 秒前", secs)
    } else if secs < 3600.0 {
        format!("{:.0} 分钟前", secs / 60.0)
    } else {
        format!("{:.0} 小时前", secs / 3600.0)
    }
}

fn progress_bar(ui: &mut egui::Ui, pal: &Palette, fraction: f32, label: String) {
    let height = 8.0;
    ui.horizontal(|ui| {
        let (rect, _) = ui.allocate_exact_size(
            egui::vec2((ui.available_width() - 60.0).max(80.0), height),
            egui::Sense::hover(),
        );
        ui.painter()
            .rect_filled(rect, egui::Rounding::same(4.0), pal.field);
        let clamped = fraction.clamp(0.0, 1.0);
        if clamped > 0.004 {
            let fill = egui::Rect::from_min_size(
                rect.min,
                egui::vec2(rect.width() * clamped, height),
            );
            let color = if clamped >= 0.999 {
                pal.success
            } else {
                pal.accent
            };
            ui.painter()
                .rect_filled(fill, egui::Rounding::same(4.0), color);
        }
        ui.label(
            egui::RichText::new(label)
                .size(FONT_CAPTION)
                .color(pal.dim),
        );
    });
}

fn input_lines(text: &str) -> String {
    text.replace('\r', "")
}

// ───────────────────────────── 入口与刷新 ─────────────────────────────

pub(super) fn show(state: &mut AppState, ctx: &egui::Context, pal: Palette) {
    if !state.ade_open {
        return;
    }
    if state.ade_loaded_project != state.active_project {
        reload(state);
    }
    poll_bg(state);
    poll_agents_refresh(state);
    let live_running = state
        .ade_ui
        .live
        .lock()
        .map(|live| live.looks_running())
        .unwrap_or(false);
    if state.ade_busy || live_running || state.ade_ui.agents_refresh_rx.is_some() {
        ctx.request_repaint_after(Duration::from_millis(250));
    }

    let mut actions: Vec<AdeAction> = Vec::new();
    let mut open = true;
    egui::Window::new("ADE 工作台")
        .id(egui::Id::new("ade_workspace"))
        .open(&mut open)
        .default_size([1240.0, 800.0])
        .min_width(980.0)
        .min_height(640.0)
        .resizable(true)
        .show(ctx, |ui| {
            // 顶部标题栏
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.label(
                        egui::RichText::new("ADE 工作台")
                            .size(FONT_DISPLAY)
                            .strong()
                            .color(pal.text),
                    );
                    ui.label(
                        egui::RichText::new("头：需求澄清 · 评审 · 技能    中：多 Agent 实时监督与自动接管    尾：最小审查单元验收")
                            .size(FONT_SECONDARY)
                            .color(pal.dim),
                    );
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if widgets::ghost_button(ui, &pal, "刷新") {
                        reload(state);
                    }
                    if state.ade_busy {
                        ui.spinner();
                        ui.label(
                            egui::RichText::new("后台执行中")
                                .size(FONT_SECONDARY)
                                .color(pal.warn),
                        );
                    }
                });
            });
            ui.add_space(8.0);

            // 页签导航
            let tabs = ["任务台", "执行监控", "审查验收", "Agent 舰队", "自我进化"];
            let selected = match state.ade_tab.as_str() {
                "monitor" | "run" => 1,
                "review" => 2,
                "agents" => 3,
                "evolution" => 4,
                _ => 0,
            };
            if let Some(index) = widgets::segmented_tabs(ui, &pal, &tabs, selected) {
                state.ade_tab = match index {
                    1 => "monitor".into(),
                    2 => "review".into(),
                    3 => "agents".into(),
                    4 => "evolution".into(),
                    _ => "head".into(),
                };
            }
            ui.add_space(6.0);
            if !state.ade_note.is_empty() {
                egui::Frame::none()
                    .fill(pal.field)
                    .rounding(egui::Rounding::same(6.0))
                    .inner_margin(egui::Margin::symmetric(10.0, 6.0))
                    .show(ui, |ui| {
                        ui.label(
                            egui::RichText::new(&state.ade_note)
                                .size(FONT_SECONDARY)
                                .color(pal.accent),
                        );
                    });
                ui.add_space(6.0);
            }
            ui.separator();
            ui.add_space(8.0);

            let tab = state.ade_tab.clone();
            egui::ScrollArea::vertical()
                .id_salt("ade-main-scroll")
                .auto_shrink([false, false])
                .show(ui, |ui| match tab.as_str() {
                    "monitor" | "run" => show_monitor(state, ui, &pal, &mut actions),
                    "review" => show_review(state, ui, &pal, &mut actions),
                    "agents" => show_agents(state, ui, &pal, &mut actions),
                    "evolution" => show_evolution(state, ui, &pal, &mut actions),
                    _ => show_head(state, ui, &pal, &mut actions),
                });
        });
    if !open {
        state.ade_open = false;
    }
    show_trace_window(state, ctx, pal);
    for action in actions {
        run_action(state, action);
    }
}

fn reload(state: &mut AppState) {
    let ws = PathBuf::from(&state.active_project);
    let project_changed = state.ade_loaded_project != state.active_project;
    // 只在工作区确实切换时后台探测，绝不在 UI 线程同步执行 `--version` 探测。
    if project_changed {
        let provider_ws = state.host.agent_runtimes.current_workspace();
        if provider_ws.as_deref() != Some(ws.as_path()) {
            spawn_agents_refresh(state, None);
        }
    }
    state.ade_runs = AdeStore::new(&ws).list_runs();
    state.ade_evolution = EvolutionEngine::new(&ws).list();
    state.ade_agents = state.host.agent_runtimes.descriptors();
    state.ade_ui.agent_overrides =
        harness_runtime::ade::load_entries(&ws).unwrap_or_default();
    state.ade_loaded_project = state.active_project.clone();
    let still_exists = state
        .ade_selected
        .as_ref()
        .map(|id| state.ade_runs.iter().any(|run| &run.run_id == id))
        .unwrap_or(false);
    if !still_exists {
        state.ade_selected = state.ade_runs.first().map(|run| run.run_id.clone());
    }
}

/// 在后台线程切换工作区并重新探测 Agent，完成后通过通道通知 UI 就地刷新。
fn spawn_agents_refresh(state: &mut AppState, success_note: Option<String>) {
    let runtimes = state.host.agent_runtimes.clone();
    let ws = PathBuf::from(&state.active_project);
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("ade-agent-refresh".into())
        .spawn(move || {
            runtimes.set_workspace(&ws);
            runtimes.refresh();
            let _ = tx.send(());
        })
        .ok();
    state.ade_ui.agents_refresh_rx = Some(rx);
    state.ade_ui.agents_refresh_note = success_note;
    if state.ade_ui.agents_refresh_rx.is_some() && !state.ade_busy {
        state.ade_note = "正在后台探测 Agent…".into();
    }
}

fn poll_agents_refresh(state: &mut AppState) {
    let received = state
        .ade_ui
        .agents_refresh_rx
        .as_ref()
        .map(|rx| rx.try_recv());
    let done = match received {
        Some(Ok(())) | Some(Err(std::sync::mpsc::TryRecvError::Disconnected)) => true,
        _ => false,
    };
    if !done {
        return;
    }
    state.ade_ui.agents_refresh_rx = None;
    let ws = PathBuf::from(&state.active_project);
    state.ade_agents = state.host.agent_runtimes.descriptors();
    state.ade_ui.agent_overrides = harness_runtime::ade::load_entries(&ws).unwrap_or_default();
    if let Some(note) = state.ade_ui.agents_refresh_note.take() {
        state.ade_note = note;
    } else if state.ade_note == "正在后台探测 Agent…" {
        state.ade_note = format!("已更新 {} 个 Agent", state.ade_agents.len());
    }
}

fn poll_bg(state: &mut AppState) {
    let received = state.ade_rx.as_ref().map(|rx| rx.try_recv());
    match received {
        Some(Ok(result)) => {
            state.ade_rx = None;
            state.ade_busy = false;
            match result {
                Ok(message) => state.ade_note = message,
                Err(error) => state.ade_note = format!("失败：{error}"),
            }
            reload(state);
            // 用持久化状态收口实时状态，避免停留在“执行中”。
            let live_run_id = state
                .ade_ui
                .live
                .lock()
                .ok()
                .and_then(|live| live.run_id.clone());
            if let Some(run_id) = live_run_id {
                if let Some(run) = state.ade_runs.iter().find(|run| run.run_id == run_id) {
                    if let Ok(mut live) = state.ade_ui.live.lock() {
                        live.status_label = run.status.label().to_string();
                        if live.finished_at.is_none() && run.status != RunStatus::Running {
                            live.finished_at = Some(Instant::now());
                        }
                    }
                }
            }
        }
        Some(Err(std::sync::mpsc::TryRecvError::Disconnected)) => {
            state.ade_rx = None;
            state.ade_busy = false;
            state.ade_note = "后台任务异常结束".into();
        }
        _ => {}
    }
}

fn selected_run(state: &AppState) -> Option<AdeRun> {
    let id = state.ade_selected.as_ref()?;
    state.ade_runs.iter().find(|run| &run.run_id == id).cloned()
}

fn run_selector(ui: &mut egui::Ui, state: &mut AppState, pal: &Palette) {
    let selected_text = selected_run(state)
        .map(|run| format!("[{}] {} · {}", run.status.label(), run.title, run.run_id))
        .unwrap_or_else(|| "选择运行记录".into());
    egui::ComboBox::from_id_salt("ade-run-select")
        .selected_text(egui::RichText::new(selected_text).size(FONT_BODY))
        .width(420.0)
        .show_ui(ui, |ui| {
            for run in &state.ade_runs {
                let label = format!(
                    "[{}] {} · {}",
                    run.status.label(),
                    run.title,
                    run.run_id
                );
                if ui
                    .selectable_label(
                        state.ade_selected.as_deref() == Some(run.run_id.as_str()),
                        label,
                    )
                    .clicked()
                {
                    state.ade_selected = Some(run.run_id.clone());
                }
            }
        });
    if let Some(run) = selected_run(state) {
        pill(ui, pal, run.status.label(), run_status_color(pal, run.status));
        ui.label(
            egui::RichText::new(format!("任务 {} 个 · 审查单元 {}", run.work_order.tasks.len(), run.delivery.as_ref().map(|d| d.units.len()).unwrap_or(0)))
                .size(FONT_CAPTION)
                .color(pal.dim),
        );
    }
}

// ───────────────────────────── 任务台（头） ─────────────────────────────

fn show_head(state: &mut AppState, ui: &mut egui::Ui, pal: &Palette, actions: &mut Vec<AdeAction>) {
    ui.columns(2, |cols| {
        // 左：创建需求
        card(pal).show(&mut cols[0], |ui| {
            section_title(
                ui,
                pal,
                "创建需求",
                "支持 Markdown 小节：目标 / 非目标 / 约束 / 验收标准；系统自动澄清、评审并绑定经验技能。",
            );
            ui.add_space(6.0);
            ui.add(
                egui::TextEdit::multiline(&mut state.ade_requirement)
                    .desired_rows(10)
                    .desired_width(f32::INFINITY)
                    .hint_text("## 目标\n...\n## 验收标准\n- ...\n## 约束\n- ..."),
            );
            ui.add_space(8.0);
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    egui::RichText::new("外部 Agent 权限")
                        .size(FONT_SECONDARY)
                        .color(pal.dim),
                );
                let labels = ["只读", "工作区写入", "完全访问"];
                let selected = match state.ade_permission.as_str() {
                    "read_only" => 0,
                    "full_access" => 2,
                    _ => 1,
                };
                if let Some(index) = widgets::segmented_tabs(ui, pal, &labels, selected) {
                    state.ade_permission = match index {
                        0 => "read_only".into(),
                        2 => "full_access".into(),
                        _ => "workspace_write".into(),
                    };
                }
            });
            ui.add_space(8.0);
            let can_start = !state.ade_busy && !state.ade_requirement.trim().is_empty();
            let permission = AgentPermissionMode::parse(&state.ade_permission)
                .unwrap_or(AgentPermissionMode::WorkspaceWrite);
            ui.horizontal(|ui| {
                if widgets::accent_button_ex(ui, pal, "开始编排", can_start) {
                    actions.push(AdeAction::Start {
                        raw: state.ade_requirement.clone(),
                        auto_answer: false,
                        permission,
                    });
                }
                if widgets::ghost_button(ui, pal, "默认澄清并执行") && can_start {
                    actions.push(AdeAction::Start {
                        raw: state.ade_requirement.clone(),
                        auto_answer: true,
                        permission,
                    });
                }
            });
            ui.add_space(4.0);
            ui.label(
                egui::RichText::new("有歧义时会停在「待澄清」，不会在头部未确认前派发任何 Agent。")
                    .size(FONT_CAPTION)
                    .color(pal.dim),
            );
        });

        // 右：运行记录
        card(pal).show(&mut cols[1], |ui| {
            section_title(
                ui,
                pal,
                &format!("运行记录（{}）", state.ade_runs.len()),
                "选择运行可进入实时监控或审查验收",
            );
            ui.add_space(6.0);
            if state.ade_runs.is_empty() {
                ui.label(
                    egui::RichText::new("还没有运行记录。在左侧填写需求并点击「开始编排」。")
                        .size(FONT_SECONDARY)
                        .color(pal.dim),
                );
            } else {
                let runs = state.ade_runs.clone();
                for run in runs {
                    let selected = state.ade_selected.as_deref() == Some(run.run_id.as_str());
                    let response = egui::Frame::none()
                        .fill(if selected { pal.field } else { egui::Color32::TRANSPARENT })
                        .stroke(egui::Stroke::new(
                            1.0,
                            if selected { pal.accent } else { pal.card_border },
                        ))
                        .rounding(egui::Rounding::same(8.0))
                        .inner_margin(egui::Margin::symmetric(10.0, 8.0))
                        .show(ui, |ui| {
                            ui.horizontal_wrapped(|ui| {
                                pill(ui, pal, run.status.label(), run_status_color(pal, run.status));
                                ui.label(
                                    egui::RichText::new(&run.title)
                                        .size(FONT_BODY)
                                        .color(pal.text),
                                );
                            });
                            ui.label(
                                egui::RichText::new(format!(
                                    "{} · 任务 {} · 审查单元 {}",
                                    run.run_id,
                                    run.work_order.tasks.len(),
                                    run.delivery.as_ref().map(|d| d.units.len()).unwrap_or(0)
                                ))
                                .size(FONT_CAPTION)
                                .color(pal.dim),
                            );
                        })
                        .response;
                    if response.interact(egui::Sense::click()).clicked() {
                        state.ade_selected = Some(run.run_id.clone());
                        state.ade_tab = if run.delivery.is_some() && run.status == RunStatus::WaitingReview {
                            "review".into()
                        } else {
                            "monitor".into()
                        };
                    }
                    ui.add_space(6.0);
                }
            }
        });
    });
}

// ───────────────────────────── 执行监控 ─────────────────────────────

fn persisted_live(run: &AdeRun) -> AdeLiveState {
    let mut live = AdeLiveState {
        run_id: Some(run.run_id.clone()),
        title: run.title.clone(),
        status_label: run.status.label().to_string(),
        delivery_units: run.delivery.as_ref().map(|d| d.units.len()).unwrap_or(0),
        ..AdeLiveState::default()
    };
    for task in &run.work_order.tasks {
        let mut item = LiveTask {
            id: task.id.clone(),
            title: task.title.clone(),
            role: task.role,
            assignee: task.assignee.clone(),
            state: task.state,
            started_at: None,
            finished_at: None,
            last_activity: task
                .summary
                .as_deref()
                .or(task.error.as_deref())
                .map(|text| truncate_chars(text.trim(), 140)),
            last_event_at: None,
            tool_calls: 0,
            tool_names: Vec::new(),
            changed_files: task.changed_files.clone(),
            summary: task.summary.clone(),
            error: task.error.clone(),
            attempts: task.attempts,
            takeovers: Vec::new(),
        };
        if matches!(task.state, TaskState::Failed | TaskState::Skipped) && item.error.is_none() {
            item.error = Some("任务未成功完成".into());
        }
        live.tasks.insert(task.id.clone(), item);
    }
    live
}

fn current_live(state: &AppState, run: &AdeRun) -> AdeLiveState {
    let live = state.ade_ui.live.lock().ok().map(|guard| guard.clone());
    match live {
        Some(live) if live.run_id.as_deref() == Some(run.run_id.as_str()) => live,
        _ => persisted_live(run),
    }
}

fn show_monitor(
    state: &mut AppState,
    ui: &mut egui::Ui,
    pal: &Palette,
    actions: &mut Vec<AdeAction>,
) {
    if state.ade_runs.is_empty() {
        empty_state(ui, pal, "暂无运行记录", "先在「任务台」创建需求并开始编排");
        return;
    }
    run_selector(ui, state, pal);
    ui.add_space(10.0);
    let Some(run) = selected_run(state) else {
        return;
    };
    let live = current_live(state, &run);
    let is_live_run = state
        .ade_ui
        .live
        .lock()
        .ok()
        .and_then(|guard| guard.run_id.clone())
        .as_deref()
        == Some(run.run_id.as_str());

    // 顶部总览卡
    card(pal).show(ui, |ui| {
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.label(
                    egui::RichText::new(&run.title)
                        .size(FONT_TITLE)
                        .color(pal.text),
                );
                ui.label(
                    egui::RichText::new(format!("运行 {} · 目标：{}", run.run_id, run.requirement.goals.first().map(String::as_str).unwrap_or("")))
                        .size(FONT_SECONDARY)
                        .color(pal.dim),
                );
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                pill(ui, pal, &live.status_label, run_status_color(pal, run.status));
                if widgets::ghost_button(ui, pal, "查看全部痕迹") {
                    state.ade_trace = Some((run.run_id.clone(), None));
                }
            });
        });
        ui.add_space(8.0);
        let total = live.total_count();
        let done = live.done_count();
        let running = live.running_count();
        let failed = live.failed_count();
        let pending = total.saturating_sub(done + running + failed);
        let fraction = if total > 0 { done as f32 / total as f32 } else { 0.0 };
        progress_bar(
            ui,
            pal,
            fraction,
            format!("{done}/{total} 完成"),
        );
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            pill(ui, pal, &format!("进行中 {running}"), pal.accent);
            pill(ui, pal, &format!("待执行 {pending}"), pal.dim);
            pill(ui, pal, &format!("已完成 {done}"), pal.success);
            pill(
                ui,
                pal,
                &format!("失败/跳过 {failed}"),
                if failed > 0 { pal.err_text } else { pal.dim },
            );
            if let Some(started) = live.started_at {
                let end = live.finished_at.unwrap_or_else(Instant::now);
                ui.label(
                    egui::RichText::new(format!("用时 {}", fmt_duration(end.duration_since(started))))
                        .size(FONT_CAPTION)
                        .color(pal.dim),
                );
            }
            if is_live_run && (state.ade_busy || live.looks_running()) {
                ui.spinner();
                ui.label(
                    egui::RichText::new("实时监督中（失败/卡死会自动切换其他 Agent 接管）")
                        .size(FONT_CAPTION)
                        .color(pal.accent),
                );
            }
        });
        if let Some(gate) = &run.merge_gate {
            ui.add_space(4.0);
            ui.label(
                egui::RichText::new(format!(
                    "并行合并门禁：{}（合并任务 {}，自动合并同文件 {}）{}",
                    if gate.ok { "通过" } else { "失败" },
                    gate.merged_tasks.len(),
                    gate.resolved_overlaps.len(),
                    gate.eval
                        .as_ref()
                        .map(|eval| format!("，{}", eval.summary()))
                        .unwrap_or_default()
                ))
                .size(FONT_SECONDARY)
                .color(if gate.ok { pal.success } else { pal.err_text }),
            );
        }
    });

    // 澄清问题
    let unanswered: Vec<_> = run
        .requirement
        .clarifications
        .iter()
        .filter(|q| !q.is_answered())
        .cloned()
        .collect();
    if !unanswered.is_empty() {
        ui.add_space(10.0);
        card(pal).show(ui, |ui| {
            section_title(
                ui,
                pal,
                &format!("待澄清（{}）", unanswered.len()),
                "回答后才会派发外部 Agent 执行",
            );
            ui.add_space(4.0);
            for question in &unanswered {
                ui.label(
                    egui::RichText::new(&question.question)
                        .size(FONT_BODY)
                        .color(pal.text),
                );
                ui.label(
                    egui::RichText::new(format!("原因：{}", question.why))
                        .size(FONT_CAPTION)
                        .color(pal.dim),
                );
                ui.horizontal_wrapped(|ui| {
                    for option in &question.options {
                        if ui
                            .add_enabled(!state.ade_busy, egui::Button::new(option))
                            .clicked()
                        {
                            state
                                .ade_answers
                                .insert(question.id.clone(), option.clone());
                        }
                    }
                });
                let entry = state.ade_answers.entry(question.id.clone()).or_default();
                ui.add(
                    egui::TextEdit::singleline(entry)
                        .desired_width(f32::INFINITY)
                        .hint_text("选择选项或直接输入回答"),
                );
                ui.add_space(4.0);
            }
            if widgets::accent_button_ex(ui, pal, "提交澄清并继续", !state.ade_busy) {
                let answers: Vec<(String, String)> = unanswered
                    .iter()
                    .map(|question| {
                        let answer = state
                            .ade_answers
                            .get(&question.id)
                            .cloned()
                            .unwrap_or_default();
                        (question.id.clone(), answer)
                    })
                    .collect();
                actions.push(AdeAction::Answer {
                    run_id: run.run_id.clone(),
                    answers,
                });
            }
        });
    }

    // 任务卡片网格
    ui.add_space(10.0);
    let mut ordered: Vec<LiveTask> = Vec::new();
    for task in &run.work_order.tasks {
        if let Some(item) = live.tasks.get(&task.id) {
            ordered.push(item.clone());
        }
    }
    for (id, item) in &live.tasks {
        if !ordered.iter().any(|existing| &existing.id == id) {
            ordered.push(item.clone());
        }
    }
    let mut trace_click: Option<String> = None;
    if ordered.is_empty() {
        empty_state(ui, pal, "等待任务派发", "头部通过后会自动生成实施/测试/集成任务卡");
    } else {
        ui.columns(2, |cols| {
            for (index, task) in ordered.iter().enumerate() {
                let col = &mut cols[index % 2];
                if render_live_task_card(col, pal, task, &mut trace_click) {
                    // 点击痕迹在卡片内部通过 trace_click 返回
                }
                col.add_space(10.0);
            }
        });
    }
    if let Some(task_id) = trace_click {
        state.ade_trace = Some((run.run_id.clone(), Some(task_id)));
    }

    // 实时事件流
    ui.add_space(2.0);
    card(pal).show(ui, |ui| {
        section_title(ui, pal, "实时事件流", "按任务记录 Agent 派发、工具调用、成果与接管");
        ui.add_space(4.0);
        if live.recent_events.is_empty() {
            ui.label(
                egui::RichText::new("暂无实时事件（运行中会持续刷新）")
                    .size(FONT_SECONDARY)
                    .color(pal.dim),
            );
        } else {
            egui::ScrollArea::vertical()
                .id_salt("ade-live-events")
                .max_height(150.0)
                .stick_to_bottom(true)
                .show(ui, |ui| {
                    for event in &live.recent_events {
                        ui.label(
                            egui::RichText::new(format!("{}  {}", ago(event.at), event.text))
                                .size(FONT_CAPTION)
                                .color(pal.dim),
                        );
                    }
                });
        }
    });

    // 头部信息折叠
    ui.add_space(10.0);
    egui::CollapsingHeader::new("头部信息：目标 / 约束 / 验收 / 评审 / 技能")
        .default_open(false)
        .show(ui, |ui| {
            ui.label(egui::RichText::new("目标").size(FONT_UI).color(pal.dim));
            for goal in &run.requirement.goals {
                ui.label(egui::RichText::new(format!("• {goal}")).size(FONT_BODY).color(pal.text));
            }
            if !run.requirement.constraints.is_empty() {
                ui.label(egui::RichText::new("约束").size(FONT_UI).color(pal.dim));
                for item in &run.requirement.constraints {
                    ui.label(egui::RichText::new(format!("• {item}")).size(FONT_BODY).color(pal.text));
                }
            }
            ui.label(egui::RichText::new("验收标准").size(FONT_UI).color(pal.dim));
            for item in &run.requirement.acceptance {
                ui.label(egui::RichText::new(format!("• {} {}", item.id, item.text)).size(FONT_BODY).color(pal.text));
            }
            ui.label(egui::RichText::new("专业评审").size(FONT_UI).color(pal.dim));
            for review in &run.requirement.expert_reviews {
                let color = match review.verdict {
                    ReviewVerdict::Pass => pal.success,
                    ReviewVerdict::Concern => pal.warn,
                    ReviewVerdict::Block => pal.err_text,
                };
                ui.label(
                    egui::RichText::new(format!("• {} [{}] {}", review.dimension, review.verdict.label(), review.note))
                        .size(FONT_BODY)
                        .color(color),
                );
            }
            if !run.requirement.skills.is_empty() {
                ui.label(egui::RichText::new("已绑定技能").size(FONT_UI).color(pal.dim));
                for skill in &run.requirement.skills {
                    ui.label(
                        egui::RichText::new(format!("• {}（{}）", skill.name, skill.reason))
                            .size(FONT_BODY)
                            .color(pal.text),
                    );
                }
            }
        });
}

fn render_live_task_card(
    ui: &mut egui::Ui,
    pal: &Palette,
    task: &LiveTask,
    trace_click: &mut Option<String>,
) -> bool {
    let mut clicked = false;
    card(pal).show(ui, |ui| {
        ui.set_min_height(164.0);
        ui.horizontal_wrapped(|ui| {
            ui.label(
                egui::RichText::new(&task.title)
                    .size(FONT_BODY)
                    .strong()
                    .color(pal.text),
            );
            pill(ui, pal, task.id.as_str(), pal.dim);
            pill(ui, pal, task.role.label(), pal.info);
            pill(ui, pal, task.state.label(), state_color(pal, task.state));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if widgets::ghost_button(ui, pal, "痕迹") {
                    *trace_click = Some(task.id.clone());
                    clicked = true;
                }
            });
        });
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            ui.label(egui::RichText::new("执行 Agent").size(FONT_CAPTION).color(pal.dim));
            match &task.assignee {
                Some(agent) => ui.label(
                    egui::RichText::new(agent)
                        .size(FONT_BODY)
                        .strong()
                        .color(pal.accent),
                ),
                None => ui.label(
                    egui::RichText::new("等待分配/接管")
                        .size(FONT_BODY)
                        .color(pal.dim),
                ),
            };
            if task.attempts > 1 {
                pill(ui, pal, &format!("尝试 {} 次", task.attempts), pal.warn);
            }
            if let Some(started) = task.started_at {
                let end = task.finished_at.unwrap_or_else(Instant::now);
                ui.label(
                    egui::RichText::new(format!("耗时 {}", fmt_duration(end.duration_since(started))))
                        .size(FONT_CAPTION)
                        .color(pal.dim),
                );
            }
        });
        ui.add_space(4.0);
        match task.state {
            TaskState::Running => {
                ui.horizontal_wrapped(|ui| {
                    ui.spinner();
                    let activity = task.last_activity.as_deref().unwrap_or("正在启动…");
                    ui.label(
                        egui::RichText::new(truncate_chars(activity, 120))
                            .size(FONT_SECONDARY)
                            .color(pal.text),
                    );
                });
                if let Some(last) = task.last_event_at {
                    ui.label(
                        egui::RichText::new(format!("最近活动 {}", ago(last)))
                            .size(FONT_CAPTION)
                            .color(if last.elapsed() > Duration::from_secs(60) {
                                pal.warn
                            } else {
                                pal.dim
                            }),
                    );
                }
            }
            TaskState::Pending => {
                ui.label(
                    egui::RichText::new("等待前置任务完成或排队派发")
                        .size(FONT_SECONDARY)
                        .color(pal.dim),
                );
            }
            TaskState::Done => {
                if let Some(summary) = task.summary.as_deref().filter(|s| !s.trim().is_empty()) {
                    ui.label(
                        egui::RichText::new(truncate_chars(summary.trim(), 200))
                            .size(FONT_SECONDARY)
                            .color(pal.text),
                    );
                } else {
                    ui.label(
                        egui::RichText::new("任务完成")
                            .size(FONT_SECONDARY)
                            .color(pal.success),
                    );
                }
            }
            TaskState::Failed | TaskState::Skipped => {
                ui.label(
                    egui::RichText::new(truncate_chars(
                        task.error.as_deref().unwrap_or("任务未成功完成"),
                        200,
                    ))
                    .size(FONT_SECONDARY)
                    .color(pal.err_text),
                );
            }
        }
        for takeover in &task.takeovers {
            ui.label(
                egui::RichText::new(format!("↪ 接管：{takeover}"))
                    .size(FONT_CAPTION)
                    .color(pal.warn),
            );
        }
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            ui.label(
                egui::RichText::new(format!("工具调用 {} 次", task.tool_calls))
                    .size(FONT_CAPTION)
                    .color(pal.dim),
            );
            if !task.tool_names.is_empty() {
                pill(
                    ui,
                    pal,
                    &task.tool_names.join(" / "),
                    pal.info,
                );
            }
            if !task.changed_files.is_empty() {
                ui.label(
                    egui::RichText::new(format!("改动/产物：{}", task.changed_files.join("、")))
                        .size(FONT_CAPTION)
                        .color(pal.success),
                );
            }
        });
    });
    clicked
}

// ───────────────────────────── 审查验收（尾） ─────────────────────────────

fn show_review(
    state: &mut AppState,
    ui: &mut egui::Ui,
    pal: &Palette,
    actions: &mut Vec<AdeAction>,
) {
    if state.ade_runs.is_empty() {
        empty_state(ui, pal, "暂无可验收运行", "完成一次执行后，这里会给出最小审查单元");
        return;
    }
    run_selector(ui, state, pal);
    ui.add_space(10.0);
    let Some(run) = selected_run(state) else {
        return;
    };
    let Some(delivery) = run.delivery.clone() else {
        card(pal).show(ui, |ui| {
            section_title(
                ui,
                pal,
                "尚无交付包",
                "等待头部澄清完成或外部 Agent 执行结束；可在「执行监控」查看实时进度",
            );
        });
        return;
    };

    let pending = delivery.units.iter().filter(|u| u.decision.is_pending()).count();
    let approved = delivery
        .units
        .iter()
        .filter(|u| matches!(u.decision, ReviewDecision::Approved { .. }))
        .count();
    let rejected = delivery.rejected_units().len();

    card(pal).show(ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            section_title(ui, pal, "验收总览", &delivery.summary);
        });
        ui.add_space(6.0);
        ui.horizontal_wrapped(|ui| {
            pill(ui, pal, &format!("待验收 {pending}"), pal.warn);
            pill(ui, pal, &format!("已通过 {approved}"), pal.success);
            pill(
                ui,
                pal,
                &format!("已驳回 {rejected}"),
                if rejected > 0 { pal.err_text } else { pal.dim },
            );
            ui.label(
                egui::RichText::new(format!("当前状态：{}", run.status.label()))
                    .size(FONT_SECONDARY)
                    .color(run_status_color(pal, run.status)),
            );
        });
        ui.add_space(6.0);
        let filters = ["全部", "待验收", "已通过", "已驳回"];
        let filter_selected = match state.ade_ui.review_filter.as_str() {
            "pending" => 1,
            "approved" => 2,
            "rejected" => 3,
            _ => 0,
        };
        if let Some(index) = widgets::segmented_tabs(ui, pal, &filters, filter_selected) {
            state.ade_ui.review_filter = match index {
                1 => "pending".into(),
                2 => "approved".into(),
                3 => "rejected".into(),
                _ => "all".into(),
            };
        }
        if rejected > 0 || run.status == RunStatus::ChangesRequested {
            ui.add_space(6.0);
            let note_entry = state
                .ade_review_notes
                .entry("__rework".into())
                .or_default();
            ui.add(
                egui::TextEdit::singleline(note_entry)
                    .desired_width(f32::INFINITY)
                    .hint_text("返工补充说明（可选）"),
            );
            let note = state
                .ade_review_notes
                .get("__rework")
                .cloned()
                .unwrap_or_default();
            if widgets::accent_button_ex(ui, pal, "发起返工", !state.ade_busy) {
                actions.push(AdeAction::Rework {
                    run_id: run.run_id.clone(),
                    note,
                });
            }
        }
    });

    ui.add_space(10.0);
    let filter = state.ade_ui.review_filter.clone();
    let units: Vec<_> = delivery
        .units
        .iter()
        .filter(|unit| match filter.as_str() {
            "pending" => unit.decision.is_pending(),
            "approved" => matches!(unit.decision, ReviewDecision::Approved { .. }),
            "rejected" => matches!(unit.decision, ReviewDecision::Rejected { .. }),
            _ => true,
        })
        .cloned()
        .collect();
    if units.is_empty() {
        empty_state(ui, pal, "没有符合筛选条件的审查单元", "切换上方过滤条件查看其他单元");
        return;
    }
    for unit in units {
        card(pal).show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    egui::RichText::new(&unit.title)
                        .size(FONT_BODY)
                        .strong()
                        .color(pal.text),
                );
                pill(ui, pal, unit.kind.label(), pal.info);
                pill(
                    ui,
                    pal,
                    &format!("风险{}", unit.risk.label()),
                    risk_color(pal, unit.risk),
                );
                if let Some(agent) = &unit.agent {
                    pill(ui, pal, &format!("产出 {agent}"), pal.purple);
                }
                match &unit.decision {
                    ReviewDecision::Pending => pill(ui, pal, "待验收", pal.warn),
                    ReviewDecision::Approved { note, .. } => pill(
                        ui,
                        pal,
                        &if note.is_empty() {
                            "已通过".to_string()
                        } else {
                            format!("已通过：{note}")
                        },
                        pal.success,
                    ),
                    ReviewDecision::Rejected { reason, .. } => {
                        pill(ui, pal, &format!("已驳回：{reason}"), pal.err_text)
                    }
                }
                if ui
                    .add_enabled(
                        !state.ade_busy,
                        egui::Button::new(egui::RichText::new("查看痕迹").size(FONT_CAPTION)),
                    )
                    .clicked()
                {
                    state.ade_trace = Some((run.run_id.clone(), unit.task_id.clone()));
                }
            });
            ui.add_space(4.0);
            if let Some(hunk) = &unit.hunk {
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        egui::RichText::new(&hunk.header)
                            .monospace()
                            .size(FONT_CAPTION)
                            .color(pal.accent),
                    );
                    if hunk.truncated {
                        ui.label(
                            egui::RichText::new("hunk 已截断，完整内容见痕迹/git diff")
                                .size(FONT_CAPTION)
                                .color(pal.warn),
                        );
                    }
                });
                egui::ScrollArea::vertical()
                    .id_salt(format!("ade-unit-hunk-{}", unit.id))
                    .max_height(210.0)
                    .show(ui, |ui| {
                        for line in &hunk.lines {
                            let (prefix, color) = match line.kind {
                                DiffLineKind::Added => ("+", pal.success),
                                DiffLineKind::Removed => ("-", pal.err_text),
                                DiffLineKind::Context => (" ", pal.text),
                            };
                            ui.label(
                                egui::RichText::new(format!("{prefix}{}", line.text))
                                    .monospace()
                                    .size(FONT_CODE)
                                    .color(color),
                            );
                        }
                    });
            } else {
                egui::ScrollArea::vertical()
                    .id_salt(format!("ade-unit-{}", unit.id))
                    .max_height(170.0)
                    .show(ui, |ui| {
                        ui.label(
                            egui::RichText::new(&unit.summary)
                                .monospace()
                                .size(FONT_CODE)
                                .color(pal.text),
                        );
                    });
            }
            for evidence in &unit.evidence {
                ui.label(
                    egui::RichText::new(format!("证据：{evidence}"))
                        .size(FONT_SECONDARY)
                        .color(pal.dim),
                );
            }
            if unit.decision.is_pending() {
                ui.add_space(4.0);
                let note_entry = state
                    .ade_review_notes
                    .entry(unit.id.clone())
                    .or_default();
                ui.add(
                    egui::TextEdit::singleline(note_entry)
                        .desired_width(f32::INFINITY)
                        .hint_text("验收备注 / 驳回原因"),
                );
                let note = state
                    .ade_review_notes
                    .get(&unit.id)
                    .cloned()
                    .unwrap_or_default();
                ui.horizontal(|ui| {
                    if widgets::accent_button_ex(ui, pal, "通过", !state.ade_busy) {
                        actions.push(AdeAction::Decide {
                            run_id: run.run_id.clone(),
                            unit_id: unit.id.clone(),
                            decision: ReviewDecision::Approved {
                                note: note.clone(),
                                decided_ms: harness_runtime::ade::now_ms(),
                            },
                        });
                    }
                    if widgets::ghost_button(ui, pal, "驳回") && !state.ade_busy {
                        actions.push(AdeAction::Decide {
                            run_id: run.run_id.clone(),
                            unit_id: unit.id.clone(),
                            decision: ReviewDecision::Rejected {
                                reason: if note.trim().is_empty() {
                                    "未填写原因".into()
                                } else {
                                    note.clone()
                                },
                                decided_ms: harness_runtime::ade::now_ms(),
                            },
                        });
                    }
                });
            }
        });
        ui.add_space(8.0);
    }
}

// ───────────────────────────── Agent 舰队管理 ─────────────────────────────

fn is_builtin_agent_id(id: &str) -> bool {
    matches!(id, "codex" | "claude-code" | "qoder" | "workbuddy" | "opencode")
}

fn show_agents(
    state: &mut AppState,
    ui: &mut egui::Ui,
    pal: &Palette,
    actions: &mut Vec<AdeAction>,
) {
    ui.horizontal_wrapped(|ui| {
        ui.vertical(|ui| {
            section_title(
                ui,
                pal,
                "Agent 舰队管理",
                "支持新增自定义 Agent、编辑命令/协议/角色、启用禁用、删除与重新探测；配置保存到 .harness/agents.json。",
            );
        });
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if widgets::ghost_button(ui, pal, "重新探测") {
                actions.push(AdeAction::RefreshAgents);
            }
            if widgets::accent_button_ex(ui, pal, "新增 Agent", !state.ade_busy) {
                state.ade_ui.agent_form = Some(AdeAgentForm::blank());
                state.ade_ui.agent_form_error.clear();
            }
        });
    });
    ui.add_space(10.0);

    // 新增/编辑表单
    if let Some(mut form) = state.ade_ui.agent_form.take() {
        let mut keep_open = true;
        let mut save_now = false;
        card(pal).show(ui, |ui| {
            let editing = form.editing_id.is_some();
            section_title(
                ui,
                pal,
                if editing { "编辑 Agent" } else { "新增 Agent" },
                "协议选「自动」由系统按可用性选择 ACP/CLI；命令留空使用内置默认探测。",
            );
            ui.add_space(6.0);
            egui::Grid::new("ade-agent-form-grid")
                .num_columns(2)
                .spacing([10.0, 8.0])
                .show(ui, |ui| {
                    ui.label(egui::RichText::new("Agent ID").size(FONT_UI).color(pal.dim));
                    ui.horizontal(|ui| {
                        if editing {
                            ui.label(
                                egui::RichText::new(&form.id).monospace().color(pal.text),
                            );
                        } else {
                            ui.add(
                                egui::TextEdit::singleline(&mut form.id)
                                    .desired_width(240.0)
                                    .hint_text("如 my-agent"),
                            );
                        }
                    });
                    ui.end_row();

                    ui.label(egui::RichText::new("显示名称").size(FONT_UI).color(pal.dim));
                    ui.add(
                        egui::TextEdit::singleline(&mut form.display_name)
                            .desired_width(240.0)
                            .hint_text("如 我的 Agent"),
                    );
                    ui.end_row();

                    ui.label(egui::RichText::new("类型").size(FONT_UI).color(pal.dim));
                    egui::ComboBox::from_id_salt("ade-form-kind")
                        .selected_text(
                            super::ade_live::kind_options()
                                .iter()
                                .find(|(key, _)| *key == form.kind)
                                .map(|(_, label)| *label)
                                .unwrap_or("自定义"),
                        )
                        .show_ui(ui, |ui| {
                            for (key, label) in super::ade_live::kind_options() {
                                ui.selectable_value(&mut form.kind, key.to_string(), label);
                            }
                        });
                    ui.end_row();

                    ui.label(egui::RichText::new("接入协议").size(FONT_UI).color(pal.dim));
                    egui::ComboBox::from_id_salt("ade-form-protocol")
                        .selected_text(match form.protocol.as_str() {
                            "cli" => "CLI",
                            "acp" => "ACP",
                            _ => "自动",
                        })
                        .show_ui(ui, |ui| {
                            ui.selectable_value(&mut form.protocol, "auto".into(), "自动");
                            ui.selectable_value(&mut form.protocol, "cli".into(), "CLI");
                            ui.selectable_value(&mut form.protocol, "acp".into(), "ACP");
                        });
                    ui.end_row();

                    ui.label(egui::RichText::new("CLI 命令").size(FONT_UI).color(pal.dim));
                    ui.add(
                        egui::TextEdit::singleline(&mut form.command)
                            .desired_width(f32::INFINITY)
                            .hint_text("可执行文件（留空沿用内置默认；Windows 支持 .cmd/.exe）"),
                    );
                    ui.end_row();

                    ui.label(egui::RichText::new("CLI 参数").size(FONT_UI).color(pal.dim));
                    ui.add(
                        egui::TextEdit::multiline(&mut form.args)
                            .desired_rows(3)
                            .desired_width(f32::INFINITY)
                            .hint_text("每行一个参数，可用 {permission} / {session} / {auto_approve} 占位符"),
                    );
                    ui.end_row();

                    ui.label(egui::RichText::new("提示词传递").size(FONT_UI).color(pal.dim));
                    egui::ComboBox::from_id_salt("ade-form-delivery")
                        .selected_text(match form.prompt_delivery.as_str() {
                            "arg_last" => "命令行末尾参数",
                            _ => "stdin",
                        })
                        .show_ui(ui, |ui| {
                            ui.selectable_value(&mut form.prompt_delivery, "stdin".into(), "stdin");
                            ui.selectable_value(&mut form.prompt_delivery, "arg_last".into(), "命令行末尾参数");
                        });
                    ui.end_row();

                    ui.label(egui::RichText::new("续跑参数").size(FONT_UI).color(pal.dim));
                    ui.add(
                        egui::TextEdit::multiline(&mut form.resume_args)
                            .desired_rows(2)
                            .desired_width(f32::INFINITY)
                            .hint_text("每行一个参数，{session} 会替换为会话 ID"),
                    );
                    ui.end_row();

                    ui.label(egui::RichText::new("ACP 命令").size(FONT_UI).color(pal.dim));
                    ui.add(
                        egui::TextEdit::singleline(&mut form.acp_command)
                            .desired_width(f32::INFINITY)
                            .hint_text("ACP 服务可执行文件（如 opencode；留空使用预设/探测）"),
                    );
                    ui.end_row();

                    ui.label(egui::RichText::new("ACP 参数").size(FONT_UI).color(pal.dim));
                    ui.add(
                        egui::TextEdit::multiline(&mut form.acp_args)
                            .desired_rows(2)
                            .desired_width(f32::INFINITY)
                            .hint_text("每行一个参数，如 acp"),
                    );
                    ui.end_row();

                    ui.label(egui::RichText::new("配置目录").size(FONT_UI).color(pal.dim));
                    ui.add(
                        egui::TextEdit::singleline(&mut form.config_dir)
                            .desired_width(f32::INFINITY)
                            .hint_text("原生配置目录（相对用户主目录，可选）"),
                    );
                    ui.end_row();

                    ui.label(egui::RichText::new("角色").size(FONT_UI).color(pal.dim));
                    ui.horizontal_wrapped(|ui| {
                        for (key, role) in ROLE_KEYS {
                            let mut checked = form.roles.contains(key);
                            if ui.checkbox(&mut checked, role.label()).changed() {
                                if checked {
                                    form.roles.insert(key.to_string());
                                } else {
                                    form.roles.remove(key);
                                }
                            }
                        }
                    });
                    ui.end_row();

                    ui.label(egui::RichText::new("启用").size(FONT_UI).color(pal.dim));
                    ui.checkbox(&mut form.enabled, "保存后立即生效");
                    ui.end_row();
                });
            if !state.ade_ui.agent_form_error.is_empty() {
                ui.label(
                    egui::RichText::new(&state.ade_ui.agent_form_error)
                        .size(FONT_SECONDARY)
                        .color(pal.err_text),
                );
            }
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if widgets::accent_button_ex(ui, pal, "保存", true) {
                    match form.to_entry() {
                        Ok(entry) => {
                            actions.push(AdeAction::SaveAgent {
                                entry,
                                display_name: None,
                            });
                            save_now = true;
                        }
                        Err(error) => {
                            state.ade_ui.agent_form_error = error;
                        }
                    }
                }
                if widgets::ghost_button(ui, pal, "取消") {
                    keep_open = false;
                }
            });
        });
        ui.add_space(10.0);
        if !save_now && keep_open {
            state.ade_ui.agent_form = Some(form);
        } else {
            state.ade_ui.agent_form = None;
            if save_now {
                state.ade_ui.agent_form_error.clear();
            }
        }
    }

    if state.ade_agents.is_empty() {
        empty_state(ui, pal, "未探测到 Agent", "点击右上角「重新探测」或新增一个自定义 Agent");
        return;
    }

    let agents = state.ade_agents.clone();
    let overrides: Vec<AgentConfigEntry> = state.ade_ui.agent_overrides.clone();
    let mut pending_form: Option<AdeAgentForm> = None;
    ui.columns(2, |cols| {
        let total = agents.len();
        for (index, descriptor) in agents.iter().enumerate() {
            let col = &mut cols[index % 2];
            let entry = overrides.iter().find(|item| item.id == descriptor.id).cloned();
            let is_custom = !is_builtin_agent_id(&descriptor.id);
            let enabled_override = entry.as_ref().and_then(|item| item.enabled);
            let disabled = enabled_override == Some(false);
            card(pal).show(col, |ui| {
                ui.set_min_height(138.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        egui::RichText::new(&descriptor.display_name)
                            .size(FONT_BODY)
                            .strong()
                            .color(pal.text),
                    );
                    pill(ui, pal, descriptor.id.as_str(), pal.dim);
                    if disabled {
                        pill(ui, pal, "已禁用", pal.dim);
                    } else if descriptor.available {
                        pill(ui, pal, "可用", pal.success);
                    } else {
                        pill(ui, pal, "未发现", pal.err_text);
                    }
                    pill(ui, pal, descriptor.protocol.label(), pal.info);
                    if let Some(version) = &descriptor.version {
                        ui.label(
                            egui::RichText::new(truncate_chars(version, 30))
                                .size(FONT_CAPTION)
                                .color(pal.dim),
                        );
                    }
                });
                ui.add_space(3.0);
                ui.label(
                    egui::RichText::new(format!("命令：{}", descriptor.command))
                        .monospace()
                        .size(FONT_CAPTION)
                        .color(pal.dim),
                );
                if let Some(dir) = &descriptor.config_dir {
                    ui.label(
                        egui::RichText::new(format!("原生配置：{}", dir.display()))
                            .size(FONT_CAPTION)
                            .color(pal.dim),
                    );
                }
                ui.horizontal_wrapped(|ui| {
                    ui.label(egui::RichText::new("角色").size(FONT_CAPTION).color(pal.dim));
                    for role in &descriptor.roles {
                        pill(ui, pal, role.label(), pal.purple);
                    }
                });
                ui.label(
                    egui::RichText::new(truncate_chars(&descriptor.detail, 120))
                        .size(FONT_CAPTION)
                        .color(pal.dim),
                );
                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    if widgets::ghost_button(ui, pal, "编辑") {
                        pending_form = Some(AdeAgentForm::from_agent(
                            Some(descriptor),
                            entry.as_ref(),
                        ));
                    }
                    let toggle_label = if disabled { "启用" } else { "禁用" };
                    if widgets::ghost_button(ui, pal, toggle_label) {
                        // 通过 action 在下帧执行
                        actions.push(if disabled {
                            AdeAction::SetAgentEnabled {
                                id: descriptor.id.clone(),
                                enabled: true,
                            }
                        } else {
                            AdeAction::SetAgentEnabled {
                                id: descriptor.id.clone(),
                                enabled: false,
                            }
                        });
                    }
                    if entry.is_some() {
                        let label = if is_custom { "删除" } else { "恢复默认" };
                        if widgets::ghost_button(ui, pal, label) {
                            actions.push(AdeAction::DeleteAgent {
                                id: descriptor.id.clone(),
                                custom: is_custom,
                            });
                        }
                    }
                });
            });
            col.add_space(10.0);
        }
        let _ = total;
    });
    if let Some(form) = pending_form {
        state.ade_ui.agent_form = Some(form);
        state.ade_ui.agent_form_error.clear();
    }
}

// ───────────────────────────── 自我进化 ─────────────────────────────

fn show_evolution(
    state: &mut AppState,
    ui: &mut egui::Ui,
    pal: &Palette,
    actions: &mut Vec<AdeAction>,
) {
    card(pal).show(ui, |ui| {
        section_title(
            ui,
            pal,
            "自我迭代",
            "提案 → 沙箱验证（含评测语料）→ 人工批准 → 应用（自动备份）→ 回滚；应用后自动监控复验。",
        );
        ui.add_space(6.0);
        ui.horizontal_wrapped(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut state.ade_proposal_note)
                    .desired_width(280.0)
                    .hint_text("针对 aidops-stable 自身的改进目标/说明"),
            );
            if widgets::ghost_button(ui, pal, "新建自我改进提案") && !state.ade_busy {
                actions.push(AdeAction::NewSelfProposal {
                    note: state.ade_proposal_note.clone(),
                });
            }
            let run_selected = state.ade_selected.clone();
            if widgets::ghost_button(ui, pal, "从选中运行提炼") && !state.ade_busy {
                if let Some(run_id) = run_selected {
                    actions.push(AdeAction::ProposeFromRun { run_id });
                }
            }
            if widgets::ghost_button(ui, pal, "扫描监控事故/指标") && !state.ade_busy {
                actions.push(AdeAction::IngestMonitoring);
            }
            if widgets::ghost_button(ui, pal, "运行评测语料") && !state.ade_busy {
                actions.push(AdeAction::RunEval);
            }
            if widgets::ghost_button(ui, pal, "复验检查") && !state.ade_busy {
                actions.push(AdeAction::EvaluateFollowups);
            }
        });
    });
    ui.add_space(10.0);
    if state.ade_evolution.is_empty() {
        empty_state(
            ui,
            pal,
            "暂无演进提案",
            "可从被驳回的审查单元/失败运行自动提炼，或手动新建后走沙箱验证与人工批准",
        );
        return;
    }
    let proposals = state.ade_evolution.clone();
    for proposal in &proposals {
        card(pal).show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    egui::RichText::new(&proposal.title)
                        .size(FONT_BODY)
                        .strong()
                        .color(pal.text),
                );
                let stage_color = match proposal.stage {
                    EvolutionStage::Proposed => pal.warn,
                    EvolutionStage::SandboxVerified => pal.info,
                    EvolutionStage::Approved => pal.accent,
                    EvolutionStage::Applied => pal.success,
                    EvolutionStage::Rejected | EvolutionStage::RolledBack => pal.dim,
                };
                pill(ui, pal, proposal.stage.label(), stage_color);
                pill(ui, pal, proposal.target.label(), pal.info);
                pill(
                    ui,
                    pal,
                    &format!("风险{}", proposal.risk.label()),
                    match proposal.risk {
                        harness_runtime::ade::EvolutionRisk::Low => pal.success,
                        harness_runtime::ade::EvolutionRisk::Medium => pal.warn,
                        harness_runtime::ade::EvolutionRisk::High => pal.err_text,
                    },
                );
                if proposal.self_target {
                    pill(ui, pal, "递归自我改进", pal.purple);
                }
            });
            ui.label(
                egui::RichText::new(format!(
                    "{} · {}",
                    proposal.patch_summary, proposal.rationale
                ))
                .size(FONT_SECONDARY)
                .color(pal.dim),
            );
            for evidence in &proposal.evidence {
                ui.label(
                    egui::RichText::new(format!("证据：{evidence}"))
                        .size(FONT_SECONDARY)
                        .color(pal.dim),
                );
            }
            if let Some(report) = &proposal.sandbox {
                ui.label(
                    egui::RichText::new(format!(
                        "沙箱验证：{}（{} 条命令）{}",
                        if report.ok { "通过" } else { "未通过" },
                        report.commands.len(),
                        report
                            .error
                            .as_deref()
                            .map(|error| format!("｜{error}"))
                            .unwrap_or_default()
                    ))
                    .size(FONT_SECONDARY)
                    .color(if report.ok { pal.success } else { pal.err_text }),
                );
                for cmd in &report.commands {
                    ui.label(
                        egui::RichText::new(format!(
                            "· {} => {}｜{}",
                            cmd.command,
                            if cmd.ok { "成功" } else { "失败" },
                            truncate_chars(&cmd.output_tail, 160)
                        ))
                        .size(FONT_CAPTION)
                        .color(pal.dim),
                    );
                }
                if let Some(eval) = &report.eval {
                    ui.label(
                        egui::RichText::new(eval.summary())
                            .size(FONT_SECONDARY)
                            .color(if eval.ok { pal.success } else { pal.err_text }),
                    );
                }
            }
            if let Some(approval) = &proposal.approval {
                ui.label(
                    egui::RichText::new(format!(
                        "人工批准：{}（{}）",
                        approval.approver, approval.note
                    ))
                    .size(FONT_SECONDARY)
                    .color(pal.success),
                );
            }
            if let Some(followup) = &proposal.followup {
                let color = match followup.status {
                    FollowUpStatus::Improved => pal.success,
                    FollowUpStatus::NotImproved => pal.err_text,
                    FollowUpStatus::Pending => pal.warn,
                    FollowUpStatus::Inconclusive => pal.dim,
                };
                ui.label(
                    egui::RichText::new(format!(
                        "监控复验：[{}] {}",
                        followup.status.label(),
                        followup.summary
                    ))
                    .size(FONT_SECONDARY)
                    .color(color),
                );
                if let Some(observation) = &followup.observation {
                    ui.label(
                        egui::RichText::new(format!(
                            "应用后窗口：{} 条新事件，新增事故 {}，新增采集溢出 {}，新增证据缺口 {}/{}，新增高危 {}",
                            observation.new_events,
                            observation.new_incidents,
                            observation.new_tap_dropped,
                            observation.new_delivery_evidence_gaps,
                            observation.new_delivery_judged,
                            observation.new_severe_signals
                        ))
                        .size(FONT_CAPTION)
                        .color(pal.dim),
                    );
                }
            }
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| match proposal.stage {
                EvolutionStage::Proposed => {
                    if widgets::ghost_button(ui, pal, "沙箱验证") && !state.ade_busy {
                        actions.push(AdeAction::Validate {
                            proposal_id: proposal.id.clone(),
                        });
                    }
                }
                EvolutionStage::SandboxVerified => {
                    let entry = state
                        .ade_review_notes
                        .entry(proposal.id.clone())
                        .or_default();
                    ui.add(
                        egui::TextEdit::singleline(entry)
                            .desired_width(220.0)
                            .hint_text("批准说明 / 拒绝原因"),
                    );
                    let note = entry.clone();
                    if widgets::accent_button_ex(ui, pal, "人工批准", !state.ade_busy) {
                        actions.push(AdeAction::Approve {
                            proposal_id: proposal.id.clone(),
                            note: note.clone(),
                        });
                    }
                    if widgets::ghost_button(ui, pal, "拒绝") && !state.ade_busy {
                        actions.push(AdeAction::Reject {
                            proposal_id: proposal.id.clone(),
                            reason: if note.trim().is_empty() {
                                "人工拒绝".into()
                            } else {
                                note
                            },
                        });
                    }
                }
                EvolutionStage::Approved => {
                    if widgets::accent_button_ex(ui, pal, "应用补丁（自动备份）", !state.ade_busy) {
                        actions.push(AdeAction::Apply {
                            proposal_id: proposal.id.clone(),
                        });
                    }
                }
                EvolutionStage::Applied => {
                    if widgets::ghost_button(ui, pal, "回滚") && !state.ade_busy {
                        actions.push(AdeAction::Rollback {
                            proposal_id: proposal.id.clone(),
                        });
                    }
                }
                _ => {}
            });
        });
        ui.add_space(8.0);
    }
}

// ───────────────────────────── 痕迹窗口 ─────────────────────────────

fn show_trace_window(state: &mut AppState, ctx: &egui::Context, pal: Palette) {
    let Some((run_id, task_id)) = state.ade_trace.clone() else {
        return;
    };
    let store = AdeStore::new(PathBuf::from(&state.active_project));
    let mut records = store.read_trace(&run_id);
    if let Some(task) = task_id.as_deref() {
        records.retain(|record| record.task_id.as_deref() == Some(task));
    }
    if records.len() > 200 {
        records = records.split_off(records.len() - 200);
    }
    let mut open = true;
    egui::Window::new(format!(
        "执行痕迹 · {} · {}",
        run_id,
        task_id.as_deref().unwrap_or("全部任务")
    ))
    .id(egui::Id::new("ade-trace-window"))
    .open(&mut open)
    .default_size([780.0, 480.0])
    .resizable(true)
    .show(ctx, |ui| {
        ui.label(
            egui::RichText::new(format!(
                "共 {} 条记录（完整文件：.harness/ade/runs/{run_id}/trace.jsonl）",
                records.len()
            ))
            .size(FONT_SECONDARY)
            .color(pal.dim),
        );
        ui.add_space(4.0);
        egui::ScrollArea::vertical()
            .id_salt("ade-trace-scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for record in &records {
                    let detail = serde_json::to_string(&record.detail).unwrap_or_default();
                    ui.label(
                        egui::RichText::new(format!(
                            "#{} [{}] task={} runtime={} {}",
                            record.seq,
                            record.kind,
                            record.task_id.as_deref().unwrap_or("-"),
                            record.runtime_id.as_deref().unwrap_or("-"),
                            truncate_chars(&detail, 360)
                        ))
                        .monospace()
                        .size(FONT_CAPTION)
                        .color(match record.kind.as_str() {
                            "task_failed" | "task_stalled" | "merge_gate" => pal.err_text,
                            "agent_takeover" | "worktree_created" => pal.warn,
                            "task_dispatched" | "task_finished" => pal.accent,
                            _ => pal.text,
                        }),
                    );
                }
            });
    });
    if !open {
        state.ade_trace = None;
    }
}

// ───────────────────────────── 动作执行 ─────────────────────────────

fn spawn_bg<F>(state: &mut AppState, note: &str, fut: F)
where
    F: std::future::Future<Output = std::result::Result<String, String>> + Send + 'static,
{
    let (tx, rx) = std::sync::mpsc::channel();
    state.host.rt.handle().spawn(async move {
        let _ = tx.send(fut.await);
    });
    state.ade_rx = Some(rx);
    state.ade_busy = true;
    state.ade_note = note.to_string();
}

fn format_run_result(run: &AdeRun) -> String {
    format!(
        "运行 {} · {} · 任务 {}/{} 完成 · 审查单元 {} 个",
        run.run_id,
        run.status.label(),
        run.work_order
            .tasks
            .iter()
            .filter(|task| task.state == TaskState::Done)
            .count(),
        run.work_order.tasks.len(),
        run.delivery.as_ref().map(|d| d.units.len()).unwrap_or(0)
    )
}

fn run_action(state: &mut AppState, action: AdeAction) {
    match action {
        AdeAction::Start {
            raw,
            auto_answer,
            permission,
        } => {
            let ws = PathBuf::from(&state.active_project);
            let runtimes = state.host.agent_runtimes.clone();
            {
                if let Ok(mut live) = state.ade_ui.live.lock() {
                    live.reset();
                }
            }
            let sink = make_live_sink(state.ade_ui.live.clone());
            spawn_bg(state, "正在创建需求并执行头部/编排…", async move {
                let orchestrator = AdeOrchestrator::new(ws, runtimes)
                    .with_permission(AgentPermissionPolicy::with_mode(permission));
                let mut run = orchestrator
                    .start(&raw, Some(sink.clone()))
                    .await
                    .map_err(|e| e.to_string())?;
                if run.status == RunStatus::NeedsClarification && auto_answer {
                    let answers: Vec<(String, String)> = run
                        .requirement
                        .clarifications
                        .iter()
                        .map(|question| {
                            (
                                question.id.clone(),
                                question.options.first().cloned().unwrap_or_default(),
                            )
                        })
                        .collect();
                    run = orchestrator
                        .answer_clarifications(&run.run_id, &answers, Some(sink))
                        .await
                        .map_err(|e| e.to_string())?;
                }
                Ok(format_run_result(&run))
            });
        }
        AdeAction::Answer { run_id, answers } => {
            let ws = PathBuf::from(&state.active_project);
            let runtimes = state.host.agent_runtimes.clone();
            let sink = make_live_sink(state.ade_ui.live.clone());
            spawn_bg(state, "正在应用澄清答案并执行…", async move {
                let orchestrator = AdeOrchestrator::new(ws, runtimes);
                let run = orchestrator
                    .answer_clarifications(&run_id, &answers, Some(sink))
                    .await
                    .map_err(|e| e.to_string())?;
                Ok(format_run_result(&run))
            });
        }
        AdeAction::Decide {
            run_id,
            unit_id,
            decision,
        } => {
            let ws = PathBuf::from(&state.active_project);
            let runtimes = state.host.agent_runtimes.clone();
            spawn_bg(state, "正在记录验收结论…", async move {
                let orchestrator = AdeOrchestrator::new(ws, runtimes);
                let run = orchestrator
                    .decide(&run_id, &unit_id, decision, None)
                    .map_err(|e| e.to_string())?;
                Ok(format_run_result(&run))
            });
        }
        AdeAction::Rework { run_id, note } => {
            let ws = PathBuf::from(&state.active_project);
            let runtimes = state.host.agent_runtimes.clone();
            {
                if let Ok(mut live) = state.ade_ui.live.lock() {
                    live.reset();
                }
            }
            let sink = make_live_sink(state.ade_ui.live.clone());
            spawn_bg(state, "正在针对驳回项发起返工…", async move {
                let orchestrator = AdeOrchestrator::new(ws, runtimes);
                let run = orchestrator
                    .rework(&run_id, &note, Some(sink))
                    .await
                    .map_err(|e| e.to_string())?;
                Ok(format_run_result(&run))
            });
        }
        AdeAction::SaveAgent {
            entry,
            display_name: _,
        } => {
            let ws = PathBuf::from(&state.active_project);
            let id = entry.id.clone();
            match upsert_agent_entry(&ws, entry) {
                Ok(_) => {
                    state.ade_ui.agent_form = None;
                    state.ade_ui.agent_form_error.clear();
                    reload(state);
                    spawn_agents_refresh(state, Some(format!("已保存 Agent 配置：{id}")));
                }
                Err(error) => {
                    state.ade_ui.agent_form_error = format!("保存失败：{error}");
                }
            }
        }
        AdeAction::DeleteAgent { id, custom } => {
            let ws = PathBuf::from(&state.active_project);
            match remove_agent_entry(&ws, &id) {
                Ok(_) => {
                    reload(state);
                    spawn_agents_refresh(
                        state,
                        Some(if custom {
                            format!("已删除自定义 Agent：{id}")
                        } else {
                            format!("已恢复内置 Agent 默认配置：{id}")
                        }),
                    );
                }
                Err(error) => state.ade_note = format!("删除失败：{error}"),
            }
        }
        AdeAction::SetAgentEnabled { id, enabled } => {
            let ws = PathBuf::from(&state.active_project);
            match set_agent_enabled(&ws, &id, enabled) {
                Ok(_) => {
                    reload(state);
                    spawn_agents_refresh(
                        state,
                        Some(format!(
                            "Agent {id} 已{}",
                            if enabled { "启用" } else { "禁用" }
                        )),
                    );
                }
                Err(error) => state.ade_note = format!("更新失败：{error}"),
            }
        }
        AdeAction::RefreshAgents => {
            spawn_agents_refresh(state, Some("已重新探测 Agent".into()));
        }
        AdeAction::Validate { proposal_id } => {
            let ws = PathBuf::from(&state.active_project);
            spawn_bg(state, "正在隔离沙箱中验证提案…", async move {
                let engine = EvolutionEngine::new(ws);
                let proposal = engine
                    .validate(&proposal_id, None)
                    .await
                    .map_err(|e| e.to_string())?;
                let ok = proposal.sandbox.as_ref().map(|s| s.ok).unwrap_or(false);
                Ok(format!(
                    "提案 {} 沙箱验证{} · 当前阶段：{}",
                    proposal.id,
                    if ok { "通过" } else { "未通过" },
                    proposal.stage.label()
                ))
            });
        }
        AdeAction::Approve { proposal_id, note } => {
            let ws = PathBuf::from(&state.active_project);
            spawn_bg(state, "正在记录人工批准…", async move {
                let engine = EvolutionEngine::new(ws);
                let proposal = engine
                    .approve(&proposal_id, "desktop-operator", &note)
                    .map_err(|e| e.to_string())?;
                Ok(format!("提案 {} 已人工批准", proposal.id))
            });
        }
        AdeAction::Reject {
            proposal_id,
            reason,
        } => {
            let ws = PathBuf::from(&state.active_project);
            spawn_bg(state, "正在记录拒绝…", async move {
                let engine = EvolutionEngine::new(ws);
                let proposal = engine
                    .reject(&proposal_id, &reason)
                    .map_err(|e| e.to_string())?;
                Ok(format!("提案 {} 已拒绝", proposal.id))
            });
        }
        AdeAction::Apply { proposal_id } => {
            let ws = PathBuf::from(&state.active_project);
            spawn_bg(state, "正在应用已批准提案（自动备份）…", async move {
                let engine = EvolutionEngine::new(ws);
                let proposal = engine.apply(&proposal_id).map_err(|e| e.to_string())?;
                Ok(format!(
                    "提案 {} 已应用（备份 {} 个文件），可随时回滚",
                    proposal.id,
                    proposal.backups.len()
                ))
            });
        }
        AdeAction::Rollback { proposal_id } => {
            let ws = PathBuf::from(&state.active_project);
            spawn_bg(state, "正在回滚提案…", async move {
                let engine = EvolutionEngine::new(ws);
                let proposal = engine.rollback(&proposal_id).map_err(|e| e.to_string())?;
                Ok(format!("提案 {} 已回滚", proposal.id))
            });
        }
        AdeAction::ProposeFromRun { run_id } => {
            let ws = PathBuf::from(&state.active_project);
            let store = AdeStore::new(&ws);
            let engine = EvolutionEngine::new(&ws);
            match store.load_run(&run_id) {
                Ok(run) => match engine.propose_from_run(&run) {
                    Ok(created) => {
                        state.ade_note = format!("已从运行 {run_id} 提炼 {} 条提案", created.len());
                        reload(state);
                    }
                    Err(error) => state.ade_note = format!("提炼提案失败：{error}"),
                },
                Err(error) => state.ade_note = format!("读取运行失败：{error}"),
            }
        }
        AdeAction::NewSelfProposal { note } => {
            let ws = PathBuf::from(&state.active_project);
            let engine = EvolutionEngine::new(&ws);
            let title = if note.trim().is_empty() {
                "针对 aidops-stable 的自我改进提案".to_string()
            } else {
                truncate_chars(note.trim(), 60)
            };
            let patches = Vec::<EvolutionPatchFile>::new();
            match engine.propose_self_iteration(
                &title,
                if note.trim().is_empty() {
                    "用户手动发起的递归自我改进提案"
                } else {
                    note.trim()
                },
                EvolutionTarget::Code,
                vec![format!("工作区：{}", ws.display())],
                patches,
            ) {
                Ok(proposal) => {
                    state.ade_proposal_note.clear();
                    state.ade_note = format!("已创建提案 {}（待补丁/沙箱验证）", proposal.id);
                    reload(state);
                }
                Err(error) => state.ade_note = format!("创建提案失败：{error}"),
            }
        }
        AdeAction::IngestMonitoring => {
            let ws = PathBuf::from(&state.active_project);
            spawn_bg(state, "正在扫描监控事故与指标…", async move {
                let engine = EvolutionEngine::new(ws);
                let report = engine.ingest_monitoring().map_err(|e| e.to_string())?;
                Ok(format!(
                    "监控接入完成：扫描 {} 文件、处理 {}、会话 {}、事故 {}、新增提案 {}",
                    report.scanned_files,
                    report.processed_files,
                    report.sessions.len(),
                    report.incidents,
                    report.created_proposals.len()
                ))
            });
        }
        AdeAction::RunEval => {
            let ws = PathBuf::from(&state.active_project);
            spawn_bg(state, "正在运行评测语料…", async move {
                let corpus = load_corpus(&ws).map_err(|e| e.to_string())?;
                let options = EvalRunOptions::from_env();
                let report = run_corpus(corpus.as_ref(), &ws, &options).await;
                let summary = report.summary();
                if report.ok {
                    Ok(summary)
                } else {
                    Err(report.error.unwrap_or(summary))
                }
            });
        }
        AdeAction::EvaluateFollowups => {
            let ws = PathBuf::from(&state.active_project);
            spawn_bg(state, "正在复验已应用提案…", async move {
                let engine = EvolutionEngine::new(ws);
                let updates = engine.evaluate_followups().map_err(|e| e.to_string())?;
                if updates.is_empty() {
                    Ok("没有可更新的复验结论（可能尚无应用后监控事件）".into())
                } else {
                    Ok(format!(
                        "复验更新 {} 条：{}",
                        updates.len(),
                        updates
                            .iter()
                            .map(|update| format!(
                                "{} [{}]",
                                update.title,
                                update.status.label()
                            ))
                            .collect::<Vec<_>>()
                            .join("；")
                    ))
                }
            });
        }
    }
}
