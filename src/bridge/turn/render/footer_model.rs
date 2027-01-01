//! Agent-owned model label capture for the Turn footer (ACP Session Config
//! Options, ADR-0147).

use crate::bridge::core::SESSION_INFO_TIMEOUT;
use crate::bridge::handles::TurnHandles;

/// Capture an agent-owned model display label (ACP model-category Session
/// Config Option choice name) and its thought-level variant into the live card
/// footer. Returns the thought-level variant when it was captured; clients that
/// report the model on transcript messages keep the message-derived path.
pub(in crate::bridge::turn) async fn capture_config_footer_model(
    handles: &TurnHandles,
    session_id: &str,
    directory: &str,
) -> Option<String> {
    let directory = (!directory.is_empty()).then_some(directory);
    let label = tokio::time::timeout(
        SESSION_INFO_TIMEOUT,
        handles.backend.current_model_label(session_id, directory),
    )
    .await
    .ok()?
    .ok()??;
    let model = tokio::time::timeout(
        SESSION_INFO_TIMEOUT,
        handles.backend.current_model_selection(session_id, directory),
    )
    .await
    .ok()?;
    let variant = model.and_then(|model| model.variant);
    if let Some(mut card) = handles.cards.card(session_id).await {
        card.acc.apply_footer_model_label(&label, variant.as_deref());
    }
    variant
}
