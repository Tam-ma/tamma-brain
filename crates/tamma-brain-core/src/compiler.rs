//! Compiled work-order brief renderer.
//!
//! Templates are parsed **once at pack load** into literal/variable segments.
//! Unknown placeholders are load-time errors, so rendering can never emit raw
//! template syntax. Interpolated client data is sanitised so it cannot inject
//! braces, control characters or zero-width payloads either.
//!
//! The rendered brief contains only the current stage's instructions and the
//! issue-specific context — never other stages, transitions, or thresholds.

use std::fmt::Write as _;

use tamma_brain_protocol::{ReceiptStatus, Role, StepReceipt};

use crate::{
    token::CompactIssue,
    util::{sanitize_line, sanitize_text},
};

/// Variables a stage template may reference.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Var {
    IssueTitle,
    IssueSummary,
    IssueLabels,
    IssueLanguage,
    PriorStatus,
    PriorSummary,
    Attempt,
    MaxAttempts,
    UserDecisions,
}

impl Var {
    /// Every variable and the name a template writes it as. The flow catalog
    /// exports this table, so it is the single list of template inputs.
    pub const ALL: &'static [(&'static str, Var)] = &[
        ("issue.title", Var::IssueTitle),
        ("issue.summary", Var::IssueSummary),
        ("issue.labels", Var::IssueLabels),
        ("issue.language", Var::IssueLanguage),
        ("prior.status", Var::PriorStatus),
        ("prior.summary", Var::PriorSummary),
        ("attempt", Var::Attempt),
        ("max_attempts", Var::MaxAttempts),
        ("user.decisions", Var::UserDecisions),
    ];

    fn parse(name: &str) -> Option<Self> {
        Self::ALL.iter().find(|(n, _)| *n == name).map(|(_, v)| *v)
    }

    /// One-line description for the flow catalog. Exhaustive, so a new
    /// variable cannot ship without one.
    pub const fn describe(self) -> &'static str {
        match self {
            Var::IssueTitle => "The issue's title, one line.",
            Var::IssueSummary => "The issue's description (or \"(no description provided)\").",
            Var::IssueLabels => "The issue's labels, comma separated (or \"none\").",
            Var::IssueLanguage => "The repository's primary language (or \"unspecified\").",
            Var::PriorStatus => "Status of the previous attempt at this stage.",
            Var::PriorSummary => "What the previous step reported.",
            Var::Attempt => "1-based attempt number at this stage.",
            Var::MaxAttempts => "Attempts this stage allows (or \"unlimited\").",
            Var::UserDecisions => "Answers the person gave at earlier waits.",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Segment {
    Lit(String),
    Var(Var),
}

/// A pre-parsed template.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Template {
    segments: Vec<Segment>,
}

impl Template {
    /// Parse `{{ var }}` placeholders. Errors on unknown variables, unbalanced
    /// braces or empty templates.
    pub fn parse(src: &str) -> Result<Self, String> {
        let mut segments = Vec::new();
        let mut rest = src;
        while let Some(start) = rest.find("{{") {
            let (lit, after) = rest.split_at(start);
            if lit.contains("}}") {
                return Err("unbalanced '}}' in template".into());
            }
            if !lit.is_empty() {
                segments.push(Segment::Lit(lit.to_string()));
            }
            let after = &after[2..];
            let end = after.find("}}").ok_or("unclosed '{{' in template")?;
            let name = after[..end].trim();
            let var =
                Var::parse(name).ok_or_else(|| format!("unknown template variable '{name}'"))?;
            segments.push(Segment::Var(var));
            rest = &after[end + 2..];
        }
        if rest.contains("}}") {
            return Err("unbalanced '}}' in template".into());
        }
        if !rest.is_empty() {
            segments.push(Segment::Lit(rest.to_string()));
        }
        if segments.is_empty() {
            return Err("empty template".into());
        }
        Ok(Self { segments })
    }

    pub fn uses(&self, v: Var) -> bool {
        self.segments.contains(&Segment::Var(v))
    }

    fn render_into(&self, out: &mut String, ctx: &BriefContext<'_>) {
        for seg in &self.segments {
            match seg {
                Segment::Lit(s) => out.push_str(s),
                Segment::Var(v) => ctx.write_var(out, *v),
            }
        }
    }
}

