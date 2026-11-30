//! The VNC side: RFB 3.8 to wayvnc, no password (wayvnc listens on the desktop's localhost
//! only; the client reaches it through an ssh tunnel). Only what wayvnc needs: ZRLE, Raw and
//! CopyRect as fallbacks, and DesktopSize.
//!
//! A reader thread owns the socket's read half and the framebuffer, decodes each update into
//! it, and hands the window just the changed rectangles' pixels: the window uploads only those
//! to its texture, and zoom and pan stay a GPU transform.

use std::fmt;
use std::io::{self, BufReader, Read, Write};
use std::net::{Ipv4Addr, TcpStream};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use crate::stats::Stats;
use crate::zrle::{Area, Framebuffer, Zrle};

#[derive(Debug)]
pub struct Error(String);

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        if e.kind() == io::ErrorKind::UnexpectedEof {
            err("the desktop closed the connection")
        } else {
            Error(e.to_string())
        }
    }
}

pub type Result<T> = std::result::Result<T, Error>;

pub fn err(s: impl Into<String>) -> Error {
    Error(s.into())
}

/// What the window has to apply to its texture, in order.
pub enum Update {
    /// The desktop changed size: a new, black texture.
    Resize { width: usize, height: usize },
    /// New pixels for `area`, rows packed, BGRA.
    Pixels { area: Area, data: Vec<u8> },
}

/// Updates decoded but not yet on screen. The reader pushes, the window takes them all.
pub type Pending = Arc<Mutex<Vec<Update>>>;

/// Messages to the desktop, from any thread.
pub struct Sender {
    stream: Mutex<TcpStream>,
    /// The desktop's size, width << 16 | height: pointer positions are clamped to it.
    size: AtomicU32,
    /// GLIDECAST_DRY=1: watch only, nothing typed or clicked there (for trying glidecast
    /// against a desktop someone is using); keys are logged to stderr instead.
    dry: bool,
}

impl Sender {
    fn send(&self, bytes: &[u8]) {
        // A write that fails means the connection is gone: the reader sees it and says so.
        let _ = self.stream.lock().unwrap().write_all(bytes);
    }

    fn size(&self) -> (u16, u16) {
        let s = self.size.load(Ordering::Relaxed);
        ((s >> 16) as u16, s as u16)
    }

    pub fn request_update(&self, incremental: bool) {
        let (w, h) = self.size();
        let mut m = vec![3, incremental as u8, 0, 0, 0, 0];
        m.extend_from_slice(&w.to_be_bytes());
        m.extend_from_slice(&h.to_be_bytes());
        self.send(&m);
    }

    /// The pointer at desktop pixel (x, y) with `buttons` held (bit 0 left, 1 middle, 2 right,
    /// 3-6 the wheel's up, down, left, right).
    pub fn pointer(&self, x: f64, y: f64, buttons: u8) {
        if self.dry {
            return;
        }
        let (w, h) = self.size();
        let clamp = |v: f64, max: u16| (v.max(0.0) as u16).min(max.saturating_sub(1));
        let mut m = vec![5, buttons];
        m.extend_from_slice(&clamp(x, w).to_be_bytes());
        m.extend_from_slice(&clamp(y, h).to_be_bytes());
        self.send(&m);
    }

    pub fn key(&self, keysym: u32, down: bool) {
        if self.dry {
            eprintln!("key {keysym:x} {}", if down { "down" } else { "up" });
            return;
        }
        let mut m = vec![4, down as u8, 0, 0];
        m.extend_from_slice(&keysym.to_be_bytes());
        self.send(&m);
    }
}

/// A connected, set-up session, before its reader thread starts.
pub struct Connection {
    pub sender: Arc<Sender>,
    pub width: usize,
    pub height: usize,
    input: BufReader<TcpStream>,
}

/// Connect to localhost:`port` and do the handshake: security None, our pixel format, our
/// encodings.
pub fn connect(port: u16, dry: bool) -> Result<Connection> {
    let stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
        .map_err(|e| err(format!("connect to localhost:{port}: {e}")))?;
    stream.set_nodelay(true)?;
    let mut input = BufReader::with_capacity(1 << 16, stream.try_clone()?);
    let mut out = stream.try_clone()?;
    let r = &mut input;

    if !bytes(r, 12)?.starts_with(b"RFB 003.") {
        return Err(err("not a VNC server"));
    }
    out.write_all(b"RFB 003.008\n")?;
    let n = u8(r)? as usize;
    if n == 0 {
        return Err(err(format!("server refused: {}", reason(r)?)));
    }
    let types = bytes(r, n)?;
    if !types.contains(&1) {
        return Err(err(format!(
            "the server wants a password (security types {types:?})"
        )));
    }
    out.write_all(&[1])?;
    if u32(r)? != 0 {
        return Err(err(format!("security handshake failed: {}", reason(r)?)));
    }
    out.write_all(&[1])?; // ClientInit: shared, so a second client doesn't disconnect the first
    let width = u16(r)? as usize;
    let height = u16(r)? as usize;
    bytes(r, 16)?; // the server's pixel format; we set ours below
    let name_len = u32(r)? as usize;
    bytes(r, name_len)?;

    // 32 bpp, depth 24, little endian, red at 16: B, G, R, X in memory, the texture's format.
    out.write_all(&[
        0, 0, 0, 0, 32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0,
    ])?;
    let encodings: [i32; 4] = [16, 1, 0, -223]; // ZRLE, CopyRect, Raw, DesktopSize
    let mut m = vec![2, 0];
    m.extend_from_slice(&(encodings.len() as u16).to_be_bytes());
    for e in encodings {
        m.extend_from_slice(&e.to_be_bytes());
    }
    out.write_all(&m)?;

    let sender = Arc::new(Sender {
        stream: Mutex::new(out),
        size: AtomicU32::new(pack(width, height)),
        dry,
    });
    Ok(Connection {
        sender,
        width,
        height,
        input,
    })
}

