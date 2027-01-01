# Changelog

## [Unreleased]

### Added

- `WriteOptions::vr_normalization` (`VrNormalization::Normalize` default,
  `VrNormalization::Preserve` legacy round-trip mode) rewrites a standard tag whose stored VR
  differs from its dictionary VR when the conversion is safe; unsafe conversions are typed errors.
  Multi-VR rows use dataset context (`PixelRepresentation` for `US`/`SS`,
  `BitsAllocated`/encapsulated syntax for `OB`/`OW`).
- `WriteOptions::wrong_length_binary` (`WrongLengthBinary::Reject` default,
  `WrongLengthBinary::WriteAsUn` raw-bytes-under-`UN` compatibility mode) enforces that
  fixed-width binary values are a whole multiple of their VR unit on both write and length paths.
- `ReadOptions::inherit_private_creator` (default `false`) lets a legacy file whose private creator
  is declared only at a parent level bind private tags inside nested Items. Item-local creators
  still override and never leak to parent or siblings.
- `ServerOptions::convert_wrong_length_to_un` and `ClientOptions::convert_wrong_length_to_un`
  (default `false`) thread the pydicom-compatible wrong-length conversion through every received
  dataset decode path.
- `ServerOptions::outbound_write_options` and `ClientOptions::outbound_write_options` (default
  `WriteOptions::default()`) select the core writer policy for every outbound or relayed dataset,
  including streamed C-STORE; dataset group lengths are still dropped on the wire. A legacy relay can
  opt into `VrNormalization::Preserve` / `WrongLengthBinary::WriteAsUn`.
- `message::encode_dataset_with_options` and `message::write_message_streamed_with_options` expose the
  same per-call writer options to callers outside the server builders.
- `radicom::model::padding` centralizes DICOM string padding rules (`trim_ae_title`, `trim_uid`,
  `trim_trailing_padding`, `trim_string_padding`) for the reader, writer, validation, JSON/XML and
  network layers.

### Changed

- Callers matching `Error::Reader(ReaderError::Other)` for an inflated size limit should now match
  `Error::Io` with `ErrorKind::FileTooLarge`. Deflate spill failures retain their I/O kind.
- New option fields: `ReadOptions::inherit_private_creator`, `WriteOptions::vr_normalization`,
  `WriteOptions::wrong_length_binary`, and `ServerOptions`/`ClientOptions::convert_wrong_length_to_un`.
  A struct literal that names every field must add them, or spread `..Default::default()`.
- Malformed query and retrieve Identifiers return `0xC000`. Resource failures return `0xA700` for
  C-FIND and `0xA701` for C-GET and C-MOVE. Non-storage spools are parsed without a full input copy,
  though decoded values still occupy memory.
- Default `ServerOptions::supported_transfer_syntaxes` now includes Explicit VR Big Endian and
  Deflated Explicit VR Little Endian in addition to the two little-endian uncompressed syntaxes,
  matching the transfer syntaxes fo-dicom supports by default.
- A non-conformant A-ASSOCIATE-AC that lists several transfer syntaxes on an accepted presentation
  context is tolerated: the client warns and selects the first listed syntax that was actually
  proposed. Zero syntaxes or a list with none proposed remain protocol errors.
- The reader trims legacy NUL padding on string VRs and SPACE/NUL padding on `UI`/`AE`, and accepts
  any string VR (`LO`, `SH`, `ST`, `LT`, `UT`, `UC`, `CS`) in a private creator slot. The default
  writer normalizes such a slot to `LO`.
- The file-meta scanner and bare-dataset probe apply the reader's T1/T2 rules; bare datasets are
  probed by the longest run of consistent element headers across the four candidate syntaxes. A
  legacy 128-byte preamble without `DICM` is detected at offset 128 and preserved on re-save.
- Odd-length encapsulated fragments keep their declared wire length for Basic Offset Table
  matching; frame extraction strips the exposed pad byte, and writing re-bases BOT entries to the
  padded item offsets.
- AE titles are trimmed of insignificant leading/trailing spaces and NULs across dataset values,
  PDU decode/encode, command sets, SCP called-AE comparison, hosting configuration and validation.
  PDU encoding now rejects an over-long or non-printable title instead of silently truncating it.
- AE is now handled as VM 1-n on validation and writing: every component is trimmed and checked
  (non-empty, not all-blank, 1..=16 printable ASCII, no backslash) while an entirely empty field stays
  empty. A non-empty multi-valued UI field rejects empty components. Byte-backed AE/UI values follow
  the same rules, and a write is refused before any bytes if one fails.
