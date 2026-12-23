//! The Session Card's read-only Thread Settings line (ADR-0142).
//!
//! The one-shot card never carries controls; when both server-owned fields are
//! known it names the current approval policy and sandbox, and when either is
//! unknown or the client does not publish the capability it omits the line
//! rather than fabricating a default.

use crate::backend::types::{ThreadSettingField, ThreadSettingKind, ThreadSettings};

use super::budget::SurfaceBudget;
use super::clip;
use super::sanitize::CardMarkdown;

/// One mode-line clip, before the markdown sanitizer expands `<`.
const MODE_LINE_CHARS: usize = 400;

fn field_text(field: &ThreadSettingField) -> Option<String> {
    let current = field.current.as_deref()?;
    let label = field
        .choices
        .iter()
        .find(|choice| choice.value == current)
        .map(|choice| choice.label.as_str());
    Some(match label {
        Some(label) => format!("{label}（`{current}`）"),
        None => format!("`{current}`"),
    })
}

/// The card's single read-only mode line, omitted unless both fields carry a
/// known current value.
pub(crate) fn mode_line(settings: Option<&ThreadSettings>) -> Option<String> {
    let settings = settings?;
    let approval = field_text(settings.field(ThreadSettingKind::ApprovalPolicy)?)?;
    let sandbox = field_text(settings.field(ThreadSettingKind::Sandbox)?)?;
    let raw = format!("**当前模式**：审批策略 {approval} · 沙盒 {sandbox}");
    let clipped = clip::clip(&raw).cut(SurfaceBudget::chars(MODE_LINE_CHARS));
    Some(CardMarkdown::new().clean(&clipped))
}
