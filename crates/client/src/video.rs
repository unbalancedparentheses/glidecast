//! The video side: a glidecast server over QUIC (docs/protocol.md).
//!
//! A network thread (a small tokio runtime) owns the connection: it pings for the clock
//! offset, puts frames back together from datagrams, and writes input. A decode thread turns
//! frames into pictures and leaves only the newest in a slot for the window, which draws it
//! as soon as it is told: no queue between decode and the screen.

use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use glidecast_net::{self as net, Identity, KnownServers, Pin, quinn};
use glidecast_proto::wire::{
    self, Assembled, ClientStats, ClockSync, InputSender, Msg, Reassembler, StreamKind, button,
    feature,
};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use crate::decode::{self, Decoder, Picture};
use crate::stats::{Stats, now_us};
use glidecast_proto::tiles::Damage;

/// The newest decoded picture not yet drawn.
pub type Slot = Arc<Mutex<Option<Shown>>>;

/// A decoded picture and where its time went.
pub struct Shown {
    pub picture: Picture,
    /// When the compositor presented it (server clock); None for a refinement (an old capture
    /// encoded again).
    pub capture_us: Option<u64>,
    /// Capture to handed to QUIC, on the server.
    pub server_us: u32,
    /// When the whole frame had arrived, and when it was decoded (client clock).
    pub arrived_us: u64,
    pub decoded_us: u64,
    /// Its stream and frame id: which region of the desktop it shows ([`Regions`]).
    pub stream: u16,
    pub frame: u32,
    /// How much of a strip drag it shows (feature::STRIP), if it was drawn during one.
    pub strip: Option<wire::StripTag>,
}

/// Each single window's stream (feature::WINDOWS): its newest decoded picture, by stream id.
pub type WinSlots = Arc<Mutex<std::collections::HashMap<u16, Slot>>>;

/// What became of a single window's stream, for the window.
pub enum WinNews {
    /// niri window `window` is streamed as `stream` (its pictures in [`WinSlots`]).
    Opened { stream: u16, window: u64 },
    /// It ended (or never opened: `stream` 0), and why.
    Ended {
        stream: u16,
        window: u64,
        reason: String,
    },
}

/// What each stream's frames show, as the server announced (StreamStart): from which frame
/// id on, which desktop region. The newest last; a new session starts the list again.
pub type Regions = Arc<Mutex<Vec<(u16, u32, [u32; 4])>>>;

/// The desktop region a frame shows: the newest announcement for its stream at or before it.
pub fn region_of(regions: &Regions, stream: u16, frame: u32) -> Option<[u32; 4]> {
    let r = regions.lock().unwrap();
    r.iter()
        .rev()
        .filter(|(s, _, _)| *s == stream)
        .find(|(_, from, _)| frame.wrapping_sub(*from) < 1 << 31)
        .or_else(|| r.iter().rev().find(|(s, _, _)| *s == stream))
        .map(|(_, _, src)| *src)
}

/// Input to the desktop, from any thread.
pub struct Sender {
    tx: UnboundedSender<Msg>,
    dry: bool,
    /// The last pointer position (0: desktop pixels, else a window stream's picture pixels)
    /// and buttons sent: only changes go out.
    last: Mutex<(u16, f32, f32, u8)>,
    /// The desktop's size (width << 16 | height), updated on a reconnect.
    size: Arc<AtomicU32>,
    /// The server drags niri's strip (feature::STRIP), as of the last Welcome.
    strip: Arc<AtomicBool>,
    /// The server streams single windows (feature::WINDOWS) and takes the pointer onto
    /// them (feature::WINDOW_POINTER), as of the last Welcome: those feature bits.
    windows: Arc<AtomicU16>,
}

impl Sender {
    /// Whether single windows can be streamed ([`Sender::window_open`]).
    pub fn windows(&self) -> bool {
        self.windows.load(Ordering::Relaxed) & feature::WINDOWS != 0
    }

    /// Whether the pointer goes onto single windows as points of their pictures
    /// ([`Sender::window_pointer`]), the server finding where they are.
    pub fn window_pointer_ok(&self) -> bool {
        self.windows.load(Ordering::Relaxed) & feature::WINDOW_POINTER != 0
    }

    /// Stream niri window `window` on its own (answered by [`WinNews`]).
    pub fn window_open(&self, window: u64) {
        let _ = self.tx.send(Msg::WindowOpen { window });
    }

    pub fn window_close(&self, stream: u16) {
        let _ = self.tx.send(Msg::WindowClose { stream });
    }

    /// No main picture (only single windows are shown): a viewport of 0 × 0 pixels pauses it
    /// until the next viewport.
    pub fn main_off(&self) {
        let _ = self.tx.send(Msg::Viewport {
            source: [0; 4],
            width: 0,
            height: 0,
        });
    }

    fn send(&self, m: Msg) {
        if !self.dry {
            let _ = self.tx.send(m);
        }
    }

    /// The pointer at desktop pixel (x, y) with `buttons` held: bit 0 left, 1 middle,
    /// 2 right, 3-6 one wheel click up, down, left, right (as in VNC).
    pub fn pointer(&self, x: f64, y: f64, buttons: u8) {
        let s = self.size.load(Ordering::Relaxed);
        let (w, h) = ((s >> 16) as f64, (s & 0xFFFF) as f64);
        let (x, y) = (
            x.clamp(0.0, (w - 1.0).max(0.0)) as f32,
            y.clamp(0.0, (h - 1.0).max(0.0)) as f32,
        );
        let mut last = self.last.lock().unwrap();
        if (0, x, y) != (last.0, last.1, last.2) {
            self.send(Msg::PointerMotion { x, y });
        }
        self.buttons(last.3, buttons);
        *last = (0, x, y, buttons);
    }

    /// The pointer at pixel (x, y) of window stream `stream`'s picture, with `buttons` held
    /// (as [`Sender::pointer`]); the server puts it on that point of the window wherever niri
    /// shows it (feature::WINDOW_POINTER).
    pub fn window_pointer(&self, stream: u16, x: f64, y: f64, buttons: u8) {
        let (x, y) = (x.max(0.0) as f32, y.max(0.0) as f32);
        let mut last = self.last.lock().unwrap();
        if (stream, x, y) != (last.0, last.1, last.2) {
            self.send(Msg::WindowPointer { stream, x, y });
        }
        self.buttons(last.3, buttons);
        *last = (stream, x, y, buttons);
    }

