//! The bar under the picture: niri's workspaces (after each output's name, when there is more
//! than one), then the focused workspace's windows left to right. Click one to go there.
//!
//! Laid out and painted here into a small BGRA image, which the renderer draws as a second
//! quad: no toolkit, so it is the same on every OS. It is repainted only when niri reports a
//! change or the window resizes.

use cosmic_text::{Attrs, Buffer, Color, Family, FontSystem, Metrics, Shaping, SwashCache};

use crate::niri::{State, Workspace};

/// The bar's height, in points.
pub const HEIGHT: f64 = 30.0;
const BUTTON_H: f64 = 20.0;
const PAD: f64 = 8.0; // inside a button, left and right
const GAP: f64 = 4.0; // between items
const EDGE: f64 = 8.0; // before the first item
const FONT: f32 = 11.0;
const OUTPUT_FONT: f32 = 10.0;
const PANEL_FONT: f32 = 12.0;
const MAX_CHARS: usize = 28;
const MIN_BUTTON: f64 = 44.0;

/// What a click on an item does.
#[derive(Clone, Debug, PartialEq)]
pub enum Target {
    Workspace(Workspace),
    Window(u64),
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Output,
    Button { on: bool },
    Separator,
}

struct Item {
    kind: Kind,
    /// The whole label, and what is shown of it.
    text: String,
    label: String,
    target: Option<Target>,
    tooltip: Option<String>,
    /// Laid out: left edge and width, in points.
    x: f64,
    w: f64,
}

struct Palette {
    bg: [u8; 4],
    border: [u8; 4],
    text: [u8; 4],
    on_text: [u8; 4],
    on_fill: [u8; 4],
    secondary: [u8; 4],
}

// RGBA; alpha blends over the bar's background.
const DARK: Palette = Palette {
    bg: [38, 38, 40, 255],
    border: [0, 0, 0, 255],
    text: [210, 210, 214, 255],
    on_text: [255, 255, 255, 255],
    on_fill: [255, 255, 255, 46],
    secondary: [140, 140, 146, 255],
};
const LIGHT: Palette = Palette {
    bg: [236, 236, 236, 255],
    border: [200, 200, 200, 255],
    text: [40, 40, 40, 255],
    on_text: [0, 0, 0, 255],
    on_fill: [0, 0, 0, 30],
    secondary: [120, 120, 120, 255],
};

pub struct Bar {
    fonts: FontSystem,
    glyphs: SwashCache,
    family: Family<'static>,
    /// cosmic-text panics shaping text with no font at all (a bare system, a build sandbox):
    /// then labels are sized by estimate and left blank.
    has_fonts: bool,
    items: Vec<Item>,
    /// The painted bar, BGRA, `size` device pixels; None until painted or after a change.
    image: Option<Vec<u8>>,
    size: (u32, u32),
    scale: f64,
    dark: bool,
}

impl Bar {
    pub fn new() -> Self {
        let fonts = FontSystem::new();
        let family = ui_family(&fonts);
        let has_fonts = !fonts.db().is_empty();
        if !has_fonts {
            eprintln!("glidecast: no fonts found; the bar's labels stay blank");
        }
        Bar {
            has_fonts,
            fonts,
            glyphs: SwashCache::new(),
            family,
            items: vec![],
            image: None,
            size: (0, 0),
            scale: 1.0,
            dark: true,
        }
    }

    /// The items for niri's current state.
    pub fn update(&mut self, niri: &State) {
        let spaces = niri.sorted_workspaces();
        let several = {
            let mut outs: Vec<_> = spaces.iter().map(|w| &w.output).collect();
            outs.dedup();
            outs.len() > 1
        };
        let mut items = vec![];
        let mut last: Option<&str> = None;
        for ws in &spaces {
            if several && last != Some(ws.output.as_str()) {
                items.push(item(Kind::Output, ws.output.clone(), None, None));
                last = Some(&ws.output);
            }
            let kind = Kind::Button { on: ws.active };
            items.push(item(
                kind,
                ws.label(),
                Some(Target::Workspace(ws.clone())),
                None,
            ));
        }
        items.push(item(Kind::Separator, String::new(), None, None));
        for w in niri.columns() {
            let t = if w.title.is_empty() {
                &w.app_id
            } else {
                &w.title
            };
            let label: String = t.chars().take(MAX_CHARS).collect();
            let kind = Kind::Button {
                on: Some(w.id) == niri.focused,
            };
            let tip = format!("{}: {}", w.app_id, w.title);
            items.push(item(kind, label, Some(Target::Window(w.id)), Some(tip)));
        }
        self.items = items;
        self.image = None;
    }

