//! ADE 工作台：人类只管「头」（需求澄清/评审/技能）与「尾」（最小审查单元验收），
//! 中间实施/测试/集成交给外部 Agent；并暴露自我进化提案的沙箱验证与人工批准入口。

use std::path::PathBuf;

use harness_capability::agent_runtime::{AgentPermissionMode, AgentPermissionPolicy};
use harness_runtime::ade::{
    load_corpus, run_corpus, AdeOrchestrator, AdeRun, AdeStore, DiffLineKind, EvalRunOptions,
    EvolutionEngine, EvolutionPatchFile, EvolutionStage, EvolutionTarget, FollowUpStatus,
    ReviewDecision, ReviewVerdict, RunStatus, TaskState,
};

use super::fonts::{FONT_BODY, FONT_CAPTION, FONT_CODE, FONT_SECONDARY, FONT_TITLE, FONT_UI};
use super::theme::Palette;
use super::*;

enum AdeAction {
    Start { raw: String, auto_answer: bool, permission: AgentPermissionMode },
    Answer { run_id: String, answers: Vec<(String, String)> },
    Decide { run_id: String, unit_id: String, decision: ReviewDecision },
    Rework { run_id: String, note: String },
    Validate { proposal_id: String },
    Approve { proposal_id: String, note: String },
    Reject { proposal_id: String, reason: String },
    Apply { proposal_id: String },
    Rollback { proposal_id: String },
    ProposeFromRun { run_id: String },
    NewSelfProposal { note: String },
    IngestMonitoring,
    RunEval,
    EvaluateFollowups,
    RefreshAgents,
}

