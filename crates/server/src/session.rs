//! Arguments, the QUIC endpoint, and one client's session: its control and input streams,
//! and the thread that captures, encodes and sends its video.

use std::net::SocketAddr;
use std::process::exit;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use glidecast_net::{self as net, AuthorizedClients, Identity, quinn};
use glidecast_proto::tiles::Damage;
use glidecast_proto::wire::{
    self, DAMAGE, Fragment, KEYFRAME, Msg, REFINE, ServerStats, StreamKind,
};

use crate::capture::{Capturer, Next};
use crate::clock::now_us;
use crate::encode::{Codec, Encoder, Settings};
use crate::input::{Injector, Keymap};
use crate::pace::Pacer;
use crate::tiles::Tiles;

const USAGE: &str = "usage: glidecast-server [--listen ADDR:PORT] [--output NAME] [--device PATH] \
[--codec hevc|h264|av1] [--rc vbr|cqp|qvbr] [--bitrate KBPS] [--qp N] [--fps N] [--gop N] [--rate MBPS] [--max-rate MBPS] \
[--refine N] [--reliable none|keyframes|all] [--shm] [--keymap LAYOUT[:VARIANT]] \
[--view-only] [--wake-display]\n       glidecast-server pair\n       glidecast-server allow FINGERPRINT [COMMENT]\n       glidecast-server fingerprint";

#[derive(Clone)]
struct Config {
    listen: SocketAddr,
    output: Option<String>,
    device: Option<String>,
    settings: Settings,
    shm: bool,
    keymap: (String, String),
    view_only: bool,
    /// Power the display on (niri) when it goes off while a client is connected.
    wake_display: bool,
    /// Pacing, bit/s: where it starts, how high it may go.
    rate: u64,
    max_rate: u64,
    refine: u32,
    reliable: Reliable,
}

/// Which frames go on reliable streams instead of datagrams.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Reliable {
    None,
    /// A keyframe is hundreds of datagrams: one lost and all of it is wasted, and a client
    /// that never gets one shows nothing. The default.
    Keyframes,
    /// Every frame: for links that lose too much for datagrams (at the cost of a round trip
    /// whenever something is retransmitted).
    All,
}

fn usage() -> ! {
    eprintln!("{USAGE}");
    exit(2);
}

fn die(msg: impl std::fmt::Display) -> ! {
    eprintln!("glidecast-server: {msg}");
    exit(1);
}

fn parse() -> Config {
    let mut c = Config {
        listen: SocketAddr::from(([0u16; 8], wire::DEFAULT_PORT)),
        output: None,
        device: None,
        settings: Settings {
            codec: Codec::Hevc,
            bitrate_kbps: 10_000,
            qp: 24,
            quality: false,
            max_fps: 120,
            gop: 0,
        },
        shm: false,
        keymap: ("us".into(), String::new()),
        view_only: false,
        wake_display: false,
        rate: 10_000_000,
        max_rate: 100_000_000,
        refine: 3,
        reliable: Reliable::Keyframes,
    };
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        let mut val = || args.next().unwrap_or_else(|| usage());
        let num = |v: String| v.parse::<u32>().unwrap_or_else(|_| usage());
        match a.as_str() {
            "--listen" => c.listen = val().parse().unwrap_or_else(|_| usage()),
            "--output" => c.output = Some(val()),
            "--device" => c.device = Some(val()),
            "--codec" => {
                c.settings.codec = match val().as_str() {
                    "hevc" | "h265" => Codec::Hevc,
                    "h264" | "avc" => Codec::H264,
                    "av1" => Codec::Av1,
                    _ => usage(),
                }
            }
            "--bitrate" => c.settings.bitrate_kbps = num(val()),
            "--rc" => match val().as_str() {
                "qvbr" => c.settings.quality = true,
                "vbr" => c.settings.quality = false,
                "cqp" => c.settings.bitrate_kbps = 0,
                _ => usage(),
            },
            "--qp" => c.settings.qp = num(val()),
            "--fps" => c.settings.max_fps = num(val()).max(1),
            "--gop" => c.settings.gop = num(val()),
            "--rate" => c.rate = u64::from(num(val()).max(1)) * 1_000_000,
            "--max-rate" => c.max_rate = u64::from(num(val()).max(1)) * 1_000_000,
            "--refine" => c.refine = num(val()),
            "--reliable" => {
                c.reliable = match val().as_str() {
                    "none" => Reliable::None,
                    "keyframes" => Reliable::Keyframes,
                    "all" => Reliable::All,
                    _ => usage(),
                }
            }
            "--shm" => c.shm = true,
            "--keymap" => {
                let v = val();
                let (l, v) = v.split_once(':').unwrap_or((&v, ""));
                c.keymap = (l.into(), v.into());
            }
            "--view-only" => c.view_only = true,
            "--wake-display" => c.wake_display = true,
            _ => usage(),
        }
    }
    c
}

pub fn main() {
    let dir = net::config_dir();
    let mut args = std::env::args().skip(1).peekable();
    match args.peek().map(String::as_str) {
        Some("allow") => {
            args.next();
            let fp = args.next().unwrap_or_else(|| usage());
            let comment = args.collect::<Vec<_>>().join(" ");
            let fp = net::normalize(&fp);
            if fp.len() != 64 {
                die("a fingerprint is 64 hex digits");
            }
            let auth = AuthorizedClients(dir.join("authorized_clients"));
            if !auth.contains(&fp) {
                auth.add(&fp, &comment).unwrap_or_else(|e| die(e));
            }
            println!("allowed {fp}");
            return;
        }
        Some("pair") => {
            // Arm pairing for the running server; wait until it is used or expires.
            let pin = net::pair::arm(&dir).unwrap_or_else(|e| die(e));
            println!(
                "PIN {pin}: on the client, glidecast --pair THIS-HOST (within {} s)",
                net::pair::ARMED_FOR.as_secs()
            );
            let start = std::time::Instant::now();
            while net::pair::armed(&dir).is_some() && start.elapsed() < net::pair::ARMED_FOR {
                std::thread::sleep(Duration::from_millis(250));
            }
            if net::pair::armed(&dir).is_some() {
                net::pair::disarm(&dir);
                die("nobody paired; run it again for a new PIN");
            }
            println!("pairing over (the server's log says whether a client paired)");
            return;
        }
        Some("fingerprint") => {
            let id = Identity::load_or_create(&dir, "server").unwrap_or_else(|e| die(e));
            println!("{}", id.fingerprint());
            return;
        }
        _ => {}
    }
    let config = parse();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(serve(config, dir));
}

async fn serve(config: Config, dir: std::path::PathBuf) {
    let id = Identity::load_or_create(&dir, "server").unwrap_or_else(|e| die(e));
    let server_fp = id.fingerprint();
    eprintln!("glidecast-server: fingerprint {server_fp}");
    let socket = net::udp_socket(config.listen).unwrap_or_else(|e| die(e));
    let endpoint = quinn::Endpoint::new(
        quinn::EndpointConfig::default(),
        Some(net::server_config(id).unwrap_or_else(|e| die(e))),
        socket,
        Arc::new(quinn::TokioRuntime),
    )
    .unwrap_or_else(|e| die(e));
    eprintln!("glidecast-server: listening on {}", config.listen);
    let auth = Arc::new(AuthorizedClients(dir.join("authorized_clients")));
    let current: Current = Arc::default();

    let mut stop = std::pin::pin!(tokio::signal::ctrl_c());
    let mut term =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).unwrap();
    loop {
        let incoming = tokio::select! {
            i = endpoint.accept() => match i { Some(i) => i, None => break },
            _ = &mut stop => break,
            _ = term.recv() => break,
        };
        let (config, auth, current) = (config.clone(), auth.clone(), current.clone());
        let (dir, server_fp) = (dir.clone(), server_fp.clone());
        tokio::spawn(async move {
            let remote = incoming.remote_address();
            let conn = match incoming.await {
                Ok(c) => c,
                Err(e) => return eprintln!("glidecast-server: {remote}: handshake: {e}"),
            };
            let fp = net::peer_fingerprint(&conn).unwrap_or_default();
            if !auth.contains(&fp)
                && let Some(pin) = net::pair::armed(&dir)
            {
                // Pairing armed (glidecast-server pair): this client may prove the PIN.
                match pair(&conn, &pin, &fp, &server_fp).await {
                    Ok(()) => {
                        let _ = auth.add_paired(&fp, &format!("paired from {remote}"));
                        eprintln!("glidecast-server: {remote}: client {fp} paired");
                        conn.close(0u32.into(), b"paired");
                    }
                    Err(e) => {
                        eprintln!("glidecast-server: {remote}: pairing failed: {e}");
                        conn.close(1u32.into(), format!("pairing failed: {e}").as_bytes());
                    }
                }
                net::pair::disarm(&dir);
                return;
            }
            if !auth.contains(&fp) {
                eprintln!(
                    "glidecast-server: {remote}: refused client {fp}; to let it in: \
                     glidecast-server allow {fp}"
                );
                conn.close(1u32.into(), format!("not authorized: {fp}").as_bytes());
                return;
            }
            eprintln!("glidecast-server: {remote}: client {fp}");
            if let Err(e) = session(conn.clone(), config, current).await {
                eprintln!("glidecast-server: {remote}: {e}");
                conn.close(2u32.into(), e.as_bytes());
            } else {
                eprintln!("glidecast-server: {remote}: gone");
            }
        });
    }
    // Stop whoever is connected, and let their threads finish.
    if let Some((conn, shared)) = current.lock().unwrap().take() {
        shared.stop.store(true, Ordering::Relaxed);
        conn.close(0u32.into(), b"server stopping");
    }
    endpoint.wait_idle().await;
    tokio::time::sleep(Duration::from_millis(200)).await;
}

