//! DICOM file container: format detection, file meta, open and save
//! (FILE-01..06).

use crate::error::{Error, FileError};
use crate::io::byte_source::ByteSourceReader;
use crate::io::dataset_builder::{parse_dataset_bytes, DatasetBuilder};
use crate::io::reader::{DicomReader, LargeValuePolicy};
use crate::io::writer::{DicomWriter, WriteOptions};
use crate::model::buffer::ByteBuffer;
use crate::model::dataset::Dataset;
use crate::model::endian::Endian;
use crate::model::tag::Tag;
use crate::model::transfer_syntax::{syntaxes, TransferSyntax};
use crate::model::vr::Vr;
use std::io::{Cursor, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The directory `save_with` writes its sibling temp file into.
///
/// A path with no parent (a bare filename) resolves to the current directory.
fn save_directory(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

/// Streams `fill` into a sibling temporary file and renames it into place.
///
/// A failure mid-write removes the temp file and leaves an existing destination
/// untouched. The writer is dropped (closing the file) before the rename, which
/// Windows requires.
fn write_atomically<F>(path: &Path, fill: F) -> Result<(), Error>
where
    F: FnOnce(&mut std::io::BufWriter<std::fs::File>) -> Result<(), Error>,
{
    let dir = save_directory(path);
    let (temp_path, file) = crate::io::temp::create_unique_file(dir, "radicom-save", "tmp")
        .map_err(|e| file_err(path, "create", e))?;
    let mut out = std::io::BufWriter::with_capacity(64 * 1024, file);
    let result = fill(&mut out).and_then(|()| out.flush().map_err(|e| file_err(path, "write", e)));
    drop(out);
    match result {
        Ok(()) => std::fs::rename(&temp_path, path).map_err(|e| {
            let _ = std::fs::remove_file(&temp_path);
            file_err(path, "rename", e)
        }),
        Err(error) => {
            let _ = std::fs::remove_file(&temp_path);
            Err(error)
        }
    }
}

/// Implementation identity written into the file meta group (FILE-04).
///
/// The version name embeds the workspace version at compile time, so a release
/// bump renames the identity a peer sees without a second edit. The space and
/// dots are inside the SH repertoire (PS3.5 §6.2), matching the
/// `PYDICOM 3.0.1` / `fo-dicom 5.16.7` convention; the network crate reuses
/// this constant for its user information, so both identities agree.
pub const IMPLEMENTATION_CLASS_UID: &str = "1.2.826.0.1.3680043.10.1330.1";
/// Implementation version name written into the file meta group; the workspace
/// version is appended at compile time.
pub const IMPLEMENTATION_VERSION_NAME: &str = concat!("RADICOM ", env!("CARGO_PKG_VERSION"));

// (0002,0013) is SH: 16 bytes maximum. A pre-release version does not fit
// ("RADICOM 1.0.0-rc.1"), so fail the build instead of writing a non-conformant
// value to every saved file.
const _: () = assert!(
    IMPLEMENTATION_VERSION_NAME.len() <= 16,
    "Implementation Version Name exceeds the SH limit of 16 bytes"
);

/// On-disk layout detected while opening (FILE-03).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileFormat {
    /// 128-byte preamble + `DICM` + meta group.
    Dicom3,
    /// Meta group present, no preamble.
    Dicom3NoPreamble,
    /// Dataset only, no meta group.
    Dicom3NoFileMetaInfo,
    /// ACR-NEMA 1.0 (retired).
    AcrNema1,
    /// ACR-NEMA 2.0 (retired).
    AcrNema2,
}

impl FileFormat {
    /// ACR-NEMA variants cannot be written back (FILE-05).
    pub fn is_saveable(self) -> bool {
        !matches!(self, FileFormat::AcrNema1 | FileFormat::AcrNema2)
    }
}

/// Large-value policy for opening (FILE-02).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileReadOption {
    /// Alias of [`FileReadOption::ReadLargeOnDemand`].
    Default,
    /// Large values stay as file/stream windows.
    ReadLargeOnDemand,
    /// Large values are skipped entirely.
    SkipLargeTags,
    /// Large values are materialized in memory.
    ReadAll,
}

/// Open options (FILE-02).
#[derive(Debug, Clone)]
pub struct ReadOptions {
    /// Large-value policy applied while the dataset is parsed.
    pub read: FileReadOption,
    /// Values at or above this size are "large" (default 64 KiB).
    pub large_object_size: u64,
    /// Character encoding for text in a dataset that carries no (0008,0005),
    /// e.g. legacy Latin-1 or Shift-JIS archives (H1; fo-dicom
    /// `DicomFile.Open(..., Encoding fallbackEncoding)`). `None` decodes the
    /// default repertoire (ISO-IR 6).
    pub fallback_encoding: Option<&'static encoding_rs::Encoding>,
    /// Reinterpret a fixed-width binary numeric or `AT` value whose byte length
    /// is not a whole multiple of its VR unit as `UN` (pydicom's
    /// `convert_wrong_length_to_UN`, default `false`).
    ///
    /// The covered VRs are `AT`, `US`, `SS`, `UL`, `SL`, `FL`, `FD`, `SV`, `UV`,
    /// `OD`, `OF`, `OL` and `OV`. With this enabled, such a value keeps its
    /// bytes verbatim and is exposed as `UN` (so DICOM JSON/XML serializes it
    /// as `InlineBinary`) instead of failing as malformed. Off by default: the
    /// reader stays lenient, while validation and the serializers remain strict.
    pub convert_wrong_length_to_un: bool,
    /// Let sequence Items inherit the enclosing dataset's private creator
    /// reservations (pydicom's `inherit_private_creator`-style legacy
    /// tolerance). Default `false`: PS3.5 §7.8.1 scopes reservations to the Item.
    pub inherit_private_creator: bool,
    /// Stream input up to this many bytes is parsed from memory; anything larger
    /// is spooled to a temporary file and parsed with the file's lazy value
    /// windows, so the whole instance is never held in RAM (M2, default 8 MiB).
    pub stream_spool_threshold: u64,
    /// Hard cap on the inflated size of a deflated dataset body (default 1 GiB,
    /// [`crate::io::reader::DEFAULT_MAX_INFLATED_BYTES`]). A small DEFLATE body
    /// can expand without bound, so the cap is a bomb guard; raise it for an
    /// archive that legitimately stores larger deflated instances.
    pub max_inflated_bytes: u64,
    /// A deflated body that inflates past this many bytes is completed in a
    /// temporary file and parsed with the same lazy windows an uncompressed file
    /// gets, so only the frames actually touched are read back (default 128 MiB).
    /// The compressed size is a lower bound on the inflated one, so a compressed
    /// body already past it skips the in-memory attempt entirely. `u64::MAX`
    /// keeps a deflated body fully in memory (bounded only by
    /// [`Self::max_inflated_bytes`]) and never touches the temp directory.
    pub deflated_memory_limit: u64,
    /// Directory for the temp files a read spills into: a deflated body past
    /// [`Self::deflated_memory_limit`], and a non-seekable stream past
    /// [`Self::stream_spool_threshold`]. `None` uses the OS temp directory. Point
    /// it at the volume that holds huge instances so a spill does not surprise a
    /// small system volume.
    pub temp_dir: Option<PathBuf>,
}

impl Default for ReadOptions {
    fn default() -> Self {
        ReadOptions {
            read: FileReadOption::Default,
            large_object_size: 64 * 1024,
            fallback_encoding: None,
            convert_wrong_length_to_un: false,
            inherit_private_creator: false,
            stream_spool_threshold: 8 * 1024 * 1024,
            max_inflated_bytes: crate::io::reader::DEFAULT_MAX_INFLATED_BYTES,
            deflated_memory_limit: 128 * 1024 * 1024,
            temp_dir: None,
        }
    }
}

impl ReadOptions {
    /// These options with a fallback character encoding (H1).
    pub fn with_fallback_encoding(mut self, encoding: &'static encoding_rs::Encoding) -> Self {
        self.fallback_encoding = Some(encoding);
        self
    }

    /// The fallback list handed to the parser and stored on the dataset, so a
    /// save re-encodes the text the same way it was decoded (H1).
    fn fallback_encodings(&self) -> Vec<&'static encoding_rs::Encoding> {
        self.fallback_encoding.into_iter().collect()
    }
}

/// A parsed DICOM file (FILE-01/04).
#[derive(Debug, Clone)]
pub struct DicomFile {
    /// Group 0002 elements (always Explicit VR Little Endian on the wire).
    pub file_meta: Dataset,
    /// The data set; its own transfer syntax is what a save encodes.
    pub dataset: Dataset,
    /// The on-disk layout: detected on open, `Dicom3` for a file built in memory.
    pub format: FileFormat,
    /// True when the parse ended before the source was exhausted: a truncated
    /// source (`Suspended`) or a stop predicate (`Stopped`).
    pub is_partial: bool,
    /// The 128-byte preamble as read from disk (zeroes when there was none), so
    /// a write preserves it instead of always emitting an empty preamble.
    preamble: [u8; 128],
    /// Identity of the source, used in error context.
    source: Option<PathBuf>,
    /// Owns the received wire body: a bare dataset spool that
    /// [`Self::save_received`] copies verbatim. See
    /// [`Self::from_dataset_with_spool`].
    spooled: Option<Arc<crate::model::buffer::TempFileSpill>>,
    /// True while the bare dataset spool is eligible for verbatim copying.
    spooled_dataset: bool,
    /// Owns the temporary file that backs the dataset's lazy value windows when
    /// they do not read from the opened file: a stream spooled by
    /// [`Self::from_reader`], or a deflated body decompressed to disk. It must
    /// outlive the windows, which the field order guarantees: `dataset` (and its
    /// windows) drops first, then this deletes the file. It is never a
    /// [`Self::save_received`] source.
    backing: Option<Arc<crate::model::buffer::TempFileSpill>>,
}

impl DicomFile {
    /// The path this file was opened from, when it came from disk (FILE-01).
    pub fn source(&self) -> Option<&Path> {
        self.source.as_deref()
    }

    /// Builds a file in memory from an existing dataset (no source path).
    pub fn from_dataset(dataset: Dataset) -> Self {
        DicomFile {
            file_meta: Dataset::new(),
            dataset,
            format: FileFormat::Dicom3,
            is_partial: false,
            preamble: [0u8; 128],
            source: None,
            spooled: None,
            spooled_dataset: false,
            backing: None,
        }
    }

    /// Builds a dataset-backed file that owns the temporary spill containing
    /// its lazy value windows.
    ///
    /// `spooled` must hold the bare dataset bytes of `dataset` in its transfer
    /// syntax (no preamble, no file meta), which is what a received C-STORE
    /// gives the store path. That makes [`Self::save_received`] able to copy the
    /// received bytes verbatim.
    pub fn from_dataset_with_spool(
        dataset: Dataset,
        spooled: std::sync::Arc<crate::model::buffer::TempFileSpill>,
    ) -> Self {
        let mut file = Self::from_dataset(dataset);
        file.spooled = Some(spooled);
        file.spooled_dataset = true;
        file
    }

    /// Attaches `backing` as the temp file that holds this dataset's lazy value
    /// windows (a deflated body decompressed to disk, or a spooled stream).
    ///
    /// The file is deleted with this one, so it must stay alive as long as any
    /// value window does. It is not the received wire body: [`Self::save_received`]
    /// still needs a spool from [`Self::from_dataset_with_spool`].
    pub fn with_backing(mut self, backing: Arc<crate::model::buffer::TempFileSpill>) -> Self {
        self.backing = Some(backing);
        self
    }

    /// True when [`Self::save_received`] can copy the received dataset spool.
    /// File anonymization and bit-order conversion disable this verbatim copy path.
    pub fn has_spooled_dataset(&self) -> bool {
        self.spooled_dataset
    }

    /// Keep lazy values backed by the received spool alive after an edit.
    pub(crate) fn invalidate_received_spool(&mut self) {
        self.spooled_dataset = false;
    }

    /// PS3.15 E.1.1 item 7. Discard the entire source header, including
    /// unknown optional fields. Keep lazy windows alive, but prevent
    /// save_received from copying the original, identifying body verbatim.
    pub(crate) fn reset_anonymized_header(&mut self) {
        self.preamble.fill(0);
        let class = self
            .dataset
            .try_get_str(Tag::SOP_CLASS_UID)
            .or_else(|| self.file_meta.try_get_str(Tag::MEDIA_STORAGE_SOP_CLASS_UID));
        let instance = self
            .file_meta
            .try_get_str(Tag::MEDIA_STORAGE_SOP_INSTANCE_UID);
        self.file_meta = Dataset::new();
        if let Some(class) = class {
            self.file_meta
                .insert_str(Tag::MEDIA_STORAGE_SOP_CLASS_UID, Vr::Ui, class);
        }
        if let Some(instance) = instance {
            self.file_meta
                .insert_str(Tag::MEDIA_STORAGE_SOP_INSTANCE_UID, Vr::Ui, instance);
        }
        Self::refresh_implementation_meta(&mut self.file_meta, &self.dataset.transfer_syntax());
    }

    fn refresh_implementation_meta(meta: &mut Dataset, syntax: &TransferSyntax) {
        if !meta.contains(&Tag::FILE_META_INFORMATION_VERSION) {
            meta.insert_value(Tag::FILE_META_INFORMATION_VERSION, vec![0x00u8, 0x01u8]);
        }
        meta.insert_str(Tag::TRANSFER_SYNTAX_UID, Vr::Ui, syntax.uid());
        meta.insert_str(
            Tag::IMPLEMENTATION_CLASS_UID,
            Vr::Ui,
            IMPLEMENTATION_CLASS_UID,
        );
        meta.insert_str(
            Tag::IMPLEMENTATION_VERSION_NAME,
            Vr::Sh,
            IMPLEMENTATION_VERSION_NAME,
        );
    }

    /// Opens and parses a file from disk (FILE-01, default read options).
    pub fn open(path: impl AsRef<Path>) -> Result<Self, Error> {
        Self::open_with_options(path, &ReadOptions::default())
    }

    /// Opens a file whose text carries no (0008,0005) with `encoding` (H1;
    /// fo-dicom `DicomFile.Open(path, fallbackEncoding)`).
    pub fn open_with_encoding(
        path: impl AsRef<Path>,
        encoding: &'static encoding_rs::Encoding,
    ) -> Result<Self, Error> {
        Self::open_with_options(
            path,
            &ReadOptions::default().with_fallback_encoding(encoding),
        )
    }

    /// Opens a file honoring the [`ReadOptions`] large-value policy (FILE-02).
    ///
    /// The header and meta group are read with a bounded scan; the dataset is
    /// then parsed directly from the file so large values stay as lazy
    /// [`crate::model::buffer::FileWindow`]s instead of being copied into memory. A window serves
    /// range reads and `copy_to` streaming straight from disk; only `data()`
    /// materializes the value, once, because the buffer API returns `&[u8]`.
    pub fn open_with_options(path: impl AsRef<Path>, options: &ReadOptions) -> Result<Self, Error> {
        Self::open_streaming(path.as_ref(), options, None)
    }

    /// Opens a file and parses it until `stop` accepts a value (FILE-01; fo-dicom
    /// `DicomFile.Open(path, fallbackEncoding, stop)`).
    ///
    /// Values are read exactly like [`Self::open_with_options`], so the rest of
    /// the file stays unread once the scan stops; [`Self::is_partial`] reports
    /// whether it did.
    pub fn open_partial(
        path: impl AsRef<Path>,
        stop: &dyn Fn(&crate::io::reader::ParseState) -> bool,
    ) -> Result<Self, Error> {
        Self::open_streaming(path.as_ref(), &ReadOptions::default(), Some(stop))
    }

    /// The shared open path: streams `path` and stops when `stop` accepts a value.
    fn open_streaming(
        path: &Path,
        options: &ReadOptions,
        stop: Option<&dyn Fn(&crate::io::reader::ParseState) -> bool>,
    ) -> Result<Self, Error> {
        let mut file = std::fs::File::open(path).map_err(|e| file_err(path, "open", e))?;
        let file_len = file
            .metadata()
            .map_err(|e| file_err(path, "stat", e))?
            .len();
        if file_len < 8 {
            return Err(Error::File(FileError::InvalidFormat(
                "file is too short to be DICOM".into(),
            )));
        }

        // preamble / header
        let head_len = file_len.min(132) as usize;
        let mut head = vec![0u8; head_len];
        file.read_exact(&mut head)
            .map_err(|e| file_err(path, "read", e))?;
        let mut preamble = [0u8; 128];
        let starts_with_meta =
            |bytes: &[u8]| bytes.len() >= 2 && u16::from_le_bytes([bytes[0], bytes[1]]) == 0x0002;
        let (mut format, meta_start) = if head_len >= 132 && &head[128..132] == b"DICM" {
            preamble.copy_from_slice(&head[..128]);
            (FileFormat::Dicom3, 132u64)
        } else if starts_with_meta(&head) {
            (FileFormat::Dicom3NoPreamble, 0u64)
        } else if head_len >= 130 && starts_with_meta(&head[128..]) {
            // Legacy 128-byte preamble without the "DICM" magic.
            preamble.copy_from_slice(&head[..128]);
            (FileFormat::Dicom3NoPreamble, 128u64)
        } else {
            (FileFormat::Dicom3NoFileMetaInfo, 0u64)
        };

        // leading group 0002 (bounded, growing read)
        let (meta_block, meta_len) = read_meta_block(&mut file, meta_start, file_len)
            .map_err(|e| Error::File(FileError::InvalidFormat(format!("meta group: {e}"))))?;
        let file_meta = if meta_len > 0 {
            parse_dataset_bytes(&meta_block, &syntaxes::EXPLICIT_VR_LITTLE_ENDIAN)?
        } else {
            Dataset::new()
        };
        if meta_len > 0 && meta_start == 0 {
            format = FileFormat::Dicom3NoPreamble;
        }

        let mut dataset_offset = meta_start + meta_len;
        let syntax = match file_meta
            .try_get_str(Tag::TRANSFER_SYNTAX_UID)
            .and_then(|uid| crate::model::transfer_syntax::parse(uid.trim()).ok())
        {
            Some(syntax) => syntax,
            None => {
                let probe = read_probe(&mut file, dataset_offset, file_len);
                match dataset_syntax(&probe, file_len - dataset_offset) {
                    Ok(syntax) => syntax,
                    Err(error) if meta_len == 0 && meta_start == 0 && file_len >= 136 => {
                        let alt = read_probe(&mut file, 128, file_len);
                        match dataset_syntax(&alt, file_len - 128) {
                            Ok(syntax) => {
                                preamble.copy_from_slice(&head[..128]);
                                dataset_offset = 128;
                                format = FileFormat::Dicom3NoFileMetaInfo;
                                syntax
                            }
                            Err(_) => return Err(error),
                        }
                    }
                    Err(error) => return Err(error),
                }
            }
        };

        let (dataset, outcome, spilled) = if syntax.is_deflate() {
            // Stream the inflate straight from the file: the compressed body is
            // never held in memory. The decoded body stays in memory only up to
            // `deflated_memory_limit`; past it the decode finishes in a temp file
            // and the parse reads that file through lazy windows, so a deflated
            // instance costs frames, not its whole decompressed size.
            match crate::io::reader::inflate_body_limited(
                &mut file,
                dataset_offset,
                deflate_budget(options, file_len - dataset_offset),
                options.max_inflated_bytes,
                options.temp_dir.as_deref(),
            )? {
                crate::io::reader::InflatedBody::Memory(plain) => {
                    let (dataset, outcome) = parse_inflated(plain, &syntax, options, stop, true)?;
                    (dataset, outcome, None)
                }
                crate::io::reader::InflatedBody::Spilled(spill) => {
                    let spill_path = spill.path().to_path_buf();
                    let handle = std::fs::File::open(&spill_path)
                        .map_err(|e| file_err(&spill_path, "open", e))?;
                    let (dataset, outcome) =
                        parse_windowed_body(handle, 0, &syntax, options, stop, &spill_path, true)?;
                    (dataset, outcome, Some(spill))
                }
            }
        } else {
            let (dataset, outcome) =
                parse_windowed_body(file, dataset_offset, &syntax, options, stop, path, true)?;
            (dataset, outcome, None)
        };

        // the ACR-NEMA recognition code lives in the *dataset* (0008,0010)
        let format = match dataset.try_get_str_ref(Tag::RECOGNITION_CODE) {
            Some(code) => match code.trim() {
                "ACR-NEMA 1.0" => FileFormat::AcrNema1,
                "ACR-NEMA 2.0" => FileFormat::AcrNema2,
                _ => format,
            },
            None => format,
        };

        Ok(DicomFile {
            file_meta,
            dataset,
            format,
            is_partial: outcome != crate::io::reader::ReadOutcome::Success,
            preamble,
            source: Some(path.to_path_buf()),
            spooled: None,
            spooled_dataset: false,
            backing: spilled,
        })
    }

    /// Parses from a byte slice.
    ///
    /// The slice is parsed in place: it is not copied into a `Vec` first, which
    /// matters for the C-STORE sink that already holds the dataset in memory.
    pub fn from_bytes(bytes: &[u8], options: &ReadOptions) -> Result<Self, Error> {
        Self::parse_raw(bytes, options)
    }

    /// Parses a bare data set body that starts at the beginning of `path`.
    ///
    /// A received C-STORE body carries no preamble and no file meta (PS3.7
    /// §9.3), so it cannot go through [`Self::open_with_options`]. Values are
    /// read with the configured large-value policy, and a truncated body is a
    /// typed error rather than a partial instance.
    ///
    /// Returns the dataset plus, when a deflated body had to be decompressed into
    /// a temp file, the spill that backs its windows: keep it alive with the
    /// dataset via [`Self::from_dataset_with_spool`] or [`Self::with_backing`].
    /// Without a spill the caller keeps `path` alive, because the windows read
    /// from it.
    pub fn open_dataset_body(
        path: impl AsRef<Path>,
        syntax: Arc<TransferSyntax>,
        options: &ReadOptions,
    ) -> Result<(Dataset, Option<Arc<crate::model::buffer::TempFileSpill>>), Error> {
        let path = path.as_ref();
        let file = std::fs::File::open(path).map_err(|e| file_err(path, "open", e))?;
        Self::open_dataset_body_from(file, path, syntax, options)
    }

