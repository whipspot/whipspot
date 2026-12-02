//! One UI frame, shared by the window host and the headless dump so both draw the same way.

use std::time::{Duration, Instant};

use lune_ui::input::{FrameOutput, RawInput, keymap};
use lune_ui::lunegit_dark::THEME;
use lune_ui::motion::{Cadence, MotionTier};
use lune_ui::scene::{FrameParams, Scene};
use lune_ui::shortcuts::Shortcuts;
use lune_ui::strings::{DisplayFormat, StringTable};
use lune_ui::text::TextCache;
use lune_ui::ui::{FrameConfig, Ui, UiStore};
use whipspot_core::player::PlayerHandle;

use super::WindowView;

/// The backdrop blur of the glass layers (luneterm's medium), logical px.
const BLUR_SIGMA: f32 = 8.0;
/// The backdrop saturation boost.
const BACKDROP_SATURATION: f32 = 1.8;

/// What one window keeps between frames: the retained widget state, the strings and the shortcut
/// table.
pub(super) struct UiState {
    store: UiStore,
    strings: StringTable,
    shortcuts: Shortcuts,
}

impl UiState {
    /// Fresh state for a window whose view's shortcut table is `shortcuts`.
    pub(super) fn new(shortcuts: Shortcuts) -> Self {
        Self {
            store: UiStore::default(),
            strings: StringTable::default(),
            shortcuts,
        }
    }

    /// Runs `view` over `input` and returns the scene and what the frame asks of the window; the
    /// view's own window commands are appended to the frame's.
    pub(super) fn run(
        &mut self,
        input: &RawInput,
        text: &mut TextCache,
        view: &mut dyn WindowView,
        player: &PlayerHandle,
    ) -> (Scene, FrameOutput) {
        let config = FrameConfig {
            theme: view.theme().unwrap_or(THEME),
            tier: MotionTier::Full,
            busy_cadence: Cadence::BUSY,
            strings: &self.strings,
            arg_format: &DisplayFormat,
            keymap: keymap(),
            shortcuts: &self.shortcuts,
        };
        let mut ui = Ui::begin(&mut self.store, input, config, text);
        view.frame(&mut ui, player);
        let (scene, mut out) = ui.finish();
        // `ime_area` is set while a text field has focus.
        view.fired(&out.fired, out.ime_area.is_some(), player);
        out.commands.extend(view.take_commands());
        (scene, out)
    }
}

/// The renderer's parameters for a target of `size` physical pixels at `scale`.
pub(super) fn params(size: (u32, u32), scale: f32) -> FrameParams {
    FrameParams {
        size,
        scale,
        blur_sigma: BLUR_SIGMA * scale,
        saturation: BACKDROP_SATURATION,
        ..FrameParams::default()
    }
}

/// A frame (view build plus render) longer than this is logged at debug level.
const SLOW_FRAME: Duration = Duration::from_millis(50);
/// At most one slow-frame line per this interval.
const SLOW_FRAME_LOG_EVERY: Duration = Duration::from_secs(1);

/// Logs a slow UI frame, numbers only, at most once a second (the first-play diagnosis).
#[derive(Default)]
pub(super) struct SlowFrames {
    last: Option<Instant>,
    /// Slow frames not logged since the last line.
    quiet: u32,
}

impl SlowFrames {
    /// Records one frame whose view build took `build` and whose draw and present took `draw`,
    /// finished at `now`. Returns whether a line was logged.
    pub(super) fn record(&mut self, build: Duration, draw: Duration, now: Instant) -> bool {
        if build + draw <= SLOW_FRAME {
            return false;
        }
        if self
            .last
            .is_some_and(|t| now.saturating_duration_since(t) < SLOW_FRAME_LOG_EVERY)
        {
            self.quiet = self.quiet.saturating_add(1);
            return false;
        }
        log::debug!(
            "ui frame: slow, {} ms (build {} ms, draw {} ms), {} more since the last line",
            (build + draw).as_millis(),
            build.as_millis(),
            draw.as_millis(),
            self.quiet
        );
        self.last = Some(now);
        self.quiet = 0;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slow_frames_log_at_most_once_a_second() {
        let mut s = SlowFrames::default();
        let t0 = Instant::now();
        let fast = Duration::from_millis(10);
        let slow = Duration::from_millis(45);
        assert!(!s.record(fast, fast, t0), "20 ms is not slow");
        assert!(!s.record(Duration::from_millis(25), Duration::from_millis(25), t0));
        assert!(s.record(slow, slow, t0), "90 ms is slow");
        assert!(!s.record(slow, slow, t0 + Duration::from_millis(500)));
        assert_eq!(s.quiet, 1);
        assert!(s.record(slow, slow, t0 + Duration::from_millis(1000)));
        assert_eq!(s.quiet, 0);
    }
}
