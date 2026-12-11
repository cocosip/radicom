# radicom Image Pipeline and Large-File Rendering Design

> Status: design; P1-P4 implemented; scope narrowed after comparing fo-dicom 5 imaging
> Date: 2026-12-11 (revised after implementation review)
> Scope: the `render` feature of `crates/radicom`
> Reference: fo-dicom 5 `DicomImage` / `IPixelData` / `IImage` / `IImageManager`

## 1. Background and Current Problems

The current render entry points are `render_frame`, `render_grayscale_frame`,
`render_frame_with_overlays` and `DicomImage::render`. They all return a
`RawImage` (BGRA32, owned, whole frame). That is fine for a 512x512 CT, but
external consumers and large files expose four problems.

1. **The output structure is too narrow.** `RawImage` is always 8-bit BGRA32 and
   must exist as a whole frame (`crates/radicom/src/render/mod.rs:1011`). A
   16-bit grayscale frame is expanded to four bytes per pixel, and transform and
   scale each allocate another full frame (`render/spatial.rs:76`,
   `render/mod.rs:1126`).
2. **There is no typed input structure.** Every photometric/bit-depth renderer
   re-parses `bits_allocated`, `bits_stored`, `high_bit`, planar configuration
   and sample layout, and none of them can read a frame by band.
3. **Large files are materialized.** The grayscale path calls `buffer.data()`
   (`render/mod.rs:1482`), and `FileWindow::data()` reads and caches the whole
   frame (`model/buffer.rs:857`). PNG/BMP export holds the full BGRA frame,
   a scanline buffer, the compressed stream and the PNG container at once
   (`render/mod.rs:1152`, `:1237`).
4. **External code cannot get metadata or a processable image value.**
   `render()` returns pixels only: no photometric interpretation, window,
   frame index or geometry. Consumers cannot preprocess raw samples and hand
   them back to the renderer.

Large-file *lifetimes* do not need new machinery. A value window owns its own
open `Arc<File>`, so dropping the `DicomFile` — which `DicomImage::open` does at
`render/mod.rs:1965` — cannot invalidate a later read; the temp spill path may
be unlinked while the open handle keeps serving bytes. §5.6 records the reasoning
and the regression test that locks it in.

## 2. Goals and Non-Goals

### Goals

- Expose an image value plus metadata; consumers can process either display
  pixels or raw samples.
- Read and render native uncompressed large frames band by band, with peak
  memory independent of frame size.
- Keep `render() -> RawImage` compatible; print / icon / MPR paths are
  unaffected.
- Add no dependency (streaming PNG keeps using `flate2`).
- Keep the core interface small and extensible: platform/format adapters sit
  outside the core, as `fo-dicom.Imaging.*` does for `IImage`.

### Non-Goals

- Replacing a general-purpose image library: ICC color management, WSI tile
  composition, GSPS/SR annotation rasterization and GPU backends are outside the
  core roadmap. The experimental in-core modules that exist for the first three
  (`render::icc`, `render::tiled`, `graphics`) are not a commitment.
- Streaming decode of encapsulated frames (JPEG/JPEG 2000/HTJ2K, etc.) as a core
  renderer: codecs decode whole frames, and `Codec::decode_frame_to` is only an
  opt-in spooling capability that lives in `radicom-codecs`.
- 16-bit or floating-point output as a core display requirement. Optional source
  precision exists, but high-precision transform/scale is not a core goal.
- A concrete GPU or platform image backend; the core keeps a row sink.
- SIMD/parallel-deflate work without a measured need.
- The `print` FilmBox canvas remains a single full-frame image; it is not part
  of the `DicomImage` work here.

### 2.1 fo-dicom comparison

