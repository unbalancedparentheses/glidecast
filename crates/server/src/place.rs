//! Where a single window is on the screen, for the pointer (feature::WINDOW_POINTER).
//!
//! niri 26.04 says where a window is only if it floats (`tile_pos_in_workspace_view`); a
//! tiled one's place depends on the view's scroll and on what the bars take, which IPC
//! doesn't give. Its window cast does, exactly, but only through the pointer: cast with
//! cursor metadata, each buffer niri queues says where the pointer is in the window's picture
//! while it is over the window (and that it isn't, otherwise), and niri queues one whenever
//! that changes. The server puts the pointer where it wants it, so the window's picture
//! starts at (where the pointer was put) − (where niri says it is in the picture).
//!
//! - [`Places`]: what the casts say (a sample per buffer, from the window threads), where
//!   the pointer was put (the input thread), and niri's events that may have moved windows;
//!   a window's place is *sure* when samples agreed with the pointer since the last such
//!   event.
//! - [`place`]: put the pointer on point `p` of a window's picture, for real: aim at where the
//!   window was, or at points it probably covers ([`guesses`]), and read back where niri puts
//!   the pointer in the picture, until niri says it is on `p`. The window moving meanwhile
//!   (niri scrolling it on screen) costs more rounds, not a wrong place. For a click, a window
//!   not found on screen is first focused (niri brings it on screen).

use std::collections::{HashMap, VecDeque};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

/// A point, desktop (output) or picture pixels.
pub type P = (i32, i32);

/// A buffer of a window cast is from at most this long before we had it (niri renders it at
/// a refresh, PipeWire hands it over at once; a busy window thread takes it a little late).
const LAG_US: u64 = 150_000;
/// Positions kept, at most.
const TRAIL: usize = 64;

fn near(a: P, b: P) -> bool {
    (a.0 - b.0).abs() <= 1 && (a.1 - b.1).abs() <= 1
}

fn sub(a: P, b: P) -> P {
    (a.0 - b.0, a.1 - b.1)
}

#[derive(Default)]
struct Track {
    window: u64,
    /// Where the window's picture starts on the output, as last measured.
    offset: Option<P>,
    /// Measured since niri last said something that may have moved it.
    sure: bool,
    /// The newest sample: the pointer in the picture (None: not over the window), and how
    /// many pointer moves had been made when it came.
    last: Option<(Option<P>, u64)>,
    /// Samples so far.
    seq: u64,
}

#[derive(Default)]
struct Inner {
    tracks: HashMap<u16, Track>,
    /// Where the pointer was put (output pixels) and when (µs), the newest last.
    trail: VecDeque<(u64, P)>,
    /// Pointer moves made so far (to another place).
    moves: u64,
    /// niri's events that may have moved windows, so far.
    events: u64,
    /// niri windows' layouts as niri last said (WindowOpenedOrChanged comes for every title
    /// change: only a layout change may move a window).
    layouts: HashMap<u64, String>,
}

impl Inner {
    /// Where the pointer may have been when niri rendered a buffer we had at `at`: where it
    /// was put last before `at - LAG_US`, and everywhere it was put since.
    fn positions(&self, at: u64) -> Vec<P> {
        let from = at.saturating_sub(LAG_US);
        let mut out = vec![];
        for &(t, p) in self.trail.iter().rev() {
            if t > at {
                continue;
            }
            out.push(p);
            if t <= from {
                break;
            }
        }
        out
    }
}

/// Where the single windows are, as their casts say.
#[derive(Default)]
pub struct Places {
    inner: Mutex<Inner>,
    news: Condvar,
}

impl Places {
    pub fn open(&self, stream: u16, window: u64) {
        let mut i = self.inner.lock().unwrap();
        i.tracks.insert(
            stream,
            Track {
                window,
                ..Default::default()
            },
        );
    }

    pub fn close(&self, stream: u16) {
        self.inner.lock().unwrap().tracks.remove(&stream);
        self.news.notify_all();
    }

    /// The niri window a stream shows.
    pub fn window(&self, stream: u16) -> Option<u64> {
        let i = self.inner.lock().unwrap();
        i.tracks.get(&stream).map(|t| t.window)
    }

