//! One niri window's pixels, wherever it is: niri's window screencast.
//!
//! niri implements GNOME's `org.gnome.Mutter.ScreenCast` on the session bus (what
//! xdg-desktop-portal-gnome calls behind its dialog). The server is the desktop's user, so it
//! calls it itself, with no portal and no dialog: `CreateSession`, `RecordWindow
//! {window-id}`, `Start`, and the stream's `PipeWireStreamAdded` names a PipeWire node. niri
//! renders the window with its popups into that node's buffers, at the window's own size,
//! for any window of the output: on screen, scrolled off the strip, or on another workspace
//! (it renders the casts of every window on the output each time the output redraws).
//!
//! The buffers are niri's dmabufs (26.04 casts into nothing else). We ask for them linear
//! (the modifier niri must fixate), one plane of XRGB8888 or ARGB8888, which VAAPI imports as
//! it does the output's captures (capture.rs, encode.rs). niri queues a buffer only when the
//! window changed, as fast as the output refreshes, so a still window costs nothing.
//!
//! The cast carries the pointer as metadata (`cursor-mode` 2): each buffer says where the
//! pointer is in the window's picture while it is over the window, which is how the server
//! learns where a tiled window is on screen (place.rs). niri queues a buffer whenever that
//! changes, so a pointer moving over the window makes frames even if the window doesn't.
//!
//! The session ends when we stop it, when niri does (the window closed), or when our
//! PipeWire stream goes away; niri drops a session's cast when its D-Bus object goes, not
//! when the caller's connection does, so a server killed mid-cast leaves niri an inactive one.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use futures_lite::StreamExt;
use pipewire as pw;
use pw::spa;
use spa::pod::{ChoiceValue, Pod, Property, PropertyFlags, Value};
use spa::utils::{Choice, ChoiceEnum, ChoiceFlags, Fraction, Rectangle, SpaTypes};
use zbus::zvariant::{OwnedObjectPath, Value as DValue};

use crate::capture::{Frame, Pixels, fourcc};
use crate::clock;

pub type Result<T> = std::result::Result<T, String>;

const DEST: &str = "org.gnome.Mutter.ScreenCast";
const SESSION: &str = "org.gnome.Mutter.ScreenCast.Session";

/// The session bus, one connection for every cast of this process.
async fn bus() -> Result<zbus::Connection> {
    static BUS: tokio::sync::OnceCell<zbus::Connection> = tokio::sync::OnceCell::const_new();
    BUS.get_or_try_init(|| async { zbus::Connection::session().await })
        .await
        .cloned()
        .map_err(|e| format!("session bus: {e}"))
}

/// Whether niri's screencast service is there to ask.
pub async fn available() -> bool {
    let Ok(conn) = bus().await else {
        return false;
    };
    let Ok(dbus) = zbus::fdo::DBusProxy::new(&conn).await else {
        return false;
    };
    match zbus::names::BusName::try_from(DEST) {
        Ok(name) => dbus.name_has_owner(name).await.unwrap_or(false),
        Err(_) => false,
    }
}

/// A window cast niri is running for us: its PipeWire node, and whether niri ended it.
pub struct Cast {
    conn: zbus::Connection,
    session: OwnedObjectPath,
    pub node: u32,
    /// niri closed the session (the window closed, or the cast failed).
    pub closed: Arc<AtomicBool>,
    watch: tokio::task::JoinHandle<()>,
}

