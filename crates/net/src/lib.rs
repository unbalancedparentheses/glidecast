//! glidecast's QUIC transport, shared by client and server: the endpoints' configuration,
//! identities (self-signed certificates) pinned by fingerprint in both directions, and
//! framed [`Msg`]s on streams.
//!
//! Trust works like ssh (docs/protocol.md, "Security"): each side has a self-signed
//! certificate made on first run. The client pins the server's fingerprint (given by flag, or
//! trusted on first use and remembered in `known_servers`); the server admits only clients
//! whose fingerprints are in its `authorized_clients`. TLS 1.3 proves each side holds its
//! key; the fingerprints say whose keys they are.

use std::fs;
use std::io::{self, Write as _};
use std::net::{SocketAddr, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use glidecast_proto::wire::{ALPN, Msg};
use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use rustls::DigitallySignedStruct;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};

pub mod pair;

pub use quinn;

/// Where glidecast keeps its keys and trust files: `$XDG_CONFIG_HOME/glidecast`, else
/// `~/.config/glidecast` (`%APPDATA%\glidecast` on Windows).
pub fn config_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("XDG_CONFIG_HOME").filter(|d| !d.is_empty()) {
        return PathBuf::from(d).join("glidecast");
    }
    if cfg!(windows)
        && let Some(d) = std::env::var_os("APPDATA")
    {
        return PathBuf::from(d).join("glidecast");
    }
    let home = std::env::var_os("HOME").map_or_else(|| PathBuf::from("."), PathBuf::from);
    home.join(".config").join("glidecast")
}

/// A certificate and its key.
pub struct Identity {
    pub cert: CertificateDer<'static>,
    pub key: PrivatePkcs8KeyDer<'static>,
}

impl Identity {
    pub fn fingerprint(&self) -> String {
        fingerprint(&self.cert)
    }

    /// `<dir>/<name>.cert.der` and `.key.der`, made (self-signed) if they don't exist yet.
    pub fn load_or_create(dir: &Path, name: &str) -> io::Result<Identity> {
        let (cp, kp) = (
            dir.join(format!("{name}.cert.der")),
            dir.join(format!("{name}.key.der")),
        );
        if let (Ok(cert), Ok(key)) = (fs::read(&cp), fs::read(&kp)) {
            return Ok(Identity {
                cert: cert.into(),
                key: key.into(),
            });
        }
        let made = rcgen::generate_simple_self_signed(vec!["glidecast".into()])
            .map_err(io::Error::other)?;
        let cert = made.cert.der().to_vec();
        let key = made.signing_key.serialize_der();
        fs::create_dir_all(dir)?;
        write_private(&kp, &key)?;
        fs::write(&cp, &cert)?;
        Ok(Identity {
            cert: cert.into(),
            key: key.into(),
        })
    }
}

fn write_private(path: &Path, data: &[u8]) -> io::Result<()> {
    let mut o = fs::OpenOptions::new();
    o.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    o.open(path)?.write_all(data)
}