- Delimiter/charset resets are VR-aware: single-valued `LT`/`ST`/`UT` keep a literal backslash in the
  same charset segment, multi-valued VRs reset at `\`, and `PN` also resets at `^`/`=`. Private creator
  text is decoded with the active (or fallback) charset before interning.
- Render PAR ordering now matches the reference geometry (PAR scales display height before rotation and
  output scale) in both the fused and reference paths, and encapsulated multi-frame rendering preserves
  the requested source frame index and total frame count in `ImageInfo`.
- SR TABLE cells are validated (row/column numbers in range, `SelectorAttributeVR` CS and legal,
  matching non-empty selector value) and referenced frame/segment numbers are 1-based on read and
  validation.
- Legacy DICOMDIRs that stored a Key Object Selection Document under an `SR DOCUMENT` leaf still match
  when the same instance is restaged as `KEY OBJECT DOC` (matching SOP Class UID).
- A malformed request AE title no longer blocks encoding an A-ASSOCIATE-AC: reserved AC AE fields echo a
  valid title and otherwise write 16 spaces. Role-selection/extended-negotiation UIDs trim trailing
  space/NUL padding.
- Direct command encoding shares the dataset writer's AE/UI canonicalization and single-value rules.
  An incoming N-EVENT-REPORT on the SCU side is checked against the accepted presentation context and
  the peer's SCP role (including rejecting the Verification context).
- Anonymization validates retained/shifted stored DT with the single-value stored rule, so a DT range is
  not mistaken for a UTC offset.
- Writer measurement now caches materialized string encodings (normalized AE/UI, non-ASCII charset text)
  while pure-ASCII values stay borrowed zero-copy; string padding trimming reuses the decoded allocation,
  SR numeric reads parse one text buffer, validation avoids per-group/per-component vectors, the
  `inherit_private_creator` reader no longer clones its table per Item, and `BitReversedBuffer` caches
  its byte-reversed view.
- Native XML `<InlineBinary>` streams lazy buffers in 3-byte-aligned 12 KiB ranges instead of
  materializing the whole value; byte-backed text and numeric rendering avoid extra temporary strings.
- `send_c_store_batch` streams each non-transcoded queued instance through the bounded framer instead of
  materializing a whole-instance payload; encapsulated transcodes avoid an unused whole-dataset clone.

### Fixed

- Fixed-width binary VR values (`AT`, `US`, `SS`, `UL`, `SL`, `FL`, `FD`, `SV`, `UV`, `OD`, `OF`,
  `OL`, `OV`, `OW`) are no longer zero-padded into a different value on write.
- Standard tags with a wrong explicit VR are normalized to their dictionary VR on write instead of
  preserving a non-conformant VR; private tags are left alone.
- Embedded NULs in string values are rejected on write; UI surrounding spaces/NULs and AE
  leading/trailing spaces/NULs are normalized; UI content is validated as UID components; AE
  values over 16 bytes or with invalid characters are rejected. Byte-backed AE/UI values follow
  the same normalization.
- NUL-padded C-MOVE Move Destination and other command-set AE/UID fields decode cleanly, and a
  called AE with leading/trailing spaces or NUL padding is accepted by the SCP.
- File meta group T1/T2 VR fallbacks, bare-dataset T1/T2 probing, and legacy 128-byte preambles
  without `DICM` no longer fail with "bad meta VR" or "cannot determine the transfer syntax".
- Odd-length fragments combined with a non-empty Basic Offset Table no longer fail frame lookup
  with "offset table entry is not even"; the written BOT matches the padded fragment stream.
- Parsed Basic Offset Tables written against declared wire lengths are translated to the padded item
  starts used by frame extraction and by the writer; direct setters and mutations keep the padded
  coordinates and clear the declared-content sidecar.
- Preserve an empty Basic Offset Table when appending frames. Avoid caching every intermediate
  pixel buffer and reuse fragment offsets for multi-frame reads.
- Write native Pixel Data as OW when decompressing to Implicit VR Little Endian. Apply GE private
  byte order to native Pixel Data words. Respect Pixel Aspect Ratio when rendering regions.
- Use PRESENTATION for Basic Structured Display and WF PRESENTATION for waveform presentation
  states. Re-adding a matching legacy IMAGE entry preserves the existing record.
- JSON string mode preserves SV and UV integers. Reject blank explicit BulkDataURI values in JSON
  and internal VR markers in Native XML.
- The DICOM parser tracks Sequence/Item nesting on an explicit heap stack instead of recursing, so
  the depth cap uses constant call stack on every target (fixing debug-build stack overflows on
  platforms with tighter thread-stack limits) and a `max_depth` document fits a small thread stack.

## [0.6.0] - 2026-12-28

### Changed

- Workspace MSRV raised from Rust 1.89 to 1.100.1: the newest minor line that has shipped a point
  release (1.100.1 fixes the Iterator-inference regression of 1.100.0; 1.101.0 has no point release
  yet). Toolchains older than 1.100.1 can no longer build the workspace, which is why this is a
  minor release. Both CI `msrv` jobs pin 1.100.1; the `@stable` jobs still track the latest stable.
- Dependency updates: `quick-xml` 0.42 → 0.43 (direct); locked `async-trait` 0.1.95, `cc` 1.16.0,
  `flate2` 1.2.0, `js-sys` 0.3.108, `proc-macro2` 1.0.113, `pxfm` 0.2.4, `syn` 3.0.12,
  `thiserror` 2.0.27, `thiserror-impl` 2.0.27, `tokio` 1.55.1, `wasm-bindgen` 0.2.131,
  `wasm-bindgen-macro` 0.2.131, `wasm-bindgen-macro-support` 0.2.131, `wasm-bindgen-shared` 0.2.131,
  `zune-core` 0.5.6, `zune-jpeg` 0.5.19; added `adler32furious` 0.1.2 and `sirocco` 0.4.3 (via
  `flate2` 1.2.0). Every direct dependency is on its latest stable release.
- Removed the unused `radicom-image` entry from `[workspace.dependencies]` (no crate depends on it;
  Cargo 1.100 reports it as `unused_workspace_dependencies`). The crate remains a workspace member
  and inherits the workspace version.

## [0.5.2] - 2026-12-23

### Added

- `PhotometricInterpretation::from_dataset` reads and parses `(0028,0004)` from a dataset and returns
  `None` when the element is absent. Rendering, `DicomImage`, `PixelDataRef` and icon handling now
  share this lookup.

### Fixed

- Photometric Interpretation parsing now trims whitespace and NUL padding, and accepts the legacy
  `MONOCHROME` value as `MONOCHROME2`, matching fo-dicom. A non-conformant CS value such as
  `MONOCHROME2\0` previously fell through to `Other`, so `render_frame` rejected the file as an
  unsupported interpretation; the raw element value stays unchanged in the dataset. Grayscale
  inversion and icon handling now use the same parsed value, so a NUL-padded `MONOCHROME1` renders
  with the correct inverted polarity (#2).

## [0.5.1] - 2026-12-23

### Added

- `ReadOptions::convert_wrong_length_to_un` (default `false`), the pydicom
  `convert_wrong_length_to_UN` compatibility mode: a defined-length binary numeric or `AT` value
  (`AT`, `US`, `SS`, `UL`, `SL`, `FL`, `FD`, `SV`, `UV`, `OD`, `OF`, `OL`, `OV`) whose byte length
  is not a whole multiple of its VR unit is read as `UN` with its raw wire bytes preserved (no
  byte-order swap). DICOM JSON and Native XML emit it as `InlineBinary` and validation accepts it,
  instead of failing with a malformed-length error (#1).

### Changed

- `ReadOptions` gained `convert_wrong_length_to_un`: a literal that names every field must add it,
  or spread `..ReadOptions::default()`. The default stays strict; only reads that opt in convert.
- Dependency patch updates: `autocfg` 1.5.2, `cc` 1.15.0, `libc` 0.2.192, `mio` 1.2.6, `pem`
  4.0.1, `pxfm` 0.2.2, `rustls` 0.23.49, `socket2` 0.6.7, `tokio` 1.55.0, `tracing` 0.1.45,
  `tracing-attributes` 0.1.32, `tracing-core` 0.1.37, `uuid` 1.30.0, `zlib-rs` 0.6.10,
  `zune-core` 0.5.5, `zune-jpeg` 0.5.17 (`windows-link` 0.101.0 added). The TLS client/server
  builders now pass the workspace's `ring` provider explicitly (`builder_with_provider`), as
  `rustls` 0.23.49 deprecated the implicit-provider constructors; negotiated TLS behavior is
  unchanged.
- The changelog moved to `docs/changelog.md`.

## [0.5.0] - 2026-12-12

### Added

- Image pipeline under the `render` feature (design `docs/image-pipeline-design.md`):
  - metadata and the pull API: `ImageInfo`, `WindowSource`, `RenderedImage`,
    `DicomImage::{info, render_with_info}`;
  - typed input: `FrameFormat`, `FrameLayout`, `FrameReader` (`read_band`,
    `read_rect`), `Band`, `DecodedFrame`, `FrameView`, `DicomImage::decode_frame`;
  - push API: `ImageSink`, `ImageLayout`, `RowFormat`, `RawImageSink`,
    `render_frame_into`, `render_frame_view`;
  - streaming export: `PngSink` (per-row adaptive filter, IDAT chunks) and
    `BmpSink` (top-down), used by `RenderedImage::save` and `DicomImage::save`;
  - output regions: `PixelRect`, `DicomImage::render_region_into`,
    `ImageLayout::origin`;
  - 16-bit/float output: `RowFormat::{Gray16, Rgba16, F32}`, `RenderedImage16`,
    `DicomImage::render16` and 16-bit PNG;
  - sequences and control: `DicomImage::frames`, `render_sequence_into`,
    `ImageSink::{frame_begin, frame_end}`, `RenderControl`, `RenderProgress`;
  - decoded-frame cache: `CachePolicy`, `DicomImage::{set_cache_policy,
    set_cache_budget, clear_cache}`;
  - geometry: rotation, flips, pan and both scale stages are fused into the band
    loop, so a region reads only its own source rectangle.
- `radicom-image` crate: `image` 0.25 adapters (`to_rgba8`/`to_rgb8`/`to_gray8`,
  `from_*`, `render_*`, `RgbaSink`, `imageops` rotate/resize/crop and in-memory
  encoders). It depends on `radicom` and is not a core dependency.
- Experimental in-core modules (no separate feature, not a commitment):
  `radicom::graphics` (GSPS/annotation rasterizer), `render::tiled` (WSI tile
  composition), `render::icc` (matrix/TRC, `mft1`/`mft2`, `kTRC` profiles) and
  `radicom::secondary_capture`.
- `Codec::decode_frame_to` and `StreamSink`: an opt-in codec streaming
  capability; `DecodedFrame` spools a streamed frame to a private temporary file
  and reads bands from it. No codec in this workspace implements it.
- `DicomImage::open_with_options` opens the image from a file with explicit `ReadOptions` (lazy
  windows, the in-memory threshold and the temp spill directory); `DicomImage::open` keeps the
  defaults.

### Changed

- `render()`/`render_with_info()` now run on the band engine (same bytes as
  before; the previous whole-frame photometric loops remain only as the
  `#[cfg(test)]` reference). `render()` still materializes a whole frame (4N) by
  contract; use a sink or `render_region_into` for large images.