fo-dicom 5 keeps imaging intentionally small ([image rendering](https://fo-dicom.github.io/dev/v5/usage/image_rendering.html));
WSI composition is third-party (for example WSILIB):

| fo-dicom | radicom equivalent | Decision |
|---|---|---|
| `DicomImage.RenderImage(frame)` | `DicomImage::render_into` + `ImageSink` | core |
| `IImage` abstraction, `RawImage` default, platform implementations outside core (`ImageSharp`, Desktop) | `ImageSink`/`RowTarget` + optional `radicom-image` | core abstraction; adapter outside |
| rendering options (VOI/LUT/color map) | `GrayscaleRenderOptions`, overlays, colormap | core |
| `CompositeGraphic` / `DrawGraphics` on the platform image | `graphics` rasterizer | experimental in-core module; no separate feature, not a commitment |
| codecs package separate | `radicom-codecs` | external |
| no WSI composition (third-party WSILIB) | experimental `render::tiled` | experimental in-core module; no separate feature, not a commitment |
| no ICC engine | optional `render::icc` | experimental in-core helper; no external engine, no separate feature |
| no 16-bit/float display abstraction | `RenderedImage16` | in core (source precision); high-precision transform/scale out of scope |

### 2.2 Capability status

| Capability | Status |
|---|---|
| Metadata snapshot (`ImageInfo`) | P1 (implemented) |
| Pull API (`RenderedImage`, `DecodedFrame`) | P1 / P2 (implemented) |
| Typed input (`FrameReader`, `FrameLayout`) | P2 (implemented) |
| Push API (`ImageSink`, `RawImageSink`) | P2 (implemented) |
| Band render (identity output) | P2 (implemented) |
| Fused transform/scale in the band loop | P4 (implemented) |
| Streaming PNG/BMP (`PngSink`, `BmpSink`) | P3 (implemented) |
| Region/tile rendering (`render_region_into`) | P4 (implemented; identity regions read the rectangle, every other geometry is banded) |
| 16-bit / float output | In core under `render` (source precision; high-precision transform/scale out of scope) |
| ICC color management | In-core experimental module (`render::icc`; no separate feature) |
| Encapsulated streaming decode | Core interface only; codecs external |
| WSI tile source | In-core experimental module (`render::tiled`; no separate feature) |
| Multi-frame sequence API | Implemented |
| Annotation / GSPS graphics | In-core experimental module (`graphics`; no separate feature) plus adapter/consumer |
| `radicom-image` adapter | Implemented as optional crate |
| GPU / zero-copy sink | Out of core; `RowSink` only |
| Cancellation and progress | Implemented |
| Cache policy | Implemented |
| DICOM write-back | In-core experimental module (`secondary_capture`; no separate feature); not part of the pixel pipeline |
| SIMD / encoder performance | Removed; only adaptive PNG filter kept |

## 3. Relation to fo-dicom

| fo-dicom 5 | This design | Notes |
|---|---|---|
| `DicomImage` | `DicomImage` + `ImageInfo` | keep the facade, add metadata |
| `IPixelData` family | `FrameFormat` / `FrameLayout` / `FrameReader` / `DecodedFrame` | typed input, band reads; 1-bit normalised to one byte per sample |
| `IImage` | `ImageSink` (push) + `RenderedImage` (pull) | row-oriented output; transform/flip/rotate move from the image object into the engine |
| `IImageManager` + `IServiceCollectionExtension.AddImageManager<T>()` | none; a sink is passed directly | a sink is a value, so no DI or registry is needed |
| `ILUT` | `GrayscaleRenderOptions` + `VoiLut` / `ModalityLut` | radicom has no composite-LUT trait; the stage order lives in `GrayscaleRenderOptions::map` |
| `ImageGraphic` | `IPixelData.Render` → band engine | fo-dicom renders into `IImage.Pixels`; radicom renders into sink rows |
| `IImage.DrawGraphics` | not ported | overlays are already composited at the pixel level; there is no CompositeGraphic |
| `CacheType` | decoded-frame cache + parsed LUT cache | no display cache |
| `fo-dicom.Imaging.ImageSharp` | optional `radicom-image` (later) | implements `ImageSink` / `From<RenderedImage>` only |

One semantic difference is deliberate. fo-dicom calls `IPixelData.Rescale(scale)`
on raw samples *before* the LUT, and applies flip/rotation inside
`IImage.Render`; radicom applies window/LUT → colormap → overlay → transform →
scale in the display domain. Byte compatibility is defined against radicom's
current order, not fo-dicom's.

### 3.1 Default implementation vs adapter package

The default image implementation stays in `radicom` under the `render`
feature:

- `RawImage` (existing) and `RawImageSink`;
- `PngSink` and `BmpSink` with hand-written encoders (`flate2` only);
- no external image dependency.

`radicom-image` is implemented as an optional workspace crate, not a dependency
of `radicom` (`radicom` never depends on it). It depends on `radicom` (with
`render`) and `image` 0.25, converts radicom's BGRA and 16-bit output into
`image` buffers, wraps `image::imageops` rotate/resize/crop, encodes in memory,
and implements `ImageSink` through `RgbaSink`. It defines no new core interface
and is an adapter, never the default renderer.

## 4. Architecture

Three layers: structural, rendering, output. Data flow:

```text
DicomFile (lazy FileWindow / spilled backing)
  -> DicomImage::decode_frame()
       -> DecodedFrame / FrameReader         structural: band reads, no whole-frame data()
            -> render_frame_into()           rendering: window/LUT/color/overlay/transform/scale
                 -> ImageSink                output: RawImageSink / PngSink / BmpSink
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

#[non_exhaustive]
pub struct FrameLayout {
    pub width: u32,
    pub height: u32,
    pub format: FrameFormat,
    pub depth: BitDepth,
    pub samples: u16,
    pub planar: bool,
}

impl FrameLayout {
    /// Validates the format/samples/planar/depth combination.
    pub fn new(
        width: u32,
        height: u32,
        format: FrameFormat,
        depth: BitDepth,
        samples: u16,
        planar: bool,
    ) -> Result<Self, Error>;

    /// Bytes per row in the reader's normalised band representation.
    pub fn band_row_bytes(&self) -> usize;
}
```

`BitDepth` reuses `render::BitDepth`. `format` decides the byte layout of a
band, so renderers no longer re-derive it from the photometric interpretation.

`FrameLayout::new` rejects invalid combinations instead of letting each
renderer guess:

- zero width or height;
- `BitsAllocated` outside 1/8/16/32;
- `Mono`/`Palette` with `samples != 1`;
- `Rgb`/`YbrFull` with `samples != 3`;
- `Ybr422`/`YbrPartial422` with `samples != 3`, `planar == true` (4:2:2 is
  defined interleaved) or an odd width (the stored layout is per-pixel-pair
  groups);
- `Ybr420` with `samples != 3` (4:2:0 is always stored as Y/Cb/Cr planes) or an
  odd width (the last chroma pair's shared luma column would be ambiguous, so a
  band read and a rectangle read could slice the planes differently);
- `planar == true` for `Mono`/`Palette`;
- a colour format (`Rgb`, `YbrFull`, `Ybr422`/`YbrPartial422`, `Ybr420`,
  `Palette`) with `BitsAllocated` other than 8 or 16; `Mono` accepts 1/8/16/32.

### 5.2 FrameReader

```rust
pub struct FrameReader {
    /// Exactly one frame, as `PixelData::get_frame` returns it.
    frame: SharedBuffer,
    layout: FrameLayout,
    /// Multi-frame Single Bit Secondary Capture packs MSB first.
    single_bit_msb_first: bool,
}

impl FrameReader {
    /// Wraps one frame buffer. `frame` must already be frame-scoped.
    pub fn new(frame: SharedBuffer, layout: FrameLayout) -> Self;
    pub fn with_single_bit_msb_first(self, msb_first: bool) -> Self;
    pub fn layout(&self) -> &FrameLayout;
    /// Reads one band of source rows.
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
- **The frame buffer is already frame-scoped.** `PixelData::get_frame` validates
  the frame index, checks the length, splits multi-frame data and re-aligns a
  1-bit frame that starts mid-byte; `FrameReader` never repeats that work.
- **Normalised representation.** A band is native little-endian bytes, except
  that `BitsAllocated == 1` samples are expanded to one byte per sample (0 or
  1). `FrameView` uses the same representation, so processed samples can be fed
  straight back to the engine.
- **Split band ranges by format:**
  - `Mono`, interleaved `Rgb`, `YbrFull`, `Ybr422`: one range;
  - planar `Rgb` / `YbrFull`: three ranges;
  - `Ybr420`: luma plus two chroma planes; the chroma row count is
    `ceil((y0+rows)/2) - y0/2`, which equals `ceil(rows/2)` only for an even
    `y0`;
  - `Palette`: one index range.
- **1-bit:** a band is unpacked from the covering packed bytes with
  `single_bit_msb_first` selecting the bit order. Only the band's bytes are read
  and expanded, never the whole frame. The same SOP-class bit order decides how
  `PixelData::get_frame` re-aligns a frame that starts mid-byte, so the reader
  and the frame splitter cannot disagree.
- **Fallback:** none. Every format is band-based; 1-bit expansion changes the
  band size, not the memory model.
- `read_rect` for file sources can only read column ranges row by row. It uses
  bounded memory but performs many small reads for 90/270 degree rotation
  (see §15). 4:2:2 rectangles need an even `x`/`width`; 4:2:0 needs an even
  `x`/`y`.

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
    pub fn info(&self) -> &ImageInfo;
    pub fn reader(&self) -> &FrameReader;
}
```

- `DecodedFrame::info` describes the **decoded** frame: its photometric
  interpretation and transfer syntax are the decoded ones, which may differ from
  the source dataset (`DicomImage::info`).
- The decoded frame's buffer is `SharedBuffer`-owned, so dropping the source
  dataset or file does not invalidate the reader.
- `DicomImage::decode_frame` reuses the internal `FrameCache` so an encapsulated
  frame is not decoded twice.
- There is no backing/keep-alive parameter; see §5.6.

### 5.4 Public FrameView

```rust
pub struct FrameView<'a> {
    data: &'a [u8],
    layout: FrameLayout,
}

impl<'a> FrameView<'a> {
    /// `data` is one frame in the reader's normalised representation.
    pub fn new(layout: FrameLayout, data: &'a [u8]) -> Result<Self, Error>;
    pub fn layout(&self) -> &FrameLayout;
    /// A row exists only for row-addressable layouts (interleaved `Mono`/`Rgb`/
    /// `YbrFull`, `Palette`, and expanded 1-bit). Planar, 4:2:2 and 4:2:0
    /// layouts return a typed error; use `raw()` or a `FrameReader`.
    pub fn row(&self, y: u32) -> Result<&'a [u8], Error>;
    pub fn raw(&self) -> &'a [u8];
}
```

`FrameView` represents only a contiguous in-memory frame, avoiding the
self-referential `Cow` lifetime trap. Its byte length must match
`FrameLayout::frame_len_bytes` (planar frames are three planes, and 4:2:0 adds
the two chroma planes); `new` rejects a short or over-long buffer. `row()` exists
only for row-addressable layouts; planar, 4:2:2 and 4:2:0 all return a typed
error. Raw access to a `DecodedFrame` goes through `reader().read_band()`.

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
    pub depth: BitDepth,
    pub planar: bool,
    pub transfer_syntax: Arc<TransferSyntax>,
    /// Applied rescale for monochrome images without a modality LUT.
    pub rescale: Option<(f64, f64)>,
    /// True when a Modality LUT Sequence replaces the rescale.
    pub modality_lut: bool,
    /// The window when a window function is applied. `None` for a VOI LUT
    /// table, for colour output, and when the window is derived from pixels
    /// (`WindowSource::Auto`, only resolved by `render_with_info`).
    pub window: Option<(f64, f64)>,
    pub window_source: WindowSource,
    pub voi_function: VoiFunction,
    /// Polarity actually applied: the photometric interpretation, XOR the
    /// caller's override in `render_with_info`.
    pub invert: bool,
    pub geometry: Option<FrameGeometry>,
    pub sop_instance_uid: Option<String>,
}

#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowSource {
    /// Caller override (the window was set explicitly).
    Explicit,
    /// A VOI LUT Sequence replaced the window function.
    VoiLut,
    /// Top-level Window Center/Width.
    Dataset,
    /// Per-frame functional-group Window Center/Width.
    FunctionalGroup,
    /// Smallest/Largest Image Pixel Value.
    ImagePixelValue,
    /// No tag supplied a window; the renderer derives min/max from pixels.
    Auto,
    /// Not applicable (colour output).
    None,
}