    /// The item at `x` points from the left, if it does something.
    fn hit(&self, x: f64) -> Option<&Item> {
        self.items
            .iter()
            .find(|i| i.target.is_some() && x >= i.x && x < i.x + i.w)
    }

    pub fn target(&self, x: f64) -> Option<Target> {
        self.hit(x).and_then(|i| i.target.clone())
    }

    pub fn tooltip(&self, x: f64) -> Option<String> {
        self.hit(x).and_then(|i| i.tooltip.clone())
    }

    /// The bar painted `width` points wide at `scale` device pixels per point: BGRA pixels and
    /// their size, or None when nothing changed since the last call.
    pub fn paint(&mut self, width: f64, scale: f64, dark: bool) -> Option<(&[u8], (u32, u32))> {
        let size = (
            (width * scale).round().max(1.0) as u32,
            (HEIGHT * scale).round() as u32,
        );
        if self.image.is_some() && size == self.size && scale == self.scale && dark == self.dark {
            return None;
        }
        (self.size, self.scale, self.dark) = (size, scale, dark);
        self.layout(width);
        let img = self.draw();
        self.image = Some(img);
        Some((self.image.as_deref().unwrap(), size))
    }

    fn measure(&mut self, text: &str, size: f32) -> f64 {
        if !self.has_fonts {
            return text.chars().count() as f64 * f64::from(size) * 0.6;
        }
        let b = self.shape(text, size);
        let w = b.layout_runs().map(|r| r.line_w).fold(0.0, f32::max);
        f64::from(w) / self.scale
    }

    fn shape(&mut self, text: &str, size: f32) -> Buffer {
        let px = size * self.scale as f32;
        let mut b = Buffer::new(&mut self.fonts, Metrics::new(px, px * 1.25));
        b.set_size(None, None);
        b.set_text(
            text,
            &Attrs::new().family(self.family),
            Shaping::Advanced,
            None,
        );
        b.shape_until_scroll(&mut self.fonts, false);
        b
    }

    /// Positions and widths; window labels shortened (…) when they don't all fit.
    fn layout(&mut self, width: f64) {
        for it in &mut self.items {
            it.label.clone_from(&it.text);
        }
        let mut widths = vec![];
        for i in 0..self.items.len() {
            let w = match self.items[i].kind {
                Kind::Output => self.measure(&self.items[i].label.clone(), OUTPUT_FONT) + 4.0,
                Kind::Button { .. } => self.measure(&self.items[i].label.clone(), FONT) + 2.0 * PAD,
                Kind::Separator => 1.0,
            };
            widths.push(w);
        }
        let total: f64 = widths.iter().sum::<f64>() + GAP * widths.len() as f64 + EDGE * 2.0;
        let sep = self.items.iter().position(|i| i.kind == Kind::Separator);
        if total > width
            && let Some(sep) = sep
        {
            // Workspaces keep their size; windows share what is left, evenly.
            let fixed: f64 =
                widths[..=sep].iter().sum::<f64>() + GAP * (sep + 1) as f64 + EDGE * 2.0;
            let n = self.items.len() - sep - 1;
            let each = ((width - fixed) / n as f64 - GAP).max(MIN_BUTTON);
            for (i, w) in widths.iter_mut().enumerate().skip(sep + 1) {
                if *w > each {
                    let label = self.fit(&self.items[i].text.clone(), each - 2.0 * PAD);
                    *w = self.measure(&label, FONT) + 2.0 * PAD;
                    self.items[i].label = label;
                }
            }
        }
        let mut x = EDGE;
        for (item, w) in self.items.iter_mut().zip(widths) {
            item.x = x;
            item.w = w;
            // The separator gets room either side.
            x += w + if item.kind == Kind::Separator {
                GAP * 2.0
            } else {
                GAP
            };
        }
    }

