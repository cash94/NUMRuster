//! The GD ABI handles JPEG/PNG compression only. Layout and effects live in Rust.
use super::Image;
use anyhow::{Context, Result, ensure};
use std::ffi::{c_int, c_void};

type Handle = *mut c_void;

#[cfg_attr(
    target_os = "linux",
    link(name = "libgd.so.3", kind = "dylib", modifiers = "+verbatim")
)]
#[cfg_attr(not(target_os = "linux"), link(name = "gd"))]
unsafe extern "C" {
    fn gdImageCreateFromPngPtr(size: c_int, data: *mut c_void) -> Handle;
    fn gdImageCreateFromJpegPtr(size: c_int, data: *mut c_void) -> Handle;
    fn gdImageCreateTrueColor(width: c_int, height: c_int) -> Handle;
    fn gdImageDestroy(image: Handle);
    fn gdImageGetClip(
        image: Handle,
        x1: *mut c_int,
        y1: *mut c_int,
        x2: *mut c_int,
        y2: *mut c_int,
    );
    fn gdImageGetTrueColorPixel(image: Handle, x: c_int, y: c_int) -> c_int;
    fn gdImageSetPixel(image: Handle, x: c_int, y: c_int, color: c_int);
    fn gdImagePngPtr(image: Handle, size: *mut c_int) -> *mut u8;
    #[cfg(test)]
    fn gdImageJpegPtr(image: Handle, size: *mut c_int, quality: c_int) -> *mut u8;
    fn gdFree(data: *mut c_void);
}

struct Gd(Handle);
impl Drop for Gd {
    fn drop(&mut self) {
        // SAFETY: each Gd owns exactly one non-null image allocated by GD.
        unsafe {
            gdImageDestroy(self.0);
        }
    }
}

const PNG: &[u8] = b"\x89PNG\r\n\x1a\n";

fn jpeg_dimensions(data: &[u8]) -> Option<(u32, u32)> {
    let mut rest = data.strip_prefix(&[0xff, 0xd8])?;
    while rest.starts_with(&[0xff]) {
        while rest.first() == Some(&0xff) {
            rest = &rest[1..];
        }
        let marker = *rest.first()?;
        let size = u16::from_be_bytes(rest.get(1..3)?.try_into().ok()?) as usize;
        if size < 2 || matches!(marker, 0xda | 0xd9) {
            return None;
        }
        let segment = rest.get(1..=size)?;
        if matches!(marker, 0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf) {
            let h = u16::from_be_bytes(segment.get(3..5)?.try_into().ok()?);
            let w = u16::from_be_bytes(segment.get(5..7)?.try_into().ok()?);
            return Some((w.into(), h.into()));
        }
        rest = rest.get(size + 1..)?;
    }
    None
}

impl Image {
    pub(super) fn decode(mut data: Vec<u8>) -> Result<Self> {
        let png = data.starts_with(PNG);
        let (w, h) = if png {
            ensure!(
                data.len() >= 24 && &data[12..16] == b"IHDR",
                "incomplete PNG"
            );
            (
                u32::from_be_bytes(data[16..20].try_into()?),
                u32::from_be_bytes(data[20..24].try_into()?),
            )
        } else {
            jpeg_dimensions(&data).context("unsupported or corrupt cover image")?
        };
        ensure!(
            w > 0 && h > 0 && u64::from(w) * u64::from(h) <= 12_000_000,
            "image dimensions out of bounds"
        );
        let size = data.len().try_into()?;
        let ptr = data.as_mut_ptr().cast();
        // SAFETY: the input buffer remains valid for the synchronous decode call.
        let raw = unsafe {
            if png {
                gdImageCreateFromPngPtr(size, ptr)
            } else {
                gdImageCreateFromJpegPtr(size, ptr)
            }
        };
        ensure!(!raw.is_null(), "GD could not decode image");
        let gd = Gd(raw);
        let (mut left, mut top, mut right, mut bottom) = (0, 0, 0, 0);
        // SAFETY: live GD image and four distinct writable coordinates.
        unsafe {
            gdImageGetClip(gd.0, &mut left, &mut top, &mut right, &mut bottom);
        }
        ensure!(
            (left, top, right, bottom) == (0, 0, w as i32 - 1, h as i32 - 1),
            "unexpected decoded dimensions"
        );
        let mut out = Image::new(w as usize, h as usize);
        for y in 0..=bottom {
            for x in 0..=right {
                // SAFETY: coordinates are inside the decoded image.
                let c = unsafe { gdImageGetTrueColorPixel(gd.0, x, y) };
                out.pixels[y as usize * out.w + x as usize] =
                    [(c >> 16) as u8, (c >> 8) as u8, c as u8];
            }
        }
        Ok(out)
    }

    pub(super) fn png(&self) -> Result<Vec<u8>> {
        self.encode(false)
    }

    pub(super) fn encode(&self, jpeg: bool) -> Result<Vec<u8>> {
        // SAFETY: the checked dimensions fit GD's ABI.
        let raw = unsafe { gdImageCreateTrueColor(self.w.try_into()?, self.h.try_into()?) };
        ensure!(!raw.is_null(), "image allocation failed");
        let gd = Gd(raw);
        for (i, &[r, g, b]) in self.pixels.iter().enumerate() {
            let color = i32::from_be_bytes([0, r, g, b]);
            // SAFETY: pixel index is bounded by w*h, and GD owns the image.
            unsafe {
                gdImageSetPixel(gd.0, (i % self.w) as i32, (i / self.w) as i32, color);
            }
        }
        let mut len = 0;
        // SAFETY: GD allocates an output buffer and sets its length.
        let bytes = unsafe {
            if jpeg {
                #[cfg(test)]
                {
                    gdImageJpegPtr(gd.0, &mut len, 95)
                }
                #[cfg(not(test))]
                {
                    anyhow::bail!("only PNG export is supported")
                }
            } else {
                gdImagePngPtr(gd.0, &mut len)
            }
        };
        ensure!(!bytes.is_null(), "image encoding failed");
        // SAFETY: copy the output before freeing it with the matching GD allocator.
        unsafe {
            let data = std::slice::from_raw_parts(bytes, len.max(0) as usize).to_vec();
            gdFree(bytes.cast());
            Ok(data)
        }
    }
}
