//! The idle/browse state machine (C6, MD50). Every timing of the switch lives here and nowhere
//! else; the shell turns the frame's input into an [`Activity`] and draws what the machine says.
//!
//! Browse shows the sheet and the media control; Idle shows the now-playing view over the
//! visualiser and hides the media control with the sheet. Browse is the start state. Idle comes
//! after the pointer has left the window for [`IDLE_AFTER_LEAVE`] or after [`IDLE_AFTER_STILL`]
//! with no input (a pointer resting inside the window counts as no input), and never while nothing
//! is current, a text field has focus or a pointer button is held, nor while the user's auto-hide
//! switch is off.
//!
//! Back to Browse: a key press, a scroll or a click outside the hold zones shows it at once; a
//! pointer *move* only starts a wake that fires [`IDLE_WAKE_HOVER`] later (the pointer is not in a
//! hold zone and has not left the window by then; a pointer that has not moved since Idle began
//! never wakes). The hold zones are the caption band, the media control while shown and, in the
//! idle view, its lyrics, links and heart.
//!
//! A click on the window title toggles the view at once and holds it: no automatic switch until
//! the pointer next leaves or re-enters the window, or an input or another toggle comes.

use std::time::Duration;

use lune_ui::paint::Rect;

use crate::layout::Layout;

/// App time since an app-chosen origin (what `Ui::time` gives).
pub type Time = Duration;

/// How long the pointer must be outside the window before the view goes idle.
pub const IDLE_AFTER_LEAVE: Duration = Duration::from_secs(2);
/// How long with no input at all (the pointer resting inside the window included) before the view
/// goes idle.
pub const IDLE_AFTER_STILL: Duration = Duration::from_secs(12);
/// How long the pointer must rest outside the idle view's hold zones, after moving there, before
/// the sheet comes back (a click or key shows it at once).
pub const IDLE_WAKE_HOVER: Duration = Duration::from_secs(2);
/// The cross-fade between the two views.
pub const FADE: Duration = Duration::from_millis(250);

/// Which view is up.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mode {
    #[default]
    Browse,
    Idle,
}

/// What one frame's input and state say to the machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Activity {
    /// The pointer moved outside the neutral zones. In Idle it starts the hover wake; in Browse it
    /// restarts the still timer.
    pub moved: bool,
    /// The pointer left the window.
    pub left: bool,
    /// A key press, a scroll or a click outside the neutral zones: Browse at once.
    pub input: bool,
    /// The pointer moved, pressed or scrolled inside a neutral zone (the caption band, the media
    /// control while it is shown, the idle view's hold zones): it never wakes Browse, cancels a
    /// pending hover wake, and shows someone is there.
    pub neutral: bool,
    /// The first pointer event inside the window after the pointer left it.
    pub entered: bool,
    /// The window title was clicked: flip the view and hold it.
    pub toggle: bool,
    /// A text field has focus.
    pub text_focus: bool,
    /// A pointer button is held.
    pub button_held: bool,
    /// Something is current.
    pub has_current: bool,
    /// The user's auto-hide switch is on; when off, Browse never goes Idle on its own.
    pub auto_hide: bool,
}

/// Whether `pos` is in a neutral zone: the caption band always, the media control's panel only
/// while `media_shown` (it is hidden in the idle view, where any movement must wake Browse).
pub(crate) fn is_neutral(pos: (f32, f32), layout: &Layout, media_shown: bool) -> bool {
    layout.caption.contains(pos) || (media_shown && layout.media.contains(pos))
}

/// Whether `pos` is in one of the idle view's hold zones (the lyrics, a link, the heart), as the
/// view recorded them when it was last drawn.
pub(crate) fn in_hold(pos: (f32, f32), holds: &[Rect]) -> bool {
    holds.iter().any(|r| r.contains(pos))
}

/// The machine: the mode, the two timers and the fade bookkeeping.
#[derive(Debug, Clone, Default)]
pub struct IdleMachine {
    mode: Mode,
    /// The last time something happened (the origin of the still timer).
    last_input: Option<Time>,
    /// When the pointer left the window, until it comes back.
    left_at: Option<Time>,
    /// Whether the last update allowed an automatic switch at all (not while held).
    can_idle: bool,
    /// Idle only: when the pointer began to rest outside the hold zones (the hover wake's origin).
    wake_from: Option<Time>,
    /// A title toggle is in force: no automatic switch until a leave, a re-entry, input or another
    /// toggle.
    held: bool,
    /// The fade value when the mode last changed, and when.
    fade_from: f32,
    changed_at: Time,
}

