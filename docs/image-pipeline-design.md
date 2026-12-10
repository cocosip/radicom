# radicom Image Pipeline and Large-File Rendering Design

> Status: design draft (not implemented)
> Date: 2026-12-10
> Scope: the `render` feature of `crates/radicom`
> Reference: fo-dicom `DicomImage` / `IPixelData` / `IImage` / `IImageManager`

## 1. Background and Current Problems

The current render entry points are `render_frame`, `render_grayscale_frame`,
`render_frame_with_overlays` and `DicomImage::render`. They all return a
`RawImage` (BGRA32, owned, whole frame). That is fine for a 512x512 CT, but
external consumers and large files expose five problems.

1. **The output structure is too narrow.** `RawImage` is always 8-bit BGRA32 and
   must exist as a whole frame (`crates/radicom/src/render/mod.rs:1011`). A
   16-bit grayscale frame is expanded to four bytes per pixel, and transform and
   scale each allocate another full frame (`render/spatial.rs:76`,
   `render/mod.rs:1126`).
2. **There is no typed input structure.** Every photometric/bit-depth renderer
   re-parses `bits_allocated`, `bits_stored`, `high_bit`, planar configuration
   and sample layout, and none of them can read a frame by band.
3. **Large files are materialized.** The grayscale path calls `buffer.data()`
   (`render/mod.rs:1481`), and `FileWindow::data()` reads and caches the whole
   frame (`model/buffer.rs:857`). PNG/BMP export holds the full BGRA frame,
   a scanline buffer, the compressed stream and the PNG container at once
   (`render/mod.rs:1152`, `:1237`).
4. **External code cannot get metadata or a processable image value.**
   `render()` returns pixels only: no photometric interpretation, window,
   frame index or geometry. Consumers cannot preprocess raw samples and hand
   them back to the renderer.
5. **Large-file lifetimes are fragile.** `DicomImage::open` drops the
   `DicomFile` immediately after parsing (`render/mod.rs:1965`). The temp file
   that backs deflated or streamed inputs is owned by `DicomFile::backing`;
   after the drop, value windows can fail. Callers of `from_dataset` have no
   way to know this constraint.

## 2. Goals and Non-Goals

### Goals

- Expose an image value plus metadata; consumers can process either display
  pixels or raw samples.
- Read and render native uncompressed large frames band by band, with peak
  memory independent of frame size.
- Keep `render() -> RawImage` compatible; print / icon / MPR paths are
  unaffected.
- Add no dependency (streaming PNG keeps using `flate2`).
- Keep the interfaces extensible: new output formats and a future
  `radicom-image` adapter must not require core changes.

### Non-Goals

- Streaming decode of encapsulated frames (JPEG/JPEG 2000/HTJ2K, etc.);
  codecs still decode whole frames.
- WSI tile-level DICOM input.
- 16-bit or floating-point display output.
- Creating a `radicom-image` package in this work.
- The `print` FilmBox canvas remains a single full-frame image; it is not part
  of the `DicomImage` work here.
- GPU backends.

The future items in §2.1 are deferred, not rejected; §13 sketches their shape
so the P1-P4 interfaces do not block them.

### 2.1 Capability status

| Capability | Status |
|---|---|
| Metadata snapshot (`ImageInfo`) | P1 |
| Pull API (`RenderedImage`, `DecodedFrame`) | P1 / P2 |
| Spill lifetime and keep-alive | P1 |
| Typed input (`FrameReader`, `FrameLayout`) | P2 |
| Push API (`ImageSink`, `RawImageSink`) | P2 |
| Band render with fused transform/scale | P2 |
| Streaming PNG/BMP (`PngSink`, `BmpSink`) | P3 |
| Region/tile rendering (`render_region_into`) | P4 |
| 16-bit / float output | Future F1 |
| ICC color management | Future F2 |
| Encapsulated streaming decode | Future F3 |
| WSI tile source | Future F4 |
| Multi-frame sequence API | Future F5 |
| Annotation / GSPS graphics | Future F6 |
| `radicom-image` adapter | Future F7 |
| GPU / zero-copy sink | Future F8 |
| Cancellation and progress | Future F9 |
| Cache policy | Future F10 |
| DICOM write-back | Future F11 |
| SIMD / encoder performance | Future F12 |

## 3. Relation to fo-dicom

