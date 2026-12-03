//! The window: the desktop's picture, zoomable, with the bar under it, and the mouse and
//! keyboard going back to the desktop.
//!
//!   pinch                  zoom around the pointer
//!   two-finger scroll      scrolls the desktop, fitted or zoomed onto a window (Alt/⌥ pans);
//!                          zoomed anywhere else, pans (Alt/⌥ scrolls the desktop). Fitted, a
//!                          sideways swipe moves along niri's strip, a column at a time
//!   two-finger double tap  zoom onto the window under the pointer (it gets a click, so niri
//!                          focuses it and centres its column); again: back to the whole desktop
//!   Ctrl+Alt (⌃⌥) 0 fit · 1 one desktop pixel per point · = / - zoom · F follow focus on/off
//!                 B the bar · Q quit · Return full screen
//!
//!                 S stats (latency, fps, bitrate, RTT)
//!
//! Pinch and double tap are the Mac trackpad's (winit has them only there); the shortcuts and
//! scrolling work everywhere.
//!
//! The picture comes from a glidecast server as video; the window works
//! the same over either.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use glidecast_proto::wire::ClockSync;
use glidecast_proto::{Point, Rect, Size, View, Viewport, viewport::ease_out};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalPosition, LogicalSize};
use winit::event::{
    ElementState, KeyEvent, MouseButton, MouseScrollDelta, TouchPhase, WindowEvent,
};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoopProxy};
use winit::keyboard::{KeyCode, ModifiersState, PhysicalKey};
use winit::platform::modifier_supplement::KeyEventExtModifierSupplement;
use winit::window::{Theme, Window, WindowId};

use crate::bar::{self, Bar, Target};
use crate::keys::{self, Shortcut};
use crate::niri::{self, Niri};
use crate::render::{Draw, Glass, Renderer};
use crate::stats::{Stats, now_us};
use crate::video;
use crate::views::WinView;

pub enum UserEvent {
    /// A video picture is waiting: drawn at once, not on the next redraw.
    Picture,
    /// The connection ended, and why.
    Closed(String),
    Niri(niri::Event),
    /// The video connection went down (being retried) or came back.
    Link(video::Link),
    /// A desktop notification was clicked: to the front, and to its niri window (0: none).
    Notified(u64),
    /// A single window's stream opened or ended.
    Window(video::WinNews),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mode {
    /// The whole desktop, refitted when the window resizes.
    Fit,
    /// Wherever the user zoomed and panned.
    Free,
    /// Zoomed onto this niri window, kept there as its column changes.
    Window(u64),
}

const ANIMATION: Duration = Duration::from_millis(220);
/// After the double tap's click: by then niri has focused the window and said so.
const FOCUS_SETTLE: Duration = Duration::from_millis(300);
/// Points of a sideways trackpad swipe, fitted, per column of niri's strip.
const STRIP_STEP: f64 = 60.0;

const TITLE: &str = concat!("glidecast ", env!("GLIDECAST_VERSION"));
/// `--bench`'s window, so nobody takes it for their viewer.
/// Whether system shortcuts go to the desktop (macOS: the event tap is taking them).
fn capturing() -> bool {
    #[cfg(target_os = "macos")]
    return crate::macos::capture::on();
    #[cfg(not(target_os = "macos"))]
    false
}

const BENCH_TITLE: &str = "glidecast BENCHMARK — test desktop, closes itself";

struct Animation {
    from: View,
    to: View,
    start: Instant,
}

/// Where the picture comes from and input goes.
pub enum Remote {
    Video {
        sender: Arc<video::Sender>,
        slot: video::Slot,
        clock: Arc<Mutex<ClockSync>>,
        regions: video::Regions,
        overview: video::Slot,
        lossless: crate::tiles::Shared,
        predict: crate::predict::Shared,
        /// Single windows' pictures, by stream.
        wins: video::WinSlots,
    },
}

impl Remote {
    fn pointer(&self, x: f64, y: f64, buttons: u8) {
        match self {
            Remote::Video { sender, .. } => sender.pointer(x, y, buttons),
        }
    }

    fn key(&self, keysym: u32, down: bool) {
        match self {
            Remote::Video { sender, .. } => sender.key(keysym, down),
        }
    }
}

/// `--bench N`: type a key N times (x, then BackSpace, by turns; or the keysyms in
/// GLIDECAST_BENCH_KEYS, hex, comma-separated) and time each from sending it to the first new
/// picture on screen. Only against a desktop where typing is harmless.
pub struct Bench {
    left: u32,
    sent: Option<Instant>,
    next: Instant,
    keys: Vec<u32>,
    turn: usize,
    samples: Vec<f64>,
    /// Per answered key: the server's part (capture to sent), the client's (frame arrived to
    /// decoded, decoded to presented), ms. Video only.
    parts: Vec<[f64; 3]>,
    /// Per answered key: when it was sent and presented, and when that frame was on the
    /// screen (macOS; filled in later by the system).
    glass: Vec<(u64, u64, Glass)>,
    /// The display's refresh rate as answers arrived (macOS, while asking for 120 Hz).
    hz: Vec<f64>,
    missed: u32,
    /// Typing prediction: key to its guess drawn, ms; and the predictor's tally at the end.
    guessed: Vec<f64>,
    pub predicted: (u64, u64),
}

impl Bench {
    pub fn new(n: u32) -> Bench {
        Bench {
            left: n,
            sent: None,
            next: Instant::now() + Duration::from_secs(3),
            keys: std::env::var("GLIDECAST_BENCH_KEYS")
                .ok()
                .map(|v| {
                    v.split(',')
                        .filter_map(|k| {
                            u32::from_str_radix(k.trim().trim_start_matches("0x"), 16).ok()
                        })
                        .collect()
                })
                .filter(|k: &Vec<u32>| !k.is_empty())
                .unwrap_or_else(|| vec![0x78, 0xFF08]), // x, BackSpace
            turn: 0,
            samples: vec![],
            parts: vec![],
            glass: vec![],
            hz: vec![],
            missed: 0,
            guessed: vec![],
            predicted: (0, 0),
        }
    }

    fn report(&mut self, backend: &str) {
        let v = &mut self.samples;
        v.sort_by(f64::total_cmp);
        let p = |q: f64| {
            v.get(((v.len().max(1) - 1) as f64 * q).round() as usize)
                .copied()
                .unwrap_or(f64::NAN)
        };
        println!(
            "bench {backend}: key to screen, {} samples ({} missed): p50 {:.1} ms, p95 {:.1} ms, min {:.1}, max {:.1}",
            v.len(),
            self.missed,
            p(0.5),
            p(0.95),
            p(0.0),
            p(1.0)
        );
        if !self.guessed.is_empty() || self.predicted != (0, 0) {
            let g = &mut self.guessed;
            g.sort_by(f64::total_cmp);
            let q = |x: f64| {
                g.get(((g.len().max(1) - 1) as f64 * x).round() as usize)
                    .copied()
            };
            println!(
                "bench {backend}: key to guess drawn, {} samples: p50 {:?} ms, p95 {:?} ms; guesses confirmed {}, wrong {}",
                g.len(),
                q(0.5).map(|v| (v * 10.0).round() / 10.0),
                q(0.95).map(|v| (v * 10.0).round() / 10.0),
                self.predicted.0,
                self.predicted.1
            );
        }
        // Key to glass: to the frame being on the screen (scan-out started), so the panel's
        // own response is all that is left out.
        let mut on: Vec<f64> = vec![];
        let mut after: Vec<f64> = vec![];
        for (sent, presented, g) in &self.glass {
            let g = g.load(std::sync::atomic::Ordering::Relaxed);
            if g > 0 {
                on.push(g.saturating_sub(*sent) as f64 / 1000.0);
                after.push(g.saturating_sub(*presented) as f64 / 1000.0);
            }
        }
        if !on.is_empty() {
            on.sort_by(f64::total_cmp);
            after.sort_by(f64::total_cmp);
            let q = |v: &[f64], x: f64| v[((v.len() - 1) as f64 * x).round() as usize];
            println!(
                "bench {backend}: key to glass, {} samples: p50 {:.1} ms, p95 {:.1} ms; presented to on screen: p50 {:.1} ms, p95 {:.1} ms",
                on.len(),
                q(&on, 0.5),
                q(&on, 0.95),
                q(&after, 0.5),
                q(&after, 0.95)
            );
        }
        if !self.hz.is_empty() {
            self.hz.sort_by(f64::total_cmp);
            println!(
                "bench {backend}: display refresh while answering: median {:.0} Hz",
                self.hz[self.hz.len() / 2]
            );
        }
        if !self.parts.is_empty() {
            let med = |i: usize| {
                let mut v: Vec<f64> = self.parts.iter().map(|p| p[i]).collect();
                v.sort_by(f64::total_cmp);
                v[v.len() / 2]
            };
            println!(
                "bench {backend}: medians: server (capture to sent) {:.1} ms, client: arrived to decoded {:.1} ms, decoded to presented {:.1} ms",
                med(0),
                med(1),
                med(2)
            );
        }
    }
}

pub struct App {
    proxy: EventLoopProxy<UserEvent>,
    remote: Remote,
    stats: Arc<Mutex<Stats>>,
    stats_shown: bool,
    stats_painted: Option<Instant>,
    bench: Option<Bench>,
    niri: Niri,
    state: niri::State,
    bar: Bar,
    bar_shown: bool,
    window: Option<Arc<Window>>,
    renderer: Option<Renderer>,

