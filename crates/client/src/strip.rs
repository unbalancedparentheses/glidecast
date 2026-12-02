//! A sideways swipe, fitted, drags niri's strip (feature::STRIP), drawn locally at once.
//!
//! The server drags niri's view as niri's own Mod + middle-button drag does, by as many
//! desktop pixels as the fingers moved, and tags each frame of the drag with how much of it
//! its picture shows. The client draws the newest picture shifted by the rest (what it has
//! sent since), so the strip follows the fingers on this frame, not a round trip later;
//! each new picture takes over more of the way, and once the fingers (and their momentum)
//! stop, niri settles on a column and the picture is niri's own again.

use std::time::{Duration, Instant};

use glidecast_proto::wire::StripTag;
use winit::event::TouchPhase;

/// After the fingers lift, momentum may follow: wait this long for it before letting go.
const LIFT_GRACE: Duration = Duration::from_millis(120);
/// No scroll for this long ends a drag that never said it ended (no phases).
const IDLE: Duration = Duration::from_millis(250);
/// After letting go, the shift stays until a picture shows the whole drag, or this long.
const SETTLE: Duration = Duration::from_secs(1);

/// What to send: `Sender::strip_drag(gesture, end, total)`.
pub type Send = (u8, bool, f64);

#[derive(Debug)]
struct Drag {
    gesture: u8,
    /// Desktop pixels sent so far (positive: the picture moves right).
    sent: f64,
    /// How much of it the picture drawn shows.
    shown: f64,
    /// When the fingers lifted (momentum may still come), when it was let go, and the last
    /// scroll.
    lifted: Option<Instant>,
    ended: Option<Instant>,
    last: Instant,
}

#[derive(Default, Debug)]
pub struct Strip {
    drag: Option<Drag>,
    gesture: u8,
}

impl Strip {
    /// A drag is taking the scrolls (not yet let go).
    pub fn dragging(&self) -> bool {
        self.drag.as_ref().is_some_and(|d| d.ended.is_none())
    }

    /// A scroll of `dx` desktop pixels in `phase`: starts a drag, or goes on with this one.
    pub fn scroll(&mut self, dx: f64, phase: TouchPhase, now: Instant) -> Option<Send> {
        if !self.dragging() {
            self.gesture = self.gesture.wrapping_add(1);
            self.drag = Some(Drag {
                gesture: self.gesture,
                sent: 0.0,
                shown: 0.0,
                lifted: None,
                ended: None,
                last: now,
            });
        }
        let d = self.drag.as_mut().unwrap();
        d.last = now;
        d.lifted = match phase {
            TouchPhase::Ended | TouchPhase::Cancelled => Some(now),
            _ => None,
        };
        if dx == 0.0 || !dx.is_finite() {
            return None;
        }
        d.sent += dx;
        Some((d.gesture, false, d.sent))
    }

    /// A new main picture, with what it shows of a drag.
    pub fn picture(&mut self, tag: Option<StripTag>) {
        if let (Some(d), Some(t)) = (&mut self.drag, tag)
            && t.gesture == d.gesture
        {
            d.shown = f64::from(t.total);
        }
    }

    /// How much of the drag going on the picture drawn shows.
    pub fn shown(&self) -> f64 {
        self.drag.as_ref().map_or(0.0, |d| d.shown)
    }

    /// How far to shift the picture (desktop pixels): what was sent and it doesn't show yet.
    pub fn offset(&self) -> f64 {
        self.drag.as_ref().map_or(0.0, |d| d.sent - d.shown)
    }

    /// Let go when the fingers and their momentum are done; forget the drag once a picture
    /// shows all of it. What to send, and when to look again.
    pub fn tick(&mut self, now: Instant) -> (Option<Send>, Option<Instant>) {
        let Some(d) = &mut self.drag else {
            return (None, None);
        };
        if let Some(e) = d.ended {
            if (d.sent - d.shown).abs() < 0.5 || now >= e + SETTLE {
                self.drag = None;
                return (None, None);
            }
            return (None, Some(e + SETTLE));
        }
        let due = d.lifted.map_or(d.last + IDLE, |l| l + LIFT_GRACE);
        if now < due {
            return (None, Some(due));
        }
        d.ended = Some(now);
        (Some((d.gesture, true, d.sent)), Some(now + SETTLE))
    }