/// Inputs for compiling one brief.
pub struct BriefContext<'a> {
    pub issue: &'a CompactIssue,
    pub prior: Option<&'a StepReceipt>,
    /// Absent-check names both announced by the prior step and accepted on its receipt.
    pub prior_checks_absent: &'a [tamma_brain_protocol::AbsentCheck],
    /// 1-based attempt number for this stage.
    pub attempt: u8,
    pub max_attempts: u8,
    pub user_decisions: &'a [String],
}

impl BriefContext<'_> {
    fn write_var(&self, out: &mut String, v: Var) {
        match v {
            Var::IssueTitle => out.push_str(&sanitize_line(&self.issue.title, 256)),
            Var::IssueSummary => {
                let s = sanitize_text(&self.issue.summary, 4_000);
                if s.trim().is_empty() {
                    out.push_str("(no description provided)");
                } else {
                    out.push_str(s.trim());
                }
            }
            Var::IssueLabels => {
                if self.issue.labels.is_empty() {
                    out.push_str("none");
                } else {
                    let labels: Vec<String> = self
                        .issue
                        .labels
                        .iter()
                        .map(|l| sanitize_line(l, 64))
                        .collect();
                    out.push_str(&labels.join(", "));
                }
            }
            Var::IssueLanguage => out.push_str(
                &self
                    .issue
                    .language
                    .as_deref()
                    .map(|l| sanitize_line(l, 32))
                    .unwrap_or_else(|| "unspecified".into()),
            ),
            Var::PriorStatus => out.push_str(match self.prior.map(|p| p.status) {
                None => "none (first step)",
                Some(ReceiptStatus::Succeeded) => "succeeded",
                Some(ReceiptStatus::Failed) => "failed",
                Some(ReceiptStatus::NeedsRevision) => "needs revision",
                Some(ReceiptStatus::Blocked) => "blocked",
            }),
            Var::PriorSummary => write_prior_summary(out, self.prior, self.prior_checks_absent),
            Var::Attempt => {
                let _ = write!(out, "{}", self.attempt);
            }
            Var::MaxAttempts => {
                if self.max_attempts == 0 {
                    out.push_str("unlimited");
                } else {
                    let _ = write!(out, "{}", self.max_attempts);
                }
            }
            Var::UserDecisions => write_ledger(out, self.user_decisions, "(none)"),
        }
    }
}

fn write_ledger(out: &mut String, items: &[String], empty: &str) {
    if items.is_empty() {
        out.push_str(empty);
        return;
    }
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        let s = sanitize_line(item, 400);
        let _ = write!(out, "- {s}");
    }
}

fn flag(v: Option<bool>) -> &'static str {
    match v {
        Some(true) => "passed",
        Some(false) => "failed",
        None => "not reported",
    }
}

fn write_prior_summary(
    out: &mut String,
    prior: Option<&StepReceipt>,
    prior_checks_absent: &[tamma_brain_protocol::AbsentCheck],
) {
    let Some(p) = prior else {
        out.push_str("No prior step output.");
        return;
    };
    let named_absent = prior_checks_absent.contains(&tamma_brain_protocol::AbsentCheck::Lint);
    let contradictory = named_absent && p.lint_passed == Some(true);
    let lint_label = match p.lint_passed {
        _ if contradictory => "contradictory (reported both passed and absent)",
        None if named_absent => "absent",
        passed => flag(passed),
    };
    let _ = write!(out, "Tests {}, lint {}.", flag(p.tests_passed), lint_label);
    let note = tamma_brain_protocol::checks_absent_review_note(prior_checks_absent);
    if let Some(note) = note.filter(|_| !contradictory) {
        let _ = write!(out, " {note}");
    }
    if let Some(approved) = p.review_approved {
        out.push_str(if approved {
            " Review approved."
        } else {
            " Review requested changes."
        });
    }
    let mut budget = 1_200usize;
    for d in &p.documents {
        if budget == 0 {
            break;
        }
        let s = sanitize_line(&d.summary, budget.min(600));
        if s.is_empty() {
            continue;
        }
        budget = budget.saturating_sub(s.chars().count());
        let _ = write!(out, "\n- {:?}: {}", d.kind, s);
    }
    if !p.child_summaries.is_empty() {
        let done = p
            .child_summaries
            .iter()
            .filter(|c| c.outcome == tamma_brain_protocol::ChildOutcome::Completed)
            .count();
        let _ = write!(
            out,
            "\n- Child runs: {done} of {} completed.",
            p.child_summaries.len()
        );
    }
    if let Some(n) = p.notes.as_deref() {
        let s = sanitize_line(n, 400);
        if !s.is_empty() {
            let _ = write!(out, "\n- Notes: {s}");
        }
    }
}

