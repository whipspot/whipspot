//! The request pacer (D5 of liked-cache). Spotify's Development Mode quota counts requests over
//! a short window, so every request of one [`super::WebApi`] starts at least [`MIN_GAP`] after the
//! one before it (a 401 retry included), and a long walk of pages waits [`BULK_GAP`] between
//! pages. This file is the pure policy; the sleeping is injected (see `WebApi::build`).

use std::{
    future::Future,
    pin::Pin,
    sync::Arc,
    time::{Duration, Instant},
};

/// The least time between the starts of two requests.
pub const MIN_GAP: Duration = Duration::from_millis(250);
/// The pause between the pages of a background walk (a first fill, a reload).
pub const BULK_GAP: Duration = Duration::from_secs(1);

/// Sleeps for a duration; tokio's sleep in production, a recorder in tests.
pub type Sleeper = Arc<dyn Fn(Duration) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

/// Tokio's sleep. A zero wait returns at once without yielding.
pub fn tokio_sleeper() -> Sleeper {
    Arc::new(|d| {
        Box::pin(async move {
            if !d.is_zero() {
                tokio::time::sleep(d).await;
            }
        })
    })
}

/// When the next request may start: slots are handed out in order, `gap` apart.
#[derive(Debug, Default)]
pub struct Pacer {
    next: Option<Instant>,
}

impl Pacer {
    /// The start time of a request that wants to go at `now`: `now` itself when nothing is
    /// queued ahead of it, else the first free slot. The slot after it is `gap` later.
    pub fn reserve(&mut self, now: Instant, gap: Duration) -> Instant {
        let start = self.next.map_or(now, |n| n.max(now));
        self.next = Some(start + gap);
        start
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slots_are_one_gap_apart_and_idle_time_resets_them() {
        let mut p = Pacer::default();
        let t0 = Instant::now();
        let g = Duration::from_millis(250);
        assert_eq!(p.reserve(t0, g), t0);
        assert_eq!(p.reserve(t0, g), t0 + g);
        assert_eq!(p.reserve(t0, g), t0 + 2 * g);
        // Idle for longer than the queue: the next one starts at once.
        let later = t0 + Duration::from_secs(10);
        assert_eq!(p.reserve(later, g), later);
        // A reservation made a little after the last start still waits for the slot.
        assert_eq!(p.reserve(later + g / 2, g), later + g);
    }

    #[test]
    fn a_zero_gap_never_waits() {
        let mut p = Pacer::default();
        let t0 = Instant::now();
        for _ in 0..3 {
            assert_eq!(p.reserve(t0, Duration::ZERO), t0);
        }
    }
}
