//! The clipboard over glidecast (`feature::CLIPBOARD`, docs/protocol.md): the desktop's
//! clipboard through wlr-data-control, on the compositor the server captures.
//!
//! This is the user's own clipboard, so it is touched only when it must be:
//!
//! - it is set only with what the client copied (a copy on the client while connected);
//! - a copy on the desktop is read, and sent, only while a client is connected, or within
//!   [`HOLD`] of the last one leaving (a reconnect gets the copy made while it was away);
//!   the selection there when a client connects is not sent (it wasn't copied for it);
//! - nothing is ever sent back where it came from: the last value either way is remembered,
//!   and our own selection (what the client sent) isn't read back.
//!
//! Text (UTF-8) and PNG images. One thread for the process, with its own Wayland connection,
//! started by the first session that asks.

use std::io::{Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, poll};
use wayland_client::protocol::{wl_registry, wl_seat};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, event_created_child};
use wayland_protocols_wlr::data_control::v1::client::{
    zwlr_data_control_device_v1::{self, ZwlrDataControlDeviceV1},
    zwlr_data_control_manager_v1::ZwlrDataControlManagerV1,
    zwlr_data_control_offer_v1::{self, ZwlrDataControlOfferV1},
    zwlr_data_control_source_v1::{self, ZwlrDataControlSourceV1},
};

/// A copy: its MIME type ([`TEXT`] or [`PNG`]) and bytes.
pub type Clip = (String, Vec<u8>);

pub const TEXT: &str = "text/plain;charset=utf-8";
pub const PNG: &str = "image/png";
/// What else text is offered and taken as.
const TEXT_ALIASES: [&str; 5] = [TEXT, "text/plain", "UTF8_STRING", "STRING", "TEXT"];
/// Copies larger than this aren't taken.
pub const MAX: usize = 32 << 20;
/// A desktop copy made this long after the last client left still goes to the next one.
const HOLD: Duration = Duration::from_secs(60);

struct Service {
    /// Copies from the client, to set on the desktop.
    to_desktop: Mutex<Sender<Clip>>,
    shared: Arc<Mutex<Shared>>,
}

#[derive(Default)]
struct Shared {
    /// The connected client's mailbox for desktop copies, if one is connected.
    client: Option<tokio::sync::mpsc::UnboundedSender<Clip>>,
    /// When the last client left.
    left: Option<Instant>,
    /// A desktop copy made while no client was connected (within HOLD), for the next.
    pending: Option<(Instant, Clip)>,
}

static SERVICE: OnceLock<Result<Service, String>> = OnceLock::new();

/// A session's end of the clipboard: copies to set on the desktop go in `to_desktop`,
/// the desktop's copies come out of `from_desktop`. Dropping it detaches.
pub struct Attached {
    pub to_desktop: Sender<Clip>,
    pub from_desktop: tokio::sync::mpsc::UnboundedReceiver<Clip>,
    shared: Arc<Mutex<Shared>>,
}

impl Drop for Attached {
    fn drop(&mut self) {
        let mut s = self.shared.lock().unwrap();
        s.client = None;
        s.left = Some(Instant::now());
    }
}

/// Attach a session (a new one replaces the old). A desktop copy held for a reconnect comes
/// at once.
pub fn attach() -> Result<Attached, String> {
    let svc = SERVICE.get_or_init(start).as_ref().map_err(Clone::clone)?;
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let mut s = svc.shared.lock().unwrap();
    if let Some((at, clip)) = s.pending.take()
        && at.elapsed() < HOLD
    {
        let _ = tx.send(clip);
    }
    s.client = Some(tx);
    s.left = None;
    Ok(Attached {
        to_desktop: svc.to_desktop.lock().unwrap().clone(),
        from_desktop: rx,
        shared: svc.shared.clone(),
    })
}

fn start() -> Result<Service, String> {
    let (tx, rx) = channel();
    let shared = Arc::new(Mutex::new(Shared::default()));
    let (ready_tx, ready_rx) = channel();
    let sh = shared.clone();
    thread::Builder::new()
        .name("clipboard".into())
        .spawn(move || match Watcher::new(sh) {
            Ok(mut w) => {
                let _ = ready_tx.send(Ok(()));
                if let Err(e) = w.run(rx) {
                    eprintln!("glidecast-server: clipboard: {e}");
                }
            }
            Err(e) => drop(ready_tx.send(Err(e))),
        })
        .map_err(|e| e.to_string())?;
    ready_rx
        .recv()
        .map_err(|_| "the clipboard thread died".to_string())??;
    Ok(Service {
        to_desktop: Mutex::new(tx),
        shared,
    })
}