pub(super) fn show(state: &mut AppState, ctx: &egui::Context, pal: Palette) {
    if !state.ade_open {
        return;
    }
    if state.ade_loaded_project != state.active_project {
        reload(state);
    }
    poll_bg(state);

    let mut actions: Vec<AdeAction> = Vec::new();
    let mut open = true;
    egui::Window::new("ADE 工作台")
        .id(egui::Id::new("ade_workspace"))
        .open(&mut open)
        .default_size([1020.0, 740.0])
        .min_width(780.0)
        .resizable(true)
        .show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new("人管头尾 · 中间交给外部 Agent · 全程留痕可回溯")
                        .size(FONT_SECONDARY)
                        .color(pal.dim),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if state.ade_busy {
                        ui.label(
                            egui::RichText::new("后台执行中…")
                                .size(FONT_CAPTION)
                                .color(pal.warn),
                        );
                    }
                });
            });
            ui.add_space(6.0);
            let tabs = ["任务台（头）", "执行与验收（中/尾）", "Agent 舰队", "自我进化"];
            let selected = match state.ade_tab.as_str() {
                "run" => 1,
                "agents" => 2,
                "evolution" => 3,
                _ => 0,
            };
            if let Some(idx) = widgets::segmented_tabs(ui, &pal, &tabs, selected) {
                state.ade_tab = match idx {
                    1 => "run".into(),
                    2 => "agents".into(),
                    3 => "evolution".into(),
                    _ => "head".into(),
                };
            }
            ui.add_space(8.0);
            if !state.ade_note.is_empty() {
                ui.label(
                    egui::RichText::new(&state.ade_note)
                        .size(FONT_SECONDARY)
                        .color(pal.accent),
                );
                ui.add_space(4.0);
            }
            let tab = state.ade_tab.clone();
            egui::ScrollArea::vertical()
                .id_salt("ade-main-scroll")
                .show(ui, |ui| match tab.as_str() {
                    "run" => show_run(state, ui, &pal, &mut actions),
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
    .default_size([760.0, 460.0])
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
                            "task_failed" | "merge_gate" => pal.err_text,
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

fn show_head(state: &mut AppState, ui: &mut egui::Ui, pal: &Palette, actions: &mut Vec<AdeAction>) {
    ui.label(
        egui::RichText::new("需求规划与澄清")
            .size(FONT_TITLE)
            .color(pal.text),
    );
    ui.label(
        egui::RichText::new("支持 Markdown 小节：目标 / 非目标 / 约束 / 验收标准。系统会确定性生成澄清问题、专业评审与经验技能绑定。")
            .size(FONT_SECONDARY)
            .color(pal.dim),
    );
    ui.add_space(4.0);
    ui.add(
        egui::TextEdit::multiline(&mut state.ade_requirement)
            .desired_rows(6)
            .desired_width(f32::INFINITY)
            .hint_text("例如：\n## 目标\n...\n## 验收标准\n- ...\n## 约束\n- ..."),
    );
    ui.add_space(6.0);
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
    ui.add_space(6.0);
    ui.horizontal(|ui| {
        let can_start = !state.ade_busy && !state.ade_requirement.trim().is_empty();
        let permission = AgentPermissionMode::parse(&state.ade_permission)
            .unwrap_or(AgentPermissionMode::WorkspaceWrite);
        if ui
            .add_enabled(can_start, egui::Button::new("创建需求并进入澄清/实施"))
            .clicked()
        {
            actions.push(AdeAction::Start {
                raw: state.ade_requirement.clone(),
                auto_answer: false,
                permission,
            });
        }
        if ui
            .add_enabled(can_start, egui::Button::new("按默认选项自动澄清并执行"))
            .on_hover_text("头部问题全部采用建议默认值，然后直接委派外部 Agent 实施")
            .clicked()
        {
            actions.push(AdeAction::Start {
                raw: state.ade_requirement.clone(),
                auto_answer: true,
                permission,
            });
        }
        if ui.button("刷新").clicked() {
            reload(state);
        }
    });
    ui.add_space(10.0);
    ui.separator();
    ui.label(
        egui::RichText::new(format!("运行记录（{}）", state.ade_runs.len()))
            .size(FONT_TITLE)
            .color(pal.text),
    );
    if state.ade_runs.is_empty() {
        ui.label(
            egui::RichText::new("还没有 ADE 运行记录。创建需求后会保存在 .harness/ade/runs/ 下。")
                .size(FONT_SECONDARY)
                .color(pal.dim),
        );
        return;
    }
    let runs = state.ade_runs.clone();
    for run in runs {
        let selected = state.ade_selected.as_deref() == Some(run.run_id.as_str());
        let label = format!(
            "[{}] {} · {}（任务 {} · 审查单元 {}）",
            run.status.label(),
            run.title,
            run.run_id,
            run.work_order.tasks.len(),
            run.delivery.as_ref().map(|d| d.units.len()).unwrap_or(0)
        );
        if ui.selectable_label(selected, label).clicked() {
            state.ade_selected = Some(run.run_id.clone());
            state.ade_tab = "run".into();
        }
    }
}

fn show_run(state: &mut AppState, ui: &mut egui::Ui, pal: &Palette, actions: &mut Vec<AdeAction>) {
    let Some(run) = selected_run(state) else {
        ui.label(
            egui::RichText::new("请在「任务台」创建或选择一个运行。")
                .size(FONT_SECONDARY)
                .color(pal.dim),
        );
        return;
    };
    ui.horizontal(|ui| {
        ui.label(egui::RichText::new(&run.title).size(FONT_TITLE).color(pal.text));
        ui.label(
            egui::RichText::new(format!("{} · {}", run.status.label(), run.run_id))
                .size(FONT_SECONDARY)
                .color(pal.accent),
        );
    });
    ui.add_space(4.0);

    // ── 头部信息 ──
    egui::CollapsingHeader::new("头部：目标 / 约束 / 验收 / 评审 / 技能")
        .default_open(true)
        .show(ui, |ui| {
            ui.label(
                egui::RichText::new("目标").size(FONT_UI).color(pal.dim),
            );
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
                ui.label(
                    egui::RichText::new(format!("• {} {}", item.id, item.text))
                        .size(FONT_BODY)
                        .color(pal.text),
                );
            }
            ui.label(egui::RichText::new("专业评审").size(FONT_UI).color(pal.dim));
            for review in &run.requirement.expert_reviews {
                let color = match review.verdict {
                    ReviewVerdict::Pass => pal.success,
                    ReviewVerdict::Concern => pal.warn,
                    ReviewVerdict::Block => pal.err_text,
                };
                ui.label(
                    egui::RichText::new(format!(
                        "• {} [{}] {}",
                        review.dimension,
                        review.verdict.label(),
                        review.note
                    ))
                    .size(FONT_BODY)
                    .color(color),
                );
            }
            if !run.requirement.skills.is_empty() {
                ui.label(egui::RichText::new("已绑定技能（用户经验模板）").size(FONT_UI).color(pal.dim));
                for skill in &run.requirement.skills {
                    ui.label(
                        egui::RichText::new(format!("• {}（{}）", skill.name, skill.reason))
                            .size(FONT_BODY)
                            .color(pal.text),
                    );
                }
            }
        });
    ui.add_space(6.0);

    // ── 澄清问题 ──
    let unanswered: Vec<_> = run
        .requirement
        .clarifications
        .iter()
        .filter(|q| !q.is_answered())
        .cloned()
        .collect();
    if !unanswered.is_empty() {
        egui::Frame::none()
            .fill(pal.field)
            .stroke(egui::Stroke::new(1.0, pal.card_border))
            .rounding(egui::Rounding::same(8.0))
            .inner_margin(egui::Margin::same(10.0))
            .show(ui, |ui| {
                ui.label(
                    egui::RichText::new(format!("待澄清（{} 个问题）", unanswered.len()))
                        .size(FONT_TITLE)
                        .color(pal.warn),
                );
                for question in &unanswered {
                    ui.add_space(4.0);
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
                }
                ui.add_space(6.0);
                if ui
                    .add_enabled(
                        !state.ade_busy,
                        egui::Button::new("提交澄清并继续"),
                    )
                    .clicked()
                {
                    let answers: Vec<(String, String)> = unanswered
                        .iter()
                        .map(|q| {
                            let answer = state
                                .ade_answers
                                .get(&q.id)
                                .cloned()
                                .unwrap_or_default();
                            (q.id.clone(), answer)
                        })
                        .collect();
                    actions.push(AdeAction::Answer {
                        run_id: run.run_id.clone(),
                        answers,
                    });
                }
            });
        ui.add_space(8.0);
    }

    // ── 任务执行 ──
    ui.label(
        egui::RichText::new(format!("执行任务（{}）", run.work_order.tasks.len()))
            .size(FONT_TITLE)
            .color(pal.text),
    );
    for task in &run.work_order.tasks {
        let color = match task.state {
            TaskState::Done => pal.success,
            TaskState::Failed => pal.err_text,
            TaskState::Running => pal.accent,
            TaskState::Skipped => pal.dim,
            TaskState::Pending => pal.text,
        };
        ui.horizontal_wrapped(|ui| {
            ui.label(
                egui::RichText::new(format!(
                    "{} {} · {} · {} · {}",
                    task.id,
                    task.title,
                    task.role.label(),
                    task.state.label(),
                    task.assignee.as_deref().unwrap_or("未分配")
                ))
                .size(FONT_BODY)
                .color(color),
            );
            if task.attempts > 1 {
                ui.label(
                    egui::RichText::new(format!("尝试 {} 次", task.attempts))
                        .size(FONT_CAPTION)
                        .color(pal.warn),
                );
            }
            if ui.small_button("痕迹").clicked() {
                state.ade_trace = Some((run.run_id.clone(), Some(task.id.clone())));
            }
        });
        if let Some(summary) = task
            .summary
            .as_deref()
            .or(task.error.as_deref())
            .filter(|s| !s.trim().is_empty())
        {
            ui.label(
                egui::RichText::new(truncate_chars(summary.trim(), 400))
                    .size(FONT_SECONDARY)
                    .color(pal.dim),
            );
        }
    }
    if let Some(gate) = &run.merge_gate {
        let contracts = gate
            .contracts
            .as_ref()
            .map(|contracts| {
                if !contracts.checked {
                    format!("，契约锁未检查（{}）", contracts.error.clone().unwrap_or_default())
                } else if contracts.compatible {
                    format!("，契约锁兼容（新增 {}）", contracts.added)
                } else {
                    format!(
                        "，契约锁破坏（移除 {} / 变更 {}）",
                        contracts.removed.len(),
                        contracts.changed.len()
                    )
                }
            })
            .unwrap_or_default();
        let resolved = if gate.resolved_overlaps.is_empty() {
            String::new()
        } else {
            format!("，自动合并同文件：{}", gate.resolved_overlaps.join("、"))
        };
        ui.label(
            egui::RichText::new(format!(
                "并行合并门禁：{}（合并任务 {} 个，问题 {} 个{}{}{}）",
                if gate.ok { "通过" } else { "失败" },
                gate.merged_tasks.len(),
                gate.issues.len(),
                contracts,
                resolved,
                gate.eval
                    .as_ref()
                    .map(|eval| format!("，{}", eval.summary()))
                    .unwrap_or_default()
            ))
            .size(FONT_SECONDARY)
            .color(if gate.ok { pal.success } else { pal.err_text }),
        );
        for issue in &gate.issues {
            ui.label(
                egui::RichText::new(format!("· [{}] {}", issue.kind, issue.detail))
                    .size(FONT_CAPTION)
                    .color(pal.err_text),
            );
        }
    }
    ui.add_space(8.0);

    // ── 尾部：最小审查单元 ──
    if let Some(delivery) = &run.delivery {
        ui.separator();
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new(format!("验收单元（{}）", delivery.units.len()))
                    .size(FONT_TITLE)
                    .color(pal.text),
            );
            ui.label(
                egui::RichText::new(&delivery.summary)
                    .size(FONT_SECONDARY)
                    .color(pal.dim),
            );
        });
        if run.status == RunStatus::ChangesRequested || !delivery.rejected_units().is_empty() {
            let note = state
                .ade_review_notes
                .entry("__rework".into())
                .or_default()
                .clone();
            ui.add(
                egui::TextEdit::singleline(
                    state.ade_review_notes.entry("__rework".into()).or_default(),
                )
                .desired_width(f32::INFINITY)
                .hint_text("返工补充说明（可选）"),
            );
            if ui
                .add_enabled(!state.ade_busy, egui::Button::new("发起返工"))
                .clicked()
            {
                actions.push(AdeAction::Rework {
                    run_id: run.run_id.clone(),
                    note,
                });
            }
            ui.add_space(4.0);
        }
        for unit in &delivery.units {
            egui::Frame::none()
                .fill(pal.card_bg)
                .stroke(egui::Stroke::new(1.0, pal.card_border))
                .rounding(egui::Rounding::same(8.0))
                .inner_margin(egui::Margin::same(10.0))
                .show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            egui::RichText::new(&unit.title)
                                .size(FONT_BODY)
                                .color(pal.text),
                        );
                        ui.label(
                            egui::RichText::new(format!(
                                "{} · 风险{}",
                                unit.kind.label(),
                                unit.risk.label()
                            ))
                            .size(FONT_CAPTION)
                            .color(pal.dim),
                        );
                        if let Some(agent) = &unit.agent {
                            ui.label(
                                egui::RichText::new(format!("由 {agent} 产出"))
                                    .size(FONT_CAPTION)
                                    .color(pal.info),
                            );
                        }
                        match &unit.decision {
                            ReviewDecision::Pending => {
                                ui.label(
                                    egui::RichText::new("待验收")
                                        .size(FONT_CAPTION)
                                        .color(pal.warn),
                                );
                            }
                            ReviewDecision::Approved { note, .. } => {
                                ui.label(
                                    egui::RichText::new(if note.is_empty() {
                                        "已通过".to_string()
                                    } else {
                                        format!("已通过：{note}")
                                    })
                                    .size(FONT_CAPTION)
                                    .color(pal.success),
                                );
                            }
                            ReviewDecision::Rejected { reason, .. } => {
                                ui.label(
                                    egui::RichText::new(format!("已驳回：{reason}"))
                                        .size(FONT_CAPTION)
                                        .color(pal.err_text),
                                );
                            }
                        }
                        if ui.small_button("查看痕迹").clicked() {
                            state.ade_trace = Some((run.run_id.clone(), unit.task_id.clone()));
                        }
                    });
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
                            .max_height(200.0)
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
                            if ui
                                .add_enabled(!state.ade_busy, egui::Button::new("通过"))
                                .clicked()
                            {
                                actions.push(AdeAction::Decide {
                                    run_id: run.run_id.clone(),
                                    unit_id: unit.id.clone(),
                                    decision: ReviewDecision::Approved {
                                        note: note.clone(),
                                        decided_ms: harness_runtime::ade::now_ms(),
                                    },
                                });
                            }
                            if ui
                                .add_enabled(!state.ade_busy, egui::Button::new("驳回"))
                                .clicked()
                            {
                                let reason = if note.trim().is_empty() {
                                    "未填写原因".to_string()
                                } else {
                                    note.clone()
                                };
                                actions.push(AdeAction::Decide {
                                    run_id: run.run_id.clone(),
                                    unit_id: unit.id.clone(),
                                    decision: ReviewDecision::Rejected {
                                        reason,
                                        decided_ms: harness_runtime::ade::now_ms(),
                                    },
                                });
                            }
                        });
                    }
                });
            ui.add_space(6.0);
        }
        if let Some(store) = Some(AdeStore::new(PathBuf::from(&state.active_project))) {
            let trace = store.read_trace(&run.run_id);
            ui.label(
                egui::RichText::new(format!(
                    "执行痕迹：{} 条（.harness/ade/runs/{}/trace.jsonl）",
                    trace.len(),
                    run.run_id
                ))
                .size(FONT_CAPTION)
                .color(pal.dim),
            );
        }
    } else {
        ui.label(
            egui::RichText::new("尚未产出交付包：完成头部澄清后将自动派发外部 Agent 执行。")
                .size(FONT_SECONDARY)
                .color(pal.dim),
        );
    }
}

