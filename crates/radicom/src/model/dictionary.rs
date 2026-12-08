//! Data dictionary (DICT-01, DICT-02, DICT-03).

use crate::error::{DataError, Error};
use crate::model::private_creator::PrivateCreator;
use crate::model::tag::Tag;
use crate::model::vm::Vm;
use crate::model::vr::Vr;
use once_cell::sync::Lazy;
use radicom_dict::generated::dict::{
    RawDictEntry, DICTIONARY, MASKED_DICTIONARY, PRIVATE_DICTIONARY,
};
use std::collections::HashMap;
use std::io::Read;
use std::sync::{Arc, Mutex, RwLock};

/// A resolved data dictionary entry.
#[derive(Debug, Clone)]
pub struct DictionaryEntry {
    /// The exact tag (for masked entries: the masked value, e.g. 0x6000).
    pub tag: Tag,
    /// Present for repeating-group entries: `(group_mask, element_mask)`.
    pub mask: Option<(u16, u16)>,
    /// Private creator the entry belongs to; `None` for standard entries.
    pub creator: Option<Arc<PrivateCreator>>,
    /// Attribute name as spelled in the dictionary, e.g. `Patient's Name`.
    pub name: &'static str,
    /// PS3.6 keyword for the attribute, e.g. `PatientName`.
    pub keyword: &'static str,
    /// Value representations the attribute may use; the first is the default
    /// when no explicit VR is available.
    pub vrs: Box<[Vr]>,
    /// Value multiplicity constraint on the number of values.
    pub vm: Vm,
    /// Whether the attribute is retired from the standard.
    pub retired: bool,
}

/// Every standard VR; the unknown fallback accepts any of them.
static ALL_VRS: Lazy<Box<[Vr]>> = Lazy::new(|| {
    Box::from([
        Vr::Un,
        Vr::Ae,
        Vr::As,
        Vr::At,
        Vr::Cs,
        Vr::Da,
        Vr::Ds,
        Vr::Dt,
        Vr::Fd,
        Vr::Fl,
        Vr::Is,
        Vr::Lo,
        Vr::Lt,
        Vr::Ob,
        Vr::Od,
        Vr::Of,
        Vr::Ol,
        Vr::Ov,
        Vr::Ow,
        Vr::Pn,
        Vr::Sh,
        Vr::Sl,
        Vr::Sq,
        Vr::Ss,
        Vr::St,
        Vr::Sv,
        Vr::Tm,
        Vr::Uc,
        Vr::Ui,
        Vr::Ul,
        Vr::Ur,
        Vr::Us,
        Vr::Ut,
        Vr::Uv,
    ])
});

impl DictionaryEntry {
    /// Fallback entry for tags unknown to the dictionary: accepts any VR,
    /// VM 1-n (spec step 4). `UN` comes first so a value written without an
    /// explicit VR resolves through `Dataset::resolve_vr`: text becomes `LO`
    /// rather than `AE`, whose 16-byte limit and restricted alphabet would
    /// silently truncate/reject it.
    pub fn unknown(tag: Tag) -> Arc<DictionaryEntry> {
        Arc::new(DictionaryEntry {
            tag,
            mask: None,
            creator: None,
            name: "Unknown",
            keyword: "Unknown",
            vrs: ALL_VRS.clone(),
            vm: Vm {
                min: 1,
                max: None,
                multiplicity: 1,
            },
            retired: false,
        })
    }

    /// The shared unknown fallback, allocated once.
    ///
    /// Its `tag` is the sentinel [`Tag::UNKNOWN`] rather than the queried tag:
    /// no caller of [`Dictionary::entry`] reads the returned tag, and callers
    /// that need it use [`Dictionary::find_entry`], which returns `None` for an
    /// unknown look-up.
    fn shared_unknown() -> Arc<DictionaryEntry> {
        static SHARED: Lazy<Arc<DictionaryEntry>> =
            Lazy::new(|| DictionaryEntry::unknown(Tag::UNKNOWN));
        SHARED.clone()
    }
}

fn parse_vr_list(s: &str) -> Result<Box<[Vr]>, Error> {
    if s.is_empty() {
        // some dictionary rows (private/retired) carry no VR at all
        return Ok(Box::new([]));
    }
    s.split('\\')
        .map(|code| Vr::parse_str(code.trim()))
        .collect::<Result<Vec<_>, _>>()
        .map(Vec::into_boxed_slice)
}

fn build_entry(
    raw: &RawDictEntry,
    creator: Option<Arc<PrivateCreator>>,
) -> Result<DictionaryEntry, Error> {
    let mask = if raw.group_mask != 0xFFFF || raw.element_mask != 0xFFFF {
        Some((raw.group_mask, raw.element_mask))
    } else {
        None
    };
    Ok(DictionaryEntry {
        tag: Tag::new(raw.group, raw.element),
        mask,
        creator,
        name: raw.name,
        keyword: raw.keyword,
        vrs: parse_vr_list(raw.vr)?,
        vm: Vm::parse(raw.vm)?,
        retired: raw.retired,
    })
}

/// Masked (repeating-group) rows with an O(1) lookup index.
///
/// A masked row matches a tag when the tag's groups/elements masked by the row
/// mask equal the row's masked values. Rows fall into a small set of mask
/// shapes (`(group_mask, element_mask)`); each shape gets a hash bucket keyed by
/// the row's masked `(group, element)`. `entries` keeps insertion order so the
/// first row in the table still wins when several shapes match.
#[derive(Default)]
struct MaskedIndex {
    entries: Vec<Arc<DictionaryEntry>>,
    shapes: Vec<(u16, u16)>,
    /// `(group_mask, element_mask, masked_group, masked_element) -> first entry`.
    buckets: HashMap<(u16, u16, u16, u16), usize>,
}

