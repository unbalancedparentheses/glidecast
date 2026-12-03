//! A headless glidecast client for testing a server: connects, receives video for a while,
//! writes the bitstream to a file and prints what arrived and how late.
//!
//!   glidecast-probe HOST:PORT SECONDS [OUT.hevc]
//!   glidecast-probe --fingerprint-self
//!
//! It sends no input, unless GLIDECAST_PROBE_TYPE=TEXT: then, once the picture is up, it
//! clicks the middle of the desktop and types TEXT (as keysyms, Shift where needed), for
//! testing input against a throwaway compositor. With GLIDECAST_PROBE_KEYS=N it then types N
//! keys (x and BackSpace by turns, or the hex keysyms in GLIDECAST_BENCH_KEYS), one at a time
//! 300 ms (GLIDECAST_PROBE_GAP_MS) after the last was answered, and times each from sending it to receiving the next
//! frame (not a refinement): the server's whole path, input to encoded picture, with no
//! network in between when run on the server's machine (scripts/bench-server.sh).
//! With GLIDECAST_PROBE_NIRI=N it asks niri for its version N times through the server,
//! one at a time, and times each answer (a read-only request: what a bar click costs before
//! niri acts on it). GLIDECAST_PROBE_OVERVIEW=1 takes the overview stream too (counted
//! apart); GLIDECAST_PROBE_ZOOMOUT=SECS,PW,PH, SECS after the viewport (GLIDECAST_PROBE_VIEW)
//! went, asks for the whole desktop at PW×PH and times its first picture, and says how old
//! the overview was then (what a client shows meanwhile). GLIDECAST_PROBE_HOLD=KEYSYM (hex),
//! once the picture is up, presses that key and vanishes without releasing it or closing
//! (a client that died mid-press: scripts/test-input.sh). GLIDECAST_PROBE_LOSSLESS=1 takes
//! lossless tiles: it counts their bytes, times each pass from the last change on the screen
//! (the last frame with damage) to its tiles arriving, and with GLIDECAST_PROBE_TILES=FILE
//! writes the tiles it has at the end as a PPM image (tiles it doesn't have are black), to
//! compare with a screenshot. GLIDECAST_PROBE_LINGER_MS=N: after the last key, N ms more.
//! GLIDECAST_PROBE_CLIP=1 takes the clipboard: each copy from the desktop is printed
//! (`probe clipboard: MIME BYTES TEXT`), and GLIDECAST_PROBE_CLIP_SEND=TEXT is copied to the
//! desktop once the picture is up (scripts/test-clipboard.sh). GLIDECAST_PROBE_CAP=KBPS
//! caps the video's bitrate (Config, as the client's data saver) once the picture is up.
//! GLIDECAST_PROBE_NOTIFY=1 takes the desktop's notifications and prints each
//! (`probe notification: …`; scripts/test-notify.sh).
//! GLIDECAST_PROBE_WINDOWS=ID,ID… streams those niri windows on their own (feature::WINDOWS)
//! and counts each stream's frames; GLIDECAST_PROBE_NOMAIN=1 asks for no main picture (a 0 × 0
//! viewport), GLIDECAST_PROBE_WINDOW_CLOSE=SECS closes them after SECS, and
//! GLIDECAST_PROBE_WINDOW_OUT=PREFIX writes each window stream's bitstream to PREFIX-STREAM
//! (for test windows only: scripts/test-window.sh). GLIDECAST_PROBE_WINDOW_CLICKS=x,y;x,y
//! left-clicks those points of the first window's picture once it opens, 800 ms apart
//! (feature::WINDOW_POINTER; scripts/test-window-pointer.sh).
//! Its identity is the client's (`client.cert.der`), so a server that
//! admits the GUI client admits it too.

use std::io::Write as _;
use std::sync::Arc;
use std::time::{Duration, Instant};

use glidecast_net::{self as net, Identity, Pin, quinn};
use glidecast_proto::tiles::{self, Damage, Grid};
use glidecast_proto::wire::{self, Assembled, ClockSync, Msg, Reassembler, StreamKind};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("--fingerprint-self") {
        let id = Identity::load_or_create(&net::config_dir(), "client").unwrap();
        println!("{}", id.fingerprint());
        return;
    }
    let (Some(addr), Some(secs)) = (args.first(), args.get(1)) else {
        eprintln!("usage: glidecast-probe HOST:PORT SECONDS [OUT] | --fingerprint-self");
        std::process::exit(2);
    };
    let secs: u64 = secs.parse().unwrap();
    let out = args.get(2).cloned();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    if let Err(e) = rt.block_on(run(addr, secs, out)) {
        eprintln!("probe: {e}");
        std::process::exit(1);
    }
}

fn now_us(start: Instant) -> u64 {
    start.elapsed().as_micros() as u64
}