fn show_agents(state: &mut AppState, ui: &mut egui::Ui, pal: &Palette, actions: &mut Vec<AdeAction>) {
    ui.horizontal(|ui| {
        ui.label(
            egui::RichText::new("外部 Agent 舰队（标准协议优先，CLI 降级）")
                .size(FONT_TITLE)
                .color(pal.text),
        );
        if ui.button("重新探测").clicked() {
            actions.push(AdeAction::RefreshAgents);
        }
    });
    ui.label(
        egui::RichText::new("只读复用各 Agent 原生登录态与配置目录；可通过 .harness/agents.json 覆盖命令、参数、角色与启用状态。")
            .size(FONT_SECONDARY)
            .color(pal.dim),
    );
    ui.add_space(6.0);
    if state.ade_agents.is_empty() {
        ui.label(
            egui::RichText::new("暂无探测结果，点击「重新探测」。")
                .size(FONT_SECONDARY)
                .color(pal.dim),
        );
        return;
    }
    let agents = state.ade_agents.clone();
    for agent in &agents {
        egui::Frame::none()
            .fill(pal.card_bg)
            .stroke(egui::Stroke::new(1.0, pal.card_border))
            .rounding(egui::Rounding::same(8.0))
            .inner_margin(egui::Margin::same(10.0))
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        egui::RichText::new(format!("{}（{}）", agent.display_name, agent.id))
                            .size(FONT_BODY)
                            .color(pal.text),
                    );
                    ui.label(
                        egui::RichText::new(if agent.available { "可用" } else { "未发现" })
                            .size(FONT_CAPTION)
                            .color(if agent.available { pal.success } else { pal.dim }),
                    );
                    ui.label(
                        egui::RichText::new(format!("协议：{}", agent.protocol.label()))
                            .size(FONT_CAPTION)
                            .color(pal.dim),
                    );
                    if let Some(version) = &agent.version {
                        ui.label(
                            egui::RichText::new(version)
                                .size(FONT_CAPTION)
                                .color(pal.dim),
                        );
                    }
                });
                ui.label(
                    egui::RichText::new(format!(
                        "角色：{}",
                        agent
                            .roles
                            .iter()
                            .map(|r| r.label())
                            .collect::<Vec<_>>()
                            .join(" / ")
                    ))
                    .size(FONT_SECONDARY)
                    .color(pal.dim),
                );
                ui.label(
                    egui::RichText::new(format!("命令：{} · {}", agent.command, agent.detail))
                        .size(FONT_SECONDARY)
                        .color(pal.dim),
                );
                if let Some(dir) = &agent.config_dir {
                    ui.label(
                        egui::RichText::new(format!("原生配置：{}", dir.display()))
                            .size(FONT_CAPTION)
                            .color(pal.dim),
                    );
                }
            });
        ui.add_space(6.0);
    }
}