/// SHA-256 of a certificate, as lowercase hex.
pub fn fingerprint(cert: &[u8]) -> String {
    let d = ring::digest::digest(&ring::digest::SHA256, cert);
    d.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

/// Fingerprints as people paste them: colons, spaces and case don't matter.
pub fn normalize(fp: &str) -> String {
    fp.chars()
        .filter(char::is_ascii_hexdigit)
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// Lines of a trust file, minus blanks and `#` comments.
fn lines(path: &Path) -> Vec<String> {
    fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(|l| l.split('#').next().unwrap_or("").trim().to_string())
        .filter(|l| !l.is_empty())
        .collect()
}

fn append(path: &Path, line: &str) -> io::Result<()> {
    if let Some(d) = path.parent() {
        fs::create_dir_all(d)?;
    }
    let mut f = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    writeln!(f, "{line}")
}

/// The server's list of client fingerprints it lets in: `authorized_clients`, one per line,
/// anything after it on the line a comment; and those paired with a PIN, in
/// `authorized_clients.paired` beside it (the first may be read-only, from Home Manager).
pub struct AuthorizedClients(pub PathBuf);

impl AuthorizedClients {
    pub fn contains(&self, fp: &str) -> bool {
        [self.0.clone(), self.paired()].iter().any(|p| {
            lines(p).iter().any(|l| {
                l.split_whitespace()
                    .next()
                    .is_some_and(|f| normalize(f) == fp)
            })
        })
    }

    fn paired(&self) -> PathBuf {
        let mut p = self.0.clone().into_os_string();
        p.push(".paired");
        p.into()
    }

    /// A client paired with a PIN.
    pub fn add_paired(&self, fp: &str, comment: &str) -> io::Result<()> {
        append(&self.paired(), &format!("{} {comment}", normalize(fp)))
    }

    pub fn add(&self, fp: &str, comment: &str) -> io::Result<()> {
        append(&self.0, &format!("{} {comment}", normalize(fp)))
    }
}

/// The client's remembered servers: `known_servers`, lines of `host:port fingerprint`.
pub struct KnownServers(pub PathBuf);

impl KnownServers {
    pub fn get(&self, host: &str) -> Option<String> {
        lines(&self.0).iter().find_map(|l| {
            let mut w = l.split_whitespace();
            (w.next() == Some(host)).then(|| w.next().map(normalize))?
        })
    }

    pub fn add(&self, host: &str, fp: &str) -> io::Result<()> {
        append(&self.0, &format!("{host} {fp}"))
    }
}

/// QUIC settings both ends share. Video datagrams want big buffers: a keyframe of a 5120×1440
/// desktop is a few hundred kilobytes, sent at once.
pub fn transport() -> quinn::TransportConfig {
    let mut t = quinn::TransportConfig::default();
    t.max_idle_timeout(Some(Duration::from_secs(10).try_into().unwrap()))
        .keep_alive_interval(Some(Duration::from_secs(2)))
        .datagram_receive_buffer_size(Some(16 << 20))
        .datagram_send_buffer_size(16 << 20)
        .congestion_controller_factory(congestion())
        .stream_receive_window((4u32 << 20).into())
        .receive_window((32u32 << 20).into())
        .send_window(32 << 20);
    t
}

/// The congestion controller: BBR (GLIDECAST_CC=cubic for Cubic). Video datagrams are
/// congestion controlled too, and Cubic's window shrinks with every loss, random or not: at
/// 100 ms and 5% random loss it carried ~0.5 Mbit/s and a scrolling terminal got 7 frames a
/// second of its 30; BBR paces at the bandwidth it measures and takes loss as no sign of
/// congestion (docs/benchmark.md). The server's pacer still slows down for a queue or a loss
/// while it pushes. Somewhat more than slow start's 14 kB to begin with, so a keyframe isn't
/// held back for many round trips.
fn congestion() -> Arc<dyn quinn::congestion::ControllerFactory + Send + Sync> {
    const INITIAL: u64 = 256 << 10;
    match std::env::var("GLIDECAST_CC").as_deref() {
        Ok("cubic") => Arc::new({
            let mut c = quinn::congestion::CubicConfig::default();
            c.initial_window(INITIAL);
            c
        }),
        _ => Arc::new({
            let mut c = quinn::congestion::BbrConfig::default();
            c.initial_window(INITIAL);
            c
        }),
    }
}

/// A UDP socket with large kernel buffers (the defaults drop keyframe bursts).
pub fn udp_socket(addr: SocketAddr) -> io::Result<UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let s = Socket::new(Domain::for_address(addr), Type::DGRAM, Some(Protocol::UDP))?;
    if addr.is_ipv6() {
        let _ = s.set_only_v6(false);
    }
    // Best effort: the kernel caps these (net.core.rmem_max on Linux).
    let _ = s.set_recv_buffer_size(8 << 20);
    let _ = s.set_send_buffer_size(8 << 20);
    s.bind(&addr.into())?;
    Ok(s.into())
}

/// A client endpoint on `socket`. With `GLIDECAST_LOSS=P` (0 to 1) it drops that share of
/// the packets it sends, at random: loss on the way to the server, for testing how input and
/// acknowledgements cope (docs/benchmark.md). Without it, a plain endpoint.
pub fn client_endpoint(socket: UdpSocket) -> io::Result<quinn::Endpoint> {
    let runtime: Arc<dyn quinn::Runtime> = Arc::new(quinn::TokioRuntime);
    let inner = runtime.wrap_udp_socket(socket)?;
    let loss = std::env::var("GLIDECAST_LOSS")
        .ok()
        .and_then(|v| v.parse::<f64>().ok())
        .filter(|p| *p > 0.0);
    let socket: Arc<dyn quinn::AsyncUdpSocket> = match loss {
        Some(p) => {
            eprintln!(
                "glidecast: dropping {:.0}% of the packets sent (GLIDECAST_LOSS)",
                p * 100.0
            );
            Arc::new(Lossy {
                inner,
                threshold: (p.min(1.0) * u32::MAX as f64) as u32,
                state: std::sync::atomic::AtomicU64::new(0x9E37_79B9_7F4A_7C15),
            })
        }
        None => inner,
    };
    quinn::Endpoint::new_with_abstract_socket(
        quinn::EndpointConfig::default(),
        None,
        socket,
        runtime,
    )
}

/// A socket that loses some of what it sends (`client_endpoint`).
#[derive(Debug)]
struct Lossy {
    inner: Arc<dyn quinn::AsyncUdpSocket>,
    /// Out of u32::MAX: drop when the next random number is below it.
    threshold: u32,
    state: std::sync::atomic::AtomicU64,
}

impl Lossy {
    /// xorshift64*: enough randomness for a test, no dependency.
    fn drop_next(&self) -> bool {
        use std::sync::atomic::Ordering;
        let mut x = self.state.load(Ordering::Relaxed);
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.state.store(x, Ordering::Relaxed);
        ((x.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 32) as u32) < self.threshold
    }
}

impl quinn::AsyncUdpSocket for Lossy {
    fn create_io_poller(self: Arc<Self>) -> std::pin::Pin<Box<dyn quinn::UdpPoller>> {
        self.inner.clone().create_io_poller()
    }

    fn try_send(&self, transmit: &quinn::udp::Transmit) -> io::Result<()> {
        if self.drop_next() {
            return Ok(()); // "sent"
        }
        self.inner.try_send(transmit)
    }

    fn poll_recv(
        &self,
        cx: &mut std::task::Context,
        bufs: &mut [io::IoSliceMut<'_>],
        meta: &mut [quinn::udp::RecvMeta],
    ) -> std::task::Poll<io::Result<usize>> {
        self.inner.poll_recv(cx, bufs, meta)
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.inner.local_addr()
    }

    // One packet per send, so each is dropped on its own.
    fn max_transmit_segments(&self) -> usize {
        1
    }

    fn max_receive_segments(&self) -> usize {
        self.inner.max_receive_segments()
    }

    fn may_fragment(&self) -> bool {
        self.inner.may_fragment()
    }
}

fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// The server's endpoint configuration. Every client must present a certificate (any: the
/// server checks its fingerprint against `authorized_clients` after the handshake, so it can
/// say which one was refused).
pub fn server_config(id: Identity) -> io::Result<quinn::ServerConfig> {
    let p = provider();
    let mut tls = rustls::ServerConfig::builder_with_provider(p.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(io::Error::other)?
        .with_client_cert_verifier(Arc::new(AnyClient(p)))
        .with_single_cert(vec![id.cert], PrivateKeyDer::Pkcs8(id.key))
        .map_err(io::Error::other)?;
    tls.alpn_protocols = vec![ALPN.to_vec()];
    tls.max_early_data_size = 0;
    let crypto = QuicServerConfig::try_from(tls).map_err(io::Error::other)?;
    let mut c = quinn::ServerConfig::with_crypto(Arc::new(crypto));
    c.transport_config(Arc::new(transport()));
    Ok(c)
}

/// What the client expects of the server's certificate, and what it saw.
#[derive(Debug, Default)]
pub struct Pin {
    /// The fingerprint it must have; None: trust on first use.
    pub expected: Option<String>,
    /// The fingerprint the server presented.
    pub seen: Mutex<Option<String>>,
}

/// The client's endpoint configuration: `id` to present, the server checked against `pin`.
pub fn client_config(id: Identity, pin: Arc<Pin>) -> io::Result<quinn::ClientConfig> {
    let p = provider();
    let mut tls = rustls::ClientConfig::builder_with_provider(p.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(io::Error::other)?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(Pinned { pin, provider: p }))
        .with_client_auth_cert(vec![id.cert], PrivateKeyDer::Pkcs8(id.key))
        .map_err(io::Error::other)?;
    tls.alpn_protocols = vec![ALPN.to_vec()];
    let crypto = QuicClientConfig::try_from(tls).map_err(io::Error::other)?;
    let mut c = quinn::ClientConfig::new(Arc::new(crypto));
    c.transport_config(Arc::new(transport()));
    Ok(c)
}

/// The server name the client asks for (certificates are pinned, not named).
pub const SERVER_NAME: &str = "glidecast";

/// The fingerprint of the certificate the peer presented.
pub fn peer_fingerprint(conn: &quinn::Connection) -> Option<String> {
    let certs = conn
        .peer_identity()?
        .downcast::<Vec<CertificateDer<'static>>>()
        .ok()?;
    certs.first().map(|c| fingerprint(c))
}

#[derive(Debug)]
struct Pinned {
    pin: Arc<Pin>,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let fp = fingerprint(end_entity);
        *self.pin.seen.lock().unwrap() = Some(fp.clone());
        match &self.pin.expected {
            Some(want) if *want != fp => Err(rustls::Error::General(format!(
                "the server's certificate is {fp}, not the pinned {want}"
            ))),
            _ => Ok(ServerCertVerified::assertion()),
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// Accepts any client certificate whose holder proves it has the key; who it is gets checked
/// after the handshake.
#[derive(Debug)]
struct AnyClient(Arc<CryptoProvider>);

impl ClientCertVerifier for AnyClient {
    fn root_hint_subjects(&self) -> &[rustls::DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

/// Write one message.
pub async fn write_msg(s: &mut quinn::SendStream, m: &Msg) -> io::Result<()> {
    s.write_all(&m.encode()).await.map_err(io::Error::other)
}

/// Read one message of up to `max` bytes (a clipboard stream's: `MAX_CLIPBOARD`);
/// None when the peer finished the stream cleanly.
pub async fn read_msg_max(r: &mut quinn::RecvStream, max: usize) -> io::Result<Option<Msg>> {
    let mut head = [0; 4];
    match r.read_exact(&mut head).await {
        Ok(()) => {}
        Err(quinn::ReadExactError::FinishedEarly(0)) => return Ok(None),
        Err(e) => return Err(io::Error::other(e)),
    }
    let n = u32::from_le_bytes(head) as usize;
    if n == 0 || n > max {
        return Err(io::Error::other("bad message length"));
    }
    let mut body = vec![0; n];
    r.read_exact(&mut body).await.map_err(io::Error::other)?;
    Msg::decode(&body).map(Some).map_err(io::Error::other)
}

/// The messages of a stream as they come, read by a task of their own. [`read_msg`] is not
/// cancel-safe: a message half read when a `select!` takes another branch is lost, and the
/// stream's framing with it ("bad message length"; it happened on a lossy link, where a
/// message's bytes come in pieces). A loop that selects over a stream takes this instead.
/// After `Ok(None)` (finished) or an error, nothing more; a closed channel is the same as
/// finished.
pub fn reader(
    mut r: quinn::RecvStream,
) -> tokio::sync::mpsc::UnboundedReceiver<io::Result<Option<Msg>>> {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        loop {
            let m = read_msg(&mut r).await;
            let more = matches!(m, Ok(Some(_)));
            if tx.send(m).is_err() || !more {
                break;
            }
        }
    });
    rx
}

/// Read one message; None when the peer finished the stream cleanly.
pub async fn read_msg(r: &mut quinn::RecvStream) -> io::Result<Option<Msg>> {
    let mut head = [0; 4];
    match r.read_exact(&mut head).await {
        Ok(()) => {}
        Err(quinn::ReadExactError::FinishedEarly(0)) => return Ok(None),
        Err(e) => return Err(io::Error::other(e)),
    }
    let n = Msg::frame_len(head).map_err(io::Error::other)?;
    let mut body = vec![0; n];
    r.read_exact(&mut body).await.map_err(io::Error::other)?;
    Msg::decode(&body).map(Some).map_err(io::Error::other)
}

#[cfg(test)]
mod tests {
    use super::*;
    use glidecast_proto::wire::{self, StreamKind};

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("glidecast-net-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn identity_persists() {
        let d = tmp("id");
        let a = Identity::load_or_create(&d, "server").unwrap();
        let b = Identity::load_or_create(&d, "server").unwrap();
        assert_eq!(a.fingerprint(), b.fingerprint());
        assert_eq!(a.fingerprint().len(), 64);
        fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn trust_files() {
        let d = tmp("trust");
        let auth = AuthorizedClients(d.join("authorized_clients"));
        assert!(!auth.contains("ab"));
        auth.add("AB:CD", "the mac").unwrap();
        assert!(auth.contains("abcd"));
        let known = KnownServers(d.join("known_servers"));
        assert_eq!(known.get("desktop:7420"), None);
        known.add("desktop:7420", "abcd").unwrap();
        known.add("other:1", "ef").unwrap();
        assert_eq!(known.get("desktop:7420").as_deref(), Some("abcd"));
        fs::remove_dir_all(d).unwrap();
    }

    /// A real handshake over loopback: pinning, client identity, a message and a datagram.
    #[test]
    fn handshake_and_pinning() {
        let d = tmp("hs");
        let server_id = Identity::load_or_create(&d, "server").unwrap();
        let server_fp = server_id.fingerprint();
        let client_id = || Identity::load_or_create(&d, "client").unwrap();
        let client_fp = client_id().fingerprint();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let server = quinn::Endpoint::server(
                server_config(server_id).unwrap(),
                "127.0.0.1:0".parse().unwrap(),
            )
            .unwrap();
            let addr = server.local_addr().unwrap();
            let accept = tokio::spawn(async move {
                let conn = loop {
                    if let Ok(c) = server.accept().await.unwrap().await {
                        break c;
                    }
                };
                let fp = peer_fingerprint(&conn).unwrap();
                let (_, mut recv) = conn.accept_bi().await.unwrap();
                let mut kind = [0];
                recv.read_exact(&mut kind).await.unwrap();
                let m = read_msg(&mut recv).await.unwrap().unwrap();
                let dg = conn.read_datagram().await.unwrap();
                (fp, kind[0], m, dg)
            });

            let client_ep = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
            // The wrong pin fails.
            let wrong = Arc::new(Pin {
                expected: Some("00".repeat(32)),
                ..Default::default()
            });
            let cfg = client_config(client_id(), wrong).unwrap();
            let r = client_ep
                .connect_with(cfg, addr, SERVER_NAME)
                .unwrap()
                .await;
            assert!(r.is_err());
            // Trust on first use sees the server's fingerprint.
            let pin = Arc::new(Pin::default());
            let cfg = client_config(client_id(), pin.clone()).unwrap();
            let conn = client_ep
                .connect_with(cfg, addr, SERVER_NAME)
                .unwrap()
                .await
                .unwrap();
            assert_eq!(pin.seen.lock().unwrap().as_deref(), Some(&*server_fp));
            let (mut send, _recv) = conn.open_bi().await.unwrap();
            send.write_all(&[StreamKind::Control as u8]).await.unwrap();
            let hello = Msg::Hello {
                version: wire::VERSION,
                codecs: wire::codec::HEVC,
                name: "test".into(),
                features: 0,
                refresh_hz: 0,
            };
            write_msg(&mut send, &hello).await.unwrap();
            conn.send_datagram(vec![1, 2, 3].into()).unwrap();
            let (fp, kind, m, dg) = accept.await.unwrap();
            assert_eq!(fp, client_fp);
            assert_eq!(kind, StreamKind::Control as u8);
            assert_eq!(m, hello);
            assert_eq!(&dg[..], &[1, 2, 3]);
        });
        fs::remove_dir_all(d).unwrap();
    }

    /// Pairing over a real loopback connection: the right PIN pairs, a wrong one doesn't.
    #[test]
    fn pairing_over_quic() {
        let d = tmp("pair");
        let server_id = Identity::load_or_create(&d, "server").unwrap();
        let server_fp = server_id.fingerprint();
        let client_fp = Identity::load_or_create(&d, "client")
            .unwrap()
            .fingerprint();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let server = quinn::Endpoint::server(
                server_config(server_id).unwrap(),
                "127.0.0.1:0".parse().unwrap(),
            )
            .unwrap();
            let addr = server.local_addr().unwrap();
            let sfp = server_fp.clone();
            let accept = tokio::spawn(async move {
                let mut results = Vec::new();
                for _ in 0..2 {
                    let conn = server.accept().await.unwrap().await.unwrap();
                    let fp = peer_fingerprint(&conn).unwrap();
                    let (mut send, mut recv) = conn.accept_bi().await.unwrap();
                    let mut kind = [0];
                    recv.read_exact(&mut kind).await.unwrap();
                    let Some(Msg::Pair { data }) = read_msg(&mut recv).await.unwrap() else {
                        panic!("not a pairing");
                    };
                    let r =
                        pair::server(&conn, &mut send, &mut recv, &data, "424242", &fp, &sfp).await;
                    if r.is_err() {
                        let _ = write_msg(
                            &mut send,
                            &Msg::Error {
                                message: "wrong PIN".into(),
                            },
                        )
                        .await;
                    }
                    results.push(r.is_ok());
                    let _ = send.finish();
                    conn.closed().await;
                }
                results
            });
            let client_ep = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
            let mut got = Vec::new();
            for pin in ["424242", "111111"] {
                let seen = Arc::new(Pin::default());
                let cfg = client_config(
                    Identity::load_or_create(&d, "client").unwrap(),
                    seen.clone(),
                )
                .unwrap();
                let conn = client_ep
                    .connect_with(cfg, addr, SERVER_NAME)
                    .unwrap()
                    .await
                    .unwrap();
                let sfp = seen.seen.lock().unwrap().clone().unwrap();
                let (mut send, mut recv) = conn.open_bi().await.unwrap();
                send.write_all(&[StreamKind::Control as u8]).await.unwrap();
                let r = pair::client(&conn, &mut send, &mut recv, pin, &client_fp, &sfp).await;
                got.push(r.is_ok());
                conn.close(0u32.into(), b"done");
            }
            assert_eq!(got, vec![true, false]);
            assert_eq!(accept.await.unwrap(), vec![true, false]);
        });
        fs::remove_dir_all(d).unwrap();
    }
}
