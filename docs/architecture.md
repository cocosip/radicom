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
6. **Lenient reading, strict writing** — the read path tolerates malformed data (T1–T10, legacy
   padding and non-conformant network peers); the write path guarantees standard compliance unless
   an explicit compatibility option asks for a legacy-preserving encoding.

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
  The private GE Implicit VR Big Endian syntax sets `swap_pixel_data`, so the dataset is little
  endian while native OW Pixel Data words are big endian for reading and writing.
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
- **Implicit VR reads and typed inserts resolve ambiguous VRs from the dataset.**
  `US or SS` (`PixelPaddingValue`, `Smallest/Largest*PixelValue`, …) is `SS` when
  `Pixel Representation (0028,0103)` is 1, and `Pixel Data` is `OW` in every implicit-VR dataset
  (PS3.5 §8.2: `OB` requires an explicit VR). In an explicit-VR dataset Pixel Data is `OB` when
  encapsulated or when Bits Allocated ≤ 8, otherwise `OW`. Set Bits Allocated and Pixel Representation
  before inserting pixel values. `OW` preserves every word of a 32- or 64-bit sample. An explicit
  `insert_value_with_vr` still uses the caller's VR.
- **Integers must fit their binary VR.** `insert_value` panics for an out-of-range value (for example
  `70000u32` into `ROWS`, VR `US`); `try_insert_value`/`try_insert_value_with_vr` return a typed
  `Error::Data` instead. Values are never wrapped into the target width.
- **A private creator reservation is scoped to one Item** (PS3.5 §7.8.1). The reader starts
  each Item with an empty creator table and restores the enclosing table on exit. An unreserved
  element keeps its raw wire tag on read. Full `Dataset::validate()` rejects a missing or
  mismatched local creator and duplicate private identifiers within a group and Item;
  `validate_values()` checks VR content and multiplicity recursively without any reservation
  checks or assigning creators, for legacy data imports.

---

## 4. Character Sets (ENC-01..04)

- Driven by `(0008,0005) Specific Character Set`, including ISO 2022 escape-sequence switching and
  multi-byte encodings.
- Decoded values are always UTF-8.
- A `SpecificCharacterSet` list with an **empty leading term declares the default repertoire**
  (PS3.5 §6.1.2.5.4 / CP-965): `\ISO 2022 IR 58` starts in ISO-IR 6 and reaches GB 2312 through an
  `ESC $ ) A` designation; the remaining terms are the alternates an escape may switch into. Writing a
  value with no declared charset (and no parse-time fallback) is an error when the text is non-ASCII,
  because the default repertoire cannot carry it (§7).
- The encoder tries one repertoire per segment, then switches within the segment as needed.
  It restores the initial G1 repertoire before delimiters and at the end of the value
  (PS3.5 §6.1.2.5.3). IR 148 uses `ESC - M`. IR 58 writes only the 7,445 assigned GB 2312 cells
  and accepts GBK extensions on read. A character outside all declared ISO 2022 repertoires becomes `?`.
  `DicomWriter::validate_text_encoding` checks whether stored strings round-trip, including nested
  items, without writing a file. It also enforces PS3.5's PN rule: the first component group uses
  Value 1 only, with no escapes for names representable there, so the opt-in check rejects a legacy
  alphabetic group that requires a code extension; default output retains legacy write
  compatibility. Local charset declarations take priority over inherited declarations, which in turn
  take priority over parse-time fallbacks.
- **Single-byte `ISO_IR nnn` terms must map to the corresponding ISO-8859-x**, never to a Windows code
  page: `ISO_IR 109/110/126/127/138/144/148` map to `iso-8859-3/4/7/6/8/5/9`. The exception is
  `ISO_IR 166`, which maps to `windows-874` — the WHATWG alias of TIS-620, and a superset of it.
- `ISO_IR 203` / `ISO 2022 IR 203` map to ISO-8859-15 (`ESC - b` for the ISO 2022 form).
  `encoding_rs` aliases `iso-8859-1` and `iso-8859-9` to the Windows-1252/1254 supersets, so the
  **writer pins** declared `ISO_IR 100`/`ISO 2022 IR 100` to code points U+0000..U+00FF and
  `ISO_IR 148`/`ISO 2022 IR 148` to the ISO-8859-9 repertoire; out-of-repertoire characters become
  `?`, never Windows bytes (`€` is not written as `0x80` under `ISO_IR 100`). `ISO_IR 13` /
  `ISO 2022 IR 13` are written in JIS X 0201 only (ASCII, `¥`, `‾`, half-width katakana), while decoding
  stays lenient Shift_JIS. `ISO_IR 149` is not a Defined Term (only `ISO 2022 IR 149` is); it remains a
  lenient decode alias for EUC-KR.
- `charset_encoding()` returns the WHATWG encoding, so `ISO_IR 100`/`148` resolve to windows-1252/1254.
  Calling `.encode()` directly on that value can emit bytes outside the DICOM repertoire; the writer and
  `encode_multi_charset_with` apply the strict repertoire instead.
- An unrecognized term falls back to `windows-1252` (never fails to decode); `is_known_charset`
  exposes the detection so a caller can report the fallback.