/// A client not yet let in pairs: its control stream starts with a Pair, not a Hello.
async fn pair(
    conn: &quinn::Connection,
    pin: &str,
    fp: &str,
    server_fp: &str,
) -> Result<(), String> {
    let (mut send, mut recv) = tokio::time::timeout(Duration::from_secs(10), conn.accept_bi())
        .await
        .map_err(|_| "no control stream")?
        .map_err(|e| e.to_string())?;
    let mut kind = [0];
    recv.read_exact(&mut kind)
        .await
        .map_err(|e| e.to_string())?;
    let first = tokio::time::timeout(Duration::from_secs(10), net::read_msg(&mut recv))
        .await
        .map_err(|_| "nothing said")?
        .map_err(|e| e.to_string())?;
    let Some(Msg::Pair { data }) = first else {
        return Err("not authorized, and not pairing".into());
    };
    tokio::time::timeout(
        Duration::from_secs(30),
        net::pair::server(conn, &mut send, &mut recv, &data, pin, fp, server_fp),
    )
    .await
    .map_err(|_| "pairing took too long")?
}

/// The connected client, if any, and its session's state.
type Current = Arc<Mutex<Option<(quinn::Connection, Arc<Shared>)>>>;

/// What the session's tasks and its video thread share.
#[derive(Default)]
struct Shared {
    stop: AtomicBool,
    /// The client reported a loss (pacing slows down).
    loss: AtomicBool,
    keyframe: AtomicBool,
    /// When the client was last heard from (`now_us`): its pings come every 500 ms.
    heard_us: Arc<AtomicU64>,
    /// The client asked for a keyframe of the overview (stream 1).
    overview_key: AtomicBool,
    /// The most the client lets the video use, kbit/s (Config: a data saver); 0, no cap.
    cap_kbps: AtomicU32,
    stats: Mutex<Accum>,
    /// Bytes of lossless tiles sent (the tiles thread counts them).
    tile_bytes: Arc<AtomicU64>,
    /// The client's latest viewport (source x, y, w, h; pixels w, h), not yet applied.
    view: Mutex<Option<ViewRequest>>,
    /// niri's active workspace on the captured output (0: not known), for the picture
    /// cache (feature::STASH; the niri events task keeps it).
    workspace: Arc<AtomicU64>,
    /// Ends the capture thread's wait at once (a workspace switch, a new viewport).
    bell: std::sync::OnceLock<crate::capture::Bell>,
    /// Strip drags (feature::STRIP): agreed, and when each movement went to niri (the
    /// input thread writes, the video thread tags frames with what they show).
    strip_on: AtomicBool,
    strip: Arc<Mutex<glidecast_proto::strip::Log>>,
    /// Loss repair (feature::REPAIR), if agreed, and the pacer that does it (the datagram
    /// task hands it the client's nacks).
    repair: std::sync::OnceLock<crate::pace::Repair>,
    /// When input last came from the client (`now_us`; 0: never): frames follow it at the
    /// full rate, background motion without it at [`QUIET_FPS`].
    input_us: Arc<AtomicU64>,
    pacer: std::sync::OnceLock<Arc<Pacer>>,
}

impl Shared {
    fn ring(&self) {
        if let Some(b) = self.bell.get() {
            b.ring();
        }
    }
}

/// A client's viewport: the desktop region (x, y, w, h) and its size in pixels.
type ViewRequest = ([u32; 4], (u32, u32));

#[derive(Default)]
struct Accum {
    frames: u32,
    bytes: u32,
    keyframes: u32,
    capture_us: u64,
    encode_us: u64,
    rate: u64,
    target: u64,
}

impl Accum {
    fn take(&mut self) -> ServerStats {
        let (rate, target) = (self.rate, self.target);
        let a = std::mem::replace(
            self,
            Accum {
                rate,
                target,
                ..Default::default()
            },
        );
        let n = u64::from(a.frames.max(1));
        ServerStats {
            frames: a.frames,
            bytes: a.bytes,
            capture_us: (a.capture_us / n) as u32,
            encode_us: (a.encode_us / n) as u32,
            keyframes: a.keyframes,
            rate_kbps: (a.rate / 1000) as u32,
            target_kbps: (a.target / 1000) as u32,
            tile_bytes: 0,
            display_off: 0,
        }
    }
}

