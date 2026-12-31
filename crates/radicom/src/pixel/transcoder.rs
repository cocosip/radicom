//! Transcoder (TR-01..03).
//!
//! Decides how to move pixel data between transfer syntaxes, resolves codecs
//! lazily through the global registry, and keeps the lossy-compression
//! bookkeeping correct. Codecs themselves never live here.

use crate::error::{CodecError, Error};
use crate::model::buffer::SharedBuffer;
use crate::model::dataset::Dataset;
use crate::model::item::DicomItem;
use crate::model::tag::Tag;
use crate::model::transfer_syntax::TransferSyntax;
use crate::model::vr::Vr;
use crate::pixel::codec::{codec_registry, Codec, CodecParams};
use crate::pixel::overlay::extract_overlays;
use crate::pixel::overlay::OverlayData;
use crate::pixel::{PixelData, PixelDataRef, PixelDataVrMode, PIXEL_DATA};
use std::sync::Arc;

/// `(0028,2110)` Lossy Image Compression.
pub const LOSSY_IMAGE_COMPRESSION: Tag = Tag::LOSSY_IMAGE_COMPRESSION;
/// `(0028,2112)` Lossy Image Compression Ratio.
pub const LOSSY_IMAGE_COMPRESSION_RATIO: Tag = Tag::LOSSY_IMAGE_COMPRESSION_RATIO;
/// `(0028,2114)` Lossy Image Compression Method.
pub const LOSSY_IMAGE_COMPRESSION_METHOD: Tag = Tag::LOSSY_IMAGE_COMPRESSION_METHOD;

/// Moves pixel data from one transfer syntax to another (TR-01).
#[derive(Debug, Clone)]
pub struct Transcoder {
    from: Arc<TransferSyntax>,
    to: Arc<TransferSyntax>,
    in_params: Option<CodecParams>,
    out_params: Option<CodecParams>,
    pixel_data_read_mode: PixelDataVrMode,
    pixel_data_write_mode: PixelDataVrMode,
}

impl Transcoder {
    /// Builds a transcoder; codecs are resolved lazily at use time.
    /// Omitted parameters use the codec's defaults; `Some(CodecParams::None)`
    /// explicitly passes no parameters.
    ///
    /// Reads are tolerant (`Compatible`) and writes are standard (`Standard`):
    /// non-conformant input VRs are warned about, never refused, while output
    /// follows PS3.5 §8.2 (go-dicom's default read/write VR modes).
    pub fn new(
        from: Arc<TransferSyntax>,
        to: Arc<TransferSyntax>,
        in_params: Option<CodecParams>,
        out_params: Option<CodecParams>,
    ) -> Self {
        Transcoder {
            from,
            to,
            in_params,
            out_params,
            pixel_data_read_mode: PixelDataVrMode::Compatible,
            pixel_data_write_mode: PixelDataVrMode::Standard,
        }
    }

    /// How strictly the input's Pixel Data VR is checked (read rules).
    pub fn with_pixel_data_read_mode(mut self, mode: PixelDataVrMode) -> Self {
        self.pixel_data_read_mode = mode;
        self
    }

    /// The VR mode used for encapsulated output.
    ///
    /// `Compatible` reproduces the `OW` fragments of fo-dicom 5.x for
    /// byte-for-byte identical files; `Standard` is the default.
    pub fn with_pixel_data_write_mode(mut self, mode: PixelDataVrMode) -> Self {
        self.pixel_data_write_mode = mode;
        self
    }

    /// Selects the encapsulated Pixel Data **write** VR mode, like go-dicom's
    /// `WithStrictDICOMVR`: `true` is `Standard` (`OB`), `false` is
    /// `Compatible` (legacy fo-dicom 5.x `OW` above 8 bits).
    ///
    /// Only output changes. Reading keeps [`Self::with_pixel_data_read_mode`]
    /// (tolerant by default), so strict output never refuses a legacy `OW`
    /// input.
    pub fn with_strict_dicom_vr(mut self, strict: bool) -> Self {
        self.pixel_data_write_mode = if strict {
            PixelDataVrMode::Standard
        } else {
            PixelDataVrMode::Compatible
        };
        self
    }

    /// The source transfer syntax of this transcoder.
    pub fn from_syntax(&self) -> &TransferSyntax {
        &self.from
    }

    /// The target transfer syntax of this transcoder.
    pub fn to_syntax(&self) -> &TransferSyntax {
        &self.to
    }

    /// Transcodes a dataset, returning a new one (decision table).
    ///
    /// The input is never mutated: every path works on a clone.
    pub fn transcode_dataset(&self, ds: &Dataset) -> Result<Dataset, Error> {
        if !ds.contains(&PIXEL_DATA) {
            let mut out = ds.clone();
            out.set_transfer_syntax(self.to.clone());
            return Ok(out);
        }
        self.validate_pixel_data_read(ds)?;
        let mut out = if !self.from.is_encapsulated() {
            // Native sources need one owned copy because overlay extraction
            // rewrites metadata in place. Encapsulated sources only read the
            // input, so no extra whole-dataset clone is made for them.
            let mut source = ds.clone();
            extract_overlays(&mut source)?;
            if !self.to.is_encapsulated() {
                let frames = self.read_frames(&source)?;
                source.set_transfer_syntax(self.to.clone());
                source.remove(PIXEL_DATA);
                source.remove(Tag::NUMBER_OF_FRAMES);
                let mut pixel = PixelData::create_new(&mut source)?;
                for frame in frames {
                    pixel.add_frame_buffer(frame)?;
                }
                source
            } else {
                self.encode_dataset(&source)?
            }
        } else if !self.to.is_encapsulated() {
            self.decode_to_uncompressed(ds)?
        } else {
            match self.decode_encode_fused(ds)? {
                Some(out) => out,
                None => self.encode_dataset(&self.decode_to_uncompressed(ds)?)?,
            }
        };
        out.set_transfer_syntax(self.to.clone());
        // (7FE0,0001)/(7FE0,0002) describe the *original* fragment layout, and
        // the rewrite always builds a fresh basic offset table, so a stale
        // extended table would point at the wrong fragments. Both are optional
        // (PS3.3 C.7.6.3), so drop them instead of writing wrong offsets.
        out.remove(Tag::EXTENDED_OFFSET_TABLE);
        out.remove(Tag::EXTENDED_OFFSET_TABLE_LENGTHS);
        // (0028,2110) marks the output lossy when the target syntax compresses
        // with loss (PS3.3 C.7.6.4; fo-dicom Transcoder write-lossy bookkeeping).
        if self.to.is_lossy() {
            // Only a lossy target needs the original uncompressed size; a
            // lossless rewrite must not reject a decodable-but-nonconformant
            // allocation (e.g. BitsAllocated not a multiple of 8).
            let original_bytes = PixelDataRef::from_dataset(ds)?.uncompressed_frame_size()?;
            // Materialising one encoded frame is not free either (a 1-bit frame
            // is re-aligned on read).
            let encoded_bytes = PixelDataRef::from_dataset(&out)?.get_frame(0)?.size();
            let method = self.to.lossy_compression_method().unwrap_or("UNKNOWN");
            Self::mark_lossy(&mut out, method, original_bytes, encoded_bytes);
        }
        Ok(out)
    }

    /// Convenience: transcode and clone a file (TR-03).
    pub fn transcode_file(
        &self,
        file: &crate::io::file::DicomFile,
    ) -> Result<crate::io::file::DicomFile, Error> {
        let dataset = self.transcode_dataset(&file.dataset)?;
        let mut out = file.clone();
        out.dataset = dataset;
        // the meta group's transfer syntax is refreshed on save
        out.file_meta
            .insert_str(Tag::TRANSFER_SYNTAX_UID, Vr::Ui, self.to.uid());
        Ok(out)
    }

    /// Decodes one frame without mutating the source (TR-02).
    pub fn decode_frame(
        &self,
        ds: &Dataset,
        frame: u32,
    ) -> Result<crate::model::buffer::SharedBuffer, Error> {
        self.validate_pixel_data_read(ds)?;
        if !self.from.is_encapsulated() {
            return PixelDataRef::from_dataset(ds)?.get_frame(frame);
        }
        let codec = codec_registry().get_codec(&self.from)?;
        let bytes = self.read_frame(ds, frame)?;
        let mut source = ds.clone_excluding(&[PIXEL_DATA, Tag::NUMBER_OF_FRAMES]);
        PixelData::create_new(&mut source)?.add_frame_buffer(bytes)?;
        let decoded = self.decode_native(
            &source,
            codec.as_ref(),
            crate::model::transfer_syntax::syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone(),
        )?;
        PixelDataRef::from_dataset(&decoded)?.get_frame(0)
    }

