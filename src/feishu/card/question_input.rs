//! Question-card typed input elements: the ordinary multiline free-text box
//! and the masked single-line password box for ACP secret-format fields.

/// One answer box, seeded with a draft when there is one. Ordinary free-text
/// uses `multiline_text`; a masked field uses Feishu's single-line `password`
/// input and never echoes a draft or default into the card JSON/cache.
pub(crate) fn answer_input(
    name: &str,
    placeholder: &str,
    max_length: usize,
    draft: &str,
    masked: bool,
) -> serde_json::Value {
    if masked {
        return serde_json::json!({
            "tag": "input",
            "name": name,
            "input_type": "password",
            "placeholder": { "tag": "plain_text", "content": placeholder },
            "max_length": max_length,
            "width": "fill",
        });
    }
    let mut input = serde_json::json!({
        "tag": "input",
        "name": name,
        "input_type": "multiline_text",
        "rows": 1,
        "auto_resize": true,
        "max_rows": 8,
        "placeholder": { "tag": "plain_text", "content": placeholder },
        "max_length": max_length,
        "width": "fill",
    });
    if !draft.is_empty() {
        input["default_value"] = serde_json::json!(draft);
    }
    input
}
