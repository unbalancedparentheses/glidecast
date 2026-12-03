//! Video decoding: HEVC / H.264 on the platform's hardware decoder, behind one interface
//! ([`Decoder`] in, [`Picture`] out) with an implementation per OS:
//!
//! - macOS: VideoToolbox driven directly (vt.rs), real time, into IOSurfaces that the
//!   renderer samples as Metal textures: zero copy. `GLIDECAST_FFMPEG_DECODE=1` falls back to
//!   the ffmpeg path below.
//! - Linux, Windows (and the fallback): ffmpeg, on VAAPI / D3D11VA (software if there is
//!   none). The picture is NV12 in memory, mapped from the hardware frame where the platform
//!   allows, which the renderer uploads. A dmabuf imported as a Vulkan image would go behind
//!   this same interface.
//!
//! Either way the renderer converts NV12 to RGB on the GPU. Low latency: no frame threading
//! (it holds frames back), `LOW_DELAY`, and the server sends no B-frames, so every packet in
//! gives a picture out at once.

use std::ffi::CStr;
use std::ptr::null_mut;

use ffmpeg_sys_next as ff;
use glidecast_proto::wire::codec;

/// One decoded picture.
pub enum Picture {
    /// NV12 planes in memory (ffmpeg).
    Memory(Nv12),
    /// An IOSurface-backed NV12 pixel buffer (VideoToolbox), full range BT.709.
    #[cfg(target_os = "macos")]
    Surface(crate::vt::Surface),
}

impl Picture {
    /// Its size in pixels.
    pub fn size(&self) -> (u32, u32) {
        match self {
            Picture::Memory(p) => (p.width, p.height),
            #[cfg(target_os = "macos")]
            Picture::Surface(s) => (s.width(), s.height()),
        }
    }
}

/// The platform's decoder.
pub enum Decoder {
    Ffmpeg(Ffmpeg),
    #[cfg(target_os = "macos")]
    VideoToolbox(crate::vt::Decoder),
}

impl Decoder {
    pub fn new(codec_: u8) -> Result<Decoder, String> {
        #[cfg(target_os = "macos")]
        if std::env::var_os("GLIDECAST_FFMPEG_DECODE").is_none()
            && std::env::var_os("GLIDECAST_SOFTWARE_DECODE").is_none()
        {
            // AV1 (asked for with the server's --codec av1) goes through ffmpeg (its
            // VideoToolbox hwaccel): vt.rs speaks HEVC and H.264.
            if codec_ != codec::AV1 {
                return crate::vt::Decoder::new(codec_).map(Decoder::VideoToolbox);
            }
        }
        Ffmpeg::new(codec_).map(Decoder::Ffmpeg)
    }

    pub fn hardware(&self) -> bool {
        match self {
            Decoder::Ffmpeg(d) => d.hardware(),
            #[cfg(target_os = "macos")]
            Decoder::VideoToolbox(_) => true,
        }
    }

    /// Decode one access unit (Annex B); the picture it gave, if any.
    pub fn decode(&mut self, data: &[u8]) -> Result<Option<Picture>, String> {
        match self {
            Decoder::Ffmpeg(d) => Ok(d.decode(data)?.map(Picture::Memory)),
            #[cfg(target_os = "macos")]
            Decoder::VideoToolbox(d) => Ok(d.decode(data)?.map(Picture::Surface)),
        }
    }
}