async fn run(addr: &str, secs: u64, out: Option<String>) -> Result<(), String> {
    let start = Instant::now();
    let dir = net::config_dir();
    let id = Identity::load_or_create(&dir, "client").map_err(|e| e.to_string())?;
    eprintln!("probe: client fingerprint {}", id.fingerprint());
    let target = tokio::net::lookup_host(addr)
        .await
        .map_err(|e| e.to_string())?
        .next()
        .ok_or("no address")?;
    let pin = Arc::new(Pin {
        expected: std::env::var("GLIDECAST_FINGERPRINT")
            .ok()
            .map(|f| net::normalize(&f)),
        ..Default::default()
    });
    let bind = if target.is_ipv6() {
        "[::]:0"
    } else {
        "0.0.0.0:0"
    };
    let socket = net::udp_socket(bind.parse().unwrap()).map_err(|e| e.to_string())?;
    let mut ep = net::client_endpoint(socket).map_err(|e| e.to_string())?;
    ep.set_default_client_config(net::client_config(id, pin.clone()).map_err(|e| e.to_string())?);
    let conn = ep
        .connect(target, net::SERVER_NAME)
        .map_err(|e| e.to_string())?
        .await
        .map_err(|e| e.to_string())?;
    eprintln!(
        "probe: server fingerprint {}",
        pin.seen.lock().unwrap().clone().unwrap_or_default()
    );
    let (mut send, recv) = conn.open_bi().await.map_err(|e| e.to_string())?;
    send.write_all(&[StreamKind::Control as u8])
        .await
        .map_err(|e| e.to_string())?;
    let hello = Msg::Hello {
        version: wire::VERSION,
        codecs: wire::codec::HEVC | wire::codec::H264,
        name: "probe".into(),
        // Input datagrams unless GLIDECAST_INPUT_STREAM=1, as the client.
        features: if std::env::var_os("GLIDECAST_INPUT_STREAM").is_some() {
            0
        } else {
            wire::feature::INPUT_DATAGRAMS
        } | wire::feature::WINDOW_MANAGER
            | if std::env::var_os("GLIDECAST_PROBE_OVERVIEW").is_some() {
                wire::feature::OVERVIEW
            } else {
                0
            }
            | if std::env::var_os("GLIDECAST_PROBE_LOSSLESS").is_some() {
                wire::feature::LOSSLESS
                    | if std::env::var_os("GLIDECAST_SCROLL").is_some_and(|v| v == "0") {
                        0
                    } else {
                        wire::feature::SCROLL
                    }
                    | if std::env::var_os("GLIDECAST_STASH").is_some_and(|v| v == "0") {
                        0
                    } else {
                        wire::feature::STASH
                    }
            } else {
                0
            }
            | if std::env::var_os("GLIDECAST_PROBE_CLIP").is_some() {
                wire::feature::CLIPBOARD
            } else {
                0
            }
            | if std::env::var_os("GLIDECAST_PROBE_NOTIFY").is_some() {
                wire::feature::NOTIFY
            } else {
                0
            }
            | if std::env::var_os("GLIDECAST_PROBE_STRIP").is_some() {
                wire::feature::STRIP
            } else {
                0
            }
            | if std::env::var_os("GLIDECAST_PROBE_WINDOWS").is_some() {
                wire::feature::WINDOWS | wire::feature::WINDOW_POINTER
            } else {
                0
            }
            // Loss repair as the client does it, unless GLIDECAST_REPAIR=0.
            | if std::env::var_os("GLIDECAST_REPAIR").is_some_and(|v| v == "0") {
                0
            } else {
                wire::feature::REPAIR
            },
        refresh_hz: 0,
    };
    net::write_msg(&mut send, &hello)
        .await
        .map_err(|e| e.to_string())?;
    let mut input = conn.open_uni().await.map_err(|e| e.to_string())?;
    input
        .write_all(&[StreamKind::Input as u8])
        .await
        .map_err(|e| e.to_string())?;
    let mut typing = std::env::var("GLIDECAST_PROBE_TYPE").ok();
    let mut keyseq = std::env::var("GLIDECAST_PROBE_KEYSEQ").ok();
    let mut datagrams = false;
    let mut niri_left: u32 = std::env::var("GLIDECAST_PROBE_NIRI")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(0);
    let niri_bench = niri_left > 0;
    // GLIDECAST_PROBE_KEYFRAMES=SECS: ask for a keyframe that often (to time their delivery).
    let keyframe_every = std::env::var("GLIDECAST_PROBE_KEYFRAMES")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .map(Duration::from_secs);
    let mut keyframe_asked = Instant::now();
    let mut cap: Option<u32> = std::env::var("GLIDECAST_PROBE_CAP")
        .ok()
        .and_then(|v| v.parse().ok());
    // GLIDECAST_PROBE_VIEW=x,y,w,h,pw,ph: ask for that viewport once the picture is up.
    let mut view = std::env::var("GLIDECAST_PROBE_VIEW").ok().and_then(|v| {
        let n: Vec<u32> = v.split(',').filter_map(|x| x.trim().parse().ok()).collect();
        (n.len() == 6).then(|| Msg::Viewport {
            source: [n[0], n[1], n[2], n[3]],
            width: n[4],
            height: n[5],
        })
    });
    let mut zoomout = std::env::var("GLIDECAST_PROBE_ZOOMOUT").ok().and_then(|v| {
        let n: Vec<u32> = v.split(',').filter_map(|x| x.trim().parse().ok()).collect();
        (n.len() == 3).then(|| (Duration::from_secs(n[0].into()), n[1], n[2]))
    });
    let mut view_sent: Option<Instant> = None;
    // The zoom-out sent (when), and the first frame id of the whole desktop once announced.
    let mut zoom_sent: Option<Instant> = None;
    let mut zoom_from: Option<u32> = None;
    // The overview: frames, bytes, and the last one's capture time and arrival.
    let (mut ov_frames, mut ov_bytes, mut ov_keys) = (0u64, 0u64, 0u64);
    let mut ov_last: Option<(u64, Instant)> = None;
    let mut ov_reasm = Reassembler::default();
    let mut niri_sent: Option<Instant> = None;
    // Single windows (GLIDECAST_PROBE_WINDOWS): to open once welcomed, and their streams.
    let mut win_open: Vec<u64> = std::env::var("GLIDECAST_PROBE_WINDOWS")
        .ok()
        .map(|v| v.split(',').filter_map(|x| x.trim().parse().ok()).collect())
        .unwrap_or_default();
    let win_close = std::env::var("GLIDECAST_PROBE_WINDOW_CLOSE")
        .ok()
        .and_then(|v| v.parse::<f64>().ok())
        .map(Duration::from_secs_f64);
    let win_out = std::env::var("GLIDECAST_PROBE_WINDOW_OUT").ok();
    let mut win_clicks = std::env::var("GLIDECAST_PROBE_WINDOW_CLICKS").ok();
    let mut win_opened: Option<Instant> = None;
    let mut wins: std::collections::BTreeMap<u16, WinStream> = Default::default();
    let mut win_ended: Vec<(u16, u64, String)> = vec![];
    let mut niri_ms: Vec<f64> = vec![];
    let inputs = Arc::new(std::sync::Mutex::new(wire::InputSender::default()));
    let mut size = (0u32, 0u32);
    let mut file = out.map(|p| std::fs::File::create(p).unwrap());
    let mut clock = ClockSync::default();
    let mut reasm = Reassembler::default();
    let (mut frames, mut bytes, mut keys, mut lost) = (0u64, 0u64, 0u64, 0u64);
    let mut lat: Vec<i64> = vec![];
    // When each new picture (not a refinement) came out of the reassembler: the longest
    // waits between them are what a loss costs (a held frame, or a keyframe's round trip).
    let mut shown: Vec<Instant> = vec![];
    let mut repair = false;
    let mut bench = std::env::var("GLIDECAST_PROBE_KEYS")
        .ok()
        .and_then(|n| n.parse::<u32>().ok())
        .map(KeyBench::new);
    let mut ping = tokio::time::interval(Duration::from_millis(250));
    let mut linger = std::env::var("GLIDECAST_PROBE_LINGER_MS")
        .ok()
        .and_then(|n| n.parse().ok())
        .map(Duration::from_millis);
    let mut lingering = false;
    let mut clip_sent = false;
    let end = tokio::time::sleep(Duration::from_secs(secs));
    tokio::pin!(end);
    let mut first = None;
    // Frames on reliable streams (keyframes): as the client, a frame whose stream has started
    // is coming (not lost while it does), and then whole (Err: its stream failed).
    let (whole_tx, mut whole_rx) =
        tokio::sync::mpsc::unbounded_channel::<Result<wire::Frame, wire::Fragment>>();
    // Lossless tiles: messages as they come, the picture they make, bytes, and from the last
    // change on the screen to each pass's first message.
    let (tiles_tx, mut tiles_rx) = tokio::sync::mpsc::unbounded_channel::<Msg>();
    let mut unzstd = zstd::stream::write::Decoder::new(Vec::new()).unwrap();
    // The client's tile texture (every tile and copy, in order) and, per tile, the frame of
    // the tile shown and the last frame that damaged it (the client's rule: tiles.rs).
    let mut canvas: Vec<u8> = vec![];
    let mut t_shown: Vec<Option<u32>> = vec![];
    let mut t_damaged: Vec<Option<u32>> = vec![];
    // The picture cache (feature::STASH), as the client keeps it: the canvas and what was
    // shown, per workspace left; tiles held from it while a switch is shown.
    let mut stashes: Option<glidecast_proto::stash::Stashes<(Vec<u8>, Vec<bool>)>> = None;
    let mut t_held: Vec<bool> = vec![];
    let mut holding: Option<Instant> = None;
    // Switches: how many tiles each showed from the cache; for each settle, the time since
    // its switch and how many tiles it found still exact.
    let mut switches: Vec<usize> = vec![];
    let mut settles: Vec<(f64, usize)> = vec![];
    let newer = |a: u32, b: u32| a != b && a.wrapping_sub(b) < u32::MAX / 2;
    let (mut copies, mut kept, mut unmoved) = (0u64, 0u64, 0u64);
    let (mut tile_bytes, mut tile_raw, mut tile_count) = (0u64, 0u64, 0u64);
    let mut last_change: Option<Instant> = None;
    let mut still_ms: Vec<f64> = vec![];
    let mut tick = tokio::time::interval(Duration::from_millis(5));
    let mut msgs = net::reader(recv);
    loop {
        // A missing frame waits as long as the client lets it (a round trip for a resend).
        let wait = glidecast_proto::repair::loss_wait_us(clock.rtt_us().unwrap_or(50_000), repair);
        // Window streams' frames: counted (and written, if asked).
        for (&st, w) in wins.iter_mut() {
            loop {
                match w.reasm.poll(now_us(start), wait) {
                    Assembled::Frame(f) => {
                        w.frames += 1;
                        w.bytes += f.data.len() as u64;
                        w.keys += f.head.keyframe() as u64;
                        w.first.get_or_insert_with(Instant::now);
                        if let Some(o) = &mut w.out {
                            let _ = o.write_all(&f.data);
                        }
                    }
                    Assembled::Lost => {
                        w.lost += 1;
                        let m = Msg::KeyframeRequest {
                            loss: true,
                            stream: st,
                        };
                        net::write_msg(&mut send, &m)
                            .await
                            .map_err(|e| e.to_string())?;
                    }
                    Assembled::Pending => break,
                }
            }
        }
        // The overview's frames: counted, and the last one's age kept.
        loop {
            match ov_reasm.poll(now_us(start), wait) {
                Assembled::Frame(f) => {
                    ov_frames += 1;
                    ov_bytes += f.data.len() as u64;
                    ov_keys += f.head.keyframe() as u64;
                    ov_last = Some((f.head.capture_us, Instant::now()));
                }
                Assembled::Lost => {
                    let m = Msg::KeyframeRequest {
                        loss: true,
                        stream: wire::STREAM_OVERVIEW,
                    };
                    net::write_msg(&mut send, &m)
                        .await
                        .map_err(|e| e.to_string())?;
                }
                Assembled::Pending => break,
            }
        }
        // Everything decodable now.
        loop {
            match reasm.poll(now_us(start), wait) {
                Assembled::Frame(f) => {
                    if first.is_none() {
                        println!(
                            "probe: first frame {} ms after starting",
                            start.elapsed().as_millis()
                        );
                    }
                    first.get_or_insert(Instant::now());
                    frames += 1;
                    let mut f = f;
                    if f.head.damage() {
                        let (d, rest) = Damage::read(&f.data).map_err(|e| e.0)?;
                        if !d.is_none() {
                            last_change = Some(Instant::now());
                        }
                        // What a client forgets: tiles older than this frame that it damaged.
                        let g = Grid::new(size.0, size.1);
                        t_shown.resize(g.len(), None);
                        t_damaged.resize(g.len(), None);
                        let id = f.head.frame;
                        d.tiles(&g, |i| {
                            if t_damaged[i].is_none_or(|d| newer(id, d)) {
                                t_damaged[i] = Some(id);
                            }
                            if holding.is_none() && t_shown[i].is_some_and(|t| newer(id, t)) {
                                t_shown[i] = None;
                            }
                        });
                        f.data = rest.to_vec();
                    }
                    bytes += f.data.len() as u64;
                    if let (Some(t), Some(from)) = (zoom_sent, zoom_from)
                        && f.head.frame.wrapping_sub(from) < 1 << 31
                    {
                        println!(
                            "probe zoom-out: the whole desktop {:.1} ms after asking ({} bytes, keyframe {})",
                            t.elapsed().as_secs_f64() * 1000.0,
                            f.data.len(),
                            f.head.keyframe()
                        );
                        zoom_sent = None;
                    }
                    keys += f.head.keyframe() as u64;
                    if f.head.keyframe() {
                        let late = clock.offset().map(|off| {
                            (now_us(start) as i64 + off - f.head.capture_us as i64) / 1000
                        });
                        eprintln!(
                            "probe: keyframe {} bytes, capture to received {late:?} ms",
                            f.data.len()
                        );
                    }
                    if !f.head.refine() {
                        shown.push(Instant::now());
                    }
                    if let Some(b) = &mut bench
                        && !f.head.refine()
                    {
                        b.answered(f.head.server_us);
                    }
                    if let Some(off) = clock.offset().filter(|_| !f.head.refine()) {
                        lat.push(now_us(start) as i64 + off - f.head.capture_us as i64);
                    }
                    if let Ok(text) = std::env::var("GLIDECAST_PROBE_CLIP_SEND")
                        && !clip_sent
                    {
                        clip_sent = true;
                        let mut s = conn.open_uni().await.map_err(|e| e.to_string())?;
                        s.write_all(&[StreamKind::Clipboard as u8])
                            .await
                            .map_err(|e| e.to_string())?;
                        let m = Msg::Clipboard {
                            mime: "text/plain;charset=utf-8".into(),
                            data: text.into_bytes(),
                        };
                        net::write_msg(&mut s, &m)
                            .await
                            .map_err(|e| e.to_string())?;
                        s.finish().map_err(|e| e.to_string())?;
                        println!("probe clipboard: sent");
                    }
                    if let Some(text) = typing.take() {
                        let dg = datagrams.then_some((&conn, &inputs));
                        type_text(&mut input, dg, size, &text).await?;
                    }
                    // GLIDECAST_PROBE_STRIP=100,200,300: a strip drag (feature::STRIP) to
                    // those totals, GLIDECAST_PROBE_STRIP_MS (500) apart, then let go.
                    if let Ok(steps) = std::env::var("GLIDECAST_PROBE_STRIP") {
                        let gap = std::env::var("GLIDECAST_PROBE_STRIP_MS")
                            .ok()
                            .and_then(|v| v.parse().ok())
                            .unwrap_or(500);
                        let totals: Vec<f32> = steps
                            .split(',')
                            .filter_map(|t| t.trim().parse().ok())
                            .collect();
                        for (i, &total) in totals.iter().enumerate() {
                            let m = Msg::StripDrag {
                                gesture: 1,
                                end: i + 1 == totals.len(),
                                total,
                            };
                            if datagrams {
                                send_datagrams(&conn, &inputs, &[m]);
                            } else {
                                net::write_msg(&mut input, &m)
                                    .await
                                    .map_err(|e| e.to_string())?;
                            }
                            eprintln!("probe: strip {total}");
                            tokio::time::sleep(Duration::from_millis(gap)).await;
                        }
                    }
                    // GLIDECAST_PROBE_KEYSEQ=ffeb+,76+,76-,ffeb-: keys pressed (+) and let go
                    // (-) in that order, 50 ms apart (chords: Super+V).
                    if let Some(seq) = keyseq.take() {
                        for k in seq.split(',') {
                            let (sym, down) = match k.trim().strip_suffix('+') {
                                Some(s) => (s, true),
                                None => (k.trim().trim_end_matches('-'), false),
                            };
                            let Ok(keysym) = u32::from_str_radix(sym, 16) else {
                                continue;
                            };
                            let m = Msg::Key {
                                keysym,
                                evdev: 0,
                                down,
                            };
                            if datagrams {
                                send_datagrams(&conn, &inputs, &[m]);
                            } else {
                                net::write_msg(&mut input, &m)
                                    .await
                                    .map_err(|e| e.to_string())?;
                            }
                            tokio::time::sleep(Duration::from_millis(50)).await;
                        }
                        eprintln!("probe: keys {seq}");
                    }
                    if let Some(sym) = std::env::var("GLIDECAST_PROBE_HOLD")
                        .ok()
                        .and_then(|h| u32::from_str_radix(&h, 16).ok())
                    {
                        let down = Msg::Key {
                            keysym: sym,
                            evdev: 0,
                            down: true,
                        };
                        if datagrams {
                            send_datagrams(&conn, &inputs, &[down]);
                        } else {
                            net::write_msg(&mut input, &down)
                                .await
                                .map_err(|e| e.to_string())?;
                        }
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        println!("probe: holding {sym:#x} and vanishing");
                        std::process::exit(0);
                    }
                    if let Some(file) = &mut file {
                        file.write_all(&f.data).unwrap();
                    }
                }
                Assembled::Lost => {
                    lost += 1;
                    net::write_msg(
                        &mut send,
                        &Msg::KeyframeRequest {
                            loss: true,
                            stream: 0,
                        },
                    )
                    .await
                    .map_err(|e| e.to_string())?;
                }
                Assembled::Pending => break,
            }
        }
        // What is missing, asked for again (feature::REPAIR), as the client does.
        if repair {
            let (rtt, now) = (clock.rtt_us().unwrap_or(50_000), now_us(start));
            let mut nacks = reasm.nacks(now, rtt);
            nacks.extend(ov_reasm.nacks(now, rtt));
            for w in wins.values_mut() {
                nacks.extend(w.reasm.nacks(now, rtt));
            }
            let max = conn.max_datagram_size().unwrap_or(1200);
            for d in glidecast_proto::repair::nack_datagrams(&nacks, max) {
                let _ = conn.send_datagram(d.into());
            }
        }
        tokio::select! {
            _ = &mut end => break,
            _ = tick.tick() => {
                if let (Some(after), Some(t)) = (win_close, win_opened)
                    && t.elapsed() > after
                {
                    win_opened = None;
                    for &stream in wins.keys() {
                        println!("probe window stream {stream}: closing");
                        let m = Msg::WindowClose { stream };
                        net::write_msg(&mut send, &m).await.map_err(|e| e.to_string())?;
                    }
                }
                if let Some(b) = &mut bench
                    && first.is_some_and(|f| f.elapsed() > Duration::from_secs(2))
                    && let Some(sym) = b.next()
                {
                    // f0000001 / f0000002: a wheel click up / down over the middle of the
                    // screen (a terminal's scrollback), not a key.
                    let keys: Vec<Msg> = match sym {
                        0xF000_0001 | 0xF000_0002 => {
                            let up = sym == 0xF000_0001;
                            vec![
                                Msg::PointerMotion { x: size.0 as f32 / 4.0, y: size.1 as f32 / 3.0 },
                                Msg::Scroll {
                                    axis: 0,
                                    value: if up { -15.0 } else { 15.0 },
                                    discrete: if up { -1 } else { 1 },
                                },
                            ]
                        }
                        _ => [true, false]
                            .map(|down| Msg::Key { keysym: sym, evdev: 0, down })
                            .to_vec(),
                    };
                    if datagrams {
                        send_datagrams(&conn, &inputs, &keys);
                    } else {
                        for m in &keys {
                            net::write_msg(&mut input, m).await.map_err(|e| e.to_string())?;
                        }
                    }
                }
                if bench.as_ref().is_some_and(KeyBench::done) {
                    // GLIDECAST_PROBE_LINGER_MS: keep receiving that long after the last key
                    // (idle bitrates, the tiles that follow).
                    match linger.take() {
                        Some(l) => end.as_mut().reset(tokio::time::Instant::now() + l),
                        None if !lingering => break,
                        None => {}
                    }
                    lingering = true;
                }
                if first.is_some()
                    && let Some(kbps) = cap.take()
                {
                    let m = Msg::Config { bitrate_kbps: kbps, max_fps: 0 };
                    net::write_msg(&mut send, &m).await.map_err(|e| e.to_string())?;
                }
                if first.is_some()
                    && let Some(m) = view.take()
                {
                    net::write_msg(&mut send, &m).await.map_err(|e| e.to_string())?;
                    view_sent = Some(Instant::now());
                }
                if let (Some(v), Some((after, pw, ph))) = (view_sent, zoomout)
                    && v.elapsed() > after
                {
                    zoomout = None;
                    zoom_sent = Some(Instant::now());
                    let age = match (ov_last, clock.offset()) {
                        (Some((cap, at)), Some(off)) => format!(
                            "the overview's last picture captured {} ms ago (received {} ms ago)",
                            (now_us(start) as i64 + off - cap as i64) / 1000,
                            at.elapsed().as_millis()
                        ),
                        _ => "no overview".into(),
                    };
                    println!("probe zoom-out: asking for the whole desktop; {age}");
                    let m = Msg::Viewport { source: [0, 0, size.0, size.1], width: pw, height: ph };
                    net::write_msg(&mut send, &m).await.map_err(|e| e.to_string())?;
                }
                if let Some(every) = keyframe_every
                    && keyframe_asked.elapsed() > every
                {
                    keyframe_asked = Instant::now();
                    let m = Msg::KeyframeRequest { loss: false, stream: 0 };
                    net::write_msg(&mut send, &m).await.map_err(|e| e.to_string())?;
                }
                if niri_left > 0 && niri_sent.is_none() && first.is_some() {
                    niri_left -= 1;
                    niri_sent = Some(Instant::now());
                    let m = Msg::NiriRequest("\"Version\"".into());
                    net::write_msg(&mut send, &m).await.map_err(|e| e.to_string())?;
                }
                if niri_bench && niri_left == 0 && niri_sent.is_none() {
                    break;
                }
            }
            _ = ping.tick() => {
                let m = Msg::Ping { client_us: now_us(start) };
                net::write_msg(&mut send, &m).await.map_err(|e| e.to_string())?;
            }
            m = msgs.recv() => match m.unwrap_or(Ok(None)).map_err(|e| e.to_string())? {
                Some(Msg::Pong { client_us, server_us }) => {
                    clock.sample(client_us, server_us, now_us(start));
                }
                Some(Msg::ServerStats(s)) => eprintln!("probe: server {s:?}"),
                Some(Msg::StreamStart { stream: 0, source, from_frame, .. })
                    if zoom_sent.is_some() && source == [0, 0, size.0, size.1] =>
                {
                    zoom_from = Some(from_frame);
                }
                Some(Msg::NiriReply(r)) => {
                    if let Some(t) = niri_sent.take() {
                        niri_ms.push(t.elapsed().as_secs_f64() * 1000.0);
                    }
                    if niri_ms.len() == 1 {
                        eprintln!("probe: niri says {r}");
                    }
                }
                Some(Msg::Welcome { width, height, features, .. }) => {
                    size = (width, height);
                    datagrams = features & wire::feature::INPUT_DATAGRAMS != 0;
                    repair = features & wire::feature::REPAIR != 0;
                    eprintln!("probe: input as {}", if datagrams { "datagrams" } else { "a stream" });
                    if !win_open.is_empty() {
                        println!(
                            "probe windows: {}",
                            if features & wire::feature::WINDOWS != 0 { "offered" } else { "not offered" }
                        );
                    }
                    if std::env::var_os("GLIDECAST_PROBE_NOMAIN").is_some() {
                        let m = Msg::Viewport { source: [0, 0, 0, 0], width: 0, height: 0 };
                        net::write_msg(&mut send, &m).await.map_err(|e| e.to_string())?;
                    }
                    for window in win_open.drain(..) {
                        let m = Msg::WindowOpen { window };
                        net::write_msg(&mut send, &m).await.map_err(|e| e.to_string())?;
                    }
                    win_opened = Some(Instant::now());
                }
                Some(Msg::WindowStream { stream, window, open, reason }) => {
                    if open {
                        println!("probe window {window}: open as stream {stream}");
                        // GLIDECAST_PROBE_WINDOW_CLICKS=x,y;x,y: left clicks on those points of
                        // the first window's picture (feature::WINDOW_POINTER), 800 ms apart.
                        if let Some(clicks) = win_clicks.take() {
                            for pt in clicks.split(';') {
                                let n: Vec<f32> =
                                    pt.split(',').filter_map(|v| v.trim().parse().ok()).collect();
                                let [x, y] = n[..] else { continue };
                                let ms = [
                                    Msg::WindowPointer { stream, x, y },
                                    Msg::Button { code: wire::button::LEFT, down: true },
                                    Msg::Button { code: wire::button::LEFT, down: false },
                                ];
                                if datagrams {
                                    send_datagrams(&conn, &inputs, &ms);
                                } else {
                                    for m in &ms {
                                        net::write_msg(&mut input, m).await.map_err(|e| e.to_string())?;
                                    }
                                }
                                println!("probe window {window}: click at {x},{y}");
                                tokio::time::sleep(Duration::from_millis(800)).await;
                            }
                        }
                        let out = win_out.as_ref().and_then(|p| std::fs::File::create(format!("{p}-{stream}")).ok());
                        wins.entry(stream).or_insert_with(|| WinStream { window, out, ..Default::default() });
                    } else {
                        println!("probe window {window} stream {stream}: ended: {reason}");
                        win_ended.push((stream, window, reason));
                    }
                }
                Some(Msg::StreamStart { stream, width, height, from_frame, .. }) if stream >= wire::STREAM_WINDOWS => {
                    println!("probe window stream {stream}: {width}x{height} from frame {from_frame}");
                    if let Some(w) = wins.get_mut(&stream) {
                        w.sizes.push((width, height));
                    }
                }
                Some(Msg::Error { message }) => return Err(message),
                Some(m) => eprintln!("probe: {m:?}"),
                None => return Err("the server closed control".into()),
            },
            d = conn.read_datagram() => {
                let d = d.map_err(|e| e.to_string())?;
                let st = d.get(2..4).map_or(0, |b| u16::from_le_bytes([b[0], b[1]]));
                if st >= wire::STREAM_WINDOWS {
                    if let Some(w) = wins.get_mut(&st) {
                        w.reasm.push(&d, now_us(start)).map_err(|e| e.to_string())?;
                    }
                } else if d.get(2..4) == Some(&wire::STREAM_OVERVIEW.to_le_bytes()[..]) {
                    ov_reasm.push(&d, now_us(start)).map_err(|e| e.to_string())?;
                } else {
                    reasm.push(&d, now_us(start)).map_err(|e| e.to_string())?;
                }
            }
            Some(f) = whole_rx.recv() => {
                let st = match &f {
                    Ok(f) => f.head.stream,
                    Err(h) => h.stream,
                };
                let r = if st >= wire::STREAM_WINDOWS {
                    match wins.get_mut(&st) {
                        Some(w) => &mut w.reasm,
                        None => continue,
                    }
                } else if st == wire::STREAM_OVERVIEW {
                    &mut ov_reasm
                } else {
                    &mut reasm
                };
                match f {
                    Ok(f) => r.push_frame(f, now_us(start)),
                    Err(h) if h.count == 0 => r.coming(h.frame),
                    Err(h) => r.not_coming(h.frame),
                }
            }
            Some(m) = tiles_rx.recv() => {
                if let Msg::TileStash { save, load, hold, .. } = &m {
                    let g = Grid::new(size.0, size.1);
                    canvas.resize((size.0 * size.1 * 4) as usize, 0);
                    t_shown.resize(g.len(), None);
                    t_held.resize(g.len(), false);
                    let was: Vec<bool> = (0..g.len())
                        .map(|i| t_shown[i].is_some() || t_held[i])
                        .collect();
                    let stashes = stashes.get_or_insert_with(|| {
                        glidecast_proto::stash::Stashes::new(glidecast_proto::stash::max_for(size.0, size.1))
                    });
                    let _ = stashes.save(*save, (canvas.clone(), was));
                    t_shown.fill(None);
                    t_held.fill(false);
                    holding = None;
                    let mut n = 0;
                    if let Some((c, was)) = stashes.load(*load) {
                        canvas = c;
                        if *hold {
                            t_held = was;
                            n = t_held.iter().filter(|&&h| h).count();
                            holding = Some(Instant::now());
                        }
                    }
                    switches.push(n);
                    let epoch = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |d| d.as_millis());
                    eprintln!("probe: stash {save} -> {load} at {epoch} ms, {n} tiles shown from the cache");
                }
                if let Msg::TileSettle { frame, keep } = &m {
                    let epoch = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |d| d.as_millis());
                    eprintln!("probe: settled at {epoch} ms, {} tiles still exact", keep.len());
                    if let Some(t) = holding.take() {
                        settles.push((t.elapsed().as_secs_f64() * 1000.0, keep.len()));
                    } else {
                        settles.push((f64::NAN, keep.len()));
                    }
                    t_held.fill(false);
                    for i in 0..t_shown.len() {
                        if t_shown[i].is_some_and(|t| t_damaged[i].is_some_and(|d| newer(d, t))) {
                            t_shown[i] = None;
                        }
                    }
                    for &i in keep {
                        let i = i as usize;
                        if i < t_shown.len() && t_damaged[i].is_none_or(|d| !newer(d, *frame)) {
                            t_shown[i] = Some(*frame);
                        }
                    }
                }
                if let Msg::TileCopy { frame, src, dst_y, keep } = &m {
                    let g = Grid::new(size.0, size.1);
                    canvas.resize((size.0 * size.1 * 4) as usize, 0);
                    t_shown.resize(g.len(), None);
                    t_damaged.resize(g.len(), None);
                    glidecast_proto::scroll::copy_band(&mut canvas, size.0, *src, *dst_y);
                    for i in g.within([src[0], *dst_y, src[2], src[3]]) {
                        if !keep.contains(&(i as u32)) {
                            t_shown[i] = None;
                        }
                    }
                    for &i in keep {
                        let i = i as usize;
                        if t_damaged[i].is_none_or(|d| !newer(d, *frame)) {
                            t_shown[i] = Some(*frame);
                            kept += 1;
                        }
                    }
                    // A move of nothing: tiles damaged that didn't change.
                    if src[1] == *dst_y {
                        unmoved += 1;
                    } else {
                        copies += 1;
                    }
                }
                if let Msg::Tiles { frame, raw_len, data } = m {
                    if let Some(t) = last_change.take() {
                        still_ms.push(t.elapsed().as_secs_f64() * 1000.0);
                    }
                    tile_bytes += data.len() as u64;
                    tile_raw += u64::from(raw_len);
                    unzstd.write_all(&data).map_err(|e| e.to_string())?;
                    unzstd.flush().map_err(|e| e.to_string())?;
                    let raw = std::mem::take(unzstd.get_mut());
                    if raw.len() != raw_len as usize {
                        return Err(format!("tiles: {} bytes, {raw_len} expected", raw.len()));
                    }
                    let g = Grid::new(size.0, size.1);
                    canvas.resize((size.0 * size.1 * 4) as usize, 0);
                    t_shown.resize(g.len(), None);
                    t_damaged.resize(g.len(), None);
                    tiles::decode(&raw, &g, |i, px| {
                        tile_count += 1;
                        if t_damaged[i].is_none_or(|d| !newer(d, frame)) {
                            t_shown[i] = Some(frame);
                            if let Some(h) = t_held.get_mut(i) {
                                *h = false;
                            }
                        }
                        let [x, y, w, _] = g.rect(i);
                        for (r, row) in px.chunks(w as usize * 4).enumerate() {
                            let at = (((y as usize + r) * size.0 as usize) + x as usize) * 4;
                            canvas[at..at + row.len()].copy_from_slice(row);
                        }
                    })
                    .map_err(|e| e.0)?;
                }
            }
            uni = conn.accept_uni() => {
                let mut r = uni.map_err(|e| e.to_string())?;
                let tx = whole_tx.clone();
                let tiles_tx = tiles_tx.clone();
                tokio::spawn(async move {
                    let mut kind = [0];
                    if r.read_exact(&mut kind).await.is_err() {
                        return;
                    }
                    if StreamKind::from_u8(kind[0]) == Some(StreamKind::Clipboard) {
                        while let Ok(Some(Msg::Clipboard { mime, data })) =
                            net::read_msg_max(&mut r, wire::MAX_CLIPBOARD).await
                        {
                            println!(
                                "probe clipboard: {mime} {} {:?}",
                                data.len(),
                                String::from_utf8_lossy(&data[..data.len().min(60)])
                            );
                        }
                        return;
                    }
                    if StreamKind::from_u8(kind[0]) == Some(StreamKind::Notifications) {
                        while let Ok(Some(Msg::Notification {
                            app,
                            summary,
                            body,
                            urgency,
                            window,
                            icon,
                        })) = net::read_msg(&mut r).await
                        {
                            println!(
                                "probe notification: {app:?} {summary:?} {body:?} urgency {urgency} window {window} icon {}",
                                icon.len()
                            );
                        }
                        return;
                    }
                    if StreamKind::from_u8(kind[0]) == Some(StreamKind::Tiles) {
                        while let Ok(Some(m)) = net::read_msg(&mut r).await {
                            let _ = tiles_tx.send(m);
                        }
                        return;
                    }
                    if StreamKind::from_u8(kind[0]) != Some(StreamKind::Frame) {
                        return;
                    }
                    let mut hb = [0u8; wire::Fragment::LEN];
                    if r.read_exact(&mut hb).await.is_err() {
                        return;
                    }
                    let Ok((mut head, _)) = wire::Fragment::read(&hb) else { return };
                    head.count = 0; // coming
                    let _ = tx.send(Err(head));
                    match r.read_to_end(64 << 20).await {
                        Ok(data) => {
                            head.count = 1;
                            let _ = tx.send(Ok(wire::Frame { head, data }));
                        }
                        Err(_) => {
                            head.count = 1; // failed
                            let _ = tx.send(Err(head));
                        }
                    }
                });
            }
        }
    }
    conn.close(0u32.into(), b"probe done");
    ep.wait_idle().await;
    lat.sort();
    let pct = |p: f64| lat.get(((lat.len() as f64 - 1.0) * p) as usize).copied();
    let dur = first.map_or(0.0, |f| f.elapsed().as_secs_f64()).max(0.001);
    println!(
        "frames {frames} ({:.1}/s), keyframes {keys}, lost {lost}, {:.2} Mbit/s, rtt {:?} µs, \
         capture→received µs p50 {:?} p95 {:?} p99 {:?} max {:?}",
        frames as f64 / dur,
        bytes as f64 * 8.0 / dur / 1e6,
        clock.rtt_us(),
        pct(0.5),
        pct(0.95),
        pct(0.99),
        lat.last(),
    );
    for (stream, w) in &wins {
        let d = w
            .first
            .map_or(0.0, |f| f.elapsed().as_secs_f64())
            .max(0.001);
        println!(
            "window {} stream {stream}: frames {} ({:.1}/s), keyframes {}, lost {}, {:.2} Mbit/s, sizes {:?}",
            w.window,
            w.frames,
            w.frames as f64 / d,
            w.keys,
            w.lost,
            w.bytes as f64 * 8.0 / d / 1e6,
            w.sizes,
        );
    }
    // Loss: what repair did, and the longest waits between new pictures.
    let mut gaps: Vec<f64> = shown
        .windows(2)
        .map(|w| (w[1] - w[0]).as_secs_f64() * 1000.0)
        .collect();
    gaps.sort_by(f64::total_cmp);
    let gp = |p: f64| gaps.get(((gaps.len() as f64 - 1.0) * p) as usize).copied();
    println!(
        "repair: {:?}; between pictures ms p50 {:.1} p99 {:.1} max {:.1}, over 100 ms {}",
        reasm.repair,
        gp(0.5).unwrap_or(0.0),
        gp(0.99).unwrap_or(0.0),
        gaps.last().copied().unwrap_or(0.0),
        gaps.iter().filter(|&&g| g > 100.0).count()
    );
    if ov_frames > 0 {
        println!(
            "overview: frames {ov_frames} ({:.1}/s), keyframes {ov_keys}, {:.2} Mbit/s",
            ov_frames as f64 / dur,
            ov_bytes as f64 * 8.0 / dur / 1e6
        );
    }
    if tile_count > 0 {
        still_ms.sort_by(f64::total_cmp);
        println!(
            "tiles: {tile_count} tiles, {:.2} MB ({:.2} Mbit/s; {:.1} MB raw, {:.0}x), last change -> tiles p50 {:?} ms max {:?} ms",
            tile_bytes as f64 / 1e6,
            tile_bytes as f64 * 8.0 / dur / 1e6,
            tile_raw as f64 / 1e6,
            tile_raw as f64 / tile_bytes.max(1) as f64,
            still_ms.get(still_ms.len() / 2).map(|v| v.round()),
            still_ms.last().map(|v| v.round()),
        );
        if !switches.is_empty() {
            let mut ms: Vec<f64> = settles
                .iter()
                .map(|s| s.0)
                .filter(|v| !v.is_nan())
                .collect();
            ms.sort_by(f64::total_cmp);
            println!(
                "stash: {} switches, {} shown from the cache ({:?} tiles); settled {} times ({:?} tiles still exact), switch to settled p50 {:?} ms",
                switches.len(),
                switches.iter().filter(|&&n| n > 0).count(),
                switches,
                settles.len(),
                settles.iter().map(|s| s.1).collect::<Vec<_>>(),
                ms.get(ms.len() / 2).map(|v| v.round()),
            );
        }
        if copies + unmoved > 0 {
            println!(
                "scroll: {copies} copies, {unmoved} unchanged, {kept} tiles kept exact by them"
            );
        }
        if let Ok(path) = std::env::var("GLIDECAST_PROBE_TILES") {
            // The tiles shown; black where none is.
            let g = Grid::new(size.0, size.1);
            for i in 0..g.len() {
                if t_shown.get(i).copied().flatten().is_none() {
                    let [x, y, w, h] = g.rect(i);
                    for r in y..y + h {
                        let at = ((r * size.0 + x) * 4) as usize;
                        canvas[at..at + w as usize * 4].fill(0);
                    }
                }
            }
            let mut ppm = format!("P6\n{} {}\n255\n", size.0, size.1).into_bytes();
            ppm.extend(
                canvas
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .flat_map(|p| [p[2], p[1], p[0]]),
            );
            std::fs::write(&path, ppm).map_err(|e| e.to_string())?;
        }
    }
    if let Some(b) = bench {
        b.report();
    }
    if !niri_ms.is_empty() {
        niri_ms.sort_by(f64::total_cmp);
        println!(
            "probe niri: {} requests through the server: p50 {:.1} ms, min {:.1}, max {:.1} (rtt {:?} µs)",
            niri_ms.len(),
            niri_ms[niri_ms.len() / 2],
            niri_ms[0],
            niri_ms[niri_ms.len() - 1],
            clock.rtt_us()
        );
    }
    Ok(())
}