    /// Buttons and wheel clicks from what was held (`was`) to `buttons`.
    fn buttons(&self, was: u8, buttons: u8) {
        let pressed = buttons & !was;
        let released = was & !buttons;
        for (bit, code) in [(1, button::LEFT), (2, button::MIDDLE), (4, button::RIGHT)] {
            if pressed & bit != 0 {
                self.send(Msg::Button { code, down: true });
            }
            if released & bit != 0 {
                self.send(Msg::Button { code, down: false });
            }
        }
        for (bit, axis, dir) in [(8, 0, -1), (16, 0, 1), (32, 1, -1), (64, 1, 1)] {
            if pressed & bit != 0 {
                self.send(Msg::Scroll {
                    axis,
                    value: 15.0 * dir as f32,
                    discrete: dir,
                });
            }
        }
    }

    /// Show me `source` (desktop pixels: x, y, w, h) at `width` × `height` pixels.
    pub fn viewport(&self, source: [u32; 4], width: u32, height: u32) {
        let _ = self.tx.send(Msg::Viewport {
            source,
            width,
            height,
        });
    }

    /// A request to niri (JSON), through the server.
    pub fn niri(&self, json: String) {
        let _ = self.tx.send(Msg::NiriRequest(json));
    }

    /// Whether sideways swipes can drag niri's strip ([`Sender::strip_drag`]).
    pub fn strip(&self) -> bool {
        self.strip.load(Ordering::Relaxed)
    }

    /// Drag niri's strip: `total` desktop pixels so far in drag `gesture`; `end` lets go.
    pub fn strip_drag(&self, gesture: u8, end: bool, total: f64) {
        self.send(Msg::StripDrag {
            gesture,
            end,
            total: total as f32,
        });
    }

    pub fn key(&self, keysym: u32, down: bool) {
        if self.dry {
            eprintln!("key {keysym:x} {}", if down { "down" } else { "up" });
            return;
        }
        self.send(Msg::Key {
            keysym,
            evdev: 0,
            down,
        });
    }
}

/// The connection's state, for the window: up, or down and being retried (why it went down).
pub enum Link {
    Up,
    Down(String),
}

pub struct Connection {
    pub sender: Arc<Sender>,
    pub width: usize,
    pub height: usize,
    pub slot: Slot,
    pub stats: Arc<Mutex<Stats>>,
    pub clock: Arc<Mutex<ClockSync>>,
    /// niri goes through the server (its events come to `on_niri`), not over ssh.
    pub wm: bool,
    pub regions: Regions,
    /// The newest overview picture not yet drawn (stream 1: the whole desktop, small, while
    /// the main stream shows part of it).
    pub overview: Slot,
    /// Lossless tiles, when the server sends them (tiles.rs).
    pub lossless: crate::tiles::Shared,
    /// Typing prediction, fed each main frame's damage (predict.rs).
    pub predict: crate::predict::Shared,
    /// Single windows' pictures, by stream.
    pub wins: WinSlots,
}

/// Connect to the server at `addr` (host:port), trusting `fingerprint` or what
/// `known_servers` says (else the first one seen, remembered). Returns once the server has
/// said hello; frames then arrive in the slot, with `wake` after each. When the connection
/// drops it is made again, for as long as it takes, with `on_link` told; `closed` (once)
/// only when it can't ever work (refused, a server that isn't the pinned one). Single
/// windows' streams opening and ending go to `on_window`.
#[allow(clippy::too_many_arguments)]
pub fn connect(
    addr: &str,
    fingerprint: Option<String>,
    dry: bool,
    wake: impl Fn() + Send + Sync + 'static,
    on_niri: impl Fn(String) + Send + Sync + 'static,
    on_link: impl Fn(Link) + Send + Sync + 'static,
    on_window: impl Fn(WinNews) + Send + Sync + 'static,
    closed: impl FnOnce(String) + Send + 'static,
) -> Result<Connection, String> {
    let dir = net::config_dir();
    let id = Identity::load_or_create(&dir, "client").map_err(|e| format!("identity: {e}"))?;
    let my_fp = id.fingerprint();
    let known = KnownServers(dir.join("known_servers"));
    let remembered = known.get(addr);
    let pin = Arc::new(Pin {
        expected: fingerprint
            .map(|f| net::normalize(&f))
            .or(remembered.clone()),
        ..Default::default()
    });
    let (in_tx, in_rx) = unbounded_channel();
    let (ready_tx, ready_rx) = mpsc::channel();
    let slot: Slot = Arc::default();
    let overview: Slot = Arc::default();
    let stats = Arc::new(Stats::new("video"));
    let clock = Arc::new(Mutex::new(ClockSync::default()));
    let size = Arc::new(AtomicU32::new(0));
    let strip = Arc::new(AtomicBool::new(false));
    let windows = Arc::new(AtomicU16::new(0));
    let wins: WinSlots = Arc::default();
    let regions: Regions = Arc::default();
    let lossless: crate::tiles::Shared = Arc::default();
    // Typing prediction unless GLIDECAST_PREDICT=0.
    let predict: crate::predict::Shared = Arc::new(Mutex::new(crate::predict::Predictor::new(
        std::env::var_os("GLIDECAST_PREDICT").is_some_and(|v| v == "0"),
    )));
    let net_side = Net {
        lossless: lossless.clone(),
        predict: predict.clone(),
        addr: addr.to_string(),
        id,
        pin: pin.clone(),
        slot: slot.clone(),
        overview: overview.clone(),
        stats: stats.clone(),
        clock: clock.clone(),
        size: size.clone(),
        strip: strip.clone(),
        windows: windows.clone(),
        wins: wins.clone(),
        on_window: Arc::new(on_window),
        regions: regions.clone(),
        welcomed: Default::default(),
        reconnecting: Default::default(),
        refresh_hz: display_hz(), // here, on the main thread (AppKit's NSScreen)
        wake: Arc::new(wake),
        on_niri: Arc::new(on_niri),
        on_link: Arc::new(on_link),
    };
    thread::Builder::new()
        .name("network".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let why = rt.block_on(net_side.run(in_rx, ready_tx));
            closed(why);
        })
        .unwrap();
    let (width, height, wm) = ready_rx
        .recv()
        .map_err(|_| "the connection ended before it started".to_string())?
        .map_err(|e| {
            if e.contains("not authorized") {
                format!(
                    "{e}\nthis client is {my_fp}; on the desktop: glidecast-server allow {my_fp}"
                )
            } else {
                e
            }
        })?;
    if remembered.is_none()
        && pin.expected.is_none()
        && let Some(fp) = pin.seen.lock().unwrap().clone()
    {
        eprintln!("glidecast: trusting {addr} on first use: {fp}");
        if let Err(e) = known.add(addr, &fp) {
            eprintln!("glidecast: could not remember it: {e}");
        }
    }
    let sender = Arc::new(Sender {
        tx: in_tx,
        dry,
        last: Mutex::new((0, -1.0, -1.0, 0)),
        size,
        strip,
        windows,
    });
    Ok(Connection {
        sender,
        width,
        height,
        slot,
        stats,
        clock,
        wm,
        regions,
        overview,
        lossless,
        predict,
        wins,
    })
}

