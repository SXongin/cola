//! The Session Card's capability summary (issue #1440).
//!
//! Codex's session-scoped `mcpServerStatus/list` is the only source: the card
//! lists every capability server with its state (and a failure's raw
//! `runtimeStatus` / `toolsError`), then explains the Desktop-only capabilities
//! that are absent or unavailable on a Cola/CLI-created thread. It never
//! invents a capability from files or environment variables, never claims the
//! in-app browser works when the backend reports it unavailable, and never
//! words an unavailable capability as a pending Desktop approval.

use crate::backend::types::{CapabilityServer, McpServerState, SessionCapabilities};

use super::budget::SurfaceBudget;
use super::clip;
use super::sanitize::CardMarkdown;

/// Heading of the capability section on the Session Card.
pub(crate) const CAPABILITY_HEADING: &str = "**能力**";

/// One capability row's own clip, before the markdown sanitizer expands `<`.
const CAPABILITY_ROW_CHARS: usize = 400;

/// The short state label for one server, shared by the rows and the derived
/// capability summary.
fn state_label(state: McpServerState) -> &'static str {
    match state {
        McpServerState::Connected => "✅ 已连接",
        McpServerState::Pending => "⏳ 连接中",
        McpServerState::Disabled => "⏸️ 已禁用",
        McpServerState::Failed => "❌ 连接失败",
        McpServerState::NeedsAuth => "🔐 需要登录授权",
        McpServerState::Unknown => "❔ 状态未知",
    }
}

fn nonempty(value: Option<&str>) -> Option<&str> {
    value.filter(|text| !text.trim().is_empty())
}

fn server_row(server: &CapabilityServer) -> String {
    let mut row = format!("- `{}` · {}", server.name, state_label(server.state));
    let mut details = Vec::new();
    if matches!(server.state, McpServerState::Failed | McpServerState::Unknown)
        && let Some(runtime) = nonempty(server.runtime_status.as_deref())
    {
        details.push(format!("runtimeStatus={runtime}"));
    }
    if let Some(error) = nonempty(server.tools_error.as_deref()) {
        details.push(format!("toolsError={error}"));
    }
    if !details.is_empty() {
        row.push('（');
        row.push_str(&details.join(" · "));
        row.push('）');
    }
    row
}

fn find_server<'a>(caps: &'a SessionCapabilities, name: &str) -> Option<&'a CapabilityServer> {
    caps.servers
        .iter()
        .find(|server| server.name.eq_ignore_ascii_case(name))
}

/// The backend's own browser-unavailable reason, when a browser-capable server
/// reported one through `toolsError`. Only a reported reason makes the card
/// say "不可用".
fn browser_unavailable_reason(caps: &SessionCapabilities) -> Option<&str> {
    caps.servers
        .iter()
        .filter(|server| {
            server.name.eq_ignore_ascii_case("node_repl") || server.name.eq_ignore_ascii_case("cua_repl")
        })
        .find_map(|server| {
            nonempty(server.tools_error.as_deref()).filter(|error| {
                let lower = error.to_ascii_lowercase();
                lower.contains("browser access host is unavailable")
                    || lower.contains("browser is not available")
            })
        })
}

/// Whether an error text names a missing executable/runtime path (a stale
/// runtime/config/plugin reference), not a generic startup failure.
fn is_missing_path_error(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    lower.contains("os error 3")
        || lower.contains("no such file or directory")
        || lower.contains("enoent")
        || lower.contains("system cannot find the file")
        || error.contains("系统找不到指定的路径")
        || error.contains("系统找不到指定的文件")
}

/// Absolute, path-looking tokens from an error message, punctuation trimmed.
/// Used to name the stale path explicitly in the remedy line.
fn paths_in(text: &str) -> Vec<String> {
    let mut paths = Vec::new();
    for raw in text.split_whitespace() {
        let token = raw.trim_matches(|ch: char| {
            matches!(
                ch,
                ',' | '.' | ';' | ':' | '\'' | '"' | '(' | ')' | '[' | ']' | '{' | '}' | '<' | '>' | '`'
            )
        });
        let bytes = token.as_bytes();
        let unix_absolute = token.starts_with('/');
        let windows_absolute = bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && (bytes[2] == b'\\' || bytes[2] == b'/');
        if (unix_absolute || windows_absolute) && !paths.iter().any(|seen| seen == token) {
            paths.push(token.to_string());
        }
    }
    paths
}

