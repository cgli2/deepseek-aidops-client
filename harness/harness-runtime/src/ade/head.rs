//! ADE「头」：需求规划澄清、专业评审与用户经验技能绑定。
//!
//! 全部规则确定性可解释，不依赖模型自述；头部结论直接落盘为 [`Requirement`]。

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use super::models::*;

/// 从原始输入建立需求草稿：解析目标、约束、非目标、验收标准，并生成待澄清问题。
pub fn create_requirement(raw: &str, workspace: &Path) -> Requirement {
    let raw = raw.trim();
    let title = derive_title(raw);
    let mut goals = extract_section(raw, &["目标", "需求", "goal", "objective"]);
    if goals.is_empty() {
        let fallback = raw
            .lines()
            .map(|l| l.trim().trim_start_matches(['-', '*', '•']).trim())
            .find(|l| !l.is_empty())
            .unwrap_or("未命名需求");
        goals.push(truncate(fallback, 200));
    }
    let non_goals = extract_section(raw, &["非目标", "不做", "不在范围", "non-goal", "out of scope"]);
    let mut constraints = extract_section(raw, &["约束", "限制", "边界", "constraint"]);
    for line in raw.lines() {
        let cleaned = line.trim().trim_start_matches(['-', '*', '•']).trim();
        let lower = cleaned.to_lowercase();
        if ["禁止", "不要", "不得", "必须", "禁止修改", "do not", "must not"]
            .iter()
            .any(|kw| cleaned.contains(kw) || lower.contains(kw))
            && !constraints.iter().any(|c| c == cleaned)
            && cleaned.chars().count() <= 200
        {
            constraints.push(cleaned.to_string());
        }
    }
    let (acceptance, explicit_acceptance) = extract_acceptance(raw);
    let clarifications = build_clarifications(raw, &acceptance, &constraints, explicit_acceptance);
    let mut requirement = Requirement {
        id: format!("req-{:x}", now_ms()),
        title,
        raw: raw.to_string(),
        goals,
        non_goals,
        constraints,
        acceptance,
        clarifications,
        expert_reviews: Vec::new(),
        skills: Vec::new(),
        status: RunStatus::NeedsClarification,
    };
    bind_skills(&mut requirement, workspace);
    evaluate_review(&mut requirement);
    refresh_status(&mut requirement);
    requirement
}

pub fn refresh_status(requirement: &mut Requirement) {
    requirement.status = if requirement.head_ready() {
        RunStatus::ReadyForImplementation
    } else {
        RunStatus::NeedsClarification
    };
}

pub fn answer_clarification(requirement: &mut Requirement, question_id: &str, answer: &str) -> bool {
    let Some(question) = requirement
        .clarifications
        .iter_mut()
        .find(|q| q.id == question_id)
    else {
        return false;
    };
    question.answer = Some(answer.trim().to_string());
    refresh_status(requirement);
    true
}

pub fn answer_all_with_defaults(requirement: &mut Requirement) -> usize {
    let mut answered = 0;
    for question in &mut requirement.clarifications {
        if !question.is_answered() {
            if let Some(default) = question.options.first() {
                question.answer = Some(default.clone());
                answered += 1;
            }
        }
    }
    refresh_status(requirement);
    answered
}

/// 重新绑定技能并评审（澄清答案变化后调用）。
pub fn re_evaluate(requirement: &mut Requirement, workspace: &Path) {
    bind_skills(requirement, workspace);
    evaluate_review(requirement);
    refresh_status(requirement);
}

fn derive_title(raw: &str) -> String {
    let mut lines = raw.lines().map(str::trim).filter(|l| !l.is_empty());
    let mut first = lines.next().unwrap_or("未命名需求");
    // 跳过纯章节标题（如 `## 目标` / `目标：`），取第一条真实内容作为标题。
    while (first.starts_with('#') || first.ends_with('：') || first.ends_with(':'))
        && first.chars().count() <= 40
    {
        match lines.next() {
            Some(next) => first = next,
            None => break,
        }
    }
    let cleaned = first.trim_start_matches(['#', '-', '*', '•']).trim();
    truncate(cleaned, 60)
}

