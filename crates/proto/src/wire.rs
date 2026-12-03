//! The wire protocol between client and server, over QUIC. docs/protocol.md is the prose;
//! this is the code, and the two say the same thing.
//!
//! - Video goes in QUIC datagrams: one encoded frame split into fragments, each with a
//!   [`Fragment`] header. Lost fragments are not resent; a lost frame makes the client ask for
//!   a keyframe.
//! - Everything else goes in reliable streams, as [`Msg`]s: a u32 length, a u8 type, then the
//!   body. Each stream starts with one byte saying what it is ([`StreamKind`]).
//!
//! All integers little-endian. Times are microseconds on the clock of whoever wrote them; the
//! client estimates the offset between the two clocks from [`Msg::Ping`] / [`Msg::Pong`].

use std::fmt;

/// Bumped on any incompatible change. Client and server must match exactly (for now).
pub const VERSION: u16 = 1;

/// The TLS ALPN protocol name.
pub const ALPN: &[u8] = b"glidecast/1";

/// The server's default UDP port.
pub const DEFAULT_PORT: u16 = 7420;

/// The first byte of every stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum StreamKind {
    /// Bidirectional, opened by the client first: hello, config, pings, stats.
    Control = 1,
    /// Client to server: pointer, buttons, scroll, keys.
    Input = 2,
    /// Server to client: cursor shape and position.
    Cursor = 3,
    // Reserved: 4 viewport (phase 4).
    /// Server to client: lossless tiles ([`Msg::Tiles`]), when agreed (`feature::LOSSLESS`).
    /// One stream for the connection; its messages are one zstd stream ([`crate::tiles`]).
    Tiles = 5,
    /// Server to client: the window manager's events ([`Msg::NiriEvent`]), when agreed.
    WindowManager = 6,
    /// Server to client: one whole video frame, sent reliably (keyframes): its
    /// [`Fragment`] header (index 0, count 1), then the frame. One stream per frame.
    Frame = 7,
    /// Either way, opened by the side with the first copy to send: [`Msg::Clipboard`]s
    /// (`feature::CLIPBOARD`), each up to [`MAX_CLIPBOARD`].
    Clipboard = 8,
    /// Server to client: the desktop's notifications ([`Msg::Notification`]), when agreed
    /// (`feature::NOTIFY`). Opened with the first one.
    Notifications = 9,
}

impl StreamKind {
    pub fn from_u8(b: u8) -> Option<Self> {
        Some(match b {
            1 => StreamKind::Control,
            2 => StreamKind::Input,
            3 => StreamKind::Cursor,
            5 => StreamKind::Tiles,
            6 => StreamKind::WindowManager,
            7 => StreamKind::Frame,
            8 => StreamKind::Clipboard,
            9 => StreamKind::Notifications,
            _ => return None,
        })
    }
}

/// Video codecs, as bits of [`Msg::Hello::codecs`] and values of `Msg::StreamStart::codec`.
pub mod codec {
    pub const H264: u8 = 1;
    pub const HEVC: u8 = 2;
    pub const AV1: u8 = 4;

    pub fn name(c: u8) -> &'static str {
        match c {
            H264 => "h264",
            HEVC => "hevc",
            AV1 => "av1",
            _ => "unknown",
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Error(pub String);

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

fn err<T>(s: &str) -> Result<T, Error> {
    Err(Error(s.into()))
}

// Datagrams.

/// Datagram kinds, the first byte of each.
pub mod datagram {
    pub const VIDEO: u8 = 0;
    /// Server to client: the parity of a group of video fragments (`feature::REPAIR`,
    /// [`crate::repair`]).
    pub const FEC: u8 = 1;
    /// Client to server: input events, sequence-numbered, each datagram repeating the last
    /// few ([`InputSender`], [`InputReceiver`]).
    pub const INPUT: u8 = 2;
    /// Client to server: video fragments to send again (`feature::REPAIR`,
    /// [`crate::repair::Nack`]).
    pub const NACK: u8 = 3;
}

/// Optional abilities, as bits of `Msg::Hello::features` (what the client can do) and
/// `Msg::Welcome::features` (what the server will do of those).
pub mod feature {
    /// Input as datagrams ([`super::datagram::INPUT`]) instead of on the input stream.
    pub const INPUT_DATAGRAMS: u16 = 1;
    /// The window manager through the server ([`super::Msg::NiriRequest`], the events on
    /// [`super::StreamKind::WindowManager`]), not over ssh. The server offers it only when
    /// it finds its compositor's niri socket.
    pub const WINDOW_MANAGER: u16 = 2;
    /// A second, small and slow video stream of the whole desktop ([`STREAM_OVERVIEW`]),
    /// while the main one shows only part of it.
    pub const OVERVIEW: u16 = 4;
    /// Lossless tiles over the video where the screen is still ([`crate::tiles`]): main
    /// stream frames carry their damage ([`super::DAMAGE`]), tiles come on
    /// [`super::StreamKind::Tiles`].
    pub const LOSSLESS: u16 = 8;
    /// The clipboard, both ways ([`super::StreamKind::Clipboard`]): the server offers it
    /// only if it can reach the desktop's clipboard (wlr-data-control).
    pub const CLIPBOARD: u16 = 16;
    /// With LOSSLESS: content that scrolled keeps its exact pixels ([`super::Msg::TileCopy`]
    /// on the tiles stream, [`crate::scroll`]).
    pub const SCROLL: u16 = 32;
    /// With LOSSLESS and WINDOW_MANAGER: a picture cache per workspace. When niri switches
    /// the captured output's workspace, both sides put the tiles away under the workspace
    /// left and take out those of the one arrived at ([`super::Msg::TileStash`],
    /// [`crate::stash`]), and the server says which of them are still exact once niri's
    /// animation is over ([`super::Msg::TileSettle`]).
    pub const STASH: u16 = 64;
    /// The desktop's notifications to the client ([`super::StreamKind::Notifications`]):
    /// the server offers it only if it can watch the session bus for them.
    pub const NOTIFY: u16 = 128;
    /// With WINDOW_MANAGER: a sideways swipe drags niri's strip ([`super::Msg::StripDrag`]:
    /// the server holds Mod and the middle button and moves the pointer, niri's own view
    /// drag), and each main frame of the drag says how much of it its picture shows
    /// ([`super::STRIP`]), so the client draws the rest of the way at once.
    pub const STRIP: u16 = 256;
    /// With WINDOW_MANAGER: single windows as video streams of their own
    /// ([`super::Msg::WindowOpen`], [`super::Msg::WindowStream`], streams from
    /// [`super::STREAM_WINDOWS`]), captured by the compositor wherever the window is (niri's
    /// window screencast), and a main stream that may be paused (a [`super::Msg::Viewport`]
    /// of 0 × 0 pixels). The server offers it only if it can reach niri's screencast service.
    pub const WINDOWS: u16 = 512;
    /// With WINDOWS: the pointer over a single window's picture goes to the desktop as a
    /// point of that picture ([`super::Msg::WindowPointer`]); the server finds where niri
    /// shows the window (its cast's cursor metadata) and puts the pointer there, bringing
    /// the window on screen first for a click if it must. Without it, only floating windows
    /// take the pointer (the client maps them; niri says where they are).
    pub const WINDOW_POINTER: u16 = 1024;
    /// Lost video datagrams repaired ([`crate::repair`]): the client asks for what is
    /// missing ([`super::datagram::NACK`]) and the server sends it again; on a long round
    /// trip the server adds parity ([`super::datagram::FEC`]).
    pub const REPAIR: u16 = 2048;
}

/// The main picture's stream: the client's viewport.
pub const STREAM_MAIN: u16 = 0;
/// The overview: the whole desktop, small, a few frames a second, sent only while the main
/// stream shows part of it (`feature::OVERVIEW`).
pub const STREAM_OVERVIEW: u16 = 1;
/// Single windows (`feature::WINDOWS`): the server numbers their streams from here.
pub const STREAM_WINDOWS: u16 = 2;

/// Fragment flags.
pub const KEYFRAME: u8 = 1;
/// The same picture as the frame before, encoded again to sharpen it (the screen went still);
/// its capture time is the original's, so it says nothing about latency.
pub const REFINE: u8 = 2;
/// The frame's data starts with its damage ([`crate::tiles::Damage`]): what changed on the
/// desktop since the frame before (`feature::LOSSLESS`).
pub const DAMAGE: u8 = 4;
/// The frame's data (after its damage, if any) starts with how much of a strip drag its
/// picture shows ([`StripTag`], `feature::STRIP`).
pub const STRIP: u8 = 8;

/// How much of a strip drag ([`Msg::StripDrag`]) a picture shows: the drag `gesture` and the
/// `total` of its movement (desktop pixels) the compositor had when it drew the picture.
#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct StripTag {
    pub gesture: u8,
    pub total: f32,
}

impl StripTag {
    pub const LEN: usize = 5;

    pub fn write(&self, out: &mut Vec<u8>) {
        out.push(self.gesture);
        out.extend_from_slice(&self.total.to_bits().to_le_bytes());
    }