async fn session(conn: quinn::Connection, config: Config, current: Current) -> Result<(), String> {
    let (mut send, mut recv) = tokio::time::timeout(Duration::from_secs(10), conn.accept_bi())
        .await
        .map_err(|_| "no control stream")?
        .map_err(|e| e.to_string())?;
    let mut kind = [0];
    recv.read_exact(&mut kind)
        .await
        .map_err(|e| e.to_string())?;
    if StreamKind::from_u8(kind[0]) != Some(StreamKind::Control) {
        return Err("the first stream is not control".into());
    }
    let hello = net::read_msg(&mut recv).await.map_err(|e| e.to_string())?;
    let Some(Msg::Hello {
        version,
        codecs,
        name,
        features,
        refresh_hz,
    }) = hello
    else {
        return Err("expected Hello".into());
    };
    if version != wire::VERSION {
        let message = format!(
            "protocol version {version}; this server speaks {}",
            wire::VERSION
        );
        let _ = net::write_msg(
            &mut send,
            &Msg::Error {
                message: message.clone(),
            },
        )
        .await;
        return Err(message);
    }
    // The codec asked for (--codec), else HEVC, else H.264: whichever the client decodes.
    let mut config = config;
    if let Some(c) = [config.settings.codec, Codec::Hevc, Codec::H264]
        .into_iter()
        .find(|c| codecs & c.wire() != 0)
    {
        config.settings.codec = c;
    }
    if codecs & config.settings.codec.wire() == 0 {
        let message = format!(
            "the client can't decode {}",
            wire::codec::name(config.settings.codec.wire())
        );
        let _ = net::write_msg(
            &mut send,
            &Msg::Error {
                message: message.clone(),
            },
        )
        .await;
        return Err(message);
    }
    eprintln!("glidecast-server: client says it is {name:?}");

    // A new client replaces the old one.
    let shared = Arc::new(Shared::default());
    if let Some((old, s)) = current
        .lock()
        .unwrap()
        .replace((conn.clone(), shared.clone()))
    {
        s.stop.store(true, Ordering::Relaxed);
        old.close(3u32.into(), b"another client connected");
    }

    // No more frames a second than the client's display shows (the output's own rate caps
    // it too, in the video thread).
    if refresh_hz > 0 {
        config.settings.max_fps = config.settings.max_fps.min(u32::from(refresh_hz));
    }

    // An overview stream, if the client takes one.
    let overview = features & wire::feature::OVERVIEW != 0;
    // Lossless tiles over the video, if the client takes them (GLIDECAST_LOSSLESS=0 here
    // turns them off, to compare).
    let lossless = features & wire::feature::LOSSLESS != 0
        && std::env::var_os("GLIDECAST_LOSSLESS").is_none_or(|v| v != "0");
    // Scrolled content keeps its tiles (GLIDECAST_SCROLL=0 here: never).
    let scroll = lossless
        && features & wire::feature::SCROLL != 0
        && std::env::var_os("GLIDECAST_SCROLL").is_none_or(|v| v != "0");
    // Lost video datagrams repaired, if the client can (GLIDECAST_REPAIR=off here: never).
    let repair = Some(crate::pace::Repair::from_env())
        .filter(|r| features & wire::feature::REPAIR != 0 && *r != crate::pace::Repair::Off);
    if let Some(r) = repair {
        let _ = shared.repair.set(r);
    }
    // The capture side starts here: the output's size answers the Hello.
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
    // The video thread's announcements (a new viewport's StreamStart) for the control stream.
    let (starts_tx, mut starts_rx) = tokio::sync::mpsc::unbounded_channel::<Msg>();
    let video = {
        let (conn, shared, config) = (conn.clone(), shared.clone(), config.clone());
        let rt = tokio::runtime::Handle::current();
        thread::Builder::new()
            .name("video".into())
            .spawn(move || {
                video(
                    conn, shared, config, ready_tx, rt, starts_tx, overview, lossless, scroll,
                )
            })
            .unwrap()
    };
    let (width, height, output) = ready_rx.await.map_err(|_| "capture failed to start")??;
    // Input datagrams if the client offers them; niri through us if it asks and we find it.
    let niri = (features & wire::feature::WINDOW_MANAGER != 0)
        .then(crate::wm::socket)
        .flatten();
    // The picture cache per workspace, with tiles that scroll and niri to say when it
    // switches (GLIDECAST_STASH=0 here: never).
    let stash = scroll
        && niri.is_some()
        && features & wire::feature::STASH != 0
        && std::env::var_os("GLIDECAST_STASH").is_none_or(|v| v != "0");
    // The clipboard, if the client takes it and the desktop's is reachable
    // (GLIDECAST_CLIPBOARD=0 here: never).
    let clip = (features & wire::feature::CLIPBOARD != 0
        && std::env::var_os("GLIDECAST_CLIPBOARD").is_none_or(|v| v != "0"))
    .then(|| {
        crate::clipboard::attach()
            .inspect_err(|e| eprintln!("glidecast-server: no clipboard: {e}"))
            .ok()
    })
    .flatten();
    // The desktop's notifications, if the client takes them and the session bus lets us
    // watch (GLIDECAST_NOTIFY=0 here: never).
    let notes = if features & wire::feature::NOTIFY != 0
        && std::env::var_os("GLIDECAST_NOTIFY").is_none_or(|v| v != "0")
    {
        crate::notify::attach()
            .await
            .inspect_err(|e| eprintln!("glidecast-server: no notifications: {e}"))
            .ok()
    } else {
        None
    };
    // Sideways swipes drag niri's strip, if the client does them and niri is there to drag
    // (GLIDECAST_STRIP=0 here: never).
    let strip = niri.is_some()
        && !config.view_only
        && features & wire::feature::STRIP != 0
        && std::env::var_os("GLIDECAST_STRIP").is_none_or(|v| v != "0");
    shared.strip_on.store(strip, Ordering::Relaxed);
    let features = features & (wire::feature::INPUT_DATAGRAMS | wire::feature::OVERVIEW)
        | if notes.is_some() {
            wire::feature::NOTIFY
        } else {
            0
        }
        | if strip { wire::feature::STRIP } else { 0 }
        | if repair.is_some() {
            wire::feature::REPAIR
        } else {
            0
        }
        | if clip.is_some() {
            wire::feature::CLIPBOARD
        } else {
            0
        }
        | if lossless { wire::feature::LOSSLESS } else { 0 }
        | if scroll { wire::feature::SCROLL } else { 0 }
        | if stash { wire::feature::STASH } else { 0 }
        | if niri.is_some() {
            wire::feature::WINDOW_MANAGER
        } else {
            0
        };
    let welcome = Msg::Welcome {
        version: wire::VERSION,
        width,
        height,
        name: output.clone(),
        features,
        mac: crate::host::lan_mac(),
    };
    net::write_msg(&mut send, &welcome)
        .await
        .map_err(|e| e.to_string())?;
    let start = Msg::StreamStart {
        stream: 0,
        codec: config.settings.codec.wire(),
        width,
        height,
        source: [0, 0, width, height],
        from_frame: 0,
    };
    net::write_msg(&mut send, &start)
        .await
        .map_err(|e| e.to_string())?;

    // The output's display power (DPMS), where the kernel says it.
    let power = crate::display::Power::find(&output);
    let mut display_off = false;
    let output_name = output.clone();

    // Input: from its stream and, if agreed, from datagrams (sequence-numbered, each event
    // applied once and in order), injected on a thread of its own.
    let clip_out;
    let notes_out;
    let (input, input_datagrams) = {
        let (tx, rx) = mpsc::channel();
        if !config.view_only {
            let keymap = config.keymap.clone();
            let heard = shared.heard_us.clone();
            let strip_log = strip.then(|| shared.strip.clone());
            let strip_bell = shared.clone();
            // xkb's state isn't Send: everything input is made on its own thread.
            thread::spawn(move || {
                let inj = Keymap::new(&keymap.0, &keymap.1).and_then(|km| {
                    let real = crate::display::Power::physical(&output);
                    Injector::new(&output, (width, height), km, real)
                });
                match inj {
                    Ok(mut inj) => {
                        if strip_log.is_some() {
                            inj.strip_began = Some(Box::new(move || strip_bell.ring()));
                        }
                        inj.strip = strip_log;
                        inj.run(rx, heard)
                    }
                    Err(e) => eprintln!("glidecast-server: input: {e}"),
                }
            });
        } else {
            drop(rx);
        }
        // The client's streams: input, and its clipboard's (if agreed).
        let stream = {
            let (conn, tx) = (conn.clone(), tx.clone());
            let input_us = shared.input_us.clone();
            let to_desktop = clip.as_ref().map(|c| c.to_desktop.clone());
            tokio::spawn(async move {
                while let Ok(mut r) = conn.accept_uni().await {
                    let mut kind = [0];
                    if r.read_exact(&mut kind).await.is_err() {
                        continue;
                    }
                    match StreamKind::from_u8(kind[0]) {
                        Some(StreamKind::Input) => {
                            let (tx, input_us) = (tx.clone(), input_us.clone());
                            tokio::spawn(async move {
                                while let Ok(Some(m)) = net::read_msg(&mut r).await {
                                    input_us.store(now_us(), Ordering::Relaxed);
                                    let _ = tx.send(m); // view-only: nobody listens
                                }
                            });
                        }
                        Some(StreamKind::Clipboard) => {
                            let Some(to) = to_desktop.clone() else {
                                continue;
                            };
                            tokio::spawn(async move {
                                while let Ok(Some(m)) =
                                    net::read_msg_max(&mut r, wire::MAX_CLIPBOARD).await
                                {
                                    if let Msg::Clipboard { mime, data } = m {
                                        let _ = to.send((mime, data));
                                    }
                                }
                            });
                        }
                        _ => {}
                    }
                }
            })
        };
        // The desktop's copies to the client, on a stream of ours.
        clip_out = clip.map(|mut c| {
            let conn = conn.clone();
            tokio::spawn(async move {
                let mut out = None;
                while let Some((mime, data)) = c.from_desktop.recv().await {
                    if out.is_none() {
                        let Ok(mut s) = conn.open_uni().await else {
                            break;
                        };
                        if s.write_all(&[StreamKind::Clipboard as u8]).await.is_err() {
                            break;
                        }
                        out = Some(s);
                    }
                    let m = Msg::Clipboard { mime, data };
                    if net::write_msg(out.as_mut().unwrap(), &m).await.is_err() {
                        break;
                    }
                }
                drop(c); // detached: copies wait for the next client
            })
        });
        // The desktop's notifications, on a stream of ours opened with the first.
        notes_out = notes.map(|mut n| {
            let conn = conn.clone();
            tokio::spawn(async move {
                let mut out = None;
                while let Some(m) = n.rx.recv().await {
                    if out.is_none() {
                        let Ok(mut s) = conn.open_uni().await else {
                            break;
                        };
                        if s.write_all(&[StreamKind::Notifications as u8])
                            .await
                            .is_err()
                        {
                            break;
                        }
                        out = Some(s);
                    }
                    if net::write_msg(out.as_mut().unwrap(), &m).await.is_err() {
                        break;
                    }
                }
                drop(n); // detached: notifications wait for the next client
            })
        });
        let conn = conn.clone();
        let heard = shared.heard_us.clone();
        let shared_dg = shared.clone();
        let datagrams = tokio::spawn(async move {
            let mut events = wire::InputReceiver::default();
            while let Ok(d) = conn.read_datagram().await {
                if d.first() == Some(&wire::datagram::NACK) {
                    match glidecast_proto::repair::read_nacks(&d) {
                        Ok(n) => {
                            if let Some(p) = shared_dg.pacer.get() {
                                p.resend(&n);
                            }
                        }
                        Err(e) => eprintln!("glidecast-server: bad nack datagram: {e}"),
                    }
                    continue;
                }
                if d.first() != Some(&wire::datagram::INPUT) {
                    continue;
                }
                heard.store(now_us(), Ordering::Relaxed);
                shared_dg.input_us.store(now_us(), Ordering::Relaxed);
                match events.accept(&d) {
                    Ok(ms) => {
                        for m in ms {
                            // A viewport in an input datagram: clients up to 412289d put
                            // control messages queued behind input there. Taken all the same.
                            if let Msg::Viewport {
                                source,
                                width,
                                height,
                            } = m
                            {
                                *shared_dg.view.lock().unwrap() = Some((source, (width, height)));
                                shared_dg.ring();
                                continue;
                            }
                            let _ = tx.send(m);
                        }
                    }
                    Err(e) => eprintln!("glidecast-server: bad input datagram: {e}"),
                }
            }
            if events.missed > 0 {
                eprintln!(
                    "glidecast-server: {} input events lost (beyond the repeats)",
                    events.missed
                );
            }
        });
        (stream, datagrams)
    };

    // niri's events to the client, and its requests to niri.
    let niri_events = niri.clone().map(|path| {
        let conn = conn.clone();
        let track = stash.then(|| {
            let shared = shared.clone();
            let on: crate::wm::OnWorkspace = Box::new(move |id| {
                shared.workspace.store(id, Ordering::Relaxed);
                shared.ring();
            });
            (output_name.clone(), on)
        });
        tokio::spawn(async move {
            if let Err(e) = crate::wm::events(path, conn, track).await {
                eprintln!("glidecast-server: niri events: {e}");
            }
        })
    });
    let mut niri_requests = niri.map(crate::wm::Requests::new);

    // Control: pings, keyframe requests, config, stats both ways (read by a task of its own:
    // reading in the select below would lose a message half read when another branch won).
    let mut msgs = net::reader(recv);
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    shared.heard_us.store(now_us(), Ordering::Relaxed);
    let result = loop {
        tokio::select! {
            m = msgs.recv() => { let m = m.unwrap_or(Ok(None)); if let Ok(Some(_)) = &m {
                shared.heard_us.store(now_us(), Ordering::Relaxed);
            } match m {
                Ok(Some(Msg::Ping { client_us })) => {
                    let pong = Msg::Pong { client_us, server_us: now_us() };
                    if let Err(e) = net::write_msg(&mut send, &pong).await {
                        break Err(e.to_string());
                    }
                }
                Ok(Some(Msg::KeyframeRequest { loss, stream })) => {
                    if stream == wire::STREAM_OVERVIEW {
                        shared.overview_key.store(true, Ordering::Relaxed);
                    } else {
                        shared.keyframe.store(true, Ordering::Relaxed);
                    }
                    if loss {
                        shared.loss.store(true, Ordering::Relaxed);
                    }
                }
                Ok(Some(Msg::Config { bitrate_kbps, .. })) => {
                    // A cap (0 lifts it): the bitrate still follows the link, under it.
                    shared.cap_kbps.store(bitrate_kbps, Ordering::Relaxed);
                }
                Ok(Some(Msg::NiriRequest(json))) => {
                    let reply = match &mut niri_requests {
                        Some(n) if crate::wm::allowed(&json, config.view_only) => n.ask(&json).await,
                        Some(_) => crate::wm::error("not allowed by glidecast-server"),
                        None => crate::wm::error("no niri here"),
                    };
                    if let Err(e) = net::write_msg(&mut send, &Msg::NiriReply(reply)).await {
                        break Err(e.to_string());
                    }
                }
                Ok(Some(Msg::Viewport { source, width, height })) => {
                    *shared.view.lock().unwrap() = Some((source, (width, height)));
                    shared.ring();
                }
                Ok(Some(Msg::ClientStats(s))) => {
                    if s.lost > 0 {
                        shared.loss.store(true, Ordering::Relaxed);
                    }
                    if std::env::var_os("GLIDECAST_VERBOSE").is_some() {
                        eprintln!("glidecast-server: client {s:?}");
                    }
                }
                Ok(Some(_)) => {}
                Ok(None) => break Ok(()),
                Err(_) if conn.close_reason().is_some() => break Ok(()),
                Err(e) => break Err(e.to_string()),
            }},
            Some(m) = starts_rx.recv() => {
                if let Err(e) = net::write_msg(&mut send, &m).await {
                    break Err(e.to_string());
                }
            }
            _ = tick.tick() => {
                let mut s = shared.stats.lock().unwrap().take();
                s.tile_bytes = shared.tile_bytes.swap(0, Ordering::Relaxed) as u32;
                // The display powered off (an idle daemon): the client says so instead of
                // showing a frozen picture; --wake-display powers it on again.
                let off = power.as_ref().is_some_and(crate::display::Power::off);
                if off != display_off {
                    display_off = off;
                    eprintln!(
                        "glidecast-server: {output_name}'s display is {}",
                        if off { "off" } else { "on" }
                    );
                    if off && config.wake_display {
                        crate::display::wake().await;
                    }
                }
                s.display_off = off as u32;
                if net::write_msg(&mut send, &Msg::ServerStats(s)).await.is_err() {
                    break Ok(());
                }
            }
            _ = conn.closed() => break Ok(()),
        }
    };
    shared.stop.store(true, Ordering::Relaxed);
    input.abort();
    if let Some(t) = niri_events {
        t.abort();
    }
    input_datagrams.abort();
    if let Some(t) = clip_out {
        t.abort();
    }
    if let Some(t) = notes_out {
        t.abort();
    }
    let _ = tokio::task::spawn_blocking(move || video.join()).await;
    let mut cur = current.lock().unwrap();
    if cur.as_ref().is_some_and(|(_, s)| Arc::ptr_eq(s, &shared)) {
        *cur = None;
    }
    result
}