impl ImageInfo {
    /// Resolves metadata from a dataset and frame index. Never reads pixels:
    /// a missing window reports `window: None` with `WindowSource::Auto`.
    pub fn from_dataset(dataset: &Dataset, frame: u32) -> Result<ImageInfo, Error>;
}
```

`ImageInfo` is a snapshot of **source** metadata plus the display settings
resolved from tags. It deliberately does not carry patient/study/series tags;
`DicomImage::dataset()` is the escape hatch for the full tag set. A missing
geometry is `None`, not an `info()` error.

`render_with_info` reports the window actually applied: an automatic min/max
window appears as `window: Some(..)` with `WindowSource::Auto`, an override as
`Some(..)` with `Explicit`, and a VOI LUT as `None` with `VoiLut`. `info()` alone
cannot do that without reading pixels, which is why it never does.

### 5.6 Lifetime

- A `SharedBuffer` owns everything it needs. A `FileWindow` holds an `Arc<File>`
  (`model/buffer.rs:739`), so deleting the source path (or dropping the
  `DicomFile`) does not invalidate a window; this is verified by a regression
  test that renders after the source file is removed.
- `DicomImage` therefore needs no `keep_alive` field, `DicomFile` needs no
  backing accessor, and `DecodedFrame` needs no `decode_with_backing`. All three
  were removed from the design after verification.
- `from_dataset(&Dataset)` clones the dataset (its buffers are `Arc`), so it has
  no extra lifetime requirement. `DicomImage::open` may drop the `DicomFile`
  immediately.
- Cleanup note: on a platform that refuses to delete a file with open handles,
  a temp spill path can outlive the instance; that is a cleanup concern, not a
  read-correctness one.

## 6. Rendering Layer

### 6.1 RenderParams

```rust
#[non_exhaustive]
pub struct RenderParams {
    /// Window/LUT state, including the VOI and modality LUT tables.
    pub grayscale: GrayscaleRenderOptions,
    /// Palette for PALETTE COLOR input; `from_dataset` resolves it.
    pub palette: Option<Arc<PaletteLut>>,
    pub colormap: Option<ColorTable>,
    /// Overlay planes preloaded for this frame (already filtered by the frame
    /// range and `OverlayType`).
    pub overlays: Vec<RenderOverlay>,
    pub overlay_color: Color32,
    pub transform: SpatialTransform,
    /// Output scale applied after the transform (the `DicomImage::set_scale`
    /// value; `SpatialTransform::scale` is applied first when both are set).
    pub scale: f64,
    /// Per-band memory budget, 8 MiB by default.
    pub band_bytes: usize,
    /// Provenance of the resolved window, copied into `sink.begin` metadata.
    pub window_source: WindowSource,
}

#[non_exhaustive]
pub struct RenderOverlay {
    /// Top-left position in the source frame (0-based).
    pub origin: (i32, i32),
    pub rows: u32,
    pub columns: u32,
    /// Packed 1-bit plane, LSB first, as `OverlayData::load_frame` returns it.
    pub bits: SharedBuffer,
}

impl RenderParams {
    /// Resolves every field from the dataset and frame, including the automatic
    /// min/max window, the LUT tables, the palette, overlays and the colour map.
    pub fn from_dataset(dataset: &Dataset, frame: u32) -> Result<Self, Error>;

    /// Builds params from a metadata snapshot. `ImageInfo` carries no LUT
    /// tables or palette, so callers pass `palette` and (for LUT-based images)
    /// use `from_dataset` instead.
    pub fn from_info(info: &ImageInfo) -> Self;
}
```

`GrayscaleRenderOptions` is embedded rather than copied: it already owns the
VOI/modality LUT tables and the exact `map` implementation, so the engine and
`ImageInfo` cannot drift apart.

`RenderOverlay` decouples the engine from `OverlayData`'s dataset handle:
`RenderParams::from_dataset` and `engine::load_overlays` preload the planes
once, so the band loop never touches the dataset.

### 6.2 Band Engine

```rust
pub fn render_frame_into(
    reader: &FrameReader,
    info: &ImageInfo,
    params: &RenderParams,
    sink: &mut dyn ImageSink,
) -> Result<(), Error>;
```

Bands partition **output rows**, so tile boundaries and sink writes never
overlap:

```text
layout = output_layout(info, params)          // transform + scale
sink.begin(info.with_render_state(params), layout)
for band in output_rows(layout.height, rows_by_budget(params.band_bytes)):
    source range = source_rows_for(band, info, params)   // rotation/flip/pan/scale
    band = reader.read_band(source.y0, source.rows, &mut scratch)
    tile = render source rows into BGRA (window/LUT/colormap/overlay)
    resample tile -> band output rows (0/1/2 sequential scales)
    if let Some((target, stride)) = sink.band_target(band.y0, band.rows) {
        write rows into target
    } else {
        for row in band.rows { sink.row(y, row) }
    }
sink.end()
```

- `rows_by_budget` covers the source raw band, the rendered BGRA tile (two
  source rows per scaled output row, plus one row of overlap) and the output
  band: `rows = max(1, band_bytes / (raw_row + tile_rows_per_out_row * bgra_row
  + output_row))`.
- Bands are rendered serially today: the engine has no `std::thread::scope`, and
  only the `#[cfg(test)]` whole-frame reference splits rows across threads.
  Band-parallel rendering is deferred until a benchmark shows the need
  (`benches/core.rs` carries the 512×512 and 4096×4096 render and PNG cases). The
  row API keeps the sink free of a `Send` bound or lock.
- Overlay, colormap and invert order matches `render_decoded`
  (`render/mod.rs:2161-2183`) exactly.
- `ImageSink::band_target` takes **output** rows, so it stays valid with scale
  and rotation; `RawImageSink` implements it and `PngSink` returns `None`.
- The engine writes `sink.begin` an info whose window/rescale/invert/voi fields
  are copied from `params`, so the metadata always describes the pixels.
- P2 banded only the identity layout and reused the whole-frame
  `SpatialTransform::apply_to` / `RawImage::scaled` operators for everything
  else. P4 (`render/fused.rs`) runs those operators per band: the output band is
  mapped back through both scale stages and the rotation/flip/pan inverse, the
  source rectangle it needs is read with `read_rect`, and the band is resampled
  with the same grid, the same expression and the same truncating cast, so the
  bytes are unchanged. The whole-frame operators stay as the test reference.

### 6.3 Transform and Scale

- The display-domain order is fixed: window/LUT → colormap → overlay →
  transform → scale.
- Scale resamples the **rendered BGRA tile**, not raw samples: `bilinear_bgra32`
  is a display-domain filter (`interpolation.rs:100`), and interpolating raw
  samples before windowing changes the output.
- Global output coordinates take part in the weights, so a tile render matches a
  whole-image render (`x * (inputWidth-1)/(outputWidth-1)` on the global grid).
- Pan is applied on the rotated/flipped grid and rounded to integer pixels as in
  `SpatialTransform::apply_to`; the inverse of rotation/flip/pan selects the
  source coordinate before sampling.
