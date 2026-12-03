//! Encode: captured frames to HEVC (or H.264) on the GPU, through ffmpeg's VAAPI.
//!
//! Why ffmpeg (libavfilter + libavcodec) and not GStreamer or libva by hand: it is the
//! shortest well-trodden path from a dmabuf to a hardware bitstream with no copy. A dmabuf
//! goes in as a DRM_PRIME frame, `hwmap` imports it as a VA surface (no copy), `scale_vaapi`
//! converts RGB to NV12 on the GPU's video engine (and later crops and scales to a client's
//! viewport, phase 4: it honours the frame's crop fields and takes an output size), and
//! `hevc_vaapi` encodes it. Every piece is in ffmpeg's own test matrix and is what
//! wf-recorder and OBS's VAAPI path do; GStreamer's `va` plugins would do the same with more
//! moving parts (a pipeline, caps negotiation, appsrc for the dmabufs), and raw libva means
//! writing the HEVC parameter sets and rate control ourselves.
//!
//! Low latency: no B-frames, `async_depth=1` (a packet comes out for every frame that goes
//! in, not one frame later), the driver's default (fastest) quality preset, and keyframes only
//! when a client asks (unless `gop` says otherwise): each one is a whole picture, hundreds
//! of kilobytes at 5120×1440, a stall of a few hundred ms on a 10 Mbit/s link. Rolling intra
//! refresh, which would spread one over many frames, the GPU has (VA_ENC_INTRA_REFRESH_*)
//! but ffmpeg's VAAPI encoders don't expose; see docs/benchmark.md.

use std::ffi::{CStr, CString};
use std::ptr::{self, null_mut};

use ffmpeg_sys_next as ff;

use crate::capture::{Frame, Pixels, fourcc};

pub type Result<T> = std::result::Result<T, String>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    H264,
    Hevc,
    /// AV1 (Profile 0). Measured worse than HEVC on this hardware (docs/benchmark.md): only
    /// by asking for it (`--codec av1`).
    Av1,
}

impl Codec {
    fn encoder(self) -> &'static CStr {
        match self {
            Codec::H264 => c"h264_vaapi",
            Codec::Hevc => c"hevc_vaapi",
            Codec::Av1 => c"av1_vaapi",
        }
    }

    pub fn wire(self) -> u8 {
        use glidecast_proto::wire::codec;
        match self {
            Codec::H264 => codec::H264,
            Codec::Hevc => codec::HEVC,
            Codec::Av1 => codec::AV1,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Settings {
    pub codec: Codec,
    /// The bitrate, kbit/s: the average (VBR) or the most (QVBR); 0 for constant QP (`qp`).
    pub bitrate_kbps: u32,
    /// With a bitrate, the best quality VBR may spend bits on (its QP floor: a still screen
    /// or a keyframe on a fast link doesn't balloon); without one, the constant QP.
    pub qp: u32,
    /// QVBR instead of VBR (`--rc qvbr`): Mesa's takes `qp` as a quality target; measured
    /// worse than VBR with a floor on the RX 9060 XT (docs/benchmark.md).
    pub quality: bool,
    pub max_fps: u32,
    /// Frames between unrequested keyframes; 0 for none.
    pub gop: u32,
}

/// The input's shape: rebuilding everything when it changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Shape {
    width: u32,
    height: u32,
    fourcc: u32,
    dmabuf: bool,
    /// The picture's size out of the encoder (the viewport's pixels; the input's own size
    /// without one).
    out: (u32, u32),
}

/// A part of the input (x, y, w, h), and the size to encode it at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct View {
    pub crop: [u32; 4],
    pub out: (u32, u32),
}

pub struct Packet {
    pub data: Vec<u8>,
    pub keyframe: bool,
}

pub struct Encoder {
    settings: Settings,
    shape: Option<Shape>,
    drm_device: *mut ff::AVBufferRef,
    vaapi_device: *mut ff::AVBufferRef,
    pipe: Option<Pipeline>,
    force_key: bool,
    view: Option<View>,
    quality: Quality,
}