fn pack(w: usize, h: usize) -> u32 {
    (w as u32) << 16 | h as u32
}

impl Connection {
    /// Read updates on a thread of their own until the connection ends. `wake` is called when
    /// `pending` goes from empty to not (one wake per batch the window hasn't taken yet);
    /// `closed` once, with why.
    pub fn start(
        self,
        pending: Pending,
        stats: Arc<Mutex<Stats>>,
        wake: impl Fn() + Send + 'static,
        closed: impl FnOnce(String) + Send + 'static,
    ) {
        let mut session = Session {
            fb: Framebuffer::new(self.width, self.height),
            zrle: Zrle::default(),
            sender: self.sender,
            input: self.input,
            stats,
        };
        thread::spawn(move || {
            session.sender.request_update(false);
            let why = loop {
                match session.message() {
                    Ok(updates) if updates.is_empty() => {}
                    Ok(updates) => {
                        let mut p = pending.lock().unwrap();
                        let was_empty = p.is_empty();
                        // A resize makes everything queued before it moot.
                        if let Some(i) = updates
                            .iter()
                            .rposition(|u| matches!(u, Update::Resize { .. }))
                        {
                            p.clear();
                            p.extend(updates.into_iter().skip(i));
                        } else {
                            p.extend(updates);
                        }
                        drop(p);
                        if was_empty {
                            wake();
                        }
                    }
                    Err(e) => break e.to_string(),
                }
            };
            closed(why);
        });
    }
}

struct Session {
    fb: Framebuffer,
    zrle: Zrle,
    sender: Arc<Sender>,
    input: BufReader<TcpStream>,
    stats: Arc<Mutex<Stats>>,
}

impl Session {
    /// One server message; the screen updates it carried.
    fn message(&mut self) -> Result<Vec<Update>> {
        let r = &mut self.input;
        match u8(r)? {
            0 => {
                let updates = self.update()?;
                self.sender.request_update(true);
                Ok(updates)
            }
            1 => {
                // SetColourMapEntries: never for true colour, but skip it if it comes.
                bytes(r, 3)?;
                let n = u16(r)? as usize;
                bytes(r, n * 6)?;
                Ok(vec![])
            }
            2 => Ok(vec![]), // Bell
            3 => {
                // ServerCutText: clipboard sharing is clipsync's job, not ours.
                bytes(r, 3)?;
                let n = u32(r)? as usize;
                bytes(r, n)?;
                Ok(vec![])
            }
            t => Err(err(format!("unexpected message {t}"))),
        }
    }

    fn update(&mut self) -> Result<Vec<Update>> {
        let r = &mut self.input;
        u8(r)?;
        let rects = u16(r)?;
        let mut out = Vec::with_capacity(rects as usize);
        // What came over the wire, for the stats: headers and encoded pixels.
        let mut bytes = 4 + 12 * rects as usize;
        for _ in 0..rects {
            let r = &mut self.input;
            let a = Area {
                x: u16(r)? as usize,
                y: u16(r)? as usize,
                w: u16(r)? as usize,
                h: u16(r)? as usize,
            };
            match u32(r)? as i32 {
                0 => {
                    self.fb.check(a)?;
                    let data = read(r, a.w * a.h * 4)?;
                    bytes += data.len();
                    self.fb.put_raw(a, &data);
                }
                1 => {
                    let (sx, sy) = (u16(r)? as usize, u16(r)? as usize);
                    self.fb.check(a)?;
                    self.fb.check(Area { x: sx, y: sy, ..a })?;
                    self.fb.copy(a, sx, sy);
                }
                16 => {
                    let n = u32(r)? as usize;
                    let data = read(r, n)?;
                    bytes += n;
                    self.zrle.decode(&data, a, &mut self.fb)?;
                }
                -223 => {
                    self.fb = Framebuffer::new(a.w, a.h);
                    self.sender.size.store(pack(a.w, a.h), Ordering::Relaxed);
                    out.push(Update::Resize {
                        width: a.w,
                        height: a.h,
                    });
                    continue;
                }
                e => return Err(err(format!("unexpected encoding {e}"))),
            }
            if a.w > 0 && a.h > 0 {
                out.push(Update::Pixels {
                    area: a,
                    data: self.fb.extract(a),
                });
            }
        }
        let mut st = self.stats.lock().unwrap();
        st.received(bytes);
        st.frame_in();
        drop(st);
        Ok(out)
    }
}

fn read(r: &mut impl Read, n: usize) -> Result<Vec<u8>> {
    bytes(r, n)
}

// Big-endian reads off the socket.

fn bytes(r: &mut impl Read, n: usize) -> Result<Vec<u8>> {
    let mut b = vec![0; n];
    r.read_exact(&mut b)?;
    Ok(b)
}

fn u8(r: &mut impl Read) -> Result<u8> {
    let mut b = [0; 1];
    r.read_exact(&mut b)?;
    Ok(b[0])
}

fn u16(r: &mut impl Read) -> Result<u16> {
    let mut b = [0; 2];
    r.read_exact(&mut b)?;
    Ok(u16::from_be_bytes(b))
}

fn u32(r: &mut impl Read) -> Result<u32> {
    let mut b = [0; 4];
    r.read_exact(&mut b)?;
    Ok(u32::from_be_bytes(b))
}

fn reason(r: &mut impl Read) -> Result<String> {
    let n = u32(r)? as usize;
    Ok(String::from_utf8_lossy(&bytes(r, n)?).into_owned())
}
