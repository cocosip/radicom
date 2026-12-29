//! The dataset container (DS-01..05, DS-09).

use crate::error::{DataError, Error, TagRef};
use crate::model::buffer::SharedBuffer;
use crate::model::element::{DicomElement, FromElement, IntoElement};
use crate::model::item::{DicomFragmentSequence, DicomItem, DicomSequence};
use crate::model::masked_tag::MaskedTag;
use crate::model::private_creator::PrivateCreator;
use crate::model::tag::Tag;
use crate::model::transfer_syntax::{syntaxes, TransferSyntax};
use crate::model::vr::Vr;
use encoding_rs::Encoding;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};

/// An ordered DICOM dataset: items sorted by tag (iteration equals file
/// order), plus its transfer syntax and validation switch (DS-01).
#[derive(Debug)]
pub struct Dataset {
    items: BTreeMap<Tag, DicomItem>,
    transfer_syntax: Arc<TransferSyntax>,
    validate: bool,
    /// Charset fallbacks for text that has no (0008,0005) (H1; fo-dicom
    /// `FallbackEncodings`). Empty means the default repertoire (ISO-IR 6).
    fallback_encodings: Vec<&'static Encoding>,
    /// Resolved `(group, creator)` → private block memo (CORE-13). A hit is
    /// verified against the creator slot before use, so dataset mutations
    /// cannot make it stale; `clear` drops it.
    private_blocks: Mutex<HashMap<(u16, Arc<PrivateCreator>), u16>>,
}

impl Clone for Dataset {
    fn clone(&self) -> Self {
        self.clone_with_items(self.items.clone())
    }
}

impl Default for Dataset {
    fn default() -> Self {
        Dataset::new()
    }
}

impl Dataset {
    /// Clones dataset metadata and all items except the given top-level tags.
    pub(crate) fn clone_excluding(&self, tags: &[Tag]) -> Self {
        let items = self
            .items
            .iter()
            .filter(|(tag, _)| !tags.contains(tag))
            .map(|(tag, item)| (tag.clone(), item.clone()))
            .collect();
        self.clone_with_items(items)
    }

    fn clone_with_items(&self, items: BTreeMap<Tag, DicomItem>) -> Self {
        Self {
            items,
            transfer_syntax: self.transfer_syntax.clone(),
            validate: self.validate,
            fallback_encodings: self.fallback_encodings.clone(),
            private_blocks: Mutex::new(
                self.private_blocks
                    .lock()
                    .expect("private block cache")
                    .clone(),
            ),
        }
    }

    /// Empty dataset with Explicit VR Little Endian.
    pub fn new() -> Self {
        Dataset {
            items: BTreeMap::new(),
            transfer_syntax: syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone(),
            validate: true,
            fallback_encodings: Vec::new(),
            private_blocks: Mutex::new(HashMap::new()),
        }
    }

    /// Empty dataset that will be encoded with `ts`.
    pub fn with_transfer_syntax(ts: Arc<TransferSyntax>) -> Self {
        Dataset {
            items: BTreeMap::new(),
            transfer_syntax: ts,
            validate: true,
            fallback_encodings: Vec::new(),
            private_blocks: Mutex::new(HashMap::new()),
        }
    }

    /// The transfer syntax this dataset is encoded with.
    pub fn transfer_syntax(&self) -> Arc<TransferSyntax> {
        self.transfer_syntax.clone()
    }

    /// Setting the syntax cascades into nested sequences (DS-01).
    pub fn set_transfer_syntax(&mut self, ts: Arc<TransferSyntax>) {
        self.transfer_syntax = ts.clone();
        for item in self.items.values_mut() {
            if let DicomItem::Sequence(seq) = item {
                for ds in seq.items_mut() {
                    ds.set_transfer_syntax(ts.clone());
                }
            }
        }
    }

    /// Whether values are validated when they are set.
    pub fn validation_enabled(&self) -> bool {
        self.validate
    }

    /// Turns value validation on or off.
    pub fn set_validation(&mut self, on: bool) {
        self.validate = on;
    }

    /// Charset fallbacks used to decode/encode this level's text when it has no
    /// (0008,0005) (H1; fo-dicom `FallbackEncodings`). Empty means ISO-IR 6.
    pub fn fallback_encodings(&self) -> &[&'static Encoding] {
        &self.fallback_encodings
    }

    /// Replaces the fallback list, cascading into sequence items the way
    /// [`Self::set_transfer_syntax`] does, so a nested item never decodes
    /// differently from its container.
    pub fn set_fallback_encodings(&mut self, encodings: Vec<&'static Encoding>) {
        for item in self.items.values_mut() {
            if let DicomItem::Sequence(seq) = item {
                for ds in seq.items_mut() {
                    ds.set_fallback_encodings(encodings.clone());
                }
            }
        }
        self.fallback_encodings = encodings;
    }

    /// Number of items stored at this level.
    pub fn len(&self) -> usize {
        self.items.len()
    }

    /// True when no item is stored at this level.
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Ascending tag order iteration (invariant: file write order).
    pub fn items(&self) -> impl Iterator<Item = &DicomItem> {
        self.items.values()
    }

    /// Items whose tag is in `group`, excluding the group-length element
    /// `(gggg,0000)` (DS-10). In ascending tag order.
    pub fn enumerate_group(&self, group: u16) -> impl Iterator<Item = &DicomItem> {
        self.items
            .range(Tag::new(group, 1)..)
            .take_while(move |(tag, _)| tag.group() == group)
            .map(|(_, item)| item)
    }