| fo-dicom | This design | Notes |
|---|---|---|
| `DicomImage` | `DicomImage` + `ImageInfo` | keep the facade, add metadata |
| `IPixelData` family | `FrameFormat` / `FrameLayout` / `FrameReader` / `DecodedFrame` | typed input, band reads |
| `IImage` | `ImageSink` (push) + `RenderedImage` (pull) | row-oriented output, not a mandatory whole-frame object |
| `IImageManager` + `AddImageManager<T>()` | none; a sink is passed directly | Rust has no platform bitmap type, so no DI or registry |
| `ILUT` / `GrayscaleRenderOptions` | kept + `RenderParams` | render settings in one place |
| `ImageGraphic` | band render engine | row conversion, parallelism, transform/scale fusion |
| `IImage.DrawGraphics` | not ported | overlays are already composited at the pixel level; there is no CompositeGraphic |
| `CacheType` | decoded-frame cache only | no display cache |
| `fo-dicom.Imaging.ImageSharp` | optional `radicom-image` (later) | implements `ImageSink` / `From<RenderedImage>` only |

### 3.1 Default implementation vs adapter package

The default image implementation stays in `radicom` under the `render`
feature:

- `RawImage` (existing) and `RawImageSink`;
- `PngSink` and `BmpSink` with hand-written encoders (`flate2` only);
- no external image dependency.

A separate `radicom-image` package is **not** part of this work. If
`image`-crate interop or JPEG/WebP/TIFF output is needed later, it should be an
optional crate like `radicom-codecs`: it depends on `radicom` and `image`,
implements `ImageSink` and `From<RenderedImage>`, and defines no new core
interface. It is an adapter, never the default renderer.

## 4. Architecture

Three layers: structural, rendering, output. Data flow:

```text
DicomFile (lazy FileWindow / spilled backing)
  -> DicomImage::decode_frame()
       -> DecodedFrame / FrameReader         structural: band reads, no whole-frame data()
            -> render_frame_into()           rendering: window/LUT/color/overlay/transform/scale
                 -> ImageSink                 output: RawImageSink / PngSink / BmpSink
```

## 5. Structural Layer

### 5.1 Frame Format and Layout

```rust
#[non_exhaustive]
pub enum FrameFormat {
    Mono,
    Rgb,
    YbrFull,
    Ybr422,
    YbrPartial422,
    Ybr420,
    Palette,
}

pub struct FrameLayout {
    pub width: u32,
    pub height: u32,
    pub format: FrameFormat,
    pub depth: BitDepth,
    pub samples: u16,
    pub planar: bool,
}
```

`BitDepth` reuses `render::BitDepth`. `format` decides the byte layout of a
band, so renderers no longer re-derive it from the photometric interpretation.

### 5.2 FrameReader

```rust
pub struct FrameReader {
    frame: SharedBuffer,
    layout: FrameLayout,
    /// 1-bit multi-frame data may not start on a byte boundary; non-zero
    /// forces the materialized fallback.
    bit_offset: u32,
    keep_alive: Option<Arc<TempFileSpill>>,
}

impl FrameReader {
    pub fn layout(&self) -> &FrameLayout;
    /// Reads one band. Memory sources return borrowed slices; file sources
    /// read into `scratch`.
    pub fn read_band(&self, y0: u32, rows: u32, scratch: &mut Vec<u8>)
        -> Result<Band<'_>, Error>;
    /// Reads an arbitrary source rectangle (P4; used by rotation/tiling).
    pub fn read_rect(&self, rect: PixelRect, scratch: &mut Vec<u8>)
        -> Result<RectData<'_>, Error>;
}

pub struct Band<'a> {
    pub bytes: &'a [u8],
    /// Ranges of each plane inside `bytes`; one range for interleaved data,
    /// several for planar and 4:2:0 layouts.
    pub segments: Vec<Range<usize>>,
    pub rows: u32,
}
```

Constraints:

- **Never call `frame.data()`.** Use `borrowed_range` for memory sources
  (zero copy) and `get_byte_range` for file sources. Only
  `FileWindow::data()` caches a whole frame.
- **Split band ranges by format:**
  - `Mono`, interleaved `Rgb`, `YbrFull`, `Ybr422`: one range;
  - planar `Rgb` / `YbrFull`: three ranges;
  - `Ybr420`: luma plus two chroma planes, chroma rows are `ceil(rows/2)`;
  - `Palette`: one index range.
- **1-bit:** when a frame does not start on a byte boundary, fall back to
  whole-frame materialization (1-bit data is one eighth of 8-bit, so the risk
  is bounded); byte-aligned frames are read by row.
- **Fallback path:** the internal `FrameReader::materialized()` handles the
  1-bit unaligned case; the normal band path never calls it.
- `read_rect` for file sources can only read column ranges row by row. It uses
  bounded memory but performs many small reads for 90/270 degree rotation
  (see §15).

### 5.3 DecodedFrame

```rust
pub struct DecodedFrame {
    reader: FrameReader,
    info: ImageInfo,
}

impl DecodedFrame {
    /// Native frame: zero-copy window; encapsulated frame: decoded through
    /// the existing path first.
    pub fn decode(dataset: &Dataset, frame: u32) -> Result<Self, Error>;
    /// For a dataset derived from a DicomFile, pass its backing as well.
    pub fn decode_with_backing(
        dataset: &Dataset,
        frame: u32,
        backing: Option<Arc<TempFileSpill>>,
    ) -> Result<Self, Error>;
    pub fn info(&self) -> &ImageInfo;
    pub fn reader(&self) -> &FrameReader;
}
```