impl MaskedIndex {
    fn push(&mut self, entry: Arc<DictionaryEntry>) {
        let idx = self.entries.len();
        if let Some((gm, em)) = entry.mask {
            if !self.shapes.contains(&(gm, em)) {
                self.shapes.push((gm, em));
            }
            self.buckets
                .entry((gm, em, entry.tag.group() & gm, entry.tag.element() & em))
                .or_insert(idx);
        }
        self.entries.push(entry);
    }

    /// First (lowest-index) matching entry, mirroring a linear scan.
    fn find(&self, tag: &Tag) -> Option<Arc<DictionaryEntry>> {
        let mut best: Option<usize> = None;
        for &(gm, em) in &self.shapes {
            if let Some(&idx) = self
                .buckets
                .get(&(gm, em, tag.group() & gm, tag.element() & em))
            {
                best = Some(best.map_or(idx, |b| b.min(idx)));
            }
        }
        best.map(|i| self.entries[i].clone())
    }
}

#[derive(Default)]
struct PrivateSubDict {
    exact: HashMap<u32, Arc<DictionaryEntry>>,
    masked: MaskedIndex,
}

/// The private-creator placeholder entry, applied by tag shape (odd group,
/// element `0x0010..=0x00FF`): LO VM 1. Built once — resolution runs per
/// private block, so allocating a fresh `Arc` per call was pure waste.
fn private_creator_placeholder() -> Arc<DictionaryEntry> {
    static PLACEHOLDER: Lazy<Arc<DictionaryEntry>> = Lazy::new(|| {
        Arc::new(DictionaryEntry {
            // the entry is shape-based, so the concrete tag is not meaningful here
            tag: Tag::UNKNOWN,
            mask: None,
            creator: None,
            name: "Private Creator",
            keyword: "PrivateCreator",
            vrs: Box::new([Vr::Lo]),
            vm: Vm::ONE,
            retired: false,
        })
    });
    PLACEHOLDER.clone()
}

/// The DICOM data dictionary: public entries, repeating-group (masked)
/// entries and per-creator private sub-dictionaries (DICT-01).
pub struct Dictionary {
    exact: HashMap<u32, Arc<DictionaryEntry>>,
    masked: MaskedIndex,
    keywords: HashMap<&'static str, u32>,
    private: RwLock<HashMap<String, PrivateSubDict>>,
    creators: Mutex<HashMap<String, Arc<PrivateCreator>>>,
    keyword_creator: HashMap<&'static str, (u16, u16, Arc<PrivateCreator>)>,
}

/// The block-independent key of a private data element: `(gggg,10xx)` for a
/// block-addressed `(gggg,bbxx)` or a dictionary-style `(gggg,00xx)` reference
/// (PS3.5 §7.8.1). `None` for the group length and for the invalid ranges.
fn canonical_private_key(tag: &Tag) -> Option<u32> {
    let element = tag.element();
    if !(element >= 0x1000 || (0x0001..=0x00FF).contains(&element)) {
        return None;
    }
    Some((tag.group() as u32) << 16 | u32::from((element & 0x00FF) | 0x1000))
}

impl Dictionary {
    /// Builds a dictionary from the generated radicom-dict tables (DICT-01).
    pub fn with_generated() -> Result<Self, Error> {
        let mut dict = Dictionary {
            exact: HashMap::with_capacity(DICTIONARY.len()),
            masked: MaskedIndex::default(),
            keywords: HashMap::with_capacity(DICTIONARY.len()),
            private: RwLock::new(HashMap::with_capacity(PRIVATE_DICTIONARY.len() / 8)),
            creators: Mutex::new(HashMap::new()),
            keyword_creator: HashMap::new(),
        };
        for raw in DICTIONARY {
            let entry = Arc::new(build_entry(raw, None)?);
            dict.exact
                .insert((raw.group as u32) << 16 | raw.element as u32, entry);
            dict.keywords
                .entry(raw.keyword)
                .or_insert_with(|| (raw.group as u32) << 16 | raw.element as u32);
        }
        for raw in MASKED_DICTIONARY {
            let entry = Arc::new(build_entry(raw, None)?);
            dict.masked.push(entry);
        }
        for raw in PRIVATE_DICTIONARY {
            let creator = dict.intern_creator(raw.creator);
            let entry = Arc::new(build_entry(raw, Some(creator.clone()))?);
            let mut subs = dict.private.write().expect("private lock");
            let sub = subs.entry(raw.creator.to_string()).or_default();
            if entry.mask.is_none() {
                sub.exact
                    .insert((raw.group as u32) << 16 | raw.element as u32, entry);
            } else {
                sub.masked.push(entry);
            }
            if !raw.keyword.is_empty() {
                dict.keyword_creator.entry(raw.keyword).or_insert((
                    raw.group,
                    raw.element,
                    creator.clone(),
                ));
            }
        }
        Ok(dict)
    }

    /// Interns a creator string so equal names share one instance.
    pub fn intern_creator(&self, name: &str) -> Arc<PrivateCreator> {
        let mut creators = self.creators.lock().expect("creator lock");
        creators
            .entry(name.to_string())
            .or_insert_with(|| Arc::new(PrivateCreator::new(name)))
            .clone()
    }