    /// Let go at once (the window lost the pointer, the view changed).
    pub fn end(&mut self, now: Instant) -> Option<Send> {
        let d = self.drag.as_mut()?;
        if d.ended.is_some() {
            return None;
        }
        d.ended = Some(now);
        Some((d.gesture, true, d.sent))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tag(gesture: u8, total: f32) -> Option<StripTag> {
        Some(StripTag { gesture, total })
    }

    #[test]
    fn the_picture_follows_the_fingers_until_niri_catches_up() {
        let t = Instant::now();
        let mut s = Strip::default();
        assert_eq!(s.offset(), 0.0);
        assert_eq!(
            s.scroll(30.0, TouchPhase::Started, t),
            Some((1, false, 30.0))
        );
        assert_eq!(s.scroll(20.0, TouchPhase::Moved, t), Some((1, false, 50.0)));
        // Nothing shown yet: the whole way locally.
        assert_eq!(s.offset(), 50.0);
        s.picture(None);
        assert_eq!(s.offset(), 50.0);
        s.picture(tag(1, 30.0));
        assert_eq!(s.offset(), 20.0);
        // Another drag's frame says nothing about this one.
        s.picture(tag(0, 50.0));
        assert_eq!(s.offset(), 20.0);
    }

    #[test]
    fn let_go_after_the_momentum_and_forgotten_when_shown() {
        let t = Instant::now();
        let ms = |n| t + Duration::from_millis(n);
        let mut s = Strip::default();
        s.scroll(40.0, TouchPhase::Moved, t);
        s.scroll(0.0, TouchPhase::Ended, ms(10));
        // Momentum comes within the grace: still the same drag.
        assert_eq!(s.tick(ms(50)).0, None);
        assert_eq!(
            s.scroll(10.0, TouchPhase::Started, ms(60)),
            Some((1, false, 50.0))
        );
        s.scroll(0.0, TouchPhase::Ended, ms(100));
        assert_eq!(s.tick(ms(219)).0, None);
        assert_eq!(s.tick(ms(220)).0, Some((1, true, 50.0)));
        assert!(!s.dragging());
        // Shifted until a picture shows all of it.
        assert_eq!(s.offset(), 50.0);
        s.picture(tag(1, 50.0));
        assert_eq!(s.offset(), 0.0);
        assert_eq!(s.tick(ms(230)), (None, None));
        // The next swipe is another drag.
        assert_eq!(
            s.scroll(5.0, TouchPhase::Started, ms(300)),
            Some((2, false, 5.0))
        );
    }

    #[test]
    fn no_phases_end_after_a_pause() {
        let t = Instant::now();
        let mut s = Strip::default();
        s.scroll(10.0, TouchPhase::Moved, t);
        assert_eq!(s.tick(t + IDLE).0, Some((1, true, 10.0)));
        // A picture that never comes: the shift goes after a while.
        assert_eq!(s.tick(t + IDLE + SETTLE).1, None);
        assert_eq!(s.offset(), 0.0);
    }
}

/// `--bench`'s sideways swipes (key f0000004): GLIDECAST_BENCH_DRAG points (600, to the
/// right; alternate ones go back) over GLIDECAST_BENCH_DRAG_MS (400), then the fingers lift.
/// Measured per drag: the swipe to the picture moving here (drawn shifted) and to niri's
/// own picture moving (the first frame showing some of it); during it, how far the drawn
/// picture is ahead of niri's (the shift); after the lift, to niri's picture showing all
/// of it.
#[derive(Default)]
pub struct Bench {
    /// The drag going on: when it started, points made so far, its direction, when it lifted.
    now: Option<(Instant, f64, f64, Option<Instant>)>,
    count: u32,
    /// GLIDECAST_DRAG_DUMP=DIR: the desktop texture before each of the first drags and at
    /// each new picture of it, named by what the picture shows (to check that against the
    /// picture's real shift).
    dumped: (u32, f64),
    sampled: Option<Instant>,
    local: Vec<f64>,
    real: Vec<f64>,
    ahead: Vec<f64>,
    settled: Vec<f64>,
}

fn env_f64(name: &str, default: f64) -> f64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

impl Bench {
    pub fn start(&mut self, now: Instant) {
        let dir = if self.count.is_multiple_of(2) {
            1.0
        } else {
            -1.0
        };
        self.count += 1;
        self.now = Some((now, 0.0, dir, None));
    }

