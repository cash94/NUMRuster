//! JPEG and PNG compression. Layout and effects live in the parent module.
use super::Image;
use anyhow::{Context, Result, ensure};
use image::{
    ExtendedColorType, ImageEncoder, ImageFormat, ImageReader, Limits, codecs::png::PngEncoder,
};
use std::io::Cursor;

const MAX_PIXELS: u64 = 12_000_000;

impl Image {
    pub(super) fn decode(data: Vec<u8>) -> Result<Self> {
        let format = image::guess_format(&data)
            .ok()
            .filter(|f| matches!(f, ImageFormat::Png | ImageFormat::Jpeg))
            .context("unsupported or corrupt cover image")?;
        // Check the header first, before allocating memory for the pixels.
        let (w, h) = ImageReader::with_format(Cursor::new(&data), format)
            .into_dimensions()
            .context("unsupported or corrupt cover image")?;
        ensure!(
            w > 0 && h > 0 && u64::from(w) * u64::from(h) <= MAX_PIXELS,
            "image dimensions out of bounds"
        );
        let mut reader = ImageReader::with_format(Cursor::new(&data), format);
        let mut limits = Limits::default();
        limits.max_alloc = Some(MAX_PIXELS * 16);
        reader.limits(limits);
        let rgb = reader.decode().context("cannot decode image")?.into_rgb8();
        let mut out = Image::new(w as usize, h as usize);
        ensure!(rgb.dimensions() == (w, h), "unexpected decoded dimensions");
        for (pixel, source) in out.pixels.iter_mut().zip(rgb.pixels()) {
            *pixel = source.0;
        }
        Ok(out)
    }

    pub(super) fn png(&self) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        PngEncoder::new(&mut out).write_image(
            self.pixels.as_flattened(),
            self.w.try_into()?,
            self.h.try_into()?,
            ExtendedColorType::Rgb8,
        )?;
        Ok(out)
    }

    #[cfg(test)]
    pub(super) fn jpeg(&self) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 95).write_image(
            self.pixels.as_flattened(),
            self.w.try_into()?,
            self.h.try_into()?,
            ExtendedColorType::Rgb8,
        )?;
        Ok(out)
    }
}
