//! Where niri's focused window is on the captured picture, for more quality there
//! ([`crate::encode::Quality`]: a region of interest some QP better than the rest).
//!
//! niri 26.04's IPC gives every window's tile size, but its place only for floating windows
//! (`tile_pos_in_workspace_view`, and not reliably); a tiled one's depends on the view's scroll, which IPC
//! doesn't give. The picture does: niri draws its focus ring around the focused tile, a few
//! pixels wide, in the active colour (bright and bluish in the default and in most themes;
//! the inactive ring is dark). So a row of the captured picture across the tile has two runs
//! of ring pixels of the same width L, the tile's width + L apart, and a column through the
//! left one (and the right one) a run as tall as the tile. [`find`] looks for exactly that: when found, the place
//! is exact to the pixel; when not (no focus ring configured, a fullscreen window, a colour
//! that isn't bluish, the tile off the output), there is no region at all. A watcher thread
//! asks niri for the focused window every [`POLL`]. `scripts/test-focus.sh` checks it.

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
}

/// The focused window of output `output`'s active workspace, kept up to date from niri's
/// socket `path` (None while no window there has the focus).
pub fn watch(path: PathBuf, output: String) -> Arc<Mutex<Option<Tile>>> {
    let shared = Arc::new(Mutex::new(None));
    let out = shared.clone();
    let _ = thread::Builder::new().name("focus".into()).spawn(move || {
        loop {
            let t = focused(&path, &output);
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
    })
}

/// A pixel (B, G, R, X) of an active focus ring: bright and bluish.
fn ringish(p: &[u8]) -> bool {
    let (b, g, r) = (i32::from(p[0]), i32::from(p[1]), i32::from(p[2]));
    b >= 150 && b >= r + 20 && b + 16 >= g
}

/// Runs of ring pixels in a line of pixels: (start, length).
fn runs(px: &[u8]) -> Vec<(u32, u32)> {
    let mut out = vec![];
    let mut start = None;
    let n = px.len() / 4;
    for i in 0..=n {
        let on = i < n && ringish(&px[i * 4..i * 4 + 4]);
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
pub fn columns(row: &[u8], width: u32) -> Vec<(u32, u32)> {
    let rs = runs(row);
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
pub fn row(col: &[u8], height: u32) -> Option<u32> {
    runs(col)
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
/// ring isn't found. A floating tile's place from IPC only says which row to look in first:
/// in a nested niri 26.04 it was 280 px off in y (x right), so it isn't taken as the place.
pub fn find(cap: &Capturer, (w, h): (u32, u32), t: &Tile) -> Option<[u32; 4]> {
    let (tw, th) = t.size;
    if tw < 32 || th < 32 || tw > w || th > h {
        return None;
    }
    let clip = |x: i32, y: i32| -> Option<[u32; 4]> {
        let x0 = x.max(0) as u32;
        let y0 = y.max(0) as u32;
        let x1 = ((x + tw as i32).max(0) as u32).min(w);
        let y1 = ((y + th as i32).max(0) as u32).min(h);
        (x1 > x0 + 16 && y1 > y0 + 16).then_some([x0, y0, x1 - x0, y1 - y0])
    };
    let mut rows = vec![h / 2, h / 3, h * 2 / 3];
    if let Some((_, y)) = t.at {
        rows.insert(0, (y + th as i32 / 2).clamp(0, h as i32 - 1) as u32);
    }
    for y in rows {
        let line = cap.read([0, y, w, 1])?;
        for (x, ring) in columns(&line, tw) {
            // Through the left ring's middle.
            let Some(col) = cap.read([x.saturating_sub(ring.div_ceil(2)), 0, 1, h]) else {
                continue;
            };
            // And through the right one: the same top (a false pair of runs in a row rarely
            // has two tile-tall runs in columns a tile apart).
            if let Some(top) = row(&col, th)
                && let Some(col2) = cap.read([(x + tw + ring / 2).min(w - 1), 0, 1, h])
                && row(&col2, th).is_some_and(|t2| t2.abs_diff(top) <= 2)
            {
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
        assert_eq!(columns(&r, 1000), vec![(700, 3)]);
        assert!(columns(&r, 900).is_empty());
        // A window bluish all over: its ring and it are one run.
        let r = line(5120, &[(697, 1006, RING)]);
        assert_eq!(columns(&r, 1000), vec![(700, 3)]);
    }

    #[test]
    fn the_left_ring_gives_the_top() {
        // A tile 1300 tall at y 60, ring 3: the run is 57..1366.
        let c = line(1440, &[(57, 1306, RING)]);
        assert_eq!(row(&c, 1300), Some(60));
        // Rounded corners take 10 px at each end.
        let c = line(1440, &[(67, 1286, RING)]);
        assert_eq!(row(&c, 1300), Some(60));
        assert_eq!(row(&line(1440, &[(0, 200, RING)]), 1300), None);
    }
}
