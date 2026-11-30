//! A headless glidecast client for testing a server: connects, receives video for a while,
//! writes the bitstream to a file and prints what arrived and how late.
//!
//!   cargo run -p glidecast-net --example probe -- HOST:PORT SECONDS [OUT.hevc]
//!
//! It never sends input. Its identity is the client's (`client.cert.der`), so a server that
//! admits the GUI client admits it too.

use std::io::Write as _;
use std::sync::Arc;
use std::time::{Duration, Instant};

use glidecast_net::{self as net, Identity, Pin, quinn};
use glidecast_proto::wire::{self, Assembled, ClockSync, Msg, Reassembler, StreamKind};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (Some(addr), Some(secs)) = (args.first(), args.get(1)) else {
        eprintln!("usage: probe HOST:PORT SECONDS [OUT]");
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
    let mut file = out.map(|p| std::fs::File::create(p).unwrap());
    let mut clock = ClockSync::default();
    let mut reasm = Reassembler::default();
    let (mut frames, mut bytes, mut keys, mut lost) = (0u64, 0u64, 0u64, 0u64);
    let mut lat: Vec<i64> = vec![];
    let mut ping = tokio::time::interval(Duration::from_millis(250));
    let end = tokio::time::sleep(Duration::from_secs(secs));
    tokio::pin!(end);
    let mut first = None;
    loop {
        tokio::select! {
            _ = &mut end => break,
            _ = ping.tick() => {
                let m = Msg::Ping { client_us: now_us(start) };
                net::write_msg(&mut send, &m).await.map_err(|e| e.to_string())?;
            }
            m = net::read_msg(&mut recv) => match m.map_err(|e| e.to_string())? {
                Some(Msg::Pong { client_us, server_us }) => {
                    clock.sample(client_us, server_us, now_us(start));
                }
                Some(Msg::ServerStats(s)) => eprintln!("probe: server {s:?}"),
                Some(Msg::Error { message }) => return Err(message),
                Some(m) => eprintln!("probe: {m:?}"),
                None => return Err("the server closed control".into()),
            },
            d = conn.read_datagram() => {
                let d = d.map_err(|e| e.to_string())?;
                match reasm.push(&d, now_us(start)).map_err(|e| e.to_string())? {
                    Assembled::Frame(f) => {
                        first.get_or_insert(Instant::now());
                        frames += 1;
                        bytes += f.data.len() as u64;
                        keys += f.head.keyframe() as u64;
                        if f.head.keyframe() {
                            eprintln!("probe: keyframe {} bytes", f.data.len());
                        }
                        if let Some(off) = clock.offset() {
                            lat.push(now_us(start) as i64 + off - f.head.capture_us as i64);
                        }
                        if let Some(file) = &mut file {
                            file.write_all(&f.data).unwrap();
                        }
                    }
                    Assembled::Lost => {
                        lost += 1;
                        net::write_msg(&mut send, &Msg::KeyframeRequest)
                            .await
                            .map_err(|e| e.to_string())?;
                    }
                    Assembled::Pending => {}
                }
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