/// Input as the client sends it: one datagram with the newest events, repeated after 5, 20
/// and 60 ms.
/// A window stream (feature::WINDOWS), as the probe counts it.
#[derive(Default)]
struct WinStream {
    window: u64,
    reasm: Reassembler,
    frames: u64,
    bytes: u64,
    keys: u64,
    lost: u64,
    sizes: Vec<(u32, u32)>,
    first: Option<Instant>,
    out: Option<std::fs::File>,
}

fn send_datagrams(
    conn: &quinn::Connection,
    inputs: &Arc<std::sync::Mutex<wire::InputSender>>,
    msgs: &[Msg],
) {
    let Some(max) = conn.max_datagram_size() else {
        return;
    };
    let d = {
        let mut i = inputs.lock().unwrap();
        for m in msgs {
            if i.push(m)
                && let Some(d) = i.datagram(max)
            {
                let _ = conn.send_datagram(d.into());
            }
        }
        i.datagram(max)
    };
    let Some(d) = d else { return };
    let _ = conn.send_datagram(d.clone().into());
    let conn = conn.clone();
    tokio::spawn(async move {
        for ms in [5, 15, 40] {
            tokio::time::sleep(Duration::from_millis(ms)).await;
            let _ = conn.send_datagram(d.clone().into());
        }
    });
}