`DicomImage::decode_frame` reuses the internal `FrameCache` so an encapsulated
frame is not decoded twice.

### 5.4 Public FrameView

```rust
pub struct FrameView<'a> {
    data: &'a [u8],
    layout: FrameLayout,
}

impl<'a> FrameView<'a> {
    pub fn new(layout: FrameLayout, data: &'a [u8]) -> Result<Self, Error>;
    pub fn layout(&self) -> &FrameLayout;
    pub fn row(&self, y: u32) -> Result<&'a [u8], Error>;
    pub fn raw(&self) -> &'a [u8];
}
```

`FrameView` represents only a contiguous in-memory frame, avoiding the
self-referential `Cow` lifetime trap. Raw access to a `DecodedFrame` goes
through `reader().read_band()`.

### 5.5 ImageInfo

```rust
#[non_exhaustive]
#[derive(Debug, Clone)]
pub struct ImageInfo {
    pub frame: u32,
    pub frames: u32,
    pub width: u32,
    pub height: u32,
    pub photometric: PhotometricInterpretation,
    pub samples_per_pixel: u16,
    pub bits_allocated: u8,
    pub bits_stored: u8,
    pub high_bit: u8,
    pub signed: bool,
    pub planar: bool,
    pub transfer_syntax: TransferSyntax,
    /// Resolved rescale values.
    pub rescale: (f64, f64),
    /// Resolved window; `None` for color images.
    pub window: Option<(f64, f64)>,
    pub window_source: WindowSource,
    pub voi_function: VoiFunction,
    pub invert: bool,
    pub color_map: bool,
    pub geometry: Option<FrameGeometry>,
    pub sop_instance_uid: Option<String>,
}

#[non_exhaustive]
pub enum WindowSource {
    Explicit,
    VoiLut,
    Dataset,
    FunctionalGroup,
    ImagePixelValue,
    Histogram,
    Auto,
    None,
}

impl ImageInfo {
    /// Resolves metadata from a dataset and frame index; used by callers that
    /// build a `FrameView` themselves.
    pub fn from_dataset(dataset: &Dataset, frame: u32) -> Result<Self, Error>;
}
```

Patient/study/series tags are not part of `ImageInfo`; `DicomImage::dataset()`
is the escape hatch for the full tag set, which keeps the privacy surface and
the structure small. A missing geometry is `None`, not an `info()` error.

### 5.6 Lifetime and Keep-Alive

- `DicomFile` gets a crate-visible backing accessor.
- `DicomImage` gets `keep_alive: Option<Arc<TempFileSpill>>` and
  `from_file(&DicomFile)`; `open` / `open_with_options` populate it.
- A `DecodedFrame` derived from a `DicomImage` clones the keep-alive.
- `from_dataset(&Dataset)` keeps its behavior; its documentation states that
  the caller must keep the underlying file or temp spill alive.

## 6. Rendering Layer

### 6.1 RenderParams

```rust
#[non_exhaustive]
pub struct RenderParams {
    pub rescale: (f64, f64),
    pub window: Option<(f64, f64)>,
    pub voi_function: VoiFunction,
    pub invert: Option<bool>,
    pub colormap: Option<ColorTable>,
    /// Palette for PALETTE COLOR input; `PaletteLut` becomes public and gets
    /// `from_dataset`.
    pub palette: Option<Arc<PaletteLut>>,
    pub overlays: Vec<OverlayData>,
    pub transform: SpatialTransform,
    pub scale: f64,
    /// Per-band memory budget, 8 MiB by default.
    pub band_bytes: usize,
}
```

`RenderParams::from_info(&ImageInfo)` provides the common defaults;
`DicomImage` builds it from `GrayscaleRenderOptions`.

### 6.2 Band Engine

```rust
pub fn render_frame_into(
    reader: &FrameReader,
    info: &ImageInfo,
    params: &RenderParams,
    sink: &mut dyn ImageSink,
) -> Result<(), Error>;
```

Flow:

```text
layout = output_layout(source, transform, scale)
sink.begin(info, layout)
for band in bands(rows_by_budget(params.band_bytes)):
    band = reader.read_band(y0, rows, &mut scratch)   // one or a few range reads
    if let Some((target, stride)) = sink.band_target(y0, rows) {
        render rows in parallel into target (disjoint rows)
    } else {
        render rows in parallel into an internal band buffer
        for row in rows { sink.row(y, row) }
    }
sink.end()
```

- The budget covers both the source band and the output band:
  `rows = max(1, band_bytes / (source_row_bytes + output_row_bytes))`.
