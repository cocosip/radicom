use crate::error::Error;
use crate::io::byte_source::ByteSourceReader;
use crate::io::dataset_builder::DatasetBuilder;
use crate::io::reader::{DicomReader, ParseContext, ParseObserver, ReadOutcome};
use crate::io::writer::{DicomWriter, WriteOptions};
use crate::model::buffer::SharedBuffer;
use crate::model::dataset::Dataset;
use crate::model::endian::Endian;
use crate::model::item::{DicomFragmentSequence, DicomItem};
use crate::model::tag::Tag;
use crate::model::transfer_syntax::TransferSyntax;
use crate::model::vr::Vr;
use crate::pixel::PixelDataRef;
use std::collections::HashSet;
use std::io::Cursor;
use std::ops::Range;
use std::sync::Arc;

const IMAGE_ATTRIBUTES: &[Tag] = &[
    Tag::ROWS,
    Tag::COLUMNS,
    Tag::NUMBER_OF_FRAMES,
    Tag::SAMPLES_PER_PIXEL,
    Tag::PHOTOMETRIC_INTERPRETATION,
    Tag::PLANAR_CONFIGURATION,
    Tag::BITS_ALLOCATED,
    Tag::BITS_STORED,
    Tag::HIGH_BIT,
    Tag::PIXEL_REPRESENTATION,
    Tag::PIXEL_PADDING_VALUE,
    Tag::PIXEL_PADDING_RANGE_LIMIT,
    Tag::RED_PALETTE_COLOR_LOOKUP_TABLE_DESCRIPTOR,
    Tag::GREEN_PALETTE_COLOR_LOOKUP_TABLE_DESCRIPTOR,
    Tag::BLUE_PALETTE_COLOR_LOOKUP_TABLE_DESCRIPTOR,
    Tag::ALPHA_PALETTE_COLOR_LOOKUP_TABLE_DESCRIPTOR,
    Tag::RED_PALETTE_COLOR_LOOKUP_TABLE_DATA,
    Tag::GREEN_PALETTE_COLOR_LOOKUP_TABLE_DATA,
    Tag::BLUE_PALETTE_COLOR_LOOKUP_TABLE_DATA,
    Tag::ALPHA_PALETTE_COLOR_LOOKUP_TABLE_DATA,
    Tag::SEGMENTED_RED_PALETTE_COLOR_LOOKUP_TABLE_DATA,
    Tag::SEGMENTED_GREEN_PALETTE_COLOR_LOOKUP_TABLE_DATA,
    Tag::SEGMENTED_BLUE_PALETTE_COLOR_LOOKUP_TABLE_DATA,
    Tag::SEGMENTED_ALPHA_PALETTE_COLOR_LOOKUP_TABLE_DATA,
    Tag::ICC_PROFILE,
    Tag::COLOR_SPACE,
    Tag::LOSSY_IMAGE_COMPRESSION,
    Tag::LOSSY_IMAGE_COMPRESSION_RATIO,
    Tag::LOSSY_IMAGE_COMPRESSION_METHOD,
];
const ITEM_TAG: [u8; 4] = [0xFE, 0xFF, 0x00, 0xE0];
const SEQUENCE_DELIMITER: [u8; 8] = [0xFE, 0xFF, 0xDD, 0xE0, 0, 0, 0, 0];

