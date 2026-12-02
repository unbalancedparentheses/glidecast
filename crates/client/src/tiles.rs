//! Lossless tiles, the client's side (glidecast_proto::tiles; docs/protocol.md): which tiles
//! it has, and which the video has since changed.
//!
//! The rule: a tile from frame T's picture is shown until a later frame (id > T) damages it.
//! Frames come as datagrams and tiles on a reliable stream, so either may come first: each
//! tile remembers its frame, each tile position the last frame that damaged it, and a tile
//! is taken only if nothing after its frame damaged it already. When a frame is lost (its
//! damage with it) everything is forgotten until the keyframe asked for; the server then
//! sends every tile again, from that keyframe on.
//!
//! The renderer keeps the pixels in a desktop-sized texture and a mask (a byte per tile) and
//! draws them over each video picture.

use std::sync::{Arc, Mutex};

use glidecast_proto::tiles::{self, Damage, Grid};

pub type Shared = Arc<Mutex<Option<Lossless>>>;

/// `a` comes after `b`, with wraparound.
fn newer(a: u32, b: u32) -> bool {
    a != b && a.wrapping_sub(b) < u32::MAX / 2
}

pub struct Lossless {
    pub grid: Grid,
    /// Per tile: the frame of the tile shown, if one is.
    shown: Vec<Option<u32>>,
    /// Per tile: the last frame that damaged it.
    damaged: Vec<Option<u32>>,
    /// Everything forgotten (a frame was lost): until a keyframe after `blocked_after`,
    /// tiles wait in `pending`.
    blocked: Option<Option<u32>>,
    pending: Vec<(u32, usize, Vec<u8>)>,
    /// Tiles from frames before this one are stale (sent before the last loss).
    min_frame: Option<u32>,
    /// For the renderer: a byte per tile (255: shown), and whether it changed; new tiles'
    /// pixels (B, G, R, A).
    pub mask: Vec<u8>,
    pub mask_dirty: bool,
    pub uploads: Vec<(usize, Vec<u8>)>,
    /// zstd: one stream for the connection, as the server compresses it.
    z: zstd::stream::write::Decoder<'static, Vec<u8>>,
    /// Compressed bytes received, and tiles taken (stats).
    pub bytes: u64,
    pub taken: u64,
}

impl Lossless {
    pub fn new(width: u32, height: u32) -> Lossless {
        let grid = Grid::new(width, height);
        let n = grid.len();
        let mut z = zstd::stream::write::Decoder::new(Vec::new()).unwrap();
        let _ = z.window_log_max(27);
        Lossless {
            grid,
            shown: vec![None; n],
            damaged: vec![None; n],
            blocked: None,
            pending: Vec::new(),
            min_frame: None,
            mask: vec![0; n],
            mask_dirty: true,
            uploads: Vec::new(),
            z,
            bytes: 0,
            taken: 0,
        }
    }

    /// A main-stream frame is about to be decoded: forget the tiles it damaged (if they are
    /// older than it). A keyframe after a loss lets tiles in again.
    pub fn frame(&mut self, id: u32, keyframe: bool, damage: &Damage) {
        let (shown, damaged, mask) = (&mut self.shown, &mut self.damaged, &mut self.mask);
        let mut dirty = false;
        damage.tiles(&self.grid, |i| {
            if damaged[i].is_none_or(|d| newer(id, d)) {
                damaged[i] = Some(id);
            }
            if shown[i].is_some_and(|t| newer(id, t)) {
                shown[i] = None;
                mask[i] = 0;
                dirty = true;
            }
        });
        self.mask_dirty |= dirty;
        if keyframe
            && let Some(after) = self.blocked
            && after.is_none_or(|a| newer(id, a))
        {
            self.blocked = None;
            self.min_frame = Some(id);
            for (f, i, px) in std::mem::take(&mut self.pending) {
                self.take(f, i, px);
            }
        }
    }

    /// A keyframe was asked for: a frame (and its damage) was lost, or didn't decode. All
    /// tiles go until a keyframe newer than `last` (the last frame given to the decoder).
    pub fn forget(&mut self, last: Option<u32>) {
        self.blocked = Some(last);
        self.shown.fill(None);
        self.mask.fill(0);
        self.mask_dirty = true;
        self.pending.clear();
        self.uploads.clear();
    }