- `SpatialTransform::scale` and `RenderParams::scale` are applied in that order
  when both differ from 1. Two sequential bilinear passes are not equal to one
  fused pass, so the engine runs both; each output pixel still depends on a
  bounded source neighbourhood, which keeps the tiling exact.
- 90/270 degree rotation: output rows correspond to source columns, so one band
  reads a source **column** band (a rect of `band_rows` columns by all the rows
  the output columns need) through `read_rect`, then transposes it. A 4:2:2 or
  4:2:0 source rectangle is widened to the even boundaries `read_rect` requires;
  the extra samples are never sampled.
- Overlays are composited in source coordinates, before the transform, exactly
  as the whole-frame path does: a band renders its source rectangle through the
  identity engine with the overlay planes shifted into the rectangle's local
  coordinates.
- The identity layout still streams source bands directly (no mapping, no
  resample); a transform or scale goes through `render/fused.rs`.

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
- Tiled renders use global coordinates for sampling so tile edges match the
  whole-image result.
- Identity geometry (no transform, scale or overlay) reads only the requested
  rectangle through `read_rect`. Every other geometry runs the fused band loop
  on the region's output rows, so a tile costs one band of its own source
  rectangle instead of a whole frame; bytes still match the whole-image result.
  A one-pixel region is the narrowest case and is tested against the cropped
  whole render.

## 7. Output Layer

### 7.1 ImageSink and ImageLayout

```rust
#[non_exhaustive]
pub enum RowFormat {
    Bgra8,
    /// One little-endian u16 per pixel: 16-bit display luminance.
    Gray16,
    /// Four little-endian u16 per pixel: R, G, B, A.
    Rgba16,
    /// Four little-endian f32 per pixel: R, G, B, A in 0..=1.
    F32,
}

#[non_exhaustive]
pub struct ImageLayout {
    pub width: u32,
    pub height: u32,
    /// Region origin in the final output image; `(0, 0)` for a whole frame.
    pub origin: (u32, u32),
    pub format: RowFormat,
    /// Whether the output pixels are colour: true for palette/RGB/YBR, for an
    /// output colormap, and for any overlay composited on this frame. A plain
    /// grayscale render is false.
    pub color: bool,
}

pub trait ImageSink {
    /// The format this sink prefers; the default is `Bgra8`.
    fn preferred_format(&self) -> RowFormat;
    fn begin(&mut self, info: &ImageInfo, layout: ImageLayout) -> Result<(), Error>;
    fn row(&mut self, y: u32, row: &[u8]) -> Result<(), Error>;
    fn end(&mut self) -> Result<(), Error>;

    /// Sequence frame boundaries (default no-op).
    fn frame_begin(&mut self, info: &ImageInfo, layout: ImageLayout) -> Result<(), Error>;
    fn frame_end(&mut self) -> Result<(), Error>;

    /// Optional zero-copy target for an output row band: `(row range, stride in
    /// bytes)`. When `Some`, the engine writes directly and does not call
    /// `row`; bands are disjoint so no row is written twice.
    fn band_target(&mut self, _y0: u32, _rows: u32) -> Option<(&mut [u8], usize)> {
        None
    }
}
```

`ImageLayout.width/height` are **output region** dimensions;
`ImageInfo.width/height` are **source frame** dimensions. They differ after
transform and scale, and the documentation must say so.

`ImageSink` errors abort the render: the engine stops calling the sink after the
first error, `end` is not called, and a partially written file is left as is.
Sinks document whether they write a trailer on `Drop` (none do).

### 7.2 Built-in Sinks

- `RawImageSink`: `new(&mut RawImage)` for a whole frame or
  `with_origin(&mut RawImage, origin)` for a region; `band_target` returns the
  matching output rows; this is the default whole-frame path.
- `PngSink<W: Write>`: `new(writer)` or `with_format(writer, format)`. `begin`
  writes IHDR from the format and `layout.color`; `row` converts the negotiated
  row (8-bit BGRA to grayscale/RGB, or 16-bit samples to big-endian) and feeds a
  `ZlibEncoder`; each row picks the smallest PNG filter (None, Sub or Up) before
  compression; `IdatWriter` emits IDAT chunks; `end` writes IEND. 16-bit
  grayscale/RGBA PNGs are supported; `F32` is rejected.
- `BmpSink<W: Write>`: `new(writer)`, streamed output with a negative height
  (top-down), so no whole frame is buffered.
- `RawImage::save`, `to_png` and `to_bmp` keep their current whole-frame
  behaviour, including `to_png`'s grayscale downgrade for all-grey output; a
  streaming save cannot inspect the whole frame before writing IHDR.
- `DicomImage::save` streams and takes the PNG colour type from the
  `ImageLayout.color` the render already knows. `RenderedImage::save` carries no
  layout, so it scans the pixels (`image_has_colour`) and picks RGB when any
  pixel is not grey; the two can differ for a grayscale image with a colormap or
  overlay, where the layout says colour but every emitted pixel may be grey.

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
`info.width/height` are source dimensions while `image.width()/height()` are
output dimensions; code that needs both must not assume they match.

For 16-bit/float pull output:

```rust
#[non_exhaustive]
pub struct RenderedImage16 {
    pub info: ImageInfo,
    pub width: u32,
    pub height: u32,
    pub format: RowFormat,
    pub bytes: Vec<u8>,
}

impl RenderedImage16 {
    pub fn to_png(&self) -> Result<Vec<u8>, Error>;
    pub fn save(&self, path: impl AsRef<Path>) -> Result<(), Error>;
}
```

### 7.4 DicomImage API

```rust
impl DicomImage {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, Error>;
    pub fn open_with_options(path: impl AsRef<Path>, options: &ReadOptions)
        -> Result<Self, Error>;
    pub fn from_dataset(dataset: &Dataset) -> Result<Self, Error>;

    pub fn dataset(&self) -> &Dataset;
    pub fn info(&self) -> Result<ImageInfo, Error>;

    /// Compatibility path: full frame, 4N bytes.
    pub fn render(&self) -> Result<RawImage, Error>;
    pub fn render_with_info(&self) -> Result<RenderedImage, Error>;
    pub fn render_into(&self, sink: &mut dyn ImageSink) -> Result<(), Error>;
    pub fn render_into_with_control(&self, sink: &mut dyn ImageSink,
        control: &RenderControl) -> Result<(), Error>;
    pub fn render_region_into(&self, rect: PixelRect, sink: &mut dyn ImageSink)
        -> Result<(), Error>;
    pub fn render16(&self, format: RowFormat) -> Result<RenderedImage16, Error>;

    pub fn decode_frame(&self, frame: u32) -> Result<DecodedFrame, Error>;
    pub fn set_cache_policy(&mut self, policy: CachePolicy) -> &mut Self;
    pub fn set_cache_budget(&mut self, bytes: usize) -> &mut Self;
    pub fn clear_cache(&self);
    pub fn frames(&self) -> FrameSequence<'_>;
    pub fn render_sequence_into(&self, frames: impl IntoIterator<Item = u32>,
        sink: &mut dyn ImageSink) -> Result<(), Error>;
    /// Streaming export (P3); `render()` stays the whole-frame pull API.
    pub fn save(&self, path: impl AsRef<Path>) -> Result<(), Error>;
}
```

Free functions keep their signatures and gain siblings:

```rust
pub fn render_frame(dataset: &Dataset, frame: u32) -> Result<RawImage, Error>;
pub fn render_frame_into(
    reader: &FrameReader,
    info: &ImageInfo,
    params: &RenderParams,
    sink: &mut dyn ImageSink,
) -> Result<(), Error>;
pub fn render_frame_into_with_control(reader: &FrameReader, info: &ImageInfo,
    params: &RenderParams, sink: &mut dyn ImageSink, control: &RenderControl)
    -> Result<(), Error>;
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
  peak ~= source_band + rendered_tile + output_band + sink_buffer
          + encoder_window + (encapsulated ? decoded_frame : 0)