pub(super) fn replace(
    prefix: &[u8],
    body: &[u8],
    syntax: &Arc<TransferSyntax>,
    replacement: &Dataset,
) -> Result<Vec<u8>, Error> {
    if syntax.uid() != replacement.transfer_syntax().uid() || syntax.is_deflate() {
        return Err(Error::other(
            "Pixel Data replacement requires the same non-deflated transfer syntax",
        ));
    }
    if syntax.is_encapsulated() && (!syntax.is_explicit_vr() || syntax.endian() != Endian::Little) {
        return Err(Error::other(
            "encapsulated Pixel Data requires Explicit VR Little Endian",
        ));
    }
    for item in replacement.items() {
        check_related_tag(item.tag())?;
    }
    let pixel = replacement
        .item(&Tag::PIXEL_DATA)
        .ok_or_else(|| Error::other("replacement dataset has no Pixel Data"))?;
    let mut source = ByteSourceReader::new(Cursor::new(body), syntax.endian());
    let mut observer = PixelLocation {
        body,
        syntax,
        attributes: DatasetBuilder::with_transfer_syntax(syntax.clone()),
        seen_attributes: HashSet::new(),
        has_group_length: false,
    };
    // Stop before the Pixel Data value: a large native value or its fragments
    // are never materialized just to locate them. The header/fragment scan below
    // reads only the structural bytes, then the remaining dataset is parsed so
    // duplicates and trailing elements are still checked.
    let stop = |state: &crate::io::reader::ParseState| {
        state.sequence_depth == 0
            && state.tag == (Tag::PIXEL_DATA.group(), Tag::PIXEL_DATA.element())
    };
    let mut range: Option<Range<usize>> = None;
    loop {
        let outcome =
            DicomReader::default().read(&mut source, syntax, &mut observer, Some(&stop))?;
        match outcome {
            ReadOutcome::Stopped => {
                let start = usize::try_from(source.position()?)
                    .map_err(|_| Error::other("Pixel Data position is too large"))?;
                let found = observer.pixel_range(start, range.is_some())?;
                source
                    .goto(found.end as u64)
                    .map_err(|error| Error::other(error.to_string()))?;
                range = Some(found);
            }
            ReadOutcome::Success => break,
            ReadOutcome::Suspended => return Err(Error::other("incomplete source dataset")),
        }
    }
    if !source.is_eof()? {
        return Err(Error::other("incomplete source dataset"));
    }
    let range = range.ok_or_else(|| Error::other("source has no top-level Pixel Data"))?;
    let attributes = observer.attributes.into_dataset();
    for tag in IMAGE_ATTRIBUTES {
        if attributes.item(tag) != replacement.item(tag) {
            return Err(Error::other(format!(
                "replacement image attribute {tag} differs from source"
            )));
        }
    }
    for dataset in [&attributes, replacement] {
        for item in dataset.items().filter(|item| is_overlay_data(item.tag())) {
            if attributes.item(item.tag()) != replacement.item(item.tag()) {
                return Err(Error::other(format!(
                    "replacement overlay data {} differs from source",
                    item.tag()
                )));
            }
        }
    }

    let frames = if replacement.contains(&Tag::NUMBER_OF_FRAMES) {
        replacement.get::<u32>(Tag::NUMBER_OF_FRAMES)?
    } else {
        1
    };
    if frames == 0 {
        return Err(Error::other("replacement Number of Frames is zero"));
    }
    let pixel = match pixel {
        DicomItem::Element(element)
            if !syntax.is_encapsulated() && matches!(element.vr(), Vr::Ob | Vr::Ow) =>
        {
            let pixels = PixelDataRef::from_dataset(replacement)?;
            let bits = pixels.bits_allocated()?;
            if syntax.is_explicit_vr() && bits > 8 && element.vr() != Vr::Ow {
                return Err(Error::other("native Pixel Data above 8 bits requires OW"));
            }
            let size = element
                .value()
                .as_buffer()
                .ok_or_else(|| Error::other("native Pixel Data requires a byte buffer"))?
                .size();
            let expected = native_value_length(&pixels, frames)?;
            if size < expected || size.checked_add(size % 2) != expected.checked_add(expected % 2) {
                return Err(Error::other(
                    "native Pixel Data length does not match the image attributes",
                ));
            }
            pixel.clone()
        }
        DicomItem::Fragments(fragments)
            if syntax.is_encapsulated() && matches!(fragments.vr(), Vr::Ob | Vr::Ow) =>
        {
            validate_fragments(fragments, frames)?;
            DicomItem::Fragments(fragments.clone().with_vr(Vr::Ob))
        }
        _ => {
            return Err(Error::other(
                "replacement Pixel Data does not match the transfer syntax",
            ))
        }
    };

    let mut pixel_only = Dataset::with_transfer_syntax(syntax.clone());
    pixel_only.insert_or_update(pixel);
    let mut updated = Vec::new();
    let writer = DicomWriter::new(WriteOptions::default());
    let size = usize::try_from(writer.dataset_length(&pixel_only, syntax)?)
        .map_err(|_| Error::other("replacement Pixel Data is too large"))?;
    if size != range.len() && (!syntax.is_encapsulated() || observer.has_group_length) {
        return Err(Error::other(
            "replacement changes a fixed Pixel Data length",
        ));
    }
    let total_len = (prefix.len() + body.len() - range.len())
        .checked_add(size)
        .ok_or_else(|| Error::other("output file is too large"))?;
    updated
        .try_reserve_exact(total_len)
        .map_err(|err| Error::other(err.to_string()))?;
    updated.extend_from_slice(prefix);
    updated.extend_from_slice(&body[..range.start]);
    writer.write_dataset(&pixel_only, syntax, &mut updated)?;
    updated.extend_from_slice(&body[range.end..]);
    Ok(updated)
}

