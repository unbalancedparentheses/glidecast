//! Pacing: video datagrams leave at a steady rate instead of in one burst per frame. A
//! keyframe of the whole desktop is hundreds of kilobytes; blasted at once into a link of a
//! few tens of Mbit/s (a home upload, a phone), most of it is dropped at the first queue.
//!
//! The rate adapts: down by 30% when the client reports a loss while we had a backlog
//! (congestion we caused; a loss with nothing queued is the network's noise and changes
//! nothing), down 15% when the round trip stays over twice the path's own while we push (a
//! queue building somewhere), and otherwise towards what QUIC's congestion control finds the
//! path carries (window / round trip, which keyframes on reliable streams measure), by a
//! quarter at most each second, between the floor and `max`.
//! The encoder's bitrate follows it ([`Pacer::target`]), so the picture gets the link's
//! capacity, not a fixed 10 Mbit/s. A stopgap for real delay-based control (ROADMAP phase 6).
//!
//! The backlog also gates capture: while more than a frame's worth is waiting, the video
//! thread doesn't capture the next frame, so latency stays bounded and the frame rate drops
//! to what the link carries.
//!
//! Loss repair (`feature::REPAIR`, glidecast_proto::repair) lives here too, as the pacer is
//! what sees every datagram go: it keeps the last [`KEEP`] of them to send again when the
//! client asks ([`Pacer::resend`], ahead of everything waiting), repeats a burst's last
//! datagram once [`TAIL_REPEAT`] after it (so a frame lost whole with nothing after it is
//! noticed), and chooses parity by the round trip and the loss QUIC sees ([`Repair`]).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use glidecast_net::quinn;
use glidecast_proto::repair::{self, Nack};
use glidecast_proto::wire::{Fragment, datagram};

/// What may go out at once, unpaced: a small frame never waits.
const BURST: f64 = 32_000.0;

/// Datagrams sent are kept this long, to send again (and at most [`KEEP_BYTES`]).
const KEEP: Duration = Duration::from_secs(1);
const KEEP_BYTES: usize = 16 << 20;
/// Frames of at most this many fragments are short (see [`Repair`]).
const SHORT: usize = 1;
/// A burst's last datagram goes again once this long after it, if nothing follows.
const TAIL_REPEAT: Duration = Duration::from_millis(30);

/// How lost video datagrams are repaired (GLIDECAST_REPAIR on the server): `auto` (the
/// default) asks-and-resends, and while QUIC sees loss adds parity to short frames (of
/// [`SHORT`] fragment: typing's echo; a resend of one waits for the loss to be noticed,
/// at worst [`TAIL_REPEAT`], not just a round trip, and the parity is one datagram) and,
/// when the round trip is at least GLIDECAST_FEC_RTT_MS (20), to every frame; `nack` never
/// adds parity; `fec` always does (benchmarks); `off` doesn't offer the feature.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Repair {
    Off,
    Nack,
    Auto { fec_rtt: Duration },
    Fec,
}

