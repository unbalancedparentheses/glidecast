//! Lossless tiles (`feature::LOSSLESS`; glidecast_proto::tiles, docs/protocol.md): where the
//! desktop has been still for [`STILL`], its exact pixels go to the client, which draws them
//! over the video. Video is for what moves; text that stays put becomes pixel-exact, and a
//! still terminal costs no more bits once its tiles are there.
//!
//! The video thread keeps, per 64×64 tile, when it last changed (each frame's damage) and
//! whether the client has it as it is now. At most every [`PASS`] it reads the tiles that
//! went still inside the viewport out of the last capture (gbm_bo_map of just those rows:
//! the driver copies them out of video memory) and hands them to a thread of their own,
//! which encodes them (a palette for ≤ 256 colours, raw otherwise), compresses them and
//! sends them on the tiles stream. One zstd stream for the connection, flushed after each
//! message, with a large window: a glyph or a row seen before costs a few bytes the next
//! time (what RDP's glyph cache does by hand).

use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{SyncSender, TrySendError, sync_channel};
use std::thread;
use std::time::{Duration, Instant};

use glidecast_net::quinn;
use glidecast_proto::scroll;
use glidecast_proto::stash::Stashes;
use glidecast_proto::tiles::{self, Damage, Grid, TILE};
use glidecast_proto::wire::{Msg, StreamKind};

use crate::capture::Capturer;

/// How long a tile must have been still before it is sent.
pub const STILL: Duration = Duration::from_millis(150);
/// At most one pass this often.
pub const PASS: Duration = Duration::from_millis(50);
/// Raw tile bytes per message (the compressed message must stay under 1 MiB).
const MESSAGE_RAW: usize = 768 << 10;
/// Tiles read per pass at most (32 MB of pixels, a 5120×1440 desktop: ~10 ms).
const PASS_TILES: usize = 2048;
/// zstd: level and window (2^24 = 16 MiB: several screens of text to match against).
const LEVEL: i32 = 3;
const WINDOW_LOG: u32 = 24;

/// One pass's tiles: the frame id whose picture they are, and each tile's pixels (B, G, R,
/// X, rows packed).
struct Batch {
    frame: u32,
    tiles: Vec<(usize, Vec<u8>)>,
}

/// What the tiles thread sends, in order: tiles, or a scroll (Msg::TileCopy).
enum Job {
    Tiles(Batch),
    Copy(Msg),
}

/// The least a damaged region must be to look for a scroll in it (desktop pixels).
const SCROLL_MIN: (u32, u32) = (256, 128);

pub struct Tiles {
    grid: Grid,
    /// Per tile: when it last changed; whether the client has it as it is now.
    changed: Vec<Instant>,
    valid: Vec<bool>,
    last_pass: Instant,
    tx: SyncSender<Job>,
    /// What the client's tile texture holds (feature::SCROLL): every tile sent and every
    /// copy asked for, as the client applies them (B, G, R, X; empty without SCROLL).
    mirror: Vec<u8>,
    /// Per tile: the mirror is what the client's texture has there (false where a batch
    /// written into the mirror couldn't be sent, or a move brought such pixels).
    trusted: Vec<bool>,
    /// The workspaces left (feature::STASH): the mirror and its trust, as the client keeps
    /// its texture for each.
    stashes: Stashes<(Vec<u8>, Vec<bool>)>,
    /// The capture's pixels can't be read (another format): no tiles this session.
    pub broken: bool,
}

impl Tiles {
    pub fn new(
        conn: quinn::Connection,
        rt: tokio::runtime::Handle,
        size: (u32, u32),
        bytes: Arc<AtomicU64>,
        scroll: bool,
    ) -> Tiles {
        let grid = Grid::new(size.0, size.1);
        // Two passes queued at most: when the link (or zstd) is slower than the screen, a
        // pass is skipped rather than queued, and its tiles go in a later one.
        let (tx, rx) = sync_channel::<Job>(2);
        let sent = bytes;
        thread::Builder::new()
            .name("tiles".into())
            .spawn(move || {
                if let Err(e) = send_loop(conn, rt, grid, rx, &sent) {
                    eprintln!("glidecast-server: tiles: {e}");
                }
            })
            .unwrap();
        let long_ago = Instant::now() - Duration::from_secs(10);
        Tiles {
            grid,
            changed: vec![long_ago; grid.len()],
            valid: vec![false; grid.len()],
            last_pass: long_ago,
            tx,
            mirror: if scroll {
                vec![0; (size.0 * size.1 * 4) as usize]
            } else {
                Vec::new()
            },
            trusted: vec![false; grid.len()],
            stashes: Stashes::new(glidecast_proto::stash::max_for(size.0, size.1)),
            broken: false,
        }
    }