    /// Resolves a tag to its dictionary entry, never failing (DICT-02):
    /// private sub-dictionary (exact → masked) → private creator placeholder
    /// → public exact → public masked (first match) → Unknown fallback.
    ///
    /// The Unknown fallback is one shared entry (its `tag` is [`Tag::UNKNOWN`]),
    /// so an unknown look-up allocates nothing. Callers that need the queried
    /// tag use `find_entry`, which returns `None` for an unknown tag, or
    /// [`DictionaryEntry::unknown`] with the tag.
    pub fn entry(&self, tag: &Tag) -> Arc<DictionaryEntry> {
        self.find_entry(tag)
            .unwrap_or_else(DictionaryEntry::shared_unknown)
    }

    pub(crate) fn find_entry(&self, tag: &Tag) -> Option<Arc<DictionaryEntry>> {
        if let Some(creator) = tag.private_creator() {
            let subs = self.private.read().expect("private lock");
            if let Some(sub) = subs.get(creator.as_str()) {
                if let Some(e) = sub.exact.get(&tag.to_u32()) {
                    return Some(e.clone());
                }
                // A row masked to the low byte applies to every block, so it wins
                // over the canonical guess (fo-dicom tries the exact tag, then the
                // masked patterns).
                if let Some(e) = sub.masked.find(tag) {
                    return Some(e);
                }
                // A row defined only at its canonical block 0x10 (the private
                // dictionary's fixed-offset rows) still answers blocks 0x11..0xFF
                // and dictionary-style `(gggg,00xx)` lookups: the block byte of
                // `(gggg,bbxx)` is addressing, not identity.
                if let Some(canonical) = canonical_private_key(tag) {
                    if let Some(e) = sub.exact.get(&canonical) {
                        return Some(e.clone());
                    }
                }
            }
            drop(subs);
        }
        if tag.is_private_creator_slot() {
            // private creator placeholder: (gggg,00xx) LO VM 1 - applies by
            // tag shape regardless of whether a creator is attached yet
            return Some(private_creator_placeholder());
        }
        if let Some(e) = self.exact.get(&tag.to_u32()) {
            return Some(e.clone());
        }
        self.masked.find(tag)
    }

    /// Reverse lookup by keyword: public dictionary first, then private
    /// rows (their real group/element and creator are attached to the returned
    /// tag). An empty keyword is never a valid lookup key (CM-05).
    pub fn tag_by_keyword(&self, keyword: &str) -> Option<Tag> {
        if keyword.is_empty() {
            return None;
        }
        if let Some(packed) = self.keywords.get(keyword) {
            return Some(Tag::from_u32(*packed));
        }
        let (group, element, creator) = self.keyword_creator.get(keyword)?;
        Some(Tag::private(*group, *element, creator.clone()))
    }

    /// Merges another dictionary's entries into this one (DICT-03):
    /// public entries replace exact matches and append masked entries;
    /// private rows join their creator sub-dictionary.
    pub fn merge_runtime(&mut self, entries: Vec<RuntimeEntry>) {
        for e in entries {
            let key = e.entry.tag.to_u32();
            let keyword = e.entry.keyword;
            let group = e.entry.tag.group();
            let element = e.entry.tag.element();
            if let Some(creator) = &e.entry.creator {
                let creator = creator.clone();
                let name = creator.as_str().to_string();
                let mut subs = self.private.write().expect("private lock");
                let sub = subs.entry(name).or_default();
                if e.entry.mask.is_none() {
                    sub.exact.insert(key, e.entry);
                } else {
                    sub.masked.push(e.entry);
                }
                drop(subs);
                // Reverse lookup by a runtime private keyword needs the real
                // (group, element, creator), not a placeholder (CM-05).
                if !keyword.is_empty() {
                    self.keyword_creator
                        .entry(keyword)
                        .or_insert((group, element, creator));
                }
            } else if e.entry.mask.is_none() {
                self.exact.insert(key, e.entry);
                // Keep the reverse lookup in sync so a runtime public entry is
                // reachable by keyword too (CM-A-05).
                if !keyword.is_empty() {
                    self.keywords.entry(keyword).or_insert(key);
                }
            } else {
                self.masked.push(e.entry);
            }
        }
    }
}

/// A runtime-built dictionary entry (from XML loading), creator included.
pub struct RuntimeEntry {
    /// The built entry, shared so it can outlive the loading pass.
    pub entry: Arc<DictionaryEntry>,
}

// -- default dictionary (one-shot replacement, DICT-03) -------------------

static DEFAULT: std::sync::OnceLock<Arc<Dictionary>> = std::sync::OnceLock::new();
static GENERATED: Lazy<Arc<Dictionary>> =
    Lazy::new(|| Arc::new(Dictionary::with_generated().expect("generated dictionary builds")));

/// The active default dictionary, borrowed from a process-lifetime static.
///
/// Lock-free and allocation-free: the hot path resolves one VR per element and
/// a shared `RwLock` there serializes every parsing thread.
pub fn dictionary() -> &'static Dictionary {
    match DEFAULT.get() {
        Some(d) => d,
        None => &GENERATED,
    }
}

/// The active default dictionary as an owned handle, for callers that store it.
pub fn default_dictionary() -> Arc<Dictionary> {
    match DEFAULT.get() {
        Some(d) => Arc::clone(d),
        None => Arc::clone(&GENERATED),
    }
}