    /// [`Self::open_dataset_body`] from a handle the caller already opened.
    ///
    /// Use this when the path must not be opened twice — a spool created with
    /// `create_new` for a received body, where a second open by path could follow
    /// a file swapped into the directory. `label` only names the source in error
    /// text. The handle is rewound, so its position on entry does not matter.
    pub fn open_dataset_body_from(
        mut file: std::fs::File,
        label: &Path,
        syntax: Arc<TransferSyntax>,
        options: &ReadOptions,
    ) -> Result<(Dataset, Option<Arc<crate::model::buffer::TempFileSpill>>), Error> {
        let len = file
            .metadata()
            .map_err(|e| file_err(label, "stat", e))?
            .len();
        if syntax.is_deflate() {
            return match crate::io::reader::inflate_body_limited(
                &mut file,
                0,
                deflate_budget(options, len),
                options.max_inflated_bytes,
                options.temp_dir.as_deref(),
            )? {
                crate::io::reader::InflatedBody::Memory(plain) => {
                    let (dataset, outcome) = parse_inflated(plain, &syntax, options, None, true)?;
                    if outcome != crate::io::reader::ReadOutcome::Success {
                        return Err(truncated_body(outcome));
                    }
                    Ok((dataset, None))
                }
                crate::io::reader::InflatedBody::Spilled(spill) => {
                    let spill_path = spill.path().to_path_buf();
                    let handle = std::fs::File::open(&spill_path)
                        .map_err(|e| file_err(&spill_path, "open", e))?;
                    let (dataset, outcome) =
                        parse_windowed_body(handle, 0, &syntax, options, None, &spill_path, true)?;
                    if outcome != crate::io::reader::ReadOutcome::Success {
                        return Err(truncated_body(outcome));
                    }
                    Ok((dataset, Some(spill)))
                }
            };
        }
        let (dataset, outcome) = parse_windowed_body(file, 0, &syntax, options, None, label, true)?;
        if outcome != crate::io::reader::ReadOutcome::Success {
            return Err(truncated_body(outcome));
        }
        Ok((dataset, None))
    }

    /// Converts known legacy MSB-first native 1-bit Pixel Data to DICOM
    /// LSB-first order. Call **once**, before rendering, appending or saving.
    ///
    /// Bit order cannot be inferred from the SOP Class or the pixel bytes.
    /// Applying this to a standard file would reverse its samples. Conversion
    /// is lazy and operates on the continuous bitstream across frame boundaries.
    pub fn normalize_msb_first_pixel_data(&mut self) -> Result<(), Error> {
        use crate::model::buffer::BitReversedBuffer;
        use crate::model::element::DicomElement;
        use crate::pixel::pixel_err;

        if self.dataset.transfer_syntax().is_encapsulated()
            || self.dataset.try_get::<u16>(Tag::BITS_ALLOCATED) != Some(1)
        {
            return Err(pixel_err("expected native 1-bit Pixel Data"));
        }
        let element = self.dataset.get_element(Tag::PIXEL_DATA)?;
        let buffer = element
            .value()
            .as_buffer()
            .filter(|b| {
                b.bulk_uri().is_none() && b.size() > 0 && matches!(element.vr(), Vr::Ob | Vr::Ow)
            })
            .ok_or_else(|| pixel_err("expected native OB or OW pixel bytes"))?;
        let normalized = DicomElement::new_bytes(
            Tag::PIXEL_DATA,
            element.vr(),
            Arc::new(BitReversedBuffer::new(buffer.clone())),
        );
        self.dataset.try_insert_or_update(normalized)?;
        self.invalidate_received_spool();
        Ok(())
    }

    /// Replaces the top-level Pixel Data in the original file bytes.
    ///
    /// The preamble, file meta and all other data elements are copied byte for byte,
    /// including text from legacy files with no declared character set. This does
    /// not apply edits to the original metadata or perform de-identification.
    ///
    /// Both inputs must use the same, non-deflated Transfer Syntax. Supply a
    /// replacement dataset with matching pixel layout, pixel padding, palette,
    /// color profile, overlay data and lossy compression attributes, and pixel
    /// data already encoded in that syntax.
    /// Legacy encapsulated OW input is accepted and written as standard OB.
    /// The caller is responsible for the pixel content, including compressed
    /// bitstreams, embedded overlays and lossy history.
    /// Signed instances and extended offset tables are not supported.
    pub fn replace_pixel_data(source: &[u8], replacement: &Dataset) -> Result<Vec<u8>, Error> {
        let (_, meta, body, _) = detect(source)?;
        let meta = meta.ok_or_else(|| {
            Error::other("replacing Pixel Data requires file meta with a Transfer Syntax UID")
        })?;
        let meta = parse_dataset_bytes(meta, &syntaxes::EXPLICIT_VR_LITTLE_ENDIAN)?;
        let uid = meta.get_str(Tag::TRANSFER_SYNTAX_UID)?;
        let syntax = crate::model::transfer_syntax::parse(uid.trim())?;
        let prefix_len = source.len() - body.len();
        crate::io::pixel_replacement::replace(&source[..prefix_len], body, &syntax, replacement)
    }

    /// Parses from any reader (FILE-01, M2).
    ///
    /// A stream up to [`ReadOptions::stream_spool_threshold`] bytes is parsed
    /// from memory. Anything larger is spooled to a temporary file — never
    /// `read_to_end`ed into RAM — and parsed with the file's lazy value windows;
    /// the temporary file is owned by the returned [`DicomFile`] and deleted when
    /// it (and every value window in it) is dropped.
    pub fn from_reader<R: Read>(reader: &mut R, options: &ReadOptions) -> Result<Self, Error> {
        let limit = options.stream_spool_threshold;
        // read one byte past the threshold: that is enough to tell which path to
        // take, and the prefix is reused by the spool. The `Take` is scoped, so
        // the spool continues from the reader itself and never loses its tail.
        let mut head = Vec::new();
        {
            let mut window = (&mut *reader).take(limit.saturating_add(1));
            window
                .read_to_end(&mut head)
                .map_err(|e| io_context_err("read", e))?;
        }
        if head.len() as u64 <= limit {
            let mut file = Self::parse_raw(&head, options)?;
            file.source = None;
            return Ok(file);
        }
        let (path, len) = spool_stream(&head, reader, options.temp_dir.as_deref())?;
        // Own the temp file from here on: every error return below drops the
        // guard and deletes it. Only a successful parse transfers it into the
        // returned file's `backing` field.
        let spill = crate::model::buffer::TempFileSpill::from_temp_file(path.clone(), len)
            .map_err(|e| io_context_err("spool", e))?;
        let mut file = Self::open_with_options(&path, options)?;
        // a stream has no path of its own: the spool is an implementation detail
        file.source = None;
        file.backing = Some(Arc::new(spill));
        Ok(file)
    }

    /// Parses a complete file image already in memory.
    fn parse_raw(raw: &[u8], options: &ReadOptions) -> Result<Self, Error> {
        let (format, meta_bytes, dataset_bytes, has_preamble) = detect(raw)?;
        let mut preamble = [0u8; 128];
        if has_preamble {
            preamble.copy_from_slice(&raw[..128]);
        }

        // file meta is always Explicit VR Little Endian
        let file_meta = match meta_bytes {
            Some(meta) => parse_dataset_bytes(meta, &syntaxes::EXPLICIT_VR_LITTLE_ENDIAN)?,
            None => Dataset::new(),
        };

        let syntax = match file_meta
            .try_get_str(Tag::TRANSFER_SYNTAX_UID)
            .and_then(|uid| crate::model::transfer_syntax::parse(uid.trim()).ok())
        {
            Some(syntax) => syntax,
            None => dataset_syntax(dataset_bytes, dataset_bytes.len() as u64)?,
        };

        let (dataset, outcome, spilled) = parse_dataset_with(dataset_bytes, &syntax, options)?;
        // the ACR-NEMA recognition code lives in the *dataset* (0008,0010)
        let format = match dataset.try_get_str_ref(Tag::RECOGNITION_CODE) {
            Some(code) => match code.trim() {
                "ACR-NEMA 1.0" => FileFormat::AcrNema1,
                "ACR-NEMA 2.0" => FileFormat::AcrNema2,
                _ => format,
            },
            None => format,
        };

        Ok(DicomFile {
            file_meta,
            dataset,
            format,
            is_partial: outcome != crate::io::reader::ReadOutcome::Success,
            preamble,
            source: None,
            spooled: None,
            spooled_dataset: false,
            backing: spilled,
        })
    }

    /// Writes the file to disk (FILE-05).
    pub fn save(&self, path: impl AsRef<Path>) -> Result<(), Error> {
        self.save_with(path, &WriteOptions::default())
    }
    /// Writes the file to disk using the given write options
    /// (fo-dicom `Save(string, DicomWriteOptions)`).
    ///
    /// The file is streamed through the writer (M2): no `Vec` of the whole file
    /// is built. It goes to a sibling temporary file that is renamed into place,
    /// so a failure mid-write never destroys an existing destination.
    ///
    /// ponytail: the rename replaces a destination symlink instead of writing
    /// through it; follow the link here if that ever matters to a caller.
    pub fn save_with(&self, path: impl AsRef<Path>, options: &WriteOptions) -> Result<(), Error> {
        let path = path.as_ref();
        write_atomically(path, |out| self.write_stream(&mut *out, options))
    }

    /// Saves a file built by [`Self::from_dataset_with_spool`].
    ///
    /// The unmodified wire body is copied verbatim behind a rebuilt header.
    /// This preserves private encodings, compressed data and unusual lengths.
    /// After file anonymization or explicit bit-order conversion the original
    /// spool is ineligible, so this uses [`Self::save_with`] instead.
    ///
    /// Direct edits to the public dataset cannot be detected automatically.
    /// Always use [`Self::save_with`] after making such edits.
    pub fn save_received(
        &self,
        path: impl AsRef<Path>,
        options: &WriteOptions,
    ) -> Result<(), Error> {
        let path = path.as_ref();
        let Some(spool) = self.spooled.as_ref() else {
            return Err(Error::File(FileError::Other(
                "save_received requires a file built from a bare dataset spool".into(),
            )));
        };
        if !self.spooled_dataset {
            return self.save_with(path, options);
        }
        let spool_len = spool.size();
        write_atomically(path, |out| {
            self.write_prefix(&mut *out, options)?;
            spool
                .copy_to(&mut *out)
                .map_err(|e| file_err(path, "write", e))?;
            // PS3.5 A.5: a deflated stream may need one trailing 00 to keep
            // the file even. For other syntaxes an odd body is already
            // malformed, so the pad only keeps the total file length even.
            if spool_len % 2 == 1 {
                out.write_all(&[0])
                    .map_err(|e| file_err(path, "write", e))?;
            }
            Ok(())
        })
    }

    /// Serializes preamble, meta group and dataset into memory (FILE-05).
    ///
    /// Kept for callers that need the whole image as bytes; `save_with`/`write`
    /// stream instead (M2).
    pub fn to_bytes(&self, options: &WriteOptions) -> Result<Vec<u8>, Error> {
        #[cfg(test)]
        TO_BYTES_CALLS.with(|count| count.set(count.get() + 1));
        let mut out = Vec::new();
        self.write_stream(&mut out, options)?;
        Ok(out)
    }

    /// The one streaming implementation behind [`Self::to_bytes`], [`Self::write`]
    /// and [`Self::save_with`] (M2): preamble, meta group, then the dataset —
    /// deflated in flight when the transfer syntax asks for it.
    pub(crate) fn write_stream<W: Write>(
        &self,
        out: &mut W,
        options: &WriteOptions,
    ) -> Result<(), Error> {
        self.write_prefix(out, options)?;
        // the dataset keeps its own syntax; deflated bodies are compressed
        let syntax = self.dataset.transfer_syntax();
        if syntax.is_deflate() {
            let mut counted = CountingWriter {
                inner: out,
                written: 0,
            };
            {
                let mut encoder = flate2::write::DeflateEncoder::new(
                    &mut counted,
                    flate2::Compression::default(),
                );
                DicomWriter::new(options.clone()).write_dataset(
                    &self.dataset,
                    &syntaxes::EXPLICIT_VR_LITTLE_ENDIAN,
                    &mut encoder,
                )?;
                encoder.finish().map_err(|e| {
                    Error::Writer(crate::error::WriterError(format!("deflate: {e}")))
                })?;
            }
            // PS3.5 A.5: a deflated file is padded to an even length
            if counted.written % 2 == 1 {
                counted
                    .inner
                    .write_all(&[0])
                    .map_err(|e| io_context_err("write", e))?;
            }
        } else {
            DicomWriter::new(options.clone()).write_dataset(&self.dataset, &syntax, out)?;
        }
        Ok(())
    }

    /// Writes the 128-byte preamble, `DICM` and the refreshed file meta group,
    /// without the dataset.
    ///
    /// Split out of [`Self::write_stream`] so [`Self::save_received`] can put
    /// the received dataset bytes behind the same prefix. The produced prefix
    /// bytes are identical to the ones `write_stream` starts with.
    fn write_prefix<W: Write>(&self, out: &mut W, options: &WriteOptions) -> Result<(), Error> {
        if !self.format.is_saveable() {
            return Err(Error::File(FileError::FormatNotSaveable(format!(
                "{:?}",
                self.format
            ))));
        }
        out.write_all(&self.preamble)
            .and_then(|()| out.write_all(b"DICM"))
            .map_err(|e| io_context_err("write", e))?;
        let meta = self.refreshed_meta()?;
        // PS3.10 Table 7.1-1: (0002,0000) File Meta Information Group Length is
        // Type 1 (required), so always recalculate it for the meta group whatever
        // the caller's dataset option says.
        let meta_options = WriteOptions {
            keep_group_lengths: true,
            ..options.clone()
        };
        DicomWriter::new(meta_options).write_dataset(
            &meta,
            &syntaxes::EXPLICIT_VR_LITTLE_ENDIAN,
            out,
        )?;
        Ok(())
    }

    /// Length of the 128-byte preamble, `DICM` magic and encoded file meta
    /// group, without serializing the dataset. Used to place record offsets
    /// while writing a media storage directory (FILE-05).
    pub(crate) fn encoded_prefix_len(&self, options: &WriteOptions) -> Result<u64, Error> {
        if !self.format.is_saveable() {
            return Err(Error::File(FileError::FormatNotSaveable(format!(
                "{:?}",
                self.format
            ))));
        }
        let meta = self.refreshed_meta()?;
        let meta_options = WriteOptions {
            keep_group_lengths: true,
            ..options.clone()
        };
        let meta_len = DicomWriter::new(meta_options)
            .dataset_length(&meta, &syntaxes::EXPLICIT_VR_LITTLE_ENDIAN)?;
        Ok(132 + meta_len)
    }

    /// Writes to an arbitrary writer, streaming (M2).
    pub fn write<W: Write>(&self, out: &mut W, options: &WriteOptions) -> Result<(), Error> {
        self.write_stream(out, options)
    }

    /// FILE-06: true when `path` carries the 128-byte preamble + `DICM`.
    pub fn has_valid_header(path: impl AsRef<Path>) -> bool {
        let Ok(mut f) = std::fs::File::open(path) else {
            return false;
        };
        let mut magic = [0u8; 4];
        if f.seek(std::io::SeekFrom::Start(128)).is_err() {
            return false;
        }
        f.read_exact(&mut magic).is_ok() && &magic == b"DICM"
    }

    /// Meta group with Implementation identity refreshed and the dataset's
    /// transfer syntax recorded; rebuilt from the dataset when absent.
    fn refreshed_meta(&self) -> Result<Dataset, Error> {
        let mut meta = self.file_meta.clone();
        // PS3.10 Table 7.1-1: FileMetaInformationVersion is Type 1 and always
        // 00\01, even when an incoming meta group omitted it (fo-dicom
        // DicomFileMetaInformation always sets Version).
        Self::refresh_implementation_meta(&mut meta, &self.dataset.transfer_syntax());
        // The media storage SOP class must describe the dataset's own SOP, never
        // a guessed secondary-capture default; an inconsistent meta group is an
        // error, and a dataset with no SOP class cannot build a file (review #8).
        let dataset_sop_class = self
            .dataset
            .try_get_str(Tag::SOP_CLASS_UID)
            .map(|value| crate::model::padding::trim_uid(&value).to_string());
        let existing_sop_class = meta
            .try_get_str(Tag::MEDIA_STORAGE_SOP_CLASS_UID)
            .map(|value| crate::model::padding::trim_uid(&value).to_string());
        match (dataset_sop_class, existing_sop_class) {
            (Some(class), Some(existing)) => {
                if existing != class.as_str() {
                    return Err(Error::File(FileError::Other(format!(
                        "file meta MediaStorageSOPClassUID {existing} disagrees with dataset SOPClassUID {class}"
                    ))));
                }
            }
            (Some(class), None) => {
                meta.insert_str(Tag::MEDIA_STORAGE_SOP_CLASS_UID, Vr::Ui, class);
            }
            (None, Some(_)) => {}
            (None, None) => {
                return Err(Error::File(FileError::Other(
                    "dataset has no SOPClassUID; cannot build file meta information".into(),
                )));
            }
        }
        // IO-02: the Media Storage SOP Instance must describe the dataset's own
        // SOP instance on every save (PS3.10 Table 7.1-1), exactly like the class
        // UID above. Only filling it when absent left a stale instance UID after a
        // re-save that changed (e.g. regenerated) the dataset's SOPInstanceUID.
        match (
            self.dataset
                .try_get_str(Tag::SOP_INSTANCE_UID)
                .map(|value| crate::model::padding::trim_uid(&value).to_string()),
            meta.try_get_str(Tag::MEDIA_STORAGE_SOP_INSTANCE_UID)
                .map(|value| crate::model::padding::trim_uid(&value).to_string()),
        ) {
            (Some(instance), Some(existing)) => {
                if existing != instance.as_str() {
                    meta.insert_str(Tag::MEDIA_STORAGE_SOP_INSTANCE_UID, Vr::Ui, instance);
                }
            }
            (Some(instance), None) => {
                meta.insert_str(Tag::MEDIA_STORAGE_SOP_INSTANCE_UID, Vr::Ui, instance);
            }
            // A Media Storage Directory file has no (0008,0018) of its own: its
            // identity is the meta group's (0002,0003), which is kept as is.
            (None, Some(_)) => {}
            // PS3.10 Table 7.1-1: MediaStorageSOPInstanceUID is Type 1, and for
            // an ordinary instance it must equal the dataset's (0008,0018). With
            // neither present there is nothing to identify, so no UID is invented
            // (the old fallback generated one that matched nothing in the data).
            (None, None) => {
                return Err(Error::File(FileError::Other(
                    "dataset has no SOPInstanceUID; cannot build file meta information".into(),
                )));
            }
        }
        // the file meta group is always Explicit VR LE; drop the stale length and
        // seed a placeholder, because the writer recalculates a present
        // (0002,0000) but no longer invents a missing one (L2)
        meta.insert_value_with_vr(Tag::FILE_META_INFORMATION_GROUP_LENGTH, Vr::Ul, 0u32);
        Ok(meta)
    }
}

/// Raw file split: format, optional meta bytes, dataset bytes (FILE-03).
type Split<'a> = (FileFormat, Option<&'a [u8]>, &'a [u8], bool);

/// Maps the file-level read policy to the parser's large-value policy.
fn policy_of(read: FileReadOption) -> LargeValuePolicy {
    match read {
        FileReadOption::SkipLargeTags => LargeValuePolicy::Skip,
        FileReadOption::ReadAll => LargeValuePolicy::Materialize,
        FileReadOption::Default | FileReadOption::ReadLargeOnDemand => LargeValuePolicy::OnDemand,
    }
}

/// The in-memory budget for decoding a deflated body of `compressed_len` bytes.
///
/// The compressed size is a lower bound on the inflated one (DEFLATE stores
/// incompressible data with at most a tiny overhead), so a body already past
/// [`ReadOptions::deflated_memory_limit`] goes straight to the temp-file sink
/// rather than filling the budget first and copying it out. A smaller body may
/// still inflate past the limit, which the sink checks as it goes.
fn deflate_budget(options: &ReadOptions, compressed_len: u64) -> u64 {
    if compressed_len > options.deflated_memory_limit {
        0
    } else {
        options.deflated_memory_limit
    }
}

/// Typed error for a dataset body that ended before its elements were complete.
fn truncated_body(outcome: crate::io::reader::ReadOutcome) -> Error {
    Error::Reader(crate::error::ReaderError::Other(format!(
        "truncated dataset body ({outcome:?})"
    )))
}

/// Parses the dataset body at `offset` of `file` with lazy value windows.
///
/// One shared handle backs every window, so an uncompressed file with many
/// large values holds one descriptor; a spilled deflated body is parsed exactly
/// like a file, which is what makes its frames cost a read each instead of the
/// whole decompressed size.
fn parse_windowed_body(
    mut file: std::fs::File,
    offset: u64,
    syntax: &Arc<TransferSyntax>,
    options: &ReadOptions,
    stop: Option<&dyn Fn(&crate::io::reader::ParseState) -> bool>,
    label: &Path,
    partial_on_eof: bool,
) -> Result<(Dataset, crate::io::reader::ReadOutcome), Error> {
    file.seek(SeekFrom::Start(offset))
        .map_err(|e| file_err(label, "seek", e))?;
    // Buffered reads: the parser issues several small reads per element, and
    // each one used to be its own syscall. This is safe because the source
    // tracks its own position instead of asking the stream, so the buffer is
    // never consulted for offsets.
    let buffered = std::io::BufReader::with_capacity(64 * 1024, file);
    let shared = Arc::new(
        buffered
            .get_ref()
            .try_clone()
            .map_err(|e| file_err(label, "clone", e))?,
    );
    let mut source = ByteSourceReader::new(buffered, syntax.endian()).with_shared_file(shared);
    let reader = DicomReader {
        large_object_size: options.large_object_size,
        large_policy: policy_of(options.read),
        partial_on_eof,
        convert_wrong_length_to_un: options.convert_wrong_length_to_un,
        inherit_private_creator: options.inherit_private_creator,
        fallback_encoding: options.fallback_encoding,
        ..DicomReader::default()
    };
    let mut builder = DatasetBuilder::with_transfer_syntax_and_fallback(
        syntax.clone(),
        options.fallback_encodings(),
    );
    let outcome = reader.read(&mut source, syntax, &mut builder, stop)?;
    Ok((builder.into_dataset(), outcome))
}

/// Parses a dataset byte slice honoring the large-value policy (FILE-02).
///
/// A deflated body is inflated into an owned allocation and parsed with that
/// allocation as the window source: an `OnDemand` large value is a zero-copy
/// range over the inflated bytes. Past [`ReadOptions::deflated_memory_limit`]
/// the decode finishes in a temp file instead and the returned spill must be
/// kept alive with the dataset. A non-deflated slice is caller-owned and cannot
/// be owned by the windows, so `ReadLargeOnDemand` still falls back to
/// materializing there.
fn parse_dataset_with(
    bytes: &[u8],
    syntax: &Arc<TransferSyntax>,
    options: &ReadOptions,
) -> Result<Inflated, Error> {
    if syntax.is_deflate() {
        match crate::io::reader::inflate_body_limited(
            &mut std::io::Cursor::new(bytes),
            0,
            deflate_budget(options, bytes.len() as u64),
            options.max_inflated_bytes,
            options.temp_dir.as_deref(),
        )? {
            crate::io::reader::InflatedBody::Memory(plain) => {
                let (dataset, outcome) = parse_inflated(plain, syntax, options, None, true)?;
                Ok((dataset, outcome, None))
            }
            crate::io::reader::InflatedBody::Spilled(spill) => {
                let spill_path = spill.path().to_path_buf();
                let handle = std::fs::File::open(&spill_path)
                    .map_err(|e| file_err(&spill_path, "open", e))?;
                let (dataset, outcome) =
                    parse_windowed_body(handle, 0, syntax, options, None, &spill_path, true)?;
                Ok((dataset, outcome, Some(spill)))
            }
        }
    } else {
        let (dataset, outcome) = parse_slice(bytes, syntax, options, None)?;
        Ok((dataset, outcome, None))
    }
}

