//! Dataset items: elements, sequences and fragment sequences
//! (ELEM-03, ELEM-04).

use crate::model::buffer::SharedBuffer;
use crate::model::dataset::Dataset;
use crate::model::element::DicomElement;
use crate::model::tag::Tag;
use crate::model::vr::Vr;
use std::sync::{Arc, OnceLock};

/// One stored item in a dataset: an element, a sequence, or an
/// encapsulated-pixel-data fragment sequence.
#[derive(Debug, Clone)]
pub enum DicomItem {
    /// A single data element with its value.
    Element(DicomElement),
    /// A sequence (SQ) of nested datasets.
    Sequence(DicomSequence),
    /// Encapsulated pixel data: basic offset table plus fragments.
    Fragments(DicomFragmentSequence),
}

/// A SQ item container (ELEM-04): ordered list of datasets; recursive
/// validation happens at the dataset layer.
#[derive(Debug, Clone)]
pub struct DicomSequence {
    tag: Tag,
    items: Vec<Dataset>,
}

impl DicomSequence {
    /// Creates an empty sequence for `tag`.
    pub fn new(tag: Tag) -> Self {
        DicomSequence {
            tag,
            items: Vec::new(),
        }
    }

    /// Creates a sequence for `tag` holding `items`.
    pub fn with_items(tag: Tag, items: Vec<Dataset>) -> Self {
        DicomSequence { tag, items }
    }

    /// The tag identifying the sequence element.
    pub fn tag(&self) -> &Tag {
        &self.tag
    }

    /// The nested datasets, in wire order.
    pub fn items(&self) -> &[Dataset] {
        &self.items
    }

    /// Mutable access to the nested datasets.
    pub fn items_mut(&mut self) -> &mut Vec<Dataset> {
        &mut self.items
    }

    /// Number of nested datasets.
    pub fn len(&self) -> usize {
        self.items.len()
    }

    /// True when the sequence holds no items.
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Appends a nested dataset.
    pub fn push(&mut self, item: Dataset) {
        self.items.push(item);
    }
}

/// Encapsulated pixel data (ELEM-03): the basic offset table plus
/// fragment buffers. Fragment 0 in the store is the offset table by
/// convention; the API keeps it as a typed field instead.
#[derive(Debug, Clone)]
pub struct DicomFragmentSequence {
    tag: Tag,
    vr: Vr, // OB or OW
    fragments: Vec<SharedBuffer>,
    /// Offset-table bookkeeping and lazy layout cache, boxed to keep the
    /// enum variant small.
    offsets: Box<FragmentOffsets>,
}

/// Basic offset table, incremental next offset, and lazy layout cache.
#[derive(Debug, Clone)]
struct FragmentOffsets {
    table: Vec<u32>,
    /// Running byte offset of the next fragment's item tag, maintained
    /// incrementally so `push_fragment` stays O(1) per fragment.
    next_offset: u64,
    /// Declared content byte length of each parsed fragment when it differs
    /// from the exposed (even-padded) buffer, so frame extraction can slice
    /// the padding back off. Empty when the stored buffers are authoritative.
    content_lengths: Vec<u64>,
    /// Lazily built padded item offsets for the trimmed fragment stream.
    /// Shared with clones and cleared on mutation so cache reads stay cheap.
    layout: OnceLock<Arc<FragmentLayout>>,
}

/// Padded item offsets for a fragment sequence's trimmed fragments.
#[derive(Debug)]
pub(crate) struct FragmentLayout {
    /// Byte offset of each trimmed fragment's item tag.
    starts: Vec<u64>,
    /// Total byte length of the trimmed fragment stream.
    stream_len: u64,
    /// Exposed content byte length of each trimmed fragment (the declared
    /// content length when known, otherwise the stored buffer length).
    exposed_sizes: Vec<u64>,
    /// Stored buffer length of each trimmed fragment, compared against the
    /// exposed slice to decide whether a whole buffer can be shared.
    stored_sizes: Vec<u64>,
}

impl FragmentLayout {
    fn build(fragments: &[SharedBuffer]) -> Self {
        let sizes: Vec<u64> = fragments.iter().map(|fragment| fragment.size()).collect();
        Self::build_with(&sizes, &sizes, &sizes, true)
    }

