//! Turn thinking resolution: omp's magic keywords (embedded data file) and the `auto` level's
//! zero-token local heuristic ladder.

use crate::runtime::AgentRuntime;
use hrn_kernel::{ThinkingLevel, ToolSpec};
use serde::Deserialize;

const KEYWORDS_JSON: &str = include_str!("../data/magic-keywords.json");

/// One magic keyword from the embedded table.
#[derive(Debug, Deserialize)]
struct Keyword {
    #[serde(rename = "keyword")]
    word: String,
    level: Option<String>,
    /// `true` (ultrathink): only steers when thinking is automatic.
    raise: bool,
    notice: String,
    #[serde(default)]
    requires: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct KeywordTable {
    keywords: Vec<Keyword>,
}

/// What the magic keywords decided for one prompt.
#[derive(Default)]
pub struct KeywordEffect {
    /// A pinned thinking level the keywords force (chillax), if any.
    pub level: Option<ThinkingLevel>,
    /// `ultrathink`/`chillax` fired with `auto` thinking: force max/min instead of heuristics.
    pub auto_override: Option<ThinkingLevel>,
    /// Hidden per-turn instructions queued onto the turn's user message `notice`.
    pub notices: Vec<String>,
}

/// Standalone prose matching (omp's rules): exact lowercase, word-bounded by non-letter chars,
/// outside fenced and inline code.
fn keyword_present(prompt: &str, word: &str) -> bool {
    let stripped = strip_code(prompt);
    stripped.match_indices(word).any(|(at, _)| {
        let before_ok = at == 0
            || !stripped[..at]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_alphanumeric() || c == '_');
        let rest = &stripped[at + word.len()..];
        // A trailing `.` only ends a sentence when it does not continue into an identifier:
        // `orchestrate.ts` is a file path, `ultrathink, then stop` is prose.
        let after_ok = match rest.chars().next() {
            None => true,
            Some('.') => !rest[1..].chars().next().is_some_and(char::is_alphanumeric),
            Some(c) => !(c.is_alphanumeric() || c == '_' || c == '-'),
        };
        before_ok && after_ok
    })
}

/// Drop fenced blocks and inline code spans so paths and snippets cannot trigger keywords.
fn strip_code(prompt: &str) -> String {
    let mut out = String::with_capacity(prompt.len());
    let mut in_fence = false;
    let mut in_span = false;
    for line in prompt.lines() {
        if line.trim_start().starts_with("```") || line.trim_start().starts_with("~~~") {
            in_fence = !in_fence;
            out.push('\n');
            continue;
        }
        if in_fence {
            out.push('\n');
            continue;
        }
        for ch in line.chars() {
            if ch == '`' {
                in_span = !in_span;
                continue;
            }
            if !in_span {
                out.push(ch);
            }
        }
        out.push('\n');
    }
    out
}

impl AgentRuntime {
    /// Apply the magic keywords of `prompt` given the session level and the callable tool set.
    pub fn keyword_effects(
        &self,
        prompt: &str,
        level: ThinkingLevel,
        tools: &[ToolSpec],
    ) -> hrn_kernel::Result<KeywordEffect> {
        let table: KeywordTable = serde_json::from_str(KEYWORDS_JSON)
            .map_err(|e| hrn_kernel::HrnError::Config(format!("magic-keyword table: {e}")))?;
        let mut eff = KeywordEffect::default();
        for kw in &table.keywords {
            if !keyword_present(prompt, &kw.word) {
                continue;
            }
            if !kw
                .requires
                .iter()
                .all(|t| tools.iter().any(|s| &s.name == t))
            {
                continue;
            }
            if let Some(raw) = &kw.level {
                let parsed = ThinkingLevel::parse(raw);
                if kw.raise {
                    // ultrathink: only steers automatic thinking (omp: picks the highest tier).
                    if level == ThinkingLevel::Auto {
                        eff.auto_override = parsed;
                    }
                } else {
                    eff.level = parsed;
                }
            }
            eff.notices.push(format!(
                "[magic · {}] {}",
                kw.word,
                kw.notice.replace('\n', " ")
            ));
        }
        Ok(eff)
    }
}

/// Zero-token `auto` thinking level for `prompt`: reads a subagent `[solution-space: ...]` trailer
/// when present, else the prompt text, and classifies it locally without an extra LLM call.
#[must_use]
pub(crate) fn auto_level(prompt: &str) -> ThinkingLevel {
    let trimmed = extract_solution_space(prompt).unwrap_or_else(|| prompt.trim());
    heuristic_level(trimmed)
}

/// Heuristic ladder (omp's on-device fallback spirit): trivial lookups stay cheap, open-ended
/// or bulky work asks for high.
const HARD: [&str; 10] = [
    "refactor",
    "architect",
    "redesign",
    "migrat",
    "root cause",
    "why does",
    "concurrent",
    "race",
    "deadlock",
    "protocol",
];
const EASY: [&str; 8] = [
    "what is",
    "where is",
    "list ",
    "rename",
    "one-line",
    "typo",
    "show me",
    "how do i say",
];

fn heuristic_level(prompt: &str) -> ThinkingLevel {
    let lower = prompt.to_lowercase();
    if HARD.iter().any(|k| lower.contains(k)) || prompt.lines().count() > 30 {
        ThinkingLevel::High
    } else if EASY.iter().any(|k| lower.contains(k)) && prompt.len() < 220 {
        ThinkingLevel::Low
    } else {
        ThinkingLevel::Medium
    }
}

/// Marker prefix for a subagent's `solutionSpace` trailer carried on the first prompt.
pub(crate) const SOLUTION_SPACE_PREFIX: &str = "\n\n[solution-space: ";

/// Extract the verbatim `solutionSpace` text from a subagent prompt trailer, if present.
pub(crate) fn extract_solution_space(prompt: &str) -> Option<&str> {
    let (_, tail) = prompt.rsplit_once(SOLUTION_SPACE_PREFIX)?;
    let inner = tail.trim_end().strip_suffix(']')?.trim();
    (!inner.is_empty()).then_some(inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keywords_match_only_standalone_prose() {
        assert!(keyword_present(
            "please ultrathink about this",
            "ultrathink"
        ));
        assert!(keyword_present("ultrathink, then stop", "ultrathink"));
        assert!(!keyword_present("Ultrathink now", "ultrathink"));
        assert!(!keyword_present("orchestrated rollout", "orchestrate"));
        assert!(!keyword_present("see orchestrate.ts", "orchestrate"));
        assert!(!keyword_present("`ultrathink` in code", "ultrathink"));
        assert!(!keyword_present("```\nultrathink\n```", "ultrathink"));
        assert!(keyword_present("workflowz an audit", "workflowz"));
    }

    #[test]
    fn heuristics_span_easy_hard_and_middle() {
        assert_eq!(heuristic_level("list the files here"), ThinkingLevel::Low);
        assert_eq!(
            heuristic_level("find the root cause of the deadlock"),
            ThinkingLevel::High
        );
        assert_eq!(
            heuristic_level("add a retry to this http call"),
            ThinkingLevel::Medium
        );
    }
}