    /// The longest start of `label` that fits `room` points with an ellipsis.
    fn fit(&mut self, label: &str, room: f64) -> String {
        let chars: Vec<char> = label.chars().collect();
        let (mut lo, mut hi) = (0, chars.len());
        while lo < hi {
            let mid = (lo + hi).div_ceil(2);
            let s: String = chars[..mid].iter().collect::<String>() + "…";
            if self.measure(&s, FONT) <= room {
                lo = mid;
            } else {
                hi = mid - 1;
            }
        }
        chars[..lo].iter().collect::<String>() + "…"
    }

    fn draw(&mut self) -> Vec<u8> {
        let p = if self.dark { &DARK } else { &LIGHT };
        let (w, h) = self.size;
        let s = self.scale;
        let mut img = Canvas {
            px: vec![0; (w * h * 4) as usize],
            w,
            h,
        };
        img.fill(0.0, 0.0, f64::from(w), f64::from(h), 0.0, p.bg);
        img.fill(0.0, 0.0, f64::from(w), s.max(1.0).round(), 0.0, p.border);
        let items = std::mem::take(&mut self.items);
        for it in &items {
            let (x, iw) = (it.x * s, it.w * s);
            match it.kind {
                Kind::Separator => {
                    let top = (HEIGHT - 16.0) / 2.0 * s;
                    img.fill(x, top, s.round().max(1.0), 16.0 * s, 0.0, p.secondary);
                }
                Kind::Output => {
                    self.text(&mut img, &it.label, OUTPUT_FONT, x + 2.0 * s, p.secondary)
                }
                Kind::Button { on } => {
                    if on {
                        let top = (HEIGHT - BUTTON_H) / 2.0 * s;
                        img.fill(x, top, iw, BUTTON_H * s, 5.0 * s, p.on_fill);
                    }
                    let color = if on { p.on_text } else { p.text };
                    self.text(&mut img, &it.label, FONT, x + PAD * s, color);
                }
            }
        }
        self.items = items;
        img.px
    }

    /// Lines of text on a dark translucent panel (the stats overlay), at `scale` device
    /// pixels per point: BGRA pixels and their size.
    pub fn panel(&mut self, lines: &[String], scale: f64) -> (Vec<u8>, (u32, u32)) {
        let saved = self.scale;
        self.scale = scale;
        let pad = 8.0;
        let line = (f64::from(PANEL_FONT) * 1.35).round();
        let wide = lines
            .iter()
            .map(|l| self.measure(l, PANEL_FONT))
            .fold(0.0, f64::max);
        let w = ((wide + 2.0 * pad) * scale).ceil().max(1.0) as u32;
        let h = ((line * lines.len() as f64 + 2.0 * pad) * scale)
            .ceil()
            .max(1.0) as u32;
        let mut img = Canvas {
            px: vec![0; (w * h * 4) as usize],
            w,
            h,
        };
        img.fill(
            0.0,
            0.0,
            f64::from(w),
            f64::from(h),
            6.0 * scale,
            [0, 0, 0, 190],
        );
        for (i, l) in lines.iter().enumerate() {
            let top = (pad + line * i as f64) * scale;
            self.text_at(
                &mut img,
                l,
                PANEL_FONT,
                pad * scale,
                top,
                [235, 235, 235, 255],
            );
        }
        self.scale = saved;
        (img.px, (w, h))
    }

    /// Typing prediction's characters (predict.rs): a strip of cells `cw` × `ch` device
    /// pixels, each character in its cell, light and underlined (it is a guess), on nothing.
    pub fn guesses(&mut self, chars: &[char], cw: f64, ch: f64) -> (Vec<u8>, (u32, u32)) {
        let (w, h) = (
            ((cw * chars.len() as f64).ceil() as u32).max(1),
            (ch.ceil() as u32).max(1),
        );
        let mut img = Canvas {
            px: vec![0; (w * h * 4) as usize],
            w,
            h,
        };
        let saved = self.scale;
        self.scale = 1.0;
        let size = (ch * 0.72) as f32;
        let mut buf = [0u8; 4];
        for (i, c) in chars.iter().enumerate() {
            let t: &str = c.encode_utf8(&mut buf);
            let tw = self.measure(t, size);
            let x = cw * i as f64 + ((cw - tw) / 2.0).max(0.0);
            self.text_at(&mut img, t, size, x, ch * 0.08, [200, 200, 200, 230]);
            // The underline: a guess, not the desktop's own picture yet.
            let thick = (ch / 14.0).max(1.0);
            img.fill(
                cw * i as f64 + 1.0,
                ch - thick,
                cw - 2.0,
                thick,
                0.0,
                [200, 200, 200, 160],
            );
        }
        self.scale = saved;
        (img.px, (w, h))
    }