    /// A captured frame's damage: those tiles changed now.
    pub fn damage(&mut self, d: &Damage) {
        let now = Instant::now();
        d.tiles(&self.grid, |i| {
            self.changed[i] = now;
            self.valid[i] = false;
        });
    }

    /// The client forgot its tiles (it asked for a keyframe): send them all again.
    pub fn resend(&mut self) {
        self.valid.fill(false);
    }

    fn wanted(&self, view: [u32; 4]) -> impl Iterator<Item = usize> + '_ {
        self.grid.within(view).filter(|&i| !self.valid[i])
    }

    /// When the next pass is due, if any tile inside `view` is waiting.
    pub fn due_at(&self, view: [u32; 4]) -> Option<Instant> {
        if self.broken {
            return None;
        }
        let first = self.wanted(view).map(|i| self.changed[i]).min()?;
        Some((first + STILL).max(self.last_pass + PASS))
    }

    /// Frame `frame` (being sent) changed `rects`, from the capture it is: if its largest
    /// region's content scrolled, ask the client to move its exact pixels along, and keep
    /// the tiles that move made exact (checked pixel for pixel against the capture). Before
    /// [`Tiles::damage`] for the same frame (it needs the tiles still valid before it): the
    /// tiles to keep valid after it are returned.
    pub fn scroll(&mut self, cap: &Capturer, rects: &[[u32; 4]], frame: u32) -> Vec<usize> {
        if self.mirror.is_empty() || self.broken {
            return Vec::new();
        }
        let Some(&r) = rects
            .iter()
            .filter(|r| r[2] >= SCROLL_MIN.0 && r[3] >= SCROLL_MIN.1)
            .max_by_key(|r| r[2] * r[3])
        else {
            return Vec::new();
        };
        let r = [
            r[0],
            r[1],
            r[2].min(self.grid.width - r[0]),
            r[3].min(self.grid.height - r[1]),
        ];
        // Worth it only where the client has tiles to move.
        let verbose = std::env::var_os("GLIDECAST_VERBOSE").is_some();
        let skip = |why: &str| {
            if verbose {
                eprintln!("glidecast-server: scroll: none in {r:?}: {why}");
            }
            Vec::new()
        };
        let inside: Vec<usize> = self.grid.within(r).collect();
        let valid = inside.iter().filter(|&&i| self.valid[i]).count();
        if valid * 4 < inside.len() {
            return skip(&format!("{valid} of {} tiles exact", inside.len()));
        }
        let t0 = Instant::now();
        let Some(new) = cap.read(r) else {
            return skip("capture unreadable");
        };
        let Some((dy, keep)) = scroll::detect(&self.grid, &self.valid, &self.mirror, r, &new)
        else {
            return skip("no tile kept");
        };
        let (src, dst_y) = scroll::band(r, dy).expect("detect checked it");
        let m = Msg::TileCopy {
            frame,
            src,
            dst_y,
            keep: keep.iter().map(|&i| i as u32).collect(),
        };
        match self.tx.try_send(Job::Copy(m)) {
            Ok(()) => {}
            // Not sent: the client moves nothing, so neither does the mirror.
            Err(TrySendError::Full(_)) => return skip("tiles queue full"),
            Err(TrySendError::Disconnected(_)) => {
                self.broken = true;
                return Vec::new();
            }
        }
        if dy != 0 {
            // What lands is trusted where all it came from was.
            let dst = [src[0], dst_y, src[2], src[3]];
            let landed: Vec<(usize, bool)> = self
                .grid
                .within(dst)
                .map(|i| {
                    let t = self.grid.rect(i);
                    let from = [t[0], (t[1] as i32 + dy).max(0) as u32, t[2], t[3]];
                    (i, self.grid.within(from).all(|j| self.trusted[j]))
                })
                .collect();
            for (i, ok) in landed {
                self.trusted[i] = ok;
            }
            scroll::copy_band(&mut self.mirror, self.grid.width, src, dst_y);
        }
        if verbose {
            eprintln!(
                "glidecast-server: scroll: {dy} rows in {r:?}, {} of {} tiles kept, {:.1} ms",
                keep.len(),
                inside.len(),
                t0.elapsed().as_secs_f64() * 1000.0
            );
        }
        keep
    }

    /// niri switched the output from workspace `save` to `load` after frame `frame`
    /// (feature::STASH): the client is told to put its tiles away and take `load`'s out,
    /// and so is the mirror. True if `load` was put away (the client shows it at once).
    pub fn stash(&mut self, frame: u32, save: u64, load: u64) -> bool {
        if self.mirror.is_empty() || self.broken {
            return false;
        }
        let hold = self.stashes.has(load);
        let m = Msg::TileStash {
            frame,
            save,
            load,
            hold,
        };
        // In order with everything else, whatever it costs: both sides must agree.
        if self.tx.send(Job::Copy(m)).is_err() {
            self.broken = true;
            return false;
        }
        let _ = self
            .stashes
            .save(save, (self.mirror.clone(), self.trusted.clone()));
        if let Some((m, t)) = self.stashes.load(load) {
            self.mirror = m;
            self.trusted = t;
        }
        // Nothing at the client is shown as exact until [`Tiles::settle`] says so.
        self.valid.fill(false);
        self.changed.fill(Instant::now());
        hold
    }

    /// The switch is over (niri's animation ended; frame `frame` shows the workspace): the
    /// tiles whose pixels the client has are exact again at once, without being sent.
    pub fn settle(&mut self, cap: &Capturer, frame: u32) {
        if self.mirror.is_empty() || self.broken {
            return;
        }
        let t0 = Instant::now();
        let (w, h) = (self.grid.width, self.grid.height);
        let mut keep = Vec::new();
        if self.trusted.iter().any(|&t| t)
            && let Some(px) = cap.read([0, 0, w, h])
        {
            let stride = w as usize * 4;
            for i in 0..self.grid.len() {
                if !self.trusted[i] {
                    continue;
                }
                let [x, y, tw, th] = self.grid.rect(i);
                let same = (y..y + th).all(|r| {
                    let at = r as usize * stride + x as usize * 4;
                    px[at..at + tw as usize * 4] == self.mirror[at..at + tw as usize * 4]
                });
                if same {
                    keep.push(i);
                }
            }
        }
        if std::env::var_os("GLIDECAST_VERBOSE").is_some() {
            eprintln!(
                "glidecast-server: stash: settled at frame {frame}, {} of {} tiles still exact, {:.1} ms",
                keep.len(),
                self.grid.len(),
                t0.elapsed().as_secs_f64() * 1000.0
            );
        }
        let m = Msg::TileSettle {
            frame,
            keep: keep.iter().map(|&i| i as u32).collect(),
        };
        if self.tx.send(Job::Copy(m)).is_err() {
            self.broken = true;
            return;
        }
        for i in keep {
            self.valid[i] = true;
        }
    }

    /// Tiles a scroll kept exact (after the frame's damage).
    pub fn keep(&mut self, tiles: &[usize]) {
        for &i in tiles {
            self.valid[i] = true;
        }
    }

    /// Send the tiles inside `view` that have been still long enough, from the last capture
    /// (main-stream frame `frame` showed it).
    pub fn pass(&mut self, cap: &Capturer, view: [u32; 4], frame: u32) {
        let now = Instant::now();
        if self.broken || now < self.last_pass + PASS {
            return;
        }
        self.last_pass = now;
        let ready: Vec<usize> = self
            .wanted(view)
            .filter(|&i| now.duration_since(self.changed[i]) >= STILL)
            .take(PASS_TILES)
            .collect();
        if ready.is_empty() {
            return;
        }
        // One read per row of tiles, across the columns wanted in it.
        let mut tiles = Vec::with_capacity(ready.len());
        let cols = self.grid.cols as usize;
        let mut k = 0;
        while k < ready.len() {
            let row = ready[k] / cols;
            let end = k + ready[k..].iter().take_while(|&&i| i / cols == row).count();
            let [x, y, _, h] = self.grid.rect(ready[k]);
            let [lx, _, lw, _] = self.grid.rect(ready[end - 1]);
            let w = lx + lw - x;
            let Some(px) = cap.read([x, y, w, h]) else {
                eprintln!("glidecast-server: tiles: can't read the capture's pixels; video only");
                self.broken = true;
                return;
            };
            for &i in &ready[k..end] {
                let [tx, _, tw, _] = self.grid.rect(i);
                let off = (tx - x) as usize * 4;
                let mut t = Vec::with_capacity((tw * h * 4) as usize);
                for r in 0..h as usize {
                    let at = r * w as usize * 4 + off;
                    t.extend_from_slice(&px[at..at + tw as usize * 4]);
                }
                tiles.push((i, t));
            }
            k = end;
        }
        if std::env::var_os("GLIDECAST_VERBOSE").is_some() {
            eprintln!(
                "glidecast-server: tiles: read {} in {:.1} ms",
                tiles.len(),
                now.elapsed().as_secs_f64() * 1000.0
            );
        }
        // The client writes every tile it gets into its texture: so does the mirror. (A
        // batch that can't go leaves its tiles invalid, and an invalid tile's pixels are
        // never the source of a copy kept: the mirror may run ahead there.)
        if !self.mirror.is_empty() {
            for (i, px) in &tiles {
                let [x, y, w, h] = self.grid.rect(*i);
                let stride = self.grid.width as usize * 4;
                for r in 0..h as usize {
                    let at = (y as usize + r) * stride + x as usize * 4;
                    let row = &px[r * w as usize * 4..(r + 1) * w as usize * 4];
                    self.mirror[at..at + row.len()].copy_from_slice(row);
                }
            }
        }
        match self.tx.try_send(Job::Tiles(Batch { frame, tiles })) {
            Ok(()) => ready.iter().for_each(|&i| {
                self.valid[i] = true;
                self.trusted[i] = true;
            }),
            // The next pass; the mirror ran ahead of the client there.
            Err(TrySendError::Full(_)) => ready.iter().for_each(|&i| self.trusted[i] = false),
            Err(TrySendError::Disconnected(_)) => self.broken = true,
        }
    }
}

