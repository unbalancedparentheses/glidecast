//! The video side: a glidecast server over QUIC (docs/protocol.md).
//!
//! A network thread (a small tokio runtime) owns the connection: it pings for the clock
//! offset, puts frames back together from datagrams, and writes input. A decode thread turns
//! frames into pictures and leaves only the newest in a slot for the window, which draws it
//! as soon as it is told: no queue between decode and the screen.

use std::sync::atomic::{AtomicU32, Ordering};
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
}

/// Input to the desktop, from any thread; the same calls as the VNC side's.
pub struct Sender {
    tx: UnboundedSender<Msg>,
    dry: bool,
    /// The last pointer position and buttons sent: only changes go out.
    last: Mutex<(f32, f32, u8)>,
    size: AtomicU32,
}

impl Sender {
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
        if (x, y) != (last.0, last.1) {
            self.send(Msg::PointerMotion { x, y });
        }
        let pressed = buttons & !last.2;
        let released = last.2 & !buttons;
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
        *last = (x, y, buttons);
    }

    /// A request to niri (JSON), through the server.
    pub fn niri(&self, json: String) {
        let _ = self.tx.send(Msg::NiriRequest(json));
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

pub struct Connection {
    pub sender: Arc<Sender>,
    pub width: usize,
    pub height: usize,
    pub slot: Slot,
    pub stats: Arc<Mutex<Stats>>,
    pub clock: Arc<Mutex<ClockSync>>,
    /// niri goes through the server (its events come to `on_niri`), not over ssh.
    pub wm: bool,
}

/// Connect to the server at `addr` (host:port), trusting `fingerprint` or what
/// `known_servers` says (else the first one seen, remembered). Returns once the server has
/// said hello; frames then arrive in the slot, with `wake` after each, and `closed` once.
pub fn connect(
    addr: &str,
    fingerprint: Option<String>,
    dry: bool,
    wake: impl Fn() + Send + 'static,
    on_niri: impl Fn(String) + Send + Sync + 'static,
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
    let stats = Arc::new(Stats::new("video"));
    let clock = Arc::new(Mutex::new(ClockSync::default()));
    let net_side = Net {
        addr: addr.to_string(),
        id,
        pin: pin.clone(),
        slot: slot.clone(),
        stats: stats.clone(),
        clock: clock.clone(),
    };
    thread::Builder::new()
        .name("network".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let why = rt.block_on(net_side.run(in_rx, ready_tx, Box::new(wake), Arc::new(on_niri)));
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
        last: Mutex::new((-1.0, -1.0, 0)),
        size: AtomicU32::new(((width as u32) << 16) | height as u32),
    });
    Ok(Connection {
        sender,
        width,
        height,
        slot,
        stats,
        clock,
        wm,
    })
}

/// The desktop's size, and whether niri goes through the server.
type Ready = mpsc::Sender<Result<(usize, usize, bool), String>>;

type OnNiri = Arc<dyn Fn(String) + Send + Sync>;

struct Net {
    addr: String,
    id: Identity,
    pin: Arc<Pin>,
    slot: Slot,
    stats: Arc<Mutex<Stats>>,
    clock: Arc<Mutex<ClockSync>>,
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
    async fn run(
        self,
        mut input: UnboundedReceiver<Msg>,
        ready: Ready,
        wake: Box<dyn Fn() + Send>,
        on_niri: OnNiri,
    ) -> String {
        let conn = match self.connect().await {
            Ok(c) => c,
            Err(e) => {
                let _ = ready.send(Err(e.clone()));
                return e;
            }
        };
        match self.session(&conn, &mut input, &ready, wake, on_niri).await {
            Ok(()) => "the server closed the connection".into(),
            Err(e) => {
                let e = conn.close_reason().map_or(e, |r| closed_why(&r));
                let _ = ready.send(Err(e.clone()));
                e
            }
        }
    }

