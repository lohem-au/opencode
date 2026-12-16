//! Text to Speech feature crate (`features/tts`).
//!
//! Keep the host boundary object-safe (`dyn TtsHost`) so `apps/desktop` does not
//! re-monomorphize this crate's codegen, and keep per-window state in
//! `opencode_kernel::StateSlots` instead of adding fields to `struct App`.
//! Desktop wires `TtsHost` and `Feature<App>` in `apps/desktop/src/surfaces/tts.rs`;
//! the footer controls live in `session-view` and reach the engine through
//! `TimelineHost::speak` / `stop_speaking` / `set_tts_speed`.

mod engine;

pub use engine::{set_speed, speak, stop};

/// Per-window TTS state: which message is being read aloud and the current
/// speed multiplier. `speaking` is set by the speak command before synthesis
/// starts (the button shows its stop state immediately, as Desktop does) and
/// cleared by [`poll`] when the player exits or fails.
#[derive(Debug)]
pub struct TtsState {
    /// ID of the message currently being read aloud, if any.
    pub speaking: Option<String>,
    /// Current speed multiplier (1.0 normal, up to 2.0 fast).
    pub speed: f32,
}

impl Default for TtsState {
    fn default() -> Self {
        Self { speaking: None, speed: 1.0 }
    }
}

/// Object-safe host boundary implemented by the desktop adapter (`apps/desktop/src/surfaces/tts.rs`).
pub trait TtsHost: opencode_kernel::AppEnv + opencode_kernel::AppFeedback + opencode_kernel::AppOverlays {
    fn state(&self) -> &TtsState;
    fn state_mut(&mut self) -> &mut TtsState;
}

/// Non-generic per-frame poll wired into `opencode_kernel::Phase::Ingest`.
///
/// Folds engine events into [`TtsState`]: a finished or failed reading clears
/// `speaking` so the footer button reverts. Returns `true` when state changed
/// and the window should redraw.
pub fn poll(host: &mut dyn TtsHost, tx: &mut rune::Tx) -> bool {
    let mut changed = false;
    for event in engine::drain() {
        match event {
            engine::Event::Done | engine::Event::Failed => {
                host.state_mut().speaking = None;
                changed = true;
            }
        }
    }
    if changed {
        tx.instant();
    }
    changed
}