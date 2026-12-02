//! Finding, pairing with and waking glidecast servers, before any window opens.
//!
//! - Pairing (`--pair HOST`): the PIN `glidecast-server pair` shows on the desktop proves
//!   both sides (glidecast_net::pair); then each remembers the other.
//! - Discovery (no arguments): the tailnet's online peers (`tailscale status --json`), each
//!   tried with a QUIC handshake on the glidecast port (a server answers it even before it
//!   knows us), and the servers remembered in `known_servers`; a numbered list to pick from.
//! - Wake-on-LAN (`--wake HOST`, and on its own when a remembered server doesn't answer): the
//!   magic packet for the Ethernet address the server told us when we last connected (the
//!   config directory's `wake`), broadcast on the local network. Through Tailscale from
//!   elsewhere a broadcast reaches nothing: GLIDECAST_WAKE_CMD runs a command instead, with
//!   `{mac}` replaced (e.g. `ssh pi wakeonlan {mac}`: a device on the desktop's LAN that is
//!   always on).

use std::net::{SocketAddr, ToSocketAddrs, UdpSocket};
use std::sync::Arc;
use std::time::Duration;

use glidecast_net::{self as net, Identity, KnownServers, Pin};
use glidecast_proto::wire::{DEFAULT_PORT, StreamKind};

/// `host` with the default port unless it has one.
pub fn with_port(addr: &str) -> String {
    if addr
        .rsplit_once(':')
        .is_some_and(|(_, p)| p.parse::<u16>().is_ok())
        && !addr.ends_with(']')
    {
        addr.to_string()
    } else {
        format!("{addr}:{DEFAULT_PORT}")
    }
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

fn resolve(addr: &str) -> Result<SocketAddr, String> {
    addr.to_socket_addrs()
        .map_err(|e| format!("{addr}: {e}"))?
        .next()
        .ok_or_else(|| format!("{addr}: no address"))
}

/// A QUIC connection to `addr` with our identity, the server's certificate checked against
/// `pin` (None expected: whatever it is, seen in `pin.seen`).
async fn dial(addr: SocketAddr, pin: Arc<Pin>) -> Result<net::quinn::Connection, String> {
    let dir = net::config_dir();
    let id = Identity::load_or_create(&dir, "client").map_err(|e| format!("identity: {e}"))?;
    let bind: SocketAddr = if addr.is_ipv6() {
        "[::]:0".parse().unwrap()
    } else {
        "0.0.0.0:0".parse().unwrap()
    };
    let socket = net::udp_socket(bind).map_err(|e| e.to_string())?;
    let mut ep = net::client_endpoint(socket).map_err(|e| e.to_string())?;
    ep.set_default_client_config(net::client_config(id, pin).map_err(|e| e.to_string())?);
    ep.connect(addr, net::SERVER_NAME)
        .map_err(|e| e.to_string())?
        .await
        .map_err(|e| e.to_string())
}

/// `glidecast --pair HOST`: ask for the PIN, prove it, remember the server.
pub fn pair(host: &str) -> Result<(), String> {
    let addr = with_port(host);
    let dir = net::config_dir();
    let known = KnownServers(dir.join("known_servers"));
    let me = Identity::load_or_create(&dir, "client")
        .map_err(|e| format!("identity: {e}"))?
        .fingerprint();
    eprint!("the PIN `glidecast-server pair` shows on the desktop: ");
    let mut pin = String::new();
    std::io::stdin()
        .read_line(&mut pin)
        .map_err(|e| e.to_string())?;
    let pin = pin.trim().to_string();
    if pin.len() != 6 || !pin.bytes().all(|b| b.is_ascii_digit()) {
        return Err("a PIN is six digits".into());
    }
    let seen = Arc::new(Pin::default());
    runtime().block_on(async {
        let conn = dial(resolve(&addr)?, seen.clone()).await?;
        let server = seen.seen.lock().unwrap().clone().ok_or("no certificate")?;
        let (mut send, mut recv) = conn.open_bi().await.map_err(|e| e.to_string())?;
        send.write_all(&[StreamKind::Control as u8])
            .await
            .map_err(|e| e.to_string())?;
        net::pair::client(&conn, &mut send, &mut recv, &pin, &me, &server).await?;
        conn.close(0u32.into(), b"paired");
        match known.get(&addr) {
            Some(fp) if fp == server => {}
            Some(fp) => {
                return Err(format!(
                    "paired, but known_servers says {addr} is {fp}, not {server}: remove that \
                     line from {} and pair again",
                    dir.join("known_servers").display()
                ));
            }
            None => known.add(&addr, &server).map_err(|e| e.to_string())?,
        }
        println!("paired with {addr} ({server}); now: glidecast --video {host}");
        Ok(())
    })
}

/// A server found: its address (host:port) and how it was found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub addr: String,
    pub name: String,
    pub how: &'static str,
}