render / render_with_info:
  peak ~= 4N + rendered_tile + (encapsulated ? decoded_frame : 0)

render_frame_view:
  peak ~= the caller-owned FrameView data
          + rendered_tile + output_band + sink_buffer + encoder_window
```

- `render_into` is independent of frame size; the 4N of `render()` is the
  display API contract.
- With a transform or scale, P4 runs the fused band loop: an output band reads
  only the source rectangle it maps to, so the peak stays `O(band)`; the identity
  path still streams source bands directly. The P2 whole-frame fallback is gone.
- Encapsulated frames are still decoded whole; region rendering reduces
  output/encoding memory, not decode memory.
- 1-bit frames are expanded per band only, never whole.
- An automatic window is resolved before the band render by reading bands
  (`GrayscaleRenderOptions::from_min_max_reader`), so it never materializes the
  pixel buffer; an explicit window avoids the extra pass.
- 90/180/270 degree rotation of a **region** reads the mapped source rectangle
  and rotates the tile; a whole-frame `render()` still materializes the frame as
  the display API contract.

### 8.3 Encoding

- `PngSink` no longer holds raw, compressed and container copies of the whole
  frame.
- `BmpSink` writes top-down and does not buffer a whole frame.
- `RenderedImage::save` / `DicomImage::save` stream; `RawImage::save`,
  `to_png` and `to_bmp` remain whole-frame convenience methods.

### 8.4 Lifetimes

- Value windows own their open handles; `DicomImage` and `DecodedFrame` own
  their buffers through `SharedBuffer`.
- Dropping the `DicomFile` (as `DicomImage::open` does) does not invalidate a
  later read; a regression test renders after deleting the source path.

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
let image = DicomImage::open(path)?;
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
- `#[non_exhaustive]` is used on every public value and input type: `ImageInfo`,
  `WindowSource`, `RenderedImage`, `RenderedImage16`, `ImageLayout`, `RowFormat`,
  `FrameFormat`, `FrameLayout`, `Band`, `RectData`, `RenderParams` and
  `RenderOverlay`, plus the experimental `Tile`, `Polyline`, `Rectangle`,
  `Ellipse` and `Text` (all five are built through `new`). External code builds
  the input types through constructors (`FrameLayout::new`,
  `RenderParams::from_dataset`/`from_info`, `FrameView::new`) so the attribute
  costs no usability.
- `RawImage::save` keeps its current bytes, including the grayscale downgrade;
  streaming save is a new path on `RenderedImage`/`DicomImage` (P3).
- Streamed BMP is top-down while `to_bmp` stays bottom-up; pixels are
  equivalent, the container representation differs.
- `info()` never reads pixels; it reports `WindowSource::Auto` when a window
  must be derived. `render_with_info()` reports the window actually applied.
- Update after implementation:
  - `docs/architecture.md` section 10 and D7 (replace "optional backend" with
    the actual structure);
  - the known limits in `docs/development-guide.md`;
  - the rendering section of `README.md`;
  - this file.

## 11. Design Review Record

| Finding | Fix |
|---|---|
| `ImageLayout` had only dimensions/format, so PNG could not choose grayscale vs RGB in `begin` | add a `color` field; it reports the effective output (palette/RGB/YBR, colormap, overlay) |
| `RenderParams` had no PALETTE COLOR table | add `palette`; make `PaletteLut` public |
| `RenderParams` could not express VOI/modality LUTs or overlay colour/frame | embed `GrayscaleRenderOptions`; add `overlay_color`, and preload the frame's overlays into `params.overlays` |
| `render()` and `render_into` could diverge byte-wise | one band engine; `RawImageSink::band_target` provides zero-copy direct writes |
| 1-bit multi-frame bit offsets were not handled by band reads | the reader unpacks each band; `PixelData::get_frame` already re-aligns a frame that starts mid-byte |
| 1-bit rows are not byte-aligned; `bit_offset` duplicated `get_frame` | drop `bit_offset`; normalise each band to one byte per sample |
| `bit_order` belongs to the dataset, not the layout | `FrameReader::with_single_bit_msb_first`, chosen from the SOP class |
| Fused scale would have interpolated raw samples, changing output | resample the rendered BGRA tile; two sequential scales stay two passes |
| `band_target(y0, rows)` keyed by source rows was ambiguous under scale/rotation | bands partition output rows; `band_target` takes output rows |
| `ImageLayout.color` ignored colormaps and overlays | `color` is an output property, not a photometric-interpretation property |
| `#[non_exhaustive]` on input structs made them unconstructible outside the crate | input types keep `non_exhaustive` and get constructors (`FrameLayout::new`, `RenderParams::from_*`, `FrameView::new`) |
| `FrameView::row` was undefined for planar/4:2:0/1-bit | rows exist for row-addressable layouts; others return a typed error |
| `ImageInfo::rescale` reported `(1,0)` when a modality LUT applied | `rescale: Option`, plus `modality_lut: bool` |
| `WindowSource` could not be derived from the resolver | the resolver returns the provenance; one implementation feeds both paths |
| `info()` cannot resolve an automatic min/max window without reading pixels | `info()` reports `None`/`Auto`; `render_with_info()` reports the applied window |
| `RawImage::save` streaming would lose the grayscale downgrade | `RawImage::save` is unchanged; streaming lives on `RenderedImage`/`DicomImage` |
| `FrameFormat` + `planar` allowed invalid combinations | `FrameLayout::new` validates and rejects them |
| The keep-alive premise was wrong (windows own open handles) | drop `keep_alive`, `decode_with_backing` and the backing accessor; test the real lifetime |
| Region coordinate space was ambiguous | `rect` is in final output space; `origin` lives in `ImageLayout` |
| `RenderedImage` was read-only | add `DerefMut` |
| `render_frame_view` lacked a metadata carrier | pass `&ImageInfo` explicitly |
| A single row could exceed the band budget | `rows = max(1, ...)`; a single row still renders |
| 90/270 degree rotation of file sources needs the whole frame | rotation-only regions read the mapped rectangle (P4); arbitrary transform/scale tiling remains open |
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
  fused.rs        fused transform/scale band loop      (P4)
  spatial.rs      existing SpatialTransform
  interpolation.rs, math.rs, geometry.rs, ...         existing
```

### P1: Metadata and Pull API

**Scope.** Metadata snapshot and the pull API. The renderer itself is not
rewritten in this phase.

**API.**

- `ImageInfo`, `WindowSource`.
- `RenderedImage` (`Deref`/`DerefMut` to `RawImage`).
- `DicomImage::{dataset, info, render_with_info}`.
- `WindowSource` provenance from the window resolver; effective info captured
  from the options actually used by `render_decoded`.

**Internal.** `from_dataset_frame_parts` returns the window provenance
(`Dataset` / `FunctionalGroup` / `ImagePixelValue` / `VoiLut` / `Auto`).
`ImageInfo::from_dataset` builds the snapshot without reading pixels.
`render_with_info` renders the current frame and patches the info with the
window, rescale, invert and VOI function that were applied, including the
caller's overrides.

**Memory.** No new pixel copies; `ImageInfo` is a few hundred bytes.

**Tests.** `info()` against the dataset (top-level vs functional-group window,
VOI LUT, image pixel values, palette, colour, modality LUT, geometry);
`render_with_info` bytes equal `render()`; override reporting; rendering after
the source file is dropped and deleted; existing render bytes unchanged.

**Exit.** `cargo test --workspace --all-features` and `-D warnings` clean;
no render byte changes.

### P2: Typed Input and Band Engine (implemented)

**Scope.** Typed input, band engine and push API; migrate every photometric
path to it.

**API.**

- `FrameFormat` / `FrameLayout` / `FrameReader` / `Band` / `read_band` /
  `read_rect`.
- `DecodedFrame` fully wired to the internal `FrameCache`.
- `ImageSink` / `ImageLayout` / `ImageSink::band_target` / `RawImageSink`.
- `render_frame_into`, `DicomImage::{render_into, decode_frame}`.

**Internal.** `FrameReader::read_band` drives every photometric conversion in
`engine.rs` (mono 1/8/16/32, RGB interleaved/planar, palette, YBR 4:4:4/4:2:2/
4:2:0) with the same per-sample arithmetic as the old pipelines; overlays and
the output colormap are applied at source resolution. `render_frame_into`
streams bands when the output is the identity layout and otherwise reuses the
existing whole-frame transform/scale operators. `DicomImage::{render_into,
decode_frame}` and the free `render_frame_into` / `render_frame_view` are
available. P2 kept the old `render()` path as the byte reference; P3 switched
`render()`/`render_with_info()` to the engine and gated the old photometric
loops as `#[cfg(test)]` reference code.

