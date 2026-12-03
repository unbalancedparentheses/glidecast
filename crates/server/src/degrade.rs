//! Degrading in order on a weak link (ROADMAP phase 6), instead of stuttering. When the link
//! can't carry what is captured, capture waits for the pacer to drain (session.rs) and the
//! frames that do go out come at uneven times, each late. Instead, one step at a time: the
//! overview slower, then off (it only shows what lies outside the view); then the main
//! stream's frame rate capped (60, 30, 15); then its resolution (3/4, 1/2: a new size
//! restarts the encoder, a keyframe, so it comes last).
//!
//! The signal is how long capture was held back by the pacer's backlog: over a quarter of a
//! second in two windows in a row is a link that can't keep up, and a step down (four for a
//! smaller picture). A step back up comes
//! after a while without that ([`UP_AFTER`]), twice as long each time the step up had to be
//! undone soon after (as a sender probing for bandwidth backs off), up to [`UP_MAX`].

use std::time::{Duration, Instant};

/// One rung of the ladder: the overview's frames a second (0: none), the main stream's at
/// most, and its resolution, as a share of what the client asked for.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Step {
    pub overview_fps: u32,
    pub fps: u32,
    pub scale: f64,
}

const STEPS: [Step; 8] = [
    Step {
        overview_fps: 10,
        fps: u32::MAX,
        scale: 1.0,
    },
    Step {
        overview_fps: 2,
        fps: u32::MAX,
        scale: 1.0,
    },
    Step {
        overview_fps: 0,
        fps: u32::MAX,
        scale: 1.0,
    },
    Step {
        overview_fps: 0,
        fps: 60,
        scale: 1.0,
    },
    Step {
        overview_fps: 0,
        fps: 30,
        scale: 1.0,
    },
    Step {
        overview_fps: 0,
        fps: 15,
        scale: 1.0,
    },
    Step {
        overview_fps: 0,
        fps: 15,
        scale: 0.75,
    },
    Step {
        overview_fps: 0,
        fps: 15,
        scale: 0.5,
    },
];

/// Held back this long in a [`WINDOW`]: behind.
const BEHIND: Duration = Duration::from_millis(250);
const WINDOW: Duration = Duration::from_secs(1);
/// A step up after this long without falling behind, at first; doubled each time a step up
/// is undone within [`UP_FAILED`]; at most [`UP_MAX`]; back to the first after [`UP_MAX`]
/// spent at one step.
pub const UP_AFTER: Duration = Duration::from_secs(3);
const UP_FAILED: Duration = Duration::from_secs(4);
pub const UP_MAX: Duration = Duration::from_secs(30);
/// A step up out of a lower resolution waits at least this long: each change of size is a new
/// encoder and a keyframe, which on the weak link that asked for it costs more than the
/// resolution gives back (measured: 75% -> 50% -> 75% within seconds, 9 keyframes in 40 s).
const RES_UP: Duration = Duration::from_secs(15);
/// And a step down to a lower resolution only after this many windows in a row behind (the
/// frame rate's steps had their chance).
const RES_DOWN: u32 = 4;
/// Any step down: this many windows in a row behind.
const DOWN: u32 = 2;

pub struct Ladder {
    level: usize,
    /// The main stream's own cap (the client's display, the output's), to skip steps that
    /// would change nothing.
    max_fps: u32,
    /// Held back this window, and when it started; the last window that fell behind.
    held: Duration,
    since: Instant,
    last_behind: Instant,
    /// The last change, whether it was a step up, and how long to wait before the next one.
    changed: Instant,
    went_up: bool,
    up_after: Duration,
    /// Windows in a row that fell behind (a smaller resolution needs [`RES_DOWN`]).
    streak: u32,
    /// Off: GLIDECAST_DEGRADE=0.
    on: bool,
}

impl Ladder {
    pub fn new(max_fps: u32) -> Ladder {
        Ladder {
            level: 0,
            max_fps,
            held: Duration::ZERO,
            since: Instant::now(),
            last_behind: Instant::now(),
            changed: Instant::now(),
            went_up: false,
            up_after: UP_AFTER,
            streak: 0,
            on: std::env::var_os("GLIDECAST_DEGRADE").is_none_or(|v| v != "0"),
        }
    }

    pub fn step(&self) -> Step {
        STEPS[self.level]
    }

    /// The main stream's frames a second now.
    pub fn fps(&self) -> u32 {
        self.max_fps.min(self.step().fps)
    }

    /// Capture was held back this long by the link.
    pub fn held(&mut self, d: Duration) {
        self.held += d;
    }

