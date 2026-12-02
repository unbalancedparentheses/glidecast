//! Pairing with a PIN instead of copying fingerprints (docs/protocol.md, "Pairing").
//!
//! On the desktop, `glidecast-server pair` arms pairing for two minutes and shows a six-digit
//! PIN (a `pairing` file in the config directory, which the running server reads). The
//! client, `glidecast --pair HOST`, connects as any client does (TLS 1.3 with its own
//! certificate; the server's taken on trust for now) and, instead of Hello, runs SPAKE2 with
//! the PIN as the password and the two certificates' fingerprints as the identities. Both
//! then prove they derived the same key, bound to this very TLS session (an HMAC over its
//! exported keying material): only someone who knows the PIN completes it, a
//! man-in-the-middle (whose certificates differ on each side) gets one guess and no offline
//! attack, and a wrong guess disarms pairing. Then the server adds the client's fingerprint
//! to `authorized_clients.paired` (a file of its own: `authorized_clients` may be a
//! read-only list from Home Manager) and the client the server's to `known_servers`.

use std::io;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use glidecast_proto::wire::Msg;
use ring::hmac;
use spake2::{Ed25519Group, Identity as Who, Password, Spake2};

use crate::{read_msg, write_msg};

/// How long `glidecast-server pair` keeps pairing armed.
pub const ARMED_FOR: Duration = Duration::from_secs(120);
/// The file that arms it, in the config directory: `PIN EXPIRY` (Unix seconds).
pub const FILE: &str = "pairing";

const START: u8 = 0;
const REPLY: u8 = 1;
const CONFIRM: u8 = 2;
const DONE: u8 = 3;

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Arm pairing: a new six-digit PIN, written for the running server; returned.
pub fn arm(dir: &Path) -> io::Result<String> {
    let mut b = [0u8; 4];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut b)
        .map_err(|_| io::Error::other("no randomness"))?;
    let pin = format!("{:06}", u32::from_le_bytes(b) % 1_000_000);
    std::fs::create_dir_all(dir)?;
    let path = dir.join(FILE);
    let _ = std::fs::remove_file(&path);
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    io::Write::write_all(
        &mut o.open(&path)?,
        format!("{pin} {}\n", now() + ARMED_FOR.as_secs()).as_bytes(),
    )?;
    Ok(pin)
}

/// The armed PIN, if pairing is armed and not expired.
pub fn armed(dir: &Path) -> Option<String> {
    let s = std::fs::read_to_string(dir.join(FILE)).ok()?;
    let mut w = s.split_whitespace();
    let (pin, until) = (w.next()?, w.next()?.parse::<u64>().ok()?);
    (until > now() && pin.len() == 6).then(|| pin.to_string())
}

/// Pairing is over (used, failed or given up).
pub fn disarm(dir: &Path) {
    let _ = std::fs::remove_file(dir.join(FILE));
}

/// Keying material of this connection's TLS session, both sides the same.
fn exporter(conn: &quinn::Connection) -> Result<[u8; 32], String> {
    let mut out = [0u8; 32];
    conn.export_keying_material(&mut out, b"glidecast pairing", b"")
        .map_err(|_| "no keying material".to_string())?;
    Ok(out)
}

fn proof(key: &[u8], who: &[u8], tls: &[u8; 32]) -> hmac::Tag {
    let k = hmac::Key::new(hmac::HMAC_SHA256, key);
    let mut ctx = hmac::Context::with_key(&k);
    ctx.update(who);
    ctx.update(tls);
    ctx.sign()
}

fn verify(key: &[u8], who: &[u8], tls: &[u8; 32], tag: &[u8]) -> bool {
    let k = hmac::Key::new(hmac::HMAC_SHA256, key);
    hmac::verify(&k, &[who, &tls[..]].concat(), tag).is_ok()
}

fn step(tag: u8, data: &[u8]) -> Msg {
    Msg::Pair {
        data: [&[tag][..], data].concat(),
    }
}

async fn expect(recv: &mut quinn::RecvStream, tag: u8) -> Result<Vec<u8>, String> {
    match read_msg(recv).await.map_err(|e| e.to_string())? {
        Some(Msg::Pair { data }) if data.first() == Some(&tag) => Ok(data[1..].to_vec()),
        Some(Msg::Error { message }) => Err(message),
        Some(_) => Err("unexpected message while pairing".into()),
        None => Err("the server closed the stream".into()),
    }
}