fn extract_section(raw: &str, headers: &[&str]) -> Vec<String> {
    let mut out = Vec::new();
    let mut in_section = false;
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            if in_section && !out.is_empty() {
                in_section = false;
            }
            continue;
        }
        let heading = trimmed
            .trim_start_matches(['#', '-', '*', '•', ' '])
            .trim_end_matches([':', '：'])
            .to_lowercase();
        let is_header = headers.iter().any(|h| {
            let h = h.to_lowercase();
            heading == h || heading.ends_with(&h) && heading.chars().count() <= h.chars().count() + 3
        });
        if is_header {
            in_section = true;
            continue;
        }
        let looks_like_heading = (trimmed.starts_with('#')
            || trimmed.ends_with('：')
            || trimmed.ends_with(':'))
            && trimmed.chars().count() <= 30;
        if looks_like_heading {
            // 遇到未匹配的其他章节标题时结束当前章节，避免把下一节内容混入。
            in_section = false;
            continue;
        }
        if in_section {
            let cleaned = trimmed.trim_start_matches(['-', '*', '•']).trim();
            if !cleaned.is_empty() {
                out.push(truncate(cleaned, 240));
            }
        }
    }
    out
}

fn extract_acceptance(raw: &str) -> (Vec<AcceptanceCriterion>, bool) {
    let mut items = extract_section(
        raw,
        &["验收标准", "验收", "完成标准", "检查项", "acceptance", "done criteria"],
    );
    let mut explicit = !items.is_empty();
    if items.is_empty() {
        for line in raw.lines() {
            let cleaned = line.trim().trim_start_matches(['-', '*', '•']).trim();
            if (cleaned.contains("验收") || cleaned.to_lowercase().contains("acceptance"))
                && cleaned.chars().count() <= 200
                && !cleaned.ends_with('：')
                && !cleaned.ends_with(':')
            {
                items.push(truncate(cleaned, 240));
                explicit = true;
            }
        }
    }
    items.dedup();
    if items.is_empty() {
        items = vec![
            "改动在当前工作区可构建/运行，且相关验证命令通过".into(),
            "改动范围与需求目标一致，未破坏现有行为".into(),
            "交付物可按最小审查单元人工验收并回溯执行痕迹".into(),
        ];
    }
    let criteria = items
        .into_iter()
        .enumerate()
        .map(|(idx, text)| AcceptanceCriterion {
            id: format!("ac-{}", idx + 1),
            text,
            verified: false,
            evidence: Vec::new(),
        })
        .collect();
    (criteria, explicit)
}

fn build_clarifications(
    raw: &str,
    _acceptance: &[AcceptanceCriterion],
    constraints: &[String],
    explicit_acceptance: bool,
) -> Vec<ClarificationQuestion> {
    let mut questions = Vec::new();
    if raw.chars().count() < 15 {
        questions.push(ClarificationQuestion {
            id: format!("q-{}", questions.len() + 1),
            question: "需求描述较简短，请补充目标、涉及模块与触发场景。".into(),
            why: "避免目标不清导致 Agent 自行扩大范围".into(),
            options: vec![
                "按当前描述最小化实现，不改动无关模块".into(),
                "我会补充更详细的目标与范围".into(),
            ],
            answer: None,
        });
    }
    if !explicit_acceptance {
        questions.push(ClarificationQuestion {
            id: format!("q-{}", questions.len() + 1),
            question: "原需求未给出明确验收标准，是否采用系统建议的验收标准？".into(),
            why: "验收标准是尾部审查单元与质量门禁的唯一口径".into(),
            options: vec![
                "采用建议验收标准".into(),
                "我要补充自定义验收标准".into(),
            ],
            answer: None,
        });
    }
    if constraints.is_empty() {
        questions.push(ClarificationQuestion {
            id: format!("q-{}", questions.len() + 1),
            question: "是否需要限定不改动的范围/模块？".into(),
            why: "外部 Agent 默认拥有工作区写权限，限定边界可降低误改风险".into(),
            options: vec![
                "仅改动需求直接相关模块".into(),
                "允许为了通过验证做必要的配套改动".into(),
            ],
            answer: None,
        });
    }
    questions.truncate(3);
    questions
}

