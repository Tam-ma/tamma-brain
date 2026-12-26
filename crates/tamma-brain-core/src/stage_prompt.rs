//! Stage prompts (engine 6): the texts a stage's step runs with, from the
//! flow store's `prompts`, and how a step's `prompt.parts` are made of them.
//!
//! A stage names `{role, action}`. Its step carries, in order, the role's own
//! text (`<role>/_system`), the action's text (`<role>/<action>`), and the
//! stage's compiled brief. Placeholders (`{{…}}`) go out unfilled: the client
//! fills them. Nothing here is ever logged: neither the texts nor the names.

use std::{collections::BTreeMap, sync::Arc};

use tamma_brain_protocol::{PromptPart, StepPrompt};

use crate::{
    pack::{CompiledPack, CompiledStage, StagePromptDef},
    CoreError,
};

/// The action name of a role's own text.
pub const SYSTEM: &str = "_system";

/// The line that ends the text a step is sent: it and everything after it
/// are for running the prompt on its own, outside a flow.
pub const STANDALONE_HEADING: &str = "## Standalone input and reply";

/// The index key of `role`'s `action`.
pub fn key(role: &str, action: &str) -> String {
    format!("{role}/{action}")
}

/// Why a flow with prompts is not offered: the neutral words a client sees.
pub fn unavailable() -> CoreError {
    CoreError::NotAvailable(tamma_brain_protocol::WORKFLOW_UNAVAILABLE_REASON.into())
}

/// The text of a prompt file a step is sent, or `None` when nothing is
/// left: not UTF-8, front matter that never closes, or empty.
///
/// * A first line that is exactly `---` opens front matter, which ends at
///   the next line that is exactly `---`. It is dropped, never read here.
/// * The first line that is exactly [`STANDALONE_HEADING`] cuts the text:
///   that line and everything after it go.
/// * Trailing white space is trimmed.
///
/// A line's `\r\n` ending counts as `\n`.
pub fn method_text(bytes: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(bytes).ok()?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut lines = text.split_inclusive('\n');
    let bare = |l: &str| l.trim_end_matches('\n').trim_end_matches('\r').to_string();
    let mut body = String::with_capacity(text.len());
    let mut first = lines.next();
    if first.is_some_and(|l| bare(l) == "---") {
        // Front matter: up to and with its closing line.
        loop {
            match lines.next() {
                Some(l) if bare(l) == "---" => break,
                Some(_) => {}
                None => return None,
            }
        }
        first = lines.next();
    }
    for line in first.into_iter().chain(lines) {
        if bare(line) == STANDALONE_HEADING {
            break;
        }
        body.push_str(line);
    }
    let kept = body.trim_end();
    (!kept.trim_start().is_empty()).then(|| kept.to_string())
}

/// The texts one request may send, by index key, each already cut
/// ([`method_text`]). For a new run, those of the trusted index; for a run
/// already started, those it pinned.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PromptTexts {
    texts: BTreeMap<String, Arc<str>>,
}

impl PromptTexts {
    pub fn insert(&mut self, key: String, text: Arc<str>) {
        self.texts.insert(key, text);
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.texts.get(key).map(|t| &**t)
    }

    pub fn is_empty(&self) -> bool {
        self.texts.is_empty()
    }

    /// The parts before the step's own: the role's text, then the action's.
    /// `None` when either is missing.
    fn head(&self, p: &StagePromptDef) -> Option<[PromptPart; 2]> {
        Some([
            PromptPart::Role {
                role: p.role.clone(),
                text: self.get(&p.role_key())?.to_string(),
            },
            PromptPart::Action {
                role: p.role.clone(),
                action: p.action.clone(),
                text: self.get(&p.action_key())?.to_string(),
            },
        ])
    }

    /// The parts of a step of `stage` before its own text: none when the
    /// stage names no prompt. A missing text makes the flow unavailable.
    pub fn head_for(&self, stage: &CompiledStage) -> Result<Vec<PromptPart>, CoreError> {
        match &stage.prompt {
            None => Ok(Vec::new()),
            Some(p) => Ok(self.head(p).ok_or_else(unavailable)?.into()),
        }
    }

    /// The prompt of a step of `stage`, whose compiled brief is `brief`.
    /// `Ok(None)` when the stage names none.
    pub fn compose(
        &self,
        stage: &CompiledStage,
        brief: &str,
    ) -> Result<Option<StepPrompt>, CoreError> {
        finish(self.head_for(stage)?, brief)
    }

    /// Whether every stage a run of `workflow_id` can reach has what its
    /// prompt needs, within the bounds with a step text of one byte: what a
    /// start and the catalog check before a run is offered.
    pub fn ready_for(&self, pack: &CompiledPack, workflow_id: &str) -> bool {
        pack.stages_from(workflow_id).into_iter().all(|st| {
            let Some(p) = &st.prompt else {
                return true;
            };
            self.head(p).is_some_and(|[role, action]| {
                let step = PromptPart::Step {
                    text: "x".repeat(least_step_bytes(st)),
                };
                in_bounds(&StepPrompt {
                    parts: vec![role, action, step],
                })
            })
        })
    }
}

