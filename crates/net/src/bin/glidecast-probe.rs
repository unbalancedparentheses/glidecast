//! A headless glidecast client for testing a server: connects, receives video for a while,
//! writes the bitstream to a file and prints what arrived and how late.
//!
//!   glidecast-probe HOST:PORT SECONDS [OUT.hevc]
//!   glidecast-probe --fingerprint-self
//!
//! It sends no input, unless GLIDECAST_PROBE_TYPE=TEXT: then, once the picture is up, it
//! clicks the middle of the desktop and types TEXT (as keysyms, Shift where needed), for
//! testing input against a throwaway compositor. Its identity is the client's (`client.cert.der`), so a server that
//! admits the GUI client admits it too.

use std::io::Write as _;
use std::sync::Arc;
use std::time::{Duration, Instant};

use glidecast_net::{self as net, Identity, Pin, quinn};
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
    let mut ep = quinn::Endpoint::new(
        quinn::EndpointConfig::default(),
        None,
        socket,
        Arc::new(quinn::TokioRuntime),
    )
    .map_err(|e| e.to_string())?;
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
    let (mut send, mut recv) = conn.open_bi().await.map_err(|e| e.to_string())?;
    send.write_all(&[StreamKind::Control as u8])
        .await
        .map_err(|e| e.to_string())?;
    let hello = Msg::Hello {
        version: wire::VERSION,
        codecs: wire::codec::HEVC | wire::codec::H264,
        name: "probe".into(),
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
    let mut size = (0u32, 0u32);
    let mut file = out.map(|p| std::fs::File::create(p).unwrap());
    let mut clock = ClockSync::default();
    let mut reasm = Reassembler::default();
    let (mut frames, mut bytes, mut keys, mut lost) = (0u64, 0u64, 0u64, 0u64);
    let mut lat: Vec<i64> = vec![];
    let mut ping = tokio::time::interval(Duration::from_millis(250));
    let end = tokio::time::sleep(Duration::from_secs(secs));
    tokio::pin!(end);
    let mut first = None;
    let (whole_tx, mut whole_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut tick = tokio::time::interval(Duration::from_millis(20));
    loop {
        // Everything decodable now.
        loop {
            match reasm.poll(now_us(start), 200_000) {
                Assembled::Frame(f) => {
                    first.get_or_insert(Instant::now());
                    frames += 1;
                    bytes += f.data.len() as u64;
                    keys += f.head.keyframe() as u64;
                    if f.head.keyframe() {
                        eprintln!("probe: keyframe {} bytes", f.data.len());
                    }
                    if let Some(off) = clock.offset().filter(|_| !f.head.refine()) {
                        lat.push(now_us(start) as i64 + off - f.head.capture_us as i64);
                    }
                    if let Some(text) = typing.take() {
                        type_text(&mut input, size, &text).await?;
                    }
                    if let Some(file) = &mut file {
                        file.write_all(&f.data).unwrap();
                    }
                }
                Assembled::Lost => {
                    lost += 1;
                    net::write_msg(&mut send, &Msg::KeyframeRequest { loss: true })
                        .await
                        .map_err(|e| e.to_string())?;
                }
                Assembled::Pending => break,
            }
        }
        tokio::select! {
            _ = &mut end => break,
            _ = tick.tick() => {}
            _ = ping.tick() => {
                let m = Msg::Ping { client_us: now_us(start) };
                net::write_msg(&mut send, &m).await.map_err(|e| e.to_string())?;
            }
            m = net::read_msg(&mut recv) => match m.map_err(|e| e.to_string())? {
                Some(Msg::Pong { client_us, server_us }) => {
                    clock.sample(client_us, server_us, now_us(start));
                }
                Some(Msg::ServerStats(s)) => eprintln!("probe: server {s:?}"),
                Some(Msg::Welcome { width, height, .. }) => size = (width, height),
                Some(Msg::Error { message }) => return Err(message),
                Some(m) => eprintln!("probe: {m:?}"),
                None => return Err("the server closed control".into()),
            },
            d = conn.read_datagram() => {
                let d = d.map_err(|e| e.to_string())?;
                reasm.push(&d, now_us(start)).map_err(|e| e.to_string())?;
            }
            Some(f) = whole_rx.recv() => reasm.push_frame(f, now_us(start)),
            uni = conn.accept_uni() => {
                let mut r = uni.map_err(|e| e.to_string())?;
                let tx = whole_tx.clone();
                tokio::spawn(async move {
                    let mut kind = [0];
                    if r.read_exact(&mut kind).await.is_err()
                        || StreamKind::from_u8(kind[0]) != Some(StreamKind::Frame)
                    {
                        return;
                    }
                    if let Ok(b) = r.read_to_end(64 << 20).await
                        && let Ok((head, data)) = wire::Fragment::read(&b)
                    {
                        let _ = tx.send(wire::Frame { head, data: data.to_vec() });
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
         capture→received µs p50 {:?} p95 {:?} max {:?}",
        frames as f64 / dur,
        bytes as f64 * 8.0 / dur / 1e6,
        clock.rtt_us(),
        pct(0.5),
        pct(0.95),
        lat.last(),
    );
    Ok(())
}

/// Click the middle of the desktop, then type `text`.
async fn type_text(s: &mut quinn::SendStream, size: (u32, u32), text: &str) -> Result<(), String> {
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
    for m in msgs {
        net::write_msg(s, &m).await.map_err(|e| e.to_string())?;
    }
    eprintln!("probe: typed {text:?}");
    Ok(())
}