fn native_value_length(pixels: &PixelDataRef<'_>, frames: u32) -> Result<u64, Error> {
    let rows = pixels.height();
    let columns = pixels.width();
    if rows == 0 || columns == 0 || rows > u16::MAX.into() || columns > u16::MAX.into() {
        return Err(Error::other("invalid native Pixel Data dimensions"));
    }
    let frames = u64::from(frames);
    let length = if pixels.bits_allocated()? == 1 {
        // Native one-bit frames share bytes. Only the entire value is padded.
        let frame_bits =
            u64::from(rows) * u64::from(columns) * u64::from(pixels.samples_per_pixel());
        frame_bits.checked_mul(frames).map(|bits| bits.div_ceil(8))
    } else {
        pixels.uncompressed_frame_size()?.checked_mul(frames)
    };
    length.ok_or_else(|| Error::other("native Pixel Data length overflows"))
}

fn is_overlay_data(tag: &Tag) -> bool {
    (0x6000..=0x601E).contains(&tag.group()) && !tag.is_private() && tag.element() == 0x3000
}

fn check_related_tag(tag: &Tag) -> Result<(), Error> {
    if [
        Tag::EXTENDED_OFFSET_TABLE,
        Tag::EXTENDED_OFFSET_TABLE_LENGTHS,
        Tag::MAC_PARAMETERS_SEQUENCE,
        Tag::DIGITAL_SIGNATURES_SEQUENCE,
        Tag::PIXEL_DATA_PROVIDER_URL,
        Tag::FLOAT_PIXEL_DATA,
        Tag::DOUBLE_FLOAT_PIXEL_DATA,
        Tag::ENCAPSULATED_PIXEL_DATA_VALUE_TOTAL_LENGTH,
    ]
    .contains(tag)
    {
        return Err(Error::other(format!(
            "Pixel Data replacement does not support {tag}"
        )));
    }
    Ok(())
}

fn validate_fragments(fragments: &DicomFragmentSequence, frames: u32) -> Result<(), Error> {
    let table = fragments.offset_table();
    if fragments.fragments().is_empty() || (!table.is_empty() && table.len() != frames as usize) {
        return Err(Error::other(
            "replacement fragments do not match Number of Frames",
        ));
    }
    if table.first().is_some_and(|offset| *offset != 0)
        || table.windows(2).any(|pair| pair[0] >= pair[1])
    {
        return Err(Error::other("invalid replacement Basic Offset Table"));
    }
    let mut offsets = table.iter().peekable();
    let mut position = 0u64;
    for fragment in fragments.fragments() {
        let size = fragment.size();
        if !(1..u64::from(u32::MAX)).contains(&size) {
            return Err(Error::other(
                "invalid replacement Pixel Data fragment length",
            ));
        }
        if offsets
            .peek()
            .is_some_and(|offset| u64::from(**offset) == position)
        {
            offsets.next();
        }
        position = position
            .checked_add(8 + size + size % 2)
            .ok_or_else(|| Error::other("replacement fragments are too large"))?;
    }
    if offsets.next().is_some() {
        return Err(Error::other(
            "replacement Basic Offset Table points outside fragment boundaries",
        ));
    }
    Ok(())
}

struct PixelLocation<'a> {
    body: &'a [u8],
    syntax: &'a TransferSyntax,
    attributes: DatasetBuilder,
    seen_attributes: HashSet<u32>,
    has_group_length: bool,
}

