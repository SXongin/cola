//! The loaded-skill folds (spec #652, ticket #655; #1272): one collapsible
//! `🧩 已加载技能：<name>` panel per distinct skill a dispatch resolved, the
//! body the skill's own markdown from the skill-list read's `content`. A fold
//! rides the Turn card's timeline (and a Supplement continuation) rather than a
//! separate card, so the reader can open the body while the card splitter
//! bounds the payload like any Tool Panel.

use crate::backend::SkillInfo;

use super::budget::{self, SurfaceBudget};
use super::clip;
use super::picker::SKILL_ROW_LABEL_CHARS;
use super::sanitize::{sanitize_markdown, serialized_len};
use super::tool_render::parse_skill_envelope;

/// The bytes one Turn card's loaded-skill folds may spend in total — every
/// fold's JSON structure, its title AND its **sanitized** body (spec #652,
/// ticket #655). Feishu rejects a card whose serialized JSON exceeds 30 KB
/// (AGENTS.md pitfall `card-budgets`); this budgets the folds across the turn
/// so pathological dispatches cannot flood the timeline.
pub(crate) const SKILL_FOLDS_TOTAL_BYTES: usize = 24_000;

/// The per-fold JSON structure the budget reserves (the `collapsible_panel` and
/// nested markdown tags/keys/ids, not their text).
const FOLD_STRUCTURE_BYTES: usize = 320;

/// The most fallback rows the picker's plain-text fallback lists before it
/// says how many were elided (spec #652, ticket #655).
pub(crate) const MAX_FALLBACK_SKILLS: usize = 50;

/// The whole-text cap the picker's degraded plain-text fallback applies (spec
/// #652, ticket #655).
pub(crate) const FALLBACK_TEXT_CHARS: usize = 9_000;

/// Feishu's hard platform ceiling for a card's element/component count: a card
/// past it is rejected (`ErrCode 11310`).
const FEISHU_MAX_COMPONENTS: usize = 200;

/// Components one loaded-skill fold spends: its `collapsible_panel` plus the
/// single markdown element nested inside it.
const FOLD_COMPONENTS: usize = 2;

/// The most individual skill folds one dispatch renders before the overflow
/// collapses into one summary fold (spec #652, ticket #655).
pub(crate) const SKILL_FOLD_MAX: usize = FEISHU_MAX_COMPONENTS / (2 * FOLD_COMPONENTS);

/// The body an attached skill with no instructions renders.
const EMPTY_BODY: &str = "（无说明）";

/// The body a fold renders once the dispatch's shared byte budget is spent.
const OMITTED_BODY: &str = "（内容过长，已省略）";

/// The body the overflow summary fold shows.
const SUMMARY_BODY: &str = "（技能过多，其余已省略）";

/// One prepared loaded-skill fold: its clipped title and final body text, ready
/// for the card builder to wrap in a collapsible panel under the card's own
/// markdown state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LoadedSkillFold {
    pub(crate) element_id: String,
    pub(crate) title: String,
    pub(crate) body: String,
}

/// A skill dispatch's card presentation: any warning lines (the unknown-id
/// line of a mixed dispatch) followed by the loaded-skill folds, in order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SkillDisplay {
    pub(crate) notices: Vec<String>,
    pub(crate) folds: Vec<LoadedSkillFold>,
}

impl SkillDisplay {
    pub(crate) fn is_empty(&self) -> bool {
        self.notices.is_empty() && self.folds.is_empty()
    }
}

/// Prepare the folds for a resolved dispatch, under the shared byte budget and
/// component guard. Returns one fold per distinct skill in order, plus a
/// bounded summary fold when the dispatch exceeds [`SKILL_FOLD_MAX`].
pub(crate) fn loaded_skill_folds(skills: &[SkillInfo]) -> Vec<LoadedSkillFold> {
    let (allowed, hidden) = plan_skill_folds(skills);
    let mut folds: Vec<LoadedSkillFold> = skills
        .iter()
        .zip(&allowed)
        .enumerate()
        .map(|(index, (skill, allowed))| LoadedSkillFold {
            element_id: format!("loaded_skill_{index}"),
            title: fold_title(&skill.name),
            body: fold_body(skill, *allowed),
        })
        .collect();
    if hidden > 0 {
        let element_id = format!("loaded_skill_{}", folds.len());
        folds.push(LoadedSkillFold {
            element_id,
            title: summary_title(hidden),
            body: SUMMARY_BODY.to_string(),
        });
    }
    folds
}