/// Replaces the default dictionary; only the first call wins (subsequent
/// calls error, mirroring fo-dicom's one-shot guard).
pub fn set_default_dictionary(dict: Arc<Dictionary>) -> Result<(), Error> {
    DEFAULT.set(dict).map_err(|_| {
        Error::Data(DataError::Other {
            message: "default dictionary already replaced".into(),
        })
    })
}

// -- runtime XML loading (DICT-03) ----------------------------------------

/// Loads dictionary entries from the fo-dicom XML shape. Gzip input
/// (`.gz` files, magic `1F 8B`) is auto-detected and decompressed. Public
/// and private (`<dictionary creator="...">`) entries are returned
/// together; merge them with [`Dictionary::merge_runtime`].
///
/// Note: keyword/name strings are leaked into `'static` — dictionary
/// loading is a rare, one-shot operation, keeping [`DictionaryEntry`]
/// `'static`-friendly like the generated tables.
pub fn load_xml(reader: impl Read) -> Result<Vec<RuntimeEntry>, Error> {
    let mut bytes = Vec::new();
    let mut reader = reader;
    reader.read_to_end(&mut bytes).map_err(Error::from)?;
    if bytes.starts_with(&[0x1F, 0x8B]) {
        let mut decoded = Vec::new();
        flate2::read::MultiGzDecoder::new(bytes.as_slice())
            .read_to_end(&mut decoded)
            .map_err(Error::from)?;
        load_xml_stream(decoded.as_slice())
    } else {
        load_xml_stream(bytes.as_slice())
    }
}

struct PendingTag {
    group: u16,
    element: u16,
    group_mask: u16,
    element_mask: u16,
    keyword: &'static str,
    vr: &'static str,
    vm: &'static str,
    retired: bool,
    name: String,
}

fn leak(s: String) -> &'static str {
    Box::leak(s.into_boxed_str())
}

fn finish_pending(
    p: PendingTag,
    creator: &Option<Arc<PrivateCreator>>,
    out: &mut Vec<RuntimeEntry>,
) -> Result<(), Error> {
    let mask = if p.group_mask != 0xFFFF || p.element_mask != 0xFFFF {
        Some((p.group_mask, p.element_mask))
    } else {
        None
    };
    out.push(RuntimeEntry {
        entry: Arc::new(DictionaryEntry {
            tag: Tag::new(p.group, p.element),
            mask,
            creator: creator.clone(),
            name: leak(p.name.trim().to_string()),
            keyword: p.keyword,
            vrs: parse_vr_list(p.vr)?,
            vm: Vm::parse(p.vm)?,
            retired: p.retired,
        }),
    });
    Ok(())
}

fn load_xml_stream(reader: impl Read) -> Result<Vec<RuntimeEntry>, Error> {
    use quick_xml::events::Event;
    use quick_xml::XmlVersion;
    let mut reader = quick_xml::Reader::from_reader(std::io::BufReader::new(reader));
    let mut out: Vec<RuntimeEntry> = Vec::new();
    let mut creator: Option<Arc<PrivateCreator>> = None;
    let mut interner: HashMap<String, Arc<PrivateCreator>> = HashMap::new();
    let mut pending: Option<PendingTag> = None;
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => match e.name().as_ref() {
                "dictionary" => {
                    creator = None;
                    for attr in e.attributes().flatten() {
                        if attr.key.as_ref() == "creator" {
                            let name = attr
                                .normalized_value(XmlVersion::Implicit1_0)
                                .map_err(Error::from)?
                                .into_owned();
                            creator = Some(
                                interner
                                    .entry(name.clone())
                                    .or_insert_with(|| Arc::new(PrivateCreator::new(name)))
                                    .clone(),
                            );
                        }
                    }
                }
                "tag" => {
                    // A self-closing <tag/> produces no End event, so flush a
                    // pending entry from such a tag before starting a new one
                    // (CM-11).
                    if let Some(prev) = pending.take() {
                        finish_pending(prev, &creator, &mut out)?;
                    }
                    let mut group = None;
                    let mut element = None;
                    let mut keyword = String::new();
                    let mut vr = String::new();
                    let mut vm = String::new();
                    let mut retired = false;
                    for attr in e.attributes().flatten() {
                        let val = attr
                            .normalized_value(XmlVersion::Implicit1_0)
                            .map_err(Error::from)?
                            .into_owned();
                        match attr.key.as_ref() {
                            "group" => group = Some(parse_hex_mask(&val)),
                            "element" => element = Some(parse_hex_mask(&val)),
                            "keyword" => keyword = val,
                            "vr" => {
                                vr = val
                                    .split('/')
                                    .map(|s| s.trim())
                                    .collect::<Vec<_>>()
                                    .join("\\")
                            }
                            "vm" => vm = val,
                            "retired" => retired = val == "true",
                            _ => {}
                        }
                    }
                    let ((g, gm), (el, em)) = match (group, element) {
                        (Some(g), Some(el)) => (g, el),
                        _ => {
                            return Err(Error::Data(DataError::Other {
                                message: "dictionary XML tag missing group/element".into(),
                            }))
                        }
                    };
                    pending = Some(PendingTag {
                        group: g,
                        element: el,
                        group_mask: gm,
                        element_mask: em,
                        keyword: leak(keyword),
                        vr: leak(vr),
                        vm: leak(vm),
                        retired,
                        name: String::new(),
                    });
                }
                _ => {}
            },
            Ok(Event::Text(t)) => {
                if let Some(p) = pending.as_mut() {
                    p.name.push_str(&t.xml_content(XmlVersion::Implicit1_0));
                }
            }
            Ok(Event::GeneralRef(r)) => {
                if let Some(p) = pending.as_mut() {
                    if let Some(ch) = r.resolve_char_ref().map_err(Error::from)? {
                        p.name.push(ch);
                    } else if let Some(entity) =
                        quick_xml::escape::resolve_predefined_entity(r.as_ref())
                    {
                        p.name.push_str(entity);
                    } else {
                        return Err(Error::Data(DataError::Other {
                            message: format!("dictionary XML: unknown entity &{};", r.as_ref()),
                        }));
                    }
                }
            }
            Ok(Event::End(e)) => {
                if e.name().as_ref() == "tag" {
                    if let Some(p) = pending.take() {
                        finish_pending(p, &creator, &mut out)?;
                    }
                } else if e.name().as_ref() == "dictionary" {
                    // Flush a trailing self-closing tag before the creator is
                    // reset for the next <dictionary> block (CM-11).
                    if let Some(p) = pending.take() {
                        finish_pending(p, &creator, &mut out)?;
                    }
                    creator = None;
                }
            }
            Ok(Event::Eof) => {
                if let Some(p) = pending.take() {
                    finish_pending(p, &creator, &mut out)?;
                }
                break;
            }
            Err(e) => return Err(Error::from(e)),
            _ => {}
        }
        buf.clear();
    }
    Ok(out)
}