/// Ask niri to cast window `window` (its id, as `niri msg windows` shows it).
pub async fn open(window: u64) -> Result<Cast> {
    let conn = bus().await?;
    let e = |what: &str| {
        let what = what.to_string();
        move |e: zbus::Error| format!("{what}: {e}")
    };
    let none: HashMap<&str, DValue> = HashMap::new();
    let reply = conn
        .call_method(
            Some(DEST),
            "/org/gnome/Mutter/ScreenCast",
            Some(DEST),
            "CreateSession",
            &(none,),
        )
        .await
        .map_err(e("niri's screencast service"))?;
    let session: OwnedObjectPath = reply
        .body()
        .deserialize()
        .map_err(|x| format!("CreateSession: {x}"))?;
    // From here on the session is ours to stop, whatever happens.
    let stop = |conn: zbus::Connection, session: OwnedObjectPath| async move {
        let _ = conn
            .call_method(Some(DEST), &session, Some(SESSION), "Stop", &())
            .await;
    };
    let closed = Arc::new(AtomicBool::new(false));
    let result = async {
        let mut props: HashMap<&str, DValue> = HashMap::new();
        props.insert("window-id", DValue::U64(window));
        // Metadata: not drawn (the client draws its own pointer), but where it is in the
        // window's picture comes with each buffer (place.rs).
        props.insert("cursor-mode", DValue::U32(2));
        let reply = conn
            .call_method(Some(DEST), &session, Some(SESSION), "RecordWindow", &(props,))
            .await
            .map_err(e("RecordWindow"))?;
        let stream: OwnedObjectPath = reply
            .body()
            .deserialize()
            .map_err(|x| format!("RecordWindow: {x}"))?;
        let rule = |path: &OwnedObjectPath, iface: &'static str, member: &'static str| {
            zbus::MatchRule::builder()
                .msg_type(zbus::message::Type::Signal)
                .sender(DEST)
                .and_then(|b| b.path(path.clone()))
                .and_then(|b| b.interface(iface))
                .and_then(|b| b.member(member))
                .map(|b| b.build())
                .map_err(|x| format!("match rule: {x}"))
        };
        let mut added = zbus::MessageStream::for_match_rule(
            rule(&stream, "org.gnome.Mutter.ScreenCast.Stream", "PipeWireStreamAdded")?,
            &conn,
            None,
        )
        .await
        .map_err(e("PipeWireStreamAdded"))?;
        let mut ended = zbus::MessageStream::for_match_rule(
            rule(&session, SESSION, "Closed")?,
            &conn,
            None,
        )
        .await
        .map_err(e("Closed"))?;
        conn.call_method(Some(DEST), &session, Some(SESSION), "Start", &())
            .await
            .map_err(e("Start"))?;
        let node = tokio::select! {
            m = added.next() => match m {
                Some(Ok(m)) => m.body().deserialize::<u32>().map_err(|x| format!("PipeWireStreamAdded: {x}"))?,
                _ => return Err("niri's screencast service went away".to_string()),
            },
            _ = ended.next() => return Err(format!("niri won't cast window {window} (is it there?)")),
            _ = tokio::time::sleep(Duration::from_secs(5)) => return Err(format!("niri never started casting window {window}")),
        };
        let watch = {
            let closed = closed.clone();
            tokio::spawn(async move {
                let _ = ended.next().await;
                closed.store(true, Ordering::Relaxed);
            })
        };
        Ok((node, watch))
    }
    .await;
    match result {
        Ok((node, watch)) => Ok(Cast {
            conn,
            session,
            node,
            closed,
            watch,
        }),
        Err(why) => {
            stop(conn, session).await;
            Err(why)
        }
    }
}

impl Cast {
    /// End it (niri drops the cast; nothing happens if niri already ended it).
    pub async fn stop(self) {
        self.watch.abort();
        let _ = self
            .conn
            .call_method(Some(DEST), &self.session, Some(SESSION), "Stop", &())
            .await;
    }
}

// PipeWire: the cast's buffers, on the thread that encodes them.

/// A negotiated video format.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Format {
    width: u32,
    height: u32,
    fourcc: u32,
    modifier: u64,
}

/// A buffer of niri's, dequeued and not yet given back.
struct Held {
    buf: *mut pw::sys::pw_buffer,
    format: Format,
    /// When we had it (niri says nothing of when it rendered it: about then).
    at_us: u64,
}