- Parallelism uses `std::thread::scope` over rows; the sink needs no `Send`
  bound or lock.
- Overlay, colormap and invert order matches `render_decoded`
  (`render/mod.rs:2161-2182`) exactly.
- `ImageSink::band_target` is the optional zero-copy path; `RawImageSink`
  implements it and `PngSink` returns `None`.

### 6.3 Transform and Scale

- 0/180 degree rotation, flips and pan: output rows map directly to source
  rows (or reversed source rows) inside the band.
- Scale: each output row maps back to source coordinates and bilinearly reads
  two rows. Global coordinates take part in the weights so a tile render
  matches a whole-image render.
- 90/270 degree rotation: output rows correspond to source columns. In-memory
  sources can transpose directly; file sources must use `read_rect`, which is
  I/O-heavy (see §15). P4 provides the tile path for
  `render_region_into`.

### 6.4 Region Rendering

```rust
#[derive(Debug, Clone, Copy)]
pub struct PixelRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl DicomImage {
    pub fn render_region_into(
        &self,
        rect: PixelRect,
        sink: &mut dyn ImageSink,
    ) -> Result<(), Error>;
}
```

- `rect` is in the **final output coordinate space** (after transform and
  scale); the engine maps it back to a source rectangle.
- `ImageLayout.origin = (rect.x, rect.y)`; the `y` passed to `row(y)` is
  region-local.
- Tiled renders must use global coordinates for sampling so tile edges match
  the whole-image result.

## 7. Output Layer

### 7.1 ImageSink and ImageLayout

```rust
#[non_exhaustive]
pub enum RowFormat {
    Bgra8,
}

#[non_exhaustive]
pub struct ImageLayout {
    pub width: u32,
    pub height: u32,
    /// Region origin in the final output image; `(0, 0)` for a whole frame.
    pub origin: (u32, u32),
    pub format: RowFormat,
    /// Whether the output is color. A grayscale image has B=G=R, but the PNG
    /// header must be chosen up front.
    pub color: bool,
}

pub trait ImageSink {
    fn begin(&mut self, info: &ImageInfo, layout: ImageLayout) -> Result<(), Error>;
    fn row(&mut self, y: u32, row: &[u8]) -> Result<(), Error>;
    fn end(&mut self) -> Result<(), Error>;

    /// Optional zero-copy band target: (pixel region, row stride in bytes).
    /// When `Some`, the engine writes directly and does not call `row`.
    fn band_target(&mut self, _y0: u32, _rows: u32) -> Option<(&mut [u8], usize)> {
        None
    }
}
```

`ImageLayout.width/height` are **output region** dimensions;
`ImageInfo.width/height` are **source frame** dimensions. They differ after
transform and scale, and the documentation must say so.

### 7.2 Built-in Sinks

- `RawImageSink`: `new(&mut RawImage)`, `alloc(width, height)` or
  `with_origin(&mut RawImage, origin)`. It holds the 4N buffer;
  `band_target` returns the matching row range; this is the default whole-frame
  path.
- `PngSink<W: Write>`: `new(writer)`. `begin` writes IHDR using
  `layout.color`; `row` converts a BGRA row to grayscale or RGB and feeds a
  `ZlibEncoder`; `IdatWriter` emits IDAT chunks; `end` writes IEND. Grayscale
  pixels match the existing `to_png`.
- `BmpSink<W: Write>`: `new(writer)`, streamed output with a negative height
  (top-down), so no whole frame is buffered. `to_bmp` keeps its existing
  bottom-up behavior.

### 7.3 RenderedImage

```rust
#[non_exhaustive]
pub struct RenderedImage {
    pub info: ImageInfo,
    pub image: RawImage,
}

impl Deref for RenderedImage {
    type Target = RawImage;
}
impl DerefMut for RenderedImage {}

impl RenderedImage {
    pub fn into_parts(self) -> (ImageInfo, RawImage);
}
```

`Deref`/`DerefMut` keep `save`, `to_png` and `as_bytes_mut` available.

### 7.4 DicomImage API

```rust
impl DicomImage {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, Error>;
    pub fn open_with_options(path: impl AsRef<Path>, options: &ReadOptions)
        -> Result<Self, Error>;
    pub fn from_file(file: &DicomFile) -> Result<Self, Error>;
    pub fn from_dataset(dataset: &Dataset) -> Result<Self, Error>;

    pub fn dataset(&self) -> &Dataset;
    pub fn info(&self) -> Result<ImageInfo, Error>;

    /// Compatibility path: full frame, 4N bytes.
    pub fn render(&self) -> Result<RawImage, Error>;
    pub fn render_with_info(&self) -> Result<RenderedImage, Error>;
    pub fn render_into(&self, sink: &mut dyn ImageSink) -> Result<(), Error>;
    pub fn render_region_into(&self, rect: PixelRect, sink: &mut dyn ImageSink)
        -> Result<(), Error>;

    pub fn decode_frame(&self, frame: u32) -> Result<DecodedFrame, Error>;
}
```