/// Parses up to 4 hex digits with `x` wildcards → `(value, mask)`.
fn parse_hex_mask(hex: &str) -> (u16, u16) {
    let mut value = 0u16;
    let mut mask = 0u16;
    for c in hex.chars() {
        value <<= 4;
        mask <<= 4;
        let d = if c == 'x' || c == 'X' {
            0
        } else {
            c.to_digit(16).unwrap_or(0) as u16
        };
        value |= d;
        mask |= if c == 'x' || c == 'X' { 0x0 } else { 0xF };
    }
    (value, mask)
}

impl From<quick_xml::Error> for Error {
    fn from(e: quick_xml::Error) -> Self {
        Error::Data(DataError::Other {
            message: format!("dictionary XML: {e}"),
        })
    }
}

impl std::fmt::Display for DictionaryEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {}", self.tag, self.name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_dictionary_lookup_precedence() {
        let dict = Dictionary::with_generated().unwrap();

        // exact public hit
        let pixel = dict.entry(&Tag::PIXEL_DATA);
        assert_eq!(pixel.keyword, "PixelData");
        assert_eq!(&*pixel.vrs, &[Vr::Ob, Vr::Ow]);
        assert_eq!(pixel.vm, Vm::ONE);

        // masked 60xx hit
        let overlay = dict.entry(&Tag::new(0x6014, 0x3000));
        assert_eq!(overlay.keyword, "OverlayData");
        assert_eq!(overlay.mask, Some((0xFF00, 0xFFFF)));

        // private creator slot → placeholder entry
        let slot = dict.entry(&Tag::new(0x0029, 0x0010));
        assert_eq!(slot.keyword, "PrivateCreator");
        assert_eq!(&*slot.vrs, &[Vr::Lo]);

        // private tag without loaded creator → placeholder (creator slot
        // resolution happens at the dataset layer; raw slot 0x0010-0x00FF)
        // private exact miss + masked private miss → public masked → unknown
        let unknown = dict.entry(&Tag::new(0x0043, 0x9999));
        assert_eq!(unknown.keyword, "Unknown");
        assert_eq!(unknown.vrs.len(), 34, "fallback accepts every VR");
    }

    #[test]
    fn unknown_lookups_share_one_entry_and_allocate_nothing() {
        let dict = Dictionary::with_generated().unwrap();
        let first = dict.entry(&Tag::new(0x0043, 0x9999));
        let second = dict.entry(&Tag::new(0x0055, 0x1234));
        assert!(
            Arc::ptr_eq(&first, &second),
            "an unknown look-up returns the shared fallback"
        );
        assert_eq!(first.keyword, "Unknown");
        assert_eq!(first.vrs.len(), 34, "the fallback accepts every VR");
        assert_eq!(
            first.tag,
            Tag::UNKNOWN,
            "the shared entry uses the sentinel tag"
        );
        assert!(
            dict.find_entry(&Tag::new(0x0043, 0x9999)).is_none(),
            "callers that need the real tag still see an unknown lookup as None"
        );
    }

    #[test]
    fn private_sub_dictionary_lookup() {
        let dict = Dictionary::with_generated().unwrap();
        // pick a real private row from the generated table
        let (creator, raw) = {
            let row = &radicom_dict::generated::dict::PRIVATE_DICTIONARY[0];
            (row.creator, row)
        };
        let creator_arc = dict.intern_creator(creator);
        let tag = Tag::private(raw.group, raw.element, creator_arc.clone());
        let entry = dict.entry(&tag);
        assert_eq!(entry.keyword, raw.keyword, "private exact hit");
        assert_eq!(entry.name, raw.name);
        assert_eq!(entry.creator.as_ref().map(|c| c.as_str()), Some(creator));
    }

    #[test]
    fn a_fixed_offset_private_row_answers_other_blocks_and_dictionary_style_tags() {
        let dict = Dictionary::with_generated().unwrap();
        // A row with a fixed element (mask 0xFFFF) is stored at its canonical
        // block 0x10. The block byte of `(gggg,bbxx)` is addressing, not
        // identity, so the same row answers another block and a dictionary-style
        // `(gggg,00xx)` reference (which is how a writer names the element before
        // a creator block is claimed).
        let row = radicom_dict::generated::dict::PRIVATE_DICTIONARY
            .iter()
            .find(|row| row.element_mask == 0xFFFF && row.element & 0x00FF != 0)
            .expect("the private dictionary has fixed-offset rows");
        let creator = dict.intern_creator(row.creator);
        let block = row.element >> 8;
        let other_block = if block == 0x11 { 0x12 } else { 0x11 } << 8 | (row.element & 0x00FF);
        // (an offset of 0x00 has no dictionary-style form: that element number is
        // the group length, so the row above has a non-zero offset)
        for tag in [
            Tag::private(row.group, row.element, creator.clone()),
            Tag::private(row.group, other_block, creator.clone()),
            Tag::private(row.group, row.element & 0x00FF, creator.clone()),
        ] {
            assert_eq!(
                dict.entry(&tag).keyword,
                row.keyword,
                "{tag:?} resolves the fixed-offset row"
            );
        }
    }

    #[test]
    fn keyword_reverse_lookup() {
        let dict = Dictionary::with_generated().unwrap();
        assert_eq!(dict.tag_by_keyword("PatientID"), Some(Tag::PATIENT_ID));
        assert_eq!(dict.tag_by_keyword("PixelData"), Some(Tag::PIXEL_DATA));
        assert_eq!(dict.tag_by_keyword("NoSuchKeyword"), None);
    }

    #[test]
    fn creator_interning() {
        let dict = Dictionary::with_generated().unwrap();
        let a = dict.intern_creator("ACME 1.2");
        let b = dict.intern_creator("ACME 1.2");
        assert!(Arc::ptr_eq(&a, &b), "same name interns to one instance");
    }

    #[test]
    fn default_dictionary_one_shot_replacement() {
        // active default resolves generated entries
        assert_eq!(
            default_dictionary().entry(&Tag::PIXEL_DATA).keyword,
            "PixelData"
        );

        let custom = Dictionary::with_generated().unwrap();
        set_default_dictionary(Arc::new(custom)).unwrap();
        assert_eq!(
            default_dictionary().entry(&Tag::PIXEL_DATA).keyword,
            "PixelData"
        );

        // second replacement errors (one-shot guard)
        let again = Dictionary::with_generated().unwrap();
        assert!(set_default_dictionary(Arc::new(again)).is_err());
    }

    #[test]
    fn load_runtime_xml_and_merge() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<dictionary>
  <tag group="0008" element="0005" keyword="SpecificCharacterSet" vr="CS" vm="1">Specific Character Set</tag>