/// Where the pointer is in the window's picture as a buffer says (None: not over the window,
/// or hidden), and when we had the buffer (µs).
pub type OnCursor = Box<dyn Fn(Option<(i32, i32)>, u64)>;

#[derive(Default)]
struct PwState {
    format: Option<Format>,
    /// The newest buffer not yet taken (older ones are given back as newer come).
    newest: Option<Held>,
    /// The buffer encoded last, kept (niri has seven more) so a keyframe can be made of the
    /// window as it is while it is still. Both are forgotten when PipeWire takes the stream's
    /// buffers away (a new size: niri makes new ones), never given back or read after.
    last: Option<Held>,
    /// The stream failed or was unlinked: why.
    ended: Option<String>,
    streaming: bool,
    /// The pointer's bitmap as the last buffer that had one said: visible or not (niri sends
    /// a 1 × 1 transparent one when the pointer leaves the window or hides).
    cursor_shown: Option<bool>,
    /// Buffers that had cursor metadata, and those of them with the pointer over the window.
    cursors: (u64, u64),
}

pub struct Consumer {
    mainloop: pw::main_loop::MainLoopRc,
    _context: pw::context::ContextRc,
    _core: pw::core::CoreRc,
    stream: pw::stream::StreamRc,
    _listener: pw::stream::StreamListener<()>,
    state: Rc<RefCell<PwState>>,
}

impl Consumer {
    /// Buffers that had cursor metadata, and those with the pointer over the window.
    pub fn cursors(&self) -> (u64, u64) {
        self.state.borrow().cursors
    }

    /// Let PipeWire run for up to `d` (buffers taken, cursor metadata read) without waiting
    /// for a picture.
    pub fn pump(&self, d: Duration) {
        self.mainloop.loop_().iterate(d);
    }
}

pub enum Next<'a> {
    Frame(Frame<'a>),
    Idle,
    Stopped,
    /// The stream is over (niri stopped casting, the node went away), and why.
    Gone(String),
}

/// The formats we take: the window's pixels in one plane, linear, B G R X in memory.
fn enum_format(max_fps: u32) -> Vec<u8> {
    use spa::param::format::{FormatProperties as F, MediaSubtype, MediaType};
    use spa::param::video::VideoFormat;
    const LINEAR: i64 = 0;
    let obj = spa::pod::Object {
        type_: SpaTypes::ObjectParamFormat.as_raw(),
        id: spa::param::ParamType::EnumFormat.as_raw(),
        properties: vec![
            spa::pod::property!(F::MediaType, Id, MediaType::Video),
            spa::pod::property!(F::MediaSubtype, Id, MediaSubtype::Raw),
            spa::pod::property!(
                F::VideoFormat,
                Choice,
                Enum,
                Id,
                VideoFormat::BGRx,
                VideoFormat::BGRx,
                VideoFormat::BGRA
            ),
            // niri's modifier is mandatory and fixated by niri from what both sides list.
            Property {
                key: F::VideoModifier.as_raw(),
                flags: PropertyFlags::MANDATORY | PropertyFlags::DONT_FIXATE,
                value: Value::Choice(ChoiceValue::Long(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Enum {
                        default: LINEAR,
                        alternatives: vec![LINEAR],
                    },
                ))),
            },
            spa::pod::property!(
                F::VideoSize,
                Choice,
                Range,
                Rectangle,
                Rectangle {
                    width: 1280,
                    height: 720
                },
                Rectangle {
                    width: 1,
                    height: 1
                },
                Rectangle {
                    width: 16384,
                    height: 16384
                }
            ),
            spa::pod::property!(
                F::VideoFramerate,
                Choice,
                Range,
                Fraction,
                Fraction { num: 0, denom: 1 },
                Fraction { num: 0, denom: 1 },
                Fraction {
                    num: 1000,
                    denom: 1
                }
            ),
            // At most as many frames a second as the client takes (niri spaces them so).
            spa::pod::property!(
                F::VideoMaxFramerate,
                Choice,
                Range,
                Fraction,
                Fraction {
                    num: max_fps,
                    denom: 1
                },
                Fraction { num: 1, denom: 1 },
                Fraction {
                    num: max_fps,
                    denom: 1
                }
            ),
        ],
    };
    pod_bytes(Value::Object(obj))
}

