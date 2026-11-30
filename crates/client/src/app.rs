//! The window: the desktop's picture, zoomable, with the bar under it, and the mouse and
//! keyboard going back to the desktop.
//!
//!   pinch                  zoom around the pointer
//!   two-finger scroll      pans while zoomed in (Alt/⌥ sends it to the desktop instead); at
//!                          the fitted size it scrolls the desktop
//!   two-finger double tap  zoom onto the window under the pointer (it gets a click, so niri
//!                          focuses it and centres its column); again: back to the whole desktop
//!   Ctrl+Alt (⌃⌥) 0 fit · 1 one desktop pixel per point · = / - zoom · F follow focus on/off
//!                 B the bar · Q quit
//!
//! Pinch and double tap are the Mac trackpad's (winit has them only there); the shortcuts and
//! scrolling work everywhere.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use glidecast_proto::{Point, Rect, Size, View, Viewport, viewport::ease_out};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalPosition, LogicalSize};
use winit::event::{ElementState, KeyEvent, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoopProxy};
use winit::keyboard::{KeyCode, ModifiersState, PhysicalKey};
use winit::platform::modifier_supplement::KeyEventExtModifierSupplement;
use winit::window::{Theme, Window, WindowId};

use crate::bar::{self, Bar, Target};
use crate::keys::{self, Shortcut};
use crate::niri::{self, Niri};
use crate::render::{Draw, Renderer};
use crate::rfb::{Connection, Pending, Sender, Update};

pub enum UserEvent {
    /// The VNC reader has updates pending.
    Frame,
    /// The VNC connection ended, and why.
    Closed(String),
    Niri(niri::Event),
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
const TITLE: &str = "glidecast";

struct Animation {
    from: View,
    to: View,
    start: Instant,
}

pub struct App {
    proxy: EventLoopProxy<UserEvent>,
    rfb: Arc<Sender>,
    pending: Pending,
    connection: Option<Connection>,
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
    buttons: u8,
    /// Keys down on the desktop, by physical key, so each release matches its press.
    keys_down: HashMap<KeyCode, u32>,
    mods: ModifiersState,
    /// Scrolling not yet sent as whole wheel clicks.
    wheel: (f64, f64),
    title: String,
}

impl App {
    pub fn new(
        proxy: EventLoopProxy<UserEvent>,
        connection: Connection,
        host: String,
        dry: bool,
    ) -> Self {
        let desk = Size::new(connection.width as f64, connection.height as f64);
        App {
            proxy,
            rfb: connection.sender.clone(),
            pending: Pending::default(),
            connection: Some(connection),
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
            cursor: Point::default(),
            buttons: 0,
            keys_down: HashMap::new(),
            mods: ModifiersState::empty(),
            wheel: (0.0, 0.0),
            title: TITLE.into(),
        }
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
            Shortcut::Quit => event_loop.exit(),
        }
    }

    // niri.

    fn niri_event(&mut self, ev: niri::Event) {
        let moved = self.state.apply(ev);
        self.bar.update(&self.state);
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
        let title = tip.map_or_else(|| TITLE.to_string(), |t| format!("{TITLE} — {t}"));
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
        self.rfb.pointer(p.x, p.y, self.buttons);
    }

    fn click(&self, mask: u8, at: Point) {
        self.rfb.pointer(at.x, at.y, self.buttons | mask);
        self.rfb.pointer(at.x, at.y, self.buttons);
    }