/// The client's side, on a fresh control stream (its kind byte already written): true once
/// both sides proved the PIN. `client`, `server`: the two certificates' fingerprints.
pub async fn client(
    conn: &quinn::Connection,
    send: &mut quinn::SendStream,
    recv: &mut quinn::RecvStream,
    pin: &str,
    client_fp: &str,
    server_fp: &str,
) -> Result<(), String> {
    let tls = exporter(conn)?;
    let (s, msg_a) = Spake2::<Ed25519Group>::start_a(
        &Password::new(pin.trim().as_bytes()),
        &Who::new(client_fp.as_bytes()),
        &Who::new(server_fp.as_bytes()),
    );
    write_msg(send, &step(START, &msg_a))
        .await
        .map_err(|e| e.to_string())?;
    let reply = expect(recv, REPLY).await?;
    if reply.len() < 32 {
        return Err("a short reply".into());
    }
    let (msg_b, server_proof) = reply.split_at(reply.len() - 32);
    let key = s.finish(msg_b).map_err(|e| format!("pairing: {e:?}"))?;
    if !verify(&key, b"server", &tls, server_proof) {
        return Err("wrong PIN (or someone in between): try again with a new one".into());
    }
    let mine = proof(&key, b"client", &tls);
    write_msg(send, &step(CONFIRM, mine.as_ref()))
        .await
        .map_err(|e| e.to_string())?;
    expect(recv, DONE).await.map(|_| ())
}

/// The server's side, after the client's first message `start` (a Pair): true once both
/// proved the PIN (the caller then lets the client in). One try: whatever happens, pairing
/// is disarmed.
pub async fn server(
    conn: &quinn::Connection,
    send: &mut quinn::SendStream,
    recv: &mut quinn::RecvStream,
    start: &[u8],
    pin: &str,
    client_fp: &str,
    server_fp: &str,
) -> Result<(), String> {
    let tls = exporter(conn)?;
    let msg_a = match start.split_first() {
        Some((&START, rest)) => rest,
        _ => return Err("not a pairing start".into()),
    };
    let (s, msg_b) = Spake2::<Ed25519Group>::start_b(
        &Password::new(pin.as_bytes()),
        &Who::new(client_fp.as_bytes()),
        &Who::new(server_fp.as_bytes()),
    );
    let key = s.finish(msg_a).map_err(|e| format!("pairing: {e:?}"))?;
    let mine = proof(&key, b"server", &tls);
    write_msg(send, &step(REPLY, &[&msg_b[..], mine.as_ref()].concat()))
        .await
        .map_err(|e| e.to_string())?;
    let theirs = expect(recv, CONFIRM).await?;
    if !verify(&key, b"client", &tls, &theirs) {
        return Err("wrong PIN".into());
    }
    write_msg(send, &step(DONE, &[]))
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arm_and_disarm() {
        let d = std::env::temp_dir().join(format!("glidecast-pair-{}", std::process::id()));
        let pin = arm(&d).unwrap();
        assert_eq!(pin.len(), 6);
        assert_eq!(armed(&d).as_deref(), Some(pin.as_str()));
        disarm(&d);
        assert_eq!(armed(&d), None);
        std::fs::write(d.join(FILE), "123456 1\n").unwrap(); // expired
        assert_eq!(armed(&d), None);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn spake2_with_the_same_pin_and_identities_agrees() {
        let (a, b) = (Who::new(b"client-fp"), Who::new(b"server-fp"));
        let (sa, ma) = Spake2::<Ed25519Group>::start_a(&Password::new(b"123456"), &a, &b);
        let (sb, mb) = Spake2::<Ed25519Group>::start_b(&Password::new(b"123456"), &a, &b);
        assert_eq!(sa.finish(&mb).unwrap(), sb.finish(&ma).unwrap());
        // A different PIN, or a different server (a man in the middle): different keys.
        let (sa, ma) = Spake2::<Ed25519Group>::start_a(&Password::new(b"123456"), &a, &b);
        let (sb, mb) = Spake2::<Ed25519Group>::start_b(&Password::new(b"654321"), &a, &b);
        assert_ne!(sa.finish(&mb).unwrap(), sb.finish(&ma).unwrap());
        let mitm = Who::new(b"mitm-fp");
        let (sa, ma) = Spake2::<Ed25519Group>::start_a(&Password::new(b"123456"), &a, &mitm);
        let (sb, mb) = Spake2::<Ed25519Group>::start_b(&Password::new(b"123456"), &a, &b);
        assert_ne!(sa.finish(&mb).unwrap(), sb.finish(&ma).unwrap());
    }
}