- **BREAKING**: `Band` and `RectData` are `#[non_exhaustive]`. Their fields are read as before, but
  a struct literal can no longer be built outside the crate.
- The experimental `Tile`, `Polyline`, `Rectangle`, `Ellipse` and `Text` structs are
  `#[non_exhaustive]` as well; they are built through their `new` constructors.
- `RowFormat::Gray16` output requires a monochrome image: a colour render (RGB/YBR/palette source,
  colormap or overlay) is a typed error instead of one channel of BGRA.
- A region render sends the sink the source frame's `ImageInfo` and puts the region size and
  `origin` in `ImageLayout`, so `ImageInfo.width/height` are no longer overwritten with the region
  size.
- `set_cache_policy(CachePolicy::None)` and `set_cache_budget(0)` drop the frames cached so far, not
  just stop future caching.
- A streamed codec decode spools the frame to a private file in the OS temp directory and unlinks it
  as soon as the reading window owns the handle.
- TLS certificate and key loading uses `rustls-pki-types` PEM parsing: the unmaintained
  `rustls-pemfile` dependency is gone, and PKCS#8, PKCS#1 and SEC1 private keys are accepted.
- Dependency patch updates: `chrono` 0.4.46, `serde` 1.0.230, `cc` 1.14, `moxcms` 0.8.2,
  `pxfm` 0.2.1, `schannel` 0.1.31, `find-msvc-tools` 0.1.18. `chrono` is unmaintained upstream
  (RUSTSEC-2026-0543, no fixed version); it is confined to DICOM date/time parsing and the
  anonymizer date shift, and migrating to `time` is follow-up work.