type Ready = tokio::sync::oneshot::Sender<Result<(u32, u32, String), String>>;

/// The video thread: capture, encode, send, until the session stops.
/// The capture and encode pipeline the last session left, and when: the next client within
/// [`WARM_FOR`] (a reconnect) takes it over instead of starting the compositor connection,
/// buffers and encoder again.
struct Warm {
    cap: Capturer,
    enc: Encoder,
    since: Instant,
}

static WARM: Mutex<Option<Warm>> = Mutex::new(None);
const WARM_FOR: Duration = Duration::from_secs(60);

/// Keep the pipeline for the next client; drop it after a while if none comes.
fn keep_warm(cap: Capturer, enc: Encoder) {
    let since = Instant::now();
    *WARM.lock().unwrap() = Some(Warm { cap, enc, since });
    thread::spawn(move || {
        thread::sleep(WARM_FOR);
        let mut w = WARM.lock().unwrap();
        if w.as_ref().is_some_and(|w| w.since == since) {
            *w = None;
        }
    });
}

#[allow(clippy::too_many_arguments)]
fn video(
    conn: quinn::Connection,
    shared: Arc<Shared>,
    mut config: Config,
    ready: Ready,
    rt: tokio::runtime::Handle,
    starts: tokio::sync::mpsc::UnboundedSender<Msg>,
    overview_ok: bool,
    lossless: bool,
    scroll: bool,
) {
    let warm = WARM
        .lock()
        .unwrap()
        .take()
        .filter(|w| w.since.elapsed() < WARM_FOR && w.enc.codec() == config.settings.codec);
    let started = (|| {
        if let Some(Warm {
            mut cap,
            mut enc,
            since,
        }) = warm
        {
            let (w, h) = cap.size()?;
            if let Some(hz) = cap.refresh_hz() {
                config.settings.max_fps = config.settings.max_fps.min(hz);
            }
            enc.set_bitrate(config.settings.bitrate_kbps);
            enc.set_view(None);
            enc.request_keyframe();
            eprintln!(
                "glidecast-server: capturing {} ({w}x{h}) again, the pipeline kept from {} ms ago",
                cap.output_name,
                since.elapsed().as_millis()
            );
            return Ok((cap, enc, w, h));
        }
        let mut cap = Capturer::new(
            config.output.as_deref(),
            config.device.as_deref(),
            config.shm,
        )?;
        let (w, h) = cap.size()?;
        if let Some(hz) = cap.refresh_hz() {
            config.settings.max_fps = config.settings.max_fps.min(hz);
        }
        let enc = Encoder::new(&cap.render_node, config.settings)?;
        eprintln!(
            "glidecast-server: capturing {} ({w}x{h}) by {} on {}, up to {} fps",
            cap.output_name,
            if cap.is_shm() { "shm" } else { "dmabuf" },
            cap.render_node,
            config.settings.max_fps,
        );
        Ok::<_, String>((cap, enc, w, h))
    })();
    let (mut cap, mut enc, w, h) = match started {
        Ok(s) => s,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    let _ = shared.bell.set(cap.bell());
    let _ = ready.send(Ok((w, h, cap.output_name.clone())));
    // One refresh of the output: a picture presented at P was drawn about this long before.
    let frame_us = 1_000_000 / u64::from(cap.refresh_hz().unwrap_or(60).max(1));
    let verbose = std::env::var_os("GLIDECAST_VERBOSE").is_some();
    // GLIDECAST_FRAME_LOG=1: a line per frame encoded (its size, the QP offset, ...).
    let frame_log = std::env::var_os("GLIDECAST_FRAME_LOG").is_some();
    let log_t0 = now_us();
    // Lossless tiles: still regions sent exactly (tiles.rs). The video under them then needs
    // no sharpening: no refinements.
    let mut tiles = lossless.then(|| {
        Tiles::new(
            conn.clone(),
            rt.clone(),
            (w, h),
            shared.tile_bytes.clone(),
            scroll,
        )
    });
    if tiles.is_some() {
        config.refine = 0;
    }
    // The desktop region the main stream shows (the viewport), and the last frame id sent.
    let mut view_src = [0, 0, w, h];
    let mut last_id: Option<u32> = None;
    // Whether the pipeline is still good for the next client when this one goes.
    let mut healthy = true;
    // The first frame, and one for each new keyframe request, is captured at once, not when
    // something on the screen next changes: a client with nothing to show mustn't wait for
    // the desktop to move.
    let mut want_now = true;
    // The output size of the current viewport, if any.
    let mut view_out: Option<(u32, u32)> = None;
    let mut asked_before = false;

    let stop = || shared.stop.load(Ordering::Relaxed);
    let pacer = Pacer::new(conn.clone(), config.rate, config.max_rate);
    if let Some(&how) = shared.repair.get() {
        pacer.repair(how);
    }
    let _ = shared.pacer.set(pacer.clone());
    // On a weak link, less in order (degrade.rs): the overview, then the frame rate (the
    // capture interval), then the resolution (the view's size).
    let mut ladder = crate::degrade::Ladder::new(config.settings.max_fps);
    let mut interval = Duration::from_secs(1) / ladder.fps();
    // The client's last viewport, applied again when the ladder changes the resolution.
    let mut asked_view: Option<ViewRequest> = None;
    // The share of the view that changed lately (smoothed), and the frame rate of background
    // motion without input (GLIDECAST_QUIET_FPS, 30; 0: the full rate always).
    let mut moving = 1.0;
    let quiet_fps: u32 = std::env::var("GLIDECAST_QUIET_FPS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(QUIET_FPS);
    let mut view_scale = 1.0;
    // A refinement waits this long for the screen to stay still.
    let still = Duration::from_millis(120);
    // The last capture (for the frame rate cap), and the last frame encoded, captured or
    // refined (refinements wait for the screen to have been still since then).
    let mut last = Instant::now() - interval;
    let mut encoded_at = Instant::now();
    let mut id: u32 = 0;
    // What the encoder runs at now (follows the link, see below).
    let mut encoding = config.settings.bitrate_kbps;
    // The focused window gets GLIDECAST_FOCUS_QP (6) better than the rest, where niri's
    // focus ring shows it (focus.rs); looked for again every 250 ms and when the focus moves.
    let focus_qp: i32 = std::env::var("GLIDECAST_FOCUS_QP")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(6);
    let focus = (focus_qp > 0)
        .then(crate::wm::socket)
        .flatten()
        .map(|p| crate::focus::watch(p, cap.output_name.clone()));
    if verbose && focus.is_some() && cap.flipped() {
        eprintln!("glidecast-server: focus: the output is upside down in its buffers (Flipped180)");
    }
    let mut focus_at: Option<[u32; 4]> = None;
    // How much of a strip drag each frame really shows (shift.rs).
    let mut shift = crate::shift::Tracker::new((w, h));
    let strip_dump = std::env::var("GLIDECAST_STRIP_DUMP").ok();
    let mut focus_looked: Option<(crate::focus::Tile, Instant)> = None;
    let mut refine = 0;
    let mut max = 1200;
    let mut key_sent: Option<Instant> = None;
    // Bytes of reliable frames sent and not yet acknowledged.
    let unacked = Arc::new(AtomicU64::new(0));
    const UNACKED_MAX: u64 = 256 << 10;
    let mut key_settle = Duration::ZERO;
    // Times capture skipped to the newest picture because the link was behind.
    let mut skipped = 0u64;
    let mut last_skip_log = Instant::now() - Duration::from_secs(60);
    // The overview (stream 1), made when the view first leaves the whole desktop.
    let mut ov: Option<Overview> = None;
    // The picture cache (feature::STASH): the workspace shown, and while niri switches
    // away from it, when the switch began and when a frame last changed most of the screen
    // (its animation); it is over once that stops.
    let mut ws_now = 0u64;
    let mut switch: Option<(Instant, Instant)> = None;
    let settle_at = |(since, big): (Instant, Instant)| {
        (big + SETTLE_QUIET)
            .max(since + SETTLE_QUIET)
            .min(since + SETTLE_MAX)
    };
    let out = Out {
        conn: conn.clone(),
        pacer: pacer.clone(),
        rt: rt.clone(),
        unacked: unacked.clone(),
        reliable: config.reliable,
    };
    while !stop() {
        if shared.loss.swap(false, Ordering::Relaxed) {
            pacer.loss();
        }
        // niri moved the output to another workspace: both sides put the tiles away and
        // take out the new one's; once its animation is over, say which are exact.
        if let Some(t) = &mut tiles {
            let ws = shared.workspace.load(Ordering::Relaxed);
            if ws != ws_now {
                if ws_now != 0
                    && ws != 0
                    && let Some(f) = last_id
                {
                    let hold = t.stash(f, ws_now, ws);
                    if std::env::var_os("GLIDECAST_VERBOSE").is_some() {
                        eprintln!(
                            "glidecast-server: stash: workspace {ws_now} -> {ws} after frame {f}{}",
                            if hold { ", shown from the cache" } else { "" }
                        );
                    }
                    let now = Instant::now();
                    switch = Some((now, now));
                }
                ws_now = ws;
            }
            if let Some(sw) = switch
                && Instant::now() >= settle_at(sw)
            {
                switch = None;
                if let Some(f) = last_id {
                    t.settle(&cap, f);
                }
            }
        }
        // Don't capture faster than the link drains: what waits in the pacer, or in a
        // reliable frame not yet acknowledged, is latency.
        let held = Instant::now();
        while (pacer.backlog_time() > interval
            || (unacked.load(Ordering::Relaxed) > UNACKED_MAX
                && held.elapsed() < Duration::from_secs(2)))
            && !stop()
        {
            thread::sleep(Duration::from_millis(1));
        }
        let held_for = held.elapsed();
        ladder.held(held_for);
        if let Some(step) = ladder.tick(Instant::now(), ov.as_ref().is_some_and(|o| o.active)) {
            eprintln!(
                "glidecast-server: weak link: {}",
                crate::degrade::Ladder::describe(step)
            );
            interval = Duration::from_secs(1) / ladder.fps();
            if let Some(o) = &mut ov {
                o.fps = step.overview_fps;
            }
            if step.scale != view_scale {
                let mut v = shared.view.lock().unwrap();
                if v.is_none() {
                    *v = Some(asked_view.unwrap_or(([0, 0, w, h], (w, h))));
                }
            }
        }
        // Held back for a frame or more: what the compositor copied meanwhile is old (the start
        // of an animation that has moved on, say). State, not a stream: skip to the screen as
        // it is now rather than send the queue's oldest picture.
        let behind = held.elapsed();
        let skip = behind > interval * 2 && !stop();
        let did = match skip.then(|| cap.skip_to_now(&stop)) {
            Some(Ok(did)) => did,
            None => false,
            Some(Err(e)) => {
                eprintln!("glidecast-server: capture: {e}");
                conn.close(2u32.into(), format!("capture: {e}").as_bytes());
                healthy = false;
                break;
            }
        };
        // A new viewport: crop to it (free), at the client's pixel size or less (a new size
        // restarts the encoder: not for changes under a tenth), announced with the first
        // frame id it applies to, and a frame of it at once.
        if let Some((source, want)) = shared.view.lock().unwrap().take() {
            asked_view = Some((source, want));
            view_scale = ladder.step().scale;
            let (sw, sh) = (source[2].clamp(2, w), source[3].clamp(2, h));
            let scale = (f64::from(want.0) / f64::from(sw))
                .min(f64::from(want.1) / f64::from(sh))
                .min(1.0)
                * ladder.step().scale;
            let mut out = (
                ((f64::from(sw) * scale) as u32).max(64) & !1,
                ((f64::from(sh) * scale) as u32).max(64) & !1,
            );
            let near = |a: u32, b: u32| a.abs_diff(b) * 10 <= b;
            if let Some((cw, ch)) = view_out
                && near(out.0, cw)
                && near(out.1, ch)
                && (f64::from(out.0) / f64::from(out.1) - f64::from(cw) / f64::from(ch)).abs()
                    < 0.02
            {
                out = (cw, ch);
            }
            view_out = Some(out);
            let view = crate::encode::View {
                crop: [source[0], source[1], sw, sh],
                out,
            };
            enc.set_view(Some(view));
            view_src = view.crop;
            let _ = starts.send(Msg::StreamStart {
                stream: 0,
                codec: config.settings.codec.wire(),
                width: out.0,
                height: out.1,
                source: view.crop,
                from_frame: id,
            });
            want_now = true;
            // Part of the desktop: the overview shows the rest (from a keyframe, at once).
            let part = source[0] > 0 || source[1] > 0 || sw < w || sh < h;
            if overview_ok && part && ov.is_none() {
                ov = Overview::new(&cap.render_node, (w, h), config.settings);
                if let Some(o) = &mut ov {
                    o.fps = o.fps.min(ladder.step().overview_fps);
                }
            }
            if let Some(o) = &mut ov
                && o.active != part
            {
                o.active = part;
                if part {
                    o.start(&starts, config.settings.codec.wire(), (w, h));
                }
            }
        }
        let asked = shared.keyframe.load(Ordering::Relaxed);
        if want_now || (asked && !asked_before) {
            want_now = false;
            if let Err(e) = cap.capture_now(&stop) {
                eprintln!("glidecast-server: capture: {e}");
                conn.close(2u32.into(), format!("capture: {e}").as_bytes());
                healthy = false;
                break;
            }
        }
        asked_before = asked;
        if did {
            skipped += 1;
            if last_skip_log.elapsed() > Duration::from_secs(5) {
                eprintln!(
                    "glidecast-server: the link is behind ({} ms held back): skipping to the newest picture ({skipped} times so far)",
                    behind.as_millis()
                );
                last_skip_log = Instant::now();
            }
        }
        // At most max_fps: wait out the rest of this frame's slot. Only a little moving
        // (under a twentieth of the view, smoothed) with no input for a second (a spinner, a
        // clock, a progress bar): QUIET_FPS; input brings the full rate back at once, so the
        // wait looks again every 2 ms.
        loop {
            let quiet = quiet_fps > 0
                && moving < 0.05
                && now_us().saturating_sub(shared.input_us.load(Ordering::Relaxed)) > 1_000_000;
            let slot = if quiet {
                interval.max(Duration::from_secs(1) / quiet_fps)
            } else {
                interval
            };
            let wait = slot.saturating_sub(last.elapsed());
            if wait.is_zero() || stop() {
                break;
            }
            thread::sleep(wait.min(Duration::from_millis(2)));
        }
        let refine_at = (refine > 0).then(|| encoded_at + still);
        // The overview's next turn, if the screen changed since its last frame (or the client
        // asked for a keyframe of it).
        if let Some(o) = &mut ov
            && shared.overview_key.load(Ordering::Relaxed)
        {
            o.dirty = true;
        }
        let ov_at = ov.as_ref().and_then(Overview::due_at);
        let tiles_at = tiles
            .as_ref()
            .filter(|_| last_id.is_some())
            .and_then(|t| t.due_at(view_src));
        let tiles_at = match switch {
            Some(sw) => Some(settle_at(sw)),
            None => tiles_at,
        };
        let until = [refine_at, ov_at, tiles_at].into_iter().flatten().min();
        // A strip drag began: the picture it starts from is the last one captured (taken
        // before the first frame niri draws for it, the input thread rings for this).
        let strip_gesture = || {
            shared
                .strip_on
                .load(Ordering::Relaxed)
                .then(|| shared.strip.lock().unwrap().gesture())
                .flatten()
        };
        if let Some(g) = strip_gesture()
            && shift.gesture() != Some(g)
        {
            shift.begin(&cap, g);
        }
        let strip_seen = shift.gesture();
        // A keyframe or a viewport asked for while the screen is still: don't wait for it to
        // change (the top of the loop captures one at once).
        let has_ov = ov.is_some();
        let ws_seen = ws_now;
        let wake = || {
            (shared.keyframe.load(Ordering::Relaxed) && !asked_before)
                || shared.view.lock().unwrap().is_some()
                || (has_ov && shared.overview_key.load(Ordering::Relaxed))
                || shared.workspace.load(Ordering::Relaxed) != ws_seen
                || strip_gesture().is_some_and(|g| Some(g) != strip_seen)
        };
        // Where the focused window is, on the last picture.
        if let Some(f) = &focus {
            let tile = *f.lock().unwrap();
            let again = match (tile, focus_looked) {
                (Some(t), Some((was, at))) => t != was || at.elapsed() > Duration::from_millis(250),
                (Some(_), None) => true,
                (None, _) => false,
            };
            if tile.is_none() {
                focus_at = None;
                focus_looked = None;
            } else if again && let Some(t) = tile {
                let found = crate::focus::find(&cap, (w, h), &t);
                if verbose && found != focus_at {
                    eprintln!("glidecast-server: focus: window {} at {found:?}", t.id);
                }
                focus_at = found;
                focus_looked = Some((t, Instant::now()));
            }
        }
        let (frame, refining) = match cap.next(&stop, until, &wake) {
            Ok(Next::Frame(f)) => {
                refine = config.refine;
                (f, false)
            }
            Ok(Next::Idle) if refine_at.is_none_or(|t| Instant::now() < t) => {
                // Only the overview's or the tiles' turn: the screen went still.
                if let (Some(o), Some(f)) = (&mut ov, cap.last())
                    && o.due_at().is_some_and(|t| t <= Instant::now())
                {
                    o.send(&f, &out, &shared, max);
                }
                if let (Some(t), Some(id), None) = (&mut tiles, last_id, switch) {
                    t.pass(&cap, view_src, id);
                }
                continue;
            }
            Ok(Next::Idle) => {
                // Not `last`: a refinement must not hold back the next capture.
                refine -= 1;
                encoded_at = Instant::now();
                match cap.last() {
                    Some(f) => (f, true),
                    None => continue,
                }
            }
            Ok(Next::Stopped) => break,
            Err(e) => {
                eprintln!("glidecast-server: capture: {e}");
                conn.close(2u32.into(), format!("capture: {e}").as_bytes());
                healthy = false;
                break;
            }
        };
        // The same frame, borrowed from the capturer only to read (shift.rs reads rows of it
        // while it is still to be sent), its damage kept.
        let damage_kept = frame.damage.map(<[_]>::to_vec);
        let Some(mut frame) = cap.last() else {
            continue;
        };
        frame.damage = damage_kept.as_deref();
        if !refining {
            last = Instant::now();
            encoded_at = last;
        }
        // The bitrate follows what the link carries (the pacer's estimate), from --bitrate
        // up to --max-rate, and under the client's cap if it set one (a data saver, a metered
        // link: lowered at once). The encoder takes a new bitrate only by starting again,
        // with a keyframe, so it changes when the screen has gone still (in place of a
        // refinement; with tiles on there are none, so one is made for it): the keyframe is
        // then also the sharper picture of what is on it.
        if config.settings.bitrate_kbps > 0 {
            let cap = shared.cap_kbps.load(Ordering::Relaxed);
            let most = match cap {
                0 => (config.max_rate / 1000) as u32,
                c => ((config.max_rate / 1000) as u32).min(c),
            };
            let want = ((pacer.target() / 1000) as u32)
                .clamp(config.settings.bitrate_kbps.min(most), most);
            let over = encoding > most;
            // Worth a new encoder (and its keyframe): down by a quarter, up only to twice
            // or to the most (a path's estimate climbs in steps, each one a keyframe).
            let worth = want < encoding - encoding / 4
                || want >= encoding.saturating_mul(2)
                || (want == most && want > encoding + encoding / 4);
            if over || (refining && worth) {
                eprintln!(
                    "glidecast-server: encoding at {:.1} Mbit/s (was {:.1}; pacing at {:.1}{})",
                    f64::from(want) / 1000.0,
                    f64::from(encoding) / 1000.0,
                    pacer.rate() as f64 / 1e6,
                    if cap > 0 {
                        format!("; the client's cap {:.1}", f64::from(cap) / 1000.0)
                    } else {
                        String::new()
                    },
                );
                encoding = want;
                enc.set_bitrate(want);
            } else if !refining && refine == 0 && worth {
                refine = 1;
            }
        }
        // A keyframe asked for while the last one is still on its way would only queue up
        // behind it: wait until that one has had time to arrive.
        let settled = key_sent.is_none_or(|t| {
            t.elapsed() > key_settle
                && (unacked.load(Ordering::Relaxed) == 0 || t.elapsed() > Duration::from_secs(2))
        });
        if settled && shared.keyframe.swap(false, Ordering::Relaxed) {
            enc.request_keyframe();
            // The client forgot its tiles until this keyframe: they all go again after it.
            if let Some(t) = &mut tiles {
                t.resend();
            }
        }
        // What changed, for the client's tiles (and ours): nothing for a refinement.
        // How much of the view is moving (for the frame rate above).
        if !refining {
            let [vx, vy, vw, vh] = view_src;
            let share = frame.damage.map_or(1.0, |rects| {
                let px: u64 = rects
                    .iter()
                    .map(|&[x, y, rw, rh]| {
                        let cw = (x + rw).min(vx + vw).saturating_sub(x.max(vx));
                        let ch = (y + rh).min(vy + vh).saturating_sub(y.max(vy));
                        u64::from(cw) * u64::from(ch)
                    })
                    .sum();
                px as f64 / (f64::from(vw) * f64::from(vh)).max(1.0)
            });
            moving = moving * 0.7 + share.min(1.0) * 0.3;
        }
        let damage = match (refining, frame.damage) {
            (true, _) => Damage::none(),
            (false, Some(r)) => Damage::from_rects(r, (w, h)),
            (false, None) => Damage::All,
        };
        // For the tiles, after the frame has gone (a scroll reads the capture): what it
        // changed, and the frame's id.
        let tiles_news = tiles.is_some().then(|| {
            let rects = match (refining, frame.damage) {
                (false, Some(r)) => r.to_vec(),
                _ => Vec::new(),
            };
            (damage.clone(), rects, id)
        });
        enc.set_quality(crate::encode::Quality {
            focus: focus_at,
            boost: focus_qp,
        });
        let t0 = now_us();
        let packets = match enc.encode(&frame) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("glidecast-server: encode: {e}");
                conn.close(2u32.into(), format!("encode: {e}").as_bytes());
                healthy = false;
                break;
            }
        };
        let encoded = now_us();
        if frame_log {
            let q = enc.quality();
            eprintln!(
                "glidecast-server: frame {id} t {:.1} bytes {} key {} focus {} held {:.1} pacing {:.2} backlog {} enc {:.1} at {}x{} {} kbit/s",
                (encoded - log_t0) as f64 / 1000.0,
                packets.iter().map(|p| p.data.len()).sum::<usize>(),
                packets.iter().any(|p| p.keyframe) as u8,
                q.focus.is_some() as u8,
                held_for.as_secs_f64() * 1000.0,
                pacer.rate() as f64 / 1e6,
                pacer.backlog(),
                (encoded - t0) as f64 / 1000.0,
                view_out.map_or(w, |v| v.0),
                view_out.map_or(h, |v| v.1),
                encoding,
            );
        }
        match conn.max_datagram_size() {
            Some(m) => max = m,
            None if conn.close_reason().is_some() => break,
            None => {}
        }
        let mut damage = Some(damage);
        // How much of a strip drag the picture shows (feature::STRIP): measured on the
        // picture (shift.rs), the timing's guess where that finds nothing clear.
        let mut strip_tag = None;
        if shared.strip_on.load(Ordering::Relaxed) && !refining {
            let (timing, range, ended) = {
                let mut l = shared.strip.lock().unwrap();
                (
                    l.shown(frame.capture_us, frame_us),
                    l.range(),
                    l.after_end(frame.capture_us, frame_us),
                )
            };
            if let Some(t) = timing {
                let (tag, how) = shift.frame(&cap, t, range, ended);
                if verbose {
                    let newest = shared.strip.lock().unwrap().newest();
                    let now = now_us();
                    eprintln!(
                        "glidecast-server: strip: frame {id} presented {} ms ago shows {:.0} of drag {} ({how:?}; timing {:.0}); sent {:?} (ms ago, total)",
                        (now.saturating_sub(frame.capture_us)) as f64 / 1000.0,
                        tag.total,
                        tag.gesture,
                        t.total,
                        newest.map(|(at, total)| ((now.saturating_sub(at)) as f64 / 1000.0, total))
                    );
                }
                // GLIDECAST_STRIP_DUMP=dir: 8 rows across the middle of each tagged frame,
                // and its tags, for scripts/test-strip.sh to check against screenshots.
                if let Some(dir) = &strip_dump
                    && let Some(px) = cap.read([0, h / 2 - 4, w, 8])
                {
                    let _ = std::fs::write(format!("{dir}/frame-{id}.raw"), px);
                    let line = format!("{id} {} {} {:?}\n", tag.total, t.total, how);
                    let _ = std::fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(format!("{dir}/tags"))
                        .and_then(|mut f| std::io::Write::write_all(&mut f, line.as_bytes()));
                }
                strip_tag = Some(tag);
            }
        }
        for mut p in packets {
            let mut flags = if p.keyframe { KEYFRAME } else { 0 };
            if refining {
                flags |= REFINE;
            }
            // The damage before the coded picture, on the first packet (there is one).
            if tiles.is_some() || strip_tag.is_some() {
                let mut data = Vec::with_capacity(p.data.len() + 32);
                if tiles.is_some() {
                    flags |= DAMAGE;
                    damage.take().unwrap_or_else(Damage::none).write(&mut data);
                }
                if let Some(t) = strip_tag.take() {
                    flags |= wire::STRIP;
                    t.write(&mut data);
                }
                data.extend_from_slice(&p.data);
                p.data = data;
            }
            let mut head = Fragment {
                flags,
                stream: 0,
                frame: id,
                index: 0,
                count: 0,
                capture_us: frame.capture_us,
                server_us: (now_us() - frame.capture_us) as u32,
            };
            last_id = Some(id);
            id = id.wrapping_add(1);
            out.send(&mut head, &p, max);
            if p.keyframe {
                key_sent = Some(Instant::now());
                key_settle = pacer.backlog_time() + Duration::from_millis(300);
            }
            let mut s = shared.stats.lock().unwrap();
            s.frames += 1;
            s.bytes += p.data.len() as u32;
            s.keyframes += p.keyframe as u32;
            if !refining {
                s.capture_us += frame.ready_us - frame.capture_us;
            }
            s.encode_us += encoded - t0;
            s.rate = pacer.rate();
            s.target = u64::from(encoding) * 1000;
        }
        // The overview's turn, if it is due: from the same capture, after the main picture
        // has gone (it never delays that).
        if let Some(o) = &mut ov {
            if !refining {
                o.dirty = true;
            }
            if o.due_at().is_some_and(|t| t <= Instant::now()) {
                o.send(&frame, &out, &shared, max);
            }
        }
        if let (Some(t), Some((damage, rects, frame_id))) = (&mut tiles, tiles_news) {
            if let Some(sw) = &mut switch {
                // A workspace switch's animation: nothing to scroll; it goes on while frames
                // change most of the screen.
                let area: u64 = rects
                    .iter()
                    .map(|r| u64::from(r[2]) * u64::from(r[3]))
                    .sum();
                if matches!(damage, Damage::All) || area * 2 >= u64::from(w) * u64::from(h) {
                    sw.1 = Instant::now();
                }
                t.damage(&damage);
            } else {
                // A scroll: the client moves the exact pixels it has, and the tiles that
                // makes exact stay valid.
                let kept = t.scroll(&cap, &rects, frame_id);
                t.damage(&damage);
                t.keep(&kept);
            }
        }
        // Tiles that went still elsewhere while this changed.
        if let (Some(t), Some(id), None) = (&mut tiles, last_id, switch)
            && t.due_at(view_src).is_some_and(|at| at <= Instant::now())
        {
            t.pass(&cap, view_src, id);
        }
    }
    pacer.stop();
    if shared.repair.get().is_some() {
        eprintln!(
            "glidecast-server: repair: {:?}",
            pacer.repaired.lock().unwrap()
        );
    }
    if healthy {
        keep_warm(cap, enc);
    }
}