    /// `text` with its top-left at device pixel (`x`, `top`).
    fn text_at(
        &mut self,
        img: &mut Canvas,
        text: &str,
        size: f32,
        x: f64,
        top: f64,
        rgba: [u8; 4],
    ) {
        if !self.has_fonts {
            return;
        }
        let mut b = self.shape(text, size);
        let (left, top) = (x.round() as i32, top.round() as i32);
        let color = Color::rgba(rgba[0], rgba[1], rgba[2], rgba[3]);
        b.draw(
            &mut self.fonts,
            &mut self.glyphs,
            color,
            |gx, gy, gw, gh, c| {
                for yy in 0..gh as i32 {
                    for xx in 0..gw as i32 {
                        img.blend(left + gx + xx, top + gy + yy, [c.r(), c.g(), c.b(), c.a()]);
                    }
                }
            },
        );
    }

    /// `text` with its left edge at device pixel `x`, centred vertically.
    fn text(&mut self, img: &mut Canvas, text: &str, size: f32, x: f64, rgba: [u8; 4]) {
        if !self.has_fonts {
            return;
        }
        let mut b = self.shape(text, size);
        let line_h = f64::from(b.metrics().line_height);
        let top = ((f64::from(img.h) - line_h) / 2.0).round() as i32;
        let left = x.round() as i32;
        let color = Color::rgba(rgba[0], rgba[1], rgba[2], rgba[3]);
        b.draw(
            &mut self.fonts,
            &mut self.glyphs,
            color,
            |gx, gy, gw, gh, c| {
                for yy in 0..gh as i32 {
                    for xx in 0..gw as i32 {
                        img.blend(left + gx + xx, top + gy + yy, [c.r(), c.g(), c.b(), c.a()]);
                    }
                }
            },
        );
    }
}

fn item(kind: Kind, label: String, target: Option<Target>, tooltip: Option<String>) -> Item {
    Item {
        kind,
        text: label.clone(),
        label,
        target,
        tooltip,
        x: 0.0,
        w: 0.0,
    }
}

/// The platform's interface font when fontdb finds it, else whatever sans-serif it has.
fn ui_family(fonts: &FontSystem) -> Family<'static> {
    let wanted: &[&'static str] = if cfg!(target_os = "macos") {
        &[
            "SF Pro Text",
            "SF Pro",
            ".AppleSystemUIFont",
            "System Font",
            "Helvetica Neue",
        ]
    } else if cfg!(windows) {
        &["Segoe UI"]
    } else {
        &["Inter", "Cantarell", "Noto Sans", "DejaVu Sans"]
    };
    let db = fonts.db();
    for name in wanted {
        if db
            .faces()
            .any(|f| f.families.iter().any(|(n, _)| n == name))
        {
            return Family::Name(name);
        }
    }
    Family::SansSerif
}

/// A BGRA image being painted.
struct Canvas {
    px: Vec<u8>,
    w: u32,
    h: u32,
}

impl Canvas {
    /// Blend an RGBA colour into pixel (x, y), if it is inside.
    fn blend(&mut self, x: i32, y: i32, rgba: [u8; 4]) {
        if x < 0 || y < 0 || x >= self.w as i32 || y >= self.h as i32 {
            return;
        }
        let i = ((y as u32 * self.w + x as u32) * 4) as usize;
        let a = u32::from(rgba[3]);
        let mix = |d: u8, s: u8| ((u32::from(s) * a + u32::from(d) * (255 - a)) / 255) as u8;
        let d = &mut self.px[i..i + 4];
        d[0] = mix(d[0], rgba[2]);
        d[1] = mix(d[1], rgba[1]);
        d[2] = mix(d[2], rgba[0]);
        d[3] = 255;
    }