/// The desktop's size, and whether niri goes through the server.
type Ready = mpsc::Sender<Result<(usize, usize, bool), String>>;

type OnNiri = Arc<dyn Fn(String) + Send + Sync>;
type Wake = Arc<dyn Fn() + Send + Sync>;

struct Net {
    addr: String,
    id: Identity,
    pin: Arc<Pin>,
    slot: Slot,
    overview: Slot,
    stats: Arc<Mutex<Stats>>,
    clock: Arc<Mutex<ClockSync>>,
    size: Arc<AtomicU32>,
    strip: Arc<AtomicBool>,
    windows: Arc<AtomicU16>,
    wins: WinSlots,
    on_window: Arc<dyn Fn(WinNews) + Send + Sync>,
    regions: Regions,
    lossless: crate::tiles::Shared,
    predict: crate::predict::Shared,
    /// The current session got its Welcome; a reconnect is under way.
    welcomed: std::sync::atomic::AtomicBool,
    reconnecting: std::sync::atomic::AtomicBool,
    /// The display's refresh rate, for the Hello.
    refresh_hz: u16,
    wake: Wake,
    on_niri: OnNiri,
    on_link: Arc<dyn Fn(Link) + Send + Sync>,
}

/// Waits between attempts to reconnect: quick at first, then every few seconds, forever.
const RETRY: [Duration; 5] = [
    Duration::from_millis(200),
    Duration::from_millis(500),
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(3),
];

/// Reasons that no retry will fix.
fn permanent(why: &str) -> bool {
    [
        "not authorized",
        "protocol version",
        "can't decode",
        "certificate",
        "fingerprint",
        // Another client took over (the same identity, a second window or a newer
        // instance): reconnecting would take it back, and the two would swap for ever.
        "another client connected",
    ]
    .iter()
    .any(|w| why.contains(w))
}

/// Notices the machine waking from sleep: the wall clock runs on during sleep, the monotonic
/// clock (macOS: uptime) doesn't, so after a sleep the first is ahead.
struct SleepWatch {
    wall: std::time::SystemTime,
    mono: Instant,
}

impl SleepWatch {
    fn new() -> Self {
        SleepWatch {
            wall: std::time::SystemTime::now(),
            mono: Instant::now(),
        }
    }

    /// True once after a sleep of more than a few seconds.
    fn woke(&mut self) -> bool {
        let wall = self.wall.elapsed().unwrap_or_default();
        let slept = wall.saturating_sub(self.mono.elapsed()) > Duration::from_secs(3);
        *self = SleepWatch::new();
        slept
    }
}

fn s(e: impl std::fmt::Display) -> String {
    e.to_string()
}

/// A closed connection's reason, as people read it.
fn closed_why(e: &quinn::ConnectionError) -> String {
    match e {
        quinn::ConnectionError::ApplicationClosed(c) => {
            String::from_utf8_lossy(&c.reason).into_owned()
        }
        e => e.to_string(),
    }
}

impl Net {
    /// Connect, and again whenever the connection drops, until the window goes (the input
    /// channel closes) or the server refuses for good. The first failure is final: a wrong
    /// address should fail at once, not retry forever.
    async fn run(mut self, mut input: UnboundedReceiver<Msg>, ready: Ready) -> String {
        let mut up_once = false;
        let mut attempt = 0;
        loop {
            let why = match self.connect().await {
                Ok((ep, conn)) => {
                    // Up again only once the server has said Welcome (in `session`): a
                    // server that accepts the connection but can't start (no compositor)
                    // must not reset the backoff.
                    self.welcomed.store(false, Ordering::Relaxed);
                    let r = self.session(&ep, &conn, &mut input, &ready).await;
                    if self.welcomed.load(Ordering::Relaxed) {
                        attempt = 0;
                    }
                    up_once = true;
                    // The certificate seen is the one to insist on from now on.
                    if self.pin.expected.is_none() {
                        let seen = self.pin.seen.lock().unwrap().clone();
                        self.pin = Arc::new(Pin {
                            expected: seen,
                            ..Default::default()
                        });
                    }
                    let why = match r {
                        Ok(()) => "the server closed the connection".to_string(),
                        Err(e) => conn.close_reason().map_or(e, |r| closed_why(&r)),
                    };
                    conn.close(0u32.into(), b"reconnecting");
                    why
                }
                Err(e) => e,
            };
            if !up_once || permanent(&why) {
                let _ = ready.send(Err(why.clone()));
                return why;
            }
            if input.is_closed() {
                return why;
            }
            if attempt == 0 {
                eprintln!("glidecast: connection lost ({why}); reconnecting");
            }
            self.reconnecting.store(true, Ordering::Relaxed);
            (self.on_link)(Link::Down(why));
            // Wait, quick at first; at once on waking from sleep. Input meanwhile is dropped:
            // clicks and keys from before the outage mustn't land after it.
            let wait = RETRY[attempt.min(RETRY.len() - 1)];
            attempt += 1;
            let (start, mut watch) = (Instant::now(), SleepWatch::new());
            while start.elapsed() < wait {
                tokio::time::sleep(Duration::from_millis(100)).await;
                while input.try_recv().is_ok() {}
                if watch.woke() {
                    eprintln!("glidecast: woke from sleep; reconnecting now");
                    break;
                }
            }
        }
    }

    /// Every address the name resolves to, IPv4 first (a server bound to one address
    /// answers on that family only), until one answers.
    async fn connect(&self) -> Result<(quinn::Endpoint, quinn::Connection), String> {
        let mut addrs: Vec<_> = tokio::net::lookup_host(&self.addr)
            .await
            .map_err(|e| format!("{}: {e}", self.addr))?
            .collect();
        addrs.sort_by_key(|a| a.is_ipv6());
        addrs.dedup();
        let mut why = format!("{}: no address", self.addr);
        for target in addrs {
            match self.connect_to(target).await {
                Ok(c) => return Ok(c),
                Err(e) => why = e,
            }
        }
        Err(why)
    }