/// A parsed body plus the temp spill that owns its windows, when it spilled.
type Inflated = (
    Dataset,
    crate::io::reader::ReadOutcome,
    Option<Arc<crate::model::buffer::TempFileSpill>>,
);

/// Parses an inflated deflated body while sharing its allocation with the
/// large-value windows (RD-04/T10).
///
/// The [`bytes::Bytes`] move keeps the allocation, and every `RangeBuffer`
/// produced by the parser points into it; the dataset therefore owns the body
/// for as long as it holds a window, with no per-value copy. The trade-off is
/// retention: keeping one large value keeps the whole inflated body resident,
/// whereas a copy would have released it once parsing ended.
fn parse_inflated(
    plain: Vec<u8>,
    syntax: &Arc<TransferSyntax>,
    options: &ReadOptions,
    stop: Option<&dyn Fn(&crate::io::reader::ParseState) -> bool>,
    partial_on_eof: bool,
) -> Result<(Dataset, crate::io::reader::ReadOutcome), Error> {
    let bytes = bytes::Bytes::from(plain);
    let shared: crate::model::buffer::SharedBuffer =
        Arc::new(crate::model::buffer::MemoryBuffer::new(bytes.clone()));
    parse_slice_with_window(&bytes, syntax, options, stop, Some(shared), partial_on_eof)
}

/// Parses an already-inflated dataset slice without copying it again
/// (`Cursor<&[u8]>` borrows the bytes).
fn parse_slice(
    bytes: &[u8],
    syntax: &Arc<TransferSyntax>,
    options: &ReadOptions,
    stop: Option<&dyn Fn(&crate::io::reader::ParseState) -> bool>,
) -> Result<(Dataset, crate::io::reader::ReadOutcome), Error> {
    parse_slice_with_window(bytes, syntax, options, stop, None, true)
}

/// [`parse_slice`] with an optional in-memory window source for large values.
fn parse_slice_with_window(
    bytes: &[u8],
    syntax: &Arc<TransferSyntax>,
    options: &ReadOptions,
    stop: Option<&dyn Fn(&crate::io::reader::ParseState) -> bool>,
    window: Option<crate::model::buffer::SharedBuffer>,
    partial_on_eof: bool,
) -> Result<(Dataset, crate::io::reader::ReadOutcome), Error> {
    let mut source = ByteSourceReader::new(Cursor::new(bytes), syntax.endian());
    if let Some(window) = window {
        source = source.with_shared_window(window);
    }
    let reader = DicomReader {
        large_object_size: options.large_object_size,
        large_policy: policy_of(options.read),
        partial_on_eof,
        convert_wrong_length_to_un: options.convert_wrong_length_to_un,
        inherit_private_creator: options.inherit_private_creator,
        fallback_encoding: options.fallback_encoding,
        ..DicomReader::default()
    };
    let mut builder = DatasetBuilder::with_transfer_syntax_and_fallback(
        syntax.clone(),
        options.fallback_encodings(),
    );
    let outcome = reader.read(&mut source, syntax, &mut builder, stop)?;
    Ok((builder.into_dataset(), outcome))
}

/// Builds lazy [`crate::model::buffer::FileWindow`]s over a file for the parser (FILE-02).
///
/// Holds one shared `Arc<File>`; every window clone-references it and reads
/// with positional I/O, so a file with many large values still holds one fd.
/// Reads up to 4 KiB at `start` for transfer-syntax probing.
fn read_probe(file: &mut std::fs::File, start: u64, file_len: u64) -> Vec<u8> {
    let take = file_len.saturating_sub(start).min(4096) as usize;
    let mut buf = vec![0u8; take];
    if file
        .seek(SeekFrom::Start(start))
        .and_then(|_| file.read_exact(&mut buf))
        .is_err()
    {
        return Vec::new();
    }
    buf
}

enum MetaScan {
    /// A group-0002 run ended at `usize` bytes.
    Run(usize),
    /// The first group is not 0x0002 (no meta group).
    None,
    /// Ran out of buffered bytes while still inside group 0002.
    More,
}

/// Reads the leading group 0002 element run, growing the buffer as needed so a
/// large file is never read whole. Returns the meta bytes and their length.
///
/// The buffer grows geometrically; each growth reads only the newly needed
/// bytes from the one already-seeked file position, so the bytes read are
/// O(n) rather than re-reading the prefix on every step.
fn read_meta_block(
    file: &mut std::fs::File,
    start: u64,
    file_len: u64,
) -> std::io::Result<(Vec<u8>, u64)> {
    // CORE-22: never truncate the remaining file size into `usize`
    let avail = usize::try_from(file_len.saturating_sub(start)).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "file is larger than the platform address space",
        )
    })?;
    file.seek(SeekFrom::Start(start))?;
    let mut buf: Vec<u8> = Vec::new();
    let mut want = avail.min(4096);
    loop {
        let take = want.min(avail);
        if buf.len() < take {
            let old = buf.len();
            buf.resize(take, 0);
            file.read_exact(&mut buf[old..])?;
        }
        match scan_meta(&buf) {
            MetaScan::Run(len) => {
                if len == buf.len() && take < avail {
                    // IO-08: the window ended exactly on an element boundary but
                    // more bytes remain, so the meta group may continue past the
                    // window; grow instead of declaring it complete.
                    want = take.saturating_mul(2).min(avail);
                } else {
                    return Ok((buf[..len].to_vec(), len as u64));
                }
            }
            MetaScan::None => return Ok((Vec::new(), 0)),
            MetaScan::More => {
                if take == avail {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "meta group is truncated",
                    ));
                }
                // A bogus element length makes `scan_meta` ask for more on every
                // pass; cap the growth so a crafted file cannot force the whole
                // file into memory (a real meta group is tiny).
                const MAX_META_BYTES: usize = 4 * 1024 * 1024;
                if take >= MAX_META_BYTES {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "meta group exceeds the maximum size",
                    ));
                }
                want = (take.saturating_mul(2)).min(avail);
            }
        }
    }
}

/// Why a group-0002 element cannot be consumed from the buffer it sits in.
enum MetaStep {
    /// Fewer bytes than a full element header are buffered.
    Incomplete,
    /// The declared value length overflows the address space (CORE-22).
    Overflow,
    /// The header is complete but the value runs past the buffer.
    Truncated,
}

/// End offset of the group-0002 element at `pos` in `buf`.
///
/// Group-0002 elements are always Explicit VR Little Endian, so the header can
/// be walked without a transfer syntax. A blank VR (T1) uses the group-0002
/// dictionary VR and an unrecognised VR (T2) falls back to the implicit 32-bit
/// length, matching the main reader. The single walker is shared by the
/// streaming [`scan_meta`] (which turns every failure into "read more") and the
/// in-memory [`split_meta`] (which reports it), so the two paths cannot disagree
/// about where the meta group ends.
fn meta_element_end(buf: &[u8], pos: usize) -> Result<usize, MetaStep> {
    if pos + 8 > buf.len() {
        return Err(MetaStep::Incomplete);
    }
    let code = [buf[pos + 4], buf[pos + 5]];
    let (len, header) = match Vr::try_parse(&code) {
        Some(vr) => {
            if vr.is_16bit_length() {
                (u16::from_le_bytes([buf[pos + 6], buf[pos + 7]]) as usize, 8)
            } else {
                if pos + 12 > buf.len() {
                    return Err(MetaStep::Incomplete);
                }
                (
                    u32::from_le_bytes([buf[pos + 8], buf[pos + 9], buf[pos + 10], buf[pos + 11]])
                        as usize,
                    12,
                )
            }
        }
        None if code == [0x20, 0x20] => {
            // T1: two spaces stand in for the VR; the group-0002 dictionary
            // VR decides whether the length field is 16- or 32-bit.
            let tag = Tag::new(
                u16::from_le_bytes([buf[pos], buf[pos + 1]]),
                u16::from_le_bytes([buf[pos + 2], buf[pos + 3]]),
            );
            let vr = meta_dictionary_vr(&tag);
            if vr.is_16bit_length() {
                (u16::from_le_bytes([buf[pos + 6], buf[pos + 7]]) as usize, 8)
            } else {
                if pos + 12 > buf.len() {
                    return Err(MetaStep::Incomplete);
                }
                (
                    u32::from_le_bytes([buf[pos + 8], buf[pos + 9], buf[pos + 10], buf[pos + 11]])
                        as usize,
                    12,
                )
            }
        }
        None => {
            // T2: the two bytes are the head of a 32-bit implicit length.
            (
                u32::from_le_bytes([buf[pos + 4], buf[pos + 5], buf[pos + 6], buf[pos + 7]])
                    as usize,
                8,
            )
        }
    };
    let end = pos
        .checked_add(header)
        .and_then(|p| p.checked_add(len))
        .ok_or(MetaStep::Overflow)?;
    if end > buf.len() {
        return Err(MetaStep::Truncated);
    }
    Ok(end)
}

fn meta_dictionary_vr(tag: &Tag) -> Vr {
    crate::model::dictionary::dictionary()
        .find_entry(tag)
        .and_then(|entry| {
            if entry.keyword == "Unknown" {
                None
            } else {
                entry.vrs.first().copied()
            }
        })
        .unwrap_or(Vr::Un)
}

/// Walks group-0002 elements (always Explicit VR LE) over `buf`.
fn scan_meta(buf: &[u8]) -> MetaScan {
    if buf.len() < 8 {
        return MetaScan::More;
    }
    if u16::from_le_bytes([buf[0], buf[1]]) != 0x0002 {
        return MetaScan::None;
    }
    let mut pos = 0usize;
    while pos + 8 <= buf.len() {
        if u16::from_le_bytes([buf[pos], buf[pos + 1]]) != 0x0002 {
            return MetaScan::Run(pos);
        }
        // every failure means the buffered prefix is not a complete element:
        // ask for more bytes and let the caller's EOF check report it
        let Ok(end) = meta_element_end(buf, pos) else {
            return MetaScan::More;
        };
        pos = end;
    }
    // all buffered bytes consumed; if that is exactly an element boundary the
    // run is complete (the caller decides whether more bytes remain), otherwise
    // a partial header/value is still outstanding
    if pos == buf.len() && pos > 0 {
        MetaScan::Run(pos)
    } else {
        MetaScan::More
    }
}

fn detect(raw: &[u8]) -> Result<Split<'_>, Error> {
    if raw.len() < 8 {
        return Err(Error::File(FileError::InvalidFormat(
            "file is too short to be DICOM".into(),
        )));
    }
    // Dicom3: preamble + DICM magic
    if raw.len() >= 132 && &raw[128..132] == b"DICM" {
        let (meta, dataset) = split_meta(&raw[132..])?;
        return Ok((FileFormat::Dicom3, meta, dataset, true));
    }
    // otherwise the file starts with the meta group or the dataset
    let primary = split_meta(raw);
    if let Ok((meta, dataset)) = &primary {
        if meta.is_some() {
            return Ok((FileFormat::Dicom3NoPreamble, *meta, dataset, false));
        }
    }
    // A legacy 128-byte preamble without "DICM" (or with a bad header at
    // offset 0): try the same layout at offset 128. Keep the preamble bytes so
    // a re-save preserves them.
    if raw.len() >= 136 {
        if let Ok((meta, dataset)) = split_meta(&raw[128..]) {
            if meta.is_some() {
                return Ok((FileFormat::Dicom3NoPreamble, meta, dataset, true));
            }
            // A legacy preamble followed directly by a bare dataset: use it
            // only when offset 0 does not look like a valid dataset.
            let primary_ok = match &primary {
                Ok((_, primary_dataset)) => {
                    dataset_syntax(primary_dataset, primary_dataset.len() as u64).is_ok()
                }
                Err(_) => false,
            };
            if !primary_ok && dataset_syntax(dataset, dataset.len() as u64).is_ok() {
                return Ok((FileFormat::Dicom3NoFileMetaInfo, None, dataset, true));
            }
        }
    }
    match primary {
        Ok((meta, dataset)) => {
            let format = if meta.is_some() {
                FileFormat::Dicom3NoPreamble
            } else {
                FileFormat::Dicom3NoFileMetaInfo
            };
            Ok((format, meta, dataset, false))
        }
        Err(e) => Err(e),
    }
}

/// Splits leading group 0002 elements from the dataset that follows.
fn split_meta(raw: &[u8]) -> Result<(Option<&[u8]>, &[u8]), Error> {
    if raw.len() < 8 {
        return Err(Error::File(FileError::InvalidFormat(
            "truncated header".into(),
        )));
    }
    let group = u16::from_le_bytes([raw[0], raw[1]]);
    if group != 0x0002 {
        return Ok((None, raw));
    }
    // Walk group 0002 elements (always Explicit VR Little Endian) to find
    // where the dataset starts.
    let mut pos = 0usize;
    while pos + 8 <= raw.len() {
        let g = u16::from_le_bytes([raw[pos], raw[pos + 1]]);
        if g != 0x0002 {
            break;
        }
        pos = match meta_element_end(raw, pos) {
            Ok(end) => end,
            Err(MetaStep::Incomplete) => break,
            Err(MetaStep::Overflow) => {
                return Err(Error::File(FileError::InvalidFormat(
                    "meta group element length overflows the address space".into(),
                )))
            }
            Err(MetaStep::Truncated) => {
                return Err(Error::File(FileError::InvalidFormat(
                    "meta group is truncated".into(),
                )))
            }
        };
    }
    if pos == 0 {
        return Ok((None, raw));
    }
    // A partial trailing group-0002 header must not be handed to the dataset
    // parser as if it were the dataset start: `scan_meta` keeps asking for more
    // bytes there and the streaming open path reports a truncated meta group, so
    // the in-memory split reports the same error instead of accepting the file.
    let remaining = &raw[pos..];
    if !remaining.is_empty()
        && remaining.len() < 8
        && remaining.len() >= 2
        && u16::from_le_bytes([remaining[0], remaining[1]]) == 0x0002
    {
        return Err(Error::File(FileError::InvalidFormat(
            "meta group is truncated".into(),
        )));
    }
    Ok((Some(&raw[..pos]), &raw[pos..]))
}

/// Fallback syntax for a dataset with no meta information (FILE-03).
///
/// The first tag's group is not a reliable byte-order signal: a dataset may
/// legitimately start with a large group such as `(7FE0,XXXX)` or a private
/// group, which a "group > 0x00FF ⇒ Big Endian" heuristic misreads and turns
/// into an empty dataset. Instead, each plausible syntax is checked against the
/// first element header; an unparsable bare dataset is an explicit error.
fn dataset_syntax(dataset: &[u8], total_len: u64) -> Result<Arc<TransferSyntax>, Error> {
    // Walk the first elements under each candidate syntax and pick the one
    // whose headers stay structurally consistent longest. This handles T1/T2
    // explicit fallbacks as well as the case where an implicit length happens
    // to spell a VR: a wrong candidate desynchronises within one or two
    // elements. Ties keep the implicit little-endian reading, which is the
    // least assumptive choice for an all-T2 stream whose bytes are identical
    // to an implicit dataset.
    let candidates = [
        &*syntaxes::IMPLICIT_VR_LITTLE_ENDIAN,
        &*syntaxes::IMPLICIT_VR_BIG_ENDIAN,
        &*syntaxes::EXPLICIT_VR_LITTLE_ENDIAN,
        &*syntaxes::EXPLICIT_VR_BIG_ENDIAN,
    ];
    let mut best: Option<(usize, &Arc<TransferSyntax>)> = None;
    for syntax in candidates {
        let score = fit_elements(dataset, syntax, total_len);
        if score > 0 && best.is_none_or(|(best_score, _)| score > best_score) {
            best = Some((score, syntax));
        }
    }
    if let Some((_, syntax)) = best {
        return Ok(Arc::clone(syntax));
    }
    Err(Error::File(FileError::InvalidFormat(
        "cannot determine the transfer syntax of a dataset without file meta information".into(),
    )))
}

/// Number of consecutive element headers that stay structurally consistent
/// under `syntax`, capped so probing a large bare dataset stays cheap.
fn fit_elements(dataset: &[u8], syntax: &TransferSyntax, total_len: u64) -> usize {
    let mut pos = 0usize;
    let mut count = 0usize;
    for _ in 0..64 {
        if pos as u64 >= total_len || dataset.len() < pos + 8 {
            break;
        }
        // Group 0000 is the command group and never appears in a stored data
        // set. Without this guard a wrong explicit-VR candidate can parse a
        // run of zero bytes (inside a binary value) as endless empty elements.
        if read_u16(dataset, pos, syntax.endian()) == 0 {
            break;
        }
        match element_end(dataset, pos, syntax, total_len) {
            None => break,
            Some(None) => {
                if let Some(body) = element_body_start(dataset, pos, syntax) {
                    if item_delimiter_at(dataset, body, syntax) {
                        count += 1;
                    }
                }
                break;
            }
            Some(Some(end)) => {
                if end <= pos {
                    break;
                }
                count += 1;
                pos = end;
            }
        }
    }
    count
}

/// Offset of the value field of the element at `at`, or `None` when the header
/// does not fit.
fn element_body_start(dataset: &[u8], at: usize, syntax: &TransferSyntax) -> Option<usize> {
    if dataset.len() < at + 8 {
        return None;
    }
    if syntax.is_explicit_vr() {
        let code = [dataset[at + 4], dataset[at + 5]];
        let vr = match Vr::try_parse(&code) {
            Some(vr) => vr,
            None if code == [0x20, 0x20] => {
                let endian = syntax.endian();
                meta_dictionary_vr(&Tag::new(
                    read_u16(dataset, at, endian),
                    read_u16(dataset, at + 2, endian),
                ))
            }
            // T2: the bytes at +4 are the head of an implicit 32-bit length.
            None => return Some(at + 8),
        };
        if vr.is_16bit_length() {
            Some(at + 8)
        } else {
            (dataset.len() >= at + 12).then_some(at + 12)
        }
    } else {
        Some(at + 8)
    }
}

/// True when `(FFFE,E000)` or `(FFFE,E0DD)` appears at `at` in the syntax's
/// byte order.
fn item_delimiter_at(dataset: &[u8], at: usize, syntax: &TransferSyntax) -> bool {
    let Some(bytes) = dataset.get(at..at + 4) else {
        return false;
    };
    let endian = syntax.endian();
    let group = read_u16(bytes, 0, endian);
    let element = read_u16(bytes, 2, endian);
    group == 0xFFFE && matches!(element, 0xE000 | 0xE0DD)
}

/// End offset of the element whose header starts at `at`, `Some(None)` for an
/// undefined-length element, and `None` when the header itself does not fit or
/// its length runs past `total_len`.
fn element_end(
    dataset: &[u8],
    at: usize,
    syntax: &TransferSyntax,
    total_len: u64,
) -> Option<Option<usize>> {
    if dataset.len() < at + 8 {
        return None;
    }
    let endian = syntax.endian();
    let (value_len, header) = if syntax.is_explicit_vr() {
        let code = [dataset[at + 4], dataset[at + 5]];
        match Vr::try_parse(&code) {
            Some(vr) => {
                if vr.is_16bit_length() {
                    (read_u16(dataset, at + 6, endian) as u64, 8u64)
                } else {
                    if dataset.len() < at + 12 {
                        return None;
                    }
                    (read_u32(dataset, at + 8, endian) as u64, 12u64)
                }
            }
            None if code == [0x20, 0x20] => {
                // T1: dictionary VR decides the length field width.
                let vr = meta_dictionary_vr(&Tag::new(
                    read_u16(dataset, at, endian),
                    read_u16(dataset, at + 2, endian),
                ));
                if vr.is_16bit_length() {
                    (read_u16(dataset, at + 6, endian) as u64, 8u64)
                } else {
                    if dataset.len() < at + 12 {
                        return None;
                    }
                    (read_u32(dataset, at + 8, endian) as u64, 12u64)
                }
            }
            // T2: treat the value header as implicit (4-byte length at +4).
            None => (read_u32(dataset, at + 4, endian) as u64, 8u64),
        }
    } else {
        (read_u32(dataset, at + 4, endian) as u64, 8u64)
    };
    if value_len == 0xFFFF_FFFF {
        return Some(None);
    }
    let end = at as u64 + header + value_len;
    if end > total_len {
        return None;
    }
    // `end` addresses the probe slice, so it must fit the platform (CORE-22).
    Some(usize::try_from(end).ok())
}

fn read_u16(bytes: &[u8], at: usize, endian: Endian) -> u16 {
    let pair = [bytes[at], bytes[at + 1]];
    match endian {
        Endian::Little => u16::from_le_bytes(pair),
        Endian::Big => u16::from_be_bytes(pair),
    }
}

fn read_u32(bytes: &[u8], at: usize, endian: Endian) -> u32 {
    let quad = [bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]];
    match endian {
        Endian::Little => u32::from_le_bytes(quad),
        Endian::Big => u32::from_be_bytes(quad),
    }
}

// Counts in-memory serializations on the current thread, so a test can prove
// that the streaming save path never enters `to_bytes` (M2 seam). Thread-local
// so parallel tests cannot inflate it.
#[cfg(test)]
thread_local! {
    pub(crate) static TO_BYTES_CALLS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// A writer that counts the bytes it forwards, so a deflated body can be padded
/// to an even length without ever buffering it (M2).
struct CountingWriter<'a, W: Write> {
    inner: &'a mut W,
    written: u64,
}

impl<W: Write> Write for CountingWriter<'_, W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let written = self.inner.write(buf)?;
        self.written += written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// Copies an already-read prefix plus the rest of a stream into a fresh
/// temporary file, returning its path and length (M2). The caller owns deletion.
fn spool_stream<R: Read>(
    head: &[u8],
    stream: &mut R,
    temp_dir: Option<&Path>,
) -> Result<(PathBuf, u64), Error> {
    let dir = temp_dir.map_or_else(std::env::temp_dir, Path::to_path_buf);
    let (path, mut file) = crate::io::temp::create_unique_file(&dir, "radicom-stream", "tmp")
        .map_err(|e| io_context_err("spool create", e))?;
    let result = (|| -> Result<u64, Error> {
        file.write_all(head).map_err(spool_err)?;
        let mut len = head.len() as u64;
        let mut chunk = vec![0u8; 64 * 1024];
        loop {
            let read = stream.read(&mut chunk).map_err(spool_err)?;
            if read == 0 {
                break;
            }
            file.write_all(&chunk[..read]).map_err(spool_err)?;
            len += read as u64;
        }
        file.flush().map_err(spool_err)?;
        Ok(len)
    })();
    match result {
        Ok(len) => Ok((path, len)),
        Err(error) => {
            let _ = std::fs::remove_file(&path);
            Err(error)
        }
    }
}