Free functions keep their signatures and gain siblings:

```rust
pub fn render_frame(dataset: &Dataset, frame: u32) -> Result<RawImage, Error>;
pub fn render_frame_into(
    dataset: &Dataset,
    frame: u32,
    params: &RenderParams,
    sink: &mut dyn ImageSink,
) -> Result<(), Error>;
pub fn render_frame_view(
    view: &FrameView<'_>,
    info: &ImageInfo,
    params: &RenderParams,
    sink: &mut dyn ImageSink,
) -> Result<(), Error>;
```

## 8. Large-File Memory Model

### 8.1 Input

`DicomFile::open` defaults to `FileReadOption::ReadLargeOnDemand`, so large
values stay `FileWindow`s. The render path only calls `get_byte_range` /
`borrowed_range`, never `data()`, so a frame is not cached whole.

### 8.2 Peak

```text
render_into / render_region_into:
  peak ~= band_raw + band_output + sink_buffer + encoder_window
          + (encapsulated ? decoded_frame : 0)

render / render_with_info:
  peak ~= 4N + band_output + (encapsulated ? decoded_frame : 0)

render_frame_view:
  peak ~= the caller-owned FrameView data
          + band_output + sink_buffer + encoder_window
```

- `render_into` is independent of frame size; the 4N of `render()` is the
  display API contract.
- Encapsulated frames are still decoded whole; region rendering reduces
  output/encoding memory, not decode memory.
- `render_frame_into` falls back to whole-frame materialization for unaligned
  1-bit frames (one eighth of the 8-bit size).

### 8.3 Encoding

- `PngSink` no longer holds raw, compressed and container copies of the whole
  frame.
- `BmpSink` writes top-down and does not buffer a whole frame.
- `save` becomes streaming; `to_png` / `to_bmp` remain whole-frame
  convenience methods.

### 8.4 Lifetimes

- `DicomImage` holds the `TempFileSpill` keep-alive.
- `DecodedFrame` clones it when derived from a `DicomImage`.
- Public use derived from a `DicomFile` should go through `from_file`.

## 9. External Processing Flows

### 9.1 Display Domain

```rust
let image = DicomImage::open(path)?;
let mut rendered = image.render_with_info()?;
// rendered.info: photometric / window / frame / geometry ...
rendered.image.as_bytes_mut()[..] = ...; // custom processing
rendered.save("out.png")?;               // Deref to RawImage
```

### 9.2 Raw Sample Domain

```rust
let file = DicomFile::open_with_options(path, &ReadOptions::default())?;
let image = DicomImage::from_file(&file)?;

let decoded = image.decode_frame(0)?;
// decoded.reader().read_band(...) reads raw samples for custom processing
let processed = FrameView::new(layout, &buf)?;
let params = RenderParams::from_info(decoded.info());
let mut sink = PngSink::new(out);
render_frame_view(&processed, decoded.info(), &params, &mut sink)?;
```

### 9.3 Metadata

```rust
let info = image.info()?;   // common pixel/display fields
let ds = image.dataset();   // any tag
```

### 9.4 File Processing

Read with `ReadOptions` and lazy windows; process through `DecodedFrame` /
`RenderedImage`; export with `PngSink` / `BmpSink` / `RawImage::save`. Writing
back to DICOM still uses `PixelData` / `Transcoder` / `DicomFile::save`; this
design does not change that path.

## 10. Compatibility and Documentation

- All new APIs live under the `render` feature; `render()` keeps its
  signature.
- `RawImage` stays pure pixels and gains no metadata; print / icon / MPR are
  unaffected.
- `#[non_exhaustive]` on new structs and enums keeps later field/variant
  additions semver-compatible.
- Streaming `save` no longer downgrades an all-gray color image to a grayscale
  PNG (`to_png` keeps that optimization); streamed BMP is top-down while
  `to_bmp` stays bottom-up. Pixels are equivalent; the container
  representation differs.
- Update after implementation:
  - `docs/architecture.md` section 10 and D7 (replace "optional backend" with
    the actual structure);
  - the known limits in `docs/development-guide.md`;
  - the rendering section of `README.md`;
  - this file.

## 11. Design Review Record

