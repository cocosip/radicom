# Architecture and Core Contracts

> This is the **only design reference** when changing code. It records the invariants and design
> decisions you must not violate — it does not restate the implementation, which is the source of truth.
> Testing, interop and release procedures live in [development-guide.md](development-guide.md).

## 0. Workspace and Dependency Direction

| Crate | Responsibility |
|---|---|
| `radicom` | Core library: data model, file IO, pixel, render, print, media, SR, anonymization, codec **interfaces** |
| `radicom-network` | tokio-based network layer: PDU, association, DIMSE C-/N-services, SCU/SCP, TLS |
| `radicom-json` | DICOM JSON (PS3.18) and Native XML |
| `radicom-image` | `image` crate adapters for rendered BGRA and 16-bit output |
| `radicom-dict` | Generated UID and public/private dictionary tables from the pinned fo-dicom dictionary data; the DICOM tag constants are generated onto `radicom`'s `Tag` |

Dependencies flow one way: `radicom` depends on none of the other crates; `radicom-network`,
`radicom-json` and `radicom-image` depend on `radicom`; `radicom-dict` is used only by `radicom`.
Lower layers must never depend on higher ones.

Design principles:

1. **fo-dicom semantics, Rust-idiomatic API** — do not copy the C# shape (no DI container, no inheritance
   hierarchies). Express the same capabilities with traits, generics and ownership.
2. **Zero-copy first** — large values (pixel data, big OW/OB) are always buffer references; uncompressed
   frames are slice views; strings and numbers evaluate lazily.
3. **Parsing decoupled from building** — the reader emits observer events only; dataset building,
   DICOMDIR stitching, SR, dump and JSON all reuse the same parser.
4. **Codecs fully decoupled from the core** — the core has zero compression-library dependencies; codecs
   are injected through a trait plus registry.
5. **Synchronous core, async network** — the data model and IO are synchronous (FFI-friendly, easy to
   test); the network layer is fully async.
6. **Lenient reading, strict writing** — the read path tolerates malformed data (T1–T10); the write path
   guarantees standard compliance.

---

## 1. Tag

### 1.1 Representation

```rust
pub struct Tag { group: u16, element: u16, private_creator: Option<Arc<PrivateCreator>> }
```

- `is_private()` is true for odd groups.
- Conversions to/from `u32` pack as `(group << 16) | element`.
- Constant `Tag::UNKNOWN` is `(FFFF,FFFF)`.

### 1.2 Equality and ordering (critical — dataset storage order depends on it)

| Comparison | Rule |
|---|---|
| Both public | compare `group`, then `element` |
| Both private, same group | compare `group`, then the **full `element`**, then the creator string |
| Anything else | compare `group`, then `element`, then the creator string |

`Hash` follows the same fields: `group`, full `element`, then the creator string.

**Do not "clean this up".** Comparing the low 8 bits alone would make `(gggg,1101:C)` and
`(gggg,1201:C)` compare equal, so one private block could overwrite another. The full-element rule
matches fo-dicom `DicomTag.CompareTo` (group → element → creator) and keeps serialized byte order
stable; changing it changes the byte order of serialized datasets.

### 1.3 String formats

| Format | Example | Used by |
|---|---|---|
| General `(GGGG,EEEE)` / `(GGGG,EEEE:CREATOR)` | `(0028,0010)` | Display / parse default |
| No parentheses | `0028,0010` | Parse accepts |
| JSON `GGGGEEEE` (8 hex digits) | `00280010` | DICOM JSON |
| Masked | `(60xx,4000)` | `MaskedTag` only |

Parse failures return `Error::Data` carrying the offending input. Creator strings are interned through
the dictionary's creator cache.

### 1.4 Masked tags (TAG-05)

`MaskedTag { card: u32, mask: u32 }`. `parse("(60xx,4000)")` maps each hex nibble to `0xF` in the mask
and each `x` to `0x0`; `matches(group, element)` is `(tag & mask) == card`; display re-derives the `x`
positions from the mask. Consumers: repeating overlay groups, anonymizer wildcard rules, masked
dictionary entries.

---

## 2. VR, UID, Transfer Syntax, Dictionary

- **VR** — the 34 standard value representations. Metadata drives encoding: `is_16bit_length()` decides the
  explicit-VR length field width, `unit_size()` drives byte swapping and scalar reads, plus string /
  charset-sensitivity / multi-value predicates. Validation rules are in §5.
- **UID** — `Uid` holds an `Arc<str>` interned through a global registry. `Uid::parse` never fails (an
  unknown UID keeps its literal value); `query` returns `Option`. Private UIDs can be registered.
  `Uid::generate` produces `2.25.<decimal uuid>` UIDs; `UidGenerator` performs consistent remapping (the
  same source UID always maps to the same replacement).
- **Transfer syntax** — `TransferSyntax` records the UID, endianness, VR explicitness, and whether the
  pixel data is encapsulated/compressed. `syntaxes::*` holds the built-ins; `TransferSyntax::register` is
  the extension point used by application-defined syntaxes and by `radicom-codecs`.
- **Dictionary** — the public and private dictionaries are generated by `radicom-dict` and **must never be
  hand-maintained**. Private-tag VRs must be looked up in the private dictionary (located by creator
  block); returning `UN` for every private tag is a defect, not a design choice.

### 2.1 Naming

Constants are named after the **PS3.6 keyword** in SCREAMING_SNAKE_CASE, matching fo-dicom one-to-one
(`DicomTag.PatientName` ↔ `Tag::PATIENT_NAME`, `DicomUID.CTImageStorage` ↔
`uids::CT_IMAGE_STORAGE`). Do not add a second **string literal** for the same value — that is a second
thing to keep in sync. A thin local re-export that binds to the generated constant
(`pub const VERIFICATION: &str = radicom::uids::VERIFICATION;`) is fine: it is one definition with a
shorter name at the point of use, not a second source of truth.

Use the constants at every call site:

```rust
use radicom::{syntaxes, uids, Tag};

ds.insert_value(Tag::PATIENT_NAME, "Doe^John");
ds.insert_value(Tag::SOP_CLASS_UID, uids::CT_IMAGE_STORAGE);
ds.set_transfer_syntax(syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone());
```

Never write `Tag::new(0x0010, 0x0010)` or a UID literal. The constants are generated from the dictionary,
so they cannot drift from it. (A raw `(group, element)` pair in an ad-hoc query-builder convenience —
`CFindRequest::with_key` — is discouraged in favour of `with_tag(Tag, Vr, ..)` for the same reason.)

---

## 3. Dataset and Elements

- **Storage** — `BTreeMap<Tag, DicomItem>`. Iteration order *is* tag-ascending order and the writer
  depends on it. Switching to `HashMap` would break byte-level round-trips.
- **`normalize_read`** — reading a private tag resolves it to its real address inside the creator block.
  **Every read path must go through it**; querying the underlying map directly misses private elements.
- **Zero-copy large values** — `ElementValue::as_buffer()` returns `Arc<dyn ByteBuffer>` which may be a
  `MemoryBuffer`, a `FileWindow` (a region on disk) or a `BulkDataUri`. **Never assume it is in memory**;
  call `data()` only when you actually need the bytes, because that materialises them.
- **Numeric reads** — the integer and float `FromElement` impls accept both string VRs (IS/DS parsing) and
  binary VRs. A binary read advances at the **VR's own `unit_size()`** and widens/sign-extends to the
  requested type, so `u32` from `US` and `f64` from `US` both work, at any index.
  **Do not reintroduce `unit_size().max(T::SIZE)`.** That strides by the destination width, reads past the
  element and silently yields 0 — the exact root cause of Rows/Columns reading as 0 on real files (and
  therefore of `get_frame` returning empty frames).
- **`insert_value` VR resolution** — the **dictionary VR is authoritative**. A numeric value's own
  preference (`IS` for integers, `DS` for floats) is only a hint and is replaced by the dictionary VR
  whenever both are numeric: `Tag::ROWS` → `US`, `Tag::NUMBER_OF_FRAMES` → `IS`,
  `Tag::RESCALE_INTERCEPT` → `DS`. A non-numeric hint (a string written to a binary tag) keeps the
  caller's choice, because that value cannot be silently re-encoded. Without this rule
  `insert_value(Tag::ROWS, 512u16)` wrote an `IS` string — non-conformant bytes that round-tripped only
  because the reader made the same mistake.