</dictionary>"#;
        let entries = load_xml(xml.as_bytes()).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].entry.keyword, "SpecificCharacterSet");
        assert_eq!(&*entries[0].entry.vrs, &[Vr::Cs]);

        let private_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<dictionaries>
  <dictionary creator="ACME 1.2">
    <tag group="0029" element="1001" keyword="AcmeWidget" vr="LO" vm="1">Acme Widget</tag>
  </dictionary>
</dictionaries>"#;
        let rows = load_xml(private_xml.as_bytes()).unwrap();
        assert_eq!(rows.len(), 1);
        let creator = rows[0]
            .entry
            .creator
            .as_ref()
            .expect("private creator attached");
        assert_eq!(creator.as_str(), "ACME 1.2");

        // merge and resolve through a private tag
        let mut dict = Dictionary::with_generated().unwrap();
        dict.merge_runtime(rows);
        let tag = Tag::private(0x0029, 0x1001, dict.intern_creator("ACME 1.2"));
        assert_eq!(dict.entry(&tag).keyword, "AcmeWidget");
    }

    #[test]
    fn xml_entities_in_names_and_attributes_are_resolved() {
        let xml = r#"<dictionary creator="ACME &amp; Co"><tag group="0029" element="1001" keyword="AcmeWidget" vr="LO" vm="1">Widget &amp; &#65;</tag></dictionary>"#;
        let rows = load_xml(xml.as_bytes()).unwrap();
        assert_eq!(rows[0].entry.name, "Widget & A");
        let creator = rows[0]
            .entry
            .creator
            .as_ref()
            .expect("private creator attached");
        assert_eq!(creator.as_str(), "ACME & Co");
    }

    #[test]
    fn gzip_xml_auto_detected() {
        let xml = r#"<dictionary><tag group="0010" element="0020" keyword="PatientID" vr="LO" vm="1">Patient ID</tag></dictionary>"#;
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        std::io::Write::write_all(&mut encoder, xml.as_bytes()).unwrap();
        let gz = encoder.finish().unwrap();
        let entries = load_xml(gz.as_slice()).unwrap();
        assert_eq!(entries[0].entry.keyword, "PatientID");
    }

    #[test]
    fn private_creator_placeholder_is_built_once() {
        let dict = Dictionary::with_generated().unwrap();
        let a = dict.entry(&Tag::new(0x0029, 0x0010));
        let b = dict.entry(&Tag::new(0x0031, 0x0010));
        assert!(
            Arc::ptr_eq(&a, &b),
            "placeholder is a shared static, not a per-call Arc"
        );
        assert_eq!(a.keyword, "PrivateCreator");
        assert_eq!(&*a.vrs, &[Vr::Lo]);
        assert_eq!(a.vm, Vm::ONE);
    }

    #[test]
    fn masked_index_prefers_first_row_across_shapes() {
        let mk = |element: u16, gm: u16, em: u16, kw: &'static str| {
            Arc::new(DictionaryEntry {
                tag: Tag::new(0x0029, element),
                mask: Some((gm, em)),
                creator: None,
                name: kw,
                keyword: kw,
                vrs: Box::new([Vr::Lo]),
                vm: Vm::ONE,
                retired: false,
            })
        };
        let mut idx = MaskedIndex::default();
        idx.push(mk(0x10F0, 0xFFFF, 0x00F0, "GeneralFirst")); // matches 0x10FF
        idx.push(mk(0x10FF, 0xFFFF, 0x00FF, "BlockLater")); // also matches 0x10FF
        assert_eq!(
            idx.find(&Tag::new(0x0029, 0x10FF)).unwrap().keyword,
            "GeneralFirst",
            "the earlier row wins even when the later one has a faster mask shape"
        );

        let mut idx2 = MaskedIndex::default();
        idx2.push(mk(0x1005, 0xFFFF, 0x00FF, "Block"));
        assert_eq!(
            idx2.find(&Tag::new(0x0029, 0x1205)).unwrap().keyword,
            "Block"
        );
    }

    #[test]
    fn resolution_order_is_private_exact_masked_placeholder_public_exact_masked_unknown() {
        let creator = Arc::new(PrivateCreator::new("ACME"));
        let pub_exact_tag = Tag::new(0x0010, 0x0020);
        let pub_masked_tag = Tag::new(0x6000, 0x0010);
        let mk = |tag: Tag, mask: Option<(u16, u16)>, kw: &'static str| {
            Arc::new(DictionaryEntry {
                tag,
                mask,
                creator: None,
                name: kw,
                keyword: kw,
                vrs: Box::new([Vr::Lo]),
                vm: Vm::ONE,
                retired: false,
            })
        };
        let mut exact = HashMap::new();
        exact.insert(
            pub_exact_tag.to_u32(),
            mk(pub_exact_tag.clone(), None, "PublicExact"),
        );
        let mut masked = MaskedIndex::default();
        masked.push(mk(
            pub_masked_tag.clone(),
            Some((0xFF00, 0xFFFF)),
            "PublicMasked",
        ));
        let mut sub = PrivateSubDict::default();
        sub.exact.insert(
            0x0029_1001,
            mk(Tag::new(0x0029, 0x1001), None, "PrivateExact"),
        );
        sub.masked.push(mk(
            Tag::new(0x0029, 0x1000),
            Some((0xFFFF, 0x00FF)),
            "PrivateMasked",
        ));
        let mut private = HashMap::new();
        private.insert("ACME".to_string(), sub);
        let dict = Dictionary {
            exact,
            masked,
            keywords: HashMap::new(),
            private: RwLock::new(private),
            creators: Mutex::new(HashMap::new()),
            keyword_creator: HashMap::new(),
        };

        let p = |element: u16| Tag::private(0x0029, element, creator.clone());
        assert_eq!(dict.entry(&p(0x1001)).keyword, "PrivateExact");
        assert_eq!(dict.entry(&p(0x1000)).keyword, "PrivateMasked");
        assert_eq!(
            dict.entry(&p(0x0010)).keyword,
            "PrivateCreator",
            "creator slot placeholder"
        );
        assert_eq!(dict.entry(&pub_exact_tag).keyword, "PublicExact");
        assert_eq!(
            dict.entry(&Tag::new(0x6014, 0x0010)).keyword,
            "PublicMasked"
        );
        assert_eq!(dict.entry(&Tag::new(0x0043, 0x9999)).keyword, "Unknown");
    }
}