    /// Every address the name resolves to, IPv4 first (a server bound to one address
    /// answers on that family only), until one answers.
    async fn connect(&self) -> Result<quinn::Connection, String> {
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

    async fn connect_to(&self, target: std::net::SocketAddr) -> Result<quinn::Connection, String> {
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
            Ok(Ok(c)) => Ok(c),
            Ok(Err(e)) => Err(format!("{} ({target}): {}", self.addr, closed_why(&e))),
            Err(_) => Err(format!("{} ({target}): no answer", self.addr)),
        }
    }

    async fn session(
        &self,
        conn: &quinn::Connection,
        input: &mut UnboundedReceiver<Msg>,
        ready: &Ready,
        wake: Box<dyn Fn() + Send>,
        on_niri: OnNiri,
    ) -> Result<(), String> {
        let (mut send, mut recv) = conn.open_bi().await.map_err(s)?;
        send.write_all(&[StreamKind::Control as u8])
            .await
            .map_err(s)?;
        // Input as datagrams unless GLIDECAST_INPUT_STREAM=1 (to compare).
        // niri through the server unless GLIDECAST_NIRI_SSH=1 (to compare).
        let mut features = feature::INPUT_DATAGRAMS | feature::WINDOW_MANAGER;
        if std::env::var_os("GLIDECAST_INPUT_STREAM").is_some() {
            features &= !feature::INPUT_DATAGRAMS;
        }
        if std::env::var_os("GLIDECAST_NIRI_SSH").is_some() {
            features &= !feature::WINDOW_MANAGER;
        }
        let hello = Msg::Hello {
            version: wire::VERSION,
            codecs: decode::codecs(),
            name: hostname(),
            features,
        };
        net::write_msg(&mut send, &hello).await.map_err(s)?;
        let mut input_stream = conn.open_uni().await.map_err(s)?;
        input_stream
            .write_all(&[StreamKind::Input as u8])
            .await
            .map_err(s)?;

        let (mut width, mut height, mut codec, mut datagrams, mut wm) = (0, 0, 0, false, false);
        while codec == 0 {
            match net::read_msg(&mut recv).await.map_err(s)? {
                Some(Msg::Welcome {
                    width: w,
                    height: h,
                    features: f,
                    ..
                }) => {
                    (width, height) = (w, h);
                    datagrams = f & features & feature::INPUT_DATAGRAMS != 0;
                    wm = f & features & feature::WINDOW_MANAGER != 0;
                }
                Some(Msg::StreamStart { codec: c, .. }) => codec = c,
                Some(Msg::Error { message }) => return Err(message),
                Some(_) => {}
                None => return Err("the server ended the session".into()),
            }
        }
        let _ = ready.send(Ok((width as usize, height as usize, wm)));

        // Decoding on its own thread: frames in, pictures to the slot.
        let (frames_tx, frames_rx) = mpsc::channel::<(wire::Frame, u64)>();
        let (key_tx, mut key_rx) = unbounded_channel();
        {
            let (slot, stats) = (self.slot.clone(), self.stats.clone());
            thread::Builder::new()
                .name("decode".into())
                .spawn(move || decode_loop(codec, frames_rx, slot, stats, wake, key_tx))
                .unwrap();
        }

        let mut reasm = Reassembler::default();
        // Frames sent reliably come on streams of their own, read by tasks of their own.
        let (whole_tx, mut whole_rx) = unbounded_channel::<Reliable>();
        // Keyframe requests: at once on a loss, then again each second while still waiting.
        let mut asked = Some(Instant::now()); // the first frame is a keyframe anyway
        let mut expire = tokio::time::interval(Duration::from_millis(50));
        let mut ping = tokio::time::interval(Duration::from_millis(500));
        let mut report = tokio::time::interval(Duration::from_secs(1));
        // Input datagrams: the newest events, and when to send them again (after the last
        // event of a burst, a few times, so that losing the last datagram loses nothing).
        let mut inputs = InputSender::default();
        let mut repeat: Option<(tokio::time::Instant, usize)> = None;
        loop {
            // Whatever is decodable now goes to the decoder; a loss asks for a keyframe.
            let wait = self.clock.lock().unwrap().rtt_us().unwrap_or(50_000) * 2 + 60_000;
            loop {
                match reasm.poll(now_us(), wait) {
                    Assembled::Frame(f) => {
                        self.stats.lock().unwrap().frame_in();
                        if frames_tx.send((f, now_us())).is_err() {
                            return Err("the decoder stopped".into());
                        }
                    }
                    Assembled::Lost => {
                        self.stats.lock().unwrap().lost();
                        asked = Some(Instant::now());
                        let m = Msg::KeyframeRequest { loss: true };
                        net::write_msg(&mut send, &m).await.map_err(s)?;
                    }
                    Assembled::Pending => break,
                }
            }
            tokio::select! {
                d = conn.read_datagram() => {
                    let d = d.map_err(|e| closed_why(&e))?;
                    self.stats.lock().unwrap().received(d.len());
                    if let Err(e) = reasm.push(&d, now_us()) {
                        eprintln!("glidecast: bad datagram: {e}");
                    }
                }
                Some(r) = whole_rx.recv() => match r {
                    Reliable::Coming(id) => reasm.coming(id),
                    Reliable::Failed(id) => reasm.not_coming(id),
                    Reliable::Frame(f) => {
                        self.stats.lock().unwrap().received(f.data.len());
                        reasm.push_frame(f, now_us());
                    }
                },
                uni = conn.accept_uni() => {
                    let r = uni.map_err(|e| closed_why(&e))?;
                    tokio::spawn(read_uni(r, whole_tx.clone(), on_niri.clone()));
                }
                m = net::read_msg(&mut recv) => match m.map_err(s)? {
                    Some(Msg::Pong { client_us, server_us }) => {
                        let mut c = self.clock.lock().unwrap();
                        c.sample(client_us, server_us, now_us());
                        self.stats.lock().unwrap().rtt_us = c.rtt_us();
                    }
                    Some(Msg::ServerStats(st)) => self.stats.lock().unwrap().server = Some(st),
                    Some(Msg::Error { message }) => return Err(message),
                    Some(_) => {}
                    None => return Ok(()),
                },
                Some(m) = input.recv() => {
                    if matches!(m, Msg::NiriRequest(_)) {
                        net::write_msg(&mut send, &m).await.map_err(s)?;
                        continue;
                    }
                    let max = conn.max_datagram_size().filter(|_| datagrams);
                    let Some(max) = max else {
                        net::write_msg(&mut input_stream, &m).await.map_err(s)?;
                        continue;
                    };
                    // Everything queued goes in one datagram.
                    inputs.push(&m);
                    while let Ok(m) = input.try_recv() {
                        inputs.push(&m);
                    }
                    if let Some(d) = inputs.datagram(max) {
                        let _ = conn.send_datagram(d.into());
                    }
                    repeat = Some((tokio::time::Instant::now(), 0));
                }
                _ = async {
                    match repeat {
                        Some((t, n)) => tokio::time::sleep_until(t + INPUT_REPEATS[n]).await,
                        None => std::future::pending().await,
                    }
                } => {
                    if let (Some(max), Some((t, n))) = (conn.max_datagram_size(), repeat) {
                        if let Some(d) = inputs.datagram(max) {
                            let _ = conn.send_datagram(d.into());
                        }
                        repeat = (n + 1 < INPUT_REPEATS.len()).then_some((t, n + 1));
                    }
                }
                Some(()) = key_rx.recv() => {
                    asked = Some(Instant::now());
                    let m = Msg::KeyframeRequest { loss: false };
                    net::write_msg(&mut send, &m).await.map_err(s)?;
                }
                _ = expire.tick() => {
                    // (The poll above decides losses by time, so it runs on this tick too.)
                    // Still nothing decodable (a keyframe lost whole, or slow to come): ask
                    // again now and then, without calling it a loss.
                    if reasm.broken()
                        && reasm.in_flight() == 0
                        && asked.is_none_or(|t| t.elapsed() > Duration::from_secs(2))
                    {
                        asked = Some(Instant::now());
                        let m = Msg::KeyframeRequest { loss: false };
                        net::write_msg(&mut send, &m).await.map_err(s)?;
                    }
                }
                _ = ping.tick() => {
                    let m = Msg::Ping { client_us: now_us() };
                    net::write_msg(&mut send, &m).await.map_err(s)?;
                }
                _ = report.tick() => {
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
/// (say, the last key's release) arrives a few milliseconds late instead of never.
const INPUT_REPEATS: [Duration; 3] = [
    Duration::from_millis(5),
    Duration::from_millis(20),
    Duration::from_millis(60),
];

/// A reliable frame stream's news, for the reassembler.
enum Reliable {
    Coming(u32),
    Failed(u32),
    Frame(wire::Frame),
}

/// A stream from the server: a reliable frame, or niri's events.
async fn read_uni(mut r: quinn::RecvStream, tx: UnboundedSender<Reliable>, on_niri: OnNiri) {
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
    let _ = tx.send(Reliable::Coming(head.frame));
    match r.read_to_end(64 << 20).await {
        Ok(data) => drop(tx.send(Reliable::Frame(wire::Frame { head, data }))),
        Err(_) => drop(tx.send(Reliable::Failed(head.frame))),
    }
}

fn decode_loop(
    codec: u8,
    frames: mpsc::Receiver<(wire::Frame, u64)>,
    slot: Slot,
    stats: Arc<Mutex<Stats>>,
    wake: Box<dyn Fn() + Send>,
    key: UnboundedSender<()>,
) {
    let mut dec = match Decoder::new(codec) {
        Ok(d) => d,
        Err(e) => return eprintln!("glidecast: {e}"),
    };
    stats.lock().unwrap().hardware = dec.hardware();
    // GLIDECAST_RECORD=FILE: the frames as they came, for `--decode-bench`.
    let mut record = std::env::var_os("GLIDECAST_RECORD").and_then(|p| {
        let mut f = std::fs::File::create(p).ok()?;
        std::io::Write::write_all(&mut f, &[codec]).ok()?;
        Some(f)
    });
    // After a decoder error, nothing but a keyframe decodes cleanly.
    let mut need_key = false;
    while let Ok((f, arrived_us)) = frames.recv() {
        if need_key && !f.head.keyframe() {
            continue;
        }
        if let Some(r) = &mut record {
            use std::io::Write;
            let _ = r.write_all(&(f.data.len() as u32).to_le_bytes());
            let _ = r.write_all(&f.data);
        }
        let t = Instant::now();
        match dec.decode(&f.data) {
            Ok(Some(p)) => {
                need_key = false;
                let us = t.elapsed().as_micros() as u32;
                let capture = (!f.head.refine()).then_some(f.head.capture_us);
                let shown = Shown {
                    picture: p,
                    capture_us: capture,
                    server_us: f.head.server_us,
                    arrived_us,
                    decoded_us: now_us(),
                };
                let old = slot.lock().unwrap().replace(shown);
                let mut st = stats.lock().unwrap();
                st.decoded(us);
                if old.is_some() {
                    st.skipped();
                }
                drop(st);
                wake();
            }
            Ok(None) => {}
            Err(e) => {
                eprintln!("glidecast: {e}");
                need_key = true;
                let _ = key.send(());
            }
        }
    }
}

fn hostname() -> String {
    std::env::var("HOSTNAME")
        .or_else(|_| std::env::var("COMPUTERNAME"))
        .unwrap_or_else(|_| "glidecast".into())
}