/// Per-frame quality, as a region of interest (frame side data hevc_vaapi passes to the
/// driver; Mesa honours them under VBR, docs/benchmark.md): `focus` (input pixels) `boost`
/// QP better than the rest (the focused window). (A QP offset on the whole picture, to cut
/// the bits during motion, was tried and removed: on content that changes everywhere VBR
/// is already at QP 51 there, docs/benchmark.md, 2026-12-03.)
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Quality {
    pub focus: Option<[u32; 4]>,
    pub boost: i32,
}

/// Everything built for one input shape.
struct Pipeline {
    drm_frames: *mut ff::AVBufferRef,
    graph: *mut ff::AVFilterGraph,
    src: *mut ff::AVFilterContext,
    sink: *mut ff::AVFilterContext,
    ctx: *mut ff::AVCodecContext,
    filtered: *mut ff::AVFrame,
    packet: *mut ff::AVPacket,
}

impl Drop for Pipeline {
    fn drop(&mut self) {
        unsafe {
            ff::av_packet_free(&mut self.packet);
            ff::av_frame_free(&mut self.filtered);
            ff::avcodec_free_context(&mut self.ctx);
            ff::avfilter_graph_free(&mut self.graph);
            ff::av_buffer_unref(&mut self.drm_frames);
        }
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        self.pipe = None;
        unsafe {
            ff::av_buffer_unref(&mut self.vaapi_device);
            ff::av_buffer_unref(&mut self.drm_device);
        }
    }
}

// The raw pointers are only touched from the thread that owns the Encoder.
unsafe impl Send for Encoder {}

fn averr(what: &str, e: i32) -> String {
    let mut buf = [0 as std::ffi::c_char; 256];
    unsafe { ff::av_strerror(e, buf.as_mut_ptr(), buf.len()) };
    let msg = unsafe { CStr::from_ptr(buf.as_ptr()) }.to_string_lossy();
    format!("{what}: {msg}")
}

fn check(what: &str, e: i32) -> Result<i32> {
    if e < 0 { Err(averr(what, e)) } else { Ok(e) }
}

/// The ffmpeg pixel format with the same memory layout as a DRM fourcc.
fn pix_fmt(fourcc_: u32) -> Result<ff::AVPixelFormat> {
    use ff::AVPixelFormat::*;
    Ok(match fourcc_ {
        f if f == fourcc(b"XR24") => AV_PIX_FMT_BGR0,
        f if f == fourcc(b"AR24") => AV_PIX_FMT_BGRA,
        f if f == fourcc(b"XB24") => AV_PIX_FMT_RGB0,
        f if f == fourcc(b"AB24") => AV_PIX_FMT_RGBA,
        f => return Err(format!("unsupported pixel format {f:#x}")),
    })
}

impl Encoder {
    pub fn new(render_node: &str, settings: Settings) -> Result<Encoder> {
        let node = CString::new(render_node).unwrap();
        let mut drm_device = null_mut();
        let mut vaapi_device = null_mut();
        unsafe {
            if std::env::var_os("GLIDECAST_FFMPEG_DEBUG").is_some() {
                ff::av_log_set_level(ff::AV_LOG_DEBUG);
            } else {
                ff::av_log_set_level(ff::AV_LOG_WARNING);
            }
            check(
                "open the DRM device",
                ff::av_hwdevice_ctx_create(
                    &mut drm_device,
                    ff::AVHWDeviceType::AV_HWDEVICE_TYPE_DRM,
                    node.as_ptr(),
                    null_mut(),
                    0,
                ),
            )?;
            check(
                "open VAAPI on it",
                ff::av_hwdevice_ctx_create_derived(
                    &mut vaapi_device,
                    ff::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
                    drm_device,
                    0,
                ),
            )?;
        }
        Ok(Encoder {
            settings,
            shape: None,
            drm_device,
            vaapi_device,
            pipe: None,
            force_key: true,
            view: None,
            quality: Quality::default(),
        })
    }

    /// Encode only `view.crop` of each frame, at `view.out` (None: all of it, as it is). A new
    /// crop costs nothing (the GPU's scaler reads the frame's crop fields); a new output size
    /// starts the encoder again, with a keyframe.
    pub fn codec(&self) -> Codec {
        self.settings.codec
    }

    pub fn set_view(&mut self, view: Option<View>) {
        self.view = view;
    }

    /// The quality set for the frames now.
    pub fn quality(&self) -> Quality {
        self.quality
    }

    /// The quality of the frames from the next one on.
    pub fn set_quality(&mut self, q: Quality) {
        self.quality = q;
    }