    fn scroll(&mut self, delta: MouseScrollDelta) {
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
        if self.vp.at.scale > self.vp.fit_scale() * 1.01 && precise && !self.mods.alt_key() {
            self.animation = None;
            if let Mode::Window(_) = self.mode {
                self.mode = Mode::Free;
            }
            self.vp.at = self.vp.panned(dx, dy);
            self.redraw();
            return;
        }
        // To the desktop as wheel clicks: a line each, or one per 12 points of a trackpad swipe.
        let k = if precise { 1.0 / 12.0 } else { 1.0 };
        self.wheel.0 += dx * k;
        self.wheel.1 += dy * k;
        let at = self.vp.to_desk(self.cursor);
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
                let Some(sym) = keys::keysym(code, &event.logical_key, &plain, self.mods) else {
                    return;
                };
                if let Some(c) = code {
                    self.keys_down.insert(c, sym);
                }
                self.rfb.key(sym, true);
            }
            ElementState::Released => {
                if let Some(sym) = code.and_then(|c| self.keys_down.remove(&c)) {
                    self.rfb.key(sym, false);
                }
            }
        }
    }

    /// Let go of everything held, so leaving the window doesn't leave Super stuck down there.
    fn release_all(&mut self) {
        for (_, sym) in self.keys_down.drain() {
            self.rfb.key(sym, false);
        }
        if self.buttons != 0 {
            self.buttons = 0;
            self.pointer();
        }
    }

    // Drawing.

    fn draw(&mut self) {
        let updates = std::mem::take(&mut *self.pending.lock().unwrap());
        let Some(renderer) = self.renderer.as_mut() else {
            return;
        };
        let mut resized = false;
        for u in updates {
            match u {
                Update::Resize { width, height } => {
                    renderer.set_desk_size(width, height);
                    self.vp.desk = Size::new(width as f64, height as f64);
                    resized = true;
                }
                Update::Pixels { area, data } => renderer.upload(area, &data),
            }
        }
        if resized {
            self.fit(false);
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
        let desk = Draw {
            rect: ndc(p.x * s, p.y * s, (p.x + p.w) * s, (p.y + p.h) * s),
            step: [(per / self.vp.desk.w) as f32, (per / self.vp.desk.h) as f32],
            taps: per.ceil().clamp(1.0, 6.0) as i32,
            nearest: per <= 0.5,
        };
        let bar = self.bar_shown.then(|| Draw {
            rect: ndc(0.0, f64::from(top), wf, hf),
            step: [0.0; 2],
            taps: 1,
            nearest: true,
        });
        self.renderer.as_mut().unwrap().render(desk, bar);
    }

    fn create_window(&mut self, event_loop: &ActiveEventLoop) {
        // As wide as the screen allows, at the desktop's shape (plus the bar).
        let area = screen_area(event_loop);
        let w = area.w - 40.0;
        let h = (area.h - 40.0).min(w * self.vp.desk.h / self.vp.desk.w + bar::HEIGHT);
        let attrs = Window::default_attributes()
            .with_title(TITLE)
            .with_inner_size(LogicalSize::new(w, h))
            .with_position(LogicalPosition::new(area.x + 20.0, area.y + 20.0));
        let window = Arc::new(event_loop.create_window(attrs).expect("a window"));
        let mut renderer = Renderer::new(event_loop, window.clone());
        renderer.set_desk_size(self.vp.desk.w as usize, self.vp.desk.h as usize);
        self.renderer = Some(renderer);
        self.window = Some(window);
        self.vp.view = self.picture_size();
        self.fit(false);

        let connection = self.connection.take().expect("started once");
        let (wake, closed) = (self.proxy.clone(), self.proxy.clone());
        connection.start(
            self.pending.clone(),
            move || drop(wake.send_event(UserEvent::Frame)),
            move |why| drop(closed.send_event(UserEvent::Closed(why))),
        );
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
        if self.window.is_none() {
            #[cfg(target_os = "macos")]
            crate::macos::install_menu();
            self.create_window(event_loop);
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: UserEvent) {
        match event {
            UserEvent::Frame => self.redraw(),
            UserEvent::Closed(why) => {
                eprintln!("glidecast: {why}");
                event_loop.exit();
            }
            UserEvent::Niri(ev) => self.niri_event(ev),
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _: WindowId, event: WindowEvent) {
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
            WindowEvent::Focused(false) => self.release_all(),
            WindowEvent::ModifiersChanged(m) => self.mods = m.state(),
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
            WindowEvent::MouseWheel { delta, .. } => self.scroll(delta),
            WindowEvent::PinchGesture { delta, .. } => {
                self.zoom(self.vp.at.scale * (1.0 + delta), self.cursor, false);
            }
            WindowEvent::DoubleTapGesture { .. } => self.double_tap(),
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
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
    }

    fn exiting(&mut self, _: &ActiveEventLoop) {
        self.release_all();
        self.niri.stop();
    }
}
