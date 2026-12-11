//! Streaming BMP encoder (design §7.2, P3).

use std::io::Write;

use crate::error::Error;

use super::info::ImageInfo;
use super::sink::{ImageLayout, ImageSink, RowFormat};

/// Streams an uncompressed 24-bit BMP, top-down (negative height).
///
/// Top-down lets rows be written in render order; the pixels are equivalent to
/// [`super::RawImage::to_bmp`], which stays bottom-up.
pub struct BmpSink<W: Write> {
    writer: Option<W>,
    width: u32,
    height: u32,
    padded_row: usize,
}

impl<W: Write> BmpSink<W> {
    /// Wraps `writer`.
    pub fn new(writer: W) -> Self {
        BmpSink {
            writer: Some(writer),
            width: 0,
            height: 0,
            padded_row: 0,
        }
    }

    fn not_started() -> Error {
        Error::other("BMP sink is not started")
    }
}

impl<W: Write> ImageSink for BmpSink<W> {
    fn begin(&mut self, _info: &ImageInfo, layout: ImageLayout) -> Result<(), Error> {
        if layout.format != RowFormat::Bgra8 {
            return Err(Error::other("BMP sink needs BGRA8 rows"));
        }
        let mut writer = self
            .writer
            .take()
            .ok_or_else(|| Error::other("BMP sink is already started"))?;
        self.width = layout.width;
        self.height = layout.height;
        let row_bytes = layout.width as usize * 3;
        self.padded_row = (row_bytes + 3) & !3;
        let image_size = self.padded_row * layout.height as usize;
        let file_size = 54 + image_size;

        writer.write_all(b"BM")?;
        writer.write_all(&(file_size as u32).to_le_bytes())?;
        writer.write_all(&0u16.to_le_bytes())?;
        writer.write_all(&0u16.to_le_bytes())?;
        writer.write_all(&54u32.to_le_bytes())?;
        writer.write_all(&40u32.to_le_bytes())?;
        writer.write_all(&(layout.width as i32).to_le_bytes())?;
        // Negative height selects top-down rows.
        writer.write_all(&(-(layout.height as i32)).to_le_bytes())?;
        writer.write_all(&1u16.to_le_bytes())?;
        writer.write_all(&24u16.to_le_bytes())?;
        writer.write_all(&0u32.to_le_bytes())?;
        writer.write_all(&(image_size as u32).to_le_bytes())?;
        writer.write_all(&2835i32.to_le_bytes())?;
        writer.write_all(&2835i32.to_le_bytes())?;
        writer.write_all(&0u32.to_le_bytes())?;
        writer.write_all(&0u32.to_le_bytes())?;
        self.writer = Some(writer);
        Ok(())
    }

    fn row(&mut self, y: u32, row: &[u8]) -> Result<(), Error> {
        if y >= self.height {
            return Err(Error::other(format!(
                "row {y} is outside a {}-row BMP",
                self.height
            )));
        }
        let row_bytes = self.width as usize * 4;
        if row.len() != row_bytes {
            return Err(Error::other(format!(
                "row {y} has {} bytes, expected {row_bytes}",
                row.len()
            )));
        }
        let writer = self.writer.as_mut().ok_or_else(Self::not_started)?;
        let mut line = Vec::with_capacity(self.padded_row);
        for pixel in row.as_chunks::<4>().0 {
            line.extend_from_slice(&[pixel[0], pixel[1], pixel[2]]);
        }
        line.resize(self.padded_row, 0);
        writer.write_all(&line)?;
        Ok(())
    }

    fn end(&mut self) -> Result<(), Error> {
        let writer = self.writer.as_mut().ok_or_else(Self::not_started)?;
        writer.flush()?;
        Ok(())
    }
}