/// Encode, compress and send each batch, in order, on one stream.
fn send_loop(
    conn: quinn::Connection,
    rt: tokio::runtime::Handle,
    grid: Grid,
    rx: std::sync::mpsc::Receiver<Job>,
    sent: &AtomicU64,
) -> Result<(), String> {
    let mut z = zstd::stream::write::Encoder::new(Vec::new(), LEVEL).map_err(|e| e.to_string())?;
    z.set_parameter(zstd::stream::raw::CParameter::WindowLog(WINDOW_LOG))
        .map_err(|e| e.to_string())?;
    let mut stream = None;
    let mut raw = Vec::with_capacity(MESSAGE_RAW + (TILE * TILE * 4) as usize + 16);
    let verbose = std::env::var_os("GLIDECAST_VERBOSE").is_some();
    let open = |stream: &mut Option<quinn::SendStream>| -> Result<(), String> {
        rt.block_on(async {
            if stream.is_none() {
                let mut s = conn.open_uni().await.map_err(|e| e.to_string())?;
                s.write_all(&[StreamKind::Tiles as u8])
                    .await
                    .map_err(|e| e.to_string())?;
                *stream = Some(s);
            }
            Ok(())
        })
    };
    while let Ok(job) = rx.recv() {
        let b = match job {
            Job::Tiles(b) => b,
            Job::Copy(m) => {
                open(&mut stream)?;
                let bytes = m.encode();
                sent.fetch_add(bytes.len() as u64, Ordering::Relaxed);
                rt.block_on(stream.as_mut().unwrap().write_all(&bytes))
                    .map_err(|e| e.to_string())?;
                continue;
            }
        };
        let t0 = Instant::now();
        let (n, mut raw_total, mut out_total) = (b.tiles.len(), 0, 0);
        for (j, (i, px)) in b.tiles.iter().enumerate() {
            tiles::encode(&mut raw, &grid, *i, px);
            if raw.len() < MESSAGE_RAW && j + 1 < n {
                continue;
            }
            z.write_all(&raw).map_err(|e| e.to_string())?;
            z.flush().map_err(|e| e.to_string())?;
            let data = std::mem::take(z.get_mut());
            raw_total += raw.len();
            out_total += data.len();
            let m = Msg::Tiles {
                frame: b.frame,
                raw_len: raw.len() as u32,
                data,
            };
            raw.clear();
            let bytes = m.encode();
            sent.fetch_add(bytes.len() as u64, Ordering::Relaxed);
            open(&mut stream)?;
            rt.block_on(stream.as_mut().unwrap().write_all(&bytes))
                .map_err(|e| e.to_string())?;
        }
        if verbose {
            eprintln!(
                "glidecast-server: tiles: {n} for frame {}, {raw_total} -> {out_total} bytes in {:.1} ms",
                b.frame,
                t0.elapsed().as_secs_f64() * 1000.0
            );
        }
    }
    Ok(())
}