fn show_evolution(
    state: &mut AppState,
    ui: &mut egui::Ui,
    pal: &Palette,
    actions: &mut Vec<AdeAction>,
) {
    ui.label(
        egui::RichText::new("自我迭代：提案 → 沙箱验证 → 人工批准 → 应用 / 回滚")
            .size(FONT_TITLE)
            .color(pal.text),
    );
    ui.label(
        egui::RichText::new("所有改进来自真实运行证据；沙箱验证通过后仍必须人工批准，永不自动改写正在运行的系统。可按 HARNESS_EVOLUTION_VERIFY_CMD 配置验证命令（多条用 ;; 分隔）。")
            .size(FONT_SECONDARY)
            .color(pal.dim),
    );
    ui.add_space(6.0);
    ui.horizontal(|ui| {
        ui.add(
            egui::TextEdit::singleline(&mut state.ade_proposal_note)
                .desired_width(360.0)
                .hint_text("针对 aidops-stable 自身的改进目标/说明"),
        );
        if ui
            .add_enabled(!state.ade_busy, egui::Button::new("新建自我改进提案"))
            .clicked()
        {
            actions.push(AdeAction::NewSelfProposal {
                note: state.ade_proposal_note.clone(),
            });
        }
        let run_selected = state.ade_selected.clone();
        if ui
            .add_enabled(!state.ade_busy && run_selected.is_some(), egui::Button::new("从选中运行提炼提案"))
            .clicked()
        {
            if let Some(run_id) = run_selected {
                actions.push(AdeAction::ProposeFromRun { run_id });
            }
        }
        if ui
            .add_enabled(!state.ade_busy, egui::Button::new("扫描监控事故/指标"))
            .on_hover_text("扫描 .harness/self-monitor/spool 的 WAL，自动生成去重的演进提案")
            .clicked()
        {
            actions.push(AdeAction::IngestMonitoring);
        }
        if ui
            .add_enabled(!state.ade_busy, egui::Button::new("运行评测语料"))
            .on_hover_text("在工作区执行 .harness/eval/corpus.json 的评测用例")
            .clicked()
        {
            actions.push(AdeAction::RunEval);
        }
        if ui
            .add_enabled(!state.ade_busy, egui::Button::new("复验检查"))
            .on_hover_text("对比已应用提案应用后的监控事件窗口，更新改善/未改善结论")
            .clicked()
        {
            actions.push(AdeAction::EvaluateFollowups);
        }
    });
    ui.add_space(8.0);
    if state.ade_evolution.is_empty() {
        ui.label(
            egui::RichText::new("暂无演进提案。可从驳回的审查单元或失败运行自动提炼，或手动新建。")
                .size(FONT_SECONDARY)
                .color(pal.dim),
        );
        return;
    }
    let proposals = state.ade_evolution.clone();
    for proposal in &proposals {
        egui::Frame::none()
            .fill(pal.card_bg)
            .stroke(egui::Stroke::new(1.0, pal.card_border))
            .rounding(egui::Rounding::same(8.0))
            .inner_margin(egui::Margin::same(10.0))
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        egui::RichText::new(&proposal.title)
                            .size(FONT_BODY)
                            .color(pal.text),
                    );
                    ui.label(
                        egui::RichText::new(format!(
                            "{} · {} · 风险{}",
                            proposal.stage.label(),
                            proposal.target.label(),
                            proposal.risk.label()
                        ))
                        .size(FONT_CAPTION)
                        .color(match proposal.stage {
                            EvolutionStage::Proposed => pal.warn,
                            EvolutionStage::SandboxVerified => pal.info,
                            EvolutionStage::Approved => pal.accent,
                            EvolutionStage::Applied => pal.success,
                            EvolutionStage::Rejected | EvolutionStage::RolledBack => pal.dim,
                        }),
                    );
                    if proposal.self_target {
                        ui.label(
                            egui::RichText::new("递归自我改进")
                                .size(FONT_CAPTION)
                                .color(pal.purple),
                        );
                    }
                });
                ui.label(
                    egui::RichText::new(format!("{} · {}", proposal.patch_summary, proposal.rationale))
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
                                .map(|e| format!("｜{e}"))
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
                                truncate_chars(&cmd.output_tail, 180)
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
                                "应用后窗口：{} 条新事件，新增事故 {}，新增采集溢出 {}，新增交付证据缺口 {}/{}，新增高危信号 {}",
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
                let mut note = state
                    .ade_proposal_note
                    .clone();
                // 对每个提案使用独立备注缓冲：复用 ade_review_notes，以提案 id 为键。
                ui.horizontal(|ui| {
                    match proposal.stage {
                        EvolutionStage::Proposed => {
                            if ui
                                .add_enabled(!state.ade_busy, egui::Button::new("沙箱验证"))
                                .clicked()
                            {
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
                                    .desired_width(240.0)
                                    .hint_text("批准说明 / 拒绝原因"),
                            );
                            note = entry.clone();
                            if ui
                                .add_enabled(!state.ade_busy, egui::Button::new("人工批准"))
                                .clicked()
                            {
                                actions.push(AdeAction::Approve {
                                    proposal_id: proposal.id.clone(),
                                    note: note.clone(),
                                });
                            }
                            if ui
                                .add_enabled(!state.ade_busy, egui::Button::new("拒绝"))
                                .clicked()
                            {
                                actions.push(AdeAction::Reject {
                                    proposal_id: proposal.id.clone(),
                                    reason: if note.trim().is_empty() {
                                        "人工拒绝".into()
                                    } else {
                                        note.clone()
                                    },
                                });
                            }
                        }
                        EvolutionStage::Approved => {
                            if ui
                                .add_enabled(!state.ade_busy, egui::Button::new("应用补丁（自动备份）"))
                                .clicked()
                            {
                                actions.push(AdeAction::Apply {
                                    proposal_id: proposal.id.clone(),
                                });
                            }
                        }
                        EvolutionStage::Applied => {
                            if ui
                                .add_enabled(!state.ade_busy, egui::Button::new("回滚"))
                                .clicked()
                            {
                                actions.push(AdeAction::Rollback {
                                    proposal_id: proposal.id.clone(),
                                });
                            }
                        }
                        _ => {}
                    }
                });
            });
        ui.add_space(6.0);
    }
}