/// `--decode-bench FILE`: the frames a `GLIDECAST_RECORD` run saved, decoded by each of this
/// platform's decoders, one every `gap` (typing pace: the decoder idles between frames, as it
/// does in use), timed to a picture ready for the renderer.
pub fn bench(path: &str, gap: std::time::Duration) -> Result<(), String> {
    let data = std::fs::read(path).map_err(|e| format!("{path}: {e}"))?;
    let (&codec_, mut rest) = data.split_first().ok_or("empty recording")?;
    let mut frames = vec![];
    while rest.len() >= 4 {
        let n = u32::from_le_bytes(rest[..4].try_into().unwrap()) as usize;
        let f = rest.get(4..4 + n).ok_or("truncated recording")?;
        frames.push(f);
        rest = &rest[4 + n..];
    }
    let mut kinds = vec![("ffmpeg", false)];
    if cfg!(target_os = "macos") {
        kinds.insert(0, ("videotoolbox", true));
    }
    for (name, native) in kinds {
        let mut dec = if native {
            #[cfg(target_os = "macos")]
            {
                Decoder::VideoToolbox(crate::vt::Decoder::new(codec_)?)
            }
            #[cfg(not(target_os = "macos"))]
            unreachable!()
        } else {
            Decoder::Ffmpeg(Ffmpeg::new(codec_)?)
        };
        let mut ms = vec![];
        for (i, f) in frames.iter().enumerate() {
            std::thread::sleep(gap);
            let t = std::time::Instant::now();
            let p = dec.decode(f)?;
            // The first few: the session warming up.
            if p.is_some() && i >= 3 {
                ms.push(t.elapsed().as_secs_f64() * 1000.0);
            }
        }
        ms.sort_by(f64::total_cmp);
        let q = |x: f64| ms.get(((ms.len().max(1) - 1) as f64 * x) as usize).copied();
        println!(
            "decode {name}: {} frames, {} ms apart: p50 {:.2} ms, p95 {:.2} ms, max {:.2} ms",
            ms.len(),
            gap.as_millis(),
            q(0.5).unwrap_or(f64::NAN),
            q(0.95).unwrap_or(f64::NAN),
            q(1.0).unwrap_or(f64::NAN),
        );
    }
    Ok(())
}

/// One decoded picture in memory, NV12 layout.
pub struct Nv12 {
    pub width: u32,
    pub height: u32,
    /// Luma: pointer, bytes per row.
    y: (*const u8, usize),
    /// Chroma, Cb Cr interleaved, half size each way.
    uv: (*const u8, usize),
    /// Chroma interleaved here when the decoder gave separate planes.
    _uv_owned: Option<Vec<u8>>,
    pub full_range: bool,
    pub bt601: bool,
    /// Keeps the planes alive.
    frame: *mut ff::AVFrame,
    /// The hardware frame a mapped `frame` reads from.
    hw: *mut ff::AVFrame,
}

// The frames are only read, and freed once, by whoever holds the Picture.
unsafe impl Send for Nv12 {}

impl Drop for Nv12 {
    fn drop(&mut self) {
        unsafe {
            ff::av_frame_free(&mut self.frame);
            ff::av_frame_free(&mut self.hw);
        }
    }
}

impl Nv12 {
    /// The luma plane and its row stride.
    pub fn y(&self) -> (&[u8], usize) {
        let (p, stride) = self.y;
        (
            unsafe { std::slice::from_raw_parts(p, stride * self.height as usize) },
            stride,
        )
    }

    /// The chroma plane and its row stride.
    pub fn uv(&self) -> (&[u8], usize) {
        let (p, stride) = self.uv;
        let rows = self.height.div_ceil(2) as usize;
        (
            unsafe { std::slice::from_raw_parts(p, stride * rows) },
            stride,
        )
    }
}

/// ffmpeg's decoder.
pub struct Ffmpeg {
    ctx: *mut ff::AVCodecContext,
    packet: *mut ff::AVPacket,
    /// The hardware's pixel format, if a hardware device opened.
    hw_format: Option<ff::AVPixelFormat>,
}

unsafe impl Send for Ffmpeg {}

impl Drop for Ffmpeg {
    fn drop(&mut self) {
        unsafe {
            ff::av_packet_free(&mut self.packet);
            ff::avcodec_free_context(&mut self.ctx);
        }
    }
}

fn averr(what: &str, e: i32) -> String {
    let mut buf = [0 as std::ffi::c_char; 256];
    unsafe { ff::av_strerror(e, buf.as_mut_ptr(), buf.len()) };
    let msg = unsafe { CStr::from_ptr(buf.as_ptr()) }.to_string_lossy();
    format!("{what}: {msg}")
}

/// The hardware decoder of this platform, and the pixel format its frames have.
fn platform_hw() -> Option<(ff::AVHWDeviceType, ff::AVPixelFormat)> {
    use ff::AVHWDeviceType::*;
    use ff::AVPixelFormat::*;
    if std::env::var_os("GLIDECAST_SOFTWARE_DECODE").is_some() {
        return None;
    }
    if cfg!(target_os = "macos") {
        Some((AV_HWDEVICE_TYPE_VIDEOTOOLBOX, AV_PIX_FMT_VIDEOTOOLBOX))
    } else if cfg!(windows) {
        Some((AV_HWDEVICE_TYPE_D3D11VA, AV_PIX_FMT_D3D11))
    } else if cfg!(target_os = "linux") {
        Some((AV_HWDEVICE_TYPE_VAAPI, AV_PIX_FMT_VAAPI))
    } else {
        None
    }
}

