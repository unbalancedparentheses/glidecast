//! How far a strip drag (feature::STRIP) has really moved niri's picture, measured on the
//! captured frames instead of guessed from their timing.
//!
//! niri moves every tile of the workspace by the same whole number of pixels while its view
//! is dragged (positions are rounded to physical pixels), so a few rows of a frame are the
//! same rows of the frame before, shifted sideways (the wallpaper and the bar stay; most of a
//! row is windows). [`Tracker`] keeps those rows of the last frame, finds each new frame's
//! shift against them (near what the timing says, [`glidecast_proto::strip::Log::shown`]),
//! and adds it up from the picture the drag began on. Edges (a pixel unlike its left
//! neighbour, both compared) are what is compared: flat runs (a terminal's background)
//! match any shift.
//! When the match is weak (most of the view changing on its own), the frame keeps the
//! timing's tag and the next one is measured against it.

use glidecast_proto::wire::StripTag;

use crate::capture::Capturer;

/// The rows read: this many bands of [`BAND`] rows, spread over the middle of the picture.
const BANDS: u32 = 3;
const BAND: u32 = 2;
/// Shifts tried around what the timing says (pixels each way).
const REACH: i32 = 160;
/// At most this many edge pixels compared per frame.
const SAMPLES: usize = 6000;
/// A shift is taken when at least this share of the edges compared match exactly, and
/// clearly more than any shift a couple of pixels away from it.
const GOOD: f64 = 0.5;
const CLEAR: f64 = 0.15;

pub struct Tracker {
    gesture: Option<u8>,
    /// The rows of the last frame measured (B, G, R, X as u32), and how much of the drag it
    /// shows (measured), and what its timing said.
    rows: Option<Vec<Vec<u32>>>,
    shown: f32,
    timing: f32,
    width: u32,
    ys: Vec<u32>,
}

/// What one frame's measurement gave (for the log, through Debug).
#[allow(dead_code)]
#[derive(Debug, Clone, Copy)]
pub enum Measured {
    /// Shifted by this much from the frame before, matching this share of edges.
    Shift(i32, f64),
    /// No clear match: the timing's tag.
    Timing,
    /// The drag was let go before this was drawn: all of it.
    Ended,
}

impl Tracker {
    pub fn new((w, h): (u32, u32)) -> Tracker {
        let ys = (0..BANDS)
            .flat_map(|b| {
                let y = h * (2 * b + 1) / (2 * BANDS);
                (0..BAND).map(move |i| (y + i).min(h - 1))
            })
            .collect();
        Tracker {
            gesture: None,
            rows: None,
            shown: 0.0,
            timing: 0.0,
            width: w,
            ys,
        }
    }

    fn read(&self, cap: &Capturer) -> Option<Vec<Vec<u32>>> {
        self.ys
            .iter()
            .map(|&y| {
                let px = cap.read([0, y, self.width, 1])?;
                Some(
                    px.as_chunks::<4>()
                        .0
                        .iter()
                        .map(|p| u32::from_le_bytes(*p) & 0x00ff_ffff)
                        .collect(),
                )
            })
            .collect()
    }

    /// A drag `gesture` began: the last picture captured (from before it moved anything)
    /// is where it starts.
    pub fn begin(&mut self, cap: &Capturer, gesture: u8) {
        self.gesture = Some(gesture);
        self.rows = self.read(cap);
        self.shown = 0.0;
        self.timing = 0.0;
    }

    /// The gesture measured now.
    pub fn gesture(&self) -> Option<u8> {
        self.gesture
    }

    /// The frame just captured, which the timing says shows `timing` of the drag (the
    /// totals sent so far between `range`): what it really shows.
    pub fn frame(
        &mut self,
        cap: &Capturer,
        timing: StripTag,
        range: (f32, f32),
        ended: bool,
    ) -> (StripTag, Measured) {
        if ended {
            // Drawn after the drag was let go: all of it (what moves on is niri's settling).
            self.rows = None;
            return (timing, Measured::Ended);
        }
        if self.gesture != Some(timing.gesture) {
            return (timing, Measured::Timing);
        }
        let cur = self.read(cap);
        let mut out = (timing, Measured::Timing);
        if let (Some(prev), Some(cur)) = (&self.rows, &cur) {
            let guess = (timing.total - self.timing).round() as i32;
            if let Some((d, share)) = best_shift(prev, cur, guess) {
                let total = (self.shown + d as f32).clamp(range.0, range.1);
                out = (
                    StripTag {
                        gesture: timing.gesture,
                        total,
                    },
                    Measured::Shift(d, share),
                );
            }
        }
        self.shown = out.0.total;
        self.timing = timing.total;
        self.rows = cur;
        out
    }
}

