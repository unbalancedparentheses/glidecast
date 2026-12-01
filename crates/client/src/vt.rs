//! VideoToolbox, driven directly (macOS): the decoder behind `decode::Decoder` on the Mac.
//!
//! Why not ffmpeg's VideoToolbox hwaccel: it costs ~2.3 ms more per frame at typing pace
//! (docs/benchmark.md), opens the session without the real-time hint, and hands back a
//! CVPixelBuffer that the old path mapped and uploaded. Here
//! the session is ours: `RealTime` on, frames decoded synchronously the moment they arrive,
//! output into IOSurface-backed, Metal-compatible NV12 pixel buffers that the renderer samples
//! in place (render.rs: each plane of the IOSurface becomes a Metal texture). No map, no
//! upload, no copy.
//!
//! The stream is Annex B (start codes, parameter sets in band before each keyframe);
//! VideoToolbox wants a format description made from the parameter sets and the rest as
//! length-prefixed NAL units, which is all this module converts.

use std::ffi::c_void;
use std::ptr::{NonNull, null, null_mut};

use glidecast_proto::wire::codec;
use objc2_core_foundation::{
    CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType, kCFAllocatorNull,
};
use objc2_core_media::{
    CMBlockBuffer, CMFormatDescription, CMSampleBuffer, CMTime,
    CMVideoFormatDescriptionCreateFromH264ParameterSets,
    CMVideoFormatDescriptionCreateFromHEVCParameterSets,
};
use objc2_core_video::{
    CVImageBuffer, CVPixelBuffer, CVPixelBufferGetHeight, CVPixelBufferGetIOSurface,
    CVPixelBufferGetWidth, kCVPixelBufferIOSurfacePropertiesKey,
    kCVPixelBufferMetalCompatibilityKey, kCVPixelBufferPixelFormatTypeKey,
    kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
};
use objc2_io_surface::IOSurfaceRef;
use objc2_video_toolbox::{
    VTDecodeFrameFlags, VTDecodeInfoFlags, VTDecompressionOutputCallbackRecord,
    VTDecompressionSession, VTSessionSetProperty, kVTDecompressionPropertyKey_RealTime,
    kVTVideoDecoderSpecification_EnableHardwareAcceleratedVideoDecoder,
};

/// A decoded picture: an NV12 (full range) pixel buffer backed by an IOSurface.
pub struct Surface {
    buffer: CFRetained<CVPixelBuffer>,
}

// A CVPixelBuffer is reference counted and immutable once decoded; any thread may hold it.
unsafe impl Send for Surface {}
unsafe impl Sync for Surface {}

impl Surface {
    pub fn width(&self) -> u32 {
        CVPixelBufferGetWidth(&self.buffer) as u32
    }

    pub fn height(&self) -> u32 {
        CVPixelBufferGetHeight(&self.buffer) as u32
    }

    /// The IOSurface the planes live in.
    pub fn io_surface(&self) -> Option<CFRetained<IOSurfaceRef>> {
        CVPixelBufferGetIOSurface(Some(&self.buffer))
    }

    /// Another reference to the same picture (to keep it alive while the GPU reads it).
    pub fn retain(&self) -> Surface {
        Surface {
            buffer: self.buffer.clone(),
        }
    }
}

pub struct Decoder {
    codec: u8,
    /// The parameter sets the session was made for, as they came (without start codes).
    params: Vec<Vec<u8>>,
    format: Option<CFRetained<CMFormatDescription>>,
    session: Option<CFRetained<VTDecompressionSession>>,
}

// The session is used from one thread at a time (the decode thread).
unsafe impl Send for Decoder {}

impl Drop for Decoder {
    fn drop(&mut self) {
        if let Some(s) = self.session.take() {
            unsafe { s.invalidate() };
        }
    }
}

/// The NAL units of an Annex B access unit, without their start codes.
fn nal_units(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = vec![];
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut out = Vec::with_capacity(starts.len());
    for (k, &s) in starts.iter().enumerate() {
        let mut end = starts.get(k + 1).map_or(data.len(), |&n| n - 3);
        // A four-byte start code's leading zero (and any trailing zero bytes) belong to no one.
        while end > s && data[end - 1] == 0 && k + 1 < starts.len() {
            end -= 1;
        }
        if end > s {
            out.push(&data[s..end]);
        }
    }
    out
}

/// Parameter set, access unit delimiter, or a unit the picture needs.
enum Kind {
    Param,
    Skip,
    Picture,
}