    vp: Viewport,
    mode: Mode,
    follow: bool,
    animation: Option<Animation>,
    /// The niri window zoomed onto, with the column and width it had: shown again when they
    /// change (the column resized or moved).
    shown: Option<(u64, usize, f64)>,
    zoom_after_click: Option<Instant>,

    /// The pointer, in view points from the window's top-left.
    cursor: Point,
    /// GLIDECAST_VERBOSE: what the trackpad's scrolls turned into.
    verbose: bool,
    buttons: u8,
    /// Keys down on the desktop, by physical key, so each release matches its press.
    keys_down: HashMap<KeyCode, u32>,
    /// Modifiers renamed on the way to the desktop (the config directory's `keys`).
    remap: keys::Remap,
    /// Typing prediction's guesses drawn last time.
    guesses_drawn: usize,
    /// Right ⌥ held, and whether it composes characters (the Mac's Option) rather than
    /// being the desktop's Alt.
    ralt: bool,
    compose_option: bool,
    mods: ModifiersState,
    /// Scrolling not yet sent as whole wheel clicks.
    wheel: (f64, f64),
    /// A sideways swipe, fitted, not yet a whole column of niri's strip (without
    /// feature::STRIP).
    strip: f64,
    /// A sideways swipe, fitted, dragging niri's strip (feature::STRIP), drawn at once.
    drag: crate::strip::Strip,
    /// `--bench` key f0000004: such swipes, made and timed.
    drag_bench: crate::strip::Bench,
    title: String,
    /// The viewport last sent to the server (region, pixels), and when.
    sent_view: Option<([u32; 4], u32, u32)>,
    sent_view_at: Option<Instant>,
    /// The connection is down since then, and why: the picture is dimmed, a note says so.
    link_down: Option<(Instant, String)>,
    /// Video: the last main picture and where it went, drawn again over each overview
    /// picture (the overview is the whole desktop, blurred; the viewport stays sharp).
    last_main: Option<(crate::decode::Picture, [u32; 4])>,
    /// `--bench` with GLIDECAST_DUMP=FILE: when the keys were done (the desktop texture is
    /// written to FILE a little later, once the last tiles are in).
    bench_done: Option<Instant>,
    /// macOS: the display at 120 Hz while there is activity.
    #[cfg(target_os = "macos")]
    refresh: Option<crate::macos::Refresh>,
    /// Single windows in Mac windows of their own (views.rs), and those named on the command
    /// line not yet found among niri's windows.
    views: HashMap<WindowId, WinView>,
    /// The view whose Mac window has the keyboard: only its pointer hovers on the desktop
    /// (niri's focus follows the pointer: a hover elsewhere would take the keys away).
    view_focused: Option<WindowId>,
    pending: Vec<String>,
    /// The whole desktop's window is shown (not with `--window` alone).
    main_shown: bool,
    /// GLIDECAST_TEST_SECS: single windows drawn in the background (never shown, never
    /// focused) until then, and what they drew said.
    test_until: Option<Instant>,
}

impl App {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        proxy: EventLoopProxy<UserEvent>,
        remote: Remote,
        stats: Arc<Mutex<Stats>>,
        desk: (usize, usize),
        host: String,
        dry: bool,
        bench: Option<Bench>,
    ) -> Self {
        let desk = Size::new(desk.0 as f64, desk.1 as f64);
        let title = if bench.is_some() { BENCH_TITLE } else { TITLE };
        App {
            proxy,
            remote,
            stats,
            // GLIDECAST_STATS=1: the overlay from the start.
            stats_shown: std::env::var_os("GLIDECAST_STATS").is_some_and(|v| v != "0"),
            stats_painted: None,
            bench,
            niri: Niri::new(host, dry),
            state: niri::State::default(),
            bar: Bar::new(),
            bar_shown: true,
            window: None,
            renderer: None,
            vp: Viewport::new(desk, Size::new(1.0, 1.0)),
            mode: Mode::Fit,
            follow: true,
            animation: None,
            shown: None,
            zoom_after_click: None,
            drag: Default::default(),
            drag_bench: Default::default(),
            cursor: Point::default(),
            verbose: std::env::var_os("GLIDECAST_VERBOSE").is_some(),
            buttons: 0,
            keys_down: HashMap::new(),
            remap: keys::Remap::load(&glidecast_net::config_dir()),
            guesses_drawn: 0,
            ralt: false,
            compose_option: std::env::var_os("GLIDECAST_RIGHT_OPTION").is_none_or(|v| v != "alt"),
            mods: ModifiersState::empty(),
            wheel: (0.0, 0.0),
            strip: 0.0,
            title: title.into(),
            link_down: None,
            last_main: None,
            bench_done: None,
            sent_view: None,
            sent_view_at: None,
            #[cfg(target_os = "macos")]
            refresh: None,
            views: HashMap::new(),
            view_focused: None,
            pending: vec![],
            main_shown: true,
            test_until: std::env::var("GLIDECAST_TEST_SECS")
                .ok()
                .and_then(|v| v.parse::<f64>().ok())
                .map(|s| Instant::now() + Duration::from_secs_f64(s)),
        }
    }

    /// `--window SPEC`: these windows on their own, found among niri's once it says what
    /// there is; the whole desktop's window too only with `desktop`.
    pub fn single_windows(&mut self, specs: Vec<String>, desktop: bool) {
        self.main_shown = desktop || specs.is_empty();
        self.pending = specs;
        if !self.main_shown {
            let Remote::Video { sender, .. } = &self.remote;
            sender.main_off();
        }
    }

    fn sender(&self) -> &Arc<video::Sender> {
        let Remote::Video { sender, .. } = &self.remote;
        sender
    }

    /// Open a Mac window for niri window `id` (or bring its one to the front).
    fn open_view(&mut self, event_loop: &ActiveEventLoop, id: u64) {
        if let Some(v) = self.views.values().find(|v| v.niri == id) {
            v.window.focus_window();
            return;
        }
        if !self.sender().windows() {
            eprintln!(
                "glidecast: this server can't stream single windows (it needs niri's screencast service)"
            );
            return;
        }
        let Some(w) = self.state.windows.get(&id) else {
            return;
        };
        let background = self.bench.is_some() || self.test_until.is_some();
        let view = WinView::new(event_loop, w, screen_area(event_loop), background);
        self.sender().window_open(id);
        self.views.insert(view.window.id(), view);
    }

    /// Windows named on the command line, once niri has said which there are.
    fn open_pending(&mut self, event_loop: &ActiveEventLoop) {
        if self.pending.is_empty() || self.state.windows.is_empty() {
            return;
        }
        for spec in std::mem::take(&mut self.pending) {
            match self.state.find(&spec) {
                Some(id) => self.open_view(event_loop, id),
                None => eprintln!("glidecast: no window called {spec:?}"),
            }
        }
        if !self.main_shown && self.views.is_empty() {
            event_loop.exit();
        }
    }

    fn close_view(&mut self, event_loop: &ActiveEventLoop, id: WindowId) {
        if let Some(v) = self.views.remove(&id)
            && let Some(stream) = v.stream
        {
            self.sender().window_close(stream);
        }
        if !self.main_shown && self.views.is_empty() {
            event_loop.exit();
        }
    }