/// `GLIDECAST_PROBE_KEYS`: keys sent one at a time, each timed to the next frame received.
struct KeyBench {
    left: u32,
    keys: Vec<u32>,
    turn: usize,
    sent: Option<Instant>,
    next: Instant,
    /// Key to frame received, and the server's own part of it (capture to sent), ms.
    samples: Vec<(f64, f64)>,
    missed: u32,
}

impl KeyBench {
    fn new(n: u32) -> KeyBench {
        let keys = std::env::var("GLIDECAST_BENCH_KEYS")
            .ok()
            .map(|v| {
                v.split(',')
                    .filter_map(|k| u32::from_str_radix(k.trim().trim_start_matches("0x"), 16).ok())
                    .collect::<Vec<_>>()
            })
            .filter(|k| !k.is_empty())
            .unwrap_or_else(|| vec![0x78, 0xFF08]);
        KeyBench {
            left: n,
            keys,
            turn: 0,
            sent: None,
            next: Instant::now(),
            samples: vec![],
            missed: 0,
        }
    }

    /// The key to send now, if it is time.
    fn next(&mut self) -> Option<u32> {
        let now = Instant::now();
        if self.sent.is_some_and(|t| now - t > Duration::from_secs(2)) {
            self.missed += 1;
            self.sent = None;
        }
        if self.sent.is_some() || now < self.next || self.left == 0 {
            return None;
        }
        self.left -= 1;
        self.sent = Some(now);
        self.turn += 1;
        Some(self.keys[(self.turn - 1) % self.keys.len()])
    }

