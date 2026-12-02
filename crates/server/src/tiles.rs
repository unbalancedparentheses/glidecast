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

pub struct Tiles {
    grid: Grid,
    /// Per tile: when it last changed; whether the client has it as it is now.
    changed: Vec<Instant>,
    valid: Vec<bool>,
    last_pass: Instant,
    tx: SyncSender<Batch>,
    /// The capture's pixels can't be read (another format): no tiles this session.
    pub broken: bool,
}

impl Tiles {
    pub fn new(
        conn: quinn::Connection,
        rt: tokio::runtime::Handle,
        size: (u32, u32),
        bytes: Arc<AtomicU64>,
    ) -> Tiles {
        let grid = Grid::new(size.0, size.1);
        // Two passes queued at most: when the link (or zstd) is slower than the screen, a
        // pass is skipped rather than queued, and its tiles go in a later one.
        let (tx, rx) = sync_channel::<Batch>(2);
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
        match self.tx.try_send(Batch { frame, tiles }) {
            Ok(()) => ready.iter().for_each(|&i| self.valid[i] = true),
            Err(TrySendError::Full(_)) => {} // the next pass
            Err(TrySendError::Disconnected(_)) => self.broken = true,
        }
    }
}

/// Encode, compress and send each batch, in order, on one stream.
fn send_loop(
    conn: quinn::Connection,
    rt: tokio::runtime::Handle,
    grid: Grid,
    rx: std::sync::mpsc::Receiver<Batch>,
    sent: &AtomicU64,
) -> Result<(), String> {
    let mut z = zstd::stream::write::Encoder::new(Vec::new(), LEVEL).map_err(|e| e.to_string())?;
    z.set_parameter(zstd::stream::raw::CParameter::WindowLog(WINDOW_LOG))
        .map_err(|e| e.to_string())?;
    let mut stream = None;
    let mut raw = Vec::with_capacity(MESSAGE_RAW + (TILE * TILE * 4) as usize + 16);
    let verbose = std::env::var_os("GLIDECAST_VERBOSE").is_some();
    while let Ok(b) = rx.recv() {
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
            rt.block_on(async {
                if stream.is_none() {
                    let mut s = conn.open_uni().await.map_err(|e| e.to_string())?;
                    s.write_all(&[StreamKind::Tiles as u8])
                        .await
                        .map_err(|e| e.to_string())?;
                    stream = Some(s);
                }
                stream
                    .as_mut()
                    .unwrap()
                    .write_all(&bytes)
                    .await
                    .map_err(|e| e.to_string())
            })?;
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