    async fn connect_to(
        &self,
        target: std::net::SocketAddr,
    ) -> Result<(quinn::Endpoint, quinn::Connection), String> {
        let bind = if target.is_ipv6() {
            "[::]:0"
        } else {
            "0.0.0.0:0"
        };
        let socket = net::udp_socket(bind.parse().unwrap()).map_err(s)?;
        let mut ep = net::client_endpoint(socket).map_err(s)?;
        let id = Identity {
            cert: self.id.cert.clone(),
            key: self.id.key.clone_key(),
        };
        ep.set_default_client_config(net::client_config(id, self.pin.clone()).map_err(s)?);
        let connecting = ep.connect(target, net::SERVER_NAME).map_err(s)?;
        match tokio::time::timeout(Duration::from_secs(4), connecting).await {
            Ok(Ok(c)) => Ok((ep, c)),
            Ok(Err(e)) => Err(format!("{} ({target}): {}", self.addr, closed_why(&e))),
            Err(_) => Err(format!("{} ({target}): no answer", self.addr)),
        }
    }

    async fn session(
        &self,
        ep: &quinn::Endpoint,
        conn: &quinn::Connection,
        input: &mut UnboundedReceiver<Msg>,
        ready: &Ready,
    ) -> Result<(), String> {
        let on_niri = self.on_niri.clone();
        let (mut send, mut recv) = conn.open_bi().await.map_err(s)?;
        send.write_all(&[StreamKind::Control as u8])
            .await
            .map_err(s)?;
        // Input as datagrams unless GLIDECAST_INPUT_STREAM=1 (to compare).
        // niri through the server unless GLIDECAST_NIRI_SSH=1 (to compare).
        // The overview unless GLIDECAST_OVERVIEW=0, lossless tiles unless GLIDECAST_LOSSLESS=0.
        let mut features = feature::INPUT_DATAGRAMS
            | feature::WINDOW_MANAGER
            | feature::OVERVIEW
            | feature::LOSSLESS
            | feature::SCROLL
            | feature::STASH
            | feature::STRIP;
        if std::env::var_os("GLIDECAST_OVERVIEW").is_some_and(|v| v == "0") {
            features &= !feature::OVERVIEW;
        }
        if std::env::var_os("GLIDECAST_LOSSLESS").is_some_and(|v| v == "0") {
            features &= !(feature::LOSSLESS | feature::SCROLL | feature::STASH);
        }
        // Scrolled text keeps its tiles unless GLIDECAST_SCROLL=0.
        if std::env::var_os("GLIDECAST_SCROLL").is_some_and(|v| v == "0") {
            features &= !(feature::SCROLL | feature::STASH);
        }
        // A picture cache per niri workspace unless GLIDECAST_STASH=0.
        if std::env::var_os("GLIDECAST_STASH").is_some_and(|v| v == "0") {
            features &= !feature::STASH;
        }
        // The clipboard both ways (macOS: the general pasteboard) unless GLIDECAST_CLIPBOARD=0.
        if cfg!(target_os = "macos")
            && std::env::var_os("GLIDECAST_CLIPBOARD").is_none_or(|v| v != "0")
        {
            features |= feature::CLIPBOARD;
            #[cfg(target_os = "macos")]
            crate::macos::pasteboard_poll(); // the first look: what is there stays here
        }
        // The desktop's notifications as the Mac's unless GLIDECAST_NOTIFY=0.
        if crate::notify::wanted() {
            features |= feature::NOTIFY;
        }
        // Lost video datagrams asked for again (and parity taken) unless GLIDECAST_REPAIR=0.
        if std::env::var_os("GLIDECAST_REPAIR").is_none_or(|v| v != "0") {
            features |= feature::REPAIR;
        }
        if std::env::var_os("GLIDECAST_INPUT_STREAM").is_some() {
            features &= !feature::INPUT_DATAGRAMS;
        }
        if std::env::var_os("GLIDECAST_NIRI_SSH").is_some() {
            features &= !(feature::WINDOW_MANAGER | feature::STRIP);
        }
        // Sideways swipes drag niri's strip unless GLIDECAST_STRIP=0 (then: a column per
        // swipe, through Mod + a sideways wheel click).
        if std::env::var_os("GLIDECAST_STRIP").is_some_and(|v| v == "0") {
            features &= !feature::STRIP;
        }
        // Single windows as streams of their own unless GLIDECAST_WINDOWS=0.
        if std::env::var_os("GLIDECAST_WINDOWS").is_none_or(|v| v != "0") {
            features |= feature::WINDOWS | feature::WINDOW_POINTER;
        }
        let hello = Msg::Hello {
            version: wire::VERSION,
            codecs: decode::codecs(),
            name: hostname(),
            features,
            refresh_hz: self.refresh_hz,
        };
        net::write_msg(&mut send, &hello).await.map_err(s)?;
        let mut input_stream = conn.open_uni().await.map_err(s)?;
        input_stream
            .write_all(&[StreamKind::Input as u8])
            .await
            .map_err(s)?;

        let (mut width, mut height, mut codec, mut datagrams, mut wm) = (0, 0, 0, false, false);
        let mut clipboard = false;
        let mut repair = false;
        while codec == 0 {
            match net::read_msg(&mut recv).await.map_err(s)? {
                Some(Msg::Welcome {
                    width: w,
                    height: h,
                    features: f,
                    mac,
                    ..
                }) => {
                    // Its Ethernet address, to wake it some other time.
                    if std::env::var_os("GLIDECAST_TEST_SECS").is_none() {
                        crate::hosts::remember_mac(&self.addr, mac);
                    }
                    (width, height) = (w, h);
                    datagrams = f & features & feature::INPUT_DATAGRAMS != 0;
                    clipboard = f & features & feature::CLIPBOARD != 0;
                    repair = f & features & feature::REPAIR != 0;
                    *self.lossless.lock().unwrap() = (f & features & feature::LOSSLESS != 0)
                        .then(|| crate::tiles::Lossless::new(w, h));
                    wm = f & features & feature::WINDOW_MANAGER != 0;
                    self.strip
                        .store(f & features & feature::STRIP != 0, Ordering::Relaxed);
                    self.windows.store(
                        f & features & (feature::WINDOWS | feature::WINDOW_POINTER),
                        Ordering::Relaxed,
                    );
                }
                Some(Msg::StreamStart {
                    codec: c,
                    stream,
                    source,
                    from_frame,
                    ..
                }) => {
                    codec = c;
                    *self.regions.lock().unwrap() = vec![(stream, from_frame, source)];
                }
                Some(Msg::Error { message }) => return Err(message),
                Some(_) => {}
                None => return Err("the server ended the session".into()),
            }
        }
        self.size
            .store((width << 16) | (height & 0xFFFF), Ordering::Relaxed);
        let _ = ready.send(Ok((width as usize, height as usize, wm)));
        if self.reconnecting.swap(false, Ordering::Relaxed) {
            eprintln!("glidecast: connected again");
            (self.on_link)(Link::Up);
        }
        self.welcomed.store(true, Ordering::Relaxed);

        // Decoding on threads of their own, one per stream: frames in, pictures to the slots.
        let (key_tx, mut key_rx) = unbounded_channel();
        let decoder = |stream: u16, slot: &Slot| {
            let (tx, rx) = mpsc::channel::<(wire::Frame, u64)>();
            let (slot, stats, wake, key, lossless, predict) = (
                slot.clone(),
                self.stats.clone(),
                self.wake.clone(),
                key_tx.clone(),
                self.lossless.clone(),
                self.predict.clone(),
            );
            thread::Builder::new()
                .name(format!("decode {stream}"))
                .spawn(move || {
                    decode_loop(codec, stream, rx, slot, stats, wake, key, lossless, predict)
                })
                .unwrap();
            tx
        };
        let frames_tx = [
            decoder(wire::STREAM_MAIN, &self.slot),
            decoder(wire::STREAM_OVERVIEW, &self.overview),
        ];
        // Single windows' streams: each with its decoder and slot, made when it opens.
        let mut wins: std::collections::HashMap<u16, WinRx> = Default::default();
        self.wins.lock().unwrap().clear();

        // Per stream: frames put back together, and when a keyframe was last asked for.
        let mut reasm = [Reassembler::default(), Reassembler::default()];
        // The control stream, read by a task of its own (net::reader: not in the select).
        let mut msgs = net::reader(recv);
        // Frames sent reliably come on streams of their own, read by tasks of their own.
        let (whole_tx, mut whole_rx) = unbounded_channel::<Reliable>();
        // Keyframe requests: at once on a loss, then again each second while still waiting.
        let mut asked = [Some(Instant::now()); 2]; // the first frame is a keyframe anyway
        let mut expire = tokio::time::interval(Duration::from_millis(50));
        // Loss repair: what is missing is looked for this often while frames are in flight.
        let mut nack_tick = tokio::time::interval(Duration::from_millis(5));
        nack_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut ping = tokio::time::interval(Duration::from_millis(500));
        let mut report = tokio::time::interval(Duration::from_secs(1));
        // Input datagrams: the newest events, and when to send them again (after the last
        // event of a burst, a few times, so that losing the last datagram loses nothing).
        let mut inputs = InputSender::default();
        let mut repeat: Option<(tokio::time::Instant, usize)> = None;
        // A dead path shows as silence (pongs come every 500 ms): give up on it after a few
        // seconds, well before QUIC's idle timeout, and at once after waking from sleep if
        // moving to a fresh socket (QUIC migration) brings nothing back.
        let mut heard = Instant::now();
        let mut watch = SleepWatch::new();
        let mut woke: Option<Instant> = None;
        let mut check = tokio::time::interval(Duration::from_millis(250));
        // The last main-stream frame given to the decoder: asking for a keyframe forgets the
        // lossless tiles until one newer than it.
        let mut last_main: Option<u32> = None;
        // Copies made here go on a stream of ours, opened with the first.
        #[allow(unused_mut)] // (macOS only)
        let mut clip_out: Option<quinn::SendStream> = None;
        // The most the server may use (Config): GLIDECAST_MAX_KBPS, or the data saver's
        // while macOS calls the network metered; 0, none. Sent when it changes.
        let mut cap_sent = 0;
        let forget = |last: Option<u32>| {
            if let Some(l) = self.lossless.lock().unwrap().as_mut() {
                l.forget(last);
            }
        };
        loop {
            // Whatever is decodable now goes to the decoder; a loss asks for a keyframe.
            let rtt = self.clock.lock().unwrap().rtt_us().unwrap_or(50_000);
            let wait = glidecast_proto::repair::loss_wait_us(rtt, repair);
            for (stream, reasm) in reasm.iter_mut().enumerate() {
                loop {
                    match reasm.poll(now_us(), wait) {
                        Assembled::Frame(f) => {
                            if stream == 0 {
                                self.stats.lock().unwrap().frame_in();
                                last_main = Some(f.head.frame);
                            }
                            if frames_tx[stream].send((f, now_us())).is_err() {
                                return Err("the decoder stopped".into());
                            }
                        }
                        Assembled::Lost => {
                            self.stats.lock().unwrap().lost();
                            asked[stream] = Some(Instant::now());
                            if stream == 0 {
                                forget(last_main);
                            }
                            let m = Msg::KeyframeRequest {
                                loss: true,
                                stream: stream as u16,
                            };
                            net::write_msg(&mut send, &m).await.map_err(s)?;
                        }
                        Assembled::Pending => break,
                    }
                }
            }
            for (&stream, w) in wins.iter_mut() {
                loop {
                    match w.reasm.poll(now_us(), wait) {
                        Assembled::Frame(f) => {
                            if w.frames.send((f, now_us())).is_err() {
                                break;
                            }
                        }
                        Assembled::Lost => {
                            w.asked = Some(Instant::now());
                            let m = Msg::KeyframeRequest { loss: true, stream };
                            net::write_msg(&mut send, &m).await.map_err(s)?;
                        }
                        Assembled::Pending => break,
                    }
                }
            }
            // What is still missing, asked for again (feature::REPAIR), single windows too.
            if repair {
                let rtt = self.clock.lock().unwrap().rtt_us().unwrap_or(50_000);
                let now = now_us();
                let mut nacks: Vec<_> = reasm.iter_mut().flat_map(|r| r.nacks(now, rtt)).collect();
                for w in wins.values_mut() {
                    nacks.extend(w.reasm.nacks(now, rtt));
                }
                let max = conn.max_datagram_size().unwrap_or(1200);
                for d in glidecast_proto::repair::nack_datagrams(&nacks, max) {
                    let _ = conn.send_datagram(d.into());
                }
            }
            tokio::select! {
                _ = nack_tick.tick(), if repair
                    && (reasm.iter().any(|r| r.in_flight() > 0)
                        || wins.values().any(|w| w.reasm.in_flight() > 0)) => {}
                _ = check.tick() => {
                    #[cfg(target_os = "macos")]
                    if clipboard
                        && let Some((mime, data)) = crate::macos::pasteboard_poll()
                    {
                        if clip_out.is_none() {
                            let mut st = conn.open_uni().await.map_err(s)?;
                            st.write_all(&[StreamKind::Clipboard as u8]).await.map_err(s)?;
                            clip_out = Some(st);
                        }
                        let m = Msg::Clipboard { mime, data };
                        net::write_msg(clip_out.as_mut().unwrap(), &m).await.map_err(s)?;
                    }
                    let _ = (clipboard, &clip_out);
                    let cap = data_cap();
                    if cap != cap_sent {
                        cap_sent = cap;
                        if cap > 0 {
                            eprintln!("glidecast: asking for at most {:.1} Mbit/s", f64::from(cap) / 1000.0);
                        }
                        let m = Msg::Config { bitrate_kbps: cap, max_fps: 0 };
                        net::write_msg(&mut send, &m).await.map_err(s)?;
                    }
                    if watch.woke() {
                        eprintln!("glidecast: woke from sleep; trying a fresh socket");
                        woke = Some(Instant::now());
                        let bind = if conn.remote_address().is_ipv6() { "[::]:0" } else { "0.0.0.0:0" };
                        if let Ok(sock) = net::udp_socket(bind.parse().unwrap()) {
                            let _ = ep.rebind(sock);
                        }
                        let m = Msg::Ping { client_us: now_us() };
                        net::write_msg(&mut send, &m).await.map_err(s)?;
                    }
                    if woke.is_some_and(|w| heard < w && w.elapsed() > Duration::from_secs(2)) {
                        return Err("nothing from the server after waking from sleep".into());
                    }
                    if heard.elapsed() > Duration::from_secs(5) {
                        return Err("nothing from the server for 5 s".into());
                    }
                }
                d = conn.read_datagram() => {
                    let d = d.map_err(|e| closed_why(&e))?;
                    heard = Instant::now();
                    self.stats.lock().unwrap().received(d.len());
                    // Bytes 2-3 of a video datagram: its stream.
                    let stream = d.get(2..4).map_or(0, |b| u16::from_le_bytes([b[0], b[1]]));
                    let reasm = match reasm.get_mut(usize::from(stream)) {
                        Some(r) => r,
                        None => match wins.get_mut(&stream) {
                            Some(w) => &mut w.reasm,
                            None => continue,
                        },
                    };
                    if let Err(e) = reasm.push(&d, now_us()) {
                        eprintln!("glidecast: bad datagram: {e}");
                    }
                }
                Some(r) = whole_rx.recv() => {
                    let st = match &r {
                        Reliable::Coming(st, _) | Reliable::Failed(st, _) => *st,
                        Reliable::Frame(f) => f.head.stream,
                    };
                    let target = match reasm.get_mut(usize::from(st)) {
                        Some(r) => Some(r),
                        None => wins.get_mut(&st).map(|w| &mut w.reasm),
                    };
                    match (r, target) {
                        (Reliable::Coming(_, id), Some(r)) => r.coming(id),
                        (Reliable::Failed(_, id), Some(r)) => r.not_coming(id),
                        (Reliable::Frame(f), r) => {
                            self.stats.lock().unwrap().received(f.data.len());
                            if let Some(r) = r {
                                r.push_frame(f, now_us());
                            }
                        }
                        _ => {}
                    }
                },
                uni = conn.accept_uni() => {
                    let r = uni.map_err(|e| closed_why(&e))?;
                    let on_tiles = (self.lossless.clone(), self.wake.clone());
                    tokio::spawn(read_uni(r, whole_tx.clone(), on_niri.clone(), on_tiles));
                }
                m = msgs.recv() => match m.unwrap_or(Ok(None)).map_err(s)? {
                    Some(Msg::Pong { client_us, server_us }) => {
                        heard = Instant::now();
                        let mut c = self.clock.lock().unwrap();
                        c.sample(client_us, server_us, now_us());
                        self.stats.lock().unwrap().rtt_us = c.rtt_us();
                    }
                    Some(Msg::ServerStats(st)) => self.stats.lock().unwrap().server = Some(st),
                    Some(Msg::StreamStart { stream, .. }) if stream >= wire::STREAM_WINDOWS => {
                        // A window's size: its pictures say it themselves.
                    }
                    Some(Msg::WindowStream { stream, window, open: true, .. }) => {
                        if let std::collections::hash_map::Entry::Vacant(e) = wins.entry(stream) {
                            let slot: Slot = Arc::default();
                            self.wins.lock().unwrap().insert(stream, slot.clone());
                            e.insert(WinRx {
                                reasm: Reassembler::default(),
                                frames: decoder(stream, &slot),
                                asked: Some(Instant::now()),
                            });
                        }
                        (self.on_window)(WinNews::Opened { stream, window });
                    }
                    Some(Msg::WindowStream { stream, window, open: false, reason }) => {
                        wins.remove(&stream);
                        self.wins.lock().unwrap().remove(&stream);
                        (self.on_window)(WinNews::Ended { stream, window, reason });
                    }
                    Some(Msg::StreamStart { stream, source, from_frame, .. }) => {
                        let mut r = self.regions.lock().unwrap();
                        r.push((stream, from_frame, source));
                        if r.len() > 16 {
                            r.remove(0);
                        }
                    }
                    Some(Msg::Error { message }) => return Err(message),
                    Some(_) => {}
                    None => return Ok(()),
                },
                Some(m) = input.recv() => {
                    // Everything queued: control messages (a viewport, a request to niri) on
                    // the control stream, input as datagrams (or on its stream). A datagram
                    // carries the newest REPEAT events, so one goes out at least every REPEAT
                    // events: none may fall out of the window unsent. (Both used to be lost
                    // here: control messages queued behind input went into the datagram,
                    // which the server ignores, so the server kept an old viewport and niri
                    // requests went unanswered; and a burst of more than REPEAT events, say a
                    // key between many pointer motions, lost its oldest.)
                    let mut batch = vec![m];
                    while let Ok(m) = input.try_recv() {
                        batch.push(m);
                    }
                    let max = conn.max_datagram_size().filter(|_| datagrams);
                    for m in batch {
                        if matches!(
                            m,
                            Msg::NiriRequest(_)
                                | Msg::Viewport { .. }
                                | Msg::Config { .. }
                                | Msg::WindowOpen { .. }
                                | Msg::WindowClose { .. }
                        ) {
                            net::write_msg(&mut send, &m).await.map_err(s)?;
                            continue;
                        }
                        let Some(max) = max else {
                            net::write_msg(&mut input_stream, &m).await.map_err(s)?;
                            continue;
                        };
                        if inputs.push(&m)
                            && let Some(d) = inputs.datagram(max)
                        {
                            let _ = conn.send_datagram(d.into());
                        }
                    }
                    if let Some(max) = max {
                        if inputs.unsent() > 0
                            && let Some(d) = inputs.datagram(max)
                        {
                            let _ = conn.send_datagram(d.into());
                        }
                        repeat = Some((tokio::time::Instant::now(), 0));
                    }
                }
                _ = async {
                    match repeat {
                        Some((t, n)) => tokio::time::sleep_until(t + INPUT_REPEATS[n]).await,
                        None => std::future::pending().await,
                    }
                } => {
                    if let Some((t, n)) = repeat {
                        if let Some(max) = conn.max_datagram_size()
                            && let Some(d) = inputs.datagram(max)
                        {
                            let _ = conn.send_datagram(d.into());
                        }
                        // On, whether or not this one could go (else this fires at once, for ever).
                        repeat = (n + 1 < INPUT_REPEATS.len()).then_some((t, n + 1));
                    }
                }
                Some(stream) = key_rx.recv() => {
                    match asked.get_mut(usize::from(stream)) {
                        Some(a) => *a = Some(Instant::now()),
                        None => match wins.get_mut(&stream) {
                            Some(w) => w.asked = Some(Instant::now()),
                            None => continue,
                        },
                    }
                    if stream == 0 {
                        forget(last_main);
                    }
                    let m = Msg::KeyframeRequest { loss: false, stream };
                    net::write_msg(&mut send, &m).await.map_err(s)?;
                }
                _ = expire.tick() => {
                    // (The poll above decides losses by time, so it runs on this tick too.)
                    // Still nothing decodable (a keyframe lost whole, or slow to come): ask
                    // again now and then, without calling it a loss.
                    for (stream, r) in reasm.iter().enumerate() {
                        if r.broken()
                            && r.in_flight() == 0
                            && asked[stream].is_none_or(|t| t.elapsed() > Duration::from_secs(2))
                        {
                            asked[stream] = Some(Instant::now());
                            if stream == 0 {
                                forget(last_main);
                            }
                            let m = Msg::KeyframeRequest { loss: false, stream: stream as u16 };
                            net::write_msg(&mut send, &m).await.map_err(s)?;
                        }
                    }
                    for (&stream, w) in wins.iter_mut() {
                        if w.reasm.broken()
                            && w.reasm.in_flight() == 0
                            && w.asked.is_none_or(|t| t.elapsed() > Duration::from_secs(2))
                        {
                            w.asked = Some(Instant::now());
                            let m = Msg::KeyframeRequest { loss: false, stream };
                            net::write_msg(&mut send, &m).await.map_err(s)?;
                        }
                    }
                }
                _ = ping.tick() => {
                    let m = Msg::Ping { client_us: now_us() };
                    net::write_msg(&mut send, &m).await.map_err(s)?;
                }
                _ = report.tick() => {
                    // Loss repair's counts, both streams, for the overlay.
                    let mut c = glidecast_proto::repair::Counts::default();
                    for r in &reasm {
                        c.asked += r.repair.asked;
                        c.asked_whole += r.repair.asked_whole;
                        c.resent += r.repair.resent;
                        c.rebuilt += r.repair.rebuilt;
                    }
                    self.stats.lock().unwrap().repair = c;
                    let st = {
                        let mut st = self.stats.lock().unwrap();
                        st.tick();
                        let l = &st.last;
                        ClientStats {
                            frames: l.fps.round() as u32,
                            lost: l.lost,
                            latency_us: l.latency_ms.map_or(0, |(p50, _)| (p50 * 1000.0) as u32),
                            decode_us: l.decode_ms.map_or(0, |d| (d * 1000.0) as u32),
                        }
                    };
                    net::write_msg(&mut send, &Msg::ClientStats(st)).await.map_err(s)?;
                }
            }
        }
    }
}

