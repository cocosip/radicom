//! Streaming PNG encoder (design §7.2, P3).

use std::io::{self, Write};

use flate2::write::ZlibEncoder;
use flate2::Compression;

use crate::error::Error;

use super::info::ImageInfo;
use super::sink::{ImageLayout, ImageSink, RowFormat};
use super::Crc32;

/// IDAT payload size per chunk before the chunk is written out.
const IDAT_CHUNK: usize = 64 * 1024;

const PNG_SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];

/// Streams an 8-bit PNG from BGRA rows.
///
/// The header is chosen in `begin` from [`ImageLayout::color`]: a plain
/// grayscale render is single-channel, anything with colour (palette/RGB/YBR,
/// a colormap or an overlay) is true-colour RGB. Rows are filtered with PNG
/// filter type 0 and compressed incrementally, so no whole-frame buffer is
/// held.
pub struct PngSink<W: Write> {
    writer: Option<W>,
    encoder: Option<ZlibEncoder<IdatWriter<W>>>,
    width: u32,
    height: u32,
    color: bool,
    format: RowFormat,
    line: Vec<u8>,
    prev: Vec<u8>,
    filtered: Vec<u8>,
    bpp: usize,
    icc: Option<Vec<u8>>,
}

impl<W: Write> PngSink<W> {
    /// Wraps `writer`.
    pub fn new(writer: W) -> Self {
        PngSink {
            writer: Some(writer),
            encoder: None,
            width: 0,
            height: 0,
            color: false,
            format: RowFormat::Bgra8,
            line: Vec::new(),
            prev: Vec::new(),
            filtered: Vec::new(),
            bpp: 1,
            icc: None,
        }
    }

    /// Wraps `writer` and negotiates `format` (BGRA8, Gray16 or RGBA16).
    pub fn with_format(writer: W, format: RowFormat) -> Self {
        let mut sink = Self::new(writer);
        sink.format = format;
        sink
    }

    /// Embeds an ICC profile as an `iCCP` chunk.
    pub fn set_icc_profile(&mut self, profile: Vec<u8>) {
        self.icc = Some(profile);
    }

    fn not_started() -> Error {
        Error::other("PNG sink is not started")
    }
}

impl<W: Write> ImageSink for PngSink<W> {
    fn preferred_format(&self) -> RowFormat {
        self.format
    }

    fn begin(&mut self, _info: &ImageInfo, layout: ImageLayout) -> Result<(), Error> {
        if layout.format != self.format {
            return Err(Error::other("PNG sink format differs from its rows"));
        }
        let (bit_depth, color_type) = match self.format {
            RowFormat::Bgra8 => (8, if layout.color { 2 } else { 0 }),
            RowFormat::Gray16 => (16, 0),
            RowFormat::Rgba16 => (16, 6),
            RowFormat::F32 => return Err(Error::other("PNG does not encode f32 rows")),
        };
        let mut writer = self
            .writer
            .take()
            .ok_or_else(|| Error::other("PNG sink is already started"))?;
        writer.write_all(&PNG_SIGNATURE)?;
        let mut header = [0u8; 13];
        header[0..4].copy_from_slice(&layout.width.to_be_bytes());
        header[4..8].copy_from_slice(&layout.height.to_be_bytes());
        header[8] = bit_depth;
        header[9] = color_type;
        header[10] = 0; // deflate
        header[11] = 0; // adaptive filtering
        header[12] = 0; // no interlace
        write_png_chunk(&mut writer, b"IHDR", &header)?;
        if let Some(profile) = self.icc.take() {
            let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
            encoder.write_all(&profile)?;
            let compressed = encoder.finish()?;
            let mut data = Vec::with_capacity(compressed.len() + 8);
            data.extend_from_slice(b"ICC\0");
            data.push(0);
            data.extend_from_slice(&compressed);
            write_png_chunk(&mut writer, b"iCCP", &data)?;
        }
        self.width = layout.width;
        self.height = layout.height;
        self.color = layout.color;
        let line_bytes = match self.format {
            RowFormat::Bgra8 => layout.width as usize * if layout.color { 3 } else { 1 },
            format => layout.width as usize * format.bytes_per_pixel(),
        };
        self.line = vec![0; 1 + line_bytes];
        self.prev = vec![0; line_bytes];
        self.filtered = vec![0; 1 + line_bytes];
        self.bpp = match self.format {
            RowFormat::Bgra8 => {
                if layout.color {
                    3
                } else {
                    1
                }
            }
            RowFormat::Gray16 => 2,
            RowFormat::Rgba16 => 8,
            RowFormat::F32 => 1,
        };
        self.encoder = Some(ZlibEncoder::new(
            IdatWriter::new(writer),
            Compression::default(),
        ));
        Ok(())
    }

