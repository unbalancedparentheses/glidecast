//! Scrolling, for the lossless tiles (`feature::SCROLL`, docs/protocol.md): when a region's
//! content moved up or down (a terminal or an editor scrolled), the server tells the client
//! to move the exact pixels it already has ([`crate::wire::Msg::TileCopy`]) instead of
//! forgetting them and waiting for the region to go still again; only what scrolled in is
//! left to the video and, later, to new tiles. What xpra's scroll encoding and RDP's
//! SurfaceToSurface do.
//!
//! The server keeps a copy of what the client's tile texture holds (every tile it sent, every
//! copy it asked for, in stream order; the client writes every tile and copy it receives
//! into its texture the same way, shown or not), so it can find the shift by comparing that
//! copy with the new picture, and check, pixel for pixel, which tiles the copy makes exact:
//! only those are shown.
//!
//! Pixels are 4 bytes each (B, G, R, unused), rows packed.

/// A hash of each row of `px` (`width` pixels a row, `rows` rows; FNV-1a over 8 bytes at
/// a time: equal rows have equal hashes, and different rows almost never do).
pub fn row_hashes(px: &[u8], width: usize, rows: usize) -> Vec<u64> {
    let stride = width * 4;
    (0..rows)
        .map(|r| {
            let row = &px[r * stride..(r + 1) * stride];
            let (words, rest) = row.as_chunks::<8>();
            let mut h: u64 = 0xcbf2_9ce4_8422_2325;
            for w in words {
                h = (h ^ u64::from_le_bytes(*w)).wrapping_mul(0x0000_0100_0000_01b3);
            }
            for &b in rest {
                h = (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3);
            }
            h
        })
        .collect()
}

/// How far the content moved: `dy` such that new row `y` is old row `y + dy` for most rows
/// (positive: it moved up, as text does when a terminal scrolls), or None. Rows that occur
/// often in the old picture (blank lines, a rule) say nothing about the shift and don't
/// vote; the shift needs at least 8 rows, half of the rows that vote (a screen mostly blank
/// below a few lines of text scrolls as well as a full one), and more of them than stay
/// where they were. (A wrong guess costs little: every tile a shift would keep is checked.)
pub fn find_shift(old: &[u64], new: &[u64]) -> Option<i32> {
    use std::collections::HashMap;
    let h = old.len().min(new.len());
    if h < 16 {
        return None;
    }
    let mut at: HashMap<u64, Vec<usize>> = HashMap::new();
    for (y, &v) in old[..h].iter().enumerate() {
        at.entry(v).or_default().push(y);
    }
    let mut votes: HashMap<i32, usize> = HashMap::new();
    let mut voters = 0;
    for (y, v) in new[..h].iter().enumerate() {
        if let Some(ys) = at.get(v).filter(|ys| ys.len() <= 2) {
            voters += 1;
            for &oy in ys {
                *votes.entry(oy as i32 - y as i32).or_default() += 1;
            }
        }
    }
    let still = votes.get(&0).copied().unwrap_or(0);
    let (dy, n) = votes
        .into_iter()
        .filter(|&(dy, _)| dy != 0)
        .max_by_key(|&(dy, n)| (n, std::cmp::Reverse(dy.abs())))?;
    (n >= 8 && 2 * n >= voters && n > still).then_some(dy)
}

/// The rows `src` (x, y, w, h) of a picture `width` pixels wide, moved to start at row
/// `dst_y` (same columns); overlapping is fine.
pub fn copy_band(px: &mut [u8], width: u32, src: [u32; 4], dst_y: u32) {
    let [x, y, w, h] = src.map(|v| v as usize);
    let (stride, dst_y) = (width as usize * 4, dst_y as usize);
    let rows: Box<dyn Iterator<Item = usize>> = if dst_y < y {
        Box::new(0..h)
    } else {
        Box::new((0..h).rev())
    };
    for r in rows {
        let from = (y + r) * stride + x * 4;
        px.copy_within(from..from + w * 4, (dst_y + r) * stride + x * 4);
    }
}

/// Where a shift by `dy` (as [`find_shift`]) of the region `r` takes its pixels from and to:
/// the source band (x, y, w, h) and the row it lands on.
pub fn band(r: [u32; 4], dy: i32) -> Option<([u32; 4], u32)> {
    let d = dy.unsigned_abs();
    if d >= r[3] {
        return None;
    }
    Some(if dy > 0 {
        ([r[0], r[1] + d, r[2], r[3] - d], r[1])
    } else {
        ([r[0], r[1], r[2], r[3] - d], r[1] + d)
    })
}

