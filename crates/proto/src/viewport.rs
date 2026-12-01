//! The viewport: the part of the desktop a client shows, and at what size.
//!
//! Units: desktop pixels for the desktop, view points (logical pixels of the client's window)
//! for the view. A [`View`] is the scale between the two plus the desktop pixel at the view's
//! top-left corner; zooming and panning only ever change that pair, so they are a transform
//! on the client's GPU and cost the desktop nothing.

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Point {
    pub x: f64,
    pub y: f64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Size {
    pub w: f64,
    pub h: f64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl Point {
    pub const fn new(x: f64, y: f64) -> Self {
        Point { x, y }
    }
}

impl Size {
    pub const fn new(w: f64, h: f64) -> Self {
        Size { w, h }
    }
}

impl Rect {
    pub const fn new(x: f64, y: f64, w: f64, h: f64) -> Self {
        Rect { x, y, w, h }
    }
    pub fn center(&self) -> Point {
        Point::new(self.x + self.w / 2.0, self.y + self.h / 2.0)
    }
}

/// The closest a client zooms in: six view points per desktop pixel.
pub const MAX_SCALE: f64 = 6.0;

/// View points per desktop pixel, and the desktop pixel at the view's top-left corner.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct View {
    pub scale: f64,
    pub origin: Point,
}

impl View {
    /// Part way from `self` to `to` (`t` in 0..=1). The scale moves evenly in log space, so a
    /// zoom from 1/4 to 1 feels as steady as one from 1 to 4.
    pub fn lerp(self, to: View, t: f64) -> View {
        let (a, b) = (self.scale.ln(), to.scale.ln());
        View {
            scale: (a + (b - a) * t).exp(),
            origin: Point::new(
                self.origin.x + (to.origin.x - self.origin.x) * t,
                self.origin.y + (to.origin.y - self.origin.y) * t,
            ),
        }
    }
}

/// Cubic ease-out: fast start, gentle landing.
pub fn ease_out(t: f64) -> f64 {
    1.0 - (1.0 - t.clamp(0.0, 1.0)).powi(3)
}

/// The desktop, the client's view of it, and where the one sits in the other.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Viewport {
    pub desk: Size,
    pub view: Size,
    pub at: View,
}

impl Viewport {
    /// Fitted: the whole desktop, as large as the view allows.
    pub fn new(desk: Size, view: Size) -> Self {
        let mut v = Viewport {
            desk,
            view,
            at: View {
                scale: 1.0,
                origin: Point::default(),
            },
        };
        v.at = v.fitted();
        v
    }

    /// The scale that shows the whole desktop.
    pub fn fit_scale(&self) -> f64 {
        let s = (self.view.w / self.desk.w).min(self.view.h / self.desk.h);
        // A zero-sized view (minimised, mid-resize) must not make every later division blow up.
        if s.is_finite() && s > 0.0 { s } else { 1e-6 }
    }

    /// At (or within rounding of) the fitted size.
    pub fn is_fitted(&self) -> bool {
        self.at.scale <= self.fit_scale() * 1.001
    }

    /// The desktop pixel under view point `p`.
    pub fn to_desk(&self, p: Point) -> Point {
        Point::new(
            self.at.origin.x + p.x / self.at.scale,
            self.at.origin.y + p.y / self.at.scale,
        )
    }

    /// `v` made legal: the scale between fitted and [`MAX_SCALE`], and the picture covering
    /// the view where it can, centred along an axis where it is smaller than the view.
    pub fn clamped(&self, v: View) -> View {
        let scale = v.scale.min(MAX_SCALE).max(self.fit_scale());
        let axis = |o: f64, desk: f64, view: f64| {
            let seen = view / scale;
            if desk <= seen {
                (desk - seen) / 2.0
            } else {
                o.clamp(0.0, desk - seen)
            }
        };
        View {
            scale,
            origin: Point::new(
                axis(v.origin.x, self.desk.w, self.view.w),
                axis(v.origin.y, self.desk.h, self.view.h),
            ),
        }
    }

    /// The whole desktop.
    pub fn fitted(&self) -> View {
        self.clamped(View {
            scale: self.fit_scale(),
            origin: Point::default(),
        })
    }

    /// Scale `scale`, keeping the desktop pixel under view point `around` where it is.
    pub fn zoomed(&self, scale: f64, around: Point) -> View {
        let d = self.to_desk(around);
        let s = scale.min(MAX_SCALE).max(self.fit_scale());
        self.clamped(View {
            scale: s,
            origin: Point::new(d.x - around.x / s, d.y - around.y / s),
        })
    }

    /// `r` (desktop pixels) as large as it fits, centred.
    pub fn showing(&self, r: Rect) -> View {
        let s = (self.view.w / r.w).min(self.view.h / r.h);
        let s = s.min(MAX_SCALE).max(self.fit_scale());
        let c = r.center();
        self.clamped(View {
            scale: s,
            origin: Point::new(c.x - self.view.w / s / 2.0, c.y - self.view.h / s / 2.0),
        })
    }