/// The sideways shift `d` (cur[x] = prev[x - d]) of rows `cur` against `prev`, looked for
/// within [`REACH`] of `guess`: the shift and the share of edges it matches, if clear.
pub fn best_shift(prev: &[Vec<u32>], cur: &[Vec<u32>], guess: i32) -> Option<(i32, f64)> {
    let w = cur.first()?.len() as i32;
    // Edges of the current rows: a pixel unlike its left neighbour.
    let mut edges: Vec<(usize, i32)> = vec![];
    for (r, row) in cur.iter().enumerate() {
        for x in 1..row.len() {
            if row[x] != row[x - 1] {
                edges.push((r, x as i32));
            }
        }
    }
    if edges.len() < 64 {
        return None;
    }
    let step = edges.len().div_ceil(SAMPLES);
    let edges: Vec<(usize, i32)> = edges.into_iter().step_by(step).collect();
    let lo = (guess - REACH).max(-(w * 3 / 4));
    let hi = (guess + REACH).min(w * 3 / 4);
    let mut scores: Vec<(i32, f64)> = Vec::with_capacity((hi - lo + 1).max(0) as usize);
    for d in lo..=hi {
        let (mut n, mut hit) = (0u32, 0u32);
        for &(r, x) in &edges {
            // The edge itself: the pixel and its left neighbour (one alone matches a shift a
            // pixel off as well, inside a run).
            let from = x - d;
            if from < 1 || from >= w {
                continue;
            }
            let (p, c) = (&prev[r], &cur[r]);
            n += 1;
            hit += (p[from as usize] == c[x as usize] && p[from as usize - 1] == c[x as usize - 1])
                as u32;
        }
        if n >= 64 {
            scores.push((d, f64::from(hit) / f64::from(n)));
        }
    }
    let &(d, best) = scores.iter().max_by(|a, b| a.1.total_cmp(&b.1))?;
    let runner = scores
        .iter()
        .filter(|s| (s.0 - d).abs() > 2)
        .map(|s| s.1)
        .fold(0.0, f64::max);
    (best >= GOOD && best - runner >= CLEAR).then_some((d, best))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A row of "text": pseudo-random runs, a still band (wallpaper) at both ends.
    fn row(w: usize, seed: u32, shift: i32) -> Vec<u32> {
        let at = |x: i32| -> u32 {
            let mut v = (x as u32).wrapping_mul(2_654_435_761) ^ seed;
            v ^= v >> 13;
            if v % 5 < 2 { 0x202020 } else { v & 0xffffff }
        };
        (0..w as i32)
            .map(|x| {
                if x < 40 || x >= w as i32 - 40 {
                    0x203040
                } else {
                    at((x - shift) / 3)
                }
            })
            .collect()
    }

    #[test]
    fn finds_the_shift_near_the_guess() {
        let prev: Vec<_> = (0..6).map(|s| row(1920, s, 0)).collect();
        for d in [0, 7, -33, 120, 300] {
            let cur: Vec<_> = (0..6).map(|s| row(1920, s, d)).collect();
            // The timing is off by up to ~100 px.
            let (got, share) = best_shift(&prev, &cur, d + 90).unwrap();
            assert_eq!(got, d, "share {share}");
        }
    }

    #[test]
    fn no_answer_for_unrelated_rows() {
        let prev: Vec<_> = (0..6).map(|s| row(1920, s, 0)).collect();
        let cur: Vec<_> = (0..6).map(|s| row(1920, s + 100, 0)).collect();
        assert_eq!(best_shift(&prev, &cur, 0), None);
    }
}
