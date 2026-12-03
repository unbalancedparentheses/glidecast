//! Capture: an output's pixels through wlr-screencopy (v3), which niri, sway and the other
//! wlroots-protocol compositors have, with no portal and so no dialog on the desktop's screen.
//!
//! Buffers are dmabufs allocated with GBM on the GPU the compositor renders on: the compositor
//! blits into them and VAAPI reads them in place (zero copy; see encode.rs). If the compositor
//! offers no dmabuf, or `--shm`, plain shared memory instead (one copy, uploaded by VAAPI).
//!
//! `copy_with_damage` makes the compositor hold the copy until something changed: a still
//! desktop produces no frames. A copy is always requested (the next one as soon as a frame is
//! ready), so a frame is captured the moment the compositor presents it: capture runs on the
//! compositor's frames, not on a timer of ours. The cursor is left out of the picture (the client draws its own).

use std::fs::File;
use std::os::fd::{AsFd, AsRawFd, OwnedFd, RawFd};
use std::time::{Duration, Instant};

use gbm::{BufferObject, BufferObjectFlags};
use rustix::event::{PollFd, PollFlags, poll};
use wayland_client::protocol::{wl_buffer, wl_output, wl_registry, wl_shm, wl_shm_pool};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop};
use wayland_protocols::wp::linux_dmabuf::zv1::client::{
    zwp_linux_buffer_params_v1, zwp_linux_dmabuf_feedback_v1, zwp_linux_dmabuf_v1,
};
use wayland_protocols_wlr::screencopy::v1::client::{
    zwlr_screencopy_frame_v1::{self, ZwlrScreencopyFrameV1},
    zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1,
};

use crate::clock;

pub type Result<T> = std::result::Result<T, String>;

/// A captured frame's pixels, where the encoder finds them.
pub enum Pixels<'a> {
    /// One-plane dmabuf: fd, DRM fourcc, modifier, offset, stride.
    Dmabuf {
        fd: RawFd,
        fourcc: u32,
        modifier: u64,
        offset: u32,
        stride: u32,
        /// The whole object's size in bytes.
        size: usize,
    },
    /// Mapped shared memory, DRM fourcc, stride.
    Shm {
        data: &'a [u8],
        fourcc: u32,
        stride: u32,
    },
}

pub struct Frame<'a> {
    pub width: u32,
    pub height: u32,
    pub pixels: Pixels<'a>,
    /// When the compositor presented this content (server clock, µs).
    pub capture_us: u64,
    /// When we had it.
    pub ready_us: u64,
    /// What changed since the frame before (desktop pixels, x, y, w, h); None if unknown
    /// (take it as all). The last frame again (`Capturer::last`) has none.
    pub damage: Option<&'a [[u32; 4]]>,
}

/// The buffer the compositor asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Wanted {
    Dmabuf {
        fourcc: u32,
        w: u32,
        h: u32,
    },
    Shm {
        format: u32,
        w: u32,
        h: u32,
        stride: u32,
    },
}

struct Buffer {
    wanted: Wanted,
    wl: wl_buffer::WlBuffer,
    kind: BufferKind,
}

enum BufferKind {
    Dmabuf {
        bo: BufferObject<()>,
        fd: OwnedFd,
        modifier: u64,
        offset: u32,
        stride: u32,
        size: usize,
    },
    Shm {
        map: Map,
        _pool: wl_shm_pool::WlShmPool,
    },
}

struct Map {
    ptr: *mut u8,
    len: usize,
}

impl Drop for Map {
    fn drop(&mut self) {
        unsafe {
            let _ = rustix::mm::munmap(self.ptr.cast(), self.len);
        }
    }
}

#[derive(Default)]
struct Pending {
    /// What changed since the copy before (copy_with_damage), desktop pixels x, y, w, h.
    damage: Vec<[u32; 4]>,
    shm: Option<Wanted>,
    dmabuf: Option<Wanted>,
    done: bool,
    ready: Option<u64>,
    failed: bool,
}

struct State {
    outputs: Vec<(wl_output::WlOutput, String)>,
    screencopy: Option<ZwlrScreencopyManagerV1>,
    dmabuf: Option<zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1>,
    shm: Option<wl_shm::WlShm>,
    frame: Pending,
    /// Each output's current refresh rate, mHz.
    refresh: Vec<(wl_output::WlOutput, u32)>,
    /// Each output's transform (how its buffers, and so our captures, are turned).
    transforms: Vec<(wl_output::WlOutput, wl_output::Transform)>,
    /// The compositor's main GPU (linux-dmabuf feedback), as a dev_t.
    main_device: Option<u64>,
}