    fn window_news(&mut self, event_loop: &ActiveEventLoop, news: video::WinNews) {
        match news {
            video::WinNews::Opened { stream, window } => {
                if let Some(v) = self.views.values_mut().find(|v| v.niri == window) {
                    v.stream = Some(stream);
                } else {
                    // Closed here meanwhile.
                    self.sender().window_close(stream);
                }
            }
            video::WinNews::Ended {
                stream,
                window,
                reason,
            } => {
                let gone = self
                    .views
                    .iter()
                    .find(|(_, v)| {
                        v.stream == Some(stream) || (v.stream.is_none() && v.niri == window)
                    })
                    .map(|(k, _)| *k);
                if let Some(k) = gone {
                    eprintln!("glidecast: window {window}: {reason}");
                    self.views.remove(&k);
                    if !self.main_shown && self.views.is_empty() {
                        event_loop.exit();
                    }
                }
            }
        }
    }

    /// New pictures for the single windows, drawn.
    fn draw_views(&mut self) {
        let Remote::Video { wins, .. } = &self.remote;
        let wins = wins.lock().unwrap().clone();
        for v in self.views.values_mut() {
            let shown = v
                .stream
                .and_then(|s| wins.get(&s))
                .and_then(|slot| slot.lock().unwrap().take());
            if let Some(sh) = shown {
                v.draw(Some(&sh.picture));
            }
        }
    }