    /// The tag and the data after it.
    pub fn read(d: &[u8]) -> Result<(StripTag, &[u8]), Error> {
        let mut r = Reader(d);
        let gesture = r.u8()?;
        let total = f32::from_bits(r.u32()?);
        Ok((StripTag { gesture, total }, r.0))
    }
}

/// The header on every video datagram.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Fragment {
    pub flags: u8,
    /// Which video stream: 0 is the main picture; others are reserved (an overview, single
    /// windows).
    pub stream: u16,
    /// Counts up by one per encoded frame, per stream.
    pub frame: u32,
    pub index: u16,
    pub count: u16,
    /// When the compositor presented the captured frame (server clock).
    pub capture_us: u64,
    /// From capture to the encoded frame being handed to QUIC, on the server.
    pub server_us: u32,
}

impl Fragment {
    pub const LEN: usize = 24;

    pub fn keyframe(&self) -> bool {
        self.flags & KEYFRAME != 0
    }

    pub fn refine(&self) -> bool {
        self.flags & REFINE != 0
    }

    pub fn damage(&self) -> bool {
        self.flags & DAMAGE != 0
    }

    pub fn strip(&self) -> bool {
        self.flags & STRIP != 0
    }

    /// With parity (`feature::REPAIR`): a parity datagram follows every this many
    /// fragments (the flags' high four bits); 0, none.
    pub fn fec_k(&self) -> u8 {
        self.flags >> 4
    }

    pub fn write(&self, out: &mut Vec<u8>) {
        out.push(datagram::VIDEO);
        out.push(self.flags);
        out.extend_from_slice(&self.stream.to_le_bytes());
        out.extend_from_slice(&self.frame.to_le_bytes());
        out.extend_from_slice(&self.index.to_le_bytes());
        out.extend_from_slice(&self.count.to_le_bytes());
        out.extend_from_slice(&self.capture_us.to_le_bytes());
        out.extend_from_slice(&self.server_us.to_le_bytes());
    }

    /// The header and the payload after it.
    pub fn read(d: &[u8]) -> Result<(Fragment, &[u8]), Error> {
        if d.len() < Self::LEN || d[0] != datagram::VIDEO {
            return err("not a video datagram");
        }
        let mut r = Reader(&d[1..]);
        let f = Fragment {
            flags: r.u8()?,
            stream: r.u16()?,
            frame: r.u32()?,
            index: r.u16()?,
            count: r.u16()?,
            capture_us: r.u64()?,
            server_us: r.u32()?,
        };
        if f.count == 0 || f.index >= f.count {
            return err("bad fragment index");
        }
        Ok((f, &d[Self::LEN..]))
    }
}

/// Split one encoded frame into datagrams of at most `max` bytes each.
pub fn fragments(mut head: Fragment, data: &[u8], max: usize) -> Vec<Vec<u8>> {
    let room = max.saturating_sub(Fragment::LEN).max(1);
    let count = data.len().div_ceil(room).max(1);
    assert!(count <= u16::MAX as usize, "frame too large to fragment");
    head.count = count as u16;
    (0..count)
        .map(|i| {
            let part = &data[(i * room).min(data.len())..((i + 1) * room).min(data.len())];
            let mut d = Vec::with_capacity(Fragment::LEN + part.len());
            head.index = i as u16;
            head.write(&mut d);
            d.extend_from_slice(part);
            d
        })
        .collect()
}

/// A whole frame, put back together.
#[derive(Debug, PartialEq, Eq)]
pub struct Frame {
    pub head: Fragment,
    pub data: Vec<u8>,
}

/// Complete frames kept waiting for a keyframe at the start.
const MAX_WAITING: usize = 120;

/// What the reassembler has for the decoder.
#[derive(Debug, PartialEq, Eq)]
pub enum Assembled {
    /// Nothing decodable yet.
    Pending,
    /// The next frame to decode.
    Frame(Frame),
    /// A frame is lost: everything up to the next keyframe is dropped; ask for one.
    Lost,
}

struct Partial {
    head: Fragment,
    parts: Vec<Option<Vec<u8>>>,
    have: usize,
    /// When its latest fragment came (receiver's clock).
    seen_us: u64,
    /// Per group of `fec_k` fragments, its parity once here: the XOR of the lengths and of
    /// the payloads (`feature::REPAIR`).
    parity: Vec<Option<(u16, Vec<u8>)>>,
    /// Per fragment: when it was last asked for again, and how often.
    asked: Vec<(u64, u8)>,
    /// The highest fragment index known to have been sent (one came, or a parity's group).
    top: Option<u16>,
}

/// Loss repair's timing (`feature::REPAIR`). A frame silent this long with fragments still
/// missing is asked for (its tail was lost; the server repeats a burst's last datagram
/// 10 ms after it, so this is for when that is lost too).
const TAIL_US: u64 = 20_000;
/// Asked again when nothing came this long after a round trip; at most this often.
pub const RETRY_SLACK_US: u64 = 10_000;
pub const MAX_TRIES: u8 = 3;
/// Frames of which nothing came are looked for this far back at most.
const MAX_GAP: u32 = 64;

/// Puts frames back together, for one stream, and hands them out in decodable order: each
/// frame after the one before it, or a keyframe after a loss.
///
/// Frames come as datagram fragments ([`Reassembler::push`]) or whole, off a reliable stream
/// ([`Reassembler::push_frame`]: keyframes, which a lost fragment would otherwise doom). A
/// frame that completes before its predecessor waits for it; the predecessor counts as lost
/// once nothing of it has come for `wait_us` ([`Reassembler::poll`]), so reordering, and a
/// keyframe still in flight on its stream, cost a short wait rather than a keyframe request.
#[derive(Default)]
pub struct Reassembler {
    partial: Vec<Partial>,
    /// Complete, waiting for their turn; ordered by id.
    ready: Vec<(Frame, u64)>,
    /// The last frame handed out (or given up on).
    last: Option<u32>,
    /// After a loss: only a keyframe is decodable.
    broken: bool,
    /// When the frame after `last` was last heard of: a fragment, or a later frame completing.
    gap_since: Option<u64>,
    /// Frames on their way over reliable streams: they arrive, however long it takes.
    coming: Vec<u32>,
    /// The stream, and the newest frame any datagram has come of (loss repair).
    stream: u16,
    top_frame: Option<u32>,
    /// Frames of which nothing came, asked for whole: when last, and how often.
    whole: Vec<(u32, u64, u8)>,
    /// What loss repair did (`feature::REPAIR`).
    pub repair: crate::repair::Counts,
}

impl Reassembler {
    /// One datagram, arriving at `now_us`: a fragment, or a group's parity.
    pub fn push(&mut self, d: &[u8], now_us: u64) -> Result<(), Error> {
        let (head, payload, parity) = if d.first() == Some(&datagram::FEC) {
            let (h, len, p) = crate::repair::read_parity(d)?;
            (h, p, Some(len))
        } else {
            let (h, p) = Fragment::read(d)?;
            (h, p, None)
        };
        if self.last.is_some_and(|l| !newer(head.frame, l)) {
            return Ok(()); // a straggler from a frame already done or given up on
        }
        if self.ready.iter().any(|r| r.0.head.frame == head.frame) {
            return Ok(()); // already complete (it also came reliably)
        }
        self.stream = head.stream;
        if self.top_frame.is_none_or(|t| newer(head.frame, t)) {
            self.top_frame = Some(head.frame);
        }
        let i = match self.partial.iter().position(|p| p.head.frame == head.frame) {
            Some(i) => i,
            None => {
                let n = head.count as usize;
                let k = head.fec_k() as usize;
                self.partial.push(Partial {
                    head,
                    parts: vec![None; n],
                    have: 0,
                    seen_us: now_us,
                    parity: vec![None; if k > 0 { n.div_ceil(k) } else { 0 }],
                    asked: vec![(0, 0); n],
                    top: None,
                });
                self.partial.len() - 1
            }
        };
        let p = &mut self.partial[i];
        p.seen_us = now_us;
        if p.head.count != head.count || p.head.fec_k() != head.fec_k() {
            return err("fragment count changed within a frame");
        }
        let at = head.index as usize;
        let group = match parity {
            Some(len) => {
                let k = head.fec_k() as usize;
                p.parity[at / k].get_or_insert_with(|| (len, payload.to_vec()));
                let end = (at + k).min(p.parts.len()) - 1;
                p.top = p.top.max(Some(end as u16));
                Some(at / k)
            }
            None => {
                let slot = &mut p.parts[at];
                if slot.is_none() {
                    *slot = Some(payload.to_vec());
                    p.have += 1;
                    if p.asked[at].1 > 0 || self.whole.iter().any(|w| w.0 == head.frame) {
                        self.repair.resent += 1;
                    }
                }
                p.top = p.top.max(Some(head.index));
                (head.fec_k() > 0).then(|| at / head.fec_k() as usize)
            }
        };
        if let Some(g) = group
            && rebuild(p, g)
        {
            self.repair.rebuilt += 1;
        }
        if p.have == p.parts.len() {
            let p = self.partial.swap_remove(i);
            let mut data = Vec::with_capacity(p.parts.iter().flatten().map(Vec::len).sum());
            for part in p.parts.into_iter().flatten() {
                data.extend_from_slice(&part);
            }
            self.complete(Frame { head: p.head, data }, now_us);
        }
        Ok(())
    }

