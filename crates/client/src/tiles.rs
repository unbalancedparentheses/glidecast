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
//! draws them over each video picture. Every tile received is written into the texture, and
//! every scroll ([`Lossless::copy`]) moves its pixels, in the order they come, whether shown
//! or not: the server keeps a copy of that texture to find scrolls and check what they make
//! exact (glidecast_proto::scroll).

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use glidecast_proto::stash::Stashes;
use glidecast_proto::tiles::{self, Damage, Grid};

pub type Shared = Arc<Mutex<Option<Lossless>>>;

/// A write to the tile texture, in order.
#[derive(Debug, PartialEq, Eq)]
pub enum Op {
    /// A tile's pixels (B, G, R, A).
    Tile(usize, Vec<u8>),
    /// Rows `src` (x, y, w, h) moved to start at row `dst_y`.
    Copy([u32; 4], u32),
    /// The whole texture copied into stash texture `slot` (a workspace left).
    Save(usize),
    /// Stash texture `slot` copied into the texture (a workspace come back to).
    Load(usize),
}

/// A workspace switch shown from the cache: no picture's damage hides what was taken out
/// until the server says the switch is over (or this long has gone by).
const HOLD_MAX: Duration = Duration::from_secs(3);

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
    pending: Vec<(u32, usize)>,
    /// Tiles from frames before this one are stale (sent before the last loss).
    min_frame: Option<u32>,
    /// For the renderer: a byte per tile (255: shown), and whether it changed; writes to
    /// the texture, in order.
    pub mask: Vec<u8>,
    pub mask_dirty: bool,
    pub ops: Vec<Op>,
    /// The workspaces put away (feature::STASH): the stash texture each is in, and which
    /// tiles were shown when it was left. Slots free to reuse.
    stashes: Stashes<(usize, Vec<u8>)>,
    free_slots: Vec<usize>,
    slots: usize,
    /// Shown from a stash until the switch settles (since when), and which tiles.
    holding: Option<Instant>,
    held: Vec<bool>,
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
            ops: Vec::new(),
            stashes: Stashes::new(glidecast_proto::stash::max_for(width, height)),
            free_slots: Vec::new(),
            slots: 0,
            holding: None,
            held: vec![false; n],
            z,
            bytes: 0,
            taken: 0,
        }
    }

    /// A main-stream frame is about to be decoded: forget the tiles it damaged (if they are
    /// older than it). A keyframe after a loss lets tiles in again.
    pub fn frame(&mut self, id: u32, keyframe: bool, damage: &Damage) {
        if self.holding.is_some_and(|t| t.elapsed() > HOLD_MAX) {
            self.settle(id, &[]);
        }
        let holding = self.holding.is_some();
        let (shown, damaged, mask) = (&mut self.shown, &mut self.damaged, &mut self.mask);
        let mut dirty = false;
        damage.tiles(&self.grid, |i| {
            if damaged[i].is_none_or(|d| newer(id, d)) {
                damaged[i] = Some(id);
            }
            // Held from the cache: niri's animation doesn't take them away (settle does).
            if !holding && shown[i].is_some_and(|t| newer(id, t)) {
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
            for (f, i) in std::mem::take(&mut self.pending) {
                self.take(f, i);
            }
        }
    }

    /// A keyframe was asked for: a frame (and its damage) was lost, or didn't decode. All
    /// tiles go until a keyframe newer than `last` (the last frame given to the decoder).
    pub fn forget(&mut self, last: Option<u32>) {
        self.blocked = Some(last);
        self.holding = None;
        self.held.fill(false);
        self.shown.fill(None);
        self.mask.fill(0);
        self.mask_dirty = true;
        self.pending.clear();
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
            // Into the texture whatever happens (the server's copy of it has it).
            if let Some(last_copy) = self.ops.iter().rposition(|o| !matches!(o, Op::Tile(..))) {
                let mut k = last_copy + 1;
                while k < self.ops.len() {
                    if matches!(&self.ops[k], Op::Tile(j, _) if *j == i) {
                        self.ops.remove(k);
                    } else {
                        k += 1;
                    }
                }
            } else {
                self.ops.retain(|o| !matches!(o, Op::Tile(j, _) if *j == i));
            }
            self.ops.push(Op::Tile(i, px));
            if self.blocked.is_some() {
                self.pending.push((frame, i));
            } else {
                self.take(frame, i);
            }
        }
        Ok(())
    }

    /// A TileCopy: frame `frame`'s picture scrolled; move the pixels, and show `keep` as of
    /// that frame. Tiles shown where the pixels landed that aren't kept go (their pixels
    /// moved under them).
    pub fn copy(&mut self, frame: u32, src: [u32; 4], dst_y: u32, keep: &[u32]) {
        // A move of nothing (dst_y = y): tiles damaged that didn't change, kept.
        if src[1] != dst_y {
            self.ops.push(Op::Copy(src, dst_y));
        }
        let dst = [src[0], dst_y, src[2], src[3]];
        let landed: Vec<usize> = self.grid.within(dst).collect();
        for i in landed {
            if self.shown[i].is_some() && !keep.contains(&(i as u32)) {
                self.shown[i] = None;
                self.mask[i] = 0;
                self.mask_dirty = true;
            }
        }
        if self.blocked.is_some() {
            // Tiles waiting for the keyframe were where the pixels were: all are sent again.
            self.pending.clear();
            return;
        }
        for &i in keep {
            if (i as usize) < self.shown.len() {
                self.take(frame, i as usize);
            }
        }
    }

    /// A TileStash: the output went from workspace `save` to `load` (0: none). The
    /// texture is put away under `save` and `load`'s taken out, if it was put away; with
    /// `hold`, the tiles it showed when it was left are shown at once, until
    /// [`Lossless::settle`]. Nothing else stays shown: the server checks it all again.
    pub fn stash(&mut self, save: u64, load: u64, hold: bool) {
        if save != 0 {
            let slot = self.free_slots.pop().unwrap_or_else(|| {
                self.slots += 1;
                self.slots - 1
            });
            self.ops.push(Op::Save(slot));
            if let Some((gone, _)) = self.stashes.save(save, (slot, self.mask.clone())) {
                self.free_slots.push(gone);
            }
        }
        let loaded = self.stashes.load(load);
        self.shown.fill(None);
        self.mask.fill(0);
        self.mask_dirty = true;
        self.pending.clear();
        self.held.fill(false);
        self.holding = None;
        let Some((slot, was)) = loaded else {
            return;
        };
        self.ops.push(Op::Load(slot));
        self.free_slots.push(slot);
        if hold && self.blocked.is_none() {
            for (i, &m) in was.iter().enumerate() {
                if m == 255 && i < self.held.len() {
                    self.held[i] = true;
                    self.mask[i] = 255;
                }
            }
            self.holding = Some(Instant::now());
        }
    }

    /// A TileSettle: the switch is over. What was held goes, but for `keep` (shown as of
    /// `frame`, as kept tiles are); tiles taken meanwhile that a later picture changed go
    /// too (no picture took them away while holding).
    pub fn settle(&mut self, frame: u32, keep: &[u32]) {
        self.holding = None;
        for i in 0..self.held.len() {
            if std::mem::take(&mut self.held[i]) {
                self.shown[i] = None;
                self.mask[i] = 0;
            }
        }
        for i in 0..self.shown.len() {
            if self.shown[i].is_some_and(|t| self.damaged[i].is_some_and(|d| newer(d, t))) {
                self.shown[i] = None;
                self.mask[i] = 0;
            }
        }
        self.mask_dirty = true;
        if self.blocked.is_some() {
            return;
        }
        for &i in keep {
            if (i as usize) < self.shown.len() {
                self.take(frame, i as usize);
            }
        }
    }

    /// Whether a switch is being shown from the cache.
    #[cfg(test)]
    pub fn holding(&self) -> bool {
        self.holding.is_some()
    }

    fn take(&mut self, frame: u32, i: usize) {
        let stale = self.min_frame.is_some_and(|m| newer(m, frame))
            || self.damaged[i].is_some_and(|d| newer(d, frame));
        if stale {
            return;
        }
        self.shown[i] = Some(frame);
        self.held[i] = false;
        self.mask[i] = 255;
        self.mask_dirty = true;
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

    #[test]
    fn a_scroll_moves_pixels_and_keeps_what_it_says() {
        let mut l = Lossless::new(256, 256); // 4 × 4 tiles
        let mut z = zstd::stream::write::Encoder::new(Vec::new(), 3).unwrap();
        l.frame(1, true, &Damage::All);
        msg(&mut l, &mut z, 1, &[0, 4, 8, 12]);
        assert_eq!(l.mask.iter().filter(|&&m| m == 255).count(), 4);
        // Frame 2 scrolled column 0 up by 64: tiles 0, 4, 8 kept; 12 (scrolled in) not.
        l.copy(2, [0, 64, 64, 192], 0, &[0, 4, 8]);
        assert_eq!(l.ops.last(), Some(&Op::Copy([0, 64, 64, 192], 0)));
        assert_eq!((l.mask[0], l.mask[4], l.mask[8]), (255, 255, 255));
        assert_eq!(l.mask[12], 255); // outside where the pixels landed
        l.frame(2, false, &Damage::Rects(vec![[0, 0, 64, 256]]));
        // The frame's own damage doesn't take the kept tiles; it does the rest.
        assert_eq!(
            (l.mask[0], l.mask[4], l.mask[8], l.mask[12]),
            (255, 255, 255, 0)
        );
        // A tile written after the copy is written after it; one before stays before.
        msg(&mut l, &mut z, 2, &[12]);
        assert!(matches!(l.ops.last(), Some(Op::Tile(12, _))));
        assert_eq!(
            l.ops
                .iter()
                .filter(|o| matches!(o, Op::Tile(12, _)))
                .count(),
            2
        );
        // While blocked, a copy moves pixels but shows nothing.
        l.forget(Some(2));
        l.copy(3, [0, 64, 64, 192], 0, &[0]);
        assert_eq!(l.mask[0], 0);
    }

    #[test]
    fn a_workspace_come_back_to_shows_its_tiles_until_settled() {
        let mut l = Lossless::new(256, 128); // 4 × 2 tiles
        let mut z = zstd::stream::write::Encoder::new(Vec::new(), 3).unwrap();
        l.frame(1, true, &Damage::All);
        msg(&mut l, &mut z, 1, &[0, 1, 2]);
        l.ops.clear();
        // Workspace 1 -> 2 (never seen): put away, nothing shown.
        l.stash(1, 2, false);
        assert_eq!(l.ops, vec![Op::Save(0)]);
        assert!(l.mask.iter().all(|&m| m == 0));
        assert!(!l.holding());
        l.settle(2, &[]);
        // 2 -> 1: 2 put away in a new slot, 1 taken out and its three tiles held.
        l.ops.clear();
        l.stash(2, 1, true);
        assert_eq!(l.ops, vec![Op::Save(1), Op::Load(0)]);
        assert!(l.holding());
        assert_eq!(&l.mask[..4], &[255, 255, 255, 0]);
        // niri's animation damages everything: they stay.
        l.frame(5, false, &Damage::All);
        assert_eq!(&l.mask[..4], &[255, 255, 255, 0]);
        // Settled at frame 6: tile 1 is still exact, the others go.
        l.settle(6, &[1]);
        assert!(!l.holding());
        assert_eq!(&l.mask[..4], &[0, 255, 0, 0]);
        // A later frame damaging tile 1 takes it away as usual.
        l.frame(7, false, &Damage::Rects(vec![[64, 0, 1, 1]]));
        assert_eq!(l.mask[1], 0);
    }
}