**Memory.** `O(band_bytes)` for input and output on the identity path; a
transform or scale cost one whole display frame (P4 removed that fallback). No
whole-frame pixel cache.

**Tests.** The band engine is compared byte for byte with the whole-frame
renderer for mono 8/16/32 and 1-bit, RGB interleaved/planar, palette, YBR
4:4:4 (8/16-bit), 4:2:2 (full/partial) and 4:2:0, overlays, colormap, and
transform/scale; a `CountingBuffer` proves the pixel buffer is never
materialized; band-size invariance and `render_into == render` are covered.

**Exit.** Byte-identical output on the matrix; no `data()` on the pixel
buffer; `cargo test --workspace --all-features` and clippy clean.

### P3: Streaming Export (implemented)

**Scope.** Streaming PNG/BMP for the info-carrying entry points.

**API.**

- Switch `render()` / `render_with_info()` to the band engine and remove the
  old whole-frame photometric loops (the P2 matrix is the gate).
- `PngSink<W: Write>` with `IdatWriter`.
- `BmpSink<W: Write>` (top-down).
- `RenderedImage::save` and `DicomImage::save` switch to the streaming path;
  `RawImage::save`/`to_png`/`to_bmp` keep the whole-frame path.

**Internal.** `begin` writes IHDR from `ImageLayout.color`; `row` converts
BGRA to grayscale or RGB and feeds `ZlibEncoder`; `IdatWriter` emits IDAT
chunks; `end` writes IEND. BMP uses a negative height so rows can stream.
`render()`/`render_with_info()` now call the band engine; the old loops are
compiled only for tests and still back the byte matrix.

**Memory.** `DicomImage::save` is `O(band + row + encoder window)`; no
raw/compressed/container triple buffer. `RenderedImage::save` streams the
encoder but the image it saves is already materialized.

**Tests.** Streamed PNG pixels equal the rendered pixels for gray and RGB;
BMP has a negative height and top-down pixels; a non-grey colormap forces RGB.

**Exit.** `DicomImage::save` peak bounded by the band budget plus encoder
buffers; PNG/BMP pixel and header tests.

### P4: Region and Rotation (implemented)

**Scope.** Output-region rendering and 90/270 degree rotation of file sources.

**API.**

- `PixelRect` / `render_region_into`.
- `ImageLayout.origin` used by sinks that assemble tiles.
- `read_rect` in `FrameReader`.

**Internal.** Output geometry includes transform and scale; each output region
maps back to a source rectangle with global coordinates. 90/270 degree
rotation reads source columns through `read_rect`; a tile buffer bounds memory
and replaces the P2 whole-frame fallback.

Implemented: `PixelRect`, `FrameReader::read_rect` (row/column-range reads,
1-bit expansion, planar and 4:2:0 segments) and
`render_region_into`/`DicomImage::render_region_into` with
`ImageLayout.origin` and region-local `row(y)`. Identity regions stream the
rectangle. Every other geometry (rotation, flips, pan, both scale stages,
overlays, colormap) runs the fused band loop in `render/fused.rs`: the output
band maps back through `RenderParams::scale`, `SpatialTransform::scale` and the
rotation/flip/pan inverse to the source rectangle it reads, which `read_rect`
fetches, so no band materializes a whole frame or a whole output image.

**Memory.** `O(band_bytes)`: one output band holds its source rectangle, the
pre-scale band, the intermediate band and the output band. A narrow output
region with a heavy downscale still reads the pre-scale rows it needs, so the
row count is derived from `band_bytes` rather than from the region height.

**Tests.** Identity mono/1-bit/colour regions equal the cropped whole render;
transformed/scaled regions equal the cropped whole render, down to one-pixel
regions; the fused whole-frame output is compared byte for byte with the
whole-frame operators (rotation x flips x pan x both scales x every photometric
path, with overlays and a colormap) and is band-size invariant; 4:2:2/4:2:0
regions equal the cropped whole render; PNG tiles decode-and-stitch to the full
PNG; `read_rect` covers planar, 4:2:2, 4:2:0 and non-byte-aligned 1-bit columns.

**Exit.** Tiled output byte-identical to the full render for every geometry,
with no whole-frame fallback; 90/270 I/O cost documented.

## 13. Extensions and Scope Decisions

**Scope decision (fo-dicom comparison).** The core keeps the pieces a DICOM
renderer needs and that fo-dicom also keeps in core: the frame/band renderer,
multi-frame iteration, cancellation/cache, and the `ImageSink` abstraction.
Everything that fo-dicom delegates to platform packages or external libraries is
**out of core**: ICC engines, WSI composition, GSPS/SR rasterization, GPU
backends, codec implementations, SIMD/parallel deflate. The experimental code
already written for those items is not a commitment to keep expanding it.

These items are outside the current scope. They are listed so the P1-P4
interfaces do not have to be redesigned later. Each item names the problem,
the proposed shape, why it is deferred, and the trigger that justifies it.

**Ordering.** P1 -> P2 -> P3 -> P4 is the required order. F1, F3 and F4 are
independent large efforts; F7 depends on P3; F5, F9 and F10 can follow P2.

### F1. 16-bit and floating-point output

**In core under `render`, no separate feature.** `RowFormat::{Gray16, Rgba16,
F32}`, `render16` and 16-bit PNG exist in the `render` feature, but 16-bit/float
output is **not a core display requirement** (fo-dicom's `IImage` is platform
BGRA). RGB `Rgba16`/`F32` use source samples; YBR and transformed/scaled output
remain display-band conversions, and `Gray16` requires monochrome pixels. No
further high-precision transform/scale work is planned in the core.

**Problem.** The display pipeline is 8-bit; quantitative imaging and WSI need
native bit depth.

**Proposed shape.** `RowFormat::{Gray16, Rgba16, F32}` in `ImageLayout`;
`ImageSink::preferred_format()` negotiation; per-format row emitters in the
engine; 16-bit PNG in `PngSink`; a format-aware `ImageBuffer` enum or a
`RenderedImage16` for the pull path. `RawImage` stays 8-bit.

### F2. ICC color management

**In core, experimental, no separate feature.** `render::icc` is a hand-written,
dependency-free helper (no `lcms2`/`qcms` dependency and no `icc` feature): it
reads an RGB matrix/TRC, `mft1`/`mft2` A2B0, `para` or gray `kTRC` profile; it
is applied on request by `DicomImage::render_with_icc` or `IccSink`, with
`PngSink::set_icc_profile` writing `iCCP` for a caller-supplied profile. Default
rendering does no colour management. Lab PCS, `mAB`/`mBA`, CMYK and multichannel
profiles are **not planned**.

**Problem.** An ICC profile is not applied unless the caller asks for it, and
most profile forms beyond the supported ones are not consumed.

**Proposed shape.** A full colour engine would be an optional adapter crate; it
would not replace the in-core helper. `RenderParams` carries no ICC field
because the transform runs after rendering, in `render_with_icc` or a sink
wrapper.