    /// Decodes one frame and retains the pixel metadata supplied by the codec.
    ///
    /// The renderer uses this to decode one frame at a time, and the fused
    /// encapsulated→encapsulated transcode uses it to keep the native
    /// intermediate at a single frame. `None` means the source cannot be split
    /// per frame: a stream codec (e.g. MPEG), an unknown syntax, a single frame,
    /// or an embedded overlay. Callers keep their whole-image path then.
    pub(crate) fn decode_frame_dataset(
        &self,
        ds: &Dataset,
        frame: u32,
    ) -> Result<Option<Dataset>, Error> {
        // Independently encoded image frames can be submitted in isolation.
        // Stream codecs (e.g. MPEG) and custom codecs keep the original input.
        use crate::uids::*;
        if !ds.contains(&PIXEL_DATA)
            || !matches!(
                self.from.uid(),
                JPEG_BASELINE8_BIT
                    | JPEG_EXTENDED12_BIT
                    | JPEG_LOSSLESS
                    | JPEG_LOSSLESS_SV1
                    | JPEGLS_LOSSLESS
                    | JPEGLS_NEAR_LOSSLESS
                    | JPEG2000_LOSSLESS
                    | JPEG2000
                    | JPEG2000_MC_LOSSLESS
                    | JPEG2000_MC
                    | HTJ2_K_LOSSLESS
                    | HTJ2_K_LOSSLESS_RPCL
                    | HTJ2_K
                    | RLE_LOSSLESS
            )
            || OverlayData::has_embedded(ds)
        {
            return Ok(None);
        }
        let pixel = PixelDataRef::from_dataset(ds)?;
        if pixel.number_of_frames() <= 1 {
            return Ok(None);
        }
        self.validate_pixel_data_read(ds)?;
        pixel.uncompressed_frame_size()?;
        let codec = codec_registry().get_codec(&self.from)?;
        let bytes = self.read_frame(ds, frame)?;

        // Keep the isolated frame encapsulated: its length is codec-defined.
        let per_frame = Tag::PER_FRAME_FUNCTIONAL_GROUPS_SEQUENCE;
        let mut source = ds.clone_excluding(&[
            PIXEL_DATA,
            Tag::NUMBER_OF_FRAMES,
            per_frame.clone(),
            Tag::EXTENDED_OFFSET_TABLE,
            Tag::EXTENDED_OFFSET_TABLE_LENGTHS,
        ]);
        if let Some(group) = ds
            .try_get_sequence(&per_frame)
            .and_then(|groups| groups.items().get(frame as usize))
        {
            source.insert_sequence(per_frame).push(group.clone());
        }
        PixelData::create_new(&mut source)?.add_frame_buffer(bytes)?;
        self.decode_native(
            &source,
            codec.as_ref(),
            crate::model::transfer_syntax::syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone(),
        )
        .map(Some)
    }

    // -- flows ---------------------------------------------------------------

    /// Every frame of `ds` as a zero-copy shared buffer, in order.
    ///
    /// The frame is a window over the dataset's pixel buffer, so no per-frame
    /// `to_vec()` materialisation is needed; `add_frame` copies once into the
    /// output when it is written.
    fn read_frames(&self, ds: &Dataset) -> Result<Vec<SharedBuffer>, Error> {
        let pd = PixelDataRef::from_dataset(ds)?;
        let count = pd.number_of_frames();
        // `NumberOfFrames (0028,0008)` is untrusted metadata: do not reserve
        // `count` slots up front (a u32::MAX count would ask for tens of GB
        // before the first frame is even bounds-checked). `get_frame` fails on
        // the first missing frame, so an absurd count costs one error.
        let mut frames = Vec::new();
        for i in 0..count {
            frames.push(pd.get_frame(i)?);
        }
        Ok(frames)
    }

    /// One frame of `ds` as a zero-copy shared buffer.
    fn read_frame(&self, ds: &Dataset, frame: u32) -> Result<SharedBuffer, Error> {
        PixelDataRef::from_dataset(ds)?.get_frame(frame)
    }

    /// Row 4: preserve the complete codec destination, including pixel metadata.
    fn encode_dataset(&self, ds: &Dataset) -> Result<Dataset, Error> {
        let codec = codec_registry().get_codec(&self.to)?;
        let mut encoded = ds.clone();
        encoded.set_transfer_syntax(self.to.clone());
        encoded.remove(PIXEL_DATA);
        encoded.remove(Tag::NUMBER_OF_FRAMES);
        {
            let src = PixelDataRef::from_dataset(ds)?;
            let mut dst =
                PixelData::create_new_with_vr_mode(&mut encoded, self.pixel_data_write_mode)?;
            let params = self
                .out_params
                .clone()
                .unwrap_or_else(|| codec.default_params());
            codec.encode(&src, &mut dst, &params)?;
        }
        Ok(encoded)
    }

    /// Decode the original encapsulated source into a native destination.
    fn decode_to_uncompressed(&self, ds: &Dataset) -> Result<Dataset, Error> {
        let codec = codec_registry().get_codec(&self.from)?;
        // A final native decode uses the destination syntax so `PixelData`
        // chooses the matching VR (implicit VR native Pixel Data is always OW).
        // The encapsulated-target two-pass path keeps the explicit little-endian
        // intermediate its encoder expects.
        let syntax = if self.to.is_encapsulated() {
            crate::model::transfer_syntax::syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone()
        } else {
            self.to.clone()
        };
        let mut decoded = self.decode_native(ds, codec.as_ref(), syntax)?;
        extract_overlays(&mut decoded)?;
        Ok(decoded)
    }

    fn decode_native(
        &self,
        ds: &Dataset,
        codec: &dyn Codec,
        syntax: Arc<TransferSyntax>,
    ) -> Result<Dataset, Error> {
        let mut decoded = ds.clone_excluding(&[PIXEL_DATA, Tag::NUMBER_OF_FRAMES]);
        decoded.set_transfer_syntax(syntax);
        let src = PixelDataRef::from_dataset(ds)?;
        let mut dst = PixelData::create_new(&mut decoded)?;
        let params = self
            .in_params
            .clone()
            .unwrap_or_else(|| codec.default_params());
        codec.decode(&src, &mut dst, &params)?;
        Ok(decoded)
    }

    /// Encapsulated→encapsulated transcode that decodes one frame at a time.
    ///
    /// The two-pass path (`decode_to_uncompressed` then `encode_dataset`) builds
    /// the whole native image (`frames × frame_size`) and encodes it again, so
    /// its peak grows with the frame count: a 496-frame 1024² image needs
    /// ~1 GB just for the intermediate. Feeding the target codec one decoded
    /// frame per call keeps that intermediate at a single frame; codecs already
    /// append to an existing `dst`, so the codec side is unchanged.
    ///
    /// `None` means the source cannot be split per frame, so the caller keeps
    /// the two-pass path.
    fn decode_encode_fused(&self, ds: &Dataset) -> Result<Option<Dataset>, Error> {
        let Some(first) = self.decode_frame_dataset(ds, 0)? else {
            return Ok(None);
        };
        let frames = PixelDataRef::from_dataset(ds)?.number_of_frames();
        // Frame 0 supplies the decoded metadata the target encoder reads, but it
        // carries only its own per-frame functional group. The two-pass path
        // keeps the source's whole group sequence, so restore it here too.
        let mut encoded = first.clone_excluding(&[PIXEL_DATA, Tag::NUMBER_OF_FRAMES]);
        if let Some(groups) = ds.try_get_sequence(&Tag::PER_FRAME_FUNCTIONAL_GROUPS_SEQUENCE) {
            let groups = groups.items().to_vec();
            let target = encoded.insert_sequence(Tag::PER_FRAME_FUNCTIONAL_GROUPS_SEQUENCE);
            for group in groups {
                target.push(group);
            }
        }
        encoded.set_transfer_syntax(self.to.clone());
        let to_codec = codec_registry().get_codec(&self.to)?;
        let params = self
            .out_params
            .clone()
            .unwrap_or_else(|| to_codec.default_params());
        {
            let mut dst =
                PixelData::create_new_with_vr_mode(&mut encoded, self.pixel_data_write_mode)?;
            to_codec.encode(&PixelDataRef::from_dataset(&first)?, &mut dst, &params)?;
            for frame in 1..frames {
                let Some(decoded) = self.decode_frame_dataset(ds, frame)? else {
                    return Ok(None);
                };
                to_codec.encode(&PixelDataRef::from_dataset(&decoded)?, &mut dst, &params)?;
            }
        }
        Ok(Some(encoded))
    }

    /// PS3.5 §8.2 read rules (go-dicom `validatePixelDataReadVR`): encapsulated
    /// Pixel Data is `OB`, and native Pixel Data is `OW` unless it holds at
    /// most 8 bits in an explicit-VR syntax. `Standard` refuses such a dataset;
    /// `Compatible` warns and keeps reading, because a non-conformant VR must
    /// never stop a file from being opened.
    fn validate_pixel_data_read(&self, ds: &Dataset) -> Result<(), Error> {
        let problem = match ds.item(&PIXEL_DATA) {
            Some(DicomItem::Fragments(fragments)) if fragments.vr() == Vr::Ow => {
                Some("encapsulated Pixel Data is OW; PS3.5 8.2 requires OB".to_string())
            }
            Some(DicomItem::Element(element)) if element.vr() == Vr::Ob => {
                let syntax = ds.transfer_syntax();
                let bits = ds.get_or(crate::pixel::BITS_ALLOCATED, 8u16);
                if !syntax.is_explicit_vr() && !syntax.is_encapsulated() {
                    Some(
                        "native Pixel Data is OB under Implicit VR; PS3.5 8.2 requires OW"
                            .to_string(),
                    )
                } else if bits > 8 {
                    Some(format!(
                        "native Pixel Data is OB with {bits} bits allocated; PS3.5 8.2 requires OW"
                    ))
                } else {
                    None
                }
            }
            _ => None,
        };
        match problem {
            Some(message) if self.pixel_data_read_mode == PixelDataVrMode::Standard => {
                Err(crate::pixel::pixel_err(message))
            }
            Some(message) => {
                tracing::warn!(
                    target: crate::logging::targets::CODEC,
                    "{message}; reading anyway (compatible mode)"
                );
                Ok(())
            }
            None => Ok(()),
        }
    }