#[cfg(test)]
mod extra_tests {
    use super::*;

    const XML: &[u8] = br#"<dictionary creator="ACME">
        <tag group="0029" element="10xx" keyword="AcmeThing" vr="LO/OB" vm="1-2" retired="true">Thing</tag>
        <tag group="0029" element="1001" keyword="AcmeExact" vr="LO" vm="1">Exact</tag>
        <tag group="0099" element="xx05" keyword="MaskedPublic" vr="LO" vm="1">Masked</tag>
        <tag group="0010" element="0010" keyword="PatientName" vr="PN" vm="1">Patient Name</tag>
    </dictionary>"#;

    #[test]
    fn runtime_xml_loading_merges_private_and_masked_rows() {
        let entries = load_xml(XML).unwrap();
        assert_eq!(entries.len(), 4);
        assert!(
            entries[0].entry.mask.is_some(),
            "wildcard element keeps a mask"
        );
        assert!(entries[0].entry.creator.is_some());
        assert!(entries[0].entry.retired);
        assert_eq!(format!("{}", entries[3].entry), "(0010,0010) Patient Name");

        let mut dict = Dictionary::with_generated().unwrap();
        dict.merge_runtime(entries);
        assert_eq!(dict.entry(&Tag::PATIENT_NAME).keyword, "PatientName");
    }