    /// Items whose tag matches `masked` (e.g. `(60xx,3000)`) (DS-10).
    /// In ascending tag order.
    pub fn enumerate_masked<'a>(
        &'a self,
        masked: &'a MaskedTag,
    ) -> impl Iterator<Item = &'a DicomItem> + 'a {
        self.items
            .values()
            .filter(move |item| masked.matches(item.tag().group(), item.tag().element()))
    }

    /// True when an item exists under `tag`.
    pub fn contains(&self, tag: &Tag) -> bool {
        let tag = self.normalize_read(tag);
        self.items.contains_key(&tag)
    }

    /// The stored item for `tag`, or `None` when the tag is absent.
    pub fn item(&self, tag: &Tag) -> Option<&DicomItem> {
        let tag = self.normalize_read(tag);
        self.items.get(&tag)
    }

    // -- reads (DS-02, three tiers) ----------------------------------------

    /// Reads a typed value; missing tag or conversion failure → `Err`.
    pub fn get<T: FromElement>(&self, tag: impl AsRef<Tag>) -> Result<T, Error> {
        let tag = self.normalize_read(tag.as_ref());
        let e = self.element_of(&tag)?;
        e.get(None)
    }

    /// Reads a typed value at a specific `\`-separated index.
    pub fn get_at<T: FromElement>(&self, tag: impl AsRef<Tag>, index: usize) -> Result<T, Error> {
        let tag = self.normalize_read(tag.as_ref());
        let e = self.element_of(&tag)?;
        e.get(Some(index))
    }

    /// `Option` tier: any failure → `None`.
    pub fn try_get<T: FromElement>(&self, tag: impl AsRef<Tag>) -> Option<T> {
        self.get(tag).ok()
    }

    /// Default tier: any failure → `default`.
    ///
    /// A missing tag is the ordinary case and stays silent. An attribute that
    /// is present but will not convert is a data-model problem, so it is logged
    /// at debug level instead of vanishing without trace.
    pub fn get_or<T: FromElement>(&self, tag: impl AsRef<Tag>, default: T) -> T {
        let tag = tag.as_ref();
        match self.get(tag) {
            Ok(value) => value,
            Err(error) => {
                if self.contains(tag) {
                    tracing::debug!(tag = %tag, %error, "attribute does not convert, using the default");
                }
                default
            }
        }
    }

    /// Unified string view (joined multi-value); missing tag → `Err`.
    pub fn get_str(&self, tag: impl AsRef<Tag>) -> Result<String, Error> {
        self.get::<String>(tag)
    }

    /// `Option` tier of [`Self::get_str`]: any failure → `None`.
    pub fn try_get_str(&self, tag: impl AsRef<Tag>) -> Option<String> {
        self.try_get(tag)
    }

    /// Borrowing string view for callers that only parse or compare the value
    /// (photometric interpretation, frame count,...). Avoids the `String`
    /// allocation of [`Self::try_get_str`]; returns `None` for non-string VRs.
    pub fn try_get_str_ref(&self, tag: impl AsRef<Tag>) -> Option<&str> {
        let tag = self.normalize_read(tag.as_ref());
        match self.items.get(&tag) {
            Some(DicomItem::Element(element)) => match element.value() {
                crate::model::element::ElementValue::Str(text) => Some(text.as_str()),
                // A string VR stored byte-backed is still text (CM-08); return
                // its borrowed UTF-8 view when the buffer is contiguous.
                crate::model::element::ElementValue::Bytes(buffer) if element.vr().is_string() => {
                    buffer
                        .as_slice()
                        .and_then(|bytes| std::str::from_utf8(bytes).ok())
                }
                _ => None,
            },
            _ => None,
        }
    }

    /// Raw element access (zero-copy buffer reads via `get::<SharedBuffer>`).
    pub fn get_element(&self, tag: impl AsRef<Tag>) -> Result<&DicomElement, Error> {
        let tag = self.normalize_read(tag.as_ref());
        self.element_of(&tag)
    }

    /// Value count: element value count or sequence item count.
    pub fn value_count(&self, tag: impl AsRef<Tag>) -> Result<usize, Error> {
        let tag = self.normalize_read(tag.as_ref());
        match self.items.get(&tag) {
            Some(DicomItem::Element(e)) => Ok(e.count()),
            Some(DicomItem::Sequence(s)) => Ok(s.len()),
            Some(DicomItem::Fragments(f)) => Ok(f.fragments().len()),
            None => Err(Error::Data(DataError::TagNotFound {
                tag: TagRef(tag.group(), tag.element()),
            })),
        }
    }

    /// The SQ item list; missing or wrong type → `Err`.
    pub fn get_sequence(&self, tag: impl AsRef<Tag>) -> Result<&DicomSequence, Error> {
        let tag = self.normalize_read(tag.as_ref());
        match self.items.get(&tag) {
            Some(DicomItem::Sequence(s)) => Ok(s),
            Some(_) => Err(Error::Data(DataError::UnexpectedType {
                tag: TagRef(tag.group(), tag.element()),
                expected: "SQ",
                found: "element",
            })),
            None => Err(Error::Data(DataError::TagNotFound {
                tag: TagRef(tag.group(), tag.element()),
            })),
        }
    }

    /// `Option` tier of [`Self::get_sequence`]: missing or mistyped → `None`.
    pub fn try_get_sequence(&self, tag: impl AsRef<Tag>) -> Option<&DicomSequence> {
        self.get_sequence(tag).ok()
    }

    fn element_of(&self, tag: &Tag) -> Result<&DicomElement, Error> {
        match self.items.get(tag) {
            Some(DicomItem::Element(e)) => Ok(e),
            Some(DicomItem::Sequence(_)) => Err(Error::Data(DataError::UnexpectedType {
                tag: TagRef(tag.group(), tag.element()),
                expected: "element",
                found: "SQ",
            })),
            Some(DicomItem::Fragments(_)) => Err(Error::Data(DataError::UnexpectedType {
                tag: TagRef(tag.group(), tag.element()),
                expected: "element",
                found: "fragments",
            })),
            None => Err(Error::Data(DataError::TagNotFound {
                tag: TagRef(tag.group(), tag.element()),
            })),
        }
    }

    // -- writes (DS-03) ------------------------------------------------------

    /// Inserts an item; duplicate tags error (DS-03, fo-dicom Add semantics).
    ///
    /// Validates the element when validation is enabled (M3), returning a
    /// [`Error::Validation`] failure instead of storing an invalid value.
    pub fn insert(&mut self, item: impl Into<DicomItem>) -> Result<&mut Self, Error> {
        let item: DicomItem = item.into();
        self.check_on_write(&item)?;
        let tag = self.resolve_private_write(item.tag(), false);
        match tag {
            Some(t) => {
                // A creator-bound key and its creator-less twin are distinct in
                // the map but are the same wire attribute (PS3.5 §7.1).
                if self.items.contains_key(&t) || !self.wire_twins(&t).is_empty() {
                    return Err(Error::Data(DataError::TagAlreadyExists {
                        tag: TagRef(t.group(), t.element()),
                    }));
                }
                self.items.insert(t.clone(), item.with_tag(t));
                Ok(self)
            }
            None => Err(Error::Data(DataError::PrivateTagResolution {
                tag: TagRef(item.tag().group(), item.tag().element()),
            })),
        }
    }

    /// Inserts or replaces (fo-dicom AddOrUpdate semantics).
    ///
    /// A dictionary-style private tag allocates its creator block on demand.
    /// This is the lenient channel: it stores the value as given, because it has
    /// no way to report a rejection. A validation failure is logged instead of
    /// dropped (M3), so the invalid write is visible; [`Self::try_insert_or_update`]
    /// is the channel that returns the failure.
    pub fn insert_or_update(&mut self, item: impl Into<DicomItem>) -> &mut Self {
        let item: DicomItem = item.into();
        if let Err(error) = self.check_on_write(&item) {
            tracing::warn!(%error, "invalid value stored; the dataset is not conformant");
        }
        let (group, element) = (item.tag().group(), item.tag().element());
        if let Some(t) = self.resolve_private_write(item.tag(), true) {
            self.remove_wire_twins(&t);
            self.items.insert(t.clone(), item.with_tag(t));
        } else {
            // the private creator group has no free block: the item cannot be
            // stored. Report it instead of dropping it without a trace.
            tracing::warn!(
                tag = %TagRef(group, element),
                "private creator group is full; item was not stored"
            );
        }
        self
    }

    /// Fallible insert-or-update: a dictionary-style private tag that cannot be
    /// assigned a block (the group has no free creator slot) returns an error
    /// instead of being silently dropped.
    ///
    /// Validates the element when validation is enabled (M3).
    pub fn try_insert_or_update(&mut self, item: impl Into<DicomItem>) -> Result<&mut Self, Error> {
        let item: DicomItem = item.into();
        self.check_on_write(&item)?;
        let (group, element) = (item.tag().group(), item.tag().element());
        match self.resolve_private_write(item.tag(), true) {
            Some(t) => {
                self.remove_wire_twins(&t);
                self.items.insert(t.clone(), item.with_tag(t));
                Ok(self)
            }
            None => Err(Error::Data(DataError::PrivateTagResolution {
                tag: TagRef(group, element),
            })),
        }
    }

    /// Typed insert with dictionary VR resolution (DS-03 dispatch).
    ///
    /// Does not validate (M3): the value is stored as given and a validation
    /// failure is only logged. Use [`Self::try_insert_value`] for the channel
    /// that returns [`Error::Validation`].
    ///
    /// # Panics
    /// Panics when an integer value does not fit the dictionary's binary VR
    /// (for example `insert_value(Tag::ROWS, 70000u32)`); use
    /// [`Self::try_insert_value`] to handle that as an error. The previous
    /// behavior silently wrapped the value into the target width.
    pub fn insert_value<V: IntoElement>(&mut self, tag: Tag, value: V) -> &mut Self {
        match self.typed_element(tag, value) {
            Ok(element) => self.insert_or_update(element),
            Err(error) => panic!("{error}"),
        }
    }

    /// Validated [`Self::insert_value`] (M3): an invalid value returns
    /// [`Error::Validation`] and leaves the dataset untouched. Private tags are
    /// resolved exactly like the infallible version.
    pub fn try_insert_value<V: IntoElement>(
        &mut self,
        tag: Tag,
        value: V,
    ) -> Result<&mut Self, Error> {
        let element = self.typed_element(tag, value)?;
        self.try_insert_or_update(element)
    }

    /// Typed insert that forces `vr`, bypassing dictionary resolution
    /// (fo-dicom `AddOrUpdate(VR, tag, values)`). Does not validate (M3); use
    /// [`Self::try_insert_value_with_vr`] for the validated channel.
    pub fn insert_value_with_vr<V: IntoElement>(
        &mut self,
        tag: Tag,
        vr: Vr,
        value: V,
    ) -> &mut Self {
        match value.try_into_element(tag.clone(), vr) {
            Ok(element) => self.insert_or_update(element),
            Err(error) => panic!("{error}"),
        }
    }

    /// Validated [`Self::insert_value_with_vr`] (M3): an invalid value returns
    /// [`Error::Validation`] and leaves the dataset untouched.
    pub fn try_insert_value_with_vr<V: IntoElement>(
        &mut self,
        tag: Tag,
        vr: Vr,
        value: V,
    ) -> Result<&mut Self, Error> {
        let element = value.try_into_element(tag, vr)?;
        self.try_insert_or_update(element)
    }

    /// Typed insert erroring on duplicate tags (Add semantics).
    ///
    /// Validates when validation is enabled (M3), like [`Self::insert`].
    pub fn insert_new<V: IntoElement>(&mut self, tag: Tag, value: V) -> Result<&mut Self, Error> {
        self.insert(self.typed_element(tag, value)?)
    }

    /// Inserts an empty (zero-length) element — the "null" semantics of
    /// fo-dicom (DS-03).
    ///
    /// Does not validate (M3); [`Self::try_insert_empty`] is the fallible
    /// channel (an empty value is VM-exempt, so it only fails when a private
    /// tag cannot be resolved).
    pub fn insert_empty(&mut self, tag: Tag, vr: Vr) -> &mut Self {
        self.insert_or_update(DicomElement::new_empty(tag, vr))
    }

    /// Validated [`Self::insert_empty`] (M3): returns an error instead of
    /// storing when validation rejects the element or a private tag cannot be
    /// resolved.
    pub fn try_insert_empty(&mut self, tag: Tag, vr: Vr) -> Result<&mut Self, Error> {
        self.try_insert_or_update(DicomElement::new_empty(tag, vr))
    }

    /// Convenience: string insert with an explicit VR.
    ///
    /// Does not validate (M3): the value is stored as given and a validation
    /// failure is only logged. Use [`Self::try_insert_str`] for the channel that
    /// returns [`Error::Validation`].
    pub fn insert_str(&mut self, tag: Tag, vr: Vr, text: impl Into<String>) -> &mut Self {
        self.insert_or_update(DicomElement::new_str(tag, vr, text))
    }

    /// Validated [`Self::insert_str`] (M3): an invalid value returns
    /// [`Error::Validation`] and leaves the dataset untouched.
    pub fn try_insert_str(
        &mut self,
        tag: Tag,
        vr: Vr,
        text: impl Into<String>,
    ) -> Result<&mut Self, Error> {
        self.try_insert_or_update(DicomElement::new_str(tag, vr, text))
    }

    /// Inserts a sequence, replacing any existing item, and returns it for item
    /// population.
    ///
    /// A dictionary-style private tag is resolved (and its creator block
    /// claimed) before insertion, exactly like [`Self::insert_or_update`].
    ///
    /// # Panics
    ///
    /// Panics when the tag is dictionary-style private and its private group
    /// has no free creator block. Use [`Self::try_insert_sequence`] to report it
    /// instead — data-driven tags reach this path from file input and must not
    /// abort the process.
    pub fn insert_sequence(&mut self, tag: Tag) -> &mut DicomSequence {
        let tag = self.resolved_insert_tag(tag);
        self.insert_sequence_at(tag)
    }

    /// [`Self::insert_sequence`] with the exhausted-private-group case as an
    /// error instead of a panic.
    pub fn try_insert_sequence(&mut self, tag: Tag) -> Result<&mut DicomSequence, Error> {
        let (group, element) = (tag.group(), tag.element());
        let Some(tag) = self.get_private_tag_ref(&tag, true) else {
            return Err(Error::Data(DataError::PrivateTagResolution {
                tag: TagRef(group, element),
            }));
        };
        Ok(self.insert_sequence_at(tag))
    }

    fn insert_sequence_at(&mut self, tag: Tag) -> &mut DicomSequence {
        self.remove_wire_twins(&tag);
        self.items.insert(
            tag.clone(),
            DicomItem::Sequence(DicomSequence::new(tag.clone())),
        );
        match self.items.get_mut(&tag) {
            Some(DicomItem::Sequence(s)) => s,
            _ => unreachable!("just inserted a sequence at the resolved tag"),
        }
    }

    /// Mutable access to an existing sequence, for in-place updates that must
    /// not rebuild (and re-clone) the whole sequence.
    ///
    /// Resolves a private dictionary-style tag to its concrete block tag first,
    /// like the other accessors (CM-06); without it a valid private SQ stored
    /// under `(gggg,10xx:creator)` was unreachable by its dictionary-style tag.
    pub fn sequence_mut(&mut self, tag: Tag) -> Option<&mut DicomSequence> {
        let tag = self.normalize_read(&tag);
        match self.items.get_mut(&tag) {
            Some(DicomItem::Sequence(s)) => Some(s),
            _ => None,
        }
    }

    /// Inserts a fragment sequence, replacing any existing item, for
    /// encapsulated pixel data.
    ///
    /// A dictionary-style private tag is resolved (and its creator block
    /// claimed) before insertion, exactly like [`Self::insert_or_update`].
    ///
    /// # Panics
    ///
    /// Panics when the tag is dictionary-style private and its private group
    /// has no free creator block (see [`Self::try_insert_fragments`]).
    pub fn insert_fragments(&mut self, tag: Tag, vr: Vr) -> &mut DicomFragmentSequence {
        let tag = self.resolved_insert_tag(tag);
        self.insert_fragments_at(tag, vr)
    }

    /// [`Self::insert_fragments`] with the exhausted-private-group case as an
    /// error instead of a panic.
    pub fn try_insert_fragments(
        &mut self,
        tag: Tag,
        vr: Vr,
    ) -> Result<&mut DicomFragmentSequence, Error> {
        let (group, element) = (tag.group(), tag.element());
        let Some(tag) = self.get_private_tag_ref(&tag, true) else {
            return Err(Error::Data(DataError::PrivateTagResolution {
                tag: TagRef(group, element),
            }));
        };
        Ok(self.insert_fragments_at(tag, vr))
    }

    fn insert_fragments_at(&mut self, tag: Tag, vr: Vr) -> &mut DicomFragmentSequence {
        self.remove_wire_twins(&tag);
        self.items.insert(
            tag.clone(),
            DicomItem::Fragments(DicomFragmentSequence::new(tag.clone(), vr)),
        );
        match self.items.get_mut(&tag) {
            Some(DicomItem::Fragments(f)) => f,
            _ => unreachable!("just inserted fragments at the resolved tag"),
        }
    }

    /// The concrete tag an item will be stored under, claiming a private
    /// creator block when the tag is private and dictionary-style.
    ///
    /// The infallible insert helpers have no `Result` to return, so an
    /// exhausted private group (all 240 creator slots taken) is a programmer's
    /// error there; the fallible [`Self::try_insert_or_update`] exists for
    /// callers that must handle it.
    fn resolved_insert_tag(&mut self, tag: Tag) -> Tag {
        match self.get_private_tag_ref(&tag, true) {
            Some(resolved) => resolved,
            None => panic!("private creator group of {tag} has no free block"),
        }
    }

    /// Removes the item under `tag`, returning it when it was present.
    pub fn remove(&mut self, tag: impl AsRef<Tag>) -> Option<DicomItem> {
        let tag = self.normalize_read(tag.as_ref());
        self.items.remove(&tag)
    }

    /// Keeps only the items for which `pred` returns true.
    pub fn retain(&mut self, mut pred: impl FnMut(&DicomItem) -> bool) {
        self.items.retain(|_, item| pred(item));
    }

    /// Removes every item and clears the cached private creator blocks.
    pub fn clear(&mut self) {
        self.items.clear();
        self.private_blocks
            .lock()
            .expect("private block cache")
            .clear();
    }

    /// Copies all items into `dest` (DS-05).
    pub fn copy_to(&self, dest: &mut Dataset) {
        for (tag, item) in &self.items {
            dest.items.insert(tag.clone(), item.clone());
        }
    }

    /// Copies only the top-level items whose tag matches `mask` (fo-dicom
    /// `CopyTo(dest, DicomMaskedTag)`), e.g. a repeating-group wildcard.
    pub fn copy_to_masked(&self, dest: &mut Dataset, mask: &MaskedTag) {
        for (tag, item) in &self.items {
            if mask.matches(tag.group(), tag.element()) {
                dest.items.insert(tag.clone(), item.clone());
            }
        }
    }

    /// Copies the named top-level tags into `dest` (fo-dicom
    /// `CopyTo(dest, params DicomTag[])`); missing tags are skipped.
    pub fn copy_tags(&self, dest: &mut Dataset, tags: &[Tag]) {
        for tag in tags {
            // Resolve a private dictionary-style tag to the concrete block tag
            // it is stored under, like the other accessors.
            let tag = self.normalize_read(tag);
            if let Some(item) = self.items.get(&tag) {
                // Copy the private creator slot too, otherwise `dest` cannot
                // resolve the copied private tag (its block binding lives in
                // the dataset, not just in the Tag value).
                if let Some(creator) = tag.private_creator() {
                    if tag.element() > 0x00FF && !creator.as_str().is_empty() {
                        let slot = Tag::new(tag.group(), tag.element() >> 8);
                        if let Some(slot_item) = self.items.get(&slot) {
                            dest.items.insert(slot, slot_item.clone());
                        }
                    }
                }
                dest.items.insert(tag.clone(), item.clone());
            }
        }
    }

    // -- private tags (DS-04) --------------------------------------------------

    /// True when the creator slot `(group, block)` holds `creator`.
    fn private_slot_matches(&self, group: u16, block: u16, creator: &str) -> bool {
        match self.items.get(&Tag::new(group, block)) {
            Some(DicomItem::Element(e)) => e.text_value().trim() == creator,
            _ => false,
        }
    }

    /// Returns the block number (0x10..=0xFF) whose creator slot holds
    /// `creator`, caching the answer per (group, creator) (CORE-13). The cache
    /// hit is re-verified against the slot, so it never masks a mutation.
    fn find_private_block(&self, creator: &Arc<PrivateCreator>, group: u16) -> Option<u16> {
        let key = (group, Arc::clone(creator));
        let cached = self
            .private_blocks
            .lock()
            .expect("private block cache")
            .get(&key)
            .copied();
        if let Some(block) = cached {
            if self.private_slot_matches(group, block, creator.as_str()) {
                return Some(block);
            }
        }
        // One pass over the group's creator slots (0x0010..=0x00FF) instead of
        // 240 map lookups. The slot's element number IS the block number.
        let slots = Tag::new(group, 0x0010)..=Tag::new(group, 0x00FF);
        for (tag, item) in self.items.range(slots) {
            let DicomItem::Element(e) = item else {
                continue;
            };
            if e.text_value().trim() == creator.as_str() {
                self.private_blocks
                    .lock()
                    .expect("private block cache")
                    .insert(key, tag.element());
                return Some(tag.element());
            }
        }
        None
    }

    /// Resolves a dictionary-style private tag (element ≤ 0x00FF) to its
    /// concrete block tag by scanning the group's creator slots. With
    /// `create`, a missing creator allocates the first free block and
    /// writes the PrivateCreator element; a full group returns `None`.
    pub fn get_private_tag(&mut self, tag: Tag, create: bool) -> Option<Tag> {
        self.get_private_tag_ref(&tag, create)
    }

    /// Borrowing form of [`Self::get_private_tag`]: a public tag is only
    /// cloned when a concrete private block tag is returned, so the insert
    /// paths do not clone every element's tag up front.
    fn get_private_tag_ref(&mut self, tag: &Tag, create: bool) -> Option<Tag> {
        if !tag.is_private() || tag.element() > 0x00FF {
            return Some(tag.clone());
        }
        let creator_arc = match tag.private_creator_arc() {
            Some(c) => c,
            // no creator to resolve: the tag passes through unchanged
            None => return Some(tag.clone()),
        };
        let creator = creator_arc.as_str();
        let group = tag.group();
        let low = tag.element() & 0xFF;
        if let Some(block) = self.find_private_block(&creator_arc, group) {
            return Some(Tag::private(group, block << 8 | low, creator_arc));
        }
        if create {
            for block in 0x10u16..=0xFF {
                // the creator slot element number IS the block number; claim
                // the first slot that has no entry yet
                let slot = Tag::new(group, block);
                let entry = self.items.entry(slot).or_insert_with(|| {
                    DicomItem::Element(DicomElement::new_str(
                        Tag::new(group, block),
                        Vr::Lo,
                        creator.to_string(),
                    ))
                });
                if let DicomItem::Element(e) = entry {
                    if e.text_value().trim() == creator {
                        self.private_blocks
                            .lock()
                            .expect("private block cache")
                            .insert((group, Arc::clone(&creator_arc)), block);
                        return Some(Tag::private(group, block << 8 | low, creator_arc));
                    }
                }
            }
        }
        None
    }

    /// Read-side private normalization (DS-04): dictionary-style private
    /// tags resolve to their concrete block tag when the creator block is
    /// present; otherwise the tag passes through unchanged.
    fn normalize_read(&self, tag: &Tag) -> Tag {
        if tag.is_private() && tag.element() <= 0x00FF {
            if let Some(creator) = tag.private_creator_arc() {
                if let Some(block) = self.find_private_block(&creator, tag.group()) {
                    return Tag::private(tag.group(), block << 8 | (tag.element() & 0xFF), creator);
                }
            }
        }
        tag.clone()
    }

    // -- validation (VAL-01..03) ------------------------------------------------

    /// Validates every element's content and value multiplicity, recursing into
    /// sequences (VAL-01/02); returns the first [`crate::error::ValidationFailure`].
    ///
    /// An explicit call is never suppressible: it ignores the per-dataset flag
    /// and the global switch, exactly like fo-dicom `DicomDataset.Validate()`
    /// (M3). Those switches gate *write-time* validation instead, and the file
    /// parser deliberately runs with them off so tolerant round-trips keep
    /// working.
    pub fn validate(&self) -> Result<(), Error> {
        self.validate_items(true)
    }

    /// Validates element values and multiplicities recursively without checking
    /// private block reservations. Use for legacy imports with incomplete
    /// private metadata. This never infers or changes a private creator.
    /// Use [`Self::validate`] for the full check.
    pub fn validate_values(&self) -> Result<(), Error> {
        self.validate_items(false)
    }

    fn validate_items(&self, check_creators: bool) -> Result<(), Error> {
        let mut reserved: HashSet<(u16, String)> = HashSet::new();
        for item in self.items.values() {
            let tag = item.tag();
            // PS3.5 §7.8.1: a Private Creator Data Element is a single LO
            // value, never UN or a sequence (element slots are LO-checked by
            // validate_element below).
            if tag.is_private_creator_slot() && !matches!(item, DicomItem::Element(_)) {
                let reason = match crate::validation::validate_private_creator_vr(item.vr()) {
                    Ok(()) => String::new(),
                    Err(reason) => reason,
                };
                return Err(Error::Validation(crate::error::ValidationFailure {
                    tag: TagRef(tag.group(), tag.element()),
                    vr: item.vr().code(),
                    content: String::new(),
                    reason,
                }));
            }
            if check_creators && tag.is_private() && tag.element() >= 0x1000 {
                // PS3.5 §7.8.1: the block must be reserved in this dataset.
                let slot = Tag::new(tag.group(), tag.element() >> 8);
                let creator = self.try_get_str(&slot).unwrap_or_default();
                if creator.trim().is_empty()
                    || tag
                        .private_creator()
                        .is_some_and(|c| c.as_str() != creator.trim())
                {
                    return Err(Error::Validation(crate::error::ValidationFailure {
                        tag: TagRef(tag.group(), tag.element()),
                        vr: item.vr().code(),
                        content: creator,
                        reason: format!("missing or mismatched local private creator {slot}"),
                    }));
                }
            }
            match item {
                DicomItem::Element(e) => crate::validation::validate_element(e)?,
                DicomItem::Sequence(s) => {
                    for item_ds in s.items() {
                        item_ds.validate_items(check_creators)?;
                    }
                }
                DicomItem::Fragments(_) => {}
            }
            if check_creators && tag.is_private_creator_slot() {
                let DicomItem::Element(element) = item else {
                    continue;
                };
                let creator = element.get::<String>(None)?;
                let creator = creator.trim();
                if creator.is_empty() {
                    continue;
                }
                if !reserved.insert((tag.group(), creator.to_string())) {
                    return Err(Error::Validation(crate::error::ValidationFailure {
                        tag: TagRef(tag.group(), tag.element()),
                        vr: Vr::Lo.code(),
                        content: creator.to_string(),
                        reason: format!(
                            "private creator {creator:?} reserves multiple slots in group {:04X}",
                            tag.group()
                        ),
                    }));
                }
            }
        }
        Ok(())
    }

    // -- walker (DS-09) ----------------------------------------------------------

    /// Depth-first traversal in tag order; shared by the writer, dump and
    /// JSON serializer.
    pub fn walk(&self, walker: &mut impl DatasetWalker) {
        for item in self.items.values() {
            match item {
                DicomItem::Element(e) => walker.on_element(e),
                DicomItem::Sequence(s) => {
                    walker.on_sequence_begin(s);
                    for item_ds in s.items() {
                        walker.on_sequence_item_begin(item_ds);
                        item_ds.walk(walker);
                        walker.on_sequence_item_end(item_ds);
                    }
                    walker.on_sequence_end(s);
                }
                DicomItem::Fragments(f) => {
                    walker.on_fragments_begin(f);
                    for fragment in f.fragments() {
                        walker.on_fragment(f, fragment);
                    }
                    walker.on_fragments_end(f);
                }
            }
        }
    }

    // -- internals ---------------------------------------------------------------

    /// Write-time validation (M3). fo-dicom validates inside `DoAdd` whenever
    /// the dataset's `ValidateItems` is on and throws on a bad value. The
    /// infallible insert helpers cannot report that, so enforcement lives on the
    /// two fallible channels ([`Self::insert`], [`Self::try_insert_or_update`]);
    /// callers that intentionally store non-conformant data (fixtures, forwarding
    /// raw source values) opt out with [`Self::set_validation`] off, exactly like
    /// fo-dicom's internal builders use `NotValidated()`.
    fn check_on_write(&self, item: &DicomItem) -> Result<(), Error> {
        if !crate::validation::should_validate(self.validate) {
            return Ok(());
        }
        let DicomItem::Element(element) = item else {
            return Ok(());
        };
        crate::validation::validate_element(element)
    }

    fn typed_element<V: IntoElement>(&self, tag: Tag, value: V) -> Result<DicomElement, Error> {
        let preferred = value.preferred_vr();
        if tag == Tag::PIXEL_DATA && preferred.is_some_and(|vr| vr == Vr::Ob || is_numeric_hint(vr))
        {
            // PS3.5 A.2: OW describes the wire words, not the width of a sample.
            // Preserve the original bytes even for 32- and 64-bit pixel cells.
            let syntax = &self.transfer_syntax;
            let mut element = value.try_into_element(tag, Vr::Ob)?;
            if !syntax.is_encapsulated()
                && (!syntax.is_explicit_vr() || self.get_or(Tag::BITS_ALLOCATED, 8u16) > 8)
            {
                element = element.into_pixel_words();
            }
            return Ok(element);
        }
        let vr = self.resolve_vr(&tag, preferred, value.is_negative_integer());
        value.try_into_element(tag, vr)
    }

    fn resolve_vr(&self, tag: &Tag, preferred: Option<Vr>, negative: bool) -> Vr {
        // The dictionary is authoritative for known tags. The value's own
        // preference is only a hint: a `u16` written to ROWS must produce US
        // (the standard VR), not IS. Letting the preference always win wrote
        // non-conformant bytes that still round-tripped because reader and
        // writer shared the same mistake.
        let entry = crate::model::dictionary::dictionary().entry(tag);
        let vrs = &entry.vrs;
        let known = entry.keyword != "Unknown";
        let Some(&dict_vr) = vrs.first() else {
            return preferred.unwrap_or(Vr::Un);
        };
        // A textual value on a binary attribute cannot be encoded as that VR
        // (the bytes would be corrupt and `new_str` asserts): keep it
        // encodable as text (CM-12).
        if preferred.is_none() && !dict_vr.is_string() {
            return Vr::Lo;
        }
        // PS3.3 C.7.5.1: even a positive padding value uses SS for a signed
        // image. Keep the sign-based fallback for datasets without this context.
        let pick_ss = dict_vr == Vr::Us
            && vrs.contains(&Vr::Ss)
            && self
                .try_get::<u16>(Tag::PIXEL_REPRESENTATION)
                .map_or(negative, |repr| repr == 1);
        // A numeric value written to a binary attribute (Pixel Data, OB/OW/UN,
        //...) must take the dictionary's binary VR: the value's IS/DS hint is
        // only text and cannot represent those bytes (CM-12).
        if let Some(p) = preferred {
            if known && is_numeric_hint(p) && is_binary_vr(dict_vr) {
                return dict_vr;
            }
        }
        match preferred {
            Some(p) if p == dict_vr || numeric_hint_fits(p, dict_vr) => {
                if pick_ss {
                    Vr::Ss
                } else {
                    dict_vr
                }
            }
            Some(p) => {
                if pick_ss && p == Vr::Us {
                    Vr::Ss
                } else {
                    p
                }
            }
            None => dict_vr,
        }
    }

    /// Keys in `items` that carry the same wire `(group, element)` as `tag` but
    /// differ only in the private creator.
    ///
    /// `Tag` ordering keeps a creator-bound `(gggg,ee:CREATOR)` and its
    /// creator-less twin distinct, but the wire has no creator: writing both is
    /// a duplicate. A private creator slot (`element <= 0x00FF`) is addressing,
    /// not an attribute of its own, so it is never a twin.
    fn wire_twins(&self, tag: &Tag) -> Vec<Tag> {
        if tag.element() <= 0x00FF {
            return Vec::new();
        }
        if tag.private_creator().is_some() {
            let bare = Tag::new(tag.group(), tag.element());
            return if self.items.contains_key(&bare) {
                vec![bare]
            } else {
                Vec::new()
            };
        }
        if !tag.is_private() {
            return Vec::new();
        }
        // The creator-less key sorts before every creator-bound key with the same
        // pair, so the twins are the run that follows it.
        self.items
            .range(tag.clone()..)
            .take_while(|(key, _)| key.group() == tag.group() && key.element() == tag.element())
            .filter(|(key, _)| key.private_creator().is_some())
            .map(|(key, _)| key.clone())
            .collect()
    }

    /// Drops the wire twins of `tag` so an insert-or-update replaces the
    /// attribute instead of storing the same wire tag twice.
    fn remove_wire_twins(&mut self, tag: &Tag) {
        for twin in self.wire_twins(tag) {
            self.items.remove(&twin);
        }
    }

    /// Write-side normalization: dictionary-style private tags (element
    /// ≤ 0x00FF with a creator) resolve to their concrete block tags; when
    /// resolution fails with `create = true` the creator block is claimed.
    fn resolve_private_write(&mut self, tag: &Tag, create: bool) -> Option<Tag> {
        // A concrete private tag (element > 0x00FF) is assumed to be addressed
        // inside its creator block already: the caller owns the `(gggg,00bb)`
        // PrivateCreator element. Dictionary-style tags (element <= 0x00FF) get a
        // creator block allocated here. This keeps a concrete insert from
        // silently changing the dataset's element count.
        self.get_private_tag_ref(tag, create)
    }
}