/// 评审：五个维度、确定性结论，明确区分通过 / 风险 / 阻断。
pub fn evaluate_review(requirement: &mut Requirement) {
    let mut reviews = Vec::new();
    let (verdict, note) = if requirement.goals.is_empty() || requirement.raw.chars().count() < 4 {
        (ReviewVerdict::Block, "缺少可执行的目标描述".to_string())
    } else {
        (
            ReviewVerdict::Pass,
            format!("目标明确（{} 条）", requirement.goals.len()),
        )
    };
    reviews.push(ExpertReviewNote {
        dimension: "需求完整性".into(),
        verdict,
        note,
    });

    let acceptance_verdict = if requirement.acceptance.len() >= 2 {
        ReviewVerdict::Pass
    } else if requirement.acceptance.len() == 1 {
        ReviewVerdict::Concern
    } else {
        ReviewVerdict::Block
    };
    reviews.push(ExpertReviewNote {
        dimension: "验收可测性".into(),
        verdict: acceptance_verdict,
        note: format!(
            "共 {} 条验收标准；{}",
            requirement.acceptance.len(),
            if acceptance_verdict == ReviewVerdict::Pass {
                "覆盖功能、验证与审查"
            } else {
                "建议补充为可观察、可执行的条目"
            }
        ),
    });

    let boundary_ok = !requirement.constraints.is_empty() || !requirement.non_goals.is_empty();
    reviews.push(ExpertReviewNote {
        dimension: "风险与边界".into(),
        verdict: if boundary_ok {
            ReviewVerdict::Pass
        } else {
            ReviewVerdict::Concern
        },
        note: if boundary_ok {
            format!(
                "已声明 {} 条约束 / {} 条非目标",
                requirement.constraints.len(),
                requirement.non_goals.len()
            )
        } else {
            "未声明不改动范围，执行时默认限定为需求直接相关模块".into()
        },
    });

    reviews.push(ExpertReviewNote {
        dimension: "技能匹配".into(),
        verdict: if requirement.skills.is_empty() {
            ReviewVerdict::Concern
        } else {
            ReviewVerdict::Pass
        },
        note: if requirement.skills.is_empty() {
            "未命中用户经验技能，将按通用交付规范执行".into()
        } else {
            format!(
                "已绑定 {} 个技能：{}",
                requirement.skills.len(),
                requirement
                    .skills
                    .iter()
                    .map(|s| s.name.as_str())
                    .collect::<Vec<_>>()
                    .join("、")
            )
        },
    });

    let unanswered = requirement.unanswered_questions().len();
    reviews.push(ExpertReviewNote {
        dimension: "执行可行性".into(),
        verdict: if unanswered > 0 {
            ReviewVerdict::Concern
        } else {
            ReviewVerdict::Pass
        },
        note: if unanswered > 0 {
            format!("仍有 {unanswered} 个待澄清问题，回答后方可进入实施")
        } else {
            "需求已收敛，可委派外部 Agent 实施".into()
        },
    });
    requirement.expert_reviews = reviews;
}

/// 扫描用户经验技能库并绑定与需求相关的技能。
///
/// 支持三类来源（只读）：
/// - `extensions/skill-packs/**/SKILL.md`（内置技能包）；
/// - `.harness-memory/skills/**/SKILL.md` 与 `*.json`（记忆技能库）；
/// - `.harness/experience-templates/*.md`（用户个人经验模板）。
pub fn bind_skills(requirement: &mut Requirement, workspace: &Path) {
    let skills = collect_skill_files(workspace);
    let requirement_tokens = tokenize(&format!("{} {}", requirement.goals.join(" "), requirement.raw));
    let mut scored: Vec<(i32, SkillBinding)> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for (path, source_kind) in skills {
        let Ok(content) = fs::read_to_string(&path) else {
            continue;
        };
        let (skill_id, name, body, description) = describe_skill(&path, &content, source_kind);
        if skill_id.is_empty() || !seen.insert(skill_id.clone()) {
            continue;
        }
        let mut skill_tokens = tokenize(&format!(
            "{skill_id} {name} {description} {}",
            truncate(&body, 3000)
        ));
        if requirement_tokens.is_empty() {
            continue;
        }
        let overlap: i32 = requirement_tokens
            .intersection(&skill_tokens)
            .count()
            .min(20) as i32;
        skill_tokens.clear();
        let baseline = skill_id == "ade-delivery-experience";
        if overlap == 0 && !baseline {
            continue;
        }
        let score = overlap + if baseline { 6 } else { 0 };
        let reason = if baseline {
            "基线交付经验模板（头尾管控/验证证据/机制门禁）".to_string()
        } else {
            format!("与需求关键词重合 {overlap} 项")
        };
        scored.push((
            score,
            SkillBinding {
                skill_id,
                name,
                source_path: path.to_string_lossy().to_string(),
                reason,
                excerpt: truncate(body.trim(), 1400),
            },
        ));
    }
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.skill_id.cmp(&b.1.skill_id)));
    requirement.skills = scored.into_iter().take(5).map(|(_, binding)| binding).collect();
}

