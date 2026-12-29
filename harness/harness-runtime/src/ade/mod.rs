//! ADE（Agentic Development Environment）：头尾人控、中间多 Agent 委托的实施闭环。
//!
//! - `head`：需求规划澄清 / 专业评审 / 用户经验技能绑定；
//! - `orchestrator`：把工作单派发给外部 Agent（Codex / Claude Code / Qoder / WorkBuddy / OpenCode），
//!   共享上下文、监督重试、留痕；
//! - `delivery`：收敛为最小化可视审查单元，供人类验收；
//! - `evolution`：从真实运行证据生成改进提案，沙箱验证 + 人工批准后应用并支持回滚。

pub mod agent_config;
pub mod context;
pub mod delivery;
pub mod eval;
pub mod evolution;
pub mod head;
pub mod isolation;
pub mod mcp;
pub mod models;
pub mod orchestrator;
pub mod store;

pub use delivery::{build_delivery, decide_unit};
pub use agent_config::{
    agents_config_path, load_entries, remove_entry, save_entries, set_enabled, upsert_entry,
    AgentConfigEntry, AGENTS_CONFIG_REL,
};
pub use context::{
    record_shared_fact, render_task_context, ContextBudget, SharedFactStore, SHARED_FACTS_REL,
};
pub use mcp::{load_config as load_mcp_config, load_mcp_resources, McpConfig, McpServerConfig};
pub use eval::{
    corpus_path, load_corpus, run_corpus, run_corpus_in_workspace, save_corpus, EvalCase, EvalCaseResult,
    EvalCorpus, EvalReport, EvalRunOptions, EVAL_CORPUS_REL,
};
pub use isolation::{
    cleanup_worktree, create_worktree, git_available, head_commit, is_git_workspace,
    run_merge_gate, tracked_clean, ContractGateReport, GateCommandOutcome, GateIssue,
    IsolatedWorktree, MergeGateReport, MergePatch, WorktreeChange,
};
pub use evolution::{
    EvolutionConfig, EvolutionEngine, EvolutionFollowUp, EvolutionPatchFile, EvolutionProposal,
    EvolutionRisk, EvolutionStage, EvolutionTarget, FollowUpObservation, FollowUpStatus,
    FollowUpUpdate, MonitoringBaseline, MonitoringIngestReport, SandboxReport,
    SessionMonitoringMetrics,
};
pub use head::{
    answer_all_with_defaults, answer_clarification, create_requirement, evaluate_review,
    re_evaluate,
};
pub use models::*;
pub use orchestrator::AdeOrchestrator;
pub use store::AdeStore;