#[derive(Default)]
struct State {
    seat: Option<wl_seat::WlSeat>,
    manager: Option<ZwlrDataControlManagerV1>,
    /// Offers being described: each one's MIME types.
    offers: Vec<(ZwlrDataControlOfferV1, Vec<String>)>,
    /// The newest selection, not yet looked at (None inside: cleared).
    selection: Option<Option<ZwlrDataControlOfferV1>>,
    /// Our source (what the client sent) while it is the selection.
    ours: Option<(ZwlrDataControlSourceV1, Arc<Clip>)>,
    /// Requests for our source's data: the MIME type, and where to write it.
    sends: Vec<(String, OwnedFd)>,
}

struct Watcher {
    conn: Connection,
    queue: EventQueue<State>,
    qh: QueueHandle<State>,
    state: State,
    device: ZwlrDataControlDeviceV1,
    shared: Arc<Mutex<Shared>>,
    /// The last value either way: never sent back.
    last: Option<Clip>,
}

impl Watcher {
    fn new(shared: Arc<Mutex<Shared>>) -> Result<Watcher, String> {
        let conn = Connection::connect_to_env().map_err(|e| format!("wayland: {e}"))?;
        let mut queue = conn.new_event_queue();
        let qh = queue.handle();
        conn.display().get_registry(&qh, ());
        let mut state = State::default();
        queue.roundtrip(&mut state).map_err(|e| e.to_string())?;
        let (Some(seat), Some(manager)) = (&state.seat, &state.manager) else {
            return Err("the compositor has no wlr-data-control (or no seat)".into());
        };
        let device = manager.get_data_device(seat, &qh, ());
        // The selection there now: not a copy made for the client.
        queue.roundtrip(&mut state).map_err(|e| e.to_string())?;
        if let Some(Some(o)) = state.selection.take() {
            o.destroy();
        }
        Ok(Watcher {
            conn,
            queue,
            qh,
            state,
            device,
            shared,
            last: None,
        })
    }

    fn run(&mut self, from_client: Receiver<Clip>) -> Result<(), String> {
        loop {
            self.queue
                .dispatch_pending(&mut self.state)
                .map_err(|e| e.to_string())?;
            for (mime, fd) in std::mem::take(&mut self.state.sends) {
                if let Some((_, clip)) = &self.state.ours {
                    // Written on a thread of its own: a slow reader doesn't hold us up.
                    let clip = clip.clone();
                    let ok = mime == clip.0 || (clip.0 == TEXT && TEXT_ALIASES.contains(&&*mime));
                    thread::spawn(move || {
                        if ok {
                            let _ = std::fs::File::from(fd).write_all(&clip.1);
                        }
                    });
                }
            }
            if let Some(sel) = self.state.selection.take() {
                self.selection(sel);
            }
            while let Ok(clip) = from_client.try_recv() {
                self.set(clip);
            }
            crate::wl::flush(&self.conn, Duration::from_secs(5))?;
            let Some(guard) = self.queue.prepare_read() else {
                continue;
            };
            let fd = guard.connection_fd();
            let mut fds = [PollFd::new(&fd, PollFlags::IN)];
            let timeout = rustix::time::Timespec::try_from(Duration::from_millis(50)).unwrap();
            match poll(&mut fds, Some(&timeout)) {
                Ok(n) if n > 0 => match guard.read() {
                    Ok(_) => {}
                    Err(e) if crate::wl::would_block(&e) => {}
                    Err(e) => return Err(e.to_string()),
                },
                Ok(_) | Err(rustix::io::Errno::INTR) => {}
                Err(e) => return Err(e.to_string()),
            }
        }
    }

    /// A new selection on the desktop: read and sent, if a client is (or was just) there.
    fn selection(&mut self, offer: Option<ZwlrDataControlOfferV1>) {
        let Some(offer) = offer else { return };
        let mimes = self
            .state
            .offers
            .iter()
            .position(|(o, _)| *o == offer)
            .map(|i| self.state.offers.swap_remove(i).1)
            .unwrap_or_default();
        // Our own source being the selection: that is the client's copy, not a new one.
        let ours = self.state.ours.is_some();
        let wanted = {
            let s = self.shared.lock().unwrap();
            s.client.is_some() || s.left.is_some_and(|t| t.elapsed() < HOLD)
        };
        let mime = mimes
            .iter()
            .find(|m| TEXT_ALIASES.contains(&m.as_str()))
            .or_else(|| mimes.iter().find(|m| *m == PNG))
            .cloned();
        let clip = match (ours, wanted, mime) {
            (false, true, Some(m)) => self.receive(&offer, &m).map(|data| {
                let kind = if m == PNG { PNG } else { TEXT };
                (kind.to_string(), data)
            }),
            _ => None,
        };
        offer.destroy();
        let Some(clip) = clip else { return };
        if self.last.as_ref() == Some(&clip) {
            return;
        }
        self.last = Some(clip.clone());
        let mut s = self.shared.lock().unwrap();
        match &s.client {
            Some(c) => drop(c.send(clip)),
            None => s.pending = Some((Instant::now(), clip)),
        }
    }