- Delimiter resets are VR-aware (PS3.5 §6.1.2.5.3): only multi-valued VRs reset to Value 1 at `\`;
  single-valued `LT`/`ST`/`UT` treat a backslash as literal text in the same charset segment, and
  `PN` also resets at `^` and `=`. Reader and writer share the rule through
  `decode_multi_charset_for_vr` / `encode_multi_charset_declared_for_vr`.
- Private Creator text is decoded with the active `SpecificCharacterSet` (or the configured fallback
  encoding) and has its trailing padding trimmed before interning, so a legacy creator encoded in a
  declared non-default repertoire keeps its identity; validation and writing still require the stored
  creator value to be in the Default Character Repertoire (PS3.5 §7.8.1).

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
  spelling is only tolerated on input. A bare offset is four digits (never two) and may follow any valid
  DT precision (`20240101-0500`, `202401011200-0500`); `2024-2025` remains a year range because `-2025`
  is not a legal offset. Either endpoint of a DT range can carry an explicit offset
  (`…-20240101130000-0500`, `20240101120000+0100-…`); an offset's `-` is a sign, not a range
  separator. Second `60` is the leap-second syntax and is accepted in TM and DT.
  UI accepts digits and dots only, never spaces, and at most one trailing NUL, which is legal only after an
  odd length of the entire field including delimiters and only on the final UID. UC allows ESC
  (ISO 2022 escapes) and rejects every other C0 control, including TAB, and DEL.
  Control characters below 0x20 (except the allowed escapes) and DEL (0x7F) are rejected in text VRs.
  AE is VM 1-n: every `\`-separated component has its surrounding spaces/NULs trimmed, must be
  non-empty and not all-blank, at most 16 printable Default Character Repertoire bytes, and contain no
  backslash. An entirely empty AE field is the only empty form accepted. A non-empty multi-valued UI
  field requires every component to be a valid UID (no empty component).
- DA, TM and DT **ranges must be ordered**: `20240307-20240305` and `120000-090000` are validation
  errors. DA (always full precision), complete (`HHMMSS`) TM and complete DT components are ordered;
  components of different precision are not comparable (`0900` may mean `09:00:xx`) and are accepted.
  A DT range with explicit offsets on both endpoints compares absolute instants, not wall clocks;
  mixed known/unknown offsets cannot be ordered without the dataset's TimezoneOffsetFromUTC, so they
  are accepted. A negative offset on either endpoint is a sign, not a range separator. Fractional
  seconds participate in ordering, and second `60` is valid leap-second syntax in TM and DT. Query
  validation accepts an open start or end (`-20240305`, `20240305-`, and the TM/DT equivalents); the
  bounds are compared only when both are present.
  fo-dicom's `ValidateDA`/`ValidateDT` never compare the two sides; a backwards range can never match a
  query, so rejecting it is deliberate hardening rather than parity.
- UR (0008,0120) has no dedicated validator in fo-dicom either: it is checked only for length, the
  default repertoire and the general text rules (no control characters, no backslash). A URL is not
  parsed or normalised, so any 0–2^32-2 byte conformant string round-trips unchanged.
- VM checks honour the multiplicity step: `2-2n` requires an even value count, `3-3n` a multiple of three.
- A binary numeric/AT value must be a whole number of VR units; a length that is not a multiple of the
  unit is rejected instead of being padded or truncated on write. Reading with
  `ReadOptions::convert_wrong_length_to_un` opts into preserving such a value as `UN` instead (see §7).
- Every value of Specific Character Set (0008,0005) must be one of the PS3.3 C.12.1.1.2 Defined Terms,
  matched exactly after trimming spaces (`iso_ir 100` is not a term, and `ISO_IR 149` is lenient decode
  only); a zero-length first value means the default repertoire. A set may appear only once in the list
  (`ISO_IR 100` and `ISO 2022 IR 100` are the same set). `ISO_IR 192`, `GB18030` and `GBK` prohibit code
  extensions and must be the sole value. Validation and writing reject a lone ISO 2022 term.
  A multi-valued list uses the ISO 2022 code-extension terms
  (Table C.12-3/C.12-4), its first value must be single-byte (an empty first value means
  `ISO 2022 IR 6`) and multi-byte alternates are allowed only from value 2.
  Private Creator Data Elements `(gggg,00xx)` are at most 64 characters, single-valued, and
  validated in the Default Character Repertoire regardless of `(0008,0005)`: non-ASCII, ISO 2022
  ESC, control characters including a raw NUL, and the multi-value backslash are rejected
  (PS3.5 §7.8.1). Reading accepts a creator slot with any string VR (`LO`, `SH`, `ST`, `LT`, `UT`,
  `UC`, `CS`) and binds its block; NUL padding is trimmed from the stored value. The default writer
  normalizes such a slot to `LO`; `WriteOptions::vr_normalization = VrNormalization::Preserve`
  keeps the source VR. PS3.5 scopes creator reservations to their Item; legacy files that declare
  a creator only at a parent level can opt into `ReadOptions::inherit_private_creator`.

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
- Underlying filesystem failures surface as `FileError::Io { kind, message }`, preserving the original
  `std::io::ErrorKind` so callers and the network layer can distinguish a resource failure (disk full,
  permission, `FileTooLarge`) from malformed DICOM data (`FileError::InvalidFormat`/`Other`).
- **`FileWindow` is a region on disk, not loaded content.** Any path that promises not to read large
  values must not call `data()`. A failed read from a `FileWindow` or a `StreamWindow` (the temp-file
  spill) returns a real `io::Error` instead of panicking; the `StreamWindow` spill error is sticky,
  because the source is consumed and cannot be retried. Once `data()` has materialised a `FileWindow`,
  `get_byte_range`/`copy_to` serve from that cache instead of re-reading the file; a failed
  materialisation leaves the cell empty and the disk path intact.
- **`CompositeBuffer::data()` caches only the final concatenation.** It fills the cache once through
  range reads over the parts without materialising child composites. `get_byte_range` reuses a built
  cache without building it and `copy_to` always streams the parts.
- Byte sources and targets are generic over `Read + Seek` / `Write`, so memory and files share one
  parser implementation.
- Async code must not perform blocking file IO on a runtime worker thread; use `spawn_blocking`.

---

## 7. Reader (RD-01..05) and Tolerance Rules T1–T10

The reader emits observer events and does not build datasets directly. It tracks nested levels in an
explicit heap stack, so parsing never consumes call stack, and the depth cap defaults to 256.

Wrong-length binary numeric/AT values are a compatibility opt-in, not a default rewrite:
`ReadOptions::convert_wrong_length_to_un` (default `false`, pydicom's `convert_wrong_length_to_UN`)
reinterprets a defined-length value of `AT`, `US`, `SS`, `UL`, `SL`, `FL`, `FD`, `SV`, `UV`, `OD`,
`OF`, `OL` or `OV` whose byte length is not a whole multiple of its VR unit as `UN`, preserving the
raw wire bytes without a byte-order swap (so JSON/XML emit `InlineBinary` and validation accepts it).
With the default, the VR stays typed and validation/serialization report the malformed length.

T1 and T2 also apply to the file-meta scanner and the bare-dataset probe. A group-0002 element with
blank VR bytes (`"  "`, T1) takes its length-field width from the group-0002 dictionary VR; an
unrecognised VR (T2) is read with the implicit 32-bit length layout. When T1 encounters an unknown
or private tag with no dictionary VR, the fallback VR is `UN` and the explicit header therefore uses
the `UN` long form (reserved + 32-bit length); a short-form length with no VR annotation cannot be
inferred and stays a malformed stream. A bare dataset is probed by
walking consecutive element headers under the four candidate syntaxes (Implicit/Explicit VR, little
and big endian) and selecting the candidate whose headers stay consistent longest; ties keep the
implicit little-endian reading. A legacy 128-byte preamble without the `DICM` magic is probed at
offset 128 (meta group or bare dataset) and the preamble bytes are preserved on re-save. ACR-NEMA
1.0/2.0 recognition codes are classified from `(0008,0010)` but the legacy ACR-NEMA wire encoding is
not parsed and such files remain unsaveable.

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

Truncation is distinguished by position: EOF inside a sequence or item (a missing item/sequence delimiter
or a cut value) marks the parse partial (`ReadOutcome::Suspended` with `partial_on_eof`) or returns a
typed `ReaderError::Eof`. A top-level trailing partial header keeps the complete elements before it (T8)
but is marked partial when `partial_on_eof` is enabled; with `partial_on_eof` off it ends the level
cleanly for whole-dataset parsing. `open_dataset_body` enables partial parsing and converts any
non-`Success` outcome to a typed error, so a truncated body never becomes a silently shortened dataset.
`partial_on_eof` also controls whether an incomplete nested parse becomes `Suspended` or an error.

**CP-246 condition**: a `UN` with *defined* length that is **not private** is read as a sequence whose
inner content is little endian even when the outer syntax is big endian. Inverting this condition makes
big-endian UN sequences read the wrong length. The same *item-shape probe* the private path uses is
applied first: a defined-length non-private `UN` whose content does not start with an item or sequence
delimiter is kept as raw `UN` rather than parsed as implicit elements inside a bounded window.

A fragment sequence's `FFFE,E0DD` item delimiter **must consume its 4-byte length field**, exactly like
the `FFFE,E000` item branch does. Breaking out without consuming it desynchronises the stream for every
remaining element.

An odd-length parsed fragment is exposed padded to even for consumers, but its declared wire content
length is kept in a sidecar. A Basic Offset Table written against the declared wire lengths (for
example entry `11` after an odd 3-byte fragment) is translated to the padded item starts the
in-memory/writer layout uses; the padded layout computes each fragment's start from its exposed item
size while frame extraction slices the exposed buffer back to the declared content length. Installing
an offset table directly (`set_offset_table`) takes padded coordinates and clears the sidecar; any
fragment or table mutation clears the sidecar and rebuilds the lazy layout. On write the odd fragment
is padded to even and the table entries are re-based to the padded item offsets, so the written table,
wire items and extracted frames agree.

Deflated datasets are decompressed with a hard ceiling of `ReadOptions::max_inflated_bytes`
(`DEFAULT_MAX_INFLATED_BYTES`, 1 GiB): a small deflate stream can expand enormously, so the reader stops
at a bytes-written budget rather than trusting the compressed size. Exceeding it returns `Error::Io`
with `ErrorKind::FileTooLarge`. The decoded body stays in memory only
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
- `WriteOptions::vr_normalization` defaults to `VrNormalization::Normalize`: a standard tag whose
  stored VR differs from its dictionary VR is rewritten when the conversion is safe (string to
  string, or binary to binary with the same VR unit). Multi-VR rows use the dataset context
  (`PixelRepresentation` for `US`/`SS`, `BitsAllocated`/encapsulated syntax for `OB`/`OW`). Private
  tags are not normalized, and an unsafe conversion is a typed error. `VrNormalization::Preserve`
  keeps the source VR for legacy byte/semantic round-trips; fixed-width unit checks still apply.
  Binary normalization additionally requires matching `byte_swap_size`, so an `AT`/word value is never
  reinterpreted with a different endian-swap unit while being normalized.
- `WriteOptions::wrong_length_binary` defaults to `WrongLengthBinary::Reject`: a fixed-width binary
  value (`AT`, `US`, `SS`, `UL`, `SL`, `FL`, `FD`, `SV`, `UV`, `OD`, `OF`, `OL`, `OV`, `OW`) whose
  byte length is not a whole multiple of its VR unit is rejected instead of being zero-padded into a
  different value. `WrongLengthBinary::WriteAsUn` writes the raw bytes under `UN` (even-padded).
  The write and length-measurement paths apply the same check.
- String padding is normalized on write: AE is VM 1-n, so each `\`-separated component has
  insignificant leading/trailing spaces and NULs trimmed, must be non-empty, not all-blank, at most 16
  printable ASCII bytes and free of backslash; multi-valued AE stays multi-valued, while an entirely
  empty AE field is written only when it is truly empty. UI has its surrounding spaces/NULs trimmed,
  every component of a non-empty multi-valued UID validated, and the value NUL-padded; an embedded NUL
  in another string VR is rejected. Byte-backed AE/UI values are normalized the same way. The read path
  accepts one legacy NUL pad on string VRs and trims surrounding spaces/NULs on UI and both ends on AE.
- Native `Pixel Data` with `Bits Allocated <= 8` may carry an odd byte count; the writer pads it to an
  even word boundary once and declares the padded length. Wider native samples still require a whole
  VR-unit multiple, and an encapsulated fragment is padded (and its basic offset table re-based) the
  same way without endian swapping.
- Every value is measured once per write: the writer walks the dataset into a `Measured` tree
  (`total`/`vl` per element, payload per item) and the write phase consumes it. An enclosing
  sequence therefore never re-measures a nested value, and a lazy (file-window) buffer is sized
  once instead of once per nesting level. Header and body use the same number, so a length that
  disagrees with its body is structurally impossible. Text whose measurement had to encode it
  (normalized AE/UI, non-ASCII charset text) is cached in that tree so it is not encoded a second time;
  pure-ASCII text stays borrowed from the dataset and is emitted zero-copy.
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
- A file without `(0002,0010)` transfer syntax (a bare dataset) is probed by walking up to 64
  consecutive element headers under Implicit VR LE/BE and Explicit VR LE/BE, choosing the syntax
  whose headers stay consistent longest. T1/T2 explicit headers are recognised; a wrong candidate
  desynchronises within one or two elements, and ties keep the implicit little-endian reading.
  Group-0000 bytes are never accepted as dataset elements. (An ACR-NEMA recognition code is
  assigned only after that parse, so it does not choose the probe order.)
  Bare VR letters are read as ASCII and never reversed.
- An undefined-length first or second element (usually a sequence) must be followed by an item/sequence
  delimiter in the candidate byte order; `0xFFFFFFFF` is identical in both orders, so without this check a
  big-endian sequence header was accepted as little-endian.
- `WriteOptions::explicit_length_sequence_items` controls whether a 32-bit item length is written; the
  4 GiB payload check applies only when that length is actually emitted. Undefined-length items have no
  32-bit length field and are not rejected by that check.

---

## 9. Pixel Data and the Codec Boundary (PIX / CODEC / TR)

### 9.1 This is the normative interface contract for the outside world

Changing it breaks `radicom-codecs`.

- `PixelData` is the **single** read/write gate for pixel data. Codecs, the transcoder and the renderer
  must all go through it; nothing may touch `(7FE0,0010)` directly.
- Pixel Data VR is the core's decision, never the codec's: encapsulated output is `OB` regardless of
  Bits Allocated (PS3.5 §8.2); native output is `OW` for implicit VR at any bit depth and for explicit VR
  above 8 bits (`OB` for explicit VR ≤ 8 bits). `PixelDataVrMode::Compatible`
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
- A transcoder never clones the whole dataset merely to start: encapsulated sources are read in place
  (the per-frame/per-pass helpers clone only the metadata they need) and native sources are cloned
  once for overlay extraction, so the extra whole-dataset copy that used to precede every transcode is
  gone.
- Frame-size math must handle 1-bit packing, YBR 4:2:2 and 4:2:0 chroma subsampling, and multi-frame
  slicing. Single-bit samples pack **continuously** across row boundaries (PS3.5 Annex D), so one frame
  is `ceil(rows * columns * samples / 8)` bytes — not `rows * ceil(columns / 8)`. Multi-frame 1-bit data
  is continuous across *frames* too (PS3.5 §8.1.1 Note 2): frame `n` starts at bit
  `n * rows * columns * samples` and may begin mid-byte, so `native_frame` re-aligns it and `add_frame`
  clears unused bits before appending to the shared byte. All native 1-bit data, including
  Multi-frame Single Bit Secondary Capture, uses LSB-first packing. Zero-sized frames are rejected.
  `DicomFile::normalize_msb_first_pixel_data` explicitly reverses bytes for known legacy input
  through a lazy buffer view before frame slicing. The SOP Class never triggers this conversion.
- 4:2:2 frame size follows the standard formula `Rows * Columns * 2 * bytes` (no column rounding); the
  4:2:0 padded-plane model (`2 * ceil(Columns/2) * Rows`) exists only because 4:2:0 is encapsulated-only
  and the renderer uses padded planes.
- In-memory pixel/element buffers are **host byte order**: reads use `from_ne_bytes` and writes
  `to_ne_bytes`; only `EndianBuffer::data()` swaps for a big-endian file.
- A fragment sequence's basic offset table follows PS3.5 Annex A.4, so appending a fragment to an
  existing stream whose table is empty keeps the table empty instead of starting a partial table at
  the new fragment, while a fresh sequence still builds one from offset zero. Padded fragment item
  offsets are indexed lazily when a multi-fragment lookup needs the BOT and invalidated on every
  mutation.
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
- Fixed render stage order: Modality LUT → VOI LUT (window or LUT sequence) → color conversion. The
  renderer does not apply a Presentation LUT; GSPS annotations are a separate post-render pass and print
  rendering applies its own Presentation LUT.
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
  `render_with_info` reports the window/rescale/invert that was actually applied and the decoded frame's
  `ImageInfo` (the same value a sink receives), including the codec-decoded photometric interpretation.
  For an encapsulated multi-frame source, `render_with_info` and `decode_frame` preserve the requested
  source frame's index and total frame count in `info.frame`/`info.frames`, even when a per-frame
  decoder returns the isolated frame as index 0.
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
  decoded-frame min/max. Rescale slope/intercept are resolved per frame: top-level values win, otherwise
  the frame's Pixel Value Transformation Sequence `(0028,9145)` in the shared/per-frame functional
  groups is used, including for automatic min/max/histogram windows and Smallest/Largest bounds.
  `from_histogram` and `from_bit_range` are explicit factories, not part of the dataset chain.
- `DicomImage::is_grayscale()` is true only for `MONOCHROME1`/`MONOCHROME2`; PALETTE COLOR has one sample
  per pixel but is colour data and returns false. Pixel Aspect Ratio `(0028,0034)` (vertical/horizontal)
  scales the displayed height before rotation and before the output scale; translation/pan still work
  in output pixels. The fused band path and the reference geometry apply the same PAR transform
  ordering, so they differ only in memory use, not pixels.
- 1-bit samples are stored values 0/1 and go through the same window/VOI LUT mapping as other monochrome
  data: an explicit window or VOI LUT is honoured (a VOI LUT can map bit 0/1 to arbitrary grey levels),
  while the automatic 0..1 window still produces black and white.
  Both rendering paths read native samples LSB-first regardless of SOP Class.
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
  reserved and are not validated against the request; when an AC is encoded, a valid AE title is echoed
  and a malformed one is written as 16 spaces, so a bad peer title never prevents encoding the AC.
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
  association must be dropped afterwards. `send_c_store_batch` streams each non-transcoded queued item
  through the same framer instead of materializing a whole-instance payload before writing it.
- An A-ASSOCIATE-AC carries `result` plus **one** transfer syntax per context — mandatory by PS3.8
  Table 9-18 even when the context is rejected, where the value is not significant and is not tested
  by the receiver. It carries no abstract syntax; the client refills it from its RQ by context id. A
  peer that echoes a redundant abstract syntax is tolerated (it is ignored), and a peer may answer
  only the contexts it accepted. A non-conformant AC that lists several transfer syntaxes on an
  accepted context is tolerated: the client logs a warning and selects the first listed syntax that
  was actually proposed (zero syntaxes or none proposed remain protocol errors).
- AE titles in A-ASSOCIATE and command sets trim insignificant leading/trailing spaces and NUL
  padding on read. PDU encoding validates the 1..=16 printable ASCII rule instead of silently
  truncating an over-long title. Command-set UIDs and AE fields are trimmed on decode, so a
  NUL-padded C-MOVE destination is not rejected as an unknown AE. Role-selection, extended-negotiation
  and common-extended-negotiation UIDs also trim trailing space/NUL padding, so a padded SOP Class UID
  does not mis-key its context.
- User-information sub-items:
  - Role selection (`0x54`): `uid_len (u16) + uid + scu (1) + scp (1)`.
    Roles describe the association requestor; without a selection for a SOP class, the requestor
    acts as SCU and the acceptor as SCP. A wanted role is covered when the peer's grant for that SOP
    class includes both requested bits (an SCU+SCP grant covers an SCP-only want, not the reverse);
    otherwise the association is renegotiated with the union of configured and requested roles.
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
  before the user information is built. Only classes with a proposed presentation context are sent,
  and only proposed role bits are taken from the AC: unproposed classes or bits are ignored, and an
  unanswered proposal keeps the default roles. A peer's duplicates are tolerated, since some
  implementations send them.
- The message control header of a PDV is read for bits 0/1 only: PS3.8 §E.2 makes bits 2-7 reserved and
  forbids the receiver from checking them.

### 11.3 DIMSE

- The command set is **always** Implicit VR Little Endian, independent of the dataset syntax.
- A command set cannot declare a character set (PS3.7 §6.3): its text uses the default repertoire, so a
  non-ASCII Error Comment (for example a localized OS error) is downgraded to `?` and then truncated to the
  64-byte LO limit instead of failing the encoding and aborting the association.
- Direct command encoding and the generic dataset writer share the same AE/UI rules: a command-set AE
  or UI value is single-valued (a `\`-separated multi-value or an empty AE component is a protocol
  error), AE components are trimmed/validated as 1..=16 printable ASCII without backslash, and UIDs are
  trimmed/validated without spaces or embedded NULs.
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
- `ServerOptions` and `ClientOptions` expose `convert_wrong_length_to_un` (default `false`),
  threaded into every received dataset decode path (C-STORE, C-FIND/C-MOVE/C-GET identifiers,
  N-services and reverse C-STORE). With it enabled, a malformed fixed-width binary value arrives as
  `UN` with its raw bytes preserved.
- `ServerOptions` and `ClientOptions` also expose `outbound_write_options` (default
  `WriteOptions::default()`, strict normalization and length checks). Every outbound and relayed
  dataset — requests, responses, streamed stores and transcoded output — uses it, while dataset group
  lengths are always dropped on the wire. A relay of leniently parsed legacy data can opt into
  `VrNormalization::Preserve` and/or `WrongLengthBinary::WriteAsUn` without weakening the default.
- A C-STORE without a Dataset and a C-FIND without an Identifier are answered with Processing Failure
  and never reach the provider: PS3.7 D.3.3.1 makes those data sets part of the request, and answering
  Success for an instance that was never sent (or for a query with no keys) is worse than failing.
- On an association-level protocol violation the client sends A-ABORT before dropping the association
  (PS3.8 §9.3.8), and `AssociationReleased` is reported only when the peer actually confirmed the
  A-RELEASE-RP.
- `Priority`: Low = 2, Medium = 0, High = 1; the default is Medium.

### 11.4 Server and client

- The default `ServerOptions::supported_transfer_syntaxes` accepts Implicit VR Little Endian,
  Explicit VR Little Endian, Explicit VR Big Endian and Deflated Explicit VR Little Endian, matching
  the transfer syntaxes fo-dicom supports by default. An explicit non-empty list replaces it.
  `syntax_priority` defaults to `SyntaxPriority::Offered`, so the peer's offered order chooses; with
  `SyntaxPriority::Preferred` the default list order above wins (deflated last, after Explicit VR Big
  Endian). A peer that offers Deflated first therefore negotiates it under the default; configure
  `Preferred` or an explicit list to keep uncompressed syntaxes preferred.
- Hosted-server and SCU AE titles trim leading/trailing spaces and NULs before validation and
  comparison; the SCP compares the called AE after the same normalization.

- The server implements `ServiceProvider`; every operation has a default that refuses, so a provider opts
  in only to what it serves. The trait is an `async_trait`. Each operation also has a `*_with(request,
  &AssociationInfo)` default method that forwards to the plain form; override it to read the peer's
  calling/called AE (peer-asserted, not authenticated). `FileStoreProvider` is the built-in Storage SCP
  that writes each instance as `<sop-instance-uid>.dcm` into a directory. When the instance arrived
  through a bare-dataset spool it is copied verbatim behind a rebuilt preamble/meta group
  (`DicomFile::save_received`). After file anonymization with nonempty options or explicit bit-order
  conversion, the received spool stays alive for lazy values and `save_received` uses `save_with`.
  Providers making direct dataset edits must call `save_with`. The receive path still writes and re-reads
  the spool (three passes); a direct-to-file sink is a separate design.
- The service-class SCP initiates N-EVENT-REPORT. Without role selection the acceptor is SCP by default;
  the sender is gated by the same SCU-role predicate the receiver validates with, and a report with no
  registered handler is answered `Unrecognized Operation` rather than left unacknowledged.
  A single high-level `send_n_service` N-EVENT-REPORT request negotiates the SCP role for its SOP class
  (the requestor is the SCP for this service); other N-service single requests keep the default
  requestor role. Reuse requires an accepted presentation context and the applicable role for
  every request. An SCP-only association must be renegotiated for a subsequent SCU operation.
  Single and mixed N-service requests offer Implicit VR Little Endian as a fallback.
  An incoming N-EVENT-REPORT on the SCU side is validated against its accepted presentation context
  and the peer's SCP role with the same request-validation rules as the SCP side; a report on the
  Verification context or on a context/role that was not negotiated is a protocol error and is not
  answered.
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
- In a mixed batch, the first error returned by the response callback stops further callback
  invocations but the batch still parses and drains the remaining responses before returning that first
  callback error; the association stays synchronized and usable (a transport/protocol error during the
  drain takes precedence). The single-request streaming APIs (`send_c_find_stream`,
  `send_c_move_stream`, `send_c_get_stream`) follow the same rule: after the first callback error they
  stop invoking it, drain the rest of that request through its terminal response, and then return the
  first callback error, leaving the association usable.
- Reverse C-STORE on a C-GET association requires role selection; register a handler with
  `with_reverse_store_handler` or `collect_reverse_stores` and declare its storage SOP classes.
  C-MOVE delivers C-STORE on a separate association to the configured destination AE.
- Received bodies obey configured limits even below the spool threshold. A spooled storage body is
  parsed through the same lazy value windows a file gets, and its deflated form is decompressed under
  `ReadOptions::deflated_memory_limit`, so a large instance costs a temp file plus the frames actually read
  instead of its whole decompressed size in RAM (`DicomFile::open_dataset_body` returns the spill that backs
  those windows); the wire spool stays attached for a verbatim `save_received`. Both temp files live in
  `SpoolConfig::dir` (default the OS temp directory) and are deleted when the instance drops, after the
  provider is done with it: the value windows read from them, so neither may be removed at receive time. A
  body materialised outside that pipeline (a client-side response) is inflated under
  `ReadOptions::max_inflated_bytes` instead.
  Blocking file reads and parsing run on the blocking pool. On the C-STORE path a dataset that cannot
  be decoded is answered `0xC000` (Unable to process), distinct from a resource shortfall (`0xA700`),
  and this holds for the reverse C-STORE path too, which answers the command even though the dataset
  never became a request, instead of dropping the association. A received Identifier whose decode
  fails with `InvalidData` is answered `0xC000`, while a message-size or resource failure uses the
  service-specific status from PS3.4 Tables C.4-1 through C.4-3, `0xA700` for C-FIND and `0xA701`
  for C-GET/C-MOVE. Non-storage spooled datasets (C-FIND/C-GET/C-MOVE Identifiers and N-service data)
  are parsed from the opened spool handle with `FileReadOption::ReadAll`, after the real file length
  is checked against the cap and the recorded spool length: the dataset owns its values and stays
  usable after the message body drops, without a whole-input `read_all` copy. A deflated body may
  still spill under `SpoolConfig::dir` and is materialised within the same cap before the spill is
  dropped. Core I/O failures from reading or parsing (including `FileTooLarge`, disk and permission
  failures) remain resource failures; malformed data remains `InvalidData`.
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
  `BulkDataURI` (including an explicit one carried by a value buffer) must be non-empty, and a blank
  provider URI is not a carrier and falls through. When a provider supplies a value it is consulted
  for every allow-listed VR (including DS), so a provided value is not silently re-derived.
- The **DICOM file writer** (not the JSON writer) refuses a value that is only a `BulkDataURI` (nobody
  hosts those bytes for a DICOM file), a duplicate `(group,element)`, and non-ASCII text with no declared
  charset; those are typed errors rather than zero-length or `?`-masked output. The file writer rejects
  two values for one `(group,element)` wire tag, including a creator-less and a creator-bound key; the
  JSON writer re-checks key collisions so its output never emits a duplicate key.
- Native XML (PS3.19) carries `xml:space="preserve"` on the root and never encodes Group Length.
  The root also declares the default namespace `http://dicom.nema.org/PS3.19/models/NativeDICOM`. A
  value carrying a bulk-data URI is written as `<BulkData uri="..."/>` for the PS3.18 F.2.2 VR allow-list
  without materialising the bytes. The WADO-RS URI form requires an absolute HTTP(S) URI with
  a host (PS3.19 A.1.5). The writer checks ports and percent escapes, rejects fragments and preserves
  the original URI spelling when escaping XML. This validation applies only to Native XML.
  PN permits at most three `=`-separated groups with up to five `^`-separated components each.
  A literal CR in text is written as the numeric character reference `&#xD;` because XML 1.0 §2.11
  normalizes literal line endings to LF; LF and TAB stay literal.