impl Repair {
    pub fn from_env() -> Repair {
        let fec_rtt = Duration::from_millis(
            std::env::var("GLIDECAST_FEC_RTT_MS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(20),
        );
        match std::env::var("GLIDECAST_REPAIR").as_deref() {
            Ok("off") | Ok("0") => Repair::Off,
            Ok("nack") => Repair::Nack,
            Ok("fec") => Repair::Fec,
            _ => Repair::Auto { fec_rtt },
        }
    }

    /// Parity's group size for this round trip and share of packets lost (0: none), for
    /// short frames and for the rest. The more is lost, the smaller the groups: one parity
    /// fixes one loss per group.
    fn group(self, rtt: Duration, loss: f64) -> (u8, u8) {
        let k = if loss < 0.02 {
            10
        } else if loss < 0.06 {
            5
        } else {
            3
        };
        match self {
            Repair::Off | Repair::Nack => (0, 0),
            Repair::Fec => (k, k),
            Repair::Auto { .. } if loss < 0.002 => (0, 0),
            Repair::Auto { fec_rtt } if rtt >= fec_rtt => (k, k),
            Repair::Auto { .. } => (k, 0),
        }
    }
}

/// One frame's datagrams, kept to send again.
struct Sent {
    at: Instant,
    stream: u16,
    frame: u32,
    /// Its fragments, by index (no parity).
    data: Vec<Vec<u8>>,
}

#[derive(Default)]
struct History {
    frames: VecDeque<Sent>,
    bytes: usize,
}

/// What repair sent (logged when the session ends).
#[derive(Default, Debug)]
pub struct RepairStats {
    pub asked: u64,
    pub resent: u64,
    pub missing: u64,
    pub parity: u64,
    pub tails: u64,
}

pub struct Pacer {
    queue: Mutex<VecDeque<Vec<u8>>>,
    wake: Condvar,
    queued: AtomicUsize,
    rate: AtomicU64,
    min: u64,
    max: u64,
    start: u64,
    stop: AtomicBool,
    /// Rate control's bookkeeping: the last cut, and bytes sent this second.
    control: Mutex<Control>,
    /// Loss repair: off unless agreed ([`Pacer::repair`]); the datagrams kept; parity's
    /// group size now (0: none); what it did.
    repair: Mutex<Option<Repair>>,
    history: Mutex<History>,
    fec: AtomicU8,
    fec_short: AtomicU8,
    pub repaired: Mutex<RepairStats>,
}

struct Control {
    last_cut: Instant,
    /// The last time more than a burst was waiting.
    last_busy: Option<Instant>,
    since: Instant,
    sent: u64,
    busy: bool,
    /// The last second's round trip was well over the path's own.
    queueing: bool,
    /// QUIC's packets sent and lost at the last look, and the share lost (smoothed).
    sent_packets: u64,
    lost_packets: u64,
    loss: f64,
}

impl Pacer {
    /// Start at `start` bit/s, never above `max`.
    pub fn new(conn: quinn::Connection, start: u64, max: u64) -> Arc<Pacer> {
        let p = Arc::new(Pacer {
            queue: Mutex::default(),
            wake: Condvar::new(),
            queued: AtomicUsize::new(0),
            rate: AtomicU64::new(start.min(max)),
            min: 1_000_000,
            max,
            start: start.min(max),
            stop: AtomicBool::new(false),
            control: Mutex::new(Control {
                last_cut: Instant::now(),
                last_busy: None,
                since: Instant::now(),
                sent: 0,
                busy: false,
                queueing: false,
                sent_packets: 0,
                lost_packets: 0,
                loss: 0.0,
            }),
            repair: Mutex::new(None),
            history: Mutex::default(),
            fec: AtomicU8::new(0),
            fec_short: AtomicU8::new(0),
            repaired: Mutex::default(),
        });
        let q = p.clone();
        thread::Builder::new()
            .name("pacer".into())
            .spawn(move || q.run(conn))
            .unwrap();
        p
    }

    /// Loss repair agreed with the client, done this way.
    pub fn repair(&self, how: Repair) {
        *self.repair.lock().unwrap() = Some(how);
    }

    /// One encoded frame as datagrams of at most `max` bytes: with parity when repair
    /// chose it for a frame of its length.
    pub fn fragments(&self, head: Fragment, data: &[u8], max: usize) -> Vec<Vec<u8>> {
        let short = data.len() <= SHORT * max.saturating_sub(Fragment::LEN + repair::PARITY_EXTRA);
        let k = if short { &self.fec_short } else { &self.fec };
        repair::fragments(head, data, max, k.load(Ordering::Relaxed))
    }

    /// The client lacks these: what is still kept goes again, ahead of everything waiting.
    /// A loss all the same: if we were pushing, slow down ([`Pacer::loss`]; repaired, the
    /// frame no longer reaches the client's loss count, which was the signal before).
    pub fn resend(&self, nacks: &[Nack]) {
        self.loss();
        let mut out = vec![];
        let mut missing = 0;
        {
            let h = self.history.lock().unwrap();
            for n in nacks {
                let Some(s) = h
                    .frames
                    .iter()
                    .rev()
                    .find(|s| s.stream == n.stream && s.frame == n.frame)
                else {
                    missing += 1;
                    continue;
                };
                if n.indices.is_empty() {
                    out.extend(s.data.iter().cloned());
                } else {
                    out.extend(
                        n.indices
                            .iter()
                            .filter_map(|&i| s.data.get(i as usize).cloned()),
                    );
                }
            }
        }
        {
            let mut r = self.repaired.lock().unwrap();
            r.asked += nacks.len() as u64;
            r.resent += out.len() as u64;
            r.missing += missing;
        }
        if out.is_empty() {
            return;
        }
        let n: usize = out.iter().map(Vec::len).sum();
        self.queued.fetch_add(n, Ordering::Relaxed);
        let mut q = self.queue.lock().unwrap();
        for d in out.into_iter().rev() {
            q.push_front(d);
        }
        drop(q);
        self.wake.notify_one();
    }