/// The tailnet's online peers, as (name, address).
fn tailnet_peers() -> Vec<(String, String)> {
    let Ok(out) = std::process::Command::new("tailscale")
        .args(["status", "--json"])
        .output()
    else {
        return Vec::new();
    };
    peers_from_status(&String::from_utf8_lossy(&out.stdout))
}

fn peers_from_status(json: &str) -> Vec<(String, String)> {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(json) else {
        return Vec::new();
    };
    let Some(peers) = v.get("Peer").and_then(|p| p.as_object()) else {
        return Vec::new();
    };
    let mut out: Vec<(String, String)> = peers
        .values()
        .filter(|p| p.get("Online").and_then(|o| o.as_bool()) == Some(true))
        .filter_map(|p| {
            let name = p
                .get("DNSName")
                .and_then(|n| n.as_str())
                .and_then(|n| n.split('.').next())
                .filter(|n| !n.is_empty())
                .or_else(|| p.get("HostName").and_then(|n| n.as_str()))?
                .to_string();
            let ip = p
                .get("TailscaleIPs")?
                .as_array()?
                .iter()
                .filter_map(|i| i.as_str())
                .find(|i| !i.contains(':'))?
                .to_string();
            Some((name, ip))
        })
        .collect();
    out.sort();
    out
}

/// Whether a glidecast server answers at `addr`: a QUIC handshake with our ALPN (it
/// completes even if the server doesn't know us yet; then it closes).
async fn answers(addr: SocketAddr) -> bool {
    let pin = Arc::new(Pin::default());
    match tokio::time::timeout(Duration::from_millis(1500), dial(addr, pin)).await {
        Ok(Ok(c)) => {
            c.close(0u32.into(), b"just looking");
            true
        }
        _ => false,
    }
}

/// The servers on the tailnet that answer, and those remembered in known_servers.
pub fn discover() -> Vec<Found> {
    let dir = net::config_dir();
    let mut found = Vec::new();
    let peers = tailnet_peers();
    let rt = runtime();
    let up: Vec<bool> = rt.block_on(async {
        let mut set = tokio::task::JoinSet::new();
        for (i, (_, ip)) in peers.iter().enumerate() {
            let a: Option<SocketAddr> = format!("{ip}:{DEFAULT_PORT}").parse().ok();
            set.spawn(async move { (i, a.is_some() && answers(a.unwrap()).await) });
        }
        let mut out = vec![false; peers.len()];
        while let Some(Ok((i, ok))) = set.join_next().await {
            out[i] = ok;
        }
        out
    });
    for ((name, ip), ok) in peers.into_iter().zip(up) {
        if ok {
            found.push(Found {
                addr: format!("{ip}:{DEFAULT_PORT}"),
                name,
                how: "tailnet",
            });
        }
    }
    for line in std::fs::read_to_string(dir.join("known_servers"))
        .unwrap_or_default()
        .lines()
    {
        if let Some(addr) = line.split_whitespace().next()
            && !found.iter().any(|f| f.addr == addr)
        {
            found.push(Found {
                addr: addr.to_string(),
                name: addr.rsplit_once(':').map_or(addr, |(h, _)| h).to_string(),
                how: "remembered",
            });
        }
    }
    found
}

