//! The facts a Background Task's completion notice names (ADR-0118): the
//! label the Wake's own payload carries. OpenCode 2.3 named a shell command or
//! a subagent's description in a dedicated tag (`<shell … command="…">`,
//! `<subagent … description="…">`); 2.4 folds every background result into one
//! `<background-result kind="…">` block, where the same attribute rides beside
//! its `kind`. An image or video generation names the path it saved in the
//! notice body (`Saved image: <path> (<model>).`, `Saved video: <path>.`, or
//! `Saved N videos: <path>, …`), and the notice's structured `metadata.path`
//! carries it too: an image prefers the body (the exact extension) and falls
//! back to the stem, a video prefers the structured path (the exact first file).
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
/// prose. A generation's notice records the saved path twice: the body names it
/// (`Saved image: <path> (<model>)` / `Saved video: <path>`), and the synthetic
/// message's `metadata.path` is the structured fact. An image prefers the body —
/// its structured path is the requested stem, before the real format's
/// extension — and falls back to the stem; a video prefers the structured path,
/// which IS the first saved file, and only parses the body when an older payload
/// records none.
pub(super) fn wake_label(message: &Value, source: &WakeSource) -> Option<String> {
    if let WakeSource::Other(marker) = source
        && matches!(marker.as_str(), "generate_image" | "generate_video")
    {
        let kind = if marker == "generate_image" {
            "image"
        } else {
            "video"
        };
        let structured =
            super::wire::string_field(message.get("metadata"), "path").filter(|path| !path.trim().is_empty());
        let body = message
            .get("text")
            .and_then(Value::as_str)
            .and_then(|text| saved_path(text, kind));
        return if kind == "image" {
            body.or(structured)
        } else {
            // The structured video path is the exact first file.
            structured.or(body)
        };
    }
    let text = message.get("text").and_then(Value::as_str)?;
    let (kind, attribute) = match source {
        WakeSource::Shell => ("shell", "command"),
        WakeSource::Subagent => ("subagent", "description"),
        _ => return None,
    };
    // Whichever shape the backend used opens the Wake's own text; a child result
    // that quotes the other shape inside its body must not win. (The user-run
    // shell notice prefixes prose, so the tags are compared by position rather
    // than required at byte 0.)
    let legacy_at = text.find(&format!("<{kind}"));
    let unified_at = text.find("<background-result");
    match (legacy_at, unified_at) {
        (Some(legacy), Some(unified)) if legacy < unified => tag_attribute(text, kind, attribute),
        (_, Some(_)) => background_result_attribute(text, kind, attribute),
        (Some(_), None) => tag_attribute(text, kind, attribute),
        (None, None) => None,
    }
}

/// The saved path an image/video generation's notice body names, when it names
/// one of `kind` (`image` or `video`). The body is the notice's first
/// non-envelope line; a body that does not open with the server's own
/// `Saved <kind> …` sentence names none.
fn saved_path(text: &str, kind: &str) -> Option<String> {
    let line = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with('<'))?;
    let (_, tail) = line.split_once("Saved ")?;
    let (noun, rest) = tail.split_once(": ")?;
    let noun = noun.trim();
    let plural = noun
        .strip_suffix(" videos")
        .and_then(|count| count.trim().parse::<usize>().ok());
    let matches_kind = match kind {
        "image" => noun == "image",
        "video" => noun == "video" || plural.is_some(),
        _ => return None,
    };
    if !matches_kind {
        return None;
    }
    match kind {
        "image" => image_path(rest),
        _ => video_path(rest, plural),
    }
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

/// The first path in a video sentence, when the payload records no structured
/// path. A saved file's extension ends its path, so the sentence is cut at the
/// last (single) or the declared count's (plural) extension — following prose's
/// own `. ` and `, ` never join the label. Without a known extension, the
/// fallback cuts at the period before prose and takes the first list item.
fn video_path(value: &str, plural: Option<usize>) -> Option<String> {
    let sentence = match video_sentence(value, plural) {
        Some(sentence) => sentence.trim(),
        None => {
            let sentence = value.trim();
            sentence.strip_suffix('.').unwrap_or(sentence)
        }
    };
    let first_end = match plural {
        Some(count) => {
            let separators: Vec<usize> = sentence.match_indices(", ").map(|(at, _)| at).collect();
            let needed = count.saturating_sub(1);
            if needed == 0 {
                sentence.len()
            } else if separators.len() > needed {
                separators[separators.len() - needed]
            } else {
                separators.first().copied().unwrap_or(sentence.len())
            }
        }
        None => sentence.len(),
    };
    let path = sentence[..first_end].trim();
    (!path.is_empty()).then(|| path.to_string())
}

/// The slice of `value` that holds the saved file list: up to the last path's
/// extension for a single file, or the declared number of paths for a plural
/// list. `None` when the body names no known video extension, so the caller
/// keeps the best-effort period cut.
fn video_sentence(value: &str, plural: Option<usize>) -> Option<&str> {
    const EXTENSIONS: [&str; 6] = [".mp4", ".webm", ".mov", ".mkv", ".avi", ".m4v"];
    let lower = value.to_ascii_lowercase();
    let mut ends: Vec<usize> = Vec::new();
    for extension in EXTENSIONS {
        ends.extend(lower.match_indices(extension).map(|(at, _)| at + extension.len()));
    }
    ends.sort_unstable();
    let end = match plural {
        // A single saved file: the LAST extension is its own end (an earlier
        // one may be a directory name).
        None => *ends.last()?,
        // A list names its paths in order: the count-th extension ends the list.
        Some(count) => *ends.get(count.checked_sub(1)?)?,
    };
    Some(&value[..end])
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