**Remaining.** Lab/`mAB`/`mBA`/multichannel profiles stay unsupported.

**Trigger.** Color-critical display or print workflows.

### F3. Encapsulated streaming decode

**Core interface retained.** `Codec::decode_frame_to` (default `None`) and
`StreamSink` keep the frozen codec boundary; core can spool a streamed frame to
a temp file. Real codec implementations live in `radicom-codecs`, exactly like
fo-dicom's separate codec package; per-rectangle codec decoding is **not
planned**.

**Problem.** A codec decodes a whole encapsulated frame into memory; region
rendering does not reduce that.

**Proposed shape.** Extend `Codec` with a frame-sink or temp-file output
(`decode_frame_to(src, frame, &mut dyn FrameSink)`), so `DecodedFrame` can
read bands from a `TempFileSpill`. Codecs advertise `supports_region` when
they can decode a rectangle.

**Remaining.** Codec opt-in happens in `radicom-codecs`; no codec-level region
decode.

**Trigger.** Multi-GB encapsulated frames.

### F4. WSI tile source

**In core, experimental, no separate feature.** WSI composition is a separate
concern (fo-dicom leaves it to third-party WSILIB). `render::tiled` is compiled
with the `render` feature and has no separate gate: `TiledImage` maps a region to
intersecting tiles and streams 256-row bands, but the module is not part of the
core roadmap.

**Problem.** Whole-slide images store frames as tiles plus a total pixel
matrix; they are not a single frame.

**Proposed shape.** A `TileSource` / `TiledImage` with per-frame tile
geometry and `TotalPixelMatrixColumns/Rows`; `render_region` maps an output
region to the intersecting tiles and composes them. A separate module, not a
change to `DicomImage`.

### F5. Multi-frame sequence API

**Status.** Implemented: `DicomImage::frames()` (a `FrameSequence` iterator),
`DicomImage::render_sequence_into(frames, sink)`, and default
`ImageSink::frame_begin`/`frame_end`. Memory holds one frame at a time.

**Problem.** The API renders one frame at a time and has no sequence sink.

**Proposed shape.** A `FrameSequence` iterator and
`render_sequence_into(frames, sink)`; `ImageSink` gains optional
`frame_begin`/`frame_end`; memory holds one frame at a time. An APNG/GIF
adapter can sit outside the crate.

### F6. Annotation and GSPS graphics

**In core, experimental, no separate feature.** Drawing belongs to the image
adapter/consumer, as fo-dicom's `DrawGraphics` does. `radicom::graphics`
(objects, 5x7 text, GSPS/SR mapping) is compiled with the `render` feature and
has no separate gate, but the core will not grow an
annotation/font/antialiasing subsystem.

**Problem.** radicom composites DICOM overlays but does not rasterize vector
graphics (GSPS Graphic Annotation, text, ROI).

**Proposed shape.** A separate `graphics` module with `GraphicObject`
(polyline, text, ROI), a BGRA rasterizer, and GSPS/SR mapping. It runs after
the pixel sink and is not part of the pixel pipeline.

### F7. `radicom-image` adapter

**Status.** Implemented as the workspace crate `radicom-image` (depends on
`image 0.25` with the PNG/JPEG/WebP/TIFF features): `to_rgba8`/`to_rgb8`/`to_gray8`,
`from_rgba8`/`from_rgb8`/`from_gray8`, `render_rgba8`/`render_rgb8`/
`render_gray8`, `render16_gray`/`render16_rgba` returning `image` 16-bit
`ImageBuffer`s, and `save_with_format`/`save_rgb_with_format` encoders. P4 added
the `ImageSink` implementation `RgbaSink` (sized from `ImageSink::begin`, so the
post-transform output size needs no guess; rows are written through
`band_target` and converted to RGBA in place), `render_rgba_sink`, the
`image::imageops` helpers `rotate`/`resize`/`crop` over any
`GenericImageView` (so 8-bit and `Luma<u16>`/`Rgba<u16>` buffers both work), and
the in-memory encoders `encode_with_format`/`encode_rgb_with_format`/
`encode16_with_format`. It defines no new core interface.

**Problem.** Users may want `image`-crate types or encoders without writing a
sink.

**Proposed shape.** An optional crate like `radicom-codecs`: `RgbaSink` and
`image`-crate encoders (JPEG, WebP, TIFF). It implements `ImageSink` and defines
no new core interface. A `From<RenderedImage> for RgbaImage` conversion is not
possible under the orphan rules (both types are foreign to this crate), so the
conversion stays a `to_rgba8` function.

**Remaining.** Encoder support is limited to the `image` features enabled by
this crate; adding another format means enabling that `image` feature. The
core does not depend on this crate.

**Trigger.** Ecosystem interop demand.

### F8. GPU / zero-copy sink

**Out of core scope.** The core keeps only the row abstraction: `RowTarget` +
`RowSink<T>` let a platform/GPU backend upload rows. No GPU dependency or backend
ships here, matching fo-dicom's external platform image packages.

**Problem.** Windowing and upload run on the CPU.

**Proposed shape.** `ImageSink` already accepts rows, so a GPU sink can upload
per band from a user crate. A `RenderBackend` trait that replaces windowing
with shaders is only worth adding if CPU render becomes the bottleneck.

**Remaining.** A GPU backend is a separate crate implementing `RowTarget`.

**Trigger.** Interactive large-image viewing.

### F9. Cancellation and progress

**Status.** Implemented: `RenderControl` (atomic cancel + progress callback),
`render_into_with_control`, `render_frame_into_with_control`, and
`RenderProgress { frame, rows_done, rows_total }`. Cancellation is checked
between bands; the callback runs on the render thread.

**Problem.** A long render cannot be cancelled and reports no progress.

**Proposed shape.** `RenderControl` with an atomic cancel flag and a progress
callback; `render_into_with_control`; an async wrapper in the server layer.

### F10. Cache policy

**Status.** Implemented: `CachePolicy::{None, DecodedFrame, AllFrames}`,
`DicomImage::{set_cache_policy, set_cache_budget, clear_cache}`, default budget
64 MiB. `AllFrames` keeps isolated decodes up to the budget; `None` or a zero
budget decodes every render.

**Problem.** `DicomImage` caches one decoded encapsulated frame with no
policy.

**Proposed shape.** `CachePolicy::{None, DecodedFrame, AllFrames}`, a memory
budget, and `clear_cache`; configurable per `DicomImage`.

### F11. DICOM write-back

**In core, experimental, no separate feature.** Dataset construction is not
rendering; `radicom::secondary_capture` is compiled with the `render` feature and
has no separate gate, but it is not part of the image pipeline roadmap.

**Problem.** A processed `RenderedImage` needed a DICOM write-back path outside
the renderer.

**Proposed shape.** A Secondary Capture builder from a `RenderedImage` (not a
`RawImage`), using the existing `PixelData` / `Transcoder` / `DicomFile::save`
path. It is dataset construction, not rendering, and lives outside this
module.

### F12. SIMD and encoder performance

**Removed from the roadmap.** Only the low-risk encoder improvement is kept:
`PngSink` picks a per-row PNG filter in one sums-only pass. SIMD kernels,
parallel deflate, mmap input and `read_rect` micro-optimizations are not planned
without a measured need (and parallel deflate is explicitly excluded).

**Problem.** Windowing and zlib are scalar.

**Proposed shape.** SIMD row kernels, adaptive PNG filters, parallel deflate,
memory-mapped input, and a faster `read_rect`. Only after benchmarks show the
need.

## 14. Test Plan

