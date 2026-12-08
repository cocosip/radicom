//! Byte sources and targets over `Read+Seek` / `Write`
//! (IO-02).

use crate::error::ReaderError;
use crate::model::buffer::{FileWindow, MemoryBuffer, RangeBuffer, SharedBuffer};
use crate::model::endian::Endian;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::sync::Arc;

/// Sequential/seekable byte reader with endianness-aware scalar reads.
///
/// The total length is measured once and the current position is tracked here,
/// so `require`/`position`/`is_eof` cost no syscalls. Asking a `File` for
/// `stream_position` + `seek(End)` + `seek(Start)` on every element made file
/// parsing an order of magnitude slower than parsing from memory.
pub struct ByteSourceReader<R: Read + Seek> {
    inner: R,
    /// Byte order used by the multi-byte scalar reads.
    pub endian: Endian,
    /// When set, large values become lazy windows over this one shared handle
    /// instead of being read into memory (FILE-02).
    window_file: Option<Arc<std::fs::File>>,
    /// When set, large values become zero-copy [`RangeBuffer`]s over this shared
    /// in-memory body (an inflated deflated dataset, RD-04/T10).
    window_memory: Option<SharedBuffer>,
    /// Total source length; `u64::MAX` when it could not be measured, in which
    /// case EOF detection falls back to the read errors.
    len: u64,
    /// Cached stream position, kept in step with every read and seek.
    pos: u64,
}

impl<R: Read + Seek> ByteSourceReader<R> {
    /// Wraps `inner`, measuring the source length once and recording the
    /// current stream position as the start. A source whose seek fails reports
    /// an unknown length (`u64::MAX`) and detects EOF from read errors instead.
    pub fn new(mut inner: R, endian: Endian) -> Self {
        let pos = inner.stream_position().unwrap_or(0);
        let len = match inner.seek(SeekFrom::End(0)) {
            Ok(end) => {
                let _ = inner.seek(SeekFrom::Start(pos));
                end
            }
            Err(_) => u64::MAX,
        };
        ByteSourceReader {
            inner,
            endian,
            window_file: None,
            window_memory: None,
            len,
            pos,
        }
    }

    /// Attaches a shared file handle so large values can stay off-heap (FILE-02).
    pub fn with_shared_file(mut self, file: Arc<std::fs::File>) -> Self {
        self.window_file = Some(file);
        self
    }

    /// Attaches the shared allocation that backs this source, so large values
    /// stay zero-copy windows over it instead of being copied out (deflated
    /// bodies have no file to window and are otherwise materialized per value).
    pub fn with_shared_window(mut self, source: SharedBuffer) -> Self {
        self.window_memory = Some(source);
        self
    }

