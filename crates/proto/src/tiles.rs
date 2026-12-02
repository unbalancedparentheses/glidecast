//! Lossless tiles (`feature::LOSSLESS`, docs/protocol.md): where the desktop has been still for
//! a moment, the server sends its exact pixels, and the client draws them over the video.
//!
//! The desktop is cut into [`TILE`]×[`TILE`] tiles (in desktop pixels; the last column and
//! row smaller). Each main-stream frame says what changed since the frame before
//! ([`Damage`], at the start of its data): the client forgets the tiles it touches. Tiles
//! come in [`crate::wire::Msg::Tiles`] messages on one stream, tagged with the frame whose
//! picture they are from; once decompressed, a message's data is tiles one after another:
//!
//! | Bytes | Field |
//! |---|---|
//! | 2 | u16 column |
//! | 2 | u16 row |
//! | 1 | encoding: 0 raw, 1 palette |
//! | … | raw: w × h pixels, 4 bytes each (B, G, R, unused); palette: u8 colours − 1, the colours (4 bytes each, as raw), then w × h bytes, an index each |
//!
//! Rows top to bottom, pixels left to right, w × h the tile's size.

use crate::wire::Error;

/// A tile's side, in desktop pixels.
pub const TILE: u32 = 64;
/// A damage count meaning "all of the desktop".
const ALL: u16 = 0xFFFF;
/// More rectangles than this are sent as their bounding box.
pub const MAX_RECTS: usize = 64;

pub const RAW: u8 = 0;
pub const PALETTE: u8 = 1;

fn err<T>(s: &str) -> Result<T, Error> {
    Err(Error(s.into()))
}

/// What changed on the desktop since the frame before, in desktop pixels (x, y, w, h).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Damage {
    All,
    Rects(Vec<[u16; 4]>),
}

impl Damage {
    /// Nothing changed (a refinement: the same picture again).
    pub fn none() -> Damage {
        Damage::Rects(Vec::new())
    }

    /// From the compositor's rectangles, clipped to the desktop (`w` × `h`); too many
    /// become their bounding box.
    pub fn from_rects(rects: &[[u32; 4]], (w, h): (u32, u32)) -> Damage {
        let clip = |r: &[u32; 4]| {
            let (x0, y0) = (r[0].min(w), r[1].min(h));
            let (x1, y1) = (
                r[0].saturating_add(r[2]).min(w),
                r[1].saturating_add(r[3]).min(h),
            );
            (x1 > x0 && y1 > y0).then_some([x0, y0, x1, y1])
        };
        let boxes: Vec<[u32; 4]> = rects.iter().filter_map(clip).collect();
        let to16 = |b: [u32; 4]| {
            let c = |v: u32| v.min(u32::from(u16::MAX - 1)) as u16;
            [c(b[0]), c(b[1]), c(b[2] - b[0]), c(b[3] - b[1])]
        };
        if boxes.len() > MAX_RECTS {
            let b = boxes.iter().fold([u32::MAX, u32::MAX, 0, 0], |a, b| {
                [
                    a[0].min(b[0]),
                    a[1].min(b[1]),
                    a[2].max(b[2]),
                    a[3].max(b[3]),
                ]
            });
            return Damage::Rects(vec![to16(b)]);
        }
        Damage::Rects(boxes.into_iter().map(to16).collect())
    }

    pub fn is_none(&self) -> bool {
        matches!(self, Damage::Rects(r) if r.is_empty())
    }

    /// u16 count (0xFFFF: all), then x, y, w, h (u16 each) per rectangle.
    pub fn write(&self, out: &mut Vec<u8>) {
        match self {
            Damage::All => out.extend_from_slice(&ALL.to_le_bytes()),
            Damage::Rects(r) => {
                out.extend_from_slice(&(r.len().min(MAX_RECTS) as u16).to_le_bytes());
                for v in r.iter().take(MAX_RECTS).flatten() {
                    out.extend_from_slice(&v.to_le_bytes());
                }
            }
        }
    }

    /// The damage at the start of a frame's data, and the rest (the coded picture).
    pub fn read(data: &[u8]) -> Result<(Damage, &[u8]), Error> {
        let Some(n) = data.get(..2) else {
            return err("no damage");
        };
        let n = u16::from_le_bytes([n[0], n[1]]);
        if n == ALL {
            return Ok((Damage::All, &data[2..]));
        }
        let n = usize::from(n);
        let Some(b) = data.get(2..2 + n * 8) else {
            return err("damage cut short");
        };
        let rects = b
            .as_chunks::<8>()
            .0
            .iter()
            .map(|c| {
                let v = |i: usize| u16::from_le_bytes([c[i], c[i + 1]]);
                [v(0), v(2), v(4), v(6)]
            })
            .collect();
        Ok((Damage::Rects(rects), &data[2 + n * 8..]))
    }

