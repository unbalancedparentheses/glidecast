//! What the stats overlay (⌃⌥S) shows, gathered from the network, decode and draw sides, and
//! summed up over the last second.

use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use glidecast_proto::wire::ServerStats;

static START: LazyLock<Instant> = LazyLock::new(Instant::now);

/// The client's clock, in microseconds: what pings carry and latencies are measured on.
pub fn now_us() -> u64 {
    START.elapsed().as_micros() as u64
}

#[derive(Default)]
struct Window {
    bytes: u64,
    frames_in: u32,
    presented: u32,
    lost: u32,
    /// Decoded but replaced by a newer picture before it was drawn.
    skipped: u32,
    decode_us: Vec<u32>,
    latency_us: Vec<i64>,
}

/// Counters for the current second, and the last second's summary.
pub struct Stats {
    backend: &'static str,
    started: Instant,
    now: Window,
    pub last: Summary,
    pub rtt_us: Option<u64>,
    pub server: Option<ServerStats>,
    pub hardware: bool,
    /// Loss repair since connecting (feature::REPAIR), both streams.
    pub repair: glidecast_proto::repair::Counts,
}

#[derive(Clone, Default)]
pub struct Summary {
    pub fps: f64,
    pub frames_in: f64,
    pub mbps: f64,
    pub lost: u32,
    pub skipped: u32,
    pub decode_ms: Option<f64>,
    pub latency_ms: Option<(f64, f64)>,
}

fn median<T: Copy + Ord>(v: &mut [T]) -> Option<T> {
    v.sort_unstable();
    v.get(v.len() / 2).copied()
}

impl Stats {
    pub fn new(backend: &'static str) -> Mutex<Stats> {
        Mutex::new(Stats {
            backend,
            started: Instant::now(),
            now: Window::default(),
            last: Summary::default(),
            rtt_us: None,
            server: None,
            hardware: false,
            repair: Default::default(),
        })
    }

    pub fn received(&mut self, bytes: usize) {
        self.now.bytes += bytes as u64;
    }

    pub fn frame_in(&mut self) {
        self.now.frames_in += 1;
    }

    pub fn lost(&mut self) {
        self.now.lost += 1;
    }

    pub fn skipped(&mut self) {
        self.now.skipped += 1;
    }

    pub fn decoded(&mut self, us: u32) {
        self.now.decode_us.push(us);
    }

    /// A picture reached the screen; `latency_us` from its capture, when known.
    pub fn presented(&mut self, latency_us: Option<i64>) {
        self.now.presented += 1;
        if let Some(l) = latency_us {
            self.now.latency_us.push(l);
        }
    }

    /// Close the second if it is over.
    pub fn tick(&mut self) {
        let dt = self.started.elapsed();
        if dt < Duration::from_secs(1) {
            return;
        }
        let s = dt.as_secs_f64();
        let mut w = std::mem::take(&mut self.now);
        let lat = {
            let v = &mut w.latency_us;
            v.sort_unstable();
            (!v.is_empty()).then(|| {
                let p = |q: f64| v[((v.len() - 1) as f64 * q).round() as usize] as f64 / 1000.0;
                (p(0.5), p(0.95))
            })
        };
        self.last = Summary {
            fps: f64::from(w.presented) / s,
            frames_in: f64::from(w.frames_in) / s,
            mbps: w.bytes as f64 * 8.0 / s / 1e6,
            lost: w.lost,
            skipped: w.skipped,
            decode_ms: median(&mut w.decode_us).map(|d| f64::from(d) / 1000.0),
            latency_ms: lat,
        };
        self.started = Instant::now();
        if std::env::var_os("GLIDECAST_VERBOSE").is_some() {
            eprintln!("glidecast: {}", self.lines().join(" | "));
        }
    }

    /// The overlay's lines.
    pub fn lines(&self) -> Vec<String> {
        let l = &self.last;
        let ms = |v: Option<f64>| v.map_or_else(|| "–".to_string(), |v| format!("{v:.1} ms"));
        let mut out = vec![format!(
            "{}  {:.0} fps shown, {:.0} in  {:.1} Mbit/s",
            self.backend, l.fps, l.frames_in, l.mbps
        )];
        out.push(match l.latency_ms {
            Some((p50, p95)) => format!("capture → shown  {p50:.1} ms  (p95 {p95:.1})"),
            None => "capture → shown  –".into(),
        });
        out.push(format!(
            "rtt {}  decode {}{}",
            ms(self.rtt_us.map(|r| r as f64 / 1000.0)),
            ms(l.decode_ms),
            if self.hardware { " (hw)" } else { "" },
        ));
        if let Some(s) = self.server {
            out.push(format!(
                "server: capture {:.1} ms  encode {:.1} ms  {} keyframes  paced {:.0} Mbit/s  encoding at {:.0} Mbit/s",
                f64::from(s.capture_us) / 1000.0,
                f64::from(s.encode_us) / 1000.0,
                s.keyframes,
                f64::from(s.rate_kbps) / 1000.0,
                f64::from(s.target_kbps) / 1000.0
            ));
            if s.display_off != 0 {
                out.push("the desktop's display is off (a key wakes it)".into());
            }
            if s.tile_bytes > 0 {
                out.push(format!(
                    "lossless tiles: {:.2} Mbit/s",
                    f64::from(s.tile_bytes) * 8.0 / 1e6
                ));
            }
        }
        if l.lost > 0 || l.skipped > 0 {
            out.push(format!("lost {}  not shown {}", l.lost, l.skipped));
        }
        let r = &self.repair;
        if r.asked + r.asked_whole + r.rebuilt > 0 {
            out.push(format!(
                "repaired  {} resent of {} asked (+{} frames)  {} rebuilt",
                r.resent, r.asked, r.asked_whole, r.rebuilt
            ));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_summed_up() {
        let s = Stats::new("video");
        let mut s = s.lock().unwrap();
        for i in 0..10 {
            s.received(125_000);
            s.frame_in();
            s.decoded(2000);
            s.presented(Some(10_000 + i * 1000));
        }
        s.started -= Duration::from_secs(1);
        s.tick();
        assert!((s.last.mbps - 10.0).abs() < 0.5);
        assert!((s.last.fps - 10.0).abs() < 0.5);
        let (p50, p95) = s.last.latency_ms.unwrap();
        assert!((14.0..=15.0).contains(&p50), "{p50}");
        assert!((18.0..=19.0).contains(&p95), "{p95}");
        assert_eq!(s.last.decode_ms, Some(2.0));
        assert!(s.lines()[1].contains("ms"));
    }
}
