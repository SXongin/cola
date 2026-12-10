//! The Gone Directory cleanup's cards (#864): the confirmation list of exactly
//! the stored records under a gone directory, and the terminal card confirm and
//! cancel share. Kept out of `session.rs` (whose production region is capped at
//! 2,000 lines) beside the Recent Directories card it extends.

use serde_json::json;

use super::budget;
use super::clip;
use super::shell::card_shell;

/// The 「← 最近目录」 button on the cleanup's cards (#864): the same in-place
/// swap the browse card uses, keeping the caller's filter and page.
fn dir_recent_button(thread_key: &crate::config::ThreadKey, keyword: &str, page: usize) -> serde_json::Value {
    json!({
        "tag": "button",
        "type": "default",
        "text": { "tag": "plain_text", "content": "← 最近目录" },
        "value": {
            "action": "dir",
            "op": "recent",
            "chat_id": thread_key.chat_id,
            "thread_id": thread_key.thread_id,
            "keyword": keyword,
            "page": page,
        },
    })
}

/// One row of the Gone Directory cleanup's confirmation card (#864): a stored
/// mapping (its server title, id tail, whether it is the current Active
/// Session, whether it is live) or a Pending Session (no server identity yet).
#[derive(Clone, Debug)]
pub struct DirCleanRow {
    pub directory: String,
    pub title: Option<String>,
    pub session_id: Option<String>,
    pub pending: bool,
    /// The row holds the current conversation's Pending Session.
    pub current: bool,
    /// The row is the current conversation's Active Session.
    pub active: bool,
    /// The session is still on the server (present in its session list), so it
    /// stays re-adoptable with `/switch` after the mapping is removed.
    pub running: bool,
}

/// The visible text of one cleanup row: the directory plus the session identity
/// and its markers, clipped to this row surface's own width (budget.rs: a
/// per-line label width stays the owning module's constant).
fn dir_clean_row_text(row: &DirCleanRow) -> String {
    let mut labels: Vec<String> = Vec::new();
    if row.pending {
        labels.push(if row.current {
            "当前 · 待创建的会话".to_string()
        } else {
            "待创建的会话".to_string()
        });
    } else {
        if let Some(title) = row.title.as_deref().filter(|title| !title.is_empty()) {
            labels.push(title.to_string());
        }
        if let Some(id) = row.session_id.as_deref() {
            labels.push(id.to_string());
        }
        if row.active {
            labels.push("当前会话".to_string());
        }
        if row.running {
            labels.push("运行中".to_string());
        }
    }
    let text = format!("`{}`\n_{}_", row.directory, labels.join(" · "));
    clip::clip(&text).cut(budget::SurfaceBudget::chars(DIR_CLEAN_ROW_CHARS))
}

/// The cleanup's confirmation card (#864): exactly the stored records under
/// Gone Directories, with an all-or-nothing confirm and a cancel. Its payload
/// carries only the gone directories (never a session id), so the click
/// recomputes the records under the store lock.
pub fn build_dir_clean_card(
    thread_key: &crate::config::ThreadKey,
    rows: &[DirCleanRow],
    directories: &[String],
    keyword: &str,
    page: usize,
) -> serde_json::Value {
    let mut elements = vec![json!({
        "tag": "markdown",
        "content": crate::feishu::card::sanitize::sanitize_markdown(
            "以下记录对应的目录已不存在。确认后只删除 cola 的映射和 Pending：\
             不会删除任何磁盘文件，也不会删除服务端会话。"
        ),
    })];
    for row in rows {
        elements.push(json!({
            "tag": "markdown",
            "content": crate::feishu::card::sanitize::sanitize_markdown(&dir_clean_row_text(row)),
        }));
    }
    let button = |op: &str, content: &str, btn_type: &str| {
        json!({
            "tag": "button",
            "text": { "tag": "plain_text", "content": content },
            "type": btn_type,
            "value": {
                "action": "dir",
                "op": op,
                "chat_id": thread_key.chat_id,
                "thread_id": thread_key.thread_id,
                "keyword": keyword,
                "page": page,
                "directories": directories,
            },
        })
    };
    elements.push(json!({
        "tag": "column_set",
        "flex_mode": "bisect",
        "horizontal_spacing": "default",
        "columns": [
            { "tag": "column", "width": "auto", "vertical_align": "center",
              "elements": [button("clean_confirm", "确认清理", "danger")] },
            { "tag": "column", "width": "auto", "vertical_align": "center",
              "elements": [button("clean_cancel", "取消", "default")] },
        ],
    }));
    elements.push(dir_recent_button(thread_key, keyword, page));
    card_shell("🧹 清理失效目录", "orange", elements)
}

/// The cleanup's terminal card (#864), used by confirm and cancel alike: no
/// input control and no buttons besides 「← 最近目录」, so a repaint cannot wipe
/// a form.
pub fn build_dir_clean_result_card(
    thread_key: &crate::config::ThreadKey,
    lead: &str,
    directories: &[String],
    skipped: usize,
    save_failed: bool,
    keyword: &str,
    page: usize,
) -> serde_json::Value {
    let markdown = |text: &str| {
        json!({
            "tag": "markdown",
            "content": crate::feishu::card::sanitize::sanitize_markdown(text),
        })
    };
    let mut elements = vec![markdown(lead)];
    if !directories.is_empty() {
        let mut list = String::from("**目录**");
        for directory in directories {
            list.push_str(&format!(
                "\n- `{}`",
                clip::clip(directory).cut(budget::SurfaceBudget::chars(DIR_CLEAN_ROW_CHARS))
            ));
        }
        elements.push(markdown(&list));
    }
    if skipped > 0 {
        elements.push(markdown(&format!("已跳过 {skipped} 个已恢复的目录。")));
    }
    if save_failed {
        elements.push(markdown("⚠️ 已从内存清理，但保存失败；重启后这些记录会恢复。"));
    }
    elements.push(markdown(
        "服务端会话仍然存在，可用 `/switch` 重新接管；本次清理没有删除任何磁盘文件。",
    ));
    elements.push(dir_recent_button(thread_key, keyword, page));
    card_shell("🧹 清理失效目录", "orange", elements)
}

/// One cleanup row's width: a per-line label, not a whole card surface
/// (budget.rs's rule), so it lives here beside the row it clips.
const DIR_CLEAN_ROW_CHARS: usize = 300;