- `<InlineBinary>` streams a lazy value through 12 KiB (3-byte aligned) `get_byte_range` reads and
  base64-encodes each range straight into the document, so a deferred buffer is never materialized
  whole; contiguous in-memory values still use a zero-copy slice. Byte-backed text values borrow their
  trimmed UTF-8 instead of copying, and byte-backed numeric VRs format directly into one string without
  per-unit temporary strings.
- A private data element is written as `gggg00ee` with its `privateCreator` attribute; one without a
  creator is an error. A `<Fragment>` has no Native XML representation and is a typed error.
- PN uses the three groups (Alphabetic / Ideographic / Phonetic).
- A parser-internal VR is a typed error in both JSON and Native XML, which never emit placeholder VR
  codes.
- Numeric mode is configurable (AsNumber / AsString / PreferablyAsNumber); DS keeps trailing zeros.
  `NumberMode::AsString` writes SV/UV as exact decimal strings.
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
- Directory record keys follow the PS3.3 tables: PATIENT F.5.1, STUDY F.5.2, SERIES F.5.3, IMAGE F.5.4,
  PRESENTATION F.5.23, WF PRESENTATION F.5.49, SR DOCUMENT F.5.25 and KEY OBJECT DOC F.5.26. The broad
  `StorageCategory` selects validation/key policy and a default record type.
  `RecordType::for_sop_class` resolves the exact leaf kind where a category contains more than one. For
  example, Basic Structured Display is PRESENTATION and the two waveform presentation-state classes are
  `WF PRESENTATION`. Classes without a dedicated record type keep the IMAGE fallback. Type 1 keys are required from the
  source and never fabricated: a source lacking PatientID, StudyDate/StudyTime/StudyID,
  Modality/SeriesNumber, InstanceNumber, or the SR/KEY OBJECT/PRESENTATION keys fails `add_file` before
  any record is created. Type 2 keys
  (PatientName; StudyDescription/AccessionNumber; ContentDescription) are copied when present and written
  zero-length when absent. For SR DOCUMENT, ConceptNameCodeSequence must contain exactly one item,
  and ContentSequence copies only the root's HAS CONCEPT MOD items. For VERIFIED reports, the
  record takes the latest VerificationDateTime from VerifyingObserverSequence (C.17.2, F.5.25).
  Each observer's VerificationDateTime is validated as a stored DT before any timezone is appended:
  query ranges (including equal-endpoint and open-ended ranges), legacy `&` offsets and other
  query-only syntax are rejected before any record is created. When the observer value has no
  offset, the source TimezoneOffsetFromUTC is used only if it is itself a valid UTC offset, and the
  final combined value is validated too, so a non-offset string cannot concatenate into a different
  valid DT; valid negative offsets are preserved. Comparison accounts for explicit UTC offsets and
  the source TimezoneOffsetFromUTC. Mixing known offsets with unknown local times returns an error
  before creating records.
  Key Object Selection Documents use the KEY OBJECT DOC record
  type (F.5.26): InstanceNumber, ContentDate, ContentTime and a single-item ConceptNameCodeSequence are
  required, CompletionFlag/VerificationFlag are not, and ContentSequence again carries only the root's
  HAS CONCEPT MOD items. PRESENTATION copies ContentLabel, ContentDescription and the conditional
  sequences when present. ContentLabel is CS (PS3.6). WF PRESENTATION copies the same presentation
  keys except BlendingSequence and requires a nonempty ReferencedSeriesSequence (F.5.49, C.39.1).
  A duplicate ReferencedFileID is accepted as an idempotent repeat only when the resolved
  Patient → Study → Series → leaf chain ends at a leaf and either that leaf's own ReferencedFileID
  matches or the record already owning the requested file ID has the same SOP Instance UID
  (same-instance idempotence across hierarchies, FEAT-14). Otherwise it is a leaf collision and is
  rejected before any PATIENT/STUDY/SERIES record is created, leaving the directory unchanged.
  Re-adding an already indexed instance under the same hierarchy stays idempotent, and a same-UID
  instance under a new hierarchy creates nothing when the file ID is already owned. Legacy directories
  that indexed a Key Object Selection Document as an `SR DOCUMENT` leaf still match when the same
  instance is restaged as a `KEY OBJECT DOC` leaf (the stored Referenced SOP Class UID must agree).