    /// The next frame is a keyframe.
    pub fn request_keyframe(&mut self) {
        self.force_key = true;
    }

    pub fn set_bitrate(&mut self, kbps: u32) {
        if kbps != self.settings.bitrate_kbps {
            self.settings.bitrate_kbps = kbps;
            self.pipe = None; // rebuilt (with a keyframe) on the next frame
            self.force_key = true;
        }
    }

    fn build(&self, shape: Shape) -> Result<Pipeline> {
        let s = self.settings;
        let sw_format = pix_fmt(shape.fourcc)?;
        unsafe {
            let mut p = Pipeline {
                drm_frames: null_mut(),
                graph: ff::avfilter_graph_alloc(),
                src: null_mut(),
                sink: null_mut(),
                ctx: null_mut(),
                filtered: ff::av_frame_alloc(),
                packet: ff::av_packet_alloc(),
            };
            if shape.dmabuf {
                p.drm_frames = ff::av_hwframe_ctx_alloc(self.drm_device);
                let fc = (*p.drm_frames).data as *mut ff::AVHWFramesContext;
                (*fc).format = ff::AVPixelFormat::AV_PIX_FMT_DRM_PRIME;
                (*fc).sw_format = sw_format;
                (*fc).width = shape.width as i32;
                (*fc).height = shape.height as i32;
                check("DRM frames", ff::av_hwframe_ctx_init(p.drm_frames))?;
            }

            // Source: our frames, as they are.
            p.src = ff::avfilter_graph_alloc_filter(
                p.graph,
                ff::avfilter_get_by_name(c"buffer".as_ptr()),
                c"in".as_ptr(),
            );
            let par = ff::av_buffersrc_parameters_alloc();
            (*par).format = if shape.dmabuf {
                ff::AVPixelFormat::AV_PIX_FMT_DRM_PRIME as i32
            } else {
                sw_format as i32
            };
            (*par).width = shape.width as i32;
            (*par).height = shape.height as i32;
            (*par).time_base = ff::AVRational {
                num: 1,
                den: 1_000_000,
            };
            (*par).sample_aspect_ratio = ff::AVRational { num: 1, den: 1 };
            if shape.dmabuf {
                (*par).hw_frames_ctx = ff::av_buffer_ref(p.drm_frames);
            }
            let e = ff::av_buffersrc_parameters_set(p.src, par);
            ff::av_buffer_unref(&mut (*par).hw_frames_ctx);
            ff::av_free(par.cast());
            check("buffersrc parameters", e)?;
            check("buffersrc", ff::avfilter_init_str(p.src, ptr::null()))?;
            check(
                "buffersink",
                ff::avfilter_graph_create_filter(
                    &mut p.sink,
                    ff::avfilter_get_by_name(c"buffersink".as_ptr()),
                    c"out".as_ptr(),
                    ptr::null(),
                    null_mut(),
                    p.graph,
                ),
            )?;

            // To NV12 on the GPU. Full range BT.709: desktop pixels keep all 256 levels.
            let convert = format!(
                "scale_vaapi=w={}:h={}:format=nv12:out_color_matrix=bt709:out_range=full",
                shape.out.0, shape.out.1
            );
            let chain = if shape.dmabuf {
                format!("hwmap=mode=read:derive_device=vaapi,{convert}")
            } else {
                format!("hwupload,{convert}")
            };
            let chain = CString::new(chain).unwrap();
            let mut outputs = ff::avfilter_inout_alloc();
            (*outputs).name = ff::av_strdup(c"in".as_ptr());
            (*outputs).filter_ctx = p.src;
            let mut inputs = ff::avfilter_inout_alloc();
            (*inputs).name = ff::av_strdup(c"out".as_ptr());
            (*inputs).filter_ctx = p.sink;
            let e = ff::avfilter_graph_parse_ptr(
                p.graph,
                chain.as_ptr(),
                &mut inputs,
                &mut outputs,
                null_mut(),
            );
            ff::avfilter_inout_free(&mut inputs);
            ff::avfilter_inout_free(&mut outputs);
            check("filter graph", e)?;
            // hwupload (shm) needs the device; the rest ignore it.
            for i in 0..(*p.graph).nb_filters {
                let f = *(*p.graph).filters.add(i as usize);
                if (*f).hw_device_ctx.is_null() {
                    (*f).hw_device_ctx = ff::av_buffer_ref(self.vaapi_device);
                }
            }
            check(
                "configure the filter graph",
                ff::avfilter_graph_config(p.graph, null_mut()),
            )?;

            // The encoder, on the filter's output frames.
            let codec = ff::avcodec_find_encoder_by_name(s.codec.encoder().as_ptr());
            if codec.is_null() {
                return Err(format!("ffmpeg has no {:?}", s.codec.encoder()));
            }
            p.ctx = ff::avcodec_alloc_context3(codec);
            let c = &mut *p.ctx;
            c.width = shape.out.0 as i32;
            c.height = shape.out.1 as i32;
            c.time_base = ff::AVRational {
                num: 1,
                den: 1_000_000,
            };
            c.framerate = ff::AVRational {
                num: s.max_fps as i32,
                den: 1,
            };
            c.pix_fmt = ff::AVPixelFormat::AV_PIX_FMT_VAAPI;
            c.sample_aspect_ratio = ff::AVRational { num: 1, den: 1 };
            c.max_b_frames = 0;
            c.gop_size = if s.gop == 0 { 1 << 30 } else { s.gop as i32 };
            c.color_range = ff::AVColorRange::AVCOL_RANGE_JPEG;
            c.colorspace = ff::AVColorSpace::AVCOL_SPC_BT709;
            c.color_primaries = ff::AVColorPrimaries::AVCOL_PRI_BT709;
            c.color_trc = ff::AVColorTransferCharacteristic::AVCOL_TRC_IEC61966_2_1;
            c.flags |= ff::AV_CODEC_FLAG_LOW_DELAY as i32;
            let hw = ff::av_buffersink_get_hw_frames_ctx(p.sink);
            if hw.is_null() {
                return Err("the filter graph gave no GPU frames".into());
            }
            c.hw_frames_ctx = ff::av_buffer_ref(hw);
            let mut opts: *mut ff::AVDictionary = null_mut();
            let mut set = |k: &CStr, v: &str| {
                let v = CString::new(v).unwrap();
                ff::av_dict_set(&mut opts, k.as_ptr(), v.as_ptr(), 0);
            };
            set(c"async_depth", "1");
            if s.bitrate_kbps > 0 && s.quality {
                // QVBR: the quality of `qp`, the bitrate at most the cap.
                let b = i64::from(s.bitrate_kbps) * 1000;
                c.bit_rate = b * 2 / 3;
                c.rc_max_rate = b;
                c.rc_buffer_size = (b / 60) as i32 * 4;
                c.global_quality = s.qp as i32;
                set(c"rc_mode", "QVBR");
            } else if s.bitrate_kbps > 0 {
                let b = i64::from(s.bitrate_kbps) * 1000;
                c.bit_rate = b;
                c.rc_max_rate = b * 3 / 2;
                // About 100 ms at the peak rate (as before at 60 fps): bursts (a page scrolled) may run over the
                // average, but not for long. (Not tied to max_fps, so raising the frame rate
                // cap doesn't squeeze each frame.)
                c.rc_buffer_size = (b * 3 / 2 / 60) as i32 * 4;
                // The QP floor: VBR on a fast link otherwise drives QP down on a still
                // screen, and each keyframe grows with it (0.26 -> 2.1 MB on a wallpaper at
                // 60 Mbit/s); tiles make still regions exact anyway.
                c.qmin = s.qp as i32;
                set(c"rc_mode", "VBR");
            } else {
                set(c"rc_mode", "CQP");
                set(c"qp", &s.qp.to_string());
            }
            // GLIDECAST_ENCODER_OPTS=k=v,k=v: more encoder options, for experiments.
            if let Ok(extra) = std::env::var("GLIDECAST_ENCODER_OPTS") {
                for kv in extra.split(',').filter(|kv| !kv.is_empty()) {
                    let (k, v) = kv.split_once('=').unwrap_or((kv, "1"));
                    set(&CString::new(k).unwrap(), v);
                }
            }
            let e = ff::avcodec_open2(p.ctx, codec, &mut opts);
            ff::av_dict_free(&mut opts);
            check("open the encoder", e)?;
            Ok(p)
        }
    }