/// The desktop/CLI-derived capability summary lines. Each line is a standalone
/// markdown row; the caller clips and sanitizes the final list.
fn derived_lines(caps: &SessionCapabilities) -> Vec<String> {
    let mut lines = Vec::new();
    let computer_use: Vec<&CapabilityServer> = caps
        .servers
        .iter()
        .filter(|server| {
            server.name.eq_ignore_ascii_case("node_repl") || server.name.eq_ignore_ascii_case("cua_repl")
        })
        .collect();
    let computer_use_line = if computer_use.is_empty() {
        "- 电脑操作：❌ 不可用（未配置 `node_repl` / `cua_repl`）".to_string()
    } else if let Some(connected) = computer_use
        .iter()
        .find(|server| server.state == McpServerState::Connected)
    {
        let missing: Vec<&str> = ["node_repl", "cua_repl"]
            .into_iter()
            .filter(|name| find_server(caps, name).is_none())
            .collect();
        if missing.is_empty() {
            format!("- 电脑操作：✅ 可用（`{}` 已连接）", connected.name)
        } else {
            format!(
                "- 电脑操作：⚠️ 部分可用（`{}` 已连接；未配置 {}）",
                connected.name,
                missing
                    .iter()
                    .map(|name| format!("`{name}`"))
                    .collect::<Vec<_>>()
                    .join(" / ")
            )
        }
    } else {
        "- 电脑操作：❌ 不可用（见上方 `node_repl` / `cua_repl` 状态）".to_string()
    };
    lines.push(computer_use_line);

    let browser_line = if let Some(reason) = browser_unavailable_reason(caps) {
        format!(
            "- 内置浏览器：❌ 不可用（app-server 报告：{reason}）。共享 daemon 下内置浏览器需要 Desktop 创建线程时携带的访问配置（BROWSER_USE_ACCESS_*）；可在 Desktop standalone 中使用，或改用 Computer Use"
        )
    } else if computer_use.is_empty() {
        "- 内置浏览器：❌ 不可用（缺少 `node_repl` / `cua_repl`；Desktop 创建线程时才注入浏览器访问配置）"
            .to_string()
    } else {
        "- 内置浏览器：app-server 未单独报告可用性（见上方 `node_repl` / `cua_repl` 状态；未确认可用前不视为可用）"
            .to_string()
    };
    lines.push(browser_line);

    for (name, label) in [
        ("artifact_session", "产物会话（artifact_session）"),
        ("codex_app", "codex_app"),
    ] {
        lines.push(match find_server(caps, name) {
            Some(server) => format!("- {label}：{}", state_label(server.state)),
            None => {
                format!("- {label}：缺失（Desktop 仅在其自己创建的线程里注入该配置；Cola/CLI 线程默认没有）")
            }
        });
    }
    lines
}

/// The capability section's lines for one Session Card, already clipped and
/// markdown-sanitized with one shared table budget. Empty when the backend
/// returned no capability read; the section heading leads when there is one.
pub(crate) fn capability_lines(caps: &SessionCapabilities) -> Vec<String> {
    let mut raw = vec![CAPABILITY_HEADING.to_string()];
    for server in &caps.servers {
        raw.push(server_row(server));
    }
    raw.extend(derived_lines(caps));

    let stale_errors: Vec<&str> = caps
        .servers
        .iter()
        .filter_map(|server| nonempty(server.tools_error.as_deref()))
        .filter(|error| is_missing_path_error(error))
        .collect();
    if !stale_errors.is_empty() {
        let paths: Vec<String> = stale_errors.iter().flat_map(|error| paths_in(error)).collect();
        let named = if paths.is_empty() {
            stale_errors.first().copied().unwrap_or_default().to_string()
        } else {
            paths
                .iter()
                .map(|path| format!("`{path}`"))
                .collect::<Vec<_>>()
                .join("、")
        };
        raw.push(format!(
            "- 修复建议：检测到运行时/配置路径失效（{named}）。请打开并重启一次 ChatGPT Desktop 以刷新 runtime/config/plugins，然后重新 `/card`"
        ));
    }

    let mut md = CardMarkdown::new();
    raw.into_iter()
        .map(|line| {
            let clipped = clip::clip(&line).cut(SurfaceBudget::chars(CAPABILITY_ROW_CHARS));
            md.clean(&clipped)
        })
        .collect()
}

/// Convert `data.capabilities` into the card's line buffer; `None` renders no
/// section at all.
pub(crate) fn optional_lines(caps: Option<&SessionCapabilities>) -> Vec<String> {
    caps.map(capability_lines).unwrap_or_default()
}

/// The capability lines as card markdown elements for the Session Card body.
/// Whole rows are packed under the per-element character budget, so a large
/// server inventory lists every server without spending one card component
/// per row.
pub(crate) fn lead_elements(lines: &[String]) -> Vec<serde_json::Value> {
    let max_chars = super::budget::CARD_ELEMENT.max;
    let mut elements = Vec::new();
    let mut chunk = String::new();
    let mut chunk_chars = 0usize;
    for line in lines {
        let line_chars = line.chars().count();
        if !chunk.is_empty() && chunk_chars + 1 + line_chars > max_chars {
            elements.push(super::element::CardElement::markdown(std::mem::take(&mut chunk)).into_value());
            chunk_chars = 0;
        }
        if !chunk.is_empty() {
            chunk.push('\n');
            chunk_chars += 1;
        }
        chunk.push_str(line);
        chunk_chars += line_chars;
    }
    if !chunk.is_empty() {
        elements.push(super::element::CardElement::markdown(chunk).into_value());
    }
    elements
}

/// Append the capability section to the live follow lead's plain text.
pub(crate) fn append_text(text: &mut String, lines: &[String]) {
    if lines.is_empty() {
        return;
    }
    if !text.is_empty() {
        text.push('\n');
    }
    text.push_str(&lines.join("\n"));
}
