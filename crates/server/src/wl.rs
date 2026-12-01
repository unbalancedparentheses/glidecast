//! Talking to the compositor without dying of a busy moment: a Wayland socket is
//! non-blocking, so when the compositor is slow to read (a stall of a few hundred ms), a
//! flush returns EAGAIN with our messages still buffered, and a read may find nothing after
//! all. Neither is an error. Treating them as one ended live sessions ("capture: Io error:
//! Resource temporarily unavailable") and, worse, stopped the input thread with key releases
//! still unsent: the compositor kept the key down and repeated it.

use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, poll};
use wayland_client::Connection;
use wayland_client::backend::WaylandError;

/// EAGAIN: try again later, nothing is wrong.
pub fn would_block(e: &WaylandError) -> bool {
    matches!(e, WaylandError::Io(io) if io.kind() == std::io::ErrorKind::WouldBlock)
}

/// Send what is buffered, waiting up to `max` for a full socket to drain: true when all of it
/// went, false if the compositor still hadn't read it after `max` (it stays buffered). Err
/// only for a real error.
pub fn try_flush(conn: &Connection, max: Duration) -> Result<bool, String> {
    let start = Instant::now();
    loop {
        match conn.flush() {
            Ok(()) => return Ok(true),
            Err(e) if would_block(&e) => {
                let left = max.saturating_sub(start.elapsed());
                if left.is_zero() {
                    return Ok(false);
                }
                let backend = conn.backend();
                let fd = backend.poll_fd();
                let mut fds = [PollFd::new(&fd, PollFlags::OUT)];
                let wait = left.min(Duration::from_millis(50));
                let _ = poll(
                    &mut fds,
                    Some(&rustix::time::Timespec::try_from(wait).unwrap()),
                );
            }
            Err(e) => return Err(e.to_string()),
        }
    }
}

/// [`try_flush`], a compositor that read nothing for all of `max` being an error too.
pub fn flush(conn: &Connection, max: Duration) -> Result<(), String> {
    match try_flush(conn, max)? {
        true => Ok(()),
        false => Err(format!(
            "the compositor read nothing for {} ms",
            max.as_millis()
        )),
    }
}

/// Whatever the compositor sent, read without blocking (events for us are then dispatched
/// by our queue). Err only for a real error.
pub fn read(conn: &Connection) -> Result<(), String> {
    let Some(guard) = conn.prepare_read() else {
        return Ok(()); // events already queued
    };
    match guard.read() {
        Ok(_) => Ok(()),
        Err(e) if would_block(&e) => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}