    /// A lazy window over the value about to be read (does not advance).
    /// `None` when this reader has no window source.
    pub fn window_at_current(&mut self, len: u64) -> io::Result<Option<SharedBuffer>> {
        let pos = self.pos;
        if let Some(file) = &self.window_file {
            return Ok(Some(Arc::new(FileWindow::from_shared(
                file.clone(),
                pos,
                len,
            ))));
        }
        if let Some(source) = &self.window_memory {
            // `read_value_buffer` already checked the length against the source,
            // but a window is a public input: reject a range past it instead of
            // building a buffer that panics on access.
            pos.checked_add(len)
                .filter(|end| *end <= source.size())
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "value window exceeds the in-memory source",
                    )
                })?;
            return Ok(Some(Arc::new(RangeBuffer::new(source.clone(), pos, len))));
        }
        Ok(None)
    }

    /// Unwraps the reader, discarding the cached length and position.
    pub fn into_inner(self) -> R {
        self.inner
    }

    /// The tracked stream position in bytes; no seek is issued.
    pub fn position(&mut self) -> io::Result<u64> {
        Ok(self.pos)
    }

    /// Absolute seek (parser rewind for stop predicates).
    pub fn goto(&mut self, pos: u64) -> io::Result<()> {
        self.inner.seek(SeekFrom::Start(pos))?;
        self.pos = pos;
        Ok(())
    }

    /// Relative skip.
    ///
    /// Seeks absolutely (`pos + n`, saturating at `u64::MAX`) so a length beyond
    /// `i64::MAX` cannot wrap into a negative `SeekFrom::Current` and move the
    /// stream backwards while `pos` moves forwards.
    pub fn skip(&mut self, n: u64) -> io::Result<()> {
        self.goto(self.pos.saturating_add(n))
    }

    /// True when fewer than `n` bytes remain.
    pub fn require(&mut self, n: u64) -> Result<(), ReaderError> {
        if self.len.saturating_sub(self.pos) < n {
            return Err(ReaderError::Eof {
                position: self.pos,
                needed: n,
            });
        }
        Ok(())
    }

    /// True once the tracked position has reached the measured source length.
    pub fn is_eof(&mut self) -> io::Result<bool> {
        Ok(self.pos >= self.len)
    }

    /// Fills `buf` and advances the tracked position; after a failed read the
    /// position is re-synchronized from the stream, so a later check reports the
    /// real offset rather than a stale one.
    pub fn read_exact(&mut self, buf: &mut [u8]) -> io::Result<()> {
        match self.inner.read_exact(buf) {
            Ok(()) => {
                self.pos += buf.len() as u64;
                Ok(())
            }
            Err(error) => {
                // a partial read leaves the real position unknown; re-sync so a
                // later `require` does not report a stale one
                self.pos = self.inner.stream_position().unwrap_or(self.pos);
                Err(error)
            }
        }
    }

    /// Reads one byte.
    pub fn read_u8(&mut self) -> io::Result<u8> {
        let mut b = [0u8; 1];
        self.read_exact(&mut b)?;
        Ok(b[0])
    }

    /// Reads up to `buf.len()` bytes, keeping the tracked position in sync.
    pub(crate) fn read_some(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            match self.inner.read(buf) {
                Ok(n) => {
                    self.pos += n as u64;
                    return Ok(n);
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    self.pos = self.inner.stream_position().unwrap_or(self.pos);
                    return Err(error);
                }
            }
        }
    }

    /// Reads a 2-byte unsigned integer in the reader's byte order.
    pub fn read_u16(&mut self) -> io::Result<u16> {
        let mut b = [0u8; 2];
        self.read_exact(&mut b)?;
        Ok(match self.endian {
            Endian::Little => u16::from_le_bytes(b),
            Endian::Big => u16::from_be_bytes(b),
        })
    }

    /// Reads a 4-byte unsigned integer in the reader's byte order.
    pub fn read_u32(&mut self) -> io::Result<u32> {
        let mut b = [0u8; 4];
        self.read_exact(&mut b)?;
        Ok(match self.endian {
            Endian::Little => u32::from_le_bytes(b),
            Endian::Big => u32::from_be_bytes(b),
        })
    }

    /// Reads an 8-byte unsigned integer in the reader's byte order.
    pub fn read_u64(&mut self) -> io::Result<u64> {
        let mut b = [0u8; 8];
        self.read_exact(&mut b)?;
        Ok(match self.endian {
            Endian::Little => u64::from_le_bytes(b),
            Endian::Big => u64::from_be_bytes(b),
        })
    }

    /// Reads 4 bytes whose bit pattern is an IEEE-754 single-precision float.
    pub fn read_f32(&mut self) -> io::Result<f32> {
        Ok(f32::from_bits(self.read_u32()?))
    }

    /// Reads 8 bytes whose bit pattern is an IEEE-754 double-precision float.
    pub fn read_f64(&mut self) -> io::Result<f64> {
        Ok(f64::from_bits(self.read_u64()?))
    }

    /// Reads exactly `n` bytes into a fresh `Vec`.
    pub fn read_bytes(&mut self, n: usize) -> io::Result<Vec<u8>> {
        let mut v = vec![0u8; n];
        self.read_exact(&mut v)?;
        Ok(v)
    }

    /// Reads `n` bytes as an owning memory buffer. Large-object windows
    /// (`File`/`Stream` buffers, ReadLargeOnDemand) arrive with the
    /// file-level reader; the parser routes through this hook.
    pub fn read_buffer(&mut self, n: u64) -> io::Result<SharedBuffer> {
        // CORE-22: validate the declared length before allocating. `require`
        // rejects a value larger than the source (so a corrupt 32-bit length
        // never becomes a multi-terabyte allocation), and `try_from` refuses
        // to truncate a 64-bit length on a 32-bit target.
        if self.require(n).is_err() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!("value length {n} exceeds the remaining source bytes"),
            ));
        }
        let len = usize::try_from(n).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("value length {n} exceeds the platform address space"),
            )
        })?;
        Ok(std::sync::Arc::new(MemoryBuffer::from(
            self.read_bytes(len)?,
        )))
    }
}