    /// Where the stream's picture starts on the output, and whether that is sure.
    pub fn offset(&self, stream: u16) -> Option<(P, bool)> {
        let i = self.inner.lock().unwrap();
        let t = i.tracks.get(&stream)?;
        t.offset.map(|o| (o, t.sure))
    }

    /// Where the pointer was put last.
    pub fn pointer(&self) -> Option<P> {
        self.inner.lock().unwrap().trail.back().map(|&(_, p)| p)
    }

    /// The pointer was put at `p` (output pixels) at `at` (µs).
    pub fn moved(&self, p: P, at: u64) {
        let mut i = self.inner.lock().unwrap();
        if i.trail.back().is_some_and(|&(_, q)| q == p) {
            // Not a move: keep when it got there.
            return;
        }
        i.moves += 1;
        i.trail.push_back((at, p));
        while i.trail.len() > TRAIL {
            i.trail.pop_front();
        }
    }

    /// A buffer of stream `stream`'s cast had the pointer at `m` in its picture (None: not
    /// over the window, or hidden); we had it at `at` (µs).
    pub fn sample(&self, stream: u16, m: Option<P>, at: u64) {
        let mut i = self.inner.lock().unwrap();
        let moves = i.moves;
        let positions = m.map(|_| i.positions(at)).unwrap_or_default();
        let Some(t) = i.tracks.get_mut(&stream) else {
            return;
        };
        t.seq += 1;
        t.last = Some((m, moves));
        if let Some(m) = m {
            match positions.as_slice() {
                [] => {}
                // The pointer has been still: the window's place.
                [only] => {
                    let o = sub(*only, m);
                    t.offset = Some(o);
                    t.sure = true;
                }
                // It moved meanwhile: consistent with the place known, or (taking the newest
                // position) a new one, not sure until the pointer settles or is placed.
                [newest, ..] => {
                    let fits = t
                        .offset
                        .is_some_and(|o| positions.iter().any(|&q| near(sub(q, m), o)));
                    if !fits {
                        t.offset = Some(sub(*newest, m));
                        t.sure = false;
                    }
                }
            }
        }
        drop(i);
        self.news.notify_all();
    }

    /// Samples of `stream` so far (to wait for one after it).
    pub fn seq(&self, stream: u16) -> u64 {
        let i = self.inner.lock().unwrap();
        i.tracks.get(&stream).map_or(0, |t| t.seq)
    }