    /// Encode one captured frame; the packets it produced (normally exactly one).
    pub fn encode(&mut self, frame: &Frame) -> Result<Vec<Packet>> {
        let (fourcc_, dmabuf) = match frame.pixels {
            Pixels::Dmabuf { fourcc, .. } => (fourcc, true),
            Pixels::Shm { fourcc, .. } => (fourcc, false),
        };
        let shape = Shape {
            width: frame.width,
            height: frame.height,
            fourcc: fourcc_,
            dmabuf,
            out: self.view_for(frame.width, frame.height).out,
        };
        if self.shape != Some(shape) || self.pipe.is_none() {
            self.pipe = None;
            self.pipe = Some(self.build(shape)?);
            self.shape = Some(shape);
            self.force_key = true;
        }
        let p = self.pipe.as_ref().unwrap();
        unsafe {
            let mut input = ff::av_frame_alloc();
            let r = self.fill(p, &mut *input, frame);
            let e = match r {
                Ok(()) => ff::av_buffersrc_add_frame_flags(p.src, input, 0),
                Err(e) => {
                    ff::av_frame_free(&mut input);
                    return Err(e);
                }
            };
            ff::av_frame_free(&mut input);
            check("filter in", e)?;
            let mut out = vec![];
            loop {
                let e = ff::av_buffersink_get_frame(p.sink, p.filtered);
                if e == ff::AVERROR(ff::EAGAIN) {
                    break;
                }
                check("filter out", e)?;
                let f = &mut *p.filtered;
                self.regions(f, frame.width, frame.height);
                if self.force_key {
                    f.pict_type = ff::AVPictureType::AV_PICTURE_TYPE_I;
                    self.force_key = false;
                } else {
                    f.pict_type = ff::AVPictureType::AV_PICTURE_TYPE_NONE;
                }
                let e = ff::avcodec_send_frame(p.ctx, p.filtered);
                ff::av_frame_unref(p.filtered);
                check("encode", e)?;
                loop {
                    let e = ff::avcodec_receive_packet(p.ctx, p.packet);
                    if e == ff::AVERROR(ff::EAGAIN) {
                        break;
                    }
                    check("encoded packet", e)?;
                    let pk = &*p.packet;
                    out.push(Packet {
                        data: std::slice::from_raw_parts(pk.data, pk.size as usize).to_vec(),
                        keyframe: pk.flags & ff::AV_PKT_FLAG_KEY != 0,
                    });
                    ff::av_packet_unref(p.packet);
                }
            }
            Ok(out)
        }
    }