pub struct Capturer {
    conn: Connection,
    queue: EventQueue<State>,
    qh: QueueHandle<State>,
    state: State,
    output: wl_output::WlOutput,
    pub output_name: String,
    gbm: Option<gbm::Device<File>>,
    use_shm: bool,
    /// The GPU the buffers are on, and the encoder must be.
    pub render_node: String,
    /// Two buffers, used in turn, so the encoder can still read one while the compositor
    /// fills the other.
    buffers: Vec<Buffer>,
    next: usize,
    /// The copy requested and not yet ready, and its buffer.
    in_flight: Option<(ZwlrScreencopyFrameV1, usize)>,
    /// The last frame captured: its buffer, capture and ready times.
    last: Option<(usize, u64, u64)>,
    /// Whether the copy in flight waits for damage (and so will say what changed).
    with_damage: bool,
    /// What changed in the last frame `next` returned, since the one before; None: unknown,
    /// take it as all of it (a plain copy, or a compositor that says nothing).
    damage: Option<Vec<[u32; 4]>>,
    /// Rung (an eventfd) to end a wait at once, for `wake` to be asked again: a workspace
    /// switch or a new viewport, instead of up to 20 ms later.
    bell: std::sync::Arc<OwnedFd>,
}

/// Ends a [`Capturer`]'s current wait (it then checks `stop` and `wake`).
#[derive(Clone)]
pub struct Bell(std::sync::Arc<OwnedFd>);

impl Bell {
    pub fn ring(&self) {
        let _ = rustix::io::write(&*self.0, &1u64.to_ne_bytes());
    }
}

// Wayland objects and mapped buffers, used by one thread at a time: moved to another only
// between sessions (a warm pipeline handed to the next client), never shared.
unsafe impl Send for Capturer {}

pub enum Next<'a> {
    Frame(Frame<'a>),
    Idle,
    Stopped,
}

impl Capturer {
    /// Connect to the compositor (WAYLAND_DISPLAY), find `output` (by name; the first if
    /// None). Dmabufs are allocated on `render_node`, by default the compositor's own GPU
    /// (from linux-dmabuf feedback): a buffer on another GPU would cross PCIe both ways.
    pub fn new(output: Option<&str>, render_node: Option<&str>, use_shm: bool) -> Result<Capturer> {
        let conn = Connection::connect_to_env().map_err(|e| format!("wayland: {e}"))?;
        let mut queue = conn.new_event_queue();
        let qh = queue.handle();
        conn.display().get_registry(&qh, ());
        let mut state = State {
            outputs: vec![],
            screencopy: None,
            dmabuf: None,
            shm: None,
            frame: Pending::default(),
            refresh: vec![],
            transforms: vec![],
            main_device: None,
        };
        // Globals, then the outputs' names.
        queue.roundtrip(&mut state).map_err(|e| e.to_string())?;
        queue.roundtrip(&mut state).map_err(|e| e.to_string())?;
        if state.screencopy.is_none() {
            return Err("the compositor has no wlr-screencopy".into());
        }
        let (out, name) = match output {
            Some(n) => state.outputs.iter().find(|o| o.1 == n),
            None => state.outputs.first(),
        }
        .cloned()
        .ok_or_else(|| {
            let names: Vec<_> = state.outputs.iter().map(|o| o.1.as_str()).collect();
            format!("no output {output:?}; there are {names:?}")
        })?;
        if let Some(d) = &state.dmabuf
            && d.version() >= 4
        {
            d.get_default_feedback(&qh, ());
            queue.roundtrip(&mut state).map_err(|e| e.to_string())?;
        }
        let render_node = match render_node {
            Some(n) => n.to_string(),
            None => state
                .main_device
                .and_then(render_node_of)
                .unwrap_or_else(|| "/dev/dri/renderD128".into()),
        };
        let gbm = if use_shm || state.dmabuf.is_none() {
            None
        } else {
            let f = File::options()
                .read(true)
                .write(true)
                .open(&render_node)
                .map_err(|e| format!("{render_node}: {e}"))?;
            Some(gbm::Device::new(f).map_err(|e| format!("gbm: {e}"))?)
        };
        let use_shm = gbm.is_none();
        Ok(Capturer {
            conn,
            queue,
            qh,
            state,
            output: out,
            output_name: name,
            gbm,
            use_shm,
            render_node,
            buffers: vec![],
            next: 0,
            in_flight: None,
            last: None,
            with_damage: false,
            damage: None,
            bell: std::sync::Arc::new(
                rustix::event::eventfd(
                    0,
                    rustix::event::EventfdFlags::CLOEXEC | rustix::event::EventfdFlags::NONBLOCK,
                )
                .map_err(|e| format!("eventfd: {e}"))?,
            ),
        })
    }