    /// What to ask the server for again now (`feature::REPAIR`; the caller sends it,
    /// [`crate::repair::nack_datagrams`]): fragments missing behind ones that came (with
    /// parity, only once their group's parity can't rebuild them), a frame's tail once the
    /// frame has been silent for [`TAIL_US`] or a later one came, and frames of which nothing
    /// came. Each is asked again if it hasn't come a round trip later, a few times at most.
    /// Nothing while waiting for a keyframe: what came before it is of no use.
    pub fn nacks(&mut self, now_us: u64, rtt_us: u64) -> Vec<crate::repair::Nack> {
        use crate::repair::Nack;
        let Some(last) = self.last.filter(|_| !self.broken) else {
            return vec![];
        };
        let retry = rtt_us + rtt_us / 2 + RETRY_SLACK_US;
        let due = |(at, tries): (u64, u8)| {
            tries == 0 || (tries < MAX_TRIES && now_us.saturating_sub(at) >= retry)
        };
        let top_frame = self.top_frame;
        let mut out = vec![];
        for p in &mut self.partial {
            if !newer(p.head.frame, last) {
                continue;
            }
            let n = p.parts.len();
            let k = p.head.fec_k() as usize;
            let over = top_frame.is_some_and(|t| newer(t, p.head.frame))
                || now_us.saturating_sub(p.seen_us) > TAIL_US;
            // Every fragment below this should have come (or been rebuilt) by now.
            let upto = match p.top.map(usize::from) {
                _ if over => n,
                None => 0,
                Some(t) if k == 0 => t,
                Some(t) if p.parity[t / k].is_some() => ((t / k + 1) * k).min(n),
                Some(t) => t / k * k,
            };
            let mut indices = vec![];
            for i in 0..upto {
                if p.parts[i].is_some() || !due(p.asked[i]) {
                    continue;
                }
                if p.asked[i].1 == 0 {
                    self.repair.asked += 1;
                }
                p.asked[i] = (now_us, p.asked[i].1 + 1);
                indices.push(i as u16);
            }
            if !indices.is_empty() {
                out.push(Nack {
                    stream: p.head.stream,
                    frame: p.head.frame,
                    indices,
                });
            }
        }
        // Frames between the last handed out and the newest heard of, of which nothing came.
        self.whole.retain(|w| newer(w.0, last));
        if let Some(top) = top_frame {
            let mut f = last.wrapping_add(1);
            for _ in 0..MAX_GAP {
                if !newer(top, f) {
                    break;
                }
                let known = self.partial.iter().any(|p| p.head.frame == f)
                    || self.ready.iter().any(|r| r.0.head.frame == f)
                    || self.coming.contains(&f);
                if !known {
                    let w = match self.whole.iter().position(|w| w.0 == f) {
                        Some(i) => &mut self.whole[i],
                        None => {
                            self.repair.asked_whole += 1;
                            self.whole.push((f, 0, 0));
                            self.whole.last_mut().unwrap()
                        }
                    };
                    if due((w.1, w.2)) {
                        *w = (f, now_us, w.2 + 1);
                        out.push(Nack {
                            stream: self.stream,
                            frame: f,
                            indices: vec![],
                        });
                    }
                }
                f = f.wrapping_add(1);
            }
        }
        out
    }

    /// A frame has started to arrive on a reliable stream: it is not lost while it comes.
    pub fn coming(&mut self, frame: u32) {
        if self.last.is_none_or(|l| newer(frame, l)) {
            self.coming.push(frame);
        }
    }

    /// A reliable stream failed before its frame was whole.
    pub fn not_coming(&mut self, frame: u32) {
        self.coming.retain(|&f| f != frame);
    }

    /// A whole frame, from a reliable stream.
    pub fn push_frame(&mut self, f: Frame, now_us: u64) {
        self.coming.retain(|&c| c != f.head.frame);
        self.stream = f.head.stream;
        if self.last.is_some_and(|l| !newer(f.head.frame, l))
            || self.ready.iter().any(|r| r.0.head.frame == f.head.frame)
        {
            return;
        }
        self.partial.retain(|p| p.head.frame != f.head.frame);
        self.complete(f, now_us);
    }

    fn complete(&mut self, f: Frame, now_us: u64) {
        let at = self
            .ready
            .iter()
            .position(|r| newer(r.0.head.frame, f.head.frame))
            .unwrap_or(self.ready.len());
        self.ready.insert(at, (f, now_us));
    }

    /// The next thing for the decoder; call until Pending. `wait_us`: how long a missing
    /// frame may stay silent, with later ones already here, before it counts as lost.
    pub fn poll(&mut self, now_us: u64, wait_us: u64) -> Assembled {
        if let Some(l) = self.last {
            self.ready.retain(|r| newer(r.0.head.frame, l));
            self.partial.retain(|p| newer(p.head.frame, l));
            self.coming.retain(|&c| newer(c, l));
        }
        // Waiting for a keyframe (the start, or after a loss): nothing else decodes.
        if self.broken || self.last.is_none() {
            if let Some(i) = self.ready.iter().position(|r| r.0.head.keyframe()) {
                return self.hand_out(i);
            }
            if self.broken {
                self.ready.clear();
            } else if self.ready.len() > MAX_WAITING {
                // At the start, frames are kept for a keyframe still on its way; not forever.
                self.ready.remove(0);
            }
            return Assembled::Pending;
        }
        let n = self.last.unwrap().wrapping_add(1);
        if self.ready.first().is_some_and(|r| r.0.head.frame == n) {
            return self.hand_out(0);
        }
        // Frame n is missing. On a reliable stream, it will come.
        if self.coming.contains(&n) {
            return Assembled::Pending;
        }
        // Otherwise it is still coming while its fragments are; once later frames are here
        // and it has been silent for `wait_us`, it is lost.
        let heard = self
            .partial
            .iter()
            .filter(|p| p.head.frame == n)
            .map(|p| p.seen_us)
            .max();
        let later = self.ready.iter().map(|r| r.1).min().or_else(|| {
            self.partial
                .iter()
                .filter(|p| p.head.frame != n)
                .map(|p| p.seen_us)
                .min()
        });
        let since = match (heard, later) {
            (Some(h), _) => h,
            (None, Some(l)) => *self.gap_since.get_or_insert(l),
            // Nothing after it either: a tail lost with nothing following, or just a still
            // desktop. Only fragments of n itself (heard) can say which.
            (None, None) => return Assembled::Pending,
        };
        if now_us.saturating_sub(since) < wait_us {
            return Assembled::Pending;
        }
        self.last = Some(n);
        self.broken = true;
        self.gap_since = None;
        Assembled::Lost
    }

    fn hand_out(&mut self, i: usize) -> Assembled {
        let (f, _) = self.ready.remove(i);
        let id = f.head.frame;
        // Whatever is older can never be decoded now.
        self.ready.drain(..i);
        self.partial.retain(|p| newer(p.head.frame, id));
        self.last = Some(id);
        self.broken = false;
        self.gap_since = None;
        Assembled::Frame(f)
    }

    /// Waiting for a keyframe.
    pub fn broken(&self) -> bool {
        self.broken || self.last.is_none()
    }

    /// Frames being assembled or waiting their turn (for stats).
    pub fn in_flight(&self) -> usize {
        self.partial.len() + self.ready.len()
    }
}

/// With its group's parity here and one fragment of the group missing: that fragment, rebuilt
/// (the parity XOR the others). Whether it did.
fn rebuild(p: &mut Partial, g: usize) -> bool {
    let k = p.head.fec_k() as usize;
    let Some(Some((len, parity))) = p.parity.get(g) else {
        return false;
    };
    let (s, e) = (g * k, ((g + 1) * k).min(p.parts.len()));
    let mut missing = (s..e).filter(|&i| p.parts[i].is_none());
    let (Some(m), None) = (missing.next(), missing.next()) else {
        return false;
    };
    let (mut acc, mut len) = (parity.clone(), *len);
    for part in p.parts[s..e].iter().flatten() {
        crate::repair::xor_into(&mut acc, part);
        len ^= part.len() as u16;
    }
    if usize::from(len) > acc.len() {
        return false; // not a parity of these fragments
    }
    acc.truncate(len.into());
    p.parts[m] = Some(acc);
    p.have += 1;
    true
}

/// `a` comes after `b`, with wraparound.
fn newer(a: u32, b: u32) -> bool {
    a != b && a.wrapping_sub(b) < u32::MAX / 2
}

// Reliable messages.

/// Pointer buttons, as Linux evdev codes.
pub mod button {
    pub const LEFT: u32 = 0x110;
    pub const RIGHT: u32 = 0x111;
    pub const MIDDLE: u32 = 0x112;
}

/// Statistics the server sends about once a second.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ServerStats {
    /// Frames encoded and sent since the last report.
    pub frames: u32,
    /// Bytes of encoded video since the last report.
    pub bytes: u32,
    /// Mean time from the compositor presenting a frame to us having it (the capture).
    pub capture_us: u32,
    /// Mean time to convert and encode a frame.
    pub encode_us: u32,
    /// Keyframes sent since the last report.
    pub keyframes: u32,
    /// The rate video is paced at, kbit/s.
    pub rate_kbps: u32,
    /// The encoder's target bitrate, kbit/s (a later addition: absent is 0).
    pub target_kbps: u32,
    /// Bytes of lossless tiles since the last report (absent is 0).
    pub tile_bytes: u32,
    /// 1: the captured output's display is powered off (DPMS: an idle daemon's power-off),
    /// so the compositor has stopped drawing most of it; any input wakes it (absent is 0).
    pub display_off: u32,
}

