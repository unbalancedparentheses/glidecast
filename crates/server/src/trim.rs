//! The video's bitrate during motion, frame by frame.
//!
//! A VAAPI encoder takes a new bitrate only by starting again, with a keyframe, so the
//! encoder's own target changes only when the screen goes still (session.rs). Meanwhile its
//! VBR overshoots on content that changes everywhere (a terminal flooding text: ~45 Mbit/s
//! asked for 2, docs/benchmark.md), and on a weak link capture was held back instead: few
//! frames, late. A QP offset on the whole picture (a region of interest, honoured per frame,
//! encode.rs) cuts the bits at once, no keyframe: about half per 6 QP. This measures what the
//! encoder makes (keyframes aside: they are sent reliably and bounded on their own) over the
//! last [`WINDOW`] and moves the offset towards the link's target every [`STEP`]: up by what
//! the excess asks (6 QP per doubling, a little under, at most [`UP`] at a time), and up when
//! capture was held back for the link (a tenth of the step or more: the encoder's rate then
//! can't exceed the link's, the frame rate falls instead); down by one while well under the
//! target and not held back.
//!
//! Off unless GLIDECAST_TRIM=1: on a 5 Mbit/s link with a terminal flooding text it made
//! things worse (the same 12 frames a second, capture to received p95 0.3 -> 1.1 s), though
//! the offset itself works (+12 QP halves this content's bits offline; docs/benchmark.md).

use std::collections::VecDeque;
use std::time::{Duration, Instant};

const WINDOW: Duration = Duration::from_millis(500);
const STEP: Duration = Duration::from_millis(250);
/// The most QP a step adds, and in all (beyond ~+15 text is unreadable: +20 measured 22 dB).
const UP: f64 = 4.0;
const MAX: f64 = 15.0;

pub struct Trim {
    frames: VecDeque<(Instant, usize)>,
    offset: f64,
    last: Instant,
    /// Capture held back for the link since the last step.
    held: Duration,
    on: bool,
}

impl Trim {
    /// GLIDECAST_TRIM=1 turns it on.
    pub fn new() -> Trim {
        Trim {
            frames: VecDeque::new(),
            offset: 0.0,
            last: Instant::now(),
            held: Duration::ZERO,
            on: std::env::var("GLIDECAST_TRIM").as_deref() == Ok("1"),
        }
    }

    /// A frame encoded, of `bytes`.
    pub fn frame(&mut self, now: Instant, bytes: usize, keyframe: bool) {
        if !keyframe {
            self.frames.push_back((now, bytes));
        }
    }

    /// Capture waited `d` for the link to drain.
    pub fn held(&mut self, d: Duration) {
        self.held += d;
    }

    /// The QP offset for the next frame, the link's target being `target` bit/s.
    pub fn offset(&mut self, now: Instant, target: u64) -> i32 {
        if !self.on || target == 0 {
            return 0;
        }
        while self
            .frames
            .front()
            .is_some_and(|&(t, _)| now.duration_since(t) > WINDOW)
        {
            self.frames.pop_front();
        }
        let since = now.duration_since(self.last);
        if since >= STEP {
            self.last = now;
            let held = self.held.as_secs_f64() / since.as_secs_f64();
            self.held = Duration::ZERO;
            let bytes: usize = self.frames.iter().map(|&(_, b)| b).sum();
            let rate = bytes as f64 * 8.0 / WINDOW.as_secs_f64();
            let excess = (rate / target as f64).log2();
            let was = self.offset;
            if excess > 0.15 || held > 0.1 {
                let up = (excess.max(0.0) * 6.0 * 0.7).max(2.0 + 8.0 * held.min(1.0));
                self.offset = (self.offset + up.min(UP)).min(MAX);
            } else if excess < -0.5 && held < 0.02 {
                self.offset = (self.offset - 1.0).max(0.0);
            }
            if verbose() && (was.round() != self.offset.round()) {
                eprintln!(
                    "glidecast-server: trim: {:.1} Mbit/s for {:.1}, held {:.0}%: QP +{:.0}",
                    rate / 1e6,
                    target as f64 / 1e6,
                    held * 100.0,
                    self.offset
                );
            }
        }
        self.offset.round() as i32
    }
}

fn verbose() -> bool {
    std::env::var_os("GLIDECAST_VERBOSE").is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An encoder making `per_frame(offset)` bytes at 60 fps, a target of 2 Mbit/s.
    fn run(per_frame: impl Fn(i32) -> usize, secs: u64) -> (i32, f64) {
        let mut t = Trim::new();
        t.on = true;
        let start = Instant::now();
        let mut off = 0;
        let mut bytes = 0;
        let n = secs * 60;
        for i in 0..n {
            let now = start + Duration::from_micros(i * 16_667);
            off = t.offset(now, 2_000_000);
            let b = per_frame(off);
            if i >= n - 60 {
                bytes += b;
            }
            t.frame(now, b, false);
        }
        (off, bytes as f64 * 8.0 / 1e6)
    }

    #[test]
    fn settles_near_the_target() {
        // 10 Mbit/s at offset 0, halving every 6 QP: 2 Mbit/s at about +14.
        let (off, mbit) = run(|o| (20_800.0 * 0.5f64.powf(o as f64 / 6.0)) as usize, 10);
        assert!((11..=15).contains(&off), "offset {off}");
        assert!(mbit < 3.0, "{mbit} Mbit/s");
    }

    #[test]
    fn nothing_when_under() {
        let (off, _) = run(|_| 2_000, 5);
        assert_eq!(off, 0);
    }

    #[test]
    fn held_back_is_too_much() {
        let mut t = Trim::new();
        t.on = true;
        let start = Instant::now();
        let mut off = 0;
        for i in 0..(60 * 2) {
            let now = start + Duration::from_micros(i * 16_667);
            off = t.offset(now, 2_000_000);
            t.frame(now, 3_000, false);
            t.held(Duration::from_millis(8));
        }
        assert!(off >= 14, "offset {off}");
    }

    #[test]
    fn comes_back_down() {
        let mut t = Trim::new();
        t.on = true;
        t.offset = 10.0;
        let start = Instant::now();
        let mut off = 10;
        for i in 0..(60 * 5) {
            let now = start + Duration::from_micros(i * 16_667);
            off = t.offset(now, 2_000_000);
            t.frame(now, 500, false);
        }
        assert_eq!(off, 0);
    }
}