    /// The first sample of `stream` after `seq` (the newest by the time we look), waiting up
    /// to `wait`: Some(Some(m)) the pointer at `m` in the picture, Some(None) not over the
    /// window; None if none came (niri queues a buffer only when something changed: the
    /// pointer went from one place off the window to another, say).
    pub fn wait(&self, stream: u16, seq: u64, wait: Duration) -> Option<Option<P>> {
        let end = Instant::now() + wait;
        let mut i = self.inner.lock().unwrap();
        loop {
            let t = i.tracks.get(&stream)?;
            if t.seq > seq {
                return t.last.map(|(m, _)| m);
            }
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return None;
            }
            i = self.news.wait_timeout(i, left).unwrap().0;
        }
    }

    /// The newest sample of `stream`, if it came after the pointer's last move (niri queues
    /// nothing new for a pointer put where it already is).
    pub fn current(&self, stream: u16) -> Option<Option<P>> {
        let i = self.inner.lock().unwrap();
        let (m, moves) = i.tracks.get(&stream)?.last?;
        (moves == i.moves).then_some(m)
    }

    /// Whether the pointer is on point `p` of `stream`'s picture now: niri said so after the
    /// pointer's last move.
    pub fn on(&self, stream: u16, p: P) -> bool {
        let i = self.inner.lock().unwrap();
        i.tracks
            .get(&stream)
            .and_then(|t| t.last)
            .is_some_and(|(m, moves)| moves == i.moves && m.is_some_and(|m| near(m, p)))
    }

    /// The place was confirmed by putting the pointer there.
    pub fn found(&self, stream: u16, o: P) {
        if let Some(t) = self.inner.lock().unwrap().tracks.get_mut(&stream) {
            t.offset = Some(o);
            t.sure = true;
        }
    }

    /// niri's events that may have moved windows, so far (a window a hover didn't find is
    /// looked for again after the next).
    pub fn events(&self) -> u64 {
        self.inner.lock().unwrap().events
    }

    /// An event of niri's (a line of its event stream): windows that may have moved (the view
    /// scrolled, a column resized or closed, another workspace) aren't sure of their place
    /// any more. The places stay, as the first guess.
    pub fn event(&self, line: &str) {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            return;
        };
        let Some((name, body)) = v.as_object().and_then(|o| o.iter().next()) else {
            return;
        };
        let mut i = self.inner.lock().unwrap();
        let moves = match name.as_str() {
            "WindowOpenedOrChanged" => {
                let w = &body["window"];
                let Some(id) = w["id"].as_u64() else { return };
                let layout = format!("{} {} {}", w["workspace_id"], w["is_floating"], w["layout"]);
                i.layouts.insert(id, layout.clone()) != Some(layout)
            }
            "WindowsChanged" => {
                i.layouts.clear();
                for w in body["windows"].as_array().into_iter().flatten() {
                    if let Some(id) = w["id"].as_u64() {
                        let layout =
                            format!("{} {} {}", w["workspace_id"], w["is_floating"], w["layout"]);
                        i.layouts.insert(id, layout);
                    }
                }
                true
            }
            "WindowClosed" => {
                if let Some(id) = body["id"].as_u64() {
                    i.layouts.remove(&id);
                }
                true
            }
            "WindowLayoutsChanged"
            | "WindowFocusChanged"
            | "WorkspaceActivated"
            | "WorkspacesChanged"
            | "WorkspaceActiveWindowChanged"
            | "OverviewOpenedOrClosed" => true,
            _ => false,
        };
        if moves {
            i.events += 1;
            for t in i.tracks.values_mut() {
                t.sure = false;
            }
        }
    }
}

/// What [`place`] needs of the desktop: the injector on the real one, a simulation in tests.
pub trait Desk {
    /// The output's size.
    fn size(&self) -> (i32, i32);
    /// Put the pointer at `p` (output pixels), once the compositor has it.
    fn put(&mut self, p: P);
    /// Where the window's cast says the pointer is after the last `put` (as
    /// [`Places::wait`]).
    fn look(&mut self) -> Option<Option<P>>;
    /// Have niri focus the window (bringing it on screen).
    fn focus(&mut self);
    /// Points the window probably covers, the likeliest first, and whether it is on the
    /// output's shown workspace (if not, it isn't on screen: focus it first).
    fn guesses(&mut self) -> (Vec<P>, bool);
    fn expired(&self) -> bool;
}

/// Put the pointer on point `p` of the window's picture, starting from where it was last
/// (`from`); `focus`: the window may be focused to bring it on screen (a click, which would
/// focus it anyway). The window's place when it is done; None if it couldn't be (it isn't
/// on screen and may not be focused, or that point of it is off the output even then).
pub fn place(d: &mut impl Desk, p: P, from: Option<P>, focus: bool) -> Option<P> {
    let (w, h) = d.size();
    let inside = |q: P| q.0 >= 0 && q.1 >= 0 && q.0 < w && q.1 < h;
    let mut o = from;
    let mut guesses: Option<VecDeque<P>> = None;
    let mut focused = false;
    // Sweeps through the guesses after focusing (niri slides the window on meanwhile).
    let mut sweeps = 0;
    // Focus it, if that may be done and hasn't been.
    let bring = |d: &mut dyn Desk, focused: &mut bool| -> bool {
        let go = focus && !*focused;
        if go {
            d.focus();
            *focused = true;
        }
        go
    };
    for _ in 0..64 {
        if d.expired() {
            return None;
        }
        let (probe, aim) = match o {
            Some(o) => ((o.0 + p.0, o.1 + p.1), true),
            None => {
                if guesses.is_none() {
                    let (g, shown) = d.guesses();
                    if !shown {
                        if bring(d, &mut focused) {
                            continue; // guesses again, now that it is shown
                        }
                        if !focused {
                            return None; // not on screen, and not to be brought on
                        }
                    }
                    guesses = Some(g.into());
                }
                match guesses.as_mut().and_then(|g| g.pop_front()) {
                    Some(g) => (g, false),
                    None => {
                        // Not where it should be: off screen. Bring it on and look again,
                        // a few times while niri slides it on.
                        if bring(d, &mut focused) || (focused && sweeps < 4) {
                            sweeps += 1;
                            guesses = None;
                            continue;
                        }
                        return None;
                    }
                }
            }
        };
        if !inside(probe) {
            if aim {
                // That point of the window is off the output: bring the window on screen.
                if bring(d, &mut focused) {
                    o = None;
                    guesses = None;
                    continue;
                }
                return None;
            }
            continue;
        }
        d.put(probe);
        match d.look() {
            Some(Some(m)) => {
                if aim && near(m, p) {
                    if !focused {
                        return o;
                    }
                    // niri may still be sliding it on: there a moment later too?
                    match d.look() {
                        Some(Some(m)) if near(m, p) => return o,
                        Some(Some(m)) => o = Some(sub(probe, m)),
                        _ => o = None,
                    }
                    continue;
                }
                o = Some(sub(probe, m));
            }
            // Not over the window there.
            _ => {
                if aim {
                    o = None;
                    if bring(d, &mut focused) {
                        guesses = None;
                    }
                }
            }
        }
    }
    None
}

