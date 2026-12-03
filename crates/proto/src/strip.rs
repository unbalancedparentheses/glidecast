//! Dragging niri's strip (`feature::STRIP`): which part of a drag a captured picture shows.
//!
//! The server moves niri's view by moving the pointer (niri's Mod + middle-button drag), and
//! notes when each movement went to the compositor. A picture presented at time P was drawn
//! about one refresh before (niri draws right after a vblank for the next one), so it shows
//! the movements sent before P minus a refresh interval: that total goes with the frame
//! ([`crate::wire::StripTag`]), and the client draws its picture shifted by what it has sent
//! since, following the finger at once instead of a round trip later.
//!
//! That timing is only a guess (off by a steady 30-100 px in a nested niri, whose frame times
//! aren't vblanks): the server measures each picture's actual shift where it can
//! (crates/server/src/shift.rs) and tags frames with that; this is the fallback.

use std::collections::VecDeque;

use crate::wire::StripTag;

/// How long after a drag ends its frames are still tagged: niri settles on a column with an
/// animation, and the client needs a frame showing the whole drag to stop shifting.
pub const TAIL_US: u64 = 1_000_000;

/// The movements of the current drag, as they went to the compositor.
#[derive(Default, Debug)]
pub struct Log {
    /// (when, gesture, total so far): the first of a gesture is its start (total 0).
    moves: VecDeque<(u64, u8, f32)>,
    /// When the drag was let go.
    ended: Option<u64>,
}

impl Log {
    /// A drag starts at `t_us` (nothing moved yet).
    pub fn begin(&mut self, t_us: u64, gesture: u8) {
        self.moves.clear();
        self.moves.push_back((t_us, gesture, 0.0));
        self.ended = None;
    }

    /// The drag has moved `total` so far, sent at `t_us`.
    pub fn moved(&mut self, t_us: u64, total: f32) {
        let Some(&(_, g, _)) = self.moves.back() else {
            return;
        };
        self.moves.push_back((t_us, g, total));
        // A minute of drag at 1 kHz at most: the oldest no frame will ask about go.
        if self.moves.len() > 60_000 {
            self.moves.pop_front();
        }
    }

    pub fn end(&mut self, t_us: u64) {
        if !self.moves.is_empty() {
            self.ended = Some(t_us);
        }
    }

    /// The drag going on (or let go less than [`TAIL_US`] ago): its gesture.
    pub fn gesture(&self) -> Option<u8> {
        self.moves.front().map(|m| m.1)
    }

    /// The totals sent so far, least and most (0 included: where the drag began).
    pub fn range(&self) -> (f32, f32) {
        self.moves
            .iter()
            .fold((0.0f32, 0.0f32), |(lo, hi), m| (lo.min(m.2), hi.max(m.2)))
    }

    /// A picture presented at `presented_us` was drawn after the drag was let go: it shows
    /// all of the drag (and niri's own settling after it).
    pub fn after_end(&self, presented_us: u64, frame_us: u64) -> bool {
        self.ended
            .is_some_and(|e| presented_us.saturating_sub(frame_us) >= e)
    }

    /// The newest movement sent: when, and the total then.
    pub fn newest(&self) -> Option<(u64, f32)> {
        self.moves.back().map(|m| (m.0, m.2))
    }

    /// What a picture presented at `presented_us` shows of the drag, drawn `frame_us` (one
    /// refresh) before that: None if it shows none of it (from before it, or long after).
    pub fn shown(&mut self, presented_us: u64, frame_us: u64) -> Option<StripTag> {
        if let Some(e) = self.ended
            && presented_us > e + TAIL_US
        {
            self.moves.clear();
            self.ended = None;
            return None;
        }
        let drawn = presented_us.saturating_sub(frame_us);
        self.moves
            .iter()
            .rev()
            .find(|m| m.0 <= drawn)
            .map(|&(_, gesture, total)| StripTag { gesture, total })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_picture_shows_what_went_a_refresh_before_it() {
        let mut l = Log::default();
        assert_eq!(l.shown(1000, 7000), None);
        l.begin(10_000, 4);
        l.moved(12_000, 30.0);
        l.moved(20_000, 80.0);
        // Drawn before the drag began: none of it.
        assert_eq!(l.shown(15_000, 7000), None);
        // Drawn at 13 ms: the move at 12 ms.
        assert_eq!(
            l.shown(20_000, 7000),
            Some(StripTag {
                gesture: 4,
                total: 30.0
            })
        );
        assert_eq!(l.shown(27_000, 7000).unwrap().total, 80.0);
        l.end(30_000);
        assert_eq!(l.shown(500_000, 7000).unwrap().total, 80.0);
        // Long after the end: untagged, and forgotten.
        assert_eq!(l.shown(30_000 + TAIL_US + 1, 7000), None);
        assert_eq!(l.shown(20_000, 7000), None);
    }

    #[test]
    fn a_new_drag_starts_over() {
        let mut l = Log::default();
        l.begin(0, 1);
        l.moved(1000, 50.0);
        l.end(2000);
        l.begin(3000, 2);
        assert_eq!(
            l.shown(20_000, 7000),
            Some(StripTag {
                gesture: 2,
                total: 0.0
            })
        );
    }

    #[test]
    fn range_and_end() {
        let mut l = Log::default();
        assert_eq!(l.gesture(), None);
        l.begin(0, 3);
        l.moved(1000, 120.0);
        l.moved(2000, -40.0);
        assert_eq!(l.gesture(), Some(3));
        assert_eq!(l.range(), (-40.0, 120.0));
        assert!(!l.after_end(10_000, 7000));
        l.end(5000);
        assert!(!l.after_end(10_000, 7000));
        assert!(l.after_end(12_000, 7000));
    }
}