/// The cursor metadata we take: room for a bitmap of up to 1024 × 1024 (niri's are 384 ×
/// 384; we read only the position, and whether there is a pointer).
fn cursor_meta_param() -> Vec<u8> {
    let size = |w: i32, h: i32| {
        (std::mem::size_of::<spa::sys::spa_meta_cursor>()
            + std::mem::size_of::<spa::sys::spa_meta_bitmap>()) as i32
            + w * h * 4
    };
    let obj = spa::pod::Object {
        type_: SpaTypes::ObjectParamMeta.as_raw(),
        id: spa::param::ParamType::Meta.as_raw(),
        properties: vec![
            Property {
                key: spa::sys::SPA_PARAM_META_type,
                flags: PropertyFlags::empty(),
                value: Value::Id(spa::utils::Id(spa::sys::SPA_META_Cursor)),
            },
            Property {
                key: spa::sys::SPA_PARAM_META_size,
                flags: PropertyFlags::empty(),
                value: Value::Choice(ChoiceValue::Int(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Range {
                        default: size(64, 64),
                        min: size(1, 1),
                        max: size(1024, 1024),
                    },
                ))),
            },
        ],
    };
    pod_bytes(Value::Object(obj))
}

/// A buffer's cursor metadata: Some(where the pointer is, if over the window and shown)
/// when it has any. `shown` is what the last bitmap said (a buffer whose bitmap didn't
/// change has none).
///
/// # Safety
/// `buf` is a buffer dequeued from the stream and not yet given back.
unsafe fn cursor_of(
    buf: *mut pw::sys::pw_buffer,
    shown: &mut Option<bool>,
) -> Option<Option<(i32, i32)>> {
    use spa::sys::{SPA_META_Cursor, spa_meta, spa_meta_bitmap, spa_meta_cursor};
    unsafe {
        let sb = (*buf).buffer;
        let metas: &[spa_meta] = if (*sb).metas.is_null() || (*sb).n_metas == 0 {
            &[]
        } else {
            std::slice::from_raw_parts((*sb).metas, (*sb).n_metas as usize)
        };
        let meta = metas.iter().find(|m| {
            m.type_ == SPA_META_Cursor
                && m.size as usize >= std::mem::size_of::<spa_meta_cursor>()
                && !m.data.is_null()
        })?;
        let c = &*(meta.data as *const spa_meta_cursor);
        if c.id == 0 {
            return None; // no news of the pointer in this one
        }
        let off = c.bitmap_offset as usize;
        if off >= std::mem::size_of::<spa_meta_cursor>()
            && off + std::mem::size_of::<spa_meta_bitmap>() <= meta.size as usize
        {
            let b = &*((meta.data as *const u8).add(off) as *const spa_meta_bitmap);
            // niri's "no pointer" is a 1 × 1 transparent bitmap (or none at all).
            *shown = Some(b.offset != 0 && b.size.width > 1 && b.size.height > 1);
        }
        let at = (c.position.x, c.position.y);
        // Before any bitmap: niri puts a pointer that isn't over the window at 0, 0.
        let over = shown.unwrap_or(at != (0, 0));
        Some(over.then_some(at))
    }
}

/// Buffers as dmabufs (niri allocates them; we only say what we take).
fn buffers_param() -> Vec<u8> {
    let obj = spa::pod::Object {
        type_: SpaTypes::ObjectParamBuffers.as_raw(),
        id: spa::param::ParamType::Buffers.as_raw(),
        properties: vec![Property {
            key: spa::sys::SPA_PARAM_BUFFERS_dataType,
            flags: PropertyFlags::empty(),
            value: Value::Choice(ChoiceValue::Int(Choice(
                ChoiceFlags::empty(),
                ChoiceEnum::Flags {
                    default: 1 << spa::buffer::DataType::DmaBuf.as_raw(),
                    flags: vec![1 << spa::buffer::DataType::DmaBuf.as_raw()],
                },
            ))),
        }],
    };
    pod_bytes(Value::Object(obj))
}