    /// The offer's data as `mime`: through a pipe, at most [`MAX`] bytes, 2 s at most.
    fn receive(&mut self, offer: &ZwlrDataControlOfferV1, mime: &str) -> Option<Vec<u8>> {
        let (r, w) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC).ok()?;
        offer.receive(mime.to_string(), w.as_fd());
        drop(w);
        crate::wl::flush(&self.conn, Duration::from_secs(2)).ok()?;
        let mut f = std::fs::File::from(r);
        let start = Instant::now();
        let mut data = Vec::new();
        let mut buf = vec![0; 64 << 10];
        loop {
            let left = Duration::from_secs(2).checked_sub(start.elapsed())?;
            let mut fds = [PollFd::new(&f, PollFlags::IN)];
            let t = rustix::time::Timespec::try_from(left).ok()?;
            if poll(&mut fds, Some(&t)).ok()? == 0 {
                return None;
            }
            match f.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => data.extend_from_slice(&buf[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => return None,
            }
            if data.len() > MAX {
                return None;
            }
        }
        (!data.is_empty()).then_some(data)
    }

    /// The client copied: the desktop's selection is that now.
    fn set(&mut self, clip: Clip) {
        if self.last.as_ref() == Some(&clip) || clip.1.is_empty() {
            return;
        }
        self.last = Some(clip.clone());
        let source = self
            .state
            .manager
            .as_ref()
            .unwrap()
            .create_data_source(&self.qh, ());
        if clip.0 == PNG {
            source.offer(PNG.into());
        } else {
            for m in TEXT_ALIASES {
                source.offer(m.into());
            }
        }
        self.device.set_selection(Some(&source));
        if let Some((old, _)) = self.state.ours.replace((source, Arc::new(clip))) {
            old.destroy();
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            match interface.as_str() {
                "wl_seat" if state.seat.is_none() => {
                    state.seat = Some(registry.bind(name, version.min(1), qh, ()));
                }
                "zwlr_data_control_manager_v1" => {
                    state.manager = Some(registry.bind(name, version.min(1), qh, ()));
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for State {
    fn event(
        _: &mut Self,
        _: &wl_seat::WlSeat,
        _: wl_seat::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwlrDataControlManagerV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &ZwlrDataControlManagerV1,
        _: <ZwlrDataControlManagerV1 as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwlrDataControlDeviceV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ZwlrDataControlDeviceV1,
        event: zwlr_data_control_device_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use zwlr_data_control_device_v1::Event;
        match event {
            Event::DataOffer { id } => state.offers.push((id, vec![])),
            Event::Selection { id } => {
                // An older selection not looked at yet is replaced.
                if let Some(Some(old)) = state.selection.replace(id) {
                    old.destroy();
                }
            }
            Event::PrimarySelection { id: Some(o) } => {
                state.offers.retain(|(x, _)| *x != o);
                o.destroy();
            }
            _ => {}
        }
    }

    event_created_child!(State, ZwlrDataControlDeviceV1, [
        zwlr_data_control_device_v1::EVT_DATA_OFFER_OPCODE => (ZwlrDataControlOfferV1, ()),
    ]);
}

impl Dispatch<ZwlrDataControlOfferV1, ()> for State {
    fn event(
        state: &mut Self,
        offer: &ZwlrDataControlOfferV1,
        event: zwlr_data_control_offer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwlr_data_control_offer_v1::Event::Offer { mime_type } = event
            && let Some((_, m)) = state.offers.iter_mut().find(|(o, _)| o == offer)
        {
            m.push(mime_type);
        }
    }
}

impl Dispatch<ZwlrDataControlSourceV1, ()> for State {
    fn event(
        state: &mut Self,
        source: &ZwlrDataControlSourceV1,
        event: zwlr_data_control_source_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use zwlr_data_control_source_v1::Event;
        match event {
            Event::Send { mime_type, fd } => state.sends.push((mime_type, fd)),
            Event::Cancelled => {
                if state.ours.as_ref().is_some_and(|(s, _)| s == source) {
                    state.ours = None;
                }
                source.destroy();
            }
            _ => {}
        }
    }
}