/// After the last input datagram of a burst, it is sent again at these delays: a lost one
/// (say, the last key's release) arrives a few milliseconds late instead of never, and a
/// blip of the link up to a second long (Wi-Fi roaming) doesn't leave a key held down on the
/// desktop for the compositor to repeat. The server applies each event once.
const INPUT_REPEATS: [Duration; 6] = [
    Duration::from_millis(5),
    Duration::from_millis(20),
    Duration::from_millis(60),
    Duration::from_millis(150),
    Duration::from_millis(400),
    Duration::from_millis(1000),
];

/// A single window's stream as received: put back together, then to its decoder.
struct WinRx {
    reasm: Reassembler,
    frames: mpsc::Sender<(wire::Frame, u64)>,
    /// When a keyframe was last asked for.
    asked: Option<Instant>,
}

/// A reliable frame stream's news, for the reassembler.
enum Reliable {
    /// (stream, frame id)
    Coming(u16, u32),
    Failed(u16, u32),
    Frame(wire::Frame),
}

/// A stream from the server: a reliable frame, niri's events, or lossless tiles.
async fn read_uni(
    mut r: quinn::RecvStream,
    tx: UnboundedSender<Reliable>,
    on_niri: OnNiri,
    (lossless, wake): (crate::tiles::Shared, Wake),
) {
    let mut kind = [0];
    if r.read_exact(&mut kind).await.is_err() {
        return;
    }
    match StreamKind::from_u8(kind[0]) {
        Some(StreamKind::Frame) => read_frame(r, tx).await,
        Some(StreamKind::WindowManager) => {
            while let Ok(Some(m)) = net::read_msg(&mut r).await {
                if let Msg::NiriEvent(line) = m {
                    on_niri(line);
                }
            }
        }
        Some(StreamKind::Clipboard) => {
            while let Ok(Some(m)) = net::read_msg_max(&mut r, wire::MAX_CLIPBOARD).await {
                if let Msg::Clipboard { mime, data } = m {
                    #[cfg(target_os = "macos")]
                    crate::macos::pasteboard_set(&mime, &data);
                    let _ = (mime, data);
                }
            }
        }
        Some(StreamKind::Notifications) => {
            while let Ok(Some(m)) = net::read_msg(&mut r).await {
                if let Msg::Notification {
                    app,
                    summary,
                    body,
                    urgency,
                    window,
                    icon,
                } = m
                {
                    crate::notify::post(crate::notify::Note {
                        app,
                        summary,
                        body,
                        urgency,
                        window,
                        icon,
                    });
                }
            }
        }
        Some(StreamKind::Tiles) => {
            while let Ok(Some(m)) = net::read_msg(&mut r).await {
                let mut l = lossless.lock().unwrap();
                let Some(l) = l.as_mut() else { return };
                match m {
                    Msg::Tiles {
                        frame,
                        raw_len,
                        data,
                    } => {
                        if let Err(e) = l.message(frame, raw_len, &data) {
                            // The zstd stream is broken from here on: no more tiles.
                            eprintln!("glidecast: {e}");
                            return;
                        }
                    }
                    Msg::TileCopy {
                        frame,
                        src,
                        dst_y,
                        keep,
                    } => l.copy(frame, src, dst_y, &keep),
                    Msg::TileStash {
                        save, load, hold, ..
                    } => l.stash(save, load, hold),
                    Msg::TileSettle { frame, keep } => l.settle(frame, &keep),
                    _ => continue,
                }
                if !l.ops.is_empty() || l.mask_dirty {
                    wake();
                }
            }
        }
        _ => {}
    }
}