    /// Padded item offsets with declared content sizes exposed separately.
    fn build_content(fragments: &[SharedBuffer], content: &[u64]) -> Self {
        let sizes: Vec<u64> = fragments.iter().map(|fragment| fragment.size()).collect();
        let content: Vec<u64> = sizes
            .iter()
            .zip(content)
            .map(|(size, length)| (*length).min(*size))
            .collect();
        Self::build_with(&sizes, &sizes, &content, true)
    }

    /// Layout from the declared wire lengths: no per-fragment even padding.
    fn build_wire(fragments: &[SharedBuffer], lengths: &[u64]) -> Self {
        let sizes: Vec<u64> = fragments.iter().map(|fragment| fragment.size()).collect();
        Self::build_with(&sizes, lengths, &sizes, false)
    }

    fn build_with(stored: &[u64], lengths: &[u64], exposed: &[u64], pad: bool) -> Self {
        let mut starts = Vec::with_capacity(stored.len());
        let mut exposed_sizes = Vec::with_capacity(stored.len());
        let mut stored_sizes = Vec::with_capacity(stored.len());
        let mut cursor = 0u64;
        let mut trimmed_count = 0usize;
        let mut trimmed_stream_len = 0u64;
        for (index, &stored_size) in stored.iter().enumerate() {
            let exposed_size = exposed.get(index).copied().unwrap_or(stored_size);
            starts.push(cursor);
            exposed_sizes.push(exposed_size);
            stored_sizes.push(stored_size);
            let declared = lengths.get(index).copied().unwrap_or(stored_size);
            cursor += 8 + declared + if pad { declared % 2 } else { 0 };
            if exposed_size > 0 {
                trimmed_count = index + 1;
                trimmed_stream_len = cursor;
            }
        }
        starts.truncate(trimmed_count);
        exposed_sizes.truncate(trimmed_count);
        stored_sizes.truncate(trimmed_count);
        FragmentLayout {
            starts,
            stream_len: trimmed_stream_len,
            exposed_sizes,
            stored_sizes,
        }
    }

    pub(crate) fn starts(&self) -> &[u64] {
        &self.starts
    }

    pub(crate) fn stream_len(&self) -> u64 {
        self.stream_len
    }

    pub(crate) fn fragment_count(&self) -> usize {
        self.starts.len()
    }

    pub(crate) fn exposed_size(&self, index: usize) -> Option<u64> {
        self.exposed_sizes.get(index).copied()
    }

    pub(crate) fn stored_size(&self, index: usize) -> Option<u64> {
        self.stored_sizes.get(index).copied()
    }
}

impl DicomFragmentSequence {
    /// Creates an empty fragment sequence; `vr` must be `OB` or `OW`.
    pub fn new(tag: Tag, vr: Vr) -> Self {
        debug_assert!(matches!(vr, Vr::Ob | Vr::Ow), "fragments are OB/OW only");
        DicomFragmentSequence {
            tag,
            vr,
            fragments: Vec::new(),
            offsets: Box::new(FragmentOffsets {
                table: Vec::new(),
                next_offset: 0,
                content_lengths: Vec::new(),
                layout: OnceLock::new(),
            }),
        }
    }

    /// The tag the fragments belong to (Pixel Data in practice).
    pub fn tag(&self) -> &Tag {
        &self.tag
    }

    /// The VR the fragments are stored with (`OB` or `OW`).
    pub fn vr(&self) -> Vr {
        self.vr
    }

    pub(crate) fn with_vr(mut self, vr: Vr) -> Self {
        debug_assert!(matches!(vr, Vr::Ob | Vr::Ow), "fragments are OB/OW only");
        self.vr = vr;
        self
    }

    /// The basic offset table (byte offsets relative to the first
    /// fragment's first byte). Offsets use the padded item boundaries of the
    /// stored fragments, matching what the writer emits.
    pub fn offset_table(&self) -> &[u32] {
        &self.offsets.table
    }

    /// The fragment buffers, excluding the basic offset table.
    pub fn fragments(&self) -> &[SharedBuffer] {
        &self.fragments
    }