    fn row(&mut self, y: u32, row: &[u8]) -> Result<(), Error> {
        if y >= self.height {
            return Err(Error::other(format!(
                "row {y} is outside a {}-row PNG",
                self.height
            )));
        }
        let row_bytes = self.width as usize * self.format.bytes_per_pixel();
        if row.len() != row_bytes {
            return Err(Error::other(format!(
                "row {y} has {} bytes, expected {row_bytes}",
                row.len()
            )));
        }
        match self.format {
            RowFormat::Bgra8 if self.color => {
                for (out, pixel) in self.line[1..]
                    .as_chunks_mut::<3>()
                    .0
                    .iter_mut()
                    .zip(row.as_chunks::<4>().0)
                {
                    out[0] = pixel[2];
                    out[1] = pixel[1];
                    out[2] = pixel[0];
                }
            }
            RowFormat::Bgra8 => {
                for (out, pixel) in self.line[1..].iter_mut().zip(row.as_chunks::<4>().0) {
                    *out = pixel[0];
                }
            }
            RowFormat::Gray16 => {
                for (out, sample) in self.line[1..].as_chunks_mut::<2>().0.iter_mut().zip(
                    row.as_chunks::<2>()
                        .0
                        .iter()
                        .map(|pair| u16::from_le_bytes([pair[0], pair[1]])),
                ) {
                    out.copy_from_slice(&sample.to_be_bytes());
                }
            }
            RowFormat::Rgba16 => {
                for (out, pixel) in self.line[1..]
                    .as_chunks_mut::<8>()
                    .0
                    .iter_mut()
                    .zip(row.as_chunks::<8>().0)
                {
                    for component in 0..4 {
                        let value =
                            u16::from_le_bytes([pixel[component * 2], pixel[component * 2 + 1]]);
                        out[component * 2..component * 2 + 2].copy_from_slice(&value.to_be_bytes());
                    }
                }
            }
            RowFormat::F32 => return Err(Error::other("PNG does not encode f32 rows")),
        }
        let raw = &self.line[1..];
        let best_filter = best_filter(raw, &self.prev, self.bpp);
        filter_into(
            best_filter,
            raw,
            &self.prev,
            self.bpp,
            &mut self.filtered[1..],
        );
        self.filtered[0] = best_filter;
        self.prev.copy_from_slice(raw);
        let encoder = self.encoder.as_mut().ok_or_else(Self::not_started)?;
        encoder.write_all(&self.filtered)?;
        Ok(())
    }

    fn end(&mut self) -> Result<(), Error> {
        let encoder = self.encoder.take().ok_or_else(Self::not_started)?;
        let idat = encoder.finish()?;
        let mut writer = idat.finish()?;
        write_png_chunk(&mut writer, b"IEND", &[])?;
        writer.flush()?;
        self.writer = Some(writer);
        Ok(())
    }
}

/// Picks the filter with the smallest sum of absolute signed bytes in one pass.
fn best_filter(raw: &[u8], prev: &[u8], bpp: usize) -> u8 {
    let mut sums = [0u64; 3];
    for index in 0..raw.len() {
        let left = if index >= bpp { raw[index - bpp] } else { 0 };
        sums[0] += u64::from((raw[index] as i8).unsigned_abs());
        sums[1] += u64::from(raw[index].wrapping_sub(left).cast_signed().unsigned_abs());
        sums[2] += u64::from(
            raw[index]
                .wrapping_sub(prev[index])
                .cast_signed()
                .unsigned_abs(),
        );
    }
    let mut best = 0u8;
    for filter in 1..3 {
        if sums[filter] < sums[usize::from(best)] {
            best = filter as u8;
        }
    }
    best
}

/// Writes one scanline with PNG filter `kind` (0 None, 1 Sub, 2 Up).
fn filter_into(kind: u8, raw: &[u8], prev: &[u8], bpp: usize, out: &mut [u8]) {
    for index in 0..raw.len() {
        let predictor = match kind {
            1 if index >= bpp => raw[index - bpp],
            2 => prev[index],
            _ => 0,
        };
        out[index] = raw[index].wrapping_sub(predictor);
    }
}

/// Writes one PNG chunk: length, type, data, CRC32(type + data).
fn write_png_chunk<W: Write>(out: &mut W, kind: &[u8; 4], data: &[u8]) -> io::Result<()> {
    out.write_all(&(data.len() as u32).to_be_bytes())?;
    out.write_all(kind)?;
    out.write_all(data)?;
    let mut crc = Crc32::new();
    crc.update(kind);
    crc.update(data);
    out.write_all(&crc.finish().to_be_bytes())
}

/// Buffers compressed bytes and emits them as IDAT chunks.
struct IdatWriter<W: Write> {
    inner: W,
    buffer: Vec<u8>,
}

impl<W: Write> IdatWriter<W> {
    fn new(inner: W) -> Self {
        IdatWriter {
            inner,
            buffer: Vec::with_capacity(IDAT_CHUNK),
        }
    }

    fn emit(&mut self, take: usize) -> io::Result<()> {
        let chunk: Vec<u8> = self.buffer.drain(..take).collect();
        write_png_chunk(&mut self.inner, b"IDAT", &chunk)
    }

    fn finish(mut self) -> io::Result<W> {
        while !self.buffer.is_empty() {
            let take = self.buffer.len().min(IDAT_CHUNK);
            self.emit(take)?;
        }
        Ok(self.inner)
    }
}

impl<W: Write> Write for IdatWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.buffer.extend_from_slice(bytes);
        while self.buffer.len() >= IDAT_CHUNK {
            self.emit(IDAT_CHUNK)?;
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}