/// Points a window probably covers (output pixels), the likeliest first, from niri's
/// `Windows` and `Workspaces` answers: a floating window's middle (niri says where it is);
/// for a tiled one, its middle's height in its column (tiles share the column's height, the
/// bars' and gaps' few pixels left out) at points across the output, the middle first, a bit
/// closer than the window is wide, so that any place it may have on screen has one. And
/// whether its workspace is the one shown on its output.
pub fn guesses(
    windows: &serde_json::Value,
    workspaces: &serde_json::Value,
    window: u64,
    out: (i32, i32),
) -> (Vec<P>, bool) {
    let list = windows["Ok"]["Windows"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let Some(me) = list.iter().find(|w| w["id"].as_u64() == Some(window)) else {
        return (vec![], true);
    };
    let ws = me["workspace_id"].as_u64();
    let shown = workspaces["Ok"]["Workspaces"]
        .as_array()
        .and_then(|l| l.iter().find(|w| w["id"].as_u64() == ws))
        .is_none_or(|w| w["is_active"].as_bool() == Some(true));
    let l = &me["layout"];
    let pair = |v: &serde_json::Value| Some((v[0].as_f64()?, v[1].as_f64()?));
    let size = pair(&l["window_size"]).unwrap_or((400.0, 400.0));
    let mut out_points = vec![];
    if let (Some(tile), Some(off)) = (
        pair(&l["tile_pos_in_workspace_view"]),
        pair(&l["window_offset_in_tile"]),
    ) {
        out_points.push((
            (tile.0 + off.0 + size.0 / 2.0) as i32,
            (tile.1 + off.1 + size.1 / 2.0) as i32,
        ));
    }
    // Its height in the column: the tiles of the column stacked, centred on the output.
    let mut y = f64::from(out.1) / 2.0;
    if let Some((col, row)) = pair(&l["pos_in_scrolling_layout"]) {
        let mut tiles: Vec<(f64, f64)> = list
            .iter()
            .filter(|w| w["workspace_id"].as_u64() == ws)
            .filter_map(|w| {
                let (c, r) = pair(&w["layout"]["pos_in_scrolling_layout"])?;
                let h = pair(&w["layout"]["tile_size"])?.1;
                (c == col).then_some((r, h))
            })
            .collect();
        tiles.sort_by(|a, b| a.0.total_cmp(&b.0));
        let total: f64 = tiles.iter().map(|t| t.1).sum();
        let above: f64 = tiles.iter().filter(|t| t.0 < row).map(|t| t.1).sum();
        let mine = pair(&l["tile_size"]).map_or(size.1, |t| t.1);
        y = (f64::from(out.1) - total) / 2.0 + above + mine / 2.0;
    }
    let y = (y as i32).clamp(0, out.1 - 1);
    let step = ((size.0 * 0.75) as i32).max(100);
    let mid = out.0 / 2;
    out_points.push((mid, y));
    for k in 1.. {
        let (l, r) = (mid - k * step, mid + k * step);
        if l < 0 && r >= out.0 {
            break;
        }
        if l >= 0 {
            out_points.push((l, y));
        }
        if r < out.0 {
            out_points.push((r, y));
        }
    }
    (out_points, shown)
}

/// An output's transform, as niri's IPC names it. niri maps an absolute pointer bound to an
/// output (the server's virtual pointer) through it, as for a touchscreen on a rotated panel:
/// the point injected is in the panel's own orientation, places on the screen aren't.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Transform {
    #[default]
    Normal,
    R90,
    R180,
    R270,
    Flipped,
    Flipped90,
    Flipped180,
    Flipped270,
}

