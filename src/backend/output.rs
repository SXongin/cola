//! A tool call's typed output and its content blocks (ADR-0042, ADR-0076,
//! ADR-0147). Kept beside the transcript so a third adapter's richer content
//! (a live terminal, a session reference) is a neutral fact the card reads.

use serde_json::Value;

use super::file_content::FileContent;

/// A tool call's output: the raw payload, its content blocks, and the failure
/// message (ADR-0042).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ToolOutput {
    pub raw: Option<Value>,
    /// The output's content blocks; the decoder owns source precedence so a
    /// payload with more than one text source never renders twice.
    pub blocks: Vec<ContentBlock>,
    pub error: Option<String>,
}

impl ToolOutput {
    /// The plain text this output carries, in block order.
    pub fn text(&self) -> Option<String> {
        let mut out = String::new();
        let mut has_text = false;
        for block in &self.blocks {
            match block {
                ContentBlock::Text(text) => {
                    has_text = true;
                    out.push_str(text);
                }
                ContentBlock::Terminal { output, .. } if !output.is_empty() => {
                    has_text = true;
                    out.push_str(output);
                }
                ContentBlock::SessionReference(id) => {
                    has_text = true;
                    out.push_str(id);
                }
                _ => {}
            }
        }
        has_text.then_some(out)
    }
}

/// One output content block (ADR-0076, ADR-0147).
#[derive(Debug, Clone, PartialEq)]
pub enum ContentBlock {
    Text(String),
    File(FileContent),
    /// A live host terminal embedded in a tool call; its output is refreshed
    /// from the terminal service while the terminal is retained.
    Terminal {
        terminal_id: String,
        output: String,
        truncated: bool,
    },
    /// A display-only reference to another Session.
    SessionReference(String),
    Other(Value),
}
