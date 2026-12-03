//! Single windows as video streams of their own (feature::WINDOWS): for each window the
//! client opens, niri casts it (cast.rs) and a thread of its own encodes its pictures with an
//! encoder of its own, as the overview has one, and sends them as stream 2, 3, … through the
//! same pacing as the main picture.
//!
//! A window's stream ends when the client closes it, when niri stops casting it (the window
//! closed), or with the session; each end is a `WindowStream { open: false }` to the client,
//! and the cast is always stopped on niri's side.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use glidecast_proto::wire::{self, Fragment, KEYFRAME, Msg};
use tokio::sync::mpsc::UnboundedSender;

use crate::cast::{self, Consumer, Next};
use crate::clock::now_us;
use crate::encode::{Encoder, Settings, View};
use crate::session::Shared;

/// At most this many windows at once (each is a cast, an encoder and a thread).
const MAX: usize = 8;

struct Win {
    window: u64,
    stop: Arc<AtomicBool>,
    key: Arc<AtomicBool>,
    task: tokio::task::JoinHandle<()>,
}

pub struct Windows {
    shared: Arc<Shared>,
    settings: Settings,
    /// WindowStream and StreamStart messages, for the control stream.
    tell: UnboundedSender<Msg>,
    open: HashMap<u16, Win>,
    next: u16,
}

impl Windows {
    pub fn new(shared: Arc<Shared>, settings: Settings, tell: UnboundedSender<Msg>) -> Windows {
        Windows {
            shared,
            settings,
            tell,
            open: HashMap::new(),
            next: wire::STREAM_WINDOWS,
        }
    }

    /// Stream niri window `window` (again: the stream it has, from a keyframe).
    pub fn open(&mut self, window: u64) {
        if let Some((&stream, w)) = self.open.iter().find(|(_, w)| w.window == window) {
            w.key.store(true, Ordering::Relaxed);
            let _ = self.tell.send(Msg::WindowStream {
                stream,
                window,
                open: true,
                reason: String::new(),
            });
            return;
        }
        if self.open.len() >= MAX {
            let _ = self.tell.send(Msg::WindowStream {
                stream: 0,
                window,
                open: false,
                reason: format!("at most {MAX} windows at once"),
            });
            return;
        }
        // Ids aren't used again soon: frames of a stream just closed may still be on the way.
        let stream = self.next;
        self.next = self.next.checked_add(1).unwrap_or(wire::STREAM_WINDOWS);
        let stop = Arc::new(AtomicBool::new(false));
        let key = Arc::new(AtomicBool::new(true));
        let task = tokio::spawn(run(
            stream,
            window,
            self.shared.clone(),
            self.settings,
            stop.clone(),
            key.clone(),
            self.tell.clone(),
        ));
        self.open.insert(
            stream,
            Win {
                window,
                stop,
                key,
                task,
            },
        );
    }

    pub fn close(&mut self, stream: u16) {
        if let Some(w) = self.open.get(&stream) {
            w.stop.store(true, Ordering::Relaxed);
        }
    }

    pub fn keyframe(&self, stream: u16) {
        if let Some(w) = self.open.get(&stream) {
            w.key.store(true, Ordering::Relaxed);
        }
    }

    /// The stream said it ended (its WindowStream went to the client).
    pub fn ended(&mut self, stream: u16) {
        self.open.remove(&stream);
    }

    /// Stop every window, and wait (a little) for their casts to be stopped.
    pub async fn stop_all(&mut self) {
        for w in self.open.values() {
            w.stop.store(true, Ordering::Relaxed);
        }
        for (_, w) in self.open.drain() {
            let _ = tokio::time::timeout(Duration::from_secs(3), w.task).await;
        }
    }
}

/// One window's stream: the cast, its thread, and the end.
async fn run(
    stream: u16,
    window: u64,
    shared: Arc<Shared>,
    settings: Settings,
    stop: Arc<AtomicBool>,
    key: Arc<AtomicBool>,
    tell: UnboundedSender<Msg>,
) {
    let ended = |reason: String| Msg::WindowStream {
        stream,
        window,
        open: false,
        reason,
    };
    let cast = match cast::open(window).await {
        Ok(c) => c,
        Err(e) => {
            eprintln!("glidecast-server: window {window}: {e}");
            let _ = tell.send(ended(e));
            return;
        }
    };
    eprintln!(
        "glidecast-server: window {window} as stream {stream} (PipeWire node {})",
        cast.node
    );
    let _ = tell.send(Msg::WindowStream {
        stream,
        window,
        open: true,
        reason: String::new(),
    });
    let (done_tx, done_rx) = tokio::sync::oneshot::channel();
    {
        let (node, closed, tell_thread) = (cast.node, cast.closed.clone(), tell.clone());
        let spawned = thread::Builder::new()
            .name(format!("window {window}"))
            .spawn(move || {
                let why = video(
                    node,
                    stream,
                    &shared,
                    settings,
                    &stop,
                    &key,
                    &closed,
                    &tell_thread,
                );
                let _ = done_tx.send(why);
            });
        if let Err(e) = spawned {
            cast.stop().await;
            let _ = tell.send(ended(e.to_string()));
            return;
        }
    }
    let why = done_rx
        .await
        .unwrap_or_else(|_| "the window's thread failed".into());
    cast.stop().await;
    eprintln!("glidecast-server: window {window} (stream {stream}) ended: {why}");
    let _ = tell.send(ended(why));
}

