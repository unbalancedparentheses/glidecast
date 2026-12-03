//! Single windows (feature::WINDOWS): a niri window in a Mac window of its own, from a video
//! stream of its own (niri casts the window wherever it is, on screen or not).
//!
//! - Opened by a right click on a window in the bar, or `glidecast --window "title, app id or
//!   niri id"` (then without the whole-desktop viewer unless `--desktop`); several at once.
//! - Its picture is the window at one desktop pixel per point, or smaller if it doesn't fit
//!   the screen. Resizing the Mac window sets the niri window's width (`SetWindowWidth`;
//!   a tiled window stays where it is in its column) and the Mac window takes the window's
//!   height as niri draws it; a floating window's height follows the Mac window too.
//! - Focusing it has niri focus the window, so keys go to it. The pointer, while it is the
//!   focused Mac window (or a button is held in it), goes to the server as a point of the
//!   window's picture (feature::WINDOW_POINTER): the server finds where niri shows the
//!   window, tiled or floating, and puts the desktop's pointer there; a click on a window
//!   that isn't on screen has niri bring it on first. An older server takes the pointer onto
//!   floating windows only (niri says where they are), a click elsewhere only focusing.
//! - It closes when the window does (or niri stops casting it); closing it ends the stream.

use std::sync::Arc;
use std::time::{Duration, Instant};

use glidecast_proto::{Point, Rect};
use winit::dpi::{LogicalSize, PhysicalSize};
use winit::event_loop::ActiveEventLoop;
use winit::window::Window;

use crate::niri;
use crate::render::{Draw, Renderer};

/// A Mac window resized by hand: the width goes to niri this long after the last change.
const RESIZE_SETTLE: Duration = Duration::from_millis(150);
/// Resizes within this long of our own (following the window's size) are ours, not the user's.
const OWN_RESIZE: Duration = Duration::from_millis(400);

pub struct WinView {
    /// The niri window shown, and its stream once the server opened it.
    pub niri: u64,
    pub stream: Option<u16>,
    pub window: Arc<Window>,
    renderer: Renderer,
    /// Desktop pixels per point: 1, or more for a window larger than the screen.
    per_point: f64,
    /// The size of the pictures (the window as niri casts it, with its shadows).
    pub size: Option<(u32, u32)>,
    /// A width the user dragged the Mac window to (points), and when, not yet sent to niri.
    pub resized: Option<(f64, Instant)>,
    /// When we last sized the Mac window ourselves.
    sized_at: Option<Instant>,
    /// Buttons held in it, and wheel scrolling not yet a whole click.
    pub buttons: u8,
    pub wheel: f64,
    /// Where the pointer is in it (points), for the pointer to go to the desktop.
    pub cursor: Point,
    /// Pictures drawn, and when the first was (GLIDECAST_TEST_SECS reports them).
    pub frames: u64,
    pub first: Option<Instant>,
}

impl WinView {
    /// A Mac window for niri window `w`, its title the window's; `background`: never shown or
    /// focused (tests).
    pub fn new(
        event_loop: &ActiveEventLoop,
        w: &niri::Window,
        area: Rect,
        background: bool,
    ) -> WinView {
        let (ww, wh) = w.window_size;
        let per_point = (ww / (area.w - 40.0).max(200.0))
            .max(wh / (area.h - 60.0).max(200.0))
            .max(1.0);
        let attrs = Window::default_attributes()
            .with_title(title(w))
            .with_active(!background)
            .with_inner_size(LogicalSize::new(
                (ww / per_point).max(100.0),
                (wh / per_point).max(60.0),
            ));
        let window = Arc::new(event_loop.create_window(attrs).expect("a window"));
        #[cfg(target_os = "macos")]
        if background {
            crate::macos::invisible(&window);
        }
        let renderer = Renderer::new(event_loop, window.clone(), true);
        WinView {
            niri: w.id,
            stream: None,
            window,
            renderer,
            per_point,
            size: None,
            resized: None,
            sized_at: Some(Instant::now()),
            buttons: 0,
            wheel: 0.0,
            cursor: Point::default(),
            frames: 0,
            first: None,
        }
    }

    /// Draw a new picture of the window (or the last again); follow its size.
    pub fn draw(&mut self, picture: Option<&crate::decode::Picture>) {
        if let Some(p) = picture {
            let size = p.size();
            if self.size != Some(size) {
                self.renderer
                    .set_desk_size(size.0 as usize, size.1 as usize);
                self.size = Some(size);
                self.follow_size();
            }
            self.renderer.picture(p, [0, 0, size.0, size.1]);
            self.frames += 1;
            self.first.get_or_insert_with(Instant::now);
        }
        let Some((w, h)) = self.size else { return };
        let inner = self.window.inner_size();
        let Some((rect, per)) = fit((w, h), inner) else {
            return;
        };
        let (iw, ih) = (f64::from(inner.width), f64::from(inner.height));
        let ndc = [
            (rect[0] / iw * 2.0 - 1.0) as f32,
            (1.0 - rect[1] / ih * 2.0) as f32,
            (rect[2] / iw * 2.0 - 1.0) as f32,
            (1.0 - rect[3] / ih * 2.0) as f32,
        ];
        let desk = Draw {
            rect: ndc,
            step: [(per / f64::from(w)) as f32, (per / f64::from(h)) as f32],
            taps: per.ceil().clamp(1.0, 6.0) as i32,
            nearest: per <= 0.5,
            bright: 1.0,
        };
        self.renderer.render(desk, None, None);
    }