    /// Appends a fragment and maintains the basic offset table: each entry is
    /// the byte distance from the first fragment's item tag to this
    /// fragment's item tag, i.e. every preceding fragment contributes its
    /// 8-byte item header plus its padded length.
    /// A computed offset beyond `u32::MAX` clears the table (readers then
    /// fall back to the fragment-count == frame-count mapping).
    pub fn push_fragment(&mut self, fragment: SharedBuffer) {
        // An empty table with existing fragments means "no basic offset table".
        // Do not start a partial table containing only the new fragment's
        // non-zero offset; a fresh sequence still builds one from zero.
        {
            let offsets = &mut *self.offsets;
            if !offsets.table.is_empty() || self.fragments.is_empty() {
                if offsets.next_offset <= u32::MAX as u64 {
                    offsets.table.push(offsets.next_offset as u32);
                } else {
                    offsets.table.clear();
                }
            }
            offsets.next_offset += 8 + fragment.size() + fragment.size() % 2;
        }
        self.fragments.push(fragment);
        self.offsets.content_lengths.clear();
        self.invalidate_fragment_layout();
    }

    /// Appends a fragment without touching the offset table. The parser uses
    /// this: the wire carries its own basic offset table, which
    /// [`set_offset_table`](Self::set_offset_table) installs afterwards.
    pub fn push_fragment_raw(&mut self, fragment: SharedBuffer) {
        self.fragments.push(fragment);
        self.offsets.content_lengths.clear();
        self.invalidate_fragment_layout();
    }

    /// Installs a basic offset table in the padded coordinates of the stored
    /// fragments and re-syncs the running offset counter.
    pub fn set_offset_table(&mut self, table: Vec<u32>) {
        self.offsets.table = table;
        self.offsets.content_lengths.clear();
        // re-sync the incremental counter with whatever was installed
        self.offsets.next_offset = self
            .fragments
            .iter()
            .map(|f| 8 + f.size() + f.size() % 2)
            .sum();
        self.invalidate_fragment_layout();
    }

    /// Installs a parsed basic offset table, translating entries that named
    /// declared wire boundaries of odd-length fragments to the padded layout
    /// the writer emits and in-memory consumers expose.
    pub(crate) fn set_parsed_offset_table(&mut self, table: Vec<u32>, wire_lengths: &[u64]) {
        if table.is_empty() || wire_lengths.len() != self.fragments.len() {
            self.set_offset_table(table);
            return;
        }
        let padded = FragmentLayout::build(&self.fragments);
        let wire = FragmentLayout::build_wire(&self.fragments, wire_lengths);
        let mapped = table
            .into_iter()
            .map(
                |offset| match wire.starts().binary_search(&u64::from(offset)) {
                    Ok(index) => padded
                        .starts()
                        .get(index)
                        .copied()
                        .and_then(|mapped| u32::try_from(mapped).ok())
                        .unwrap_or(offset),
                    Err(_) => offset,
                },
            )
            .collect::<Vec<_>>();
        let content_lengths: Vec<u64> = wire_lengths.to_vec();
        self.set_offset_table(mapped);
        self.offsets.content_lengths = content_lengths;
        self.invalidate_fragment_layout();
    }

    /// Padded item offsets for the trimmed fragments, built lazily once and
    /// reused by clones until the sequence is mutated.
    pub(crate) fn fragment_layout(&self) -> &FragmentLayout {
        self.offsets.layout.get_or_init(|| {
            let layout = if self.offsets.content_lengths.len() == self.fragments.len() {
                FragmentLayout::build_content(&self.fragments, &self.offsets.content_lengths)
            } else {
                FragmentLayout::build(&self.fragments)
            };
            Arc::new(layout)
        })
    }

    /// The already-built layout, if any, without forcing cache construction.
    pub(crate) fn cached_fragment_layout(&self) -> Option<&FragmentLayout> {
        self.offsets.layout.get().map(Arc::as_ref)
    }

    /// Layout matching the offset table coordinates.
    pub(crate) fn offset_table_layout(&self) -> &FragmentLayout {
        self.fragment_layout()
    }

    fn invalidate_fragment_layout(&mut self) {
        let _ = self.offsets.layout.take();
    }
}