/// Statistics the client sends about once a second (the server logs them).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ClientStats {
    pub frames: u32,
    pub lost: u32,
    /// Median capture-to-present latency, on the server's clock.
    pub latency_us: u32,
    pub decode_us: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Msg {
    // Control, client to server.
    /// First on the control stream. `codecs`: the [`codec`] bits the client decodes.
    Hello {
        version: u16,
        codecs: u8,
        name: String,
        /// [`feature`] bits (a later addition: absent is 0).
        features: u16,
        /// The client's display refresh rate, Hz (0: unknown; absent is 0). The server sends
        /// at most this many frames a second.
        refresh_hz: u16,
    },
    /// For RTT and the clock offset: the server answers at once with a Pong.
    Ping {
        client_us: u64,
    },
    /// The next frame should be a keyframe. `loss`: because something was lost (the server
    /// slows down), not just because the client has nothing to decode yet.
    KeyframeRequest {
        loss: bool,
        /// Which video stream (a later addition: absent is 0, the main one).
        stream: u16,
    },
    /// Change the encoding: 0 leaves a field as it is.
    Config {
        bitrate_kbps: u32,
        max_fps: u16,
    },
    ClientStats(ClientStats),
    /// The part of the desktop the client shows (x, y, w, h, desktop pixels) and how many
    /// pixels it shows it with: the server sends that part at (at most) that size.
    Viewport {
        source: [u32; 4],
        width: u32,
        height: u32,
    },
    /// Stream niri window `window` on its own (`feature::WINDOWS`): answered by
    /// [`Msg::WindowStream`] (and, if it opens, a `StreamStart` and frames of its stream).
    WindowOpen {
        window: u64,
    },
    /// Stop window stream `stream`.
    WindowClose {
        stream: u16,
    },

    // Control, server to client.
    /// The answer to Hello. `width` × `height` is the desktop (the captured output).
    Welcome {
        version: u16,
        width: u32,
        height: u32,
        name: String,
        /// The [`feature`] bits of the Hello the server will use (absent is 0).
        features: u16,
        /// The desktop's Ethernet address, for waking it later (Wake-on-LAN); zeros: none
        /// (absent is zeros).
        mac: [u8; 6],
    },
    Pong {
        client_us: u64,
        server_us: u64,
    },
    /// Frames of `stream` from now on: `codec`, `width` × `height` pixels, showing
    /// `source` (x, y, w, h) of the desktop (the whole of it, until viewports in phase 4).
    StreamStart {
        stream: u16,
        codec: u8,
        width: u32,
        height: u32,
        source: [u32; 4],
        /// The first frame id (of this stream) that is so (a later addition: absent is 0).
        from_frame: u32,
    },
    ServerStats(ServerStats),
    /// A window stream (`feature::WINDOWS`) opened (`open`: its frames follow, on `stream`,
    /// after a `StreamStart` saying its size) or ended (`open` false: the window closed, the
    /// compositor stopped casting it, it was asked to close, or it could not open; `reason`
    /// says which). `stream` is 0 when it never got one.
    WindowStream {
        stream: u16,
        window: u64,
        open: bool,
        reason: String,
    },
    /// Something went wrong; the connection closes after it.
    Error {
        message: String,
    },
    /// Control, client to server: one request to niri's IPC, its JSON (`"Version"`,
    /// `{"Action":{...}}`); the server allows only some (docs/protocol.md).
    NiriRequest(String),
    /// Control, server to client: niri's answer to the oldest request not yet answered.
    NiriReply(String),
    /// On the window-manager stream: one line of niri's event stream.
    NiriEvent(String),
    /// On the tiles stream: lossless tiles of the desktop as main-stream frame `frame`
    /// showed it; `data` is the next piece of the connection's zstd stream, `raw_len` bytes
    /// once decompressed ([`crate::tiles`]).
    Tiles {
        frame: u32,
        raw_len: u32,
        data: Vec<u8>,
    },
    /// Pairing, both ways, on the control stream instead of Hello (glidecast_net::pair):
    /// a step's tag byte and its data.
    Pair {
        data: Vec<u8>,
    },
    /// On the tiles stream, in order with the tiles (`feature::SCROLL`): frame `frame`'s
    /// picture scrolled. Move the tile pixels of `src` (x, y, w, h) to start at row `dst_y`,
    /// then show the tiles `keep` (indices) as of `frame`, as tiles from it would be.
    TileCopy {
        frame: u32,
        src: [u32; 4],
        dst_y: u32,
        keep: Vec<u32>,
    },
    /// On the tiles stream, in order (`feature::STASH`): the output went from workspace
    /// `save` to `load` (niri's ids; 0: none) after frame `frame`. Put the tile texture
    /// away under `save` (with which tiles were shown), and take `load`'s out into it if it
    /// was put away ([`crate::stash::Stashes`]: both sides keep the same ones). `hold`: show
    /// `load`'s tiles that were shown when it was left at once, over whatever the video
    /// shows (niri's animation), until [`Msg::TileSettle`].
    TileStash {
        frame: u32,
        save: u64,
        load: u64,
        hold: bool,
    },
    /// On the tiles stream (`feature::STASH`): the switch is over. Of the tiles taken out
    /// of the stash, show `keep` as of `frame` (they are exactly what it shows); the
    /// others go.
    TileSettle {
        frame: u32,
        keep: Vec<u32>,
    },
    /// On a clipboard stream: a copy, as `mime` (`text/plain;charset=utf-8` or
    /// `image/png`), to the end of the message.
    Clipboard {
        mime: String,
        data: Vec<u8>,
    },
    /// On the notifications stream: an application on the desktop posted a notification.
    /// `urgency` as freedesktop's (0 low, 1 normal, 2 critical); `window`, the niri window
    /// of the program that sent it (0: not known); `icon`, a PNG (empty: none).
    Notification {
        app: String,
        summary: String,
        body: String,
        urgency: u8,
        window: u64,
        icon: Vec<u8>,
    },

    // Input, client to server. Coordinates are desktop pixels.
    PointerMotion {
        x: f32,
        y: f32,
    },
    /// `code`: a [`button`].
    Button {
        code: u32,
        down: bool,
    },
    /// Scroll. `axis` 0 vertical, 1 horizontal; `value` in wl_pointer units (about a pixel,
    /// positive down / right); `discrete` wheel clicks (0 for a trackpad).
    Scroll {
        axis: u8,
        value: f32,
        discrete: i32,
    },
    /// A key, by X keysym (what was typed; layout-independent) and, when known, the evdev
    /// code of the physical key (0 if not). The server maps the keysym onto its keymap.
    Key {
        keysym: u32,
        evdev: u32,
        down: bool,
    },
    /// A sideways swipe dragging niri's strip (`feature::STRIP`): `total` desktop pixels so
    /// far (positive: the picture moves right, showing what lies left), as niri's Mod +
    /// middle-button drag would move it. A new `gesture` number starts a drag; `end` lets go
    /// (niri then settles on a column). Each carries the whole total, so a lost one costs
    /// nothing once the next arrives.
    StripDrag {
        gesture: u8,
        end: bool,
        total: f32,
    },
    /// The pointer over window stream `stream`'s picture at (x, y), its pixels
    /// (`feature::WINDOW_POINTER`). The server puts the desktop's pointer on that point of the
    /// window wherever niri shows it; buttons and scrolls that follow happen there (before a
    /// press or a scroll the server makes sure the pointer is on that point, bringing the
    /// window on screen if it must). A `PointerMotion` goes back to desktop coordinates.
    WindowPointer {
        stream: u16,
        x: f32,
        y: f32,
    },

    // Cursor, server to client.
    /// The cursor's look: `width` × `height` RGBA (premultiplied), the hotspot inside it.
    CursorShape {
        serial: u32,
        hot_x: u16,
        hot_y: u16,
        width: u16,
        height: u16,
        rgba: Vec<u8>,
    },
    /// Where the cursor is (desktop pixels), with which shape; `serial` 0 hides it.
    CursorPosition {
        x: f32,
        y: f32,
        serial: u32,
    },
}

/// The largest message accepted (a 256×256 cursor plus room).
pub const MAX_MSG: usize = 1 << 20;
/// The most a clipboard message may be (an image).
pub const MAX_CLIPBOARD: usize = 32 << 20;

impl Msg {
    fn kind(&self) -> u8 {
        match self {
            Msg::Hello { .. } => 1,
            Msg::Ping { .. } => 2,
            Msg::KeyframeRequest { .. } => 3,
            Msg::Config { .. } => 4,
            Msg::ClientStats(_) => 5,
            // 6..=31 control from the client (6 reserved: Viewport, phase 4).
            Msg::Viewport { .. } => 6,
            Msg::NiriRequest(_) => 7,
            Msg::Pair { .. } => 8,
            Msg::WindowOpen { .. } => 9,
            Msg::WindowClose { .. } => 10,
            Msg::Welcome { .. } => 32,
            Msg::Pong { .. } => 33,
            Msg::StreamStart { .. } => 34,
            Msg::ServerStats(_) => 35,
            Msg::Error { .. } => 36,
            Msg::NiriReply(_) => 37,
            Msg::Tiles { .. } => 38,
            Msg::TileCopy { .. } => 39,
            Msg::TileStash { .. } => 40,
            Msg::TileSettle { .. } => 41,
            Msg::WindowStream { .. } => 42,
            Msg::PointerMotion { .. } => 64,
            Msg::Button { .. } => 65,
            Msg::Scroll { .. } => 66,
            Msg::Key { .. } => 67,
            Msg::StripDrag { .. } => 68,
            Msg::WindowPointer { .. } => 69,
            Msg::CursorShape { .. } => 96,
            Msg::CursorPosition { .. } => 97,
            Msg::NiriEvent(_) => 98,
            Msg::Clipboard { .. } => 99,
            Msg::Notification { .. } => 100,
        }
    }