    #[test]
    fn malformed_runtime_xml_is_a_typed_error() {
        assert!(load_xml(
            br#"<dictionary><tag keyword="X" vr="PN" vm="1">X</tag></dictionary>"#.as_slice()
        )
        .is_err());
        assert!(load_xml(br#"<dictionary><tag group="0010" element="0010" vr="BOGUS" vm="1">X</tag></dictionary>"#.as_slice()).is_err());
        assert!(load_xml(br#"<dictionary><tag group="0010" element="0010" vr="PN" vm="bogus">X</tag></dictionary>"#.as_slice()).is_err());
        assert!(load_xml(br#"<dictionary><tag"#.as_slice()).is_err());
    }

    #[test]
    fn keyword_lookup_covers_the_unknown_branch() {
        let dict = Dictionary::with_generated().unwrap();
        assert!(dict.tag_by_keyword("NotAKeywordAtAll").is_none());
        assert!(dict.tag_by_keyword("PatientName").is_some());
    }
}

#[cfg(test)]
mod cm_regression {
    use super::*;

    #[test]
    fn cm05_empty_keyword_is_none_and_private_coords_are_real() {
        let mut dict = Dictionary::with_generated().unwrap();
        assert!(
            dict.tag_by_keyword("").is_none(),
            "empty keyword is not a tag"
        );

        let xml = br#"<dictionary creator="ACME"><tag group="0029" element="1001" keyword="AcmeWidget" vr="LO" vm="1">Widget</tag></dictionary>"#;
        let entries = load_xml(xml.as_slice()).unwrap();
        dict.merge_runtime(entries);
        let tag = dict
            .tag_by_keyword("AcmeWidget")
            .expect("private keyword resolves to a real tag");
        assert_eq!(tag.group(), 0x0029);
        assert_eq!(tag.element(), 0x1001);
        assert_eq!(tag.private_creator().map(|c| c.as_str()), Some("ACME"));
    }

    #[test]
    fn cma05_merge_runtime_public_entry_is_keyword_searchable() {
        let xml = br#"<dictionary><tag group="7776" element="0001" keyword="Cma05RuntimeOwned" vr="LO" vm="1">Owned</tag></dictionary>"#;
        let entries = load_xml(xml.as_slice()).unwrap();
        let mut dict = Dictionary::with_generated().unwrap();
        assert!(
            dict.tag_by_keyword("Cma05RuntimeOwned").is_none(),
            "not present before the merge"
        );
        dict.merge_runtime(entries);
        assert_eq!(
            dict.tag_by_keyword("Cma05RuntimeOwned"),
            Some(Tag::new(0x7776, 0x0001)),
            "a merged public entry is reachable by keyword"
        );
    }

    #[test]
    fn cm11_self_closing_tag_is_loaded() {
        let xml = br#"<dictionary><tag group="0010" element="0010" keyword="PatientName" vr="PN" vm="1"/></dictionary>"#;
        let entries = load_xml(xml.as_slice()).unwrap();
        assert_eq!(entries.len(), 1, "self-closing <tag/> must not be dropped");
        assert_eq!(entries[0].entry.keyword, "PatientName");
        assert_eq!(entries[0].entry.tag, Tag::new(0x0010, 0x0010));

        // A self-closing tag at the end of a private <dictionary> must keep
        // that block's creator and not leak it into the next dictionary.
        let xml2 = br#"<dictionaries><dictionary creator="ACME"><tag group="0029" element="1001" keyword="AcmeWidget" vr="LO" vm="1"/></dictionary><dictionary><tag group="0010" element="0010" keyword="PatientName" vr="PN" vm="1"/></dictionary></dictionaries>"#;
        let entries = load_xml(xml2.as_slice()).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(
            entries[0].entry.creator.as_ref().map(|c| c.as_str()),
            Some("ACME")
        );
        assert!(entries[1].entry.creator.is_none());
    }
}

#[cfg(test)]
mod coverage_tests {
    use super::*;

    #[test]
    fn merge_runtime_of_a_masked_public_entry_lands_in_the_masked_list() {
        let mut dict = Dictionary::with_generated().unwrap();
        let entry = Arc::new(DictionaryEntry {
            tag: Tag::new(0x7776, 0x0010),
            mask: Some((0xFFFF, 0x00F0)),
            creator: None,
            name: "CoverageMasked",
            keyword: "CoverageMasked",
            vrs: Box::new([Vr::Lo]),
            vm: Vm::ONE,
            retired: false,
        });
        dict.merge_runtime(vec![RuntimeEntry { entry }]);
        assert_eq!(
            dict.entry(&Tag::new(0x7776, 0x0010)).keyword,
            "CoverageMasked"
        );
    }

    #[test]
    fn back_to_back_self_closing_tags_and_an_unknown_attribute() {
        // two self-closing siblings exercise the pending-flush-before-next-tag
        // path; the unexpected attribute exercises the ignored-attribute arm.
        let xml = br#"<dictionary>
            <tag group="0010" element="0010" keyword="CovA" vr="PN" vm="1"/>
            <tag group="0010" element="0020" keyword="CovB" vr="LO" vm="1" extra="ignored"/>
        </dictionary>"#;
        let entries = load_xml(xml.as_slice()).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].entry.keyword, "CovA");
        assert_eq!(entries[1].entry.keyword, "CovB");
    }

    #[test]
    fn a_pending_self_closing_tag_is_flushed_at_eof() {
        let xml = br#"<tag group="0010" element="0010" keyword="CovEof" vr="PN" vm="1"/>"#;
        let entries = load_xml(xml.as_slice()).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].entry.keyword, "CovEof");
    }
}