    /// The tiles it touches, as indices into `grid`.
    pub fn tiles(&self, grid: &Grid, mut f: impl FnMut(usize)) {
        match self {
            Damage::All => (0..grid.len()).for_each(f),
            Damage::Rects(rs) => {
                for r in rs {
                    let [x, y, w, h] = r.map(u32::from);
                    if w == 0 || h == 0 {
                        continue;
                    }
                    let c1 = ((x + w - 1) / TILE).min(grid.cols - 1);
                    let r1 = ((y + h - 1) / TILE).min(grid.rows - 1);
                    for row in (y / TILE).min(grid.rows - 1)..=r1 {
                        for col in (x / TILE).min(grid.cols - 1)..=c1 {
                            f(grid.index(col, row));
                        }
                    }
                }
            }
        }
    }
}

/// The desktop's tiles.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Grid {
    pub width: u32,
    pub height: u32,
    pub cols: u32,
    pub rows: u32,
}

impl Grid {
    pub fn new(width: u32, height: u32) -> Grid {
        Grid {
            width,
            height,
            cols: width.div_ceil(TILE).max(1),
            rows: height.div_ceil(TILE).max(1),
        }
    }

    pub fn len(&self) -> usize {
        (self.cols * self.rows) as usize
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn index(&self, col: u32, row: u32) -> usize {
        (row * self.cols + col) as usize
    }

    /// A tile's desktop rectangle: x, y, w, h.
    pub fn rect(&self, i: usize) -> [u32; 4] {
        let (col, row) = (i as u32 % self.cols, i as u32 / self.cols);
        let (x, y) = (col * TILE, row * TILE);
        [x, y, TILE.min(self.width - x), TILE.min(self.height - y)]
    }

    /// The tiles fully or partly inside `r` (x, y, w, h).
    pub fn within(&self, r: [u32; 4]) -> impl Iterator<Item = usize> + '_ {
        let (x1, y1) = (
            r[0].saturating_add(r[2]).min(self.width),
            r[1].saturating_add(r[3]).min(self.height),
        );
        let (c0, r0) = (r[0] / TILE, r[1] / TILE);
        let (c1, r1) = (x1.div_ceil(TILE), y1.div_ceil(TILE));
        (r0..r1).flat_map(move |row| (c0..c1).map(move |col| self.index(col, row)))
    }
}

/// One tile, its pixels 4 bytes each (B, G, R, unused) with no padding between rows, onto
/// `out`: as a palette if it has at most 256 colours (most text does), raw otherwise.
pub fn encode(out: &mut Vec<u8>, grid: &Grid, i: usize, px: &[u8]) {
    let [_, _, w, h] = grid.rect(i);
    let n = (w * h) as usize;
    debug_assert_eq!(px.len(), n * 4);
    out.extend_from_slice(&((i as u32 % grid.cols) as u16).to_le_bytes());
    out.extend_from_slice(&((i as u32 / grid.cols) as u16).to_le_bytes());
    let start = out.len();
    out.push(PALETTE);
    out.push(0);
    // A small open-addressed table: colour → index.
    let mut table = [(0u32, 0u8, false); 1024];
    let mut colours: Vec<u32> = Vec::with_capacity(256);
    let mut idx: Vec<u8> = Vec::with_capacity(n);
    let mut last = (u32::MAX, 0u8);
    for p in px.as_chunks::<4>().0 {
        let c = u32::from_le_bytes([p[0], p[1], p[2], 0]);
        if c == last.0 {
            idx.push(last.1);
            continue;
        }
        let mut h = (c.wrapping_mul(0x9E37_79B1) >> 22) as usize;
        let k = loop {
            let e = &mut table[h];
            if !e.2 {
                if colours.len() == 256 {
                    // Too many colours: raw.
                    out.truncate(start);
                    out.push(RAW);
                    for p in px.as_chunks::<4>().0 {
                        out.extend_from_slice(&[p[0], p[1], p[2], 0]);
                    }
                    return;
                }
                *e = (c, colours.len() as u8, true);
                colours.push(c);
                break e.1;
            }
            if e.0 == c {
                break e.1;
            }
            h = (h + 1) & 1023;
        };
        last = (c, k);
        idx.push(k);
    }
    out[start + 1] = (colours.len() - 1) as u8;
    for c in colours {
        out.extend_from_slice(&c.to_le_bytes());
    }
    out.extend_from_slice(&idx);
}