fn role_label(r: Role) -> &'static str {
    match r {
        Role::Orchestrator => "Orchestrator",
        Role::ProductOwner => "Product Owner",
        Role::Developer => "Developer",
        Role::Devops => "DevOps",
        Role::Sre => "SRE",
        Role::Tester => "Tester",
        Role::Architect => "Architect",
        Role::Reviewer => "Reviewer",
        Role::Pentester => "Pentester",
        Role::TechWriter => "Tech Writer",
        Role::UxDesigner => "UX Designer",
        Role::Researcher => "Researcher",
        Role::Dba => "DBA",
        Role::ScrumMaster => "Scrum Master",
        Role::Support => "Support",
        Role::Planner => "Planner",
        Role::Implementer => "Implementer",
        Role::Repairer => "Repairer",
    }
}

/// Render the issue-specific part of a work order (watermarked working
/// agreements are appended by the engine).
pub fn compile_brief(
    stage_title: &str,
    role: Role,
    template: &Template,
    acceptance_checks: &[String],
    ctx: &BriefContext<'_>,
) -> String {
    let mut out = String::with_capacity(1024 + ctx.issue.summary.len());
    if ctx.max_attempts == 0 {
        let _ = write!(
            out,
            "# Work order: {}\n\nRole: {} · Attempt {}\nIssue: {}\n\n",
            stage_title,
            role_label(role),
            ctx.attempt,
            sanitize_line(&ctx.issue.title, 256)
        );
    } else {
        let _ = write!(
            out,
            "# Work order: {}\n\nRole: {} · Attempt {} of {}\nIssue: {}\n\n",
            stage_title,
            role_label(role),
            ctx.attempt,
            ctx.max_attempts,
            sanitize_line(&ctx.issue.title, 256)
        );
    }
    template.render_into(&mut out, ctx);
    if !out.ends_with('\n') {
        out.push('\n');
    }
    if !ctx.user_decisions.is_empty() && !template.uses(Var::UserDecisions) {
        out.push_str("\n## Human guidance\n\n");
        write_ledger(&mut out, ctx.user_decisions, "(none)");
        out.push('\n');
    }
    if !acceptance_checks.is_empty() {
        out.push_str("\n## Acceptance checks\n\n");
        for c in acceptance_checks {
            out.push_str("- ");
            out.push_str(c);
            out.push('\n');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn issue() -> CompactIssue {
        CompactIssue {
            title: "Crash on {{issue.summary}} save".into(),
            summary: "Saving a file with emoji crashes.".into(),
            labels: vec!["bug".into(), "p1".into()],
            language: Some("rust".into()),
        }
    }

    #[test]
    fn parse_rejects_unknown_and_unbalanced() {
        assert!(Template::parse("hi {{nope}}").is_err());
        assert!(Template::parse("hi {{issue.title").is_err());
        assert!(Template::parse("hi }} there").is_err());
        assert!(Template::parse("").is_err());
        assert!(Template::parse("ok {{ issue.title }}").is_ok());
    }

    #[test]
    fn render_never_emits_template_syntax() {
        let t = Template::parse("Fix: {{issue.title}}\n{{issue.summary}}\nLabels: {{issue.labels}}\nPrior: {{prior.summary}}")
            .expect("parse");
        let i = issue();
        let ctx = BriefContext {
            issue: &i,
            prior: None,
            prior_checks_absent: &[],
            attempt: 1,
            max_attempts: 3,
            user_decisions: &[],
        };
        let out = compile_brief(
            "Implement",
            Role::Implementer,
            &t,
            &["Tests pass".into()],
            &ctx,
        );
        assert!(!out.contains("{{") && !out.contains("}}"));
        assert!(out.contains("Saving a file with emoji crashes."));
        assert!(out.contains("bug, p1"));
        assert!(out.contains("Attempt 1 of 3"));
    }
}