- `DicomDirectory::save` is atomic: the encoded directory is written to a unique sibling temporary file,
  flushed, and renamed over the destination; failures clean up the temporary file. The layout scan
  recognises SV/UV as long-header VRs alongside OV/UN.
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

- There are 16 SR value types (including `SCOORD3D` and `TABLE`) and 7 relationship types.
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
- All 16 value types are buildable and readable: `ContentItem::value()` returns a `ContentValue`, and
  SCOORD/SCOORD3D/TCOORD/WAVEFORM carry their macro attributes (`GraphicData` FL pairs/triplets,
  `ReferencedFrameOfReferenceUID` for SCOORD3D, one of the three temporal reference lists, the
  waveform channels). Point counts and the closed POLYGON are checked at construction (C.18.6–C.18.9).
  SCOORD carries optional Pixel Origin Interpretation `(0048,0301)` (`FRAME`/`VOLUME`, C.18.6 only);
  IMAGE/COMPOSITE references carry Referenced Frame Number `(0008,1160, IS, 1-n)` and Referenced Segment
  Number `(0062,000B, US, 1-n)`, both 1-based: a zero is rejected by `ReferencedSop::validate` and by
  `ReferencedSop::read_from`, so malformed references cannot be imported. TABLE wraps the single
  Tabulated Values Sequence item (C.18.10) with
  NumberOfTableRows/Columns (UL, ≥ 1) and a non-empty Cell Values Sequence; cell-level selector
  attributes are validated: every cell carries single-valued UL TableRowNumber and TableColumnNumber
  within `1..=rows`/`1..=columns`, single-valued CS SelectorAttributeVR naming a legal VR code, and a
  non-empty selector value element in group `0072` (`005E..=0083`) whose VR matches the declared
  selector VR. Additional selector attributes round-trip unchanged.