/// Maps a stream/copy failure while spooling (M2).
fn spool_err(e: std::io::Error) -> Error {
    io_context_err("spool", e)
}

fn io_context_err(context: &str, e: std::io::Error) -> Error {
    Error::File(FileError::Io {
        kind: e.kind(),
        message: format!("{context}: {e}"),
    })
}

fn file_err(path: &Path, action: &str, e: std::io::Error) -> Error {
    Error::File(FileError::Io {
        kind: e.kind(),
        message: format!("{action} {}: {e}", path.display()),
    })
}

fn attach(e: Error, path: &Path) -> Error {
    match e {
        Error::File(_) | Error::Reader(_) => {
            Error::File(FileError::Other(format!("{}: {e}", path.display())))
        }
        other => other,
    }
}

/// Reads a file's meta group without parsing the dataset (FILE-04).
///
/// Only the header and the leading group-0002 bytes are read; the dataset is
/// never loaded (review CORE-10).
pub fn read_file_meta(path: impl AsRef<Path>) -> Result<Dataset, Error> {
    let path = path.as_ref();
    let mut file = std::fs::File::open(path).map_err(|e| file_err(path, "open", e))?;
    let file_len = file
        .metadata()
        .map_err(|e| file_err(path, "stat", e))?
        .len();
    if file_len < 8 {
        return Err(Error::File(FileError::InvalidFormat(
            "file is too short to be DICOM".into(),
        )));
    }
    let head_len = file_len.min(132) as usize;
    let mut head = vec![0u8; head_len];
    file.read_exact(&mut head)
        .map_err(|e| file_err(path, "read", e))?;
    let starts_with_meta =
        |bytes: &[u8]| bytes.len() >= 2 && u16::from_le_bytes([bytes[0], bytes[1]]) == 0x0002;
    let meta_start = if head_len >= 132 && &head[128..132] == b"DICM" {
        132
    } else if starts_with_meta(&head) {
        0
    } else if head_len >= 130 && starts_with_meta(&head[128..]) {
        128
    } else {
        0
    };
    let (meta_block, meta_len) = read_meta_block(&mut file, meta_start, file_len).map_err(|e| {
        attach(
            Error::File(FileError::InvalidFormat(format!("meta group: {e}"))),
            path,
        )
    })?;
    if meta_len == 0 {
        return Ok(Dataset::new());
    }
    parse_dataset_bytes(&meta_block, &syntaxes::EXPLICIT_VR_LITTLE_ENDIAN)
}

