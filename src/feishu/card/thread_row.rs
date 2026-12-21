//! Codex thread row labels shared by the `/switch` and `/sync` cards and the
//! `/sync follow` notification card.

use serde_json::json;

use super::shell::card_shell;

/// One `/switch` (or `/sync`) row: title, directory, short id, originator
/// when the backend reports one, and last activity when a timestamp exists.
/// Absent facts are omitted rather than filled with a guess.
pub(crate) fn switch_row_text(session: &crate::backend::types::SessionListInfo, now_ms: i64) -> String {
    let mut parts = vec![crate::bridge::display::title_or_id_tail(session)];
    parts.extend(switch_row_details(session, now_ms));
    parts.join(" · ")
}

/// The metadata segments after a row's title: directory, short id, originator
/// when reported, and last activity when a timestamp exists.
fn switch_row_details(session: &crate::backend::types::SessionListInfo, now_ms: i64) -> Vec<String> {
    let mut parts = vec![
        session.directory.clone(),
        format!("`{}`", crate::bridge::display::id_tail(&session.id)),
    ];
    if let Some(origin) = session
        .originator
        .as_deref()
        .and_then(crate::bridge::display::originator_label)
    {
        parts.push(origin);
    }
    if let Some(updated) = session
        .time
        .as_ref()
        .map(|time| time.updated)
        .filter(|updated| *updated > 0)
    {
        parts.push(crate::bridge::display::relative_time(updated, now_ms));
    }
    parts
}

/// The one-adoption-action notification card `/sync follow` posts when a new
/// Desktop/CLI Codex thread appears. The button reuses the `/switch` card's
/// adopt action, so a click maps the thread into this conversation and maps
/// every later Feishu prompt to it; closing or ignoring the card changes
/// nothing.
pub(crate) fn build_sync_notification_card(
    thread_key: &crate::config::ThreadKey,
    session: &crate::backend::types::SessionListInfo,
    now_ms: i64,
    uuid: &str,
) -> serde_json::Value {
    let title = crate::bridge::display::title_or_id_tail(session);
    let details = switch_row_details(session, now_ms).join(" · ");
    let body = format!("**{title}**\n{details}");
    let button = json!({
        "tag": "button",
        "text": { "tag": "plain_text", "content": "接管" },
        "type": "primary",
        "value": {
            "action": "switch",
            "op": "adopt",
            "chat_id": thread_key.chat_id,
            "thread_id": thread_key.thread_id,
            "session_id": session.id,
            "follow_uuid": uuid,
            "scope": "dir",
            "keyword": "",
            "page": 1,
        },
    });
    card_shell(
        "🔄 发现新的 Codex 会话",
        "blue",
        vec![
            json!({
                "tag": "markdown",
                "content": crate::feishu::card::sanitize::sanitize_markdown(&body)
            }),
            button,
        ],
    )
}
