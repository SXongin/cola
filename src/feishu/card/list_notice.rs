//! Session-list card boundary classification and notices (ADR-0137).

use serde_json::json;

/// Complete read, expected recent-200 window, or incomplete read (ADR-0137).
/// Only `Truncated` renders the warning-style notice.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ListBoundary {
    Complete,
    RecentWindow,
    Truncated,
}

/// The recent-window width for the unfiltered `/switch` and `/dir` cards.
pub const RECENT_SESSION_WINDOW: usize = 200;

/// Neutral notice for a `/switch` recent window.
pub const SWITCH_RECENT_WINDOW_NOTICE: &str = "仅显示最近 200 个根会话 · 搜索可查找全部";

/// Last-page reminder for a `/switch` recent window.
pub const SWITCH_RECENT_WINDOW_LAST_PAGE_HINT: &str = "已到最近 200 条 · 更早会话请用搜索或完整 ID";

/// Neutral notice for a `/dir` recent window.
pub const DIR_RECENT_WINDOW_NOTICE: &str =
    "目录来自最近 200 个根会话 · 更早目录可用「📁 浏览目录」或 `/dir` 指定";

/// Last-page reminder for a `/dir` recent window.
pub const DIR_RECENT_WINDOW_LAST_PAGE_HINT: &str =
    "已到最近 200 条会话的目录边界 · 更早目录请用「📁 浏览目录」或 `/dir` 指定";

/// Warning notice for an incomplete list read (the rows may be a subset).
pub const TRUNCATED_LIST_NOTICE: &str =
    "⚠️ 会话列表已截断，仅显示已读取到的最近部分会话；更早的会话可能未列出。";

/// The markdown element for [`TRUNCATED_LIST_NOTICE`].
pub(super) fn truncation_notice() -> serde_json::Value {
    json!({
        "tag": "markdown",
        "content": crate::feishu::card::sanitize::sanitize_markdown(TRUNCATED_LIST_NOTICE)
    })
}

/// A neutral markdown note for an expected recent-window boundary.
pub(super) fn neutral_list_notice(text: &str) -> serde_json::Value {
    json!({
        "tag": "markdown",
        "content": crate::feishu::card::sanitize::sanitize_markdown(&format!("_({text})_"))
    })
}

/// Classify a bounded recent query: a full window is the expected boundary.
pub(super) fn recent_window_boundary(list: &crate::backend::types::SessionList) -> ListBoundary {
    if !list.truncated {
        ListBoundary::Complete
    } else if list.sessions.len() == RECENT_SESSION_WINDOW {
        ListBoundary::RecentWindow
    } else {
        ListBoundary::Truncated
    }
}

/// Classify a full-list search: any truncation is an incomplete read.
pub(super) fn full_list_boundary(list: &crate::backend::types::SessionList) -> ListBoundary {
    if list.truncated {
        ListBoundary::Truncated
    } else {
        ListBoundary::Complete
    }
}

/// Push the boundary notice for a list card.
pub(super) fn push_list_boundary_notice(
    elements: &mut Vec<serde_json::Value>,
    boundary: ListBoundary,
    recent_notice: &str,
) {
    match boundary {
        ListBoundary::Complete => {}
        ListBoundary::RecentWindow => elements.push(neutral_list_notice(recent_notice)),
        ListBoundary::Truncated => elements.push(truncation_notice()),
    }
}

/// Push a recent-window last-page reminder when the list reached the window
/// edge and the clamped page is last.
pub(super) fn push_last_page_hint(
    elements: &mut Vec<serde_json::Value>,
    reached_window_edge: bool,
    page: usize,
    total_pages: usize,
    hint: &str,
) {
    if reached_window_edge && page == total_pages {
        elements.push(neutral_list_notice(hint));
    }
}
