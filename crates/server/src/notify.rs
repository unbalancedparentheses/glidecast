//! The desktop's notifications to the client (`feature::NOTIFY`, docs/protocol.md).
//!
//! The desktop has its own notification daemon (swaync, mako, …), which owns
//! `org.freedesktop.Notifications` on the session bus; it stays the daemon. The server only
//! watches: a connection of its own becomes a bus monitor (`BecomeMonitor`, as dbus-monitor
//! does; the session bus allows it to its own user) for `Notify` method calls, and each one
//! becomes a [`Msg::Notification`] to the connected client. A second, ordinary connection
//! asks the bus which process sent it, to name the niri window it came from.
//!
//! - Not those of glidecast itself (its own process, or an app called glidecast…).
//! - Bursts are coalesced ([`Throttle`]): a few at once, then one every few seconds, the
//!   newest standing for those it replaced ("+N more").
//! - Like the clipboard, one service for the process, started by the first session that
//!   asks; notifications while no client is connected are kept for [`HOLD`] (a reconnect,
//!   the Mac waking up) and go to the next.
//!
//! GLIDECAST_NOTIFY=0 turns it off.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_lite::StreamExt;
use glidecast_proto::wire::Msg;
use tokio::sync::OnceCell;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use zbus::message::Type;
use zbus::zvariant::{OwnedValue, Value};

/// Notifications made this long after the last client left still go to the next one.
const HOLD: Duration = Duration::from_secs(60);
/// At most this many of them.
const HOLD_MAX: usize = 8;
/// A body longer than this is cut.
const BODY_MAX: usize = 1000;
/// An icon file larger than this isn't sent.
const ICON_MAX: u64 = 256 << 10;

#[derive(Default)]
struct Shared {
    client: Option<UnboundedSender<Msg>>,
    left: Option<Instant>,
    held: VecDeque<(Instant, Msg)>,
    /// The bus connection ended: nothing comes any more.
    dead: bool,
}

impl Shared {
    fn deliver(&mut self, m: Msg) {
        if let Some(c) = &self.client
            && c.send(m.clone()).is_ok()
        {
            return;
        }
        if self.left.is_some_and(|t| t.elapsed() < HOLD) {
            if self.held.len() == HOLD_MAX {
                self.held.pop_front();
            }
            self.held.push_back((Instant::now(), m));
        }
    }
}

static SERVICE: OnceCell<Result<Arc<Mutex<Shared>>, String>> = OnceCell::const_new();

/// A session's end: the notifications come out of `rx`. Dropping it detaches.
pub struct Attached {
    pub rx: UnboundedReceiver<Msg>,
    shared: Arc<Mutex<Shared>>,
}

impl Drop for Attached {
    fn drop(&mut self) {
        let mut s = self.shared.lock().unwrap();
        s.client = None;
        s.left = Some(Instant::now());
    }
}

/// Attach a session (a new one replaces the old); those held for a reconnect come at once.
pub async fn attach() -> Result<Attached, String> {
    let shared = SERVICE
        .get_or_init(|| async { start().await })
        .await
        .clone()?;
    let (tx, rx) = unbounded_channel();
    {
        let mut s = shared.lock().unwrap();
        if s.dead {
            return Err("the session bus went away".into());
        }
        for (at, m) in s.held.drain(..) {
            if at.elapsed() < HOLD {
                let _ = tx.send(m);
            }
        }
        s.client = Some(tx);
    }
    Ok(Attached { rx, shared })
}

/// Connect to the session bus and become a monitor of `Notify` calls.
async fn start() -> Result<Arc<Mutex<Shared>>, String> {
    let e = |e: zbus::Error| format!("session bus: {e}");
    let monitor = zbus::Connection::session().await.map_err(e)?;
    let ask = zbus::Connection::session().await.map_err(e)?;
    let rule = zbus::MatchRule::builder()
        .msg_type(Type::MethodCall)
        .interface("org.freedesktop.Notifications")
        .map_err(e)?
        .member("Notify")
        .map_err(e)?
        .build();
    // The stream first: nothing that comes once it is a monitor is missed.
    let stream = zbus::MessageStream::from(&monitor);
    zbus::fdo::MonitoringProxy::builder(&monitor)
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await
        .map_err(e)?
        .become_monitor(&[rule], 0)
        .await
        .map_err(|err| format!("session bus: BecomeMonitor: {err}"))?;
    eprintln!("glidecast-server: notifications: watching the session bus");
    let shared = Arc::new(Mutex::new(Shared::default()));
    let s = shared.clone();
    tokio::spawn(async move {
        watch(stream, ask, &s).await;
        eprintln!("glidecast-server: notifications: the session bus connection ended");
        s.lock().unwrap().dead = true;
        drop(monitor);
    });
    Ok(shared)
}