- `StructuredReport::validate` checks common SR document attributes (identity, instance/content date/time,
  study/series identity including a present, nonempty `SeriesNumber` (PS3.3 C.17-1), Type 2
  patient/study/equipment fields), completion/verification and the conditional verifying observers.
  Stored temporal values (DA/TM/DT) must be single values: query ranges are rejected. It rechecks
  imported value macros, coded-entry cardinality, finite spatial/temporal data, reference identity and
  by-reference paths.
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
  film value (Table C.13-5). Smoothing is applied only when the effective MagnificationType (image box
  override, else film box) is `CUBIC`. `SLIDE`, `SUPERSLIDE` and `CUSTOM` have no built-in layout grid
  (slide placement is configuration dependent, PS3.3 C.13.3.2): they yield no cells and
  `render_to_image` returns a typed "no renderable cells" error instead of inventing a single cell.
  The Presentation LUT, polarity and density window are pointwise stages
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
- Print Presentation LUT Shape `(2050,0020)` accepts only the hardcopy values `IDENTITY` and `LIN OD`
  (C.11.4); `INVERSE` is a softcopy shape (C.11.6) and is rejected with a typed error (the old
  `PresentationLutShape::Inverse` variant was removed).

### 12.5 Anonymization (ANON-01)

- The PS3.15 profile is driven by a CSV table based on fo-dicom's DefaultProfile.
  The table also covers Display URI and Dose Calculation Model Name from PS3.15 2026e Table E.1-1.
