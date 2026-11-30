//! Transport layer (NET-01; docs/architecture.md §11).
//!
//! The protocol engine sees only an async byte stream, so TLS and plain TCP
//! share one code path. PDU framing lives here: read a 6-byte header, then
//! exactly `length` body bytes.

use crate::error::{NetworkError, Result};
use crate::pdu::{self, Pdu, MAX_PDU_SIZE};
use futures::FutureExt as _;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// The 6-byte PDU header: type, reserved, length.
pub const HEADER_LEN: usize = 6;

/// The typed error a stalled peer produces (§11.4).
///
/// Shared by the SCP and the SCU so both report the same failure for a peer that
/// stops in the middle of a message, and so the SCU can recognise the error and
/// end the association with A-ABORT.
pub(crate) const PROGRESS_STALL: &str = "peer stalled inside an unfinished message";

/// [`PROGRESS_STALL`] as the protocol error both sides return (§11.4).
pub(crate) fn progress_stall_error() -> NetworkError {
    NetworkError::protocol(PROGRESS_STALL)
}

/// True for an error produced by [`progress_stall_error`].
pub(crate) fn is_progress_stall(error: &NetworkError) -> bool {
    matches!(error, NetworkError::Protocol(message) if *message == PROGRESS_STALL)
}

#[cfg(test)]
mod body_boundary_regression {
    use super::*;
    #[tokio::test]
    async fn both_readers_accept_the_advertised_body_limit() {
        let frame = pdu::encode(&Pdu::PData(crate::pdu::PData {
            pdvs: vec![crate::pdu::Pdv {
                context_id: 1,
                is_command: false,
                is_last: true,
                data: vec![0; MAX_PDU_SIZE as usize - 6].into(),
            }],
        }))
        .unwrap();
        assert_eq!(frame.len(), MAX_PDU_SIZE as usize + HEADER_LEN);
        assert!(read_pdu(&mut &frame[..]).await.unwrap().is_some());
        assert!(PduReader::new()
            .read_pdu(&mut &frame[..])
            .await
            .unwrap()
            .is_some());
    }

    fn data_pdu(context_id: u8, is_last: bool, byte: u8) -> Pdu {
        Pdu::PData(pdu::PData {
            pdvs: vec![pdu::Pdv {
                context_id,
                is_command: false,
                is_last,
                data: vec![byte; 4].into(),
            }],
        })
    }

    #[tokio::test]
    async fn spooling_coalesces_ready_pdus_until_the_dataset_ends() {
        let (mut client, mut server) = tokio::io::duplex(4096);
        for pdu in [
            data_pdu(1, false, 1),
            data_pdu(1, false, 2),
            data_pdu(1, true, 3),
            data_pdu(1, true, 4),
        ] {
            write_pdu(&mut client, &pdu).await.unwrap();
        }
        let mut reader = PduReader::new();
        let Some(Pdu::PData(mut batch)) = reader.read_pdu(&mut server).await.unwrap() else {
            panic!("expected P-DATA");
        };
        reader.coalesce_dataset(&mut server, &mut batch);
        assert_eq!(
            batch.pdvs.iter().map(|pdv| pdv.data[0]).collect::<Vec<_>>(),
            [1, 2, 3]
        );
        assert!(batch.pdvs[2].is_last);
        assert_eq!(
            reader.read_pdu(&mut server).await.unwrap(),
            Some(data_pdu(1, true, 4))
        );
    }

    #[tokio::test]
    async fn spool_lookahead_preserves_interleaving_and_partial_frames() {
        let (mut client, mut server) = tokio::io::duplex(4096);
        let first = data_pdu(1, false, 1);
        let interleaved = data_pdu(3, true, 2);
        let last = data_pdu(1, true, 3);
        let frame = pdu::encode(&last).unwrap();
        let mut reader = PduReader::new();
        write_pdu(&mut client, &first).await.unwrap();
        write_pdu(&mut client, &interleaved).await.unwrap();
        client.write_all(&frame[..8]).await.unwrap();
        let Some(Pdu::PData(mut batch)) = reader.read_pdu(&mut server).await.unwrap() else {
            panic!("expected P-DATA");
        };
        reader.coalesce_dataset(&mut server, &mut batch);
        assert_eq!(batch.pdvs.len(), 1);
        assert_eq!(
            reader.read_pdu(&mut server).await.unwrap(),
            Some(interleaved)
        );
        reader.coalesce_dataset(&mut server, &mut batch);
        assert_eq!(batch.pdvs.len(), 1);
        assert!(reader.has_partial());
        client.write_all(&frame[8..]).await.unwrap();
        assert_eq!(reader.read_pdu(&mut server).await.unwrap(), Some(last));
    }

    #[tokio::test]
    async fn spool_batch_is_bounded_when_more_data_is_ready() {
        let pdu = Pdu::PData(pdu::PData {
            pdvs: vec![pdu::Pdv {
                context_id: 1,
                is_command: false,
                is_last: false,
                data: vec![0; 256 * 1024 - 6].into(),
            }],
        });
        let wire = pdu::encode(&pdu).unwrap().repeat(5);
        let mut stream = wire.as_slice();
        let mut reader = PduReader::new();
        let Some(Pdu::PData(mut batch)) = reader.read_pdu(&mut stream).await.unwrap() else {
            panic!("expected P-DATA");
        };
        reader.coalesce_dataset(&mut stream, &mut batch);
        assert_eq!(batch.pdvs.len(), 4);
        assert_eq!(reader.read_pdu(&mut stream).await.unwrap(), Some(pdu));
    }
}

/// Options applied to a TCP connection (§11.2).
#[derive(Debug, Clone)]
pub struct TcpOptions {
    /// Disable Nagle's algorithm (default on).
    pub nodelay: bool,
    /// `SO_SNDBUF`, when set.
    pub send_buffer_size: Option<u32>,
    /// `SO_RCVBUF`, when set.
    pub receive_buffer_size: Option<u32>,
}

impl Default for TcpOptions {
    fn default() -> Self {
        TcpOptions {
            nodelay: true,
            send_buffer_size: None,
            receive_buffer_size: None,
        }
    }
}