| Finding | Fix |
|---|---|
| `ImageLayout` had only dimensions/format, so PNG could not choose grayscale vs RGB in `begin` | add a `color` field |
| `RenderParams` had no PALETTE COLOR table | add `palette`; make `PaletteLut` public |
| `render()` and `render_into` could diverge byte-wise | one band engine; `RawImageSink::band_target` provides zero-copy direct writes |
| 1-bit multi-frame bit offsets were not handled by band reads | whole-frame materialization when not byte-aligned; row reads when aligned |
| `DicomImage::open` dropped `DicomFile`, invalidating spill-backed windows | `from_file` + keep-alive; `DicomFile` gets a backing accessor |
| Region coordinate space was ambiguous | `rect` is in final output space; `origin` lives in `ImageLayout` |
| `RenderedImage` was read-only | add `DerefMut` |
| `PngSink` color choice was ambiguous | decided by `ImageLayout.color`; `PngSink::begin` writes IHDR from it |
| `BmpSink` and `to_bmp` would differ | streamed BMP is top-down; `to_bmp` stays bottom-up; documented |
| `render_frame_view` lacked a metadata carrier | pass `&ImageInfo` explicitly |
| A single row could exceed the band budget | `rows = max(1, ...)`; a single row still renders |
| 90/270 degree rotation of file sources needs the whole frame | `read_rect`/tile path, with the I/O cost documented |
| Sample widths above 32 bits | keep the existing typed error |
| The 4N of `render()` was undocumented | state that `render()` is the display API; large images use a sink or region |

## 12. Implementation Plan

Module layout after P2:

```text
render/
  mod.rs          facade: DicomImage, render_frame, free functions
  info.rs         ImageInfo, WindowSource
  frame.rs        FrameFormat, FrameLayout, FrameReader, Band, DecodedFrame
  sink.rs         ImageSink, ImageLayout, RawImageSink
  png.rs          PngSink, IdatWriter                 (P3)
  bmp.rs          BmpSink                             (P3)
  engine.rs       band engine, transform/scale, region (P2/P4)
  spatial.rs      existing SpatialTransform
  interpolation.rs, math.rs, geometry.rs, ...         existing
```

### P1: Metadata, Pull API, Lifetimes

**Scope.** Metadata snapshot, pull API and the spill keep-alive. The renderer
itself is not rewritten in this phase.

**API.**

- `ImageInfo`, `WindowSource`.
- `RenderedImage` (`Deref`/`DerefMut` to `RawImage`).
- `DicomImage::{dataset, info, render_with_info, from_file}`.
- `DicomFile` crate-visible backing accessor; `DicomImage` keep-alive field.
- `DecodedFrame` skeleton (`decode`, `decode_with_backing`, `info`, `reader`);
  its `FrameReader` may still materialize the frame until P2.
- `ImageSink::begin(info, layout)` signature.

**Internal.** `render_decoded` already resolves per-frame window/LUT options;
build `ImageInfo` from those same resolved values so a caller sees exactly what
was applied. `from_file` clones the dataset (Arc buffers) plus the backing;
`open` / `open_with_options` delegate to it. `render_with_info` renders the
current frame and attaches the matching info.

**Memory.** No new pixel copies; `ImageInfo` is a few hundred bytes.

**Tests.** `info()` against the dataset (top-level vs functional-group window,
VOI LUT, palette, color); deflate/stream spill lifetime; existing render bytes
unchanged.

**Exit.** `cargo test --workspace --all-features` and `-D warnings` clean;
no render byte changes.

### P2: Typed Input and Band Engine

**Scope.** Typed input, band engine and push API; migrate every photometric
path to it.

**API.**

- `FrameFormat` / `FrameLayout` / `FrameReader` / `Band` / `read_band` /
  `read_rect`.
- `DecodedFrame` fully wired to the internal `FrameCache`.
- `ImageSink` / `ImageLayout` / `ImageSink::band_target` / `RawImageSink`.
- `render_frame_into`, `DicomImage::{render_into, decode_frame}`.

**Internal.** Replace every `buffer.data()` read with `read_band`; the
grayscale `emit_rows`, RGB, YBR, palette and 32-bit loops become band
renderers. `render_pixel_rows` is replaced by the engine. `render()` becomes
`render_frame_into(..., RawImageSink)`. 1-bit unaligned frames use the
materialized fallback.

**Memory.** `O(band_bytes)` for input plus output; no whole-frame cache.

**Tests.** The byte-identical matrix; `CountingBuffer`; 1-bit / planar /
4:2:0; `read_rect`.

**Exit.** Byte-identical output; no `data()` on the pixel buffer; render
throughput within 10 percent of the current path (better is acceptable).

### P3: Streaming Export

**Scope.** Streaming PNG/BMP and streaming `save`.

**API.**

- `PngSink<W: Write>` with `IdatWriter`.
- `BmpSink<W: Write>` (top-down).
- `DicomImage::save` / `RawImage::save` switch to the streaming path;
  `render_png` convenience entry.

**Internal.** `begin` writes IHDR from `ImageLayout.color`; `row` converts
BGRA to grayscale or RGB and feeds `ZlibEncoder`; `IdatWriter` emits IDAT
chunks; `end` writes IEND. BMP uses a negative height so rows can stream.

**Memory.** `O(row + encoder window)`; no raw/compressed/container triple
buffer.

