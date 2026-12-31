# radicom

A pure Rust implementation of the DICOM (Digital Imaging and Communications in Medicine) standard, ported from the [fo-dicom](https://github.com/fo-dicom/fo-dicom) C# library.

[![Crates.io](https://img.shields.io/crates/v/radicom.svg)](https://crates.io/crates/radicom)
[![Docs.rs](https://docs.rs/radicom/badge.svg)](https://docs.rs/radicom)
[![CI](https://github.com/cocosip/radicom/actions/workflows/ci.yml/badge.svg)](https://github.com/cocosip/radicom/actions/workflows/ci.yml)
[![License](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

radicom covers the DICOM data model, file I/O, network communication (DIMSE), serialization, media files, structured reports, printing data models, anonymization, pixel data access, and the codec **interfaces** plus transcoder.

Compressed transfer syntaxes are supported through the companion **[radicom-codecs](https://github.com/cocosip/radicom-codecs)** crate: twelve codecs (RLE Lossless, JPEG, JPEG-LS, JPEG 2000, HTJ2K) registered with one `radicom_codecs::install()` call. That split mirrors the relationship between `FO-DICOM.Core` and `FO-DICOM.Codecs`.

## Workspace Layout

| Crate | Contents |
|---|---|
| **`radicom`** | Core library: data model, file I/O, pixel data, rendering, printing, media (DICOMDIR), SR, anonymization, XML/JSON helpers, codec interfaces |
| **`radicom-network`** | Async (tokio) DICOM networking: PDU codec, association negotiation, DIMSE C-/N-services, SCU client, SCP server, TLS |
| **`radicom-json`** | DICOM JSON Model (PS3.18) and Native XML serialization |
| **`radicom-image`** | `image` crate adapters for rendered BGRA and 16-bit output |
| **`radicom-dict`** | Generated UID constants and public/private dictionary tables (no DICOM tags: those are inherent constants on `radicom`'s `Tag`) |

The codec implementations are a separate companion workspace, not a member of this one: see
[Image Codecs](#image-codecs).

## Features

### Core Capabilities

- **DICOM File I/O** — Part 10 file parsing and writing: explicit/implicit VR, both endiannesses, sequences, fragments, large-value streaming (`ReadLargeOnDemand` / `SkipLargeTags` / `ReadAll`), deflate
- **Transfer Syntax Support** — Explicit/Implicit VR, Big/Little Endian, plus a registry for application-defined syntaxes
- **Character Encoding** — Multi-byte and ISO 2022 escape-sequence handling (UTF-8, Latin, Chinese, Japanese, Korean, Greek, Arabic, Hebrew, Cyrillic, Thai)
- **Fragment Sequences** — Read and write encapsulated pixel data with offset tables; encapsulated output is `OB` by default (`PixelDataVrMode::Compatible` reproduces fo-dicom 5.x's legacy `OW`); compressed syntaxes are supplied by `radicom-codecs`
- **Dataset Operations** — Rich typed access (`get` / `try_get` / `get_or` / `get_str`), masked-tag matching, walkers, copy
- **DICOMDIR Media** — Create, read, stitch and save media directories, with optional generated icons
- **File Scanning** — Cancellable metadata-only directory scanning with progress and file events
- **JSON / XML Serialization** — DICOM JSON Model (PS3.18) and Native XML export
- **Anonymization** — PS3.15 de-identification profiles (basic + configurable), date shifting, UID remapping, recursive sequence handling
- **Structured Reports** — Typed content items, hierarchical structure, code items, measured values, referenced SOP instances
- **Pixel Data & Rendering** — Frame access, photometric conversion, Modality/VOI/Palette LUTs, windowing, overlays, rendering pipeline, geometry/localizers, MPR, PNG/BMP output
- **DICOM Printing** — Film Session / Film Box / Image Box / Presentation LUT data models and basic print workflow
- **DICOM Networking** — DIMSE C-ECHO/STORE/FIND/MOVE/GET and N-EVENT-REPORT/GET/SET/ACTION/CREATE/DELETE; SCU client, SCP server framework, TLS, asynchronous operations, role selection, extended negotiation, user identity
- **Network Observability** — Vendor-neutral structured events and metrics hooks with metadata-only records

### Image Codecs

`radicom` ships the codec **contract** only — `Codec`, `CodecRegistry`, `CodecParams` and the
`Transcoder` — as a frozen boundary (see [docs/architecture.md](docs/architecture.md) §9.1).
The implementations live in the companion crate
[`radicom-codecs`](https://github.com/cocosip/radicom-codecs)
([crates.io](https://crates.io/crates/radicom-codecs)): RLE Lossless, JPEG (Process 1, Process 2/4,
Lossless 14, Lossless 14 SV1), JPEG-LS Lossless/Near-Lossless, JPEG 2000 Lossless/Lossy and HTJ2K
Lossless/Lossless RPCL/Lossy — twelve transfer syntaxes in total.

```rust,ignore
// Registers every codec in the process-wide registry, once at startup.
radicom_codecs::install();
```

Without that call only uncompressed-to-uncompressed transcoding works; a compressed source or
target fails with `CodecError::NotRegistered`.

## Support Matrix

| Area | Capability | Status | Where |
|---|---|---|---|
| Data model | Tags, VRs, UIDs, VM, dictionaries, private creator block, masked tags, walkers, copy/compare | ✅ | `radicom::model` |
| File I/O | Part 10 read/write, explicit/implicit VR, little/big endian, sequences, fragments, deflate | ✅ | `radicom::io` |
| Large values | `ReadLargeOnDemand` file windows, `SkipLargeTags`, `ReadAll`, chunked writer | ✅ | `radicom::io`, `model::buffer` |
| Character sets | ISO 2022, UTF-8, Latin/CJK/Greek/Arabic/Hebrew/Cyrillic/Thai | ✅ | `radicom::encoding` |
| Validation | Per-VR validators, VM checks, dataset-level and scoped switches | ✅ | `radicom::validation` |
| Pixel data | Frame access, photometric conversion, Modality/VOI/Palette LUTs, overlays, MPR geometry | ✅ | `radicom::pixel`, `radicom::render` |
| Rendering | Frame rendering, windowing, scaling, PNG/BMP output | ✅ (feature `render`) | `radicom::render` |
| Printing | Film Session / Film Box / Image Box / Presentation LUT and layout rendering | ✅ | `radicom::print` |
| Media | DICOMDIR read/stitch/write, icons, file scanner | ✅ | `radicom::media` |
| Structured Reports | Content tree, 15 ValueTypes / 7 relationships, code items, measured values, referenced SOPs | ✅ | `radicom::sr` |
| Anonymization | PS3.15 profiles, date shifting, UID remapping, recursive sequence handling, custom profiles | ✅ | `radicom::anonymizer` |
| JSON / XML | DICOM JSON Model (PS3.18), Native XML export | ✅ | `radicom-json` |
| Image interop | `image` crate types and 16-bit buffers | ✅ | `radicom-image` |
| DIMSE | C-ECHO/STORE/FIND/MOVE/GET, N-EVENT-REPORT/GET/SET/ACTION/CREATE/DELETE | ✅ | `radicom-network` |
| Network transports | tokio TCP, rustls TLS (PEM), max-PDU negotiation, role selection, user identity | ✅ (feature `tls`) | `radicom-network` |
| Observability | Structured tracing events and metrics hooks | ✅ | `radicom-network` |
| Image codecs | RLE Lossless, JPEG, JPEG-LS, JPEG 2000 and HTJ2K **implementations** | ✅ (12 transfer syntaxes) | companion crate [`radicom-codecs`](https://github.com/cocosip/radicom-codecs) |

Legend: ✅ implemented and tested. The codec **interfaces** (`Codec`, `CodecRegistry`, `CodecParams`, transcoder) are implemented in this workspace; the concrete codec implementations ship in `radicom-codecs`.


## Installation

```toml
[dependencies]
radicom = "0.6.0"
radicom-network = "0.6.0"   # only if you need DIMSE networking
radicom-json = "0.6.0"      # only if you need DICOM JSON / XML
radicom-image = "0.6.0"     # only if you need `image`-crate adapters
tokio = { version = "1", features = ["macros", "rt-multi-thread"] } # networking examples
```

`radicom-codecs` is a separate crate. Its published `0.4.x` line requires `radicom` `^0.4.0`, so a
`radicom` `0.6` build needs a codecs release that raises that requirement to `^0.6.0`; call
`radicom_codecs::install()` once at startup. Do not mix in a `radicom-codecs` `0.3.x` (it depends on
`radicom` 0.3) or any codecs line pinned below the core version: two core versions would be linked,
each with its own codec registry, and `install()` would register the codecs in the other one. See
[Image Codecs](#image-codecs).

Optional features of `radicom`:

| Feature | Enables |
|---|---|
| `render` | The image rendering pipeline (`radicom::render`) |

```toml
radicom = { version = "0.6.0", features = ["render"] }
```

Anonymization (`radicom::anonymizer`) is always compiled in and needs no feature.

Other workspace features:

| Crate | Feature | Enables |
|---|---|---|
| `radicom` | `render` | Rendering pipeline, image output helpers |
| `radicom` | `regex-rules` | Regex variants of match/transform rules (brings `regex`) |
| `radicom-network` | `tls` | rustls TLS transport (PEM certificates/keys) |
| `radicom-network` | `otel` | OpenTelemetry-style `tracing` metric convention helpers |

## Building from Source

Requires Rust **1.100.1+** (workspace MSRV):

```bash
git clone https://github.com/cocosip/radicom
cd radicom
cargo build --workspace --all-features
cargo test --workspace --all-features
```

## Logging

All library logging goes through the Rust [`tracing`](https://docs.rs/tracing) facade. The library does **not** install a global subscriber, so the application chooses the backend:

For the console example, add `tracing-subscriber` with its `env-filter` feature:

```toml
tracing-subscriber = { version = "0.3", features = ["env-filter"] }
```

```rust
// Example: console logging in a binary crate.
tracing_subscriber::fmt()
    .with_env_filter("radicom::io=debug,radicom::network=info")
    .init();
```

`radicom` uses category targets (`radicom::io`, `radicom::network`, `radicom::codec`, `radicom::encoding`, `radicom::print`); any `tracing` subscriber or layer works, including `tracing-appender`, `tracing-opentelemetry` and `console-subscriber`. For applications built on `log`/`log4rs`, bridge via `tracing-log` rather than adding a second logging path inside the library.

## Quick Start

### Reading a DICOM File

```rust
use radicom::io::file::DicomFile;
use radicom::Tag;

fn main() -> Result<(), radicom::Error> {
    let file = DicomFile::open("example.dcm")?;
    let ds = &file.dataset;

    if let Some(name) = ds.try_get_str(Tag::PATIENT_NAME) {
        println!("Patient Name: {name}");
    }
    if let Some(id) = ds.try_get_str(Tag::PATIENT_ID) {
        println!("Patient ID: {id}");
    }
    if let Some(rows) = ds.try_get::<u16>(Tag::ROWS) {
        println!("Rows: {rows}");
    }
    println!("Total elements: {}", ds.len());
    Ok(())
}
```

> **Use the generated constants.** Every DICOM tag has a constant named after its
> PS3.6 keyword (`Tag::PATIENT_NAME`, `Tag::ROWS`, `Tag::SOP_CLASS_UID`, ...), and
> UIDs and transfer syntaxes have constants too (`uids::CT_IMAGE_STORAGE`,
> `syntaxes::EXPLICIT_VR_LITTLE_ENDIAN`). There is no reason to write `Tag::new(0x0010, 0x0010)`
> or a UID string by hand.

### Reading with Options

Control how large values (pixel data, big binary elements) are handled:

```rust
use radicom::io::file::{DicomFile, FileReadOption, ReadOptions};
use radicom::Tag;

// Skip large values entirely — metadata-only parsing.
let options = ReadOptions {
    read: FileReadOption::SkipLargeTags,
    large_object_size: 128 * 1024, // 128 KiB threshold
    ..Default::default()
};
let file = DicomFile::open_with_options("large_image.dcm", &options)?;
assert!(file.dataset.item(&Tag::PIXEL_DATA).is_none());
```

`FileReadOption` variants: `ReadLargeOnDemand` (default; leaves large values as lazy file windows), `SkipLargeTags`, `ReadAll`.

Set `convert_wrong_length_to_un: true` to keep malformed binary numeric/AT values readable (pydicom's
`convert_wrong_length_to_UN`): a value whose byte length is not a whole multiple of its VR unit is read
as `UN` with its bytes unchanged, so it exports as `InlineBinary` in DICOM JSON/XML instead of failing
the malformed-length check. This covers `AT`, `US`, `SS`, `UL`, `SL`, `FL`, `FD`, `SV`, `UV`, `OD`,
`OF`, `OL` and `OV`; it is off by default.

For legacy datasets with missing private creator slots, `dataset.validate_values()?` checks
values and multiplicities recursively. Use `dataset.validate()?` to check the reservations too.
A sequence item never borrows a private creator from its parent.

### Accessing Pixel Data

```rust
use radicom::io::file::DicomFile;
use radicom::pixel::PixelData;

fn main() -> Result<(), radicom::Error> {
    let mut file = DicomFile::open("image.dcm")?;
    let pixels = PixelData::from_dataset(&mut file.dataset)?;

    println!("{}x{} bits={} samples={} frames={}",
        pixels.width(), pixels.height(),
        pixels.bits_allocated()?, pixels.samples_per_pixel(), pixels.number_of_frames());

    let frame0 = pixels.get_frame(0)?;
    println!("frame 0: {} bytes", frame0.size());
    Ok(())
}
```

Native 1-bit pixels use DICOM LSB-first packing. For a **known MSB-first** legacy source,
call `file.normalize_msb_first_pixel_data()?` once before reading frames, rendering or saving.
This converts bytes lazily across frame boundaries. The SOP Class alone cannot identify
the original bit order. Applying the conversion twice reverses it.

### Transcoding and Pixel Data VR

`Transcoder` and the `clone_with_syntax` convenience APIs move pixel data between transfer syntaxes
through the codec registry. Uncompressed-to-uncompressed transcoding works standalone; compressed
sources or targets resolve their codecs after `radicom_codecs::install()` has registered the
companion crate's twelve codecs (see [Image Codecs](#image-codecs)).

```rust
use radicom::io::file::DicomFile;
use radicom::model::transfer_syntax::syntaxes;
use radicom::pixel::PixelDataVrMode;

fn main() -> Result<(), radicom::Error> {
    let file = DicomFile::open("ct_image.dcm")?;

    // Same pixels, Explicit VR Little Endian encoding.
    let uncompressed =
        file.clone_with_syntax(syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone(), None)?;

    // Encapsulated output is OB at every bit depth (PS3.5 §8.2). `Compatible`
    // writes the legacy OW fragments of fo-dicom 5.x for byte-identical files.
    let legacy = file.clone_with_syntax_and_vr_mode(
        syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone(),
        None,
        PixelDataVrMode::Compatible,
    )?;

    uncompressed.save("uncompressed.dcm")?;
    legacy.save("legacy_vr.dcm")?;
    Ok(())
}
```

Reading stays tolerant: an existing `OW` fragment sequence is kept and round-trips unchanged.
`Transcoder::with_pixel_data_read_mode(PixelDataVrMode::Standard)` opts into strict input validation,
while `Transcoder::with_strict_dicom_vr(bool)` is the go-dicom-style alias that changes only the
**write** mode (`true` = `Standard`, `false` = `Compatible`).

### Rendering to an Image

Requires the `render` feature. `RawImage` exposes `width()`, `height()`, `pixels()` (BGRA32 as `u32`) and
`as_bytes()`. Rendering goes through a band engine: the pull API returns a whole `RenderedImage`, while
`render_into`, `render_region_into` and `DicomImage::save` stream rows into a sink. A rotation, flip,
pan, scale, overlay or colour map is fused into the band loop, so neither the source frame nor the
output is materialized.

`DicomImage::open` uses the default `ReadOptions`; `DicomImage::open_with_options(path, &options)`
applies explicit ones (lazy windows, the in-memory threshold and the temp spill directory).

```rust
use radicom::io::file::DicomFile;
use radicom::render::{DicomImage, PixelRect, RawImage, RawImageSink};

fn main() -> Result<(), radicom::Error> {
    let file = DicomFile::open("ct_image.dcm")?;
    let mut image = DicomImage::from_dataset(&file.dataset)?;
    image.set_window(40.0, 400.0);       // explicit window; otherwise the dataset decides
    image.transform().rotate(90);        // tiled: a region reads only the source it maps to

    // Pull: whole frame in memory (4N), plus the window that was actually applied.
    let rendered = image.render_with_info()?;
    rendered.save("output.png")?;        // streaming PNG/BMP encoder
    radicom::secondary_capture::save(&rendered, "output.dcm")?; // Secondary Capture
    let high = image.render16(radicom::render::RowFormat::Gray16)?;
    high.save("output-16.png")?;         // 16-bit PNG

    // Push: peak memory is a band, not the frame; `.bmp` selects BMP, else PNG.
    image.save("streamed.png")?;

    // One tile in final output coordinates (after transform and scale).
    let mut tile = RawImage::new(256, 256, vec![0; 256 * 256 * 4]);
    image.render_region_into(
        PixelRect::new(0, 0, 256, 256),
        &mut RawImageSink::new(&mut tile),
    )?;
    Ok(())
}
```

For a one-off frame without a `DicomImage`, `render_frame(&dataset, frame)` remains available. The
pre-render metadata snapshot is `ImageInfo::from_dataset`; `DecodedFrame::decode` exposes raw band or
rectangle reads (`FrameReader::read_band` / `read_rect`) for custom preprocessing, and
`render_frame_view` renders a `FrameView` you have processed yourself (the rustdoc example shows the
whole flow). `RowTarget` + `RowSink` adapt rows to a GPU or platform backend when a full `ImageSink`
is more than a caller needs.

`RowFormat::Gray16` requires a monochrome image: a colour render (RGB/YBR/palette source, colormap
or overlay) returns a typed error instead of one channel. `RenderedImage::save` carries no layout and
scans the pixels to choose the PNG colour type, while `DicomImage::save` uses the colour the
streaming render already knows, so the two can choose differently for a grayscale image with a
colormap or overlay.

Encapsulated frames are decoded lazily. `DicomImage::set_cache_policy` selects `CachePolicy::None`,
`DecodedFrame` (default) or `AllFrames`, and `set_cache_budget` / `clear_cache` bound and reset it.

Series, cancellation and the `image`-crate bridge:

```rust
use radicom::render::{DicomImage, PngSink, RenderControl};
use radicom_image::{encode_with_format, from_rgba8, render_rgba8};

fn main() -> Result<(), radicom::Error> {
    let file = radicom::io::file::DicomFile::open("series.dcm")?;
    let image = DicomImage::from_dataset(&file.dataset)?;

    // Every frame, one at a time; a sequence sink sees frame_begin/frame_end.
    for frame in image.frames() {
        let rendered = frame?;
        let _ = (rendered.width(), rendered.height());
    }
    // image.render_sequence_into(0..image.number_of_frames(), &mut sink)?;

    // Long render: progress after every band, cancellation from another thread.
    let mut control = RenderControl::new();
    control.on_progress(|progress| {
        eprintln!("{}/{} rows", progress.rows_done, progress.rows_total);
    });
    let handle = control.clone();
    std::thread::spawn(move || handle.cancel());
    image.render_into_with_control(&mut PngSink::new(std::io::sink()), &control)?;

    // `radicom-image`: `image` crate types and in-memory encoders.
    let rgba = render_rgba8(&image)?;                          // or RgbaSink + render_into
    let png = encode_with_format(&from_rgba8(&rgba), image::ImageFormat::Png)?;
    let _ = png;
    Ok(())
}
```

Experimental modules ship inside the `render` build with no separate feature and are not an API
commitment (they may change in a minor release): `radicom::graphics::rasterize` draws
`GraphicObject`s (`Polyline`/`Rectangle`/`Ellipse`/`Text`, or from GSPS) onto a rendered
`RawImage`; `render::tiled::TiledImage` composes whole-slide tiles (`render_region(_into)` over the
total pixel matrix); `DicomImage::render_with_icc` applies the dataset's ICC input profile
(matrix/TRC, `mft1`/`mft2`, `kTRC`) instead of assuming sRGB; and `radicom::secondary_capture`
turns a `RenderedImage` into a Secondary Capture dataset (`to_dataset`, `save`).

### Writing a DICOM File

```rust
use radicom::io::file::DicomFile;
use radicom::io::writer::WriteOptions;
use radicom::model::dataset::Dataset;
use radicom::model::vr::Vr;
use radicom::{uids, Tag};

fn main() -> Result<(), radicom::Error> {
    let mut ds = Dataset::new();
    // The VR is inferred from the dictionary — no VR argument needed.
    ds.insert_value(Tag::SOP_CLASS_UID, uids::CT_IMAGE_STORAGE);
    ds.insert_value(Tag::SOP_INSTANCE_UID, "1.2.826.0.1.3680043.10.1142.1");
    ds.insert_value(Tag::PATIENT_NAME, "Doe^John");
    ds.insert_value(Tag::PATIENT_ID, "12345");
    ds.insert_value(Tag::MODALITY, "CT");
    ds.insert_value(Tag::ROWS, 128u16);
    ds.insert_value(Tag::COLUMNS, 128u16);

    let file = DicomFile::from_dataset(ds);
    file.save("generated.dcm")?;

    // or serialize to memory
    let bytes = file.to_bytes(&WriteOptions::default())?;
    println!("{} bytes", bytes.len());
    Ok(())
}
```

`insert_value` takes the VR from the dictionary, so `Tag::ROWS` becomes `US` and
`Tag::PATIENT_NAME` becomes `PN` automatically. Use `insert_str` only when you
need to force a VR explicitly:

```rust
use radicom::{Dataset, Tag, Vr};

let mut ds = Dataset::new();
ds.insert_str(Tag::PATIENT_ID, Vr::Lo, "12345");
```

`WriteOptions` controls sequence/item lengths, group-length emission, and the strict-output
compatibility policies:

```rust
use radicom::io::writer::{VrNormalization, WriteOptions, WrongLengthBinary};

let options = WriteOptions {
    explicit_length_sequences: true,      // defined instead of undefined length
    explicit_length_sequence_items: true,
    keep_group_lengths: false,            // recalculate rather than strip (GGGG,0000)
    vr_normalization: VrNormalization::Normalize, // rewrite standard tags to dictionary VR
    wrong_length_binary: WrongLengthBinary::Reject, // never zero-pad a bad binary length
    ..Default::default()
};
```

The defaults write standard-compliant output: fixed-width binary values whose byte length is not a
multiple of the VR unit are rejected, standard tags are normalized to their dictionary VR when the
conversion is safe, AE titles are trimmed to at most 16 printable ASCII bytes, UI/string padding is
normalized, and a private creator slot is written as `LO`. For legacy round-trips,
`VrNormalization::Preserve` keeps the source VR and `WrongLengthBinary::WriteAsUn` writes the raw
bytes under `UN` instead of rejecting them.

Saved files identify the implementation as `RADICOM <version>` in `(0002,0013) Implementation Version
Name`; the value is derived from the package version at build time, so a release bump renames it
automatically. Association user information advertises the same name.

### Character Encoding

Character sets are handled automatically from `(0008,0005) Specific Character Set`, including ISO 2022 escape sequences and multi-byte encodings. Values come back decoded as UTF-8:

```rust
use radicom::{io::file::DicomFile, Tag};

let file = DicomFile::open("chinese_patient.dcm")?;
let name = file.dataset.get_str(Tag::PATIENT_NAME)?;
println!("Patient Name: {name}");
```

To catch character loss before saving, call
`radicom::io::writer::DicomWriter::validate_text_encoding(&file.dataset)?`.
This checks in-memory strings in nested items using the same encoding rules as the writer.
For example, ISO 2022 IR 58 can read legacy GBK extensions but only writes GB 2312.
The default writer substitutes `?` for unrepresentable IR 58 characters. If the check fails,
choose a charset supported by the recipient, such as `ISO_IR 192` for UTF-8, and recheck
any nested items with their own declarations. Raw byte buffers pass through unchanged.

### Anonymization

Applies the PS3.15 basic profile by default; no feature flag is required.

```rust
use radicom::anonymizer::Anonymizer;
use radicom::io::file::DicomFile;

fn main() -> Result<(), radicom::Error> {
    let file = DicomFile::open("study.dcm")?;

    let anon = Anonymizer::basic();
    let clean = anon.anonymize_file(&file)?;
    clean.save("study_anonymized.dcm")?;
    Ok(())
}
```

For received files, `anonymize_file` and `anonymize_file_in_place` disable verbatim spool
copying whenever options are enabled. `save_received` then serializes the current dataset.
After direct edits to `file.dataset`, use `save` or `save_with`.

Customize the per-tag outcome (replace patient name/ID) with the builder methods:

```rust
use radicom::anonymizer::Anonymizer;

let anon = Anonymizer::basic()
    .with_patient("ANON^PATIENT", "ANON-0001");
```

### JSON Serialization

```rust
use radicom::io::file::DicomFile;
use radicom_json::{dataset_to_json, json_to_dataset, JsonOptions};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let file = DicomFile::open("example.dcm")?;

    let json = dataset_to_json(&file.dataset, &JsonOptions::default())?;
    println!("{json}");

    let restored = json_to_dataset(&json, &JsonOptions::default())?;
    assert_eq!(restored.len(), file.dataset.len());
    Ok(())
}
```

### DICOMDIR

```rust
use radicom::io::file::DicomFile;
use radicom::media::{BasicIconGenerator, DicomDirectory};

fn main() -> Result<(), radicom::Error> {
    let mut dir = DicomDirectory::new("FILESET1");

    let file = DicomFile::open("instance.dcm")?;
    // without an icon
    dir.add_file(&file, "IM0001")?;
    // with a generated 8-bit grayscale icon
    dir.add_file_with_icon(&file, "IM0002", &BasicIconGenerator::default())?;

    dir.save("DICOMDIR")?;
    Ok(())
}
```

### File Scanning

```rust
use radicom::media::{scan_directory, ScanEvent, ScanOptions};

fn main() -> Result<(), radicom::Error> {
    let options = ScanOptions {
        glob: Some("*.dcm".to_string()),
        ..Default::default()
    };
    let summary = scan_directory(
        "studies/",
        &options,
        &mut |event| {
            if let ScanEvent::File { path, .. } = event {
                println!("{}", path.display());
            }
        },
        |_path| Ok(()),
    )?;
    println!("{} files matched", summary.files_matched);
    Ok(())
}
```

> Scanning is metadata-only and stops before Pixel Data; results are delivered deterministically.
> Use `ScanControl` with `scan_directory_with_control` to cancel a running scan, or
> `DicomDirectoryBuilder` to feed the matches straight into a DICOMDIR.

## DICOM Networking

Requires `radicom-network`. The API is async (tokio).

### C-ECHO Client

```rust
use radicom::uids;
use radicom_network::client::DicomClient;

#[tokio::main]
async fn main() -> radicom_network::Result<()> {
    let mut client = DicomClient::new("MY-SCU", "ANY-SCP", "127.0.0.1:11112");
    let response = client.send_c_echo(uids::VERIFICATION).await?;
    println!("status {:#06X}", response.status);
    client.release().await;
    Ok(())
}
```

### C-STORE Client

```rust
use radicom::io::file::DicomFile;
use radicom_network::client::DicomClient;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let file = DicomFile::open("scan.dcm")?;

    let mut client = DicomClient::new("MY-SCU", "STORE-SCP", "127.0.0.1:11112");
    let response = client.send_c_store(&file).await?;
    println!("status {:#06X}", response.status);
    client.release().await;
    Ok(())
}
```

### C-FIND / C-MOVE / C-GET

```rust
use radicom::model::vr::Vr;
use radicom::Tag;
use radicom_network::cfind::CFindRequest;
use radicom_network::client::DicomClient;

#[tokio::main]
async fn main() -> radicom_network::Result<()> {
    let mut client = DicomClient::new("MY-SCU", "QR-SCP", "127.0.0.1:11112");

    // STUDY level, Study Root information model; 0 allocates a Message ID.
    let request = CFindRequest::study_query(0)
        .with_tag(Tag::PATIENT_ID, Vr::Lo, "PAT001")   // PatientID (match key)
        .with_tag(Tag::PATIENT_NAME, Vr::Pn, "");     // PatientName (return key)

    let responses = client.send_c_find(&request).await?;
    for r in responses {
        if let Some(ds) = &r.identifier {
            println!("{:?}", ds.try_get_str(Tag::PATIENT_NAME));
        }
    }
    client.release().await;
    Ok(())
}
```

`CFindRequest` also provides `patient_query`, `series_query`, `image_query` and
`worklist_query`. `worklist_query` builds the Modality Worklist shape — its keys live inside the
Scheduled Procedure Step Sequence, with no Query/Retrieve Level. For the Patient Root information model
use `CFindRequest::new(QueryRetrieveLevel::Study, QueryRoot::Patient, message_id)`.

High-level send APIs treat Message ID `0` as automatic allocation. Nonzero IDs must be unique while
outstanding; responses expose the actual ID in `message_id_being_responded_to`. The low-level wire
codec still preserves a literal zero ID.

For progressive results on `DicomClient`, use `send_requests` below. The lower-level `Association`
provides `send_c_find_stream`, `send_c_move_stream` and `send_c_get_stream` when the caller manages
presentation contexts itself.

To cancel a running FIND/GET/MOVE, obtain `client.cancellation_handle()` before sending and call
`handle.cancel(actual_message_id)` from another task or a mixed-response callback. For typed calls,
choose a nonzero ID when the cancelling task must know it before the first response. A mixed callback
receives the allocated `event.message_id`. `DicomClient::cancel` borrows the client and cannot be
called concurrently with its `send_*` future.

### Mixed DIMSE Requests

`send_requests` accepts concrete request objects converted into `DicomRequest`; it negotiates the
union of their presentation contexts and delivers pending and final responses through one callback:

```rust
use radicom::uids;
use radicom_network::{CEchoRequest, CFindRequest, DicomClient, DicomRequest};

#[tokio::main]
async fn main() -> radicom_network::Result<()> {
    let requests = vec![
        DicomRequest::from(CEchoRequest {
            message_id: 0,
            affected_sop_class_uid: uids::VERIFICATION.to_string(),
        }),
        DicomRequest::from(CFindRequest::study_query(0)),
    ];
    let mut client = DicomClient::new("MY-SCU", "QR-SCP", "127.0.0.1:11112");
    client.send_requests(requests, |event| {
        println!("request {}: ID {}, final={}, {:?}",
            event.request_index, event.message_id, event.is_final, event.response);
        Ok(())
    }).await?;
    client.release().await;
    Ok(())
}
```

The same collection accepts `CStoreRequest`, `CMoveRequest`, `CGetRequest` and `NServiceRequest`.
Use `DicomRequest::store(Arc<DicomFile>)` to send a file directly, or a `CStoreRequest` to preserve
explicit command fields such as the Move Originator. `DicomRequestQueue` / `send_queue` are optional
wrappers; `send_batch` remains a compatibility alias. The sender admits at most 64 simultaneous
operations, subject to the negotiated window. A C-GET drains earlier requests and completes before
later requests are admitted so reverse C-STORE can make progress.

### Receiving C-GET Instances

Register a reverse C-STORE handler and the storage SOP classes the peer will return. For example,
this client collects CT instances; include every expected storage class for a mixed study:

```rust
use std::sync::{Arc, Mutex};
use radicom::uids;
use radicom_network::{CGetRequest, DicomClient};

#[tokio::main]
async fn main() -> radicom_network::Result<()> {
    let received = Arc::new(Mutex::new(Vec::new()));
    let mut client = DicomClient::new("MY-SCU", "QR-SCP", "127.0.0.1:11112")
        .collect_reverse_stores(received.clone())
        .with_reverse_store_classes(vec![uids::CT_IMAGE_STORAGE.to_string()]);
    let responses = client.send_c_get_registered(&CGetRequest::study("1.2.3", 0)).await?;
    println!("{} responses, {} instances", responses.len(), received.lock().unwrap().len());
    client.release().await;
    Ok(())
}
```

`send_c_get(&request, &storage_sop_classes)` accepts classes per call instead. In mixed collections,
use `DicomRequest::get(request, classes)` or register the classes once as above. C-MOVE sends instances
on a separate association to the destination AE; configure that AE's listening SCP at the remote peer.

### SCP Server

Implement `ServiceProvider` and run `DicomServer`:

```rust
use std::sync::Arc;
use radicom::uids;
use radicom_network::server::{DicomServer, ServerOptions};
use radicom_network::services::{CEchoRequest, CEchoResponse, ServiceProvider};

struct MyProvider;

#[async_trait::async_trait]
impl ServiceProvider for MyProvider {
    fn supported_sop_classes(&self) -> Vec<String> {
        vec![uids::VERIFICATION.to_string()] // Verification
    }

    async fn on_c_echo(&self, request: &CEchoRequest) -> radicom_network::Result<CEchoResponse> {
        Ok(CEchoResponse::success(request))
    }
}

#[tokio::main]
async fn main() -> radicom_network::Result<()> {
    let server = DicomServer::bind("0.0.0.0:11112", Arc::new(MyProvider), ServerOptions::default()).await?;
    println!("listening on {}", server.local_addr());
    server.run().await
}
```

`ServiceProvider` is an `async_trait`, so the impl needs `#[async_trait::async_trait]` (add
`async-trait` to your dependencies). Every operation has a default that refuses, so a provider opts in
only to what it serves: `on_c_echo`, `on_c_store`, `on_c_find`, `on_c_move`, `on_c_get`, plus the
N-service handlers. `CEchoResponse::success` takes the request so it can echo the message ID and SOP
class back.

### TLS

Requires the `tls` feature. TLS material lives in the connection options:

```rust
use radicom_network::client::{DicomClient, DicomClientOptions};
use radicom_network::server::ClientOptions;
use radicom_network::tls::TlsOptions;

let client = DicomClient::new("MY-SCU", "SECURE-SCP", "pacs.example.com:2762")
    .with_options(DicomClientOptions {
        connection: ClientOptions {
            tls: Some(TlsOptions::client(Some("ca.pem"))),
            ..Default::default()
        },
        ..Default::default()
    });
```

### Observability

Register an event handler and/or metrics sink; records carry operational metadata only (no datasets, PDU payloads, pixel data or patient attributes):

```rust
use std::sync::Arc;
use radicom_network::DicomClient;

let client = DicomClient::new("MY-SCU", "ANY-SCP", "127.0.0.1:11112");
client.with_event_handler(Arc::new(|event| {
    println!("{event:?}");
}));
```

### Hosting

`radicom_network::hosting::HostedDicomServer` wraps `DicomServer` with a config, `health()` snapshot and graceful stop — for embedding in an application runtime.

## Structured Reports

```rust
use radicom::sr::{CodeItem, ContentItem, Relationship};

let concept = CodeItem::new("T-A0100", "SRT")
    .with_meaning("Chest")
    .with_version("1");

let item = ContentItem::text(concept, Relationship::Contains, "No abnormality detected");
```

## Printing

`radicom::print` provides dataset-backed Film Session, Film Box, Image Box and Presentation LUT models plus layout rendering (`render_to_image`), driven by the same render pipeline.

## Benchmarks

The workspace ships four dependency-free benchmark binaries (`harness = false`, `std::time::Instant`) so they run offline without `criterion`:

| Binary | Measures | Command |
|---|---|---|
| `crates/radicom/benches/core.rs` | `parse_dataset`, `write_dataset`, `get_frame`, `render_frame`, `open_800_elements`, `from_bytes_800` | `cargo bench -p radicom --all-features` |
| `crates/radicom/benches/workflows.rs` | charset encode/decode (UTF-8 + ISO 2022), deflate, uncompressed transcoding, validation, DICOMDIR build/save, directory scan, on-demand open, anonymize | `cargo bench -p radicom --all-features` |
| `crates/radicom-json/benches/json.rs` | `dataset_to_json`, `json_to_dataset`, JSON round-trip | `cargo bench -p radicom-json` |
| `crates/radicom-network/benches/throughput.rs` | loopback C-STORE throughput (`Memory` and `SpoolToTemp` sinks) | `cargo bench -p radicom-network` |

Compile-check all targets without running them:

```bash
cargo bench --workspace --no-run
```

Example output from the `radicom` core suite on a developer machine (absolute numbers are CPU- and file-dependent):

| Benchmark | Result |
|---|---:|
| `parse_dataset` | 89,901 ns/op |
| `write_dataset` | 33,194 ns/op |
| `get_frame` | 851 ns/op |
| `render_frame` | 1,766,926 ns/op |
| `open_800_elements` | 283,438 ns/op |
| `from_bytes_800` | 221,211 ns/op |

Large values are designed to stay off-heap: `ReadLargeOnDemand` keeps them as file-backed windows and the writer streams in chunks, so parsing metadata for a large file does not require loading its pixel data.


## Testing

```bash
# Everything
cargo test --workspace --all-features

# A single crate
cargo test -p radicom --all-features
cargo test -p radicom-network --all-features

# Lints (CI runs with -D warnings)
cargo clippy --workspace --all-features --all-targets
```

Corpus and interop tests:

```bash
# Round-trip a corpus of real DICOM files (tests-data/)
cargo test -p radicom --test corpus --all-features

# External peer interop (ignored unless RADICOM_PEER is set)
$env:RADICOM_PEER = "127.0.0.1:11112"
cargo test -p radicom-network --test interop --all-features -- --ignored
```

See [docs/development-guide.md](docs/development-guide.md) for the full test strategy, data inventory and tolerance corpus.

### Coverage

The all-feature Windows run measured production-source line coverage at **95.69%** (26,414 / 27,605
lines), using `rustc -C instrument-coverage` + `llvm-cov`. Third-party crates, generated dictionary
tables, `xtask`, test/bench/example targets, inline `#[cfg(test)]` modules and source files starting
with `#![cfg(test)]` are excluded. The breakdown is core **96.09%**, network **95.04%**, JSON **95.39%**.
Platform-specific paths produce different measurements in CI (`#[cfg(windows)]` lines only execute on
Windows); the production-line floor is 90%.

Run coverage locally with `llvm-tools-preview` and `cargo-llvm-cov`:

```bash
rustup component add llvm-tools-preview
cargo install cargo-llvm-cov --locked
cargo llvm-cov --workspace --all-features
```


## Regenerating the Dictionaries

Tag, UID and private dictionary tables are generated from the pinned fo-dicom dictionary data under
`crates/radicom-dict/dictionaries/` (two gzipped XML files plus `uids.tsv`):

```bash
cargo run --package xtask -- gen-dict
```

`xtask` is the workspace's maintenance crate; CI invokes the same long form, and the repository ships no
`.cargo/config.toml`, so nothing relies on a local alias. Keep machine-specific cargo settings in your own
untracked `.cargo/` directory.

To move to a newer dictionary baseline, replace the dictionary inputs (`DICOMDictionary.xml.gz`,
`PrivateDictionary.xml.gz`, `uids.tsv`), run the generator, and commit the inputs plus all regenerated
outputs together.

## Relationship to fo-dicom

This project is a Rust port inspired by [fo-dicom](https://github.com/fo-dicom/fo-dicom). The design keeps fo-dicom's semantics (tolerance behaviours included) while using Rust idioms: traits and generics instead of dependency-injection containers and inheritance, `Result`/`Option` instead of exception tiers, and zero-copy buffer views for large values.

The mapping from fo-dicom to radicom — scope, intentional divergences and out-of-scope areas — is recorded in:

- [docs/development-guide.md](docs/development-guide.md) — scope, baseline, known limits, testing, interop and release process
- [docs/architecture.md](docs/architecture.md) — architecture and the intentional divergences (§14)

## Documentation

| Document | Content |
|---|---|
| [docs/architecture.md](docs/architecture.md) | **What the code must obey**: tag ordering, tolerance rules T1–T10, the frozen codec boundary, wire formats, divergences |
| [docs/development-guide.md](docs/development-guide.md) | Scope and baseline, known limits, test strategy, interop testing, code generation, CI and publishing |

## License

radicom's own code is licensed under the **MIT License** — see [LICENSE](LICENSE).

Third-party data: the DICOM dictionary XML files reused from fo-dicom (and the tables generated from them) and the PS3.15 de-identification map are licensed under the **Microsoft Public License (MS-PL)** and retain the fo-dicom copyright notice and attribution — see [NOTICE](NOTICE) and, for the published crate, `radicom-dict`'s `dictionaries/ATTRIBUTION.md`.

## CI/CD

| Trigger | What runs |
|---|---|
| push / PR to `master` or `main` | `ci.yml`: clippy, tests (default **and** all features), docs and the dictionary check on Linux x64 and Windows x64; tests (default **and** all features) also on Linux arm64; the package-metadata, production-coverage (90% floor) and MSRV (1.100.1) jobs run on Linux x64. **No publishing.** |
| push of a `v*` tag | `release.yml`: the tag must equal every publishable crate's version; the release gates run on Linux x64 (`fmt --check`, clippy, tests, docs, gen-dict, 90% production coverage, package metadata, MSRV) and Linux arm64 (tests); then `radicom-dict` → `radicom` → `radicom-json` → `radicom-network` → `radicom-image` are published to crates.io in that order, and finally a GitHub release is created whose notes list the commits since the previous tag |

`dev` is intentionally not wired to CI. Publishing requires a `CARGO_REGISTRY_TOKEN` repository secret (a
crates.io API token with `publish-new` and `publish-update` scopes); releasing is done by pushing a tag:

```pwsh
git tag v0.6.0
git push origin v0.6.0
```

The version lives once in the root `Cargo.toml` (`[workspace.package] version`, mirrored by the internal
dependency pins in `[workspace.dependencies]`); every crate inherits it, so there is no per-crate version to
keep in sync. A failed tag run can be re-run as-is: crates whose version already reached crates.io are skipped
instead of retried.

Release notes are generated from the commit history, not written by hand: `release.yml` lists every non-merge
commit subject between the previous tag and this one, plus a `compare` link (the first release lists the whole
history and omits the link). To (re)generate the notes for a tag that was already published, run the `Release`
workflow manually (**Actions → Release → Run workflow**) with that tag — a manual run never publishes crates.

### Unreleased behavior changes

The writer now enforces the strict-output defaults described under Writing a DICOM File:
fixed-width binary values with a length that is not a multiple of their VR unit are rejected unless
`WrongLengthBinary::WriteAsUn` is selected; standard tags are normalized to their dictionary VR
unless `VrNormalization::Preserve` is selected; AE titles are trimmed and validated against the
16-byte limit; embedded NULs in string values are rejected; and legacy padding is normalized on
write.

The read path now trims NUL/SPACE padding on string values (including legacy NUL-padded private
creators and SPACE-padded UIDs), accepts any string VR for a private creator slot, supports T1/T2
headers in the file meta group and bare-dataset probe, probes a legacy 128-byte preamble without
`DICM`, and maps odd-fragment Basic Offset Table offsets through the declared wire lengths.
`ReadOptions` gained `inherit_private_creator` (default `false`), and `ServerOptions` /
`ClientOptions` gained `convert_wrong_length_to_un` (default `false`). The default server transfer
syntax list now also accepts Explicit VR Big Endian and Deflated Explicit VR Little Endian, and a
non-conformant A-ASSOCIATE-AC that lists several transfer syntaxes is tolerated by selecting the
first proposed one. See `docs/changelog.md` for the complete list.

`ServerOptions` and `ClientOptions` also gained `outbound_write_options` (default strict
`WriteOptions::default()`) for outbound and relayed datasets. AE values are now validated and written
as VM 1-n component-wise, charset delimiter resets are VR-aware, SR TABLE/reference checks are
stricter, rendering preserves source frame metadata and PAR ordering, and C-STORE batching streams
each non-transcoded instance.

### Behavior changes in 0.6.0

`0.6.0` raises the workspace MSRV from Rust 1.89 to Rust 1.100.1 — the newest minor line with a
published point release, whose 1.100.1 patch fixes the Iterator-inference regression of 1.100.0 —
and refreshes the dependency lockfile (`quick-xml` 0.43; every direct dependency is on its latest
stable release). There are no public API changes; toolchains older than 1.100.1 can no longer
build the workspace.

### Behavior changes in 0.5.2

`0.5.2` makes Photometric Interpretation parsing tolerant of non-conformant NUL padding and accepts the
legacy `MONOCHROME` value as `MONOCHROME2`, matching fo-dicom. Files whose CS `(0028,0004)` ends in
`\0` (instead of the standard space pad) now render: `MONOCHROME2\0` no longer fails as an unknown
interpretation, and `MONOCHROME1\0` keeps its inverted display polarity, including icons. The
current reader also trims the NUL padding from the stored string value (see Unreleased); all PI
lookups share `PhotometricInterpretation::from_dataset` / `parse`.

### Behavior changes in 0.5.1

`0.5.1` adds a compatibility option, `ReadOptions::convert_wrong_length_to_un` (default `false`),
mirroring pydicom's `convert_wrong_length_to_UN`. With it enabled, a binary numeric or `AT` value
(`AT`, `US`, `SS`, `UL`, `SL`, `FL`, `FD`, `SV`, `UV`, `OD`, `OF`, `OL`, `OV`) whose byte length is
not a whole multiple of its VR unit is read as `UN` with its wire bytes unchanged (JSON/XML emit
`InlineBinary`) instead of failing validation and numeric serialization. The default stays strict.
As a new `ReadOptions` field, a literal that names every field must add it, or spread
`..ReadOptions::default()`.

### Behavior changes in 0.5.0

`0.5.0` adds the image pipeline (design `docs/image-pipeline-design.md`) and the `radicom-image`
crate. Every pre-existing API keeps its signature and the render bytes are unchanged; the
pixel-pipeline types are new. Breaking points, all on those new types: `Band`, `RectData`, `Tile`,
`Polyline`, `Rectangle`, `Ellipse` and `Text` are `#[non_exhaustive]` (build the graphics types with
their `new` constructors).

Behavioral differences to check before upgrading: `RowFormat::Gray16` is monochrome-only (a colour
render is a typed error), a region render reports the source frame in `ImageInfo` and the region
size in `ImageLayout`, and `set_cache_policy(CachePolicy::None)` / `set_cache_budget(0)` also drop
the frames cached so far.

### Behavior changes in 0.4.3

`0.4.3` adds no breaking source change beyond two `ReadOptions` fields
(`deflated_memory_limit`, `temp_dir`): a literal that names every field must add them, or spread
`..ReadOptions::default()`.

Behavioral differences to check before upgrading: a deflated body that inflates past the 128 MiB
budget is parsed from a temp file instead of from memory (about 6 MB resident for a 1 GiB instance)
— raise `deflated_memory_limit`, or set it to `u64::MAX`, to keep it in memory; a received deflated
instance takes the same route, with its temp files following `SpoolConfig::dir`; and
`StoreSink::SpoolToTemp` parses a body that arrived in memory where it is, exactly like
`StoreSink::Memory`, so no received byte is written to the OS temp directory.

### Behavior changes in 0.4.2

`0.4.2` removes the empty `anonymize` feature (drop it from a `radicom` dependency, or the build
fails) and three unused public items: `render::reverse_bits`, the `render::pixel_converter`
module and `BitDepth::next_power_of_two`. `BitDepth` now lives at `pixel::bit_depth`; the `render`
re-export keeps the old paths working.

Behavioral differences to check before upgrading: a client sends P-DATA up to the peer's
advertised Max-PDU instead of its own receive limit, an empty-image density of OD 1.0 prints as
grey 128 instead of 127, DICOM JSON rejects a Person Name with more than three groups and more
than one value on a single-valued VR, and the XML exporter inlines a resolved BulkDataURI while
an unloaded one is an error rather than an empty attribute.

### Behavior changes in 0.4.1

No source changes: `0.4.1` only adds API. It does reject data a `0.4.0` build accepted, so check
these paths before upgrading: a C-STORE dataset whose SOP Instance UID differs from the command's
is refused (PS3.4 F.1), DICOM JSON rejects an attribute with more than one `InlineBinary`, and
`dump` streams its output and truncates by characters instead of bytes.

### Migrating from 0.3 to 0.4

Three source-level breaks and one semantic one:

- `TransformRule::Regex` and `MatchRule::Regex` hold a `RegexPattern` instead of a `String`, so the
  expression is compiled once instead of once per dataset. `"pattern".into()` still works; a `String`
  variable needs `.into()` (or `RegexPattern::new`).
- `NServiceResponse::from_command` returns `Result<Self>`: an N-service response without Status
  `(0000,0900)` is now an error instead of a silent Processing Failure. Add `?`.
- `DicomImage` no longer decodes at construction: it resolves geometry, LUTs and overlays, then decodes
  the requested frame on the first `render_frame` and caches it. `width`/`height`/`is_grayscale`
  describe the stored metadata, and a decode failure surfaces from `render_frame`, not the constructor.
- A response with no Status fails only its own request and leaves the association usable; it used to
  abort the association. `Command::from_dataset` accepts such a command set and each service parser
  rejects it.

Behavior changes that can reject data a `0.3` build accepted: the writer refuses a data-set-level
`FFFE` item, non-ASCII AE/CS/UI/UR values, and non-ASCII text in a VR the declared character set does
not cover (§6.1.2.3); UR validation keeps only the RFC 3986 subset plus trailing-space padding; and a
value is stripped of at most one trailing pad character, so a stored value ending in a space keeps it.
JSON output with `tags_as_keywords` runs bulk-data callbacks, and reports the first error, in output
key order. Upgrade the companion codec crate to a release whose `radicom` dependency accepts `0.4`.

### Migrating from 0.2 to 0.3

`radicom` follows SemVer for a `0.x` line: a breaking change bumps the minor version, so `0.3` is not
source-compatible with `0.2`. The five breaking changes:

- `ContentItem::referenced_sop` and `ContentItem::waveform` take one `ReferencedSop` instead of a slice
  (PS3.3 C.18.3-C.18.5 allow exactly one Referenced SOP Sequence item). Replace `&[item]` with `item`.
- The numeric element-read trait is `FromHostBytes` with `from_host` / `from_host_widened`; it reads the
  in-memory host-order value that `EndianBuffer` produces for either file byte order. Rename any
  `FromBytes` implementation you wrote.
- `ImageBox` no longer exposes `MinDensity`/`MaxDensity` (PS3.3 Table C.13-5 gives an Image Box no density
  attributes; they belong to the Presentation LUT / Printer modules) and the unused `Vr::max_value_length`
  is gone.
- `DicomGenerator::store_as_dicom` always writes native Explicit VR Little Endian MONOCHROME2 and drops
  inherited colour, palette, ICC and lossy attributes; the film `Trim` border is drawn around every image.
- `DicomDirectoryBuilder` skips an unreadable file like the scanner (`ScanErrorPolicy::Skip`) instead of
  aborting the build; a file that parses but cannot be recorded is still an error.

Behavior changes that can reject data an `0.2` build accepted: strict validation now rejects a DA/TM/DT
range that ends before it begins and the ACR-NEMA date/time spellings, `add_file*` rejects a path that is
not a conformant File ID, and the Presentation LUT Descriptor rules (bit depth 10-16, first mapped value
0, one item, right-justified entries) are enforced. Upgrade the companion codec crate to a release whose
`radicom` dependency accepts `0.3` before using compressed transfer syntaxes.

### Migrating from 0.1 to 0.2

`CommonExtended` now includes the SOP Class UID and `common_extended` is a `Vec` on both
`ClientOptions` and `UserInformation`. Replace `None` with `Vec::new()` and `Some(item)` with
`vec![item]`, supplying `sop_class_uid` on each item:

```rust
use radicom::uids;
use radicom_network::{CommonExtended, server::ClientOptions};

let options = ClientOptions {
    common_extended: vec![CommonExtended {
        sop_class_uid: uids::CT_IMAGE_STORAGE.to_string(),
        service_class_uid: uids::STORAGE.to_string(),
        related_general_sop_classes: Vec::new(),
    }],
    ..Default::default()
};
```

The default receive spool limit is now 4 GiB with a 1 MiB memory threshold. Configure
`SpoolConfig::max_message_length` / `memory_threshold` explicitly for larger instances and set
`ClientOptions::reverse_spool` for C-GET receives. Missing optional C-service response UIDs decode as
empty strings; absent terminal GET/MOVE counters decode as zero, while Pending counters remain required.
`CEchoResponse::success` takes `&CEchoRequest` to preserve its Message ID and SOP class.
The codec traits and transcoder interface remain unchanged; upgrade the companion's core dependency
to `0.2` and validate it before using compressed transfer syntaxes with this release.

## DICOM Resources

- [DICOM Standard](https://www.dicomstandard.org/)
- [fo-dicom](https://github.com/fo-dicom/fo-dicom) — the C# reference implementation this project is modeled on
- [go-dicom](https://github.com/cocosip/go-dicom) — the sibling Go port
- [DICOM Library](https://dicomlibrary.com/) — free DICOM samples for testing

## Contributing

Contributions are welcome. Please:

1. Follow Rust idioms and keep the public API documented.
2. Add tests for new functionality — ideally against a real file in `tests-data/`, not only a hand-built dataset.
3. Run `cargo test --workspace --all-features` and `cargo clippy --workspace --all-features --all-targets` before opening a PR.

## Acknowledgments

This project is heavily inspired by and based on [fo-dicom](https://github.com/fo-dicom/fo-dicom), an excellent DICOM library for .NET. Special thanks to the fo-dicom contributors for their comprehensive implementation of the DICOM standard.