    /// The quality's regions of interest on frame `f` (encoded at the view's size), for an
    /// input of `w` × `h`: the focus first (the first region takes priority where they
    /// overlap), then the whole picture.
    unsafe fn regions(&self, f: &mut ff::AVFrame, w: u32, h: u32) {
        let q = self.quality;
        let v = self.view_for(w, h);
        let (ow, oh) = (f.width, f.height);
        let mut rois: Vec<ff::AVRegionOfInterest> = vec![];
        let roi = |[x0, y0, x1, y1]: [i32; 4], qp: i32| ff::AVRegionOfInterest {
            self_size: size_of::<ff::AVRegionOfInterest>() as u32,
            left: x0,
            top: y0,
            right: x1,
            bottom: y1,
            // hevc_vaapi multiplies by its QP range (51): a QP delta.
            qoffset: ff::AVRational { num: qp, den: 51 },
        };
        if let Some([fx, fy, fw, fh]) = q.focus
            && q.boost != 0
        {
            // Input pixels to the encoded picture's.
            let sx = f64::from(v.out.0) / f64::from(v.crop[2].max(1));
            let sy = f64::from(v.out.1) / f64::from(v.crop[3].max(1));
            let x0 = ((f64::from(fx) - f64::from(v.crop[0])) * sx).round() as i32;
            let y0 = ((f64::from(fy) - f64::from(v.crop[1])) * sy).round() as i32;
            let x1 = ((f64::from(fx + fw) - f64::from(v.crop[0])) * sx).round() as i32;
            let y1 = ((f64::from(fy + fh) - f64::from(v.crop[1])) * sy).round() as i32;
            let r = [x0.max(0), y0.max(0), x1.min(ow), y1.min(oh)];
            if r[2] - r[0] >= 16 && r[3] - r[1] >= 16 {
                rois.push(roi(r, -q.boost));
            }
        }
        if rois.is_empty() {
            return;
        }
        let size = rois.len() * size_of::<ff::AVRegionOfInterest>();
        let sd = unsafe {
            ff::av_frame_new_side_data(
                f,
                ff::AVFrameSideDataType::AV_FRAME_DATA_REGIONS_OF_INTEREST,
                size as _,
            )
        };
        if !sd.is_null() {
            unsafe { ptr::copy_nonoverlapping(rois.as_ptr().cast::<u8>(), (*sd).data, size) };
        }
    }