### Fixed

- MSB-first multi-frame single-bit frames (Multi-frame Single Bit Secondary Capture) render
  correctly, including a frame that starts mid-byte.
- 4:2:2 and 4:2:0 regions whose source rectangle is not even-aligned render through the fused band
  loop, which widens the source rectangle, instead of failing the direct rectangle read.
- A sink error aborts the render before `end` is called; the remaining rows are not rendered.

## [0.4.3] - 2026-12-10

### Added

- `ReadOptions::deflated_memory_limit` (128 MiB by default) bounds how much of a deflated body is
  inflated in memory, and `ReadOptions::temp_dir` places the spill. `u64::MAX` as the limit keeps
  every body in memory, bounded only by `max_inflated_bytes`.
- `DicomFile::open_dataset_body` parses a bare data-set body (a received C-STORE body, PS3.7 §9.3)
  with the configured large-value policy, and `open_dataset_body_from` does the same from a handle
  the caller already opened, so a spool path is opened exactly once.
- `DicomFile::with_backing` attaches the temp file that backs a dataset's lazy value windows, and
  `TempFileSpill::path` reports where a spill lives.

### Changed

- A deflated body that inflates past `deflated_memory_limit` is completed in a temp file and parsed
  through the same lazy value windows an uncompressed file gets: a 1 GiB deflated instance opens in
  about 6 MB of resident memory instead of about 1 GiB, and only the frames actually touched are
  read back. The compressed size is a lower bound on the inflated one, so a body already past the
  limit goes straight to the file.
- A received deflated instance takes the same route: the wire spool stays attached for a verbatim
  `save_received`, the decoded body spills, and both temp files follow `SpoolConfig::dir` and are
  deleted with the instance.
- The spill is written through a 1 MiB buffer, so it costs about a thousand write syscalls per GiB
  instead of about sixty-five thousand.
- `StoreSink::SpoolToTemp` no longer writes a temp file for a body that arrived in memory: it parses
  that body where it is, exactly like `StoreSink::Memory`. `SpoolToDir` is the only sink that writes
  a file of its own, and it keeps it, so no received byte reaches the OS temp directory unless the
  spool directory is unset.
- An encapsulated-to-encapsulated transcode decodes and encodes one frame at a time, so the native
  intermediate stays at a single frame instead of the whole image (about 1 GB for a 496-frame 1024²
  dataset). Stream codecs, unknown syntaxes, a single frame and embedded overlays keep the two-pass
  path.
- A non-seekable source past `stream_spool_threshold` spools into `ReadOptions::temp_dir` rather
  than always into the OS temp directory.
- `ReadOptions` gained `deflated_memory_limit` and `temp_dir`: a literal that names every field must
  add them, or spread `..ReadOptions::default()`.

### Fixed

- A spool written by `StoreSink::SpoolToDir` was parsed by re-opening its path after it had been
  written through a `create_new` handle, which could follow a file swapped into the directory
  (CORE-17). It is now parsed from the handle that wrote it, and the shared temp-file helper opens
  read+write so a caller can read back what it wrote.

## [0.4.2] - 2026-12-08

### Added

- `radicom::render::nearest_bgra32` exposes the nearest-neighbour kernel shared with the print
  `REPLICATE` path, and `radicom::io::reader::MAX_SEQUENCE_DEPTH` publishes the depth bound every
  recursive dataset walk now shares.

### Changed

- A client caps a sent P-DATA at the peer's advertised Max-PDU (clamped to 256 KiB) instead of its
  own receive limit, so a peer that accepts larger PDUs receives them.
- Print optical density uses one rounded conversion: an empty-image density of OD 1.0 renders as
  128 (was 127), and the density window maps identically, so `PrintDensity::background` and the
  film box's density window cannot disagree.
- `BitDepth` moved to `radicom::pixel::bit_depth` so the icon path can share the normalisation rule
  without the `render` feature; `render` re-exports it, so `radicom::render::BitDepth` and
  `radicom::render::bit_depth::BitDepth` keep resolving.
- Icon extraction normalises through `BitDepth::normalize` instead of a local copy, the DICOMDIR
  scanner parses element headers through `element_span`, the render and print paths share one
  nearest-neighbour kernel, and the charset and writer paths drop per-value allocations.

### Removed

- **BREAKING**: the `anonymize` Cargo feature is gone. It has been an empty no-op
  (`anonymize = []`) since regex rules moved to their own `regex-rules` feature, so it never
  gated anything: `radicom::anonymizer` is compiled unconditionally and needs no feature. A
  dependency that still lists it must drop it — `radicom = { features = ["render", "anonymize"] }`
  becomes `radicom = { features = ["render"] }`. The feature removal itself drops no API; only the
  feature name.
- **BREAKING**: `radicom::render::reverse_bits` and the `render::pixel_converter` module are gone;
  the helper had no callers, and the module only mirrored a C# static class.
- **BREAKING**: `BitDepth::next_power_of_two` is gone; it had no callers.

### Fixed

- DICOM JSON refuses values the model cannot represent: a Person Name with more than three
  `=`-separated groups (PS3.5 §6.2.1), an element carrying the internal Implicit VR, and more
  than one value on a single-valued VR (LT/ST/UT/UR), instead of truncating, emitting an
  unreadable `vr`, or joining them.
- The Native DICOM Model exporter inlines a resolved BulkDataURI and reports a typed error for an
  unloaded one, instead of emitting an empty attribute and dropping the value.
