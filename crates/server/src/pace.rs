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

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use glidecast_net::quinn;

/// What may go out at once, unpaced: a small frame never waits.
const BURST: f64 = 32_000.0;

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
            }),
        });
        let q = p.clone();
        thread::Builder::new()
            .name("pacer".into())
            .spawn(move || q.run(conn))
            .unwrap();
        p
    }

    pub fn send(&self, datagrams: Vec<Vec<u8>>) {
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
                    q = self
                        .wake
                        .wait_timeout(q, Duration::from_millis(200))
                        .unwrap()
                        .0;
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
            // A full send buffer drops the oldest datagram; the client notices and asks for a
            // keyframe. A closed connection ends the session elsewhere.
            if conn.send_datagram(d.into()).is_err() && conn.close_reason().is_some() {
                return;
            }
            self.adapt(n, &conn.stats().path);
        }
    }
}