/// One reliable frame stream (its kind byte read): its header (so the frame counts as
/// coming), then the frame.
async fn read_frame(mut r: quinn::RecvStream, tx: UnboundedSender<Reliable>) {
    let mut start = [0; wire::Fragment::LEN];
    if r.read_exact(&mut start).await.is_err() {
        return;
    }
    let Ok((head, _)) = wire::Fragment::read(&start) else {
        return;
    };
    let _ = tx.send(Reliable::Coming(head.stream, head.frame));
    match r.read_to_end(64 << 20).await {
        Ok(data) => drop(tx.send(Reliable::Frame(wire::Frame { head, data }))),
        Err(_) => drop(tx.send(Reliable::Failed(head.stream, head.frame))),
    }
}

#[allow(clippy::too_many_arguments)]
fn decode_loop(
    codec: u8,
    stream: u16,
    frames: mpsc::Receiver<(wire::Frame, u64)>,
    slot: Slot,
    stats: Arc<Mutex<Stats>>,
    wake: Wake,
    key: UnboundedSender<u16>,
    lossless: crate::tiles::Shared,
    predict: crate::predict::Shared,
) {
    // The overview's frames count for neither the frame rate nor decode times.
    let main = stream == wire::STREAM_MAIN;
    let mut dec = match Decoder::new(codec) {
        Ok(d) => d,
        Err(e) => return eprintln!("glidecast: {e}"),
    };
    if main {
        stats.lock().unwrap().hardware = dec.hardware();
    }
    // GLIDECAST_RECORD=FILE: the frames as they came, for `--decode-bench`.
    let mut record = std::env::var_os("GLIDECAST_RECORD")
        .filter(|_| main)
        .and_then(|p| {
            let mut f = std::fs::File::create(p).ok()?;
            std::io::Write::write_all(&mut f, &[codec]).ok()?;
            Some(f)
        });
    // After a decoder error, nothing but a keyframe decodes cleanly.
    let mut need_key = false;
    let mut shown_any = false;
    while let Ok((f, arrived_us)) = frames.recv() {
        if need_key && !f.head.keyframe() {
            continue;
        }
        // A main frame's damage comes first (lossless tiles): the tiles it touched go.
        let mut data = &f.data[..];
        if f.head.damage() {
            match Damage::read(data) {
                Ok((d, rest)) => {
                    if let Some(l) = lossless.lock().unwrap().as_mut() {
                        l.frame(f.head.frame, f.head.keyframe(), &d);
                    }
                    // What changed, for typing prediction (refinements change nothing).
                    if main && !f.head.refine() {
                        let rects: Option<Vec<[u32; 4]>> = match &d {
                            Damage::All => None,
                            Damage::Rects(r) => Some(r.iter().map(|r| r.map(u32::from)).collect()),
                        };
                        predict
                            .lock()
                            .unwrap()
                            .frame(rects.as_deref(), Instant::now());
                    }
                    data = rest;
                }
                Err(e) => {
                    eprintln!("glidecast: frame {}: {}", f.head.frame, e.0);
                    continue;
                }
            }
        }
        // Then, during a strip drag, how much of it the picture shows.
        let mut strip = None;
        if f.head.strip() {
            match wire::StripTag::read(data) {
                Ok((t, rest)) => {
                    strip = Some(t);
                    data = rest;
                }
                Err(e) => {
                    eprintln!("glidecast: frame {}: {}", f.head.frame, e.0);
                    continue;
                }
            }
        }
        if let Some(r) = &mut record {
            use std::io::Write;
            let _ = r.write_all(&(data.len() as u32).to_le_bytes());
            let _ = r.write_all(data);
        }
        let t = Instant::now();
        match dec.decode(data) {
            Ok(Some(p)) => {
                need_key = false;
                if stream == wire::STREAM_OVERVIEW && !shown_any {
                    shown_any = true;
                    eprintln!("glidecast: the overview is on");
                }
                let us = t.elapsed().as_micros() as u32;
                let capture = (!f.head.refine()).then_some(f.head.capture_us);
                let shown = Shown {
                    picture: p,
                    capture_us: capture,
                    server_us: f.head.server_us,
                    arrived_us,
                    decoded_us: now_us(),
                    stream: f.head.stream,
                    frame: f.head.frame,
                    strip,
                };
                let old = slot.lock().unwrap().replace(shown);
                if main {
                    let mut st = stats.lock().unwrap();
                    st.decoded(us);
                    if old.is_some() {
                        st.skipped();
                    }
                }
                wake();
            }
            Ok(None) => {}
            Err(e) => {
                eprintln!("glidecast: {e}");
                need_key = true;
                let _ = key.send(stream);
            }
        }
    }
}

