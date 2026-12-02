//! Typing prediction (docs/prediction.md): mosh's local echo, on pixels. A printable key
//! typed into a terminal is drawn at the cursor at once, before the desktop's picture shows
//! it, and dropped when it does.
//!
//! Where the cursor is and how big a cell is come from the echoes: after a printable key, a
//! frame whose damage is one small box on one row (the glyph's cell and the cursor's next to
//! it: foot damages exactly the cells it redraws) is that key's echo. Two echoes in a row,
//! one cell apart on one row, arm it: the next key is drawn in the cell after the last
//! echo. Anything else (another key, damage elsewhere or bigger, a prediction not confirmed
//! in time) disarms and erases what was drawn.
//!
//! A pure state machine, fed the keys sent and each frame's damage (desktop pixels) with
//! their times; the app draws [`Predictor::shown`].

use std::collections::VecDeque;
use std::time::{Duration, Instant};

pub type Shared = std::sync::Arc<std::sync::Mutex<Predictor>>;

/// A predicted character, and the cell (desktop x, y, w, h) it is drawn in.
#[derive(Clone, Debug, PartialEq)]
pub struct Guess {
    pub ch: char,
    pub cell: [u32; 4],
}

/// The most a cell is (desktop pixels): bigger damage isn't an echo.
const MAX_CELL: u32 = 96;
/// How long a key waits for its echo before the guessing stops.
const PATIENCE: Duration = Duration::from_millis(400);
/// Guesses in flight at most.
const MAX_AHEAD: usize = 32;

#[derive(Debug, Default)]
pub struct Predictor {
    /// Off (GLIDECAST_PREDICT=0): nothing is ever shown.
    pub off: bool,
    /// Printable keys sent and not echoed yet, with when.
    waiting: VecDeque<(char, Instant)>,
    /// The last echo's box, if the last thing that happened was an echo.
    last: Option<[u32; 4]>,
    /// The cell size learned (w, h): armed while set.
    cell: Option<(u32, u32)>,
    /// What is drawn, oldest first (each is a key in `waiting`, in order).
    guesses: VecDeque<Guess>,
    /// Counts, for the stats and the benchmark.
    pub confirmed: u64,
    pub wrong: u64,
}

impl Predictor {
    pub fn new(off: bool) -> Predictor {
        Predictor {
            off,
            ..Default::default()
        }
    }

    /// Whether it is predicting now.
    #[cfg(test)]
    pub fn armed(&self) -> bool {
        self.cell.is_some()
    }

    /// What to draw.
    pub fn shown(&self) -> impl Iterator<Item = &Guess> {
        self.guesses.iter()
    }

    fn disarm(&mut self) {
        if !self.guesses.is_empty() {
            self.wrong += 1;
        }
        self.cell = None;
        self.last = None;
        self.guesses.clear();
    }

    /// A key went to the desktop: `Some(c)` a printable character typed (no Ctrl, Alt or
    /// Super), None anything else (which disarms).
    pub fn key(&mut self, ch: Option<char>, now: Instant) {
        let Some(c) = ch.filter(|c| !c.is_control()) else {
            self.waiting.clear();
            self.disarm();
            return;
        };
        if self.waiting.len() >= MAX_AHEAD {
            self.disarm();
            self.waiting.clear();
            return;
        }
        self.waiting.push_back((c, now));
        if let (Some((w, h)), Some(last)) = (self.cell, self.last)
            && !self.off
        {
            let n = self.guesses.len() as u32 + 1;
            self.guesses.push_back(Guess {
                ch: c,
                cell: [last[0] + w * n, last[1], w, h],
            });
        }
    }

    /// When the oldest guess drawn stops waiting for its echo (then [`Predictor::expire`]).
    pub fn due(&self) -> Option<Instant> {
        if self.guesses.is_empty() {
            return None;
        }
        self.waiting.front().map(|(_, t)| *t + PATIENCE)
    }