    /// Records lossy compression on `out`, given the original and
    /// encoded first-frame sizes.
    pub fn mark_lossy(out: &mut Dataset, method: &str, original_bytes: u64, encoded_bytes: u64) {
        out.insert_str(LOSSY_IMAGE_COMPRESSION, Vr::Cs, "01");
        // append rather than replace, one entry per compression generation
        let mut methods = out
            .try_get_str(LOSSY_IMAGE_COMPRESSION_METHOD)
            .map(|s| split_multi(&s))
            .unwrap_or_default();
        methods.push(method.to_string());
        out.insert_str(LOSSY_IMAGE_COMPRESSION_METHOD, Vr::Lo, methods.join("\\"));

        let ratio = if encoded_bytes == 0 {
            0.0
        } else {
            original_bytes as f64 / encoded_bytes as f64
        };
        let mut ratios = out
            .try_get_str(LOSSY_IMAGE_COMPRESSION_RATIO)
            .map(|s| split_multi(&s))
            .unwrap_or_default();
        ratios.push(format!("{ratio:.3}"));
        out.insert_str(LOSSY_IMAGE_COMPRESSION_RATIO, Vr::Ds, ratios.join("\\"));
    }
}

/// Splits a multi-valued string, dropping empty components.
fn split_multi(value: &str) -> Vec<String> {
    value
        .split('\\')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// Ensures the output syntax has a codec, failing fast otherwise.
pub fn require_codec(syntax: &TransferSyntax) -> Result<(), Error> {
    if syntax.is_encapsulated() && !codec_registry().has_codec(syntax) {
        return Err(Error::Codec(CodecError::NotRegistered(
            syntax.uid().to_string(),
        )));
    }
    Ok(())
}

/// TR-03: a transcoded copy of a dataset (the source is never mutated).
impl Dataset {
    /// Returns a transcoded copy of this dataset in `syntax`; the source is
    /// never mutated.
    pub fn clone_with_syntax(
        &self,
        syntax: Arc<TransferSyntax>,
        out_params: Option<CodecParams>,
    ) -> Result<Dataset, Error> {
        self.clone_with_syntax_and_vr_mode(syntax, out_params, PixelDataVrMode::Standard)
    }

    /// Like [`Self::clone_with_syntax`], but selects the encapsulated Pixel
    /// Data write VR mode (go-dicom `WithPixelDataWriteMode`). `Compatible`
    /// reproduces the non-conformant `OW` fragments of fo-dicom 5.x.
    pub fn clone_with_syntax_and_vr_mode(
        &self,
        syntax: Arc<TransferSyntax>,
        out_params: Option<CodecParams>,
        write_mode: PixelDataVrMode,
    ) -> Result<Dataset, Error> {
        Transcoder::new(self.transfer_syntax(), syntax, None, out_params)
            .with_pixel_data_write_mode(write_mode)
            .transcode_dataset(self)
    }
}

/// TR-03: a transcoded copy of a file (the source is never mutated).
impl crate::io::file::DicomFile {
    /// Returns a transcoded copy of this file in `syntax`; the source is never
    /// mutated.
    pub fn clone_with_syntax(
        &self,
        syntax: Arc<TransferSyntax>,
        out_params: Option<CodecParams>,
    ) -> Result<crate::io::file::DicomFile, Error> {
        self.clone_with_syntax_and_vr_mode(syntax, out_params, PixelDataVrMode::Standard)
    }

    /// File variant of [`Dataset::clone_with_syntax_and_vr_mode`].
    pub fn clone_with_syntax_and_vr_mode(
        &self,
        syntax: Arc<TransferSyntax>,
        out_params: Option<CodecParams>,
        write_mode: PixelDataVrMode,
    ) -> Result<crate::io::file::DicomFile, Error> {
        Transcoder::new(self.dataset.transfer_syntax(), syntax, None, out_params)
            .with_pixel_data_write_mode(write_mode)
            .transcode_file(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::buffer::MemoryBuffer;
    use crate::model::transfer_syntax::syntaxes;
    use crate::pixel::codec::{set_codec_registry, Codec, CodecRegistry};
    use crate::pixel::{BITS_ALLOCATED, COLUMNS, PHOTOMETRIC_INTERPRETATION, ROWS};

    // Contract fake: a two-byte run or six-byte literal becomes one RGB pixel.
    struct VariableCodec {
        syntax: &'static TransferSyntax,
    }

    impl Codec for VariableCodec {
        fn name(&self) -> &str {
            "variable frame contract"
        }
        fn transfer_syntax(&self) -> &'static TransferSyntax {
            self.syntax
        }
        fn default_params(&self) -> CodecParams {
            CodecParams::Jpeg2000(crate::pixel::codec::J2kParams::default())
        }
        fn encode(
            &self,
            src: &PixelDataRef<'_>,
            dst: &mut PixelData<'_>,
            params: &CodecParams,
        ) -> Result<(), Error> {
            assert!(!src.transfer_syntax().is_encapsulated());
            assert_eq!(dst.transfer_syntax().uid(), self.syntax.uid());
            assert_eq!(params, &self.default_params());
            let pi = if src.samples_per_pixel() == 3 {
                "YBR_FULL"
            } else {
                "MONOCHROME1"
            };
            dst.dataset_mut()
                .insert_str(PHOTOMETRIC_INTERPRETATION, Vr::Cs, pi);
            for i in 0..src.number_of_frames() {
                let frame = src.get_frame(i)?;
                let bytes = frame.data()?;
                dst.add_frame([bytes[0], 0])?;
            }
            Ok(())
        }
        fn decode(
            &self,
            src: &PixelDataRef<'_>,
            dst: &mut PixelData<'_>,
            params: &CodecParams,
        ) -> Result<(), Error> {
            assert!(src.transfer_syntax().is_encapsulated());
            assert_eq!(src.transfer_syntax().uid(), self.syntax.uid());
            assert_eq!(params, &self.default_params());
            let ds = dst.dataset_mut();
            ds.insert_value(ROWS, 1u16);
            ds.insert_value(COLUMNS, 1u16);
            ds.insert_value(Tag::SAMPLES_PER_PIXEL, 3u16);
            ds.insert_value(Tag::BITS_ALLOCATED, 8u16);
            ds.insert_value(Tag::BITS_STORED, 8u16);
            ds.insert_value(Tag::HIGH_BIT, 7u16);
            ds.insert_value(Tag::PLANAR_CONFIGURATION, 0u16);
            ds.insert_value(Tag::PIXEL_REPRESENTATION, 0u16);
            ds.insert_str(PHOTOMETRIC_INTERPRETATION, Vr::Cs, "RGB");
            for i in 0..src.number_of_frames() {
                let frame = src.get_frame(i)?;
                let bytes = frame.data()?;
                assert!(bytes.as_ref() == [10, 0] || bytes.as_ref() == [40, 1, 2, 3, 4, 5]);
                dst.add_frame([bytes[0], 20, 30])?;
            }
            Ok(())
        }
    }
    struct VariableRegistry;
    impl CodecRegistry for VariableRegistry {
        fn has_codec(&self, syntax: &TransferSyntax) -> bool {
            [
                syntaxes::JPEG_2000_LOSSLESS.uid(),
                syntaxes::RLE_LOSSLESS.uid(),
            ]
            .contains(&syntax.uid())
        }
        fn can_transcode(&self, from: &TransferSyntax, to: &TransferSyntax) -> bool {
            (!from.is_encapsulated() || self.has_codec(from))
                && (!to.is_encapsulated() || self.has_codec(to))
        }
        fn get_codec(&self, syntax: &TransferSyntax) -> Result<Arc<dyn Codec>, Error> {
            let syntax = [&*syntaxes::JPEG_2000_LOSSLESS, &*syntaxes::RLE_LOSSLESS]
                .into_iter()
                .find(|s| s.uid() == syntax.uid())
                .ok_or_else(|| Error::Codec(CodecError::NotRegistered(syntax.uid().into())))?;
            Ok(Arc::new(VariableCodec { syntax }))
        }
    }
    fn variable_compressed() -> Dataset {
        let mut ds = dataset(16, 1, 2);
        ds.insert_value(Tag::BITS_STORED, 12u16);
        ds.insert_value(Tag::HIGH_BIT, 11u16);
        ds.insert_value(Tag::PLANAR_CONFIGURATION, 1u16);
        ds.insert_value(Tag::PIXEL_REPRESENTATION, 1u16);
        ds.set_transfer_syntax(syntaxes::JPEG_2000_LOSSLESS.clone());
        let mut pixel = PixelData::create_new(&mut ds).unwrap();
        pixel.add_frame([10, 0]).unwrap();
        pixel.add_frame([40, 1, 2, 3, 4, 5]).unwrap();
        ds
    }
    #[test]
    fn variable_compressed_frames_keep_the_source_representation_and_decoded_metadata() {
        let _guard = crate::pixel::codec::lock_registry();
        set_codec_registry(Arc::new(VariableRegistry));
        let source = variable_compressed();
        let tr = Transcoder::new(
            source.transfer_syntax(),
            syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone(),
            None,
            None,
        );
        let out = tr.transcode_dataset(&source).unwrap();
        assert_eq!(out.get_str(PHOTOMETRIC_INTERPRETATION).unwrap(), "RGB");
        assert_eq!(out.get::<u16>(Tag::SAMPLES_PER_PIXEL).unwrap(), 3);
        assert_eq!(out.get::<u16>(Tag::BITS_ALLOCATED).unwrap(), 8);
        assert_eq!(out.get::<u16>(Tag::BITS_STORED).unwrap(), 8);
        assert_eq!(out.get::<u16>(Tag::HIGH_BIT).unwrap(), 7);
        assert_eq!(out.get::<u16>(Tag::PLANAR_CONFIGURATION).unwrap(), 0);
        assert_eq!(out.get::<u16>(Tag::PIXEL_REPRESENTATION).unwrap(), 0);
        assert_eq!(frames_of(&out), vec![vec![10, 20, 30], vec![40, 20, 30]]);
        assert_eq!(
            tr.decode_frame(&source, 1)
                .unwrap()
                .data()
                .unwrap()
                .as_ref(),
            &[40, 20, 30]
        );
        assert!(tr.decode_frame(&source, 2).is_err());
        crate::pixel::codec::reset_codec_registry();
    }
    #[test]
    fn codec_metadata_survives_encoding_and_compressed_to_compressed() {
        let _guard = crate::pixel::codec::lock_registry();
        set_codec_registry(Arc::new(VariableRegistry));
        for source in [
            with_pixels(8, 2, 2, &[&[10, 20, 30, 40]]),
            variable_compressed(),
        ] {
            let tr = Transcoder::new(
                source.transfer_syntax(),
                syntaxes::RLE_LOSSLESS.clone(),
                None,
                None,
            );
            let out = tr.transcode_dataset(&source).unwrap();
            let expected_pi = if source.transfer_syntax().is_encapsulated() {
                "YBR_FULL"
            } else {
                "MONOCHROME1"
            };
            assert_eq!(
                out.get_str(PHOTOMETRIC_INTERPRETATION).unwrap(),
                expected_pi
            );
            if source.transfer_syntax().is_encapsulated() {
                assert_eq!(out.get::<u16>(Tag::SAMPLES_PER_PIXEL).unwrap(), 3);
                assert_eq!(out.get::<u16>(COLUMNS).unwrap(), 1);
                assert_eq!(frames_of(&out), vec![vec![10, 0], vec![40, 0]]);
            }
        }
        crate::pixel::codec::reset_codec_registry();
    }

    /// How many frames each source `decode` call was handed.
    static DECODED_FRAME_COUNTS: std::sync::Mutex<Vec<u32>> = std::sync::Mutex::new(Vec::new());

    /// Source codec that records the decode granularity and passes frames
    /// through unchanged, so the target codec below still transforms them.
    struct RecordingCodec {
        syntax: &'static TransferSyntax,
    }

    impl Codec for RecordingCodec {
        fn name(&self) -> &str {
            self.syntax.name()
        }
        fn transfer_syntax(&self) -> &'static TransferSyntax {
            self.syntax
        }
        fn encode(
            &self,
            _: &PixelDataRef<'_>,
            _: &mut PixelData<'_>,
            _: &CodecParams,
        ) -> Result<(), Error> {
            unreachable!("the recording codec is only ever a source")
        }
        fn decode(
            &self,
            src: &PixelDataRef<'_>,
            dst: &mut PixelData<'_>,
            _: &CodecParams,
        ) -> Result<(), Error> {
            DECODED_FRAME_COUNTS
                .lock()
                .expect("frame count log")
                .push(src.number_of_frames());
            for i in 0..src.number_of_frames() {
                let frame = src.get_frame(i)?;
                dst.add_frame(frame.data()?)?;
            }
            Ok(())
        }
    }

    /// JPEG 2000 sources use [`RecordingCodec`]; RLE targets use the XOR
    /// [`MockCodec`].
    struct RecordingRegistry;

    impl CodecRegistry for RecordingRegistry {
        fn has_codec(&self, syntax: &TransferSyntax) -> bool {
            [
                syntaxes::JPEG_2000_LOSSLESS.uid(),
                syntaxes::RLE_LOSSLESS.uid(),
            ]
            .contains(&syntax.uid())
        }
        fn can_transcode(&self, from: &TransferSyntax, to: &TransferSyntax) -> bool {
            (!from.is_encapsulated() || self.has_codec(from))
                && (!to.is_encapsulated() || self.has_codec(to))
        }
        fn get_codec(&self, syntax: &TransferSyntax) -> Result<Arc<dyn Codec>, Error> {
            if syntax.uid() == syntaxes::RLE_LOSSLESS.uid() {
                return Ok(Arc::new(MockCodec {
                    syntax: &syntaxes::RLE_LOSSLESS,
                }));
            }
            if syntax.uid() == syntaxes::JPEG_2000_LOSSLESS.uid() {
                return Ok(Arc::new(RecordingCodec {
                    syntax: &syntaxes::JPEG_2000_LOSSLESS,
                }));
            }
            Err(Error::Codec(CodecError::NotRegistered(
                syntax.uid().to_string(),
            )))
        }
    }

    /// Three 2×2 8-bit frames, so every fragment is exactly one frame.
    fn compressed_frames(frames: &[&[u8]]) -> Dataset {
        let mut ds = dataset(8, 2, 2);
        ds.set_transfer_syntax(syntaxes::JPEG_2000_LOSSLESS.clone());
        let mut pixel = PixelData::create_new(&mut ds).unwrap();
        for frame in frames {
            pixel.add_frame(frame).unwrap();
        }
        ds
    }

    #[test]
    fn compressed_to_compressed_decodes_one_frame_at_a_time_and_matches_two_pass() {
        let _guard = crate::pixel::codec::lock_registry();
        set_codec_registry(Arc::new(RecordingRegistry));
        let mut source = compressed_frames(&[&[1, 2, 3, 4], &[5, 6, 7, 8], &[9, 10, 11, 12]]);
        {
            let groups = source.insert_sequence(Tag::PER_FRAME_FUNCTIONAL_GROUPS_SEQUENCE);
            for center in ["100", "200", "300"] {
                let mut group = Dataset::new();
                group.insert_str(Tag::WINDOW_CENTER, Vr::Ds, center);
                groups.push(group);
            }
        }
        let tr = Transcoder::new(
            source.transfer_syntax(),
            syntaxes::RLE_LOSSLESS.clone(),
            None,
            None,
        );

        // The two-pass composition the fused branch replaced: decode the whole
        // image, then encode it.
        DECODED_FRAME_COUNTS.lock().unwrap().clear();
        let two_pass = tr
            .encode_dataset(&tr.decode_to_uncompressed(&source).unwrap())
            .unwrap();
        assert_eq!(*DECODED_FRAME_COUNTS.lock().unwrap(), vec![3]);

        DECODED_FRAME_COUNTS.lock().unwrap().clear();
        let fused = tr.transcode_dataset(&source).unwrap();
        assert_eq!(
            *DECODED_FRAME_COUNTS.lock().unwrap(),
            vec![1, 1, 1],
            "the fused path hands the source codec one frame per call"
        );

        // Identical bytes and metadata, including the restored per-frame groups.
        assert_eq!(fused, two_pass);
        assert_eq!(
            frames_of(&fused),
            vec![
                vec![0xFE, 0xFD, 0xFC, 0xFB],
                vec![0xFA, 0xF9, 0xF8, 0xF7],
                vec![0xF6, 0xF5, 0xF4, 0xF3],
            ]
        );
        assert_eq!(
            fused
                .try_get_sequence(&Tag::PER_FRAME_FUNCTIONAL_GROUPS_SEQUENCE)
                .map(|groups| groups.items().len()),
            Some(3)
        );

        // A single frame has nothing to fuse, so the two-pass path still runs.
        let single = compressed_frames(&[&[1, 2, 3, 4]]);
        let out = tr.transcode_dataset(&single).unwrap();
        assert_eq!(frames_of(&out), vec![vec![0xFE, 0xFD, 0xFC, 0xFB]]);
        crate::pixel::codec::reset_codec_registry();
    }

    #[test]
    #[cfg(feature = "render")]
    fn render_one_compressed_frame_does_not_read_its_neighbour() {
        #[derive(Debug)]
        struct UnreadableFrame;
        impl crate::model::buffer::ByteBuffer for UnreadableFrame {
            fn size(&self) -> u64 {
                2
            }

            fn is_memory(&self) -> bool {
                false
            }

            fn data(&self) -> std::io::Result<std::borrow::Cow<'_, [u8]>> {
                Err(std::io::Error::other("another frame was read"))
            }
        }

        let _guard = crate::pixel::codec::lock_registry();
        set_codec_registry(Arc::new(MockRegistry {
            syntaxes: vec![&syntaxes::JPEG_2000_LOSSLESS],
        }));
        let mut source = dataset(8, 1, 1);
        source.set_transfer_syntax(syntaxes::JPEG_2000_LOSSLESS.clone());
        let mut pixel = PixelData::create_new(&mut source).unwrap();
        pixel.add_frame_buffer(Arc::new(UnreadableFrame)).unwrap();
        pixel.add_frame([155, 0]).unwrap();

        let groups = source.insert_sequence(Tag::PER_FRAME_FUNCTIONAL_GROUPS_SEQUENCE);
        for (center, width) in [("100", "2"), ("0", "400")] {
            let mut group = Dataset::new();
            group.insert_str(Tag::WINDOW_CENTER, Vr::Ds, center);
            group.insert_str(Tag::WINDOW_WIDTH, Vr::Ds, width);
            groups.push(group);
        }
        source.insert_value(Tag::new(0x6000, 0x0010), 1u16);
        source.insert_value(Tag::new(0x6000, 0x0011), 1u16);
        source.insert_str(Tag::new(0x6000, 0x0040), Vr::Cs, "G");
        source.insert_value(Tag::new(0x6000, 0x0051), 2u16);
        source.insert_value_with_vr(Tag::new(0x6000, 0x3000), Vr::Ob, vec![1u8, 0]);

        let plain = crate::render::render_grayscale_frame(&source, 1);
        let composited = crate::render::render_frame_with_overlays(
            &source,
            1,
            crate::pixel::Color32::new(255, 0, 255),
        );
        crate::pixel::codec::reset_codec_registry();
        assert_eq!(plain.unwrap().as_bytes(), &[191, 191, 191, 255]);
        assert_eq!(composited.unwrap().as_bytes(), &[255, 191, 255, 255]);
    }

    #[test]
    #[cfg(feature = "render")]
    fn public_rendering_uses_registered_decoder_and_its_rgb_metadata() {
        let _guard = crate::pixel::codec::lock_registry();
        set_codec_registry(Arc::new(VariableRegistry));
        let source = variable_compressed();
        let direct = crate::render::render_frame(&source, 1).unwrap();
        assert_eq!((direct.width(), direct.height()), (1, 1));
        assert_eq!(direct.as_bytes(), &[30, 20, 40, 255]);
        let image = crate::render::DicomImage::from_dataset_frame(&source, 1).unwrap();
        // Construction no longer decodes (B1), so the accessors report the
        // dataset's stored geometry; this mock codec rewrites the dimensions to
        // 1x1 (a real codec keeps the declared ones), which only shows through
        // the rendered frame.
        assert_eq!(
            (image.width(), image.height(), image.number_of_frames()),
            (1, 2, 2)
        );
        // The stored SamplesPerPixel is 1; the mock codec re-reports 3 after a
        // decode. A conformant compressed dataset declares the same value the
        // decoded stream has, so this split only exists for the mock.
        assert!(image.is_grayscale());
        let rendered = image.render().unwrap();
        assert_eq!((rendered.width(), rendered.height()), (1, 1));
        assert_eq!(rendered.as_bytes(), direct.as_bytes());
        crate::pixel::codec::reset_codec_registry();
    }
    #[test]
    fn a_single_encapsulated_frame_rejects_out_of_range_indices() {
        let mut source = variable_compressed();
        source.insert_str(Tag::NUMBER_OF_FRAMES, Vr::Is, "1");
        let pixel = PixelDataRef::from_dataset(&source).unwrap();
        assert!(pixel.get_frame(1).is_err());
    }

    #[test]
    fn decoder_allocation_changes_refresh_native_vr_and_big_endian_bytes() {
        struct WideCodec;
        impl Codec for WideCodec {
            fn name(&self) -> &str {
                "wide allocation contract"
            }
            fn transfer_syntax(&self) -> &'static TransferSyntax {
                &syntaxes::JPEG_2000_LOSSLESS
            }
            fn encode(
                &self,
                _: &PixelDataRef<'_>,
                _: &mut PixelData<'_>,
                _: &CodecParams,
            ) -> Result<(), Error> {
                unreachable!()
            }
            fn decode(
                &self,
                src: &PixelDataRef<'_>,
                dst: &mut PixelData<'_>,
                _: &CodecParams,
            ) -> Result<(), Error> {
                assert!(src.transfer_syntax().is_encapsulated());
                let ds = dst.dataset_mut();
                ds.insert_value(BITS_ALLOCATED, 16u16);
                ds.insert_value(Tag::BITS_STORED, 16u16);
                ds.insert_value(Tag::HIGH_BIT, 15u16);
                if src.get_frame(0)?.data()?[0] == 1 {
                    dst.add_frame(0x1234u16.to_ne_bytes())?;
                } else {
                    dst.add_frame_buffer(Arc::new(MemoryBuffer::from(
                        0x1234u16.to_ne_bytes().to_vec(),
                    )))?;
                }
                Ok(())
            }
        }
        impl CodecRegistry for WideCodec {
            fn has_codec(&self, syntax: &TransferSyntax) -> bool {
                syntax.uid() == self.transfer_syntax().uid()
            }
            fn can_transcode(&self, _: &TransferSyntax, _: &TransferSyntax) -> bool {
                true
            }
            fn get_codec(&self, _: &TransferSyntax) -> Result<Arc<dyn Codec>, Error> {
                Ok(Arc::new(Self))
            }
        }
        let _guard = crate::pixel::codec::lock_registry();
        set_codec_registry(Arc::new(WideCodec));
        for marker in [1, 2] {
            let mut source = dataset(8, 1, 1);
            source.insert_str(Tag::SOP_CLASS_UID, Vr::Ui, "1.2.840.10008.5.1.4.1.1.7");
            source.insert_str(Tag::SOP_INSTANCE_UID, Vr::Ui, "1.2.3.4");
            source.set_transfer_syntax(syntaxes::JPEG_2000_LOSSLESS.clone());
            PixelData::create_new(&mut source)
                .unwrap()
                .add_frame([marker, 0])
                .unwrap();
            let tr = Transcoder::new(
                source.transfer_syntax(),
                syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone(),
                None,
                None,
            );
            let mut decoded = tr.transcode_dataset(&source).unwrap();
            assert_eq!(decoded.get_element(PIXEL_DATA).unwrap().vr(), Vr::Ow);
            decoded.set_transfer_syntax(syntaxes::EXPLICIT_VR_BIG_ENDIAN.clone());
            let file = crate::io::file::DicomFile::from_dataset(decoded);
            let bytes = file.to_bytes(&Default::default()).unwrap();
            let reopened =
                crate::io::file::DicomFile::from_bytes(&bytes, &Default::default()).unwrap();
            assert_eq!(
                PixelDataRef::from_dataset(&reopened.dataset)
                    .unwrap()
                    .get_frame(0)
                    .unwrap()
                    .data()
                    .unwrap()
                    .as_ref(),
                &0x1234u16.to_ne_bytes()
            );
        }
        crate::pixel::codec::reset_codec_registry();
    }

    /// In-repo test-only codec: XOR every byte, so tests can prove the
    /// payload really moved through a codec.
    struct MockCodec {
        syntax: &'static TransferSyntax,
    }

    impl Codec for MockCodec {
        fn name(&self) -> &str {
            self.syntax.name()
        }
        fn transfer_syntax(&self) -> &'static TransferSyntax {
            self.syntax
        }
        fn encode(
            &self,
            src: &PixelDataRef<'_>,
            dst: &mut PixelData<'_>,
            _p: &CodecParams,
        ) -> Result<(), Error> {
            for i in 0..src.number_of_frames() {
                let frame = src.get_frame(i)?;
                let bytes: Vec<u8> = frame.data().unwrap().iter().map(|b| b ^ 0xFF).collect();
                dst.add_frame(bytes)?;
            }
            Ok(())
        }
        fn decode(
            &self,
            src: &PixelDataRef<'_>,
            dst: &mut PixelData<'_>,
            _p: &CodecParams,
        ) -> Result<(), Error> {
            self.encode(src, dst, &CodecParams::None)
        }
    }

    struct MockRegistry {
        syntaxes: Vec<&'static TransferSyntax>,
    }

    impl CodecRegistry for MockRegistry {
        fn has_codec(&self, syntax: &TransferSyntax) -> bool {
            self.syntaxes.iter().any(|s| s.uid() == syntax.uid())
        }
        fn can_transcode(&self, from: &TransferSyntax, to: &TransferSyntax) -> bool {
            (!from.is_encapsulated() || self.has_codec(from))
                && (!to.is_encapsulated() || self.has_codec(to))
        }
        fn get_codec(&self, syntax: &TransferSyntax) -> Result<Arc<dyn Codec>, Error> {
            match self
                .syntaxes
                .iter()
                .copied()
                .find(|s| s.uid() == syntax.uid())
            {
                Some(entry) => Ok(Arc::new(MockCodec { syntax: entry })),
                None => Err(Error::Codec(CodecError::NotRegistered(
                    syntax.uid().to_string(),
                ))),
            }
        }
    }

    fn dataset(bits: u16, w: u32, h: u32) -> Dataset {
        let mut ds = Dataset::new();
        ds.insert_value(ROWS, h);
        ds.insert_value(COLUMNS, w);
        ds.insert_value(BITS_ALLOCATED, bits);
        ds.insert_str(PHOTOMETRIC_INTERPRETATION, Vr::Cs, "MONOCHROME2");
        ds
    }

    fn with_pixels(bits: u16, w: u32, h: u32, frames: &[&[u8]]) -> Dataset {
        let mut ds = dataset(bits, w, h);
        ds.set_transfer_syntax(syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone());
        {
            let mut pd = PixelData::from_dataset(&mut ds).unwrap();
            for f in frames {
                pd.add_frame(f).unwrap();
            }
        }
        ds
    }

    fn frames_of(ds: &Dataset) -> Vec<Vec<u8>> {
        let mut owned = ds.clone();
        let pd = PixelData::from_dataset(&mut owned).unwrap();
        (0..pd.number_of_frames())
            .map(|i| pd.get_frame(i).unwrap().data().unwrap().to_vec())
            .collect()
    }

    #[test]
    fn missing_codec_fails_fast_naming_the_syntax() {
        let _guard = crate::pixel::codec::lock_registry();
        crate::pixel::codec::reset_codec_registry();
        let tr = Transcoder::new(
            syntaxes::JPEG_2000_LOSSLESS.clone(),
            syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone(),
            None,
            None,
        );
        match tr.transcode_dataset(&with_pixels(8, 2, 2, &[&[1, 2, 3, 4]])) {
            Err(Error::Codec(CodecError::NotRegistered(uid))) => {
                assert_eq!(uid, "1.2.840.10008.1.2.4.90")
            }
            Err(other) => panic!("expected NotRegistered, got {other}"),
            Ok(_) => panic!("expected NotRegistered, got success"),
        }
    }

    #[test]
    fn no_pixel_data_only_changes_the_syntax() {
        let tr = Transcoder::new(
            syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone(),
            syntaxes::JPEG_2000_LOSSLESS.clone(),
            None,
            None,
        );
        let out = tr.transcode_dataset(&dataset(8, 2, 2)).unwrap();
        assert_eq!(out.transfer_syntax().uid(), "1.2.840.10008.1.2.4.90");
        assert!(!out.contains(&PIXEL_DATA));
    }

    #[test]
    fn uncompressed_to_uncompressed_copies_frames_without_a_codec() {
        let _guard = crate::pixel::codec::lock_registry();
        crate::pixel::codec::reset_codec_registry();
        let ds = with_pixels(8, 2, 2, &[&[1, 2, 3, 4], &[5, 6, 7, 8]]);
        let tr = Transcoder::new(
            syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone(),
            syntaxes::IMPLICIT_VR_LITTLE_ENDIAN.clone(),
            None,
            None,
        );
        let out = tr.transcode_dataset(&ds).unwrap();
        assert_eq!(
            frames_of(&out),
            vec![vec![1, 2, 3, 4], vec![5, 6, 7, 8]],
            "frames copied verbatim"
        );
        assert_eq!(out.transfer_syntax().uid(), "1.2.840.10008.1.2");
    }

    #[test]
    fn uncompressed_to_compressed_encodes() {
        let _guard = crate::pixel::codec::lock_registry();
        set_codec_registry(Arc::new(MockRegistry {
            syntaxes: vec![&syntaxes::JPEG_2000_LOSSLESS],
        }));
        let ds = with_pixels(8, 2, 2, &[&[1, 2, 3, 4]]);
        let tr = Transcoder::new(
            syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone(),
            syntaxes::JPEG_2000_LOSSLESS.clone(),
            None,
            None,
        );
        let out = tr.transcode_dataset(&ds).unwrap();
        assert_eq!(out.transfer_syntax().uid(), "1.2.840.10008.1.2.4.90");
        match out.item(&PIXEL_DATA) {
            Some(DicomItem::Fragments(f)) => {
                assert_eq!(f.vr(), Vr::Ob, "encapsulated data is stored as OB");
                assert_eq!(
                    f.fragments()[0].data().unwrap().as_ref(),
                    &[0xFE, 0xFD, 0xFC, 0xFB]
                );
            }
            other => panic!("expected fragments, got {other:?}"),
        }
        crate::pixel::codec::reset_codec_registry();
    }

    #[test]
    fn compatible_write_mode_emits_ow_for_16_bit_encapsulation() {
        let _guard = crate::pixel::codec::lock_registry();
        set_codec_registry(Arc::new(MockRegistry {
            syntaxes: vec![&syntaxes::JPEG_2000_LOSSLESS],
        }));
        let ds = with_pixels(16, 2, 1, &[&[1u8, 0, 2, 0]]);
        let tr = Transcoder::new(
            syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone(),
            syntaxes::JPEG_2000_LOSSLESS.clone(),
            None,
            None,
        );
        assert_eq!(
            tr.transcode_dataset(&ds)
                .unwrap()
                .item(&PIXEL_DATA)
                .unwrap()
                .vr(),
            Vr::Ob,
            "standard writes are OB at any allocation"
        );
        let compatible = tr
            .with_pixel_data_write_mode(PixelDataVrMode::Compatible)
            .transcode_dataset(&ds)
            .unwrap();
        assert_eq!(
            compatible.item(&PIXEL_DATA).unwrap().vr(),
            Vr::Ow,
            "compatible writes keep the fo-dicom 5.x OW fragments"
        );
        crate::pixel::codec::reset_codec_registry();
    }

    #[test]
    fn clone_with_syntax_and_vr_mode_forwards_the_write_mode() {
        let _guard = crate::pixel::codec::lock_registry();
        set_codec_registry(Arc::new(MockRegistry {
            syntaxes: vec![&syntaxes::JPEG_2000_LOSSLESS],
        }));
        let ds = with_pixels(16, 2, 1, &[&[1u8, 0, 2, 0]]);

        // The default convenience keeps the standard OB output.
        let standard = ds
            .clone_with_syntax(syntaxes::JPEG_2000_LOSSLESS.clone(), None)
            .unwrap();
        assert_eq!(standard.item(&PIXEL_DATA).unwrap().vr(), Vr::Ob);

        // The variant forwards Compatible for fo-dicom 5.x-compatible files.
        let compatible = ds
            .clone_with_syntax_and_vr_mode(
                syntaxes::JPEG_2000_LOSSLESS.clone(),
                None,
                PixelDataVrMode::Compatible,
            )
            .unwrap();
        assert_eq!(compatible.item(&PIXEL_DATA).unwrap().vr(), Vr::Ow);

        crate::pixel::codec::reset_codec_registry();
    }

    fn ow_encapsulated_source() -> Dataset {
        let mut ds = dataset(8, 2, 2);
        ds.set_transfer_syntax(syntaxes::JPEG_2000_LOSSLESS.clone());
        ds.insert_fragments(PIXEL_DATA, Vr::Ow)
            .push_fragment(Arc::new(MemoryBuffer::from(vec![0xFEu8, 0xFD, 0xFC, 0xFB])));
        ds
    }

    #[test]
    fn a_stale_extended_offset_table_is_dropped_when_the_pixels_are_rewritten() {
        let _guard = crate::pixel::codec::lock_registry();
        set_codec_registry(Arc::new(MockRegistry {
            syntaxes: vec![&syntaxes::JPEG_2000_LOSSLESS],
        }));
        let mut ds = ow_encapsulated_source();
        for tag in [
            Tag::EXTENDED_OFFSET_TABLE,
            Tag::EXTENDED_OFFSET_TABLE_LENGTHS,
        ] {
            ds.insert_or_update(crate::model::item::DicomItem::Element(
                crate::model::element::DicomElement::new_bytes(
                    tag,
                    Vr::Ov,
                    Arc::new(MemoryBuffer::from(vec![0u8; 8])),
                ),
            ));
        }
        let tr = Transcoder::new(
            syntaxes::JPEG_2000_LOSSLESS.clone(),
            syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone(),
            None,
            None,
        );
        let out = tr.transcode_dataset(&ds).unwrap();
        // the extended tables point at the old fragment layout; the rewrite
        // builds a fresh basic offset table, so they are dropped, not carried.
        assert!(!out.contains(&Tag::EXTENDED_OFFSET_TABLE));
        assert!(!out.contains(&Tag::EXTENDED_OFFSET_TABLE_LENGTHS));
        assert_eq!(frames_of(&out), vec![vec![1, 2, 3, 4]]);
    }

    #[test]
    fn standard_read_mode_rejects_ow_encapsulated_input() {
        let _guard = crate::pixel::codec::lock_registry();
        set_codec_registry(Arc::new(MockRegistry {
            syntaxes: vec![&syntaxes::JPEG_2000_LOSSLESS],
        }));
        let ds = ow_encapsulated_source();
        let tr = Transcoder::new(
            syntaxes::JPEG_2000_LOSSLESS.clone(),
            syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone(),
            None,
            None,
        );
        // tolerant by default: the old fo-dicom 5.x VR still decodes
        assert_eq!(
            frames_of(&tr.transcode_dataset(&ds).unwrap()),
            vec![vec![1, 2, 3, 4]]
        );
        // strict read mode refuses the same file
        let err = tr
            .clone()
            .with_pixel_data_read_mode(PixelDataVrMode::Standard)
            .transcode_dataset(&ds)
            .unwrap_err()
            .to_string();
        assert!(err.contains("OB"), "{err}");
        // with_strict_dicom_vr only changes the write mode (go-dicom parity),
        // so it must still accept the legacy input.
        assert!(tr
            .clone()
            .with_strict_dicom_vr(true)
            .transcode_dataset(&ds)
            .is_ok());
        crate::pixel::codec::reset_codec_registry();
    }

    #[test]
    fn standard_read_mode_rejects_native_ob_that_must_be_ow() {
        let scenery = |bits: u16, syntax: Arc<TransferSyntax>| {
            let mut ds = dataset(bits, 2, 1);
            ds.set_transfer_syntax(syntax);
            ds.insert_or_update(DicomItem::Element(
                crate::model::element::DicomElement::new_bytes(
                    PIXEL_DATA,
                    Vr::Ob,
                    Arc::new(MemoryBuffer::from(vec![1u8, 0, 2, 0])),
                ),
            ));
            ds
        };
        // explicit VR with more than 8 bits allocated must be OW
        let explicit = scenery(16, syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone());
        let tr = Transcoder::new(
            syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone(),
            syntaxes::IMPLICIT_VR_LITTLE_ENDIAN.clone(),
            None,
            None,
        );
        assert!(
            tr.transcode_dataset(&explicit).is_ok(),
            "compatible read mode warns only"
        );
        assert!(tr
            .clone()
            .with_pixel_data_read_mode(PixelDataVrMode::Standard)
            .transcode_dataset(&explicit)
            .is_err());

        // implicit VR cannot express OB at all, even at 8 bits
        let implicit = scenery(8, syntaxes::IMPLICIT_VR_LITTLE_ENDIAN.clone());
        let tr = Transcoder::new(
            syntaxes::IMPLICIT_VR_LITTLE_ENDIAN.clone(),
            syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone(),
            None,
            None,
        );
        assert!(tr.transcode_dataset(&implicit).is_ok());
        assert!(tr
            .with_pixel_data_read_mode(PixelDataVrMode::Standard)
            .transcode_dataset(&implicit)
            .is_err());
    }

    #[test]
    fn compressed_to_uncompressed_decodes() {
        let _guard = crate::pixel::codec::lock_registry();
        set_codec_registry(Arc::new(MockRegistry {
            syntaxes: vec![&syntaxes::JPEG_2000_LOSSLESS],
        }));
        let mut ds = dataset(8, 2, 2);
        ds.set_transfer_syntax(syntaxes::JPEG_2000_LOSSLESS.clone());
        ds.insert_fragments(PIXEL_DATA, Vr::Ob)
            .push_fragment(Arc::new(MemoryBuffer::from(vec![0xFEu8, 0xFD, 0xFC, 0xFB])));
        let tr = Transcoder::new(
            syntaxes::JPEG_2000_LOSSLESS.clone(),
            syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone(),
            None,
            None,
        );
        let out = tr.transcode_dataset(&ds).unwrap();
        assert_eq!(
            frames_of(&out),
            vec![vec![1, 2, 3, 4]],
            "decode restores the payload"
        );
        assert_eq!(out.transfer_syntax().uid(), "1.2.840.10008.1.2.1");
        crate::pixel::codec::reset_codec_registry();
    }

    #[test]
    fn compressed_to_native_uses_destination_syntax_for_pixel_vr_and_chains_strictly() {
        let _guard = crate::pixel::codec::lock_registry();
        set_codec_registry(Arc::new(MockRegistry {
            syntaxes: vec![&syntaxes::JPEG_2000_LOSSLESS],
        }));
        for (bits, target, expected_vr, rows, cols) in [
            (8, syntaxes::IMPLICIT_VR_LITTLE_ENDIAN.clone(), Vr::Ow, 2, 2),
            (8, syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone(), Vr::Ob, 2, 2),
            (
                16,
                syntaxes::IMPLICIT_VR_LITTLE_ENDIAN.clone(),
                Vr::Ow,
                2,
                1,
            ),
            (
                16,
                syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone(),
                Vr::Ow,
                2,
                1,
            ),
        ] {
            let mut source = dataset(bits, cols, rows);
            source.set_transfer_syntax(syntaxes::JPEG_2000_LOSSLESS.clone());
            source
                .insert_fragments(PIXEL_DATA, Vr::Ob)
                .push_fragment(Arc::new(MemoryBuffer::from(vec![0xFEu8, 0xFD, 0xFC, 0xFB])));
            let tr = Transcoder::new(
                syntaxes::JPEG_2000_LOSSLESS.clone(),
                target.clone(),
                None,
                None,
            );
            let out = tr.transcode_dataset(&source).unwrap();
            assert_eq!(
                out.item(&PIXEL_DATA).unwrap().vr(),
                expected_vr,
                "native Pixel Data VR for {bits}-bit {}",
                target.uid()
            );
            assert_eq!(frames_of(&out), vec![vec![1, 2, 3, 4]]);

            // The transcoded result must pass a subsequent Standard (strict) read.
            let chained = Transcoder::new(
                target.clone(),
                syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone(),
                None,
                None,
            )
            .with_pixel_data_read_mode(PixelDataVrMode::Standard)
            .transcode_dataset(&out)
            .unwrap();
            assert_eq!(frames_of(&chained), vec![vec![1, 2, 3, 4]]);
        }
        crate::pixel::codec::reset_codec_registry();
    }

    #[test]
    fn lossless_transcoding_does_not_compute_the_frame_size() {
        let _guard = crate::pixel::codec::lock_registry();
        set_codec_registry(Arc::new(MockRegistry {
            syntaxes: vec![&syntaxes::JPEG_2000_LOSSLESS, &syntaxes::JPEG_PROCESS_1],
        }));
        // Decodable but nonconformant: no geometry, so `uncompressed_frame_size`
        // rejects it. (A non-byte-aligned BitsAllocated is rejected even earlier
        // by `PixelData::add_frame`, so zero dimensions is the observable case.)
        let mut ds = dataset(8, 0, 0);
        ds.set_transfer_syntax(syntaxes::JPEG_2000_LOSSLESS.clone());
        ds.insert_fragments(PIXEL_DATA, Vr::Ob)
            .push_fragment(Arc::new(MemoryBuffer::from(vec![0xFEu8, 0xFD, 0xFC, 0xFB])));

        let lossless = Transcoder::new(
            syntaxes::JPEG_2000_LOSSLESS.clone(),
            syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone(),
            None,
            None,
        );
        let out = lossless
            .transcode_dataset(&ds)
            .expect("a lossless target must not compute the frame size");
        assert_eq!(out.transfer_syntax().uid(), "1.2.840.10008.1.2.1");
        match out.item(&PIXEL_DATA) {
            Some(DicomItem::Element(e)) => assert_eq!(
                e.value().as_buffer().unwrap().data().unwrap().as_ref(),
                &[1, 2, 3, 4],
                "the decoder ran even without a usable frame size"
            ),
            other => panic!("expected native pixel bytes, got {other:?}"),
        }

        // A lossy target still reports the same frame-size guard.
        let lossy = Transcoder::new(
            syntaxes::JPEG_2000_LOSSLESS.clone(),
            syntaxes::JPEG_PROCESS_1.clone(),
            None,
            None,
        );
        let err = lossy.transcode_dataset(&ds).unwrap_err().to_string();
        assert!(
            err.contains("zero dimensions"),
            "the lossy target keeps the guard error: {err}"
        );
        crate::pixel::codec::reset_codec_registry();
    }

    #[test]
    fn compressed_to_compressed_round_trips_through_an_intermediate() {
        let _guard = crate::pixel::codec::lock_registry();
        set_codec_registry(Arc::new(MockRegistry {
            syntaxes: vec![&syntaxes::JPEG_2000_LOSSLESS, &syntaxes::RLE_LOSSLESS],
        }));
        let mut ds = dataset(8, 2, 2);
        ds.set_transfer_syntax(syntaxes::JPEG_2000_LOSSLESS.clone());
        ds.insert_fragments(PIXEL_DATA, Vr::Ob)
            .push_fragment(Arc::new(MemoryBuffer::from(vec![0xFEu8, 0xFD, 0xFC, 0xFB])));
        let tr = Transcoder::new(
            syntaxes::JPEG_2000_LOSSLESS.clone(),
            syntaxes::RLE_LOSSLESS.clone(),
            None,
            None,
        );
        let out = tr.transcode_dataset(&ds).unwrap();
        assert_eq!(out.transfer_syntax().uid(), "1.2.840.10008.1.2.5");
        // decode(0xFE..) = [1,2,3,4], then encode = [0xFE..] again
        match out.item(&PIXEL_DATA) {
            Some(DicomItem::Fragments(f)) => {
                assert_eq!(
                    f.fragments()[0].data().unwrap().as_ref(),
                    &[0xFE, 0xFD, 0xFC, 0xFB]
                );
            }
            other => panic!("expected fragments, got {other:?}"),
        }
        crate::pixel::codec::reset_codec_registry();
    }

    #[test]
    fn source_dataset_is_never_mutated() {
        let _guard = crate::pixel::codec::lock_registry();
        set_codec_registry(Arc::new(MockRegistry {
            syntaxes: vec![&syntaxes::JPEG_2000_LOSSLESS],
        }));
        let ds = with_pixels(8, 2, 2, &[&[1, 2, 3, 4]]);
        let before = ds.clone();
        let tr = Transcoder::new(
            syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone(),
            syntaxes::JPEG_2000_LOSSLESS.clone(),
            None,
            None,
        );
        let _ = tr.transcode_dataset(&ds).unwrap();
        assert_eq!(ds, before, "transcode must not touch its input");
        crate::pixel::codec::reset_codec_registry();
    }

    #[test]
    fn decode_frame_isolates_one_frame() {
        let _guard = crate::pixel::codec::lock_registry();
        set_codec_registry(Arc::new(MockRegistry {
            syntaxes: vec![&syntaxes::JPEG_2000_LOSSLESS],
        }));
        let mut ds = dataset(8, 2, 2);
        ds.set_transfer_syntax(syntaxes::JPEG_2000_LOSSLESS.clone());
        ds.insert_str(Tag::NUMBER_OF_FRAMES, Vr::Is, "2");
        {
            let frags = ds.insert_fragments(PIXEL_DATA, Vr::Ob);
            frags.push_fragment(Arc::new(MemoryBuffer::from(vec![0xFEu8, 0xFD, 0xFC, 0xFB])));
            frags.push_fragment(Arc::new(MemoryBuffer::from(vec![0xFEu8, 0xFD, 0xFC, 0xFB])));
        }
        let before = ds.clone();
        let tr = Transcoder::new(
            syntaxes::JPEG_2000_LOSSLESS.clone(),
            syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone(),
            None,
            None,
        );
        let frame = tr.decode_frame(&ds, 0).unwrap();
        assert_eq!(frame.data().unwrap().as_ref(), &[1, 2, 3, 4]);
        assert_eq!(ds, before, "TR-02: the source stays untouched");
        crate::pixel::codec::reset_codec_registry();
    }

    #[test]
    fn lossy_bookkeeping_appends_per_generation() {
        let mut ds = dataset(8, 2, 2);
        Transcoder::mark_lossy(&mut ds, "ISO_10918_1", 1000, 200);
        assert_eq!(ds.get_str(LOSSY_IMAGE_COMPRESSION).unwrap(), "01");
        assert_eq!(
            ds.get_str(LOSSY_IMAGE_COMPRESSION_METHOD).unwrap(),
            "ISO_10918_1"
        );
        assert_eq!(ds.get_str(LOSSY_IMAGE_COMPRESSION_RATIO).unwrap(), "5.000");

        Transcoder::mark_lossy(&mut ds, "ISO_15444_1", 1000, 400);
        assert_eq!(
            ds.get_str(LOSSY_IMAGE_COMPRESSION_METHOD).unwrap(),
            "ISO_10918_1\\ISO_15444_1"
        );
        assert_eq!(
            ds.get_str(LOSSY_IMAGE_COMPRESSION_RATIO).unwrap(),
            "5.000\\2.500"
        );
    }

    #[test]
    fn ratio_uses_three_decimals_and_handles_zero() {
        let mut ds = dataset(8, 2, 2);
        Transcoder::mark_lossy(&mut ds, "X", 1, 3);
        assert_eq!(ds.get_str(LOSSY_IMAGE_COMPRESSION_RATIO).unwrap(), "0.333");
        let mut ds = dataset(8, 2, 2);
        Transcoder::mark_lossy(&mut ds, "X", 100, 0);
        assert_eq!(
            ds.get_str(LOSSY_IMAGE_COMPRESSION_RATIO).unwrap(),
            "0.000",
            "no division by zero"
        );
    }

    #[test]
    fn transcoding_to_a_lossy_syntax_marks_the_output() {
        // verify the flag on the transcoded dataset, not just that a
        // helper exists. JPEG Baseline is ISO_10918_1 lossy.
        let _guard = crate::pixel::codec::lock_registry();
        set_codec_registry(Arc::new(MockRegistry {
            syntaxes: vec![&syntaxes::JPEG_PROCESS_1],
        }));
        let ds = with_pixels(8, 2, 2, &[&[1, 2, 3, 4]]);
        let tr = Transcoder::new(
            syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone(),
            syntaxes::JPEG_PROCESS_1.clone(),
            None,
            None,
        );
        let out = tr.transcode_dataset(&ds).unwrap();
        assert_eq!(
            out.get_str(LOSSY_IMAGE_COMPRESSION).unwrap(),
            "01",
            "output flagged lossy"
        );
        assert_eq!(
            out.get_str(LOSSY_IMAGE_COMPRESSION_METHOD).unwrap(),
            "ISO_10918_1"
        );
        // 4 source bytes → 4 encoded bytes (the mock XOR keeps length): ratio 1.000
        assert_eq!(out.get_str(LOSSY_IMAGE_COMPRESSION_RATIO).unwrap(), "1.000");
        assert!(
            ds.get_str(LOSSY_IMAGE_COMPRESSION).is_err(),
            "the source is not mutated"
        );
        crate::pixel::codec::reset_codec_registry();
    }

    #[test]
    fn transcode_extracts_embedded_overlays() {
        let _guard = crate::pixel::codec::lock_registry();
        set_codec_registry(Arc::new(MockRegistry {
            syntaxes: vec![&syntaxes::JPEG_2000_LOSSLESS],
        }));
        let mut ds = dataset(8, 8, 1);
        ds.insert_value(crate::pixel::BITS_STORED, 7u16);
        ds.insert_value(Tag::new(0x6000, 0x0010), 1u16);
        ds.insert_value(Tag::new(0x6000, 0x0011), 8u16);
        ds.insert_str(Tag::new(0x6000, 0x0040), Vr::Cs, "G");
        ds.insert_value(Tag::new(0x6000, 0x0100), 1u16);
        ds.insert_value(Tag::new(0x6000, 0x0102), 7u16);
        ds.set_transfer_syntax(syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone());
        ds.insert_or_update(DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(
                PIXEL_DATA,
                Vr::Ob,
                Arc::new(MemoryBuffer::from(vec![0x80u8, 0, 0, 0, 0, 0, 0, 0])),
            ),
        ));
        let tr = Transcoder::new(
            syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone(),
            syntaxes::JPEG_2000_LOSSLESS.clone(),
            None,
            None,
        );
        let out = tr.transcode_dataset(&ds).unwrap();
        assert!(
            out.contains(&Tag::new(0x6000, 0x3000)),
            "overlay extracted into a standalone element"
        );
        assert_eq!(
            out.get_or(Tag::new(0x6000, 0x0102), 99u16),
            0,
            "bit position normalized"
        );
        crate::pixel::codec::reset_codec_registry();
    }

    #[test]
    fn require_codec_reports_missing_registrations() {
        let _guard = crate::pixel::codec::lock_registry();
        crate::pixel::codec::reset_codec_registry();
        assert!(
            require_codec(&syntaxes::EXPLICIT_VR_LITTLE_ENDIAN).is_ok(),
            "uncompressed needs no codec"
        );
        assert!(require_codec(&syntaxes::JPEG_2000_LOSSLESS).is_err());
    }

    #[test]
    fn transcode_file_updates_the_meta_group() {
        let _guard = crate::pixel::codec::lock_registry();
        set_codec_registry(Arc::new(MockRegistry {
            syntaxes: vec![&syntaxes::JPEG_2000_LOSSLESS],
        }));
        let mut file =
            crate::io::file::DicomFile::from_dataset(with_pixels(8, 2, 2, &[&[1, 2, 3, 4]]));
        file.file_meta
            .insert_str(Tag::TRANSFER_SYNTAX_UID, Vr::Ui, "1.2.840.10008.1.2.1");
        let tr = Transcoder::new(
            syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone(),
            syntaxes::JPEG_2000_LOSSLESS.clone(),
            None,
            None,
        );
        let out = tr.transcode_file(&file).unwrap();
        assert_eq!(
            out.dataset.transfer_syntax().uid(),
            "1.2.840.10008.1.2.4.90"
        );
        assert_eq!(
            out.file_meta.get_str(Tag::TRANSFER_SYNTAX_UID).unwrap(),
            "1.2.840.10008.1.2.4.90",
            "meta group transfer syntax follows the dataset"
        );
        crate::pixel::codec::reset_codec_registry();
    }

    #[test]
    fn dataset_clone_with_syntax_transcodes_without_touching_the_source() {
        let ds = with_pixels(8, 2, 2, &[&[1, 2, 3, 4]]);
        let out = ds
            .clone_with_syntax(syntaxes::IMPLICIT_VR_LITTLE_ENDIAN.clone(), None)
            .unwrap();
        assert_eq!(out.transfer_syntax().uid(), "1.2.840.10008.1.2");
        assert_eq!(
            frames_of(&out),
            vec![vec![1, 2, 3, 4]],
            "frames are copied through"
        );
        assert_eq!(
            ds.transfer_syntax().uid(),
            "1.2.840.10008.1.2.1",
            "the source syntax is untouched"
        );
    }

    #[test]
    fn file_clone_with_syntax_updates_the_meta_group() {
        let mut file =
            crate::io::file::DicomFile::from_dataset(with_pixels(8, 2, 2, &[&[1, 2, 3, 4]]));
        file.file_meta
            .insert_str(Tag::TRANSFER_SYNTAX_UID, Vr::Ui, "1.2.840.10008.1.2.1");
        let out = file
            .clone_with_syntax(syntaxes::IMPLICIT_VR_LITTLE_ENDIAN.clone(), None)
            .unwrap();
        assert_eq!(out.dataset.transfer_syntax().uid(), "1.2.840.10008.1.2");
        assert_eq!(
            out.file_meta.get_str(Tag::TRANSFER_SYNTAX_UID).unwrap(),
            "1.2.840.10008.1.2"
        );
    }
}