fn target(mode: Mode) -> f32 {
    match mode {
        Mode::Browse => 0.0,
        Mode::Idle => 1.0,
    }
}

impl IdleMachine {
    pub fn new() -> Self {
        Self::default()
    }

    /// The mode now.
    #[cfg(test)]
    fn mode(&self) -> Mode {
        self.mode
    }

    fn set_mode(&mut self, mode: Mode, now: Time) {
        if mode != self.mode {
            self.wake_from = None;
            self.fade_from = self.fade(now);
            self.changed_at = now;
            self.mode = mode;
        }
    }

    /// Feeds one frame at app time `now`; returns the mode to draw.
    pub fn update(&mut self, now: Time, a: Activity) -> Mode {
        self.last_input.get_or_insert(now);
        if (a.left || a.entered) && a.auto_hide {
            // The hold lasts until the pointer next leaves or re-enters. With the eye off nothing
            // switches by itself, so a leave or a re-entry has nothing to end: only input,
            // another toggle, no current track or a focused field does.
            self.held = false;
        }
        if a.moved || a.input || a.neutral {
            self.last_input = Some(now);
            self.left_at = None;
        }
        if a.left {
            self.left_at = Some(now);
            self.wake_from = None;
        }
        if a.neutral {
            // Entering a hold zone cancels a pending hover wake.
            self.wake_from = None;
        }
        if a.toggle && a.has_current && !a.text_focus {
            let to = match self.mode {
                Mode::Browse => Mode::Idle,
                Mode::Idle => Mode::Browse,
            };
            self.set_mode(to, now);
            self.held = true;
            self.wake_from = None;
            self.left_at = None;
            self.last_input = Some(now);
            self.can_idle = false;
            return self.mode;
        }
        if a.input {
            // Explicit input always shows the sheet and ends a hold.
            self.set_mode(Mode::Browse, now);
            self.held = false;
        }
        self.can_idle =
            a.auto_hide && a.has_current && !a.text_focus && !a.button_held && !self.held;
        if !a.has_current || a.text_focus {
            self.held = false;
            self.set_mode(Mode::Browse, now);
            self.last_input = Some(now);
            return self.mode;
        }
        if !a.auto_hide && !self.held {
            // Idle is not for this state (the user switched it off): the sheet comes back, and
            // the timers start over.
            self.set_mode(Mode::Browse, now);
            self.last_input = Some(now);
            return self.mode;
        }
        if a.button_held {
            // A drag (the ring's seek) keeps whichever view it started on.
            self.last_input = Some(now);
            return self.mode;
        }
        if self.held {
            return self.mode;
        }
        match self.mode {
            Mode::Browse => {
                let last = self.last_input.unwrap_or(now);
                let leave_due = self.left_at.is_some_and(|t| now >= t + IDLE_AFTER_LEAVE);
                let still_due = now >= last + IDLE_AFTER_STILL;
                if leave_due || still_due {
                    self.set_mode(Mode::Idle, now);
                }
            }
            Mode::Idle => {
                // A move outside the hold zones starts the wake once; later moves do not restart
                // it, and a pointer that has not moved since Idle began never starts it.
                if a.moved && !a.neutral && self.wake_from.is_none() {
                    self.wake_from = Some(now);
                }
                if self.wake_from.is_some_and(|t| now >= t + IDLE_WAKE_HOVER) {
                    self.set_mode(Mode::Browse, now);
                    self.last_input = Some(now);
                }
            }
        }
        self.mode
    }

