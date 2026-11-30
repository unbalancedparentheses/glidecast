//! The pixels: a framebuffer kept on the VNC reader thread (CopyRect and partial updates need
//! the whole picture), and ZRLE decoding into it.
//!
//! ZRLE (RFC 6143 7.7.6): one zlib stream for the whole connection; each rectangle is 64x64
//! tiles of 3-byte pixels (B, G, R with our pixel format), raw, solid, packed-palette or
//! run-length. A 5120x1440 frame is ~4 MB this way instead of raw's ~30 MB, which matters off
//! the home network.

use flate2::{Decompress, FlushDecompress, Status};

use crate::rfb::{Error, Result, err};

/// A changed area, in desktop pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Area {
    pub x: usize,
    pub y: usize,
    pub w: usize,
    pub h: usize,
}

/// 32-bit BGRA pixels (little-endian 0xAARRGGBB), the texture's format byte for byte.
pub struct Framebuffer {
    pub width: usize,
    pub height: usize,
    pub px: Vec<u32>,
}

/// Opaque: the server leaves the fourth byte as padding, the picture must not be see-through.
const OPAQUE: u32 = 0xFF00_0000;

impl Framebuffer {
    /// Black, until the first frame lands.
    pub fn new(width: usize, height: usize) -> Self {
        Framebuffer {
            width,
            height,
            px: vec![OPAQUE; width * height],
        }
    }

    /// The server's rectangle, refused if it reaches outside: a bad one must not panic us.
    pub fn check(&self, a: Area) -> Result<()> {
        if a.x + a.w <= self.width && a.y + a.h <= self.height {
            Ok(())
        } else {
            Err(err(format!(
                "rectangle {a:?} outside the {}x{} desktop",
                self.width, self.height
            )))
        }
    }

    fn row(&mut self, x: usize, y: usize, w: usize) -> &mut [u32] {
        let i = y * self.width + x;
        &mut self.px[i..i + w]
    }

    /// Raw encoding: `data` is w*h little-endian 4-byte pixels.
    pub fn put_raw(&mut self, a: Area, data: &[u8]) {
        for (r, src) in data.chunks_exact(a.w * 4).take(a.h).enumerate() {
            let dst = self.row(a.x, a.y + r, a.w);
            for (d, s) in dst.iter_mut().zip(src.as_chunks::<4>().0) {
                *d = u32::from_le_bytes(*s) | OPAQUE;
            }
        }
    }

    /// CopyRect: `a` gets what was at (sx, sy). Source and destination may overlap.
    pub fn copy(&mut self, a: Area, sx: usize, sy: usize) {
        let w = self.width;
        // Rows in the order that never reads a row already overwritten.
        let rows: Box<dyn Iterator<Item = usize>> = if sy < a.y {
            Box::new((0..a.h).rev())
        } else {
            Box::new(0..a.h)
        };
        for r in rows {
            let from = (sy + r) * w + sx;
            self.px.copy_within(from..from + a.w, (a.y + r) * w + a.x);
        }
    }

    /// `a`'s pixels as bytes, rows packed: what the texture upload takes.
    pub fn extract(&self, a: Area) -> Vec<u8> {
        let mut out = Vec::with_capacity(a.w * a.h * 4);
        for r in 0..a.h {
            let i = (a.y + r) * self.width + a.x;
            for p in &self.px[i..i + a.w] {
                out.extend_from_slice(&p.to_le_bytes());
            }
        }
        out
    }
}

/// The connection's zlib stream, and the buffer it inflates into.
pub struct Zrle {
    z: Decompress,
    out: Vec<u8>,
}

impl Default for Zrle {
    fn default() -> Self {
        Zrle {
            z: Decompress::new(true),
            out: Vec::with_capacity(1 << 20),
        }
    }
}

impl Zrle {
    /// One rectangle: inflate its bytes (continuing the stream), then paint its tiles.
    pub fn decode(&mut self, data: &[u8], a: Area, fb: &mut Framebuffer) -> Result<()> {
        fb.check(a)?;
        self.inflate(data)?;
        paint(&self.out, a, fb)
    }

    fn inflate(&mut self, data: &[u8]) -> Result<()> {
        self.out.clear();
        let start = self.z.total_in();
        loop {
            if self.out.len() == self.out.capacity() {
                self.out.reserve(self.out.capacity().max(1 << 16));
            }
            let used = (self.z.total_in() - start) as usize;
            let before = self.out.len();
            let status = self
                .z
                .decompress_vec(&data[used..], &mut self.out, FlushDecompress::Sync)
                .map_err(|e| err(format!("zlib: {e}")))?;
            let used = (self.z.total_in() - start) as usize;
            let room_left = self.out.len() < self.out.capacity();
            // Done when all input is in and zlib stopped short of filling the buffer.
            if (used == data.len() && room_left) || status == Status::StreamEnd {
                return Ok(());
            }
            if room_left && self.out.len() == before && status == Status::BufError {
                return Err(err("zlib made no progress"));
            }
        }
    }
}