/// Endianness-aware writer with chunked buffer streaming.
pub struct ByteTargetWriter<W: Write> {
    inner: W,
    /// Byte order used by the multi-byte scalar writes.
    pub endian: Endian,
    /// Reused chunk buffer for streamed (non-memory) values, so writing many
    /// large elements does not allocate a fresh chunk each time.
    scratch: Vec<u8>,
}

/// Chunk size for streaming buffers to the target.
pub const WRITE_CHUNK: usize = 1024 * 1024;

impl<W: Write> ByteTargetWriter<W> {
    /// Wraps `inner` and sets the byte order the scalar writes will use.
    pub fn new(inner: W, endian: Endian) -> Self {
        ByteTargetWriter {
            inner,
            endian,
            scratch: Vec::new(),
        }
    }

    /// Unwraps the target writer.
    pub fn into_inner(self) -> W {
        self.inner
    }

    /// Writes `bytes` in full.
    pub fn write_bytes(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.inner.write_all(bytes)
    }

    /// Writes one byte.
    pub fn write_u8(&mut self, v: u8) -> io::Result<()> {
        self.inner.write_all(&[v])
    }

    /// Writes a 2-byte unsigned integer in the writer's byte order.
    pub fn write_u16(&mut self, v: u16) -> io::Result<()> {
        self.inner.write_all(&match self.endian {
            Endian::Little => v.to_le_bytes(),
            Endian::Big => v.to_be_bytes(),
        })
    }

    /// Writes a 4-byte unsigned integer in the writer's byte order.
    pub fn write_u32(&mut self, v: u32) -> io::Result<()> {
        self.inner.write_all(&match self.endian {
            Endian::Little => v.to_le_bytes(),
            Endian::Big => v.to_be_bytes(),
        })
    }

    /// Writes an 8-byte unsigned integer in the writer's byte order.
    pub fn write_u64(&mut self, v: u64) -> io::Result<()> {
        self.inner.write_all(&match self.endian {
            Endian::Little => v.to_le_bytes(),
            Endian::Big => v.to_be_bytes(),
        })
    }

    /// Writes 4 bytes holding an IEEE-754 single-precision float's bit pattern.
    pub fn write_f32(&mut self, v: f32) -> io::Result<()> {
        self.write_u32(v.to_bits())
    }

    /// Writes 8 bytes holding an IEEE-754 double-precision float's bit pattern.
    pub fn write_f64(&mut self, v: f64) -> io::Result<()> {
        self.write_u64(v.to_bits())
    }

    /// Streams a buffer in 1 MiB chunks (spec: large values never buffer
    /// wholesale).
    pub fn write_buffer(
        &mut self,
        buffer: &dyn crate::model::buffer::ByteBuffer,
    ) -> io::Result<u64> {
        self.write_buffer_with_chunk(buffer, WRITE_CHUNK)
    }

    /// Streams a buffer in `chunk_size`-byte chunks; the caller's
    /// `WriteOptions::large_object_size` arrives here.
    pub fn write_buffer_with_chunk(
        &mut self,
        buffer: &dyn crate::model::buffer::ByteBuffer,
        chunk_size: usize,
    ) -> io::Result<u64> {
        // A single in-memory slice goes straight out: no chunk copy needed.
        if buffer.is_memory() {
            let len = usize::try_from(buffer.size()).unwrap_or(usize::MAX);
            if let Some(bytes) = buffer.borrowed_range(0, len) {
                self.inner.write_all(bytes)?;
                return Ok(bytes.len() as u64);
            }
        }
        self.write_buffer_chunks(buffer, chunk_size, 1)
    }