type Hints = HashMap<String, OwnedValue>;
type Notify = (
    String,      // app_name
    u32,         // replaces_id
    String,      // app_icon
    String,      // summary
    String,      // body
    Vec<String>, // actions
    Hints,
    i32, // expire_timeout
);

async fn watch(mut stream: zbus::MessageStream, ask: zbus::Connection, shared: &Mutex<Shared>) {
    let dbus = zbus::fdo::DBusProxy::new(&ask).await.ok();
    let mut throttle = Throttle::default();
    loop {
        let due = throttle.due();
        let next = tokio::select! {
            m = stream.next() => match m {
                Some(Ok(m)) => Some(m),
                Some(Err(_)) => continue,
                None => return,
            },
            _ = async {
                match due {
                    Some(t) => tokio::time::sleep_until(t.into()).await,
                    None => std::future::pending().await,
                }
            } => None,
        };
        let Some(m) = next else {
            if let Some(n) = throttle.flush(Instant::now()) {
                shared.lock().unwrap().deliver(n);
            }
            continue;
        };
        let h = m.header();
        if h.message_type() != Type::MethodCall || h.member().is_none_or(|n| n != "Notify") {
            continue;
        }
        let Ok((app, _, app_icon, summary, body, _, hints, _)) = m.body().deserialize::<Notify>()
        else {
            continue;
        };
        // Who sent it: the hint some libraries add, else the bus's word.
        let mut pid = hint_u32(&hints, "sender-pid");
        if pid.is_none()
            && let (Some(d), Some(sender)) = (&dbus, h.sender())
        {
            pid = d
                .get_connection_unix_process_id(sender.clone().into())
                .await
                .ok();
        }
        if pid == Some(std::process::id()) || app.to_lowercase().starts_with("glidecast") {
            continue;
        }
        let window = match pid {
            Some(p) => crate::wm::window_of_pid(p).await.unwrap_or(0),
            None => 0,
        };
        let icon = icon(&hints, &app_icon);
        let note = Msg::Notification {
            app,
            summary: plain(&summary, BODY_MAX),
            body: plain(&body, BODY_MAX),
            urgency: hint_u32(&hints, "urgency").map_or(1, |u| u.min(2) as u8),
            window,
            icon,
        };
        if std::env::var_os("GLIDECAST_VERBOSE").is_some() {
            eprintln!("glidecast-server: notification (pid {pid:?}, window {window})");
        }
        if let Some(n) = throttle.offer(Instant::now(), note) {
            shared.lock().unwrap().deliver(n);
        }
    }
}

/// A hint that is a number (a byte, as urgency is, or any integer, as sender-pid may be).
fn hint_u32(hints: &Hints, key: &str) -> Option<u32> {
    match &**hints.get(key)? {
        Value::U8(v) => Some(u32::from(*v)),
        Value::U16(v) => Some(u32::from(*v)),
        Value::U32(v) => Some(*v),
        Value::I16(v) => u32::try_from(*v).ok(),
        Value::I32(v) => u32::try_from(*v).ok(),
        Value::I64(v) => u32::try_from(*v).ok(),
        Value::U64(v) => u32::try_from(*v).ok(),
        _ => None,
    }
}

/// The icon, if it is a PNG file (the image-path hint, or app_icon as a path); icon names
/// of the desktop's theme mean nothing on the client.
fn icon(hints: &Hints, app_icon: &str) -> Vec<u8> {
    let path = hints
        .get("image-path")
        .or_else(|| hints.get("image_path"))
        .and_then(|v| match &**v {
            Value::Str(s) => Some(s.to_string()),
            _ => None,
        })
        .unwrap_or_else(|| app_icon.to_string());
    let path = path.strip_prefix("file://").unwrap_or(&path);
    if !path.starts_with('/') || !path.to_lowercase().ends_with(".png") {
        return Vec::new();
    }
    match std::fs::metadata(path) {
        Ok(m) if m.len() <= ICON_MAX => std::fs::read(path).unwrap_or_default(),
        _ => Vec::new(),
    }
}

