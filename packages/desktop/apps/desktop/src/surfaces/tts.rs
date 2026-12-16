//! Desktop host adapter for `opencode-feature-tts` (`features/tts`).

pub use opencode_feature_tts::*;

use opencode_kernel::{Feature, KernelBuilder, Slot};

use crate::App;

pub(crate) static TTS: Slot<TtsState> = Slot::new();

impl TtsHost for App {
    fn state(&self) -> &TtsState {
        self.kernel.slots.get(&TTS)
    }

    fn state_mut(&mut self) -> &mut TtsState {
        self.kernel.slots.get_mut(&TTS)
    }
}

/// Kernel feature registration for Text to Speech.
pub struct TtsFeature;

impl Feature<App> for TtsFeature {
    fn id(&self) -> &'static str {
        "feature.tts"
    }

    fn register(&self, builder: &mut KernelBuilder<App>) {
        builder.register_slot(&TTS);
        // Pick the stage matching this poll's inputs/consumers and chain `.after("<dep>")` if it
        // shares state with another system in the same stage.
        builder.schedule(crate::tick::stage::INGEST_LOCAL, "tts.poll", |s, _, tx| poll(s, tx));
        // Register commands, modal overlays, or Escape layers here without editing central switchboards:
        // builder.add_command(opencode_kernel::CommandEntry::<App>::from_key(...));
        // builder.register_overlay(opencode_kernel::OverlayRegistration::<App>::dialog("dialog.tts", crate::overlays::layer::DIALOG, ...));
        // builder.register_escape_layer(opencode_kernel::EscapeLayer::new("escape.tts", crate::overlays::escape_band::PAGE_POPOVER, ...));
    }
}