impl DicomItem {
    /// The tag of the contained item.
    #[inline]
    pub fn tag(&self) -> &Tag {
        match self {
            DicomItem::Element(e) => e.tag(),
            DicomItem::Sequence(s) => s.tag(),
            DicomItem::Fragments(f) => f.tag(),
        }
    }

    pub(crate) fn with_tag(self, tag: Tag) -> Self {
        match self {
            DicomItem::Element(element) => DicomItem::Element(element.with_tag(tag)),
            DicomItem::Sequence(mut sequence) => {
                sequence.tag = tag;
                DicomItem::Sequence(sequence)
            }
            DicomItem::Fragments(mut fragments) => {
                fragments.tag = tag;
                DicomItem::Fragments(fragments)
            }
        }
    }

    /// The VR of the item; `SQ` for a sequence.
    pub fn vr(&self) -> Vr {
        match self {
            DicomItem::Element(e) => e.vr(),
            DicomItem::Sequence(_) => Vr::Sq,
            DicomItem::Fragments(f) => f.vr(),
        }
    }

    /// True when the item carries no value content; a fragment sequence is
    /// empty only when every fragment is.
    pub fn is_empty_value(&self) -> bool {
        match self {
            DicomItem::Element(e) => e.is_empty(),
            DicomItem::Sequence(s) => s.is_empty(),
            DicomItem::Fragments(f) => f.fragments().iter().all(|b| b.size() == 0),
        }
    }
}

impl PartialEq for DicomSequence {
    fn eq(&self, other: &Self) -> bool {
        self.tag == other.tag && self.items == other.items
    }
}
impl Eq for DicomSequence {}

impl PartialEq for DicomFragmentSequence {
    /// Content equality: offset table and fragment bytes.
    fn eq(&self, other: &Self) -> bool {
        self.tag == other.tag
            && self.vr == other.vr
            && self.offsets.table == other.offsets.table
            && self.fragments.len() == other.fragments.len()
            && self
                .fragments
                .iter()
                .zip(other.fragments.iter())
                .all(|(a, b)| crate::model::buffer::same_content(a, b))
    }
}
impl Eq for DicomFragmentSequence {}

impl PartialEq for DicomItem {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (DicomItem::Element(a), DicomItem::Element(b)) => a == b,
            (DicomItem::Sequence(a), DicomItem::Sequence(b)) => a == b,
            (DicomItem::Fragments(a), DicomItem::Fragments(b)) => a == b,
            _ => false,
        }
    }
}
impl Eq for DicomItem {}

impl From<DicomElement> for DicomItem {
    fn from(e: DicomElement) -> Self {
        DicomItem::Element(e)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::buffer::MemoryBuffer;
    use std::sync::Arc;

    #[test]
    fn sequence_container() {
        let mut seq = DicomSequence::new(Tag::REFERENCED_STUDY_SEQUENCE);
        seq.push(Dataset::new());
        seq.push(Dataset::new());
        assert_eq!(seq.len(), 2);
        assert_eq!(seq.tag(), &Tag::REFERENCED_STUDY_SEQUENCE);
        let item = DicomItem::Sequence(seq);
        assert_eq!(item.vr(), Vr::Sq);
    }

    #[test]
    fn fragment_offset_table_growth() {
        let mut f = DicomFragmentSequence::new(Tag::PIXEL_DATA, Vr::Ob);
        f.push_fragment(Arc::new(MemoryBuffer::from(vec![1, 2])));
        assert_eq!(f.offset_table(), &[0], "first fragment starts at 0");
        // each preceding fragment contributes its 8-byte item header plus its
        // (padded) length
        f.push_fragment(Arc::new(MemoryBuffer::from(vec![3, 4, 5])));
        assert_eq!(f.offset_table(), &[0, 10], "8-byte header + 2-byte value");
        f.push_fragment(Arc::new(MemoryBuffer::from(vec![6])));
        assert_eq!(f.offset_table(), &[0, 10, 22], "odd fragments pad to even");
        // manual construction (parser path) replaces tracking entirely
        f.set_offset_table(vec![7]);
        assert_eq!(f.offset_table(), &[7]);
    }

    #[test]
    fn item_vr_dispatch() {
        let e = DicomElement::new_str(Tag::PATIENT_NAME, Vr::Pn, "X");
        let item = DicomItem::Element(e);
        assert_eq!(item.vr(), Vr::Pn);
        assert!(!item.is_empty_value());
        let empty = DicomItem::Element(DicomElement::new_empty(Tag::PATIENT_ID, Vr::Lo));
        assert!(empty.is_empty_value());
    }

    #[test]
    fn dicom_item_stays_compact() {
        let size = std::mem::size_of::<DicomItem>();
        assert!(size <= 56, "DicomItem grew to {size} bytes");
    }
}

#[cfg(test)]
mod extra_tests {
    use super::*;