/// Walk `skills` under the shared fold-text budget, returning each fold's
/// allowed body length (in characters, in order) and the count that overflowed
/// past [`SKILL_FOLD_MAX`] into the summary fold.
pub(crate) fn plan_skill_folds(skills: &[SkillInfo]) -> (Vec<usize>, usize) {
    let take = skills.len().min(SKILL_FOLD_MAX);
    let mut bytes_left = SKILL_FOLDS_TOTAL_BYTES;
    let mut allowed = Vec::with_capacity(take);
    for skill in &skills[..take] {
        let title_bytes = fold_title(&skill.name).len();
        bytes_left = bytes_left.saturating_sub(FOLD_STRUCTURE_BYTES + title_bytes);
        let body_chars = unwrapped_body(skill).chars().count();
        if body_chars == 0 {
            allowed.push(0);
            continue;
        }
        let full = body_chars.min(budget::TOOL_PANEL.max);
        let bytes = sanitize_markdown(&fold_body(skill, full)).len();
        if bytes <= bytes_left {
            bytes_left -= bytes;
            allowed.push(full);
        } else {
            allowed.push(0);
        }
    }
    (allowed, skills.len() - take)
}

/// The bytes one fold adds to the card splitter's size budget: a conservative
/// panel skeleton plus the title and body's serialized JSON length — charging
/// the sanitized body's escapes and the markdown cleanup, measured from the
/// same text the card builder renders.
pub(crate) fn loaded_skill_fold_estimate(fold: &LoadedSkillFold) -> usize {
    const FOLD_OFFSET_BYTES: usize = 1_000;
    FOLD_OFFSET_BYTES + serialized_len(&fold.title) + serialized_len(&fold.body)
}

/// The plain-text rendering of a skill display used only when a Supplement
/// continuation cannot be admitted: every warning line and fold title/body,
/// bounded as a whole.
pub(crate) fn loaded_skill_display_text(display: &SkillDisplay) -> String {
    let mut text = String::new();
    for notice in &display.notices {
        text.push_str(notice);
        text.push('\n');
    }
    for fold in &display.folds {
        text.push_str(&fold.title);
        text.push('\n');
        text.push_str(&fold.body);
        text.push('\n');
    }
    clip::clip(text.trim_end()).cut(SurfaceBudget::chars(FALLBACK_TEXT_CHARS))
}

/// One fold's title: `🧩 已加载技能：<name>`, the name clipped to the picker's
/// row-label budget.
fn fold_title(name: &str) -> String {
    format!(
        "🧩 已加载技能：{}",
        clip::clip(name).cut(SurfaceBudget::chars(SKILL_ROW_LABEL_CHARS))
    )
}

/// The skill's own markdown, with any server `<skill_content>` envelope and
/// sampled `<skill_files>` list stripped and trimmed.
fn unwrapped_body(skill: &SkillInfo) -> String {
    skill
        .content
        .as_deref()
        .map(|text| parse_skill_envelope(text).unwrap_or_else(|| text.to_string()))
        .unwrap_or_default()
        .trim()
        .to_string()
}

/// The body text one fold shows for `skill` under `allowed` body characters:
/// the skill's unwrapped markdown clipped to `allowed`, or the empty marker
/// when it carries none, or the omission marker when the shared budget was
/// spent.
pub(crate) fn fold_body(skill: &SkillInfo, allowed: usize) -> String {
    let body = unwrapped_body(skill);
    if body.is_empty() {
        EMPTY_BODY.to_string()
    } else if allowed == 0 {
        OMITTED_BODY.to_string()
    } else {
        clip::clip(&body).cut(SurfaceBudget::chars(allowed))
    }
}