- Presentation-context deduplication compares transfer syntaxes and role selections as multisets,
  so a duplicate role list can no longer make `[a, a]` match `[a, b]` and drop the second set.
- The anonymizer and SR validation bound their recursive walks by `MAX_SEQUENCE_DEPTH`, so a
  deeply nested dataset built through the API is a typed error instead of a stack overflow.

## [0.4.1] - 2026-12-08

### Added

- `radicom_network::LOG_TARGET` names the `tracing` target every event of the crate is emitted on,
  so a subscriber filters networking with `radicom::network=debug`; `logging::targets::MEDIA` joins
  the category constants, and `AnonOption::COUNT` replaces the hand-maintained option count.
- `Dataset::try_insert_sequence` and `try_insert_fragments` report an exhausted private group as an
  error instead of panicking, and `insert_sequence`/`insert_fragments` delegate to them.
- `Tag::is_group_length` replaces nine divergent `element() == 0` spellings.

### Changed

- An A-ASSOCIATE-AC carries a Transfer Syntax sub-item for every context, including a rejected one
  (PS3.8 Table 9-18); the receiver ignores its value.
- The asynchronous-operations window is consumed by a request only, never by a response.
- Every LUT Descriptor is parsed by one helper that owns the six-byte layout and the `0 ⇒ 65536`
  count, while signedness and the accepted depth stay with the three PS3.3 clauses; the
  presentation LUT keeps reading all three values as unsigned (C.11.4.1).
- The network crate emits its events on one target constant, `print_sop::uids` re-exports the
  generated UID constants instead of duplicating them, and the AE-title rule lives in one place.
  `element::encoded` documents that it must not be used for string VRs on write.
- The generated UID constants carry their name and UID value in rustdoc, and `radicom` and
  `radicom-network` publish all-feature docs, so `radicom::render` and the `tls`/`otel` network
  items are no longer missing from docs.rs.
- Every public item carries a doc comment and `missing_docs` is denied in all four crates (the
  generated tables keep one explicit `allow`), so an undocumented public item fails the build.
  Rustdoc is now self-contained: comments and docs no longer cite this repository's design documents
  or their section numbers, which a docs.rs reader cannot open and a renumbering would silently
  break.
- The workspace declares the SPDX `license = "MIT"` (crates.io reported a non-standard license when
  only `license-file` was set) and every crate carries `keywords` and `categories`. The package gate
  now proves a declared license and a shipped `README.md` instead of a `LICENSE` file, which a
  workspace member's `.crate` cannot contain.
- Updated the locked dependencies `android_system_properties` to 0.1.7, `cc` to 1.13.0,
  `find-msvc-tools` to 0.1.17, `getrandom` to 0.4.4, `memchr` to 2.8.4, `pin-project-lite` to
  0.2.19, `rcgen` to 0.14.12, `rustls` to 0.23.48, `r-efi` to 7.2.0 and `serde_json` to 1.0.157.
  Every direct dependency is on its latest stable release; the workspace still supports Rust 1.89.
  rustls 0.23.48 deprecates `crypto::ring::default_provider` (its default key exchange carries no
  post-quantum group); the one call site reads only the signature algorithms and documents the
  deprecation.

### Fixed

- A C-STORE whose dataset declares a SOP Instance UID other than the command's is refused (PS3.4
  F.1) instead of storing an instance under the wrong UID.
- An image with no geometry reports the missing geometry instead of losing the frame, a print
  layout with no cells is rejected, a generated icon masks the High Bit in the same pass that
  samples, and a poisoned Status-description lock no longer aborts the process.
- A peer-driven batch loop reports a protocol error instead of panicking; `io::file` and `io::reader`
  share one meta-element walk and one tag construction path, so scan and split cannot disagree.
- `dump` streams its output and truncates by characters, and DICOM JSON rejects an attribute that
  carries more than one `InlineBinary`.

## [0.4.0] - 2026-11-30

### Changed

- Reduced allocations and copying on the processing hot paths: DICOM JSON output streams into the destination
  buffer and base64-encodes `InlineBinary` in chunks instead of building an intermediate `serde_json::Value`;
  dataset read/write and endian-swapped range reads reuse borrowed buffers and a shared scratch buffer;
  DICOMDIR lookups and record stitching use indexes instead of linear scans; the anonymizer profile indexes
  literal tags; pixel transcoding and frame rendering clone only the needed items, and an encapsulated
  multi-frame dataset decodes just the requested frame while keeping its per-frame functional group; DIMSE
  P-DATA framing writes the header in place and the transport coalesces ready spool fragments.
- The writer measures every value once per write and sums a kept group length from that measurement, so a
  nested sequence no longer re-measures its subtree once per level. A duplicate tag pair is rejected before
  any byte reaches the target, and the YBR full and studio ranges share one table kernel that now also covers
  4:2:0. Regex rules compile once, private creators are interned, the CRC32 is table-driven, and a bilinear
  rescale builds its column map once per call.
- `DicomImage` resolves geometry, LUTs and overlays at construction and decodes the requested frame on the
  first render, caching that frame; the cache lock no longer covers the render itself, and overlays are
  composited for the requested frame. An image that is only inspected pays no decode.
- A C-STORE batch encodes and writes each instance as soon as the asynchronous-operations window has room,
  holding one instance instead of one window's worth, and the spool sink moves the received file into the
  store directory instead of copying it, so a crash cannot leave a truncated instance behind.
- DICOM JSON with keyword keys writes the map in output key order, so bulk-data callbacks and the first error
  follow the emitted order instead of DICOM tag order.
- Updated the locked transitive dependencies `cc` to 1.12.0, `crc32fast` to 1.5.6,
  `find-msvc-tools` to 0.1.16, and `pin-project-lite` to 0.2.18. All direct dependencies
  are on their latest stable releases. The workspace still supports Rust 1.89.