    /// The Mac window at the picture's size (the window resized on the desktop), unless the
    /// user is resizing it.
    fn follow_size(&mut self) {
        let Some((w, h)) = self.size else { return };
        if self.resized.is_some() {
            return;
        }
        let want = LogicalSize::new(f64::from(w) / self.per_point, f64::from(h) / self.per_point);
        let have = self
            .window
            .inner_size()
            .to_logical::<f64>(self.window.scale_factor());
        if (have.width - want.width).abs() < 1.0 && (have.height - want.height).abs() < 1.0 {
            return;
        }
        self.sized_at = Some(Instant::now());
        let _ = self.window.request_inner_size(want);
    }

    pub fn resize(&mut self, size: PhysicalSize<u32>) {
        self.renderer.resize(size.width, size.height);
        let ours = self.sized_at.is_some_and(|t| t.elapsed() < OWN_RESIZE);
        let logical = size.to_logical::<f64>(self.window.scale_factor());
        if !ours && let Some((w, _)) = self.size {
            let shown = f64::from(w) / self.per_point;
            if (logical.width - shown).abs() >= 1.0 {
                self.resized = Some((logical.width, Instant::now()));
            }
        }
        self.window.request_redraw();
    }

    /// A width the user settled on, as niri's width for the window (its own logical pixels:
    /// the Mac window's width less the picture's margins, the shadows niri casts around the
    /// window), and a floating window's height too, once the dragging has stopped a moment.
    pub fn settled(&mut self, w: &niri::Window) -> Option<(i32, Option<i32>)> {
        let (width, at) = self.resized?;
        if at.elapsed() < RESIZE_SETTLE {
            return None;
        }
        self.resized = None;
        // Then the Mac window follows what niri makes of it.
        self.sized_at = None;
        let (pw, ph) = self.size?;
        let target = (width * self.per_point - (f64::from(pw) - w.window_size.0)).round();
        let height = w.floating.then(|| {
            let logical = self
                .window
                .inner_size()
                .to_logical::<f64>(self.window.scale_factor());
            (logical.height * self.per_point - (f64::from(ph) - w.window_size.1)).round() as i32
        });
        ((target - w.window_size.0).abs() >= 2.0 || height.is_some())
            .then_some((target.max(50.0) as i32, height))
    }

    /// When a resize is due to go to niri.
    pub fn due(&self) -> Option<Instant> {
        self.resized.map(|(_, at)| at + RESIZE_SETTLE)
    }

    /// Where the pointer is in the picture (its pixels), None off it.
    pub fn to_picture(&self) -> Option<(f64, f64)> {
        let (pw, ph) = self.size?;
        let (rect, per) = fit((pw, ph), self.window.inner_size())?;
        let s = self.window.scale_factor();
        to_picture((self.cursor.x * s, self.cursor.y * s), rect, per, (pw, ph))
    }

    /// The picture's pixel nearest the pointer (a drag gone past its edge).
    pub fn to_picture_edge(&self) -> Option<(f64, f64)> {
        let (pw, ph) = self.size?;
        let (rect, per) = fit((pw, ph), self.window.inner_size())?;
        let s = self.window.scale_factor();
        let (x, y) = (
            (self.cursor.x * s - rect[0]) * per,
            (self.cursor.y * s - rect[1]) * per,
        );
        Some((
            x.clamp(0.0, f64::from(pw) - 1.0),
            y.clamp(0.0, f64::from(ph) - 1.0),
        ))
    }

    /// Where the pointer is on the desktop (its pixels), if niri says where the window is: a
    /// floating window on its output's shown workspace. None elsewhere, or off the window.
    /// (For a server without feature::WINDOW_POINTER, which finds any window itself.)
    pub fn to_desk(&self, w: &niri::Window, shown: bool) -> Option<(f64, f64)> {
        let tile = w.tile_pos.filter(|_| shown)?;
        let p = self.to_picture()?;
        to_desk(p, self.size?, w.window_size, tile, w.offset_in_tile)
    }

    pub fn set_title(&self, w: &niri::Window) {
        self.window.set_title(&title(w));
    }
}

