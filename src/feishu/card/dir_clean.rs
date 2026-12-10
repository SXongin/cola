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
/// Session, whether the server still lists it) or a Pending Session (no server
/// identity yet).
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
    pub on_server: bool,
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
        if row.on_server {
            labels.push("服务端仍有".to_string());
        }
    }
    let text = format!("`{}`\n_{}_", row.directory, labels.join(" · "));
    clip::clip(&text).cut(budget::SurfaceBudget::chars(DIR_CLEAN_ROW_CHARS))
}

/// The cleanup's confirmation card (#864): exactly the stored records under
/// Gone Directories, one page at a time (`CARD_PAGE_SIZE`, ADR-0052), with an
/// all-or-nothing confirm and a cancel. Its payload carries only the count of
/// affected directories — never a path or a session id: the click recomputes
/// the set under the store lock, so the card cannot outgrow Feishu's payload
/// ceiling as the store grows (ADR-0130).
pub fn build_dir_clean_card(
    thread_key: &crate::config::ThreadKey,
    rows: &[DirCleanRow],
    expected_dirs: usize,
    dirs_digest: u64,
    keyword: &str,
    page: usize,
    clean_page: usize,
) -> serde_json::Value {
    let window = super::session::page_window(rows.len(), clean_page);
    let mut elements = vec![json!({
        "tag": "markdown",
        "content": crate::feishu::card::sanitize::sanitize_markdown(
            "以下记录对应的目录已不存在。确认后只删除 cola 的映射和 Pending：\
             不会删除任何磁盘文件，也不会删除服务端会话。"
        ),
    })];
    for row in &rows[window.start..window.end] {
        elements.push(json!({
            "tag": "markdown",
            "content": crate::feishu::card::sanitize::sanitize_markdown(&dir_clean_row_text(row)),
        }));
    }
    if let Some(pager) = clean_pager(
        thread_key,
        keyword,
        page,
        window.page,
        window.total_pages,
        rows.len(),
    ) {
        elements.push(pager);
    }
    let confirm = json!({
        "tag": "button",
        "text": { "tag": "plain_text", "content": "确认清理" },
        "type": "danger",
        "value": {
            "action": "dir",
            "op": "clean_confirm",
            "chat_id": thread_key.chat_id,
            "thread_id": thread_key.thread_id,
            "keyword": keyword,
            "page": page,
            "expected_dirs": expected_dirs,
            "dirs_digest": dirs_digest,
        },
    });
    let cancel = json!({
        "tag": "button",
        "text": { "tag": "plain_text", "content": "取消" },
        "type": "default",
        "value": {
            "action": "dir",
            "op": "clean_cancel",
            "chat_id": thread_key.chat_id,
            "thread_id": thread_key.thread_id,
            "keyword": keyword,
            "page": page,
        },
    });
    elements.push(json!({
        "tag": "column_set",
        "flex_mode": "bisect",
        "horizontal_spacing": "default",
        "columns": [
            { "tag": "column", "width": "auto", "vertical_align": "center", "elements": [confirm] },
            { "tag": "column", "width": "auto", "vertical_align": "center", "elements": [cancel] },
        ],
    }));
    elements.push(dir_recent_button(thread_key, keyword, page));
    card_shell("🧹 清理失效目录", "orange", elements)
}

/// The confirmation card's pager (#864): `CARD_PAGE_SIZE` records per page,
/// bounded like every other list card on this surface. `page` is the Recent
/// Directories filter the return button keeps; `clean_page` pages this card.
fn clean_pager(
    thread_key: &crate::config::ThreadKey,
    keyword: &str,
    page: usize,
    clean_page: usize,
    total_pages: usize,
    total_rows: usize,
) -> Option<serde_json::Value> {
    if total_pages <= 1 {
        return None;
    }
    let page_button = |content: &str, target: usize, disabled: bool| {
        json!({
            "tag": "column",
            "width": "auto",
            "vertical_align": "center",
            "elements": [{
                "tag": "button",
                "text": { "tag": "plain_text", "content": content },
                "type": "default",
                "disabled": disabled,
                "value": {
                    "action": "dir",
                    "op": "clean",
                    "chat_id": thread_key.chat_id,
                    "thread_id": thread_key.thread_id,
                    "keyword": keyword,
                    "page": page,
                    "clean_page": target,
                },
            }],
        })
    };
    let indicator = json!({
        "tag": "column",
        "width": "weighted",
        "weight": 5,
        "vertical_align": "center",
        "elements": [{
            "tag": "markdown",
            "content": format!("第 {clean_page}/{total_pages} 页 · 共 {total_rows} 条记录"),
        }],
    });
    Some(json!({
        "tag": "column_set",
        "flex_mode": "none",
        "horizontal_spacing": "default",
        "columns": [
            page_button("上一页", clean_page - 1, clean_page == 1),
            indicator,
            page_button("下一页", clean_page + 1, clean_page == total_pages),
        ],
    }))
}

/// The cleanup's terminal card (#864), used by confirm and cancel alike: no
/// input control and no buttons besides 「← 最近目录」, so a repaint cannot wipe
/// a form.
///
/// The removed-directory list is bounded: the card names a head of the set and
/// a remainder count, so a large cleanup still fits the platform's component
/// and byte ceilings (the removal itself always covers the whole set).
pub fn build_dir_clean_result_card(
    thread_key: &crate::config::ThreadKey,
    lead: &str,
    directories: &[String],
    changed: bool,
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
        for directory in directories.iter().take(DIR_CLEAN_REPORT_LIMIT) {
            list.push_str(&format!(
                "\n- `{}`",
                clip::clip(directory).cut(budget::SurfaceBudget::chars(DIR_CLEAN_REPORT_PATH_CHARS))
            ));
        }
        if directories.len() > DIR_CLEAN_REPORT_LIMIT {
            list.push_str(&format!(
                "\n…及其余 {} 个目录",
                directories.len() - DIR_CLEAN_REPORT_LIMIT
            ));
        }
        elements.push(markdown(&list));
    }
    if changed {
        elements.push(markdown("清单已变化：本次只处理当前仍然失效的目录。"));
    }
    if save_failed {
        elements.push(markdown("⚠️ 已从内存清理，但保存失败；重启后这些记录会恢复。"));
    }
    elements.push(markdown(
        "本次清理只删除 cola 的映射与 Pending，不删除任何磁盘文件；仍在服务端的会话可用 `/switch` 重新接管。",
    ));
    elements.push(dir_recent_button(thread_key, keyword, page));
    card_shell("🧹 清理失效目录", "orange", elements)
}

/// One cleanup row's width: a per-line label, not a whole card surface
/// (budget.rs's rule), so it lives here beside the row it clips.
const DIR_CLEAN_ROW_CHARS: usize = 300;

/// How many removed directories the terminal card names before a remainder
/// count; each path is clipped to [`DIR_CLEAN_REPORT_PATH_CHARS`], keeping one
/// markdown element well under [`budget::CARD_ELEMENT`].
const DIR_CLEAN_REPORT_LIMIT: usize = 20;
const DIR_CLEAN_REPORT_PATH_CHARS: usize = 120;
