//! `aidops-desktop ade ...` 命令行入口：无 GUI 也能完成头（澄清/评审/技能）、
//! 中（派发外部 Agent）、尾（最小审查单元验收）与自我进化提案全流程。

use harness_capability::agent_runtime::{AgentPermissionMode, AgentPermissionPolicy, AgentRuntimeSet};
use harness_core::error::{Error, Result};
use harness_runtime::ade::{
    load_corpus, run_corpus, AdeOrchestrator, AdeStore, EvalRunOptions, EvolutionEngine,
    EvolutionPatchFile, EvolutionRisk, EvolutionTarget, ReviewDecision, RunStatus, SharedFactStore,
    TaskState,
};
use serde::Serialize;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdeCommand {
    Agents {
        json: bool,
    },
    Start {
        raw: String,
        auto_answer: bool,
        json: bool,
        permission: Option<AgentPermissionMode>,
    },
    Runs {
        json: bool,
    },
    Show {
        run_id: String,
    },
    Answer {
        run_id: String,
        defaults: bool,
        pairs: Vec<String>,
    },
    Review {
        run_id: String,
        unit_id: String,
        approve: bool,
        note: String,
    },
    Rework {
        run_id: String,
        note: String,
    },
    Evolve {
        sub: EvolveCommand,
    },
    Eval {
        sub: EvalCommand,
    },
    Trace {
        run_id: String,
        task_id: Option<String>,
        limit: usize,
        json: bool,
    },
    Facts {
        json: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EvalCommand {
    List { json: bool },
    Run { json: bool },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EvolveCommand {
    List {
        json: bool,
    },
    Propose {
        title: String,
        rationale: String,
        target: EvolutionTarget,
        risk: EvolutionRisk,
        self_target: bool,
        patch: Option<(String, String)>,
    },
    FromRun {
        run_id: String,
    },
    Validate {
        proposal_id: String,
        commands: Vec<String>,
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
    IngestMonitoring {
        json: bool,
    },
    Followups {
        json: bool,
    },
}

pub fn parse(args: &[String]) -> std::result::Result<Option<AdeCommand>, String> {
    if !matches!(args.get(1).map(String::as_str), Some("ade")) {
        return Ok(None);
    }
    let usage = "用法:\n\
      aidops-desktop ade agents [--json]\n\
      aidops-desktop ade start <需求文本...> [--auto-answer] [--json] [--permission read_only|workspace_write|full_access]\n\
      aidops-desktop ade runs [--json]\n\
      aidops-desktop ade show <run_id>\n\
      aidops-desktop ade answer <run_id> --defaults | <qid=answer...>\n\
      aidops-desktop ade review <run_id> <unit_id> <approve|reject> [备注...]\n\
      aidops-desktop ade rework <run_id> [说明...]\n\
      aidops-desktop ade evolve <list|propose|from-run|validate|approve|reject|apply|rollback|ingest-monitoring> ...\n\
      aidops-desktop ade eval <list|run> [--json]\n\
      aidops-desktop ade trace <run_id> [--task <task_id>] [--limit <n>] [--json]\n\
      aidops-desktop ade facts [--json]";
    let rest: Vec<String> = args.iter().skip(2).cloned().collect();
    let Some(cmd) = rest.first().map(String::as_str) else {
        return Err(usage.to_string());
    };
    let tail: Vec<String> = rest.iter().skip(1).cloned().collect();
    let has = |flags: &[String], name: &str| flags.iter().any(|f| f == name);
    match cmd {
        "agents" => Ok(Some(AdeCommand::Agents {
            json: has(&tail, "--json"),
        })),
        "start" => {
            let mut raw_parts: Vec<String> = Vec::new();
            let mut auto_answer = false;
            let mut json = false;
            let mut permission = None;
            let mut idx = 0;
            let mut after_dashdash = false;
            while idx < tail.len() {
                let token = &tail[idx];
                if !after_dashdash {
                    if token == "--" {
                        after_dashdash = true;
                        idx += 1;
                        continue;
                    }
                    if token == "--auto-answer" {
                        auto_answer = true;
                        idx += 1;
                        continue;
                    }
                    if token == "--json" {
                        json = true;
                        idx += 1;
                        continue;
                    }
                    if token == "--permission" {
                        let value = tail
                            .get(idx + 1)
                            .ok_or("--permission 需要值（read_only/workspace_write/full_access）")?;
                        permission = Some(
                            AgentPermissionMode::parse(value)
                                .ok_or_else(|| format!("未知权限模式: {value}"))?,
                        );
                        idx += 2;
                        continue;
                    }
                    if let Some(value) = token.strip_prefix("--permission=") {
                        permission = Some(
                            AgentPermissionMode::parse(value)
                                .ok_or_else(|| format!("未知权限模式: {value}"))?,
                        );
                        idx += 1;
                        continue;
                    }
                }
                raw_parts.push(token.clone());
                idx += 1;
            }
            let raw = raw_parts.join(" ");
            if raw.trim().is_empty() {
                return Err("start 需要需求文本".into());
            }
            Ok(Some(AdeCommand::Start {
                raw,
                auto_answer,
                json,
                permission,
            }))
        }
        "runs" => Ok(Some(AdeCommand::Runs {
            json: has(&tail, "--json"),
        })),
        "show" => {
            let run_id = tail.first().cloned().ok_or("show 需要 run_id")?;
            Ok(Some(AdeCommand::Show { run_id }))
        }
        "answer" => {
            let run_id = tail.first().cloned().ok_or("answer 需要 run_id")?;
            let defaults = tail.iter().any(|t| t == "--defaults");
            let pairs = tail
                .iter()
                .skip(1)
                .filter(|t| !t.starts_with("--"))
                .cloned()
                .collect();
            Ok(Some(AdeCommand::Answer {
                run_id,
                defaults,
                pairs,
            }))
        }
        "review" => {
            if tail.len() < 3 {
                return Err("review 用法: <run_id> <unit_id> <approve|reject> [备注...]".into());
            }
            let approve = match tail[2].as_str() {
                "approve" | "通过" | "ok" => true,
                "reject" | "驳回" => false,
                other => return Err(format!("未知审查动作: {other}")),
            };
            Ok(Some(AdeCommand::Review {
                run_id: tail[0].clone(),
                unit_id: tail[1].clone(),
                approve,
                note: tail[3..].join(" "),
            }))
        }
        "rework" => {
            let run_id = tail.first().cloned().ok_or("rework 需要 run_id")?;
            Ok(Some(AdeCommand::Rework {
                run_id,
                note: tail.iter().skip(1).cloned().collect::<Vec<_>>().join(" "),
            }))
        }
        "evolve" => parse_evolve(&tail).map(Some),
        "eval" => parse_eval(&tail).map(Some),
        "trace" => {
            let run_id = tail.first().cloned().ok_or("trace 需要 run_id")?;
            let mut task_id = None;
            let mut limit = 200usize;
            let mut json = false;
            let mut idx = 1;
            while idx < tail.len() {
                let token = &tail[idx];
                if token == "--json" {
                    json = true;
                } else if token == "--task" {
                    idx += 1;
                    task_id = tail.get(idx).cloned();
                } else if let Some(value) = token.strip_prefix("--task=") {
                    task_id = Some(value.to_string());
                } else if token == "--limit" {
                    idx += 1;
                    if let Some(value) = tail.get(idx) {
                        limit = value.parse::<usize>().unwrap_or(200);
                    }
                } else if let Some(value) = token.strip_prefix("--limit=") {
                    limit = value.parse::<usize>().unwrap_or(200);
                }
                idx += 1;
            }
            Ok(Some(AdeCommand::Trace {
                run_id,
                task_id,
                limit,
                json,
            }))
        }
        "facts" => Ok(Some(AdeCommand::Facts {
            json: has(&tail, "--json"),
        })),
        other => Err(format!("未知 ade 子命令: {other}\n{usage}")),
    }
}

fn parse_evolve(tokens: &[String]) -> std::result::Result<AdeCommand, String> {
    let Some(sub) = tokens.first().map(String::as_str) else {
        return Err("evolve 需要子命令: list|propose|from-run|validate|approve|reject|apply|rollback".into());
    };
    let tail: Vec<String> = tokens.iter().skip(1).cloned().collect();
    let sub_cmd = match sub {
        "list" => EvolveCommand::List {
            json: tail.iter().any(|t| t == "--json"),
        },
        "propose" => {
            let mut title_parts = Vec::new();
            let mut rationale = String::new();
            let mut target = EvolutionTarget::Code;
            let mut risk = EvolutionRisk::Medium;
            let mut self_target = false;
            let mut patch = None;
            let mut idx = 0;
            while idx < tail.len() {
                let token = &tail[idx];
                if token == "--target" {
                    idx += 1;
                    target = match tail.get(idx).map(String::as_str).unwrap_or("code") {
                        "skill" => EvolutionTarget::Skill,
                        "config" => EvolutionTarget::Config,
                        "prompt" => EvolutionTarget::Prompt,
                        _ => EvolutionTarget::Code,
                    };
                } else if let Some(v) = token.strip_prefix("--target=") {
                    target = match v {
                        "skill" => EvolutionTarget::Skill,
                        "config" => EvolutionTarget::Config,
                        "prompt" => EvolutionTarget::Prompt,
                        _ => EvolutionTarget::Code,
                    };
                } else if token == "--risk" {
                    idx += 1;
                    risk = match tail.get(idx).map(String::as_str).unwrap_or("medium") {
                        "low" => EvolutionRisk::Low,
                        "high" => EvolutionRisk::High,
                        _ => EvolutionRisk::Medium,
                    };
                } else if token == "--rationale" {
                    idx += 1;
                    rationale = tail.get(idx).cloned().unwrap_or_default();
                } else if let Some(v) = token.strip_prefix("--rationale=") {
                    rationale = v.to_string();
                } else if token == "--self" {
                    self_target = true;
                } else if token == "--patch-file" {
                    // 从磁盘读取补丁内容：参数为「工作区相对路径」，内容取文件当前内容。
                    idx += 1;
                    if let Some(path) = tail.get(idx) {
                        patch = Some((path.clone(), String::new()));
                    }
                } else if !token.starts_with("--") {
                    title_parts.push(token.clone());
                }
                idx += 1;
            }
            let title = title_parts.join(" ");
            if title.trim().is_empty() {
                return Err("propose 需要提案标题".into());
            }
            EvolveCommand::Propose {
                title,
                rationale,
                target,
                risk,
                self_target,
                patch,
            }
        }
        "from-run" => EvolveCommand::FromRun {
            run_id: tail.first().cloned().ok_or("from-run 需要 run_id")?,
        },
        "validate" => {
            let proposal_id = tail.first().cloned().ok_or("validate 需要 proposal_id")?;
            let mut commands = Vec::new();
            let mut idx = 1;
            while idx < tail.len() {
                if tail[idx] == "--cmd" {
                    idx += 1;
                    if let Some(cmd) = tail.get(idx) {
                        commands.push(cmd.clone());
                    }
                } else if let Some(cmd) = tail[idx].strip_prefix("--cmd=") {
                    commands.push(cmd.to_string());
                }
                idx += 1;
            }
            EvolveCommand::Validate {
                proposal_id,
                commands,
            }
        }
        "approve" => {
            let proposal_id = tail.first().cloned().ok_or("approve 需要 proposal_id")?;
            let mut note = String::new();
            let mut idx = 1;
            while idx < tail.len() {
                if tail[idx] == "--note" {
                    idx += 1;
                    note = tail.get(idx).cloned().unwrap_or_default();
                } else if let Some(v) = tail[idx].strip_prefix("--note=") {
                    note = v.to_string();
                }
                idx += 1;
            }
            EvolveCommand::Approve { proposal_id, note }
        }
        "reject" => {
            let proposal_id = tail.first().cloned().ok_or("reject 需要 proposal_id")?;
            EvolveCommand::Reject {
                proposal_id,
                reason: tail.iter().skip(1).cloned().collect::<Vec<_>>().join(" "),
            }
        }
        "apply" => EvolveCommand::Apply {
            proposal_id: tail.first().cloned().ok_or("apply 需要 proposal_id")?,
        },
        "rollback" => EvolveCommand::Rollback {
            proposal_id: tail.first().cloned().ok_or("rollback 需要 proposal_id")?,
        },
        "ingest-monitoring" | "ingest" => EvolveCommand::IngestMonitoring {
            json: tail.iter().any(|t| t == "--json"),
        },
        "followups" | "followup" => EvolveCommand::Followups {
            json: tail.iter().any(|t| t == "--json"),
        },
        other => return Err(format!("未知 evolve 子命令: {other}")),
    };
    Ok(AdeCommand::Evolve { sub: sub_cmd })
}

fn parse_eval(tokens: &[String]) -> std::result::Result<AdeCommand, String> {
    let Some(sub) = tokens.first().map(String::as_str) else {
        return Err("eval 需要子命令: list|run".into());
    };
    let json = tokens.iter().skip(1).any(|t| t == "--json");
    let sub = match sub {
        "list" => EvalCommand::List { json },
        "run" => EvalCommand::Run { json },
        other => return Err(format!("未知 eval 子命令: {other}")),
    };
    Ok(AdeCommand::Eval { sub })
}

pub async fn run(ctx: &harness_core::AppContext, command: AdeCommand) -> Result<()> {
    let workspace = ctx
        .try_get::<harness_core::Workspace>()
        .ok_or(Error::ServiceMissing("Workspace"))?
        .root()
        .to_path_buf();
    let runtimes = ctx
        .try_get::<dyn AgentRuntimeSet>()
        .ok_or(Error::ServiceMissing("AgentRuntimeSet"))?;
    let store = AdeStore::new(&workspace);
    let orchestrator = AdeOrchestrator::new(workspace.clone(), runtimes);

    match command {
        AdeCommand::Agents { json } => {
            let descriptors = orchestrator.runtimes().descriptors();
            if json {
                print_json(&descriptors)?;
            } else {
                for d in descriptors {
                    println!(
                        "{} [{}] {} 协议={} 版本={} 角色={} {}",
                        d.id,
                        if d.available { "可用" } else { "未发现" },
                        d.display_name,
                        d.protocol.label(),
                        d.version.as_deref().unwrap_or("-"),
                        d.roles
                            .iter()
                            .map(|r| r.label())
                            .collect::<Vec<_>>()
                            .join("/"),
                        d.detail
                    );
                }
            }
        }
        AdeCommand::Start {
            raw,
            auto_answer,
            json,
            permission,
        } => {
            let orchestrator = match permission {
                Some(mode) => {
                    orchestrator.with_permission(AgentPermissionPolicy::with_mode(mode))
                }
                None => orchestrator,
            };
            let mut run = orchestrator.start(&raw, None).await?;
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
                    .await?;
            }
            if json {
                print_json(&run)?;
            } else {
                print_run_summary(&run);
            }
        }
        AdeCommand::Runs { json } => {
            let runs = store.list_runs();
            if json {
                print_json(&runs)?;
            } else if runs.is_empty() {
                println!("暂无 ADE 运行记录");
            } else {
                for run in runs {
                    println!(
                        "{} [{}] {} 任务={}/{} 单元={}",
                        run.run_id,
                        run.status.label(),
                        run.title,
                        run.work_order
                            .tasks
                            .iter()
                            .filter(|t| t.state == TaskState::Done)
                            .count(),
                        run.work_order.tasks.len(),
                        run.delivery.as_ref().map(|d| d.units.len()).unwrap_or(0)
                    );
                }
            }
        }
        AdeCommand::Show { run_id } => {
            let run = store.load_run(&run_id)?;
            print_json(&run)?;
        }
        AdeCommand::Answer {
            run_id,
            defaults,
            pairs,
        } => {
            let run = store.load_run(&run_id)?;
            let mut answers: Vec<(String, String)> = Vec::new();
            if defaults {
                for q in run.requirement.unanswered_questions() {
                    answers.push((
                        q.id.clone(),
                        q.options.first().cloned().unwrap_or_default(),
                    ));
                }
            } else {
                for pair in &pairs {
                    let Some((qid, answer)) = pair.split_once('=') else {
                        return Err(Error::Runtime(format!(
                            "澄清答案格式应为 qid=answer，收到: {pair}"
                        )));
                    };
                    answers.push((qid.to_string(), answer.to_string()));
                }
            }
            if answers.is_empty() {
                return Err(Error::Runtime("没有可提交的澄清答案".into()));
            }
            let updated = orchestrator
                .answer_clarifications(&run_id, &answers, None)
                .await?;
            print_run_summary(&updated);
        }
        AdeCommand::Review {
            run_id,
            unit_id,
            approve,
            note,
        } => {
            let decision = if approve {
                ReviewDecision::Approved {
                    note,
                    decided_ms: harness_runtime::ade::now_ms(),
                }
            } else {
                ReviewDecision::Rejected {
                    reason: if note.trim().is_empty() {
                        "审查驳回".into()
                    } else {
                        note
                    },
                    decided_ms: harness_runtime::ade::now_ms(),
                }
            };
            let run = orchestrator.decide(&run_id, &unit_id, decision, None)?;
            print_run_summary(&run);
        }
        AdeCommand::Rework { run_id, note } => {
            let run = orchestrator.rework(&run_id, &note, None).await?;
            print_run_summary(&run);
        }
        AdeCommand::Evolve { sub } => {
            run_evolve(&workspace, &store, sub).await?;
        }
        AdeCommand::Eval { sub } => {
            run_eval_command(&workspace, sub).await?;
        }
        AdeCommand::Trace {
            run_id,
            task_id,
            limit,
            json,
        } => {
            let mut records = store.read_trace(&run_id);
            if let Some(task) = task_id.as_deref() {
                records.retain(|record| record.task_id.as_deref() == Some(task));
            }
            if limit > 0 && records.len() > limit {
                records = records.split_off(records.len() - limit);
            }
            if json {
                print_json(&records)?;
            } else if records.is_empty() {
                println!("运行 {run_id} 暂无匹配的执行痕迹");
            } else {
                for record in &records {
                    let detail = serde_json::to_string(&record.detail).unwrap_or_default();
                    println!(
                        "#{} [{}] task={} runtime={} {}",
                        record.seq,
                        record.kind,
                        record.task_id.as_deref().unwrap_or("-"),
                        record.runtime_id.as_deref().unwrap_or("-"),
                        detail.chars().take(300).collect::<String>()
                    );
                }
            }
        }
        AdeCommand::Facts { json } => {
            let facts = SharedFactStore::load(&workspace)?;
            if json {
                print_json(&facts)?;
            } else if facts.facts.is_empty() {
                println!("暂无跨运行共享事实");
            } else {
                println!("跨运行共享事实（{} 条）：", facts.facts.len());
                for fact in &facts.facts {
                    println!(
                        "- [{}:{}] {}：{}",
                        fact.source_run,
                        fact.source_task.as_deref().unwrap_or("-"),
                        fact.key,
                        fact.value.chars().take(160).collect::<String>()
                    );
                }
            }
        }
    }
    Ok(())
}

async fn run_eval_command(workspace: &std::path::Path, sub: EvalCommand) -> Result<()> {
    match sub {
        EvalCommand::List { json } => {
            let corpus = load_corpus(workspace)?;
            if json {
                print_json(&corpus)?;
            } else {
                match corpus {
                    Some(corpus) => {
                        println!(
                            "评测语料 v{}（{} 条，启用 {}）：{}",
                            corpus.version,
                            corpus.cases.len(),
                            corpus.enabled_cases().len(),
                            corpus.description
                        );
                        for case in &corpus.cases {
                            println!(
                                "- {} [{}] {} · {}（期望退出码 {}）",
                                case.id,
                                if case.enabled { "启用" } else { "禁用" },
                                case.title,
                                case.command,
                                case.expect_exit_code
                            );
                        }
                    }
                    None => println!("未配置评测语料（.harness/eval/corpus.json）"),
                }
            }
        }
        EvalCommand::Run { json } => {
            let corpus = load_corpus(workspace)?;
            let options = EvalRunOptions::from_env();
            let report = run_corpus(corpus.as_ref(), workspace, &options).await;
            if json {
                print_json(&report)?;
            } else {
                println!("{}", report.summary());
                for case in &report.cases {
                    println!(
                        "- {} [{}] {}（{}ms）{}",
                        case.id,
                        if case.expected_ok { "通过" } else { "失败" },
                        case.title,
                        case.duration_ms,
                        if case.expected_ok || case.output_tail.is_empty() {
                            String::new()
                        } else {
                            format!("：{}", case.output_tail.lines().next().unwrap_or(""))
                        }
                    );
                }
            }
            if !report.ok {
                return Err(Error::Runtime(
                    report
                        .error
                        .unwrap_or_else(|| "评测语料门禁未通过".into()),
                ));
            }
        }
    }
    Ok(())
}

async fn run_evolve(workspace: &std::path::Path, store: &AdeStore, sub: EvolveCommand) -> Result<()> {
    let engine = EvolutionEngine::new(workspace);
    match sub {
        EvolveCommand::List { json } => {
            let proposals = engine.list();
            if json {
                print_json(&proposals)?;
            } else if proposals.is_empty() {
                println!("暂无演进提案");
            } else {
                for p in proposals {
                    println!(
                        "{} [{}] {} target={} risk={} self={} patches={}",
                        p.id,
                        p.stage.label(),
                        p.title,
                        p.target.label(),
                        p.risk.label(),
                        p.self_target,
                        p.patches.len()
                    );
                }
            }
        }
        EvolveCommand::Propose {
            title,
            rationale,
            target,
            risk,
            self_target,
            patch,
        } => {
            let patches = match patch {
                Some((path, _)) => {
                    let content = std::fs::read_to_string(workspace.join(&path)).unwrap_or_default();
                    vec![EvolutionPatchFile { path, content }]
                }
                None => vec![],
            };
            let proposal = engine.propose(
                &title,
                if rationale.trim().is_empty() {
                    &title
                } else {
                    &rationale
                },
                target,
                risk,
                vec![],
                patches,
                self_target,
            )?;
            print_json(&proposal)?;
        }
        EvolveCommand::FromRun { run_id } => {
            let run = store.load_run(&run_id)?;
            let created = engine.propose_from_run(&run)?;
            if created.is_empty() {
                println!("该运行没有新的可提炼提案");
            } else {
                print_json(&created)?;
            }
        }
        EvolveCommand::Validate {
            proposal_id,
            commands,
        } => {
            let proposal = engine
                .validate(&proposal_id, if commands.is_empty() { None } else { Some(&commands) })
                .await?;
            print_json(&proposal)?;
        }
        EvolveCommand::Approve { proposal_id, note } => {
            let proposal = engine.approve(&proposal_id, "cli-operator", &note)?;
            print_json(&proposal)?;
        }
        EvolveCommand::Reject { proposal_id, reason } => {
            let proposal = engine.reject(&proposal_id, &reason)?;
            print_json(&proposal)?;
        }
        EvolveCommand::Apply { proposal_id } => {
            let proposal = engine.apply(&proposal_id)?;
            print_json(&proposal)?;
        }
        EvolveCommand::Rollback { proposal_id } => {
            let proposal = engine.rollback(&proposal_id)?;
            print_json(&proposal)?;
        }
        EvolveCommand::Followups { json } => {
            let updates = engine.evaluate_followups()?;
            let proposals = engine.list();
            let summary = proposals
                .iter()
                .filter(|proposal| proposal.followup.is_some())
                .map(|proposal| {
                    let followup = proposal.followup.as_ref().unwrap();
                    serde_json::json!({
                        "proposal_id": proposal.id,
                        "title": proposal.title,
                        "stage": proposal.stage,
                        "followup": followup,
                    })
                })
                .collect::<Vec<_>>();
            if json {
                print_json(&serde_json::json!({
                    "updates": updates,
                    "proposals": summary,
                }))?;
            } else {
                println!("本次复验更新 {} 条", updates.len());
                for update in &updates {
                    println!(
                        "- {} [{}] {}：{}",
                        update.proposal_id,
                        update.status.label(),
                        update.title,
                        update.summary
                    );
                }
                for item in &summary {
                    if let Some(followup) = item.get("followup") {
                        let status = followup
                            .get("status")
                            .and_then(|value| value.as_str())
                            .unwrap_or("-");
                        let summary_text = followup
                            .get("summary")
                            .and_then(|value| value.as_str())
                            .unwrap_or("");
                        println!(
                            "  · {} [{}] {}：{}",
                            item.get("proposal_id").and_then(|v| v.as_str()).unwrap_or(""),
                            status,
                            item.get("title").and_then(|v| v.as_str()).unwrap_or(""),
                            summary_text
                        );
                    }
                }
            }
        }
        EvolveCommand::IngestMonitoring { json } => {
            let report = engine.ingest_monitoring()?;
            if json {
                print_json(&report)?;
            } else {
                println!(
                    "监控接入：扫描 {} 文件、处理 {}、会话 {}、事故 {}、新增提案 {}",
                    report.scanned_files,
                    report.processed_files,
                    report.sessions.len(),
                    report.incidents,
                    report.created_proposals.len()
                );
                for session in &report.sessions {
                    println!(
                        "- 会话 {}：事件 {}，事故 {}，最大重复 {}，采集溢出 {}，交付证据缺口 {}/{}",
                        session.session_id,
                        session.total_events,
                        session.incidents,
                        session.max_repeat,
                        session.tap_dropped,
                        session.delivery_evidence_gaps,
                        session.delivery_judged
                    );
                }
                for id in &report.created_proposals {
                    println!("  新提案：{id}");
                }
                for skipped in &report.skipped_files {
                    println!("  跳过：{skipped}");
                }
            }
        }
    }
    Ok(())
}

fn print_json<T: Serialize>(value: &T) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

fn print_run_summary(run: &harness_runtime::ade::AdeRun) {
    println!(
        "run {} · {} · {}",
        run.run_id,
        run.status.label(),
        run.title
    );
    if !run.requirement.clarifications.is_empty() && !run.requirement.head_ready() {
        println!("待澄清问题：");
        for q in run.requirement.unanswered_questions() {
            println!("- {}：{}", q.id, q.question);
            println!("  可选：{}", q.options.join(" / "));
        }
    }
    if !run.requirement.expert_reviews.is_empty() {
        println!("专业评审：");
        for review in &run.requirement.expert_reviews {
            println!(
                "- {} [{}] {}",
                review.dimension,
                review.verdict.label(),
                review.note
            );
        }
    }
    if !run.work_order.tasks.is_empty() {
        println!("任务：");
        for task in &run.work_order.tasks {
            println!(
                "- {} {} · {} · {} · {}",
                task.id,
                task.title,
                task.role.label(),
                task.state.label(),
                task.assignee.as_deref().unwrap_or("未分配")
            );
            if let Some(summary) = task.summary.as_deref().or(task.error.as_deref()) {
                println!("  {}", summary.lines().next().unwrap_or(""));
            }
        }
    }
    if let Some(delivery) = &run.delivery {
        println!("审查单元（{}）：", delivery.units.len());
        for unit in &delivery.units {
            let decision = match &unit.decision {
                ReviewDecision::Pending => "待验收".to_string(),
                ReviewDecision::Approved { .. } => "已通过".to_string(),
                ReviewDecision::Rejected { reason, .. } => format!("已驳回：{reason}"),
            };
            println!(
                "- {} [{}·风险{}·{}] {}",
                unit.id,
                unit.kind.label(),
                unit.risk.label(),
                decision,
                unit.title
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(items: &[&str]) -> Vec<String> {
        std::iter::once("aidops-desktop")
            .chain(items.iter().copied())
            .map(String::from)
            .collect()
    }

    #[test]
    fn parses_agents_and_start_with_flags() {
        assert_eq!(
            parse(&args(&["ade", "agents", "--json"])).unwrap(),
            Some(AdeCommand::Agents { json: true })
        );
        let parsed = parse(&args(&[
            "ade",
            "start",
            "## 目标",
            "增加导出",
            "--auto-answer",
        ]))
        .unwrap()
        .unwrap();
        match parsed {
            AdeCommand::Start {
                raw, auto_answer, ..
            } => {
                assert_eq!(raw, "## 目标 增加导出");
                assert!(auto_answer);
            }
            other => panic!("unexpected: {other:?}"),
        }
        match parse(&args(&[
            "ade",
            "start",
            "实现导出",
            "--permission",
            "read_only",
            "--json",
        ]))
        .unwrap()
        .unwrap()
        {
            AdeCommand::Start { raw, permission, json, .. } => {
                assert_eq!(raw, "实现导出");
                assert_eq!(permission, Some(AgentPermissionMode::ReadOnly));
                assert!(json);
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn parses_answer_review_rework() {
        match parse(&args(&["ade", "answer", "run-1", "--defaults"]))
            .unwrap()
            .unwrap()
        {
            AdeCommand::Answer {
                run_id, defaults, ..
            } => {
                assert_eq!(run_id, "run-1");
                assert!(defaults);
            }
            other => panic!("unexpected: {other:?}"),
        }
        match parse(&args(&["ade", "review", "run-1", "unit-001", "reject", "范围过大"]))
            .unwrap()
            .unwrap()
        {
            AdeCommand::Review {
                approve,
                note,
                unit_id,
                ..
            } => {
                assert!(!approve);
                assert_eq!(note, "范围过大");
                assert_eq!(unit_id, "unit-001");
            }
            other => panic!("unexpected: {other:?}"),
        }
        assert!(matches!(
            parse(&args(&["ade", "rework", "run-1", "请缩小范围"]))
                .unwrap()
                .unwrap(),
            AdeCommand::Rework { .. }
        ));
    }

    #[test]
    fn parses_evolve_lifecycle_commands() {
        assert!(matches!(
            parse(&args(&["ade", "evolve", "validate", "evo-1", "--cmd", "cargo test"]))
                .unwrap()
                .unwrap(),
            AdeCommand::Evolve {
                sub: EvolveCommand::Validate { .. }
            }
        ));
        assert!(matches!(
            parse(&args(&["ade", "evolve", "approve", "evo-1", "--note", "lgtm"]))
                .unwrap()
                .unwrap(),
            AdeCommand::Evolve {
                sub: EvolveCommand::Approve { .. }
            }
        ));
        assert!(matches!(
            parse(&args(&["ade", "evolve", "ingest-monitoring", "--json"]))
                .unwrap()
                .unwrap(),
            AdeCommand::Evolve {
                sub: EvolveCommand::IngestMonitoring { json: true }
            }
        ));
        match parse(&args(&[
            "ade", "evolve", "propose", "改进提示词", "--target", "prompt", "--self",
        ]))
        .unwrap()
        .unwrap()
        {
            AdeCommand::Evolve {
                sub: EvolveCommand::Propose {
                    title,
                    target,
                    self_target,
                    ..
                },
            } => {
                assert_eq!(title, "改进提示词");
                assert_eq!(target, EvolutionTarget::Prompt);
                assert!(self_target);
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn parses_eval_commands() {
        assert_eq!(
            parse(&args(&["ade", "eval", "list", "--json"])).unwrap(),
            Some(AdeCommand::Eval {
                sub: EvalCommand::List { json: true }
            })
        );
        assert_eq!(
            parse(&args(&["ade", "eval", "run"])).unwrap(),
            Some(AdeCommand::Eval {
                sub: EvalCommand::Run { json: false }
            })
        );
        assert_eq!(
            parse(&args(&["ade", "facts", "--json"])).unwrap(),
            Some(AdeCommand::Facts { json: true })
        );
        match parse(&args(&["ade", "trace", "run-1", "--task", "t1", "--limit", "50", "--json"]))
            .unwrap()
            .unwrap()
        {
            AdeCommand::Trace {
                run_id,
                task_id,
                limit,
                json,
            } => {
                assert_eq!(run_id, "run-1");
                assert_eq!(task_id.as_deref(), Some("t1"));
                assert_eq!(limit, 50);
                assert!(json);
            }
            other => panic!("unexpected: {other:?}"),
        }
        assert!(matches!(
            parse(&args(&["ade", "evolve", "followups", "--json"]))
                .unwrap()
                .unwrap(),
            AdeCommand::Evolve {
                sub: EvolveCommand::Followups { json: true }
            }
        ));
    }

    #[test]
    fn non_ade_command_returns_none() {
        assert_eq!(parse(&args(&["lh", "status"])).unwrap(), None);
    }
}