/// The inflated bytes of one rectangle, read front to back.
struct Reader<'a> {
    b: &'a [u8],
    p: usize,
}

impl Reader<'_> {
    fn short() -> Error {
        err("short ZRLE data")
    }
    fn byte(&mut self) -> Result<usize> {
        let v = *self.b.get(self.p).ok_or_else(Self::short)?;
        self.p += 1;
        Ok(v as usize)
    }
    /// A CPIXEL: three bytes, B G R.
    fn pixel(&mut self) -> Result<u32> {
        let s = self.b.get(self.p..self.p + 3).ok_or_else(Self::short)?;
        self.p += 3;
        Ok(u32::from(s[0]) | u32::from(s[1]) << 8 | u32::from(s[2]) << 16 | OPAQUE)
    }
    /// 1 + the sum of bytes up to and including the first that isn't 255.
    fn run(&mut self) -> Result<usize> {
        let mut n = 1;
        loop {
            let c = self.byte()?;
            n += c;
            if c != 255 {
                return Ok(n);
            }
        }
    }
}

/// Paint inflated ZRLE data for rectangle `a` (already checked to be inside `fb`).
pub fn paint(data: &[u8], a: Area, fb: &mut Framebuffer) -> Result<()> {
    let mut r = Reader { b: data, p: 0 };
    let mut palette = [0u32; 128];
    for ty in (a.y..a.y + a.h).step_by(64) {
        let th = 64.min(a.y + a.h - ty);
        for tx in (a.x..a.x + a.w).step_by(64) {
            let tw = 64.min(a.x + a.w - tx);
            let n = tw * th;
            // Pixel k of the tile, row-major.
            let mut set = |k: usize, v: u32| fb.px[(ty + k / tw) * fb.width + tx + k % tw] = v;
            match r.byte()? {
                0 => {
                    for k in 0..n {
                        set(k, r.pixel()?);
                    }
                }
                1 => {
                    let v = r.pixel()?;
                    (0..n).for_each(|k| set(k, v));
                }
                sub @ 2..=16 => {
                    for p in palette.iter_mut().take(sub) {
                        *p = r.pixel()?;
                    }
                    let bits = match sub {
                        2 => 1,
                        3..=4 => 2,
                        _ => 4,
                    };
                    let mask = (1 << bits) - 1;
                    // Each row starts on a fresh byte.
                    for row in 0..th {
                        let (mut cur, mut left) = (0, 0);
                        for c in 0..tw {
                            if left == 0 {
                                cur = r.byte()?;
                                left = 8;
                            }
                            left -= bits;
                            set(row * tw + c, palette[(cur >> left) & mask]);
                        }
                    }
                }
                128 => {
                    let mut k = 0;
                    while k < n {
                        let v = r.pixel()?;
                        let end = (k + r.run()?).min(n);
                        (k..end).for_each(|i| set(i, v));
                        k = end;
                    }
                }
                sub @ 130..=255 => {
                    for p in palette.iter_mut().take(sub - 128) {
                        *p = r.pixel()?;
                    }
                    let mut k = 0;
                    while k < n {
                        let idx = r.byte()?;
                        let v = palette[idx & 127];
                        let len = if idx & 128 != 0 { r.run()? } else { 1 };
                        let end = (k + len).min(n);
                        (k..end).for_each(|i| set(i, v));
                        k = end;
                    }
                }
                sub => return Err(err(format!("bad ZRLE subencoding {sub}"))),
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{Compression, write::ZlibEncoder};
    use std::io::Write;

    const RED: [u8; 3] = [0, 0, 255]; // B G R
    const BLUE: [u8; 3] = [255, 0, 0];
    const RED_PX: u32 = 0xFFFF_0000;
    const BLUE_PX: u32 = 0xFF00_00FF;

    fn area(x: usize, y: usize, w: usize, h: usize) -> Area {
        Area { x, y, w, h }
    }

    #[test]
    fn solid_tile() {
        let mut fb = Framebuffer::new(4, 4);
        let data = [&[1u8][..], &RED].concat();
        paint(&data, area(1, 1, 2, 2), &mut fb).unwrap();
        assert_eq!(fb.px[5], RED_PX);
        assert_eq!(fb.px[10], RED_PX);
        assert_eq!(fb.px[0], OPAQUE); // untouched: black
    }

    #[test]
    fn raw_tile() {
        let mut fb = Framebuffer::new(2, 1);
        let data = [&[0u8][..], &RED, &BLUE].concat();
        paint(&data, area(0, 0, 2, 1), &mut fb).unwrap();
        assert_eq!(fb.px, [RED_PX, BLUE_PX]);
    }

    #[test]
    fn packed_palette_rows_start_on_a_byte() {
        // Two colours: one bit per pixel. 3 wide: each row's 3 bits sit in its own byte.
        let mut fb = Framebuffer::new(3, 2);
        let data = [&[2u8][..], &RED, &BLUE, &[0b0100_0000, 0b1010_0000]].concat();
        paint(&data, area(0, 0, 3, 2), &mut fb).unwrap();
        assert_eq!(fb.px, [RED_PX, BLUE_PX, RED_PX, BLUE_PX, RED_PX, BLUE_PX]);
    }

    #[test]
    fn plain_rle_with_long_run() {
        // 300 pixels of red in a 20x15 tile: run length 1 + 255 + 44.
        let mut fb = Framebuffer::new(20, 15);
        let data = [&[128u8][..], &RED, &[255, 44]].concat();
        paint(&data, area(0, 0, 20, 15), &mut fb).unwrap();
        assert!(fb.px.iter().all(|&p| p == RED_PX));
    }

    #[test]
    fn palette_rle() {
        // Palette of two; index 0 once, then index 1 (with run bit) for 3 more.
        let mut fb = Framebuffer::new(4, 1);
        let data = [&[130u8][..], &RED, &BLUE, &[0, 128 | 1, 2]].concat();
        paint(&data, area(0, 0, 4, 1), &mut fb).unwrap();
        assert_eq!(fb.px, [RED_PX, BLUE_PX, BLUE_PX, BLUE_PX]);
    }

    #[test]
    fn tiles_are_64_wide() {
        // 70x1: two tiles, 64 then 6 wide, each solid.
        let mut fb = Framebuffer::new(70, 1);
        let data = [&[1u8][..], &RED, &[1], &BLUE].concat();
        paint(&data, area(0, 0, 70, 1), &mut fb).unwrap();
        assert_eq!(fb.px[63], RED_PX);
        assert_eq!(fb.px[64], BLUE_PX);
    }

    #[test]
    fn short_and_bad_data_are_errors() {
        let mut fb = Framebuffer::new(2, 2);
        assert!(paint(&[0, 1, 2], area(0, 0, 2, 2), &mut fb).is_err());
        assert!(paint(&[17], area(0, 0, 2, 2), &mut fb).is_err());
        assert!(fb.check(area(1, 1, 2, 1)).is_err());
    }

    #[test]
    fn one_zlib_stream_across_rectangles() {
        // The server compresses every rectangle into the same stream, sync-flushed between.
        let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
        enc.write_all(&[&[1u8][..], &RED].concat()).unwrap();
        enc.flush().unwrap();
        let first = enc.get_ref().len();
        enc.write_all(&[&[1u8][..], &BLUE].concat()).unwrap();
        enc.flush().unwrap();
        let all = enc.get_ref().clone();

        let mut fb = Framebuffer::new(2, 1);
        let mut z = Zrle::default();
        z.decode(&all[..first], area(0, 0, 1, 1), &mut fb).unwrap();
        z.decode(&all[first..], area(1, 0, 1, 1), &mut fb).unwrap();
        assert_eq!(fb.px, [RED_PX, BLUE_PX]);
    }

    #[test]
    fn big_rectangle_grows_the_buffer() {
        // 512x512 raw tiles inflate to ~786 KB: more than one reserve step.
        let (w, h) = (512, 512);
        let mut plain = Vec::new();
        for _ in 0..(w / 64) * (h / 64) {
            plain.extend([0u8]); // a raw tile
            for i in 0..64 * 64 {
                plain.extend_from_slice(&[i as u8, (i >> 8) as u8, 7]);
            }
        }
        let mut enc = ZlibEncoder::new(Vec::new(), Compression::fast());
        enc.write_all(&plain).unwrap();
        enc.flush().unwrap();
        let mut fb = Framebuffer::new(w, h);
        let mut z = Zrle {
            z: Decompress::new(true),
            out: Vec::with_capacity(1024),
        };
        z.decode(enc.get_ref(), area(0, 0, w, h), &mut fb).unwrap();
        assert_eq!(fb.px[1], 0xFF07_0001);
    }

    #[test]
    fn copy_rect_overlapping() {
        let mut fb = Framebuffer::new(3, 3);
        for (i, p) in fb.px.iter_mut().enumerate() {
            *p = i as u32;
        }
        // Scroll the top two rows down by one.
        fb.copy(area(0, 1, 3, 2), 0, 0);
        assert_eq!(fb.px, [0, 1, 2, 0, 1, 2, 3, 4, 5]);
        assert_eq!(fb.extract(area(1, 2, 2, 1)), [4, 0, 0, 0, 5, 0, 0, 0]);
    }

    #[test]
    fn raw_is_made_opaque() {
        let mut fb = Framebuffer::new(1, 1);
        fb.put_raw(area(0, 0, 1, 1), &[1, 2, 3, 0]);
        assert_eq!(fb.px[0], 0xFF03_0201);
    }
}