/// The `last_server` file: the server last connected to, which `glidecast` with no
/// arguments (Glidecast.app from the Dock or Spotlight) connects to again.
fn last_file() -> std::path::PathBuf {
    net::config_dir().join("last_server")
}

/// The server last connected to, if any.
pub fn last() -> Option<String> {
    let s = std::fs::read_to_string(last_file()).ok()?;
    let s = s.trim();
    (!s.is_empty()).then(|| s.to_string())
}

/// Remember `addr` (host:port) as the server to connect to with no arguments.
pub fn remember_last(addr: &str) {
    if last().as_deref() != Some(addr) {
        let _ = std::fs::create_dir_all(net::config_dir());
        let _ = std::fs::write(last_file(), format!("{addr}\n"));
    }
}

/// No arguments and none remembered: list the servers found and read a choice from the
/// terminal (or, started as an app with no terminal, from a list on the Mac's screen).
pub fn pick() -> Option<String> {
    eprintln!("looking for glidecast servers (the tailnet, and those remembered)…");
    let found = discover();
    if found.is_empty() {
        crate::fail(
            "no glidecast server found. On the desktop: glidecast-server (see the README); \
             then glidecast --pair HOST, or glidecast --video HOST",
        );
    }
    for (i, f) in found.iter().enumerate() {
        eprintln!("  {}  {}  {} ({})", i + 1, f.name, f.addr, f.how);
    }
    if found.len() == 1 {
        eprintln!("connecting to {}", found[0].addr);
        return Some(found[0].addr.clone());
    }
    use std::io::IsTerminal;
    if !std::io::stdin().is_terminal() {
        let names: Vec<String> = found
            .iter()
            .map(|f| format!("{}  {} ({})", f.name, f.addr, f.how))
            .collect();
        return choose(&names).map(|i| found[i].addr.clone());
    }
    eprint!("which? ");
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).ok()?;
    let n: usize = line.trim().parse().ok()?;
    found.get(n.checked_sub(1)?).map(|f| f.addr.clone())
}

/// One of `items`, picked in a list on the screen (macOS, no terminal to ask in).
fn choose(items: &[String]) -> Option<usize> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    let out = std::process::Command::new("/usr/bin/osascript")
        .args([
            "-e",
            "on run argv",
            "-e",
            "set c to choose from list argv with title \"glidecast\" with prompt \"Connect to:\" default items {item 1 of argv}",
            "-e",
            "if c is false then return \"\"",
            "-e",
            "return item 1 of c",
            "-e",
            "end run",
        ])
        .args(items)
        .output()
        .ok()?;
    let chosen = String::from_utf8_lossy(&out.stdout).trim_end().to_string();
    items.iter().position(|i| *i == chosen)
}

/// The `wake` file: lines of `host:port mac`.
fn wake_file() -> std::path::PathBuf {
    net::config_dir().join("wake")
}

/// The server at `addr` told us its Ethernet address: kept for waking it later.
pub fn remember_mac(addr: &str, mac: [u8; 6]) {
    if mac == [0; 6] {
        return;
    }
    let mac = fmt_mac(mac);
    let path = wake_file();
    let old = std::fs::read_to_string(&path).unwrap_or_default();
    if old.lines().any(|l| l == format!("{addr} {mac}")) {
        return;
    }
    let mut text: String = old
        .lines()
        .filter(|l| l.split_whitespace().next() != Some(addr))
        .map(|l| format!("{l}\n"))
        .collect();
    text.push_str(&format!("{addr} {mac}\n"));
    let _ = std::fs::create_dir_all(net::config_dir());
    let _ = std::fs::write(&path, text);
}