/// The error behind [`NetworkError::WriteTimedOut`].
///
/// The wrapper hands it out as an `io::Error` (the `AsyncWrite` contract) and
/// [`NetworkError::from`] recognises it by type, so no message is parsed.
#[derive(Debug, Clone, Copy)]
pub(crate) struct WriteTimeout {
    pub(crate) timeout_ms: u64,
}

impl std::fmt::Display for WriteTimeout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "socket write timed out after {} ms", self.timeout_ms)
    }
}

impl std::error::Error for WriteTimeout {}

fn write_timeout_error(timeout_ms: u64) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::TimedOut, WriteTimeout { timeout_ms })
}

/// Bounds every socket write of one connection by `timeout` (§11.4).
///
/// A peer can complete association negotiation and then stop reading: without a
/// bound, the next PDU write parks the connection task and its `max_clients`
/// slot forever. This wrapper sits under every write path (`write_pdu`,
/// `write_pdus`, the streamed C-STORE writer, releases and aborts), so there is
/// a single place that enforces the limit.
///
/// The deadline is per stalled write: every completed write restarts it, so a
/// slow but progressing transfer is never cut off. Once a write times out the
/// stream stays failed — the peer is out of step with the byte stream and
/// nothing may be written after a partial PDU.
pub struct TimedWriter<S> {
    inner: S,
    timeout: Option<Duration>,
    /// When the write that is currently parked started; cleared on progress.
    stalled_since: Option<tokio::time::Instant>,
    timer: Option<std::pin::Pin<Box<tokio::time::Sleep>>>,
    /// `Some(ms)` once a write timed out: every later write reports the same
    /// failure instead of resynchronising on a half-written PDU.
    timed_out: Option<u64>,
}

impl<S> TimedWriter<S> {
    pub fn new(inner: S, timeout: Option<Duration>) -> Self {
        TimedWriter {
            inner,
            timeout,
            stalled_since: None,
            timer: None,
            timed_out: None,
        }
    }

    /// The inner stream (tests unwrap it to inspect what was written).
    pub fn get_ref(&self) -> &S {
        &self.inner
    }

    /// The stream with its writes unbounded again.
    pub fn into_inner(self) -> S {
        self.inner
    }