    /// What ends this capturer's waits early.
    pub fn bell(&self) -> Bell {
        Bell(self.bell.clone())
    }

    /// The output's refresh rate in Hz, if the compositor said.
    pub fn refresh_hz(&self) -> Option<u32> {
        self.state
            .refresh
            .iter()
            .rev()
            .find(|r| r.0 == self.output)
            .map(|r| r.1.div_ceil(1000))
            .filter(|&hz| hz > 0)
    }

    /// Whether the output's pictures come upside down (a transform of Flipped180: a nested
    /// niri, whose GL window is drawn bottom up). Its layout's y then runs the other way.
    pub fn flipped(&self) -> bool {
        self.state
            .transforms
            .iter()
            .any(|t| t.0 == self.output && t.1 == wl_output::Transform::Flipped180)
    }

    /// The output's size in pixels, as the compositor would capture it.
    pub fn size(&mut self) -> Result<(u32, u32)> {
        self.state.frame = Pending::default();
        let frame =
            self.state
                .screencopy
                .as_ref()
                .unwrap()
                .capture_output(0, &self.output, &self.qh, ());
        let ok = self.wait(
            |p| p.done || p.failed,
            &|| false,
            Some(Duration::from_secs(5)),
        );
        frame.destroy();
        ok?;
        match (self.state.frame.dmabuf, self.state.frame.shm) {
            (Some(Wanted::Dmabuf { w, h, .. }), _) | (_, Some(Wanted::Shm { w, h, .. })) => {
                Ok((w, h))
            }
            _ => Err("the compositor did not describe the output's buffer".into()),
        }
    }

    pub fn is_shm(&self) -> bool {
        self.use_shm
    }

    /// Dispatch events until `done` says so, `stop` does, or `timeout` passes. Ok(false) on
    /// stop or timeout.
    fn wait(
        &mut self,
        done: impl Fn(&Pending) -> bool,
        stop: &dyn Fn() -> bool,
        timeout: Option<Duration>,
    ) -> Result<bool> {
        let start = std::time::Instant::now();
        loop {
            self.queue
                .dispatch_pending(&mut self.state)
                .map_err(|e| e.to_string())?;
            if done(&self.state.frame) {
                return Ok(true);
            }
            if stop() || timeout.is_some_and(|t| start.elapsed() > t) {
                return Ok(false);
            }
            // A busy compositor (EAGAIN) is waited for, not an error.
            crate::wl::flush(&self.conn, Duration::from_secs(5))?;
            let Some(guard) = self.queue.prepare_read() else {
                continue;
            };
            let fd = guard.connection_fd();
            let mut fds = [
                PollFd::new(&fd, PollFlags::IN),
                PollFd::new(&*self.bell, PollFlags::IN),
            ];
            // Until the deadline, not past it (a pass of tiles, a refinement wait on it).
            // At most 20 ms at a time: `stop` (and a frame's wake-up) is checked between.
            let left = timeout.map_or(Duration::from_millis(20), |t| {
                t.saturating_sub(start.elapsed())
                    .min(Duration::from_millis(20))
            });
            let ready = match poll(
                &mut fds,
                Some(&rustix::time::Timespec::try_from(left).unwrap()),
            ) {
                Ok(n) => n,
                Err(rustix::io::Errno::INTR) => 0,
                Err(e) => return Err(e.to_string()),
            };
            let rung = fds[1].revents().contains(PollFlags::IN);
            let readable = fds[0].revents().contains(PollFlags::IN);
            if rung {
                let mut b = [0u8; 8];
                let _ = rustix::io::read(&*self.bell, &mut b);
            }
            if ready > 0 && readable {
                match guard.read() {
                    Ok(_) => {}
                    Err(e) if crate::wl::would_block(&e) => {}
                    Err(e) => return Err(e.to_string()),
                }
            }
        }
    }