    pub(crate) fn write_buffer_chunks(
        &mut self,
        buffer: &dyn crate::model::buffer::ByteBuffer,
        chunk_size: usize,
        swap_unit: usize,
    ) -> io::Result<u64> {
        let size = buffer.size();
        let chunk_size = size.min(chunk_size.max(1) as u64) as usize;
        if self.scratch.len() < chunk_size {
            self.scratch.resize(chunk_size, 0);
        }
        let mut offset = 0u64;
        while offset < size {
            let take = (size - offset).min(chunk_size as u64) as usize;
            let bytes = &mut self.scratch[..take];
            buffer.get_byte_range(offset, bytes)?;
            Endian::swap_buffer(bytes, swap_unit);
            self.inner.write_all(bytes)?;
            offset += take as u64;
        }
        Ok(offset)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_scalar_reads_both_endians() {
        let mut data = Vec::new();
        data.extend_from_slice(&0x1234u16.to_le_bytes());
        data.extend_from_slice(&0x5678u16.to_le_bytes());
        data.extend_from_slice(&13.5f64.to_le_bytes());
        let mut le = ByteSourceReader::new(io::Cursor::new(data.clone()), Endian::Little);
        assert_eq!(le.read_u16().unwrap(), 0x1234);
        assert_eq!(le.read_u16().unwrap(), 0x5678);
        le.goto(4).unwrap();
        assert_eq!(le.read_u32().unwrap(), 0, "low half of the f64 payload");
        le.goto(4).unwrap();
        assert_eq!(le.read_f64().unwrap(), 13.5);

        let mut be = ByteSourceReader::new(io::Cursor::new(data), Endian::Big);
        assert_eq!(be.read_u16().unwrap(), 0x3412);
        assert_eq!(be.read_u32().unwrap(), 0x7856_0000);
    }

    #[test]
    fn skip_require_and_eof() {
        let mut src = ByteSourceReader::new(io::Cursor::new(vec![1, 2, 3, 4]), Endian::Little);
        src.require(4).unwrap();
        src.skip(2).unwrap();
        assert_eq!(src.position().unwrap(), 2);
        src.require(2).unwrap();
        assert!(src.require(3).is_err(), "only 2 bytes remain");
        assert!(!src.is_eof().unwrap());
        src.skip(2).unwrap();
        assert!(src.is_eof().unwrap());
        assert!(src.require(1).is_err());
    }

    #[test]
    fn position_tracking_matches_the_underlying_stream() {
        // the length is measured once and the position is tracked, so require
        // and position cost no syscalls
        let mut src = ByteSourceReader::new(io::Cursor::new(vec![1u8; 10]), Endian::Little);
        assert_eq!(src.position().unwrap(), 0);
        src.skip(3).unwrap();
        assert_eq!(src.position().unwrap(), 3);
        src.goto(5).unwrap();
        assert_eq!(src.position().unwrap(), 5);
        assert!(src.require(6).is_err(), "only 5 bytes remain");
        assert!(src.require(5).is_ok());
        src.read_u32().unwrap();
        assert_eq!(src.position().unwrap(), 9);
        assert!(src.read_u32().is_err(), "one byte short");
        assert_eq!(
            src.position().unwrap(),
            10,
            "the position re-syncs after a short read"
        );
        assert!(src.is_eof().unwrap());
    }

    #[test]
    fn byte_reads_and_buffers() {
        let mut src =
            ByteSourceReader::new(io::Cursor::new(vec![0xFF, 10, 20, 30]), Endian::Little);
        assert_eq!(src.read_u8().unwrap(), 0xFF);
        let bytes = src.read_bytes(3).unwrap();
        assert_eq!(bytes, vec![10, 20, 30]);
        src.goto(1).unwrap();
        let buf = src.read_buffer(3).unwrap();
        assert_eq!(&*buf.data().unwrap(), &[10, 20, 30]);
    }

    #[test]
    fn target_scalar_and_buffer_writes() {
        let mut le = ByteTargetWriter::new(Vec::new(), Endian::Little);
        le.write_u16(0x1234).unwrap();
        le.write_u32(0x5678_9ABC).unwrap();
        le.write_f32(1.0).unwrap();
        let out = le.into_inner();
        assert_eq!(&out[..2], &[0x34, 0x12]);
        assert_eq!(&out[2..6], &[0xBC, 0x9A, 0x78, 0x56]);
        assert_eq!(&out[6..10], &[0, 0, 0x80, 0x3F]);

        let mut be = ByteTargetWriter::new(Vec::new(), Endian::Big);
        be.write_u16(0x1234).unwrap();
        assert_eq!(be.into_inner(), vec![0x12, 0x34]);

        // chunked buffer write
        let payload: Vec<u8> = (0..=255u8).collect();
        let buf = MemoryBuffer::from(payload.clone());
        let mut t = ByteTargetWriter::new(Vec::new(), Endian::Little);
        let n = t.write_buffer(&buf).unwrap();
        assert_eq!(n, 256);
        assert_eq!(t.into_inner(), payload);
    }

    #[test]
    fn endian_word_accessors_and_chunked_copy() {
        use std::io::Cursor;
        let mut words =
            ByteSourceReader::new(Cursor::new(vec![0u8, 0, 0, 0, 0, 0, 0, 42]), Endian::Big);
        assert_eq!(words.read_u64().unwrap(), 42);
        let mut float =
            ByteSourceReader::new(Cursor::new(1.0f32.to_be_bytes().to_vec()), Endian::Big);
        assert_eq!(float.read_f32().unwrap(), 1.0);
        let inner = ByteSourceReader::new(Cursor::new(b"x".to_vec()), Endian::Little).into_inner();
        assert_eq!(inner.get_ref().len(), 1);

        let mut target = ByteTargetWriter::new(Vec::new(), Endian::Big);
        target.write_u64(1).unwrap();
        target.write_f64(2.5).unwrap();
        assert_eq!(target.into_inner().len(), 16);

        let payload: Vec<u8> = (0..10).collect();
        let buf: SharedBuffer = Arc::new(MemoryBuffer::from(payload.clone()));
        let mut chunked = ByteTargetWriter::new(Vec::new(), Endian::Little);
        assert_eq!(
            chunked.write_buffer_with_chunk(buf.as_ref(), 3).unwrap(),
            10
        );
        assert_eq!(chunked.into_inner(), payload);
        // a zero chunk size is treated as one byte, never an infinite loop
        let mut zero = ByteTargetWriter::new(Vec::new(), Endian::Little);
        assert_eq!(zero.write_buffer_with_chunk(buf.as_ref(), 0).unwrap(), 10);
    }
}

#[cfg(test)]
mod core22_tests {
    use super::*;