/// Whether a numeric value hint (`IS`/`DS`) may be replaced by the dictionary's
/// numeric VR.
///
/// Only numeric hints are interchangeable with numeric VRs. A string hint on a
/// binary tag (`OB`, `OW`, `AT`,...) must stay the caller's choice, because the
/// value cannot be silently re-encoded.
fn numeric_hint_fits(hint: Vr, dict_vr: Vr) -> bool {
    use Vr::*;
    match hint {
        // An integer stores as `DS` text just as well (`IS`/`DS` are the two
        // numeric-string VRs), and the dictionary VR is authoritative: Window
        // Center written from an `i32` must be `DS`, never `IS`.
        Is => matches!(dict_vr, Is | Ds | Us | Ss | Ul | Sl | Uv | Sv | Fl | Fd),
        Ds => matches!(dict_vr, Ds | Fl | Fd | Of | Od),
        _ => false,
    }
}

/// Every numeric VR a value may prefer (IS/DS) or carry explicitly.
fn is_numeric_hint(vr: Vr) -> bool {
    use Vr::*;
    matches!(vr, Is | Ds | Us | Ss | Ul | Sl | Sv | Uv | Fl | Fd)
}

/// The binary VR family whose values are raw bytes, not text.
fn is_binary_vr(vr: Vr) -> bool {
    use Vr::*;
    matches!(vr, Ob | Ow | Of | Od | Ol | Ov | Un)
}

/// Deep-traversal callback trait (DS-09).
///
/// Implement it for structured enter/exit events, or pass a
/// `FnMut(&DicomElement)` closure when only elements matter.
pub trait DatasetWalker {
    /// Called for every element, in ascending tag order.
    fn on_element(&mut self, element: &DicomElement);
    /// Called when entering a sequence, before any of its items.
    fn on_sequence_begin(&mut self, _sequence: &DicomSequence) {}
    /// Called on entering one sequence item, before its contents.
    fn on_sequence_item_begin(&mut self, _item: &Dataset) {}
    /// Called after the last item content, on leaving one sequence item.
    fn on_sequence_item_end(&mut self, _item: &Dataset) {}
    /// Called after the sequence's last item.
    fn on_sequence_end(&mut self, _sequence: &DicomSequence) {}
    /// Called when entering an encapsulated fragment sequence.
    fn on_fragments_begin(&mut self, _fragments: &DicomFragmentSequence) {}
    /// Called for each fragment buffer of a fragment sequence.
    fn on_fragment(&mut self, _fragments: &DicomFragmentSequence, _buffer: &SharedBuffer) {}
    /// Called after the last fragment.
    fn on_fragments_end(&mut self, _fragments: &DicomFragmentSequence) {}
}