/// The tiles in a message's decompressed data: `f(tile index, its pixels as B, G, R, 255)`.
pub fn decode(data: &[u8], grid: &Grid, mut f: impl FnMut(usize, &[u8])) -> Result<(), Error> {
    let mut d = data;
    let mut px = Vec::new();
    while !d.is_empty() {
        if d.len() < 5 {
            return err("tile cut short");
        }
        let col = u32::from(u16::from_le_bytes([d[0], d[1]]));
        let row = u32::from(u16::from_le_bytes([d[2], d[3]]));
        if col >= grid.cols || row >= grid.rows {
            return err("tile outside the desktop");
        }
        let i = grid.index(col, row);
        let [_, _, w, h] = grid.rect(i);
        let n = (w * h) as usize;
        let enc = d[4];
        d = &d[5..];
        px.clear();
        match enc {
            RAW => {
                let Some(b) = d.get(..n * 4) else {
                    return err("raw tile cut short");
                };
                px.extend(
                    b.as_chunks::<4>()
                        .0
                        .iter()
                        .flat_map(|p| [p[0], p[1], p[2], 255]),
                );
                d = &d[n * 4..];
            }
            PALETTE => {
                let Some(&k) = d.first() else {
                    return err("palette tile cut short");
                };
                let k = usize::from(k) + 1;
                let Some(b) = d.get(1..1 + k * 4 + n) else {
                    return err("palette tile cut short");
                };
                let (pal, idx) = b.split_at(k * 4);
                let mut colours = [[0u8; 4]; 256];
                for (c, p) in colours.iter_mut().zip(pal.as_chunks::<4>().0) {
                    *c = [p[0], p[1], p[2], 255];
                }
                px.extend(idx.iter().flat_map(|&j| colours[usize::from(j)]));
                d = &d[1 + k * 4 + n..];
            }
            _ => return err("unknown tile encoding"),
        }
        f(i, &px);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn damage_roundtrip() {
        for d in [
            Damage::All,
            Damage::none(),
            Damage::Rects(vec![[1, 2, 3, 4], [100, 0, 5000, 1440]]),
        ] {
            let mut b = Vec::new();
            d.write(&mut b);
            b.extend_from_slice(b"rest");
            assert_eq!(Damage::read(&b).unwrap(), (d, &b"rest"[..]));
        }
        assert!(Damage::read(&[3, 0, 1]).is_err());
    }

    #[test]
    fn damage_clipped_and_bounded() {
        let d = Damage::from_rects(&[[10, 10, 100, 100], [5000, 0, 500, 10]], (5120, 1440));
        assert_eq!(
            d,
            Damage::Rects(vec![[10, 10, 100, 100], [5000, 0, 120, 10]])
        );
        let many: Vec<_> = (0..100).map(|i| [i * 10, i, 5, 5]).collect();
        let d = Damage::from_rects(&many, (5120, 1440));
        assert_eq!(d, Damage::Rects(vec![[0, 0, 995, 104]]));
    }

    #[test]
    fn damaged_tiles() {
        let g = Grid::new(200, 100); // 4 × 2 tiles, the last column 8 wide, the last row 36
        assert_eq!((g.cols, g.rows), (4, 2));
        assert_eq!(g.rect(7), [192, 64, 8, 36]);
        let mut t = Vec::new();
        Damage::Rects(vec![[63, 0, 2, 1]]).tiles(&g, |i| t.push(i));
        assert_eq!(t, [0, 1]);
        t.clear();
        Damage::Rects(vec![[64, 64, 64, 36]]).tiles(&g, |i| t.push(i));
        assert_eq!(t, [5]);
        assert_eq!(g.within([60, 0, 10, 70]).collect::<Vec<_>>(), [0, 1, 4, 5]);
    }

    #[test]
    fn tiles_roundtrip() {
        let g = Grid::new(100, 70);
        let mut out = Vec::new();
        let mut want = Vec::new();
        // Tile 0: two colours (a palette); tile 3 (36 × 6): every pixel different (raw).
        for (i, many) in [(0usize, false), (3, true)] {
            let [_, _, w, h] = g.rect(i);
            let px: Vec<u8> = (0..w * h)
                .flat_map(|p| {
                    let v = if many { p } else { p % 2 };
                    [v as u8, (v >> 8) as u8, 7, 0]
                })
                .collect();
            encode(&mut out, &g, i, &px);
            let bgra: Vec<u8> = px
                .as_chunks::<4>()
                .0
                .iter()
                .flat_map(|p| [p[0], p[1], p[2], 255])
                .collect();
            want.push((i, bgra));
        }
        assert_eq!(out[4], PALETTE);
        let mut got = Vec::new();
        decode(&out, &g, |i, px| got.push((i, px.to_vec()))).unwrap();
        assert_eq!(got, want);
        assert!(decode(&out[..out.len() - 1], &g, |_, _| {}).is_err());
    }
}
