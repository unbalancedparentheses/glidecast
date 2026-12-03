//! Where niri's focused window is on the captured picture, for more quality there
//! ([`crate::encode::Quality`]: a region of interest some QP better than the rest).
//!
//! niri 26.04's IPC gives every window's tile size, but its place only for floating windows
//! (`tile_pos_in_workspace_view`); a tiled one's depends on the view's scroll, which IPC
//! doesn't give. The picture does: niri draws its focus ring around the focused tile, a few
//! pixels wide, in the active colour or gradient, read from niri's own config ([`Look`]:
//! the user's fades from the accent blue into violet; without a config, anything bright and
//! bluish). So a row of the captured picture across the tile has two runs of ring pixels of
//! the same width L, the tile's width + L apart, and a column through the left one (or the
//! right one) a run as tall as the tile. [`find`] looks for exactly that: when found, the
//! place is exact to the pixel; when not (the ring off, a fullscreen window, the tile off the
//! output), there is no region at all. A watcher thread asks niri for the focused window
//! every [`POLL`], and reads the config again when it changes. `scripts/test-focus.sh`
//! checks it.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use crate::capture::Capturer;

const POLL: Duration = Duration::from_millis(250);

/// The focused tile as niri says, in the captured picture's pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Tile {
    pub id: u64,
    pub size: (u32, u32),
    /// Floating: where IPC says it is (a hint, see [`find`]).
    pub at: Option<(i32, i32)>,
    /// What the active focus ring looks like, from niri's config.
    pub look: Look,
}

/// The focused window of output `output`'s active workspace, kept up to date from niri's
/// socket `path` (None while no window there has the focus).
pub fn watch(path: PathBuf, output: String) -> Arc<Mutex<Option<Tile>>> {
    let shared = Arc::new(Mutex::new(None));
    let out = shared.clone();
    let _ = thread::Builder::new().name("focus".into()).spawn(move || {
        let config = config_path(&path);
        let mut look = (Look::default(), None);
        let mut logged = false;
        loop {
            // niri reloads its config when it changes: so do we.
            if let Some(c) = &config {
                let at = std::fs::metadata(c).and_then(|m| m.modified()).ok();
                if at != look.1 {
                    let l =
                        std::fs::read_to_string(c).map_or(Look::default(), |k| Look::from_kdl(&k));
                    if !logged || l != look.0 {
                        eprintln!(
                            "glidecast-server: focus: niri's ring {l:?} (from {})",
                            c.display()
                        );
                        logged = true;
                    }
                    look = (l, at);
                }
            }
            let t = focused(&path, &output).map(|t| Tile { look: look.0, ..t });
            *out.lock().unwrap() = t;
            // The session is over when only this thread holds it.
            if Arc::strong_count(&out) == 1 {
                return;
            }
            thread::sleep(POLL);
        }
    });
    shared
}