### Fixed

- Anonymization maps each component of a multi-valued UI (`0008,0058` and friends) through the shared table:
  the list keeps its VM and a UID keeps one replacement wherever it appears.
- The writer refuses a data-set-level `FFFE` item (PS3.5 §7.5 gives those tags no data-set encoding) and
  refuses non-ASCII AE/CS/UI/UR values, which stay in the Default Character Repertoire whatever
  `(0008,0005)` declares (§6.1.2.3, Table 6.2-1); UR also rejects a backslash and accepts only trailing-space
  padding.
- A private-keyed rule records the original value it overwrote, including the private creator slot, so the
  Modified Attributes Sequence no longer loses those entries.
- ISO 2022 IR 13 is designated with `ESC ) I` (katakana as G1), and the decoder shifts a 7-bit run to
  half-width katakana only when the run is pure 7-bit, so an 8-bit double-byte trail is no longer mangled.
- Value decoding strips at most one pad character, so a stored value that ends in a space keeps it.
- A YBR frame with `SamplesPerPixel != 3` is rejected instead of being decoded at a wrong sample stride.
- A response without Status `(0000,0900)` fails that request with a typed error and leaves the association
  usable (PS3.7 Table 9.3-4, Annex C); C-FIND, C-GET, C-MOVE, C-ECHO, C-STORE and the N-services all report
  it instead of inventing a Processing Failure status.

## [0.3.1] - 2026-11-19

### Fixed

- DIMSE command sets downgrade non-ASCII Error Comment text to `?` before applying the 64-byte LO limit
  (PS3.7 §6.3: a command set uses the default repertoire and cannot declare `(0008,0005)`). A localized
  provider error no longer makes the response unencodable: a repeated C-STORE returns its failure status
  (for example `0xA700`) instead of ending the association with A-ABORT, and a failed C-GET reverse
  C-STORE still produces the terminal response with the failed sub-operation counted instead of
  `Protocol("command set could not be encoded")`.
- `encode_command` logs the writer's reason when a command set cannot be encoded instead of discarding it.

### Changed

- Updated the XML parser to `quick-xml` 0.42, `base64` to 0.23, and the test-only certificate generator to
  `rcgen` 0.14, and refreshed compatible transitive dependencies. No radicom item signatures changed.

## [0.3.0] - 2026-11-18

### Changed

- **Breaking:** `ContentItem::referenced_sop` and `ContentItem::waveform` take one `ReferencedSop` instead of
  a slice; PS3.3 C.18.3-C.18.5 allow exactly one Referenced SOP Sequence item.
- **Breaking:** the numeric element-read trait is `FromHostBytes` (`from_host`, `from_host_widened`); it reads
  the in-memory host-order value that `EndianBuffer` produces for either file byte order.
- `DicomDirectory::add_file*` rejects paths that are not conformant File IDs (PS3.10 §8.2/§8.5: 1-8
  characters of `A-Z`, `0-9`, `_`, 1-8 components) instead of writing them verbatim.
- Strict validation rejects ACR-NEMA date/time forms (bare `±HHMM` DT offsets, `HH:MM:SS` TM), DEL in text
  VRs, undefined Specific Character Set terms, and VM counts that violate the multiplicity step.
- Presentation LUT Descriptor follows PS3.3 C.11.4.1: bit depth 10-16, first mapped value 0, one sequence
  item, entries right-justified in 16-bit words (High Bit = Bits Stored - 1, PS3.5 §8.1.1).
- `BulkDataURI` is emitted only for the PS3.18 F.2.2 VRs; Native XML gains `xml:space="preserve"` and drops
  Group Length elements.
- **Breaking:** `ImageBox` no longer exposes Min/MaxDensity (PS3.3 Table C.13-5 gives the Image Box no density
  attributes) and the unused `Vr::max_value_length` is removed.
- **Breaking:** `DicomGenerator::store_as_dicom` always writes native Explicit VR Little Endian MONOCHROME2 and
  drops inherited colour/palette/ICC/lossy attributes; the film `Trim` border is drawn around each image.
- **Breaking:** `DicomDirectoryBuilder` skips unreadable files like the scanner (`ScanErrorPolicy::Skip`) instead
  of aborting the build; a file that parses but cannot be recorded is still an error.
- Saving keeps `(0002,0003)` in step with `(0008,0018)` and never invents a UID for a dataset that has none; a
  Media Storage Directory, which has no `(0008,0018)` of its own, keeps its meta instance UID.
- The File-set ID is validated as `CS` (16 characters, may be empty) and a record offset beyond the 32-bit `UL`
  range is an error rather than a truncation.
- Role Selection is merged into one item per SOP Class (PS3.7 §D.3.3.4); PDV reserved control bits are ignored
  (PS3.8 §E.2); a C-STORE without a Dataset and a C-FIND without an Identifier answer Processing Failure.
- `MagnificationType` `NONE` is nearest-neighbour like `REPLICATE` (it used to interpolate); an odd `Columns`
  for 4:2:2 YBR is rejected for both `YBR_FULL_422` and `YBR_PARTIAL_422`.
- The production-line coverage gate is **90%** (was 95%, `xtask coverage --min` raises it per run): a
  `#[cfg(windows)]`/`#[cfg(unix)]` line only executes on one platform, so a single Linux runner cannot
  reach a Windows measurement, and the suite itself still measures in the mid-90s on Windows.

### Added

- `ReadOptions::max_inflated_bytes` (default 1 GiB) caps deflate expansion of a dataset body.
- `ServerOptions::progress_timeout` (default 60 s, `None` disables) bounds the wait for the next PDU while a
  peer has a message in flight, so a stalled peer cannot hold the association and its client slot.
- `radicom_network::store::failure_response_for_command` builds the C-STORE failure response for a dataset
  that never became a request (the reverse C-STORE path has only the command).