/// The summary fold's title.
fn summary_title(hidden: usize) -> String {
    format!("🧩 已加载技能（等 {hidden} 个）")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::feishu::card::MAX_CARD_JSON_CHARS;
    use crate::feishu::card::budget::TOOL_PANEL;

    fn skill(name: &str, content: Option<&str>) -> SkillInfo {
        SkillInfo {
            id: name.into(),
            name: name.into(),
            description: None,
            content: content.map(str::to_string),
        }
    }

    #[test]
    fn a_loaded_skill_fold_carries_the_unwrapped_body_under_its_title() {
        let enveloped = skill(
            "implement-spec",
            Some(
                "<skill_content name=\"implement-spec\">\n# Skill: implement-spec\n\nDo the thing.\n\
                 <skill_files>\n<file>/root/skills/a.md</file>\n</skill_files>\n</skill_content>",
            ),
        );
        let folds = loaded_skill_folds(&[enveloped]);
        assert_eq!(folds.len(), 1);
        assert_eq!(folds[0].title, "🧩 已加载技能：implement-spec");
        let body = &folds[0].body;
        assert!(body.contains("Do the thing."), "{body}");
        assert!(!body.contains("<skill_content"), "envelope stripped: {body}");
        assert!(!body.contains("skill_files"), "file list stripped: {body}");
    }

    #[test]
    fn an_empty_instruction_body_still_renders_a_titled_fold() {
        for content in [None, Some("")] {
            let folds = loaded_skill_folds(&[skill("foreman", content)]);
            assert_eq!(folds[0].title, "🧩 已加载技能：foreman");
            assert_eq!(folds[0].body, EMPTY_BODY);
        }
    }

    #[test]
    fn the_folds_share_one_body_budget_across_the_dispatch() {
        let huge = "很长的技能说明。".repeat(1_000);
        let skills: Vec<SkillInfo> = (0..10)
            .map(|i| skill(&format!("skill-{i}"), Some(&huge)))
            .collect();
        let folds = loaded_skill_folds(&skills);
        assert_eq!(folds.len(), 10);
        let body_chars: usize = folds.iter().map(|fold| fold.body.chars().count()).sum();
        assert!(body_chars <= 8_000, "folds spent {body_chars} chars, not 80,000");
        assert_ne!(folds[0].body, OMITTED_BODY);
        assert_eq!(folds[3].body, OMITTED_BODY);
    }

    #[test]
    fn an_ordinary_skill_shows_its_full_body() {
        let body = "x".repeat(TOOL_PANEL.max);
        let folds = loaded_skill_folds(&[skill("implement-spec", Some(&body))]);
        assert_eq!(folds[0].body.chars().count(), TOOL_PANEL.max);
        assert!(!folds[0].body.ends_with('…'));
    }

    #[test]
    fn several_large_ascii_bodies_all_render_in_full() {
        let body = "x".repeat(TOOL_PANEL.max);
        let skills: Vec<SkillInfo> = ["a", "b", "c"]
            .iter()
            .map(|name| skill(name, Some(&body)))
            .collect();
        let (allowed, hidden) = plan_skill_folds(&skills);
        assert_eq!(hidden, 0);
        assert_eq!(allowed, vec![TOOL_PANEL.max; 3]);
        let folds = loaded_skill_folds(&skills);
        assert!(
            folds
                .iter()
                .all(|fold| fold.body.chars().count() == TOOL_PANEL.max)
        );
    }

    #[test]
    fn a_heavy_markup_body_set_stays_within_the_total_budget() {
        let body = "<".repeat(TOOL_PANEL.max);
        let skills: Vec<SkillInfo> = (0..10)
            .map(|i| skill(&format!("skill-{i}"), Some(&body)))
            .collect();
        let folds = loaded_skill_folds(&skills);
        let total: usize = folds.iter().map(loaded_skill_fold_estimate).sum();
        assert!(
            total <= SKILL_FOLDS_TOTAL_BYTES + 4_000,
            "folds estimate {total} bytes"
        );
        let single = loaded_skill_fold_estimate(&folds[0]);
        assert!(single < MAX_CARD_JSON_CHARS, "one fold cannot split: {single}");
    }

    #[test]
    fn a_pathological_skill_count_collapses_into_one_summary_fold() {
        let skills: Vec<SkillInfo> = (0..150)
            .map(|i| skill(&format!("skill-{i}"), Some("body")))
            .collect();
        let folds = loaded_skill_folds(&skills);
        assert_eq!(folds.len(), SKILL_FOLD_MAX + 1);
        let summary = &folds[SKILL_FOLD_MAX];
        assert_eq!(summary.title, "🧩 已加载技能（等 100 个）");
        assert_eq!(summary.body, SUMMARY_BODY);
        assert_eq!(total_components(&folds), 2 * (SKILL_FOLD_MAX + 1));
    }

    fn total_components(folds: &[LoadedSkillFold]) -> usize {
        folds.len() * FOLD_COMPONENTS
    }

    #[test]
    fn an_overlong_skill_name_is_clipped_in_the_fold_title() {
        let folds = loaded_skill_folds(&[skill(&"名".repeat(500), Some("body"))]);
        let title = &folds[0].title;
        assert!(
            title.chars().count() <= SKILL_ROW_LABEL_CHARS + "🧩 已加载技能：".chars().count() + 1,
            "title clipped: {} chars",
            title.chars().count()
        );
        assert!(title.ends_with('…'), "{title}");
    }

    #[test]
    fn a_display_fallback_keeps_notices_titles_and_bounded_bodies() {
        let display = SkillDisplay {
            notices: vec!["⚠️ 未找到技能：`nope`".into()],
            folds: loaded_skill_folds(&[skill("foreman", Some("body text"))]),
        };
        assert!(!display.is_empty());
        let text = loaded_skill_display_text(&display);
        assert!(
            text.contains("未找到技能")
                && text.contains("🧩 已加载技能：foreman")
                && text.contains("body text")
        );
        assert!(text.chars().count() <= FALLBACK_TEXT_CHARS + 1);
    }
}
