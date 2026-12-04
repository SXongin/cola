//! The facts a Background Task's completion notice names (ADR-0118): the
//! label the Wake's own payload carries. OpenCode 2.3 named a shell command or
//! a subagent's description in a dedicated tag (`<shell … command="…">`,
//! `<subagent … description="…">`); 2.4 folds every background result into one
//! `<background-result kind="…">` block, where the same attribute rides beside
//! its `kind`. An image or video generation names the path it saved in the
//! notice body (`Saved image: <path> (<model>).`, `Saved video: <path>.`, or
//! `Saved N videos: <path>, …`), and the notice's structured `metadata.path`
//! carries the file too: an image prefers the body (the exact extension) and
//! falls back to the stem, while a video's structured path IS the exact first
//! file — its body is free text and is never parsed.
//!
//! Everything here reads the notice's own payloads; it never invents a label
//! from a Wake's prose (`decode_wake` keeps a notice's `text` as ordinary
//! message content). A `codemode` notice's body is arbitrary script output, so
//! it names none.

use serde_json::Value;

use crate::backend::WakeSource;

/// The finished work's label the Wake's own facts named, when they named one:
/// the shell command or the subagent's task description, or the path an image
/// or video generation saved (ADR-0118).
///
/// A shell/subagent label is the backend's own tag attribute — never the Wake's
/// prose. An image prefers its body — the only source of the exact extension,
/// where `metadata.path` is the requested stem — and falls back to the stem. A
/// video's structured `metadata.path` IS the exact first saved file; its body
/// is free text, so it is never parsed (a payload that records no path leaves
/// the label bare rather than inventing one from prose).
pub(super) fn wake_label(message: &Value, source: &WakeSource) -> Option<String> {
    if let WakeSource::Other(marker) = source
        && matches!(marker.as_str(), "generate_image" | "generate_video")
    {
        let structured =
            super::wire::string_field(message.get("metadata"), "path").filter(|path| !path.trim().is_empty());
        return if marker == "generate_image" {
            message
                .get("text")
                .and_then(Value::as_str)
                .and_then(image_saved_path)
                .or(structured)
        } else {
            // The structured video path is the exact first file.
            structured
        };
    }
    let text = message.get("text").and_then(Value::as_str)?;
    let kind = notice_kind(source)?;
    let attribute = match source {
        WakeSource::Shell => "command",
        WakeSource::Subagent => "description",
        _ => return None,
    };
    notice_attribute(text, kind, attribute)
}

/// The state the Wake's own notice tag reports, when it reports one: OpenCode
/// 2.3+ reports a **subagent** on EVERY idle, and a report whose tag says
/// `state="running"` is not a completion — the child still has background work
/// outstanding (its notice body lists it under `Background work still
/// running:`). The `metadata.state` beside it is the JOB's status — the job
/// did complete — so the tag, not the metadata, is what says whether the run
/// ended. Only a subagent notice has this second state; a shell's notice keeps
/// `metadata.state`, so a prose-quoted tag in a shell body cannot flip it. The
/// attribute rides both shapes: 2.3's `<subagent … state="…">` and 2.4's
/// unified `<background-result kind="subagent" … state="…">`.
pub(super) fn wake_state(message: &Value, source: &WakeSource) -> Option<String> {
    if !matches!(source, WakeSource::Subagent) {
        return None;
    }
    let text = message.get("text").and_then(Value::as_str)?;
    notice_attribute(text, notice_kind(source)?, "state")
}

/// The tag name a shell/subagent notice uses (`<shell …>` / `<subagent …>`),
/// or `None` for a source whose notice has no task tag. One mapping for the
/// label and the state, so the two attributes can never read different tags.
fn notice_kind(source: &WakeSource) -> Option<&'static str> {
    match source {
        WakeSource::Shell => Some("shell"),
        WakeSource::Subagent => Some("subagent"),
        _ => None,
    }
}

/// One attribute from the notice's own opening tag, in whichever shape the
/// backend used. A child result that quotes the other shape inside its body
/// must not win, so the two tags are compared by position rather than by
/// which one parses (the user-run shell notice prefixes prose, so neither is
/// required at byte 0).
fn notice_attribute(text: &str, kind: &str, attribute: &str) -> Option<String> {
    let legacy_at = text.find(&format!("<{kind}"));
    let unified_at = text.find("<background-result");
    match (legacy_at, unified_at) {
        (Some(legacy), Some(unified)) if legacy < unified => tag_attribute(text, kind, attribute),
        (_, Some(_)) => background_result_attribute(text, kind, attribute),
        (Some(_), None) => tag_attribute(text, kind, attribute),
        (None, None) => None,
    }
}

/// The exact path an image's notice body names: the body's first non-envelope
/// line, opening with the server's `Saved image: ` sentence. `None` when the
/// line names none, so the caller falls back to the `metadata.path` stem.
fn image_saved_path(text: &str) -> Option<String> {
    let line = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with('<'))?;
    let (_, rest) = line.split_once("Saved image: ")?;
    image_path(rest)
}

/// The path in an image sentence: `<path> (<model>)[. <prose>]`. The model is
/// the LAST parenthesised ref with no whitespace that closes the sentence, so a
/// path's own `. ` or `(…)` survives. `None` when the body names no model.
fn image_path(value: &str) -> Option<String> {
    let mut at = value.len();
    while let Some(open) = value[..at].rfind(" (") {
        let after = &value[open + 2..];
        if let Some(close) = after.find(')') {
            let model = &after[..close];
            let tail = &after[close + 1..];
            if !model.is_empty()
                && !model.contains(char::is_whitespace)
                && (tail.is_empty() || tail.starts_with('.'))
            {
                let path = value[..open].trim();
                if !path.is_empty() {
                    return Some(path.to_string());
                }
            }
        }
        at = open;
    }
    None
}

/// The value of `attribute` in 2.4's unified `<background-result …>` block,
/// only when its `kind` names the same source — a shell block never labels a
/// subagent Wake.
fn background_result_attribute(text: &str, kind: &str, attribute: &str) -> Option<String> {
    let tag = opening_tag(text, "background-result")?;
    if tag_attribute(tag, "background-result", "kind").as_deref() == Some(kind) {
        tag_attribute(tag, "background-result", attribute)
    } else {
        None
    }
}

/// The opening `<tag …>` slice, ending at the first `>` OUTSIDE a quoted
/// attribute value: a shell command may itself contain `>` (`cargo test >
/// out.log`), and slicing at the first `>` would cut the tag mid-value and
/// lose the label the old quote-aware read kept.
fn opening_tag<'a>(text: &'a str, tag: &str) -> Option<&'a str> {
    let rest = &text[text.find(&format!("<{tag}"))?..];
    let mut quoted = false;
    for (index, ch) in rest.char_indices() {
        match ch {
            '"' => quoted = !quoted,
            '>' if !quoted => return Some(&rest[..=index]),
            _ => {}
        }
    }
    None
}

/// The value of one `name="…"` attribute in `text`'s opening `tag`, when the
/// payload named it. A tiny quote-aware scan, not a parser: the Wake text is
/// the backend's own fixed tag shape (`<shell … command="…">`), and the value
/// is read up to its closing quote, so a command containing `>` or spaces
/// survives.
fn tag_attribute(text: &str, tag: &str, attribute: &str) -> Option<String> {
    let rest = &text[text.find(&format!("<{tag}"))?..];
    let needle = format!("{attribute}=\"");
    let value = &rest[rest.find(&needle)? + needle.len()..];
    Some(value[..value.find('"')?].to_string())
}
