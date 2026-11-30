//! The server's clock: CLOCK_MONOTONIC in microseconds, the clock the compositor stamps
//! screencopy frames with, so capture times and our own times compare directly.

pub fn now_us() -> u64 {
    let t = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
    t.tv_sec as u64 * 1_000_000 + t.tv_nsec as u64 / 1000
}