    #[test]
    fn sequence_and_fragment_helpers() {
        let empty = DicomSequence::with_items(Tag::PLANE_POSITION_SEQUENCE, Vec::new());
        assert!(empty.is_empty());
        assert!(DicomItem::Sequence(empty).is_empty_value());

        let mut fragments = DicomFragmentSequence::new(Tag::PIXEL_DATA, Vr::Ob);
        fragments.set_offset_table(Vec::new());
        fragments.push_fragment(std::sync::Arc::new(
            crate::model::buffer::MemoryBuffer::from(Vec::new()),
        ));
        // only zero-sized fragments count as empty
        assert!(DicomItem::Fragments(fragments.clone()).is_empty_value());
        fragments.push_fragment(std::sync::Arc::new(
            crate::model::buffer::MemoryBuffer::from(vec![1u8]),
        ));
        assert!(!DicomItem::Fragments(fragments).is_empty_value());
    }
}

#[cfg(test)]
mod coverage_tests {
    use super::*;
    use crate::model::buffer::{ByteBuffer, MemoryBuffer, SharedBuffer};
    use std::sync::Arc;

    /// A buffer that only reports a huge size, to push the offset table past
    /// `u32::MAX` without allocating 4 GiB.
    #[derive(Debug)]
    struct HugeBuffer;
    impl ByteBuffer for HugeBuffer {
        fn size(&self) -> u64 {
            u32::MAX as u64
        }
        fn is_memory(&self) -> bool {
            true
        }
        fn data(&self) -> std::io::Result<std::borrow::Cow<'_, [u8]>> {
            Ok(std::borrow::Cow::Borrowed(&[]))
        }
    }

    #[test]
    fn push_fragment_clears_the_offset_table_past_4gib() {
        let mut fragments = DicomFragmentSequence::new(Tag::PIXEL_DATA, Vr::Ob);
        let huge: SharedBuffer = Arc::new(HugeBuffer);
        fragments.push_fragment(huge.clone());
        assert_eq!(fragments.offset_table().len(), 1);
        fragments.push_fragment(huge);
        assert!(
            fragments.offset_table().is_empty(),
            "an overflowing offset table is cleared"
        );
    }

    #[test]
    fn item_vr_and_cross_variant_inequality() {
        let fragments = DicomFragmentSequence::new(Tag::PIXEL_DATA, Vr::Ow);
        let item = DicomItem::Fragments(fragments);
        assert_eq!(item.vr(), Vr::Ow);
        let sequence = DicomItem::Sequence(DicomSequence::new(Tag::PATIENT_ID));
        assert_ne!(item, sequence, "different variants are never equal");
    }

    #[test]
    fn push_fragment_preserves_an_empty_offset_table_after_raw_fragments() {
        let mut fragments = DicomFragmentSequence::new(Tag::PIXEL_DATA, Vr::Ob);
        fragments.push_fragment_raw(Arc::new(MemoryBuffer::from(vec![1, 2])));
        fragments.set_offset_table(Vec::new());
        fragments.push_fragment(Arc::new(MemoryBuffer::from(vec![3, 4])));
        assert!(
            fragments.offset_table().is_empty(),
            "an empty BOT must not become a partial table starting at the new fragment: {:?}",
            fragments.offset_table()
        );
        assert_eq!(fragments.fragments().len(), 2);

        // A fresh sequence with no prior fragments still builds a BOT from zero.
        let mut fresh = DicomFragmentSequence::new(Tag::PIXEL_DATA, Vr::Ob);
        fresh.push_fragment(Arc::new(MemoryBuffer::from(vec![5, 6])));
        assert_eq!(fresh.offset_table(), &[0]);
    }
}
