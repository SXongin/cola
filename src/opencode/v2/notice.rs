//! The facts a Background Task's completion notice names (ADR-0118): the
//! label the Wake's own payload carries. OpenCode 2.3 named a shell command or
//! a subagent's description in a dedicated tag (`<shell … command="…">`,
//! `<subagent … description="…">`); 2.4 folds every background result into one
//! `<background-result kind="…">` block, where the same attribute rides beside
//! its `kind`. An image or video generation names the path it saved in the
//! notice body instead (`Saved image: <path> (<model>).`,
//! `Saved video: <path>.`, or `Saved N videos: <path>, …`), with the notice's
//! structured `metadata.path` as the fallback — an image's is the requested
//! stem, before the real format's extension.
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
/// prose. An image/video generation names its saved path in the notice body;
/// the body is the only EXACT path an image has, because its structured
/// `metadata.path` is the requested stem before the real format's extension, so
/// `metadata.path` is the fallback for a body this build cannot read.
pub(super) fn wake_label(message: &Value, source: &WakeSource) -> Option<String> {
    if let WakeSource::Other(marker) = source
        && matches!(marker.as_str(), "generate_image" | "generate_video")
    {
        let kind = if marker == "generate_image" {
            "image"
        } else {
            "video"
        };
        return message
            .get("text")
            .and_then(Value::as_str)
            .and_then(|text| saved_path(text, kind))
            .or_else(|| {
                super::wire::string_field(message.get("metadata"), "path")
                    .filter(|path| !path.trim().is_empty())
            });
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
/// non-envelope line, and the path ends at the sentence's period — so following
/// prose on the same line never becomes part of it. Only the first path is the
/// label (several saved videos name the first). A body that does not open with
/// the server's own `Saved <kind> …` sentence names none, so the caller falls
/// back to `metadata.path`.
fn saved_path(text: &str, kind: &str) -> Option<String> {
    let line = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with('<'))?;
    let (_, tail) = line.split_once("Saved ")?;
    let (noun, rest) = tail.split_once(": ")?;
    let noun = noun.trim();
    let plural = noun.ends_with(" videos");
    let matches_kind = match kind {
        "image" => noun == "image",
        "video" => noun == "video" || plural,
        _ => false,
    };
    if !matches_kind {
        return None;
    }
    // The sentence's period ends the path; a body may put prose after it.
    let sentence = rest.split_once(". ").map_or(rest, |(sentence, _)| sentence);
    let sentence = sentence.trim();
    let sentence = sentence.strip_suffix('.').unwrap_or(sentence);
    let first = if plural {
        sentence.split_once(", ").map_or(sentence, |(first, _)| first)
    } else {
        sentence
    };
    // An image sentence follows the path with ` (<model>)`; a video has none.
    let path = match first.rfind(" (") {
        Some(at) if kind == "image" && first.ends_with(')') => &first[..at],
        _ => first,
    };
    let path = path.trim();
    (!path.is_empty()).then(|| path.to_string())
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