- **Binary `IntoElement` impls exist for every numeric type.** `Vr::Ob`/`Un` take the scalar's native
  bytes and `Ow`/`Of`/`Ol`/`Od`/`Ov` their own unit; the numeric hint also loses to a *binary* dictionary
  VR, so `insert_value(Tag::PIXEL_DATA, vec![0u16; 4])` writes eight bytes, not an `IS` text list.
- **`insert_sequence`/`insert_fragments` replace.** They take `&mut self`, have no `Result`, and insert
  over any existing item of the tag (a second call on a populated sequence yields an empty one). A
  private tag whose group has no free creator block panics; use `try_insert_or_update` where that must be
  reported.
- **Zero-unit numerics are type errors.** Reading a `SQ` (or an internal marker) through the numeric
  `FromElement` impls returns an error instead of widening a zero-length unit slice into a silent `0`.
- **Implicit VR ambiguities are resolved from the dataset.** PS3.6 gives several attributes two VRs:
  `US or SS` (`PixelPaddingValue`, `Smallest/Largest*PixelValue`, …) is `SS` when
  `Pixel Representation (0028,0103)` is 1, and `Pixel Data`'s `OB or OW` follows PS3.5 §8.2 (encapsulated
  or ≤ 8 bits → `OB`, otherwise `OW`). Without this a signed padding value reads as `65535` and
  re-writing it corrupts the dataset.
- **A private creator reservation is scoped to one Item** (PS3.5 §7.8.1). The reader journals each
  overwritten `(gggg,00bb)` slot and restores it when the item ends, so an item's creator never leaks
  into its parent or a sibling, and a sibling never inherits the previous item's creator. An inner item
  still sees the creators declared by its enclosing item, which is what fo-dicom's reader exposes.

---

## 4. Character Sets (ENC-01..04)

- Driven by `(0008,0005) Specific Character Set`, including ISO 2022 escape-sequence switching and
  multi-byte encodings.
- Decoded values are always UTF-8.
- A `SpecificCharacterSet` list with an **empty leading term declares the default repertoire**
  (PS3.5 §6.1.2.5.4 / CP-965): `\ISO 2022 IR 58` starts in ISO-IR 6 and reaches GBK only through an
  `ESC $ ) A` designation; the remaining terms are the alternates an escape may switch into. Writing a
  value with no declared charset (and no parse-time fallback) is an error when the text is non-ASCII,
  because the default repertoire cannot carry it (§7).
- The encoder never masks a character into `?` while an alternate could encode it: a strict-ASCII first
  term (ISO-IR 6) only short-circuits when the text is pure 7-bit ASCII, and the designation is emitted
  after the PN/text delimiter that starts the segment (PS3.5 §6.1.2.5.3).
- **Single-byte `ISO_IR nnn` terms must map to the corresponding ISO-8859-x**, never to a Windows code
  page: `ISO_IR 109/110/126/127/138/144/148` map to `iso-8859-3/4/7/6/8/5/9`. The exception is
  `ISO_IR 166`, which maps to `windows-874` — the WHATWG alias of TIS-620, and a superset of it.
- An unrecognized term falls back to `windows-1252` (never fails to decode); `is_known_charset`
  exposes the detection so a caller can report the fallback.

---

## 5. Validation (VAL-01..03)

- Validation can be disabled globally, per scope (`ValidationScopeGuard`) or per dataset.
- A failure returns `ValidationFailure`, strictly distinct from a parse error: **validation may be
  skipped, parsing may not**.
- `Dataset::validate()` is on demand, like fo-dicom's `Validate()`. The writer and parser deliberately do
  **not** call it, so tolerant real-world round-trips keep working.
- The strict validators follow the VR grammar, not the tolerant parsers: TM accepts only
  `HH[MM[SS[.F{1,6}]]]` (no ACR-NEMA `HH:MM:SS`/`HH.MM.SS`) and DT only
  `YYYY[MM[DD[HH[MM[SS[.F{1,6}]]]]]]` with a **bare** `+HHMM`/`-HHMM` offset. `&ZZXX` in PS3.5
  Table 6.2-1 is notation — `&` stands for the sign and is not a wire byte — so the legacy `&±HHMM`
  spelling is only tolerated on input. A bare offset is recognised after a complete 14-digit datetime,
  which keeps `2024-2025` a year range; the same offset is peeled off the *right* component of a range
  (`…-20240101130000-0500`) so its sign is not counted as a second separator. TM second `60` is the
  leap second and is accepted.
  Control characters below 0x20 (except the allowed escapes) and DEL (0x7F) are rejected in text VRs.
- DA, TM and DT **ranges must be ordered**: `20240307-20240305` and `120000-090000` are validation
  errors. DA (always full precision), complete (`HHMMSS`) TM and complete DT components are ordered;
  components of different precision are not comparable (`0900` may mean `09:00:xx`) and are accepted.
  fo-dicom's `ValidateDA`/`ValidateDT` never compare the two sides; a backwards range can never match a
  query, so rejecting it is deliberate hardening rather than parity.
- UR (0008,0120) has no dedicated validator in fo-dicom either: it is checked only for length, the
  default repertoire and the general text rules (no control characters, no backslash). A URL is not
  parsed or normalised, so any 0–2^32-2 byte conformant string round-trips unchanged.
- VM checks honour the multiplicity step: `2-2n` requires an even value count, `3-3n` a multiple of three.
- A binary numeric/AT value must be a whole number of VR units; a length that is not a multiple of the
  unit is rejected instead of being padded or truncated on write. Reading with
  `ReadOptions::convert_wrong_length_to_un` opts into preserving such a value as `UN` instead (see §7).
- Every value of Specific Character Set (0008,0005) must be one of the PS3.3 C.12.2 Defined Terms,
  matched exactly after trimming spaces (`iso_ir 100` is not a term); a zero-length first value means the
  default repertoire.

---

## 6. Buffers and IO (BUF / IO)

- The `ByteBuffer` trait separates `size()` from `data()`: `size()` must be cheap and must not
  materialise, `data()` may.
- **Reads are fallible.** `data()` returns `io::Result<Cow<'_, [u8]>>` and
  `get_byte_range(offset, buf)` returns `io::Result<()>`; an out-of-bounds range is
  `ErrorKind::InvalidInput`, not an assertion. Callers on the parse, write and pixel paths must propagate
  the error. The fallible form is the only form.
- `as_slice()` is the zero-copy fast path for a value that is already contiguous in memory, and returns
  `None` otherwise. `copy_to()` keeps its signature and streams a value out without materialising it.
- **`FileWindow` is a region on disk, not loaded content.** Any path that promises not to read large
  values must not call `data()`. A failed read from a `FileWindow` or a `StreamWindow` (the temp-file
  spill) returns a real `io::Error` instead of panicking; the `StreamWindow` spill error is sticky,
  because the source is consumed and cannot be retried. Once `data()` has materialised a `FileWindow`,
  `get_byte_range`/`copy_to` serve from that cache instead of re-reading the file; a failed
  materialisation leaves the cell empty and the disk path intact.
- Byte sources and targets are generic over `Read + Seek` / `Write`, so memory and files share one
  parser implementation.
- Async code must not perform blocking file IO on a runtime worker thread; use `spawn_blocking`.

---

## 7. Reader (RD-01..05) and Tolerance Rules T1–T10

The reader emits observer events and does not build datasets directly. The recursion depth cap defaults
to 256.