    /// A rectangle with corners rounded by `r`, edges antialiased.
    fn fill(&mut self, x: f64, y: f64, w: f64, h: f64, r: f64, rgba: [u8; 4]) {
        let (x0, y0) = (x.floor().max(0.0) as i32, y.floor().max(0.0) as i32);
        let (x1, y1) = ((x + w).ceil() as i32, (y + h).ceil() as i32);
        for py in y0..y1.min(self.h as i32) {
            for px in x0..x1.min(self.w as i32) {
                // Distance outside the rounded rectangle, at the pixel's centre.
                let (cx, cy) = (f64::from(px) + 0.5, f64::from(py) + 0.5);
                let dx = (x + r - cx).max(cx - (x + w - r)).max(0.0);
                let dy = (y + r - cy).max(cy - (y + h - r)).max(0.0);
                let outside = (dx * dx + dy * dy).sqrt() - r;
                // Plain edges: how much of the pixel the rectangle covers.
                let cover_x = (cx + 0.5).min(x + w) - (cx - 0.5).max(x);
                let cover_y = (cy + 0.5).min(y + h) - (cy - 0.5).max(y);
                let cover = (0.5 - outside).clamp(0.0, 1.0)
                    * cover_x.clamp(0.0, 1.0)
                    * cover_y.clamp(0.0, 1.0);
                if cover > 0.0 {
                    let a = (f64::from(rgba[3]) * cover).round() as u8;
                    self.blend(px, py, [rgba[0], rgba[1], rgba[2], a]);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::niri::Event;

    #[test]
    fn no_fonts_no_panic() {
        let mut bar = Bar::new();
        bar.has_fonts = false;
        let mut niri = State::default();
        niri.apply(Event::parse(r#"{"WorkspacesChanged":{"workspaces":[{"id":1,"idx":1,"output":"DP-1","is_active":true,"is_focused":true}]}}"#).unwrap());
        bar.update(&niri);
        assert!(bar.paint(300.0, 2.0, true).is_some());
        assert_eq!(
            bar.target(bar.items[0].x + 1.0),
            Some(Target::Workspace(niri.workspaces[&1].clone()))
        );
    }

    #[test]
    fn items_and_hits() {
        let mut niri = State::default();
        for line in [
            r#"{"WorkspacesChanged":{"workspaces":[{"id":1,"idx":1,"name":null,"output":"DP-1","is_active":true,"is_focused":true},{"id":2,"idx":2,"name":"mail","output":"DP-1","is_active":false,"is_focused":false}]}}"#,
            r#"{"WindowsChanged":{"windows":[{"id":7,"title":"a very long window title that goes on and on","app_id":"foot","workspace_id":1,"is_focused":true,"layout":{"pos_in_scrolling_layout":[1,1],"tile_size":[800.0,600.0]}}]}}"#,
        ] {
            niri.apply(Event::parse(line).unwrap());
        }
        let mut bar = Bar::new();
        bar.update(&niri);
        let labels: Vec<_> = bar.items.iter().map(|i| i.label.as_str()).collect();
        assert_eq!(labels, ["1", "mail", "", "a very long window title tha"]);

        let (img, size) = bar
            .paint(2000.0, 2.0, true)
            .map(|(i, s)| (i.len(), s))
            .unwrap();
        assert_eq!(size, (4000, 60));
        assert_eq!(img, 4000 * 60 * 4);
        assert!(
            bar.paint(2000.0, 2.0, true).is_none(),
            "unchanged: not repainted"
        );

        let mail = &bar.items[1];
        assert_eq!(
            bar.target(mail.x + 1.0),
            Some(Target::Workspace(niri.workspaces[&2].clone()))
        );
        let win = &bar.items[3];
        assert_eq!(bar.target(win.x + 1.0), Some(Target::Window(7)));
        assert!(bar.tooltip(win.x + 1.0).unwrap().starts_with("foot: "));
        assert_eq!(bar.target(1.0), None);

        // Too narrow: the window's label is cut short; wide again, it is whole again.
        bar.paint(140.0, 1.0, false);
        assert!(bar.items[3].label.ends_with('…'));
        bar.paint(2000.0, 1.0, false);
        assert_eq!(bar.items[3].label, bar.items[3].text);
    }
}