fn pod_bytes(v: Value) -> Vec<u8> {
    spa::pod::serialize::PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &v)
        .map(|(c, _)| c.into_inner())
        .unwrap_or_default()
}

fn drm_fourcc(f: spa::param::video::VideoFormat) -> Option<u32> {
    use spa::param::video::VideoFormat;
    match f {
        VideoFormat::BGRx => Some(fourcc(b"XR24")),
        VideoFormat::BGRA => Some(fourcc(b"AR24")),
        _ => None,
    }
}

impl Consumer {
    /// Take PipeWire node `node` (a cast's), at most `max_fps` frames a second.
    pub fn new(node: u32, max_fps: u32, on_cursor: Option<OnCursor>) -> Result<Consumer> {
        static INIT: std::sync::Once = std::sync::Once::new();
        INIT.call_once(pw::init);
        let e = |what: &'static str| move |e: pw::Error| format!("pipewire: {what}: {e}");
        let mainloop = pw::main_loop::MainLoopRc::new(None).map_err(e("main loop"))?;
        let context = pw::context::ContextRc::new(&mainloop, None).map_err(e("context"))?;
        let core = context.connect_rc(None).map_err(e("connect"))?;
        let stream = pw::stream::StreamRc::new(
            core.clone(),
            "glidecast-window",
            pw::properties::properties! {
                *pw::keys::MEDIA_TYPE => "Video",
                *pw::keys::MEDIA_CATEGORY => "Capture",
                *pw::keys::MEDIA_ROLE => "Screen",
            },
        )
        .map_err(e("stream"))?;
        let state: Rc<RefCell<PwState>> = Rc::default();
        let listener = stream
            .add_local_listener_with_user_data(())
            .state_changed({
                let state = state.clone();
                move |_, _, _, new| {
                    let mut s = state.borrow_mut();
                    match new {
                        pw::stream::StreamState::Error(why) => s.ended = Some(why),
                        pw::stream::StreamState::Unconnected => {
                            s.ended
                                .get_or_insert_with(|| "the cast's stream went away".into());
                        }
                        pw::stream::StreamState::Streaming => s.streaming = true,
                        pw::stream::StreamState::Paused => s.streaming = false,
                        pw::stream::StreamState::Connecting => {}
                    }
                }
            })
            .param_changed({
                let state = state.clone();
                move |stream, _, id, pod| {
                    if id != spa::param::ParamType::Format.as_raw() {
                        return;
                    }
                    let Some(pod) = pod else { return };
                    let mut info = spa::param::video::VideoInfoRaw::new();
                    if info.parse(pod).is_err() {
                        return;
                    }
                    let Some(fourcc) = drm_fourcc(info.format()) else {
                        state.borrow_mut().ended =
                            Some(format!("niri offered {:?}", info.format()));
                        return;
                    };
                    let f = Format {
                        width: info.size().width,
                        height: info.size().height,
                        fourcc,
                        modifier: info.modifier(),
                    };
                    if std::env::var_os("GLIDECAST_VERBOSE").is_some() {
                        eprintln!("glidecast-server: window cast format {f:?}");
                    }
                    state.borrow_mut().format = Some(f);
                    let (b, c) = (buffers_param(), cursor_meta_param());
                    if let (Some(b), Some(c)) = (Pod::from_bytes(&b), Pod::from_bytes(&c)) {
                        let _ = stream.update_params(&mut [b, c]);
                    }
                }
            })
            .remove_buffer({
                let state = state.clone();
                move |_, _, buf| {
                    let mut s = state.borrow_mut();
                    if s.newest.as_ref().is_some_and(|h| h.buf == buf) {
                        s.newest = None;
                    }
                    if s.last.as_ref().is_some_and(|h| h.buf == buf) {
                        s.last = None;
                    }
                }
            })
            .process({
                let state = state.clone();
                move |stream, _| {
                    let mut s = state.borrow_mut();
                    loop {
                        let b = unsafe { stream.dequeue_raw_buffer() };
                        if b.is_null() {
                            break;
                        }
                        // Where the pointer is, from every buffer (even one not encoded).
                        let mut shown = s.cursor_shown;
                        if let Some(at) = unsafe { cursor_of(b, &mut shown) } {
                            s.cursor_shown = shown;
                            s.cursors.0 += 1;
                            s.cursors.1 += u64::from(at.is_some());
                            if let Some(f) = &on_cursor {
                                f(at, clock::now_us());
                            }
                        }
                        let good = unsafe {
                            let sb = (*b).buffer;
                            (*sb).n_datas > 0
                                && (*(*sb).datas).type_ == spa::sys::SPA_DATA_DmaBuf
                                && (*(*(*sb).datas).chunk).flags
                                    & spa::sys::SPA_CHUNK_FLAG_CORRUPTED as i32
                                    == 0
                        };
                        let Some(format) = s.format.filter(|_| good) else {
                            unsafe { stream.queue_raw_buffer(b) };
                            continue;
                        };
                        let held = Held {
                            buf: b,
                            format,
                            at_us: clock::now_us(),
                        };
                        if let Some(old) = s.newest.replace(held) {
                            unsafe { stream.queue_raw_buffer(old.buf) };
                        }
                    }
                }
            })
            .register()
            .map_err(e("listener"))?;
        let format = enum_format(max_fps.max(1));
        let mut params = [Pod::from_bytes(&format).ok_or("pipewire: a bad format pod")?];
        stream
            .connect(
                spa::utils::Direction::Input,
                Some(node),
                pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::DONT_RECONNECT,
                &mut params,
            )
            .map_err(e("connect the stream"))?;
        Ok(Consumer {
            mainloop,
            _context: context,
            _core: core,
            stream,
            _listener: listener,
            state,
        })
    }