    /// One frame's datagrams, kept for [`Pacer::resend`].
    fn keep(&self, datagrams: &[Vec<u8>]) {
        let Some(first) = datagrams.first().filter(|d| d.len() >= Fragment::LEN) else {
            return;
        };
        let stream = u16::from_le_bytes([first[2], first[3]]);
        let frame = u32::from_le_bytes(first[4..8].try_into().unwrap());
        let data: Vec<Vec<u8>> = datagrams
            .iter()
            .filter(|d| d[0] == datagram::VIDEO)
            .cloned()
            .collect();
        let parity = datagrams.len() - data.len();
        self.repaired.lock().unwrap().parity += parity as u64;
        let mut h = self.history.lock().unwrap();
        h.bytes += data.iter().map(Vec::len).sum::<usize>();
        h.frames.push_back(Sent {
            at: Instant::now(),
            stream,
            frame,
            data,
        });
        while h
            .frames
            .front()
            .is_some_and(|s| s.at.elapsed() > KEEP || h.bytes > KEEP_BYTES)
        {
            let s = h.frames.pop_front().unwrap();
            h.bytes -= s.data.iter().map(Vec::len).sum::<usize>();
        }
    }

    pub fn send(&self, datagrams: Vec<Vec<u8>>) {
        if self.repair.lock().unwrap().is_some() {
            self.keep(&datagrams);
        }
        let n: usize = datagrams.iter().map(Vec::len).sum();
        self.queued.fetch_add(n, Ordering::Relaxed);
        self.queue.lock().unwrap().extend(datagrams);
        self.wake.notify_one();
    }

    /// Bytes waiting to go.
    pub fn backlog(&self) -> usize {
        self.queued.load(Ordering::Relaxed)
    }

    /// How long the backlog takes to drain at the current rate.
    pub fn backlog_time(&self) -> Duration {
        let r = self.rate.load(Ordering::Relaxed).max(1);
        Duration::from_secs_f64(self.backlog() as f64 * 8.0 / r as f64)
    }

    pub fn rate(&self) -> u64 {
        self.rate.load(Ordering::Relaxed)
    }

    /// The bitrate the encoder should aim at: most of the paced rate, leaving room for
    /// keyframes and bursts.
    pub fn target(&self) -> u64 {
        (self.rate() as f64 * 0.6) as u64
    }

    /// The client lost something: slow down (once per 300 ms at most), if we were pushing.
    pub fn loss(&self) {
        let mut c = self.control.lock().unwrap();
        let pushing = c
            .last_busy
            .is_some_and(|t| t.elapsed() < Duration::from_secs(1));
        if !pushing || c.last_cut.elapsed() < Duration::from_millis(300) {
            return;
        }
        c.last_cut = Instant::now();
        let r = self.rate.load(Ordering::Relaxed);
        let cut = (r as f64 * 0.7) as u64;
        self.rate.store(cut.max(self.min), Ordering::Relaxed);
        eprintln!(
            "glidecast-server: loss; pacing at {:.1} Mbit/s",
            cut.max(self.min) as f64 / 1e6
        );
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
        self.wake.notify_one();
    }