impl Transform {
    pub fn parse(name: &str) -> Transform {
        match name {
            "90" => Transform::R90,
            "180" => Transform::R180,
            "270" => Transform::R270,
            "Flipped" => Transform::Flipped,
            "Flipped90" => Transform::Flipped90,
            "Flipped180" => Transform::Flipped180,
            "Flipped270" => Transform::Flipped270,
            _ => Transform::Normal,
        }
    }

    fn quarter(self) -> bool {
        matches!(
            self,
            Transform::R90 | Transform::R270 | Transform::Flipped90 | Transform::Flipped270
        )
    }

    /// Where niri puts a pointer injected at `q` (extents `size`, the output's): on the
    /// screen (smithay's `transform_point_in` on the panel's size).
    pub fn screen(self, q: P, size: P) -> P {
        let (w, h) = size;
        let pan = if self.quarter() { (h, w) } else { (w, h) };
        // The injected point on the panel.
        let q = (q.0 * pan.0 / w.max(1), q.1 * pan.1 / h.max(1));
        match self {
            Transform::Normal => q,
            Transform::R90 => (pan.1 - q.1, q.0),
            Transform::R180 => (pan.0 - q.0, pan.1 - q.1),
            Transform::R270 => (q.1, pan.0 - q.0),
            Transform::Flipped => (pan.0 - q.0, q.1),
            Transform::Flipped90 => (q.1, q.0),
            Transform::Flipped180 => (q.0, pan.1 - q.1),
            Transform::Flipped270 => (pan.1 - q.1, pan.0 - q.0),
        }
    }