impl std::fmt::Display for FileFormat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let name = match self {
            FileFormat::Dicom3 => "DICOM 3 (preamble + meta)",
            FileFormat::Dicom3NoPreamble => "DICOM 3 (meta, no preamble)",
            FileFormat::Dicom3NoFileMetaInfo => "DICOM 3 (no meta information)",
            FileFormat::AcrNema1 => "ACR-NEMA 1.0",
            FileFormat::AcrNema2 => "ACR-NEMA 2.0",
        };
        f.write_str(name)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::io::writer::WriteOptions;
    use crate::model::buffer::MemoryBuffer;

    fn sample_file() -> DicomFile {
        let mut dataset = Dataset::new();
        dataset.insert_str(Tag::SOP_CLASS_UID, Vr::Ui, "1.2.840.10008.5.1.4.1.1.7");
        dataset.insert_str(Tag::SOP_INSTANCE_UID, Vr::Ui, "1.2.3.4.5");
        dataset.insert_str(Tag::PATIENT_NAME, Vr::Pn, "Doe^John");
        dataset.insert_str(Tag::PATIENT_ID, Vr::Lo, "PID-1");
        DicomFile {
            file_meta: Dataset::new(),
            dataset,
            format: FileFormat::Dicom3,
            is_partial: false,
            preamble: [0u8; 128],
            source: None,
            spooled: None,
            spooled_dataset: false,
            backing: None,
        }
    }

    fn pixel_replacement_file(syntax: Arc<TransferSyntax>, frame: &[u8]) -> DicomFile {
        let mut file = sample_file();
        let ds = &mut file.dataset;
        ds.set_transfer_syntax(syntax);
        ds.insert_value(Tag::ROWS, 1u16);
        ds.insert_value(Tag::COLUMNS, 2u16);
        ds.insert_value(Tag::SAMPLES_PER_PIXEL, 1u16);
        ds.insert_value(Tag::BITS_ALLOCATED, 8u16);
        ds.insert_value(Tag::BITS_STORED, 8u16);
        ds.insert_value(Tag::HIGH_BIT, 7u16);
        ds.insert_value(Tag::PIXEL_REPRESENTATION, 0u16);
        ds.insert_str(Tag::PHOTOMETRIC_INTERPRETATION, Vr::Cs, "MONOCHROME2");
        crate::pixel::PixelData::create_new(ds)
            .unwrap()
            .add_frame(frame)
            .unwrap();
        file
    }

    #[test]
    fn replace_pixel_data_preserves_undeclared_text_and_all_other_bytes() {
        let syntax = syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone();
        let mut original = pixel_replacement_file(syntax.clone(), &[1, 2]);
        original
            .dataset
            .insert_str(Tag::INSTITUTION_NAME, Vr::Lo, "NAME");
        original.preamble.fill(0xA5);
        let mut bytes = original.to_bytes(&WriteOptions::default()).unwrap();
        let text = bytes.windows(4).position(|v| v == b"NAME").unwrap();
        bytes[text..text + 4].copy_from_slice(&[0xD6, 0xD0, 0xCE, 0xC4]);
        // A Data Set Trailing Padding element after Pixel Data.
        let tail = [0xFC, 0xFF, 0xFC, 0xFF, b'O', b'B', 0, 0, 2, 0, 0, 0, 3, 4];
        let pixel_end = bytes.len();
        bytes.extend_from_slice(&tail);
        let parsed = DicomFile::from_bytes(&bytes, &ReadOptions::default()).unwrap();
        assert!(parsed.to_bytes(&WriteOptions::default()).is_err());

        let replacement = pixel_replacement_file(syntax, &[7, 8]);
        let result = DicomFile::replace_pixel_data(&bytes, &replacement.dataset).unwrap();
        let mut expected = bytes;
        expected[pixel_end - 2..pixel_end].copy_from_slice(&[7, 8]);
        assert_eq!(result, expected);
    }

    #[test]
    fn replace_pixel_data_uses_the_encapsulated_element_boundaries() {
        let syntax = syntaxes::RLE_LOSSLESS.clone();
        let original = pixel_replacement_file(syntax.clone(), &[1, 2]);
        let mut bytes = original.to_bytes(&WriteOptions::default()).unwrap();
        let unterminated = bytes[..bytes.len() - 8].to_vec();
        let tail = [0xFC, 0xFF, 0xFC, 0xFF, b'O', b'B', 0, 0, 2, 0, 0, 0, 3, 4];
        bytes.extend_from_slice(&tail);

        let replacement = pixel_replacement_file(syntax, &[7, 8, 9, 10]);
        let mut expected = replacement.to_bytes(&WriteOptions::default()).unwrap();
        expected.extend_from_slice(&tail);
        assert_eq!(
            DicomFile::replace_pixel_data(&bytes, &replacement.dataset).unwrap(),
            expected
        );
        assert!(DicomFile::replace_pixel_data(&unterminated, &replacement.dataset).is_err());
    }

    #[test]
    fn replace_pixel_data_normalizes_legacy_encapsulated_ow_to_ob() {
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests-data/encapsulated/D_CLUNIE_CT1_RLE_FRAGS.dcm");
        let bytes = std::fs::read(fixture).unwrap();
        let source = DicomFile::from_bytes(&bytes, &ReadOptions::default()).unwrap();
        assert_eq!(source.dataset.item(&Tag::PIXEL_DATA).unwrap().vr(), Vr::Ow);
        let mut expected = bytes.to_vec();
        let pixel_header = [
            0xE0, 0x7F, 0x10, 0, b'O', b'W', 0, 0, 0xFF, 0xFF, 0xFF, 0xFF,
        ];
        let start = expected
            .windows(pixel_header.len())
            .position(|header| header == pixel_header)
            .unwrap();
        expected[start + 5] = b'B';
        let rewritten = DicomFile::replace_pixel_data(&bytes, &source.dataset).unwrap();
        let result = DicomFile::from_bytes(&rewritten, &ReadOptions::default()).unwrap();
        assert_eq!(result.dataset.item(&Tag::PIXEL_DATA).unwrap().vr(), Vr::Ob);
        assert!(
            rewritten == expected,
            "only the encapsulated VR byte should change"
        );
    }

    #[test]
    fn replace_pixel_data_rejects_incompatible_syntax_and_image_attributes() {
        let original = pixel_replacement_file(syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone(), &[1, 2]);
        let bytes = original.to_bytes(&WriteOptions::default()).unwrap();
        let mut replacement =
            pixel_replacement_file(syntaxes::IMPLICIT_VR_LITTLE_ENDIAN.clone(), &[1, 2]);
        assert!(DicomFile::replace_pixel_data(&bytes, &replacement.dataset).is_err());
        replacement
            .dataset
            .set_transfer_syntax(original.dataset.transfer_syntax());
        replacement.dataset.insert_value(Tag::COLUMNS, 3u16);
        assert!(DicomFile::replace_pixel_data(&bytes, &replacement.dataset).is_err());
    }

    #[test]
    fn replace_pixel_data_rejects_changed_palette_and_padding() {
        let syntax = syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone();
        let mut original = pixel_replacement_file(syntax, &[1, 2]);
        original
            .dataset
            .insert_str(Tag::PHOTOMETRIC_INTERPRETATION, Vr::Cs, "PALETTE COLOR");
        original
            .dataset
            .insert_value_with_vr(Tag::PIXEL_PADDING_VALUE, Vr::Us, 1u16);
        original.dataset.insert_value_with_vr(
            Tag::RED_PALETTE_COLOR_LOOKUP_TABLE_DATA,
            Vr::Ow,
            vec![0u16, 255],
        );
        let bytes = original.to_bytes(&WriteOptions::default()).unwrap();
        let mut replacement = original.dataset.clone();
        replacement.insert_value_with_vr(Tag::PIXEL_PADDING_VALUE, Vr::Us, 2u16);
        assert!(DicomFile::replace_pixel_data(&bytes, &replacement)
            .unwrap_err()
            .to_string()
            .contains("(0028,0120)"));

        let mut replacement = original.dataset;
        replacement.insert_value_with_vr(
            Tag::RED_PALETTE_COLOR_LOOKUP_TABLE_DATA,
            Vr::Ow,
            vec![255u16, 0],
        );
        assert!(DicomFile::replace_pixel_data(&bytes, &replacement)
            .unwrap_err()
            .to_string()
            .contains("(0028,1201)"));
    }

    #[test]
    fn replace_pixel_data_rejects_duplicate_pixels_and_stale_offset_tables() {
        let syntax = syntaxes::RLE_LOSSLESS.clone();
        let mut original = pixel_replacement_file(syntax.clone(), &[1, 2]);
        let replacement = pixel_replacement_file(syntax, &[7, 8]);
        let write = WriteOptions::default();
        let mut bytes = original.to_bytes(&write).unwrap();
        let (_, _, body, _) = detect(&bytes).unwrap();
        let pixel_tag = [0xE0, 0x7F, 0x10, 0];
        let pixel = body.windows(4).position(|tag| tag == pixel_tag).unwrap();
        let pixel = bytes.len() - body.len() + pixel;
        bytes.extend_from_within(pixel..);
        assert!(DicomFile::replace_pixel_data(&bytes, &replacement.dataset)
            .unwrap_err()
            .to_string()
            .contains("multiple top-level Pixel Data"));

        original
            .dataset
            .insert_value_with_vr(Tag::EXTENDED_OFFSET_TABLE, Vr::Ov, 0u64);
        let bytes = original.to_bytes(&write).unwrap();
        assert!(DicomFile::replace_pixel_data(&bytes, &replacement.dataset)
            .unwrap_err()
            .to_string()
            .contains("(7FE0,0001)"));
    }

    #[test]
    fn replace_pixel_data_checks_native_packed_length_without_overflow() {
        let syntax = syntaxes::IMPLICIT_VR_LITTLE_ENDIAN.clone();
        let mut original = pixel_replacement_file(syntax, &[1, 2]);
        let write = WriteOptions::default();
        let mut replacement = original.dataset.clone();
        replacement.insert_value_with_vr(Tag::PIXEL_DATA, Vr::Ob, vec![1u8]);
        let bytes = original.to_bytes(&write).unwrap();
        assert!(DicomFile::replace_pixel_data(&bytes, &replacement).is_err());

        // Nine two-bit frames are stored in three bytes plus one final pad.
        original.dataset.insert_value(Tag::BITS_ALLOCATED, 1u16);
        original.dataset.insert_value(Tag::BITS_STORED, 1u16);
        original.dataset.insert_value(Tag::HIGH_BIT, 0u16);
        original.dataset.insert_value(Tag::NUMBER_OF_FRAMES, 9u32);
        original
            .dataset
            .insert_value_with_vr(Tag::PIXEL_DATA, Vr::Ob, vec![1u8, 2, 3, 0]);
        let bytes = original.to_bytes(&write).unwrap();
        let mut replacement = original.dataset.clone();
        replacement.insert_value_with_vr(Tag::PIXEL_DATA, Vr::Ob, vec![4u8, 5, 1]);
        let result = DicomFile::replace_pixel_data(&bytes, &replacement).unwrap();
        assert!(result.ends_with(&[4, 5, 1, 0]));

        original.dataset.insert_value(Tag::ROWS, u16::MAX);
        original.dataset.insert_value(Tag::COLUMNS, u16::MAX);
        original
            .dataset
            .insert_value(Tag::SAMPLES_PER_PIXEL, u16::MAX);
        original
            .dataset
            .insert_value(Tag::NUMBER_OF_FRAMES, i32::MAX);
        let bytes = original.to_bytes(&write).unwrap();
        assert!(DicomFile::replace_pixel_data(&bytes, &original.dataset)
            .unwrap_err()
            .to_string()
            .contains("length overflows"));
    }

    #[test]
    fn replace_pixel_data_allows_multiple_video_frames_in_one_fragment() {
        let syntax = crate::model::transfer_syntax::parse(crate::uids::MPEG4_HP42_STEREO).unwrap();
        let mut original = pixel_replacement_file(syntax, &[1, 2]);
        let ds = &mut original.dataset;
        ds.insert_value(Tag::NUMBER_OF_FRAMES, 2u32);
        let fragments = ds.insert_fragments(Tag::PIXEL_DATA, Vr::Ob);
        fragments.push_fragment_raw(Arc::new(MemoryBuffer::from(vec![1, 2])));
        let write = WriteOptions::default();
        let bytes = original.to_bytes(&write).unwrap();
        let mut replacement = original.dataset.clone();
        let fragments = replacement.insert_fragments(Tag::PIXEL_DATA, Vr::Ob);
        fragments.push_fragment_raw(Arc::new(MemoryBuffer::from(vec![3, 4])));
        let expected = DicomFile::from_dataset(replacement.clone())
            .to_bytes(&write)
            .unwrap();
        assert_eq!(
            DicomFile::replace_pixel_data(&bytes, &replacement).unwrap(),
            expected
        );
        assert_ne!(expected, bytes);
    }

    #[test]
    fn replace_pixel_data_handles_a_large_native_value_without_materializing_it() {
        let syntax = syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone();
        let big: Vec<u8> = (0..1024 * 1024).map(|i| (i % 251) as u8).collect();
        let mut original = pixel_replacement_file(syntax, &big);
        original.dataset.insert_value(Tag::ROWS, 1024u16);
        original.dataset.insert_value(Tag::COLUMNS, 1024u16);
        let write = WriteOptions::default();
        let bytes = original.to_bytes(&write).unwrap();

        let replacement_pixels: Vec<u8> = (0..1024 * 1024).map(|i| (i % 97) as u8).collect();
        let mut replacement = original.dataset.clone();
        replacement.insert_value_with_vr(Tag::PIXEL_DATA, Vr::Ob, replacement_pixels.clone());
        let result = DicomFile::replace_pixel_data(&bytes, &replacement).unwrap();
        assert_eq!(
            result.len(),
            bytes.len(),
            "the fixed Pixel Data length is preserved"
        );
        assert!(
            result.ends_with(&replacement_pixels),
            "the >1 MiB Pixel Data value is replaced in place"
        );
        assert_ne!(result, bytes);
    }

    #[test]
    fn save_and_reopen_round_trip() {
        let file = sample_file();
        let bytes = file.to_bytes(&WriteOptions::default()).unwrap();
        assert_eq!(&bytes[128..132], b"DICM", "preamble + magic");
        // literal encoded values, independent of the reader: a wrong writer that
        // the reader happens to mirror would fail these
        assert!(
            bytes.windows(8).any(|w| w == b"Doe^John"),
            "PN value written verbatim"
        );
        assert!(
            bytes.windows(5).any(|w| w == b"PID-1"),
            "LO value written verbatim"
        );
        let back = DicomFile::from_bytes(&bytes, &ReadOptions::default()).unwrap();
        assert_eq!(back.format, FileFormat::Dicom3);
        assert_eq!(back.get_str(Tag::PATIENT_NAME), "Doe^John");
        assert_eq!(back.get_str(Tag::PATIENT_ID), "PID-1");
    }

    /// A dataset shaped like a received C-STORE instance (Pixel Data carries
    /// `pixels`), in `syntax`.
    fn received_dataset(syntax: Arc<TransferSyntax>, pixels: Vec<u8>) -> Dataset {
        let mut dataset = Dataset::new();
        dataset.insert_str(Tag::SOP_CLASS_UID, Vr::Ui, "1.2.840.10008.5.1.4.1.1.7");
        dataset.insert_str(Tag::SOP_INSTANCE_UID, Vr::Ui, "1.2.3.4.5.6.7");
        dataset.insert_str(Tag::PATIENT_NAME, Vr::Pn, "Doe^John");
        dataset.insert_value(Tag::ROWS, 1u16);
        dataset.insert_value(Tag::COLUMNS, 1u16);
        dataset.insert_value(Tag::SAMPLES_PER_PIXEL, 1u16);
        dataset.insert_value(Tag::BITS_ALLOCATED, 8u16);
        dataset.insert_value(Tag::BITS_STORED, 8u16);
        dataset.insert_value(Tag::HIGH_BIT, 7u16);
        dataset.insert_value(Tag::PIXEL_REPRESENTATION, 0u16);
        dataset.insert_str(Tag::PHOTOMETRIC_INTERPRETATION, Vr::Cs, "MONOCHROME2");
        dataset.insert_value_with_vr(Tag::PIXEL_DATA, Vr::Ob, pixels);
        dataset.set_transfer_syntax(syntax);
        dataset
    }

    /// Wraps a bare received dataset in the spool the network store builds:
    /// the dataset encoded in its (possibly deflated) wire form. Returns the
    /// wire bytes too, so a test can compare without materialising the spool.
    fn spooled_received_file(dataset: Dataset) -> (DicomFile, Vec<u8>) {
        let mut body = Vec::new();
        DicomWriter::new(WriteOptions::default())
            .write_dataset(&dataset, &syntaxes::EXPLICIT_VR_LITTLE_ENDIAN, &mut body)
            .unwrap();
        if dataset.transfer_syntax().is_deflate() {
            let mut compressed = Vec::new();
            {
                let mut encoder = flate2::write::DeflateEncoder::new(
                    &mut compressed,
                    flate2::Compression::default(),
                );
                encoder.write_all(&body).unwrap();
                encoder.finish().unwrap();
            }
            body = compressed;
        }
        let spill = crate::model::buffer::TempFileSpill::from_bytes(&body).unwrap();
        let file = DicomFile::from_dataset_with_spool(dataset, Arc::new(spill));
        (file, body)
    }

    fn saved_pixel_data(dataset: &Dataset) -> Vec<u8> {
        match dataset.item(&Tag::PIXEL_DATA).unwrap() {
            crate::model::item::DicomItem::Element(element) => element
                .value()
                .as_buffer()
                .unwrap()
                .data()
                .unwrap()
                .to_vec(),
            other => panic!("expected Pixel Data element, got {other:?}"),
        }
    }

    #[test]
    fn anonymization_disables_passthrough_of_the_identifying_spool() {
        let mut ds = sample_file().dataset;
        ds.insert_str(Tag::PATIENT_NAME, Vr::Pn, "Secret^Name");
        let (original, _) = spooled_received_file(ds);
        let clean = crate::anonymizer::Anonymizer::basic()
            .anonymize_file(&original)
            .unwrap();
        assert!(original.has_spooled_dataset());
        assert!(!clean.has_spooled_dataset());
        let path = temp_file("save-clean-received");
        clean
            .save_received(&path, &WriteOptions::default())
            .unwrap();
        let output = std::fs::read(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        assert!(!output.windows(6).any(|w| w == b"Secret"));
        let saved = DicomFile::from_bytes(&output, &ReadOptions::default()).unwrap();
        assert_eq!(saved.get_str(Tag::PATIENT_IDENTITY_REMOVED), "YES");
        assert_eq!(
            saved.get_str(Tag::SOP_INSTANCE_UID),
            clean.get_str(Tag::SOP_INSTANCE_UID)
        );
    }

    #[test]
    fn legacy_bit_order_is_explicit_and_converted_before_slicing_or_saving() {
        use crate::pixel::PixelDataRef;
        let mut ds = received_dataset(syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone(), vec![0x84, 0]);
        let mut eight_bit = DicomFile::from_dataset(ds.clone());
        assert!(eight_bit.normalize_msb_first_pixel_data().is_err());
        ds.insert_str(
            Tag::SOP_CLASS_UID,
            Vr::Ui,
            crate::uids::MULTI_FRAME_SINGLE_BIT_SECONDARY_CAPTURE_IMAGE_STORAGE,
        );
        ds.insert_value(Tag::BITS_ALLOCATED, 1u16);
        ds.insert_value(Tag::BITS_STORED, 1u16);
        ds.insert_value(Tag::HIGH_BIT, 0u16);
        ds.insert_value(Tag::COLUMNS, 4u16);
        ds.insert_value(Tag::NUMBER_OF_FRAMES, 2u16);
        let (source, _) = spooled_received_file(ds);
        let mut converted = source.clone();
        converted.normalize_msb_first_pixel_data().unwrap();
        assert!(source.has_spooled_dataset());
        assert!(!converted.has_spooled_dataset());
        assert_eq!(saved_pixel_data(&source.dataset), [0x84, 0]);
        let pixels = PixelDataRef::from_dataset(&converted.dataset).unwrap();
        for (index, value) in [(0, 1), (1, 2)] {
            assert_eq!(
                pixels.get_frame(index).unwrap().data().unwrap().as_ref(),
                &[value]
            );
        }
        let path = temp_file("save-normalized-bits");
        converted
            .save_received(&path, &WriteOptions::default())
            .unwrap();
        let saved = DicomFile::open(&path).unwrap();
        assert_eq!(saved_pixel_data(&saved.dataset), [0x21, 0]);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn options_only_dates_also_invalidate_the_received_spool() {
        use crate::anonymizer::{AnonOption, AnonOptions, Anonymizer};
        let mut ds = sample_file().dataset;
        ds.insert_str(Tag::STUDY_DATE, Vr::Da, "20260101");
        let (mut file, _) = spooled_received_file(ds);
        Anonymizer::with_options(AnonOptions::NONE)
            .anonymize_file_in_place(&mut file)
            .unwrap();
        assert!(file.has_spooled_dataset());
        Anonymizer::with_options(AnonOptions::bit(AnonOption::RetainLongModifDates))
            .anonymize_file_in_place(&mut file)
            .unwrap();
        assert!(!file.has_spooled_dataset());
        let path = temp_file("save-modified-dates");
        file.save_received(&path, &WriteOptions::default()).unwrap();
        let saved = DicomFile::open(&path).unwrap();
        assert_eq!(saved.get_str(Tag::STUDY_DATE), "20160101");
        assert!(!saved.dataset.contains(&Tag::PATIENT_IDENTITY_REMOVED));
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn save_received_copies_a_spooled_dataset_verbatim() {
        let pixels: Vec<u8> = (0..1024 * 1024 + 4).map(|i| (i % 251) as u8).collect();
        let (file, expected_body) = spooled_received_file(received_dataset(
            syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone(),
            pixels.clone(),
        ));
        assert!(file.has_spooled_dataset());
        let prefix = file.encoded_prefix_len(&WriteOptions::default()).unwrap() as usize;

        let path = temp_file("save-received");
        file.save_received(&path, &WriteOptions::default()).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(&bytes[128..132], b"DICM", "preamble + magic");
        assert_eq!(
            &bytes[prefix..],
            expected_body.as_slice(),
            "the received dataset bytes are copied verbatim"
        );

        let reopened = DicomFile::open(&path).unwrap();
        assert_eq!(reopened.format, FileFormat::Dicom3);
        assert_eq!(
            reopened.dataset.transfer_syntax().uid(),
            syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.uid()
        );
        assert_eq!(
            reopened.dataset.get_str(Tag::SOP_INSTANCE_UID).unwrap(),
            "1.2.3.4.5.6.7"
        );
        assert_eq!(reopened.get_str(Tag::PATIENT_NAME), "Doe^John");
        assert_eq!(saved_pixel_data(&reopened.dataset), pixels);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn save_received_copies_a_deflated_spool_verbatim() {
        let pixels: Vec<u8> = (0..4096).map(|i| (i % 97) as u8).collect();
        let (file, expected_body) = spooled_received_file(received_dataset(
            syntaxes::DEFLATED_EXPLICIT_VR_LITTLE_ENDIAN.clone(),
            pixels.clone(),
        ));
        let path = temp_file("save-received-deflated");
        let prefix = file.encoded_prefix_len(&WriteOptions::default()).unwrap() as usize;
        file.save_received(&path, &WriteOptions::default()).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(
            &bytes[prefix..prefix + expected_body.len()],
            expected_body.as_slice(),
            "the compressed body is copied verbatim"
        );
        let pad = bytes.len() - (prefix + expected_body.len());
        assert!(pad <= 1, "at most the A.5 trailing pad byte");
        if pad == 1 {
            assert_eq!(bytes[bytes.len() - 1], 0);
        }

        let reopened = DicomFile::open(&path).unwrap();
        assert_eq!(
            reopened.dataset.transfer_syntax().uid(),
            syntaxes::DEFLATED_EXPLICIT_VR_LITTLE_ENDIAN.uid()
        );
        assert_eq!(saved_pixel_data(&reopened.dataset), pixels);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn a_stream_over_the_threshold_spools_into_the_configured_dir() {
        // A non-seekable source is copied to a temp file before parsing; the
        // configured directory keeps that copy off the system volume.
        let dir = std::env::temp_dir().join(format!("radicom-stream-dir-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let bytes = sample_file().to_bytes(&WriteOptions::default()).unwrap();
        let options = ReadOptions {
            stream_spool_threshold: 64,
            temp_dir: Some(dir.clone()),
            ..ReadOptions::default()
        };
        let file = DicomFile::from_reader(&mut std::io::Cursor::new(bytes), &options).unwrap();
        let spill_path = file
            .backing
            .as_ref()
            .expect("the stream was spooled")
            .path()
            .to_path_buf();
        assert_eq!(spill_path.parent(), Some(dir.as_path()));
        drop(file);
        assert!(
            !spill_path.exists(),
            "the spool is deleted with the instance"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn save_received_rejects_a_file_that_did_not_come_from_a_dataset_spool() {
        let path = temp_file("save-received-rejected");
        assert!(!sample_file().has_spooled_dataset());
        assert!(sample_file()
            .save_received(&path, &WriteOptions::default())
            .is_err());

        // a whole-file spool ends with the dataset but starts with the preamble
        // and meta group, so it must not be copied behind a new prefix
        let bytes = sample_file().to_bytes(&WriteOptions::default()).unwrap();
        let options = ReadOptions {
            stream_spool_threshold: 64,
            ..ReadOptions::default()
        };
        let mut cursor = std::io::Cursor::new(bytes);
        let streamed = DicomFile::from_reader(&mut cursor, &options).unwrap();
        assert!(streamed.backing.is_some(), "the input was spooled");
        assert!(!streamed.has_spooled_dataset());
        assert!(streamed
            .save_received(&path, &WriteOptions::default())
            .is_err());
        assert!(
            !path.exists(),
            "a rejected save must not leave a destination behind"
        );
    }

    #[test]
    fn preamble_round_trips_through_from_bytes_and_to_bytes() {
        // IO-B-03: the 128-byte preamble is preserved on re-save instead of
        // always being replaced with zeroes.
        let mut bytes = sample_file().to_bytes(&WriteOptions::default()).unwrap();
        bytes[..128].fill(0xAB);
        let parsed = DicomFile::from_bytes(&bytes, &ReadOptions::default()).unwrap();
        let rewritten = parsed.to_bytes(&WriteOptions::default()).unwrap();
        assert!(
            rewritten[..128].iter().all(|&b| b == 0xAB),
            "the preamble survives a parse→write round-trip"
        );
        assert_eq!(&rewritten[128..132], b"DICM");
    }

    #[test]
    fn fallback_encoding_decodes_and_reencodes_a_file_without_a_charset() {
        use crate::encoding::charset::charset_encoding;

        // A Shift-JIS PN with no (0008,0005): the legacy/misbehaving-archive
        // case. The raw element is appended by hand because the writer
        // re-encodes string VRs from their decoded text — a real such file has
        // these bytes on disk. 0x93FA 0x967B is "日本" in Shift-JIS.
        let mut dataset = Dataset::new();
        dataset.insert_str(Tag::SOP_CLASS_UID, Vr::Ui, "1.2.840.10008.5.1.4.1.1.7");
        dataset.insert_str(Tag::SOP_INSTANCE_UID, Vr::Ui, "1.2.3.4.5");
        let mut bytes = DicomFile::from_dataset(dataset)
            .to_bytes(&WriteOptions::default())
            .unwrap();
        bytes.extend_from_slice(&[
            0x10, 0x00, 0x10, 0x00, // (0010,0010)
            b'P', b'N', 0x04, 0x00, // PN, 4 bytes
            0x93, 0xFA, 0x96, 0x7B, // "日本"
        ]);
        assert!(
            !bytes.windows(6).any(|w| w == b"ISO_IR"),
            "the fixture carries no SpecificCharacterSet"
        );

        // without a fallback the bytes are decoded with the default repertoire,
        // so the value is mojibake
        let default = DicomFile::from_bytes(&bytes, &ReadOptions::default()).unwrap();
        assert_ne!(default.get_str(Tag::PATIENT_NAME), "日本");

        // with ISO-IR 13 the text comes back intact (H1)
        let shift_jis = charset_encoding("ISO_IR 13");
        let with_fallback = DicomFile::from_bytes(
            &bytes,
            &ReadOptions::default().with_fallback_encoding(shift_jis),
        )
        .unwrap();
        assert_eq!(with_fallback.get_str(Tag::PATIENT_NAME), "日本");

        // the fallback is remembered, so saving keeps the original bytes instead
        // of emitting unlabelled UTF-8
        let again = with_fallback.to_bytes(&WriteOptions::default()).unwrap();
        assert!(
            again.windows(4).any(|w| w == [0x93, 0xFA, 0x96, 0x7B]),
            "re-encoded with the fallback encoding"
        );
    }

    #[test]
    fn save_with_honours_explicit_length_sequence_options() {
        let mut file = sample_file();
        let mut item = Dataset::new();
        item.insert_str(Tag::STUDY_DATE, Vr::Da, "20240101");
        file.dataset
            .insert_sequence(Tag::REFERENCED_STUDY_SEQUENCE)
            .push(item);

        let implicit = temp_file("save-implicit");
        file.save_with(&implicit, &WriteOptions::default()).unwrap();
        let explicit = temp_file("save-explicit");
        let options = WriteOptions {
            explicit_length_sequences: true,
            explicit_length_sequence_items: true,
            ..Default::default()
        };
        file.save_with(&explicit, &options).unwrap();

        let a = std::fs::read(&implicit).unwrap();
        let b = std::fs::read(&explicit).unwrap();
        assert_ne!(
            a, b,
            "explicit-length options reach the encoded file, not just to_bytes"
        );
        let reopened = DicomFile::open(&explicit).unwrap();
        assert_eq!(
            reopened
                .dataset
                .try_get_sequence(Tag::REFERENCED_STUDY_SEQUENCE)
                .unwrap()
                .items()
                .len(),
            1
        );

        std::fs::remove_file(&implicit).ok();
        std::fs::remove_file(&explicit).ok();
    }

    #[test]
    fn meta_group_is_refreshed_on_save() {
        let bytes = sample_file().to_bytes(&WriteOptions::default()).unwrap();
        let back = DicomFile::from_bytes(&bytes, &ReadOptions::default()).unwrap();
        assert_eq!(
            back.file_meta.get_str(Tag::TRANSFER_SYNTAX_UID).unwrap(),
            "1.2.840.10008.1.2.1"
        );
        assert_eq!(
            back.file_meta
                .get_str(Tag::IMPLEMENTATION_CLASS_UID)
                .unwrap(),
            IMPLEMENTATION_CLASS_UID
        );
        assert_eq!(
            back.file_meta
                .get_str(Tag::IMPLEMENTATION_VERSION_NAME)
                .unwrap(),
            IMPLEMENTATION_VERSION_NAME
        );
        assert_eq!(
            back.file_meta
                .get_str(Tag::MEDIA_STORAGE_SOP_INSTANCE_UID)
                .unwrap(),
            "1.2.3.4.5",
            "media storage instance UID comes from the dataset"
        );
    }

    #[test]
    fn resave_derives_media_storage_instance_uid_from_the_dataset() {
        // IO-02: changing (or regenerating) the dataset SOPInstanceUID and saving
        // again must refresh (0002,0003), not leave a stale meta instance UID.
        let bytes = sample_file().to_bytes(&WriteOptions::default()).unwrap();
        let mut reopened = DicomFile::from_bytes(&bytes, &ReadOptions::default()).unwrap();
        assert_eq!(
            reopened
                .file_meta
                .get_str(Tag::MEDIA_STORAGE_SOP_INSTANCE_UID)
                .unwrap(),
            "1.2.3.4.5"
        );
        reopened
            .dataset
            .insert_str(Tag::SOP_INSTANCE_UID, Vr::Ui, "9.9.9.9");
        let out = reopened.to_bytes(&WriteOptions::default()).unwrap();
        let back = DicomFile::from_bytes(&out, &ReadOptions::default()).unwrap();
        assert_eq!(
            back.dataset.get_str(Tag::SOP_INSTANCE_UID).unwrap(),
            "9.9.9.9"
        );
        assert_eq!(
            back.file_meta
                .get_str(Tag::MEDIA_STORAGE_SOP_INSTANCE_UID)
                .unwrap(),
            "9.9.9.9",
            "meta instance UID must track the dataset on every save"
        );
    }

    #[test]
    fn saving_a_dataset_without_a_sop_instance_uid_is_an_error() {
        // PS3.10 Table 7.1-1: (0002,0003) is Type 1 and must equal (0008,0018),
        // so a dataset without an instance UID cannot become a file. The old
        // fallback invented a random UID that matched nothing in the dataset.
        let mut file = sample_file();
        file.dataset.remove(&Tag::SOP_INSTANCE_UID);
        let error = file.to_bytes(&WriteOptions::default()).unwrap_err();
        assert!(
            error.to_string().contains("SOPInstanceUID"),
            "the error names the missing attribute: {error}"
        );
        // A Media Storage Directory carries no (0008,0018): its identity is the
        // meta group's own (0002,0003), so such a file still saves.
        let mut directory_like = DicomFile::from_dataset(sample_file().dataset);
        directory_like.dataset.remove(&Tag::SOP_INSTANCE_UID);
        directory_like
            .file_meta
            .insert_str(Tag::MEDIA_STORAGE_SOP_INSTANCE_UID, Vr::Ui, "9.9.9.9");
        assert!(directory_like.to_bytes(&WriteOptions::default()).is_ok());
    }

    #[test]
    fn saved_files_carry_file_meta_information_version() {
        // PS3.10 Table 7.1-1: (0002,0001) is Type 1 and must be 00\01.
        let bytes = sample_file().to_bytes(&WriteOptions::default()).unwrap();
        let back = DicomFile::from_bytes(&bytes, &ReadOptions::default()).unwrap();
        let version = back
            .file_meta
            .get_element(Tag::FILE_META_INFORMATION_VERSION)
            .expect("FileMetaInformationVersion is present");
        let buffer = version.value().as_buffer().expect("OB value");
        assert_eq!(buffer.data().unwrap().as_ref(), &[0x00, 0x01]);

        // and a meta group that omitted it gets repaired on save
        let mut file = sample_file();
        file.file_meta.remove(Tag::FILE_META_INFORMATION_VERSION);
        assert!(!file.file_meta.contains(&Tag::FILE_META_INFORMATION_VERSION));
        let bytes = file.to_bytes(&WriteOptions::default()).unwrap();
        let back = DicomFile::from_bytes(&bytes, &ReadOptions::default()).unwrap();
        assert!(back.file_meta.contains(&Tag::FILE_META_INFORMATION_VERSION));
    }

    #[test]
    fn read_file_meta_does_not_need_the_dataset() {
        // FILE-04: only the header and group-0002 bytes are read. The dataset is
        // a *truncated deflate stream*, which `open` rejects with a typed error:
        // that is what separates this from reading the whole file (CORE-10).
        let mut file = sample_file();
        file.dataset
            .insert_str(Tag::STUDY_DESCRIPTION, Vr::Lo, "study");
        file.dataset
            .set_transfer_syntax(syntaxes::DEFLATED_EXPLICIT_VR_LITTLE_ENDIAN.clone());
        let bytes = file.to_bytes(&WriteOptions::default()).unwrap();
        let bytes = &bytes[..bytes.len() - 4];

        let path = std::env::temp_dir().join(format!(
            "radicom-readmeta-{}-{}.dcm",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::write(&path, bytes).unwrap();

        assert!(
            DicomFile::open(&path).is_err(),
            "the dataset body is deliberately unreadable"
        );
        let meta = read_file_meta(&path).unwrap();
        std::fs::remove_file(&path).ok();
        assert_eq!(
            meta.get_str(Tag::TRANSFER_SYNTAX_UID).unwrap(),
            "1.2.840.10008.1.2.1.99",
            "the meta group is read even when the dataset is not"
        );
        assert!(!meta.contains(&Tag::STUDY_DESCRIPTION));
    }

    #[test]
    fn open_reports_short_files_and_records_the_source() {
        let path = temp_file("shortfile");
        std::fs::write(&path, b"abc").unwrap();
        assert!(matches!(
            DicomFile::open(&path),
            Err(Error::File(FileError::InvalidFormat(_)))
        ));
        std::fs::remove_file(&path).ok();

        let path = temp_file("withsource");
        sample_file().save(&path).unwrap();
        let file = DicomFile::open(&path).unwrap();
        assert_eq!(file.source(), Some(path.as_path()));
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn parses_without_preamble_and_without_meta() {
        let bytes = sample_file().to_bytes(&WriteOptions::default()).unwrap();
        // drop the 128-byte preamble and "DICM": meta still starts at offset 0
        let no_preamble = DicomFile::from_bytes(&bytes[132..], &ReadOptions::default()).unwrap();
        assert_eq!(no_preamble.format, FileFormat::Dicom3NoPreamble);
        assert_eq!(
            no_preamble
                .file_meta
                .get_str(Tag::TRANSFER_SYNTAX_UID)
                .unwrap(),
            "1.2.840.10008.1.2.1"
        );

        // a bare explicit-LE dataset: no preamble and no meta group at all
        let mut ds = Dataset::new();
        ds.insert_str(Tag::PATIENT_ID, Vr::Lo, "PID");
        ds.insert_str(Tag::SOP_CLASS_UID, Vr::Ui, "1.2.840.10008.5.1.4.1.1.2");
        let mut raw = Vec::new();
        DicomWriter::new(WriteOptions::default())
            .write_dataset(&ds, &syntaxes::EXPLICIT_VR_LITTLE_ENDIAN, &mut raw)
            .unwrap();
        let file = DicomFile::from_bytes(&raw, &ReadOptions::default()).unwrap();
        assert_eq!(file.format, FileFormat::Dicom3NoFileMetaInfo);
        assert!(file.file_meta.is_empty());
        assert_eq!(file.dataset.get_str(Tag::PATIENT_ID).unwrap(), "PID");
    }

    #[test]
    fn acr_nema_recognition_codes_and_format_display() {
        for (code, expected) in [
            ("ACR-NEMA 1.0", FileFormat::AcrNema1),
            ("ACR-NEMA 2.0", FileFormat::AcrNema2),
        ] {
            let mut ds = Dataset::new();
            ds.insert_str(Tag::RECOGNITION_CODE, Vr::Lo, code);
            let mut raw = Vec::new();
            DicomWriter::new(WriteOptions::default())
                .write_dataset(&ds, &syntaxes::EXPLICIT_VR_LITTLE_ENDIAN, &mut raw)
                .unwrap();
            let file = DicomFile::from_bytes(&raw, &ReadOptions::default()).unwrap();
            assert_eq!(file.format, expected, "{code}");
        }
        assert_eq!(FileFormat::Dicom3.to_string(), "DICOM 3 (preamble + meta)");
        assert_eq!(
            FileFormat::Dicom3NoPreamble.to_string(),
            "DICOM 3 (meta, no preamble)"
        );
        assert_eq!(
            FileFormat::Dicom3NoFileMetaInfo.to_string(),
            "DICOM 3 (no meta information)"
        );
        assert_eq!(FileFormat::AcrNema1.to_string(), "ACR-NEMA 1.0");
        assert_eq!(FileFormat::AcrNema2.to_string(), "ACR-NEMA 2.0");
    }

    #[test]
    fn save_and_meta_build_reject_inconsistent_files() {
        let mut disagree = sample_file();
        disagree
            .file_meta
            .insert_str(Tag::MEDIA_STORAGE_SOP_CLASS_UID, Vr::Ui, "1.2.3.4");
        assert!(
            disagree.to_bytes(&WriteOptions::default()).is_err(),
            "meta/dataset SOP class disagreement must be an error"
        );

        let mut no_sop = sample_file();
        no_sop.dataset.remove(Tag::SOP_CLASS_UID);
        assert!(
            no_sop.to_bytes(&WriteOptions::default()).is_err(),
            "a dataset without SOPClassUID cannot build meta"
        );

        let mut acr = sample_file();
        acr.format = FileFormat::AcrNema1;
        let path = temp_file("acr");
        assert!(matches!(
            acr.save(&path),
            Err(Error::File(FileError::FormatNotSaveable(_)))
        ));
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn read_file_meta_reports_short_meta_less_and_truncated_files() {
        let path = temp_file("meta-short");
        std::fs::write(&path, b"ab").unwrap();
        assert!(matches!(
            read_file_meta(&path),
            Err(Error::File(FileError::InvalidFormat(_)))
        ));
        std::fs::remove_file(&path).ok();

        let mut ds = Dataset::new();
        ds.insert_str(Tag::PATIENT_ID, Vr::Lo, "PID");
        let mut raw = Vec::new();
        DicomWriter::new(WriteOptions::default())
            .write_dataset(&ds, &syntaxes::EXPLICIT_VR_LITTLE_ENDIAN, &mut raw)
            .unwrap();
        let path = temp_file("meta-none");
        std::fs::write(&path, &raw).unwrap();
        assert!(read_file_meta(&path).unwrap().is_empty());
        std::fs::remove_file(&path).ok();

        let mut truncated = sample_file().to_bytes(&WriteOptions::default()).unwrap();
        truncated.truncate(140);
        let path = temp_file("meta-trunc");
        std::fs::write(&path, &truncated).unwrap();
        let err = read_file_meta(&path).unwrap_err();
        assert!(format!("{err}").contains("meta"), "{err}");
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn scan_meta_reports_more_none_and_complete_runs() {
        assert!(matches!(scan_meta(&[]), MetaScan::More));
        assert!(matches!(
            scan_meta(&[0, 0, 0, 0, 0, 0, 0, 0]),
            MetaScan::None
        ));
        // a group-0002 element whose declared value runs past the buffer needs more
        let mut partial = vec![0x02, 0x00, 0x10, 0x00, b'U', b'I', 0x04, 0x00];
        partial.extend_from_slice(b"1."); // declares 4, only 2 present
        assert!(matches!(scan_meta(&partial), MetaScan::More));
        // a complete meta element followed by a non-0002 group ends the run
        let mut complete = vec![0x02, 0x00, 0x10, 0x00, b'U', b'I', 0x02, 0x00];
        complete.extend_from_slice(b"1.");
        complete.extend_from_slice(&[0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]);
        assert!(matches!(scan_meta(&complete), MetaScan::Run(10)));
    }

    #[test]
    fn file_meta_group_length_is_written_and_correct() {
        // PS3.10 Table 7.1-1: (0002,0000) FileMetaInformationGroupLength is Type 1.
        let bytes = sample_file().to_bytes(&WriteOptions::default()).unwrap();
        let m = 132usize; // after the 128-byte preamble + "DICM"
        assert_eq!(
            &bytes[m..m + 2],
            &[0x02, 0x00],
            "first meta element is group 0002"
        );
        assert_eq!(&bytes[m + 2..m + 4], &[0x00, 0x00], "element is 0000");
        assert_eq!(&bytes[m + 4..m + 6], b"UL", "(0002,0000) carries UL");
        let group_len =
            u32::from_le_bytes([bytes[m + 8], bytes[m + 9], bytes[m + 10], bytes[m + 11]]) as usize;
        assert!(group_len > 0, "group length is non-zero");
        // the dataset must begin exactly after the declared meta remainder
        let dataset_start = m + 12 + group_len;
        let g = u16::from_le_bytes([bytes[dataset_start], bytes[dataset_start + 1]]);
        assert_ne!(
            g, 0x0002,
            "the bytes after the declared meta length are the dataset, not more meta"
        );
    }

    #[test]
    fn file_without_preamble_is_detected() {
        let bytes = sample_file().to_bytes(&WriteOptions::default()).unwrap();
        // drop the preamble and DICM magic: meta group now leads
        let body = &bytes[132..];
        let back = DicomFile::from_bytes(body, &ReadOptions::default()).unwrap();
        assert_eq!(back.format, FileFormat::Dicom3NoPreamble);
        assert_eq!(back.get_str(Tag::PATIENT_NAME), "Doe^John");
    }

    #[test]
    fn dataset_only_file_falls_back_to_explicit_le() {
        // a bare dataset with no meta group at all
        let mut dataset = Dataset::new();
        dataset.insert_str(Tag::PATIENT_ID, Vr::Lo, "PID-1");
        let mut bytes = Vec::new();
        DicomWriter::new(WriteOptions::default())
            .write_dataset(&dataset, &syntaxes::EXPLICIT_VR_LITTLE_ENDIAN, &mut bytes)
            .unwrap();
        let back = DicomFile::from_bytes(&bytes, &ReadOptions::default()).unwrap();
        assert_eq!(back.format, FileFormat::Dicom3NoFileMetaInfo);
        assert_eq!(back.get_str(Tag::PATIENT_ID), "PID-1");
    }

    #[test]
    fn implicit_dataset_without_meta_is_detected() {
        let mut dataset = Dataset::new();
        dataset.insert_str(Tag::PATIENT_ID, Vr::Lo, "PID-1");
        let mut bytes = Vec::new();
        DicomWriter::new(WriteOptions::default())
            .write_dataset(&dataset, &syntaxes::IMPLICIT_VR_LITTLE_ENDIAN, &mut bytes)
            .unwrap();
        let back = DicomFile::from_bytes(&bytes, &ReadOptions::default()).unwrap();
        assert_eq!(back.get_str(Tag::PATIENT_ID), "PID-1");
        assert_eq!(back.dataset.transfer_syntax().uid(), "1.2.840.10008.1.2");
    }

    #[test]
    fn bare_implicit_long_binary_first_element_is_detected() {
        // 0x504E and 0x4E50 are valid implicit lengths whose little-endian bytes
        // spell the explicit VRs "NP"/"PN"; neither commits to explicit VR.
        for len in [0x504Eu32, 0x4E50] {
            let mut bytes = Vec::new();
            bytes.extend_from_slice(&Tag::ENCAPSULATED_DOCUMENT.group().to_le_bytes());
            bytes.extend_from_slice(&Tag::ENCAPSULATED_DOCUMENT.element().to_le_bytes());
            bytes.extend_from_slice(&len.to_le_bytes());
            bytes.resize(bytes.len() + len as usize, 0);
            let mime = b"text/plain";
            bytes.extend_from_slice(
                &Tag::MIME_TYPE_OF_ENCAPSULATED_DOCUMENT
                    .group()
                    .to_le_bytes(),
            );
            bytes.extend_from_slice(
                &Tag::MIME_TYPE_OF_ENCAPSULATED_DOCUMENT
                    .element()
                    .to_le_bytes(),
            );
            bytes.extend_from_slice(&(mime.len() as u32).to_le_bytes());
            bytes.extend_from_slice(mime);
            let file = DicomFile::from_bytes(&bytes, &ReadOptions::default()).unwrap();
            assert_eq!(
                file.dataset.transfer_syntax().uid(),
                crate::uids::IMPLICIT_VR_LITTLE_ENDIAN
            );
            let first = file
                .dataset
                .get_element(Tag::ENCAPSULATED_DOCUMENT)
                .expect("first element parsed");
            assert_eq!(
                first.value().as_buffer().unwrap().size(),
                len as u64,
                "the first element keeps its exact declared byte length"
            );
            assert_eq!(
                file.dataset
                    .get_str(Tag::MIME_TYPE_OF_ENCAPSULATED_DOCUMENT)
                    .unwrap(),
                "text/plain"
            );
        }
    }

    #[test]
    fn bare_dataset_starting_with_a_large_group_is_not_misread_as_big_endian() {
        // IO-B-06: a first tag in a group > 0x00FF (here PixelData, 7FE0) used
        // to be treated as a big-endian signal, yielding an empty dataset. It is
        // valid Implicit VR Little Endian and must parse its first element.
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&0x7FE0u16.to_le_bytes()); // group
        bytes.extend_from_slice(&0x0010u16.to_le_bytes()); // element
        bytes.extend_from_slice(&4u32.to_le_bytes()); // implicit length
        bytes.extend_from_slice(&[1, 2, 3, 4]);
        let file = DicomFile::from_bytes(&bytes, &ReadOptions::default()).unwrap();
        assert!(
            file.dataset.item(&Tag::PIXEL_DATA).is_some(),
            "the (7FE0,0010) element is parsed, not silently dropped"
        );
        assert_eq!(file.dataset.transfer_syntax().uid(), "1.2.840.10008.1.2");
    }

    #[test]
    fn big_endian_dataset_without_meta_is_detected() {
        let mut dataset = Dataset::new();
        dataset.insert_str(Tag::PATIENT_ID, Vr::Lo, "PID-1");
        let mut bytes = Vec::new();
        DicomWriter::new(WriteOptions::default())
            .write_dataset(&dataset, &syntaxes::EXPLICIT_VR_BIG_ENDIAN, &mut bytes)
            .unwrap();
        let back = DicomFile::from_bytes(&bytes, &ReadOptions::default()).unwrap();
        assert_eq!(back.get_str(Tag::PATIENT_ID), "PID-1");
        assert_eq!(back.dataset.transfer_syntax().uid(), "1.2.840.10008.1.2.2");
    }

    #[test]
    fn big_endian_dataset_starting_with_an_undefined_sequence_is_detected() {
        // The 0xFFFFFFFF length matches both byte orders, so the item delimiter
        // that follows must be read in the candidate syntax's order. Before
        // this check the big-endian file was misdetected as little-endian and
        // its sequence item tag parsed as an ordinary element.
        let mut dataset = Dataset::new();
        let mut item = Dataset::new();
        item.insert_str(Tag::PATIENT_ID, Vr::Lo, "P2");
        dataset.insert_sequence(Tag::new(0x0008, 0x1110)).push(item);
        dataset.insert_str(Tag::PATIENT_ID, Vr::Lo, "P1");
        let mut bytes = Vec::new();
        DicomWriter::new(WriteOptions::default())
            .write_dataset(&dataset, &syntaxes::EXPLICIT_VR_BIG_ENDIAN, &mut bytes)
            .unwrap();
        let back = DicomFile::from_bytes(&bytes, &ReadOptions::default()).unwrap();
        assert_eq!(back.dataset.transfer_syntax().uid(), "1.2.840.10008.1.2.2");
        assert_eq!(back.get_str(Tag::PATIENT_ID), "P1");
        assert_eq!(back.dataset.len(), 2, "sequence and PatientID");
    }

    #[test]
    fn part_10_truncated_inside_an_undefined_sequence_is_partial() {
        let mut dataset = Dataset::new();
        dataset.insert_str(Tag::SOP_CLASS_UID, Vr::Ui, crate::uids::CT_IMAGE_STORAGE);
        dataset.insert_str(Tag::SOP_INSTANCE_UID, Vr::Ui, "1.2.3");
        let mut item = Dataset::new();
        item.insert_str(Tag::PATIENT_ID, Vr::Lo, "P2");
        dataset.insert_sequence(Tag::new(0x0008, 0x1110)).push(item);
        dataset.insert_str(Tag::PATIENT_ID, Vr::Lo, "P1");
        let file = DicomFile::from_dataset(dataset);
        let bytes = file.to_bytes(&WriteOptions::default()).unwrap();
        // Cut at the item delimiter: everything before it is present, the
        // delimiter and sequence delimiter that closed the item are not.
        let cut = bytes
            .windows(4)
            .position(|w| w == [0xFE, 0xFF, 0x0D, 0xE0])
            .expect("the undefined-length item delimiter is present");
        let truncated = &bytes[..cut];
        let back = DicomFile::from_bytes(truncated, &ReadOptions::default()).unwrap();
        assert!(
            back.is_partial,
            "a missing item delimiter marks the file partial"
        );
        assert!(back
            .dataset
            .try_get_sequence(Tag::new(0x0008, 0x1110))
            .is_some());
    }

    #[test]
    fn a_trailing_partial_header_marks_a_file_partial_and_fails_a_bare_body() {
        // from_bytes parses with partial_on_eof: garbage that starts an element
        // header cannot be a complete dataset, so the file is marked partial
        // (T8 still preserves the elements before it).
        let mut dataset = Dataset::new();
        dataset.insert_str(Tag::PATIENT_ID, Vr::Lo, "P1");
        let mut body = Vec::new();
        DicomWriter::new(WriteOptions::default())
            .write_dataset(&dataset, &syntaxes::EXPLICIT_VR_LITTLE_ENDIAN, &mut body)
            .unwrap();
        body.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
        let file = DicomFile::from_bytes(&body, &ReadOptions::default()).unwrap();
        assert!(
            file.is_partial,
            "a partial trailing header marks the file partial"
        );
        assert_eq!(file.get_str(Tag::PATIENT_ID), "P1");

        // open_dataset_body promises a typed error for a truncated body, not a
        // silently shortened dataset.
        let path = temp_file("trailing-header");
        std::fs::write(&path, &body).unwrap();
        let error = DicomFile::open_dataset_body(
            &path,
            syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone(),
            &ReadOptions::default(),
        )
        .expect_err("a trailing partial header is a truncated bare body");
        assert!(
            error.to_string().contains("truncated dataset body"),
            "{error}"
        );
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn big_endian_file_round_trips_numeric_and_text() {
        // Full Part-10 file (preamble + ELE meta + BE dataset): numeric US values
        // must survive the reader's byte swap and the writer's target-endian swap.
        let mut dataset = Dataset::new();
        dataset.insert_str(Tag::PATIENT_ID, Vr::Lo, "PID-1");
        dataset.insert_value(Tag::ROWS, 512u16); // Rows (US)
        dataset.insert_value(Tag::COLUMNS, 256u16); // Columns (US)
        dataset.insert_str(Tag::SOP_CLASS_UID, Vr::Ui, "1.2.840.10008.5.1.4.1.1.2");
        dataset.insert_str(Tag::SOP_INSTANCE_UID, Vr::Ui, "1.2.3.4.5.6");
        dataset.set_transfer_syntax(syntaxes::EXPLICIT_VR_BIG_ENDIAN.clone());
        let bytes = DicomFile::from_dataset(dataset)
            .to_bytes(&WriteOptions::default())
            .unwrap();

        let back = DicomFile::from_bytes(&bytes, &ReadOptions::default()).unwrap();
        assert_eq!(back.dataset.transfer_syntax().uid(), "1.2.840.10008.1.2.2");
        assert_eq!(back.get_str(Tag::PATIENT_ID), "PID-1");
        let rows: u16 = back.dataset.get(Tag::ROWS).unwrap();
        let cols: u16 = back.dataset.get(Tag::COLUMNS).unwrap();
        assert_eq!(
            (rows, cols),
            (512, 256),
            "US values survive the big-endian file round-trip"
        );
    }

    #[test]
    fn file_meta_sop_class_comes_from_the_dataset() {
        // review #8: a CT dataset must not be labelled Secondary Capture.
        let mut dataset = Dataset::new();
        dataset.insert_str(Tag::SOP_CLASS_UID, Vr::Ui, "1.2.840.10008.5.1.4.1.1.2");
        dataset.insert_str(Tag::SOP_INSTANCE_UID, Vr::Ui, "1.2.3.4");
        let bytes = DicomFile::from_dataset(dataset)
            .to_bytes(&WriteOptions::default())
            .unwrap();
        let back = DicomFile::from_bytes(&bytes, &ReadOptions::default()).unwrap();
        assert_eq!(
            back.file_meta.try_get_str(Tag::MEDIA_STORAGE_SOP_CLASS_UID),
            Some("1.2.840.10008.5.1.4.1.1.2".to_string())
        );
    }

    #[test]
    fn acr_nema_recognition_code_marks_unsaveable() {
        let mut dataset = Dataset::new();
        dataset.insert_str(Tag::RECOGNITION_CODE, Vr::Sh, "ACR-NEMA 2.0");
        dataset.insert_str(Tag::PATIENT_ID, Vr::Lo, "PID-1");
        let mut bytes = Vec::new();
        DicomWriter::new(WriteOptions::default())
            .write_dataset(&dataset, &syntaxes::EXPLICIT_VR_BIG_ENDIAN, &mut bytes)
            .unwrap();
        let file = DicomFile::from_bytes(&bytes, &ReadOptions::default()).unwrap();
        assert_eq!(file.format, FileFormat::AcrNema2);
        assert!(
            matches!(
                file.to_bytes(&WriteOptions::default()),
                Err(Error::File(FileError::FormatNotSaveable(_)))
            ),
            "ACR-NEMA cannot be saved"
        );
    }

    #[test]
    fn truncated_input_is_rejected() {
        match DicomFile::from_bytes(&[0u8; 4], &ReadOptions::default()) {
            Err(Error::File(FileError::InvalidFormat(_))) => {}
            other => panic!("expected InvalidFormat, got {other:?}"),
        }
    }

    #[test]
    fn open_reports_a_truncated_meta_group_as_an_invalid_format() {
        // 128-byte preamble + DICM, then a group-0002 element that declares 100
        // bytes but the file ends after 4: a typed format error, never a panic.
        let dir = std::env::temp_dir().join(format!("radicom-truncmeta-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("trunc-meta.dcm");
        let mut bytes = vec![0u8; 128];
        bytes.extend_from_slice(b"DICM");
        bytes.extend_from_slice(&[0x02, 0x00, 0x10, 0x00, b'U', b'I', 0x64, 0x00]);
        bytes.extend_from_slice(b"1.2."); // only 4 of the declared 100 bytes
        std::fs::write(&path, &bytes).unwrap();
        match DicomFile::open(&path) {
            Err(Error::File(FileError::InvalidFormat(message))) => {
                assert!(
                    message.contains("meta group"),
                    "typed meta-group error, got {message}"
                );
            }
            other => panic!("expected FileError::InvalidFormat(meta group), got {other:?}"),
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn read_meta_block_grows_in_one_pass_and_rejects_truncation() {
        let dir = std::env::temp_dir().join(format!("radicom-metablock-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dataset = [0x08u8, 0x00, 0x05, 0x00, b'C', b'S', 0x02, 0x00, b'A', b' '];

        // well-formed: one UI element, then a group-0008 dataset element
        let ok_path = dir.join("ok.dcm");
        let mut bytes = vec![0x02, 0x00, 0x10, 0x00, b'U', b'I', 0x04, 0x00];
        bytes.extend_from_slice(b"1.2.");
        bytes.extend_from_slice(&dataset);
        std::fs::write(&ok_path, &bytes).unwrap();
        {
            let mut f = std::fs::File::open(&ok_path).unwrap();
            let (block, len) = read_meta_block(&mut f, 0, bytes.len() as u64).unwrap();
            assert_eq!(len as usize, 12);
            assert_eq!(&block[..], &bytes[..12]);
        }

        // a meta group larger than the first 4 KiB window exercises the growing pass
        let big_path = dir.join("big.dcm");
        let mut big = vec![0x02, 0x00, 0x10, 0x00, b'U', b'I'];
        big.extend_from_slice(&5000u16.to_le_bytes());
        big.extend_from_slice(&vec![b'7'; 5000]);
        let meta_len = big.len();
        big.extend_from_slice(&dataset);
        std::fs::write(&big_path, &big).unwrap();
        {
            let mut f = std::fs::File::open(&big_path).unwrap();
            let (block, len) = read_meta_block(&mut f, 0, big.len() as u64).unwrap();
            assert_eq!(len as usize, meta_len);
            assert_eq!(block.len(), meta_len);
            assert_eq!(&block[..], &big[..meta_len]);
        }

        // truncated: the element declares 100 bytes but the file ends after 4
        let trunc_path = dir.join("trunc.dcm");
        let mut trunc = vec![0x02, 0x00, 0x10, 0x00, b'U', b'I', 0x64, 0x00];
        trunc.extend_from_slice(b"abcd");
        std::fs::write(&trunc_path, &trunc).unwrap();
        {
            let mut f = std::fs::File::open(&trunc_path).unwrap();
            let err = read_meta_block(&mut f, 0, trunc.len() as u64).unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
            assert_eq!(err.to_string(), "meta group is truncated");
        }

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn malformed_inputs_do_not_panic() {
        // Parsing untrusted bytes must never panic — only return Ok/Err.
        let cases: Vec<Vec<u8>> = vec![
            Vec::new(),
            vec![0u8; 4],
            vec![0xFFu8; 128],
            {
                let mut v = vec![0u8; 128];
                v.extend_from_slice(b"DICM");
                v
            },
            {
                let mut v = vec![0u8; 128];
                v.extend_from_slice(b"DICM");
                v.extend_from_slice(&[0x02, 0x00, 0x00, 0x00]); // truncated meta tag
                v
            },
            {
                let mut v = vec![0u8; 128];
                v.extend_from_slice(b"DICM");
                v.extend_from_slice(&[0x02, 0x00, 0x00, 0x00, 0x55, 0x4C, 0x04, 0x00, 0, 0, 0, 0]);
                v.extend_from_slice(&[0x08, 0x00, 0x05, 0x00, 0x4C, 0x4F, 0x10, 0x00, 0x41]); // lies about length
                v
            },
        ];
        for bytes in &cases {
            let _ = DicomFile::from_bytes(bytes, &ReadOptions::default());
        }
        // truncating a real file at every byte length must not panic either
        let good = sample_file().to_bytes(&WriteOptions::default()).unwrap();
        for n in 0..good.len() {
            let _ = DicomFile::from_bytes(&good[..n], &ReadOptions::default());
        }
    }

    #[test]
    fn deflated_file_round_trips() {
        let mut file = sample_file();
        file.dataset
            .set_transfer_syntax(syntaxes::DEFLATED_EXPLICIT_VR_LITTLE_ENDIAN.clone());
        let bytes = file.to_bytes(&WriteOptions::default()).unwrap();
        let back = DicomFile::from_bytes(&bytes, &ReadOptions::default()).unwrap();
        assert_eq!(back.get_str(Tag::PATIENT_NAME), "Doe^John");
        assert!(back.dataset.transfer_syntax().is_deflate());
    }

    #[test]
    fn a_deflated_large_value_is_an_in_memory_window() {
        // 1 MiB value >= large_object_size: parsing the deflated body must keep
        // it memory-backed over the inflated allocation, not copy it again.
        let big: Vec<u8> = (0..1024 * 1024).map(|i| (i % 251) as u8).collect();
        let mut ds = Dataset::new();
        ds.insert_or_update(crate::model::element::DicomElement::new_bytes(
            Tag::new(0x0009, 0x1001),
            Vr::Ob,
            Arc::new(MemoryBuffer::from(big.clone())),
        ));
        ds.insert_str(Tag::PATIENT_ID, Vr::Lo, "PID-1");
        ds.insert_str(Tag::SOP_CLASS_UID, Vr::Ui, "1.2.840.10008.5.1.4.1.1.2");
        ds.insert_str(Tag::SOP_INSTANCE_UID, Vr::Ui, "1.2.3.4.5.6");
        ds.set_transfer_syntax(syntaxes::DEFLATED_EXPLICIT_VR_LITTLE_ENDIAN.clone());
        let bytes = DicomFile::from_dataset(ds)
            .to_bytes(&WriteOptions::default())
            .unwrap();

        let options = ReadOptions {
            read: FileReadOption::ReadLargeOnDemand,
            large_object_size: 1024,
            ..ReadOptions::default()
        };
        let back = DicomFile::from_bytes(&bytes, &options).unwrap();
        let buffer = large_value_buffer(&back.dataset);
        assert!(
            buffer.is_memory(),
            "a deflated large value stays memory-backed"
        );
        assert!(
            buffer.as_slice().is_some(),
            "the value borrows the inflated bytes instead of copying them"
        );
        assert_eq!(buffer.size(), big.len() as u64);
        assert_eq!(&*buffer.data().unwrap(), &big[..]);
        assert_eq!(back.get_str(Tag::PATIENT_ID), "PID-1");
    }

    #[test]
    fn parse_slice_with_window_points_large_values_into_the_shared_body() {
        // Prove the zero-copy claim directly: with an explicit shared window
        // source, the stored value's pointer range lies inside that allocation.
        let big: Vec<u8> = (0..4096).map(|i| (i % 251) as u8).collect();
        let mut ds = Dataset::new();
        ds.insert_or_update(crate::model::element::DicomElement::new_bytes(
            Tag::new(0x0009, 0x1001),
            Vr::Ob,
            Arc::new(MemoryBuffer::from(big.clone())),
        ));
        let syntax = syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone();
        ds.set_transfer_syntax(syntax.clone());
        let mut body = Vec::new();
        DicomWriter::new(WriteOptions::default())
            .write_dataset(&ds, &syntax, &mut body)
            .unwrap();

        let bytes = bytes::Bytes::from(body);
        let shared: crate::model::buffer::SharedBuffer = Arc::new(MemoryBuffer::new(bytes.clone()));
        let options = ReadOptions {
            read: FileReadOption::ReadLargeOnDemand,
            large_object_size: 1024,
            ..ReadOptions::default()
        };
        let (parsed, _) =
            parse_slice_with_window(&bytes, &syntax, &options, None, Some(shared.clone()), true)
                .unwrap();

        let window = large_value_buffer(&parsed);
        assert_eq!(&*window.data().unwrap(), &big[..]);
        let whole = shared.as_slice().expect("the shared body is memory");
        let value = window.as_slice().expect("the window borrows memory");
        let whole = whole.as_ptr_range();
        let value = value.as_ptr_range();
        assert!(
            whole.start <= value.start && value.end <= whole.end,
            "the value points into the shared body"
        );
    }

    #[test]
    fn deflated_file_opens_from_disk_like_its_uncompressed_twin() {
        let dir = std::env::temp_dir().join(format!("radicom-deflate-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let deflated_path = dir.join("deflated.dcm");
        let plain_path = dir.join("plain.dcm");

        let mut deflated = sample_file();
        deflated
            .dataset
            .set_transfer_syntax(syntaxes::DEFLATED_EXPLICIT_VR_LITTLE_ENDIAN.clone());
        std::fs::write(
            &deflated_path,
            deflated.to_bytes(&WriteOptions::default()).unwrap(),
        )
        .unwrap();
        std::fs::write(
            &plain_path,
            sample_file().to_bytes(&WriteOptions::default()).unwrap(),
        )
        .unwrap();

        // `open` goes through the streaming inflate path; both must yield the same data
        let from_disk = DicomFile::open(&deflated_path).unwrap();
        let plain = DicomFile::open(&plain_path).unwrap();
        assert!(from_disk.dataset.transfer_syntax().is_deflate());
        assert_eq!(
            from_disk.get_str(Tag::PATIENT_NAME),
            plain.get_str(Tag::PATIENT_NAME)
        );
        assert_eq!(
            from_disk.get_str(Tag::PATIENT_ID),
            plain.get_str(Tag::PATIENT_ID)
        );
        assert_eq!(from_disk.dataset.len(), plain.dataset.len());

        // a truncated deflate stream is a typed error, never a panic
        let bytes = std::fs::read(&deflated_path).unwrap();
        let cut = dir.join("cut.dcm");
        std::fs::write(&cut, &bytes[..bytes.len() - 4]).unwrap();
        match DicomFile::open(&cut) {
            Err(Error::Reader(crate::error::ReaderError::Other(message))) => {
                assert!(message.contains("deflate"), "typed error, got {message}");
            }
            other => panic!("expected ReaderError::Other(deflate), got {other:?}"),
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn sequences_and_fragments_survive_a_file_round_trip() {
        let mut file = sample_file();
        let seq = file.dataset.insert_sequence(Tag::REFERENCED_IMAGE_SEQUENCE);
        let mut item = Dataset::new();
        item.insert_str(Tag::REFERENCED_SOP_CLASS_UID, Vr::Ui, "1.2.3");
        seq.push(item);
        let frags = file.dataset.insert_fragments(Tag::PIXEL_DATA, Vr::Ob);
        frags.push_fragment(std::sync::Arc::new(MemoryBuffer::from(vec![1, 2, 3, 4])));

        let bytes = file.to_bytes(&WriteOptions::default()).unwrap();
        let back = DicomFile::from_bytes(&bytes, &ReadOptions::default()).unwrap();
        assert_eq!(back.dataset, file.dataset, "file round-trip is lossless");
    }

    #[test]
    fn has_valid_header_checks_the_magic() {
        let dir = std::env::temp_dir().join(format!("radicom-hdr-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let good = dir.join("good.dcm");
        let bad = dir.join("bad.dcm");
        std::fs::write(
            &good,
            sample_file().to_bytes(&WriteOptions::default()).unwrap(),
        )
        .unwrap();
        std::fs::write(&bad, b"not a dicom file at all").unwrap();
        assert!(DicomFile::has_valid_header(&good));
        assert!(!DicomFile::has_valid_header(&bad));
        assert!(!DicomFile::has_valid_header(dir.join("missing.dcm")));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn save_and_open_on_disk() {
        let dir = std::env::temp_dir().join(format!("radicom-save-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sample.dcm");
        sample_file().save(&path).unwrap();
        let back = DicomFile::open(&path).unwrap();
        assert_eq!(back.get_str(Tag::PATIENT_ID), "PID-1");
        assert_eq!(
            read_file_meta(&path)
                .unwrap()
                .get_str(Tag::TRANSFER_SYNTAX_UID)
                .unwrap(),
            "1.2.840.10008.1.2.1"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn stop_predicate_leaves_the_file_partial() {
        let dir = std::env::temp_dir().join(format!("radicom-partial-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("partial.dcm");
        sample_file().save(&path).unwrap();
        // (0008,*) sorts before (0010,*), so it is read before the stop tag
        let stop = |state: &crate::io::reader::ParseState| state.tag == (0x0010, 0x0010);
        let file = DicomFile::open_partial(&path, &stop).unwrap();
        assert!(file.is_partial, "FILE-01: is_partial set when stopped");
        assert!(
            file.dataset.contains(&Tag::SOP_CLASS_UID),
            "elements before the stop tag"
        );
        assert!(
            !file.dataset.contains(&Tag::PATIENT_NAME),
            "stop tag not read"
        );
        assert!(
            !file.dataset.contains(&Tag::PATIENT_ID),
            "nothing past the stop tag"
        );
        std::fs::remove_dir_all(&dir).ok();
    }
    #[test]
    fn a_deflated_body_over_the_inflated_cap_is_rejected() {
        // A tiny DEFLATE body can expand without bound, so both read paths cap
        // the inflated size; the same bytes still open under the default cap.
        let mut file = sample_file();
        file.dataset
            .insert_or_update(crate::model::item::DicomItem::Element(
                crate::model::element::DicomElement::new_bytes(
                    Tag::PIXEL_DATA,
                    Vr::Ob,
                    std::sync::Arc::new(crate::model::buffer::MemoryBuffer::from(vec![
                        0x88u8;
                        4096
                    ])),
                ),
            ));
        file.dataset
            .set_transfer_syntax(syntaxes::DEFLATED_EXPLICIT_VR_LITTLE_ENDIAN.clone());
        let bytes = file.to_bytes(&WriteOptions::default()).unwrap();
        let capped = ReadOptions {
            max_inflated_bytes: 512,
            ..ReadOptions::default()
        };

        let error = DicomFile::from_bytes(&bytes, &capped).unwrap_err();
        assert!(
            error.to_string().contains("maximum inflated"),
            "from_bytes rejects the bomb: {error}"
        );
        assert!(
            DicomFile::from_bytes(&bytes, &ReadOptions::default()).is_ok(),
            "the default 1 GiB cap still reads the same file"
        );

        let path = std::env::temp_dir().join(format!(
            "radicom-inflate-cap-{}-{}.dcm",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::write(&path, &bytes).unwrap();
        let error = DicomFile::open_with_options(&path, &capped).unwrap_err();
        assert!(
            error.to_string().contains("maximum inflated"),
            "the streaming open path applies the same cap: {error}"
        );
        std::fs::remove_file(&path).ok();
    }

    /// A whole deflated file image whose (0009,1001) value is `payload`.
    fn deflated_body_bytes(payload: &[u8]) -> Vec<u8> {
        let mut ds = Dataset::new();
        ds.insert_or_update(crate::model::item::DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(
                Tag::new(0x0009, 0x1001),
                Vr::Ob,
                Arc::new(MemoryBuffer::from(payload.to_vec())),
            ),
        ));
        ds.insert_str(Tag::SOP_CLASS_UID, Vr::Ui, "1.2.840.10008.5.1.4.1.1.2");
        ds.insert_str(Tag::SOP_INSTANCE_UID, Vr::Ui, "1.2.3.4.5.6.7");
        ds.set_transfer_syntax(syntaxes::DEFLATED_EXPLICIT_VR_LITTLE_ENDIAN.clone());
        DicomFile::from_dataset(ds)
            .to_bytes(&WriteOptions::default())
            .unwrap()
    }

    #[test]
    fn a_deflated_body_past_the_memory_limit_is_parsed_from_a_temp_file() {
        // Two ways past the limit: the compressed body itself is over it (so the
        // in-memory attempt is skipped), or it compresses well and only the
        // inflated size passes it (so the sink switches mid-decode). Both end up
        // with file-backed windows and an owned spill.
        let cases: [(Vec<u8>, u64); 2] = [
            ((0..64 * 1024).map(|i| (i % 251) as u8).collect(), 1024),
            (vec![0u8; 64 * 1024], 1024),
        ];
        for (payload, limit) in cases {
            let path = temp_file("deflated-spill");
            std::fs::write(&path, deflated_body_bytes(&payload)).unwrap();
            let options = ReadOptions {
                read: FileReadOption::ReadLargeOnDemand,
                large_object_size: 1024,
                deflated_memory_limit: limit,
                ..ReadOptions::default()
            };
            let file = DicomFile::open_with_options(&path, &options).unwrap();
            let buffer = large_value_buffer(&file.dataset);
            assert!(
                !buffer.is_memory(),
                "the inflated body spilled to a temp file"
            );
            assert!(buffer.as_slice().is_none(), "a spilled body has no slice");
            assert_eq!(&*buffer.data().unwrap(), &payload[..]);
            let spill_path = file
                .backing
                .as_ref()
                .expect("the opened file owns its inflated spill")
                .path()
                .to_path_buf();
            assert!(spill_path.exists());
            assert!(
                !file.has_spooled_dataset(),
                "an inflated body is not the wire dataset"
            );
            drop(file);
            assert!(
                !spill_path.exists(),
                "the spill is deleted with the dataset"
            );
            std::fs::remove_file(&path).ok();
        }
    }

    #[test]
    fn a_deflated_body_past_the_memory_limit_parsed_from_bytes_spills_too() {
        let payload = vec![0x11u8; 64 * 1024];
        let options = ReadOptions {
            read: FileReadOption::ReadLargeOnDemand,
            large_object_size: 1024,
            deflated_memory_limit: 1024,
            ..ReadOptions::default()
        };
        let file = DicomFile::from_bytes(&deflated_body_bytes(&payload), &options).unwrap();
        let buffer = large_value_buffer(&file.dataset);
        assert!(!buffer.is_memory());
        assert_eq!(buffer.size(), payload.len() as u64);
        let spill_path = file
            .backing
            .as_ref()
            .expect("the inflated body is owned")
            .path()
            .to_path_buf();
        // The spill holds inflated, not wire, bytes: the verbatim save path must
        // refuse it rather than write a file whose meta contradicts its body.
        let out = temp_file("deflated-spill-save");
        let error = file
            .save_received(&out, &WriteOptions::default())
            .unwrap_err();
        assert!(error.to_string().contains("bare dataset spool"), "{error}");
        drop(file);
        assert!(!spill_path.exists());
        std::fs::remove_file(&out).ok();
    }

    #[test]
    fn the_inflated_cap_still_applies_when_the_body_spills() {
        let path = temp_file("deflated-spill-cap");
        std::fs::write(&path, deflated_body_bytes(&[0x22u8; 4096])).unwrap();
        let options = ReadOptions {
            max_inflated_bytes: 512,
            deflated_memory_limit: 1, // force the spill path
            ..ReadOptions::default()
        };
        let error = DicomFile::open_with_options(&path, &options).unwrap_err();
        assert!(error.to_string().contains("maximum inflated"), "{error}");
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn a_partial_meta_header_errors_from_bytes_like_it_does_from_open() {
        // One complete meta element, then 4 bytes of the next group-0002 tag.
        // Both read paths must call the file truncated; the in-memory split used
        // to hand those 4 bytes to the dataset parser as an empty dataset.
        let mut bytes = vec![0u8; 128];
        bytes.extend_from_slice(b"DICM");
        let mut meta = Vec::new();
        meta.extend_from_slice(&0x0002u16.to_le_bytes());
        meta.extend_from_slice(&0x0010u16.to_le_bytes());
        meta.extend_from_slice(b"UI");
        meta.extend_from_slice(&20u16.to_le_bytes());
        meta.extend_from_slice(b"1.2.840.10008.1.2.1\0");
        bytes.extend_from_slice(&meta);
        bytes.extend_from_slice(&[0x02, 0x00, 0x00, 0x00]);

        assert!(
            DicomFile::from_bytes(&bytes, &ReadOptions::default()).is_err(),
            "from_bytes reports the truncated meta group"
        );
        let path = std::env::temp_dir().join(format!(
            "radicom-partial-meta-{}-{}.dcm",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::write(&path, &bytes).unwrap();
        assert!(DicomFile::open(&path).is_err(), "open agrees");
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn deflated_file_rewrite_is_stable() {
        let mut file = sample_file();
        file.dataset
            .set_transfer_syntax(syntaxes::DEFLATED_EXPLICIT_VR_LITTLE_ENDIAN.clone());
        let first = file.to_bytes(&WriteOptions::default()).unwrap();
        let back = DicomFile::from_bytes(&first, &ReadOptions::default()).unwrap();
        let second = back.to_bytes(&WriteOptions::default()).unwrap();
        let again = DicomFile::from_bytes(&second, &ReadOptions::default()).unwrap();
        assert_eq!(again.dataset, file.dataset, "deflate round-trip is stable");
    }

    impl DicomFile {
        fn get_str(&self, tag: Tag) -> String {
            self.dataset.get_str(tag).unwrap()
        }
    }

    fn temp_file(name: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        std::env::temp_dir().join(format!(
            "radicom-filetest-{}-{}-{name}.dcm",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ))
    }

    /// Writes a file whose (0009,1001) OB value is `big_len` bytes (>= any test
    /// threshold) followed by a small (0010,0020). Returns (path, big bytes).
    fn file_with_large_value(big_len: usize) -> (PathBuf, Vec<u8>) {
        let big: Vec<u8> = (0..big_len).map(|i| (i % 251) as u8).collect();
        let mut ds = Dataset::new();
        ds.insert_or_update(crate::model::element::DicomElement::new_bytes(
            Tag::new(0x0009, 0x1001),
            Vr::Ob,
            std::sync::Arc::new(crate::model::buffer::MemoryBuffer::from(big.clone())),
        ));
        ds.insert_str(Tag::PATIENT_ID, Vr::Lo, "PID-1");
        ds.insert_str(Tag::SOP_CLASS_UID, Vr::Ui, "1.2.840.10008.5.1.4.1.1.2");
        ds.insert_str(Tag::SOP_INSTANCE_UID, Vr::Ui, "1.2.3.4.5.6");
        let file = DicomFile::from_dataset(ds);
        let path = temp_file("large");
        file.save(&path).unwrap();
        (path, big)
    }

    fn large_value_buffer(ds: &Dataset) -> &crate::model::buffer::SharedBuffer {
        match ds.item(&Tag::new(0x0009, 0x1001)) {
            Some(crate::model::item::DicomItem::Element(e)) => {
                e.value().as_buffer().expect("value has a buffer")
            }
            other => panic!("expected element, got {other:?}"),
        }
    }

    #[test]
    fn an_unexpected_string_vr_on_specific_character_set_stays_lazy() {
        use crate::model::element::DicomElement;

        let value = vec![b'X'; 2048];
        let mut ds = Dataset::new();
        ds.insert_str(Tag::SOP_CLASS_UID, Vr::Ui, "1.2.840.10008.5.1.4.1.1.2");
        ds.insert_str(Tag::SOP_INSTANCE_UID, Vr::Ui, "1.2.3.4.5.6");
        ds.insert_or_update(DicomElement::new_bytes(
            Tag::SPECIFIC_CHARACTER_SET,
            Vr::Ut,
            Arc::new(crate::model::buffer::MemoryBuffer::from(value.clone())),
        ));
        let path = temp_file("unexpected-charset-vr");
        DicomFile::from_dataset(ds)
            .save_with(
                &path,
                &WriteOptions {
                    vr_normalization: crate::io::writer::VrNormalization::Preserve,
                    ..WriteOptions::default()
                },
            )
            .unwrap();
        {
            let options = ReadOptions {
                large_object_size: 1024,
                ..ReadOptions::default()
            };
            let file = DicomFile::open_with_options(&path, &options).unwrap();
            let element = file
                .dataset
                .get_element(Tag::SPECIFIC_CHARACTER_SET)
                .unwrap();
            let buffer = element.value().as_buffer().unwrap();
            assert_eq!(element.vr(), Vr::Ut);
            assert!(!buffer.is_memory());
            assert_eq!(buffer.data().unwrap().as_ref(), value);
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn read_large_on_demand_yields_a_lazy_window() {
        let (path, big) = file_with_large_value(5000);
        {
            let opts = ReadOptions {
                read: FileReadOption::ReadLargeOnDemand,
                large_object_size: 1000,
                ..ReadOptions::default()
            };
            let file = DicomFile::open_with_options(&path, &opts).unwrap();
            let buffer = large_value_buffer(&file.dataset);
            assert_eq!(buffer.size(), 5000);
            assert!(
                !buffer.is_memory(),
                "large value must stay a file window, not in memory"
            );
            // range reads and streaming go straight to disk; only data() caches
            let mut slice = [0u8; 16];
            buffer.get_byte_range(1000, &mut slice).unwrap();
            assert_eq!(
                slice,
                big[1000..1016],
                "a range read returns the file's bytes"
            );
            let mut streamed = Vec::new();
            assert_eq!(buffer.copy_to(&mut streamed).unwrap(), 5000);
            assert_eq!(streamed, big, "streaming returns the whole value in chunks");
            assert_eq!(
                &*buffer.data().unwrap(),
                &big[..],
                "window reads the real bytes"
            );
            assert_eq!(file.dataset.get_str(Tag::PATIENT_ID).unwrap(), "PID-1");
        }
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn read_all_materializes_large_values() {
        let (path, big) = file_with_large_value(5000);
        {
            let opts = ReadOptions {
                read: FileReadOption::ReadAll,
                large_object_size: 1000,
                ..ReadOptions::default()
            };
            let file = DicomFile::open_with_options(&path, &opts).unwrap();
            let buffer = large_value_buffer(&file.dataset);
            assert_eq!(buffer.size(), 5000);
            assert!(buffer.is_memory(), "ReadAll keeps the value in memory");
            assert_eq!(&*buffer.data().unwrap(), &big[..]);
        }
        std::fs::remove_file(&path).ok();
    }

    /// An `(0009,1001)` OB of `big_len` bytes plus a small (0010,0020).
    ///
    /// Carries a SOP instance UID because `refreshed_meta` generates a random
    /// (0002,0003) otherwise, which would make two writes of the same file
    /// differ byte-wise.
    fn large_file(big_len: usize) -> (DicomFile, Vec<u8>) {
        let big: Vec<u8> = (0..big_len).map(|i| (i % 251) as u8).collect();
        let mut ds = Dataset::new();
        ds.insert_or_update(crate::model::element::DicomElement::new_bytes(
            Tag::new(0x0009, 0x1001),
            Vr::Ob,
            std::sync::Arc::new(MemoryBuffer::from(big.clone())),
        ));
        ds.insert_str(Tag::PATIENT_ID, Vr::Lo, "PID-1");
        ds.insert_str(Tag::SOP_CLASS_UID, Vr::Ui, "1.2.840.10008.5.1.4.1.1.2");
        ds.insert_str(Tag::SOP_INSTANCE_UID, Vr::Ui, "1.2.3.4.5.6.7");
        (DicomFile::from_dataset(ds), big)
    }

    #[test]
    fn save_streams_a_large_value_and_reopens_it_windowed() {
        // (a) M2: an 8 MiB value goes through the writer to the file, not through
        // a `to_bytes()` image of the whole instance
        let (file, big) = large_file(8 * 1024 * 1024);
        let path = temp_file("stream-large");
        file.save_with(&path, &WriteOptions::default()).unwrap();

        let written = std::fs::metadata(&path).unwrap().len();
        assert_eq!(
            written,
            file.to_bytes(&WriteOptions::default()).unwrap().len() as u64,
            "the streamed file is byte-identical to the in-memory image"
        );

        let opts = ReadOptions {
            read: FileReadOption::ReadLargeOnDemand,
            ..ReadOptions::default()
        };
        let reopened = DicomFile::open_with_options(&path, &opts).unwrap();
        let buffer = large_value_buffer(&reopened.dataset);
        assert_eq!(buffer.size(), big.len() as u64);
        assert!(!buffer.is_memory(), "the reopened value is a file window");
        let mut streamed = Vec::new();
        assert_eq!(buffer.copy_to(&mut streamed).unwrap(), big.len() as u64);
        assert_eq!(streamed, big, "the 8 MiB value survives the streamed write");
        assert_eq!(reopened.get_str(Tag::PATIENT_ID), "PID-1");
        std::fs::remove_file(&path).ok();
    }

    /// A `Read` with no `Seek`: the shape of a socket or pipe (M2).
    struct StreamOnly<'a> {
        inner: Cursor<&'a [u8]>,
    }

    impl Read for StreamOnly<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.inner.read(buf)
        }
    }

    fn unique_temp_dir(name: &str) -> PathBuf {
        let dir = temp_file(name);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn spool_files(dir: &Path) -> Vec<PathBuf> {
        std::fs::read_dir(dir)
            .unwrap_or_else(|error| panic!("read_dir {}: {error}", dir.display()))
            .map(|entry| entry.expect("read_dir entry").path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("radicom-stream-"))
            })
            .collect()
    }

    #[test]
    fn from_reader_spools_a_non_seekable_stream() {
        // (b) M2: no Seek bound, no read_to_end; large streams spool to a temp
        // file and window their large values out of it
        let (file, big) = large_file(256 * 1024);
        let bytes = file.to_bytes(&WriteOptions::default()).unwrap();
        let dir = unique_temp_dir("stream-spool");
        let options = ReadOptions {
            read: FileReadOption::ReadLargeOnDemand,
            large_object_size: 1024,
            stream_spool_threshold: 4096,
            temp_dir: Some(dir.clone()),
            ..ReadOptions::default()
        };
        let mut stream = StreamOnly {
            inner: Cursor::new(bytes.as_slice()),
        };
        let parsed = DicomFile::from_reader(&mut stream, &options).unwrap();
        assert_eq!(
            parsed.dataset.try_get_str_ref(Tag::PATIENT_ID),
            Some("PID-1"),
            "the spooled stream keeps every element (partial={})",
            parsed.is_partial
        );
        let buffer = large_value_buffer(&parsed.dataset);
        assert!(
            !buffer.is_memory(),
            "a spooled stream windows the value instead of holding it in RAM"
        );
        assert_eq!(&*buffer.data().unwrap(), &big[..]);
        assert_eq!(
            spool_files(&dir).len(),
            1,
            "the stream went to exactly one temp file"
        );
        drop(parsed);
        assert_eq!(
            spool_files(&dir).len(),
            0,
            "the spool is deleted with the file it backs"
        );

        // a stream below the threshold is parsed from memory and touches no disk
        let small = large_file(16).0.to_bytes(&WriteOptions::default()).unwrap();
        let options = ReadOptions {
            temp_dir: Some(dir.clone()),
            ..ReadOptions::default()
        };
        let mut stream = StreamOnly {
            inner: Cursor::new(small.as_slice()),
        };
        let parsed = DicomFile::from_reader(&mut stream, &options).unwrap();
        assert_eq!(parsed.get_str(Tag::PATIENT_ID), "PID-1");
        assert_eq!(spool_files(&dir).len(), 0, "small streams stay in memory");
        std::fs::remove_dir(&dir).unwrap();
    }

    #[test]
    fn a_failed_spooled_parse_deletes_the_temp_file() {
        // A valid 132-byte preamble + DICM and an invalid meta VR ("ZZ"): the
        // stream is over the threshold, so it is spooled before the parse fails.
        let mut bytes = vec![0u8; 128];
        bytes.extend_from_slice(b"DICM");
        bytes.extend_from_slice(&0x0002u16.to_le_bytes());
        bytes.extend_from_slice(&0x0010u16.to_le_bytes());
        bytes.extend_from_slice(b"ZZ");
        bytes.extend_from_slice(&0u16.to_le_bytes());
        assert_eq!(bytes.len(), 140);

        let dir = unique_temp_dir("failed-stream-spool");
        let options = ReadOptions {
            stream_spool_threshold: 8,
            temp_dir: Some(dir.clone()),
            ..ReadOptions::default()
        };
        let mut stream = StreamOnly {
            inner: Cursor::new(bytes.as_slice()),
        };
        let error = DicomFile::from_reader(&mut stream, &options).unwrap_err();
        assert!(
            error.to_string().contains("meta group"),
            "the parse fails after spooling: {error}"
        );

        let leaked = spool_files(&dir);
        assert!(
            leaked.is_empty(),
            "a failed spooled parse must delete its temp file: {leaked:?}"
        );
        std::fs::remove_dir(&dir).unwrap();
    }

    #[test]
    fn save_and_write_stream_without_the_in_memory_path() {
        // (a) M2 seam: only `to_bytes` increments the counter, and neither
        // `save_with` nor `write` reaches it
        let (file, _) = large_file(1024 * 1024);
        let path = temp_file("stream-seam");
        let before = TO_BYTES_CALLS.with(|count| count.get());
        file.save_with(&path, &WriteOptions::default()).unwrap();
        let mut sink = Vec::new();
        file.write(&mut sink, &WriteOptions::default()).unwrap();
        assert_eq!(
            TO_BYTES_CALLS.with(|count| count.get()),
            before,
            "save_with/write stream through the writer instead of materializing the file"
        );

        //...and the streaming path produces exactly the in-memory image
        assert_eq!(sink, file.to_bytes(&WriteOptions::default()).unwrap());
        assert_eq!(
            TO_BYTES_CALLS.with(|count| count.get()),
            before + 1,
            "to_bytes is the only in-memory path"
        );
        assert_eq!(std::fs::read(&path).unwrap(), sink);

        // an existing destination is replaced rather than appended to
        std::fs::write(&path, b"stale").unwrap();
        file.save(&path).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), sink);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn skip_large_tags_omits_the_attribute_and_advances() {
        let (path, _big) = file_with_large_value(5000);
        {
            let opts = ReadOptions {
                read: FileReadOption::SkipLargeTags,
                large_object_size: 1000,
                ..ReadOptions::default()
            };
            let file = DicomFile::open_with_options(&path, &opts).unwrap();
            // fo-dicom's FileByteSource hands the observer no buffer for a
            // skipped value, so the attribute is absent, not present-but-empty
            // (review CORE-07).
            assert!(!file.dataset.contains(&Tag::new(0x0009, 0x1001)));
            // the parser still advanced past the skipped value to the next element
            assert_eq!(file.dataset.get_str(Tag::PATIENT_ID).unwrap(), "PID-1");
        }
        std::fs::remove_file(&path).ok();
    }
}

#[cfg(test)]
mod extra_tests {
    use super::*;
    use crate::io::writer::WriteOptions;

    fn sample() -> DicomFile {
        let mut dataset = Dataset::new();
        dataset.insert_str(Tag::SOP_CLASS_UID, Vr::Ui, "1.2.840.10008.5.1.4.1.1.7");
        dataset.insert_str(Tag::SOP_INSTANCE_UID, Vr::Ui, "1.2.3.4.5");
        dataset.insert_str(Tag::PATIENT_NAME, Vr::Pn, "Doe^John");
        DicomFile {
            file_meta: Dataset::new(),
            dataset,
            format: FileFormat::Dicom3,
            is_partial: false,
            preamble: [0u8; 128],
            source: None,
            spooled: None,
            spooled_dataset: false,
            backing: None,
        }
    }

    #[test]
    fn from_reader_write_and_prefix_lengths() {
        let mut bytes = Vec::new();
        sample()
            .write(&mut bytes, &WriteOptions::default())
            .unwrap();
        let mut cursor = std::io::Cursor::new(bytes);
        let parsed = DicomFile::from_reader(&mut cursor, &ReadOptions::default()).unwrap();
        assert_eq!(
            parsed.dataset.get_str(Tag::PATIENT_NAME).unwrap().trim(),
            "Doe^John"
        );

        // a non-saveable format is refused up front
        let mut retired = sample();
        retired.format = FileFormat::AcrNema1;
        assert!(!retired.format.is_saveable());
        assert!(retired
            .encoded_prefix_len(&WriteOptions::default())
            .is_err());
        assert!(retired.to_bytes(&WriteOptions::default()).is_err());
    }
}

#[cfg(test)]
mod io08_tests {
    use super::*;

    /// One Explicit-VR-LE group-0002 element with the given element tag and value.
    fn meta_ui(elem: u16, value: &[u8]) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(&0x0002u16.to_le_bytes());
        v.extend_from_slice(&elem.to_le_bytes());
        v.extend_from_slice(b"UI");
        v.extend_from_slice(&(value.len() as u16).to_le_bytes());
        v.extend_from_slice(value);
        v
    }

    #[test]
    fn meta_group_ending_exactly_at_eof_is_accepted() {
        // IO-08: a file whose meta group ends at EOF (empty data set) is complete,
        // not "truncated".
        let mut bytes = vec![0u8; 128];
        bytes.extend_from_slice(b"DICM");
        bytes.extend_from_slice(&meta_ui(0x0010, b"1.2.840.10008.1.2.1\0"));
        let path =
            std::env::temp_dir().join(format!("radicom-io08-eof-{}.dcm", std::process::id()));
        std::fs::write(&path, &bytes).unwrap();
        let file = DicomFile::open(&path).expect("meta-only file is accepted");
        assert_eq!(
            file.file_meta.get_str(Tag::TRANSFER_SYNTAX_UID).unwrap(),
            "1.2.840.10008.1.2.1"
        );
        assert!(file.dataset.items().next().is_none(), "empty data set");
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn meta_window_ending_on_a_boundary_is_grown_not_truncated() {
        // IO-08: the first 4 KiB window ends exactly on an element boundary; the
        // scanner must grow and still see the following dataset element.
        let meta_len = 4096usize;
        let mut meta = vec![0u8; meta_len];
        // (0002,0010) UI with a 4088-byte value: 8-byte header + 4088 = 4096
        let value = vec![b'1'; meta_len - 8];
        let elem = meta_ui(0x0010, &value);
        assert_eq!(elem.len(), meta_len);
        meta.copy_from_slice(&elem);
        let mut dataset_elem = Vec::new();
        dataset_elem.extend_from_slice(&0x0008u16.to_le_bytes());
        dataset_elem.extend_from_slice(&0x0005u16.to_le_bytes());
        dataset_elem.extend_from_slice(b"CS");
        dataset_elem.extend_from_slice(&2u16.to_le_bytes());
        dataset_elem.extend_from_slice(b"QT");

        let mut bytes = vec![0u8; 128];
        bytes.extend_from_slice(b"DICM");
        bytes.extend_from_slice(&meta);
        bytes.extend_from_slice(&dataset_elem);
        let path =
            std::env::temp_dir().join(format!("radicom-io08-window-{}.dcm", std::process::id()));
        std::fs::write(&path, &bytes).unwrap();
        let mut f = std::fs::File::open(&path).unwrap();
        let (block, len) = read_meta_block(&mut f, 132, bytes.len() as u64).unwrap();
        assert_eq!(len as usize, meta_len, "meta window grew past the boundary");
        assert_eq!(block.len(), meta_len);
        std::fs::remove_file(&path).ok();
    }
}

#[cfg(test)]
mod core22_tests {
    use super::*;

    #[test]
    fn oversized_meta_lengths_are_errors_not_wrapped_offsets() {
        // (0002,0001) OB declaring 4 GiB - 1 bytes: the computed end must be
        // checked, and the meta group reported as truncated (CORE-22).
        let mut raw = vec![0x02, 0x00, 0x01, 0x00, b'O', b'B', 0x00, 0x00];
        raw.extend_from_slice(&[0xFF, 0xFF, 0xFF, 0xFF]);
        raw.extend_from_slice(&[0x08, 0x00, 0x05, 0x00]);
        assert!(matches!(
            split_meta(&raw),
            Err(Error::File(FileError::InvalidFormat(_)))
        ));
        // the streaming scanner asks for more bytes instead of slicing
        assert!(matches!(scan_meta(&raw), MetaScan::More));
        // a valid element run still terminates at the first non-0002 group
        let mut ok = vec![0x02, 0x00, 0x01, 0x00, b'O', b'B', 0x00, 0x00];
        ok.extend_from_slice(&[0x00, 0x00, 0x00, 0x00]);
        ok.extend_from_slice(&[0x08, 0x00, 0x05, 0x00, b'C', b'S', 0x02, 0x00, b'Q', b'T']);
        assert!(matches!(scan_meta(&ok), MetaScan::Run(12)));
    }
}

#[cfg(test)]
mod coverage_tests {
    use super::*;
    use crate::io::writer::WriteOptions;

    /// One Explicit VR Little Endian element (short-form length).
    fn explicit_elem(group: u16, element: u16, vr: &[u8; 2], value: &[u8]) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(&group.to_le_bytes());
        v.extend_from_slice(&element.to_le_bytes());
        v.extend_from_slice(vr);
        v.extend_from_slice(&(value.len() as u16).to_le_bytes());
        v.extend_from_slice(value);
        v
    }

    /// One group-0002 element with a long-form value (OB).
    fn meta_ob(element: u16, value: &[u8]) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(&0x0002u16.to_le_bytes());
        v.extend_from_slice(&element.to_le_bytes());
        v.extend_from_slice(b"OB");
        v.extend_from_slice(&[0, 0]);
        v.extend_from_slice(&(value.len() as u32).to_le_bytes());
        v.extend_from_slice(value);
        v
    }

    fn tmp_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("radicom-cov-{name}-{}.dcm", std::process::id()))
    }

    fn sample_dataset() -> Dataset {
        let mut ds = Dataset::new();
        ds.insert_str(Tag::SOP_CLASS_UID, Vr::Ui, "1.2.840.10008.5.1.4.1.1.7");
        ds.insert_str(Tag::SOP_INSTANCE_UID, Vr::Ui, "1.2.3.4.5");
        ds.insert_str(Tag::PATIENT_NAME, Vr::Pn, "Doe^John");
        ds
    }

    fn sample_with_name() -> Vec<u8> {
        DicomFile::from_dataset(sample_dataset())
            .to_bytes(&WriteOptions::default())
            .unwrap()
    }

    #[test]
    fn open_with_encoding_uses_the_fallback_encoding() {
        let path = tmp_path("enc");
        std::fs::write(&path, sample_with_name()).unwrap();
        let file = DicomFile::open_with_encoding(&path, encoding_rs::WINDOWS_1252).unwrap();
        assert_eq!(
            file.dataset.get_str(Tag::PATIENT_NAME).unwrap().trim(),
            "Doe^John"
        );
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn a_bare_big_endian_dataset_is_not_read_as_little_endian() {
        // (0008,103E) LO with a 512-byte value: the big-endian length 0x0200 read
        // little endian is 2, so the first header alone fits under both byte
        // orders. The element that follows starts inside the value under the
        // little-endian reading, where its VR bytes are text, so the second
        // header is what recovers the byte order.
        let mut value: Vec<u8> = "1.2.840.10008.5.1.4.1.1.2."
            .bytes()
            .cycle()
            .take(511)
            .collect();
        value.push(b'X');
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&0x0008u16.to_be_bytes());
        bytes.extend_from_slice(&0x1030u16.to_be_bytes());
        bytes.extend_from_slice(b"LO");
        bytes.extend_from_slice(&(value.len() as u16).to_be_bytes());
        bytes.extend_from_slice(&value);
        // an unambiguous second element: (0010,0010) PN "AB"
        bytes.extend_from_slice(&0x0010u16.to_be_bytes());
        bytes.extend_from_slice(&0x0010u16.to_be_bytes());
        bytes.extend_from_slice(b"PN");
        bytes.extend_from_slice(&2u16.to_be_bytes());
        bytes.extend_from_slice(b"AB");

        let path = tmp_path("be-bare");
        std::fs::write(&path, &bytes).unwrap();
        let file = DicomFile::open(&path).unwrap();
        assert_eq!(
            file.dataset.transfer_syntax().endian(),
            Endian::Big,
            "the second header rules out the little-endian reading"
        );
        assert_eq!(
            file.dataset
                .get_str(Tag::STUDY_DESCRIPTION)
                .unwrap()
                .trim()
                .len(),
            512
        );
        assert_eq!(file.dataset.get_str(Tag::PATIENT_NAME).unwrap(), "AB");
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn bare_dataset_has_no_file_meta_group() {
        let path = tmp_path("bare");
        let bytes = explicit_elem(0x0010, 0x0010, b"PN", b"AB");
        std::fs::write(&path, &bytes).unwrap();
        let file = DicomFile::open(&path).unwrap();
        assert_eq!(file.format, FileFormat::Dicom3NoFileMetaInfo);
        assert!(file.file_meta.items().next().is_none());
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn meta_without_preamble_or_transfer_syntax_is_probed() {
        let path = tmp_path("nopreamble");
        let mut bytes = meta_ob(0x0001, &[0, 1]); // (0002,0001) version
        bytes.extend_from_slice(&explicit_elem(0x0010, 0x0010, b"PN", b"AB"));
        std::fs::write(&path, &bytes).unwrap();
        let file = DicomFile::open(&path).unwrap();
        assert_eq!(file.format, FileFormat::Dicom3NoPreamble);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn recognition_code_selects_the_acr_nema_format() {
        let bytes = explicit_elem(0x0008, 0x0010, b"LO", b"ACR-NEMA 1.0");
        let path = tmp_path("acr");
        std::fs::write(&path, &bytes).unwrap();
        assert_eq!(DicomFile::open(&path).unwrap().format, FileFormat::AcrNema1);
        std::fs::remove_file(&path).ok();

        // the in-memory parse path applies the same recognition rule
        let mut cursor = std::io::Cursor::new(bytes);
        let file = DicomFile::from_reader(&mut cursor, &ReadOptions::default()).unwrap();
        assert_eq!(file.format, FileFormat::AcrNema1);
    }

    #[test]
    fn open_partial_inflates_a_deflated_dataset() {
        // A deflated file must be inflated before parsing in open_partial, just
        // as the streaming open path does; otherwise it yields compressed
        // garbage. The real fixture under tests-data is a raw-DEFLATE sample.
        let path =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests-data/deflated/GH227.dcm");
        let full = DicomFile::open(&path).expect("open deflated file");
        let partial =
            DicomFile::open_partial(&path, &|_| false).expect("open_partial deflated file");
        let expected = full
            .dataset
            .try_get_str(Tag::SOP_INSTANCE_UID)
            .expect("full parse has a SOP Instance UID");
        assert_eq!(
            partial.dataset.try_get_str(Tag::SOP_INSTANCE_UID),
            Some(expected),
            "the decompressed dataset exposes a known element"
        );
    }

    #[test]
    fn open_partial_without_meta_uses_probe_syntax() {
        let path = tmp_path("partial");
        std::fs::write(&path, explicit_elem(0x0010, 0x0010, b"PN", b"AB")).unwrap();
        let file = DicomFile::open_partial(&path, &|_| false).unwrap();
        assert_eq!(file.format, FileFormat::Dicom3NoFileMetaInfo);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn save_with_bare_filename_and_on_a_rename_failure() {
        let file = DicomFile::from_dataset(sample_dataset());
        // a bare relative path has an empty parent, resolved to "."
        assert_eq!(save_directory(Path::new("report.dcm")), Path::new("."));
        assert_eq!(
            save_directory(Path::new("/tmp/report.dcm")),
            Path::new("/tmp")
        );

        // renaming the temp file onto an existing directory fails cleanly
        let dir = std::env::temp_dir().join(format!("radicom-cov-save-dir-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(file.save_with(&dir, &WriteOptions::default()).is_err());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn recognition_code_2_and_unknown_forms() {
        let path = tmp_path("acr2");
        std::fs::write(&path, explicit_elem(0x0008, 0x0010, b"LO", b"ACR-NEMA 2.0")).unwrap();
        assert_eq!(DicomFile::open(&path).unwrap().format, FileFormat::AcrNema2);

        std::fs::write(&path, explicit_elem(0x0008, 0x0010, b"LO", b"NOT-A-CODE")).unwrap();
        assert_eq!(
            DicomFile::open(&path).unwrap().format,
            FileFormat::Dicom3NoFileMetaInfo
        );
        std::fs::remove_file(&path).ok();

        // the in-memory parse path leaves an unknown recognition code alone too
        let mut cursor = std::io::Cursor::new(explicit_elem(0x0008, 0x0010, b"LO", b"OTHER"));
        let file = DicomFile::from_reader(&mut cursor, &ReadOptions::default()).unwrap();
        assert_eq!(file.format, FileFormat::Dicom3NoFileMetaInfo);
    }

    #[test]
    fn meta_group_t1_and_t2_vr_fallbacks_parse_in_memory_and_streaming() {
        let ts = b"1.2.840.10008.1.2.1\0"; // 20 bytes, NUL padded UI
        let dataset = explicit_elem(0x0010, 0x0010, b"PN", b"AB");
        for (label, meta) in [
            ("T1", {
                let mut m = Vec::new();
                m.extend_from_slice(&0x0002u16.to_le_bytes());
                m.extend_from_slice(&0x0010u16.to_le_bytes());
                m.extend_from_slice(b"  "); // T1: dictionary VR (UI, short form)
                m.extend_from_slice(&(ts.len() as u16).to_le_bytes());
                m.extend_from_slice(ts);
                m
            }),
            ("T2", {
                let mut m = Vec::new();
                m.extend_from_slice(&0x0002u16.to_le_bytes());
                m.extend_from_slice(&0x0010u16.to_le_bytes());
                m.extend_from_slice(&(ts.len() as u32).to_le_bytes()); // T2: implicit length
                m.extend_from_slice(ts);
                m
            }),
        ] {
            let mut bytes = vec![0u8; 128];
            bytes.extend_from_slice(b"DICM");
            bytes.extend_from_slice(&meta);
            bytes.extend_from_slice(&dataset);

            let file = DicomFile::from_bytes(&bytes, &ReadOptions::default())
                .unwrap_or_else(|e| panic!("{label} in-memory: {e}"));
            assert_eq!(
                file.dataset.get_str(Tag::PATIENT_NAME).unwrap(),
                "AB",
                "{label}"
            );
            assert_eq!(
                file.file_meta.get_str(Tag::TRANSFER_SYNTAX_UID).unwrap(),
                "1.2.840.10008.1.2.1",
                "{label}"
            );

            let path = tmp_path(&format!("meta-{label}"));
            std::fs::write(&path, &bytes).unwrap();
            let opened = DicomFile::open(&path).unwrap_or_else(|e| panic!("{label} open: {e}"));
            assert_eq!(opened.dataset.get_str(Tag::PATIENT_NAME).unwrap(), "AB");
            let meta_only = read_file_meta(&path).unwrap();
            assert_eq!(
                meta_only.get_str(Tag::TRANSFER_SYNTAX_UID).unwrap(),
                "1.2.840.10008.1.2.1"
            );
            std::fs::remove_file(&path).ok();
        }
    }

    #[test]
    fn bare_dataset_t1_and_t2_probe_explicit_little_endian() {
        let second = explicit_elem(0x0010, 0x0010, b"PN", b"CD");
        for (label, first) in [
            ("T1", {
                let mut e = Vec::new();
                e.extend_from_slice(&0x0008u16.to_le_bytes());
                e.extend_from_slice(&0x1030u16.to_le_bytes());
                e.extend_from_slice(b"  "); // T1: StudyDescription dictionary VR LO
                e.extend_from_slice(&2u16.to_le_bytes());
                e.extend_from_slice(b"AB");
                e
            }),
            ("T2", {
                let mut e = Vec::new();
                e.extend_from_slice(&0x0008u16.to_le_bytes());
                e.extend_from_slice(&0x1030u16.to_le_bytes());
                e.extend_from_slice(&2u32.to_le_bytes()); // T2: implicit length
                e.extend_from_slice(b"AB");
                e
            }),
        ] {
            let mut bytes = first;
            bytes.extend_from_slice(&second);
            let file = DicomFile::from_bytes(&bytes, &ReadOptions::default())
                .unwrap_or_else(|e| panic!("{label}: {e}"));
            assert_eq!(
                file.dataset.transfer_syntax().uid(),
                crate::uids::EXPLICIT_VR_LITTLE_ENDIAN,
                "{label} probe selects explicit LE"
            );
            assert_eq!(file.dataset.get_str(Tag::STUDY_DESCRIPTION).unwrap(), "AB");
            assert_eq!(file.dataset.get_str(Tag::PATIENT_NAME).unwrap(), "CD");
        }
    }

    #[test]
    fn legacy_128_byte_preamble_without_dicm_is_detected_and_preserved() {
        let mut bytes = sample_with_name();
        let original_preamble = vec![0x5Au8; 128];
        bytes[..128].copy_from_slice(&original_preamble);
        // Drop the "DICM" magic so the meta group starts at offset 128.
        bytes.drain(128..132);

        let file = DicomFile::from_bytes(&bytes, &ReadOptions::default()).unwrap();
        assert_eq!(file.format, FileFormat::Dicom3NoPreamble);
        assert_eq!(file.dataset.get_str(Tag::PATIENT_NAME).unwrap(), "Doe^John");
        let rewritten = file.to_bytes(&WriteOptions::default()).unwrap();
        assert_eq!(&rewritten[..128], original_preamble.as_slice());
        assert_eq!(&rewritten[128..132], b"DICM");

        let path = tmp_path("legacy-preamble");
        std::fs::write(&path, &bytes).unwrap();
        let opened = DicomFile::open(&path).unwrap();
        assert_eq!(
            opened.dataset.get_str(Tag::PATIENT_NAME).unwrap(),
            "Doe^John"
        );
        assert_eq!(
            read_file_meta(&path)
                .unwrap()
                .get_str(Tag::TRANSFER_SYNTAX_UID)
                .unwrap(),
            "1.2.840.10008.1.2.1"
        );
        std::fs::remove_file(&path).ok();

        // A legacy preamble followed directly by a bare dataset (no meta).
        let mut bare = explicit_elem(0x0008, 0x0016, b"UI", b"1.2.34");
        bare.extend_from_slice(&explicit_elem(0x0008, 0x0018, b"UI", b"1.2.45"));
        bare.extend_from_slice(&explicit_elem(0x0010, 0x0010, b"PN", b"XY"));
        let mut legacy_bare = vec![0x33u8; 128];
        legacy_bare.extend_from_slice(&bare);
        let file = DicomFile::from_bytes(&legacy_bare, &ReadOptions::default()).unwrap();
        assert_eq!(file.format, FileFormat::Dicom3NoFileMetaInfo);
        assert_eq!(file.dataset.get_str(Tag::PATIENT_NAME).unwrap(), "XY");
        let rewritten = file.to_bytes(&WriteOptions::default()).unwrap();
        assert_eq!(&rewritten[..128], &[0x33u8; 128]);
        std::fs::write(&path, &legacy_bare).unwrap();
        let opened = DicomFile::open(&path).unwrap();
        assert_eq!(opened.dataset.get_str(Tag::PATIENT_NAME).unwrap(), "XY");
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn acr_nema_recognition_code_is_classified_but_not_saveable() {
        let bytes = explicit_elem(0x0008, 0x0010, b"LO", b"ACR-NEMA 1.0");
        let file = DicomFile::from_bytes(&bytes, &ReadOptions::default()).unwrap();
        assert_eq!(file.format, FileFormat::AcrNema1);
        assert!(matches!(
            file.to_bytes(&WriteOptions::default()),
            Err(Error::File(FileError::FormatNotSaveable(_)))
        ));
    }
}