#[derive(Clone, Copy)]
enum SkillSource {
    Markdown,
    Json,
}

fn collect_skill_files(workspace: &Path) -> Vec<(PathBuf, SkillSource)> {
    let mut files = Vec::new();
    let roots = [
        workspace.join("extensions").join("skill-packs"),
        workspace.join(".harness-memory").join("skills"),
        workspace.join("harness").join("extensions").join("skill-packs"),
    ];
    for root in roots {
        walk_skills(&root, &mut files);
    }
    // 用户经验模板目录：允许任意 `<name>.md` 作为技能来源（自我迭代固化经验直接落这里）。
    let experience_dir = workspace.join(".harness").join("experience-templates");
    if let Ok(entries) = fs::read_dir(&experience_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file()
                && path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
            {
                files.push((path, SkillSource::Markdown));
            }
        }
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));
    files
}

fn walk_skills(dir: &Path, out: &mut Vec<(PathBuf, SkillSource)>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if path.file_name().and_then(|n| n.to_str()) == Some("node_modules") {
                continue;
            }
            walk_skills(&path, out);
            continue;
        }
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        if name.eq_ignore_ascii_case("SKILL.md") {
            out.push((path, SkillSource::Markdown));
        } else if path.extension().and_then(|e| e.to_str()) == Some("json") {
            out.push((path, SkillSource::Json));
        }
    }
}

fn describe_skill(path: &Path, content: &str, source: SkillSource) -> (String, String, String, String) {
    match source {
        SkillSource::Json => {
            let value: serde_json::Value = serde_json::from_str(content).unwrap_or_default();
            let id = value
                .get("id")
                .and_then(|v| v.as_str())
                .map(ToString::to_string)
                .unwrap_or_else(|| {
                    path.file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or_default()
                        .to_string()
                });
            let name = value
                .get("name")
                .and_then(|v| v.as_str())
                .map(ToString::to_string)
                .unwrap_or_else(|| id.clone());
            let mut body = String::new();
            if let Some(boundary) = value.get("trigger_boundary").and_then(|v| v.as_str()) {
                body.push_str(&format!("适用边界：{boundary}\n"));
            }
            for field in ["steps", "verification_rules"] {
                if let Some(items) = value.get(field).and_then(|v| v.as_array()) {
                    body.push_str(&format!("{field}:\n"));
                    for item in items {
                        if let Some(text) = item.as_str() {
                            body.push_str(&format!("- {text}\n"));
                        }
                    }
                }
            }
            let description = value
                .get("trigger_boundary")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            (id, name, body, description)
        }
        SkillSource::Markdown => {
            let mut name = path
                .parent()
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str())
                .unwrap_or_default()
                .to_string();
            let mut description = String::new();
            let mut body = String::new();
            let mut in_frontmatter = false;
            let mut frontmatter_done = false;
            for (idx, line) in content.lines().enumerate() {
                if idx == 0 && line.trim() == "---" {
                    in_frontmatter = true;
                    continue;
                }
                if in_frontmatter {
                    if line.trim() == "---" {
                        in_frontmatter = false;
                        frontmatter_done = true;
                        continue;
                    }
                    if let Some(rest) = line.strip_prefix("name:") {
                        let value = rest.trim().trim_matches('"').to_string();
                        if !value.is_empty() {
                            name = value;
                        }
                    } else if let Some(rest) = line.strip_prefix("description:") {
                        description = rest.trim().trim_matches('"').to_string();
                    }
                    continue;
                }
                if frontmatter_done || idx > 0 || !in_frontmatter {
                    body.push_str(line);
                    body.push('\n');
                }
            }
            if description.is_empty() {
                description = body
                    .lines()
                    .map(str::trim)
                    .find(|l| !l.is_empty() && !l.starts_with('#'))
                    .unwrap_or_default()
                    .to_string();
            }
            let id = slugify(&name);
            (id, name, body, description)
        }
    }
}

fn slugify(text: &str) -> String {
    let mut out = String::new();
    for ch in text.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else if ch.is_whitespace() || ch == '_' || ch == '-' {
            if !out.ends_with('-') && !out.is_empty() {
                out.push('-');
            }
        }
    }
    out.trim_matches('-').to_string()
}