    /// Point an AVFrame at the captured pixels, without copying them.
    /// The view for a frame of this size: the one set, within the frame, or all of it.
    fn view_for(&self, w: u32, h: u32) -> View {
        match self.view {
            Some(v) => {
                let x = v.crop[0].min(w.saturating_sub(2)) & !1;
                let y = v.crop[1].min(h.saturating_sub(2)) & !1;
                let cw = v.crop[2].clamp(2, w - x) & !1;
                let ch = v.crop[3].clamp(2, h - y) & !1;
                View {
                    crop: [x, y, cw, ch],
                    out: (v.out.0.max(64) & !1, v.out.1.max(64) & !1),
                }
            }
            None => View {
                crop: [0, 0, w, h],
                out: (w, h),
            },
        }
    }

    unsafe fn fill(&self, p: &Pipeline, f: &mut ff::AVFrame, frame: &Frame) -> Result<()> {
        f.width = frame.width as i32;
        f.height = frame.height as i32;
        // The viewport: the scaler reads only this part (and scales it to the output size).
        let v = self.view_for(frame.width, frame.height);
        f.crop_left = v.crop[0] as usize;
        f.crop_top = v.crop[1] as usize;
        f.crop_right = (frame.width - v.crop[0] - v.crop[2]) as usize;
        f.crop_bottom = (frame.height - v.crop[1] - v.crop[3]) as usize;
        // Encode time, not capture time: a refinement encodes the same capture again.
        f.pts = crate::clock::now_us() as i64;
        match frame.pixels {
            Pixels::Dmabuf {
                fd,
                fourcc,
                modifier,
                offset,
                stride,
                size,
            } => unsafe {
                let mut desc: Box<ff::AVDRMFrameDescriptor> = Box::new(std::mem::zeroed());
                desc.nb_objects = 1;
                desc.objects[0].fd = fd;
                desc.objects[0].size = size;
                desc.objects[0].format_modifier = modifier;
                desc.nb_layers = 1;
                desc.layers[0].format = fourcc;
                desc.layers[0].nb_planes = 1;
                desc.layers[0].planes[0].object_index = 0;
                desc.layers[0].planes[0].offset = offset as isize as _;
                desc.layers[0].planes[0].pitch = stride as isize as _;
                let raw = Box::into_raw(desc);
                f.format = ff::AVPixelFormat::AV_PIX_FMT_DRM_PRIME as i32;
                f.data[0] = raw.cast();
                // The buffer owns the descriptor (not the fd: capture.rs does).
                f.buf[0] = ff::av_buffer_create(
                    raw.cast(),
                    size_of::<ff::AVDRMFrameDescriptor>(),
                    Some(free_descriptor),
                    null_mut(),
                    0,
                );
                f.hw_frames_ctx = ff::av_buffer_ref(p.drm_frames);
                Ok(())
            },
            Pixels::Shm {
                data,
                fourcc,
                stride,
            } => unsafe {
                // The frame borrows the mapping; buffersrc copies it (hwupload) before
                // add_frame returns.
                f.format = pix_fmt(fourcc)? as i32;
                f.data[0] = data.as_ptr().cast_mut();
                f.linesize[0] = stride as i32;
                f.buf[0] = ff::av_buffer_create(
                    data.as_ptr().cast_mut(),
                    data.len(),
                    Some(free_nothing),
                    null_mut(),
                    0,
                );
                Ok(())
            },
        }
    }
}

unsafe extern "C" fn free_descriptor(_: *mut std::ffi::c_void, data: *mut u8) {
    drop(unsafe { Box::from_raw(data.cast::<ff::AVDRMFrameDescriptor>()) });
}

unsafe extern "C" fn free_nothing(_: *mut std::ffi::c_void, _: *mut u8) {}