### Fixed

- Multi-frame 1-bit pixel data is bit-continuous across frames (PS3.5 §8.1.1 Note 2) in both frame reads and
  `add_frame`; 4:2:2 frame size uses the standard formula without column rounding.
- Explicit-VR UN with undefined length is read as an Implicit VR LE item sequence (PS3.5 §6.2.2, CP-246).
- In-memory pixel, LUT, element, SR, command and print buffers are host byte order
  (`from_ne_bytes`/`to_ne_bytes`), so big-endian hosts no longer misread them; 8/16-bit LUT descriptor
  counts, first mapped values and entry ranges follow PS3.3 C.11.2.1.1/C.11.4.1.
- Reader tolerates a nonzero delimiter/fragment-item length; writer rejects a defined length that collides
  with the undefined-length marker.
- Anonymization sets PatientIdentityRemoved and DeidentificationMethod, replaces the identifying file-meta
  entries (source/sending/receiving AE titles, private information) and always syncs the file-meta SOP
  instance UID; DICOMDIR normalizes to Explicit VR Little Endian on load.
- DIMSE-N requests are accepted on any non-Verification presentation context (PS3.7 §10.1); PDV context IDs
  must be odd; Implementation Version Name is length-checked; the worklist return keys place
  ScheduledProcedureStepLocation inside its sequence; Film Size ID parses `8_5INX11IN` and `11INX17IN`.
- Reader: a defined-length value is bounded by its enclosing item, so a value or header cut by the item
  boundary ends that item at its declared end instead of desynchronising the following elements.
- Element access: a huge `get_at` index reports a range error instead of panicking, AT values use the native
  two-unit layout on either host, and integer values widened into f32/f64 are converted numerically.
- Writer: nested item group lengths are priced with the character set inherited from the parent.
- Anonymization: a `D`/`Z`/`U`/`C` action blanks an encapsulated fragment sequence entirely, and the no-op
  "none" option no longer claims de-identification or touches the file meta.