    /// The next picture of the window (when it changed); `Idle` at `until` or when `wake`
    /// says so, `Stopped` on `stop`, `Gone` when the cast is over.
    pub fn next(
        &mut self,
        stop: &dyn Fn() -> bool,
        until: Option<Instant>,
        wake: &dyn Fn() -> bool,
    ) -> Next<'static> {
        loop {
            {
                let mut s = self.state.borrow_mut();
                if let Some(why) = s.ended.take() {
                    return Next::Gone(why);
                }
                if let Some(h) = s.newest.take() {
                    let f = frame(&h);
                    if let Some(old) = s.last.replace(h) {
                        unsafe { self.stream.queue_raw_buffer(old.buf) };
                    }
                    return Next::Frame(f);
                }
            }
            if stop() {
                return Next::Stopped;
            }
            if wake() || until.is_some_and(|t| Instant::now() >= t) {
                return Next::Idle;
            }
            let left = until.map_or(Duration::from_millis(20), |t| {
                t.saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(20))
            });
            self.mainloop.loop_().iterate(left);
        }
    }

    /// The last picture again (for a keyframe while the window is still).
    pub fn last(&self) -> Option<Frame<'static>> {
        self.state.borrow().last.as_ref().map(frame)
    }
}

impl Drop for Consumer {
    fn drop(&mut self) {
        let mut s = self.state.borrow_mut();
        for h in [s.last.take(), s.newest.take()].into_iter().flatten() {
            unsafe { self.stream.queue_raw_buffer(h.buf) };
        }
        drop(s);
        let _ = self.stream.disconnect();
    }
}