fn kind(codec_: u8, nal: &[u8]) -> Kind {
    if codec_ == codec::HEVC {
        match (nal[0] >> 1) & 0x3f {
            32..=34 => Kind::Param, // VPS, SPS, PPS
            35 => Kind::Skip,       // access unit delimiter
            _ => Kind::Picture,
        }
    } else {
        match nal[0] & 0x1f {
            7 | 8 => Kind::Param, // SPS, PPS
            9 => Kind::Skip,
            _ => Kind::Picture,
        }
    }
}

/// VideoToolbox's output: the picture into the slot the caller passed along with the frame.
unsafe extern "C-unwind" fn output(
    _: *mut c_void,
    frame_ref: *mut c_void,
    status: i32,
    _: VTDecodeInfoFlags,
    image: *mut CVImageBuffer,
    _: CMTime,
    _: CMTime,
) {
    let slot = unsafe { &mut *(frame_ref as *mut Result<Option<Surface>, i32>) };
    *slot = match NonNull::new(image) {
        Some(img) if status == 0 => Ok(Some(Surface {
            buffer: unsafe { CFRetained::retain(img) },
        })),
        _ if status != 0 => Err(status),
        _ => Ok(None),
    };
}

impl Decoder {
    pub fn new(codec_: u8) -> Result<Decoder, String> {
        if codec_ != codec::HEVC && codec_ != codec::H264 {
            return Err(format!("no decoder for codec {codec_}"));
        }
        Ok(Decoder {
            codec: codec_,
            params: vec![],
            format: None,
            session: None,
        })
    }

    /// A new format description and session for these parameter sets.
    fn configure(&mut self, params: Vec<Vec<u8>>) -> Result<(), String> {
        let ptrs: Vec<NonNull<u8>> = params
            .iter()
            .map(|p| NonNull::new(p.as_ptr().cast_mut()).unwrap())
            .collect();
        let sizes: Vec<usize> = params.iter().map(Vec::len).collect();
        let mut fmt: *const CMFormatDescription = null();
        let e = unsafe {
            let (p, s, out) = (
                NonNull::new(ptrs.as_ptr().cast_mut()).unwrap(),
                NonNull::new(sizes.as_ptr().cast_mut()).unwrap(),
                NonNull::from(&mut fmt),
            );
            if self.codec == codec::HEVC {
                CMVideoFormatDescriptionCreateFromHEVCParameterSets(
                    None,
                    params.len(),
                    p,
                    s,
                    4,
                    None,
                    out,
                )
            } else {
                CMVideoFormatDescriptionCreateFromH264ParameterSets(
                    None,
                    params.len(),
                    p,
                    s,
                    4,
                    out,
                )
            }
        };
        if e != 0 || fmt.is_null() {
            return Err(format!("VideoToolbox: bad parameter sets ({e})"));
        }
        let fmt = unsafe { CFRetained::from_raw(NonNull::new(fmt.cast_mut()).unwrap()) };

        // The format can change in place (a new size) when the session says it copes.
        if let Some(s) = &self.session {
            if unsafe { s.can_accept_format_description(&fmt) } {
                self.format = Some(fmt);
                self.params = params;
                return Ok(());
            }
            unsafe { s.invalidate() };
            self.session = None;
        }

        let yes: &CFType = CFBoolean::new(true);
        let spec = CFDictionary::<CFString, CFType>::from_slices(
            &[unsafe { kVTVideoDecoderSpecification_EnableHardwareAcceleratedVideoDecoder }],
            &[yes],
        );
        let pixel_format = CFNumber::new_i32(kCVPixelFormatType_420YpCbCr8BiPlanarFullRange as i32);
        let empty = CFDictionary::<CFString, CFType>::from_slices(&[], &[]);
        let keys = unsafe {
            [
                kCVPixelBufferPixelFormatTypeKey,
                kCVPixelBufferMetalCompatibilityKey,
                kCVPixelBufferIOSurfacePropertiesKey,
            ]
        };
        let attrs =
            CFDictionary::<CFString, CFType>::from_slices(&keys, &[&pixel_format, yes, &empty]);
        let callback = VTDecompressionOutputCallbackRecord {
            decompressionOutputCallback: Some(output),
            decompressionOutputRefCon: null_mut(),
        };
        let mut session: *mut VTDecompressionSession = null_mut();
        let e = unsafe {
            VTDecompressionSession::create(
                None,
                &fmt,
                Some(spec.as_opaque()),
                Some(attrs.as_opaque()),
                &callback,
                NonNull::from(&mut session),
            )
        };
        if e != 0 || session.is_null() {
            return Err(format!("VideoToolbox: no decompression session ({e})"));
        }
        let session = unsafe { CFRetained::from_raw(NonNull::new(session).unwrap()) };
        // Decode each frame as soon as it comes, at full speed: not paced for playback.
        // (Measured: it does not shorten the decoder's wake-up for a frame after a pause,
        // docs/benchmark.md; it keeps it from being deprioritized under load.)
        let e = unsafe {
            VTSessionSetProperty(&session, kVTDecompressionPropertyKey_RealTime, Some(yes))
        };
        if e != 0 {
            eprintln!("glidecast: VideoToolbox would not decode in real time ({e})");
        }
        self.session = Some(session);
        self.format = Some(fmt);
        self.params = params;
        Ok(())
    }