    pub fn going(&self) -> bool {
        self.now.is_some()
    }

    /// The next scroll (points, phase) of the drag going on, if it's time for one.
    pub fn step(&mut self, now: Instant) -> Option<(f64, TouchPhase)> {
        let (start, made, dir, lifted) = self.now.as_mut()?;
        if lifted.is_some() {
            return None;
        }
        let (points, ms) = (
            env_f64("GLIDECAST_BENCH_DRAG", 600.0),
            env_f64("GLIDECAST_BENCH_DRAG_MS", 400.0),
        );
        let t = now.duration_since(*start).as_secs_f64() * 1000.0;
        if t >= ms {
            *lifted = Some(now);
            return Some(((points - *made) * *dir, TouchPhase::Ended));
        }
        let to = points * t / ms;
        let dx = to - *made;
        *made = to;
        let phase = if dx == to {
            TouchPhase::Started
        } else {
            TouchPhase::Moved
        };
        Some((dx * *dir, phase))
    }

    /// A frame drawn.
    pub fn drawn(&mut self, now: Instant, strip: &Strip, renderer: &crate::render::Renderer) {
        let Some((start, _, _, lifted)) = self.now else {
            return;
        };
        if let Ok(dir) = std::env::var("GLIDECAST_DRAG_DUMP")
            && self.count <= 2
        {
            let shown = strip.shown();
            let name = if self.dumped.0 != self.count {
                Some(format!("{dir}/{}-ref.ppm", self.count))
            } else if shown != self.dumped.1 {
                Some(format!("{dir}/{}-{shown:.0}.ppm", self.count))
            } else {
                None
            };
            if let Some(name) = name {
                self.dumped = (self.count, shown);
                if let Err(e) = renderer.dump(&name) {
                    eprintln!("glidecast: dump: {e}");
                }
            }
        }
        let ms = now.duration_since(start).as_secs_f64() * 1000.0;
        let n = self.count as usize;
        if self.local.len() < n && strip.offset() != 0.0 {
            self.local.push(ms);
        }
        if self.real.len() < n && strip.shown() != 0.0 {
            self.real.push(ms);
        }
        // One sample per 120 Hz frame at most (a window nobody sees can draw much faster).
        if lifted.is_none()
            && self.local.len() == n
            && self
                .sampled
                .is_none_or(|t| now.duration_since(t) >= Duration::from_millis(8))
        {
            self.sampled = Some(now);
            self.ahead.push(strip.offset().abs());
        }
        if let Some(l) = lifted
            && strip.drag.is_none()
        {
            self.settled
                .push(now.duration_since(l).as_secs_f64() * 1000.0);
            self.now = None;
        }
    }

    /// Done with the drag going on (it never settled).
    pub fn give_up(&mut self) {
        self.now = None;
    }

    pub fn report(&mut self) {
        if self.count == 0 {
            return;
        }
        if std::env::var_os("GLIDECAST_VERBOSE").is_some() {
            println!(
                "bench strip: per drag: moving here {:?}, niri's picture moving {:?}, settled {:?} ms",
                self.local, self.real, self.settled
            );
        }
        let q = |v: &mut Vec<f64>, x: f64| {
            v.sort_by(f64::total_cmp);
            v.get(((v.len().max(1) - 1) as f64 * x).round() as usize)
                .map(|v| (v * 10.0).round() / 10.0)
        };
        println!(
            "bench strip: {} drags; swipe to the picture moving here p50 {:?} ms (max {:?}); to niri's picture moving p50 {:?} ms (max {:?}); drawn ahead of niri's picture p50 {:?} px, p95 {:?}, max {:?} (desktop pixels, {} frames); lift to niri's picture showing all of it p50 {:?} ms ({} of {})",
            self.count,
            q(&mut self.local, 0.5),
            q(&mut self.local, 1.0),
            q(&mut self.real, 0.5),
            q(&mut self.real, 1.0),
            q(&mut self.ahead, 0.5),
            q(&mut self.ahead, 0.95),
            q(&mut self.ahead, 1.0),
            self.ahead.len(),
            q(&mut self.settled, 0.5),
            self.settled.len(),
            self.count,
        );
    }
}