- Media: a Referenced File ID is split on `\` and `/` on every host, so a conformant `SUB\IMG001` is no
  longer rejected on Unix, where `\` is not a path separator.
- Rendering: the whole pixel padding range is cleared, 8-bit samples are spread across a 12-bit Presentation
  LUT domain, and a transcoded dataset drops stale extended offset tables.
- Networking: a protocol violation sends A-ABORT before the association is dropped, `AssociationReleased` is
  reported only after A-RELEASE-RP, and an unconfirmed release is logged instead of reported as success.
- DT time-zone offsets are written as conformant `&ZZXX` and parsed with the separator, so a typed `DtPoint`
  round-trips through `Dataset::validate()`; a value cut by a defined-length item boundary (a truncated
  long-form header) is clamped back to the item end.
- OF/OV/OL values read numerically, and a float or integer written to a FL/FD/OF/OD attribute is encoded as
  that binary VR instead of `IS`/`DS` text; `Dataset::try_get_str_ref` returns byte-backed string values.
- A C-STORE whose dataset cannot be decoded answers `0xC000` (Unable to process) and a resource/size
  shortfall answers `0xA700`, both distinct from `0x0110`; this holds for the reverse C-STORE of a C-GET,
  which answers the command even though the dataset never became a request, instead of dropping the
  association. An N-ACTION/N-EVENT-REPORT failure reply keeps the supplied Action/Event Type ID (PS3.7).
- `PixelData` counts frames correctly after `clear()`/`ensure_pixel_element`, which now create a fragment
  sequence for encapsulated data; an embedded overlay rejects a bit position inside the stored sample
  (including bit 0); `StructuredReport::validate` accepts an empty Type-2 Series Number.
- JSON and MPR read and write in-memory values in host byte order (the earlier host-order fix had missed those
  two modules).
- Presentation LUT entries are read right-justified (High Bit = Bits Stored - 1): 10-15-bit tables had been
  shifted down, crushing a 12-bit print LUT to an eighth of its P-Value range.
- Anonymization writes `PatientIdentityRemoved`/`DeidentificationMethod` only when the Basic Profile column
  ran; an options-only set (`AnonOptions::bit(..)` without the baseline) no longer declares an identity it did
  not remove.
- ISO 2022: a run whose first term is `ISO 2022 IR 87` and that designates a Latin alternate (`ESC - A`)
  decodes the alternate instead of handing it to the stateful JIS decoder, and half-width katakana includes
  GL 0x5F.
- The private-sequence VR probe skips an empty undefined-length item, so a private SQ whose first item is
  empty is no longer misread as implicit VR; the write-side length API rejects duplicate tags like the writer.
- `SetValue` on a private tag without a private-dictionary row stores the text as `LO` instead of skipping it,
  and an integer written to a `DS` attribute is stored as `DS`, not `IS`.
- A P-DATA receive limit no longer rejects a larger A-ASSOCIATE-AC/RQ (PS3.8 §9.3.2), and `progress_timeout`
  also bounds a half-received PDU frame.
- Printing: the letterbox inside a cell that holds an image keeps the border density (only an image box with
  no image takes the empty-image density); the histogram window refuses a range wider than its bin array
  instead of clipping it; palette LUT words are read in host byte order; overlay frame ranges and frame
  offsets cannot overflow.
- `StructuredReport::set_root` clears every value macro of the previous root, including the sequence-valued
  ones (`ConceptCodeSequence`, `ReferencedSOPSequence`, `GraphicData`, temporal-coordinate lists).
- Media: the DICOMDIR record scan follows the source's byte order, so a non-conformant big-endian directory
  keeps its hierarchy instead of collapsing every record into a root; reading is iterative, so a crafted
  chain of tens of thousands of nested records cannot overflow the thread stack; the flattened-hierarchy
  warning is emitted only when the directory actually stores links.
- Networking: an N-EVENT-REPORT the SCP pushed after the last response is answered by `release()` (it drains
  what already arrived and answers a report still in flight before the A-RELEASE-RP), so a client that goes
  idle after its last request no longer fails its release with "expected A-RELEASE-RP".
- A dataset without file meta is probed with two element headers, so a big-endian dataset whose first value
  reads the same under both byte orders is no longer misread as little endian.
- Strict validation rejects a DA/TM/DT range that ends before it begins, and accepts a DT range whose right
  component carries a bare `±HHMM` offset (its sign had been counted as a second separator).
- A float written with an explicit integer VR (`US`/`SS`/`UL`/`SL`/`UV`/`SV`/`AT`) is converted to that
  integer instead of being stored as text under it (which is unencodable and tripped a debug assertion);
  an explicit `SQ` yields an empty item.
- `CopyValue` resolves a dictionary-style private source tag (`(gggg,00ee)` plus its creator) to the block
  the dataset assigned, instead of finding nothing.
- `FileWindow::copy_to` sizes its chunk in 64 bits, so a large rewindable window no longer stalls on a host
  where `usize` is 32 bits.

## [0.2.0] - 2026-11-09

### Changed

- **Breaking:** `CommonExtended` requires `sop_class_uid`; `common_extended` on `ClientOptions` and
  `UserInformation` is now `Vec<CommonExtended>` instead of `Option<CommonExtended>`. See the README's
  migration section for updated initializers.
- The default receive spool limit is 4 GiB with a 1 MiB memory threshold. Incoming storage values retain
  their spool ownership; receive and deflate limits apply to memory and file paths.
- Message ID zero requests automatic allocation in high-level send APIs; the wire codec preserves it.
- Codec traits and the transcoder interface are unchanged. Companion codecs must depend on `radicom 0.2`
  to share this release's registry; `radicom-codecs 0.1.2` targets the `0.1` core.
- The DICOM **Implementation Version Name** now derives from the workspace version — `RADICOM 0.2.0` instead of
  the fixed `RADICOM_0_1` — in both file meta (0002,0013) and association user information, so a release bump
  updates the peer-visible identity automatically. A compile-time check rejects a name longer than the 16-byte
  SH limit.

### Added

- Concrete DIMSE request objects convert into `DicomRequest` for heterogeneous `DicomClient::send_requests`
  collections with response callbacks, bounded asynchronous windows and active-request cancellation.
- `with_reverse_store_classes` and `send_c_get_registered` declare C-GET storage classes once per client.

### Fixed

- DICOM UL item lengths, common and extended negotiation layouts, default roles, optional response UIDs,
  terminal retrieve counters, N-service Type IDs and Requested/Affected UID fields follow the standard.
- Request ID reservation prevents collisions across allocation, batches and abandoned request futures;
  cancellation state is reset when a later request reuses an ID.
- `Association::send_n_service` rejects C-service and response command fields before sending.
- A rejected C-STORE batch response releases its reserved Message ID after context or UID validation
  fails; wire-peer regressions cover malformed responses and interrupted operations across SCU services.
- Text VR multiplicity, character decoding, date/time validation, pixel and rendering edge cases, and safe
  serialization have additional conformance checks and regression coverage.
- README examples document current mixed requests, C-GET handling, cancellation and migration APIs.
- Tag releases enforce the 95% production-line coverage gate before publishing.
- Concurrent filesystem tests use distinct temporary directories to avoid deleting each other's fixtures.
- The large mixed-transfer test checks both terminal responses and the reverse store, with a deadlock
  watchdog separate from its two-second request inactivity timeout.
- Production coverage excludes explicitly gated external test modules as well as inline tests.

## [0.1.2] - 2026-11-05

### Changed

- `Transcoder::with_strict_dicom_vr(bool)` now selects only the encapsulated Pixel Data **write**
  mode, matching go-dicom's `WithStrictDICOMVR`: `true` is `Standard` (`OB`), `false` is `Compatible`
  (legacy fo-dicom 5.x `OW`). Reading stays at `with_pixel_data_read_mode` (tolerant by default), so
  asking for strict output no longer makes legacy `OW` inputs unreadable.

### Added

- `Dataset::clone_with_syntax_and_vr_mode` and `DicomFile::clone_with_syntax_and_vr_mode` expose the
  write VR mode (go-dicom `WithPixelDataWriteMode`), so callers can emit fo-dicom 5.x-compatible `OW`
  headers through the convenience API instead of building a `Transcoder` by hand.

## [0.1.1] - 2026-11-05

### Changed

- **Encapsulated Pixel Data now defaults to VR `OB`** for every Bits Allocated value, as PS3.5 §8.2
  requires. `PixelData::add_frame` previously chose `OW` for 16-bit samples, which matched the
  non-conformant output of fo-dicom 5.x. Codecs no longer rewrite the VR after appending frames.
- `PixelDataVrMode` and `PixelData::create_new_with_vr_mode` make the policy explicit:
  `Standard` (the default) always writes `OB`; `Compatible` keeps the legacy `OW` fragments for files
  that must stay byte-identical to fo-dicom 5.16.7 and earlier. `PixelData::create_new` is unchanged
  and means `Standard`.
- `Transcoder` reads tolerantly by default (`Compatible`: a non-conformant VR is warned about, never
  refused) and can validate strictly with `with_pixel_data_read_mode(PixelDataVrMode::Standard)` or
  `with_strict_dicom_vr(true)`. Its write mode defaults to `Standard`;
  `with_pixel_data_write_mode(PixelDataVrMode::Compatible)` writes the legacy `OW` fragments.
- Reading is unchanged: `OB` and `OW` fragment sequences both parse, and `PixelData::from_dataset`
  keeps the stored VR, so an `OW` file round-trips as `OW`.