1. **Byte-identical matrix:** Mono 8/16/32, RGB, YBR 444/422/420, Palette x
   transform (0/90/180/270, flip, pan) x scale (including `transform.scale`
   together with the render scale) x overlay x colormap, compared byte by byte
   with the whole-frame renderer (the existing unit suite pins its bytes; the
   P2 engine matrix compares against it; P3 keeps it under `#[cfg(test)]`).
   The fused band path is compared with the whole-frame operators
   (`apply_to` then `scaled`) over the same matrix, with a one-row band budget
   as well as the default, and single-pixel regions are compared with the
   cropped whole render.
   **Status (post-review):** strong; the matrix and the fused/one-row-band
   comparisons pass.
2. **Read budget:** wrap the pixel buffer in a `CountingBuffer` and assert each
   band reads at most `band_bytes` and `data()` is never called.
   **Status (post-review):** the counting test asserts `data()` is never called
   and every source read stays within `band_bytes`.
3. **Large file:** a synthetic sparse file or a custom `ByteBuffer` proves peak
   memory does not grow with frame size.
   **Status (post-review):** covered by the counting buffer, plus the 4096×4096
   benchmark (peak RSS is recorded manually).
4. **Region:** tile the image, render each tile, reassemble, and compare with
   `render_into`; the same for decoded PNG tiles.
   **Status (post-review):** tile stitching is compared against the full render
   (`region_tiles_stitch_into_the_full_render`) in addition to the decoded PNG
   tiles.
5. **1-bit / planar / 4:2:0:** widths that are not multiples of 8, MSB-first
   multi-frame single bit, segmented bands, odd dimensions.
   **Status (post-review):** covered.
6. **Lifetimes:** render after the source file is dropped and deleted (file
   windows), and after a deflate-spill `DicomFile` is dropped.
   **Status (post-review):** file-window lifetime is covered; the deflate-spill
   case is still only checked for cleanup.
7. **Error propagation:** a sink error in `row`/`end` aborts the render; a
   truncated file returns `ReaderError::Eof`.
   **Status (post-review):** sink error propagation is tested
   (`a_sink_error_in_row_aborts_the_render_without_end`).
8. **Benchmarks:** 512x512, 4096x4096 and 10000x10000 render and PNG
   throughput; record peak RSS.
   **Status (post-review):** the 512 and 4096 render and PNG benches exist;
   10000 is a manual run (`RADICOM_BENCH_LARGE=1`). Baseline (Windows 11,
   `--release`, 2026-12-11): 512x512 `render_frame` 1.6 ms, 4096x4096
   `render_into` 44-51 ms and PNG 113-126 ms, 10000x10000 `render_into` 325-330 ms
   and PNG 1.0 s; sampled peak working set 686 MiB for the 10000 pair (200 MB
   source + 400 MB BGRA output + bands). These are recorded baselines, not CI
   thresholds.
9. **Documentation examples:** the `render_frame_view` external-preprocessing
   example compiles and runs.
   **Status (post-review):** `render_frame_view` has a running doctest.
10. **Metadata:** `info()` covers top-level, functional-group, image-pixel-value,
    VOI LUT, automatic, palette, colour and modality-LUT cases; overrides are
    reported by `render_with_info`; a colormap or overlay makes
    `ImageLayout.color` true.
    **Status (post-review):** covered.

## 15. Limits and Risks

- **Encapsulated frames are decoded whole.** A codec decodes into memory, and
  region rendering only saves output memory. Supporting huge encapsulated
  frames would require codec output to a temp file, which is separate work.
- **90/270 degree rotation of file sources:** a region reads the mapped source
  rectangle row by row (many small I/Os) and rotates the tile; a whole-frame
  `render()` still materializes. For large frames, materializing may be faster
  than a tiled column read.
- **`render()` is still 4N.** This is the display API contract and must be
  documented.
- **PNG container bytes:** streamed IDAT chunk boundaries and adaptive row
  filters may differ from `to_png` (which writes filter 0); pixel equality is the
  test contract, not container bytes.
- **`RawImage::save` is not streamed.** It keeps the grayscale downgrade; use
  `DicomImage::save` for bounded memory (`RenderedImage::save` already holds the
  full image it saves).
- **Band engine vs old path byte differences:** fusing transform/scale is the
  largest risk. The whole-frame operators stay the reference implementation in
  the test matrix; any mismatch is a defect.
- **Automatic window cost:** an automatic window makes one extra band pass over
  the source rows (bounded memory); an explicit window avoids it entirely.
- **Downscaled output bands grow backwards:** a band of `band_rows` output rows
  maps to at most `band_rows * source_height / output_height` pre-scale rows
  (plus a row or two of interpolation overlap) — every one of them is read by
  some output row in the band, so this is the source data the band genuinely
  covers, not padding. A 90/270 rotation reads a source *column* band, so its
  I/O is one row read per source row of the rectangle. The band row count is
  derived from `band_bytes`, so memory stays bounded; one output row alone reads
  only the few pre-scale rows its interpolation samples.
- **Two scales are two passes.** `SpatialTransform::scale` and the render scale
  are applied in order; treating them as one pass is not byte-equivalent.
- **16-bit/F32 precision:** monochrome `Gray16` is computed from stored samples
  with a 16-bit window and requires monochrome pixels (a colour render returns a
  typed error); RGB `Rgba16`/`F32` are emitted from source samples, but YBR uses
  its 8-bit conversion and transformed/scaled output is expanded from the 8-bit
  BGRA display band. Colormaps, overlays and a VOI LUT Sequence are 8-bit
  elements (LINEAR_EXACT is an 8-bit value scaled by 257).
- **Experimental annotation/WSI/ICC modules are not commitments.** They ship in
  the workspace with no separate feature (`graphics`, `render::tiled`, `render::icc`)
  but are outside the core roadmap: annotation text is 5x7 uppercase without
  antialiasing, WSI composition has no overlap blending, and ICC lacks
  Lab/`mAB`/`mBA`/multichannel profiles. New drawing, WSI and colour-engine work
  belongs to adapters or external crates.
- **Experimental module resource caps.** The tile composer refuses more than
  1,048,576 declared frames (enough for a 262 144 x 262 144-pixel matrix of
  256-pixel tiles) and caps one region/band buffer at 1 GiB; the annotation
  rasterizer clips a segment to the image grown by its stamp size, so a hostile
  GSPS coordinate cannot walk the whole 32-bit range.

## 16. Default Decisions

- `RowFormat` has `Bgra8`, `Gray16`, `Rgba16` and `F32`; `#[non_exhaustive]`
  reserves room for more.
- `band_bytes` defaults to 8 MiB and is configurable.
- `render_region_into` covers output tiling only; input region reads are out of
  scope except for `read_rect`'s column reads.
- `radicom-image` is an optional workspace crate, not a dependency of the core.
- The core imaging scope follows fo-dicom: rendering, options/LUTs, overlays and
  a minimal sink; platform image backends, codecs, WSI, annotations and ICC stay
  outside the roadmap (the in-core experimental modules are not a commitment).
- `ImageInfo` includes geometry and SOP Instance UID.
- No keep-alive: value windows own their handles; the design relies on that and
  tests it.
- 1-bit bands are expanded to one byte per sample; all other formats use native
  little-endian bytes.
- `RawImage::save` is unchanged (whole-frame); streaming is a new API on
  `RenderedImage`/`DicomImage`.

## 17. Next Work After the Scope Decision

Only work that fits the fo-dicom-like boundary is queued:

1. **Core (done):** arbitrary transform/scale fused into the band loop
   (`render/fused.rs`); the 8-bit display contract is unchanged, and both the
   whole-frame render and the region path use it.
2. **`radicom-image` (done):** the `RgbaSink` `ImageSink`, `image::imageops`
   rotate/resize/crop for 8-bit and 16-bit buffers, and in-memory encoders. It
   stays the home for generic image processing.
3. **`radicom-codecs`:** implement `Codec::decode_frame_to` where streaming pays
   off; region codec decode is not planned.
4. **External only if demanded:** WSI composition, GSPS/SR drawing, a full ICC
   engine and GPU backends.