    /// Once a second: towards what QUIC's congestion control finds the path carries (its
    /// window over the round trip: the keyframes on reliable streams fill it, so it is
    /// measured, not guessed), a quarter at most at a time; down when the round trip stays
    /// well over the path's own (a queue building) while we push.
    fn adapt(&self, sent: usize, path: &quinn::PathStats) {
        let mut c = self.control.lock().unwrap();
        c.sent += sent as u64;
        if self.backlog() > BURST as usize {
            c.busy = true;
            c.last_busy = Some(Instant::now());
        }
        if c.since.elapsed() < Duration::from_secs(1) {
            return;
        }
        // The share of QUIC's packets lost this second, smoothed; with the round trip, it
        // decides parity.
        let (sent_n, lost_n) = (
            path.sent_packets.saturating_sub(c.sent_packets),
            path.lost_packets.saturating_sub(c.lost_packets),
        );
        (c.sent_packets, c.lost_packets) = (path.sent_packets, path.lost_packets);
        if sent_n > 0 {
            let sample = lost_n as f64 / sent_n as f64;
            c.loss = if sample > c.loss {
                sample
            } else {
                c.loss * 0.8 + sample * 0.2
            };
        }
        if let Some(how) = *self.repair.lock().unwrap() {
            // Not while the round trip shows a queue: that loss is ours (a link we overfill),
            // and parity would only fill it more (measured: a 5 Mbit/s link and a flood of
            // text, parity every 3 fragments for 36% lost).
            let overfull = path.rtt
                > path.min_rtt.max(Duration::from_micros(500)) * 2 + Duration::from_millis(10);
            let (short, k) = if overfull {
                (0, 0)
            } else {
                how.group(path.rtt, c.loss)
            };
            let was = self.fec_short.swap(short, Ordering::Relaxed);
            if self.fec.swap(k, Ordering::Relaxed) != k || (was > 0) != (short > 0) {
                eprintln!(
                    "glidecast-server: repair: {} (round trip {} ms, {:.1}% lost)",
                    match (short, k) {
                        (_, k) if k > 0 => format!("parity every {k} fragments"),
                        (s, _) if s > 0 => "parity on short frames".into(),
                        _ => "resends only".into(),
                    },
                    path.rtt.as_millis(),
                    c.loss * 100.0
                );
            }
        }
        let r = self.rate.load(Ordering::Relaxed);
        let base = path.min_rtt.max(Duration::from_micros(500));
        let queueing = path.rtt > base * 2 + Duration::from_millis(10);
        let queued_twice = queueing && c.queueing;
        c.queueing = queueing;
        let carries = (path.cwnd as f64 * 8.0 / path.rtt.max(base).as_secs_f64() * 0.8) as u64;
        if queued_twice && c.busy && c.last_cut.elapsed() > Duration::from_secs(1) {
            c.last_cut = Instant::now();
            let cut = ((r as f64 * 0.85) as u64).max(self.min);
            self.rate.store(cut, Ordering::Relaxed);
            eprintln!(
                "glidecast-server: round trip {} ms over {} ms; pacing at {:.1} Mbit/s",
                path.rtt.as_millis(),
                base.as_millis(),
                cut as f64 / 1e6
            );
        } else if !queueing && c.last_cut.elapsed() > Duration::from_secs(2) {
            let to = carries.clamp(self.start.min(r), self.max);
            let next = if to > r {
                to.min(r + r / 4)
            } else {
                to.max(r - r / 10)
            };
            self.rate.store(next.max(self.min), Ordering::Relaxed);
        }
        c.since = Instant::now();
        c.sent = 0;
        c.busy = false;
    }

    fn run(&self, conn: quinn::Connection) {
        let mut tokens = BURST;
        let mut at = Instant::now();
        // The last datagram of a burst, and when it went (repeated once, see TAIL_REPEAT).
        let mut tail: Option<(Vec<u8>, Instant)> = None;
        loop {
            let d = {
                let mut q = self.queue.lock().unwrap();
                loop {
                    if self.stop.load(Ordering::Relaxed) {
                        return;
                    }
                    if let Some(d) = q.pop_front() {
                        break d;
                    }
                    if let Some((d, _)) = tail.take_if(|(_, t)| t.elapsed() >= TAIL_REPEAT) {
                        drop(q);
                        let _ = conn.send_datagram(d.into());
                        self.repaired.lock().unwrap().tails += 1;
                        q = self.queue.lock().unwrap();
                        continue;
                    }
                    let wait = tail.as_ref().map_or(Duration::from_millis(200), |(_, t)| {
                        TAIL_REPEAT.saturating_sub(t.elapsed())
                    });
                    q = self.wake.wait_timeout(q, wait).unwrap().0;
                }
            };
            let rate = self.rate.load(Ordering::Relaxed) as f64 / 8.0; // bytes/s
            let now = Instant::now();
            tokens = (tokens + now.duration_since(at).as_secs_f64() * rate).min(BURST);
            at = now;
            let need = d.len() as f64;
            if tokens < need {
                thread::sleep(Duration::from_secs_f64((need - tokens) / rate));
                let now = Instant::now();
                tokens += now.duration_since(at).as_secs_f64() * rate;
                at = now;
            }
            tokens -= need;
            let n = d.len();
            self.queued.fetch_sub(n, Ordering::Relaxed);
            let repeat = (self.queued.load(Ordering::Relaxed) == 0
                && self.repair.lock().unwrap().is_some()
                && d.first() == Some(&datagram::VIDEO))
            .then(|| d.clone());
            // A full send buffer drops the oldest datagram; the client notices and asks for a
            // keyframe. A closed connection ends the session elsewhere.
            if conn.send_datagram(d.into()).is_err() && conn.close_reason().is_some() {
                return;
            }
            tail = repeat.map(|d| (d, Instant::now()));
            self.adapt(n, &conn.stats().path);
        }
    }
}