    /// The next frame with something new on it. `Idle` if nothing changed by `until` (the
    /// copy stays requested: the next call picks it up), `Stopped` if `stop` said so.
    ///
    /// `wake` ends the wait early (Idle) when something other than the screen wants a
    /// frame: a keyframe or a viewport asked for while the screen is still.
    pub fn next(
        &mut self,
        stop: &dyn Fn() -> bool,
        until: Option<Instant>,
        wake: &dyn Fn() -> bool,
    ) -> Result<Next<'_>> {
        if self.in_flight.is_none() {
            match self.request(stop, true)? {
                true => {}
                false => return Ok(Next::Stopped),
            }
        }
        let timeout = until.map(|t| t.saturating_duration_since(Instant::now()));
        let done = self.wait(
            |p| p.ready.is_some() || p.failed,
            &|| stop() || wake(),
            timeout,
        )?;
        if !done {
            return Ok(if stop() { Next::Stopped } else { Next::Idle });
        }
        let (frame, i) = self.in_flight.take().unwrap();
        frame.destroy();
        if self.state.frame.failed {
            return Err("copy failed".into());
        }
        let damage = std::mem::take(&mut self.state.frame.damage);
        self.damage = (self.with_damage && !damage.is_empty()).then_some(damage);
        let ready_us = clock::now_us();
        // The presentation time should be on our monotonic clock; if it is not (a compositor
        // using another), the time we got it is the next best thing.
        let presented = self.state.frame.ready.unwrap();
        let capture_us = if presented <= ready_us && ready_us - presented < 1_000_000 {
            presented
        } else {
            ready_us
        };
        self.last = Some((i, capture_us, ready_us));
        // The next copy is asked for now, into the other buffer, before this one is encoded:
        // the compositor always has a request waiting, and fills it with its very next
        // damaged frame, whatever we are doing meanwhile.
        if !self.request(stop, true)? {
            return Ok(Next::Stopped);
        }
        let mut f = self.frame(i, capture_us, ready_us);
        f.damage = self.damage.as_deref();
        Ok(Next::Frame(f))
    }

    /// The last frame captured, again (its buffer is not written until the copy after next).
    pub fn last(&self) -> Option<Frame<'_>> {
        self.last.map(|(i, c, r)| self.frame(i, c, r))
    }

    /// `r` (x, y, w, h) of the last frame's pixels, 4 bytes each (B, G, R, unused), rows
    /// packed; None if they can't be read (another pixel format, a failed map). A dmabuf is
    /// mapped for reading just that rectangle (the driver copies it out of video memory for
    /// us); the buffer isn't written while it is the last one (the next copy goes into the
    /// other), so this is the picture as encoded.
    pub fn read(&self, r: [u32; 4]) -> Option<Vec<u8>> {
        let (i, _, _) = self.last?;
        let b = &self.buffers[i];
        let (format, w, h) = match b.wanted {
            Wanted::Dmabuf { fourcc, w, h } => (fourcc, w, h),
            Wanted::Shm { format, w, h, .. } => (shm_fourcc(format), w, h),
        };
        // B, G, R, X in memory, or R, G, B, X (swapped below).
        let swap = match format {
            f if f == fourcc(b"XR24") || f == fourcc(b"AR24") => false,
            f if f == fourcc(b"XB24") || f == fourcc(b"AB24") => true,
            _ => return None,
        };
        let [x, y, rw, rh] = r;
        if rw == 0 || rh == 0 || x + rw > w || y + rh > h {
            return None;
        }
        let mut out = Vec::with_capacity((rw * rh * 4) as usize);
        let mut rows = |data: &[u8], stride: usize| {
            for row in 0..rh as usize {
                let at = row * stride;
                out.extend_from_slice(data.get(at..at + rw as usize * 4)?);
            }
            Some(())
        };
        match (&b.kind, b.wanted) {
            (BufferKind::Dmabuf { bo, .. }, _) => bo
                .map(x, y, rw, rh, |m| rows(m.buffer(), m.stride() as usize))
                .ok()??,
            (BufferKind::Shm { map, .. }, Wanted::Shm { stride, .. }) => {
                let data = unsafe { std::slice::from_raw_parts(map.ptr, map.len) };
                let at = (y * stride + x * 4) as usize;
                rows(data.get(at..)?, stride as usize)?
            }
            _ => return None,
        }
        if swap {
            for p in out.as_chunks_mut::<4>().0 {
                p.swap(0, 2);
            }
        }
        Some(out)
    }

    /// The next frame now, whatever the damage: for a client that has nothing to show yet
    /// (connected, or asking for a keyframe) while the screen is still. A copy already filled
    /// is kept (it is recent); one still waiting for damage is replaced by a plain copy,
    /// which the compositor fills with its next frame.
    pub fn capture_now(&mut self, stop: &dyn Fn() -> bool) -> Result<()> {
        self.queue
            .dispatch_pending(&mut self.state)
            .map_err(|e| e.to_string())?;
        if self.in_flight.is_some() && (self.state.frame.ready.is_some() || self.state.frame.failed)
        {
            return Ok(());
        }
        if let Some((frame, _)) = self.in_flight.take() {
            frame.destroy();
        }
        self.request(stop, false)?;
        Ok(())
    }

    /// Forget the copy waiting (it may hold a picture from a while ago, captured while we
    /// were held back) and ask for one of the screen as it is now, damaged or not: the next
    /// frame is the newest state, not the oldest queued. (A copy without damage completes on
    /// the compositor's next frame even if nothing changed: the final state of an animation
    /// that ended while we waited still arrives.)
    /// True if it skipped; false if the copy waiting hadn't been filled yet (then it will be
    /// with whatever changes next: already the newest).
    pub fn skip_to_now(&mut self, stop: &dyn Fn() -> bool) -> Result<bool> {
        self.queue
            .dispatch_pending(&mut self.state)
            .map_err(|e| e.to_string())?;
        let _ = self.queue.prepare_read().map(|g| g.read());
        self.queue
            .dispatch_pending(&mut self.state)
            .map_err(|e| e.to_string())?;
        if self.in_flight.is_some() && self.state.frame.ready.is_none() && !self.state.frame.failed
        {
            return Ok(false);
        }
        if let Some((frame, _)) = self.in_flight.take() {
            frame.destroy();
        }
        self.request(stop, false)?;
        Ok(true)
    }

    /// Ask for a copy of the next damaged frame (or, without `damage`, of the next frame)
    /// into the next buffer. False if stopped.
    fn request(&mut self, stop: &dyn Fn() -> bool, damage: bool) -> Result<bool> {
        self.state.frame = Pending::default();
        let frame =
            self.state
                .screencopy
                .as_ref()
                .unwrap()
                .capture_output(0, &self.output, &self.qh, ());
        let ok = self.wait(|p| p.done || p.failed, stop, Some(Duration::from_secs(5)));
        if !ok? {
            frame.destroy();
            return if stop() {
                Ok(false)
            } else {
                Err("the compositor never described the frame's buffer".into())
            };
        }
        let p = &self.state.frame;
        if p.failed {
            frame.destroy();
            return Err("capture failed".into());
        }
        let wanted = match (self.use_shm, p.dmabuf, p.shm) {
            (false, Some(d), _) => d,
            (_, _, Some(s)) => s,
            _ => {
                frame.destroy();
                return Err("the compositor offered no usable buffer".into());
            }
        };
        self.with_damage = damage;
        let i = self.next;
        self.next = (self.next + 1) % 2;
        if self.buffers.get(i).is_none_or(|b| b.wanted != wanted) {
            let b = self.allocate(wanted)?;
            if i < self.buffers.len() {
                let old = std::mem::replace(&mut self.buffers[i], b);
                old.wl.destroy();
            } else {
                self.buffers.push(b);
            }
            if self.last.is_some_and(|l| l.0 == i) {
                self.last = None;
            }
        }
        if damage {
            frame.copy_with_damage(&self.buffers[i].wl);
        } else {
            frame.copy(&self.buffers[i].wl);
        }
        self.in_flight = Some((frame, i));
        Ok(true)
    }

    fn frame(&self, i: usize, capture_us: u64, ready_us: u64) -> Frame<'_> {
        let b = &self.buffers[i];
        let (width, height, pixels) = match (&b.kind, b.wanted) {
            (
                BufferKind::Dmabuf {
                    fd,
                    modifier,
                    offset,
                    stride,
                    size,
                    ..
                },
                Wanted::Dmabuf { fourcc, w, h },
            ) => (
                w,
                h,
                Pixels::Dmabuf {
                    fd: fd.as_raw_fd(),
                    fourcc,
                    modifier: *modifier,
                    offset: *offset,
                    stride: *stride,
                    size: *size,
                },
            ),
            (
                BufferKind::Shm { map, .. },
                Wanted::Shm {
                    format,
                    w,
                    h,
                    stride,
                },
            ) => (
                w,
                h,
                Pixels::Shm {
                    data: unsafe { std::slice::from_raw_parts(map.ptr, map.len) },
                    fourcc: shm_fourcc(format),
                    stride,
                },
            ),
            _ => unreachable!(),
        };
        Frame {
            width,
            height,
            pixels,
            capture_us,
            ready_us,
            damage: Some(&[]),
        }
    }

    fn allocate(&mut self, wanted: Wanted) -> Result<Buffer> {
        match wanted {
            Wanted::Dmabuf { fourcc, w, h } => {
                let gbm = self.gbm.as_ref().unwrap();
                let format = gbm::Format::try_from(fourcc)
                    .map_err(|_| format!("unknown DRM format {fourcc:#x}"))?;
                // Linear: anything can read it (VAAPI's import included), and one blit a
                // frame into it costs the GPU nothing worth measuring.
                let bo = gbm
                    .create_buffer_object::<()>(
                        w,
                        h,
                        format,
                        BufferObjectFlags::RENDERING | BufferObjectFlags::LINEAR,
                    )
                    .map_err(|e| format!("gbm buffer: {e}"))?;
                let fd = bo.fd().map_err(|e| format!("gbm fd: {e}"))?;
                let stride = bo.stride();
                let offset = bo.offset(0);
                let modifier: u64 = bo.modifier().into();
                let size = rustix::fs::seek(&fd, rustix::fs::SeekFrom::End(0))
                    .map(|s| s as usize)
                    .unwrap_or((stride * h) as usize);
                let params = self
                    .state
                    .dmabuf
                    .as_ref()
                    .unwrap()
                    .create_params(&self.qh, ());
                params.add(
                    fd.as_fd(),
                    0,
                    offset,
                    stride,
                    (modifier >> 32) as u32,
                    modifier as u32,
                );
                let wl = params.create_immed(
                    w as i32,
                    h as i32,
                    fourcc,
                    zwp_linux_buffer_params_v1::Flags::empty(),
                    &self.qh,
                    (),
                );
                params.destroy();
                Ok(Buffer {
                    wanted,
                    wl,
                    kind: BufferKind::Dmabuf {
                        bo,
                        fd,
                        modifier,
                        offset,
                        stride,
                        size,
                    },
                })
            }
            Wanted::Shm {
                format,
                w,
                h,
                stride,
            } => {
                let len = (stride * h) as usize;
                let fd = rustix::fs::memfd_create("glidecast", rustix::fs::MemfdFlags::CLOEXEC)
                    .map_err(|e| e.to_string())?;
                rustix::fs::ftruncate(&fd, len as u64).map_err(|e| e.to_string())?;
                let ptr = unsafe {
                    rustix::mm::mmap(
                        std::ptr::null_mut(),
                        len,
                        rustix::mm::ProtFlags::READ | rustix::mm::ProtFlags::WRITE,
                        rustix::mm::MapFlags::SHARED,
                        &fd,
                        0,
                    )
                }
                .map_err(|e| e.to_string())?;
                let shm = self.state.shm.as_ref().ok_or("no wl_shm")?;
                let pool = shm.create_pool(fd.as_fd(), len as i32, &self.qh, ());
                let wl = pool.create_buffer(
                    0,
                    w as i32,
                    h as i32,
                    stride as i32,
                    wl_shm::Format::try_from(format).map_err(|_| "shm format")?,
                    &self.qh,
                    (),
                );
                Ok(Buffer {
                    wanted,
                    wl,
                    kind: BufferKind::Shm {
                        map: Map {
                            ptr: ptr.cast(),
                            len,
                        },
                        _pool: pool,
                    },
                })
            }
        }
    }
}