fn focused(path: &PathBuf, output: &str) -> Option<Tile> {
    let s = UnixStream::connect(path).ok()?;
    s.set_read_timeout(Some(Duration::from_secs(1))).ok()?;
    let mut r = BufReader::new(s.try_clone().ok()?);
    let mut ask = |q: &str| -> Option<serde_json::Value> {
        (&s).write_all(format!("{q}\n").as_bytes()).ok()?;
        let mut line = String::new();
        r.read_line(&mut line).ok()?;
        let v: serde_json::Value = serde_json::from_str(&line).ok()?;
        Some(v["Ok"].as_object()?.values().next()?.clone())
    };
    let w = ask(r#""FocusedWindow""#)?;
    let ws = ask(r#""Workspaces""#)?;
    let outputs = ask(r#""Outputs""#)?;
    let wsid = w["workspace_id"].as_u64()?;
    let on_ours = ws.as_array()?.iter().any(|x| {
        x["id"].as_u64() == Some(wsid)
            && x["output"].as_str() == Some(output)
            && x["is_active"].as_bool() == Some(true)
    });
    if !on_ours {
        return None;
    }
    let scale = outputs[output]["logical"]["scale"].as_f64().unwrap_or(1.0);
    let l = &w["layout"];
    let pair = |v: &serde_json::Value| Some((v[0].as_f64()? * scale, v[1].as_f64()? * scale));
    let size = pair(&l["tile_size"])?;
    Some(Tile {
        id: w["id"].as_u64()?,
        size: (size.0.round() as u32, size.1.round() as u32),
        at: pair(&l["tile_pos_in_workspace_view"])
            .map(|p| (p.0.round() as i32, p.1.round() as i32)),
        look: Look::default(),
    })
}

/// niri's config file, for the niri whose socket is `sock` (niri.<display>.<pid>.sock): its
/// `-c`/`--config`, else its NIRI_CONFIG, else $XDG_CONFIG_HOME or ~/.config's niri/config.kdl.
fn config_path(sock: &std::path::Path) -> Option<PathBuf> {
    let name = sock.file_name()?.to_str()?;
    let pid: u32 = name
        .strip_suffix(".sock")?
        .rsplit('.')
        .next()?
        .parse()
        .ok()?;
    let proc = PathBuf::from(format!("/proc/{pid}"));
    let cwd = std::fs::read_link(proc.join("cwd")).unwrap_or_default();
    let args = std::fs::read(proc.join("cmdline")).ok()?;
    let args: Vec<String> = args
        .split(|&b| b == 0)
        .map(|a| String::from_utf8_lossy(a).into_owned())
        .collect();
    for (i, a) in args.iter().enumerate() {
        let given = match a.as_str() {
            "-c" | "--config" => args.get(i + 1).cloned(),
            _ => a.strip_prefix("--config=").map(str::to_owned),
        };
        if let Some(c) = given {
            return Some(cwd.join(c));
        }
    }
    let env = std::fs::read(proc.join("environ")).unwrap_or_default();
    let var = |k: &str| {
        env.split(|&b| b == 0).find_map(|kv| {
            let kv = std::str::from_utf8(kv).ok()?;
            kv.strip_prefix(k)?.strip_prefix('=').map(str::to_owned)
        })
    };
    if let Some(c) = var("NIRI_CONFIG").filter(|c| !c.is_empty()) {
        return Some(cwd.join(c));
    }
    let base = var("XDG_CONFIG_HOME")
        .filter(|c| !c.is_empty())
        .map(PathBuf::from)
        .or_else(|| var("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(base.join("niri/config.kdl"))
}

/// What niri's active focus ring looks like: a colour, or a gradient between two (as niri
/// draws it by default, in sRGB: every pixel of the ring is on the line between them, give
/// or take [`Look::slack`]); off; or, with no config to read, niri's default blue (and
/// anything bright and bluish, as before the config was read).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Look {
    #[default]
    Bluish,
    Off,
    /// From, to (R, G, B), and how far off a pixel may be (per channel).
    Colors([u8; 3], [u8; 3], u8),
}

impl Look {
    /// From a niri config: `layout { focus-ring { ... } }`'s `off`, `active-color` and
    /// `active-gradient` (the gradient wins, as in niri). Colours niri takes that this
    /// doesn't read (CSS names): the bluish rule.
    pub fn from_kdl(src: &str) -> Look {
        let mut off = false;
        let mut color = None;
        let mut gradient = None;
        for (path, st) in statements(src) {
            if path != ["layout", "focus-ring"] {
                continue;
            }
            let mut words = st.split_whitespace();
            match words.next() {
                Some("off") => off = true,
                Some("on") => off = false,
                Some("active-color") => {
                    color = Some(parse_color(st["active-color".len()..].trim()))
                }
                Some("active-gradient") => {
                    let prop = |k: &str| {
                        let at = st.find(&format!("{k}="))? + k.len() + 1;
                        let v = st[at..].strip_prefix('"')?;
                        Some(v[..v.find('"')?].to_owned())
                    };
                    let srgb = prop("in").is_none_or(|i| i.starts_with("srgb"));
                    gradient = Some((
                        prop("from").and_then(|c| parse_color(&format!("\"{c}\""))),
                        prop("to").and_then(|c| parse_color(&format!("\"{c}\""))),
                        srgb,
                    ));
                }
                _ => {}
            }
        }
        if off {
            return Look::Off;
        }
        match (gradient, color) {
            (Some((Some(a), Some(b), srgb)), _) => Look::Colors(a, b, if srgb { 28 } else { 56 }),
            (Some(_), _) => Look::Bluish,
            (None, Some(Some(c))) => Look::Colors(c, c, 28),
            (None, Some(None)) => Look::Bluish,
            // niri's default: #7fc8ff.
            (None, None) => Look::Colors([0x7f, 0xc8, 0xff], [0x7f, 0xc8, 0xff], 28),
        }
    }

    /// A pixel (B, G, R, X) of the active ring.
    fn matches(&self, p: &[u8]) -> bool {
        match *self {
            Look::Off => false,
            Look::Bluish => {
                let (b, g, r) = (i32::from(p[0]), i32::from(p[1]), i32::from(p[2]));
                b >= 150 && b >= r + 20 && b + 16 >= g
            }
            Look::Colors(a, b, slack) => {
                let px = [f32::from(p[2]), f32::from(p[1]), f32::from(p[0])];
                let a = a.map(f32::from);
                let d = [0, 1, 2].map(|i| f32::from(b[i]) - a[i]);
                let len = d.iter().map(|x| x * x).sum::<f32>();
                let t = if len > 0.0 {
                    ((0..3).map(|i| (px[i] - a[i]) * d[i]).sum::<f32>() / len).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                (0..3).all(|i| (px[i] - (a[i] + t * d[i])).abs() <= f32::from(slack))
            }
        }
    }
}

/// "#rgb", "#rgba", "#rrggbb", "#rrggbbaa" or "rgb(r, g, b)"/"rgba(...)", quoted.
fn parse_color(s: &str) -> Option<[u8; 3]> {
    let s = s.trim().strip_prefix('"')?;
    let s = &s[..s.find('"')?];
    if let Some(h) = s.strip_prefix('#') {
        let h: Vec<u8> = h
            .chars()
            .map(|c| c.to_digit(16).map(|d| d as u8))
            .collect::<Option<_>>()?;
        return match h.len() {
            3 | 4 => Some([h[0] * 17, h[1] * 17, h[2] * 17]),
            6 | 8 => Some([h[0] * 16 + h[1], h[2] * 16 + h[3], h[4] * 16 + h[5]]),
            _ => None,
        };
    }
    let inner = s
        .strip_prefix("rgba(")
        .or_else(|| s.strip_prefix("rgb("))?
        .strip_suffix(')')?;
    let v: Vec<u8> = inner
        .split(',')
        .take(3)
        .map(|x| x.trim().parse().ok())
        .collect::<Option<_>>()?;
    (v.len() == 3).then(|| [v[0], v[1], v[2]])
}

/// A KDL document's statements (a node's line, without its children), each with the names
/// of the nodes it is inside; comments and nodes commented out with `/-` left out. Enough
/// for niri's config, not a KDL parser.
fn statements(src: &str) -> Vec<(Vec<String>, String)> {
    let mut out = vec![];
    let mut path: Vec<String> = vec![];
    let mut cur = String::new();
    let mut chars = src.chars().peekable();
    let flush = |path: &Vec<String>, cur: &mut String, out: &mut Vec<(Vec<String>, String)>| {
        let st = cur.trim();
        if !st.is_empty() && !st.starts_with("/-") && !path.iter().any(|p| p.starts_with("/-")) {
            out.push((path.clone(), st.to_owned()));
        }
        cur.clear();
    };
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                cur.push(c);
                while let Some(c) = chars.next() {
                    cur.push(c);
                    if c == '\\' {
                        if let Some(n) = chars.next() {
                            cur.push(n);
                        }
                    } else if c == '"' {
                        break;
                    }
                }
            }
            '/' if chars.peek() == Some(&'/') => {
                for c in chars.by_ref() {
                    if c == '\n' {
                        break;
                    }
                }
                flush(&path, &mut cur, &mut out);
            }
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                let mut last = ' ';
                for c in chars.by_ref() {
                    if last == '*' && c == '/' {
                        break;
                    }
                    last = c;
                }
            }
            '{' => {
                let name = cur.split_whitespace().next().unwrap_or("").to_owned();
                path.push(name);
                cur.clear();
            }
            '}' => {
                flush(&path, &mut cur, &mut out);
                path.pop();
            }
            '\n' | ';' => flush(&path, &mut cur, &mut out),
            _ => cur.push(c),
        }
    }
    flush(&path, &mut cur, &mut out);
    out
}

/// Runs of ring pixels in a line of pixels: (start, length).
fn runs(px: &[u8], look: &Look) -> Vec<(u32, u32)> {
    let mut out = vec![];
    let mut start = None;
    let n = px.len() / 4;
    for i in 0..=n {
        let on = i < n && look.matches(&px[i * 4..i * 4 + 4]);
        match (on, start) {
            (true, None) => start = Some(i),
            (false, Some(s)) => {
                out.push((s as u32, (i - s) as u32));
                start = None;
            }
            _ => {}
        }
    }
    out
}

/// In a row across the tile: where tiles `width` wide start, and the ring's width: framed
/// by a run of ring pixels starting at the left ring's outer edge and one ending at the right
/// ring's, the tile's width and two ring widths (1 to 8 each, the same) apart. Runs, not their lengths:
/// a window whose edge is bluish too merges into its ring's run (one run, even, for a window
/// bluish all over), but the outer edges stay where they are.
pub fn columns(row: &[u8], width: u32, look: &Look) -> Vec<(u32, u32)> {
    let rs = runs(row, look);
    let mut out = vec![];
    for &(a, _) in &rs {
        for &(b, lb) in &rs {
            let e = b + lb;
            let rings = e.saturating_sub(a + width);
            if b + lb > a + width && (2..=16).contains(&rings) && rings % 2 == 0 {
                out.push((a + rings / 2, rings / 2));
            }
        }
    }
    out
}

/// In a column through the left ring: where the tile `height` tall starts (the ring's run
/// as tall as the tile and its ring, give or take rounded corners).
pub fn row(col: &[u8], height: u32, look: &Look) -> Option<u32> {
    runs(col, look)
        .into_iter()
        .filter(|&(_, l)| l + 80 >= height && l <= height + 18)
        .max_by_key(|&(_, l)| l)
        .map(|(s, l)| {
            // The run is the tile's height and two ring widths, less what rounded corners
            // take, the same at both ends.
            let ring = (l.saturating_sub(height)) / 2;
            if l >= height {
                s + ring
            } else {
                s.saturating_sub((height - l) / 2)
            }
        })
}

/// The focused tile on the last captured picture (`w` × `h`), (x, y, w, h); None if its
/// ring isn't found. A floating tile's place from IPC says which row to look in first (it
/// once seemed 280 px off in y: that was a nested niri's picture, upside down in its buffers;
/// [`Capturer::flipped`] turns it). The ring decides the place.
pub fn find(cap: &Capturer, (w, h): (u32, u32), t: &Tile) -> Option<[u32; 4]> {
    let (tw, th) = t.size;
    if tw < 32 || th < 32 || tw > w || th > h || t.look == Look::Off {
        return None;
    }
    let look = &t.look;
    let clip = |x: i32, y: i32| -> Option<[u32; 4]> {
        let x0 = x.max(0) as u32;
        let y0 = y.max(0) as u32;
        let x1 = ((x + tw as i32).max(0) as u32).min(w);
        let y1 = ((y + th as i32).max(0) as u32).min(h);
        (x1 > x0 + 16 && y1 > y0 + 16).then_some([x0, y0, x1 - x0, y1 - y0])
    };
    let mut rows = vec![h / 2, h / 3, h * 2 / 3];
    if let Some((_, y)) = t.at {
        // An output upside down in its buffers (a nested niri's) is captured so.
        let y = if cap.flipped() {
            h as i32 - y - th as i32
        } else {
            y
        };
        rows.insert(0, (y + th as i32 / 2).clamp(0, h as i32 - 1) as u32);
    }
    for y in rows {
        let line = cap.read([0, y, w, 1])?;
        for (x, ring) in columns(&line, tw, look) {
            // A tile-tall run in a column through the left ring's middle and one through
            // the right's, the same top: a false pair of runs in a row rarely has those. With
            // the ring's own colours (from niri's config) one is enough: the other ring may be
            // under a floating window.
            let col = |cx: u32| {
                cap.read([cx.min(w - 1), 0, 1, h])
                    .and_then(|c| row(&c, th, look))
            };
            let left = col(x.saturating_sub(ring.div_ceil(2)));
            let right = col(x + tw + ring / 2);
            let top = match (left, right) {
                (Some(a), Some(b)) if a.abs_diff(b) <= 2 => Some(a),
                (Some(a), None) | (None, Some(a)) if matches!(look, Look::Colors(..)) => Some(a),
                _ => None,
            };
            if let Some(top) = top {
                return clip(x as i32, top as i32);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const RING: [u8; 4] = [0xff, 0xc8, 0x7f, 0]; // #7fc8ff
    const DARK: [u8; 4] = [0x37, 0x2a, 0x2a, 0]; // the inactive ring
    const BLUE_TEXT: [u8; 4] = [0xd8, 0x9c, 0x7e, 0]; // #7e9cd8

    fn line(n: usize, paint: &[(usize, usize, [u8; 4])]) -> Vec<u8> {
        let mut v = vec![0x20u8; n * 4];
        for &(a, len, c) in paint {
            for i in a..a + len {
                v[i * 4..i * 4 + 4].copy_from_slice(&c);
            }
        }
        v
    }

    #[test]
    fn a_tile_framed_by_its_ring() {
        // A 1000 px tile at 700, its 3 px ring at 697 and 1700; another tile's dark ring,
        // and blue text that happens to come in runs of 3.
        let r = line(
            5120,
            &[
                (697, 3, RING),
                (1700, 3, RING),
                (1720, 3, DARK),
                (2900, 3, DARK),
                (800, 3, BLUE_TEXT),
                (1200, 3, BLUE_TEXT),
            ],
        );
        assert_eq!(columns(&r, 1000, &Look::Bluish), vec![(700, 3)]);
        assert!(columns(&r, 900, &Look::Bluish).is_empty());
        // A window bluish all over: its ring and it are one run.
        let r = line(5120, &[(697, 1006, RING)]);
        assert_eq!(columns(&r, 1000, &Look::Bluish), vec![(700, 3)]);
    }

    #[test]
    fn the_left_ring_gives_the_top() {
        // A tile 1300 tall at y 60, ring 3: the run is 57..1366.
        let c = line(1440, &[(57, 1306, RING)]);
        assert_eq!(row(&c, 1300, &Look::Bluish), Some(60));
        // Rounded corners take 10 px at each end.
        let c = line(1440, &[(67, 1286, RING)]);
        assert_eq!(row(&c, 1300, &Look::Bluish), Some(60));
        assert_eq!(
            row(&line(1440, &[(0, 200, RING)]), 1300, &Look::Bluish),
            None
        );
    }

    const USER: &str = r##"
layout {
    gaps 12
    // focus-ring { off; }
    focus-ring {
        width 3
        active-color "#7fc8ff"
        // The accent fading into violet.
        active-gradient from="#7fc8ff" to="#957fb8" angle=45 relative-to="workspace-view"
        inactive-color "#2a2a37"
    }
    border { off; }
}
window-rule {
    focus-ring { active-color "#ff0000"; }
}
"##;

    #[test]
    fn the_ring_from_niri_config() {
        let l = Look::from_kdl(USER);
        assert_eq!(l, Look::Colors([0x7f, 0xc8, 0xff], [0x95, 0x7f, 0xb8], 28));
        // B, G, R: both ends, the middle, and not the inactive ring nor Kanagawa's blue text.
        assert!(l.matches(&[0xff, 0xc8, 0x7f, 0]));
        assert!(l.matches(&[0xb8, 0x7f, 0x95, 0]));
        assert!(l.matches(&[0xdc, 0xa4, 0x8a, 0]));
        assert!(!l.matches(&DARK));
        assert!(!l.matches(&[0xff, 0xff, 0xff, 0]));
        // One line, a colour alone, off, slashdash, nothing.
        let one = r##"layout { focus-ring { width 3; active-color "#e46876"; }; }"##;
        assert_eq!(
            Look::from_kdl(one),
            Look::Colors([0xe4, 0x68, 0x76], [0xe4, 0x68, 0x76], 28)
        );
        assert_eq!(
            Look::from_kdl("layout {\n focus-ring {\n off\n }\n}"),
            Look::Off
        );
        assert_eq!(
            Look::from_kdl("layout {\n /-focus-ring {\n off\n }\n}"),
            Look::Colors([0x7f, 0xc8, 0xff], [0x7f, 0xc8, 0xff], 28)
        );
        assert_eq!(
            Look::from_kdl(r#"layout { focus-ring { active-color "rgb(10, 20, 30)"; }; }"#),
            Look::Colors([10, 20, 30], [10, 20, 30], 28)
        );
        assert_eq!(
            Look::from_kdl(r#"layout { focus-ring { active-color "red"; }; }"#),
            Look::Bluish
        );
    }

    #[test]
    fn an_orange_ring_found_where_bluish_wasnt() {
        let orange = Look::from_kdl(
            r##"layout { focus-ring { active-gradient from="#ff9e64" to="#e46876"; }; }"##,
        );
        let ring = [0x64, 0x9e, 0xff, 0];
        let r = line(5120, &[(697, 3, ring), (1700, 3, ring)]);
        assert!(columns(&r, 1000, &Look::Bluish).is_empty());
        assert_eq!(columns(&r, 1000, &orange), vec![(700, 3)]);
    }
}