Wrong-length binary numeric/AT values are a compatibility opt-in, not a default rewrite:
`ReadOptions::convert_wrong_length_to_un` (default `false`, pydicom's `convert_wrong_length_to_UN`)
reinterprets a defined-length value of `AT`, `US`, `SS`, `UL`, `SL`, `FL`, `FD`, `SV`, `UV`, `OD`,
`OF`, `OL` or `OV` whose byte length is not a whole multiple of its VR unit as `UN`, preserving the
raw wire bytes without a byte-order swap (so JSON/XML emit `InlineBinary` and validation accepts it).
With the default, the VR stays typed and validation/serialization report the malformed length.

Lenient reading is a core acceptance criterion, not a nicety:

| Rule | Situation | Handling |
|---|---|---|
| T1 | Explicit VR bytes are two spaces | use the dictionary VR, stay explicit |
| T2 | Explicit VR is garbage | rewind, parse that element as implicit |
| T3 | UN with undefined length (in any transfer syntax) | parse as a sequence whose items are Implicit VR Little Endian (PS3.5 §6.2.2, CP-246). A *defined*-length UN the dictionary calls SQ is probed for item shape and stays UN bytes when the value is not item-shaped |
| T4 | Private SQ encoded explicitly inside an implicit dataset (and the inverse) | probe, then switch mode for the subtree |
| T5 | Orphan item tag | implicit undefined-length SQ |
| T6 | Fragment sequence missing its final delimiter at EOF | accept (fo-dicom #1339) |
| T7 | SQ ends directly with a sequence delimiter where an item was expected (k-pacs style) | accept |
| T8 | Trailing garbage after the dataset | ignore |
| T9 | Group length element with VR UN | treat as UL |
| T10 | Deflated syntax | transparently decompress |

**CP-246 condition**: a `UN` with *defined* length that is **not private** is read as a sequence whose
inner content is little endian even when the outer syntax is big endian. Inverting this condition makes
big-endian UN sequences read the wrong length. The same *item-shape probe* the private path uses is
applied first: a defined-length non-private `UN` whose content does not start with an item or sequence
delimiter is kept as raw `UN` rather than parsed as implicit elements inside a bounded window.

A fragment sequence's `FFFE,E0DD` item delimiter **must consume its 4-byte length field**, exactly like
the `FFFE,E000` item branch does. Breaking out without consuming it desynchronises the stream for every
remaining element.

Deflated datasets are decompressed with a hard ceiling of `ReadOptions::max_inflated_bytes`
(`DEFAULT_MAX_INFLATED_BYTES`, 1 GiB): a small deflate stream can expand enormously, so the reader stops
at a bytes-written budget rather than trusting the compressed size. The decoded body stays in memory only
up to `ReadOptions::deflated_memory_limit` (128 MiB): past it the decode finishes in a temp file that owns
the value windows, so a large deflated instance is parsed with the same lazy per-value reads an
uncompressed file gets instead of holding its whole decompressed size. The compressed size is a lower
bound on the inflated one, so a body already past the limit goes straight to the file, and
`ReadOptions::temp_dir` places that file (default the OS temp directory). An item whose
`ItemLength` ends in the middle of a value ends that item at its declared end (the next item's header is
kept), and one whose header is cut by the item boundary keeps the following element instead of consuming
it.

The budget trades resident memory, not open latency: on this hardware a 1 GiB inflated body opens in about
2.4 s whether it stays in memory or goes through the temp file, because one sequential write is small next
to the decode and the window reads hit the page cache. A deployment that cannot spare the disk (or must
keep PHI on one volume) raises `deflated_memory_limit` instead; `u64::MAX` keeps every body in RAM.

Every temp file a read creates is deleted with the parsed instance (and removed on the error path too), so
a crash cannot leave a half-written one under a name a scanner would pick up:

| File | Created when | Directory |
| --- | --- | --- |
| `radicom-stream-*.tmp` | `DicomFile::from_reader` copies a non-seekable source past `stream_spool_threshold` | `ReadOptions::temp_dir`, else OS temp |
| `radicom-inflate-*.tmp` | a deflated body inflates past `deflated_memory_limit` | `ReadOptions::temp_dir`, else OS temp |
| `radicom-recv-*.dcm` | a received body passes `SpoolConfig::memory_threshold` | `SpoolConfig::dir`, else OS temp |
| `radicom-save-*.tmp` | `DicomFile::save` writes atomically | the destination's directory |

Pointing `TEMP`/`TMP` at the data volume moves every OS-temp case at once;
`ReadOptions::temp_dir` and `SpoolConfig::dir` move the read and receive cases per call without touching the
environment. `StoreSink::SpoolToDir` is the only sink that writes a file of its own: it copies the body into
its directory and keeps it as the stored instance, while `Memory` and `SpoolToTemp` parse a body that arrived
in memory where it is and adopt a spooled one (deleting it with the instance).

---

## 8. Writer (WR-01..03)

- Strict output: group lengths, padding and length rules must be compliant.
- Every value is measured once per write: the writer walks the dataset into a `Measured` tree
  (`total`/`vl` per element, payload per item) and the write phase consumes it. An enclosing
  sequence therefore never re-measures a nested value, and a lazy (file-window) buffer is sized
  once instead of once per nesting level. Header and body use the same number, so a length that
  disagrees with its body is structurally impossible.
- A data-set-level `FFFE` item (what the reader's T5 tolerance preserves) is refused on write:
  PS3.5 §7.5 defines those tags only as the Value of an `SQ` and encodes them implicit VR, so
  there is no data-set encoding and emitting one would desynchronize every reader. The caller
  removes the orphan (`dataset.remove(&Tag::ITEM)`) instead of the library guessing.
- AE and UR stay in the Default Character Repertoire whatever `(0008,0005)` declares: §6.1.2.3
  excludes AE (and CS) from the replacement repertoire, so declared UTF-8 does not license
  non-ASCII AE, and UR rejects a backslash and out-of-set characters (Table 6.2-1) while still
  allowing trailing-space padding. Non-ASCII UR must be percent-encoded by the caller.
- Sequences and items may be defined or undefined length, chosen by `WriteOptions`.
- Numeric values are byte-swapped to the target syntax; chunk boundaries must respect unit alignment.
- The file meta group always recalculates `(0002,0000) FileMetaInformationGroupLength` (Type 1),
  regardless of the dataset-level group-length option.
- File meta identifies the implementation with the fixed class UID (`0002,0012`) and the derived
  `RADICOM <workspace version>` name (`0002,0013`); association user information advertises the same
  version name. The name derives from `CARGO_PKG_VERSION`, and a compile-time check enforces the
  16-byte SH limit.
- `(0002,0003) MediaStorageSOPInstanceUID` is Type 1 and is kept equal to the dataset's Type 1
  `(0008,0018)` on every save. A dataset that has no `(0008,0018)` is written only when the meta group
  already names the instance, as for a Media Storage Directory, which has no SOP Instance UID of its
  own; with neither present the save fails instead of inventing a UID that matches nothing in the data.
- ACR-NEMA format is rejected on save.
- `DicomFile::replace_pixel_data` uses the original file bytes for same-syntax
  pixel replacement. It validates the top-level Pixel Data boundaries and
  pixel layout, normalizes legacy encapsulated OW to OB, and
  copies the surrounding bytes verbatim, including undeclared text encodings.
  This operation is for pixel replacement on files whose metadata has already
  been prepared for the output.
- A file without `(0002,0010)` transfer syntax (a bare dataset) is probed: the first **two** element
  headers are validated under the candidate syntaxes, little endian first. One header is ambiguous — a
  `UL`/`OW` value whose bytes read the same under both byte orders, or a zero-length element such as a
  group length — so the second header is what tells a big-endian file from a little-endian one instead of
  committing to a wrong byte order from a single field. (An ACR-NEMA recognition code is assigned only
  after that parse, so it does not choose the probe order.)

---

## 9. Pixel Data and the Codec Boundary (PIX / CODEC / TR)

### 9.1 This is the normative interface contract for the outside world

Changing it breaks `radicom-codecs`.

- `PixelData` is the **single** read/write gate for pixel data. Codecs, the transcoder and the renderer
  must all go through it; nothing may touch `(7FE0,0010)` directly.
- Pixel Data VR is the core's decision, never the codec's: encapsulated output is `OB` regardless of
  Bits Allocated (PS3.5 §8.2), native output is `OW` above 8 bits. `PixelDataVrMode::Compatible`
  preserves fo-dicom 5.x's legacy `OW` fragments for byte-identical output. Codecs only append frames;
  a codec that rebuilds the fragment sequence to change its VR is wrong.
- Read and write VR policy are separate. The transcoder reads tolerantly by default (`Compatible`):
  a legacy `OW` encapsulated element is accepted and preserved. `with_pixel_data_read_mode(Standard)`
  opts into input validation; output is `Standard` (`OB`) unless a compatibility mode is selected.
  `with_strict_dicom_vr(bool)` is a go-dicom-style alias for the **write** mode only, never a read
  switch.
- A `Codec` implementation must:
  - touch the dataset only through `PixelData` property setters, never other elements;
  - map every failure to `Error::Codec` and **never panic**;
  - not consume the input buffer when it does not decode (the buffer may be reused);
  - tolerate upper/lower case bit differences in the DICOM tag name when the underlying file is
    noncompliant (DICOM tag names are case-sensitive).
- This repository ships **zero built-in codecs** (divergence D10). The `pixel::codec` traits and registry
  are the frozen boundary that `radicom-codecs` implements.
- `Transcoder` selects a codec from the registry by transfer syntax. When none is registered it returns
  `Error::Codec`; it must **never fall back to pretending success**.
- An encapsulated→encapsulated transcode decodes one frame at a time and appends it to the target
  codec, so the native intermediate is a single frame instead of the whole image (a 496-frame 1024²
  image would otherwise materialise ~1 GB before encoding). A source whose frames cannot stand alone —
  a stream codec (MPEG-*), an unknown syntax, a single frame, or an embedded overlay — keeps the
  whole-image path. Both paths write the same bytes, including the source's whole per-frame
  functional group sequence.
- Frame-size math must handle 1-bit packing, YBR 4:2:2 and 4:2:0 chroma subsampling, and multi-frame
  slicing. Single-bit samples pack **continuously** across row boundaries (PS3.5 Annex D), so one frame
  is `ceil(rows * columns * samples / 8)` bytes — not `rows * ceil(columns / 8)`. Multi-frame 1-bit data
  is continuous across *frames* too (PS3.5 §8.1.1 Note 2): frame `n` starts at bit
  `n * rows * columns * samples` and may begin mid-byte, so `native_frame` re-aligns it and `add_frame`
  ORs it into the shared byte. A zero-sized frame is an error, not an empty success.
- 4:2:2 frame size follows the standard formula `Rows * Columns * 2 * bytes` (no column rounding); the
  4:2:0 padded-plane model (`2 * ceil(Columns/2) * Rows`) exists only because 4:2:0 is encapsulated-only
  and the renderer uses padded planes.
- In-memory pixel/element buffers are **host byte order**: reads use `from_ne_bytes` and writes
  `to_ne_bytes`; only `EndianBuffer::data()` swaps for a big-endian file.
- A native multi-frame value is a composite that gains one part per appended frame (the value-level pad
  is not a part, matching fo-dicom `DicomPixelData.AddFrame`), so storing `n` frames copies O(n) bytes
  instead of re-copying the whole value per frame.

### 9.2 Photometric interpretation and LUTs

- Photometric Interpretation dispatches to the correct conversion path; dispatch on the interpretation,
  **not** on samples-per-pixel (palette is single-sample but must use the palette path).
- Photometric Interpretation parsing trims whitespace and NUL padding (some writers NUL-pad CS values),
  and accepts the legacy `MONOCHROME` value as `MONOCHROME2`, matching fo-dicom. Every PI check must
  go through `PhotometricInterpretation::parse`; raw string comparisons miss NUL-padded values,
  including the MONOCHROME1 inversion.
- Fixed stage order: Modality LUT → VOI LUT (window or LUT sequence) → Presentation LUT → color
  conversion.
- A 16-bit VOI LUT output range is `0..2^n-1` and must be rescaled to that range — **not** shifted right
  by 8.
- LUT descriptors (entry count, first mapped value, VR, signedness) must be validated. Entry count `0`
  means 65536. Values outside the table clamp to the nearest endpoint.
- XA/XRF display skips the modality LUT (Clunie guidance).

---

## 10. Rendering (REND-01..11)

- Entry points are `render_frame(&Dataset, frame)`, `DicomImage` (pull) and the band APIs
  `render_into` / `render_region_into` / `DicomImage::save` / `RenderedImage::save` (push).
  The pull entry points still produce a whole-frame `RawImage` (4N contract); the push entry points
  stream rows through an `ImageSink`.
- `DicomImage::open_with_options(path, &ReadOptions)` applies explicit read options to the file
  behind the image (lazy windows, the in-memory threshold and the temp spill directory);
  `DicomImage::open` uses the defaults.
- Typed input lives in `render::frame`: `FrameReader` reads one frame by band or rectangle without
  `data()` (memory sources borrow, file sources fill a scratch), `FrameLayout` validates the byte
  layout, and `DecodedFrame` pairs a reader with the decoded frame's `ImageInfo`. The engine converts
  those bands to BGRA with the historical per-sample arithmetic; 1-bit samples are expanded one byte
  per sample and planar/4:2:0 bands carry one segment per plane.
- A transform, both scale stages and an overlay are fused into the band loop (`render::fused`, design
  §6.2/§6.3): an output band is mapped back to the source rectangle it reads, which `read_rect`
  fetches, and resampled with the whole-frame operators' grid and arithmetic. No render path
  materializes a whole source or display frame; the whole-frame operators remain only as the
  `#[cfg(test)]` byte reference.
- Bands are rendered serially: the engine contains no `std::thread::scope`, and only the
  `#[cfg(test)]` whole-frame reference splits rows across threads. Band-parallel rendering waits for
  a measured need; `benches/core.rs` carries the 4096² render and PNG cases for that measurement.
- Metadata and pull results are `ImageInfo` (source frame description, including window provenance
  `WindowSource`) and `RenderedImage { info, image }`. `DicomImage::info` never reads pixels;
  `render_with_info` reports the window/rescale/invert that was actually applied.
- `DicomImage` also exposes `decode_frame`, `render_region_into` and `save`. Regions are in final
  output coordinates; `ImageLayout.origin` carries the tile position and `row(y)` is region-local.
  The `ImageInfo` a sink receives always describes the source frame; for a region render the
  `ImageLayout` carries the region size and `origin`.
  Identity regions stream the requested rectangle; every other geometry runs the fused band loop on
  the region's rows, so a tile reads one band of its own source rectangle, down to a single pixel.
- An automatic window is resolved from bands (`GrayscaleRenderOptions::from_min_max_reader`), so it no
  longer materializes a lazy pixel buffer; it costs one extra band pass. Explicit windowing avoids it.
- Streaming export is `PngSink` (incremental zlib, IDAT chunks) and `BmpSink` (top-down 24-bit). They
  are used by `RenderedImage::save` and `DicomImage::save`; the legacy `RawImage::save`/`to_png`/
  `to_bmp` remain whole-frame. A rendered `RenderedImage` already holds its pixels, so only
  `DicomImage::save` bounds render memory.
- `render_sequence_into` renders one frame at a time and reports the sink's preferred format in
  `frame_begin` (through `engine::output_layout`), so a sequence sink sees the negotiated
  `RowFormat` before any rows.
- `PngSink` picks a per-row filter (None/Sub/Up) before deflating; SIMD row kernels and parallel
  deflate remain deferred until a measured need, as the scalar path is the contract.
- `DicomImage` resolves structure at construction (geometry, VOI/modality LUTs, palette, overlays,
  and the presence of a codec for an encapsulated syntax) and **decodes on the first render of a
  frame**, caching that frame. Construction therefore reports geometry and codec-registry problems,
  while a decode failure surfaces from `render_frame`; an image that is only inspected pays no
  decode. A codec that cannot isolate one frame decodes the whole series once and serves every
  index from it.
- `GrayscaleRenderOptions` decides where the window comes from, matching fo-dicom `FromDataset`: an
  explicit `from_window_level` choice wins; otherwise a VOI LUT Sequence `(0028,3010)`, when usable,
  takes precedence (its own window is then unused); else top-level Window Center/Width, then the
  per-frame functional-group window `(0028,9132)`, then Smallest/Largest Image Pixel Value, then a
  decoded-frame min/max. `from_histogram` and `from_bit_range` are explicit factories, not part of the
  dataset chain.
- `GrayscaleRenderOptions::use_voi_lut` gates *applying* the parsed table (fo-dicom `UseVOILUT`):
  clearing it renders through the window function without discarding `voi_lut`.
- Stored values must be normalised to the low `bits_stored` bits (drop high-bit padding) **before**
  windowing. Every raw-pixel reader — grayscale, RGB, YBR, palette, MPR, icon — must do this; skipping it
  is how 12-bit-in-16 data renders wrong.
- Window values may live in `DS` (text) or `US`/`SS` (binary) attributes, so read a numeric attribute
  numerically first and fall back to text — never text-only.
- Output scaling, spatial transforms (scale/rotate/flip/pan) and MPR reconstruction are separate
  operators applied in that order.
- MPR `get_cut` hoists the per-slice transform arithmetic and geometry checks out of the pixel loop;
  outputs stay bit-identical because the sampler reproduces the accumulated-point arithmetic.
- Every YBR layout (4:4:4 interleaved/planar, 4:2:2 and 4:2:0) shares one table kernel that hoists
  the BT.601 chroma offsets, the studio-range 16–235/16–240 expansion and the raw→8-bit
  normalisation out of the pixel loop. Output is bit-identical to the scalar formula; a 16-bit
  fixed-point coefficient set was rejected because exact ties (`1.772 × ±125` and the green-channel
  combination) cannot be represented symmetrically. A 16-bit frame builds the 64 KiB raw→8-bit
  table only when the frame is large enough to amortise it; small frames shift inline.
- A YBR interpretation requires `SamplesPerPixel = 3` (PS3.3 C.7.6.3.1.2/3); four samples would make
  the chroma reads reinterpret an alpha sample and return a plausible but wrong image, so the
  renderer errors instead.
- `DicomGenerator::store_as_dicom` writes native grayscale slices: it forces Explicit VR Little Endian,
  `MONOCHROME2`, `SamplesPerPixel = 1` and an identity rescale, and drops inherited colour, planar,
  palette, ICC and lossy-compression attributes so the new series describes its own pixels.
- An ICC profile `(0028,2000)` is exposed as an ordinary element and is applied only on request:
  `DicomImage::render_with_icc` runs the hand-written in-core `render::icc` helper (no external ICC
  engine, no separate feature), and default rendering does not colour-manage.
- The renderer rejects an odd `Columns` for `YBR_FULL_422`/`YBR_PARTIAL_422` (the stored layout is
  per-pixel-pair groups) and for `YBR_420` (the last chroma pair's shared luma column would be
  ambiguous, so a band read and a rectangle read could slice the planes differently) instead of
  guessing a byte layout; DICOM does not forbid odd columns.
- A transcoded encapsulated dataset drops `(7FE0,0001)`/`(7FE0,0002)`: the rewrite builds a fresh basic
  offset table, and these extended tables are optional, so stale offsets are removed rather than kept.
- Export is `RawImage` plus hand-written whole-frame and streaming PNG/BMP encoders; there is no
  external image dependency.
- The pre-P2 whole-frame photometric loops remain only as `#[cfg(test)]` byte references; the shipped
  paths are the band engine. `render_frame`/`render_with_info` are byte-compatible with those loops.
- Encapsulated frames are still decoded whole by their codec. Region rendering reduces output and
  encoding memory, not decode memory; `DicomImage` caches the most recent decoded frame.
- The decoded-frame cache is configurable (`CachePolicy::{None, DecodedFrame, AllFrames}`, a byte
  budget defaulting to 64 MiB, and `clear_cache`); `AllFrames` keeps isolated decodes until the
  budget is reached.
- Secondary Capture write-back lives outside the render module in `radicom::secondary_capture`: it
  builds an 8-bit MONOCHROME2 or RGB dataset from a `RenderedImage` through `PixelData`, optionally
  copying patient/study context, and saves it with the normal `DicomFile` writer.
- Output formats are negotiated through `ImageSink::preferred_format`: `Bgra8`, `Gray16`, `Rgba16`
  or `F32`. Monochrome `Gray16` uses a 16-bit window (`GrayscaleRenderOptions::map16`); a colour
  render (RGB/YBR/palette source, colormap or overlay) requested as `Gray16` is a typed error
  (`engine::check_output_format`) instead of one channel. Colour 16-bit/F32 and transformed output
  expand the 8-bit display band. `PngSink` writes 16-bit grayscale/RGBA PNGs;
  `DicomImage::render16` returns `RenderedImage16`.
- Annotations are a separate post-render pass (`radicom::graphics`): polylines, rectangles, ellipses
  and 5x7 bitmap text are clipped onto a `RawImage`, and GSPS `Graphic Annotation Sequence` items map
  to those objects. They are not part of the pixel pipeline.
- Whole-slide images are composed outside `DicomImage` (`render::tiled::TiledImage`): per-frame tile
  positions are read from `PlanePositionSlideSequence`, a region is mapped to intersecting tiles, and
  each frame is rendered through `DicomImage` before composition; the streaming path composes
  256-row bands so a tall region does not need its whole buffer.
- The codec boundary stays frozen by adding only a default `Codec::decode_frame_to` capability:
  codecs may stream one frame into `StreamSink`, and `DecodedFrame::decode` spools it to a private
  temporary file so bands read from disk. Codecs that do not opt in keep the whole-frame decode.
- Colour management is an in-core helper in `render::icc` (hand-written, with no external ICC engine
  and no separate feature): `IccTransform` reads an RGB matrix/TRC, `mft1`/`mft2` A2B0 or gray
  `kTRC` profile from `ICC Profile (0028,2000)`; `DicomImage::render_with_icc` applies it on request
  after rendering, `IccSink` wraps a streaming sink, and `PngSink::set_icc_profile` writes `iCCP`
  only for a caller-supplied profile. Default rendering does not colour-manage.
- 4:2:2 rectangles need an even `x`/width and 4:2:0 needs an even `x`/`y` to be read directly; a
  misaligned region instead runs the fused band loop, which widens the source rectangle to the even
  boundary (`fused::aligned_source_rect`) and samples only the requested pixels. There is no
  whole-frame fallback.
- `RawImage` needs a non-zero size: a zero-sized PNG/BMP has an invalid header, so both `new` (documented
  panic) and `try_new` (typed error) refuse it.
- Rendering failures must return an error, never silently produce a blank image. A frame shorter than
  `rows × columns × samples` for its bit depth is a typed error before the min/max or row pass slices it;
  an encapsulated icon's pixel data is rejected instead of being read as native samples; a print film
  without a usable ImageDisplayFormat, or with a cell that cannot be rendered, fails the render.

---

## 11. Networking (NET / SRV / CLI / DIMSE)

### 11.1 Layering and task model

Transport (TCP/TLS) → PDU framing → association negotiation → protocol engine → DIMSE services →
client/server. One tokio task per association. Locks must not be held across `.await`.

Command sets are encoded straight into bytes (`Command::encode_into`), without building a `Dataset` or a
`MemoryBuffer` per field; `Command::to_dataset` remains the byte-compatible reference. Both encodings are
identical, so command goldens and existing callers are unaffected.

### 11.2 PDU and association

- A PDU header is fixed 6 bytes: type (1) + reserved (1) + length (u32, big endian).
  The negotiated Maximum Length applies to the P-DATA variable field (body); it excludes this header.
- Sub-item headers are `type (1) + reserved (1) + length (u16)` — 4 bytes, big endian. Only the P-DATA
  PDV length is 32-bit.
- UL items use exact byte lengths, without dataset-style even padding. UID values are not NUL-padded.
- Protocol Version is a bit field: bit 0 must be set; other bits are ignored. AC AE-title fields are
  reserved and are not validated against the request.
- An A-ASSOCIATE-RJ body is `reserved (1) + result (1) + source (1) + reason (1)`.
- Presentation context layout is uniform: `id (1) + reserved (1) + result (1) + reserved (1)`. The RQ
  writes result = 0; only the AC carries a real result. **Writing the result at offset 1 instead of 2
  turns every rejection into an acceptance in both directions.**
- A C-STORE dataset is streamed, not buffered: `message::write_message_streamed` runs the writer on a
  blocking thread into a bounded channel that the association task writes out. Peak memory is O(max_pdu
  + `large_object_size` + a couple of PDUs), independent of the instance size. Both the SCU C-STORE and
  the C-MOVE push and C-GET reverse-store push use it; a transcoded store still materialises its output,
  which is inherent. Each streamed PDU carries one PDV; the final PDV ("last" bit) is only known at the
  end, so the tail is held back until the writer finishes. A failure mid-stream sends A-ABORT, so the
  association must be dropped afterwards.
- An A-ASSOCIATE-AC carries `result` plus **one** transfer syntax per context — mandatory by PS3.8
  Table 9-18 even when the context is rejected, where the value is not significant and is not tested
  by the receiver. It carries no abstract syntax; the client refills it from its RQ by context id. A
  peer that echoes a redundant abstract syntax is tolerated (it is ignored), and a peer may answer
  only the contexts it accepted.
- User-information sub-items:
  - Role selection (`0x54`): `uid_len (u16) + uid + scu (1) + scp (1)`.
    Roles describe the association requestor; without a selection for a SOP class, the requestor
    acts as SCU and the acceptor as SCP.
  - Extended negotiation (`0x56`): the application information is a **flat byte array** where the index is
    the field number — not `(field, length, value)` triples.
  - Common extended negotiation (`0x57`): SOP Class UID, Service Class UID, then a u16 total length
    and length-prefixed related general SOP Class UIDs; an empty related list is valid.
    `common_extended` is a `Vec<CommonExtended>`; each entry names its `sop_class_uid`.
  - Storage application information has six bytes: fields 1/3/5, reserved bytes 2/4/6.
    Retrieve enhanced-multiframe conversion uses field 2.
  - User identity (`0x58`): `type (1) + positive_response_requested (1) + primary_len (u16) + primary +
    secondary_len (u16) + secondary`.
- Max-PDU is a u32 in the user information item; do not clamp the engine's framing limit to the u16 range
  used by sub-item lengths.
- The receive side caps one PDU at 256 KiB (`pdu::MAX_PDU_SIZE`). A configured `max_pdu_length` above it
  is advertised clamped to that same ceiling, so the value we announce and the value we accept agree;
  a peer that sends more is a protocol error.
- A well-formed but unsupported context set is answered with A-ASSOCIATE-RJ (source user, reason 1);
  a structurally malformed one (bad context ID, empty abstract syntax, no contexts) is answered with
  A-ABORT, because no rejection reason describes it. Both are deliberate.
- There is exactly one Role Selection item per SOP Class (PS3.7 §D.3.3.4): a caller that negotiates
  several contexts for one class has its roles merged into a single item (union of the requested roles)
  before the user information is built. A peer's duplicates are tolerated, since some implementations
  send them.
- The message control header of a PDV is read for bits 0/1 only: PS3.8 §E.2 makes bits 2-7 reserved and
  forbids the receiver from checking them.

### 11.3 DIMSE

- The command set is **always** Implicit VR Little Endian, independent of the dataset syntax.
- A command set cannot declare a character set (PS3.7 §6.3): its text uses the default repertoire, so a
  non-ASCII Error Comment (for example a localized OS error) is downgraded to `?` and then truncated to the
  64-byte LO limit instead of failing the encoding and aborting the association.
- In the command field, bit 15 marks a response; a response's command field is the request value plus
  `0x8000`.
- An unrecognised command field must answer Processing Failure or send A-ABORT — **never panic**.
- N-GET/SET/ACTION/DELETE requests use `Requested*`; N-CREATE/EVENT-REPORT use `Affected*`.
  Responses use `Affected*`, including failure responses built from a request.
- Command Data Set Type `0101H` means absent; every other value means present (including fo-dicom
  `0202H`). Message ID zero is valid on the wire and required ID fields must still be present;
  high-level request APIs reserve zero as their automatic-allocation sentinel.
- C-service response UIDs are optional. Typed response APIs represent absent UIDs as empty strings and
  omit them on encoding; correlation rejects a supplied mismatching UID.
- Pending C-GET/MOVE responses require all four sub-operation counters; terminal responses may omit
  them. N-ACTION/EVENT-REPORT replies preserve the corresponding Type ID when supplied for a reply.
- Every outstanding request ID stays registered until a terminal response; Pending never retires it.
- A C-STORE without a Dataset and a C-FIND without an Identifier are answered with Processing Failure
  and never reach the provider: PS3.7 D.3.3.1 makes those data sets part of the request, and answering
  Success for an instance that was never sent (or for a query with no keys) is worse than failing.
- On an association-level protocol violation the client sends A-ABORT before dropping the association
  (PS3.8 §9.3.8), and `AssociationReleased` is reported only when the peer actually confirmed the
  A-RELEASE-RP.
- `Priority`: Low = 2, Medium = 0, High = 1; the default is Medium.

### 11.4 Server and client

- The server implements `ServiceProvider`; every operation has a default that refuses, so a provider opts
  in only to what it serves. The trait is an `async_trait`. Each operation also has a `*_with(request,
  &AssociationInfo)` default method that forwards to the plain form; override it to read the peer's
  calling/called AE (peer-asserted, not authenticated). `FileStoreProvider` is the built-in Storage SCP
  that writes each instance as `<sop-instance-uid>.dcm` into a directory. When the instance arrived
  through a bare-dataset spool it is copied verbatim behind a rebuilt preamble/meta group
  (`DicomFile::save_received`), skipping the parse→encode round trip; this is pass-through only, so a
  provider that edits or transcodes must use `save_with`. The receive path still writes and re-reads
  the spool (three passes); a direct-to-file sink is a separate design.
- The service-class SCP initiates N-EVENT-REPORT. Without role selection the acceptor is SCP by default;
  the sender is gated by the same SCU-role predicate the receiver validates with, and a report with no
  registered handler is answered `Unrecognized Operation` rather than left unacknowledged.
- **The client reads the socket only while an operation is in flight.** A report the SCP pushes after the
  last response therefore stays unread until the next request or `release()`. Both answer it: an
  operation's read loop dispatches pushed requests, and `release()` first drains whatever already arrived,
  then answers a report that is still in flight before waiting for the A-RELEASE-RP (so a client that goes
  idle after its last C-STORE/C-FIND still confirms the report and still releases cleanly). There is no
  background reader task per association — that keeps the client's ownership and cancellation simple — so
  an application that must react to a report immediately has to keep an operation in flight (a heartbeat
  C-ECHO loop, or the next request). `serve_events` is deliberately not part of the API.
- A Modality Worklist C-FIND is built from the Scheduled Procedure Step Sequence (§K.6.1.2.2), not from a
  Query/Retrieve Level; a strict MWL SCP rejects a stray `(0008,0052)`.
- The client negotiates presentation contexts on the first request and **must renegotiate when switching
  SOP class**. `DicomClient::association()` exposes the open association for inspection.
- Concrete request objects (`CEchoRequest`, `CStoreRequest`, `CFindRequest`, `CGetRequest`,
  `CMoveRequest`, and `NServiceRequest`) convert into `DicomRequest` and can be passed together to
  `DicomClient::send_requests` for mixed C-ECHO, C-STORE, C-FIND, C-GET, C-MOVE and N-service traffic.
  The optional `DicomRequestQueue` builder and `send_queue` wrapper use the same path. The client
  negotiates the union of contexts and role selections once, limits in-flight requests by the
  asynchronous-operations window, and routes callback events by Message ID; `send_batch` and the
  existing typed send methods remain compatibility convenience APIs with typed return values.
  C-GET drains earlier requests and blocks later admissions until completion, allowing reverse C-STORE
  traffic without competing streamed writes. Each distinct source storage syntax has its own context;
  mixed requests support cancellation by active Message ID. A C-CANCEL that arrives before the request's
  dataset (so no cancel slot exists yet) is remembered and applied when the slot is registered.
- Reverse C-STORE on a C-GET association requires role selection; register a handler with
  `with_reverse_store_handler` or `collect_reverse_stores` and declare its storage SOP classes.
  C-MOVE delivers C-STORE on a separate association to the configured destination AE.
- Received bodies obey configured limits even below the spool threshold. A spooled body is parsed through
  the same lazy value windows a file gets, and its deflated form is decompressed under
  `ReadOptions::deflated_memory_limit`, so a large instance costs a temp file plus the frames actually read
  instead of its whole decompressed size in RAM (`DicomFile::open_dataset_body` returns the spill that backs
  those windows); the wire spool stays attached for a verbatim `save_received`. Both temp files live in
  `SpoolConfig::dir` (default the OS temp directory) and are deleted when the instance drops, after the
  provider is done with it: the value windows read from them, so neither may be removed at receive time. A
  body materialised outside that pipeline (a client-side response) is inflated under
  `ReadOptions::max_inflated_bytes` instead.
  Blocking file reads and parsing run on the blocking pool. A dataset that cannot be decoded is answered
  `0xC000` (Unable to process), distinct from a resource shortfall (`0xA700`); this holds for the reverse
  C-STORE path too, which answers the command even though the dataset never became a request, instead of
  dropping the association.
- Sub-operation counters must be populated from the actual results. Returning a defaulted summary makes a
  failed C-MOVE report success.
- `max_clients` must actually be enforced (a semaphore or equivalent); a config field that no code path
  reads is a bug. The same applies to `association_timeout` on the server side.
- Every socket write is bounded by `write_timeout` (server and client, default 60 s): a peer that
  negotiates an association and then stops reading otherwise parks the connection task and its client
  slot forever. The clock restarts on progress, so a slow transfer is never cut off; expiry is
  `NetworkError::WriteTimedOut` and is fatal.
- C-ECHO is Verification-only (PS3.4 §C.2): both the high-level client and the expert `Association`
  refuse any other SOP class before proposing a context, and an association stays usable afterwards.
- A C-MOVE delivery that fails for one instance (a SOP class the destination did not accept, a role it
  did not grant, a dataset this side cannot transcode) is one failed sub-operation: the batch records it
  and continues with the next file (PS3.4 §C.4.2). Only `is_fatal` failures end the association.
- A response is followed by its dataset exactly when `(0000,0800)` says so (PS3.7 Table 9.3-5). The SCU
  consumes that dataset even when the caller has no use for it; a dataset without the announcement is
  tolerated only for C-ECHO, and a response dataset on the wrong context is a protocol error.
- A peer cannot hold an association by stalling *inside* a message: while a command still awaits its
  dataset, or a command/dataset PDU sequence is only partly received, the wait for the next PDU is
  bounded by `progress_timeout` (`ServerOptions::progress_timeout` /
  `ClientOptions::progress_timeout`; default 60 s, `None` disables it). The bound is per PDU, so a slow but
  progressing transfer is never cut off, and an idle association stays unbounded. The stalled
  association is ended with A-ABORT.
- TLS client trust is platform-first: with no CA bundle the client trusts the OS root store
  (`rustls-native-certs`), and a bundle pins the anchors instead of extending them. The certificate is
  verified against `server_name` when set, otherwise the peer address; `accept_any` skips verification
  and is only for tests (PS3.8 §9.3). Built server/client TLS configurations are cached per distinct
  on-disk material, so a repeated handshake does not reload PEM files or the trust store.
- Every association rejection and abort path logs a `tracing::warn!` with the reason, so a peer's
  "cannot connect" report is diagnosable.

---

## 12. Serialization, Media, SR, Printing, Anonymization

### 12.1 DICOM JSON (JSON-01/02)

- Tag keys are 8 hex digits `GGGGEEEE`.
- A value lives in exactly one of `Value` (array), `InlineBinary` (base64) or `BulkDataURI`.
- A deferred value (a `FileWindow`/`StreamWindow`/`TempFileSpill`) is written as `BulkDataURI` when
  `JsonOptions::bulk_data_uri` names one, and is then never materialised; otherwise it is base64-encoded.
- `BulkDataURI` is legal only for the PS3.18 F.2.2 VRs (DS, FL, FD, IS, LT, OB, OD, OF, OL, OV, OW, SL,
  SS, ST, SV, UC, UL, UN, US, UT, UV); deferring any other VR by URI is an error, never a silent drop.
  Exactly one of the three carriers may be present; `InlineBinary` is rejected for a text VR, and a
  `BulkDataURI` must be non-empty. When a provider supplies a value it is consulted for every
  allow-listed VR (including DS), so a provided value is not silently re-derived.
- The **DICOM file writer** (not the JSON writer) refuses a value that is only a `BulkDataURI` (nobody
  hosts those bytes for a DICOM file), a duplicate `(group,element)`, and non-ASCII text with no declared
  charset; those are typed errors rather than zero-length or `?`-masked output. The file writer rejects
  two values for one `(group,element)` wire tag, including a creator-less and a creator-bound key; the
  JSON writer re-checks key collisions so its output never emits a duplicate key.
- Native XML (PS3.19) carries `xml:space="preserve"` on the root and never encodes Group Length.
- A private data element is written as `gggg00ee` with its `privateCreator` attribute; one without a
  creator is an error. A `<Fragment>` has no Native XML representation and is a typed error.
- PN uses the three groups (Alphabetic / Ideographic / Phonetic).
- Numeric mode is configurable (AsNumber / AsString / PreferablyAsNumber); DS keeps trailing zeros.
- **Group length elements `(gggg,0000)` must be stripped at every level of the tree.**
- The reader tolerates attribute order and unknown attributes.

### 12.2 Media (DICOMDIR, MEDIA-01..03)

- Offsets in DICOMDIR are **absolute byte offsets from the first byte of the file**, including preamble,
  `DICM` and file meta.
- **Record item offsets must come from the encoded layout**, not from searching for trailing
  `FFFE,E000` headers. A record containing an embedded sequence (an icon, for instance) makes a header
  search return the wrong item — a PATIENT record would be mistaken for a STUDY. The writer encodes the
  directory once with zero offset placeholders, walks the encoded dataset structurally (skipping nested
  sequences by their own header), and patches the four offset attributes in place; the old scheme's
  pre-measure pass charset-encoded every string value twice.
- `add_file` deduplicates through Patient → Study → Series → Instance, reusing nodes by UID.
- Type 1 record keys are required, never fabricated (PS3.3 F.5-1..F.5-4): a source dataset without
  PatientID, StudyDate/StudyTime/StudyID, Modality/SeriesNumber or InstanceNumber fails `add_file` instead
  of indexing a record with an invented value. A second record claiming the same ReferencedFileID is the
  same file twice and is rejected.
- The Basic Directory IOD has **no SOP Common module**: its identity is the file meta
  `(0002,0003) MediaStorageSOPInstanceUID`, kept stable across saves; there is no dataset `(0008,0018)`.
  A directory loaded without `(0002,0003)` gets one generated once on the next save.
- Records inherit the directory dataset's SpecificCharacterSet when saved: a record without its own
  `(0008,0005)` gets the declaration so its encoding is self-describing and a re-save is byte-stable.
- `(0004,1130) File-set ID` is Type 2: it must be present, may be empty, and is validated as `CS` with
  the 16-character PS3.5 limit; a longer value is an error rather than a truncated ID.
- `DicomDirectoryBuilder` follows `ScanErrorPolicy`: an unreadable file is skipped (with a warning) by
  default, matching the scanner, and fails the build only under `Stop`. A file that parses but cannot be
  recorded is always an error. The scanner follows file symlinks but skips symlinked directories, so a
  directory cycle cannot hang a scan.
- Record offsets are written as 32-bit `UL` values: a directory larger than 4 GiB is reported, never
  truncated.
- Referenced File IDs are validated, not copied: each component is 1-8 characters of `A-Z`, `0-9` or `_`
  (PS3.10 §8.2/§8.5) and a File ID has 1-8 components. A caller path such as `img.dcm` is rejected, so
  callers must map names (the scanner uppercases stems). Components are split on `\` — the separator of
  `(0004,1500)` — and on `/`, on every host alike: a File ID is not a host path, so the accepted spelling
  must not depend on the platform.
- A DICOMDIR is always Explicit VR Little Endian (PS3.10 §8.1); `from_bytes` normalizes the loaded dataset
  so a re-save stays conformant. A non-conformant big-endian source is still readable: the record scan
  follows the source's byte order, so its stored links keep naming real item positions.
- Reading a directory is iterative: the record scan walks item headers (skipping nested sequences by their
  own header), and `walk()`/`validate()` use explicit stacks, so a crafted directory with tens of thousands
  of nested records cannot overflow the thread stack.
- When a file's bytes cannot be matched to the record items (a dataset round-trip, a deflated payload, or
  a broken link chain), the records keep file order and the hierarchy is flattened. The flattening is
  logged as a warning only when the directory *stores* links (a nonzero OFFSET_NEXT/LOWER/FIRST_ROOT/
  LAST_ROOT); a directory that never had a hierarchy is not a problem worth a warning.

### 12.3 Structured Reports (SR-01/02)

- There are 15 SR value types (including `SCOORD3D`) and 7 relationship types.
- A code item has **no short/long tag family pair**. The value slot is chosen by length or by URN:
  `CodeValue (0008,0100, SH)`, `LongCodeValue (0008,0119, UC)`, `URNCodeValue (0008,0120, UR)`. Scheme,
  meaning and version are `(0008,0102)`, `(0008,0104)` and `(0008,0103)`.
- Content items form a tree; preserve it. `children_borrowed()` exposes the stored child datasets
  zero-copy for readers; `children()` still clones owned items for mutation.
- The document dataset **is** the root content item (PS3.3 C.17.2): ValueType CONTAINER, the document
  title in ConceptNameCodeSequence and ContinuityOfContent live at the top level, and every item of the
  top-level ContentSequence is a child with a RelationshipType. `StructuredReport::set_root` hoists a
  root container into the dataset; `content_items`/`set_content_items` read and replace its children.
  A by-reference relationship target carries only (0040,DB73) and no ValueType.
- All 15 value types are buildable and readable: `ContentItem::value()` returns a `ContentValue`, and
  SCOORD/SCOORD3D/TCOORD/WAVEFORM carry their macro attributes (`GraphicData` FL pairs/triplets,
  `ReferencedFrameOfReferenceUID` for SCOORD3D, one of the three temporal reference lists, the
  waveform channels). Point counts and the closed POLYGON are checked at construction (C.18.6–C.18.9).
- `StructuredReport::validate` checks common SR document attributes (identity, instance/content date/time,
  study/series identity, Type 2 patient/study/equipment fields), completion/verification and the conditional
  verifying observers. It rechecks imported value macros, coded-entry cardinality, finite spatial/temporal
  data, reference identity and by-reference paths.
- PS3.3 C.18.1: a NUM item has a Type 2 Measured Value Sequence (zero or one item); an empty sequence is
  valid only with the Type 1C Numeric Value Qualifier Code Sequence, which explains the missing value.
- PS3.3 C.18.3/C.18.4/C.18.5: a COMPOSITE, IMAGE or WAVEFORM item carries exactly one Referenced SOP
  Sequence item, so the constructors take a single reference.
  It does not certify a clinical template (TID) or every SOP-specific relationship table.
- WAVEFORM channel pairs live inside each ReferencedSOPSequence item (C.18.5).
  `waveform_references()` preserves per-reference selections; the legacy common-channel `value()` view
  returns None for references with different selections, rather than inventing associations.

### 12.4 Printing (PRINT-01/02)

- Film Session / Film Box / Image Box / Presentation LUT are dataset-backed models.
- Layout rendering reuses the render pipeline (BorderDensity film area including the letterbox around a
  fitted image, EmptyImageDensity only for an image box area that holds no image, Trim box, per-cell
  aspect-fit, Polarity REVERSE, the MinDensity/MaxDensity window and the SmoothingType filter). All of these
  are Film Box attributes (Table C.13-3) read from the dataset; an Image Box SmoothingType overrides the
  film value (Table C.13-5). The Presentation LUT, polarity and density window are pointwise stages
  composed into one 256-entry table and applied in one pass; smoothing and downscaling keep their order.
- `Trim` surrounds **each image** on the film (Table C.13-3), so the border is drawn per image-box cell,
  not once around the film's outer edge.
- `MagnificationType` treats `REPLICATE` and `NONE` as nearest-neighbour (no interpolation) and
  `BILINEAR`/`CUBIC` as bilinear; a cubic kernel is not implemented, and `NONE` must not silently
  interpolate like `BILINEAR`.
- Min/MaxDensity exist only on the Film Box (Table C.13-3): Table C.13-5 gives the Image Box no density
  attributes, so there is no image-box override.
- Verify every tag against PS3.3 before use: `(2010,0120)` is MinDensity, `(2010,0500)` is
  ReferencedFilmSessionSequence, and `(2010,0510)` is ReferencedImageBoxSequence.
- The Presentation LUT Descriptor is strict (PS3.3 C.11.4.1): bit depth 10-16 (never 8), first mapped value
  always 0, one sequence item, and entries right-justified in 16-bit words (`word & ((1 << bits) - 1)`; High
  Bit = Bits Stored - 1, PS3.5 §8.1.1).

### 12.5 Anonymization (ANON-01)

- The PS3.15 profile is driven by a CSV table whose contents match fo-dicom's DefaultProfile.
- Options are a bitmask (`AnonOptions`): the Basic Profile is the baseline, a single `AnonOption`
  implies it, and for each CSV row the highest enabled column with a non-empty cell wins while the
  first matching row wins (fo-dicom `LoadProfile` + `FirstOrDefault`). `AnonOptions::bit(..)` requests
  one column without the baseline, which is what fo-dicom's options-only calls do.
- Actions: `X` remove, `Z` zero-length, `D` replace with dummy, `U` replace with a new UID, `K` keep,
  `C` clean. Under `RetainLongModifDates` (PS3.15 E.3.6) a `C`/`U` date or time is shifted by a constant
  offset instead of blanked, so intervals between studies survive; a dummy is always syntactically legal
  for its VR (`000Y` for AS, a reserved `example.invalid` URL for UR, `0` for DS/IS).
- UID replacement must stay consistent **within one anonymizer instance**, otherwise references break.
  `replaced_uids_arc()` returns a shared snapshot (one refcount bump); while a snapshot is held, the next
  anonymize pass detaches it and copies the map once, so hold snapshots briefly and use
  `replaced_uids()` for a detached copy.
- Recurse into sequences; an `X` action removes the whole sequence, not just its children. A
  blanking action (`D`/`Z`/`U`/`C`) on an encapsulated fragment sequence replaces it with an empty
  sequence of the same tag and VR, so no fragment payload (an icon, a private blob) survives.
- The `D` action must respect VR: numeric-string VRs (DS/IS) get a valid number such as `"0"`, never the
  word `ANONYMOUS`.
- De-identification is declared, not implied (PS3.15 E.1.1): when the Basic Profile column is in effect,
  `anonymize_in_place` sets PatientIdentityRemoved `(0012,0062)` = `YES` and DeidentificationMethod
  `(0012,0063)`. An options-only run (`AnonOptions::bit(..)` without the baseline) removes only what its
  columns select, so it writes no declaration — the PHI may still be there.
  `anonymize_file_in_place` syncs MediaStorageSOPInstanceUID with the anonymized dataset; when the Basic
  Profile column is in effect it also drops the identifying file-meta entries (source/sending/receiving AE
  titles, private information), which the writer replaces with radicom's own implementation description on
  save. An options-only run leaves the file meta untouched.

---

## 13. Error Model

- Every public API returns `Result<T, Error>`; `radicom::Error` is an enum (`Data`, `Validation`, `File`,
  `Reader`, `Writer`, `Codec`, `Imaging`, `Io`), and the network crate reports its own `NetworkError`.
- **Never panic** on any input, including peer-controlled network data. For buffer reads this is
  structurally enforced: `ByteBuffer::data()` and `get_byte_range()` return `io::Result`, so a failed read
  of a deferred value is a typed error rather than a panic.
- Parse errors must carry position information (`ReaderError::Eof { position, needed }`) so malformed
  files can be located.
- Write path errors and read path errors stay distinguishable, because only the read path is tolerant.

---

## 14. Intentional Divergences from fo-dicom (not defects)

| ID | Divergence | Reason |
|---|---|---|
| D7 | Four .NET image backends collapse into one `RawImage` for the pull API, the row-oriented `ImageSink`/`RowTarget` abstraction for streaming, and the optional `radicom-image` adapter crate | no equivalent platform bindings in Rust |
| D10 | No built-in codecs; `radicom-codecs` provides them | mirrors `FO-DICOM.Core` ↔ `FO-DICOM.Codecs` |
| D11 | No second JSON backend | serde covers it |
| D12 | No `opentelemetry` dependency; `tracing` field conventions instead | avoid an extra dependency |
| D13 | JSON `NumberMode::default()` is `PreferablyAsNumber`, not fo-dicom's `AsNumber` | fo-dicom writes `1` for `"0001"` and loses the stored text; `AsNumber` reproduces it when byte compatibility is required |
| D14 | The two retired MIME/XML transfer syntaxes keep `is_retired = true` | fo-dicom's transfer-syntax initializers omit the flag its own UID dictionary sets |
| D15 | A streamed C-STORE sends one PDV per P-DATA PDU instead of one buffered dataset | peak memory stays O(max-PDU); the reassembled message is identical, only framing differs |
| D16 | A deferred buffer is written as JSON `BulkDataURI` only when `JsonOptions::bulk_data_uri` names one | naming a URI means hosting the bytes, which is the caller's job; the default stays byte-compatible with fo-dicom |
| D17 | Anonymizer selection is the `AnonOptions` bitmask; a single `AnonOption` implies `BasicProfile \| it` | matches fo-dicom's `[Flags]` options and its CSV merge order; a single exclusive column would leave PHI in place |

---

## 15. Known Deviations (do not copy these; fix them when you touch the area)

There are **no open deviations**: the implementation matches the intended design recorded in this
document. Record any deviation found later here — as a defect, not a contract — instead of letting it be
mistaken for current behaviour to copy.

Two behaviours are occasionally reported as defects but are deliberate, so they are not open deviations:
buffer reads are fallible (see §6) and the receive side caps one PDU at 256 KiB (§11.2). The
defined-length non-private `UN` tolerance and its item-shape probe are specified in §7 ("CP-246
condition").

Known limitations (recorded so they are not mistaken for conformance):

- An ICC profile `(0028,2000)` is not applied by default rendering and is not written into output
  images unless the caller asks: `render_with_icc` applies the in-core helper and
  `PngSink::set_icc_profile` writes `iCCP` for the profile it is given.
- A streamed codec decode spools the frame to a private file in the OS temp directory and unlinks it
  as soon as the reading window takes the handle. On a platform that refuses to unlink an open file
  the handle keeps serving the bytes, but the spool stays behind as a cleanup artifact.
- `YBR_FULL_422`/`YBR_PARTIAL_422`/`YBR_420` frames with an odd `Columns` are rejected instead of
  rendered.
- `(7FE0,0001)`/`(7FE0,0002)` extended offset tables are read as plain values and never generated; a
  transcoded dataset drops them rather than carrying stale offsets.
- `CUBIC` magnification falls back to bilinear.
- ISO 2022 IR 159 (JIS X 0213) is not decoded: a designation for it keeps the text as replacement
  characters rather than pretending the bytes are JIS X 0208.
- The scanner follows file symlinks but skips symlinked directories; a file reachable only through a
  symlinked directory is not indexed.