    /// The message framed for a stream: length (of type + body), type, body.
    pub fn encode(&self) -> Vec<u8> {
        let mut w = vec![0, 0, 0, 0, self.kind()];
        match self {
            Msg::Hello {
                version,
                codecs,
                name,
                features,
                refresh_hz,
            } => {
                put16(&mut w, *version);
                w.push(*codecs);
                put_str(&mut w, name);
                w.push(*features as u8);
                put16(&mut w, *refresh_hz);
                // The features' second byte, appended (absent: 0).
                w.push((*features >> 8) as u8);
            }
            Msg::Ping { client_us } => put64(&mut w, *client_us),
            Msg::KeyframeRequest { loss, stream } => {
                w.push(*loss as u8);
                put16(&mut w, *stream);
            }
            Msg::Config {
                bitrate_kbps,
                max_fps,
            } => {
                put32(&mut w, *bitrate_kbps);
                put16(&mut w, *max_fps);
            }
            Msg::ClientStats(s) => {
                for v in [s.frames, s.lost, s.latency_us, s.decode_us] {
                    put32(&mut w, v);
                }
            }
            Msg::Welcome {
                version,
                width,
                height,
                name,
                features,
                mac,
            } => {
                put16(&mut w, *version);
                put32(&mut w, *width);
                put32(&mut w, *height);
                put_str(&mut w, name);
                w.push(*features as u8);
                w.extend_from_slice(mac);
                w.push((*features >> 8) as u8);
            }
            Msg::Pong {
                client_us,
                server_us,
            } => {
                put64(&mut w, *client_us);
                put64(&mut w, *server_us);
            }
            Msg::Viewport {
                source,
                width,
                height,
            } => {
                for v in source.iter().chain([width, height]) {
                    put32(&mut w, *v);
                }
            }
            Msg::StreamStart {
                stream,
                codec,
                width,
                height,
                source,
                from_frame,
            } => {
                put16(&mut w, *stream);
                w.push(*codec);
                put32(&mut w, *width);
                put32(&mut w, *height);
                for v in source {
                    put32(&mut w, *v);
                }
                put32(&mut w, *from_frame);
            }
            Msg::ServerStats(s) => {
                for v in [
                    s.frames,
                    s.bytes,
                    s.capture_us,
                    s.encode_us,
                    s.keyframes,
                    s.rate_kbps,
                    s.target_kbps,
                    s.tile_bytes,
                    s.display_off,
                ] {
                    put32(&mut w, v);
                }
            }
            Msg::Error { message } => put_str(&mut w, message),
            Msg::WindowOpen { window } => put64(&mut w, *window),
            Msg::WindowClose { stream } => put16(&mut w, *stream),
            Msg::WindowStream {
                stream,
                window,
                open,
                reason,
            } => {
                put16(&mut w, *stream);
                put64(&mut w, *window);
                w.push(u8::from(*open));
                put_str(&mut w, reason);
            }
            Msg::Clipboard { mime, data } => {
                put_str(&mut w, mime);
                w.extend_from_slice(data);
            }
            Msg::Notification {
                app,
                summary,
                body,
                urgency,
                window,
                icon,
            } => {
                put_str(&mut w, app);
                put_str(&mut w, summary);
                put_str(&mut w, body);
                w.push(*urgency);
                put64(&mut w, *window);
                w.extend_from_slice(icon);
            }
            Msg::Tiles {
                frame,
                raw_len,
                data,
            } => {
                put32(&mut w, *frame);
                put32(&mut w, *raw_len);
                w.extend_from_slice(data);
            }
            Msg::Pair { data } => w.extend_from_slice(data),
            Msg::TileCopy {
                frame,
                src,
                dst_y,
                keep,
            } => {
                put32(&mut w, *frame);
                for v in src {
                    put32(&mut w, *v);
                }
                put32(&mut w, *dst_y);
                put32(&mut w, keep.len() as u32);
                for v in keep {
                    put32(&mut w, *v);
                }
            }
            Msg::TileStash {
                frame,
                save,
                load,
                hold,
            } => {
                put32(&mut w, *frame);
                put64(&mut w, *save);
                put64(&mut w, *load);
                w.push(u8::from(*hold));
            }
            Msg::TileSettle { frame, keep } => {
                put32(&mut w, *frame);
                put32(&mut w, keep.len() as u32);
                for v in keep {
                    put32(&mut w, *v);
                }
            }
            // JSON to the end of the message: an event can be larger than a u16-sized string.
            Msg::NiriRequest(j) | Msg::NiriReply(j) | Msg::NiriEvent(j) => {
                w.extend_from_slice(j.as_bytes())
            }
            Msg::PointerMotion { x, y } => {
                put32(&mut w, x.to_bits());
                put32(&mut w, y.to_bits());
            }
            Msg::Button { code, down } => {
                put32(&mut w, *code);
                w.push(*down as u8);
            }
            Msg::Scroll {
                axis,
                value,
                discrete,
            } => {
                w.push(*axis);
                put32(&mut w, value.to_bits());
                put32(&mut w, *discrete as u32);
            }
            Msg::Key {
                keysym,
                evdev,
                down,
            } => {
                put32(&mut w, *keysym);
                put32(&mut w, *evdev);
                w.push(*down as u8);
            }
            Msg::StripDrag {
                gesture,
                end,
                total,
            } => {
                w.push(*gesture);
                w.push(*end as u8);
                put32(&mut w, total.to_bits());
            }
            Msg::WindowPointer { stream, x, y } => {
                put16(&mut w, *stream);
                put32(&mut w, x.to_bits());
                put32(&mut w, y.to_bits());
            }
            Msg::CursorShape {
                serial,
                hot_x,
                hot_y,
                width,
                height,
                rgba,
            } => {
                put32(&mut w, *serial);
                for v in [*hot_x, *hot_y, *width, *height] {
                    put16(&mut w, v);
                }
                w.extend_from_slice(rgba);
            }
            Msg::CursorPosition { x, y, serial } => {
                put32(&mut w, x.to_bits());
                put32(&mut w, y.to_bits());
                put32(&mut w, *serial);
            }
        }
        let len = (w.len() - 4) as u32;
        w[..4].copy_from_slice(&len.to_le_bytes());
        w
    }

    /// The length in a frame's first four bytes: how many bytes follow.
    pub fn frame_len(head: [u8; 4]) -> Result<usize, Error> {
        let n = u32::from_le_bytes(head) as usize;
        if n == 0 || n > MAX_MSG {
            return err("bad message length");
        }
        Ok(n)
    }