impl PixelLocation<'_> {
    /// Validates the Pixel Data header at `start` and returns the whole element
    /// range, scanning only the header and the fragment-item structure (never
    /// the value bytes). `already_found` reports a second top-level element.
    fn pixel_range(&self, start: usize, already_found: bool) -> Result<Range<usize>, Error> {
        if already_found {
            return Err(Error::other("multiple top-level Pixel Data elements"));
        }
        let length = self.check_pixel_header(start)?;
        let header_len = if self.syntax.is_explicit_vr() { 12 } else { 8 };
        let value_start = start
            .checked_add(header_len)
            .ok_or_else(|| Error::other("Pixel Data position is too large"))?;
        if self.syntax.is_encapsulated() {
            if length != u32::MAX {
                return Err(Error::other("invalid encapsulated Pixel Data header"));
            }
            // Skip the Basic Offset Table, then walk the fragment item headers to
            // the sequence delimiter without reading a fragment's bytes.
            let mut end = self.fragment_item_end(value_start, 4)?;
            loop {
                let rest = self.body.get(end..).unwrap_or_default();
                if rest.starts_with(&SEQUENCE_DELIMITER[..]) {
                    end += SEQUENCE_DELIMITER.len();
                    break;
                }
                let next = self.fragment_item_end(end, 2)?;
                if next == end + 8 {
                    return Err(Error::other("invalid encapsulated Pixel Data fragment"));
                }
                end = next;
            }
            Ok(start..end)
        } else {
            if length == 0 || length % 2 != 0 {
                return Err(Error::other("invalid native Pixel Data value"));
            }
            let value_end = value_start
                .checked_add(length as usize)
                .filter(|end| *end <= self.body.len())
                .ok_or_else(|| Error::other("truncated Pixel Data value"))?;
            Ok(start..value_end)
        }
    }

    fn check_pixel_header(&self, start: usize) -> Result<u32, Error> {
        let endian = self.syntax.endian();
        let tag = Tag::PIXEL_DATA;
        let (group, element) = match endian {
            Endian::Little => (tag.group().to_le_bytes(), tag.element().to_le_bytes()),
            Endian::Big => (tag.group().to_be_bytes(), tag.element().to_be_bytes()),
        };
        if self.body.get(start..start + 4) != Some(&[group[0], group[1], element[0], element[1]]) {
            return Err(Error::other("invalid Pixel Data tag position"));
        }
        let length_offset = if self.syntax.is_explicit_vr() {
            let header = self.body.get(start + 4..start + 8);
            match header {
                Some([b'O', b'B' | b'W', 0, 0]) => {}
                _ => return Err(Error::other("invalid explicit Pixel Data header")),
            }
            8
        } else {
            4
        };
        let length = self
            .body
            .get(start + length_offset..start + length_offset + 4)
            .ok_or_else(|| Error::other("truncated Pixel Data header"))?;
        let length = length.try_into().expect("four-byte length");
        Ok(match endian {
            Endian::Little => u32::from_le_bytes(length),
            Endian::Big => u32::from_be_bytes(length),
        })
    }

    fn fragment_item_end(&self, start: usize, multiple: u32) -> Result<usize, Error> {
        let header = self
            .body
            .get(start..start + 8)
            .ok_or_else(|| Error::other("truncated Pixel Data item"))?;
        let length = u32::from_le_bytes(header[4..].try_into().expect("four-byte length"));
        if header[..4] != ITEM_TAG || length == u32::MAX || length % multiple != 0 {
            return Err(Error::other("invalid Pixel Data item"));
        }
        (start + 8)
            .checked_add(length as usize)
            .filter(|end| *end <= self.body.len())
            .ok_or_else(|| Error::other("truncated Pixel Data item value"))
    }
}

impl ParseObserver for PixelLocation<'_> {
    fn on_element(
        &mut self,
        ctx: &ParseContext,
        tag: &Tag,
        vr: Vr,
        buffer: SharedBuffer,
    ) -> Result<(), Error> {
        if ctx.depth != 0 {
            return Ok(());
        }
        check_related_tag(tag)?;
        if IMAGE_ATTRIBUTES.contains(tag) || is_overlay_data(tag) {
            if !self.seen_attributes.insert(tag.to_u32()) {
                return Err(Error::other(format!(
                    "duplicate source image attribute {tag}"
                )));
            }
            return self.attributes.on_element(ctx, tag, vr, buffer);
        }
        if tag.group() == Tag::PIXEL_DATA.group() && tag.element() == 0 {
            self.has_group_length = true;
        }
        Ok(())
    }

    fn on_begin_sequence(
        &mut self,
        ctx: &ParseContext,
        tag: &Tag,
        _: Option<u32>,
    ) -> Result<(), Error> {
        if ctx.depth == 0 {
            check_related_tag(tag)?;
            if tag == &Tag::PIXEL_DATA || IMAGE_ATTRIBUTES.contains(tag) || is_overlay_data(tag) {
                return Err(Error::other(format!("unexpected sequence for {tag}")));
            }
        }
        Ok(())
    }

    fn on_begin_sequence_item(&mut self, _: &ParseContext, _: Option<u32>) -> Result<(), Error> {
        Ok(())
    }
    fn on_end_sequence_item(&mut self, _: &ParseContext) -> Result<(), Error> {
        Ok(())
    }
    fn on_end_sequence(&mut self, _: &ParseContext) -> Result<(), Error> {
        Ok(())
    }

    fn on_begin_fragment(
        &mut self,
        ctx: &ParseContext,
        tag: &Tag,
        _: Vr,
        _: Vec<u32>,
    ) -> Result<(), Error> {
        if ctx.depth != 0 {
            return Ok(());
        }
        check_related_tag(tag)?;
        if IMAGE_ATTRIBUTES.contains(tag) || is_overlay_data(tag) {
            return Err(Error::other(format!(
                "unexpected fragment sequence for {tag}"
            )));
        }
        Ok(())
    }

    fn on_fragment(&mut self, _: &ParseContext, _: SharedBuffer) -> Result<(), Error> {
        Ok(())
    }

    fn on_end_fragment(&mut self, _: &ParseContext) -> Result<(), Error> {
        Ok(())
    }
}