/// A workspace switch is over when no frame has changed most of the screen for this long
/// (niri's animation ended), or after [`SETTLE_MAX`] whatever happens (a video playing).
const SETTLE_QUIET: Duration = Duration::from_millis(80);
const SETTLE_MAX: Duration = Duration::from_millis(1500);

/// Frames a second, at most, while only a little of the view moves and no input comes.
const QUIET_FPS: u32 = 30;

/// Where encoded frames go: datagrams through the pacer, or a reliable stream each.
struct Out {
    conn: quinn::Connection,
    pacer: Arc<Pacer>,
    rt: tokio::runtime::Handle,
    /// Bytes of reliable frames sent and not yet acknowledged.
    unacked: Arc<AtomicU64>,
    reliable: Reliable,
}

impl Out {
    fn send(&self, head: &mut Fragment, p: &crate::encode::Packet, max: usize) {
        let reliable = match self.reliable {
            Reliable::None => false,
            Reliable::Keyframes => p.keyframe,
            Reliable::All => true,
        };
        if reliable {
            let mut bytes = vec![StreamKind::Frame as u8];
            head.count = 1;
            head.write(&mut bytes);
            bytes.extend_from_slice(&p.data);
            let (conn, unacked) = (self.conn.clone(), self.unacked.clone());
            let n = bytes.len() as u64;
            unacked.fetch_add(n, Ordering::Relaxed);
            self.rt.spawn(async move {
                if let Ok(mut s) = conn.open_uni().await
                    && s.write_all(&bytes).await.is_ok()
                    && s.finish().is_ok()
                {
                    // Resolves once the client has acknowledged all of it.
                    let _ = s.stopped().await;
                }
                unacked.fetch_sub(n, Ordering::Relaxed);
            });
        } else {
            self.pacer.send(self.pacer.fragments(*head, &p.data, max));
        }
    }
}