/// The fewest bytes a step of `stage` is sent as its own text: its brief
/// for the shortest issue on a first attempt, with the shortest working
/// agreements block. A prompt that cannot fit with this never fits.
pub fn least_step_bytes(stage: &CompiledStage) -> usize {
    let Some(template) = &stage.template else {
        return 1;
    };
    let issue = crate::token::CompactIssue {
        title: "x".into(),
        summary: String::new(),
        labels: Vec::new(),
        language: None,
    };
    let ctx = crate::compiler::BriefContext {
        issue: &issue,
        prior: None,
        prior_checks_absent: &[],
        attempt: 1,
        max_attempts: 0,
        user_decisions: &[],
    };
    let brief = crate::compiler::compile_brief(
        &stage.title,
        stage.role,
        template,
        &stage.acceptance_checks,
        &ctx,
    );
    // The brief, the line before the block, and the block.
    brief.len() + 1 + crate::watermark::shortest_block_len()
}

/// `head` and then the step's own text, `brief`: `None` when `head` is
/// empty. Never truncated: past the bounds, or with an empty part, the flow
/// is unavailable.
pub fn finish(head: Vec<PromptPart>, brief: &str) -> Result<Option<StepPrompt>, CoreError> {
    if head.is_empty() {
        return Ok(None);
    }
    let mut parts = head;
    parts.push(PromptPart::Step {
        text: brief.to_string(),
    });
    let prompt = StepPrompt { parts };
    if !in_bounds(&prompt) {
        return Err(unavailable());
    }
    Ok(Some(prompt))
}

/// [`StepPrompt::is_valid`], and no part empty.
pub fn in_bounds(p: &StepPrompt) -> bool {
    p.is_valid() && p.parts.iter().all(|part| !part.text().is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cut(s: &str) -> Option<String> {
        method_text(s.as_bytes())
    }

    #[test]
    fn front_matter_goes_and_the_standalone_heading_cuts() {
        let file = "---\nversion: 3\nvariables: [role, conventions]\nenableTools: true\nmaxTokens: 900\n---\nYou are {{role}}.\n\nFollow {{conventions}}.\n\n## Standalone input and reply\nInput: x\n";
        assert_eq!(
            cut(file).as_deref(),
            Some("You are {{role}}.\n\nFollow {{conventions}}.")
        );
        // CRLF everywhere: the same text, with its own line ends kept.
        let crlf = file.replace('\n', "\r\n");
        assert_eq!(
            cut(&crlf).as_deref(),
            Some("You are {{role}}.\r\n\r\nFollow {{conventions}}.")
        );
        // Without front matter or heading: the whole text, end trimmed.
        assert_eq!(cut("Plain {{x}}.\n\n  \n").as_deref(), Some("Plain {{x}}."));
        // Leading white space is the author's.
        assert_eq!(cut("\n  Indented\n").as_deref(), Some("\n  Indented"));
    }

    #[test]
    fn only_the_exact_heading_line_cuts() {
        for similar in [
            "## Standalone input and reply:",
            "### Standalone input and reply",
            " ## Standalone input and reply",
            "## standalone input and reply",
            "## Standalone input and reply ",
            "## Standalone input",
            "Text ## Standalone input and reply",
        ] {
            let file = format!("Keep.\n{similar}\nAnd this.\n");
            assert_eq!(
                cut(&file),
                Some(format!("Keep.\n{similar}\nAnd this.")),
                "{similar:?}"
            );
        }
        // The first exact line cuts, wherever it is; a later one is gone too.
        let file = "A\n## Standalone input and reply\nB\n## Standalone input and reply\nC";
        assert_eq!(cut(file).as_deref(), Some("A"));
        // At the very end, without a line end.
        assert_eq!(
            cut("A\n## Standalone input and reply").as_deref(),
            Some("A")
        );
    }

    #[test]
    fn nothing_left_is_missing() {
        for empty in [
            "",
            "   \n\t\n",
            "---\nversion: 1\n---\n",
            "---\nversion: 1\n---\n\n  \n",
            "## Standalone input and reply\nOnly for standalone.\n",
            "---\nversion: 1\n---\n## Standalone input and reply\nx",
            // Front matter that never closes.
            "---\nversion: 1\nYou are x.\n",
        ] {
            assert_eq!(cut(empty), None, "{empty:?}");
        }
        assert_eq!(method_text(&[0xff, 0xfe, b'x']), None, "not UTF-8");
        // `---` that is not the first line is text.
        assert_eq!(cut("A\n---\nB\n---\n").as_deref(), Some("A\n---\nB\n---"));
        // Front matter is not parsed: anything in it goes.
        assert_eq!(cut("---\n: not yaml [\n---\nBody").as_deref(), Some("Body"));
        // CRLF front matter.
        assert_eq!(
            cut("---\r\nversion: 2\r\n---\r\nBody\r\n").as_deref(),
            Some("Body")
        );
        // A byte order mark before the front matter.
        assert_eq!(cut("\u{feff}---\nv: 1\n---\nBody").as_deref(), Some("Body"));
    }
}