fn title(w: &niri::Window) -> String {
    if w.title.is_empty() {
        format!("{} — glidecast", w.app_id)
    } else {
        format!("{} — glidecast", w.title)
    }
}

/// The picture `size` fitted into a window of `inner` device pixels, centred, its shape kept:
/// its rectangle there (left, top, right, bottom) and picture pixels per device pixel.
fn fit(size: (u32, u32), inner: PhysicalSize<u32>) -> Option<([f64; 4], f64)> {
    let (w, h) = (f64::from(size.0), f64::from(size.1));
    let (iw, ih) = (f64::from(inner.width), f64::from(inner.height));
    if w < 1.0 || h < 1.0 || iw < 1.0 || ih < 1.0 {
        return None;
    }
    let k = (iw / w).min(ih / h);
    let (dw, dh) = (w * k, h * k);
    let (x, y) = (((iw - dw) / 2.0).round(), ((ih - dh) / 2.0).round());
    Some(([x, y, x + dw, y + dh], 1.0 / k))
}

/// Device pixel `d` of a Mac window whose picture (`size` pixels) is drawn in `rect` at `per`
/// picture pixels per device pixel, as a picture pixel; None off the picture.
fn to_picture(d: (f64, f64), rect: [f64; 4], per: f64, size: (u32, u32)) -> Option<(f64, f64)> {
    let (x, y) = ((d.0 - rect[0]) * per, (d.1 - rect[1]) * per);
    (x >= 0.0 && y >= 0.0 && x < f64::from(size.0) && y < f64::from(size.1)).then_some((x, y))
}

/// A picture pixel `p` of a window cast `pic` pixels large, as a desktop position: the
/// window's own `size` sits in the middle of the picture (niri casts its shadows around it),
/// at `offset` in its tile, the tile at `tile` on the output. None off the window.
fn to_desk(
    p: (f64, f64),
    pic: (u32, u32),
    size: (f64, f64),
    tile: (f64, f64),
    offset: (f64, f64),
) -> Option<(f64, f64)> {
    let margin = (
        ((f64::from(pic.0) - size.0) / 2.0).max(0.0),
        ((f64::from(pic.1) - size.1) / 2.0).max(0.0),
    );
    let (x, y) = (p.0 - margin.0, p.1 - margin.1);
    if x < 0.0 || y < 0.0 || x >= size.0 || y >= size.1 {
        return None;
    }
    Some((tile.0 + offset.0 + x, tile.1 + offset.1 + y))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pictures_fit_their_windows() {
        // 1:1.
        let (r, per) = fit((1266, 1378), PhysicalSize::new(1266, 1378)).unwrap();
        assert_eq!((r, per), ([0.0, 0.0, 1266.0, 1378.0], 1.0));
        // Half as tall: half size, centred sideways.
        let (r, per) = fit((1000, 1000), PhysicalSize::new(1000, 500)).unwrap();
        assert_eq!(per, 2.0);
        assert_eq!(r, [250.0, 0.0, 750.0, 500.0]);
        assert!(fit((0, 10), PhysicalSize::new(10, 10)).is_none());
    }

    #[test]
    fn mac_window_points_to_picture_points() {
        // 1:1, the picture filling the window.
        let (r, per) = fit((1266, 1378), PhysicalSize::new(1266, 1378)).unwrap();
        assert_eq!(
            to_picture((0.0, 0.0), r, per, (1266, 1378)),
            Some((0.0, 0.0))
        );
        assert_eq!(
            to_picture((1265.0, 1377.0), r, per, (1266, 1378)),
            Some((1265.0, 1377.0))
        );
        // A retina window half the picture's size, letterboxed sideways.
        let (r, per) = fit((1000, 1000), PhysicalSize::new(1000, 500)).unwrap();
        assert_eq!(
            to_picture((250.0, 0.0), r, per, (1000, 1000)),
            Some((0.0, 0.0))
        );
        assert_eq!(
            to_picture((500.0, 250.0), r, per, (1000, 1000)),
            Some((500.0, 500.0))
        );
        // In the bars beside it: off the picture.
        assert_eq!(to_picture((100.0, 100.0), r, per, (1000, 1000)), None);
        assert_eq!(to_picture((800.0, 100.0), r, per, (1000, 1000)), None);
    }

    #[test]
    fn pointer_onto_a_floating_window() {
        // A 400×300 window cast with 10 pixels of shadow around it, its tile at (100, 50).
        let at = |p| to_desk(p, (420, 320), (400.0, 300.0), (100.0, 50.0), (0.0, 0.0));
        assert_eq!(at((10.0, 10.0)), Some((100.0, 50.0)));
        assert_eq!(at((409.0, 309.0)), Some((499.0, 349.0)));
        // In the shadow: not the window.
        assert_eq!(at((5.0, 100.0)), None);
        assert_eq!(at((415.0, 100.0)), None);
    }
}
