//! The loaded-skill receipt (spec #652, ticket #655; #1272): one markdown
//! line on the Turn's reply card naming the **distinct** skills a dispatch
//! resolved, in resolution order. The skill bodies stay off the card — the
//! V2 prompt's structured `skills` attachment (or V1's `skill`-tool
//! instruction) already carries them to the model, so the card only confirms
//! what was loaded without bloating every live PATCH (ADR-0077's 2026-12-27
//! amendment).

use crate::backend::SkillInfo;

use super::budget::SurfaceBudget;
use super::clip;
use super::picker::SKILL_ROW_LABEL_CHARS;

/// The whole-line cap for the loaded-skills receipt: a pathological dispatch
/// with hundreds of long-named skills cannot turn one receipt into an
/// oversized card element. Each name is clipped to [`SKILL_ROW_LABEL_CHARS`]
/// first, so an ordinary 1–3 skill dispatch shows every name in full.
pub(crate) const LOADED_SKILLS_LINE_CHARS: usize = 500;

/// The most fallback rows the picker's plain-text fallback lists before it
/// says how many were elided (spec #652, ticket #655): the card paginates or
/// collapses overflow, and the degraded plain-text message must be bounded too.
pub(crate) const MAX_FALLBACK_SKILLS: usize = 50;

/// The whole-text cap the picker's degraded plain-text fallback applies (spec
/// #652, ticket #655): a final guard after the per-field clips and the row cap.
pub(crate) const FALLBACK_TEXT_CHARS: usize = 9_000;

/// The `🧩 已加载技能：<name>、…` receipt line a resolved dispatch places at the
/// head of its Turn card (or continuation card when it merged as a Supplement).
/// Each canonical name is clipped to the picker's row-label budget and the
/// whole line to [`LOADED_SKILLS_LINE_CHARS`]; `None` when no skill resolved
/// (the caller never builds a notice for that path anyway).
pub(crate) fn loaded_skills_line(skills: &[SkillInfo]) -> Option<String> {
    if skills.is_empty() {
        return None;
    }
    let label = SurfaceBudget::chars(SKILL_ROW_LABEL_CHARS);
    let names = skills
        .iter()
        .map(|skill| clip::clip(&skill.name).cut(label))
        .collect::<Vec<_>>()
        .join("、");
    Some(clip::clip(&format!("🧩 已加载技能：{names}")).cut(SurfaceBudget::chars(LOADED_SKILLS_LINE_CHARS)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::SkillInfo;

    fn skill(name: &str) -> SkillInfo {
        SkillInfo {
            id: name.into(),
            name: name.into(),
            description: None,
            content: Some("body that must not render".into()),
        }
    }

    #[test]
    fn a_loaded_skills_receipt_names_distinct_skills_in_order() {
        let line = loaded_skills_line(&[skill("Implement Spec"), skill("Foreman")]).unwrap();
        assert_eq!(line, "🧩 已加载技能：Implement Spec、Foreman");
    }

    #[test]
    fn an_empty_dispatch_has_no_receipt() {
        assert_eq!(loaded_skills_line(&[]), None);
    }

    #[test]
    fn an_overlong_skill_name_is_clipped_in_the_receipt() {
        let line = loaded_skills_line(&[skill(&"名".repeat(500))]).unwrap();
        assert!(
            line.chars().count() <= LOADED_SKILLS_LINE_CHARS,
            "receipt bounded: {}",
            line.chars().count()
        );
        assert!(line.ends_with('…'), "clipped name carries the marker: {line}");
    }

    #[test]
    fn many_long_skills_stay_bounded_in_one_receipt_line() {
        let skills: Vec<SkillInfo> = (0..200)
            .map(|i| skill(&format!("skill-{i}-{}", "名".repeat(100))))
            .collect();
        let line = loaded_skills_line(&skills).unwrap();
        assert!(
            line.chars().count() <= LOADED_SKILLS_LINE_CHARS + 1,
            "the whole line is bounded: {} chars",
            line.chars().count()
        );
        assert!(line.ends_with('…'), "overflow carries the marker: {line}");
    }
}