/// A held buffer's picture (a dmabuf: nothing borrowed).
fn frame(h: &Held) -> Frame<'static> {
    let (fd, offset, stride, size) = unsafe {
        let d = &*(*(*h.buf).buffer).datas;
        let c = &*d.chunk;
        (d.fd as i32, c.offset, c.stride as u32, d.maxsize as usize)
    };
    let stride = if stride == 0 {
        h.format.width * 4
    } else {
        stride
    };
    Frame {
        width: h.format.width,
        height: h.format.height,
        pixels: Pixels::Dmabuf {
            fd,
            fourcc: h.format.fourcc,
            modifier: h.format.modifier,
            offset,
            stride,
            size: if size == 0 {
                (stride * h.format.height) as usize
            } else {
                size
            },
        },
        capture_us: h.at_us,
        ready_us: h.at_us,
        damage: None,
    }
}

/// `glidecast-server window-probe ID [SECONDS]`: cast niri window ID for a while and say
/// what came (frames, sizes, how often), keeping no pixels; then stop the cast. To measure
/// what niri does for a window on screen, scrolled off it, or on another workspace.
pub fn probe(window: u64, secs: f64, max_fps: u32) -> Result<()> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    let cast = rt.block_on(open(window))?;
    eprintln!("window {window}: cast as PipeWire node {}", cast.node);
    // Whatever happens below (a panic too), the cast is stopped after.
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut c = Consumer::new(cast.node, max_fps, None)?;
        let start = Instant::now();
        let end = start + Duration::from_secs_f64(secs);
        let mut times = vec![];
        let mut sizes = std::collections::BTreeMap::<(u32, u32), u32>::new();
        let mut first = None;
        let mut gone = None;
        let closed = cast.closed.clone();
        while Instant::now() < end {
            match c.next(&|| false, Some(end), &|| closed.load(Ordering::Relaxed)) {
                Next::Frame(f) => {
                    if first.is_none() {
                        first = Some(start.elapsed());
                        if let Pixels::Dmabuf {
                            fourcc, modifier, ..
                        } = f.pixels
                        {
                            eprintln!(
                                "window {window}: {}x{} dmabuf {} modifier {modifier:#x}",
                                f.width,
                                f.height,
                                String::from_utf8_lossy(&fourcc.to_le_bytes())
                            );
                        }
                    }
                    times.push(start.elapsed().as_secs_f64());
                    *sizes.entry((f.width, f.height)).or_default() += 1;
                }
                Next::Idle if closed.load(Ordering::Relaxed) => {
                    gone = Some("niri closed the session".to_string());
                    break;
                }
                Next::Idle | Next::Stopped => {}
                Next::Gone(why) => {
                    gone = Some(why);
                    break;
                }
            }
        }
        let n = times.len();
        let mut gaps: Vec<f64> = times.windows(2).map(|p| (p[1] - p[0]) * 1000.0).collect();
        gaps.sort_by(f64::total_cmp);
        let pct = |p: f64| {
            gaps.get(((gaps.len() as f64 - 1.0) * p) as usize)
                .map(|v| v.round())
        };
        let span = times.last().copied().unwrap_or(0.0) - times.first().copied().unwrap_or(0.0);
        let (cursors, over) = c.cursors();
        println!(
            "window {window}: {n} frames, {:.1}/s, first after {:?} ms, sizes {sizes:?}; gaps ms \
             p10 {:?} p50 {:?} p90 {:?} max {:?}; cursor metadata in {cursors} buffers, \
             the pointer over the window in {over}{}",
            if span > 0.0 {
                (n - 1) as f64 / span
            } else {
                0.0
            },
            first.map(|d| d.as_millis()),
            pct(0.1),
            pct(0.5),
            pct(0.9),
            gaps.last().map(|v| v.round()),
            gone.map_or(String::new(), |g| format!("; ended: {g}")),
        );
        if std::env::var_os("GLIDECAST_VERBOSE").is_some() {
            println!("frame times (s): {times:.3?}");
        }
        Ok(())
    }))
    .unwrap_or_else(|_| Err("the probe panicked".into()));
    rt.block_on(cast.stop());
    eprintln!("window {window}: cast stopped");
    result
}