/// The scroll in region `r` (x, y, w, h) of a desktop cut into `grid`'s tiles, between what
/// the client's texture holds (`mirror`, the whole desktop; `valid`: the tiles it has as
/// they are) and the new picture of the region (`new`, `r`'s pixels only): the shift
/// ([`find_shift`]) and the tiles that moving the client's pixels ([`band`], [`copy_band`])
/// makes exactly the new picture. Those lie wholly where the pixels land, and take them
/// only from tiles the client has; each is checked pixel for pixel.
/// Without a shift, `dy` is 0: the tiles that are still what the client has.
pub fn detect(
    grid: &crate::tiles::Grid,
    valid: &[bool],
    mirror: &[u8],
    r: [u32; 4],
    new: &[u8],
) -> Option<(i32, Vec<usize>)> {
    let (w, h) = (r[2] as usize, r[3] as usize);
    let stride = grid.width as usize * 4;
    let mut old = Vec::with_capacity(w * h * 4);
    for y in 0..h {
        let at = (r[1] as usize + y) * stride + r[0] as usize * 4;
        old.extend_from_slice(&mirror[at..at + w * 4]);
    }
    // No shift: the tiles damaged without changing (a window that repainted all of itself,
    // a blank screen scrolling) are kept just the same, by a move of nothing.
    let dy = find_shift(&row_hashes(&old, w, h), &row_hashes(new, w, h)).unwrap_or(0);
    let (src, dst_y) = band(r, dy)?;
    let dst = [src[0], dst_y, src[2], src[3]];
    let inside = |t: [u32; 4]| {
        t[0] >= dst[0]
            && t[0] + t[2] <= dst[0] + dst[2]
            && t[1] >= dst[1]
            && t[1] + t[3] <= dst[1] + dst[3]
    };
    let keep: Vec<usize> = grid
        .within(dst)
        .filter(|&i| {
            let t = grid.rect(i);
            if !inside(t) {
                return false;
            }
            let from_y = (t[1] as i32 + dy) as u32;
            if !grid.within([t[0], from_y, t[2], t[3]]).all(|j| valid[j]) {
                return false;
            }
            (0..t[3] as usize).all(|row| {
                let ny = (t[1] - r[1]) as usize + row;
                let a = &new[ny * w * 4 + (t[0] - r[0]) as usize * 4..][..t[2] as usize * 4];
                let at = (from_y as usize + row) * stride + t[0] as usize * 4;
                a == &mirror[at..at + t[2] as usize * 4]
            })
        })
        .collect();
    (!keep.is_empty()).then_some((dy, keep))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A picture of distinct rows (a terminal's lines), `w` × `h`.
    fn lines(w: usize, h: usize, first: u32) -> Vec<u8> {
        (0..h)
            .flat_map(|y| {
                (0..w).flat_map(move |x| {
                    [
                        (y as u32 + first) as u8,
                        ((y as u32 + first) >> 8) as u8,
                        x as u8,
                        0,
                    ]
                })
            })
            .collect()
    }

    #[test]
    fn finds_a_scroll() {
        let (w, h) = (100, 200);
        let old = lines(w, h, 0);
        // Scrolled up by 21 rows: new row y is old row y + 21; 21 new rows at the bottom.
        let new = lines(w, h, 21);
        let dy = find_shift(&row_hashes(&old, w, h), &row_hashes(&new, w, h));
        assert_eq!(dy, Some(21));
        // Down by 7.
        let mut down = lines(w, h, 0);
        copy_band(&mut down, w as u32, [0, 0, w as u32, h as u32 - 7], 7);
        let dy = find_shift(&row_hashes(&old, w, h), &row_hashes(&down, w, h));
        assert_eq!(dy, Some(-7));
        // Unchanged, or changed everywhere: none.
        assert_eq!(
            find_shift(&row_hashes(&old, w, h), &row_hashes(&old, w, h)),
            None
        );
        let other = lines(w, h, 1000);
        assert_eq!(
            find_shift(&row_hashes(&old, w, h), &row_hashes(&other, w, h)),
            None
        );
    }

    #[test]
    fn blank_rows_dont_vote() {
        let (w, h) = (64, 100);
        let blank = vec![0u8; w * h * 4];
        assert_eq!(
            find_shift(&row_hashes(&blank, w, h), &row_hashes(&blank, w, h)),
            None
        );
    }

    #[test]
    fn a_mostly_blank_screen_scrolls_too() {
        // 200 rows, text in the top 40 only (a terminal emptied by Enter after Enter); it
        // moves up 10, a blank row coming in under it.
        let (w, h) = (64, 200);
        let mut old = vec![0u8; w * h * 4];
        old[..w * 40 * 4].copy_from_slice(&lines(w, 40, 1));
        let mut new = vec![0u8; w * h * 4];
        new[..w * 30 * 4].copy_from_slice(&lines(w, 30, 11));
        let dy = find_shift(&row_hashes(&old, w, h), &row_hashes(&new, w, h));
        assert_eq!(dy, Some(10));
    }

    #[test]
    fn copy_band_makes_the_shift() {
        let (w, h) = (50u32, 120u32);
        let old = lines(w as usize, h as usize, 0);
        let r = [5, 10, 40, 100];
        for dy in [13, -13] {
            let (src, dst_y) = band(r, dy).unwrap();
            let mut px = old.clone();
            copy_band(&mut px, w, src, dst_y);
            // Inside the region, row y of the result is old row y + dy where that exists.
            let s = w as usize * 4;
            for y in r[1] as i32..(r[1] + r[3]) as i32 {
                let from = y + dy;
                if from < r[1] as i32 || from >= (r[1] + r[3]) as i32 {
                    continue;
                }
                let a = &px[y as usize * s + 20..y as usize * s + 180];
                let b = &old[from as usize * s + 20..from as usize * s + 180];
                assert_eq!(a, b, "dy {dy} row {y}");
            }
            // Outside the columns, untouched.
            assert_eq!(&px[..20], &old[..20]);
        }
        assert_eq!(band(r, 100), None);
    }

    #[test]
    fn detect_keeps_exactly_what_the_move_makes() {
        use crate::tiles::Grid;
        // A 320×256 desktop; a terminal at (32, 16), 256×224, of 16-row lines.
        let g = Grid::new(320, 256);
        let (dw, dh) = (320usize, 256usize);
        let r = [32u32, 16, 256, 224];
        let line = |n: u32, x: usize| [n as u8, (n >> 8) as u8, x as u8, 0];
        let desk = |first: u32| -> Vec<u8> {
            let mut px = vec![7u8; dw * dh * 4];
            for y in r[1] as usize..(r[1] + r[3]) as usize {
                for x in r[0] as usize..(r[0] + r[2]) as usize {
                    // Each row its own (a line's glyph rows differ).
                    let p = line(first + (y as u32 - r[1]), x);
                    px[(y * dw + x) * 4..][..4].copy_from_slice(&p);
                }
            }
            px
        };
        let mirror = desk(0);
        let after = desk(16); // scrolled up a line
        let region = |px: &[u8]| -> Vec<u8> {
            (r[1] as usize..(r[1] + r[3]) as usize)
                .flat_map(|y| px[(y * dw + r[0] as usize) * 4..][..r[2] as usize * 4].to_vec())
                .collect()
        };
        let mut valid = vec![true; g.len()];
        // Damaged but unchanged: kept with a move of nothing (all the region's whole tiles,
        // tile rows 1..=2 of columns 1..=3, as the region is 224 rows from 16).
        let (dy, same) = detect(&g, &valid, &mirror, r, &region(&mirror)).unwrap();
        assert_eq!(dy, 0);
        assert_eq!(same.len(), 6);
        let (dy, keep) = detect(&g, &valid, &mirror, r, &region(&after)).unwrap();
        assert_eq!(dy, 16);
        // Applying the move to the mirror makes every kept tile the new picture exactly.
        let (src, dst_y) = band(r, dy).unwrap();
        let mut moved = mirror.clone();
        copy_band(&mut moved, 320, src, dst_y);
        for &i in &keep {
            let [x, y, w, h] = g.rect(i);
            for row in y..y + h {
                let at = (row as usize * dw + x as usize) * 4;
                assert_eq!(
                    &moved[at..at + w as usize * 4],
                    &after[at..at + w as usize * 4]
                );
            }
        }
        // Wholly inside the landing band: columns 1..=4 (x 64..320 is past the region's end
        // at 288: columns 1..=3), rows from y 16 to 224: tile rows 1..=2.
        assert!(!keep.is_empty());
        assert!(keep.iter().all(|&i| {
            let [x, y, w, h] = g.rect(i);
            x >= 32 && x + w <= 288 && y >= 16 && y + h <= 224
        }));
        // A source tile the client doesn't have: the tiles taking from it aren't kept.
        let missing = g.index(2, 2);
        valid[missing] = false;
        let (_, keep2) = detect(&g, &valid, &mirror, r, &region(&after)).unwrap();
        assert!(keep2.len() < keep.len());
        assert!(!keep2.contains(&g.index(2, 1)));
    }
}