    /// Polls one inner write attempt, arming the deadline when it parks.
    fn poll_bounded<T>(
        &mut self,
        cx: &mut std::task::Context<'_>,
        mut attempt: impl FnMut(
            &mut S,
            &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<T>>,
    ) -> std::task::Poll<std::io::Result<T>> {
        let Some(timeout) = self.timeout else {
            return attempt(&mut self.inner, cx);
        };
        if let Some(ms) = self.timed_out {
            return std::task::Poll::Ready(Err(write_timeout_error(ms)));
        }
        match attempt(&mut self.inner, cx) {
            std::task::Poll::Ready(result) => {
                // progress (or a final result): the next write gets a new clock
                self.stalled_since = None;
                self.timer = None;
                std::task::Poll::Ready(result)
            }
            std::task::Poll::Pending => {
                let since = match self.stalled_since {
                    Some(since) => since,
                    None => {
                        let now = tokio::time::Instant::now();
                        self.stalled_since = Some(now);
                        now
                    }
                };
                if self.timer.is_none() {
                    self.timer = Some(Box::pin(tokio::time::sleep_until(since + timeout)));
                }
                let expired = {
                    let timer = self.timer.as_mut().expect("armed just above");
                    std::future::Future::poll(timer.as_mut(), cx).is_ready()
                };
                if expired {
                    let timeout_ms = timeout.as_millis() as u64;
                    self.timed_out = Some(timeout_ms);
                    return std::task::Poll::Ready(Err(write_timeout_error(timeout_ms)));
                }
                std::task::Poll::Pending
            }
        }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for TimedWriter<S> {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        // Only writes are bounded: an idle association may stay quiet forever
        // (§11.4 leaves reads to `progress_timeout`/`request_timeout`).
        std::pin::Pin::new(&mut self.get_mut().inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for TimedWriter<S> {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        self.get_mut().poll_bounded(cx, |inner, cx| {
            std::pin::Pin::new(inner).poll_write(cx, buf)
        })
    }

    fn poll_write_vectored(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        bufs: &[std::io::IoSlice<'_>],
    ) -> std::task::Poll<std::io::Result<usize>> {
        self.get_mut().poll_bounded(cx, |inner, cx| {
            std::pin::Pin::new(inner).poll_write_vectored(cx, bufs)
        })
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        self.get_mut()
            .poll_bounded(cx, |inner, cx| std::pin::Pin::new(inner).poll_flush(cx))
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

/// Reads one PDU frame from an async stream (§11.2).
///
/// Returns `Ok(None)` on a clean end of stream before any header byte, which
/// the engine treats as a peer close (§11.1).
pub async fn read_pdu<R: AsyncRead + Unpin>(reader: &mut R) -> Result<Option<Pdu>> {
    let mut header = [0u8; HEADER_LEN];
    // a clean EOF before the first byte is a normal close
    match reader.read_exact(&mut header[..1]).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(NetworkError::Io(e)),
    }
    reader
        .read_exact(&mut header[1..])
        .await
        .map_err(NetworkError::Io)?;

    let length = u32::from_be_bytes([header[2], header[3], header[4], header[5]]);
    // The negotiated maximum limits the variable field, excluding the header.
    if length > MAX_PDU_SIZE {
        return Err(NetworkError::protocol(
            "PDU exceeds the 262144-byte receive limit",
        ));
    }
    // One allocation sized from the validated length field, then read the body
    // straight into it: no intermediate zero-initialised copy (§11.2). The
    // MAX_PDU_SIZE check above keeps a peer from requesting a huge allocation.
    let mut frame = vec![0u8; HEADER_LEN + length as usize];
    frame[..HEADER_LEN].copy_from_slice(&header);
    reader
        .read_exact(&mut frame[HEADER_LEN..])
        .await
        .map_err(NetworkError::Io)?;

    // Hand the frame over as `Bytes` so PDVs share it instead of copying.
    pdu::decode_bytes(bytes::Bytes::from(frame)).map(Some)
}

/// Cancel-safe PDU framer.
///
/// [`read_pdu`] keeps its progress in the future, so a `select!` that drops the
/// future after it consumed part of a frame loses those bytes and the next call
/// resynchronises in the middle of a PDU. This keeps the received bytes in the
/// struct instead: dropping the future only loses an *attempt*, never data.
#[derive(Debug)]
pub struct PduReader {
    buf: bytes::BytesMut,
    deferred: Option<Result<Pdu>>,
    /// The largest PDU variable field this side will accept: the configured
    /// (clamped) `max_pdu_length` we advertised as Maximum-length-received.
    max_pdu: u32,
    /// Bounds one socket read that starts with a frame partly buffered (§11.4).
    ///
    /// A peer that sends half a PDU header and then stops would otherwise park
    /// the association inside a socket read that never returns. The bound is per
    /// read, so a slow but progressing frame is never cut off, and the first
    /// read of an idle association stays unbounded.
    progress_timeout: Option<Duration>,
}

/// Bytes reserved when the frame buffer has no spare capacity.
///
/// One read's worth: the buffer then grows by doubling from here, so a large
/// PDU costs a handful of reallocations instead of one per `read` chunk.
const FRAME_GROWTH: usize = 8 * 1024;

impl Default for PduReader {
    fn default() -> Self {
        Self::new()
    }
}

impl PduReader {
    pub fn new() -> Self {
        PduReader {
            buf: bytes::BytesMut::new(),
            deferred: None,
            max_pdu: MAX_PDU_SIZE,
            progress_timeout: None,
        }
    }

    /// A framer that rejects frames above the locally configured receive limit.
    ///
    /// `max_pdu` is the value the association advertises as
    /// Maximum-length-received (already clamped by
    /// [`crate::pdu::clamp_max_pdu_length`]), so the receiver accepts exactly
    /// what it promised and rejects anything larger as a protocol error.
    pub fn with_max_pdu(max_pdu: u32) -> Self {
        PduReader {
            buf: bytes::BytesMut::new(),
            deferred: None,
            max_pdu,
            progress_timeout: None,
        }
    }

    /// Bounds each read that starts with a partial frame already buffered.
    ///
    /// On expiry the read fails with [`PROGRESS_STALL`]; a caller that ends the
    /// association on it must send A-ABORT (§11.4). `None` leaves reads
    /// unbounded, which is what the SCP's own `progress_timeout` wrapper wants.
    pub(crate) fn with_progress_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.progress_timeout = timeout;
        self
    }

    /// Reads one PDU, buffering across cancellation (§11.2, review #13).
    ///
    /// Each read fills the buffer's spare capacity directly, so a PDU is read
    /// once instead of through a fixed-size chunk that is copied into `buf`.
    pub async fn read_pdu<R: AsyncRead + Unpin>(&mut self, reader: &mut R) -> Result<Option<Pdu>> {
        if let Some(pdu) = self.deferred.take() {
            return pdu.map(Some);
        }
        loop {
            if let Some(pdu) = self.take_frame()? {
                return Ok(Some(pdu));
            }
            // The bytes of a partly received frame are in flight: bound the read
            // that waits for the rest of it (§11.4).
            let partial = !self.buf.is_empty();
            if self.buf.capacity() == self.buf.len() {
                self.buf.reserve(FRAME_GROWTH);
            }
            // `read_buf` is cancel safe: a dropped future consumes nothing, so
            // the partial frame in `buf` stays valid. It appends into the spare
            // capacity, so the received bytes are never copied a second time.
            let read = reader.read_buf(&mut self.buf);
            let n = match self.progress_timeout {
                Some(limit) if partial => match tokio::time::timeout(limit, read).await {
                    Ok(result) => result,
                    Err(_) => return Err(progress_stall_error()),
                },
                _ => read.await,
            }
            .map_err(NetworkError::Io)?;
            if n == 0 {
                if self.buf.is_empty() {
                    return Ok(None);
                }
                return Err(NetworkError::Io(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "early eof inside a PDU frame",
                )));
            }
        }
    }

    /// Combine ready fragments of the same unfinished dataset before offloading
    /// the spool writes. Never wait for a PDU just to make a larger batch.
    pub(crate) fn coalesce_dataset<R: AsyncRead + Unpin>(
        &mut self,
        reader: &mut R,
        batch: &mut pdu::PData,
    ) {
        const MAX_BATCH_BYTES: usize = 1024 * 1024;
        const MAX_BATCH_PDUS: usize = 64;
        let [first] = batch.pdvs.as_slice() else {
            return;
        };
        if first.is_command || first.is_last || self.deferred.is_some() {
            return;
        }

        let context = first.context_id;
        let mut bytes = first.data.len();
        for _ in 1..MAX_BATCH_PDUS {
            if bytes >= MAX_BATCH_BYTES {
                break;
            }
            match self.read_pdu(reader).now_or_never() {
                Some(Ok(Some(Pdu::PData(mut next))))
                    if matches!(next.pdvs.as_slice(), [pdv] if !pdv.is_command
                        && pdv.context_id == context
                        && bytes + pdv.data.len() <= MAX_BATCH_BYTES) =>
                {
                    let pdv = next.pdvs.pop().expect("one PDV was checked");
                    bytes += pdv.data.len();
                    let is_last = pdv.is_last;
                    batch.pdvs.push(pdv);
                    if is_last {
                        break;
                    }
                }
                Some(Ok(Some(pdu))) => {
                    self.deferred = Some(Ok(pdu));
                    break;
                }
                Some(Err(error)) => {
                    self.deferred = Some(Err(error));
                    break;
                }
                Some(Ok(None)) | None => break,
            }
        }
    }

    /// Extracts one complete frame from the buffer, if there is one.
    fn take_frame(&mut self) -> Result<Option<Pdu>> {
        if self.buf.len() < HEADER_LEN {
            return Ok(None);
        }
        let length = u32::from_be_bytes([self.buf[2], self.buf[3], self.buf[4], self.buf[5]]);
        // The advertised Maximum-length-received bounds P-DATA only (PS3.8 §9.3.2):
        // an A-ASSOCIATE-AC/RQ carries an item per presentation context and may
        // legitimately be larger than the P-DATA limit. Every other PDU keeps
        // the 256 KiB protocol ceiling (§11.2).
        let limit = if self.buf[0] == 0x04 {
            self.max_pdu
        } else {
            MAX_PDU_SIZE
        };
        if length > limit {
            return Err(NetworkError::protocol(
                "PDU exceeds the configured receive limit",
            ));
        }
        let total = HEADER_LEN + length as usize;
        if self.buf.len() < total {
            return Ok(None);
        }
        let frame = self.buf.split_to(total);
        pdu::decode_bytes(frame.freeze()).map(Some)
    }

    /// Whether a frame has been partly received: bytes are buffered but no
    /// complete PDU is available yet.
    pub(crate) fn has_partial(&self) -> bool {
        self.deferred.is_some() || !self.buf.is_empty()
    }
}

/// Writes one PDU frame to an async stream.
///
/// P-DATA is encoded straight into the frame buffer (no intermediate body
/// `Vec`); a one-shot frame still allocates its output buffer, since the
/// signature takes `&Pdu`. Batched P-DATA goes through [`write_pdus`], which
/// reuses one buffer for every frame of a message.
pub async fn write_pdu<W: AsyncWrite + Unpin>(writer: &mut W, pdu: &Pdu) -> Result<()> {
    let mut bytes = Vec::new();
    pdu::encode_into(pdu, &mut bytes)?;
    writer.write_all(&bytes).await.map_err(NetworkError::from)?;
    writer.flush().await.map_err(NetworkError::from)?;
    Ok(())
}

/// Writes several PDU frames, flushing once (§11.2).
///
/// The whole batch is assembled into one accumulator: control frames are
/// encoded into it and a P-DATA frame contributes only its header bytes, so the
/// PDV values are still written straight from their `Bytes` slices with a
/// vectored write instead of being copied. One accumulator for the batch means
/// assembling a message no longer allocates twice per P-DATA PDU.
pub async fn write_pdus<W: AsyncWrite + Unpin>(writer: &mut W, pdus: &[Pdu]) -> Result<()> {
    let mut batch = PduBatch::default();
    for pdu in pdus {
        batch.push(pdu)?;
    }
    let mut slices = batch.slices();
    write_all_vectored(writer, &mut slices).await?;
    writer.flush().await.map_err(NetworkError::from)?;
    Ok(())
}

/// The zero byte appended after an odd-length PDV value (§11.2).
const PDV_PAD: [u8; 1] = [0];

/// One piece of an assembled batch, in wire order.
enum FramePart<'a> {
    /// A run of `fixed` bytes: a control frame, or a P-DATA/PDV header.
    Fixed { start: usize, len: usize },
    /// A PDV value, borrowed from the caller and never copied.
    Payload(&'a [u8]),
    /// The even-padding byte that follows an odd-length PDV value.
    Pad,
}

/// The fixed bytes of one `write_pdus` batch plus the payload views in order.
///
/// The buffers are allocated by the first [`Self::push`] and then reused for
/// every later frame of the batch (`fixed` and `parts` only grow), so a message
/// assembled here allocates per batch instead of twice per P-DATA PDU. The
/// payload views keep P-DATA zero-copy: the dataset bytes are never moved into
/// `fixed`.
#[derive(Default)]
struct PduBatch<'a> {
    fixed: Vec<u8>,
    parts: Vec<FramePart<'a>>,
}

impl<'a> PduBatch<'a> {
    /// Appends one frame's fixed bytes and records where its payloads go.
    fn push(&mut self, pdu: &'a Pdu) -> Result<()> {
        match pdu {
            Pdu::PData(pdata) => {
                let start = self.fixed.len();
                // type + reserved + 32-bit length, patched once the PDVs are known
                self.fixed
                    .extend_from_slice(&[crate::pdu::PduType::PDataTf as u8, 0, 0, 0, 0, 0]);
                let mut body_len = 0u32;
                for pdv in &pdata.pdvs {
                    body_len += (6 + pdv.data.len() + pdv.data.len() % 2) as u32;
                }
                self.fixed[start + 2..start + 6].copy_from_slice(&body_len.to_be_bytes());
                self.parts.push(FramePart::Fixed {
                    start,
                    len: HEADER_LEN,
                });
                for pdv in &pdata.pdvs {
                    let pad = pdv.data.len() % 2;
                    let value_len = pdv.data.len() + pad + 2;
                    let start = self.fixed.len();
                    self.fixed
                        .extend_from_slice(&(value_len as u32).to_be_bytes());
                    self.fixed.push(pdv.context_id);
                    let mut control = 0u8;
                    if pdv.is_command {
                        control |= 0x01;
                    }
                    if pdv.is_last {
                        control |= 0x02;
                    }
                    self.fixed.push(control);
                    self.parts.push(FramePart::Fixed { start, len: 6 });
                    self.parts.push(FramePart::Payload(pdv.data.as_ref()));
                    if pad == 1 {
                        self.parts.push(FramePart::Pad);
                    }
                }
            }
            _ => {
                let start = self.fixed.len();
                pdu::encode_into(pdu, &mut self.fixed)?;
                self.parts.push(FramePart::Fixed {
                    start,
                    len: self.fixed.len() - start,
                });
            }
        }
        Ok(())
    }

    /// The batch as wire-order slices: fixed runs and borrowed payloads.
    fn slices(&self) -> Vec<std::io::IoSlice<'_>> {
        let mut slices = Vec::with_capacity(self.parts.len());
        for part in &self.parts {
            match part {
                FramePart::Fixed { start, len } => {
                    let end = start + len;
                    slices.push(std::io::IoSlice::new(&self.fixed[*start..end]));
                }
                FramePart::Payload(data) => slices.push(std::io::IoSlice::new(data)),
                FramePart::Pad => slices.push(std::io::IoSlice::new(&PDV_PAD)),
            }
        }
        slices
    }
}

/// `write_vectored` loop that advances across partial writes, keeping each
/// call under the platform IOV limit.
async fn write_all_vectored<W: AsyncWrite + Unpin>(
    writer: &mut W,
    slices: &mut [std::io::IoSlice<'_>],
) -> Result<()> {
    let mut remaining: &mut [std::io::IoSlice<'_>] = slices;
    while !remaining.is_empty() {
        let take = remaining.len().min(1024);
        let written = writer
            .write_vectored(&remaining[..take])
            .await
            .map_err(NetworkError::from)?;
        if written == 0 {
            return Err(NetworkError::Io(std::io::ErrorKind::WriteZero.into()));
        }
        std::io::IoSlice::advance_slices(&mut remaining, written);
    }
    Ok(())
}

/// Applies [`TcpOptions`] to a connected stream.
///
/// Socket buffer sizing is advisory — the kernel may round the value up or cap
/// it — so a refused request is not fatal. It is at least *attempted*: the
/// fields would otherwise be a promise the transport never keeps.
pub fn apply_options(stream: &tokio::net::TcpStream, options: &TcpOptions) -> Result<()> {
    stream
        .set_nodelay(options.nodelay)
        .map_err(NetworkError::Io)?;
    // tokio exposes no SO_SNDBUF/SO_RCVBUF setter, so go through socket2 on the
    // same file descriptor/socket handle
    let socket = socket2::SockRef::from(stream);
    if let Some(size) = options.send_buffer_size {
        let _ = socket.set_send_buffer_size(size as usize);
    }
    if let Some(size) = options.receive_buffer_size {
        let _ = socket.set_recv_buffer_size(size as usize);
    }
    Ok(())
}

/// Derives a DICOM UID from the primary MAC address (UID-05, §11.2).
///
/// Machine identity, mirroring fo-dicom `TryGetNetworkIdentifier`. Purely a
/// utility: nothing in the engine depends on it.
pub fn network_identifier() -> Option<String> {
    // Read the environment / MAC once: the value is constant for the process,
    // so callers do not pay the lookup on every call.
    static IDENTIFIER: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    IDENTIFIER
        .get_or_init(|| {
            // One identity source for the whole crate: append the host MAC to
            // the implementation class UID, as fo-dicom's
            // NetworkManager.TryGetNetworkIdentifier does. (The old hostname
            // hash here disagreed with print_sop's MAC form, §11.1/§3.7.)
            crate::print_sop::try_get_network_identifier(crate::server::IMPLEMENTATION_CLASS_UID)
        })
        .clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::AbortSource;
    use crate::pdu::{Abort, PData, Pdv};
    use tokio::io::duplex;

    #[tokio::test]
    async fn a_stalled_write_returns_a_typed_timeout() {
        // A peer that negotiates and then stops reading used to pin the task
        // inside the write forever. The duplex pair has a tiny buffer, so the
        // large PDU cannot be drained while nobody reads it.
        let (mut client, _unread_peer) = duplex(8);
        let mut writer = TimedWriter::new(&mut client, Some(Duration::from_millis(50)));
        let pdu = Pdu::PData(PData {
            pdvs: vec![Pdv {
                context_id: 1,
                is_command: true,
                is_last: true,
                data: vec![0u8; 4096].into(),
            }],
        });
        let started = std::time::Instant::now();
        let error = write_pdu(&mut writer, &pdu)
            .await
            .expect_err("the peer never reads");
        assert!(
            matches!(error, NetworkError::WriteTimedOut { timeout_ms: 50 }),
            "got {error:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "the write returned promptly instead of waiting for the peer"
        );
        // the stream is out of step after a partial PDU: later writes stay failed
        let again = write_pdu(&mut writer, &Pdu::ReleaseRq).await;
        assert!(matches!(again, Err(NetworkError::WriteTimedOut { .. })));
    }

    #[tokio::test]
    async fn a_normal_write_succeeds_under_the_bound() {
        let (mut client, mut peer) = duplex(4096);
        let mut writer = TimedWriter::new(&mut client, Some(Duration::from_secs(5)));
        let pdu = Pdu::PData(PData {
            pdvs: vec![Pdv {
                context_id: 1,
                is_command: true,
                is_last: true,
                data: vec![7u8; 64].into(),
            }],
        });
        write_pdu(&mut writer, &pdu)
            .await
            .expect("a drained write succeeds");
        assert_eq!(read_pdu(&mut peer).await.unwrap(), Some(pdu));
    }

    #[tokio::test]
    async fn a_write_without_a_timeout_stays_unbounded() {
        let (mut client, _unread_peer) = duplex(8);
        let mut writer = TimedWriter::new(&mut client, None);
        let pdu = Pdu::PData(PData {
            pdvs: vec![Pdv {
                context_id: 1,
                is_command: true,
                is_last: true,
                data: vec![0u8; 1024].into(),
            }],
        });
        // no timeout configured: it parks exactly like the bare stream did
        assert!(
            tokio::time::timeout(Duration::from_millis(50), write_pdu(&mut writer, &pdu))
                .await
                .is_err(),
            "an unbounded write keeps waiting"
        );
    }

    #[test]
    fn a_write_timeout_converts_to_the_typed_error() {
        let error: NetworkError = write_timeout_error(1234).into();
        assert!(
            matches!(error, NetworkError::WriteTimedOut { timeout_ms: 1234 }),
            "got {error:?}"
        );
        // an ordinary IO error keeps its variant
        let plain: NetworkError = std::io::Error::from(std::io::ErrorKind::BrokenPipe).into();
        assert!(matches!(plain, NetworkError::Io(_)));
    }

    #[test]
    fn the_p_data_limit_bounds_p_data_frames_only() {
        // PS3.8 §9.3.2: Maximum-length-received bounds the P-DATA variable
        // field. An A-ASSOCIATE-AC/RQ carries one item per accepted context and
        // may legitimately be larger; rejecting it would break an association
        // with many contexts.
        let mut framer = PduReader::with_max_pdu(16);
        // type 0x02 (A-ASSOCIATE-AC), length 256: larger than the P-DATA limit.
        framer
            .buf
            .extend_from_slice(&[0x02, 0x00, 0x00, 0x00, 0x01, 0x00]);
        framer.buf.extend_from_slice(&[0u8; 32]);
        assert!(
            framer.take_frame().is_ok(),
            "an A-ASSOCIATE-AC above the P-DATA limit is not an overrun"
        );
        assert!(framer.has_partial(), "the half-received frame is in flight");

        // P-DATA above the advertised maximum is still a protocol error.
        let mut framer = PduReader::with_max_pdu(16);
        framer
            .buf
            .extend_from_slice(&[0x04, 0x00, 0x00, 0x00, 0x00, 0x20]);
        framer.buf.extend_from_slice(&[0u8; 32]);
        assert!(matches!(
            framer.take_frame(),
            Err(NetworkError::Protocol(_))
        ));
    }

    #[tokio::test]
    async fn a_cancelled_read_keeps_the_partial_frame() {
        // review #13: the bytes of a half-read PDU must survive the dropped
        // read future, or the next read starts mid-header.
        let (mut sender, mut reader) = duplex(64);
        let wire = pdu::encode(&Pdu::ReleaseRq).unwrap();
        sender.write_all(&wire[..2]).await.unwrap();
        let mut framer = PduReader::new();
        let cancelled = tokio::time::timeout(
            std::time::Duration::from_millis(20),
            framer.read_pdu(&mut reader),
        )
        .await;
        assert!(
            cancelled.is_err(),
            "the read is still waiting for the rest of the frame"
        );

        sender.write_all(&wire[2..]).await.unwrap();
        drop(sender);
        assert_eq!(
            framer.read_pdu(&mut reader).await.unwrap(),
            Some(Pdu::ReleaseRq),
            "the frame is assembled across the cancelled read"
        );
    }

    #[tokio::test]
    async fn two_buffered_pdus_are_returned_in_order() {
        let (mut sender, mut reader) = duplex(4096);
        write_pdu(&mut sender, &Pdu::ReleaseRq).await.unwrap();
        write_pdu(&mut sender, &Pdu::ReleaseRp).await.unwrap();
        drop(sender);
        // one read pulls both frames in; they must come out in order
        let mut framer = PduReader::new();
        assert_eq!(
            framer.read_pdu(&mut reader).await.unwrap(),
            Some(Pdu::ReleaseRq)
        );
        assert_eq!(
            framer.read_pdu(&mut reader).await.unwrap(),
            Some(Pdu::ReleaseRp)
        );
        assert_eq!(
            framer.read_pdu(&mut reader).await.unwrap(),
            None,
            "clean eof after the last frame"
        );
    }

    #[tokio::test]
    async fn a_partly_received_pdu_is_bounded_by_the_progress_timeout() {
        // §11.4: a peer that sends half a PDU and stops must not hold the
        // association; the framer bounds the read that waits for the rest and
        // keeps the received bytes so the frame can still be completed.
        let pdu = Pdu::PData(PData {
            pdvs: vec![Pdv {
                context_id: 1,
                is_command: true,
                is_last: true,
                data: vec![9u8; 10].into(),
            }],
        });
        let wire = pdu::encode(&pdu).unwrap();
        let (mut sender, mut receiver) = duplex(64);
        sender.write_all(&wire[..8]).await.unwrap();
        let mut framer = PduReader::new().with_progress_timeout(Some(Duration::from_millis(50)));
        let error = framer
            .read_pdu(&mut receiver)
            .await
            .expect_err("the rest of the frame never arrives");
        assert!(
            is_progress_stall(&error),
            "the stall is the typed progress error: {error:?}"
        );
        sender.write_all(&wire[8..]).await.unwrap();
        assert_eq!(
            framer.read_pdu(&mut receiver).await.unwrap(),
            Some(pdu),
            "the partly received frame is not lost"
        );
    }

    #[tokio::test]
    async fn a_large_multi_pdv_p_data_frame_is_framed_exactly_as_before() {
        // Reading straight into the buffer's spare capacity must not change
        // framing: a 256 KiB P-DATA with four PDVs keeps its boundaries, context
        // ids, flags and order even when the socket delivers it in small pieces.
        // Each PDV costs 6 bytes of framing (4-byte length, context id, control).
        let last = MAX_PDU_SIZE as usize - (6 * 4 + 8 + 65536 + 65536);
        let pdu = Pdu::PData(PData {
            pdvs: vec![
                Pdv {
                    context_id: 1,
                    is_command: true,
                    is_last: false,
                    data: vec![0x11; 8].into(),
                },
                Pdv {
                    context_id: 1,
                    is_command: false,
                    is_last: false,
                    data: vec![0x22; 65536].into(),
                },
                Pdv {
                    context_id: 3,
                    is_command: false,
                    is_last: false,
                    data: vec![0x33; 65536].into(),
                },
                Pdv {
                    context_id: 3,
                    is_command: false,
                    is_last: true,
                    data: vec![0x44; last].into(),
                },
            ],
        });
        let wire = pdu::encode(&pdu).unwrap();
        assert_eq!(
            wire.len(),
            HEADER_LEN + MAX_PDU_SIZE as usize,
            "the frame fills the receive ceiling"
        );
        let (mut sender, mut receiver) = duplex(4096);
        let writer = tokio::spawn(async move {
            sender.write_all(&wire).await.unwrap();
        });
        let mut framer = PduReader::with_max_pdu(MAX_PDU_SIZE);
        assert_eq!(framer.read_pdu(&mut receiver).await.unwrap(), Some(pdu));
        writer.await.unwrap();
    }

    #[tokio::test]
    async fn writes_and_reads_a_release_pdu() {
        let (mut client, mut server) = duplex(1024);
        write_pdu(&mut client, &Pdu::ReleaseRq).await.unwrap();
        let pdu = read_pdu(&mut server).await.unwrap().unwrap();
        assert_eq!(pdu, Pdu::ReleaseRq);
    }

    #[tokio::test]
    async fn writes_and_reads_a_pdata_pdu() {
        let (mut client, mut server) = duplex(4096);
        let pdata = Pdu::PData(PData {
            pdvs: vec![Pdv {
                context_id: 1,
                is_command: true,
                is_last: true,
                data: vec![1, 2, 3, 4].into(),
            }],
        });
        write_pdu(&mut client, &pdata).await.unwrap();
        assert_eq!(read_pdu(&mut server).await.unwrap().unwrap(), pdata);
    }

    #[tokio::test]
    async fn write_pdus_batches_several_frames_into_one_write() {
        let (mut client, mut server) = duplex(4096);
        let first = Pdu::PData(PData {
            pdvs: vec![Pdv {
                context_id: 1,
                is_command: true,
                is_last: false,
                data: vec![1, 2, 3, 4].into(),
            }],
        });
        let second = Pdu::PData(PData {
            pdvs: vec![Pdv {
                context_id: 1,
                is_command: false,
                is_last: true,
                data: vec![5, 6].into(),
            }],
        });
        write_pdus(&mut client, &[first.clone(), second.clone()])
            .await
            .unwrap();
        assert_eq!(read_pdu(&mut server).await.unwrap().unwrap(), first);
        assert_eq!(read_pdu(&mut server).await.unwrap().unwrap(), second);
    }

    #[tokio::test]
    async fn write_pdus_matches_the_encoded_bytes_with_odd_padding() {
        let pdata = Pdu::PData(PData {
            pdvs: vec![
                Pdv {
                    context_id: 1,
                    is_command: true,
                    is_last: false,
                    data: vec![1, 2, 3].into(),
                },
                Pdv {
                    context_id: 2,
                    is_command: false,
                    is_last: true,
                    data: vec![4, 5, 6, 7].into(),
                },
            ],
        });
        let pdus = vec![pdata, Pdu::ReleaseRq];
        let mut expected = Vec::new();
        for pdu in &pdus {
            pdu::encode_into(pdu, &mut expected).unwrap();
        }

        let (mut client, mut server) = duplex(4096);
        write_pdus(&mut client, &pdus).await.unwrap();
        let mut got = vec![0u8; expected.len()];
        server.read_exact(&mut got).await.unwrap();
        assert_eq!(
            got, expected,
            "vectored P-DATA is byte-identical to encode_into"
        );
    }

    #[tokio::test]
    async fn a_p_data_batch_reuses_one_buffer_and_matches_per_frame_encoding() {
        // B24: assembling a message used to allocate twice per P-DATA PDU (a
        // header array and a slice list). One batch now keeps one fixed-byte
        // buffer and one part list for every frame. The bytes must not change:
        // the reference below still encodes each frame into a *fresh* buffer.
        let pdus = vec![
            Pdu::PData(PData {
                pdvs: vec![
                    Pdv {
                        context_id: 1,
                        is_command: true,
                        is_last: false,
                        data: vec![1, 2, 3].into(),
                    },
                    Pdv {
                        context_id: 2,
                        is_command: false,
                        is_last: false,
                        data: vec![4, 5, 6, 7].into(),
                    },
                ],
            }),
            Pdu::PData(PData {
                pdvs: vec![Pdv {
                    context_id: 2,
                    is_command: false,
                    is_last: true,
                    data: vec![8].into(),
                }],
            }),
        ];

        let mut expected = Vec::new();
        for pdu in &pdus {
            let mut frame = Vec::new();
            pdu::encode_into(pdu, &mut frame).unwrap();
            expected.extend_from_slice(&frame);
        }

        let mut batch = PduBatch::default();
        batch.push(&pdus[0]).unwrap();
        let fixed_after_first = batch.fixed.capacity();
        let parts_after_first = batch.parts.capacity();
        batch.push(&pdus[1]).unwrap();
        assert!(
            batch.fixed.capacity() >= fixed_after_first,
            "the fixed-byte buffer keeps its allocation across PDUs"
        );
        assert!(
            batch.parts.capacity() >= parts_after_first,
            "the part list keeps its allocation across PDUs"
        );

        let mut got = Vec::new();
        for slice in batch.slices() {
            got.extend_from_slice(&slice);
        }
        assert_eq!(
            got, expected,
            "the batch is byte-identical to encoding each frame into a new buffer"
        );
    }

    #[tokio::test]
    async fn writes_and_reads_an_abort() {
        let (mut client, mut server) = duplex(1024);
        let abort = Pdu::Abort(Abort {
            source: AbortSource::Provider,
            reason: 0,
        });
        write_pdu(&mut client, &abort).await.unwrap();
        assert_eq!(read_pdu(&mut server).await.unwrap().unwrap(), abort);
    }

    #[tokio::test]
    async fn clean_eof_reports_none() {
        let (client, mut server) = duplex(64);
        drop(client);
        assert!(
            read_pdu(&mut server).await.unwrap().is_none(),
            "peer close is not an error"
        );
    }

    #[tokio::test]
    async fn truncated_pdu_is_an_io_error() {
        let (mut client, mut server) = duplex(64);
        // header claims 100 body bytes but the peer closes early
        client
            .write_all(&[0x05, 0x00, 0x00, 0x00, 0x00, 100])
            .await
            .unwrap();
        drop(client);
        match read_pdu(&mut server).await {
            Err(NetworkError::Io(e)) => assert_eq!(e.kind(), std::io::ErrorKind::UnexpectedEof),
            other => panic!("expected Io error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_pdu_at_the_advertised_max_is_accepted() {
        // `encode_associate` never advertises more than MAX_PDU_SIZE, so a peer
        // may legitimately send a body of exactly that size, plus its header.
        let (mut client, mut server) = duplex(2 * MAX_PDU_SIZE as usize);
        let body_len = MAX_PDU_SIZE;
        let mut frame = vec![0x04, 0x00];
        frame.extend_from_slice(&body_len.to_be_bytes());
        let pdv_len = body_len - 4;
        frame.extend_from_slice(&pdv_len.to_be_bytes());
        frame.extend_from_slice(&[0x01, 0x03]); // context 1, command + last
        frame.resize(HEADER_LEN + body_len as usize, 0x00);
        client.write_all(&frame).await.unwrap();

        match read_pdu(&mut server)
            .await
            .expect("a PDU at the advertised maximum is accepted")
        {
            Some(Pdu::PData(pdata)) => {
                assert_eq!(pdata.pdvs.len(), 1);
                assert_eq!(pdata.pdvs[0].data.len(), (pdv_len - 2) as usize);
            }
            other => panic!("expected PData, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_truncated_frame_at_eof_is_an_io_error() {
        // A header claims 100 bytes but the peer sends 10 and closes: the
        // framer must report an EOF inside a frame, not parse garbage.
        let (mut client, mut server) = duplex(64);
        let mut frame = vec![0x04, 0x00, 0x00, 0x00, 0x00, 100];
        frame.extend_from_slice(&[0x00; 4]);
        client.write_all(&frame).await.unwrap();
        drop(client);

        // the cancel-safe framer is what the associations use
        match PduReader::new().read_pdu(&mut server).await {
            Err(NetworkError::Io(error)) => {
                assert_eq!(error.kind(), std::io::ErrorKind::UnexpectedEof)
            }
            other => panic!("expected an early-EOF error, got {other:?}"),
        }
    }

    #[test]
    fn a_dataset_that_cannot_be_decoded_is_an_io_error() {
        // the deflated syntax inflates first: garbage fails there, and the
        // decoder reports it as an IO error rather than a panic
        let syntax =
            radicom::model::transfer_syntax::syntaxes::DEFLATED_EXPLICIT_VR_LITTLE_ENDIAN.clone();
        let error = crate::message::decode_dataset(&[0xFF; 8], &syntax)
            .expect_err("garbage is not a deflate stream");
        assert!(matches!(error, NetworkError::Io(_)), "got {error:?}");

        // a truncated implicit command set is tolerated by the lenient parser
        let _ = crate::message::decode_command(&[0x08, 0x00, 0x00]);
    }

    #[tokio::test]
    async fn oversized_pdu_is_a_protocol_error() {
        // 0x00040001 is above the largest value this side ever advertises, so
        // rejecting it is not a false claim about our own capacity.
        let (mut client, mut server) = duplex(64);
        client
            .write_all(&[0x05, 0x00, 0x00, 0x04, 0x00, 0x01])
            .await
            .unwrap();
        match read_pdu(&mut server).await {
            Err(NetworkError::Protocol(message)) => {
                assert!(message.contains("262144"), "got {message}")
            }
            other => panic!("expected Protocol error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_configured_receive_limit_rejects_a_larger_pdu() {
        // E: the receive limit is the locally configured max_pdu_length, not the
        // 262144 constant. A framer configured for 64 bytes must reject a frame
        // whose variable field is 65 bytes, before allocating the body.
        let (mut client, mut server) = duplex(64);
        client
            .write_all(&[0x04, 0x00, 0x00, 0x00, 0x00, 65])
            .await
            .unwrap();
        match PduReader::with_max_pdu(64).read_pdu(&mut server).await {
            Err(NetworkError::Protocol(message)) => {
                assert!(message.contains("receive limit"), "got {message}")
            }
            other => panic!("expected Protocol error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn several_pdus_are_read_in_sequence() {
        let (mut client, mut server) = duplex(4096);
        write_pdu(&mut client, &Pdu::ReleaseRq).await.unwrap();
        write_pdu(&mut client, &Pdu::ReleaseRp).await.unwrap();
        assert_eq!(
            read_pdu(&mut server).await.unwrap().unwrap(),
            Pdu::ReleaseRq
        );
        assert_eq!(
            read_pdu(&mut server).await.unwrap().unwrap(),
            Pdu::ReleaseRp
        );
    }

    #[tokio::test]
    async fn absurd_length_field_is_rejected_before_allocating() {
        // a peer-declared 4 GiB body must be rejected by the MAX_PDU_SIZE
        // gate before any buffer is sized from it, not allocated then filled.
        let (mut client, mut server) = duplex(64);
        client
            .write_all(&[0x04, 0x00, 0xFF, 0xFF, 0xFF, 0xFF])
            .await
            .unwrap();
        match read_pdu(&mut server).await {
            Err(NetworkError::Protocol(message)) => {
                assert!(message.contains("262144"), "got {message}")
            }
            other => panic!("expected a Protocol error, got {other:?}"),
        }
    }

    #[test]
    fn tcp_options_default_to_nodelay() {
        let options = TcpOptions::default();
        assert!(options.nodelay);
        assert!(options.send_buffer_size.is_none());
        assert!(options.receive_buffer_size.is_none());
    }

    #[tokio::test]
    async fn socket_buffer_sizes_reach_the_socket() {
        // the options used to be dropped on the floor. Read the values
        // back from the descriptor itself: shrink by a factor the kernel cannot
        // round back up to the default, so an ignored request is visible.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accept = tokio::spawn(async move { listener.accept().await.unwrap().0 });
        let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let _peer = accept.await.unwrap();

        let socket = socket2::SockRef::from(&stream);
        let default_send = socket.send_buffer_size().unwrap();
        let default_recv = socket.recv_buffer_size().unwrap();
        let options = TcpOptions {
            nodelay: true,
            send_buffer_size: Some((default_send / 4) as u32),
            receive_buffer_size: Some((default_recv / 4) as u32),
        };
        apply_options(&stream, &options).unwrap();

        assert!(
            socket.send_buffer_size().unwrap() < default_send,
            "SO_SNDBUF is still the OS default of {default_send}"
        );
        assert!(
            socket.recv_buffer_size().unwrap() < default_recv,
            "SO_RCVBUF is still the OS default of {default_recv}"
        );
    }

    #[test]
    fn network_identifier_is_stable_across_calls() {
        // the value is process-constant, so caching it must not change it.
        assert_eq!(network_identifier(), network_identifier());
    }

    #[test]
    fn network_identifier_is_a_valid_uid_shape() {
        // depends on the environment; only the shape is asserted
        if let Some(uid) = network_identifier() {
            assert!(
                uid.starts_with(crate::server::IMPLEMENTATION_CLASS_UID),
                "the identifier appends the MAC to the implementation class UID, got {uid}"
            );
            assert!(uid.len() <= 64, "UIDs are at most 64 characters");
            assert!(!uid.contains(".."), "no empty components");
        }
    }
}