pub(crate) fn tokenize(text: &str) -> HashSet<String> {
    let lower = text.to_lowercase();
    let mut tokens = HashSet::new();
    let mut ascii_word = String::new();
    let mut cjk_run: Vec<char> = Vec::new();
    let flush_ascii = |word: &mut String, tokens: &mut HashSet<String>| {
        if word.chars().count() >= 3 {
            tokens.insert(word.clone());
        }
        word.clear();
    };
    let flush_cjk = |run: &mut Vec<char>, tokens: &mut HashSet<String>| {
        if run.len() >= 2 {
            for pair in run.windows(2) {
                let token: String = pair.iter().collect();
                tokens.insert(token);
            }
        }
        run.clear();
    };
    for ch in lower.chars() {
        if ch.is_ascii_alphanumeric() {
            flush_cjk(&mut cjk_run, &mut tokens);
            ascii_word.push(ch);
        } else if ('\u{4e00}'..='\u{9fff}').contains(&ch) {
            flush_ascii(&mut ascii_word, &mut tokens);
            cjk_run.push(ch);
        } else {
            flush_ascii(&mut ascii_word, &mut tokens);
            flush_cjk(&mut cjk_run, &mut tokens);
        }
    }
    flush_ascii(&mut ascii_word, &mut tokens);
    flush_cjk(&mut cjk_run, &mut tokens);
    tokens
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn head_extracts_acceptance_and_questions_when_missing() {
        let raw = "给登录页增加记住密码功能，需要兼容现有表单";
        let req = create_requirement(raw, Path::new("."));
        assert!(req.goals.iter().any(|g| g.contains("记住密码")));
        assert!(!req.acceptance.is_empty());
        assert!(req
            .clarifications
            .iter()
            .any(|q| q.question.contains("验收标准")));
        assert_eq!(req.status, RunStatus::NeedsClarification);
        assert!(!req.head_ready());
    }

    #[test]
    fn answering_defaults_unlocks_head_when_review_passes() {
        let workspace = std::env::temp_dir();
        let raw = "## 目标\n为设置页增加导出配置按钮\n## 验收标准\n- 点击按钮可下载配置文件\n- 导出文件保留现有配置项\n## 约束\n- 不要修改无关页面";
        let mut req = create_requirement(raw, &workspace);
        assert!(req.goals.iter().any(|g| g.contains("导出配置")));
        assert_eq!(req.acceptance.len(), 2);
        assert!(req.constraints.iter().any(|c| c.contains("不要修改无关页面")));
        // 未声明问题不多于 1（验收与约束齐全，仅技能匹配可能为 Concern，不阻断）
        let answered = answer_all_with_defaults(&mut req);
        assert!(answered <= 1);
        assert!(req.head_ready(), "reviews={:?} q={:?}", req.expert_reviews, req.clarifications);
        assert_eq!(req.status, RunStatus::ReadyForImplementation);
    }

    #[test]
    fn review_blocks_without_goal() {
        let mut req = create_requirement("", Path::new("."));
        answer_all_with_defaults(&mut req);
        assert!(req.review_blocked());
        assert!(!req.head_ready());
    }

    #[test]
    fn baseline_experience_template_binds_from_repo_skill_packs() {
        let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(|p| p.parent())
            .expect("repo root");
        let req = create_requirement(
            "## 目标\n重构 ADE 多 Agent 协作与交付流程\n## 验收标准\n- 任务可回溯\n- 过程有验证证据\n## 约束\n- 不要修改无关模块",
            repo_root,
        );
        assert!(
            req.skills
                .iter()
                .any(|s| s.skill_id == "ade-delivery-experience"),
            "baseline skill not bound: {:?}",
            req.skills.iter().map(|s| &s.skill_id).collect::<Vec<_>>()
        );
    }

    #[test]
    fn skill_binding_reads_workspace_skill_packs() {
        let dir = tempfile::tempdir().unwrap();
        let skill_dir = dir.path().join("extensions/skill-packs/demo");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: demo-skill\ndescription: 处理数据库迁移的检查清单\n---\n\n# Demo\n先备份再执行迁移\n",
        )
        .unwrap();
        let req = create_requirement(
            "## 目标\n编写数据库迁移脚本\n## 验收标准\n- 迁移可回滚\n- 数据不丢失\n## 约束\n- 禁止直接删除旧表",
            dir.path(),
        );
        assert!(req
            .skills
            .iter()
            .any(|s| s.skill_id == "demo-skill" && s.excerpt.contains("先备份")));
    }
}