fn selected_run(state: &AppState) -> Option<AdeRun> {
    let id = state.ade_selected.as_ref()?;
    state.ade_runs.iter().find(|r| &r.run_id == id).cloned()
}

fn reload(state: &mut AppState) {
    let ws = PathBuf::from(&state.active_project);
    state.ade_runs = AdeStore::new(&ws).list_runs();
    state.ade_evolution = EvolutionEngine::new(&ws).list();
    state.ade_agents = state.host.agent_runtimes.descriptors();
    state.ade_loaded_project = state.active_project.clone();
    let still_exists = state
        .ade_selected
        .as_ref()
        .map(|id| state.ade_runs.iter().any(|r| &r.run_id == id))
        .unwrap_or(false);
    if !still_exists {
        state.ade_selected = state.ade_runs.first().map(|r| r.run_id.clone());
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
        }
        Some(Err(std::sync::mpsc::TryRecvError::Disconnected)) => {
            state.ade_rx = None;
            state.ade_busy = false;
            state.ade_note = "后台任务异常结束".into();
        }
        _ => {}
    }
}

fn spawn_bg<F>(state: &mut AppState, note: &str, fut: F)
where
    F: std::future::Future<Output = Result<String, String>> + Send + 'static,
{
    let (tx, rx) = std::sync::mpsc::channel();
    state
        .host
        .rt
        .handle()
        .spawn(async move {
            let _ = tx.send(fut.await);
        });
    state.ade_rx = Some(rx);
    state.ade_busy = true;
    state.ade_note = note.to_string();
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
            spawn_bg(state, "正在创建需求并执行头部/编排…", async move {
                let orchestrator = AdeOrchestrator::new(ws, runtimes)
                    .with_permission(AgentPermissionPolicy::with_mode(permission));
                let mut run = orchestrator.start(&raw, None).await.map_err(|e| e.to_string())?;
                if run.status == RunStatus::NeedsClarification && auto_answer {
                    let answers: Vec<(String, String)> = run
                        .requirement
                        .clarifications
                        .iter()
                        .map(|q| {
                            (
                                q.id.clone(),
                                q.options.first().cloned().unwrap_or_default(),
                            )
                        })
                        .collect();
                    run = orchestrator
                        .answer_clarifications(&run.run_id, &answers, None)
                        .await
                        .map_err(|e| e.to_string())?;
                }
                Ok(format_run_result(&run))
            });
        }
        AdeAction::Answer { run_id, answers } => {
            let ws = PathBuf::from(&state.active_project);
            let runtimes = state.host.agent_runtimes.clone();
            spawn_bg(state, "正在应用澄清答案并执行…", async move {
                let orchestrator = AdeOrchestrator::new(ws, runtimes);
                let run = orchestrator
                    .answer_clarifications(&run_id, &answers, None)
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
            spawn_bg(state, "正在针对驳回项发起返工…", async move {
                let orchestrator = AdeOrchestrator::new(ws, runtimes);
                let run = orchestrator
                    .rework(&run_id, &note, None)
                    .await
                    .map_err(|e| e.to_string())?;
                Ok(format_run_result(&run))
            });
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
        AdeAction::Reject { proposal_id, reason } => {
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
        AdeAction::RefreshAgents => {
            state.host.agent_runtimes.refresh();
            state.ade_agents = state.host.agent_runtimes.descriptors();
            state.ade_note = format!("已重新探测 {} 个外部 Agent", state.ade_agents.len());
        }
    }
}

fn format_run_result(run: &AdeRun) -> String {
    format!(
        "运行 {} · {} · 任务 {}/{} 完成 · 审查单元 {} 个",
        run.run_id,
        run.status.label(),
        run.work_order
            .tasks
            .iter()
            .filter(|t| t.state == TaskState::Done)
            .count(),
        run.work_order.tasks.len(),
        run.delivery.as_ref().map(|d| d.units.len()).unwrap_or(0)
    )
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