/// ffmpeg asks which output format it may use: the hardware's when it is on offer.
unsafe extern "C" fn get_format(
    ctx: *mut ff::AVCodecContext,
    formats: *const ff::AVPixelFormat,
) -> ff::AVPixelFormat {
    unsafe {
        let want = (*ctx).opaque as isize as i32;
        let mut p = formats;
        while *p != ff::AVPixelFormat::AV_PIX_FMT_NONE {
            if *p as i32 == want {
                return *p;
            }
            p = p.add(1);
        }
        *formats
    }
}

/// The codecs this build can decode, as [`codec`] bits.
pub fn codecs() -> u8 {
    let mut bits = 0;
    for (id, bit) in [
        (ff::AVCodecID::AV_CODEC_ID_HEVC, codec::HEVC),
        (ff::AVCodecID::AV_CODEC_ID_H264, codec::H264),
        (ff::AVCodecID::AV_CODEC_ID_AV1, codec::AV1),
    ] {
        if !unsafe { ff::avcodec_find_decoder(id) }.is_null() {
            bits |= bit;
        }
    }
    bits
}

impl Ffmpeg {
    pub fn new(codec_: u8) -> Result<Ffmpeg, String> {
        let id = match codec_ {
            codec::HEVC => ff::AVCodecID::AV_CODEC_ID_HEVC,
            codec::H264 => ff::AVCodecID::AV_CODEC_ID_H264,
            codec::AV1 => ff::AVCodecID::AV_CODEC_ID_AV1,
            c => return Err(format!("no decoder for codec {c}")),
        };
        unsafe {
            ff::av_log_set_level(ff::AV_LOG_ERROR);
            let dec = ff::avcodec_find_decoder(id);
            if dec.is_null() {
                return Err(format!("ffmpeg has no {} decoder", codec::name(codec_)));
            }
            let ctx = ff::avcodec_alloc_context3(dec);
            (*ctx).flags |= ff::AV_CODEC_FLAG_LOW_DELAY as i32;
            (*ctx).flags2 |= ff::AV_CODEC_FLAG2_FAST;
            (*ctx).thread_count = 1;
            let mut hw_format = None;
            if let Some((ty, fmt)) = platform_hw() {
                let mut dev = null_mut();
                if ff::av_hwdevice_ctx_create(&mut dev, ty, std::ptr::null(), null_mut(), 0) >= 0 {
                    (*ctx).hw_device_ctx = dev;
                    (*ctx).opaque = fmt as i32 as isize as *mut _;
                    (*ctx).get_format = Some(get_format);
                    hw_format = Some(fmt);
                } else {
                    eprintln!("glidecast: no hardware decoder; decoding in software");
                }
            }
            if hw_format.is_none() {
                // Slices in parallel add no delay; frames in parallel would.
                (*ctx).thread_count = 0;
                (*ctx).thread_type = ff::FF_THREAD_SLICE;
            }
            let e = ff::avcodec_open2(ctx, dec, null_mut());
            if e < 0 {
                let mut ctx = ctx;
                ff::avcodec_free_context(&mut ctx);
                return Err(averr("open the decoder", e));
            }
            Ok(Ffmpeg {
                ctx,
                packet: ff::av_packet_alloc(),
                hw_format,
            })
        }
    }

    pub fn hardware(&self) -> bool {
        self.hw_format.is_some()
    }