    #[test]
    fn an_absurd_declared_length_is_rejected_before_allocating() {
        // CORE-22: a corrupt 32-bit length must not become an allocation
        let mut src = ByteSourceReader::new(std::io::Cursor::new(vec![1u8; 8]), Endian::Little);
        let err = src.read_buffer(u64::MAX).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::UnexpectedEof);
        assert_eq!(src.position().unwrap(), 0, "no bytes consumed");
        // a plausible length that still exceeds the source is also rejected
        assert!(src.read_buffer(9).is_err());
        assert_eq!(src.read_buffer(8).unwrap().size(), 8);
    }
}

#[cfg(test)]
mod coverage_tests {
    use super::*;
    use std::io::{self, Read, Seek, SeekFrom};

    /// A reader whose seeks always fail, so the length probe falls back.
    struct NoSeek;
    impl Read for NoSeek {
        fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
            Ok(0)
        }
    }
    impl Seek for NoSeek {
        fn seek(&mut self, _pos: SeekFrom) -> io::Result<u64> {
            Err(io::Error::other("no seek"))
        }
    }

    #[test]
    fn a_source_that_cannot_seek_reports_an_unknown_length() {
        let src = ByteSourceReader::new(NoSeek, Endian::Little);
        assert_eq!(src.len, u64::MAX);
    }

    #[test]
    fn write_u64_honours_big_endian() {
        let mut writer = ByteTargetWriter::new(Vec::new(), Endian::Big);
        writer.write_u64(0x0102_0304_0506_0708).unwrap();
        assert_eq!(writer.into_inner(), vec![1, 2, 3, 4, 5, 6, 7, 8]);
    }
}
