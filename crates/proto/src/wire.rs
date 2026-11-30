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
    // Reserved: 4 viewport (phase 4), 5 lossless tiles (phase 5), 6 window-manager events.
}

impl StreamKind {
    pub fn from_u8(b: u8) -> Option<Self> {
        Some(match b {
            1 => StreamKind::Control,
            2 => StreamKind::Input,
            3 => StreamKind::Cursor,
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
    // Reserved: 1 FEC parity (phase 6).
}

/// Fragment flags.
pub const KEYFRAME: u8 = 1;
/// The same picture as the frame before, encoded again to sharpen it (the screen went still);
/// its capture time is the original's, so it says nothing about latency.
pub const REFINE: u8 = 2;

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

/// What the reassembler made of a datagram.
#[derive(Debug, PartialEq, Eq)]
pub enum Assembled {
    /// Nothing complete yet.
    Pending,
    /// The next frame to decode.
    Frame(Frame),
    /// A frame was lost (a later one completed first): drop everything until a keyframe and
    /// ask for one.
    Lost,
}

struct Partial {
    head: Fragment,
    parts: Vec<Option<Vec<u8>>>,
    have: usize,
    /// When its latest fragment came (receiver's clock).
    seen_us: u64,
}

/// Puts frames back together from fragments, for one stream, and decides what is decodable:
/// frames in order, or a keyframe after a loss. A frame counts as lost as soon as a later
/// frame completes before it (datagrams over one path rarely reorder), or when no fragment of
/// it has come for a while ([`Reassembler::expire`]: a lost tail with nothing after it).
#[derive(Default)]
pub struct Reassembler {
    partial: Vec<Partial>,
    /// The last frame handed out.
    last: Option<u32>,
    /// After a loss: only a keyframe is decodable.
    broken: bool,
}

impl Reassembler {
    /// One datagram, arriving at `now_us`.
    pub fn push(&mut self, d: &[u8], now_us: u64) -> Result<Assembled, Error> {
        let (head, payload) = Fragment::read(d)?;
        if self.last.is_some_and(|l| !newer(head.frame, l)) {
            return Ok(Assembled::Pending); // a straggler from a frame already done or dropped
        }
        let i = match self.partial.iter().position(|p| p.head.frame == head.frame) {
            Some(i) => i,
            None => {
                self.partial.push(Partial {
                    head,
                    parts: vec![None; head.count as usize],
                    have: 0,
                    seen_us: now_us,
                });
                self.partial.len() - 1
            }
        };
        let p = &mut self.partial[i];
        p.seen_us = now_us;
        if p.head.count != head.count {
            return err("fragment count changed within a frame");
        }
        let slot = &mut p.parts[head.index as usize];
        if slot.is_none() {
            *slot = Some(payload.to_vec());
            p.have += 1;
        }
        if p.have < p.parts.len() {
            return Ok(Assembled::Pending);
        }
        let p = self.partial.swap_remove(i);
        let id = p.head.frame;
        // Everything older than this one is never going to be decodable now.
        self.partial.retain(|q| newer(q.head.frame, id));
        // The very first frame must be a keyframe too: nothing before it was decoded.
        let in_order = self.last.is_some_and(|l| id == l.wrapping_add(1));
        let keyframe = p.head.keyframe();
        let usable = keyframe || (in_order && !self.broken);
        self.last = Some(id);
        if !usable {
            let first = !self.broken;
            self.broken = true;
            return Ok(if first {
                Assembled::Lost
            } else {
                Assembled::Pending
            });
        }
        self.broken = false;
        let mut data = Vec::with_capacity(p.parts.iter().flatten().map(Vec::len).sum());
        for part in p.parts.into_iter().flatten() {
            data.extend_from_slice(&part);
        }
        Ok(Assembled::Frame(Frame { head: p.head, data }))
    }

    /// Give up on frames that got no fragment for `idle_us`: Lost if that breaks the stream
    /// (the first loss since the last keyframe), else Pending.
    pub fn expire(&mut self, now_us: u64, idle_us: u64) -> Assembled {
        let before = self.partial.len();
        let mut newest = None;
        self.partial.retain(|p| {
            let keep = now_us.saturating_sub(p.seen_us) < idle_us;
            if !keep && newest.is_none_or(|n| newer(p.head.frame, n)) {
                newest = Some(p.head.frame);
            }
            keep
        });
        if self.partial.len() == before {
            return Assembled::Pending;
        }
        // Later fragments of what was dropped are stragglers from now on.
        if let Some(n) = newest
            && self.last.is_none_or(|l| newer(n, l))
        {
            self.last = Some(n);
        }
        let first = !self.broken;
        self.broken = true;
        if first {
            Assembled::Lost
        } else {
            Assembled::Pending
        }
    }

    /// Waiting for a keyframe.
    pub fn broken(&self) -> bool {
        self.broken || self.last.is_none()
    }

    /// Frames being assembled (for stats).
    pub fn in_flight(&self) -> usize {
        self.partial.len()
    }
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
    },
    /// For RTT and the clock offset: the server answers at once with a Pong.
    Ping {
        client_us: u64,
    },
    /// The next frame should be a keyframe (after a loss, or a decoder reset).
    KeyframeRequest,
    /// Change the encoding: 0 leaves a field as it is.
    Config {
        bitrate_kbps: u32,
        max_fps: u16,
    },
    ClientStats(ClientStats),

    // Control, server to client.
    /// The answer to Hello. `width` × `height` is the desktop (the captured output).
    Welcome {
        version: u16,
        width: u32,
        height: u32,
        name: String,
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
    },
    ServerStats(ServerStats),
    /// Something went wrong; the connection closes after it.
    Error {
        message: String,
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

impl Msg {
    fn kind(&self) -> u8 {
        match self {
            Msg::Hello { .. } => 1,
            Msg::Ping { .. } => 2,
            Msg::KeyframeRequest => 3,
            Msg::Config { .. } => 4,
            Msg::ClientStats(_) => 5,
            // 6..=31 reserved for control from the client (6: Viewport, phase 4).
            Msg::Welcome { .. } => 32,
            Msg::Pong { .. } => 33,
            Msg::StreamStart { .. } => 34,
            Msg::ServerStats(_) => 35,
            Msg::Error { .. } => 36,
            Msg::PointerMotion { .. } => 64,
            Msg::Button { .. } => 65,
            Msg::Scroll { .. } => 66,
            Msg::Key { .. } => 67,
            Msg::CursorShape { .. } => 96,
            Msg::CursorPosition { .. } => 97,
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
            } => {
                put16(&mut w, *version);
                w.push(*codecs);
                put_str(&mut w, name);
            }
            Msg::Ping { client_us } => put64(&mut w, *client_us),
            Msg::KeyframeRequest => {}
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
            } => {
                put16(&mut w, *version);
                put32(&mut w, *width);
                put32(&mut w, *height);
                put_str(&mut w, name);
            }
            Msg::Pong {
                client_us,
                server_us,
            } => {
                put64(&mut w, *client_us);
                put64(&mut w, *server_us);
            }
            Msg::StreamStart {
                stream,
                codec,
                width,
                height,
                source,
            } => {
                put16(&mut w, *stream);
                w.push(*codec);
                put32(&mut w, *width);
                put32(&mut w, *height);
                for v in source {
                    put32(&mut w, *v);
                }
            }
            Msg::ServerStats(s) => {
                for v in [
                    s.frames,
                    s.bytes,
                    s.capture_us,
                    s.encode_us,
                    s.keyframes,
                    s.rate_kbps,
                ] {
                    put32(&mut w, v);
                }
            }
            Msg::Error { message } => put_str(&mut w, message),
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
            1 => Msg::Hello {
                version: r.u16()?,
                codecs: r.u8()?,
                name: r.str()?,
            },
            2 => Msg::Ping {
                client_us: r.u64()?,
            },
            3 => Msg::KeyframeRequest,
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
            32 => Msg::Welcome {
                version: r.u16()?,
                width: r.u32()?,
                height: r.u32()?,
                name: r.str()?,
            },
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
            },
            35 => Msg::ServerStats(ServerStats {
                frames: r.u32()?,
                bytes: r.u32()?,
                capture_us: r.u32()?,
                encode_us: r.u32()?,
                keyframes: r.u32()?,
                rate_kbps: r.u32()?,
            }),
            36 => Msg::Error { message: r.str()? },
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
        });
        roundtrip(Msg::Ping { client_us: 1 << 40 });
        roundtrip(Msg::KeyframeRequest);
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
        });
        roundtrip(Msg::ServerStats(ServerStats {
            frames: 60,
            bytes: 1 << 20,
            capture_us: 900,
            encode_us: 2500,
            keyframes: 1,
            rate_kbps: 10_000,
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

    #[test]
    fn fragments_reassemble_out_of_order() {
        let (head, data) = frame(0, true, 5000);
        let mut parts = fragments(head, &data, 1200);
        assert_eq!(parts.len(), 5000usize.div_ceil(1200 - Fragment::LEN));
        assert!(parts.iter().all(|p| p.len() <= 1200));
        parts.reverse();
        let mut r = Reassembler::default();
        let last = parts.pop().unwrap();
        for p in &parts {
            assert_eq!(r.push(p, 0).unwrap(), Assembled::Pending);
        }
        match r.push(&last, 0).unwrap() {
            Assembled::Frame(f) => {
                assert_eq!(f.data, data);
                assert!(f.head.keyframe());
                assert_eq!(f.head.capture_us, 1000);
            }
            other => panic!("{other:?}"),
        }
        // A duplicate of a delivered frame's fragment is ignored.
        assert_eq!(r.push(&last, 0).unwrap(), Assembled::Pending);
    }

    #[test]
    fn empty_frame_is_one_fragment() {
        let (head, _) = frame(0, true, 0);
        let parts = fragments(head, &[], 1200);
        assert_eq!(parts.len(), 1);
        let mut r = Reassembler::default();
        assert!(matches!(r.push(&parts[0], 0).unwrap(), Assembled::Frame(f) if f.data.is_empty()));
    }

    #[test]
    fn loss_waits_for_a_keyframe() {
        let mut r = Reassembler::default();
        let send = |r: &mut Reassembler, id, key, skip_last: bool| {
            let (head, data) = frame(id, key, 3000);
            let parts = fragments(head, &data, 1000);
            let n = parts.len() - skip_last as usize;
            let mut out = Assembled::Pending;
            for p in &parts[..n] {
                out = r.push(p, 0).unwrap();
            }
            out
        };
        // A first frame that is not a keyframe can't be decoded.
        assert_eq!(send(&mut r, 7, false, false), Assembled::Lost);
        let mut r = Reassembler::default();
        assert!(matches!(send(&mut r, 0, true, false), Assembled::Frame(_)));
        assert!(matches!(send(&mut r, 1, false, false), Assembled::Frame(_)));
        assert_eq!(send(&mut r, 2, false, true), Assembled::Pending); // its last part lost
        assert_eq!(send(&mut r, 3, false, false), Assembled::Lost);
        assert_eq!(send(&mut r, 4, false, false), Assembled::Pending);
        assert!(matches!(send(&mut r, 5, true, false), Assembled::Frame(_)));
        assert!(matches!(send(&mut r, 6, false, false), Assembled::Frame(_)));
        assert_eq!(r.in_flight(), 0);
    }

    #[test]
    fn a_lost_tail_expires() {
        let mut r = Reassembler::default();
        let (head, data) = frame(0, true, 3000);
        let parts = fragments(head, &data, 1000);
        assert!(matches!(
            parts.iter().map(|p| r.push(p, 0).unwrap()).last(),
            Some(Assembled::Frame(_))
        ));
        let (head, data) = frame(1, false, 3000);
        let parts = fragments(head, &data, 1000);
        assert_eq!(r.push(&parts[0], 1000).unwrap(), Assembled::Pending);
        assert_eq!(r.expire(50_000, 100_000), Assembled::Pending); // still coming
        assert_eq!(r.expire(200_000, 100_000), Assembled::Lost);
        assert!(r.broken());
        // Its other fragments, late, are ignored; the next keyframe decodes.
        assert_eq!(r.push(&parts[1], 210_000).unwrap(), Assembled::Pending);
        let (head, data) = frame(2, true, 10);
        let p = fragments(head, &data, 1000);
        assert!(matches!(
            r.push(&p[0], 220_000).unwrap(),
            Assembled::Frame(_)
        ));
        assert!(!r.broken());
    }

    #[test]
    fn frame_ids_wrap() {
        assert!(newer(0, u32::MAX));
        assert!(!newer(u32::MAX, 0));
        let mut r = Reassembler::default();
        for id in [u32::MAX - 1, u32::MAX, 0, 1] {
            let (head, data) = frame(id, id == u32::MAX - 1, 10);
            let p = fragments(head, &data, 1200);
            assert!(
                matches!(r.push(&p[0], 0).unwrap(), Assembled::Frame(_)),
                "{id}"
            );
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
