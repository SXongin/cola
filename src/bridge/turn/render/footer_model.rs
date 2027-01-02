//! Agent-owned model footer snapshot returned by a prompt submit.

use crate::bridge::handles::TurnHandles;
use crate::bridge::turn::Turn;

impl Turn {
    /// Apply the model footer snapshot captured under the prompt submit lock.
    pub(in crate::bridge::turn) async fn apply_prompt_model_footer(
        &mut self,
        handles: &TurnHandles,
        footer: &crate::backend::types::PromptModelFooter,
    ) {
        if let Some(mut card) = handles.cards.card(&self.session_id).await {
            card.acc
                .apply_footer_model_label(&footer.label, footer.variant.as_deref());
        }
        if let Some(variant) = &footer.variant {
            self.turn_variant = Some(variant.clone());
        }
    }
}