    /// Decode one access unit; the picture it gave, if any.
    pub fn decode(&mut self, data: &[u8]) -> Result<Option<Nv12>, String> {
        unsafe {
            // ffmpeg reads up to 64 bytes past the end: its own padded copy.
            let e = ff::av_new_packet(self.packet, data.len() as i32);
            if e < 0 {
                return Err(averr("packet", e));
            }
            std::ptr::copy_nonoverlapping(data.as_ptr(), (*self.packet).data, data.len());
            let e = ff::avcodec_send_packet(self.ctx, self.packet);
            ff::av_packet_unref(self.packet);
            if e < 0 && e != ff::AVERROR(ff::EAGAIN) {
                return Err(averr("decode", e));
            }
            let sent = std::time::Instant::now();
            let mut last = None;
            loop {
                let mut frame = ff::av_frame_alloc();
                let e = ff::avcodec_receive_frame(self.ctx, frame);
                if e < 0 {
                    ff::av_frame_free(&mut frame);
                    if e == ff::AVERROR(ff::EAGAIN) || e == ff::AVERROR_EOF {
                        break;
                    }
                    return Err(averr("decoded frame", e));
                }
                let got = sent.elapsed();
                // Only the newest picture matters.
                last = Some(self.picture(frame)?);
                if std::env::var_os("GLIDECAST_DECODE_DEBUG").is_some() {
                    eprintln!(
                        "decode: frame after {:.2} ms, mapped after {:.2} ms",
                        got.as_secs_f64() * 1000.0,
                        sent.elapsed().as_secs_f64() * 1000.0
                    );
                }
            }
            if last.is_none() && std::env::var_os("GLIDECAST_DECODE_DEBUG").is_some() {
                eprintln!("decode: packet gave no frame");
            }
            Ok(last)
        }
    }

    /// A decoded frame as NV12 in memory: mapped (or copied) from the hardware, chroma
    /// interleaved if the decoder gave three planes.
    unsafe fn picture(&self, frame: *mut ff::AVFrame) -> Result<Nv12, String> {
        unsafe {
            let full_range = (*frame).color_range == ff::AVColorRange::AVCOL_RANGE_JPEG;
            let bt601 = matches!(
                (*frame).colorspace,
                ff::AVColorSpace::AVCOL_SPC_BT470BG | ff::AVColorSpace::AVCOL_SPC_SMPTE170M
            );
            let (mut sw, mut hw) = (frame, null_mut());
            if Some((*frame).format) == self.hw_format.map(|f| f as i32) {
                hw = frame;
                sw = ff::av_frame_alloc();
                (*sw).format = ff::AVPixelFormat::AV_PIX_FMT_NV12 as i32;
                if ff::av_hwframe_map(sw, hw, ff::AV_HWFRAME_MAP_READ as i32) < 0 {
                    ff::av_frame_unref(sw);
                    let e = ff::av_hwframe_transfer_data(sw, hw, 0);
                    if e < 0 {
                        ff::av_frame_free(&mut sw);
                        ff::av_frame_free(&mut hw);
                        return Err(averr("from the GPU", e));
                    }
                    ff::av_frame_free(&mut hw);
                }
            }
            let f = &*sw;
            let (w, h) = (f.width as u32, f.height as u32);
            let y = (f.data[0] as *const u8, f.linesize[0] as usize);
            let (uv, owned) = if f.format == ff::AVPixelFormat::AV_PIX_FMT_NV12 as i32 {
                ((f.data[1] as *const u8, f.linesize[1] as usize), None)
            } else if f.format == ff::AVPixelFormat::AV_PIX_FMT_YUV420P as i32
                || f.format == ff::AVPixelFormat::AV_PIX_FMT_YUVJ420P as i32
            {
                let (cw, ch) = (w.div_ceil(2) as usize, h.div_ceil(2) as usize);
                let mut v = vec![0u8; cw * 2 * ch];
                for row in 0..ch {
                    let u = f.data[1].add(row * f.linesize[1] as usize);
                    let vv = f.data[2].add(row * f.linesize[2] as usize);
                    for x in 0..cw {
                        v[row * cw * 2 + x * 2] = *u.add(x);
                        v[row * cw * 2 + x * 2 + 1] = *vv.add(x);
                    }
                }
                ((v.as_ptr(), cw * 2), Some(v))
            } else {
                let fmt = f.format;
                ff::av_frame_free(&mut sw);
                ff::av_frame_free(&mut hw);
                return Err(format!("unexpected decoded format {fmt}"));
            };
            Ok(Nv12 {
                width: w,
                height: h,
                y,
                uv,
                _uv_owned: owned,
                full_range,
                bt601,
                frame: sw,
                hw,
            })
        }
    }
}