    /// A message from what follows its length: type, then body. Unknown types are an error
    /// (there is one version at a time); trailing bytes are ignored, so a later version may
    /// append fields.
    pub fn decode(b: &[u8]) -> Result<Msg, Error> {
        let mut r = Reader(b);
        Ok(match r.u8()? {
            1 => {
                let (version, codecs, name) = (r.u16()?, r.u8()?, r.str()?);
                let low = u16::from(r.u8().unwrap_or(0));
                let refresh_hz = r.u16().unwrap_or(0);
                Msg::Hello {
                    version,
                    codecs,
                    name,
                    features: low | u16::from(r.u8().unwrap_or(0)) << 8,
                    refresh_hz,
                }
            }
            2 => Msg::Ping {
                client_us: r.u64()?,
            },
            3 => Msg::KeyframeRequest {
                loss: r.u8()? != 0,
                stream: r.u16().unwrap_or(0),
            },
            4 => Msg::Config {
                bitrate_kbps: r.u32()?,
                max_fps: r.u16()?,
            },
            5 => Msg::ClientStats(ClientStats {
                frames: r.u32()?,
                lost: r.u32()?,
                latency_us: r.u32()?,
                decode_us: r.u32()?,
            }),
            32 => {
                let (version, width, height, name) = (r.u16()?, r.u32()?, r.u32()?, r.str()?);
                let low = u16::from(r.u8().unwrap_or(0));
                let mac = r.0.get(..6).map_or([0; 6], |m| m.try_into().unwrap());
                let high = u16::from(r.0.get(6).copied().unwrap_or(0));
                Msg::Welcome {
                    version,
                    width,
                    height,
                    name,
                    features: low | high << 8,
                    mac,
                }
            }
            33 => Msg::Pong {
                client_us: r.u64()?,
                server_us: r.u64()?,
            },
            34 => Msg::StreamStart {
                stream: r.u16()?,
                codec: r.u8()?,
                width: r.u32()?,
                height: r.u32()?,
                source: [r.u32()?, r.u32()?, r.u32()?, r.u32()?],
                from_frame: r.u32().unwrap_or(0),
            },
            6 => Msg::Viewport {
                source: [r.u32()?, r.u32()?, r.u32()?, r.u32()?],
                width: r.u32()?,
                height: r.u32()?,
            },
            35 => Msg::ServerStats(ServerStats {
                frames: r.u32()?,
                bytes: r.u32()?,
                capture_us: r.u32()?,
                encode_us: r.u32()?,
                keyframes: r.u32()?,
                rate_kbps: r.u32()?,
                target_kbps: r.u32().unwrap_or(0),
                tile_bytes: r.u32().unwrap_or(0),
                display_off: r.u32().unwrap_or(0),
            }),
            36 => Msg::Error { message: r.str()? },
            9 => Msg::WindowOpen { window: r.u64()? },
            10 => Msg::WindowClose { stream: r.u16()? },
            42 => Msg::WindowStream {
                stream: r.u16()?,
                window: r.u64()?,
                open: r.u8()? != 0,
                reason: r.str()?,
            },
            7 => Msg::NiriRequest(r.rest()),
            37 => Msg::NiriReply(r.rest()),
            38 => Msg::Tiles {
                frame: r.u32()?,
                raw_len: r.u32()?,
                data: r.0.to_vec(),
            },
            8 => Msg::Pair { data: r.0.to_vec() },
            39 => {
                let frame = r.u32()?;
                let src = [r.u32()?, r.u32()?, r.u32()?, r.u32()?];
                let dst_y = r.u32()?;
                let n = r.u32()?;
                if n as usize > r.0.len() / 4 {
                    return Err(Error("TileCopy: too many tiles".into()));
                }
                let keep = (0..n).map(|_| r.u32()).collect::<Result<_, _>>()?;
                Msg::TileCopy {
                    frame,
                    src,
                    dst_y,
                    keep,
                }
            }
            40 => Msg::TileStash {
                frame: r.u32()?,
                save: r.u64()?,
                load: r.u64()?,
                hold: r.u8()? != 0,
            },
            41 => {
                let frame = r.u32()?;
                let n = r.u32()?;
                if n as usize > r.0.len() / 4 {
                    return Err(Error("TileSettle: too many tiles".into()));
                }
                let keep = (0..n).map(|_| r.u32()).collect::<Result<_, _>>()?;
                Msg::TileSettle { frame, keep }
            }
            98 => Msg::NiriEvent(r.rest()),
            99 => Msg::Clipboard {
                mime: r.str()?,
                data: r.0.to_vec(),
            },
            100 => Msg::Notification {
                app: r.str()?,
                summary: r.str()?,
                body: r.str()?,
                urgency: r.u8()?,
                window: r.u64()?,
                icon: r.0.to_vec(),
            },
            64 => Msg::PointerMotion {
                x: f32::from_bits(r.u32()?),
                y: f32::from_bits(r.u32()?),
            },
            65 => Msg::Button {
                code: r.u32()?,
                down: r.u8()? != 0,
            },
            66 => Msg::Scroll {
                axis: r.u8()?,
                value: f32::from_bits(r.u32()?),
                discrete: r.u32()? as i32,
            },
            67 => Msg::Key {
                keysym: r.u32()?,
                evdev: r.u32()?,
                down: r.u8()? != 0,
            },
            68 => Msg::StripDrag {
                gesture: r.u8()?,
                end: r.u8()? != 0,
                total: f32::from_bits(r.u32()?),
            },
            69 => Msg::WindowPointer {
                stream: r.u16()?,
                x: f32::from_bits(r.u32()?),
                y: f32::from_bits(r.u32()?),
            },
            96 => {
                let serial = r.u32()?;
                let (hot_x, hot_y, width, height) = (r.u16()?, r.u16()?, r.u16()?, r.u16()?);
                let n = width as usize * height as usize * 4;
                Msg::CursorShape {
                    serial,
                    hot_x,
                    hot_y,
                    width,
                    height,
                    rgba: r.take(n)?.to_vec(),
                }
            }
            97 => Msg::CursorPosition {
                x: f32::from_bits(r.u32()?),
                y: f32::from_bits(r.u32()?),
                serial: r.u32()?,
            },
            t => return err(&format!("unknown message type {t}")),
        })
    }
}

fn put16(w: &mut Vec<u8>, v: u16) {
    w.extend_from_slice(&v.to_le_bytes());
}
fn put32(w: &mut Vec<u8>, v: u32) {
    w.extend_from_slice(&v.to_le_bytes());
}
fn put64(w: &mut Vec<u8>, v: u64) {
    w.extend_from_slice(&v.to_le_bytes());
}
fn put_str(w: &mut Vec<u8>, s: &str) {
    let b = &s.as_bytes()[..s.len().min(u16::MAX as usize)];
    put16(w, b.len() as u16);
    w.extend_from_slice(b);
}

// Input datagrams.

/// The client's side of input datagrams: every event gets the next sequence number, and each
/// datagram carries the newest events that fit (up to [`InputSender::REPEAT`]), so a lost
/// datagram's events arrive in the next one. Datagram: kind (u8, [`datagram::INPUT`]), u32
/// sequence number of its first event, then the events, oldest first, each framed as on a
/// stream (`Msg::encode`).
#[derive(Default)]
pub struct InputSender {
    next: u32,
    /// Events pushed since the last datagram was made.
    unsent: usize,
    /// The newest events, encoded, with their sequence numbers.
    recent: std::collections::VecDeque<(u32, Vec<u8>)>,
}

impl InputSender {
    /// How many events a datagram repeats at most.
    pub const REPEAT: usize = 16;

    /// Add an event. True when a datagram must go out now ([`InputSender::datagram`]),
    /// before more are pushed: the window holds the newest [`InputSender::REPEAT`], and an
    /// event pushed out of it before any datagram carried it would never be sent.
    #[must_use]
    pub fn push(&mut self, m: &Msg) -> bool {
        self.unsent += 1;
        self.recent.push_back((self.next, m.encode()));
        self.next = self.next.wrapping_add(1);
        if self.recent.len() > Self::REPEAT {
            self.recent.pop_front();
        }
        self.unsent >= Self::REPEAT
    }

    /// Events pushed that no datagram has carried yet.
    pub fn unsent(&self) -> usize {
        self.unsent
    }

    /// A datagram of the newest events, at most `max` bytes (None if there are none).
    pub fn datagram(&mut self, max: usize) -> Option<Vec<u8>> {
        self.unsent = 0;
        let mut size = 5;
        let mut from = self.recent.len();
        while from > 0 && size + self.recent[from - 1].1.len() <= max {
            from -= 1;
            size += self.recent[from].1.len();
        }
        if from == self.recent.len() {
            return None;
        }
        let mut d = Vec::with_capacity(size);
        d.push(datagram::INPUT);
        put32(&mut d, self.recent[from].0);
        for (_, e) in self.recent.range(from..) {
            d.extend_from_slice(e);
        }
        Some(d)
    }
}

/// The server's side: events newer than the last applied, in order, each once.
#[derive(Default)]
pub struct InputReceiver {
    /// The sequence number expected next.
    next: u32,
    /// Events that were never seen (lost beyond what the repeats covered).
    pub missed: u64,
}

impl InputReceiver {
    /// The events of datagram `d` not applied yet.
    pub fn accept(&mut self, d: &[u8]) -> Result<Vec<Msg>, Error> {
        let mut r = Reader(d);
        if r.u8()? != datagram::INPUT {
            return err("not an input datagram");
        }
        let mut seq = r.u32()?;
        let mut out = vec![];
        while !r.0.is_empty() {
            let n = Msg::frame_len(r.take(4)?.try_into().unwrap())?;
            let body = r.take(n)?;
            // Wrapping: "at or after `next`" is within half the number space ahead.
            let ahead = seq.wrapping_sub(self.next);
            if ahead < 1 << 31 {
                self.missed += u64::from(ahead);
                out.push(Msg::decode(body)?);
                self.next = seq.wrapping_add(1);
            }
            seq = seq.wrapping_add(1);
        }
        Ok(out)
    }
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], Error> {
        if self.0.len() < n {
            return err("message too short");
        }
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Ok(a)
    }
    fn u8(&mut self) -> Result<u8, Error> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> Result<u16, Error> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into().unwrap()))
    }
    fn u32(&mut self) -> Result<u32, Error> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn u64(&mut self) -> Result<u64, Error> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
    fn rest(&mut self) -> String {
        let s = String::from_utf8_lossy(self.0).into_owned();
        self.0 = &[];
        s
    }
    fn str(&mut self) -> Result<String, Error> {
        let n = self.u16()? as usize;
        Ok(String::from_utf8_lossy(self.take(n)?).into_owned())
    }
}

/// The clock offset between client and server, from ping round trips: the sample with the
/// smallest round trip of the last few is the one least skewed by queueing.
#[derive(Default)]
pub struct ClockSync {
    samples: Vec<(u64, i64)>,
}

impl ClockSync {
    const KEEP: usize = 16;

    /// A Pong: when the ping left and came back (client clock), and the server's time in
    /// between.
    pub fn sample(&mut self, sent_us: u64, server_us: u64, back_us: u64) {
        let rtt = back_us.saturating_sub(sent_us);
        let mid = sent_us as i64 + (rtt / 2) as i64;
        if self.samples.len() == Self::KEEP {
            self.samples.remove(0);
        }
        self.samples.push((rtt, server_us as i64 - mid));
    }

    /// Server time minus client time, if known.
    pub fn offset(&self) -> Option<i64> {
        self.samples.iter().min_by_key(|s| s.0).map(|s| s.1)
    }

