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
    if synthetic() {
        let why = made_up(stream, window, shared, stop, tell.clone()).await;
        let _ = tell.send(ended(why));
        return;
    }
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
    shared.places.open(stream, window);
    let places = shared.places.clone();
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
            places.close(stream);
            cast.stop().await;
            let _ = tell.send(ended(e.to_string()));
            return;
        }
    }
    let why = done_rx
        .await
        .unwrap_or_else(|_| "the window's thread failed".into());
    places.close(stream);
    cast.stop().await;
    eprintln!("glidecast-server: window {window} (stream {stream}) ended: {why}");
    let _ = tell.send(ended(why));
}

/// GLIDECAST_TEST_CURSOR=niri: for tests against a nested niri, which can't cast. No cast
/// and no pictures: the window's stream only says where the pointer is in the window, made up
/// from where niri says the window is (floating windows; the picture is the window itself)
/// and where the server put the pointer: what the cast's cursor metadata would say. To test
/// the pointer onto windows (place.rs, scripts/test-window-pointer.sh) with all the rest real.
pub fn synthetic() -> bool {
    std::env::var("GLIDECAST_TEST_CURSOR").is_ok_and(|v| v == "niri")
}

async fn made_up(
    stream: u16,
    window: u64,
    shared: Arc<Shared>,
    stop: Arc<AtomicBool>,
    tell: UnboundedSender<Msg>,
) -> String {
    let Some(niri) = crate::wm::socket() else {
        return "no niri".into();
    };
    let _ = tell.send(Msg::WindowStream {
        stream,
        window,
        open: true,
        reason: String::new(),
    });
    let places = shared.places.clone();
    places.open(stream, window);
    let why = tokio::task::spawn_blocking({
        let places = places.clone();
        move || {
            let mut last = None;
            let mut first = true;
            loop {
                if stop.load(Ordering::Relaxed) || shared.stop.load(Ordering::Relaxed) {
                    break "closed by the client".to_string();
                }
                let (Some(ws), Some(wks)) = (
                    crate::wm::ask_blocking(&niri, r#""Windows""#),
                    crate::wm::ask_blocking(&niri, r#""Workspaces""#),
                ) else {
                    break "niri went away".into();
                };
                let list = ws["Ok"]["Windows"].as_array().cloned().unwrap_or_default();
                let Some(w) = list.iter().find(|w| w["id"].as_u64() == Some(window)) else {
                    break "the window closed".into();
                };
                let shown = wks["Ok"]["Workspaces"].as_array().is_some_and(|l| {
                    l.iter().any(|k| {
                        k["id"] == w["workspace_id"] && k["is_active"].as_bool() == Some(true)
                    })
                });
                let l = &w["layout"];
                let f = |v: &serde_json::Value, i: usize| v[i].as_f64().unwrap_or(f64::NAN);
                let (x, y) = (
                    f(&l["tile_pos_in_workspace_view"], 0) + f(&l["window_offset_in_tile"], 0),
                    f(&l["tile_pos_in_workspace_view"], 1) + f(&l["window_offset_in_tile"], 1),
                );
                let (ww, wh) = (f(&l["window_size"], 0), f(&l["window_size"], 1));
                let m = places.pointer().and_then(|p| {
                    let (mx, my) = (f64::from(p.0) - x, f64::from(p.1) - y);
                    (shown && mx >= 0.0 && my >= 0.0 && mx < ww && my < wh)
                        .then_some((mx as i32, my as i32))
                });
                if m != last || first {
                    places.sample(stream, m, crate::clock::now_us());
                    last = m;
                    first = false;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    })
    .await
    .unwrap_or_else(|_| "the made-up cast failed".into());
    places.close(stream);
    why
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
    // Where the pointer is in the window, from every buffer: where the window is (place.rs).
    let on_cursor: crate::cast::OnCursor = {
        let places = shared.places.clone();
        Box::new(move |m, at| places.sample(stream, m, at))
    };
    let mut consumer = match Consumer::new(node, settings.max_fps, Some(on_cursor)) {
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
        // PipeWire keeps running meanwhile: the cursor metadata is wanted at once.
        while out.pacer.backlog_time() > interval && !over() {
            consumer.pump(Duration::from_millis(1));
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
        if id == 0 && consumer.cursors().0 == 0 {
            eprintln!(
                "glidecast-server: window stream {stream}: niri sends no cursor metadata (PipeWire older than 1.4.8?): the pointer can't find this window"
            );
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