    fn answered(&mut self, server_us: u32) {
        if let Some(t) = self.sent.take() {
            let ms = t.elapsed().as_secs_f64() * 1000.0;
            self.samples.push((ms, f64::from(server_us) / 1000.0));
            let gap = std::env::var("GLIDECAST_PROBE_GAP_MS")
                .ok()
                .and_then(|g| g.parse().ok())
                .unwrap_or(300);
            self.next = Instant::now() + Duration::from_millis(gap);
        }
    }

    fn done(&self) -> bool {
        self.left == 0 && self.sent.is_none()
    }

    fn report(mut self) {
        let mut server: Vec<f64> = self.samples.iter().map(|s| s.1).collect();
        self.samples.sort_by(|a, b| a.0.total_cmp(&b.0));
        server.sort_by(f64::total_cmp);
        let q = |v: &[f64], x: f64| {
            v.get(((v.len().max(1) - 1) as f64 * x).round() as usize)
                .copied()
                .unwrap_or(f64::NAN)
        };
        let keys: Vec<f64> = self.samples.iter().map(|s| s.0).collect();
        println!(
            "probe keys: key to frame received, {} samples ({} missed): p50 {:.2} ms, p95 {:.2} ms, p99 {:.2} ms, min {:.2}, max {:.2}; server capture to sent p50 {:.2} ms",
            keys.len(),
            self.missed,
            q(&keys, 0.5),
            q(&keys, 0.95),
            q(&keys, 0.99),
            q(&keys, 0.0),
            q(&keys, 1.0),
            q(&server, 0.5),
        );
    }
}