    /// A Tiles message: decompressed, and each tile taken (or kept for after the keyframe).
    pub fn message(&mut self, frame: u32, raw_len: u32, data: &[u8]) -> Result<(), String> {
        use std::io::Write;
        self.bytes += data.len() as u64;
        self.z.write_all(data).map_err(|e| format!("tiles: {e}"))?;
        self.z.flush().map_err(|e| format!("tiles: {e}"))?;
        let raw = std::mem::take(self.z.get_mut());
        if raw.len() != raw_len as usize {
            return Err(format!(
                "tiles: {} bytes decompressed, {raw_len} expected",
                raw.len()
            ));
        }
        let grid = self.grid;
        let mut got = Vec::new();
        tiles::decode(&raw, &grid, |i, px| got.push((i, px.to_vec()))).map_err(|e| e.0)?;
        for (i, px) in got {
            if self.blocked.is_some() {
                self.pending.push((frame, i, px));
            } else {
                self.take(frame, i, px);
            }
        }
        Ok(())
    }

    fn take(&mut self, frame: u32, i: usize, px: Vec<u8>) {
        let stale = self.min_frame.is_some_and(|m| newer(m, frame))
            || self.damaged[i].is_some_and(|d| newer(d, frame));
        if stale {
            return;
        }
        self.shown[i] = Some(frame);
        self.mask[i] = 255;
        self.mask_dirty = true;
        self.uploads.retain(|(j, _)| *j != i);
        self.uploads.push((i, px));
        self.taken += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(
        l: &mut Lossless,
        z: &mut zstd::stream::write::Encoder<'static, Vec<u8>>,
        frame: u32,
        tiles: &[usize],
    ) {
        use std::io::Write;
        let mut raw = Vec::new();
        for &i in tiles {
            let [_, _, w, h] = l.grid.rect(i);
            tiles::encode(&mut raw, &l.grid, i, &vec![9; (w * h * 4) as usize]);
        }
        z.write_all(&raw).unwrap();
        z.flush().unwrap();
        let data = std::mem::take(z.get_mut());
        l.message(frame, raw.len() as u32, &data).unwrap();
    }

    #[test]
    fn tiles_live_until_a_later_frame_damages_them() {
        let mut l = Lossless::new(256, 128); // 4 × 2 tiles
        let mut z = zstd::stream::write::Encoder::new(Vec::new(), 3).unwrap();
        let at = |x: u16| Damage::Rects(vec![[x, 0, 1, 1]]);
        l.frame(1, true, &Damage::All);
        msg(&mut l, &mut z, 1, &[0, 1]);
        assert_eq!(&l.mask[..2], &[255, 255]);
        // Frame 3 damaged tile 1 before tiles from frame 2 came: tile 1 is stale.
        l.frame(2, false, &Damage::none());
        l.frame(3, false, &at(64));
        assert_eq!(&l.mask[..2], &[255, 0]);
        msg(&mut l, &mut z, 2, &[1]);
        assert_eq!(l.mask[1], 0);
        // An older frame decoded late doesn't remove a newer tile.
        msg(&mut l, &mut z, 4, &[2]);
        l.frame(4, false, &at(128));
        assert_eq!(l.mask[2], 255);
        l.frame(5, false, &at(128));
        assert_eq!(l.mask[2], 0);
    }

    #[test]
    fn a_loss_forgets_until_the_next_keyframe() {
        let mut l = Lossless::new(256, 128);
        let mut z = zstd::stream::write::Encoder::new(Vec::new(), 3).unwrap();
        l.frame(1, true, &Damage::All);
        msg(&mut l, &mut z, 1, &[0]);
        l.forget(Some(5));
        assert_eq!(l.mask[0], 0);
        // Tiles sent before the loss, and after it: kept until the keyframe.
        msg(&mut l, &mut z, 3, &[1]);
        msg(&mut l, &mut z, 9, &[2]);
        assert_eq!(&l.mask[..3], &[0, 0, 0]);
        // A keyframe from before the loss doesn't count.
        l.frame(4, true, &Damage::All);
        assert_eq!(&l.mask[..3], &[0, 0, 0]);
        l.frame(8, true, &Damage::All);
        assert_eq!(&l.mask[..3], &[0, 0, 255]);
        msg(&mut l, &mut z, 7, &[3]);
        assert_eq!(l.mask[3], 0);
    }
}