/// Encode and send the window's pictures until it ends; why it did.
#[allow(clippy::too_many_arguments)]
fn video(
    node: u32,
    stream: u16,
    shared: &Shared,
    settings: Settings,
    stop: &AtomicBool,
    key: &AtomicBool,
    closed: &AtomicBool,
    tell: &UnboundedSender<Msg>,
) -> String {
    // The main video thread's way out and GPU (it has them before any client message).
    let mut waited = 0;
    let out = loop {
        if let Some(o) = shared.out.get() {
            break o.clone();
        }
        if waited > 200 || shared.stop.load(Ordering::Relaxed) {
            return "the session ended".into();
        }
        thread::sleep(Duration::from_millis(10));
        waited += 1;
    };
    let render_node = shared
        .render_node
        .get()
        .cloned()
        .unwrap_or_else(|| "/dev/dri/renderD128".into());
    let mut consumer = match Consumer::new(node, settings.max_fps) {
        Ok(c) => c,
        Err(e) => return e,
    };
    let settings = Settings { gop: 0, ..settings };
    let mut enc = match Encoder::new(&render_node, settings) {
        Ok(e) => e,
        Err(e) => return format!("encoder: {e}"),
    };
    let interval = Duration::from_secs(1) / settings.max_fps.max(1);
    let mut id: u32 = 0;
    let mut size: Option<(u32, u32)> = None;
    let mut max = 1200;
    let over = || {
        stop.load(Ordering::Relaxed)
            || shared.stop.load(Ordering::Relaxed)
            || closed.load(Ordering::Relaxed)
    };
    loop {
        if over() {
            break;
        }
        // Not faster than the link drains (the main picture's pacing is shared).
        while out.pacer.backlog_time() > interval && !over() {
            thread::sleep(Duration::from_millis(1));
        }
        // A keyframe asked for ends the wait only if there is a picture to make it of.
        let have = consumer.last().is_some();
        let asked = || have && key.load(Ordering::Relaxed);
        let frame = match consumer.next(&over, None, &asked) {
            Next::Frame(f) => f,
            // A keyframe asked for while the window is still: of the last picture.
            Next::Idle => match consumer.last() {
                Some(f) => f,
                None => {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                }
            },
            Next::Stopped => break,
            Next::Gone(why) => return why,
        };
        // Even sizes (the encoder's NV12), announced before the first frame of each.
        let (w, h) = (frame.width & !1, frame.height & !1);
        if w < 2 || h < 2 {
            continue;
        }
        if size != Some((w, h)) {
            size = Some((w, h));
            enc.set_view(Some(View {
                crop: [0, 0, w, h],
                out: (w, h),
            }));
            let _ = tell.send(Msg::StreamStart {
                stream,
                codec: settings.codec.wire(),
                width: w,
                height: h,
                source: [0, 0, w, h],
                from_frame: id,
            });
        }
        if key.swap(false, Ordering::Relaxed) {
            enc.request_keyframe();
        }
        let packets = match enc.encode(&frame) {
            Ok(p) => p,
            Err(e) => return format!("encode: {e}"),
        };
        match out.conn.max_datagram_size() {
            Some(m) => max = m,
            None if out.conn.close_reason().is_some() => break,
            None => {}
        }
        for p in packets {
            let mut head = Fragment {
                flags: if p.keyframe { KEYFRAME } else { 0 },
                stream,
                frame: id,
                index: 0,
                count: 0,
                capture_us: frame.capture_us,
                server_us: (now_us().saturating_sub(frame.capture_us)) as u32,
            };
            id = id.wrapping_add(1);
            out.send(&mut head, &p, max);
            shared.stats.lock().unwrap().bytes += p.data.len() as u32;
        }
    }
    if shared.stop.load(Ordering::Relaxed) {
        "the session ended".into()
    } else if closed.load(Ordering::Relaxed) {
        "niri stopped casting it (the window closed?)".into()
    } else {
        "closed by the client".into()
    }
}