/// Click the middle of the desktop, then type `text`.
/// Click the middle and type `text`: on the input stream, or as datagrams the way the client
/// sends them (each event at once, with the repeats), a few ms apart.
async fn type_text(
    s: &mut quinn::SendStream,
    dgrams: Option<(
        &quinn::Connection,
        &Arc<std::sync::Mutex<wire::InputSender>>,
    )>,
    size: (u32, u32),
    text: &str,
) -> Result<(), String> {
    use glidecast_proto::wire::button;
    let (x, y) = (size.0 as f32 / 2.0, size.1 as f32 / 2.0);
    let mut msgs = vec![
        Msg::PointerMotion { x, y },
        Msg::Button {
            code: button::LEFT,
            down: true,
        },
        Msg::Button {
            code: button::LEFT,
            down: false,
        },
    ];
    let shift = 0xFFE1;
    for c in text.chars() {
        let sym = match c {
            '\n' => 0xFF0D,
            c if (c as u32) < 0x100 => c as u32,
            c => 0x0100_0000 | c as u32,
        };
        // As a client does: Shift held for capitals and shifted symbols.
        let shifted = c.is_ascii_uppercase() || "!@#$%^&*()_+{}|:\"<>?~".contains(c);
        if shifted {
            msgs.push(Msg::Key {
                keysym: shift,
                evdev: 0,
                down: true,
            });
        }
        msgs.push(Msg::Key {
            keysym: sym,
            evdev: 0,
            down: true,
        });
        msgs.push(Msg::Key {
            keysym: sym,
            evdev: 0,
            down: false,
        });
        if shifted {
            msgs.push(Msg::Key {
                keysym: shift,
                evdev: 0,
                down: false,
            });
        }
    }
    // GLIDECAST_PROBE_BURST=1: a line at a time, all of its events at once with a pointer
    // motion before each (a busy client: bursts far longer than a datagram's window of
    // REPEAT events), then a pause (scripts/test-input.sh).
    if std::env::var_os("GLIDECAST_PROBE_BURST").is_some()
        && let Some((conn, inputs)) = dgrams
    {
        let mut burst = vec![];
        for (i, m) in msgs.into_iter().enumerate() {
            let end = matches!(
                m,
                Msg::Key {
                    keysym: 0xFF0D,
                    down: false,
                    ..
                }
            );
            burst.push(Msg::PointerMotion {
                x: (i % 500) as f32,
                y,
            });
            burst.push(m);
            if end {
                send_datagrams(conn, inputs, &burst);
                burst.clear();
                tokio::time::sleep(Duration::from_millis(400)).await;
            }
        }
        send_datagrams(conn, inputs, &burst);
        eprintln!("probe: typed {text:?} in bursts");
        return Ok(());
    }
    for m in msgs {
        if let Some((conn, inputs)) = dgrams {
            send_datagrams(conn, inputs, std::slice::from_ref(&m));
            tokio::time::sleep(Duration::from_millis(2)).await;
            continue;
        }
        net::write_msg(s, &m).await.map_err(|e| e.to_string())?;
    }
    eprintln!("probe: typed {text:?}");
    Ok(())
}