- Options are a bitmask (`AnonOptions`): the Basic Profile is the baseline, a single `AnonOption`
  implies it, and for each CSV row the highest enabled column with a non-empty cell wins while the
  first matching row wins (fo-dicom `LoadProfile` + `FirstOrDefault`). `AnonOptions::bit(..)` requests
  one column without the baseline, which is what fo-dicom's options-only calls do.
- Actions: `X` remove, `Z` zero-length, `D` replace with dummy, `U` replace with a new UID, `K` keep,
  `C` clean. `C` is implemented conservatively as removal/blanking (fo-dicom `BlankItem` parity), not
  semantic cleaning: scalars become VR-appropriate dummies, sequences are emptied and UIDs replaced, so
  no original descriptive content survives. Under `RetainLongModifDates` (PS3.15 E.3.6) a `C`/`U` date
  or time shifts by −3653 days and +3661 seconds. DT and paired DA/TM values carry midnight
  overflow into the date. Standalone TM values wrap at midnight. A dummy is always
  syntactically legal for its VR (`000Y` for AS, a reserved `example.invalid` URL for UR,
  `0` for DS/IS). Enabling both RetainLongFullDates and RetainLongModifDates is a typed `Error::Data`
  (PS3.15 E.3.6 mutual exclusion) returned before any modification. When RetainLongFullDates is in
  effect `(0028,0303)` is written as `UNMODIFIED`; when RetainLongModifDates is in effect it is written as
  `MODIFIED`, including on an options-only run. The Basic Profile without either retention option
  writes `REMOVED` even when the input had a different declaration. Stored DT values are validated
  with the single-value stored-temporal rule (`validate_stored_temporal`), not query-range validation,
  so a range is never mistaken for a UTC offset; an invalid stored DT follows the normal dummy/shift
  fallback instead of producing a corrupt date.