**Tests.** PNG decoded pixels equal `to_png`; BMP headers and orientation;
peak memory independent of frame size.

**Exit.** `save` peak bounded by the band budget plus encoder buffers; PNG/BMP
conformance tests.

### P4: Region and Rotation

**Scope.** Output-region rendering and 90/270 degree rotation of file sources.

**API.**

- `PixelRect` / `render_region_into`.
- `ImageLayout.origin` used by sinks that assemble tiles.
- `read_rect` in `FrameReader`.

**Internal.** Output geometry includes transform and scale; each output region
maps back to a source rectangle with global coordinates. 90/270 degree
rotation reads source columns through `read_rect`; a tile buffer bounds memory.

**Memory.** `O(tile)` plus the band budget.

**Tests.** Tiled output equals the whole image; rotation and bilinear edge
weights match; PNG tile decode-and-stitch.

**Exit.** Tiled output byte-identical to the full render; 90/270 documented
with its I/O cost.

## 13. Future Work

These items are outside the current scope. They are listed so the P1-P4
interfaces do not have to be redesigned later. Each item names the problem,
the proposed shape, why it is deferred, and the trigger that justifies it.

**Ordering.** P1 -> P2 -> P3 -> P4 is the required order. F1, F3 and F4 are
independent large efforts; F7 depends on P3; F5, F9 and F10 can follow P2.

### F1. 16-bit and floating-point output

**Problem.** The display pipeline is 8-bit; quantitative imaging and WSI need
native bit depth.

**Proposed shape.** `RowFormat::{Gray16, Rgba16, F32}` in `ImageLayout`;
`ImageSink::preferred_format()` negotiation; per-format row emitters in the
engine; 16-bit PNG in `PngSink`; a format-aware `ImageBuffer` enum or a
`RenderedImage16` for the pull path. `RawImage` stays 8-bit.

**Deferred because.** There is no consumer yet, and each format multiplies row
emitters and tests.

**Trigger.** Quantitative analysis or WSI support.

### F2. ICC color management

**Problem.** `(0028,2000)` is exposed but never applied; the renderer
currently does no color management.

**Proposed shape.** An optional `icc` feature using `lcms2` or `qcms`;
`RenderParams.icc: Option<IccProfile>`; an RGB row transform before the sink;
`ImageInfo` reports the profile presence. The output profile is written into
PNG `iCCP` when the sink supports it.

**Deferred because.** It adds a dependency and a color-policy decision.

**Trigger.** Color-critical display or print workflows.

### F3. Encapsulated streaming decode

**Problem.** A codec decodes a whole encapsulated frame into memory; region
rendering does not reduce that.

**Proposed shape.** Extend `Codec` with a frame-sink or temp-file output
(`decode_frame_to(src, frame, &mut dyn FrameSink)`), so `DecodedFrame` can
read bands from a `TempFileSpill`. Codecs advertise `supports_region` when
they can decode a rectangle.

**Deferred because.** It crosses into `radicom-codecs` and each codec's
capabilities.

**Trigger.** Multi-GB encapsulated frames.

### F4. WSI tile source

**Problem.** Whole-slide images store frames as tiles plus a total pixel
matrix; they are not a single frame.

**Proposed shape.** A `TileSource` / `TiledImage` with per-frame tile
geometry and `TotalPixelMatrixColumns/Rows`; `render_region` maps an output
region to the intersecting tiles and composes them. A separate module, not a
change to `DicomImage`.

**Deferred because.** It is pathology-specific and needs its own metadata
model.

**Trigger.** WSI support.

### F5. Multi-frame sequence API

**Problem.** The API renders one frame at a time and has no sequence sink.

**Proposed shape.** A `FrameSequence` iterator and
`render_sequence_into(frames, sink)`; `ImageSink` gains optional
`frame_begin`/`frame_end`; memory holds one frame at a time. An APNG/GIF
adapter can sit outside the crate.

**Deferred because.** No consumer needs it yet.

**Trigger.** Cine playback or 4D export.

### F6. Annotation and GSPS graphics

**Problem.** radicom composites DICOM overlays but does not rasterize vector
graphics (GSPS Graphic Annotation, text, ROI).

**Proposed shape.** A separate `graphics` module with `GraphicObject`
(polyline, text, ROI), a BGRA rasterizer, and GSPS/SR mapping. It runs after
the pixel sink and is not part of the pixel pipeline.

**Deferred because.** Fonts and text layout bring optional dependencies.

**Trigger.** Viewer annotations.

### F7. `radicom-image` adapter

**Problem.** Users may want `image`-crate types or encoders without writing a
sink.

**Proposed shape.** An optional crate like `radicom-codecs`: `RgbaSink`,
`From<RenderedImage> for RgbaImage`, and `image`-crate encoders (JPEG, WebP,
TIFF). It implements `ImageSink` and defines no new core interface.