impl<F> DatasetWalker for F
where
    F: FnMut(&DicomElement),
{
    fn on_element(&mut self, element: &DicomElement) {
        self(element);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::buffer::MemoryBuffer;
    use crate::model::item::DicomItem;

    const PATIENT_NAME: Tag = Tag::PATIENT_NAME;
    const PATIENT_ID: Tag = Tag::PATIENT_ID;
    const ROWS: Tag = Tag::ROWS;
    const COLUMNS: Tag = Tag::COLUMNS;

    #[test]
    fn pixel_vr_follows_image_context_for_typed_inserts() {
        let mut ds = Dataset::new();
        ds.insert_value(Tag::BITS_ALLOCATED, 16u16);
        ds.insert_value(Tag::PIXEL_REPRESENTATION, 1u16);
        ds.insert_value(Tag::PIXEL_DATA, vec![1u16, 2]);
        ds.insert_new(Tag::PIXEL_PADDING_VALUE, 7i16).unwrap();
        ds.try_insert_value(Tag::PIXEL_PADDING_RANGE_LIMIT, 9u16)
            .unwrap();
        assert_eq!(ds.get_element(Tag::PIXEL_DATA).unwrap().vr(), Vr::Ow);
        assert_eq!(
            ds.get_element(Tag::PIXEL_PADDING_VALUE).unwrap().vr(),
            Vr::Ss
        );
        assert_eq!(
            ds.get_element(Tag::PIXEL_PADDING_RANGE_LIMIT).unwrap().vr(),
            Vr::Ss
        );
        assert!(ds
            .try_insert_value(Tag::PIXEL_PADDING_VALUE, 40000u16)
            .is_err());

        let mut encoded = Vec::new();
        crate::io::writer::DicomWriter::new(Default::default())
            .write_dataset(&ds, &ds.transfer_syntax(), &mut encoded)
            .unwrap();
        assert!(encoded.windows(6).any(|w| w == b"\xe0\x7f\x10\0OW"));
        assert!(encoded.windows(6).any(|w| w == b"\x28\0\x20\x01SS"));

        ds.insert_value(Tag::BITS_ALLOCATED, 32u16);
        ds.try_insert_value(Tag::PIXEL_DATA, vec![0x1234_5678u32])
            .unwrap();
        let pixels = ds.get_element(Tag::PIXEL_DATA).unwrap();
        assert_eq!(pixels.vr(), Vr::Ow);
        assert_eq!(pixels.value().as_buffer().unwrap().size(), 4);

        ds.insert_value(Tag::BITS_ALLOCATED, 8u16);
        ds.insert_value(Tag::PIXEL_DATA, vec![1u8, 2]);
        assert_eq!(ds.get_element(Tag::PIXEL_DATA).unwrap().vr(), Vr::Ob);
        ds.set_transfer_syntax(syntaxes::IMPLICIT_VR_LITTLE_ENDIAN.clone());
        ds.insert_value(Tag::PIXEL_DATA, vec![1u8, 2]);
        assert_eq!(ds.get_element(Tag::PIXEL_DATA).unwrap().vr(), Vr::Ow);
    }

    #[test]
    fn insert_value_uses_the_binary_dictionary_vr_for_a_numeric_vector() {
        // The numeric hint (IS) is only a hint: Pixel Data's dictionary VR is
        // binary, so the values must be encoded as native byte units, not IS
        // text (8 bytes for four u16 values).
        let mut ds = Dataset::new();
        ds.insert_value(Tag::PIXEL_DATA, vec![0u16; 4]);
        let item = ds
            .items()
            .find(|item| item.tag() == &Tag::PIXEL_DATA)
            .expect("pixel data stored");
        let DicomItem::Element(element) = item else {
            panic!("pixel data is an element");
        };
        assert_eq!(
            element.vr(),
            Vr::Ob,
            "the dictionary's first binary VR wins over the IS hint"
        );
        assert_eq!(
            element.value().as_buffer().unwrap().size(),
            8,
            "four u16 values are eight bytes of native units"
        );

        // A numeric dictionary VR still resolves normally.
        ds.insert_value(ROWS, 512u16);
        let rows = ds
            .items()
            .find(|item| item.tag() == &ROWS)
            .expect("rows stored");
        let DicomItem::Element(rows) = rows else {
            panic!("rows is an element");
        };
        assert_eq!(rows.vr(), Vr::Us, "Rows stays US");
        assert_eq!(rows.get::<u16>(None).unwrap(), 512);
    }

    #[test]
    fn three_tier_reads() {
        let mut ds = Dataset::new();
        ds.insert_str(PATIENT_ID, Vr::Lo, "PID-1");
        ds.insert_str(ROWS, Vr::Is, "512");

        // tier 1: Err on missing
        assert!(ds.get::<String>(Tag::MODALITY).is_err());
        // tier 2: None
        assert_eq!(ds.try_get::<String>(Tag::MODALITY), None);
        // tier 3: default
        assert_eq!(ds.get_or(Tag::MODALITY, "none".to_string()), "none");

        assert_eq!(ds.get_str(PATIENT_ID).unwrap(), "PID-1");
        let rows: u16 = ds.get(ROWS).unwrap();
        assert_eq!(rows, 512, "IS parses to numeric");
    }

    #[test]
    fn group_and_masked_enumeration() {
        let mut ds = Dataset::new();
        // patient group, plus its group-length element which must be excluded
        ds.insert_empty(Tag::new(0x0010, 0x0000), Vr::Ul); // group length
        ds.insert_str(PATIENT_NAME, Vr::Pn, "DOE^JOHN");
        ds.insert_str(PATIENT_ID, Vr::Lo, "PID-1");
        // two overlay groups (60xx) with the same element, one other overlay elem
        ds.insert_empty(Tag::new(0x6000, 0x3000), Vr::Ow);
        ds.insert_empty(Tag::new(0x6002, 0x3000), Vr::Ow);
        ds.insert_empty(Tag::new(0x6002, 0x0010), Vr::Us);

        let group: Vec<_> = ds
            .enumerate_group(0x0010)
            .map(|i| i.tag().clone())
            .collect();
        assert_eq!(
            group,
            vec![PATIENT_NAME, PATIENT_ID],
            "group length (0000) excluded"
        );

        let overlay = MaskedTag::parse("(60xx,3000)").unwrap();
        let masked: Vec<_> = ds
            .enumerate_masked(&overlay)
            .map(|i| i.tag().clone())
            .collect();
        assert_eq!(
            masked,
            vec![Tag::new(0x6000, 0x3000), Tag::new(0x6002, 0x3000)]
        );

        assert_eq!(ds.enumerate_group(0x7FE0).count(), 0);
    }

    #[test]
    fn dataset_validate_is_explicit_and_recursive() {
        let mut ds = Dataset::new();
        ds.insert_str(PATIENT_ID, Vr::Lo, "PID-1");
        // a valid dataset passes
        ds.validate().expect("valid dataset");

        // the per-dataset switch suppresses *write-time* validation only: it
        // lets a lenient value in, and an explicit validate() still reports it
        // (M3, fo-dicom `DicomDataset.Validate()`)
        let mut bad = Dataset::new();
        bad.set_validation(false);
        bad.insert_str(Tag::ACCESSION_NUMBER, Vr::Ae, "SEVENTEEN_CHARS_X");
        let err = bad.validate().unwrap_err();
        assert!(matches!(err, Error::Validation(_)), "{err}");
        assert!(err.to_string().contains("(0008,0050)"), "{err}");

        // recursion: a bad value inside a sequence item is caught
        let mut inner = Dataset::new();
        inner.set_validation(false);
        inner.insert_str(Tag::ACCESSION_NUMBER, Vr::Ae, "SEVENTEEN_CHARS_X");
        let mut outer = Dataset::new();
        let seq = outer.insert_sequence(Tag::REFERENCED_STUDY_SEQUENCE);
        seq.push(inner);
        assert!(outer.validate().is_err(), "invalid nested item is detected");
    }

    #[test]
    fn private_creator_slots_are_validated_in_the_default_repertoire() {
        // PS3.5 §7.8.1: a Private Creator Data Element is LO but only
        // Default Character Repertoire, single-valued.
        let slot = Tag::new(0x0029, 0x0010);
        for bad in ["ACMÉ", "ACME\u{1B}-A", "ACME\tX", "ACME\0X", "ACME\\BETA"] {
            let mut ds = Dataset::new();
            ds.set_validation(false);
            ds.insert_str(slot.clone(), Vr::Lo, bad);
            let err = ds.validate().unwrap_err();
            assert!(matches!(err, Error::Validation(_)), "{bad:?}: {err}");
            assert!(ds.validate_values().is_err(), "{bad:?} values");
        }

        // Nested items are validated recursively.
        let mut inner = Dataset::new();
        inner.set_validation(false);
        inner.insert_str(slot.clone(), Vr::Lo, "ACMÉ");
        let mut outer = Dataset::new();
        outer
            .insert_sequence(Tag::REFERENCED_STUDY_SEQUENCE)
            .push(inner);
        assert!(outer.validate().is_err(), "nested creator slot is checked");

        // Byte-backed creator slots are checked too.
        let mut bytes = Dataset::new();
        bytes.set_validation(false);
        bytes.insert_or_update(DicomElement::new_bytes(
            slot.clone(),
            Vr::Lo,
            std::sync::Arc::new(crate::model::buffer::MemoryBuffer::from(
                b"ACM\xE9".to_vec(),
            )),
        ));
        assert!(bytes.validate().is_err());

        // ASCII creator slots remain valid.
        let mut ok = Dataset::new();
        ok.set_validation(false);
        ok.insert_str(slot, Vr::Lo, "ACME");
        ok.validate().expect("ASCII creator slot is valid");
    }

    #[test]
    fn private_creator_slots_require_lo_and_unique_reservations_in_full_validation() {
        let slot = Tag::new(0x0029, 0x0010);

        // Wrong VR (byte-backed UN or SQ) is rejected by both explicit modes.
        let mut un = Dataset::new();
        un.set_validation(false);
        un.insert_or_update(DicomElement::new_bytes(
            slot.clone(),
            Vr::Un,
            std::sync::Arc::new(MemoryBuffer::from(b"ACME".to_vec())),
        ));
        assert!(un.validate().is_err());
        assert!(un.validate_values().is_err());

        let mut sq = Dataset::new();
        sq.insert_sequence(slot.clone()).push(Dataset::new());
        assert!(sq.validate().is_err());
        assert!(sq.validate_values().is_err());

        // Raw byte-backed LO content with a trailing NUL is rejected.
        let mut nul = Dataset::new();
        nul.set_validation(false);
        nul.insert_or_update(DicomElement::new_bytes(
            slot.clone(),
            Vr::Lo,
            std::sync::Arc::new(MemoryBuffer::from(b"ACME\0".to_vec())),
        ));
        assert!(nul.validate().is_err());
        assert!(nul.validate_values().is_err());

        // The same identifier (ignoring LO space padding, case-sensitive) may
        // not reserve two slots in one group; validate_values stays lenient.
        let mut duplicate = Dataset::new();
        duplicate.set_validation(false);
        duplicate.insert_str(Tag::new(0x0029, 0x0010), Vr::Lo, "ACME");
        duplicate.insert_str(Tag::new(0x0029, 0x0011), Vr::Lo, "ACME ");
        assert!(duplicate.validate().is_err());
        duplicate
            .validate_values()
            .expect("validate_values does not check reservations");

        // Different groups, different case and nested items are distinct scopes.
        let mut legal = Dataset::new();
        legal.set_validation(false);
        legal.insert_str(Tag::new(0x0029, 0x0010), Vr::Lo, "ACME");
        legal.insert_str(Tag::new(0x0031, 0x0010), Vr::Lo, "ACME");
        legal.insert_str(Tag::new(0x0029, 0x0011), Vr::Lo, "acme");
        let mut nested = Dataset::new();
        nested.set_validation(false);
        nested.insert_str(slot.clone(), Vr::Lo, "ACME");
        legal
            .insert_sequence(Tag::REFERENCED_STUDY_SEQUENCE)
            .push(nested);
        legal
            .validate()
            .expect("different groups, case and nested items are legal");

        // A duplicate inside one nested item is rejected there.
        let mut nested_duplicate = Dataset::new();
        nested_duplicate.set_validation(false);
        nested_duplicate.insert_str(Tag::new(0x0029, 0x0010), Vr::Lo, "ACME");
        nested_duplicate.insert_str(Tag::new(0x0029, 0x0011), Vr::Lo, "ACME ");
        let mut outer = Dataset::new();
        outer
            .insert_sequence(Tag::REFERENCED_STUDY_SEQUENCE)
            .push(nested_duplicate);
        assert!(outer.validate().is_err());
        outer.validate_values().expect("lenient on reservations");

        // Empty slots remain legal and do not reserve an identifier.
        let mut empty = Dataset::new();
        empty.set_validation(false);
        empty.insert_str(Tag::new(0x0029, 0x0010), Vr::Lo, "");
        empty.insert_str(Tag::new(0x0029, 0x0011), Vr::Lo, "");
        empty.validate().expect("empty slots are not rejected");
    }

    #[test]
    fn writes_validate_when_the_dataset_switch_is_on() {
        // M3: fo-dicom validates inside Add/AddOrUpdate; the fallible insert
        // channels report the failure instead of storing an invalid value
        let mut ds = Dataset::new();
        let err = ds
            .try_insert_or_update(DicomElement::new_str(
                Tag::ACCESSION_NUMBER,
                Vr::Ae,
                "SEVENTEEN_CHARS_X",
            ))
            .unwrap_err();
        assert!(matches!(err, Error::Validation(_)), "{err}");
        assert!(!ds.contains(&Tag::ACCESSION_NUMBER), "nothing was stored");

        assert!(matches!(
            ds.insert(DicomElement::new_str(
                Tag::ACCESSION_NUMBER,
                Vr::Ae,
                "SEVENTEEN_CHARS_X"
            )),
            Err(Error::Validation(_))
        ));

        // with the switch off the same write is accepted, so a caller can keep
        // forwarding non-conformant source values on purpose
        let mut off = Dataset::new();
        off.set_validation(false);
        off.try_insert_or_update(DicomElement::new_str(
            Tag::ACCESSION_NUMBER,
            Vr::Ae,
            "SEVENTEEN_CHARS_X",
        ))
        .unwrap();
        assert!(off.contains(&Tag::ACCESSION_NUMBER));
    }

    #[test]
    fn try_insert_value_validates_and_leaves_the_dataset_unchanged() {
        // PixelSpacing is VM 2, so three values fail validation (M3)
        let mut ds = Dataset::new();
        let err = ds
            .try_insert_value(Tag::PIXEL_SPACING, vec![1.0f64, 2.0, 3.0])
            .unwrap_err();
        assert!(matches!(err, Error::Validation(_)), "{err}");
        assert!(
            ds.is_empty(),
            "a rejected write leaves the dataset unchanged"
        );

        ds.try_insert_value(Tag::PIXEL_SPACING, vec![0.5f64, 0.75])
            .unwrap();
        assert_eq!(ds.get_str(Tag::PIXEL_SPACING).unwrap(), "0.5\\0.75");

        // the switch turns enforcement off, like fo-dicom's NotValidated()
        let mut off = Dataset::new();
        off.set_validation(false);
        off.try_insert_value(Tag::PIXEL_SPACING, vec![1.0f64, 2.0, 3.0])
            .unwrap();
        assert!(off.contains(&Tag::PIXEL_SPACING));

        // the infallible helper stores the same invalid value (it warns instead
        // of reporting), which the dataset-level check still flags
        let mut lenient = Dataset::new();
        lenient.insert_value(Tag::PIXEL_SPACING, vec![1.0f64, 2.0, 3.0]);
        assert!(lenient.contains(&Tag::PIXEL_SPACING));
        assert!(
            lenient.validate().is_err(),
            "the stored value is still invalid"
        );
    }

    #[test]
    fn try_insert_value_with_vr_forces_the_vr_and_validates() {
        let mut ds = Dataset::new();
        let err = ds
            .try_insert_value_with_vr(Tag::ACCESSION_NUMBER, Vr::Ae, "SEVENTEEN_CHARS_X")
            .unwrap_err();
        assert!(matches!(err, Error::Validation(_)), "{err}");
        assert!(
            ds.is_empty(),
            "a rejected write leaves the dataset unchanged"
        );

        // the same text is valid as LO, which proves the forced VR is the one
        // validation saw
        ds.try_insert_value_with_vr(Tag::ACCESSION_NUMBER, Vr::Lo, "SEVENTEEN_CHARS_X")
            .unwrap();
        assert!(matches!(
            ds.item(&Tag::ACCESSION_NUMBER),
            Some(crate::model::item::DicomItem::Element(element)) if element.vr() == Vr::Lo
        ));

        let mut off = Dataset::new();
        off.set_validation(false);
        off.try_insert_value_with_vr(Tag::ACCESSION_NUMBER, Vr::Ae, "SEVENTEEN_CHARS_X")
            .unwrap();
        assert!(off.contains(&Tag::ACCESSION_NUMBER));

        let mut lenient = Dataset::new();
        lenient.insert_value_with_vr(Tag::ACCESSION_NUMBER, Vr::Ae, "SEVENTEEN_CHARS_X");
        assert!(lenient.contains(&Tag::ACCESSION_NUMBER));
        assert!(lenient.validate().is_err());
    }

    #[test]
    fn integer_values_outside_the_binary_vr_range_are_rejected() {
        // ROWS is US: 70000 used to wrap to 4464 and -1 to 65535.
        let mut ds = Dataset::new();
        assert!(ds.try_insert_value(Tag::ROWS, 70000u32).is_err());
        assert!(ds.try_insert_value(Tag::ROWS, -1i32).is_err());
        assert!(!ds.contains(&Tag::ROWS), "rejected writes leave no element");
        ds.try_insert_value(Tag::ROWS, 65535u32).unwrap();
        ds.try_insert_value(Tag::ROWS, 0u32).unwrap();

        let mut signed = Dataset::new();
        signed
            .try_insert_value_with_vr(Tag::ROWS, Vr::Ss, -32768i32)
            .unwrap();
        assert!(signed
            .try_insert_value_with_vr(Tag::ROWS, Vr::Ss, 32768i32)
            .is_err());
        assert!(signed
            .try_insert_value_with_vr(Tag::ROWS, Vr::Us, -1i32)
            .is_err());
    }

    #[test]
    #[should_panic(expected = "does not fit VR US")]
    fn insert_value_panics_when_the_integer_does_not_fit_its_vr() {
        let mut ds = Dataset::new();
        ds.insert_value(Tag::ROWS, 70000u32);
    }

    #[test]
    fn try_insert_str_validates_and_leaves_the_dataset_unchanged() {
        // AE is capped at 16 characters
        let mut ds = Dataset::new();
        let err = ds
            .try_insert_str(Tag::ACCESSION_NUMBER, Vr::Ae, "SEVENTEEN_CHARS_X")
            .unwrap_err();
        assert!(matches!(err, Error::Validation(_)), "{err}");
        assert!(
            ds.is_empty(),
            "a rejected write leaves the dataset unchanged"
        );

        ds.try_insert_str(Tag::ACCESSION_NUMBER, Vr::Ae, "ACC-1")
            .unwrap();
        assert_eq!(ds.get_str(Tag::ACCESSION_NUMBER).unwrap(), "ACC-1");

        let mut off = Dataset::new();
        off.set_validation(false);
        off.try_insert_str(Tag::ACCESSION_NUMBER, Vr::Ae, "SEVENTEEN_CHARS_X")
            .unwrap();
        assert!(off.contains(&Tag::ACCESSION_NUMBER));

        let mut lenient = Dataset::new();
        lenient.insert_str(Tag::ACCESSION_NUMBER, Vr::Ae, "SEVENTEEN_CHARS_X");
        assert!(lenient.contains(&Tag::ACCESSION_NUMBER));
        assert!(lenient.validate().is_err());
    }

    #[test]
    fn try_insert_empty_resolves_private_tags_and_reports_a_full_group() {
        // an empty value is VM-exempt, so the validated channel accepts it and
        // behaves like the infallible one
        let mut ds = Dataset::new();
        ds.try_insert_empty(Tag::ACCESSION_NUMBER, Vr::Ae).unwrap();
        assert!(ds.contains(&Tag::ACCESSION_NUMBER));
        let mut off = Dataset::new();
        off.set_validation(false);
        off.try_insert_empty(Tag::ACCESSION_NUMBER, Vr::Ae).unwrap();
        assert!(off.contains(&Tag::ACCESSION_NUMBER));

        // a dictionary-style private tag resolves through the same path; when
        // the creator group is full the fallible channel reports it instead of
        // dropping the value with a warning
        let mut full = Dataset::new();
        for i in 0..300u32 {
            full.insert_empty(
                Tag::private(
                    0x0029,
                    0x0001,
                    std::sync::Arc::new(crate::model::private_creator::PrivateCreator::new(
                        format!("C{i}"),
                    )),
                ),
                Vr::Lo,
            );
        }
        let acme = std::sync::Arc::new(crate::model::private_creator::PrivateCreator::new(
            String::from("ACME"),
        ));
        let before = full.len();
        let err = full
            .try_insert_empty(Tag::private(0x0029, 0x0002, acme.clone()), Vr::Lo)
            .unwrap_err();
        assert!(
            matches!(err, Error::Data(DataError::PrivateTagResolution { .. })),
            "{err}"
        );
        assert_eq!(full.len(), before, "a rejected write stores nothing");

        // the infallible counterpart drops it with a warning, never panicking
        full.insert_empty(Tag::private(0x0029, 0x0002, acme), Vr::Lo);
        assert_eq!(full.len(), before, "the lenient channel drops it too");
    }

    #[test]
    fn wrong_type_is_error_and_none() {
        let mut ds = Dataset::new();
        ds.insert_str(PATIENT_ID, Vr::Lo, "abc");
        assert!(ds.get::<u32>(PATIENT_ID).is_err());
        assert_eq!(ds.try_get::<u32>(PATIENT_ID), None);
        assert_eq!(ds.get_or(PATIENT_ID, 42_u32), 42);
    }

    #[test]
    fn insert_dispatch_matrix() {
        let mut ds = Dataset::new();
        ds.insert_value(PATIENT_NAME, "Doe^John");
        ds.insert_value(
            Tag::STUDY_INSTANCE_UID,
            crate::model::uid::Uid::new("1.2.3"),
        );
        ds.insert_value(ROWS, 512_i32);
        ds.insert_value(Tag::SLICE_THICKNESS, 2.5_f64); // slice thickness DS
        ds.insert_value(Tag::PIXEL_DATA, vec![1u8, 2, 3]);

        let name = ds.get_element(PATIENT_NAME).unwrap();
        assert_eq!(name.vr(), Vr::Pn, "dictionary VR for (0010,0010)");
        let uid_el = ds.get_element(Tag::STUDY_INSTANCE_UID).unwrap();
        assert_eq!(uid_el.vr(), Vr::Ui);
        let rows_el = ds.get_element(ROWS).unwrap();
        assert_eq!(
            rows_el.vr(),
            Vr::Us,
            "dictionary VR for (0028,0010) must win over the IS value hint"
        );
        let thick = ds.get_element(Tag::SLICE_THICKNESS).unwrap();
        assert_eq!(thick.vr(), Vr::Ds);
        let th: f64 = ds.get(Tag::SLICE_THICKNESS).unwrap();
        assert_eq!(th, 2.5);
        let pixels: SharedBuffer = ds.get(Tag::PIXEL_DATA).unwrap();
        assert_eq!(&*pixels.data().unwrap(), &[1, 2, 3]);
    }

    #[test]
    fn insert_value_with_vr_forces_the_vr() {
        let mut ds = Dataset::new();
        // PATIENT_NAME is PN in the dictionary; the explicit LO must win.
        ds.insert_value_with_vr(PATIENT_NAME, Vr::Lo, "Doe^John");
        assert_eq!(ds.get_element(PATIENT_NAME).unwrap().vr(), Vr::Lo);
        assert_eq!(ds.get_str(PATIENT_NAME).unwrap(), "Doe^John");
    }

    /// A float written with an explicit integer VR is converted to that integer,
    /// not stored as text under it (which is unencodable and used to trip a
    /// `debug_assert` in `new_str`).
    #[test]
    fn a_float_written_with_an_integer_vr_is_converted() {
        let mut ds = Dataset::new();
        ds.insert_value_with_vr(Tag::ROWS, Vr::Us, 512.9f64);
        let element = ds.get_element(Tag::ROWS).unwrap();
        assert_eq!(element.vr(), Vr::Us);
        assert_eq!(ds.get::<u16>(Tag::ROWS).unwrap(), 512);
    }

    /// The dictionary VR must win over a numeric value hint. Writing a `u16` to
    /// ROWS used to yield IS (a string VR), producing non-conformant bytes that
    /// only round-tripped because the reader shared the same mistake.
    #[test]
    fn dictionary_vr_beats_the_numeric_value_hint() {
        let mut ds = Dataset::new();
        // a saveable file needs the instance's own SOP class (review #8)
        ds.insert_str(Tag::SOP_CLASS_UID, Vr::Ui, "1.2.840.10008.5.1.4.1.1.2");
        ds.insert_str(Tag::SOP_INSTANCE_UID, Vr::Ui, "1.2.3.4.5.6.7");
        ds.insert_value(ROWS, 512u16);
        ds.insert_value(COLUMNS, 256u16);
        ds.insert_value(Tag::NUMBER_OF_FRAMES, 3u16);
        ds.insert_value(Tag::RESCALE_INTERCEPT, 1.5f64);

        assert_eq!(ds.get_element(ROWS).unwrap().vr(), Vr::Us, "ROWS is US");
        assert_eq!(
            ds.get_element(COLUMNS).unwrap().vr(),
            Vr::Us,
            "COLUMNS is US"
        );
        assert_eq!(
            ds.get_element(Tag::NUMBER_OF_FRAMES).unwrap().vr(),
            Vr::Is,
            "NumberOfFrames is IS, so IS stays IS"
        );
        assert_eq!(
            ds.get_element(Tag::RESCALE_INTERCEPT).unwrap().vr(),
            Vr::Ds,
            "RescaleIntercept is DS"
        );

        // Values survive the VR switch in both directions.
        assert_eq!(ds.get::<u16>(ROWS).unwrap(), 512);
        assert_eq!(ds.get::<u32>(COLUMNS).unwrap(), 256, "widening read of US");
        assert_eq!(ds.get::<f64>(Tag::RESCALE_INTERCEPT).unwrap(), 1.5);

        // And the wire bytes carry US, not IS.
        let file = crate::io::file::DicomFile::from_dataset(ds);
        let bytes = file
            .to_bytes(&crate::io::writer::WriteOptions::default())
            .unwrap();
        let pos = bytes
            .windows(4)
            .position(|w| w == [0x28, 0x00, 0x10, 0x00])
            .expect("ROWS element present");
        assert_eq!(&bytes[pos + 4..pos + 6], b"US", "encoded VR is US");
    }

    #[test]
    fn an_integer_value_written_to_a_ds_attribute_takes_ds() {
        // Window Center is DS: an integer value must be stored as DS text, not
        // as IS (a different VR in the same attribute).
        let mut ds = Dataset::new();
        ds.insert_value(Tag::WINDOW_CENTER, 40i32);
        assert_eq!(ds.get_element(Tag::WINDOW_CENTER).unwrap().vr(), Vr::Ds);
        assert_eq!(ds.get::<f64>(Tag::WINDOW_CENTER).unwrap(), 40.0);
    }

    /// A hint that cannot be re-encoded must be preserved. An explicit VR on a
    /// binary-only tag (e.g. UN for a private tag) is the caller's decision and
    /// must not be silently rewritten.
    #[test]
    fn an_explicit_vr_on_a_binary_tag_is_preserved() {
        let mut ds = Dataset::new();
        ds.insert_or_update(DicomElement::new_bytes(
            Tag::PIXEL_DATA,
            Vr::Ob,
            std::sync::Arc::new(crate::model::buffer::MemoryBuffer::from(vec![1u8, 2, 3])),
        ));
        assert_eq!(ds.get_element(Tag::PIXEL_DATA).unwrap().vr(), Vr::Ob);
    }

    /// An unknown (private/unregistered) tag has no dictionary entry, so the
    /// value's own preference wins; with no preference it falls back to UN.
    #[test]
    fn unknown_tags_keep_the_value_preference() {
        let mut ds = Dataset::new();
        let private = Tag::new(0x0009, 0x1001);
        ds.insert_value(private.clone(), 7u16);
        assert_eq!(
            ds.get_element(&private).unwrap().vr(),
            Vr::Is,
            "no dictionary entry → the integer hint (IS) is kept"
        );
    }

    /// Every numeric VR may be written with the IS hint and read back.
    #[test]
    fn numeric_hint_covers_every_numeric_vr() {
        let mut ds = Dataset::new();
        ds.insert_value(Tag::ROWS, 7u16); // US
        ds.insert_value(Tag::NUMBER_OF_FRAMES, 3u16); // IS
        ds.insert_value(Tag::SMALLEST_IMAGE_PIXEL_VALUE, -5i32); // SS-capable dictionary VR
        ds.insert_value(Tag::RESCALE_INTERCEPT, -1.25f64); // DS

        assert_eq!(ds.get_element(ROWS).unwrap().vr(), Vr::Us);
        assert_eq!(ds.get_element(Tag::NUMBER_OF_FRAMES).unwrap().vr(), Vr::Is);
        assert_eq!(ds.get_element(Tag::RESCALE_INTERCEPT).unwrap().vr(), Vr::Ds);

        // The SS case keeps its sign through the IS hint.
        let smallest = ds
            .get_element(Tag::SMALLEST_IMAGE_PIXEL_VALUE)
            .unwrap()
            .vr();
        assert!(
            matches!(smallest, Vr::Ss | Vr::Us | Vr::Is),
            "got {smallest:?}"
        );
        assert_eq!(ds.get::<i32>(Tag::SMALLEST_IMAGE_PIXEL_VALUE).unwrap(), -5);
    }

    /// The encoded bytes must carry the dictionary VR, and re-parsing must
    /// recover it. This is the end-to-end guard against writing ROWS as IS.
    #[test]
    fn numeric_vr_survives_a_byte_round_trip() {
        use crate::io::writer::{DicomWriter, WriteOptions};
        let syntax = super::super::transfer_syntax::syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone();
        let mut ds = Dataset::new();
        ds.set_transfer_syntax(syntax.clone());
        ds.insert_value(Tag::ROWS, 512u16);
        ds.insert_value(Tag::COLUMNS, 256u16);

        let mut out = Vec::new();
        DicomWriter::new(WriteOptions::default())
            .write_dataset(&ds, &syntax, &mut out)
            .unwrap();

        // Raw bytes carry "US", not "IS".
        let pos = out
            .windows(4)
            .position(|w| w == [0x28, 0x00, 0x10, 0x00])
            .expect("ROWS element present");
        assert_eq!(&out[pos + 4..pos + 6], b"US", "encoded VR is US");

        // And the decoder reads it back as US with the right value.
        let reparsed = crate::io::dataset_builder::parse_dataset_bytes(&out, &syntax).unwrap();
        assert_eq!(reparsed.get_element(ROWS).unwrap().vr(), Vr::Us);
        assert_eq!(reparsed.get::<u16>(ROWS).unwrap(), 512);
        assert_eq!(reparsed.get::<u16>(COLUMNS).unwrap(), 256);
    }

    #[test]
    fn insert_add_vs_update() {
        let mut ds = Dataset::new();
        ds.insert_str(PATIENT_ID, Vr::Lo, "A");
        assert!(
            ds.insert_new(PATIENT_ID, "B").is_err(),
            "Add duplicates error"
        );
        ds.insert_str(PATIENT_ID, Vr::Lo, "B");
        assert_eq!(ds.get_str(PATIENT_ID).unwrap(), "B", "update replaces");
        assert_eq!(ds.value_count(PATIENT_ID).unwrap(), 1);
    }

    #[test]
    fn sequences_nested_and_counts() {
        let mut ds = Dataset::new();
        {
            let seq = ds.insert_sequence(Tag::REFERENCED_IMAGE_SEQUENCE);
            let mut item = Dataset::new();
            item.insert_str(Tag::REFERENCED_SOP_CLASS_UID, Vr::Ui, "1.2.3");
            seq.push(item);
            seq.push(Dataset::new());
        }
        let seq = ds.get_sequence(Tag::REFERENCED_IMAGE_SEQUENCE).unwrap();
        assert_eq!(seq.len(), 2);
        assert_eq!(ds.value_count(Tag::REFERENCED_IMAGE_SEQUENCE).unwrap(), 2);
        assert_eq!(
            seq.items()[0]
                .get_str(Tag::REFERENCED_SOP_CLASS_UID)
                .unwrap(),
            "1.2.3",
            "nested dataset reads"
        );
        assert!(
            ds.get::<String>(Tag::REFERENCED_IMAGE_SEQUENCE).is_err(),
            "SQ is not an element"
        );
        // cascade: setting the outer syntax reaches nested items
        ds.set_transfer_syntax(syntaxes::IMPLICIT_VR_LITTLE_ENDIAN.clone());
        let nested_ts = ds
            .get_sequence(Tag::REFERENCED_IMAGE_SEQUENCE)
            .unwrap()
            .items()[0]
            .transfer_syntax();
        assert_eq!(nested_ts.uid(), "1.2.840.10008.1.2");
    }

    #[test]
    fn private_tag_resolution_and_creation() {
        let mut ds = Dataset::new();
        let creator = Arc::new(crate::model::private_creator::PrivateCreator::new(
            "ACME 1.2",
        ));
        let dict_style = Tag::private(0x0029, 0x0001, creator.clone());

        let resolved = ds
            .get_private_tag(dict_style.clone(), true)
            .expect("block allocated");
        assert_eq!(resolved.group(), 0x0029);
        assert_eq!(resolved.element() & 0xFF, 0x01);
        assert_eq!(resolved.element() >> 8, 0x10, "first free block");

        // creator element materialized at (0029,0010)
        assert_eq!(ds.get_str(Tag::new(0x0029, 0x0010)).unwrap(), "ACME 1.2");

        // resolution now finds the same block
        let again = ds.get_private_tag(dict_style.clone(), false).unwrap();
        assert_eq!(again, resolved);

        // store a value at the block tag and read it back through the
        // dictionary-style tag
        ds.insert_str(resolved.clone(), Vr::Lo, "widget");
        assert_eq!(
            ds.get_str(dict_style).unwrap(),
            "widget",
            "block-relative reads"
        );

        // non-private and block tags pass through unchanged
        assert_eq!(
            ds.get_private_tag(Tag::PATIENT_NAME, false),
            Some(Tag::PATIENT_NAME)
        );
    }

    #[test]
    fn insert_or_update_resolves_and_retags_new_private_creator() {
        let mut ds = Dataset::new();
        let creator = Arc::new(crate::model::private_creator::PrivateCreator::new(
            "ACME 1.2",
        ));
        let dict_style = Tag::private(0x0029, 0x0001, creator.clone());

        ds.insert_or_update(DicomElement::new_str(dict_style.clone(), Vr::Lo, "widget"));

        let resolved = ds
            .get_private_tag(dict_style.clone(), false)
            .expect("creator block allocated");
        assert_eq!(resolved.element(), 0x1001);
        assert_eq!(ds.get_str(dict_style).unwrap(), "widget");
        assert!(ds.items().any(|item| item.tag() == &resolved));
        assert!(ds.items().all(|item| item.tag().element() != 0x0001));

        let sequence_tag = Tag::private(0x0029, 0x0002, creator.clone());
        ds.insert_or_update(DicomItem::Sequence(DicomSequence::new(
            sequence_tag.clone(),
        )));
        assert_eq!(
            ds.get_sequence(sequence_tag).unwrap().tag().element(),
            0x1002
        );

        let fragments_tag = Tag::private(0x0029, 0x0003, creator);
        ds.insert_or_update(DicomItem::Fragments(DicomFragmentSequence::new(
            fragments_tag.clone(),
            Vr::Ob,
        )));
        assert_eq!(ds.item(&fragments_tag).unwrap().tag().element(), 0x1003);
    }

    #[test]
    fn a_creator_less_and_a_creator_bound_key_are_one_wire_tag() {
        use crate::model::private_creator::PrivateCreator;
        let creator = Arc::new(PrivateCreator::new("ACME"));
        let bound = Tag::private(0x0029, 0x1001, creator.clone());
        let bare = Tag::new(0x0029, 0x1001);

        // strict insert: the creator-less twin already occupies the wire tag
        let mut ds = Dataset::new();
        ds.insert(DicomElement::new_str(bare.clone(), Vr::Lo, "bare"))
            .unwrap();
        assert!(matches!(
            ds.insert(DicomElement::new_str(bound.clone(), Vr::Lo, "bound")),
            Err(Error::Data(DataError::TagAlreadyExists { .. }))
        ));

        // or_update: last wins, and the twin is replaced rather than kept
        ds.insert_or_update(DicomElement::new_str(bound.clone(), Vr::Lo, "bound"));
        assert_eq!(ds.len(), 1, "one wire tag, one stored item");
        assert_eq!(ds.get_str(bound.clone()).unwrap(), "bound");
        assert!(ds
            .items()
            .all(|item| item.tag().private_creator().is_some()));

        // the symmetric direction: a creator-bound twin exists, a creator-less
        // insert replaces (or strictly conflicts with) it
        let mut ds = Dataset::new();
        ds.insert(DicomElement::new_str(bound, Vr::Lo, "bound"))
            .unwrap();
        assert!(matches!(
            ds.insert(DicomElement::new_str(bare.clone(), Vr::Lo, "bare")),
            Err(Error::Data(DataError::TagAlreadyExists { .. }))
        ));
        ds.insert_or_update(DicomElement::new_str(bare.clone(), Vr::Lo, "bare"));
        assert_eq!(ds.len(), 1);
        assert!(ds
            .items()
            .all(|item| item.tag().private_creator().is_none()));

        // distinct creators still coexist (the writer rejects them later, which
        // is the documented duplicate check, not a silent overwrite)
        let mut distinct = Dataset::new();
        for name in ["ACME", "BETA"] {
            distinct.insert_or_update(DicomElement::new_str(
                Tag::private(0x0029, 0x1001, Arc::new(PrivateCreator::new(name))),
                Vr::Lo,
                name,
            ));
        }
        assert_eq!(distinct.len(), 2);
    }

    #[test]
    fn sequence_and_fragment_inserts_replace_a_wire_twin() {
        use crate::model::private_creator::PrivateCreator;
        let creator = Arc::new(PrivateCreator::new("ACME"));
        let bound = Tag::private(0x0029, 0x1001, creator);
        let bare = Tag::new(0x0029, 0x1001);

        let mut ds = Dataset::new();
        ds.insert_sequence(bound.clone());
        ds.insert_sequence(bare.clone());
        assert_eq!(ds.len(), 1, "the bare sequence replaced its bound twin");
        assert!(ds.item(&bare).is_some());

        let mut ds = Dataset::new();
        ds.insert_sequence(bound.clone());
        ds.insert_fragments(Tag::new(0x0029, 0x1001), Vr::Ob);
        assert_eq!(ds.len(), 1, "fragments replace a bound sequence twin");

        let mut ds = Dataset::new();
        ds.insert_sequence(bound);
        ds.insert_fragments(
            Tag::private(0x0029, 0x1001, Arc::new(PrivateCreator::new("ACME"))),
            Vr::Ob,
        );
        assert_eq!(ds.len(), 1, "bound fragments replace a bound sequence");
    }

    #[test]
    fn insert_sequence_and_fragments_resolve_private_creator_tags() {
        // `insert_sequence`/`insert_fragments` used to insert under the
        // resolved block tag and then look up the unresolved dictionary-style
        // tag, panicking with "just inserted" on valid input.
        let mut ds = Dataset::new();
        let creator = Arc::new(crate::model::private_creator::PrivateCreator::new(
            "ACME 1.2",
        ));
        let sequence_tag = Tag::private(0x0029, 0x0002, creator.clone());
        {
            let seq = ds.insert_sequence(sequence_tag.clone());
            seq.push(Dataset::new());
        }
        assert_eq!(ds.get_sequence(sequence_tag).unwrap().len(), 1);
        assert_eq!(
            ds.get_sequence(Tag::private(0x0029, 0x1002, creator.clone()))
                .unwrap()
                .len(),
            1
        );

        let fragments_tag = Tag::private(0x0029, 0x0003, creator);
        {
            let fragments = ds.insert_fragments(fragments_tag.clone(), Vr::Ob);
            fragments.push_fragment(Arc::new(MemoryBuffer::from(vec![1u8, 2])));
        }
        let fragments = match ds.item(&fragments_tag).expect("fragments present") {
            DicomItem::Fragments(f) => f,
            other => panic!("expected fragments, got {other:?}"),
        };
        assert_eq!(fragments.fragments()[0].size(), 2);
        assert_eq!(ds.len(), 3, "both creator slots plus the fragment sequence");
    }

    #[test]
    #[should_panic(expected = "no free block")]
    fn insert_sequence_panics_when_the_private_group_is_full() {
        let mut ds = Dataset::new();
        for i in 0..240u32 {
            let creator = Arc::new(crate::model::private_creator::PrivateCreator::new(format!(
                "C{i}"
            )));
            assert!(ds
                .get_private_tag(Tag::private(0x002B, 0x0001, creator), true)
                .is_some());
        }
        let overflow = Tag::private(
            0x002B,
            0x0001,
            Arc::new(crate::model::private_creator::PrivateCreator::new(
                "overflow",
            )),
        );
        let _ = ds.insert_sequence(overflow);
    }

    #[test]
    fn try_insert_sequence_reports_a_full_private_group() {
        // The fallible twins exist so data-driven insertion never aborts the
        // process on a peer-supplied tag.
        let mut ds = Dataset::new();
        for i in 0..240u32 {
            let creator = Arc::new(crate::model::private_creator::PrivateCreator::new(format!(
                "C{i}"
            )));
            assert!(ds
                .get_private_tag(Tag::private(0x002B, 0x0001, creator), true)
                .is_some());
        }
        let overflow = Tag::private(
            0x002B,
            0x0001,
            Arc::new(crate::model::private_creator::PrivateCreator::new(
                "overflow",
            )),
        );
        assert!(ds.try_insert_sequence(overflow.clone()).is_err());
        assert!(ds.try_insert_fragments(overflow, Vr::Ob).is_err());

        // and they still work on the happy path
        let mut ds = Dataset::new();
        let tag = Tag::private(
            0x002B,
            0x0001,
            Arc::new(crate::model::private_creator::PrivateCreator::new("PROBE")),
        );
        assert!(ds.try_insert_sequence(tag).is_ok());
        assert!(ds.try_insert_fragments(Tag::PIXEL_DATA, Vr::Ob).is_ok());
    }

    #[test]
    fn private_group_exhaustion() {
        let mut ds = Dataset::new();
        let mk = |name: &str| {
            Tag::private(
                0x002B,
                0x0001,
                Arc::new(crate::model::private_creator::PrivateCreator::new(name)),
            )
        };
        // fill all 240 blocks (0x10..=0xFF)
        for i in 0..240u32 {
            let tag = mk(&format!("C{i}"));
            let got = ds.get_private_tag(tag, true).expect("block available");
            assert!(got.element() >= 0x1000);
        }
        let overflow = mk("one more");
        assert_eq!(ds.get_private_tag(overflow, true), None, "group exhausted");
    }

    #[test]
    fn try_insert_or_update_errors_when_the_private_group_is_full() {
        let mut ds = Dataset::new();
        for i in 0..240u32 {
            let creator = Arc::new(crate::model::private_creator::PrivateCreator::new(format!(
                "C{i}"
            )));
            assert!(ds
                .get_private_tag(Tag::private(0x002B, 0x0001, creator), true)
                .is_some());
        }
        let tag = Tag::private(
            0x002B,
            0x0001,
            Arc::new(crate::model::private_creator::PrivateCreator::new(
                "overflow",
            )),
        );
        let item = DicomItem::Element(DicomElement::new_str(tag, Vr::Lo, "x"));
        assert_eq!(ds.len(), 240, "creator slots only");
        assert!(
            ds.try_insert_or_update(item).is_err(),
            "a full group surfaces an error, not a silent drop"
        );
    }

    #[test]
    fn distinct_private_blocks_do_not_overwrite_each_other() {
        // Two elements of the same creator in different private blocks must stay
        // distinct; masking the element low byte used to make them collide.
        let mut ds = Dataset::new();
        let creator = Arc::new(crate::model::private_creator::PrivateCreator::new("ACME"));
        let a = Tag::private(0x0029, 0x1101, creator.clone());
        let b = Tag::private(0x0029, 0x1201, creator);
        ds.insert_value(a.clone(), 1u16);
        ds.insert_value(b.clone(), 2u16);
        assert_eq!(ds.try_get::<u16>(a), Some(1));
        assert_eq!(ds.try_get::<u16>(b), Some(2));
        assert_eq!(ds.len(), 2);
    }

    #[test]
    fn copy_clone_and_retain() {
        let mut ds = Dataset::new();
        ds.insert_str(PATIENT_ID, Vr::Lo, "X");
        ds.insert_str(PATIENT_NAME, Vr::Pn, "Doe^John");

        let mut dest = Dataset::new();
        ds.copy_to(&mut dest);
        assert_eq!(dest.len(), 2);
        assert_eq!(dest.get_str(PATIENT_ID).unwrap(), "X");

        let mut cloned = ds.clone();
        cloned.insert_str(ROWS, Vr::Is, "1");
        assert_eq!(ds.len(), 2, "deep clone does not affect the source");

        ds.retain(|item| item.tag() != &PATIENT_NAME);
        assert_eq!(ds.len(), 1);
        ds.clear();
        assert!(ds.is_empty());
    }

    #[test]
    fn copy_to_masked_and_copy_tags_filter_the_source() {
        let mut ds = Dataset::new();
        ds.insert_str(PATIENT_ID, Vr::Lo, "X");
        ds.insert_str(PATIENT_NAME, Vr::Pn, "Doe^John");
        ds.insert_str(Tag::new(0x0008, 0x0060), Vr::Cs, "CT");

        let mut masked = Dataset::new();
        ds.copy_to_masked(&mut masked, &MaskedTag::parse("(0010,xxxx)").unwrap());
        assert!(masked.item(&PATIENT_ID).is_some());
        assert!(masked.item(&PATIENT_NAME).is_some());
        assert!(
            masked.item(&Tag::new(0x0008, 0x0060)).is_none(),
            "other groups are skipped"
        );

        let mut named = Dataset::new();
        ds.copy_tags(
            &mut named,
            &[Tag::new(0x0008, 0x0060), Tag::new(0x9999, 0x9999)],
        );
        assert_eq!(named.len(), 1, "missing tags are skipped");
        assert_eq!(named.get_str(Tag::new(0x0008, 0x0060)).unwrap(), "CT");
    }

    #[test]
    fn walker_traverses_in_tag_order() {
        let mut ds = Dataset::new();
        ds.insert_str(Tag::PATIENT_NAME, Vr::Pn, "Doe^John");
        ds.insert_str(Tag::ACCESSION_NUMBER, Vr::Sh, "ACC1");
        {
            let seq = ds.insert_sequence(Tag::REFERENCED_IMAGE_SEQUENCE);
            let mut item = Dataset::new();
            item.insert_str(Tag::REFERENCED_SOP_CLASS_UID, Vr::Ui, "1.2.3");
            seq.push(item);
        }
        ds.insert_value(Tag::PIXEL_DATA, vec![1u8, 2]);
        ds.insert_fragments(Tag::FLOAT_PIXEL_DATA, Vr::Ob)
            .push_fragment(Arc::new(MemoryBuffer::from(vec![9, 9])));

        #[derive(Default)]
        struct Recorder {
            log: Vec<String>,
        }
        impl DatasetWalker for Recorder {
            fn on_element(&mut self, e: &DicomElement) {
                self.log.push(format!("el {}", e.tag()));
            }
            fn on_sequence_begin(&mut self, s: &DicomSequence) {
                self.log.push(format!("seq+ {}", s.tag()));
            }
            fn on_sequence_item_begin(&mut self, _item: &Dataset) {
                self.log.push("item+".into());
            }
            fn on_sequence_item_end(&mut self, _item: &Dataset) {
                self.log.push("item-".into());
            }
            fn on_sequence_end(&mut self, s: &DicomSequence) {
                self.log.push(format!("seq- {}", s.tag()));
            }
            fn on_fragments_begin(&mut self, f: &DicomFragmentSequence) {
                self.log.push(format!("frag+ {}", f.tag()));
            }
            fn on_fragment(&mut self, _f: &DicomFragmentSequence, b: &SharedBuffer) {
                self.log.push(format!("frag {} bytes", b.size()));
            }
            fn on_fragments_end(&mut self, f: &DicomFragmentSequence) {
                self.log.push(format!("frag- {}", f.tag()));
            }
        }

        let mut w = Recorder::default();
        ds.walk(&mut w);
        assert_eq!(
            w.log,
            vec![
                "el (0008,0050)",
                "seq+ (0008,1140)",
                "item+",
                "el (0008,1150)",
                "item-",
                "seq- (0008,1140)",
                "el (0010,0010)",
                "frag+ (7FE0,0008)",
                "frag 2 bytes",
                "frag- (7FE0,0008)",
                "el (7FE0,0010)",
            ],
            "depth-first, tag-ascending traversal"
        );

        // A plain closure is enough when only elements are needed.
        let mut tags = Vec::new();
        ds.walk(&mut |element: &DicomElement| tags.push(element.tag().clone()));
        assert!(tags.contains(&Tag::PATIENT_NAME) && tags.contains(&Tag::PIXEL_DATA));
    }

    #[test]
    fn empty_insert_and_raw_reads() {
        let mut ds = Dataset::new();
        ds.insert_empty(Tag::PATIENT_WEIGHT, Vr::Ds);
        assert_eq!(ds.value_count(Tag::PATIENT_WEIGHT).unwrap(), 0);
        assert_eq!(ds.try_get_str(Tag::PATIENT_WEIGHT).unwrap(), "");

        let mut src = Dataset::new();
        src.insert_value(Tag::NUMBER_OF_FRAMES, vec![9u8]);
        let buf: SharedBuffer = src.get(Tag::NUMBER_OF_FRAMES).unwrap();
        assert_eq!(buf.size(), 1);
    }
}

// -- derived operations (DS-06, DS-07, DS-08) -------------------------------

impl PartialEq for Dataset {
    /// Deep content equality: same item count and every tag's item equal
    /// (recursive through sequences). Transfer syntax and validation flags
    /// are not part of content.
    fn eq(&self, other: &Self) -> bool {
        self.items.len() == other.items.len()
            && self
                .items
                .iter()
                .zip(other.items.iter())
                .all(|((ta, ia), (tb, ib))| ta == tb && ia == ib)
    }
}

impl Eq for Dataset {}

impl Dataset {
    /// Content comparison matching fo-dicom `DicomDatasetComparer`.
    ///
    /// Same as [`PartialEq`] for tags, VRs and values (recursing through
    /// sequences), except that an element backed by an unresolved bulk-data
    /// URI is compared by tag alone: its bytes have not been fetched, so
    /// comparing them would be meaningless (fo-dicom `DicomValueComparer`
    /// skips a `BulkDataUriByteBuffer` that is not in memory).
    pub fn content_equals(&self, other: &Self) -> bool {
        self.items.len() == other.items.len()
            && self.items.iter().all(|(tag, item)| {
                other
                    .items
                    .get(tag)
                    .is_some_and(|other_item| items_content_equal(item, other_item))
            })
    }
}

fn items_content_equal(a: &DicomItem, b: &DicomItem) -> bool {
    match (a, b) {
        (DicomItem::Element(x), DicomItem::Element(y)) => {
            if x.tag() != y.tag() || x.vr() != y.vr() {
                return false;
            }
            if skips_unresolved_bulk(x) || skips_unresolved_bulk(y) {
                return true;
            }
            // String VRs compare by decoded text, so a text- and a byte-backed
            // value with the same content are equal (CM-A-06).
            crate::model::element::values_equal(x.vr(), x.value(), y.value())
        }
        (DicomItem::Sequence(x), DicomItem::Sequence(y)) => {
            x.tag() == y.tag()
                && x.items().len() == y.items().len()
                && x.items()
                    .iter()
                    .zip(y.items())
                    .all(|(d1, d2)| d1.content_equals(d2))
        }
        (DicomItem::Fragments(x), DicomItem::Fragments(y)) => x == y,
        _ => false,
    }
}

fn skips_unresolved_bulk(element: &DicomElement) -> bool {
    element
        .value()
        .as_buffer()
        .is_some_and(|buffer| buffer.bulk_uri().is_some() && !buffer.is_memory())
}

/// Shared functional groups sequence (5200,9229).
pub const SHARED_FUNCTIONAL_GROUPS: Tag = Tag::SHARED_FUNCTIONAL_GROUPS_SEQUENCE;
/// Per-frame functional groups sequence (5200,9230).
pub const PER_FRAME_FUNCTIONAL_GROUPS: Tag = Tag::PER_FRAME_FUNCTIONAL_GROUPS_SEQUENCE;
/// Timezone offset from UTC (0008,0201), `±hhmm`.
pub const TIMEZONE_OFFSET_FROM_UTC: Tag = Tag::TIMEZONE_OFFSET_FROM_UTC;

impl Dataset {
    /// Flattens enhanced-multiframe functional groups for one frame into a
    /// transient dataset (DS-06): SharedFunctionalGroups items first, then
    /// the PerFrameFunctionalGroups item for `frame`. Empty sequences are
    /// skipped; other items copy whole with insert_or_update semantics.
    pub fn functional_groups(&self, frame: u32) -> Result<Dataset, Error> {
        let mut out = Dataset::with_transfer_syntax(self.transfer_syntax.clone());
        // a derived view, not a user-built dataset: copied functional groups can
        // be as lenient as the parsed file they came from (M3; fo-dicom builds
        // this transient dataset with ValidateItems = false)
        out.set_validation(false);
        fn push_source(out: &mut Dataset, source: &Dataset) {
            for item in source.items() {
                if let DicomItem::Sequence(seq) = item {
                    if seq.is_empty() {
                        continue; // skip empty functional group macros
                    }
                }
                out.insert_or_update(item.clone());
            }
        }
        if let Some(shared) = self.try_get_sequence(SHARED_FUNCTIONAL_GROUPS) {
            if let Some(first) = shared.items().first() {
                push_source(&mut out, first);
            }
        }
        if let Some(per_frame) = self.try_get_sequence(PER_FRAME_FUNCTIONAL_GROUPS) {
            let item = per_frame.items().get(frame as usize).ok_or_else(|| {
                Error::Data(DataError::IndexOutOfRange {
                    tag: TagRef(
                        PER_FRAME_FUNCTIONAL_GROUPS.group(),
                        PER_FRAME_FUNCTIONAL_GROUPS.element(),
                    ),
                    index: frame as usize,
                    count: per_frame.len(),
                })
            })?;
            push_source(&mut out, item);
        }
        Ok(out)
    }

    /// Composes a naive date-time from separate DA and TM elements (DS-08);
    /// a missing time defaults to midnight.
    pub fn get_datetime(
        &self,
        date_tag: impl AsRef<Tag>,
        time_tag: impl AsRef<Tag>,
    ) -> Result<chrono::NaiveDateTime, Error> {
        let date: chrono::NaiveDate = self.get(date_tag)?;
        // A missing *or present-but-empty* time defaults to midnight; only a
        // present, non-empty but malformed TM is a data problem that must
        // surface rather than silently become midnight (CM-09, CM-A-04).
        let time: chrono::NaiveTime = match self.get_element(time_tag.as_ref()) {
            Ok(element) if element.is_empty() => chrono::NaiveTime::MIN,
            _ => match self.get::<chrono::NaiveTime>(time_tag.as_ref()) {
                Ok(t) => t,
                Err(Error::Data(DataError::TagNotFound { .. })) => chrono::NaiveTime::MIN,
                Err(error) => return Err(error),
            },
        };
        Ok(chrono::NaiveDateTime::new(date, time))
    }

    /// `Option` tier of [`Self::get_datetime`]: any failure → `None`.
    pub fn try_get_datetime(
        &self,
        date_tag: impl AsRef<Tag>,
        time_tag: impl AsRef<Tag>,
    ) -> Option<chrono::NaiveDateTime> {
        self.get_datetime(date_tag, time_tag).ok()
    }

    /// Composes a timezone-aware date-time, reading
    /// TimezoneOffsetFromUTC (0008,0201, `±hhmm`) from this dataset. Without an
    /// offset the value is placed in the machine's local timezone, matching
    /// fo-dicom `GetDateTimeOffset` (M5).
    pub fn get_datetime_with_offset(
        &self,
        date_tag: impl AsRef<Tag>,
        time_tag: impl AsRef<Tag>,
    ) -> Result<chrono::DateTime<chrono::FixedOffset>, Error> {
        self.get_datetime_with_offset_in(None, date_tag, time_tag)
    }

    /// Like [`Self::get_datetime_with_offset`], but reads (0008,0201) from
    /// `top_level` when this dataset is a sequence item: enhanced-multiframe
    /// functional groups carry the date/time while the offset lives on the
    /// top-level dataset (M5; fo-dicom's `topLevelDataset` argument).
    pub fn get_datetime_with_offset_in(
        &self,
        top_level: Option<&Dataset>,
        date_tag: impl AsRef<Tag>,
        time_tag: impl AsRef<Tag>,
    ) -> Result<chrono::DateTime<chrono::FixedOffset>, Error> {
        let naive = self.get_datetime(date_tag, time_tag)?;
        use chrono::{Offset as _, TimeZone};
        let offset = match top_level
            .unwrap_or(self)
            .try_get_str(TIMEZONE_OFFSET_FROM_UTC)
        {
            // A blank offset string means "not present" (CM-A-04), so fall
            // through to the local-time branch instead of rejecting it.
            Some(tz) if !tz.trim().is_empty() => {
                let t = tz.trim();
                let invalid = || {
                    Error::Data(DataError::Other {
                        message: format!("invalid TimezoneOffsetFromUTC \"{tz}\""),
                    })
                };
                let bytes = t.as_bytes();
                if t.len() != 5
                    || !matches!(bytes[0], b'+' | b'-')
                    || !bytes[1..].iter().all(u8::is_ascii_digit)
                {
                    return Err(invalid());
                }
                let sign = if bytes[0] == b'-' { -1 } else { 1 };
                let h: i32 = t[1..3].parse().map_err(|_| invalid())?;
                let m: i32 = t[3..5].parse().map_err(|_| invalid())?;
                if h > if sign > 0 { 14 } else { 12 }
                    || m > 59
                    || ((sign > 0 && h == 14) || (sign < 0 && h == 12)) && m != 0
                {
                    return Err(invalid());
                }
                let secs = sign * (h * 3600 + m * 60);
                chrono::FixedOffset::east_opt(secs).ok_or_else(invalid)?
            }
            // fo-dicom treats a missing offset as local time, not UTC. An
            // ambiguous wall time (DST fall-back) resolves to its first
            // occurrence; a nonexistent one (spring-forward gap) is an error.
            _ => match chrono::Local.offset_from_local_datetime(&naive) {
                chrono::LocalResult::Single(offset) => offset.fix(),
                chrono::LocalResult::Ambiguous(first, _) => first.fix(),
                chrono::LocalResult::None => {
                    return Err(Error::Data(DataError::Other {
                        message: "date-time does not exist in the local timezone".into(),
                    }))
                }
            },
        };
        // the naive value is local time AT the offset (DICOM DT semantics)
        offset.from_local_datetime(&naive).single().ok_or_else(|| {
            Error::Data(DataError::Other {
                message: "date-time does not exist in the given offset".into(),
            })
        })
    }
}

#[cfg(test)]
mod derived_tests {
    use super::*;
    const PATIENT_ID: Tag = Tag::PATIENT_ID;

    fn enhanced_dataset() -> Dataset {
        let mut ds = Dataset::new();
        {
            let shared = ds.insert_sequence(SHARED_FUNCTIONAL_GROUPS);
            let mut item = Dataset::new();
            item.insert_str(Tag::SLICE_THICKNESS, Vr::Ds, "2.5"); // SliceThickness
            item.insert_sequence(Tag::PLANE_POSITION_SEQUENCE); // empty sequence: skipped
            shared.push(item);
        }
        {
            let per = ds.insert_sequence(PER_FRAME_FUNCTIONAL_GROUPS);
            let mut f0 = Dataset::new();
            f0.insert_str(Tag::SLICE_LOCATION, Vr::Ds, "-5.0"); // SliceLocation
            per.push(f0);
            let mut f1 = Dataset::new();
            f1.insert_str(Tag::SLICE_LOCATION, Vr::Ds, "-2.5");
            per.push(f1);
        }
        ds
    }

    #[test]
    fn functional_groups_flatten() {
        let ds = enhanced_dataset();
        let f0 = ds.functional_groups(0).unwrap();
        assert_eq!(
            f0.get_str(Tag::SLICE_THICKNESS).unwrap(),
            "2.5",
            "shared contributes"
        );
        assert_eq!(
            f0.get_str(Tag::SLICE_LOCATION).unwrap(),
            "-5.0",
            "frame 0 location"
        );
        let f1 = ds.functional_groups(1).unwrap();
        assert_eq!(f1.get_str(Tag::SLICE_LOCATION).unwrap(), "-2.5");

        // empty sequences are not carried over
        assert!(f0.try_get_sequence(Tag::PLANE_POSITION_SEQUENCE).is_none());

        // out-of-range frame errors
        assert!(ds.functional_groups(7).is_err());
    }

    #[test]
    fn functional_group_constants_are_ps36_tags() {
        // PS3.6 Table 7-1: (5200,9229) Shared / (5200,9230) Per-frame.
        assert_eq!(SHARED_FUNCTIONAL_GROUPS, Tag::new(0x5200, 0x9229));
        assert_eq!(PER_FRAME_FUNCTIONAL_GROUPS, Tag::new(0x5200, 0x9230));
        assert_eq!(
            SHARED_FUNCTIONAL_GROUPS,
            Tag::SHARED_FUNCTIONAL_GROUPS_SEQUENCE
        );
        assert_eq!(
            PER_FRAME_FUNCTIONAL_GROUPS,
            Tag::PER_FRAME_FUNCTIONAL_GROUPS_SEQUENCE
        );
    }

    #[test]
    fn functional_groups_reads_real_shared_and_per_frame_tags() {
        // The fixture must use the wire tags, not the aliased constants, so a
        // regression to the old (0020,911x) mapping cannot pass.
        let mut ds = Dataset::new();
        {
            let shared = ds.insert_sequence(Tag::SHARED_FUNCTIONAL_GROUPS_SEQUENCE);
            let mut item = Dataset::new();
            item.insert_str(Tag::SLICE_THICKNESS, Vr::Ds, "2.5");
            shared.push(item);
        }
        {
            let per = ds.insert_sequence(Tag::PER_FRAME_FUNCTIONAL_GROUPS_SEQUENCE);
            for loc in ["-5.0", "-2.5"] {
                let mut item = Dataset::new();
                item.insert_str(Tag::SLICE_LOCATION, Vr::Ds, loc);
                per.push(item);
            }
        }
        let flat = ds.functional_groups(1).unwrap();
        assert_eq!(flat.get_str(Tag::SLICE_THICKNESS).unwrap(), "2.5");
        assert_eq!(flat.get_str(Tag::SLICE_LOCATION).unwrap(), "-2.5");
        assert!(ds.functional_groups(2).is_err());
    }

    #[test]
    fn insert_retags_a_resolved_private_item() {
        let creator =
            std::sync::Arc::new(crate::model::private_creator::PrivateCreator::new("ACME"));
        let mut ds = Dataset::new();
        // create the creator block 0x10 by storing (0029,0002)
        ds.insert_or_update(DicomElement::new_str(
            Tag::private(0x0029, 0x0002, creator.clone()),
            Vr::Lo,
            "v2",
        ));
        // the same creator's (0029,0003) resolves to (0029,1003) in that block
        let tag = Tag::private(0x0029, 0x0003, creator);
        ds.insert(DicomElement::new_str(tag, Vr::Lo, "v3")).unwrap();
        let stored = ds
            .items()
            .find(|item| item.tag().element() == 0x1003)
            .expect("the item carries its resolved block tag");
        assert_eq!(stored.tag().group(), 0x0029);
    }

    #[test]
    fn default_value_count_and_type_mismatches() {
        let ds = Dataset::default();
        assert!(ds.is_empty());
        assert!(ds.validation_enabled());
        assert!(ds.validate().is_ok());

        let mut ds = Dataset::new();
        ds.insert_value(Tag::ROWS, 5u16);
        assert_eq!(ds.value_count(Tag::ROWS).unwrap(), 1);
        assert!(ds.try_get_str_ref(Tag::ROWS).is_none());
        assert!(ds.value_count(Tag::PATIENT_ID).is_err());
        assert!(ds.get_element(Tag::PATIENT_ID).is_err());
        assert!(ds.get_sequence(Tag::ROWS).is_err());
        assert!(ds.get_element(Tag::PLANE_POSITION_SEQUENCE).is_err());

        ds.insert_fragments(Tag::PIXEL_DATA, Vr::Ob);
        assert_eq!(ds.value_count(Tag::PIXEL_DATA).unwrap(), 0);
        assert!(ds.get_element(Tag::PIXEL_DATA).is_err());
        assert!(ds.get::<String>(Tag::PIXEL_DATA).is_err());
        // a fragments item is validated without recursing into item datasets
        assert!(ds.validate().is_ok());
    }

    #[test]
    fn private_insert_errors_and_try_insert_success() {
        let acme = std::sync::Arc::new(crate::model::private_creator::PrivateCreator::new("ACME"));
        let mut ds = Dataset::new();
        // no block exists yet and insert() does not create one
        let tag = Tag::private(0x0029, 0x0002, acme.clone());
        assert!(ds
            .insert(DicomElement::new_str(tag.clone(), Vr::Lo, "v"))
            .is_err());
        // the fallible update creates the block on demand and reports success
        ds.try_insert_or_update(DicomElement::new_str(tag, Vr::Lo, "v"))
            .unwrap();
        // and the fallible update succeeds once a block can be claimed
        ds.try_insert_or_update(DicomElement::new_str(
            Tag::private(0x0029, 0x0002, acme.clone()),
            Vr::Lo,
            "v",
        ))
        .unwrap();
        assert!(
            ds.items().count() >= 2,
            "the creator element and the resolved private element are stored"
        );
    }

    #[test]
    fn insert_or_update_does_not_panic_when_the_group_is_full() {
        let mut ds = Dataset::new();
        for i in 0..300u32 {
            let creator = std::sync::Arc::new(crate::model::private_creator::PrivateCreator::new(
                format!("C{i}"),
            ));
            ds.insert_or_update(DicomElement::new_str(
                Tag::private(0x0029, 0x0001, creator),
                Vr::Lo,
                "v",
            ));
        }
        // the group holds 240 creator blocks; the rest are dropped with a
        // warning, never a panic, and the stored elements stay intact
        assert!(!ds.is_empty());
    }

    #[test]
    fn content_equals_covers_sequences_and_fragments() {
        let mut a = Dataset::new();
        let mut b = Dataset::new();
        a.insert_sequence(Tag::PLANE_POSITION_SEQUENCE)
            .push(Dataset::new());
        b.insert_sequence(Tag::PLANE_POSITION_SEQUENCE)
            .push(Dataset::new());
        assert!(a.content_equals(&b));
        b.sequence_mut(Tag::PLANE_POSITION_SEQUENCE)
            .unwrap()
            .push(Dataset::new());
        assert!(!a.content_equals(&b), "different item counts");

        let mut x = Dataset::new();
        let mut y = Dataset::new();
        x.insert_fragments(Tag::PIXEL_DATA, Vr::Ob);
        y.insert_fragments(Tag::PIXEL_DATA, Vr::Ob);
        assert!(x.content_equals(&y));
        y.insert_fragments(Tag::PIXEL_DATA, Vr::Ow);
        assert!(!x.content_equals(&y), "different fragment VRs");

        // different item kinds are never equal
        let mut kind_a = Dataset::new();
        kind_a.insert_value(Tag::ROWS, 1u16);
        let mut kind_b = Dataset::new();
        kind_b.insert_sequence(Tag::ROWS).push(Dataset::new());
        assert!(!kind_a.content_equals(&kind_b));
    }

    #[test]
    fn review_non_ascii_timezone_returns_an_error() {
        let mut ds = Dataset::new();
        ds.insert_str(Tag::STUDY_DATE, Vr::Da, "20240101");
        ds.insert_str(Tag::STUDY_TIME, Vr::Tm, "120000");
        for value in ["+aéz", "+1260", "+1500", "-1300", "+1401", "-1201"] {
            ds.insert_str(TIMEZONE_OFFSET_FROM_UTC, Vr::Sh, value);
            assert!(
                ds.get_datetime_with_offset(Tag::STUDY_DATE, Tag::STUDY_TIME)
                    .is_err(),
                "{value}"
            );
        }
    }

    #[test]
    fn datetime_composition_with_and_without_offset() {
        let mut ds = Dataset::new();
        ds.insert_str(Tag::STUDY_DATE, Vr::Da, "20240305");
        ds.insert_str(Tag::STUDY_TIME, Vr::Tm, "103015");
        assert_eq!(
            ds.try_get_datetime(Tag::STUDY_DATE, Tag::STUDY_TIME)
                .unwrap()
                .to_string(),
            "2024-03-05 10:30:15"
        );
        assert!(Dataset::new()
            .try_get_datetime(Tag::STUDY_DATE, Tag::STUDY_TIME)
            .is_none());
        // no TimezoneOffsetFromUTC → the machine-local offset (M5); compute the
        // expectation the same way instead of pinning a concrete zone
        let expected = {
            use chrono::{Offset as _, TimeZone};
            chrono::Local
                .offset_from_local_datetime(
                    &chrono::NaiveDate::from_ymd_opt(2024, 3, 5)
                        .unwrap()
                        .and_hms_opt(10, 30, 15)
                        .unwrap(),
                )
                .single()
                .expect("local time exists")
                .fix()
                .local_minus_utc()
        };
        assert_eq!(
            ds.get_datetime_with_offset(Tag::STUDY_DATE, Tag::STUDY_TIME)
                .unwrap()
                .offset()
                .local_minus_utc(),
            expected
        );
        // malformed offsets are reported, not silently treated as UTC
        for bad in ["+1", "1 000", "+0x00", "+9911"] {
            ds.insert_str(TIMEZONE_OFFSET_FROM_UTC, Vr::Sh, bad);
            assert!(
                ds.get_datetime_with_offset(Tag::STUDY_DATE, Tag::STUDY_TIME)
                    .is_err(),
                "{bad}"
            );
        }
        ds.insert_str(TIMEZONE_OFFSET_FROM_UTC, Vr::Sh, "+0530");
        assert_eq!(
            ds.get_datetime_with_offset(Tag::STUDY_DATE, Tag::STUDY_TIME)
                .unwrap()
                .offset()
                .local_minus_utc(),
            5 * 3600 + 30 * 60
        );
    }

    #[test]
    fn timezone_offset_comes_from_the_top_level_dataset() {
        fn local_offset() -> i32 {
            use chrono::{Offset as _, TimeZone};
            chrono::Local
                .offset_from_local_datetime(
                    &chrono::NaiveDate::from_ymd_opt(2024, 3, 5)
                        .unwrap()
                        .and_hms_opt(10, 30, 15)
                        .unwrap(),
                )
                .single()
                .expect("local wall time exists")
                .fix()
                .local_minus_utc()
        }

        let mut top = Dataset::new();
        top.insert_str(TIMEZONE_OFFSET_FROM_UTC, Vr::Sh, "+0530");
        let mut item = Dataset::new();
        item.insert_str(Tag::STUDY_DATE, Vr::Da, "20240305");
        item.insert_str(Tag::STUDY_TIME, Vr::Tm, "103015");

        // an item without its own offset is presented in local time (M5)
        let alone = item
            .get_datetime_with_offset(Tag::STUDY_DATE, Tag::STUDY_TIME)
            .unwrap();
        assert_eq!(alone.offset().local_minus_utc(), local_offset());

        // a functional-group item takes (0008,0201) from the top-level dataset
        let with_top = item
            .get_datetime_with_offset_in(Some(&top), Tag::STUDY_DATE, Tag::STUDY_TIME)
            .unwrap();
        assert_eq!(with_top.offset().local_minus_utc(), 5 * 3600 + 30 * 60);
        assert_eq!(with_top.to_string(), "2024-03-05 10:30:15 +05:30");
    }

    #[test]
    fn unknown_tag_values_are_stored_and_read_back() {
        let mut ds = Dataset::new();
        ds.insert_new(Tag::new(0x7777, 0x0001), "text").unwrap();
        assert_eq!(
            ds.get_element(Tag::new(0x7777, 0x0001))
                .unwrap()
                .string_value(),
            "text"
        );
    }

    #[test]
    fn content_equality_is_deep() {
        let mut a = Dataset::new();
        a.insert_str(PATIENT_ID, Vr::Lo, "X");
        {
            let seq = a.insert_sequence(Tag::REFERENCED_IMAGE_SEQUENCE);
            let mut item = Dataset::new();
            item.insert_str(Tag::REFERENCED_SOP_CLASS_UID, Vr::Ui, "1.2.3");
            seq.push(item);
        }
        let mut b = Dataset::new();
        b.insert_str(PATIENT_ID, Vr::Lo, "X");
        {
            let seq = b.insert_sequence(Tag::REFERENCED_IMAGE_SEQUENCE);
            let mut item = Dataset::new();
            item.insert_str(Tag::REFERENCED_SOP_CLASS_UID, Vr::Ui, "1.2.3");
            seq.push(item);
        }
        assert_eq!(a, b, "identical content compares equal");

        // different transfer syntax does not affect content equality
        b.set_transfer_syntax(syntaxes::IMPLICIT_VR_LITTLE_ENDIAN.clone());
        assert_eq!(a, b);

        // a value difference breaks it
        b.insert_str(PATIENT_ID, Vr::Lo, "Y");
        assert_ne!(a, b);
    }

    #[test]
    fn content_comparison_skips_unresolved_bulk_data() {
        use crate::model::buffer::BulkDataUri;

        let unresolved = |uri: &str| -> SharedBuffer { Arc::new(BulkDataUri::new(uri)) };
        let resolved = |data: Vec<u8>| -> SharedBuffer {
            Arc::new(BulkDataUri::with_data("http://example/bulk", data))
        };

        let mut a = Dataset::new();
        a.insert(DicomElement::new_bytes(
            Tag::PIXEL_DATA,
            Vr::Ob,
            unresolved("http://a/1"),
        ))
        .unwrap();
        let mut b = Dataset::new();
        b.insert(DicomElement::new_bytes(
            Tag::PIXEL_DATA,
            Vr::Ob,
            unresolved("http://b/2"),
        ))
        .unwrap();
        assert!(
            a.content_equals(&b),
            "unresolved bulk data is compared by tag only"
        );

        let mut c = Dataset::new();
        c.insert(DicomElement::new_bytes(
            Tag::PIXEL_DATA,
            Vr::Ob,
            resolved(vec![1, 2, 3]),
        ))
        .unwrap();
        let mut d = Dataset::new();
        d.insert(DicomElement::new_bytes(
            Tag::PIXEL_DATA,
            Vr::Ob,
            resolved(vec![1, 2, 4]),
        ))
        .unwrap();
        assert!(
            !c.content_equals(&d),
            "materialized bulk data still compares bytes"
        );

        // tag set must match exactly
        let mut e = Dataset::new();
        e.insert_str(PATIENT_ID, Vr::Lo, "X");
        assert!(!a.content_equals(&e));
    }

    #[test]
    fn datetime_composition() {
        let mut ds = Dataset::new();
        ds.insert_str(Tag::ACQUISITION_DATE, Vr::Da, "20240305"); // AcquisitionDate
        ds.insert_str(Tag::ACQUISITION_TIME, Vr::Tm, "103015"); // AcquisitionTime

        let dt = ds
            .get_datetime(Tag::ACQUISITION_DATE, Tag::ACQUISITION_TIME)
            .unwrap();
        assert_eq!(dt.to_string(), "2024-03-05 10:30:15");

        // missing time -> midnight
        let mut no_time = Dataset::new();
        no_time.insert_str(Tag::ACQUISITION_DATE, Vr::Da, "20240305");
        let dt = no_time
            .get_datetime(Tag::ACQUISITION_DATE, Tag::ACQUISITION_TIME)
            .unwrap();
        assert_eq!(dt.to_string(), "2024-03-05 00:00:00");

        // with timezone offset
        ds.insert_str(TIMEZONE_OFFSET_FROM_UTC, Vr::Sh, "+0530");
        let tz = ds
            .get_datetime_with_offset(Tag::ACQUISITION_DATE, Tag::ACQUISITION_TIME)
            .unwrap();
        assert_eq!(tz.offset().local_minus_utc(), 5 * 3600 + 30 * 60);
        assert_eq!(tz.to_rfc3339(), "2024-03-05T10:30:15+05:30");

        // invalid offset errors
        ds.insert_str(TIMEZONE_OFFSET_FROM_UTC, Vr::Sh, "0530");
        assert!(ds
            .get_datetime_with_offset(Tag::ACQUISITION_DATE, Tag::ACQUISITION_TIME)
            .is_err());
    }
}

#[cfg(test)]
mod core13_tests {
    use super::*;
    use crate::model::private_creator::PrivateCreator;

    #[test]
    fn private_block_resolution_is_cached_and_reuses_the_creator_handle() {
        let creator = Arc::new(PrivateCreator::new("ACME"));
        let tag = Tag::private(0x0029, 0x0001, Arc::clone(&creator));
        let mut ds = Dataset::new();
        ds.insert_or_update(DicomElement::new_str(tag.clone(), Vr::Lo, "a"));

        // the stored tag carries the caller's handle, not a fresh allocation
        let stored = ds
            .items()
            .find(|item| item.tag().element() == 0x1001)
            .expect("resolved block tag");
        assert!(
            Arc::ptr_eq(&stored.tag().private_creator_arc().unwrap(), &creator),
            "the creator Arc is reused (CORE-13)"
        );

        // a repeat insert resolves through the cached (group, creator) entry
        ds.insert_or_update(DicomElement::new_str(tag.clone(), Vr::Lo, "b"));
        assert_eq!(ds.len(), 2, "creator slot + element, no duplicate slot");

        // a cached block is verified against the slot: removing the creator
        // makes the read resolution fail instead of returning a stale tag
        ds.remove(Tag::new(0x0029, 0x0010));
        assert!(ds.get_element(tag).is_err(), "stale cache is not trusted");
    }

    #[test]
    fn a_stored_creator_slot_resolves_without_a_cache_entry() {
        // A dataset read from the wire has the creator slot but no memo yet.
        let mut ds = Dataset::new();
        ds.insert_str(Tag::new(0x0029, 0x0030), Vr::Lo, "ACME");
        let resolved = ds
            .get_private_tag(
                Tag::private(0x0029, 0x0001, Arc::new(PrivateCreator::new("ACME"))),
                false,
            )
            .expect("the stored slot resolves its block");
        assert_eq!(resolved.element(), 0x3001, "block 0x30 from the slot");
    }

    #[test]
    fn a_full_creator_group_allocates_no_block() {
        let mut ds = Dataset::new();
        for block in 0x10u16..=0xFF {
            ds.insert_str(Tag::new(0x0029, block), Vr::Lo, format!("CREATOR-{block}"));
        }
        let missing = Arc::new(PrivateCreator::new("MISSING"));
        assert_eq!(
            ds.get_private_tag(Tag::private(0x0029, 0x0001, missing), true),
            None,
            "all 240 slots are taken"
        );
        let error = ds
            .try_insert_or_update(DicomElement::new_str(
                Tag::private(0x0029, 0x0002, Arc::new(PrivateCreator::new("MISSING"))),
                Vr::Lo,
                "v",
            ))
            .unwrap_err();
        assert!(matches!(
            error,
            Error::Data(DataError::PrivateTagResolution { .. })
        ));
    }
}

#[cfg(test)]
mod cm_regression {
    use super::*;
    use crate::model::private_creator::PrivateCreator;
    use crate::model::vr::Vr;
    use std::sync::Arc;

    #[test]
    fn cm01_negative_integer_selects_ss() {
        let mut ds = Dataset::new();
        ds.insert_value(Tag::SMALLEST_IMAGE_PIXEL_VALUE, -5i32);
        let e = ds.get_element(Tag::SMALLEST_IMAGE_PIXEL_VALUE).unwrap();
        assert_eq!(e.vr(), Vr::Ss, "negative signed value must use SS, not US");
        assert_eq!(ds.get::<i32>(Tag::SMALLEST_IMAGE_PIXEL_VALUE).unwrap(), -5);

        let mut pos = Dataset::new();
        pos.insert_value(Tag::SMALLEST_IMAGE_PIXEL_VALUE, 7u16);
        assert_eq!(
            pos.get_element(Tag::SMALLEST_IMAGE_PIXEL_VALUE)
                .unwrap()
                .vr(),
            Vr::Us
        );

        let mut pad = Dataset::new();
        pad.insert_value(Tag::PIXEL_PADDING_VALUE, -1i16);
        assert_eq!(
            pad.get_element(Tag::PIXEL_PADDING_VALUE).unwrap().vr(),
            Vr::Ss
        );
    }

    #[test]
    fn cm12_text_value_on_numeric_tag_is_encodable_as_text() {
        let mut ds = Dataset::new();
        ds.insert_value(Tag::ROWS, "512");
        let e = ds.get_element(Tag::ROWS).unwrap();
        assert_eq!(
            e.vr(),
            Vr::Lo,
            "text on a binary attribute must not stay US"
        );
        assert_eq!(ds.get_str(Tag::ROWS).unwrap(), "512");
    }

    #[test]
    fn cm06_sequence_mut_resolves_private_dictionary_tag() {
        let creator = Arc::new(PrivateCreator::new("ACME"));
        let dict_tag = Tag::private(0x0029, 0x0002, creator);
        let mut ds = Dataset::new();
        ds.insert_sequence(dict_tag.clone());
        assert!(
            ds.sequence_mut(dict_tag).is_some(),
            "dictionary-style private SQ must be reachable mutably"
        );
    }

    #[test]
    fn cm09_present_but_malformed_tm_is_an_error() {
        let mut bad = Dataset::new();
        bad.insert_str(Tag::STUDY_DATE, Vr::Da, "20240101");
        bad.insert_str(Tag::STUDY_TIME, Vr::Tm, "999999");
        assert!(bad.get_datetime(Tag::STUDY_DATE, Tag::STUDY_TIME).is_err());

        let mut missing = Dataset::new();
        missing.insert_str(Tag::STUDY_DATE, Vr::Da, "20240101");
        assert!(missing
            .get_datetime(Tag::STUDY_DATE, Tag::STUDY_TIME)
            .is_ok());
    }

    #[test]
    fn copy_tags_resolves_private_dictionary_tag() {
        let creator = Arc::new(PrivateCreator::new("ACME"));
        let dict_tag = Tag::private(0x0029, 0x0001, creator);
        let mut src = Dataset::new();
        src.insert_str(dict_tag.clone(), Vr::Lo, "v");
        let mut dest = Dataset::new();
        src.copy_tags(&mut dest, std::slice::from_ref(&dict_tag));
        assert_eq!(dest.len(), 2, "private item + its creator slot are copied");
        assert_eq!(dest.get_str(dict_tag).unwrap(), "v");
    }

    #[test]
    fn cma04_empty_tm_is_midnight_and_blank_timezone_is_local() {
        let mut ds = Dataset::new();
        ds.insert_str(Tag::STUDY_DATE, Vr::Da, "20240305");
        // Present but empty TM behaves like a missing one → midnight.
        ds.insert_str(Tag::STUDY_TIME, Vr::Tm, "");
        assert_eq!(
            ds.get_datetime(Tag::STUDY_DATE, Tag::STUDY_TIME)
                .unwrap()
                .to_string(),
            "2024-03-05 00:00:00"
        );

        // A blank TimezoneOffsetFromUTC is treated as missing → local time.
        ds.insert_str(Tag::STUDY_TIME, Vr::Tm, "103015");
        ds.insert_str(TIMEZONE_OFFSET_FROM_UTC, Vr::Sh, "   ");
        let expected = {
            use chrono::{Offset as _, TimeZone};
            chrono::Local
                .offset_from_local_datetime(
                    &chrono::NaiveDate::from_ymd_opt(2024, 3, 5)
                        .unwrap()
                        .and_hms_opt(10, 30, 15)
                        .unwrap(),
                )
                .single()
                .expect("local wall time exists")
                .fix()
                .local_minus_utc()
        };
        assert_eq!(
            ds.get_datetime_with_offset(Tag::STUDY_DATE, Tag::STUDY_TIME)
                .unwrap()
                .offset()
                .local_minus_utc(),
            expected
        );
    }

    #[test]
    fn cma06_content_equals_text_and_byte_backed_strings() {
        use crate::model::buffer::MemoryBuffer;

        let tag = Tag::new(0x7777, 0x0001);
        let mut a = Dataset::new();
        a.insert(DicomElement::new_str(tag.clone(), Vr::Lo, "ABC"))
            .unwrap();
        let mut b = Dataset::new();
        b.insert(DicomElement::new_bytes(
            tag,
            Vr::Lo,
            Arc::new(MemoryBuffer::from(b"ABC".to_vec())),
        ))
        .unwrap();
        assert_eq!(a, b, "text- and byte-backed values compare equal");
        assert!(a.content_equals(&b));
    }
}

#[cfg(test)]
mod coverage_tests {
    use super::*;

    #[test]
    fn fallback_encodings_cascade_into_sequence_items() {
        let mut ds = Dataset::new();
        let mut item = Dataset::new();
        item.insert_str(Tag::PATIENT_NAME, Vr::Pn, "X");
        ds.insert_sequence(Tag::REFERENCED_IMAGE_SEQUENCE)
            .push(item);
        ds.set_fallback_encodings(vec![encoding_rs::WINDOWS_1252]);
        assert_eq!(ds.fallback_encodings().len(), 1);
        let sequence = ds.try_get_sequence(Tag::REFERENCED_IMAGE_SEQUENCE).unwrap();
        assert_eq!(sequence.items()[0].fallback_encodings().len(), 1);
    }

    #[test]
    fn claiming_a_second_private_creator_scans_past_the_first_block() {
        use crate::model::private_creator::PrivateCreator;
        use std::sync::Arc;

        let mut ds = Dataset::new();
        let a = Arc::new(PrivateCreator::new("COVERAGE_A"));
        let b = Arc::new(PrivateCreator::new("COVERAGE_B"));
        let first = ds
            .get_private_tag(Tag::private(0x0029, 0x0001, a), true)
            .expect("first creator claims a block");
        let second = ds
            .get_private_tag(Tag::private(0x0029, 0x0001, b), true)
            .expect("second creator claims the next block");
        assert_ne!(first, second);
        assert_eq!(first.element(), 0x1001);
        assert_eq!(second.element(), 0x1101);
    }
}

#[cfg(test)]
mod review_fix_tests {
    use super::Dataset;
    use crate::model::buffer::MemoryBuffer;
    use crate::model::element::DicomElement;
    use crate::model::item::DicomItem;
    use crate::model::tag::Tag;
    use crate::model::vr::Vr;
    use std::sync::Arc;

    /// REGRESSION: a string VR stored byte-backed (CM-08) must not read as an
    /// absent attribute through `try_get_str_ref`.
    #[test]
    fn try_get_str_ref_reads_byte_backed_string() {
        let mut ds = Dataset::new();
        let tag = Tag::new(0x0008, 0x0008);
        ds.insert_or_update(DicomItem::Element(DicomElement::new_bytes(
            tag.clone(),
            Vr::Cs,
            Arc::new(MemoryBuffer::from(b"ORIGINAL".to_vec())),
        )));
        assert_eq!(ds.try_get_str_ref(&tag), Some("ORIGINAL"));
        assert_eq!(ds.try_get_str(&tag).as_deref(), Some("ORIGINAL"));
    }
}