/// The data saver's cap on the video: with the network metered (macOS: expensive or
/// constrained, a phone's hotspot or Low Data Mode), the server's quality-defined bitrate
/// stays under this.
#[cfg(target_os = "macos")]
const DATA_SAVER_KBPS: u32 = 4000;

/// The most the server may use, kbit/s (0: no cap): GLIDECAST_MAX_KBPS, else the data
/// saver's on a metered network (GLIDECAST_DATA_SAVER=0 turns that off).
fn data_cap() -> u32 {
    if let Some(k) = std::env::var("GLIDECAST_MAX_KBPS")
        .ok()
        .and_then(|v| v.parse().ok())
    {
        return k;
    }
    if std::env::var_os("GLIDECAST_DATA_SAVER").is_some_and(|v| v == "0") {
        return 0;
    }
    #[cfg(target_os = "macos")]
    {
        crate::macos::watch_metered();
        if crate::macos::metered() == Some(true) {
            return DATA_SAVER_KBPS;
        }
    }
    0
}

/// The display's refresh rate (the most it does, ProMotion's 120 on a MacBook Pro), or 0.
fn display_hz() -> u16 {
    #[cfg(target_os = "macos")]
    return crate::macos::max_fps().unwrap_or(0);
    #[cfg(not(target_os = "macos"))]
    0
}

fn hostname() -> String {
    std::env::var("HOSTNAME")
        .or_else(|_| std::env::var("COMPUTERNAME"))
        .unwrap_or_else(|_| "glidecast".into())
}