/// wl_shm's format codes are DRM fourccs, except the first two.
fn shm_fourcc(format: u32) -> u32 {
    match format {
        0 => fourcc(b"AR24"),
        1 => fourcc(b"XR24"),
        f => f,
    }
}

pub const fn fourcc(c: &[u8; 4]) -> u32 {
    u32::from_le_bytes(*c)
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
        let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        else {
            return;
        };
        match interface.as_str() {
            "wl_output" => {
                let o = registry.bind::<wl_output::WlOutput, _, _>(name, version.min(4), qh, ());
                state.outputs.push((o, String::new()));
            }
            "zwlr_screencopy_manager_v1" if version >= 3 => {
                state.screencopy = Some(registry.bind(name, 3, qh, ()));
            }
            "zwp_linux_dmabuf_v1" if version >= 3 => {
                state.dmabuf = Some(registry.bind(name, version.min(4), qh, ()));
            }
            "wl_shm" => state.shm = Some(registry.bind(name, 1, qh, ())),
            _ => {}
        }
    }
}

impl Dispatch<wl_output::WlOutput, ()> for State {
    fn event(
        state: &mut Self,
        output: &wl_output::WlOutput,
        event: wl_output::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_output::Event::Name { name } => {
                if let Some(o) = state.outputs.iter_mut().find(|o| o.0 == *output) {
                    o.1 = name;
                }
            }
            wl_output::Event::Geometry {
                transform: WEnum::Value(t),
                ..
            } => {
                state.transforms.retain(|o| o.0 != *output);
                state.transforms.push((output.clone(), t));
            }
            wl_output::Event::Mode {
                flags: WEnum::Value(f),
                refresh,
                ..
            } if f.contains(wl_output::Mode::Current) => {
                state.refresh.push((output.clone(), refresh as u32));
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwlrScreencopyFrameV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ZwlrScreencopyFrameV1,
        event: zwlr_screencopy_frame_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use zwlr_screencopy_frame_v1::Event;
        let f = &mut state.frame;
        match event {
            Event::Buffer {
                format: WEnum::Value(format),
                width,
                height,
                stride,
            } => {
                f.shm = Some(Wanted::Shm {
                    format: format.into(),
                    w: width,
                    h: height,
                    stride,
                })
            }
            Event::LinuxDmabuf {
                format,
                width,
                height,
            } => {
                f.dmabuf = Some(Wanted::Dmabuf {
                    fourcc: format,
                    w: width,
                    h: height,
                })
            }
            Event::BufferDone => f.done = true,
            Event::Damage {
                x,
                y,
                width,
                height,
            } => f.damage.push([x, y, width, height]),
            Event::Ready {
                tv_sec_hi,
                tv_sec_lo,
                tv_nsec,
            } => {
                let secs = (u64::from(tv_sec_hi) << 32) | u64::from(tv_sec_lo);
                f.ready = Some(secs * 1_000_000 + u64::from(tv_nsec) / 1000);
            }
            Event::Failed => f.failed = true,
            _ => {}
        }
    }
}

delegate_noop!(State: ignore ZwlrScreencopyManagerV1);
delegate_noop!(State: ignore zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1);

impl Dispatch<zwp_linux_dmabuf_feedback_v1::ZwpLinuxDmabufFeedbackV1, ()> for State {
    fn event(
        state: &mut Self,
        fb: &zwp_linux_dmabuf_feedback_v1::ZwpLinuxDmabufFeedbackV1,
        event: zwp_linux_dmabuf_feedback_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwp_linux_dmabuf_feedback_v1::Event::MainDevice { device } => {
                if let Ok(b) = <[u8; 8]>::try_from(&device[..]) {
                    state.main_device = Some(u64::from_ne_bytes(b));
                }
            }
            zwp_linux_dmabuf_feedback_v1::Event::Done => fb.destroy(),
            _ => {}
        }
    }
}

/// The render node (/dev/dri/renderD*) of the GPU whose primary or render node is `dev`.
fn render_node_of(dev: u64) -> Option<String> {
    let (major, minor) = (rustix::fs::major(dev), rustix::fs::minor(dev));
    let dir = format!("/sys/dev/char/{major}:{minor}/device/drm");
    std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .find(|n| n.starts_with("renderD"))
        .map(|n| format!("/dev/dri/{n}"))
}
delegate_noop!(State: ignore zwp_linux_buffer_params_v1::ZwpLinuxBufferParamsV1);
delegate_noop!(State: ignore wl_shm::WlShm);
delegate_noop!(State: ignore wl_shm_pool::WlShmPool);
delegate_noop!(State: ignore wl_buffer::WlBuffer);