    /// The next time the mode may switch on its own: to Idle from Browse, or back to Browse from
    /// Idle once the hover wake runs; `None` when no switch is pending or the state the last
    /// update saw allows none (held, blocked). The shell asks for a repaint then.
    pub fn deadline(&self) -> Option<Time> {
        if !self.can_idle {
            return None;
        }
        if self.mode == Mode::Idle {
            return self.wake_from.map(|t| t + IDLE_WAKE_HOVER);
        }
        let still = self.last_input.map(|t| t + IDLE_AFTER_STILL);
        let leave = self.left_at.map(|t| t + IDLE_AFTER_LEAVE);
        match (still, leave) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// The cross-fade at `now`: 0 is Browse fully shown, 1 is Idle fully shown.
    pub fn fade(&self, now: Time) -> f32 {
        let to = target(self.mode);
        let t = if FADE.is_zero() {
            1.0
        } else {
            (now.saturating_sub(self.changed_at).as_secs_f32() / FADE.as_secs_f32()).clamp(0.0, 1.0)
        };
        let eased = t * t * (3.0 - 2.0 * t);
        self.fade_from + (to - self.fade_from) * eased
    }

    /// Whether the fade is still moving at `now` (the shell then repaints).
    pub fn fading(&self, now: Time) -> bool {
        (self.fade(now) - target(self.mode)).abs() > 0.001
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: fn(u64) -> Time = Duration::from_secs;

    /// The still delay in whole seconds (the tests step in seconds).
    fn still() -> u64 {
        IDLE_AFTER_STILL.as_secs()
    }

    /// The hover wake delay in whole seconds.
    fn wake() -> u64 {
        IDLE_WAKE_HOVER.as_secs()
    }

    /// A machine in Idle at `S(still())`.
    fn idle_machine() -> IdleMachine {
        let mut m = IdleMachine::new();
        m.update(S(0), playing());
        assert_eq!(m.update(S(still()), playing()), Mode::Idle);
        m
    }

    fn moved() -> Activity {
        Activity {
            moved: true,
            ..playing()
        }
    }

    fn neutral() -> Activity {
        Activity {
            neutral: true,
            ..playing()
        }
    }

    fn toggle() -> Activity {
        Activity {
            toggle: true,
            ..playing()
        }
    }

    fn playing() -> Activity {
        Activity {
            has_current: true,
            auto_hide: true,
            ..Activity::default()
        }
    }

    #[test]
    fn i6_the_media_control_is_neutral_only_while_shown() {
        let l = Layout::new(Rect::new(0.0, 0.0, 1440.0, 900.0));
        let in_media = (l.media.x + 10.0, l.media.y + 10.0);
        let in_caption = (200.0, 10.0);
        let in_sheet = (400.0, 300.0);
        assert!(is_neutral(in_media, &l, true));
        assert!(
            !is_neutral(in_media, &l, false),
            "hidden: a move wakes Browse"
        );
        assert!(is_neutral(in_caption, &l, true) && is_neutral(in_caption, &l, false));
        assert!(!is_neutral(in_sheet, &l, true) && !is_neutral(in_sheet, &l, false));
        // Through the machine: a non-neutral move in Idle starts the hover wake.
        let mut m = IdleMachine::new();
        m.update(S(0), playing());
        assert_eq!(m.update(S(still()), playing()), Mode::Idle);
        let moved = Activity {
            moved: !is_neutral(in_media, &l, false),
            neutral: is_neutral(in_media, &l, false),
            ..playing()
        };
        assert_eq!(m.update(S(still() + 1), moved), Mode::Idle);
        assert_eq!(m.update(S(still() + 1 + wake()), playing()), Mode::Browse);
    }

    #[test]
    fn i7_a_hold_zone_is_found_from_the_recorded_rects() {
        use lune_ui::paint::Rect;
        let zones = [
            Rect::new(10.0, 10.0, 50.0, 20.0),
            Rect::new(100.0, 100.0, 40.0, 40.0),
        ];
        assert!(in_hold((20.0, 20.0), &zones));
        assert!(in_hold((120.0, 120.0), &zones));
        assert!(!in_hold((80.0, 80.0), &zones));
        assert!(!in_hold((20.0, 20.0), &[]));
    }

    #[test]
    fn i1_the_delays_are_twelve_and_two_seconds() {
        // Twelve seconds with the pointer resting inside; leaving is quicker still.
        assert_eq!(IDLE_AFTER_STILL, S(12));
        assert_eq!(IDLE_AFTER_LEAVE, S(2));
        assert_eq!(IDLE_WAKE_HOVER, S(2));
        assert_eq!(IDLE_WAKE_HOVER.subsec_nanos(), 0);
        assert!(IDLE_AFTER_LEAVE < IDLE_AFTER_STILL);
        assert_eq!(
            IDLE_AFTER_STILL.subsec_nanos(),
            0,
            "the tests step in seconds"
        );
    }

    #[test]
    fn i1_starts_in_browse_and_idles_after_still() {
        let mut m = IdleMachine::new();
        assert_eq!(m.mode(), Mode::Browse);
        assert_eq!(m.update(S(0), playing()), Mode::Browse);
        assert_eq!(m.update(S(still() - 1), playing()), Mode::Browse);
        assert_eq!(m.deadline(), Some(S(still())));
        assert_eq!(m.update(S(still()), playing()), Mode::Idle);
        assert_eq!(m.deadline(), None);
    }

    #[test]
    fn i1_a_pointer_resting_inside_the_window_idles_after_the_delay() {
        // One move, then nothing (the pointer stays inside: no `left`): idle `still` seconds on.
        let mut m = IdleMachine::new();
        let moved = Activity {
            moved: true,
            ..playing()
        };
        assert_eq!(m.update(S(10), moved), Mode::Browse);
        assert_eq!(m.update(S(10 + still() - 1), playing()), Mode::Browse);
        assert_eq!(m.deadline(), Some(S(10 + still())));
        assert_eq!(m.update(S(10 + still()), playing()), Mode::Idle);
        // A fresh key or click wakes it at once; a move only starts the hover wake.
        let key = Activity {
            input: true,
            ..playing()
        };
        assert_eq!(m.update(S(20 + still()), key), Mode::Browse);
    }

    #[test]
    fn i1_leaving_idles_after_two_seconds() {
        let mut m = IdleMachine::new();
        m.update(S(0), playing());
        let left = Activity {
            left: true,
            ..playing()
        };
        assert_eq!(m.update(S(1), left), Mode::Browse);
        let due = 1 + IDLE_AFTER_LEAVE.as_secs();
        assert_eq!(m.deadline(), Some(S(due)));
        assert_eq!(m.update(S(due - 1), playing()), Mode::Browse);
        assert_eq!(m.update(S(due), playing()), Mode::Idle);
    }

    #[test]
    fn i1_a_move_in_idle_starts_the_hover_wake_and_input_wakes_at_once() {
        let mut m = IdleMachine::new();
        m.update(S(0), playing());
        assert_eq!(m.update(S(still() + 1), playing()), Mode::Idle);
        // The old rule (a move wakes at once) is gone: the move starts a wake, which comes due
        // IDLE_WAKE_HOVER later and resets the still timer from there.
        let t = still() + 2;
        assert_eq!(m.update(S(t), moved()), Mode::Idle);
        assert_eq!(m.deadline(), Some(S(t + wake())));
        assert_eq!(m.update(S(t + wake() - 1), playing()), Mode::Idle);
        assert_eq!(m.update(S(t + wake()), playing()), Mode::Browse);
        let t = t + wake();
        assert_eq!(m.update(S(t + still() - 1), playing()), Mode::Browse);
        assert_eq!(m.update(S(t + still()), playing()), Mode::Idle);
        // A key press and a click or scroll (`input`) wake at once.
        let key = Activity {
            input: true,
            ..playing()
        };
        assert_eq!(m.update(S(t + still() + 1), key), Mode::Browse);
    }

    #[test]
    fn i1_neutral_moves_do_not_wake() {
        let mut m = IdleMachine::new();
        m.update(S(0), playing());
        assert_eq!(m.update(S(still() + 1), playing()), Mode::Idle);
        let neutral = Activity {
            neutral: true,
            ..playing()
        };
        assert_eq!(m.update(S(still() + 2), neutral), Mode::Idle);
        assert_eq!(m.update(S(still() + 10), neutral), Mode::Idle);
    }

    #[test]
    fn i1_neutral_activity_restarts_the_still_timer_in_browse() {
        let mut m = IdleMachine::new();
        m.update(S(0), playing());
        let neutral = Activity {
            neutral: true,
            ..playing()
        };
        let t = still() - 1;
        assert_eq!(m.update(S(t), neutral), Mode::Browse);
        assert_eq!(m.update(S(t + still() - 1), playing()), Mode::Browse);
        assert_eq!(m.update(S(t + still()), playing()), Mode::Idle);
    }

    #[test]
    fn i1_blockers_never_go_idle() {
        let blocked = [
            Activity {
                text_focus: true,
                ..playing()
            },
            Activity {
                button_held: true,
                ..playing()
            },
            Activity {
                auto_hide: false,
                ..playing()
            },
            Activity::default(),
        ];
        for a in blocked {
            let mut m = IdleMachine::new();
            m.update(S(0), a);
            assert_eq!(m.update(S(100), a), Mode::Browse, "{a:?}");
            assert_eq!(m.deadline(), None, "{a:?}");
            let left = Activity { left: true, ..a };
            m.update(S(101), left);
            assert_eq!(m.update(S(200), a), Mode::Browse, "{a:?}");
        }
    }

    #[test]
    fn i1_switching_auto_hide_off_brings_the_sheet_back_and_on_starts_the_timer() {
        let mut m = IdleMachine::new();
        m.update(S(0), playing());
        assert_eq!(m.update(S(still()), playing()), Mode::Idle);
        let off = Activity {
            auto_hide: false,
            ..playing()
        };
        assert_eq!(m.update(S(still() + 1), off), Mode::Browse);
        assert_eq!(m.deadline(), None);
        // Switched on again: the delay counts from the last frame it was off.
        let t = 1000;
        assert_eq!(m.update(S(t), off), Mode::Browse);
        assert_eq!(m.update(S(t + 1), playing()), Mode::Browse);
        assert_eq!(m.update(S(t + still() - 1), playing()), Mode::Browse);
        assert_eq!(m.update(S(t + still()), playing()), Mode::Idle);
    }

    #[test]
    fn i1_nothing_current_pulls_idle_back() {
        let mut m = IdleMachine::new();
        m.update(S(0), playing());
        assert_eq!(m.update(S(still() + 1), playing()), Mode::Idle);
        assert_eq!(m.update(S(still() + 2), Activity::default()), Mode::Browse);
    }

    #[test]
    fn i1_a_held_button_keeps_the_view_it_started_on() {
        let mut m = IdleMachine::new();
        m.update(S(0), playing());
        assert_eq!(m.update(S(still() + 1), playing()), Mode::Idle);
        let held = Activity {
            button_held: true,
            ..playing()
        };
        assert_eq!(m.update(S(still() + 2), held), Mode::Idle);
    }

    #[test]
    fn i1_the_fade_runs_over_fade_and_reverses_from_where_it_is() {
        let t0 = S(still());
        let mut m = IdleMachine::new();
        m.update(S(0), playing());
        assert_eq!(m.fade(S(1)), 0.0);
        m.update(t0, playing());
        assert_eq!(m.mode(), Mode::Idle);
        assert!(m.fading(t0));
        assert_eq!(m.fade(t0), 0.0);
        let half = t0 + FADE / 2;
        assert!((m.fade(half) - 0.5).abs() < 1e-3);
        assert_eq!(m.fade(t0 + FADE), 1.0);
        assert!(!m.fading(t0 + S(1)));
        // A wake half way back starts from the half-way value.
        let mut m = IdleMachine::new();
        m.update(S(0), playing());
        m.update(t0, playing());
        let key = Activity {
            input: true,
            ..playing()
        };
        m.update(half, key);
        assert!((m.fade(half) - 0.5).abs() < 1e-3);
        assert_eq!(m.fade(half + FADE), 0.0);
    }

    // --- the hover wake (D2, D4)

    #[test]
    fn i7_the_wake_runs_once_and_further_moves_do_not_restart_it() {
        let mut m = idle_machine();
        let t = still() + 1;
        assert_eq!(m.update(S(t), moved()), Mode::Idle);
        assert_eq!(m.update(S(t + 1), moved()), Mode::Idle);
        assert_eq!(
            m.deadline(),
            Some(S(t + wake())),
            "not pushed back by the second move"
        );
        assert_eq!(m.update(S(t + wake()), moved()), Mode::Browse);
    }

    #[test]
    fn i7_entering_a_hold_zone_or_leaving_the_window_cancels_the_wake() {
        for cancel in [
            neutral(),
            Activity {
                left: true,
                ..playing()
            },
        ] {
            let mut m = idle_machine();
            let t = still() + 1;
            m.update(S(t), moved());
            assert_eq!(m.update(S(t + 1), cancel), Mode::Idle);
            assert_eq!(m.deadline(), None, "{cancel:?}");
            assert_eq!(m.update(S(t + 10), playing()), Mode::Idle, "{cancel:?}");
            // A new move outside starts it again, from there.
            assert_eq!(m.update(S(t + 11), moved()), Mode::Idle);
            assert_eq!(m.update(S(t + 11 + wake()), playing()), Mode::Browse);
        }
    }

    #[test]
    fn i7_a_resting_pointer_never_wakes_idle_and_there_is_no_ping_pong() {
        let mut m = idle_machine();
        // Nothing moved since Idle began: no wake, however long.
        assert_eq!(m.deadline(), None);
        assert_eq!(m.update(S(still() + 100), playing()), Mode::Idle);
        // After a wake the still timer starts over: Idle again only after `still` more seconds.
        let t = still() + 200;
        m.update(S(t), moved());
        assert_eq!(m.update(S(t + wake()), playing()), Mode::Browse);
        let t = t + wake();
        assert_eq!(m.update(S(t + still() - 1), playing()), Mode::Browse);
        assert_eq!(m.update(S(t + still()), playing()), Mode::Idle);
        // And then rests: no wake without a move.
        assert_eq!(m.update(S(t + still() + 50), playing()), Mode::Idle);
    }

    #[test]
    fn i7_input_wakes_at_once_in_both_modes_and_a_hold_zone_press_is_neutral() {
        let mut m = idle_machine();
        // d: a press inside a hold zone is neutral: no switch.
        assert_eq!(m.update(S(still() + 1), neutral()), Mode::Idle);
        let key = Activity {
            input: true,
            ..playing()
        };
        assert_eq!(m.update(S(still() + 2), key), Mode::Browse);
        assert_eq!(m.update(S(still() + 3), key), Mode::Browse);
    }

    // --- the title toggle (D5, D6)

    #[test]
    fn i7_a_toggle_flips_at_once_both_ways_and_holds() {
        let mut m = IdleMachine::new();
        m.update(S(0), playing());
        assert_eq!(m.update(S(1), toggle()), Mode::Idle);
        assert_eq!(m.deadline(), None, "held: nothing is due");
        // Held: still time, moves and a long rest change nothing.
        assert_eq!(m.update(S(2), moved()), Mode::Idle);
        assert_eq!(m.update(S(2 + wake() + still()), playing()), Mode::Idle);
        assert_eq!(m.update(S(100 + still()), moved()), Mode::Idle);
        assert_eq!(m.update(S(200 + still()), toggle()), Mode::Browse);
        // Held on Browse: the still timer does not idle it.
        assert_eq!(m.update(S(300 + 2 * still()), playing()), Mode::Browse);
        assert_eq!(m.deadline(), None);
    }

    #[test]
    fn i7_a_hold_ends_on_a_leave_a_re_entry_or_input() {
        // Leave: the hold ends and the leave delay applies from there.
        let mut m = IdleMachine::new();
        m.update(S(0), playing());
        m.update(S(1), toggle());
        m.update(S(2), toggle());
        let left = Activity {
            left: true,
            ..playing()
        };
        assert_eq!(m.update(S(10), left), Mode::Browse);
        assert_eq!(m.deadline(), Some(S(10 + IDLE_AFTER_LEAVE.as_secs())));
        assert_eq!(
            m.update(S(10 + IDLE_AFTER_LEAVE.as_secs()), playing()),
            Mode::Idle
        );
        // Re-entry: held on Browse, then the first inside event ends it; the still timer counts.
        let mut m = IdleMachine::new();
        m.update(S(0), playing());
        m.update(S(1), toggle());
        m.update(S(2), toggle());
        let entered = Activity {
            entered: true,
            moved: true,
            ..playing()
        };
        assert_eq!(m.update(S(3), entered), Mode::Browse);
        assert_eq!(m.update(S(3 + still()), playing()), Mode::Idle);
        // Input: a toggled Idle view is left at once.
        let mut m = IdleMachine::new();
        m.update(S(0), playing());
        assert_eq!(m.update(S(1), toggle()), Mode::Idle);
        let key = Activity {
            input: true,
            ..playing()
        };
        assert_eq!(m.update(S(2), key), Mode::Browse);
        // ...and the hold is over: the still timer idles it again.
        assert_eq!(m.update(S(2 + still()), playing()), Mode::Idle);
    }

    // The eye off means no automatic switching at all: a title toggle to the now-playing view
    // stays through leaves, re-entries and any time until input or another toggle.
    #[test]
    fn i7_with_auto_hide_off_a_toggled_idle_view_stays_through_a_leave_and_a_re_entry() {
        let off = Activity {
            auto_hide: false,
            ..playing()
        };
        let mut m = IdleMachine::new();
        m.update(S(0), off);
        let t = Activity {
            toggle: true,
            ..off
        };
        assert_eq!(m.update(S(1), t), Mode::Idle);
        let left = Activity { left: true, ..off };
        assert_eq!(
            m.update(S(2), left),
            Mode::Idle,
            "the leave changes nothing"
        );
        assert_eq!(
            m.update(S(30), off),
            Mode::Idle,
            "not after the leave delay either"
        );
        let entered = Activity {
            entered: true,
            ..off
        };
        assert_eq!(m.update(S(31), entered), Mode::Idle, "nor the re-entry");
        assert_eq!(m.update(S(200), off), Mode::Idle, "nor any still time");
        assert_eq!(m.deadline(), None, "no switch is due");
        // Input ends it, and the eye-off rule then keeps the library up.
        let key = Activity { input: true, ..off };
        assert_eq!(m.update(S(201), key), Mode::Browse);
        assert_eq!(m.update(S(400), off), Mode::Browse);
        // With the eye on the same sequence ends the hold at the leave, as D6 says.
        let on = playing();
        let mut m = IdleMachine::new();
        m.update(S(0), on);
        let toggle = Activity { toggle: true, ..on };
        assert_eq!(m.update(S(1), toggle), Mode::Idle);
        assert_eq!(
            m.update(S(2), toggle),
            Mode::Browse,
            "back to the library, held"
        );
        m.update(S(3), Activity { left: true, ..on });
        assert_eq!(
            m.update(S(6), on),
            Mode::Idle,
            "the leave ended the hold: 2 s later it idles"
        );
    }

    #[test]
    fn i7_a_toggle_works_with_auto_hide_off_and_waits_for_something_current() {
        let off = Activity {
            auto_hide: false,
            ..playing()
        };
        let mut m = IdleMachine::new();
        m.update(S(0), off);
        let t = Activity {
            toggle: true,
            ..off
        };
        assert_eq!(m.update(S(1), t), Mode::Idle);
        assert_eq!(
            m.update(S(50), off),
            Mode::Idle,
            "held, though the eye is off"
        );
        assert_eq!(m.update(S(51), t), Mode::Browse);
        assert_eq!(m.update(S(200), off), Mode::Browse);
        // Nothing current, or a text field focused: no toggle.
        for blocked in [
            Activity {
                toggle: true,
                has_current: false,
                ..playing()
            },
            Activity {
                toggle: true,
                text_focus: true,
                ..playing()
            },
        ] {
            let mut m = IdleMachine::new();
            m.update(S(0), playing());
            assert_eq!(m.update(S(1), blocked), Mode::Browse, "{blocked:?}");
            assert_eq!(m.update(S(2), playing()), Mode::Browse, "{blocked:?}");
        }
    }

    #[test]
    fn i7_a_toggled_idle_view_with_nothing_current_comes_back() {
        let mut m = IdleMachine::new();
        m.update(S(0), playing());
        assert_eq!(m.update(S(1), toggle()), Mode::Idle);
        assert_eq!(m.update(S(2), Activity::default()), Mode::Browse);
        // The hold went with it.
        assert_eq!(m.update(S(3), playing()), Mode::Browse);
        assert_eq!(m.update(S(3 + still()), playing()), Mode::Idle);
    }

    #[test]
    fn i7_a_link_click_in_idle_is_input_and_shows_the_sheet() {
        // The shell turns a clicked link into `input` (`NativeUi::wake`); the press itself was in
        // a hold zone (neutral), so only that input switches.
        let mut m = idle_machine();
        assert_eq!(m.update(S(still() + 1), neutral()), Mode::Idle);
        let click = Activity {
            input: true,
            ..playing()
        };
        assert_eq!(m.update(S(still() + 1), click), Mode::Browse);
    }
}
