//! Choice resolution for Session Config Option backed command surfaces
//! (`/mode`, `/think`, ADR-0147).

use crate::backend::types::{SessionConfigOption, SessionConfigOptionChoice};

/// Resolve one user-supplied value against a Session Config Option's choices:
/// an exact value wins; otherwise an exact display name is accepted. Multiple
/// matches (duplicate names) fail closed with every candidate named.
pub(crate) fn resolve_choice(
    option: &SessionConfigOption,
    input: &str,
    noun: &str,
) -> Result<SessionConfigOptionChoice, String> {
    let choices = option.choices();
    let exact = choices
        .iter()
        .filter(|choice| choice.value == input)
        .copied()
        .collect::<Vec<_>>();
    let matches = if exact.is_empty() {
        choices
            .iter()
            .filter(|choice| choice.name == input)
            .copied()
            .collect::<Vec<_>>()
    } else {
        exact
    };
    if matches.len() == 1 {
        return Ok(matches[0].clone());
    }
    if matches.len() > 1 {
        let listed = matches
            .iter()
            .map(|choice| format!("{} (`{}`)", choice.name, choice.value))
            .collect::<Vec<_>>()
            .join("、");
        return Err(format!(
            "⚠️ {noun} `{input}` 有多个匹配项（{listed}）；请改用唯一的取值。"
        ));
    }
    let available = if choices.is_empty() {
        "（无）".to_string()
    } else {
        choices
            .iter()
            .map(|choice| format!("{} / `{}`", choice.name, choice.value))
            .collect::<Vec<_>>()
            .join("、")
    };
    Err(format!("⚠️ 无效的{noun} `{input}`；可用值：{available}。"))
}

/// A choice's display label, falling back to its value.
pub(crate) fn choice_label(choice: &SessionConfigOptionChoice) -> String {
    if choice.name.is_empty() {
        choice.value.clone()
    } else {
        choice.name.clone()
    }
}