    fn view_event(&mut self, event_loop: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => self.close_view(event_loop, id),
            WindowEvent::Resized(size) => {
                if let Some(v) = self.views.get_mut(&id) {
                    v.resize(size);
                }
            }
            WindowEvent::RedrawRequested => {
                if let Some(v) = self.views.get_mut(&id) {
                    v.draw(None);
                }
            }
            WindowEvent::Focused(true) => {
                crate::notify::FOCUSED.store(true, std::sync::atomic::Ordering::Relaxed);
                self.view_focused = Some(id);
                // Keys go to the focused window: have niri focus this one.
                if let Some(v) = self.views.get(&id) {
                    let n = v.niri.to_string();
                    self.niri.actions(&[&["focus-window", "--id", &n]]);
                }
            }
            WindowEvent::Focused(false) => {
                crate::notify::FOCUSED.store(false, std::sync::atomic::Ordering::Relaxed);
                if self.view_focused == Some(id) {
                    self.view_focused = None;
                }
                self.release_all();
                if let Some(v) = self.views.get_mut(&id)
                    && v.buttons != 0
                {
                    v.buttons = 0;
                    self.view_pointer(id, true);
                }
            }
            WindowEvent::ModifiersChanged(m) => {
                self.mods = m.state();
                self.ralt = m.ralt_state() == winit::keyboard::ModifiersKeyState::Pressed;
            }
            WindowEvent::KeyboardInput {
                event,
                is_synthetic: false,
                ..
            } => self.key(event, event_loop),
            WindowEvent::CursorMoved { position, .. } => {
                if let Some(v) = self.views.get_mut(&id) {
                    let p = position.to_logical::<f64>(v.window.scale_factor());
                    v.cursor = Point::new(p.x, p.y);
                    self.view_pointer(id, false);
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let mask = match button {
                    MouseButton::Left => 1,
                    MouseButton::Middle => 2,
                    MouseButton::Right => 4,
                    _ => return,
                };
                if let Some(v) = self.views.get_mut(&id) {
                    if state == ElementState::Pressed {
                        v.buttons |= mask;
                    } else {
                        v.buttons &= !mask;
                    }
                    self.view_pointer(id, true);
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let dy = match delta {
                    MouseScrollDelta::LineDelta(_, y) => -f64::from(y) * 15.0,
                    MouseScrollDelta::PixelDelta(p) => -p.y,
                };
                let Some(v) = self.views.get_mut(&id) else {
                    return;
                };
                v.wheel += dy;
                let clicks = (v.wheel / 15.0).trunc();
                v.wheel -= clicks * 15.0;
                let buttons = self.views[&id].buttons;
                let bit = if clicks < 0.0 { 8 } else { 16 };
                // Only the Mac window with the keyboard scrolls (as it hovers).
                if self.view_focused != Some(id) {
                    return;
                }
                for _ in 0..clicks.abs() as u32 {
                    self.view_pointer_with(id, buttons | bit, false);
                    self.view_pointer_with(id, buttons, false);
                }
            }
            _ => {}
        }
    }

    /// Where a view's pointer is on the desktop, if that can be known (views.rs).
    fn view_at(&self, id: WindowId) -> Option<(f64, f64)> {
        let v = self.views.get(&id)?;
        let w = self.state.windows.get(&v.niri)?;
        let shown = w
            .workspace
            .and_then(|ws| self.state.workspaces.get(&ws))
            .is_some_and(|ws| ws.active);
        v.to_desk(w, shown)
    }

    /// A view's pointer and buttons to the desktop, where it maps onto the window;
    /// `buttons_changed`: a press or a release, which goes even from a Mac window without the
    /// keyboard, or off the picture (a release: at its nearest edge).
    fn view_pointer(&self, id: WindowId, buttons_changed: bool) {
        if let Some(v) = self.views.get(&id) {
            self.view_pointer_with(id, v.buttons, buttons_changed);
        }
    }

    /// A view's pointer to the desktop with `buttons` held (and wheel clicks: bits 3–6): from
    /// the Mac window with the keyboard, or with a button held or changing. To a server that
    /// finds windows itself (feature::WINDOW_POINTER), as a point of the window's picture
    /// (held or changing buttons: off the picture, at its nearest edge); to an older one, as
    /// a desktop point where niri says where the window is (floating ones).
    fn view_pointer_with(&self, id: WindowId, buttons: u8, buttons_changed: bool) {
        let Some(v) = self.views.get(&id) else { return };
        let held = buttons & 7 != 0 || buttons_changed;
        if self.view_focused != Some(id) && !held {
            return;
        }
        let sender = self.sender();
        if sender.window_pointer_ok() {
            let at = v
                .to_picture()
                .or_else(|| held.then(|| v.to_picture_edge()).flatten());
            if let (Some(stream), Some((x, y))) = (v.stream, at) {
                self.active();
                sender.window_pointer(stream, x, y, buttons);
            }
        } else if let Some((x, y)) = self.view_at(id) {
            self.send_pointer(x, y, buttons);
        }
    }

    /// Resizes of views settled: their widths (and floating heights) to niri.
    fn resize_views(&mut self) -> Option<Instant> {
        let mut due = None;
        let mut actions: Vec<(String, String, Option<String>)> = vec![];
        for v in self.views.values_mut() {
            if let Some(w) = self.state.windows.get(&v.niri)
                && let Some((width, height)) = v.settled(w)
            {
                actions.push((
                    v.niri.to_string(),
                    width.to_string(),
                    height.map(|h| h.to_string()),
                ));
            }
            due = due.into_iter().chain(v.due()).min();
        }
        for (id, width, height) in &actions {
            self.niri
                .actions(&[&["set-window-width", "--id", id, width]]);
            if let Some(h) = height {
                self.niri.actions(&[&["set-window-height", "--id", id, h]]);
            }
        }
        due
    }

    /// niri's requests through the video server (and its events from it), not over ssh.
    pub fn niri_through(&mut self, send: impl Fn(String) + 'static) {
        self.niri.through(send);
    }

    /// Something is happening (input out, a picture in): an answer is coming, so the display
    /// should be at its fastest refresh (ProMotion) when it does.
    fn active(&self) {
        #[cfg(target_os = "macos")]
        if let Some(r) = &self.refresh {
            r.wake();
        }
    }

    fn send_key(&self, keysym: u32, down: bool) {
        self.active();
        self.remote.key(self.remap.apply(keysym), down);
    }

    fn send_pointer(&self, x: f64, y: f64, buttons: u8) {
        self.active();
        self.remote.pointer(x, y, buttons);
    }

    fn redraw(&self) {
        if let Some(w) = &self.window {
            w.request_redraw();
        }
    }

    // Geometry: the bar is the bottom HEIGHT points (in whole device pixels), the picture the
    // rest.

    fn scale_factor(&self) -> f64 {
        self.window.as_ref().map_or(1.0, |w| w.scale_factor())
    }

    /// The window's size in device pixels, and where the bar starts.
    fn pixels(&self) -> (u32, u32, u32) {
        let size = self
            .window
            .as_ref()
            .map_or_else(Default::default, |w| w.inner_size());
        let bar = if self.bar_shown {
            (bar::HEIGHT * self.scale_factor()).round() as u32
        } else {
            0
        };
        (size.width, size.height, size.height.saturating_sub(bar))
    }

    fn picture_size(&self) -> Size {
        let (w, _, top) = self.pixels();
        let s = self.scale_factor();
        Size::new(f64::from(w) / s, f64::from(top) / s)
    }

    fn over_bar(&self) -> bool {
        self.bar_shown && self.cursor.y >= self.vp.view.h
    }

    // Zoom and pan.

    fn set_view(&mut self, to: View, animated: bool) {
        let to = self.vp.clamped(to);
        if animated {
            self.animation = Some(Animation {
                from: self.vp.at,
                to,
                start: Instant::now(),
            });
        } else {
            self.animation = None;
            self.vp.at = to;
        }
        self.redraw();
    }

    fn fit(&mut self, animated: bool) {
        self.mode = Mode::Fit;
        self.set_view(self.vp.fitted(), animated);
    }

    fn zoom(&mut self, scale: f64, around: Point, animated: bool) {
        let to = self.vp.zoomed(scale, around);
        self.mode = if to.scale <= self.vp.fit_scale() * 1.001 {
            Mode::Fit
        } else {
            Mode::Free
        };
        self.set_view(to, animated);
    }

    /// Zoom onto niri window `id`; with `act`, also have niri focus it and centre its column
    /// (which is what puts it in the middle of the desktop, where the zoom goes).
    fn show_window(&mut self, id: u64, act: bool) {
        let Some(w) = self.state.windows.get(&id) else {
            return;
        };
        self.mode = Mode::Window(id);
        self.shown = Some((id, w.column, w.width));
        if act {
            let id = id.to_string();
            self.niri
                .actions(&[&["focus-window", "--id", &id], &["center-column"]]);
        }
        let width = w.width.max(200.0) + 24.0; // a little of the gap on each side
        let desk = self.vp.desk;
        let to = self
            .vp
            .showing(Rect::new((desk.w - width) / 2.0, 0.0, width, desk.h));
        self.set_view(to, true);
    }

    /// The window resized or the bar came or went: keep showing what was shown.
    fn relayout(&mut self) {
        self.vp.view = self.picture_size();
        match self.mode {
            Mode::Fit => self.fit(false),
            Mode::Window(id) => self.show_window(id, false),
            Mode::Free => self.set_view(self.vp.at, false),
        }
    }

    fn shortcut(&mut self, s: Shortcut, event_loop: &ActiveEventLoop) {
        let v = self.vp.view;
        let center = Point::new(v.w / 2.0, v.h / 2.0);
        match s {
            Shortcut::Fit => self.fit(true),
            Shortcut::OneToOne => self.zoom(1.0, center, true),
            Shortcut::ZoomIn => self.zoom(self.vp.at.scale * 1.5, center, true),
            Shortcut::ZoomOut => self.zoom(self.vp.at.scale / 1.5, center, true),
            Shortcut::Follow => self.follow = !self.follow,
            Shortcut::Bar => {
                self.bar_shown = !self.bar_shown;
                self.relayout();
            }
            Shortcut::Stats => {
                self.stats_shown = !self.stats_shown;
                self.stats_painted = None;
                self.redraw();
            }
            Shortcut::Quit => event_loop.exit(),
            Shortcut::FullScreen => {
                if let Some(w) = &self.window {
                    w.set_fullscreen(match w.fullscreen() {
                        Some(_) => None,
                        None => Some(winit::window::Fullscreen::Borderless(None)),
                    });
                }
            }
            Shortcut::Capture => {
                #[cfg(target_os = "macos")]
                {
                    let on = crate::macos::capture::set(!crate::macos::capture::on());
                    eprintln!(
                        "glidecast: system shortcuts (⌘Tab, ⌘Space, …) go to {}",
                        if on { "the desktop" } else { "the Mac" }
                    );
                }
                self.title.clear();
                self.hover_bar();
            }
        }
    }

    // niri.

    fn niri_event(&mut self, ev: niri::Event) {
        let moved = self.state.apply(ev);
        self.bar.update(&self.state);
        for v in self.views.values() {
            if let Some(w) = self.state.windows.get(&v.niri) {
                v.set_title(w);
            }
        }
        // A column resized or moved: keep the zoomed one in view.
        if let Mode::Window(id) = self.mode
            && let Some(w) = self.state.windows.get(&id)
            && w.width > 0.0
            && self.shown != Some((id, w.column, w.width))
        {
            self.show_window(id, true);
        }
        // niri moved focus (a key on the desktop, a click): keep showing the focused window.
        if let Some(id) = moved
            && self.follow
            && matches!(self.mode, Mode::Window(cur) if cur != id)
        {
            self.show_window(id, true);
        }
        self.redraw();
    }

    fn bar_click(&mut self) {
        match self.bar.target(self.cursor.x) {
            Some(Target::Workspace(ws)) => {
                self.niri.actions(&[&["focus-workspace", &ws.reference()]]);
                self.fit(true);
            }
            Some(Target::Window(id)) => self.show_window(id, true),
            None => {}
        }
    }

    fn hover_bar(&mut self) {
        // The window's title stands in for a tooltip: what a window's button is, in full.
        let tip = if self.over_bar() {
            self.bar.tooltip(self.cursor.x)
        } else {
            None
        };
        let base = if self.bench.is_some() {
            BENCH_TITLE.to_string()
        } else if capturing() {
            format!("{TITLE} — ⌘ keys to the desktop (⌃⌥K)")
        } else {
            TITLE.to_string()
        };
        let title = tip.map_or_else(|| base.clone(), |t| format!("{base} — {t}"));
        if title != self.title
            && let Some(w) = &self.window
        {
            w.set_title(&title);
            self.title = title;
        }
    }

    // Mouse.

    fn pointer(&self) {
        let p = self.vp.to_desk(self.cursor);
        self.send_pointer(p.x, p.y, self.buttons);
    }

    fn click(&self, mask: u8, at: Point) {
        self.send_pointer(at.x, at.y, self.buttons | mask);
        self.send_pointer(at.x, at.y, self.buttons);
    }

    fn scroll(&mut self, delta: MouseScrollDelta, phase: TouchPhase) {
        // A strip drag takes every scroll until it is let go (fingers, then momentum, done).
        if self.drag.dragging()
            && let MouseScrollDelta::PixelDelta(p) = delta
        {
            return self.strip_drag(p.x / self.scale_factor(), phase);
        }
        // The pointer is over the window (that's where wheel events go), wherever winit last
        // saw it: after a CursorLeft with no move since (the window came back to the front
        // under a still pointer), the wheel went to the desktop's corner, not to the window
        // under the pointer.
        #[cfg(target_os = "macos")]
        if self.bench.is_none()
            && let Some((x, y)) = self
                .window
                .as_ref()
                .and_then(|w| crate::macos::pointer_in(w))
        {
            self.cursor = Point::new(x, y);
        }
        if self.cursor.x < 0.0 {
            if self.verbose {
                eprintln!("glidecast: scroll: the pointer isn't over the picture; dropped");
            }
            return;
        }
        if self.over_bar() {
            return;
        }
        let (dx, dy, precise) = match delta {
            MouseScrollDelta::PixelDelta(p) => {
                let s = self.scale_factor();
                (p.x / s, p.y / s, true)
            }
            MouseScrollDelta::LineDelta(x, y) => (f64::from(x), f64::from(y), false),
        };
        // Scrolling is for what's under the pointer (a terminal's scrollback), zoomed or not;
        // zoomed, ⌥ + scroll pans the view.
        let on_window = matches!(self.mode, Mode::Window(_));
        let zoomed = self.vp.at.scale > self.vp.fit_scale() * 1.01;
        if zoomed && precise && self.mods.alt_key() {
            if self.verbose {
                eprintln!("glidecast: scroll: ({dx:.1}, {dy:.1}) pans the view (zoomed)");
            }
            self.animation = None;
            if on_window {
                self.mode = Mode::Free;
            }
            self.vp.at = self.vp.panned(dx, dy);
            self.redraw();
            return;
        }
        // Fitted, a sideways swipe moves along niri's strip, as on niri's own touchpad: a
        // column per STRIP_STEP points, sent as Mod + a sideways wheel click (niri.kdl binds
        // Mod+WheelScrollLeft/Right to focus-column-left/right). Up and down still scroll the
        // window under the pointer.
        if !zoomed && precise && dx.abs() > dy.abs() {
            let Remote::Video { sender, .. } = &self.remote;
            if sender.strip() {
                return self.strip_drag(dx, phase);
            }
            self.strip += dx;
            let at = self.vp.to_desk(self.cursor);
            let held = self.mods.super_key();
            while self.strip.abs() >= STRIP_STEP {
                let left = self.strip > 0.0;
                if !held {
                    self.remote.key(keys::SUPER, true);
                }
                self.click(if left { 32 } else { 64 }, at);
                if !held {
                    self.remote.key(keys::SUPER, false);
                }
                self.strip -= if left { STRIP_STEP } else { -STRIP_STEP };
            }
            return;
        }
        self.strip = 0.0;
        // To the desktop as wheel clicks: a line each, or one per 12 points of a trackpad swipe.
        let k = if precise { 1.0 / 12.0 } else { 1.0 };
        self.wheel.0 += dx * k;
        self.wheel.1 += dy * k;
        // A delta that wasn't a number would stop the wheel for good.
        if !(self.wheel.0.is_finite() && self.wheel.1.is_finite()) {
            self.wheel = (0.0, 0.0);
        }
        let at = self.vp.to_desk(self.cursor);
        if self.verbose {
            eprintln!(
                "glidecast: scroll: ({dx:.1}, {dy:.1}){} at desktop ({:.0}, {:.0}), {:.2} clicks pending",
                if precise { " points" } else { " lines" },
                at.x,
                at.y,
                self.wheel.1
            );
        }
        while self.wheel.1.abs() >= 1.0 {
            let up = self.wheel.1 > 0.0;
            self.click(if up { 8 } else { 16 }, at); // X buttons 4 (up) and 5 (down)
            self.wheel.1 -= if up { 1.0 } else { -1.0 };
        }
        while self.wheel.0.abs() >= 1.0 {
            let left = self.wheel.0 > 0.0;
            self.click(if left { 32 } else { 64 }, at); // 6 (left) and 7 (right)
            self.wheel.0 -= if left { 1.0 } else { -1.0 };
        }
    }

    /// A sideways swipe of `dx` points, fitted: niri's strip dragged by as much, the picture
    /// shifted at once by what niri doesn't show yet (strip.rs).
    fn strip_drag(&mut self, dx: f64, phase: TouchPhase) {
        let k = self.vp.desk.w / self.vp.picture().w;
        if let Some((g, end, total)) = self.drag.scroll(dx * k, phase, Instant::now()) {
            let Remote::Video { sender, .. } = &self.remote;
            sender.strip_drag(g, end, total);
            if self.verbose {
                eprintln!("glidecast: scroll: strip drag {g}: {total:.0} desktop pixels");
            }
        }
        self.redraw();
    }

    fn double_tap(&mut self) {
        if self.mode != Mode::Fit {
            return self.fit(true);
        }
        // niri focuses the window under it, and says so on the event stream within a moment.
        self.click(1, self.vp.to_desk(self.cursor));
        self.zoom_after_click = Some(Instant::now() + FOCUS_SETTLE);
    }

    // Keyboard.

    fn key(&mut self, event: KeyEvent, event_loop: &ActiveEventLoop) {
        let code = match event.physical_key {
            PhysicalKey::Code(c) => Some(c),
            PhysicalKey::Unidentified(_) => None,
        };
        let plain = event.key_without_modifiers();
        match event.state {
            ElementState::Pressed => {
                if let Some(s) = keys::shortcut(&plain, self.mods) {
                    return self.shortcut(s, event_loop);
                }
                // Right ⌥ is the Mac's Option (it composes characters: ™, and with the
                // layout's dead keys á, ñ, ü), not the desktop's Alt, unless
                // GLIDECAST_RIGHT_OPTION=alt.
                if code == Some(KeyCode::AltRight) && self.compose_option {
                    return;
                }
                let Some(sym) = keys::keysym_composed(
                    code,
                    &event.logical_key,
                    &plain,
                    event.text.as_deref(),
                    self.mods,
                    self.ralt && self.compose_option,
                ) else {
                    return;
                };
                // A shortcut the keys file sends as another (cmd+v = shift+Insert): the
                // modifiers held let go around it, then held again; the key's release then
                // sends nothing.
                let mods = [
                    (self.mods.super_key(), keys::chord::SUPER),
                    (self.mods.control_key(), keys::chord::CTRL),
                    (self.mods.alt_key(), keys::chord::ALT),
                    (self.mods.shift_key(), keys::chord::SHIFT),
                ]
                .iter()
                .filter(|m| m.0)
                .fold(0, |a, m| a | m.1);
                if let Some((to_mods, to_key)) = self.remap.chord(mods, sym) {
                    return self.send_chord(to_mods, to_key);
                }
                if let Some(c) = code {
                    self.keys_down.insert(c, sym);
                }
                self.send_key(sym, true);
                self.predict_key(sym);
            }
            ElementState::Released => {
                if let Some(sym) = code.and_then(|c| self.keys_down.remove(&c)) {
                    self.send_key(sym, false);
                }
            }
        }
    }

    /// `to_mods` + `to_key` pressed and let go on their own: the modifier keys held (as sent)
    /// let go first and pressed again after.
    fn send_chord(&mut self, to_mods: u8, to_key: u32) {
        let held: Vec<u32> = self
            .keys_down
            .values()
            .copied()
            .filter(|&k| (0xFFE1..=0xFFEE).contains(&k))
            .collect();
        for &k in &held {
            self.send_key(k, false);
        }
        let mods: Vec<u32> = keys::chord::KEYSYMS
            .iter()
            .filter(|(bit, _)| to_mods & bit != 0)
            .map(|&(_, k)| k)
            .collect();
        for &m in &mods {
            self.remote.key(m, true);
        }
        self.remote.key(to_key, true);
        self.remote.key(to_key, false);
        for &m in mods.iter().rev() {
            self.remote.key(m, false);
        }
        for &k in &held {
            self.send_key(k, true);
        }
        self.predict_key(0); // not a character: stops predicting
    }

    /// Typing prediction: a key pressed. Shift alone says nothing; a character typed with no
    /// Ctrl, Alt or Super is one to predict; anything else stops predicting.
    fn predict_key(&self, sym: u32) {
        let Remote::Video { predict, .. } = &self.remote;
        if matches!(sym, 0xFFE1 | 0xFFE2 | 0xFFE5) {
            return;
        }
        let plain = !(self.mods.control_key() || self.mods.alt_key() || self.mods.super_key());
        let ch = plain.then(|| keys::keysym_char(sym)).flatten();
        let mut p = predict.lock().unwrap();
        let before = p.shown().count();
        p.key(ch, Instant::now());
        // A guess to draw now, or guesses to erase: not when the next picture comes.
        if p.shown().count() != before {
            self.redraw();
        }
    }

    /// Typing prediction's guesses, drawn over the picture where they will appear.
    fn draw_guesses(&mut self, s: f64, wf: f64, hf: f64) {
        let Remote::Video { predict, .. } = &self.remote;
        let (chars, first): (Vec<char>, Option<[u32; 4]>) = {
            let p = predict.lock().unwrap();
            (
                p.shown().map(|g| g.ch).collect(),
                p.shown().next().map(|g| g.cell),
            )
        };
        let renderer = self.renderer.as_mut().unwrap();
        let Some(cell) = first else {
            renderer.set_predict(None);
            self.guesses_drawn = 0;
            return;
        };
        // Desktop pixels to device pixels, as the picture is drawn.
        let p = self.vp.picture();
        let k = p.w / self.vp.desk.w * s;
        let (cw, ch) = (f64::from(cell[2]) * k, f64::from(cell[3]) * k);
        // A new guess: how long after its key (the benchmark).
        if chars.len() > self.guesses_drawn
            && let Some(b) = &mut self.bench
            && let Some(t) = b.sent
        {
            b.guessed.push(t.elapsed().as_secs_f64() * 1000.0);
        }
        self.guesses_drawn = chars.len();
        let (img, size) = self.bar.guesses(&chars, cw, ch);
        renderer.set_predict(Some((&img, size)));
        let (x, y) = (
            p.x * s + f64::from(cell[0]) * k,
            p.y * s + f64::from(cell[1]) * k,
        );
        renderer.predict_draw = Some(Draw {
            rect: [
                (x / wf * 2.0 - 1.0) as f32,
                (1.0 - y / hf * 2.0) as f32,
                ((x + f64::from(size.0)) / wf * 2.0 - 1.0) as f32,
                (1.0 - (y + f64::from(size.1)) / hf * 2.0) as f32,
            ],
            step: [0.0; 2],
            taps: 1,
            nearest: true,
            bright: 1.0,
        });
    }

    /// Let go of everything held, so leaving the window doesn't leave Super stuck down there.
    fn release_all(&mut self) {
        if let Some((g, end, total)) = self.drag.end(Instant::now()) {
            let Remote::Video { sender, .. } = &self.remote;
            sender.strip_drag(g, end, total);
        }
        for (_, sym) in std::mem::take(&mut self.keys_down) {
            self.send_key(sym, false);
        }
        if self.buttons != 0 {
            self.buttons = 0;
            self.pointer();
        }
    }

    // Drawing.

    fn draw(&mut self) {
        let Some(renderer) = self.renderer.as_mut() else {
            return;
        };
        // New pixels this time, and the picture's capture time.
        let mut fresh = false;
        let mut captured = None;
        let mut parts = None;
        match &self.remote {
            Remote::Video {
                slot,
                regions,
                overview,
                lossless,
                ..
            } => {
                let whole = [0, 0, self.vp.desk.w as u32, self.vp.desk.h as u32];
                let shown = slot.lock().unwrap().take();
                // The overview first, the whole desktop; then the viewport's picture over it:
                // the new one, or else the last again.
                let mut overview_drew = false;
                if let Some(o) = overview.lock().unwrap().take() {
                    overview_drew = true;
                    let at = video::region_of(regions, o.stream, o.frame).unwrap_or(whole);
                    renderer.picture(&o.picture, at);
                    if shown.is_none()
                        && let Some((p, at)) = &self.last_main
                    {
                        renderer.picture(p, *at);
                    }
                }
                if let Some(sh) = shown {
                    // Into its part of the desktop (the viewport it was sent for).
                    let at = video::region_of(regions, sh.stream, sh.frame).unwrap_or(whole);
                    renderer.picture(&sh.picture, at);
                    fresh = true;
                    self.drag.picture(sh.strip);
                    captured = sh.capture_us;
                    parts = Some((sh.server_us, sh.arrived_us, sh.decoded_us));
                    self.last_main = Some((sh.picture, at));
                }
                // Lossless tiles over whatever video went in, and new tiles at once.
                let drew = fresh || overview_drew;
                let news = lossless
                    .lock()
                    .unwrap()
                    .as_mut()
                    .is_some_and(|l| renderer.tiles(l));
                if drew || news {
                    renderer.blend_tiles();
                }
            }
        }
        if let Some(a) = &self.animation {
            let t = a.start.elapsed().as_secs_f64() / ANIMATION.as_secs_f64();
            self.vp.at = a.from.lerp(a.to, ease_out(t));
            if t >= 1.0 {
                self.animation = None;
            } else {
                self.redraw();
            }
        }

        let s = self.scale_factor();
        let (w, h, top) = self.pixels();
        let dark = self.window.as_ref().and_then(|w| w.theme()) != Some(Theme::Light);
        if self.bar_shown
            && let Some((img, size)) = self.bar.paint(f64::from(w) / s, s, dark)
        {
            let renderer = self.renderer.as_mut().unwrap();
            renderer.set_bar(img, size);
        }

        let (wf, hf) = (f64::from(w), f64::from(h));
        let ndc = |l: f64, t: f64, r: f64, b: f64| {
            [
                (l / wf * 2.0 - 1.0) as f32,
                (1.0 - t / hf * 2.0) as f32,
                (r / wf * 2.0 - 1.0) as f32,
                (1.0 - b / hf * 2.0) as f32,
            ]
        };
        let p = self.vp.picture();
        // Desktop pixels per device pixel: above 1, average a grid of samples over them.
        let per = 1.0 / (self.vp.at.scale * s);
        // During a strip drag, shifted by what niri doesn't show yet.
        let shift = self.drag.offset() * p.w / self.vp.desk.w;
        let desk = Draw {
            rect: ndc(
                (p.x + shift) * s,
                p.y * s,
                (p.x + p.w + shift) * s,
                (p.y + p.h) * s,
            ),
            step: [(per / self.vp.desk.w) as f32, (per / self.vp.desk.h) as f32],
            taps: per.ceil().clamp(1.0, 6.0) as i32,
            nearest: per <= 0.5,
            bright: if self.link_down.is_some() { 0.35 } else { 1.0 },
        };
        let bar = self.bar_shown.then(|| Draw {
            rect: ndc(0.0, f64::from(top), wf, hf),
            step: [0.0; 2],
            taps: 1,
            nearest: true,
            bright: 1.0,
        });
        // The stats overlay, top left, repainted twice a second; or, while the connection is
        // down, a note of it in the middle.
        // The desktop's display powered off (its idle daemon): said in the middle, as a
        // lost connection is, rather than a picture that silently stopped.
        let display_off = self.link_down.is_none()
            && self
                .stats
                .lock()
                .unwrap()
                .server
                .as_ref()
                .is_some_and(|s| s.display_off != 0);
        if self.stats_shown || self.link_down.is_some() || display_off {
            let due = self
                .stats_painted
                .is_none_or(|t| t.elapsed() >= Duration::from_millis(500));
            if due {
                let lines = match &self.link_down {
                    Some((since, why)) => vec![
                        format!("reconnecting… {} s", since.elapsed().as_secs()),
                        why.clone(),
                    ],
                    None if display_off && !self.stats_shown => vec![
                        "the desktop's display is off".into(),
                        "a key or a pointer move wakes it".into(),
                    ],
                    None => {
                        let mut st = self.stats.lock().unwrap();
                        st.tick();
                        st.lines()
                    }
                };
                let (img, size) = self.bar.panel(&lines, s);
                self.renderer
                    .as_mut()
                    .unwrap()
                    .set_overlay(Some((&img, size)));
                self.stats_painted = Some(Instant::now());
            }
        } else {
            self.renderer.as_mut().unwrap().set_overlay(None);
        }
        let overlay = self
            .renderer
            .as_ref()
            .unwrap()
            .overlay_size()
            .map(|(ow, oh)| {
                let (ow, oh) = (f64::from(ow), f64::from(oh));
                let (x, y) = if self.link_down.is_some() || (display_off && !self.stats_shown) {
                    (
                        ((wf - ow) / 2.0).round(),
                        ((f64::from(top) - oh) / 2.0).round(),
                    )
                } else {
                    let m = (10.0 * s).round();
                    (m, m)
                };
                Draw {
                    rect: ndc(x, y, x + ow, y + oh),
                    step: [0.0; 2],
                    taps: 1,
                    nearest: true,
                    bright: 1.0,
                }
            });
        self.draw_guesses(s, wf, hf);
        let glass = self.renderer.as_mut().unwrap().render(desk, bar, overlay);
        self.drag_bench
            .drawn(Instant::now(), &self.drag, self.renderer.as_ref().unwrap());

        if fresh {
            self.active();
            let latency = captured.and_then(|c| {
                let Remote::Video { clock, .. } = &self.remote;
                let off = clock.lock().unwrap().offset()?;
                Some(now_us() as i64 + off - c as i64)
            });
            self.stats.lock().unwrap().presented(latency);
            // A refinement (video: the same picture sharpened) is no answer to the key.
            let refinement = matches!(self.remote, Remote::Video { .. }) && captured.is_none();
            if let Some(b) = &mut self.bench
                && !refinement
                && let Some(t) = b.sent.take()
            {
                let ms = t.elapsed().as_secs_f64() * 1000.0;
                #[cfg(target_os = "macos")]
                if let Some(hz) = self.refresh.as_ref().and_then(|r| r.hz()) {
                    b.hz.push(hz);
                }
                if let Some(g) = glass {
                    let now = now_us();
                    b.glass
                        .push((now.saturating_sub(t.elapsed().as_micros() as u64), now, g));
                }
                if std::env::var_os("GLIDECAST_VERBOSE").is_some() {
                    eprintln!(
                        "bench: {ms:.1} ms (capture to screen {:?} ms)",
                        latency.map(|l| l / 1000)
                    );
                }
                b.samples.push(ms);
                if let Some((server, arrived, decoded)) = parts {
                    let now = now_us();
                    b.parts.push([
                        f64::from(server) / 1000.0,
                        decoded.saturating_sub(arrived) as f64 / 1000.0,
                        now.saturating_sub(decoded) as f64 / 1000.0,
                    ]);
                }
                // GLIDECAST_BENCH_GAP_MS: the pause before the next key (default 700).
                let gap = std::env::var("GLIDECAST_BENCH_GAP_MS")
                    .ok()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(700);
                b.next = Instant::now() + Duration::from_millis(gap);
            }
        }
    }

    /// Video: tell the server what is on screen (the desktop region, and in how many device
    /// pixels), so it sends that and no more. At most every 100 ms; the last change always
    /// goes (`about_to_wait` comes back for it). Returns when to try again, if waiting.
    fn send_viewport(&mut self) -> Option<Instant> {
        // No main window (only single windows): its picture stays off.
        if !self.main_shown || self.window.is_none() {
            return None;
        }
        let Remote::Video { sender, .. } = &self.remote;
        let r = self.vp.visible();
        let s = self.scale_factor() * self.vp.at.scale;
        let source = [
            r.x.floor() as u32,
            r.y.floor() as u32,
            r.w.ceil() as u32,
            r.h.ceil() as u32,
        ];
        let view = (source, (r.w * s).round() as u32, (r.h * s).round() as u32);
        if self.sent_view == Some(view) || view.1 == 0 || view.2 == 0 {
            return None;
        }
        let due = self.sent_view_at.map(|t| t + Duration::from_millis(100));
        if due.is_some_and(|d| Instant::now() < d) {
            return due;
        }
        sender.viewport(view.0, view.1, view.2);
        self.sent_view = Some(view);
        self.sent_view_at = Some(Instant::now());
        None
    }

    /// `--bench`: the next key, when it is time; false when done.
    fn bench_step(&mut self) -> bool {
        let backend = "video";
        let now = Instant::now();
        // A sideways swipe going on (f0000004): its next scroll; when it has settled, the
        // pause before the next key.
        if self.drag_bench.going() {
            if let Some((dx, phase)) = self.drag_bench.step(now) {
                self.strip_drag(dx, phase);
            }
            if self
                .bench
                .as_ref()
                .is_some_and(|b| now > b.next + Duration::from_secs(4))
            {
                self.drag_bench.give_up();
            }
            if !self.drag_bench.going()
                && let Some(b) = &mut self.bench
            {
                b.next = now + Duration::from_millis(700);
            }
            return true;
        }
        let Some(b) = &mut self.bench else {
            return true;
        };
        if let Some(t) = b.sent
            && now - t > Duration::from_secs(2)
        {
            b.missed += 1;
            b.sent = None;
            b.next = now;
        }
        if b.sent.is_some() || now < b.next {
            return true;
        }
        if b.left == 0 {
            let Remote::Video { predict, .. } = &self.remote;
            let p = predict.lock().unwrap();
            b.predicted = (p.confirmed, p.wrong);
            drop(p);
            b.report(backend);
            self.drag_bench.report();
            return false;
        }
        b.left -= 1;
        let sym = b.keys[b.turn % b.keys.len()];
        b.turn += 1;
        // f0000004: a sideways swipe, fitted, dragging niri's strip, timed by itself.
        if sym == 0xF000_0004 {
            b.next = now;
            if let Some(w) = &self.window {
                let size = w.inner_size().to_logical::<f64>(w.scale_factor());
                self.cursor = Point::new(size.width / 2.0, size.height / 3.0);
            }
            self.drag_bench.start(now);
            return true;
        }
        b.sent = Some(now);
        // f1xxxxxx: ⌘ held around keysym xxxxxx, through the keys file's shortcuts as typing
        // it would go (scripts/test-paste.sh).
        if sym >> 24 == 0xF1 {
            let key = sym & 0x00FF_FFFF;
            self.keys_down.insert(KeyCode::SuperLeft, keys::SUPER);
            self.send_key(keys::SUPER, true);
            match self.remap.chord(keys::chord::SUPER, key) {
                Some((m, k)) => self.send_chord(m, k),
                None => {
                    self.send_key(key, true);
                    self.send_key(key, false);
                }
            }
            self.keys_down.remove(&KeyCode::SuperLeft);
            self.send_key(keys::SUPER, false);
            return true;
        }
        // Not keys: a trackpad's two-finger scroll in the middle of the window, through what
        // the window does with it (App::scroll): f0000001 up a notch (12 points), f0000002
        // down, f0000003 a sideways swipe of one column (Mod + a sideways wheel click).
        if let 0xF000_0001..=0xF000_0003 = sym {
            if let Some(w) = &self.window {
                let size = w.inner_size().to_logical::<f64>(w.scale_factor());
                self.cursor = Point::new(size.width / 4.0, size.height / 3.0);
            }
            let s = self.scale_factor();
            let (dx, dy) = match sym {
                0xF000_0001 => (0.0, 12.0),
                0xF000_0002 => (0.0, -12.0),
                _ => (STRIP_STEP + 1.0, 0.0),
            };
            self.scroll(
                winit::event::MouseScrollDelta::PixelDelta(winit::dpi::PhysicalPosition::new(
                    dx * s,
                    dy * s,
                )),
                TouchPhase::Moved,
            );
            return true;
        }
        self.send_key(sym, true);
        self.predict_key(sym);
        self.send_key(sym, false);
        true
    }

    fn create_window(&mut self, event_loop: &ActiveEventLoop) {
        // As wide as the screen allows, at the desktop's shape (plus the bar).
        let area = screen_area(event_loop);
        let w = area.w - 40.0;
        let h = (area.h - 40.0).min(w * self.vp.desk.h / self.vp.desk.w + bar::HEIGHT);
        let attrs = Window::default_attributes()
            .with_title(if self.bench.is_some() {
                BENCH_TITLE
            } else {
                TITLE
            })
            // A benchmark doesn't take the focus from whatever the user is doing.
            .with_active(self.bench.is_none())
            .with_inner_size(LogicalSize::new(w, h))
            .with_position(LogicalPosition::new(area.x + 20.0, area.y + 20.0));
        let window = Arc::new(event_loop.create_window(attrs).expect("a window"));
        // A benchmark's window draws all the same, but nobody sees or clicks it.
        // (GLIDECAST_BENCH_SHOW=1: visible, to look at; still never the active window.)
        #[cfg(target_os = "macos")]
        if self.bench.is_some() && std::env::var_os("GLIDECAST_BENCH_SHOW").is_none() {
            crate::macos::invisible(&window);
        }
        // GLIDECAST_PROMOTION=0: leave the refresh rate to the system (to compare).
        #[cfg(target_os = "macos")]
        if std::env::var_os("GLIDECAST_PROMOTION").is_none_or(|v| v != "0") {
            self.refresh = crate::macos::Refresh::new(&window);
        }
        let video = matches!(self.remote, Remote::Video { .. });
        let mut renderer = Renderer::new(event_loop, window.clone(), video);
        renderer.set_desk_size(self.vp.desk.w as usize, self.vp.desk.h as usize);
        self.renderer = Some(renderer);
        self.window = Some(window);
        self.vp.view = self.picture_size();
        self.fit(false);
        // GLIDECAST_BENCH_VIEW=x,y,w,h: a benchmark zoomed onto that part of the desktop.
        if let Some(r) = std::env::var("GLIDECAST_BENCH_VIEW").ok().and_then(|v| {
            let n: Vec<f64> = v.split(',').filter_map(|x| x.trim().parse().ok()).collect();
            (n.len() == 4).then(|| Rect::new(n[0], n[1], n[2], n[3]))
        }) {
            self.mode = Mode::Free;
            self.vp.at = self.vp.showing(r);
        }

        let proxy = self.proxy.clone();
        self.niri
            .start(move |ev| drop(proxy.send_event(UserEvent::Niri(ev))));
    }
}

/// Where the window may go, in logical pixels from the top-left of the primary screen.
fn screen_area(event_loop: &ActiveEventLoop) -> Rect {
    #[cfg(target_os = "macos")]
    if let Some(r) = crate::macos::visible_area() {
        return r;
    }
    let monitor = event_loop
        .primary_monitor()
        .or_else(|| event_loop.available_monitors().next());
    monitor.map_or(Rect::new(0.0, 0.0, 1440.0, 900.0), |m| {
        let s = m.scale_factor();
        let (p, z) = (
            m.position().to_logical::<f64>(s),
            m.size().to_logical::<f64>(s),
        );
        Rect::new(p.x, p.y, z.width, z.height)
    })
}

impl ApplicationHandler<UserEvent> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if !self.main_shown {
            #[cfg(target_os = "macos")]
            crate::macos::install_menu();
            return;
        }
        if self.window.is_none() {
            #[cfg(target_os = "macos")]
            {
                crate::macos::install_menu();
                // System shortcuts to the desktop: on by default once the permission is
                // there (never asked for here: ⌃⌥K asks). Never for a benchmark.
                if self.bench.is_none() && crate::macos::capture::allowed() {
                    crate::macos::capture::set(true);
                }
            }
            self.create_window(event_loop);
            self.title.clear();
            self.hover_bar();
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: UserEvent) {
        match event {
            UserEvent::Picture => {
                self.draw();
                self.draw_views();
            }
            UserEvent::Window(news) => self.window_news(event_loop, news),
            UserEvent::Closed(why) => {
                eprintln!("glidecast: {why}");
                event_loop.exit();
            }
            UserEvent::Niri(ev) => {
                self.niri_event(ev);
                self.open_pending(event_loop);
            }
            UserEvent::Link(video::Link::Down(why)) => {
                if self.link_down.is_none() {
                    // What was held is released on the server when its session ends; here it
                    // is forgotten without sending anything (nothing would arrive).
                    self.keys_down.clear();
                    self.buttons = 0;
                    self.link_down = Some((Instant::now(), why));
                } else if let Some(d) = &mut self.link_down {
                    d.1 = why;
                }
                self.stats_painted = None;
                self.redraw();
            }
            UserEvent::Notified(id) => {
                if let Some(w) = &self.window {
                    w.set_minimized(false);
                    w.focus_window();
                }
                if id != 0 && self.state.windows.contains_key(&id) {
                    let id = id.to_string();
                    self.niri
                        .actions(&[&["focus-window", "--id", &id], &["center-column"]]);
                }
            }
            UserEvent::Link(video::Link::Up) => {
                // A new session: the single windows open again (new streams), and the main
                // picture stays off if it was.
                for v in self.views.values_mut() {
                    v.stream = None;
                }
                let ids: Vec<u64> = self.views.values().map(|v| v.niri).collect();
                if !self.main_shown {
                    self.sender().main_off();
                }
                for id in ids {
                    self.sender().window_open(id);
                }
                self.link_down = None;
                self.sent_view = None; // a new session: tell it again
                self.stats_painted = None;
                self.pointer(); // where the pointer is now
                self.redraw();
            }
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        if self.views.contains_key(&id) {
            return self.view_event(event_loop, id, event);
        }
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::Resized(size) => {
                if let Some(r) = self.renderer.as_mut() {
                    r.resize(size.width, size.height);
                }
                self.relayout();
            }
            WindowEvent::RedrawRequested => self.draw(),
            WindowEvent::ThemeChanged(_) => self.redraw(),
            WindowEvent::Focused(false) => {
                crate::notify::FOCUSED.store(false, std::sync::atomic::Ordering::Relaxed);
                self.release_all();
            }
            WindowEvent::Focused(true) => {
                crate::notify::FOCUSED.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            WindowEvent::ModifiersChanged(m) => {
                self.mods = m.state();
                self.ralt = m.ralt_state() == winit::keyboard::ModifiersKeyState::Pressed;
            }
            // winit's made-up presses and releases on focus changes: release_all covers those.
            WindowEvent::KeyboardInput {
                event,
                is_synthetic: false,
                ..
            } => self.key(event, event_loop),
            WindowEvent::CursorMoved { position, .. } => {
                let p = position.to_logical::<f64>(self.scale_factor());
                self.cursor = Point::new(p.x, p.y);
                // A drag that started on the picture keeps going to the desktop over the bar.
                if !self.over_bar() || self.buttons != 0 {
                    self.pointer();
                }
                self.hover_bar();
            }
            WindowEvent::CursorLeft { .. } => {
                self.cursor = Point::new(-1.0, -1.0);
                self.hover_bar();
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let mask = match button {
                    MouseButton::Left => 1,
                    MouseButton::Middle => 2,
                    MouseButton::Right => 4,
                    _ => return,
                };
                let down = state == ElementState::Pressed;
                if down && self.buttons == 0 && self.over_bar() {
                    if button == MouseButton::Left {
                        self.bar_click();
                    }
                    // A window's button, right-clicked: that window in a Mac window of its own.
                    if button == MouseButton::Right
                        && let Some(Target::Window(id)) = self.bar.target(self.cursor.x)
                    {
                        self.open_view(event_loop, id);
                    }
                    return;
                }
                if down {
                    self.buttons |= mask;
                } else if self.buttons & mask != 0 {
                    self.buttons &= !mask;
                } else {
                    return; // the release of a click on the bar
                }
                self.pointer();
            }
            WindowEvent::MouseWheel { delta, phase, .. } => self.scroll(delta, phase),
            WindowEvent::PinchGesture { delta, .. } => {
                self.zoom(self.vp.at.scale * (1.0 + delta), self.cursor, false);
            }
            WindowEvent::DoubleTapGesture { .. } => self.double_tap(),
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if let Some(t) = self.test_until
            && Instant::now() >= t
        {
            for v in self.views.values() {
                let secs = v
                    .first
                    .map_or(0.0, |f| f.elapsed().as_secs_f64())
                    .max(0.001);
                println!(
                    "view of window {} (stream {:?}): {} pictures drawn ({:.1}/s), {:?}, Mac window {:?} points",
                    v.niri,
                    v.stream,
                    v.frames,
                    v.frames as f64 / secs,
                    v.size,
                    v.window
                        .inner_size()
                        .to_logical::<f64>(v.window.scale_factor()),
                );
            }
            return event_loop.exit();
        }
        let resize_due = self.resize_views();
        let view_due = self.send_viewport();
        // A strip drag let go when the fingers and their momentum are done.
        let shifted = self.drag.offset();
        let (send, drag_due) = self.drag.tick(Instant::now());
        if let Some((g, end, total)) = send {
            let Remote::Video { sender, .. } = &self.remote;
            sender.strip_drag(g, end, total);
        }
        if self.drag.offset() != shifted {
            self.redraw();
        }
        // Typing prediction: guesses whose echo never came are erased, picture or not.
        let guess_due = {
            let Remote::Video { predict, .. } = &self.remote;
            let mut p = predict.lock().unwrap();
            if p.expire(Instant::now()) {
                self.redraw();
            }
            p.due()
        };
        if self.bench.is_some() {
            if self.bench_done.is_none() && !self.bench_step() {
                // GLIDECAST_DUMP=FILE: what the desktop texture holds, as a PPM, after
                // GLIDECAST_DUMP_AFTER_MS more (default 1000: the last tiles come).
                match std::env::var("GLIDECAST_DUMP") {
                    Ok(_) => self.bench_done = Some(Instant::now()),
                    Err(_) => return event_loop.exit(),
                }
            }
            if let Some(t) = self.bench_done {
                let after = std::env::var("GLIDECAST_DUMP_AFTER_MS")
                    .ok()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(1000);
                if t.elapsed() >= Duration::from_millis(after) {
                    let path = std::env::var("GLIDECAST_DUMP").unwrap_or_default();
                    if let Err(e) = self.renderer.as_ref().unwrap().dump(&path) {
                        eprintln!("glidecast: dump: {e}");
                    }
                    return event_loop.exit();
                }
            }
            // A swipe goes at about the display's pace.
            let every = if self.drag_bench.going() { 4 } else { 20 };
            let at = Instant::now() + Duration::from_millis(every);
            return event_loop.set_control_flow(ControlFlow::WaitUntil(at));
        }
        match self.zoom_after_click {
            Some(t) if Instant::now() >= t => {
                self.zoom_after_click = None;
                if let Some(id) = self.state.focused {
                    self.show_window(id, true);
                }
                event_loop.set_control_flow(ControlFlow::Wait);
            }
            Some(t) => event_loop.set_control_flow(ControlFlow::WaitUntil(t)),
            None => event_loop.set_control_flow(ControlFlow::Wait),
        }
        if self.stats_shown || self.link_down.is_some() {
            // Keep the overlay's numbers fresh even when nothing else is drawn.
            let at = self
                .stats_painted
                .map_or_else(Instant::now, |t| t + Duration::from_millis(500));
            if Instant::now() >= at {
                self.redraw();
            } else if !matches!(event_loop.control_flow(), ControlFlow::WaitUntil(t) if t < at) {
                event_loop.set_control_flow(ControlFlow::WaitUntil(at));
            }
        }
        // A viewport change still to send, guesses to expire, a drag to let go: come back.
        if let Some(due) = view_due
            .into_iter()
            .chain(guess_due)
            .chain(drag_due)
            .chain(resize_due)
            .chain(self.test_until)
            .min()
            && !matches!(event_loop.control_flow(), ControlFlow::WaitUntil(t) if t < due)
        {
            event_loop.set_control_flow(ControlFlow::WaitUntil(due));
        }
    }

    fn exiting(&mut self, _: &ActiveEventLoop) {
        self.release_all();
        self.niri.stop();
    }
}