**Deferred because.** It adds the `image` dependency.

**Trigger.** Ecosystem interop demand.

### F8. GPU / zero-copy sink

**Problem.** Windowing and upload run on the CPU.

**Proposed shape.** `ImageSink` already accepts rows, so a GPU sink can upload
per band from a user crate. A `RenderBackend` trait that replaces windowing
with shaders is only worth adding if CPU render becomes the bottleneck.

**Deferred because.** No backend exists.

**Trigger.** Interactive large-image viewing.

### F9. Cancellation and progress

**Problem.** A long render cannot be cancelled and reports no progress.

**Proposed shape.** `RenderControl` with an atomic cancel flag and a progress
callback; `render_into_with_control`; an async wrapper in the server layer.

**Deferred because.** No consumer needs it yet.

**Trigger.** Server-side or interactive rendering.

### F10. Cache policy

**Problem.** `DicomImage` caches one decoded encapsulated frame with no
policy.

**Proposed shape.** `CachePolicy::{None, DecodedFrame, AllFrames}`, a memory
budget, and `clear_cache`; configurable per `DicomImage`.

**Deferred because.** The current one-frame cache is sufficient for single
frame workflows.

**Trigger.** Cine or multi-frame series.

### F11. DICOM write-back

**Problem.** A processed `RenderedImage` cannot be saved as DICOM.

**Proposed shape.** A Secondary Capture builder from `RenderedImage` /
`RawImage`, using the existing `PixelData` / `Transcoder` / `DicomFile::save`
path. It is dataset construction, not rendering, and lives outside this
module.

**Deferred because.** It is a separate feature with its own SOP-class
decisions.

**Trigger.** Export of processed images.

### F12. SIMD and encoder performance

**Problem.** Windowing and zlib are scalar.

**Proposed shape.** SIMD row kernels, adaptive PNG filters, parallel deflate,
memory-mapped input, and a faster `read_rect`. Only after benchmarks show the
need.

**Deferred because.** The current scalar path is fast enough for normal
frames; guessing at optimizations is premature.

**Trigger.** A measured regression or a large-image requirement.

## 14. Test Plan

1. **Byte-identical matrix:** Mono 8/16/32, RGB, YBR 444/422/420, Palette x
   transform (0/90/180/270, flip, pan) x scale x overlay, compared byte by byte
   with the existing `render_frame`.
2. **Read budget:** wrap the pixel buffer in a `CountingBuffer` and assert each
   band reads at most `band_bytes` and `data()` is never called.
3. **Large file:** a synthetic sparse file or a custom `ByteBuffer` proves peak
   memory does not grow with frame size.
4. **Region:** tile the image, render each tile, reassemble, and compare with
   `render_into`; the same for decoded PNG tiles.
5. **1-bit / planar / 4:2:0:** bit offsets, segmented bands, odd dimensions.
6. **Lifetimes:** after `DicomFile` is dropped in a deflate-spill or
   stream-spool scenario, `DicomImage` / `DecodedFrame` still read correctly.
7. **Error propagation:** a sink error in `row`/`end` aborts the render; a
   truncated file returns `ReaderError::Eof`.
8. **Benchmarks:** 512x512, 4096x4096 and 10000x10000 render and PNG
   throughput; record peak RSS.
9. **Documentation examples:** the `render_frame_view` external-preprocessing
   example compiles and runs.

## 15. Limits and Risks

- **Encapsulated frames are decoded whole.** A codec decodes into memory, and
  region rendering only saves output memory. Supporting huge encapsulated
  frames would require codec output to a temp file, which is separate work.
- **90/270 degree rotation of file sources:** `read_rect` reads columns row by
  row and produces many small I/Os; for large frames, materialize the frame or
  use tiles. Performance depends on the storage.
- **`render()` is still 4N.** This is the display API contract and must be
  documented.
- **PNG container bytes:** streamed IDAT chunk boundaries may differ from
  `to_png`; pixel equality is the test contract, not container bytes.
- **Keep-alive misuse:** callers of `from_dataset` must still keep the backing
  alive; documentation and `from_file` are the main defenses.
- **Band engine vs old path byte differences:** fusing transform/scale is the
  largest risk. Keep the old path as the reference implementation in the test
  matrix; any mismatch is a defect.

## 16. Default Decisions

- The first stage of `RowFormat` has only `Bgra8`; `#[non_exhaustive]` reserves
  room for more.
- `band_bytes` defaults to 8 MiB and is configurable.
- `render_region_into` covers output tiling only; input region reads are out of
  scope except for `read_rect`'s column reads.
- `radicom-image` is not part of this work.
- `ImageInfo` includes geometry and SOP Instance UID.
- Unaligned 1-bit frames fall back to whole-frame materialization; every other
  format is band-based.