- Verified SR documents retain anonymous observer items, required content dates and times,
  and required Type 2 reference sequences.
- UID replacement must stay consistent **within one anonymizer instance**, otherwise references break.
  `replaced_uids_arc()` returns a shared snapshot (one refcount bump); while a snapshot is held, the next
  anonymize pass detaches it and copies the map once, so hold snapshots briefly and use
  `replaced_uids()` for a detached copy.
- Recurse into sequences; an `X` action removes the whole sequence, not just its children. A
  blanking action (`D`/`Z`/`U`/`C`) on an encapsulated fragment sequence replaces it with an empty
  sequence of the same tag and VR, so no fragment payload (an icon, a private blob) survives.
- The `D` action must respect VR: numeric-string VRs (DS/IS) get a valid number such as `"0"`, never the
  word `ANONYMOUS`.
- PS3.15 E.3.10 allows retaining private attributes known to be safe. The built-in profile
  classifies none as safe, so `RetainSafePrivate` removes every private attribute including its
  private creator; a custom profile can retain known-safe private values only by also retaining
  their corresponding private creators in its rows.
- De-identification is declared, not implied (PS3.15 E.1.1): when the Basic Profile column is in effect,
  `anonymize_in_place` sets PatientIdentityRemoved `(0012,0062)` = `YES` and DeidentificationMethod
  `(0012,0063)`. An options-only run (`AnonOptions::bit(..)` without the baseline) removes only what its
  columns select, so it writes no declaration — the PHI may still be there.
  With the Basic Profile, `anonymize_file_in_place` clears the preamble, rebuilds the file meta
  with the anonymized instance UID and disables verbatim copying of the original received spool.
  Deferred values remain readable for normal serialization. Options-only runs leave the header alone.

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
- Filesystem failures keep their original classification through `FileError::Io { kind, message }`
  (`ErrorKind::FileTooLarge` for an inflated-size cap, permission/disk/`UnexpectedEof` for stream
  failures), so the network receive paths can answer `0xA700` for resource failures while malformed
  data stays `0xC000`/`InvalidData`.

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
- ISO 2022 IR 159 (JIS X 0212) is not decoded: a designation for it keeps the text as replacement
  characters rather than pretending the bytes are JIS X 0208.