/// The overview (stream 1): the whole desktop, about 1280×360 at 5120×1440, at most
/// [`OVERVIEW_FPS`] frames a second, ~[`OVERVIEW_KBPS`], while the main stream shows only
/// part of it. The client draws it under the main picture, so zooming out and panning show
/// the rest of the desktop as it is now (if blurred), not as it was when the view left it.
struct Overview {
    enc: Encoder,
    id: u32,
    size: (u32, u32),
    active: bool,
    /// The screen changed since the overview's last frame.
    dirty: bool,
    last: Instant,
    /// Frames a second at most ([`OVERVIEW_FPS`], less on a weak link; 0: none).
    fps: u32,
}

const OVERVIEW_FPS: u32 = 10;
const OVERVIEW_KBPS: u32 = 1000;
/// About 1280×360's worth of pixels, and at most half the desktop's size each way.
const OVERVIEW_PIXELS: f64 = 1280.0 * 360.0;

impl Overview {
    fn new(render_node: &str, (w, h): (u32, u32), main: Settings) -> Option<Overview> {
        let settings = Settings {
            bitrate_kbps: OVERVIEW_KBPS,
            quality: false,
            max_fps: OVERVIEW_FPS,
            gop: 0,
            ..main
        };
        let scale = (OVERVIEW_PIXELS / (f64::from(w) * f64::from(h)))
            .sqrt()
            .min(0.5);
        let size = (
            ((f64::from(w) * scale) as u32).max(64) & !1,
            ((f64::from(h) * scale) as u32).max(64) & !1,
        );
        match Encoder::new(render_node, settings) {
            Ok(mut enc) => {
                enc.set_view(Some(crate::encode::View {
                    crop: [0, 0, w, h],
                    out: size,
                }));
                eprintln!(
                    "glidecast-server: overview at {}x{}, {} fps, {} kbit/s",
                    size.0, size.1, OVERVIEW_FPS, OVERVIEW_KBPS
                );
                Some(Overview {
                    enc,
                    id: 0,
                    size,
                    active: false,
                    dirty: false,
                    last: Instant::now(),
                    fps: OVERVIEW_FPS,
                })
            }
            Err(e) => {
                eprintln!("glidecast-server: no overview: {e}");
                None
            }
        }
    }