    /// The point to inject for the pointer to be at `p` on the screen ([`Transform::screen`]
    /// undone).
    pub fn inject(self, p: P, size: P) -> P {
        let (w, h) = size;
        let pan = if self.quarter() { (h, w) } else { (w, h) };
        let q = match self {
            Transform::Normal => p,
            Transform::R90 => (p.1, pan.1 - p.0),
            Transform::R180 => (pan.0 - p.0, pan.1 - p.1),
            Transform::R270 => (pan.0 - p.1, p.0),
            Transform::Flipped => (pan.0 - p.0, p.1),
            Transform::Flipped90 => (p.1, p.0),
            Transform::Flipped180 => (p.0, pan.1 - p.1),
            Transform::Flipped270 => (pan.0 - p.1, pan.1 - p.0),
        };
        (q.0 * w / pan.0.max(1), q.1 * h / pan.1.max(1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// niri, simulated: a window whose picture is `size` large, starting at `at` on a
    /// 5120 × 1440 output (or nowhere: not on screen); focusing it scrolls it to `focus_to`
    /// over `anim` rounds; `stale`: the first look after each put shows the pointer where it
    /// was before (a buffer rendered before niri had the move).
    struct Sim {
        at: Option<P>,
        size: P,
        focus_to: P,
        anim: u32,
        moving: Option<(P, P, u32, u32)>,
        pointer: P,
        before: P,
        stale: bool,
        stale_left: bool,
        puts: Vec<P>,
        focused: u32,
        guesses: Vec<P>,
        shown: bool,
        /// The slide goes on between looks too (not only between puts).
        drift: bool,
    }

    impl Sim {
        fn new(at: Option<P>, size: P) -> Sim {
            Sim {
                at,
                size,
                focus_to: (1900, 50),
                anim: 0,
                moving: None,
                pointer: (0, 0),
                before: (0, 0),
                stale: false,
                stale_left: false,
                puts: vec![],
                focused: 0,
                guesses: vec![(2560, 720)],
                shown: true,
                drift: false,
            }
        }
        fn slide(&mut self) {
            if let Some((from, to, i, n)) = self.moving {
                let i = i + 1;
                let f = |a: i32, b: i32| a + (b - a) * i as i32 / n as i32;
                self.at = Some((f(from.0, to.0), f(from.1, to.1)));
                self.moving = (i < n).then_some((from, to, i, n));
            }
        }
        fn over(&self, q: P) -> Option<P> {
            let at = self.at?;
            let m = sub(q, at);
            (m.0 >= 0 && m.1 >= 0 && m.0 < self.size.0 && m.1 < self.size.1).then_some(m)
        }
    }

    impl Desk for Sim {
        fn size(&self) -> (i32, i32) {
            (5120, 1440)
        }
        fn put(&mut self, p: P) {
            self.before = self.pointer;
            self.pointer = p;
            self.puts.push(p);
            self.stale_left = self.stale;
            self.stale = false;
            // The view scrolling: a step per round.
            self.slide();
        }
        fn look(&mut self) -> Option<Option<P>> {
            if self.drift {
                self.slide();
            }
            if self.stale_left {
                self.stale_left = false;
                return Some(self.over(self.before));
            }
            Some(self.over(self.pointer))
        }
        fn focus(&mut self) {
            self.focused += 1;
            self.shown = true;
            let from = self.at.unwrap_or((6000, 50));
            if self.anim == 0 {
                self.at = Some(self.focus_to);
            } else {
                self.moving = Some((from, self.focus_to, 0, self.anim));
            }
        }
        fn guesses(&mut self) -> (Vec<P>, bool) {
            (self.guesses.clone(), self.shown)
        }
        fn expired(&self) -> bool {
            false
        }
    }

    #[test]
    fn a_tiled_window_under_a_bar_is_found_exactly() {
        // The column's tile starts at 60 (a 48 px bar, 12 px gaps), not at the 36 an even
        // split gives: the guess lands inside, the cast says where, the second put is exact.
        let mut s = Sim::new(Some((1926, 55)), (1267, 1378));
        let o = place(&mut s, (100, 30), None, true);
        assert_eq!(o, Some((1926, 55)));
        assert_eq!(s.pointer, (2026, 85));
        assert_eq!(s.focused, 0);
        assert_eq!(s.puts.len(), 2);
    }

    #[test]
    fn a_known_place_costs_one_put() {
        let mut s = Sim::new(Some((10, 20)), (800, 600));
        assert_eq!(place(&mut s, (5, 5), Some((10, 20)), true), Some((10, 20)));
        assert_eq!(s.puts, vec![(15, 25)]);
    }

    #[test]
    fn a_window_that_moved_is_followed() {
        // Known at 10, 20; the column scrolled since: 40 px left.
        let mut s = Sim::new(Some((-30, 20)), (800, 600));
        assert_eq!(
            place(&mut s, (300, 5), Some((10, 20)), false),
            Some((-30, 20))
        );
        assert_eq!(s.pointer, (270, 25));
    }

    #[test]
    fn a_stale_buffer_costs_a_round_not_a_wrong_place() {
        let mut s = Sim::new(Some((1000, 60)), (1267, 1378));
        s.pointer = (1500, 700); // over the window, where the stale buffer says
        s.stale = true;
        let o = place(&mut s, (10, 10), None, true);
        assert_eq!(o, Some((1000, 60)));
        assert_eq!(s.pointer, (1010, 70));
    }

    #[test]
    fn off_screen_a_click_focuses_it_first() {
        // Not on screen: no guess finds it; focusing brings it on, sliding over 5 rounds.
        let mut s = Sim::new(None, (1267, 1378));
        s.anim = 3;
        s.guesses = vec![(2560, 700), (1600, 700), (3520, 700)];
        s.focus_to = (2000, 60);
        let o = place(&mut s, (600, 600), None, true);
        assert_eq!(o, Some((2000, 60)));
        assert_eq!(s.pointer, (2600, 660));
        assert_eq!(s.focused, 1);
        // A hover doesn't focus: not found.
        let mut s = Sim::new(None, (1267, 1378));
        assert_eq!(place(&mut s, (600, 600), None, false), None);
        assert_eq!(s.focused, 0);
        // Nor looks for it on a workspace not shown.
        s.shown = false;
        s.puts.clear();
        assert_eq!(place(&mut s, (600, 600), None, false), None);
        assert!(s.puts.is_empty());
    }

    #[test]
    fn a_window_sliding_on_is_clicked_once_it_stops() {
        // Focused, it slides on in 8 steps, one per look as well as per put: found on the
        // way, it must still be there a look later.
        let mut s = Sim::new(None, (1267, 1378));
        s.anim = 8;
        s.drift = true;
        s.guesses = vec![(2560, 700), (1600, 700), (3520, 700)];
        s.focus_to = (2000, 60);
        let o = place(&mut s, (600, 600), None, true);
        assert_eq!(o, Some((2000, 60)));
        assert_eq!(s.pointer, (2600, 660));
        assert!(s.moving.is_none());
    }

    #[test]
    fn another_workspace_is_focused_before_looking() {
        let mut s = Sim::new(None, (800, 600));
        s.shown = false;
        s.focus_to = (2300, 400);
        s.guesses = vec![(2560, 720)];
        assert_eq!(place(&mut s, (1, 2), None, true), Some((2300, 400)));
        assert_eq!(s.focused, 1);
        assert_eq!(s.puts.first(), Some(&(2560, 720))); // no put before the focus
    }

    #[test]
    fn a_point_off_the_output_brings_the_window_on() {
        // Known place, but the column is half off the right edge.
        let mut s = Sim::new(Some((4500, 60)), (1267, 1378));
        s.focus_to = (3800, 60);
        s.guesses = vec![(4400, 700)];
        assert_eq!(
            place(&mut s, (1000, 10), Some((4500, 60)), true),
            Some((3800, 60))
        );
        assert_eq!(s.pointer, (4800, 70));
        assert_eq!(s.focused, 1);
    }

    #[test]
    fn samples_say_where_the_window_is() {
        let p = Places::default();
        p.open(2, 41);
        // The pointer put at 500, 300 and left there: a buffer says 400, 250 in the picture.
        p.moved((500, 300), 1_000_000);
        p.sample(2, Some((400, 250)), 1_500_000);
        assert_eq!(p.offset(2), Some(((100, 50), true)));
        assert!(p.on(2, (400, 250)));
        // niri says a column moved: no longer sure, the place kept as a guess.
        p.event(r#"{"WindowFocusChanged":{"id":7}}"#);
        assert_eq!(p.offset(2), Some(((100, 50), false)));
        // Moving: a buffer showing the move before is consistent with the place.
        p.found(2, (100, 50));
        p.moved((510, 300), 2_000_000);
        p.moved((520, 300), 2_010_000);
        p.sample(2, Some((410, 250)), 2_012_000);
        assert_eq!(p.offset(2), Some(((100, 50), true)));
        // A buffer from before the last move: the pointer isn't known to be on 420, 250.
        assert!(!p.on(2, (420, 250)));
        // One that fits no position put since: moved, not sure.
        p.sample(2, Some((300, 250)), 2_013_000);
        assert_eq!(p.offset(2), Some(((220, 50), false)));
        // A title changing moves nothing; a layout changing does.
        p.found(2, (100, 50));
        let w = |title: &str, col: u32| {
            format!(
                r#"{{"WindowOpenedOrChanged":{{"window":{{"id":9,"title":"{title}","workspace_id":1,"is_floating":false,"layout":{{"pos_in_scrolling_layout":[{col},1]}}}}}}}}"#
            )
        };
        p.event(&w("a", 1));
        p.found(2, (100, 50));
        p.event(&w("b", 1));
        assert_eq!(p.offset(2), Some(((100, 50), true)));
        p.event(&w("b", 2));
        assert_eq!(p.offset(2), Some(((100, 50), false)));
    }

    #[test]
    fn waiting_for_a_sample() {
        let p = std::sync::Arc::new(Places::default());
        p.open(3, 1);
        let seq = p.seq(3);
        assert_eq!(p.wait(3, seq, Duration::from_millis(5)), None);
        let q = p.clone();
        let t = std::thread::spawn(move || q.sample(3, None, 1));
        assert_eq!(p.wait(3, seq, Duration::from_secs(2)), Some(None));
        t.join().unwrap();
    }

    #[test]
    fn transforms_undone() {
        use Transform::*;
        for t in [
            Normal, R90, R180, R270, Flipped, Flipped90, Flipped180, Flipped270,
        ] {
            for size in [(1920, 1080), (1000, 1000)] {
                for p in [(0, 0), (100, 50), (999, 700), (5, 999)] {
                    let p = (p.0.min(size.0 - 1), p.1.min(size.1 - 1));
                    let back = t.screen(t.inject(p, size), size);
                    // A quarter turn of a panel that isn't square rounds a little.
                    let slack = if t.quarter() && size.0 != size.1 {
                        2
                    } else {
                        0
                    };
                    assert!(
                        (back.0 - p.0).abs() <= slack && (back.1 - p.1).abs() <= slack,
                        "{t:?} {size:?} {p:?} {back:?}"
                    );
                }
            }
        }
        // A nested niri's output (winit: Flipped180): upside down.
        assert_eq!(Flipped180.screen((373, 252), (1920, 1080)), (373, 828));
        assert_eq!(Transform::parse("Flipped180"), Flipped180);
        assert_eq!(Transform::parse("Normal"), Normal);
    }

    #[test]
    fn guesses_from_niri() {
        let windows: serde_json::Value = serde_json::from_str(
            r#"{"Ok":{"Windows":[
            {"id":41,"workspace_id":6,"is_floating":false,"layout":{"pos_in_scrolling_layout":[10,1],"tile_size":[1257.0,1368.0],"window_size":[1257,1368],"tile_pos_in_workspace_view":null,"window_offset_in_tile":[0.0,0.0]}},
            {"id":42,"workspace_id":6,"is_floating":false,"layout":{"pos_in_scrolling_layout":[3,1],"tile_size":[1257.0,600.0],"window_size":[1257,600],"tile_pos_in_workspace_view":null,"window_offset_in_tile":[0.0,0.0]}},
            {"id":43,"workspace_id":6,"is_floating":false,"layout":{"pos_in_scrolling_layout":[3,2],"tile_size":[1257.0,756.0],"window_size":[1257,756],"tile_pos_in_workspace_view":null,"window_offset_in_tile":[0.0,0.0]}},
            {"id":13,"workspace_id":4,"is_floating":true,"layout":{"pos_in_scrolling_layout":null,"tile_size":[400.0,300.0],"window_size":[400,300],"tile_pos_in_workspace_view":[10.0,10.0],"window_offset_in_tile":[0.0,0.0]}}]}}"#,
        )
        .unwrap();
        let workspaces: serde_json::Value = serde_json::from_str(
            r#"{"Ok":{"Workspaces":[{"id":6,"is_active":true},{"id":4,"is_active":false}]}}"#,
        )
        .unwrap();
        let out = (5120, 1440);
        let (g, shown) = guesses(&windows, &workspaces, 41, out);
        assert!(shown);
        assert_eq!(g[0], (2560, 720));
        assert_eq!(g[1], (2560 - 942, 720));
        assert_eq!(g[2], (2560 + 942, 720));
        // Every place a 1257 px window may have on the output covers one of them.
        for x in 0..=(5120 - 1257) {
            assert!(g.iter().any(|p| p.0 >= x && p.0 < x + 1257), "{x}");
        }
        // The lower of two tiles in a column: its middle, the column centred.
        let (g, _) = guesses(&windows, &workspaces, 43, out);
        assert_eq!(g[0].1, (1440 - 1356) / 2 + 600 + 378);
        // Floating: where niri says, first; not on the shown workspace.
        let (g, shown) = guesses(&windows, &workspaces, 13, out);
        assert_eq!(g[0], (210, 160));
        assert!(!shown);
        assert_eq!(guesses(&windows, &workspaces, 99, out).0, vec![]);
    }
}