    /// The smallest recent round trip.
    pub fn rtt_us(&self) -> Option<u64> {
        self.samples.iter().map(|s| s.0).min()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(k: u32) -> Msg {
        Msg::Key {
            keysym: k,
            evdev: 0,
            down: true,
        }
    }

    #[test]
    fn input_datagrams_repeat_and_dedupe() {
        let (mut tx, mut rx) = (InputSender::default(), InputReceiver::default());
        let _ = tx.push(&key(1));
        let d1 = tx.datagram(1200).unwrap();
        let _ = tx.push(&key(2));
        let d2 = tx.datagram(1200).unwrap();
        let _ = tx.push(&key(3));
        let d3 = tx.datagram(1200).unwrap();
        // d1 lost; d2 brings 1 and 2; d3 only 3; a late d1 and a repeated d3 nothing.
        assert_eq!(rx.accept(&d2).unwrap(), vec![key(1), key(2)]);
        assert_eq!(rx.accept(&d3).unwrap(), vec![key(3)]);
        assert!(rx.accept(&d1).unwrap().is_empty());
        assert!(rx.accept(&d3).unwrap().is_empty());
        assert_eq!(rx.missed, 0);
    }

    #[test]
    fn a_burst_longer_than_the_window_loses_nothing() {
        // A key among many pointer motions queued at once (a busy moment): sent as push
        // says, every event arrives, once, in order.
        let (mut tx, mut rx) = (InputSender::default(), InputReceiver::default());
        let motion = |i: u32| Msg::PointerMotion {
            x: i as f32,
            y: 0.0,
        };
        let mut sent = vec![motion(0), key(1)];
        sent.extend((2..40).map(motion));
        sent.push(key(2));
        let mut got = vec![];
        for m in &sent {
            if tx.push(m) {
                got.extend(rx.accept(&tx.datagram(1200).unwrap()).unwrap());
            }
        }
        assert!(tx.unsent() > 0);
        got.extend(rx.accept(&tx.datagram(1200).unwrap()).unwrap());
        assert_eq!(got, sent);
        assert_eq!(rx.missed, 0);
    }

    #[test]
    fn input_datagrams_fit_and_count_gaps() {
        let mut tx = InputSender::default();
        for k in 0..40 {
            let _ = tx.push(&key(k));
        }
        // Only the newest REPEAT events are kept; a small datagram takes the newest that fit.
        let small = tx.datagram(5 + 2 * key(0).encode().len()).unwrap();
        let mut rx = InputReceiver::default();
        assert_eq!(rx.accept(&small).unwrap(), vec![key(38), key(39)]);
        assert_eq!(rx.missed, 38);
        assert!(tx.datagram(4).is_none());
    }

    fn roundtrip(m: Msg) {
        let b = m.encode();
        let n = Msg::frame_len(b[..4].try_into().unwrap()).unwrap();
        assert_eq!(n, b.len() - 4);
        assert_eq!(Msg::decode(&b[4..]).unwrap(), m);
    }

    #[test]
    fn messages_roundtrip() {
        roundtrip(Msg::Hello {
            version: VERSION,
            codecs: codec::HEVC | codec::H264,
            name: "mac".into(),
            features: feature::INPUT_DATAGRAMS,
            refresh_hz: 120,
        });
        roundtrip(Msg::Hello {
            version: VERSION,
            codecs: codec::HEVC,
            name: "mac".into(),
            features: feature::STRIP | feature::NOTIFY | feature::WINDOW_MANAGER,
            refresh_hz: 120,
        });
        roundtrip(Msg::Ping { client_us: 1 << 40 });
        roundtrip(Msg::WindowOpen { window: 1 << 33 });
        roundtrip(Msg::WindowClose { stream: 3 });
        roundtrip(Msg::WindowPointer {
            stream: 4,
            x: 12.5,
            y: 1300.0,
        });
        roundtrip(Msg::WindowStream {
            stream: 2,
            window: 41,
            open: false,
            reason: "the window closed".into(),
        });
        roundtrip(Msg::KeyframeRequest {
            loss: true,
            stream: 1,
        });
        roundtrip(Msg::Config {
            bitrate_kbps: 20_000,
            max_fps: 60,
        });
        roundtrip(Msg::ClientStats(ClientStats {
            frames: 1,
            lost: 2,
            latency_us: 3,
            decode_us: 4,
        }));
        roundtrip(Msg::Welcome {
            version: VERSION,
            width: 5120,
            height: 1440,
            name: "DP-1".into(),
            features: feature::STRIP,
            mac: [2, 0, 0, 0xab, 0xcd, 0xef],
        });
        roundtrip(Msg::Pong {
            client_us: 5,
            server_us: 6,
        });
        roundtrip(Msg::StreamStart {
            stream: 0,
            codec: codec::HEVC,
            width: 5120,
            height: 1440,
            source: [0, 0, 5120, 1440],
            from_frame: 7,
        });
        roundtrip(Msg::Viewport {
            source: [100, 0, 1920, 1440],
            width: 1600,
            height: 1200,
        });
        roundtrip(Msg::ServerStats(ServerStats {
            frames: 60,
            bytes: 1 << 20,
            capture_us: 900,
            encode_us: 2500,
            keyframes: 1,
            rate_kbps: 10_000,
            target_kbps: 6_000,
            tile_bytes: 123,
            display_off: 1,
        }));
        roundtrip(Msg::Error {
            message: "busy".into(),
        });
        roundtrip(Msg::PointerMotion { x: 10.5, y: -1.0 });
        roundtrip(Msg::Button {
            code: button::LEFT,
            down: true,
        });
        roundtrip(Msg::Scroll {
            axis: 0,
            value: -15.0,
            discrete: -1,
        });
        roundtrip(Msg::Key {
            keysym: 0x61,
            evdev: 30,
            down: false,
        });
        roundtrip(Msg::StripDrag {
            gesture: 3,
            end: true,
            total: -1234.5,
        });
        roundtrip(Msg::CursorShape {
            serial: 7,
            hot_x: 1,
            hot_y: 2,
            width: 2,
            height: 1,
            rgba: vec![1, 2, 3, 4, 5, 6, 7, 8],
        });
        roundtrip(Msg::CursorPosition {
            x: 1.0,
            y: 2.0,
            serial: 0,
        });
        roundtrip(Msg::NiriRequest(r#"{"Action":{"CenterColumn":{}}}"#.into()));
        roundtrip(Msg::NiriReply(r#"{"Ok":"Handled"}"#.into()));
        roundtrip(Msg::NiriEvent("x".repeat(100_000)));
        roundtrip(Msg::Clipboard {
            mime: "text/plain;charset=utf-8".into(),
            data: b"hello".to_vec(),
        });
        roundtrip(Msg::Pair {
            data: vec![1, 2, 3],
        });
        roundtrip(Msg::Notification {
            app: "foot".into(),
            summary: "build done".into(),
            body: "all green ✓".into(),
            urgency: 2,
            window: 42,
            icon: vec![0x89, b'P', b'N', b'G'],
        });
        roundtrip(Msg::TileCopy {
            frame: 9,
            src: [0, 21, 640, 400],
            dst_y: 0,
            keep: vec![1, 2, 30],
        });
        roundtrip(Msg::TileStash {
            frame: 4,
            save: 3,
            load: 1 << 40,
            hold: true,
        });
        roundtrip(Msg::TileSettle {
            frame: 5,
            keep: vec![0, 7],
        });
        roundtrip(Msg::Tiles {
            frame: 7,
            raw_len: 9,
            data: vec![1, 2, 3],
        });
    }

    #[test]
    fn bad_messages() {
        assert!(Msg::decode(&[200]).is_err());
        assert!(Msg::decode(&[2, 1, 2]).is_err()); // a Ping cut short
        assert!(Msg::frame_len([0, 0, 0, 0]).is_err());
        assert!(Msg::frame_len(u32::MAX.to_le_bytes()).is_err());
    }

    fn frame(id: u32, key: bool, len: usize) -> (Fragment, Vec<u8>) {
        let head = Fragment {
            flags: if key { KEYFRAME } else { 0 },
            frame: id,
            capture_us: 1000 + id as u64,
            ..Default::default()
        };
        (
            head,
            (0..len).map(|i| (i * 7 + id as usize) as u8).collect(),
        )
    }

    /// Push datagrams, then poll everything out.
    fn feed(r: &mut Reassembler, parts: &[Vec<u8>], now: u64) -> Vec<Assembled> {
        for p in parts {
            r.push(p, now).unwrap();
        }
        drain(r, now)
    }

    fn drain(r: &mut Reassembler, now: u64) -> Vec<Assembled> {
        let mut out = vec![];
        loop {
            match r.poll(now, WAIT) {
                Assembled::Pending => return out,
                a => out.push(a),
            }
        }
    }

    const WAIT: u64 = 100_000;

    fn ids(a: &[Assembled]) -> Vec<Option<u32>> {
        a.iter()
            .map(|a| match a {
                Assembled::Frame(f) => Some(f.head.frame),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn fragments_reassemble_out_of_order() {
        let (head, data) = frame(0, true, 5000);
        let mut parts = fragments(head, &data, 1200);
        assert_eq!(parts.len(), 5000usize.div_ceil(1200 - Fragment::LEN));
        assert!(parts.iter().all(|p| p.len() <= 1200));
        parts.reverse();
        let mut r = Reassembler::default();
        let last = parts.pop().unwrap();
        assert!(feed(&mut r, &parts, 0).is_empty());
        match feed(&mut r, std::slice::from_ref(&last), 0).pop() {
            Some(Assembled::Frame(f)) => {
                assert_eq!(f.data, data);
                assert!(f.head.keyframe());
                assert_eq!(f.head.capture_us, 1000);
            }
            other => panic!("{other:?}"),
        }
        // A duplicate of a delivered frame's fragment is ignored.
        assert!(feed(&mut r, &[last], 0).is_empty());
    }

    #[test]
    fn empty_frame_is_one_fragment() {
        let (head, _) = frame(0, true, 0);
        let parts = fragments(head, &[], 1200);
        assert_eq!(parts.len(), 1);
        let mut r = Reassembler::default();
        assert!(matches!(&feed(&mut r, &parts, 0)[..], [Assembled::Frame(f)] if f.data.is_empty()));
    }

    fn parts(id: u32, key: bool) -> Vec<Vec<u8>> {
        let (head, data) = frame(id, key, 3000);
        fragments(head, &data, 1000)
    }

    #[test]
    fn nothing_before_the_first_keyframe() {
        let mut r = Reassembler::default();
        assert!(feed(&mut r, &parts(7, false), 0).is_empty());
        assert_eq!(ids(&feed(&mut r, &parts(8, true), 0)), [Some(8)]);
        assert_eq!(ids(&feed(&mut r, &parts(9, false), 0)), [Some(9)]);
    }

    #[test]
    fn a_later_frame_waits_for_an_earlier_one() {
        let mut r = Reassembler::default();
        assert_eq!(ids(&feed(&mut r, &parts(0, true), 0)), [Some(0)]);
        let one = parts(1, false);
        assert!(feed(&mut r, &one[..2], 10).is_empty()); // 1 incomplete
        assert!(feed(&mut r, &parts(2, false), 20).is_empty()); // 2 waits
        assert_eq!(ids(&feed(&mut r, &one[2..], 30)), [Some(1), Some(2)]);
    }

    #[test]
    fn a_silent_gap_is_a_loss_until_a_keyframe() {
        let mut r = Reassembler::default();
        assert_eq!(ids(&feed(&mut r, &parts(0, true), 0)), [Some(0)]);
        let one = parts(1, false);
        assert!(feed(&mut r, &one[..1], 0).is_empty()); // its tail lost
        assert!(feed(&mut r, &parts(2, false), 1000).is_empty());
        assert!(drain(&mut r, 50_000).is_empty()); // not yet
        assert_eq!(drain(&mut r, 200_000), [Assembled::Lost]);
        assert!(r.broken());
        // Late fragments of 1 and further P-frames are dropped; the keyframe decodes.
        assert!(feed(&mut r, &one[1..], 210_000).is_empty());
        assert!(feed(&mut r, &parts(3, false), 220_000).is_empty());
        let got = feed(&mut r, &parts(4, true), 230_000);
        assert_eq!(ids(&got), [Some(4)], "{got:?}");
        assert!(!r.broken());
        assert_eq!(ids(&feed(&mut r, &parts(5, false), 240_000)), [Some(5)]);
        assert_eq!(r.in_flight(), 0);
    }

    #[test]
    fn a_lost_tail_with_nothing_after_it() {
        let mut r = Reassembler::default();
        assert_eq!(ids(&feed(&mut r, &parts(0, true), 0)), [Some(0)]);
        assert!(feed(&mut r, &parts(1, false)[..1], 1000).is_empty());
        assert!(drain(&mut r, 50_000).is_empty());
        assert_eq!(drain(&mut r, 200_000), [Assembled::Lost]);
    }

    #[test]
    fn a_reliable_keyframe_overtaken_by_datagrams() {
        let mut r = Reassembler::default();
        // Keyframe 0 still on its stream while P-frames 1 and 2 arrive.
        assert!(feed(&mut r, &parts(1, false), 0).is_empty());
        assert!(feed(&mut r, &parts(2, false), 10).is_empty());
        let (head, data) = frame(0, true, 50_000);
        r.push_frame(Frame { head, data }, 40_000);
        assert_eq!(ids(&drain(&mut r, 40_000)), [Some(0), Some(1), Some(2)]);
        // A datagram copy of a frame already delivered is ignored.
        assert!(feed(&mut r, &parts(2, false), 50_000).is_empty());
    }

    #[test]
    fn a_reliable_frame_is_never_given_up_on() {
        let mut r = Reassembler::default();
        assert_eq!(ids(&feed(&mut r, &parts(0, true), 0)), [Some(0)]);
        r.coming(1); // a big frame, slow on its stream
        assert!(feed(&mut r, &parts(2, false), 1000).is_empty());
        assert!(drain(&mut r, 10_000_000).is_empty()); // ten seconds later: still waiting
        let (head, data) = frame(1, false, 10);
        r.push_frame(Frame { head, data }, 10_000_000);
        assert_eq!(ids(&drain(&mut r, 10_000_000)), [Some(1), Some(2)]);
    }

    fn nacked(n: &[crate::repair::Nack]) -> Vec<(u32, Vec<u16>)> {
        n.iter().map(|n| (n.frame, n.indices.clone())).collect()
    }

    #[test]
    fn a_gap_is_asked_for_and_filled() {
        let mut r = Reassembler::default();
        assert_eq!(ids(&feed(&mut r, &parts(0, true), 0)), [Some(0)]);
        let one = parts(1, false); // 4 fragments
        assert_eq!(one.len(), 4);
        // 1 lost: nothing to ask while 0 is the newest; asked once 2 shows it missing.
        feed(&mut r, &one[..1], 0);
        assert!(r.nacks(1000, 30_000).is_empty());
        feed(&mut r, &one[2..3], 1000);
        assert_eq!(nacked(&r.nacks(1000, 30_000)), [(1, vec![1])]);
        // Not again before a round trip; the tail (3) once silent for TAIL_US.
        assert!(r.nacks(5000, 30_000).is_empty());
        assert_eq!(nacked(&r.nacks(30_000, 30_000)), [(1, vec![3])]);
        assert_eq!(nacked(&r.nacks(60_000, 30_000)), [(1, vec![1])]);
        // Frame 3 arrives, 2 never did: 2 is asked for whole.
        feed(&mut r, &parts(3, false), 61_000);
        assert_eq!(nacked(&r.nacks(61_000, 30_000)), [(2, vec![])]);
        // The resends come: everything decodes, nothing lost.
        let got = feed(&mut r, &[one[1].clone(), one[3].clone()], 62_000);
        assert_eq!(ids(&got), [Some(1)]);
        assert_eq!(
            ids(&feed(&mut r, &parts(2, false), 63_000)),
            [Some(2), Some(3)]
        );
        assert_eq!(r.repair.asked, 2);
        assert_eq!(r.repair.asked_whole, 1);
        assert_eq!(r.repair.resent, 2 + 4);
        assert!(r.nacks(200_000, 30_000).is_empty());
    }

    #[test]
    fn parity_rebuilds_one_lost_fragment_per_group() {
        let mut r = Reassembler::default();
        assert_eq!(ids(&feed(&mut r, &parts(0, true), 0)), [Some(0)]);
        let (head, data) = frame(1, false, 9000);
        let ds = crate::repair::fragments(head, &data, 1000, 4);
        // 10 fragments and 3 parities: lose one fragment of each group.
        assert_eq!(ds.len(), 13);
        let kept: Vec<Vec<u8>> = ds
            .iter()
            .enumerate()
            .filter(|(i, _)| ![1, 7, 11].contains(i))
            .map(|(_, d)| d.clone())
            .collect();
        match &feed(&mut r, &kept, 10)[..] {
            [Assembled::Frame(f)] => assert_eq!(f.data, data),
            other => panic!("{other:?}"),
        }
        assert_eq!(r.repair.rebuilt, 3);
        // Two lost in a group: asked for once the group's parity can't rebuild them.
        let (head, data) = frame(2, false, 9000);
        let ds = crate::repair::fragments(head, &data, 1000, 4);
        let kept: Vec<Vec<u8>> = ds
            .iter()
            .enumerate()
            .filter(|(i, _)| ![0, 2].contains(i))
            .map(|(_, d)| d.clone())
            .collect();
        feed(&mut r, &kept[..2], 20); // 1 and 3: the group isn't over
        assert!(r.nacks(20, 30_000).is_empty());
        feed(&mut r, &kept[2..3], 21); // its parity
        assert_eq!(nacked(&r.nacks(21, 30_000)), [(2, vec![0, 2])]);
        feed(&mut r, &kept[3..], 22);
        assert_eq!(ids(&feed(&mut r, &[ds[0].clone()], 30)), [Some(2)]);
    }

    #[test]
    fn frame_ids_wrap() {
        assert!(newer(0, u32::MAX));
        assert!(!newer(u32::MAX, 0));
        let mut r = Reassembler::default();
        for id in [u32::MAX - 1, u32::MAX, 0, 1] {
            let (head, data) = frame(id, id == u32::MAX - 1, 10);
            let p = fragments(head, &data, 1200);
            assert_eq!(ids(&feed(&mut r, &p, 0)), [Some(id)], "{id}");
        }
    }

    #[test]
    fn clock_offset_from_the_fastest_ping() {
        let mut c = ClockSync::default();
        // Server 1000 µs ahead; a slow sample skewed by queueing on the way back.
        c.sample(0, 1000 + 500, 1000);
        c.sample(10_000, 11_000 + 100, 10_200);
        assert_eq!(c.rtt_us(), Some(200));
        assert_eq!(c.offset(), Some(1000));
    }
}