/// The text without the markup a body may have (`<b>`, `<a href>`, entities), cut to `max`
/// characters.
fn plain(s: &str, max: usize) -> String {
    let mut out = String::new();
    let mut tag = false;
    for c in s.chars() {
        match c {
            '<' => tag = true,
            '>' if tag => tag = false,
            _ if !tag => out.push(c),
            _ => {}
        }
    }
    let out = out
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&#39;", "'")
        .replace("&amp;", "&");
    match out.char_indices().nth(max) {
        Some((i, _)) => format!("{}…", &out[..i]),
        None => out,
    }
}

/// Bursts coalesced: up to [`Throttle::BURST`] at once, then one every
/// [`Throttle::EVERY`]; meanwhile the newest is held, and goes when its turn comes with
/// "(+N more)" for those it stands for.
#[derive(Default)]
pub struct Throttle {
    /// When each of the last BURST went.
    sent: VecDeque<Instant>,
    held: Option<(Msg, u32)>,
}

impl Throttle {
    const BURST: usize = 3;
    const EVERY: Duration = Duration::from_secs(3);

    /// When the next may go, if one is held.
    pub fn due(&self) -> Option<Instant> {
        self.held.as_ref()?;
        Some(self.free_at().unwrap_or_else(Instant::now))
    }

    /// When another may go (None: now). BURST in any BURST × EVERY.
    fn free_at(&self) -> Option<Instant> {
        let &t = self.sent.front()?;
        (self.sent.len() >= Self::BURST).then(|| t + Self::EVERY * Self::BURST as u32)
    }

    fn free(&self, now: Instant) -> bool {
        self.free_at().is_none_or(|t| now >= t)
    }

    fn sent(&mut self, now: Instant) {
        if self.sent.len() >= Self::BURST {
            self.sent.pop_front();
        }
        self.sent.push_back(now);
    }

    /// A new notification: what to send now, if anything.
    pub fn offer(&mut self, now: Instant, m: Msg) -> Option<Msg> {
        if self.held.is_none() && self.free(now) {
            self.sent(now);
            return Some(m);
        }
        let more = self.held.take().map_or(0, |(_, n)| n + 1);
        self.held = Some((m, more));
        None
    }

    /// Its turn came: the one held, with how many it replaced.
    pub fn flush(&mut self, now: Instant) -> Option<Msg> {
        if !self.free(now) {
            return None;
        }
        let (mut m, more) = self.held.take()?;
        self.sent(now);
        if more > 0
            && let Msg::Notification { body, .. } = &mut m
        {
            if !body.is_empty() {
                body.push('\n');
            }
            body.push_str(&format!("(+{more} more)"));
        }
        Some(m)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn note(s: &str) -> Msg {
        Msg::Notification {
            app: "a".into(),
            summary: s.into(),
            body: String::new(),
            urgency: 1,
            window: 0,
            icon: Vec::new(),
        }
    }

    fn summary(m: &Msg) -> (String, String) {
        match m {
            Msg::Notification { summary, body, .. } => (summary.clone(), body.clone()),
            _ => unreachable!(),
        }
    }

    #[test]
    fn markup_goes() {
        assert_eq!(
            plain("<b>done</b> &amp; <a href=\"x\">ok</a> 1 &lt; 2", 100),
            "done & ok 1 < 2"
        );
        assert_eq!(plain("ñandú", 3), "ñan…");
    }

    #[test]
    fn bursts_coalesce() {
        let mut t = Throttle::default();
        let t0 = Instant::now();
        for i in 0..3 {
            assert!(t.offer(t0, note(&i.to_string())).is_some());
        }
        // The fourth and fifth wait; the newest stands for both.
        assert!(t.offer(t0, note("3")).is_none());
        assert!(t.offer(t0, note("4")).is_none());
        let due = t.due().unwrap();
        assert!(due > t0 && due <= t0 + Throttle::EVERY * 3);
        assert!(t.flush(t0).is_none());
        let m = t.flush(due).unwrap();
        assert_eq!(summary(&m), ("4".into(), "(+1 more)".into()));
        assert!(t.due().is_none());
        // Quiet for a while: the next goes at once.
        assert!(t.offer(due + Throttle::EVERY * 3, note("5")).is_some());
    }
}