    /// Moved by `dx`, `dy` view points, the way content follows two fingers.
    pub fn panned(&self, dx: f64, dy: f64) -> View {
        self.clamped(View {
            scale: self.at.scale,
            origin: Point::new(
                self.at.origin.x - dx / self.at.scale,
                self.at.origin.y - dy / self.at.scale,
            ),
        })
    }

    /// Where the whole desktop picture lands, in view points (it may reach past the view).
    /// The part of the desktop on screen, in desktop pixels (all of it when fitted): what a
    /// server needs to send (phase 4's viewport).
    pub fn visible(&self) -> Rect {
        let a = self.to_desk(Point::new(0.0, 0.0));
        let b = self.to_desk(Point::new(self.view.w, self.view.h));
        let (x0, y0) = (a.x.clamp(0.0, self.desk.w), a.y.clamp(0.0, self.desk.h));
        let (x1, y1) = (b.x.clamp(0.0, self.desk.w), b.y.clamp(0.0, self.desk.h));
        Rect::new(x0, y0, x1 - x0, y1 - y0)
    }

    pub fn picture(&self) -> Rect {
        let s = self.at.scale;
        Rect::new(
            -self.at.origin.x * s,
            -self.at.origin.y * s,
            self.desk.w * s,
            self.desk.h * s,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    // A 5120x1440 ultrawide in a 1280x720 window: fitted at 1/4, letterboxed top and bottom.
    fn wide() -> Viewport {
        Viewport::new(Size::new(5120.0, 1440.0), Size::new(1280.0, 720.0))
    }

    #[test]
    fn visible_part() {
        let mut v = wide();
        let r = v.visible();
        assert!(close(r.x, 0.0) && close(r.w, 5120.0) && close(r.h, 1440.0));
        // One desktop pixel per point, at the left: 1280x720 of it.
        v.at = v.clamped(View {
            scale: 1.0,
            origin: Point::new(0.0, 0.0),
        });
        let r = v.visible();
        assert!(close(r.w, 1280.0) && close(r.h, 720.0));
    }

    #[test]
    fn fits_and_centres() {
        let v = wide();
        assert!(close(v.at.scale, 0.25));
        assert!(v.is_fitted());
        // 720 points show 2880 desktop rows: the 1440 sit in the middle.
        assert!(close(v.at.origin.x, 0.0));
        assert!(close(v.at.origin.y, -720.0));
        let p = v.picture();
        assert!(close(p.y, 180.0) && close(p.h, 360.0) && close(p.w, 1280.0));
    }

    #[test]
    fn zoom_keeps_the_point_under_the_cursor() {
        let mut v = wide();
        let cursor = Point::new(400.0, 360.0);
        let before = v.to_desk(cursor);
        v.at = v.zoomed(1.0, cursor);
        assert!(close(v.at.scale, 1.0));
        let after = v.to_desk(cursor);
        assert!(close(before.x, after.x) && close(before.y, after.y));
        assert!(!v.is_fitted());
    }

    #[test]
    fn zoom_is_bounded() {
        let mut v = wide();
        v.at = v.zoomed(100.0, Point::new(0.0, 0.0));
        assert!(close(v.at.scale, MAX_SCALE));
        v.at = v.zoomed(0.01, Point::new(0.0, 0.0));
        assert!(close(v.at.scale, 0.25));
        assert_eq!(v.at, v.fitted());
    }

    #[test]
    fn panning_stops_at_the_edges() {
        let mut v = wide();
        v.at = v.zoomed(1.0, Point::new(0.0, 0.0));
        v.at = v.panned(10_000.0, 10_000.0); // content dragged right and down, past the corner
        assert!(close(v.at.origin.x, 0.0) && close(v.at.origin.y, 0.0));
        v.at = v.panned(-100_000.0, -100_000.0);
        assert!(close(v.at.origin.x, 5120.0 - 1280.0));
        assert!(close(v.at.origin.y, 1440.0 - 720.0));
    }

    #[test]
    fn shows_a_rect_centred() {
        let v = wide();
        // A 1280-wide column in the middle of the desktop: 720/1440 limits the scale to 1/2.
        let at = v.showing(Rect::new(1920.0, 0.0, 1280.0, 1440.0));
        assert!(close(at.scale, 0.5));
        assert!(close(at.origin.x, 2560.0 - 1280.0));
        assert!(close(at.origin.y, 0.0));
    }

    #[test]
    fn lerp_is_even_in_log_scale() {
        let a = View {
            scale: 0.25,
            origin: Point::new(0.0, 0.0),
        };
        let b = View {
            scale: 4.0,
            origin: Point::new(100.0, 50.0),
        };
        let mid = a.lerp(b, 0.5);
        assert!(close(mid.scale, 1.0));
        assert!(close(mid.origin.x, 50.0) && close(mid.origin.y, 25.0));
        assert_eq!(a.lerp(b, 1.0).origin, b.origin);
        assert!(close(ease_out(0.0), 0.0) && close(ease_out(1.0), 1.0) && ease_out(0.5) > 0.5);
    }

    #[test]
    fn empty_view_does_not_divide_by_zero() {
        let v = Viewport::new(Size::new(5120.0, 1440.0), Size::new(0.0, 0.0));
        assert!(v.at.scale > 0.0 && v.at.origin.x.is_finite());
    }
}