    /// Decode one access unit; the picture it gave, if any.
    pub fn decode(&mut self, data: &[u8]) -> Result<Option<Surface>, String> {
        let nals = nal_units(data);
        let mut params = vec![];
        // Length-prefixed (four bytes, big endian), as the format description says.
        let mut avcc = Vec::with_capacity(data.len() + 16);
        for n in &nals {
            match kind(self.codec, n) {
                Kind::Param => params.push(n.to_vec()),
                Kind::Skip => {}
                Kind::Picture => {
                    avcc.extend_from_slice(&(n.len() as u32).to_be_bytes());
                    avcc.extend_from_slice(n);
                }
            }
        }
        if !params.is_empty() && (params != self.params || self.session.is_none()) {
            self.configure(params)?;
        }
        let (Some(session), Some(fmt)) = (&self.session, &self.format) else {
            return Err("VideoToolbox: a frame before any parameter sets".into());
        };
        if avcc.is_empty() {
            return Ok(None);
        }
        unsafe {
            // The block points at `avcc` (kCFAllocatorNull: not ours to free); decoding is
            // synchronous, so it outlives every use.
            let mut block: *mut CMBlockBuffer = null_mut();
            let e = CMBlockBuffer::create_with_memory_block(
                None,
                avcc.as_mut_ptr().cast(),
                avcc.len(),
                kCFAllocatorNull,
                null(),
                0,
                avcc.len(),
                0,
                NonNull::from(&mut block),
            );
            if e != 0 || block.is_null() {
                return Err(format!("VideoToolbox: block buffer ({e})"));
            }
            let block = CFRetained::from_raw(NonNull::new(block).unwrap());
            let mut sample: *mut CMSampleBuffer = null_mut();
            let size = avcc.len();
            let e = CMSampleBuffer::create_ready(
                None,
                Some(&block),
                Some(fmt),
                1,
                0,
                null(),
                1,
                &size,
                NonNull::from(&mut sample),
            );
            if e != 0 || sample.is_null() {
                return Err(format!("VideoToolbox: sample buffer ({e})"));
            }
            let sample = CFRetained::from_raw(NonNull::new(sample).unwrap());
            let mut out: Result<Option<Surface>, i32> = Ok(None);
            // No flags: synchronous (the output comes before this returns), and not the
            // 1x-real-time hint, which lets the decoder slow down to playback speed.
            let e = session.decode_frame(
                &sample,
                VTDecodeFrameFlags(0),
                (&mut out as *mut Result<Option<Surface>, i32>).cast(),
                null_mut(),
            );
            if e != 0 {
                // A session the system took away (sleep, another app): a new one next time.
                if e == -12903 {
                    self.session = None;
                    self.params.clear();
                }
                return Err(format!("VideoToolbox: decode ({e})"));
            }
            out.map_err(|e| format!("VideoToolbox: decoded frame ({e})"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_annex_b() {
        let au = [
            0, 0, 0, 1, 0x40, 1, 2, // VPS
            0, 0, 1, 0x42, 3, // SPS
            0, 0, 0, 1, 0x26, 1, 0, 0, 3, 0, // IDR slice (an emulation-prevented 00 00 03)
        ];
        let n = nal_units(&au);
        assert_eq!(
            n,
            vec![&[0x40, 1, 2][..], &[0x42, 3], &[0x26, 1, 0, 0, 3, 0]]
        );
        assert!(matches!(kind(codec::HEVC, n[0]), Kind::Param));
        assert!(matches!(kind(codec::HEVC, n[2]), Kind::Picture));
    }
}