    /// Once per loop: a step down if the link fell behind this window, or up after a while
    /// without. Returns the new step when it changed. `overview`: whether there is an
    /// overview to slow down (steps that change nothing are skipped).
    pub fn tick(&mut self, now: Instant, overview: bool) -> Option<Step> {
        if !self.on {
            return None;
        }
        let behind = self.held >= BEHIND;
        if !behind && now.duration_since(self.since) < WINDOW {
            return None;
        }
        self.held = Duration::ZERO;
        self.since = now;
        let was = self.level;
        self.streak = if behind { self.streak + 1 } else { 0 };
        let need = if STEPS
            .get(self.level + 1)
            .is_some_and(|s| s.scale < self.step().scale)
        {
            RES_DOWN
        } else {
            DOWN
        };
        if behind && self.streak < need {
            // Not yet: a burst (a keyframe) holds capture back for a window too; a link that
            // can't keep up does so window after window (and a smaller picture, the costly
            // step, waits longer).
            self.last_behind = now;
        } else if behind {
            self.last_behind = now;
            if self.went_up && now.duration_since(self.changed) < UP_FAILED {
                self.up_after = (self.up_after * 2).min(UP_MAX);
            }
            while self.level + 1 < STEPS.len() {
                self.level += 1;
                if self.differs(self.level - 1, overview) {
                    break;
                }
            }
            self.went_up = false;
        } else if self.level > 0
            && now.duration_since(self.changed.max(self.last_behind))
                >= if STEPS[self.level].scale < 1.0 {
                    self.up_after.max(RES_UP)
                } else {
                    self.up_after
                }
        {
            while self.level > 0 {
                self.level -= 1;
                if self.differs(self.level + 1, overview) {
                    break;
                }
            }
            self.went_up = true;
        } else if now.duration_since(self.changed) >= UP_MAX {
            self.up_after = UP_AFTER;
        }
        if self.level == was {
            return None;
        }
        self.changed = now;
        Some(self.step())
    }

    /// Whether `self.level` changes anything against `other`.
    fn differs(&self, other: usize, overview: bool) -> bool {
        let (a, b) = (STEPS[self.level], STEPS[other]);
        (overview && a.overview_fps != b.overview_fps)
            || self.max_fps.min(a.fps) != self.max_fps.min(b.fps)
            || a.scale != b.scale
    }

    pub fn describe(s: Step) -> String {
        format!(
            "overview {}, {}, resolution {:.0}%",
            match s.overview_fps {
                0 => "off".to_string(),
                10 => "at full rate".to_string(),
                n => format!("at {n} fps"),
            },
            if s.fps == u32::MAX {
                "frames uncapped".to_string()
            } else {
                format!("at most {} fps", s.fps)
            },
            s.scale * 100.0
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    /// One window at `now`, behind or not.
    fn window(l: &mut Ladder, now: Instant, behind: bool, overview: bool) -> Option<Step> {
        if behind {
            l.held(BEHIND);
        }
        l.tick(now, overview)
    }

    fn ladder(max_fps: u32) -> Ladder {
        let mut l = Ladder::new(max_fps);
        l.on = true;
        l
    }

    #[test]
    fn in_order_and_back() {
        let t = Instant::now();
        let mut l = ladder(120);
        // Behind every second: a step from the second window on, overview first, then frame
        // rate, then resolution.
        let mut seen = vec![];
        for i in 1..=12 {
            if let Some(s) = window(&mut l, t + secs(i), true, true) {
                seen.push((i, s.overview_fps, l.fps(), s.scale));
            }
        }
        assert_eq!(
            seen,
            [
                (2, 2, 120, 1.0),
                (3, 0, 120, 1.0),
                (4, 0, 60, 1.0),
                (5, 0, 30, 1.0),
                (6, 0, 15, 1.0),
                (7, 0, 15, 0.75),
                (8, 0, 15, 0.5)
            ]
        );
        // Up again after UP_AFTER without falling behind; out of a lower resolution only
        // after RES_UP.
        let quiet = t + secs(12);
        assert_eq!(window(&mut l, quiet + UP_AFTER, false, true), None);
        let s = window(&mut l, quiet + RES_UP, false, true).unwrap();
        assert_eq!(s.scale, 0.75);
    }

    #[test]
    fn one_window_behind_is_a_burst() {
        let t = Instant::now();
        let mut l = ladder(120);
        assert_eq!(window(&mut l, t + secs(1), true, true), None);
        assert_eq!(window(&mut l, t + secs(2), false, true), None);
        assert_eq!(window(&mut l, t + secs(3), true, true), None);
        assert!(window(&mut l, t + secs(4), true, true).is_some());
    }

    #[test]
    fn steps_that_change_nothing_are_skipped() {
        let t = Instant::now();
        // A 60 Hz client and no overview: straight to 30 fps.
        let mut l = ladder(60);
        window(&mut l, t + secs(1), true, false);
        window(&mut l, t + secs(2), true, false).unwrap();
        assert_eq!(l.fps(), 30);
    }

    #[test]
    fn a_failed_step_up_waits_longer() {
        let t = Instant::now();
        let mut l = ladder(120);
        window(&mut l, t + secs(1), true, false);
        window(&mut l, t + secs(2), true, false).unwrap(); // down
        window(&mut l, t + secs(2) + UP_AFTER, false, false).unwrap(); // up
        let back = t + secs(3) + UP_AFTER;
        window(&mut l, back, true, false);
        window(&mut l, back + secs(1), true, false).unwrap(); // undone at once
        let back = back + secs(1);
        assert_eq!(window(&mut l, back + UP_AFTER, false, false), None);
        assert!(window(&mut l, back + UP_AFTER * 2, false, false).is_some());
    }
}