    /// (Again) on: from a keyframe, announced, with a frame at the next chance.
    fn start(
        &mut self,
        starts: &tokio::sync::mpsc::UnboundedSender<Msg>,
        codec: u8,
        desk: (u32, u32),
    ) {
        self.enc.request_keyframe();
        self.dirty = true;
        self.last = Instant::now() - Duration::from_secs(1);
        let _ = starts.send(Msg::StreamStart {
            stream: wire::STREAM_OVERVIEW,
            codec,
            width: self.size.0,
            height: self.size.1,
            source: [0, 0, desk.0, desk.1],
            from_frame: self.id,
        });
    }

    /// When its next frame is due, if one is.
    fn due_at(&self) -> Option<Instant> {
        (self.active && self.dirty && self.fps > 0)
            .then(|| self.last + Duration::from_secs(1) / self.fps)
    }

    fn send(&mut self, frame: &crate::capture::Frame, out: &Out, shared: &Shared, max: usize) {
        if shared.overview_key.swap(false, Ordering::Relaxed) {
            self.enc.request_keyframe();
        }
        self.dirty = false;
        self.last = Instant::now();
        let packets = match self.enc.encode(frame) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("glidecast-server: overview: {e}");
                self.active = false;
                return;
            }
        };
        for p in packets {
            let mut head = Fragment {
                flags: if p.keyframe { KEYFRAME } else { 0 },
                stream: wire::STREAM_OVERVIEW,
                frame: self.id,
                index: 0,
                count: 0,
                capture_us: frame.capture_us,
                server_us: (now_us() - frame.capture_us) as u32,
            };
            self.id = self.id.wrapping_add(1);
            out.send(&mut head, &p, max);
            shared.stats.lock().unwrap().bytes += p.data.len() as u32;
        }
    }
}