- The scanner follows file symlinks but skips symlinked directories; a file reachable only through a
  symlinked directory is not indexed.
- Print `SLIDE`, `SUPERSLIDE` and `CUSTOM` image display formats have no built-in layout and are
  rejected at render time; `CUBIC` magnification falls back to bilinear and print smoothing is only
  applied when the effective magnification is `CUBIC`.
- `charset_encoding()` returns `encoding_rs`'s WHATWG encodings, so ISO-8859-1/9 terms resolve to the
  Windows-1252/1254 supersets if a caller encodes with the returned value directly; the strict
  repertoire is applied by the writer and `encode_multi_charset_with`. The strict pin is keyed on those
  encoding pointers, so a custom `register_charset` mapping to `windows-1252`/`windows-1254` is also
  pinned. `ISO_IR 13` and `ISO_IR 149` decoding stays lenient (Shift_JIS/EUC-KR) for real-world files.
- A top-level partial header after a complete dataset is still parsed for the complete elements before it
  (T8) but is reported as partial by `DicomFile::from_bytes`/`open`; `open_dataset_body` treats it as a
  typed error. Undefined-length items are not subject to the 4 GiB item-length check, which only applies
  when an explicit 32-bit length is written.
- The PRESENTATION 1C keys ReferencedSeriesSequence/BlendingSequence are copied when present but their
  conditional presence is not enforced (it depends on the source IOD's modules).