/// The Ethernet address remembered for `addr` (host or host:port).
pub fn mac_for(addr: &str) -> Option<[u8; 6]> {
    let addr = with_port(addr);
    std::fs::read_to_string(wake_file())
        .ok()?
        .lines()
        .find_map(|l| {
            let mut w = l.split_whitespace();
            (w.next() == Some(addr.as_str())).then(|| w.next().and_then(parse_mac))?
        })
}

fn fmt_mac(m: [u8; 6]) -> String {
    m.map(|b| format!("{b:02x}")).join(":")
}

fn parse_mac(s: &str) -> Option<[u8; 6]> {
    let b: Vec<u8> = s
        .split(':')
        .map(|h| u8::from_str_radix(h, 16).ok())
        .collect::<Option<_>>()?;
    b.try_into().ok()
}

/// The magic packet: six 0xFF, then the address sixteen times.
pub fn magic_packet(mac: [u8; 6]) -> Vec<u8> {
    let mut p = vec![0xFF; 6];
    for _ in 0..16 {
        p.extend_from_slice(&mac);
    }
    p
}

/// Wake the server at `addr`: GLIDECAST_WAKE_CMD if set, else a broadcast on this network.
pub fn wake(addr: &str) -> Result<(), String> {
    let mac = mac_for(addr).ok_or_else(|| {
        format!("no Ethernet address remembered for {addr}: connect to it once while it is up")
    })?;
    if let Ok(cmd) = std::env::var("GLIDECAST_WAKE_CMD") {
        let cmd = cmd.replace("{mac}", &fmt_mac(mac));
        let ok = std::process::Command::new("sh")
            .args(["-c", &cmd])
            .status()
            .map_err(|e| e.to_string())?
            .success();
        return if ok {
            Ok(())
        } else {
            Err(format!("{cmd}: failed"))
        };
    }
    let s = UdpSocket::bind("0.0.0.0:0").map_err(|e| e.to_string())?;
    s.set_broadcast(true).map_err(|e| e.to_string())?;
    let p = magic_packet(mac);
    for port in [9, 7] {
        s.send_to(&p, ("255.255.255.255", port))
            .map_err(|e| e.to_string())?;
    }
    eprintln!(
        "glidecast: sent Wake-on-LAN for {} on this network (from elsewhere, set GLIDECAST_WAKE_CMD)",
        fmt_mac(mac)
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ports_and_macs() {
        assert_eq!(with_port("desktop"), format!("desktop:{DEFAULT_PORT}"));
        assert_eq!(with_port("desktop:7421"), "desktop:7421");
        assert_eq!(with_port("[fd7a::1]"), format!("[fd7a::1]:{DEFAULT_PORT}"));
        let m = [0xa8, 0xa1, 0x59, 1, 2, 0xff];
        assert_eq!(parse_mac(&fmt_mac(m)), Some(m));
        let p = magic_packet(m);
        assert_eq!(p.len(), 102);
        assert_eq!(&p[..6], &[0xFF; 6]);
        assert_eq!(&p[96..], &m);
    }

    #[test]
    fn tailnet_peers_online_with_ipv4() {
        let json = r#"{"Peer":{
            "a":{"DNSName":"desktop.tail1234.ts.net.","HostName":"desktop","Online":true,
                 "TailscaleIPs":["100.79.76.110","fd7a::1"]},
            "b":{"DNSName":"phone.tail1234.ts.net.","Online":false,"TailscaleIPs":["100.1.1.1"]},
            "c":{"HostName":"nas","Online":true,"TailscaleIPs":["fd7a::2","100.2.2.2"]}}}"#;
        assert_eq!(
            peers_from_status(json),
            vec![
                ("desktop".to_string(), "100.79.76.110".to_string()),
                ("nas".to_string(), "100.2.2.2".to_string())
            ]
        );
    }
}