    /// A key that waited too long for its echo stops the guessing (a password prompt, an
    /// editor in normal mode), frame or no frame. True if guesses were erased.
    pub fn expire(&mut self, now: Instant) -> bool {
        if !self
            .waiting
            .front()
            .is_some_and(|(_, t)| now.duration_since(*t) > PATIENCE)
        {
            return false;
        }
        let drawn = !self.guesses.is_empty();
        self.waiting.clear();
        self.disarm();
        drawn
    }

    /// A frame's damage (desktop x, y, w, h; None: all of it), at `now`.
    pub fn frame(&mut self, damage: Option<&[[u32; 4]]>, now: Instant) {
        // Nothing echoed in time: whatever is there isn't a terminal at a prompt.
        self.expire(now);
        let Some(rects) = damage else {
            self.disarm();
            return;
        };
        if rects.is_empty() {
            return;
        }
        let b = rects.iter().fold([u32::MAX, u32::MAX, 0, 0], |a, r| {
            [
                a[0].min(r[0]),
                a[1].min(r[1]),
                a[2].max(r[0] + r[2]),
                a[3].max(r[1] + r[3]),
            ]
        });
        let bx = [b[0], b[1], b[2] - b[0], b[3] - b[1]];
        let small = bx[3] <= MAX_CELL && bx[2] <= 4 * bx[3].max(1);
        // The cursor's own cell changing (a blinking cursor) says nothing.
        if let (Some((w, h)), Some(last)) = (self.cell, self.last)
            && self.waiting.is_empty()
            && bx[1] == last[1]
            && bx[3] == h
            && bx[0] >= last[0] + w
            && bx[0] + bx[2] <= last[0] + 2 * w + 1
        {
            return;
        }
        if !small || self.waiting.is_empty() {
            self.waiting.clear();
            self.disarm();
            return;
        }
        // An echo of the oldest key waiting.
        self.waiting.pop_front();
        match (self.cell, self.last) {
            (Some((w, h)), Some(last)) => {
                if bx[1] == last[1] && bx[3] == h && bx[0].abs_diff(last[0] + w) <= 1 {
                    if self.guesses.pop_front().is_some() {
                        self.confirmed += 1;
                    }
                    self.last = Some(bx);
                } else {
                    self.disarm();
                    self.last = Some(bx);
                }
            }
            (None, Some(last)) => {
                let d = bx[0].wrapping_sub(last[0]);
                if bx[1] == last[1] && bx[3] == last[3] && d > 0 && d <= bx[3] && bx[0] > last[0] {
                    self.cell = Some((d, bx[3]));
                }
                self.last = Some(bx);
            }
            (_, None) => self.last = Some(bx),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// foot's echo of a key typed at column `col`: the glyph's cell and the cursor's.
    fn echo(col: u32) -> Vec<[u32; 4]> {
        vec![[100 + 9 * col, 40, 18, 20]]
    }

    #[test]
    fn arms_after_two_echoes_and_predicts() {
        let t = Instant::now();
        let mut p = Predictor::new(false);
        p.key(Some('l'), t);
        assert_eq!(p.shown().count(), 0);
        p.frame(Some(&echo(0)), t);
        p.key(Some('s'), t);
        p.frame(Some(&echo(1)), t);
        assert!(p.armed());
        // Three keys before any echo: three cells after the last echo.
        for c in [' ', '-', 'l'] {
            p.key(Some(c), t);
        }
        let cells: Vec<u32> = p.shown().map(|g| g.cell[0]).collect();
        assert_eq!(cells, vec![118, 127, 136]);
        assert_eq!(p.shown().next().unwrap().cell, [118, 40, 9, 20]);
        // Their echoes confirm them one by one.
        p.frame(Some(&echo(2)), t);
        assert_eq!(p.shown().map(|g| g.ch).collect::<String>(), "-l");
        assert_eq!(p.shown().next().unwrap().cell[0], 127);
        p.frame(Some(&echo(3)), t);
        p.frame(Some(&echo(4)), t);
        assert_eq!(p.shown().count(), 0);
        assert_eq!(p.confirmed, 3);
        assert!(p.armed());
    }

    #[test]
    fn a_guess_never_echoed_expires_without_a_frame() {
        let t = Instant::now();
        let mut p = Predictor::new(false);
        p.key(Some('l'), t);
        p.frame(Some(&echo(0)), t);
        p.key(Some('s'), t);
        p.frame(Some(&echo(1)), t);
        assert_eq!(p.due(), None);
        p.key(Some('x'), t);
        assert_eq!(p.due(), Some(t + PATIENCE));
        assert!(!p.expire(t + PATIENCE / 2));
        assert_eq!(p.shown().count(), 1);
        assert!(p.expire(t + PATIENCE + Duration::from_millis(1)));
        assert_eq!(p.shown().count(), 0);
        assert!(!p.armed());
        assert_eq!(p.wrong, 1);
    }

    #[test]
    fn anything_else_disarms() {
        let t = Instant::now();
        let arm = |p: &mut Predictor| {
            p.key(Some('a'), t);
            p.frame(Some(&echo(0)), t);
            p.key(Some('b'), t);
            p.frame(Some(&echo(1)), t);
            assert!(p.armed());
        };
        // Enter: a non-printable key.
        let mut p = Predictor::new(false);
        arm(&mut p);
        p.key(Some('c'), t);
        p.key(None, t);
        assert!(!p.armed() && p.shown().count() == 0);
        // Output elsewhere, or a big change.
        let mut p = Predictor::new(false);
        arm(&mut p);
        p.key(Some('c'), t);
        p.frame(Some(&[[0, 300, 800, 400]]), t);
        assert!(!p.armed() && p.shown().count() == 0);
        assert_eq!(p.wrong, 1);
        // The echo lands somewhere else (an editor that moved the cursor).
        let mut p = Predictor::new(false);
        arm(&mut p);
        p.key(Some('c'), t);
        p.frame(Some(&echo(7)), t);
        assert!(!p.armed());
        // No echo in time (a password prompt).
        let mut p = Predictor::new(false);
        arm(&mut p);
        p.key(Some('c'), t);
        p.frame(Some(&[]), t + Duration::from_secs(1));
        assert!(!p.armed() && p.shown().count() == 0);
        // The whole picture changed.
        let mut p = Predictor::new(false);
        arm(&mut p);
        p.frame(None, t);
        assert!(!p.armed());
    }

    #[test]
    fn a_blinking_cursor_is_not_output() {
        let t = Instant::now();
        let mut p = Predictor::new(false);
        p.key(Some('a'), t);
        p.frame(Some(&echo(0)), t);
        p.key(Some('b'), t);
        p.frame(Some(&echo(1)), t);
        // The cursor's cell (column 2) blinks.
        p.frame(Some(&[[118, 40, 9, 20]]), t);
        assert!(p.armed());
        p.key(Some('c'), t);
        assert_eq!(p.shown().next().unwrap().cell[0], 118);
    }

    #[test]
    fn off_learns_but_shows_nothing() {
        let t = Instant::now();
        let mut p = Predictor::new(true);
        for c in 0..4 {
            p.key(Some('x'), t);
            p.frame(Some(&echo(c)), t);
        }
        p.key(Some('y'), t);
        assert_eq!(p.shown().count(), 0);
    }

    #[test]
    fn keys_before_arming_dont_count() {
        let t = Instant::now();
        let mut p = Predictor::new(false);
        // Echoes on different rows (output, not typing): never armed.
        p.key(Some('a'), t);
        p.frame(Some(&[[100, 40, 18, 20]]), t);
        p.key(Some('b'), t);
        p.frame(Some(&[[100, 60, 18, 20]]), t);
        assert!(!p.armed());
    }
}
