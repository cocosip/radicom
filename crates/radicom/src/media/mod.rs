//! DICOMDIR — the Media Storage Directory (MEDIA-01).
//!
//! A DICOMDIR is a normal DICOM file whose dataset holds a flat
//! `DirectoryRecordSequence` (0004,1220). The hierarchy is expressed by record
//! offsets: `OffsetOfNextDirectoryRecord` (0004,1400) links the next sibling,
//! `OffsetOfReferencedLowerLevelDirectoryEntity` (0004,1420) the first child,
//! and `OffsetOfFirstRootDirectoryRecord` (0004,1200) the first root record.
//!
//! Writing encodes the directory once: the offsets start as fixed-width
//! placeholders, the record items and offset attributes are located in the
//! encoded bytes, and the values are patched in place. No pre-measure pass is
//! needed, so every string value is charset-encoded only when it is written.

use crate::error::{Error, FileError};
use crate::io::file::{DicomFile, FileFormat, ReadOptions};
use crate::io::writer::WriteOptions;
use crate::model::dataset::Dataset;
use crate::model::endian::Endian;
use crate::model::tag::Tag;
use crate::model::transfer_syntax::syntaxes;
use crate::model::vr::Vr;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

pub mod icon;
pub mod scanner;
pub use icon::{attach_icon, BasicIconGenerator, IconGenerator};
pub use scanner::{
    scan_directory, scan_directory_with_control, DicomDirectoryBuilder, Glob, ScanControl,
    ScanErrorPolicy, ScanEvent, ScanOptions, ScanSummary, ScanVisitor,
};

/// Tags of the media storage directory.
pub mod tags {
    use crate::model::tag::Tag;

    /// (0004,1130) File-set ID.
    pub const FILE_SET_ID: Tag = Tag::FILE_SET_ID;
    /// (0004,1200) Offset of the first root directory record.
    pub const OFFSET_FIRST_ROOT: Tag =
        Tag::OFFSET_OF_THE_FIRST_DIRECTORY_RECORD_OF_THE_ROOT_DIRECTORY_ENTITY;
    /// (0004,1202) Offset of the last root directory record.
    pub const OFFSET_LAST_ROOT: Tag =
        Tag::OFFSET_OF_THE_LAST_DIRECTORY_RECORD_OF_THE_ROOT_DIRECTORY_ENTITY;
    /// (0004,1212) File-set consistency flag.
    pub const FILE_SET_CONSISTENCY_FLAG: Tag = Tag::FILE_SET_CONSISTENCY_FLAG;
    /// (0004,1220) Directory record sequence.
    pub const DIR_RECORD_SEQUENCE: Tag = Tag::DIRECTORY_RECORD_SEQUENCE;
    /// (0004,1400) Offset of the next directory record.
    pub const OFFSET_NEXT: Tag = Tag::OFFSET_OF_THE_NEXT_DIRECTORY_RECORD;
    /// (0004,1410) Record in-use flag.
    pub const RECORD_IN_USE_FLAG: Tag = Tag::RECORD_IN_USE_FLAG;
    /// (0004,1420) Offset of the referenced lower level entity.
    pub const OFFSET_LOWER: Tag = Tag::OFFSET_OF_REFERENCED_LOWER_LEVEL_DIRECTORY_ENTITY;
    /// (0004,1430) Directory record type.
    pub const RECORD_TYPE: Tag = Tag::DIRECTORY_RECORD_TYPE;
    /// (0004,1500) Referenced file ID.
    pub const REFERENCED_FILE_ID: Tag = Tag::REFERENCED_FILE_ID;
    /// (0004,1510) Referenced SOP class UID in file.
    pub const REFERENCED_SOP_CLASS: Tag = Tag::REFERENCED_SOP_CLASS_UID_IN_FILE;
    /// (0004,1511) Referenced SOP instance UID in file.
    pub const REFERENCED_SOP_INSTANCE: Tag = Tag::REFERENCED_SOP_INSTANCE_UID_IN_FILE;
    /// (0004,1512) Referenced transfer syntax UID in file.
    pub const REFERENCED_TRANSFER_SYNTAX: Tag = Tag::REFERENCED_TRANSFER_SYNTAX_UID_IN_FILE;

    /// (0010,0010) Patient's Name.
    pub const PATIENT_NAME: Tag = Tag::PATIENT_NAME;
    /// (0010,0020) Patient ID.
    pub const PATIENT_ID: Tag = Tag::PATIENT_ID;
    /// (0020,000D) Study Instance UID.
    pub const STUDY_INSTANCE_UID: Tag = Tag::STUDY_INSTANCE_UID;
    /// (0020,000E) Series Instance UID.
    pub const SERIES_INSTANCE_UID: Tag = Tag::SERIES_INSTANCE_UID;
    /// (0008,0016) SOP Class UID.
    pub const SOP_CLASS_UID: Tag = Tag::SOP_CLASS_UID;
    /// (0008,0018) SOP Instance UID.
    pub const SOP_INSTANCE_UID: Tag = Tag::SOP_INSTANCE_UID;
}

/// The SOP class of a media storage directory.
pub const MEDIA_STORAGE_DIRECTORY_SOP_CLASS: &str = crate::uids::MEDIA_STORAGE_DIRECTORY_STORAGE;

/// Waveform Presentation State uses the `WF PRESENTATION` record type (F.5.49).
const WF_PRESENTATION_RECORD: &str = "WF PRESENTATION";

/// Directory record types (PS3.3 F.5).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum RecordType {
    /// PATIENT: the root record holding one patient's studies.
    Patient,
    /// STUDY: one study of the patient.
    Study,
    /// SERIES: one series of the study.
    Series,
    /// IMAGE: one image instance of the series.
    Image,
    /// SR DOCUMENT: one Structured Report instance of the series.
    SrDocument,
    /// KEY OBJECT DOC: one Key Object Selection Document instance of the series.
    KeyObject,
    /// PRESENTATION: one presentation state instance of the series.
    Presentation,
    /// Any other record type, kept verbatim so unknown trees round-trip.
    Other(String),
}

impl RecordType {
    /// The DICOM CS text of this record type.
    pub fn as_str(&self) -> &str {
        match self {
            RecordType::Patient => "PATIENT",
            RecordType::Study => "STUDY",
            RecordType::Series => "SERIES",
            RecordType::Image => "IMAGE",
            RecordType::SrDocument => "SR DOCUMENT",
            RecordType::KeyObject => "KEY OBJECT DOC",
            RecordType::Presentation => "PRESENTATION",
            RecordType::Other(raw) => raw.as_str(),
        }
    }

    /// Parses a Directory Record Type CS text; an unknown name is kept verbatim.
    pub fn parse(text: &str) -> Self {
        match text.trim() {
            "PATIENT" => RecordType::Patient,
            "STUDY" => RecordType::Study,
            "SERIES" => RecordType::Series,
            "IMAGE" => RecordType::Image,
            "SR DOCUMENT" => RecordType::SrDocument,
            "KEY OBJECT DOC" => RecordType::KeyObject,
            "PRESENTATION" => RecordType::Presentation,
            other => RecordType::Other(other.to_string()),
        }
    }

    /// The exact directory record type for `sop_class` (PS3.3 F.5).
    ///
    /// The broad storage category supplies the default record type; classes
    /// whose F.5 table defines a distinct leaf type (`WF PRESENTATION`) are
    /// resolved here before the record is written or indexed.
    fn for_sop_class(sop_class: &str) -> Self {
        use crate::uids;
        match sop_class.trim() {
            uids::WAVEFORM_PRESENTATION_STATE_STORAGE
            | uids::WAVEFORM_ACQUISITION_PRESENTATION_STATE_STORAGE => {
                RecordType::Other(WF_PRESENTATION_RECORD.to_string())
            }
            _ => StorageCategory::of_sop_class(sop_class).record_type(),
        }
    }

    fn is_waveform_presentation(&self) -> bool {
        matches!(self, RecordType::Other(raw) if raw == WF_PRESENTATION_RECORD)
    }
}

/// The storage categories a leaf record can index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageCategory {
    /// A single image instance.
    Image,
    /// A Structured Report document.
    SrDocument,
    /// A Key Object Selection Document.
    KeyObject,
    /// A presentation state object.
    Presentation,
}

impl StorageCategory {
    /// Maps a file's SOP class to its broad storage category.
    ///
    /// The UID *constants* below come from the generated table, so they cannot
    /// drift, but the list of SR and presentation-state classes is maintained by
    /// hand (the dictionary has no DICOMDIR record-type column). A class this
    /// match does not name falls back to [`StorageCategory::Image`], which is
    /// the DICOMDIR default for an instance without a dedicated record type —
    /// so adding a new SR or presentation-state SOP class means adding it here
    /// (FEAT-13).
    ///
    /// The category selects key policy and validation rules; a category can
    /// contain a more specific leaf record type, resolved by
    /// `RecordType::for_sop_class` before writing the stored (0004,1430) kind.
    pub fn of_sop_class(sop_class: &str) -> StorageCategory {
        use crate::uids;
        match sop_class.trim() {
            // Basic/Enhanced/Comprehensive/Extensible SR, Comprehensive 3D SR,
            // Mammography/Chest/Colon CAD SR, radiation dose SRs, procedure
            // log, acquisition context, and the newer SR document classes
            uids::BASIC_TEXT_SR_STORAGE
            | uids::ENHANCED_SR_STORAGE
            | uids::COMPREHENSIVE_SR_STORAGE
            | uids::COMPREHENSIVE3_DSR_STORAGE
            | uids::EXTENSIBLE_SR_STORAGE
            | uids::MAMMOGRAPHY_CADSR_STORAGE
            | uids::CHEST_CADSR_STORAGE
            | uids::X_RAY_RADIATION_DOSE_SR_STORAGE
            | uids::RADIOPHARMACEUTICAL_RADIATION_DOSE_SR_STORAGE
            | uids::COLON_CADSR_STORAGE
            | uids::IMPLANTATION_PLAN_SR_STORAGE
            | uids::ACQUISITION_CONTEXT_SR_STORAGE
            | uids::SIMPLIFIED_ADULT_ECHO_SR_STORAGE
            | uids::PATIENT_RADIATION_DOSE_SR_STORAGE
            | uids::PLANNED_IMAGING_AGENT_ADMINISTRATION_SR_STORAGE
            | uids::PERFORMED_IMAGING_AGENT_ADMINISTRATION_SR_STORAGE
            | uids::ENHANCED_X_RAY_RADIATION_DOSE_SR_STORAGE
            | uids::WAVEFORM_ANNOTATION_SR_STORAGE => StorageCategory::SrDocument,
            // PS3.3 F.5.26: a Key Object Selection Document has its own
            // KEY OBJECT DOC record type, not SR DOCUMENT.
            uids::KEY_OBJECT_SELECTION_DOCUMENT_STORAGE => StorageCategory::KeyObject,
            // Presentation states, structured displays, and waveform
            // presentation states (PS3.3 F.5.23/F.5.49), including the
            // volumetric/MPR presentation states
            uids::GRAYSCALE_SOFTCOPY_PRESENTATION_STATE_STORAGE
            | uids::COLOR_SOFTCOPY_PRESENTATION_STATE_STORAGE
            | uids::PSEUDO_COLOR_SOFTCOPY_PRESENTATION_STATE_STORAGE
            | uids::BLENDING_SOFTCOPY_PRESENTATION_STATE_STORAGE
            | uids::XAXRF_GRAYSCALE_SOFTCOPY_PRESENTATION_STATE_STORAGE
            | uids::GRAYSCALE_PLANAR_MPR_VOLUMETRIC_PRESENTATION_STATE_STORAGE
            | uids::COMPOSITING_PLANAR_MPR_VOLUMETRIC_PRESENTATION_STATE_STORAGE
            | uids::ADVANCED_BLENDING_PRESENTATION_STATE_STORAGE
            | uids::VOLUME_RENDERING_VOLUMETRIC_PRESENTATION_STATE_STORAGE
            | uids::SEGMENTED_VOLUME_RENDERING_VOLUMETRIC_PRESENTATION_STATE_STORAGE
            | uids::MULTIPLE_VOLUME_RENDERING_VOLUMETRIC_PRESENTATION_STATE_STORAGE
            | uids::VARIABLE_MODALITY_LUT_SOFTCOPY_PRESENTATION_STATE_STORAGE
            | uids::BASIC_STRUCTURED_DISPLAY_STORAGE
            | uids::WAVEFORM_PRESENTATION_STATE_STORAGE
            | uids::WAVEFORM_ACQUISITION_PRESENTATION_STATE_STORAGE => {
                StorageCategory::Presentation
            }
            _ => StorageCategory::Image,
        }
    }

    /// The default directory record type for this broad category.
    ///
    /// A class with a more specific leaf type (`WF PRESENTATION`) is dispatched
    /// through `RecordType::for_sop_class`; this remains the category default.
    pub fn record_type(self) -> RecordType {
        match self {
            StorageCategory::Image => RecordType::Image,
            StorageCategory::SrDocument => RecordType::SrDocument,
            StorageCategory::KeyObject => RecordType::KeyObject,
            StorageCategory::Presentation => RecordType::Presentation,
        }
    }
}

/// One directory record, plus the parent the tree view uses.
#[derive(Debug, Clone)]
pub struct DirectoryRecord {
    /// The record's dataset, one DirectoryRecordSequence item.
    pub dataset: Dataset,
    /// Parent record index; `None` for a root record.
    pub parent: Option<usize>,
}

impl DirectoryRecord {
    /// The record type from (0004,1430); `Other` with empty text when absent.
    pub fn record_type(&self) -> RecordType {
        self.dataset
            .try_get_str_ref(tags::RECORD_TYPE)
            .map(RecordType::parse)
            .unwrap_or_else(|| RecordType::Other(String::new()))
    }

    /// `(0004,1500)` as a path; the stored form is `\`-separated.
    pub fn referenced_file_id(&self) -> Option<PathBuf> {
        let id = self.dataset.try_get_str_ref(tags::REFERENCED_FILE_ID)?;
        let mut path = PathBuf::new();
        for part in id.split('\\').filter(|part| !part.is_empty()) {
            path.push(part);
        }
        Some(path)
    }

    /// (0004,1510) Referenced SOP Class UID in File, trimmed.
    pub fn sop_class_uid(&self) -> Option<String> {
        trimmed(&self.dataset, tags::REFERENCED_SOP_CLASS)
    }

    /// (0004,1511) Referenced SOP Instance UID in File, trimmed.
    pub fn sop_instance_uid(&self) -> Option<String> {
        trimmed(&self.dataset, tags::REFERENCED_SOP_INSTANCE)
    }

    /// (0004,1512) Referenced Transfer Syntax UID in File, trimmed.
    pub fn transfer_syntax_uid(&self) -> Option<String> {
        trimmed(&self.dataset, tags::REFERENCED_TRANSFER_SYNTAX)
    }

    /// (0010,0020) Patient ID of the record, trimmed.
    pub fn patient_id(&self) -> Option<String> {
        trimmed(&self.dataset, tags::PATIENT_ID)
    }

    /// (0020,000D) Study Instance UID of the record, trimmed.
    pub fn study_uid(&self) -> Option<String> {
        trimmed(&self.dataset, tags::STUDY_INSTANCE_UID)
    }

    /// (0020,000E) Series Instance UID of the record, trimmed.
    pub fn series_uid(&self) -> Option<String> {
        trimmed(&self.dataset, tags::SERIES_INSTANCE_UID)
    }
}

impl std::fmt::Display for DirectoryRecord {
    /// fo-dicom `DicomDirectoryRecord.ToString()`: the record dataset dump.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.dataset.to_dump_string())
    }
}

fn trimmed(dataset: &Dataset, tag: Tag) -> Option<String> {
    dataset.try_get_str(tag).map(|s| s.trim().to_string())
}

/// The four records associated with one file added to a DICOMDIR.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DicomDirectoryEntry {
    /// Patient record index.
    pub patient: usize,
    /// Study record index.
    pub study: usize,
    /// Series record index.
    pub series: usize,
    /// Image/SR/presentation record index.
    pub instance: usize,
}

/// A media storage directory: the file plus its record list.
///
/// Records are stored in the order they appear in the sequence; `parent`
/// carries the hierarchy, so sibling order is the order of insertion.
#[derive(Debug, Clone)]
pub struct DicomDirectory {
    file: DicomFile,
    records: Vec<DirectoryRecord>,
    roots: Vec<usize>,
    /// parent record index → child record indices, in sibling (ascending index)
    /// order. Kept in sync at every internal `records` insertion so `children`
    /// is O(children) instead of a full-table scan (which made rebuild O(n²)).
    children_by_parent: HashMap<usize, Vec<usize>>,
    record_index: RecordIndex,
}

#[derive(Debug, Clone, Default)]
struct RecordIndex {
    file_ids: HashSet<String>,
    levels: HashMap<RecordType, HashMap<String, usize>>,
    children: HashMap<(usize, RecordType), HashMap<String, usize>>,
}

impl RecordIndex {
    fn insert(&mut self, index: usize, record: &DirectoryRecord) {
        if let Some(file_id) = record.dataset.try_get_str(tags::REFERENCED_FILE_ID) {
            self.file_ids.insert(file_id);
        }
        let kind = record.record_type();
        let waveform = kind.is_waveform_presentation();
        let (key, is_level) = match kind {
            RecordType::Patient => (record.patient_id(), true),
            RecordType::Study => (record.study_uid(), true),
            RecordType::Series => (record.series_uid(), true),
            RecordType::Image
            | RecordType::SrDocument
            | RecordType::KeyObject
            | RecordType::Presentation => (record.sop_instance_uid(), false),
            RecordType::Other(_) if waveform => (record.sop_instance_uid(), false),
            RecordType::Other(_) => return,
        };
        let Some(key) = key else { return };
        if kind != RecordType::Patient {
            if let Some(parent) = record.parent {
                self.children
                    .entry((parent, kind.clone()))
                    .or_default()
                    .entry(key.clone())
                    .or_insert(index);
            }
        }
        if is_level {
            self.levels
                .entry(kind)
                .or_default()
                .entry(key)
                .or_insert(index);
        }
    }

    fn find_level(&self, kind: RecordType, key: &str) -> Option<usize> {
        self.levels.get(&kind)?.get(key).copied()
    }

    fn find_child(&self, parent: usize, kind: RecordType, uid: &str) -> Option<usize> {
        self.children.get(&(parent, kind))?.get(uid).copied()
    }
}

/// Builds the parent → children adjacency from the records' `parent` links.
fn build_children_map(records: &[DirectoryRecord]) -> HashMap<usize, Vec<usize>> {
    let mut map: HashMap<usize, Vec<usize>> = HashMap::new();
    for (index, record) in records.iter().enumerate() {
        if let Some(parent) = record.parent {
            map.entry(parent).or_default().push(index);
        }
    }
    map
}

impl DicomDirectory {
    /// Creates an empty directory with `file_set_id` (step 3).
    ///
    /// The File-set ID is optional (PS3.3 F.3.2: Type 2), so an empty string is
    /// legal.
    ///
    /// # Panics
    ///
    /// Panics if `file_set_id` is longer than 16 characters or holds characters
    /// outside `[A-Z0-9_ ]` (VR CS). Use [`Self::try_new`] to handle a
    /// user/file-derived identifier without panicking.
    pub fn new(file_set_id: impl Into<String>) -> Self {
        Self::try_new(file_set_id).expect("DICOMDIR FileSetID must be a valid CS value")
    }

    /// Creates an empty directory, returning an error for an invalid FileSetID.
    pub fn try_new(file_set_id: impl Into<String>) -> Result<Self, Error> {
        let file_set_id = file_set_id.into();
        // PS3.3 F.3.2: File-set ID is Type 2 (an empty value is conformant), VR
        // CS, and at most 16 characters. The CS validator enforces both.
        crate::validation::validate_string(Vr::Cs, &file_set_id)
            .map_err(|reason| record_error(format!("DICOMDIR FileSetID is invalid: {reason}")))?;
        let mut dataset = Dataset::new();
        dataset.insert_str(tags::FILE_SET_ID, Vr::Cs, file_set_id);
        dataset.insert_value(tags::FILE_SET_CONSISTENCY_FLAG, 0u16);
        dataset.insert_sequence(tags::DIR_RECORD_SEQUENCE);
        dataset.set_transfer_syntax(syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone());

        let mut file_meta = Dataset::new();
        file_meta.insert_str(
            Tag::MEDIA_STORAGE_SOP_CLASS_UID,
            Vr::Ui,
            MEDIA_STORAGE_DIRECTORY_SOP_CLASS,
        );
        // The Basic Directory IOD has no SOP Common module, so the directory's
        // identity is the file meta's MediaStorageSOPInstanceUID (0002,0003), not
        // a dataset (0008,0018). Keep the generated value there once so it stays
        // stable across saves and loads.
        file_meta.insert_str(
            Tag::MEDIA_STORAGE_SOP_INSTANCE_UID,
            Vr::Ui,
            crate::model::uid::Uid::generate_value(),
        );
        let mut file = DicomFile::from_dataset(dataset);
        file.file_meta = file_meta;
        file.format = FileFormat::Dicom3;

        Ok(DicomDirectory {
            file,
            records: Vec::new(),
            roots: Vec::new(),
            children_by_parent: HashMap::new(),
            record_index: RecordIndex::default(),
        })
    }

    /// Opens and stitches an existing DICOMDIR.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, Error> {
        let path = path.as_ref();
        let bytes = std::fs::read(path)
            .map_err(|e| Error::File(FileError::Other(format!("{}: {e}", path.display()))))?;
        Self::from_bytes(&bytes)
    }

    /// Parses a DICOMDIR from bytes.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, Error> {
        let mut file = DicomFile::from_bytes(bytes, &ReadOptions::default())?;
        // The record positions are scanned out of the *source* bytes, so its
        // byte order must be captured before the dataset is normalized below.
        let little_endian = file.dataset.transfer_syntax().endian() == Endian::Little;
        // PS3.10 : the media directory is always Explicit VR Little Endian.
        // Normalizing on load keeps a re-save conformant even when the source
        // used another transfer syntax.
        if file.dataset.transfer_syntax().uid() != syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.uid()
            || file.dataset.transfer_syntax().is_encapsulated()
        {
            file.dataset
                .set_transfer_syntax(syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone());
        }
        // The Basic Directory IOD has no SOP Common module: its identity lives in
        // the file meta group. A source file that omitted (0002,0003) still needs
        // one to be re-saved, so generate it once here and keep it thereafter.
        if file
            .file_meta
            .try_get_str(Tag::MEDIA_STORAGE_SOP_INSTANCE_UID)
            .is_none()
        {
            file.file_meta.insert_str(
                Tag::MEDIA_STORAGE_SOP_INSTANCE_UID,
                Vr::Ui,
                crate::model::uid::Uid::generate_value(),
            );
        }
        let (records, roots) = stitch(bytes, &file.dataset, little_endian);
        let children_by_parent = build_children_map(&records);
        let mut record_index = RecordIndex::default();
        for (index, record) in records.iter().enumerate() {
            record_index.insert(index, record);
        }
        Ok(DicomDirectory {
            file,
            records,
            roots,
            children_by_parent,
            record_index,
        })
    }

    /// The backing DICOMDIR file: its file meta and its dataset.
    pub fn file(&self) -> &DicomFile {
        &self.file
    }

    /// Every directory record, in (0004,1220) sequence order.
    pub fn records(&self) -> &[DirectoryRecord] {
        &self.records
    }

    /// Indexes of the root records, in sibling order.
    pub fn roots(&self) -> &[usize] {
        &self.roots
    }

    /// (0004,1130) File-set ID, trimmed.
    pub fn file_set_id(&self) -> Option<String> {
        trimmed(&self.file.dataset, tags::FILE_SET_ID)
    }

    /// Direct children of `index`, in sibling order.
    pub fn children(&self, index: usize) -> Vec<usize> {
        self.children_by_parent
            .get(&index)
            .cloned()
            .unwrap_or_default()
    }

    /// Every record in depth-first order with its depth.
    ///
    /// A corrupt directory whose offset links form a cycle is walked safely
    /// (each record is emitted at most once) instead of recursing forever.
    pub fn walk(&self) -> Vec<(usize, usize)> {
        let mut out = Vec::new();
        let mut visited = vec![false; self.records.len()];
        // The adjacency is maintained on every mutation (`push_record`/`rebuild`),
        // so rebuilding it here would only rescan the records.
        let children = &self.children_by_parent;
        // An explicit stack instead of recursion: a crafted chain of N nested
        // records would otherwise consume N stack frames (a deep file overflows
        // the default thread stack). Children are pushed in reverse so the pop
        // order stays the recursion's pre-order.
        let mut stack: Vec<(usize, usize)> = self
            .roots
            .iter()
            .rev()
            .map(|root| (*root, 0usize))
            .collect();
        while let Some((index, depth)) = stack.pop() {
            if index >= self.records.len() || visited[index] {
                continue;
            }
            visited[index] = true;
            out.push((index, depth));
            if let Some(kids) = children.get(&index) {
                for &child in kids.iter().rev() {
                    stack.push((child, depth + 1));
                }
            }
        }
        out
    }

    /// Validates the record tree): a valid FileSetID (it may be empty —
    /// Type 2), every parent/root index in range, roots without a parent, no
    /// cycles, and no record unreachable from a root. A DICOMDIR parsed from
    /// untrusted bytes can violate any of these.
    pub fn validate(&self) -> Result<(), Error> {
        let Some(id) = self.file_set_id() else {
            return Err(record_error("DICOMDIR has no FileSetID (0004,1130)"));
        };
        // Type 2: the attribute must be present, but the value may be empty.
        crate::validation::validate_string(Vr::Cs, &id)
            .map_err(|reason| record_error(format!("DICOMDIR FileSetID is invalid: {reason}")))?;
        let count = self.records.len();
        for (index, record) in self.records.iter().enumerate() {
            if let Some(parent) = record.parent {
                if parent == index || parent >= count {
                    return Err(record_error(format!(
                        "record {index} has an invalid parent {parent}"
                    )));
                }
            }
        }
        for &root in &self.roots {
            if root >= count {
                return Err(record_error(format!("root offset {root} is out of range")));
            }
            if self.records[root].parent.is_some() {
                return Err(record_error(format!("root record {root} has a parent")));
            }
        }
        // 0 = unvisited, 1 = on the current path, 2 = finished
        let mut state = vec![0u8; count];
        // The adjacency is maintained on every mutation, so it already reflects
        // `records`; rescanning them here would be redundant.
        let children = &self.children_by_parent;
        // Iterative DFS (enter/leave marks) keeps a crafted deep tree off the
        // call stack; the recursion used one frame per level.
        let mut stack: Vec<(usize, bool)> = Vec::new();
        for &root in &self.roots {
            stack.push((root, false));
            while let Some((index, leaving)) = stack.pop() {
                if leaving {
                    state[index] = 2;
                    continue;
                }
                match state[index] {
                    1 => return Err(record_error("DICOMDIR record tree contains a cycle")),
                    2 => continue,
                    _ => {}
                }
                state[index] = 1;
                stack.push((index, true));
                if let Some(kids) = children.get(&index) {
                    for &child in kids.iter().rev() {
                        stack.push((child, false));
                    }
                }
            }
        }
        if state.contains(&0) {
            return Err(record_error("a record is not reachable from any root"));
        }
        Ok(())
    }

    /// The first record matching `kind` and `key`, searching level records.
    pub fn find_patient(&self, patient_id: &str) -> Option<usize> {
        self.record_index
            .find_level(RecordType::Patient, patient_id)
    }

    /// The index of the STUDY record with `study_uid`.
    pub fn find_study(&self, study_uid: &str) -> Option<usize> {
        self.record_index.find_level(RecordType::Study, study_uid)
    }

    /// The index of the SERIES record with `series_uid`.
    pub fn find_series(&self, series_uid: &str) -> Option<usize> {
        self.record_index.find_level(RecordType::Series, series_uid)
    }

    /// Adds `file` to the hierarchy under `referenced_file_id`.
    ///
    /// The PATIENT, STUDY and SERIES records are found by key or created, then
    /// the leaf record is appended with its `(0004,1510..1512)` references.
    pub fn add_file(
        &mut self,
        file: &DicomFile,
        referenced_file_id: impl AsRef<Path>,
    ) -> Result<&mut Self, Error> {
        self.add_file_inner(file, referenced_file_id.as_ref(), None)?;
        Ok(self)
    }

    /// Adds `file` and returns the patient, study, series and leaf record indices.
    pub fn add_file_entry(
        &mut self,
        file: &DicomFile,
        referenced_file_id: impl AsRef<Path>,
    ) -> Result<DicomDirectoryEntry, Error> {
        self.add_file_inner(file, referenced_file_id.as_ref(), None)
    }

    /// Like [`add_file`](Self::add_file) but also attaches an icon built by
    /// `generator` as `(0088,0200) IconImageSequence` (MEDIA-02).
    pub fn add_file_with_icon(
        &mut self,
        file: &DicomFile,
        referenced_file_id: impl AsRef<Path>,
        generator: &dyn IconGenerator,
    ) -> Result<&mut Self, Error> {
        self.add_file_inner(file, referenced_file_id.as_ref(), Some(generator))?;
        Ok(self)
    }

    /// Like [`add_file_entry`](Self::add_file_entry), also attaching an icon.
    pub fn add_file_entry_with_icon(
        &mut self,
        file: &DicomFile,
        referenced_file_id: impl AsRef<Path>,
        generator: &dyn IconGenerator,
    ) -> Result<DicomDirectoryEntry, Error> {
        self.add_file_inner(file, referenced_file_id.as_ref(), Some(generator))
    }

    fn add_file_inner(
        &mut self,
        file: &DicomFile,
        referenced_file_id: &Path,
        generator: Option<&dyn IconGenerator>,
    ) -> Result<DicomDirectoryEntry, Error> {
        let dataset = &file.dataset;
        let study_uid = required(dataset, tags::STUDY_INSTANCE_UID, "Study Instance UID")?;
        let series_uid = required(dataset, tags::SERIES_INSTANCE_UID, "Series Instance UID")?;
        let sop_class = required(dataset, tags::SOP_CLASS_UID, "SOP Class UID")?;
        let sop_instance = required(dataset, tags::SOP_INSTANCE_UID, "SOP Instance UID")?;
        let file_id = path_to_file_id(referenced_file_id)?;
        let record_kind = RecordType::for_sop_class(&sop_class);

        // Every key is derived from the source; validate the Type 1 keys of
        // every record this file contributes to before creating anything, so a
        // missing key is neither invented nor leaves a partial hierarchy.
        validate_source_type_one(dataset, &RecordType::Patient)?;
        validate_source_type_one(dataset, &RecordType::Study)?;
        validate_source_type_one(dataset, &RecordType::Series)?;
        validate_source_type_one(dataset, &record_kind)?;
        let verification = latest_verification(dataset, &record_kind)?;

        // trim like `find_patient` compares, else "P1 " and "P1" become two
        // distinct patient records (duplicated hierarchy)
        let patient_id = required(dataset, tags::PATIENT_ID, "PatientID")?;

        // ReferencedFileID must identify one file: two records claiming the same
        // relative path would describe the same file twice. Check before creating
        // any PATIENT/STUDY/SERIES record so a rejected duplicate leaves the
        // directory unchanged. A repeat of the same instance — under the same
        // chain, or under another hierarchy when that instance already owns the
        // file ID — stays idempotent (FEAT-14); the HashSet lookup keeps the
        // normal non-duplicate path free of record scans.
        if self.record_index.file_ids.contains(&file_id) {
            let existing = self.find_patient(&patient_id).and_then(|patient| {
                let study = self
                    .record_index
                    .find_child(patient, RecordType::Study, &study_uid)?;
                let series =
                    self.record_index
                        .find_child(study, RecordType::Series, &series_uid)?;
                let instance =
                    self.find_indexed_leaf(series, &record_kind, &sop_instance, &sop_class)?;
                let leaf = self.records.get(instance)?;
                let leaf_file_id = leaf.dataset.try_get_str(tags::REFERENCED_FILE_ID);
                if leaf_file_id.as_deref() == Some(file_id.as_str()) {
                    return Some(DicomDirectoryEntry {
                        patient,
                        study,
                        series,
                        instance,
                    });
                }
                // The same instance already exists in this hierarchy under
                // another file ID: it is still an idempotent repeat only when
                // the requested file ID is owned by that same instance.
                if self
                    .existing_file_id_owner(&file_id, &sop_instance, &sop_class)
                    .is_some()
                {
                    return Some(DicomDirectoryEntry {
                        patient,
                        study,
                        series,
                        instance,
                    });
                }
                None
            });
            if let Some(entry) = existing {
                return Ok(entry);
            }
            // Same instance under a new hierarchy (FEAT-14): the instance
            // already owns this file ID, so return the owning entry and create
            // nothing for the new chain.
            if let Some(entry) = self.existing_file_id_owner(&file_id, &sop_instance, &sop_class) {
                return Ok(entry);
            }
            return Err(record_error(format!(
                "duplicate Referenced File ID {file_id}: another record already indexes that file"
            )));
        }

        let patient = match self.find_patient(&patient_id) {
            Some(index) => index,
            None => {
                let mut record = level_record(RecordType::Patient, dataset);
                record
                    .dataset
                    .insert_str(tags::PATIENT_ID, Vr::Lo, patient_id.clone());
                validate_type_one(&record.dataset, &RecordType::Patient)?;
                self.push_record(record)
            }
        };

        let study = self.find_or_create_child(patient, RecordType::Study, &study_uid, dataset)?;
        let series = self.find_or_create_child(study, RecordType::Series, &series_uid, dataset)?;

        // fo-dicom `CreateImageRecord`: an existing record for this SOP instance
        // is returned instead of appending a second one (FEAT-14).
        if let Some(instance) =
            self.find_indexed_leaf(series, &record_kind, &sop_instance, &sop_class)
        {
            return Ok(DicomDirectoryEntry {
                patient,
                study,
                series,
                instance,
            });
        }

        let mut record = Dataset::new();
        record.insert_str(tags::RECORD_TYPE, Vr::Cs, record_kind.as_str());
        record.insert_value(tags::RECORD_IN_USE_FLAG, 0xFFFFu16);
        record.insert_str(tags::REFERENCED_SOP_CLASS, Vr::Ui, sop_class);
        record.insert_str(tags::REFERENCED_SOP_INSTANCE, Vr::Ui, sop_instance);
        record.insert_str(
            tags::REFERENCED_TRANSFER_SYNTAX,
            Vr::Ui,
            dataset.transfer_syntax().uid(),
        );
        record.insert_str(tags::REFERENCED_FILE_ID, Vr::Cs, file_id);

        // Leaf record keys come from the source: Type 1 keys were validated
        // above, a Type 2 key the source lacks is written zero-length, and the
        // optional identifying attributes are copied when present (PS3.3 F.5).
        populate_record_keys(&mut record, dataset, &record_kind);
        if let Some(dt) = verification {
            record.insert_str(Tag::VERIFICATION_DATE_TIME, Vr::Dt, dt);
        }

        // fo-dicom copies the source charset into every record so non-ASCII
        // names keep their encoding (DicomDirectory.cs:719-727).
        copy_specific_character_set(&mut record, dataset);

        // optional preview: built from a clone so the source is untouched.
        // A generator failure only costs the preview — fo-dicom's
        // AddIconSequence swallows every exception, because a missing icon must
        // never abort a directory build.
        if let Some(generator) = generator {
            if let Ok(Some(icon)) = generator.generate(dataset) {
                attach_icon(&mut record, icon);
            }
        }

        // PS3.3 F.5.4 Table F.5-4: InstanceNumber is Type 1 in the IMAGE
        // record. The image dataset itself has it as Type 3, so it is often
        // absent; do not invent it.
        validate_type_one(&record, &record_kind)?;

        let instance = self.push_record(DirectoryRecord {
            dataset: record,
            parent: Some(series),
        });
        Ok(DicomDirectoryEntry {
            patient,
            study,
            series,
            instance,
        })
    }

    /// The patient/study/series/leaf indices of the record owning `file_id`
    /// when it carries `sop_instance`.
    fn existing_file_id_owner(
        &self,
        file_id: &str,
        sop_instance: &str,
        sop_class: &str,
    ) -> Option<DicomDirectoryEntry> {
        let instance = self.records.iter().position(|record| {
            record
                .dataset
                .try_get_str(tags::REFERENCED_FILE_ID)
                .as_deref()
                == Some(file_id)
                && record.sop_instance_uid().as_deref() == Some(sop_instance)
                && record.sop_class_uid().as_deref() == Some(sop_class)
        })?;
        let series = self.records.get(instance)?.parent?;
        let study = self.records.get(series)?.parent?;
        let patient = self.records.get(study)?.parent?;
        let valid_chain = matches!(
            self.records.get(patient)?.record_type(),
            RecordType::Patient
        ) && matches!(self.records.get(study)?.record_type(), RecordType::Study)
            && matches!(self.records.get(series)?.record_type(), RecordType::Series);
        valid_chain.then_some(DicomDirectoryEntry {
            patient,
            study,
            series,
            instance,
        })
    }

    /// Finds the leaf indexed under `series` for `sop_instance`.
    ///
    /// Prefers the exact current kind. For compatibility with directories
    /// written before Structured Display and waveform Presentation States
    /// gained their own record types, an `IMAGE` leaf is accepted for only
    /// those three SOP classes and only when the stored Referenced SOP Class
    /// UID matches, so mismatched classes or IDs cannot collide.
    fn find_indexed_leaf(
        &self,
        series: usize,
        record_kind: &RecordType,
        sop_instance: &str,
        sop_class: &str,
    ) -> Option<usize> {
        if let Some(instance) =
            self.record_index
                .find_child(series, record_kind.clone(), sop_instance)
        {
            return Some(instance);
        }
        use crate::uids;
        let legacy_kind = match sop_class {
            uids::BASIC_STRUCTURED_DISPLAY_STORAGE if *record_kind == RecordType::Presentation => {
                RecordType::Image
            }
            uids::WAVEFORM_PRESENTATION_STATE_STORAGE
            | uids::WAVEFORM_ACQUISITION_PRESENTATION_STATE_STORAGE
                if record_kind.is_waveform_presentation() =>
            {
                RecordType::Image
            }
            // Before KEY OBJECT DOC existed as a record type, Key Object
            // Selection Documents were indexed as SR DOCUMENT leaves.
            uids::KEY_OBJECT_SELECTION_DOCUMENT_STORAGE
                if *record_kind == RecordType::KeyObject =>
            {
                RecordType::SrDocument
            }
            _ => return None,
        };
        let instance = self
            .record_index
            .find_child(series, legacy_kind, sop_instance)?;
        let record = self.records.get(instance)?;
        (record.sop_class_uid().as_deref() == Some(sop_class)).then_some(instance)
    }

    /// Finds a child of `parent` with matching type and UID, else creates one.
    fn find_or_create_child(
        &mut self,
        parent: usize,
        kind: RecordType,
        uid: &str,
        source: &Dataset,
    ) -> Result<usize, Error> {
        if let Some(index) = self.record_index.find_child(parent, kind.clone(), uid) {
            return Ok(index);
        }
        let mut record = level_record(kind.clone(), source);
        let uid_tag = match kind {
            RecordType::Series => tags::SERIES_INSTANCE_UID,
            _ => tags::STUDY_INSTANCE_UID,
        };
        record.dataset.insert_str(uid_tag, Vr::Ui, uid.to_string());
        // PS3.3 F.5.2/F.5.3 Tables F.5-2/F.5-3: StudyDate/StudyTime/StudyID and
        // Modality/SeriesNumber are Type 1; the record can only be built when
        // the source carries them.
        validate_type_one(&record.dataset, &kind)?;
        record.parent = Some(parent);
        Ok(self.push_record(record))
    }

    fn push_record(&mut self, record: DirectoryRecord) -> usize {
        let index = self.records.len();
        self.record_index.insert(index, &record);
        if let Some(parent) = record.parent {
            self.children_by_parent
                .entry(parent)
                .or_default()
                .push(index);
        } else {
            self.roots.push(index);
        }
        self.records.push(record);
        index
    }

    /// Refreshes the record sequence and writes fixed-width placeholder offsets
    ///. The real values are patched into the single encoding by
    /// [`Self::to_bytes`]; a `UL` keeps its width, so a zero placeholder cannot
    /// shift anything else.
    fn rebuild(&mut self) -> Result<(), Error> {
        // PS3.3 F.5.1: record items inherit the directory dataset's
        // SpecificCharacterSet. Giving a record without its own (0008,0005) the
        // declaration keeps each item self-describing and a re-save byte-stable.
        if let Some(charset) = self.file.dataset.try_get_str(Tag::SPECIFIC_CHARACTER_SET) {
            if !charset.trim().is_empty() {
                for (index, record) in self.records.iter_mut().enumerate() {
                    if record
                        .dataset
                        .try_get_str(Tag::SPECIFIC_CHARACTER_SET)
                        .is_none()
                    {
                        record.dataset.insert_str(
                            Tag::SPECIFIC_CHARACTER_SET,
                            Vr::Cs,
                            charset.clone(),
                        );
                        if let Some(item) = self
                            .file
                            .dataset
                            .sequence_mut(tags::DIR_RECORD_SEQUENCE)
                            .and_then(|sequence| sequence.items_mut().get_mut(index))
                        {
                            item.insert_str(Tag::SPECIFIC_CHARACTER_SET, Vr::Cs, charset.clone());
                        }
                    }
                }
            }
        }

        // file() exposes the last saved or loaded sequence. Existing items
        // need only offset updates; records appended since then need a copy.
        if self
            .file
            .dataset
            .sequence_mut(tags::DIR_RECORD_SEQUENCE)
            .is_none()
        {
            self.file.dataset.insert_sequence(tags::DIR_RECORD_SEQUENCE);
        }
        let sequence = self
            .file
            .dataset
            .sequence_mut(tags::DIR_RECORD_SEQUENCE)
            .expect("record sequence exists");
        let copied = sequence.len();
        sequence.items_mut().extend(
            self.records[copied..]
                .iter()
                .map(|record| record.dataset.clone()),
        );

        // Refresh the adjacency once, then derive the link table in a single
        // pass: the previous per-record sibling scan cloned and rescanned every
        // sibling list, which made a large series quadratic.
        self.children_by_parent = build_children_map(&self.records);
        let links = self.links();
        let placeholders = vec![0u32; self.records.len()];
        self.patch_offsets(&links, &placeholders);
        Ok(())
    }

    /// The next-sibling and first-child link of every record, as record indices.
    fn links(&self) -> Vec<(Option<usize>, Option<usize>)> {
        let mut next_sibling: Vec<Option<usize>> = vec![None; self.records.len()];
        for children in self.children_by_parent.values() {
            for pair in children.windows(2) {
                next_sibling[pair[0]] = Some(pair[1]);
            }
        }
        for pair in self.roots.windows(2) {
            next_sibling[pair[0]] = Some(pair[1]);
        }
        (0..self.records.len())
            .map(|index| {
                (
                    next_sibling[index],
                    self.children_by_parent
                        .get(&index)
                        .and_then(|children| children.first().copied()),
                )
            })
            .collect()
    }

    /// Writes the offsets to the record datasets and file sequence items.
    fn patch_offsets(&mut self, links: &[(Option<usize>, Option<usize>)], positions: &[u32]) {
        let sequence = self
            .file
            .dataset
            .sequence_mut(tags::DIR_RECORD_SEQUENCE)
            .expect("record sequence exists");
        for ((record, item), &(next, child)) in
            self.records.iter_mut().zip(sequence.items_mut()).zip(links)
        {
            let next = next.map_or(0, |index| positions[index]);
            let child = child.map_or(0, |index| positions[index]);
            for dataset in [&mut record.dataset, item] {
                dataset.insert_value(tags::OFFSET_NEXT, next);
                dataset.insert_value(tags::OFFSET_LOWER, child);
            }
        }
        self.file.dataset.insert_value(
            tags::OFFSET_FIRST_ROOT,
            self.roots.first().map_or(0, |&index| positions[index]),
        );
        self.file.dataset.insert_value(
            tags::OFFSET_LAST_ROOT,
            self.roots.last().map_or(0, |&index| positions[index]),
        );
    }

    /// Saves the directory atomically, rebuilding the offsets first.
    ///
    /// The encoded file goes to a unique sibling temporary file that is renamed
    /// over `path`, so a failed write never destroys an existing DICOMDIR. The
    /// temporary file is removed on any failure.
    pub fn save(&mut self, path: impl AsRef<Path>) -> Result<(), Error> {
        let path = path.as_ref();
        let bytes = self.to_bytes()?;
        let dir = match path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent,
            _ => Path::new("."),
        };
        let (temp_path, mut file) =
            crate::io::temp::create_unique_file(dir, "radicom-dicomdir", "tmp")
                .map_err(|error| save_io_error(path, "create", error))?;
        let written = std::io::Write::write_all(&mut file, &bytes)
            .and_then(|()| std::io::Write::flush(&mut file))
            .map_err(|error| save_io_error(path, "write", error));
        // Close the handle before renaming; Windows requires it.
        drop(file);
        match written {
            Ok(()) => std::fs::rename(&temp_path, path).map_err(|error| {
                let _ = std::fs::remove_file(&temp_path);
                save_io_error(path, "rename", error)
            }),
            Err(error) => {
                let _ = std::fs::remove_file(&temp_path);
                Err(error)
            }
        }
    }

    /// Serializes the directory, rebuilding the offsets first.
    ///
    /// One encode: the offsets are written as zero placeholders (a `UL` keeps its
    /// width), the record items and the offset attributes are located in the
    /// encoded bytes, and the values are patched in place. Measuring the encoded
    /// size of every record first, as the old scheme did, charset-encoded every
    /// string value twice.
    pub fn to_bytes(&mut self) -> Result<Vec<u8>, Error> {
        let options = WriteOptions::default();
        let syntax = self.file.dataset.transfer_syntax();
        if syntax.is_deflate() {
            // PS3.10: the media storage directory is never compressed, and a
            // deflated payload has no byte position to point at
            return Err(record_error("a DICOMDIR cannot be deflated"));
        }
        self.rebuild()?;
        let links = self.links();
        // the dataset starts after the preamble (128), "DICM" (4) and the meta
        let dataset_start = self.file.encoded_prefix_len(&options)? as usize;
        let mut bytes = self.file.to_bytes(&options)?;
        let layout = encoded_offsets(
            &bytes,
            dataset_start,
            syntax.endian() == Endian::Little,
            syntax.is_explicit_vr(),
        )
        .filter(|layout| layout.items.len() == self.records.len())
        .ok_or_else(|| record_error("the encoded DICOMDIR record layout cannot be located"))?;
        let positions: Vec<u32> = layout
            .items
            .iter()
            .map(|&position| record_offset(position as u64))
            .collect::<Result<_, _>>()?;

        let little_endian = syntax.endian() == Endian::Little;
        let record_position = |index: Option<usize>| -> u32 {
            index
                .and_then(|index| positions.get(index).copied())
                .unwrap_or(0)
        };
        for (index, &(next, child)) in links.iter().enumerate() {
            write_u32(
                &mut bytes,
                layout.next[index],
                record_position(next),
                little_endian,
            );
            write_u32(
                &mut bytes,
                layout.lower[index],
                record_position(child),
                little_endian,
            );
        }
        write_u32(
            &mut bytes,
            layout.first_root,
            record_position(self.roots.first().copied()),
            little_endian,
        );
        write_u32(
            &mut bytes,
            layout.last_root,
            record_position(self.roots.last().copied()),
            little_endian,
        );

        // Keep the in-memory datasets in step with the bytes: callers read the
        // offsets back through `file()` and `records()`.
        self.patch_offsets(&links, &positions);
        Ok(bytes)
    }
}

/// A key of a directory record: its tag, VR and DICOM keyword (for errors).
#[derive(Debug, Clone)]
struct RecordKey {
    tag: Tag,
    vr: Vr,
    name: &'static str,
}

/// A level record pre-populated with the keys of its level.
fn level_record(kind: RecordType, source: &Dataset) -> DirectoryRecord {
    let mut record = Dataset::new();
    record.insert_str(tags::RECORD_TYPE, Vr::Cs, kind.as_str());
    record.insert_value(tags::RECORD_IN_USE_FLAG, 0xFFFFu16);
    populate_record_keys(&mut record, source, &kind);
    copy_specific_character_set(&mut record, source);
    DirectoryRecord {
        dataset: record,
        parent: None,
    }
}

/// Copies `(0008,0005)` SpecificCharacterSet from `source` into `record`
/// (fo-dicom `DicomDirectory.CreateRecordSequenceItem`), so a DICOMDIR record
/// declares the encoding of its own text values.
fn copy_specific_character_set(record: &mut Dataset, source: &Dataset) {
    if let Some(charset) = source.try_get_str(Tag::SPECIFIC_CHARACTER_SET) {
        if !charset.trim().is_empty() {
            record.insert_str(Tag::SPECIFIC_CHARACTER_SET, Vr::Cs, charset);
        }
    }
}

/// Populates all directory-record keys defined for `kind` from `source`.
///
/// Type 1 keys are copied (the source was validated before this runs); a Type 2
/// key is written as a zero-length value when the source lacks it, as PS3.3 F.5
/// requires; Type 3 identifying attributes and conditional sequences are copied
/// only when present.
fn populate_record_keys(record: &mut Dataset, source: &Dataset, kind: &RecordType) {
    for key in type_one_attributes(kind) {
        copy_record_key(record, source, key);
    }
    for key in type_two_attributes(kind) {
        if has_key(source, &key.tag) {
            copy_record_key(record, source, key);
        } else {
            record.insert_empty(key.tag.clone(), key.vr);
        }
    }
    for (tag, vr) in optional_attributes(kind) {
        if let Some(text) = source.try_get_str(tag) {
            record.insert_str(tag.clone(), *vr, text);
        }
    }
    for tag in optional_sequences(kind) {
        copy_sequence(record, source, tag);
    }
    if matches!(kind, RecordType::SrDocument | RecordType::KeyObject) {
        // PS3.3 F.5.25 Table F.5-25 / F.5.26 Table F.5-26: the record's Content
        // Sequence holds all, and only, the root Content Items joined by HAS
        // CONCEPT MOD. Copying the source's whole Content Sequence would also
        // carry CONTAINS children the directory record must not include.
        if let Some(items) = root_has_concept_mod_items(source) {
            let sequence = record.insert_sequence(Tag::CONTENT_SEQUENCE);
            for item in items {
                sequence.push(item);
            }
        }
    }
}

fn copy_record_key(record: &mut Dataset, source: &Dataset, key: &RecordKey) {
    if key.vr == Vr::Sq {
        copy_sequence(record, source, &key.tag);
    } else if let Some(text) = source.try_get_str(&key.tag) {
        if text.is_empty() {
            record.insert_empty(key.tag.clone(), key.vr);
        } else {
            record.insert_str(key.tag.clone(), key.vr, text);
        }
    }
}

fn copy_sequence(record: &mut Dataset, source: &Dataset, tag: &Tag) {
    if let Some(sequence) = source.try_get_sequence(tag) {
        let target = record.insert_sequence(tag.clone());
        for item in sequence.items() {
            target.push(item.clone());
        }
    }
}

/// The root Content Items that modify the root's Concept Name through a
/// HAS CONCEPT MOD relationship, or `None` when there are none.
fn root_has_concept_mod_items(source: &Dataset) -> Option<Vec<Dataset>> {
    let items: Vec<Dataset> = source
        .try_get_sequence(Tag::CONTENT_SEQUENCE)?
        .items()
        .iter()
        .filter(|item| {
            item.try_get_str(Tag::RELATIONSHIP_TYPE)
                .is_some_and(|value| value.trim() == "HAS CONCEPT MOD")
        })
        .cloned()
        .collect();
    (!items.is_empty()).then_some(items)
}

/// True when `dataset` carries `tag` with a value: a non-empty string, or a
/// sequence with at least one item.
fn has_key(dataset: &Dataset, tag: &Tag) -> bool {
    if let Some(sequence) = dataset.try_get_sequence(tag) {
        return !sequence.items().is_empty();
    }
    dataset
        .try_get_str(tag)
        .is_some_and(|value| !value.trim().is_empty())
}

/// Type 1 keys each directory record must carry, per PS3.3: PATIENT F.5.1
/// Table F.5-1, STUDY F.5.2 Table F.5-2, SERIES F.5.3 Table F.5-3, IMAGE F.5.4
/// Table F.5-4, PRESENTATION F.5.23 Table F.5-23, WF PRESENTATION F.5.49
/// Table F.5-49, SR DOCUMENT F.5.25 Table F.5-25.
///
/// A record without them is not a conformant Basic Directory record, so the
/// build fails instead of fabricating a placeholder value. `InstanceNumber`
/// is Type 3 in the image dataset itself but Type 1 in the IMAGE record, so it
/// is checked on the source, not fabricated.
fn type_one_attributes(kind: &RecordType) -> &'static [RecordKey] {
    const PATIENT: &[RecordKey] = &[RecordKey {
        tag: tags::PATIENT_ID,
        vr: Vr::Lo,
        name: "PatientID",
    }];
    const STUDY: &[RecordKey] = &[
        RecordKey {
            tag: Tag::STUDY_DATE,
            vr: Vr::Da,
            name: "StudyDate",
        },
        RecordKey {
            tag: Tag::STUDY_TIME,
            vr: Vr::Tm,
            name: "StudyTime",
        },
        RecordKey {
            tag: tags::STUDY_INSTANCE_UID,
            vr: Vr::Ui,
            name: "StudyInstanceUID",
        },
        RecordKey {
            tag: Tag::STUDY_ID,
            vr: Vr::Sh,
            name: "StudyID",
        },
    ];
    const SERIES: &[RecordKey] = &[
        RecordKey {
            tag: Tag::MODALITY,
            vr: Vr::Cs,
            name: "Modality",
        },
        RecordKey {
            tag: tags::SERIES_INSTANCE_UID,
            vr: Vr::Ui,
            name: "SeriesInstanceUID",
        },
        RecordKey {
            tag: Tag::SERIES_NUMBER,
            vr: Vr::Is,
            name: "SeriesNumber",
        },
    ];
    const IMAGE: &[RecordKey] = &[RecordKey {
        tag: Tag::INSTANCE_NUMBER,
        vr: Vr::Is,
        name: "InstanceNumber",
    }];
    const SR_DOCUMENT: &[RecordKey] = &[
        RecordKey {
            tag: Tag::INSTANCE_NUMBER,
            vr: Vr::Is,
            name: "InstanceNumber",
        },
        RecordKey {
            tag: Tag::COMPLETION_FLAG,
            vr: Vr::Cs,
            name: "CompletionFlag",
        },
        RecordKey {
            tag: Tag::VERIFICATION_FLAG,
            vr: Vr::Cs,
            name: "VerificationFlag",
        },
        RecordKey {
            tag: Tag::CONTENT_DATE,
            vr: Vr::Da,
            name: "ContentDate",
        },
        RecordKey {
            tag: Tag::CONTENT_TIME,
            vr: Vr::Tm,
            name: "ContentTime",
        },
        RecordKey {
            tag: Tag::CONCEPT_NAME_CODE_SEQUENCE,
            vr: Vr::Sq,
            name: "ConceptNameCodeSequence",
        },
    ];
    const KEY_OBJECT: &[RecordKey] = &[
        RecordKey {
            tag: Tag::INSTANCE_NUMBER,
            vr: Vr::Is,
            name: "InstanceNumber",
        },
        RecordKey {
            tag: Tag::CONTENT_DATE,
            vr: Vr::Da,
            name: "ContentDate",
        },
        RecordKey {
            tag: Tag::CONTENT_TIME,
            vr: Vr::Tm,
            name: "ContentTime",
        },
        RecordKey {
            tag: Tag::CONCEPT_NAME_CODE_SEQUENCE,
            vr: Vr::Sq,
            name: "ConceptNameCodeSequence",
        },
    ];
    const PRESENTATION: &[RecordKey] = &[
        RecordKey {
            tag: Tag::PRESENTATION_CREATION_DATE,
            vr: Vr::Da,
            name: "PresentationCreationDate",
        },
        RecordKey {
            tag: Tag::PRESENTATION_CREATION_TIME,
            vr: Vr::Tm,
            name: "PresentationCreationTime",
        },
        RecordKey {
            tag: Tag::INSTANCE_NUMBER,
            vr: Vr::Is,
            name: "InstanceNumber",
        },
        RecordKey {
            tag: Tag::CONTENT_LABEL,
            vr: Vr::Cs,
            name: "ContentLabel",
        },
    ];
    match kind {
        RecordType::Patient => PATIENT,
        RecordType::Study => STUDY,
        RecordType::Series => SERIES,
        RecordType::Image => IMAGE,
        RecordType::SrDocument => SR_DOCUMENT,
        RecordType::KeyObject => KEY_OBJECT,
        RecordType::Presentation => PRESENTATION,
        RecordType::Other(_) if kind.is_waveform_presentation() => PRESENTATION,
        RecordType::Other(_) => &[],
    }
}

/// Type 2 keys a directory record shall carry (PS3.3 F.5 general convention):
/// the record writes a zero-length value when the source has none.
fn type_two_attributes(kind: &RecordType) -> &'static [RecordKey] {
    const PATIENT: &[RecordKey] = &[RecordKey {
        tag: tags::PATIENT_NAME,
        vr: Vr::Pn,
        name: "PatientName",
    }];
    const STUDY: &[RecordKey] = &[
        RecordKey {
            tag: Tag::STUDY_DESCRIPTION,
            vr: Vr::Lo,
            name: "StudyDescription",
        },
        RecordKey {
            tag: Tag::ACCESSION_NUMBER,
            vr: Vr::Sh,
            name: "AccessionNumber",
        },
    ];
    const PRESENTATION: &[RecordKey] = &[RecordKey {
        tag: Tag::CONTENT_DESCRIPTION,
        vr: Vr::Lo,
        name: "ContentDescription",
    }];
    match kind {
        RecordType::Patient => PATIENT,
        RecordType::Study => STUDY,
        RecordType::Presentation => PRESENTATION,
        RecordType::Other(_) if kind.is_waveform_presentation() => PRESENTATION,
        _ => &[],
    }
}

/// Type 3 identifying attributes copied from the source when present.
fn optional_attributes(kind: &RecordType) -> &'static [(Tag, Vr)] {
    const PATIENT: &[(Tag, Vr)] = &[
        (Tag::PATIENT_BIRTH_DATE, Vr::Da),
        (Tag::PATIENT_SEX, Vr::Cs),
    ];
    const SERIES: &[(Tag, Vr)] = &[
        (Tag::SERIES_DATE, Vr::Da),
        (Tag::SERIES_TIME, Vr::Tm),
        (Tag::SERIES_DESCRIPTION, Vr::Lo),
    ];
    const PRESENTATION: &[(Tag, Vr)] = &[(Tag::CONTENT_CREATOR_NAME, Vr::Pn)];
    match kind {
        RecordType::Patient => PATIENT,
        RecordType::Series => SERIES,
        RecordType::Presentation => PRESENTATION,
        RecordType::Other(_) if kind.is_waveform_presentation() => PRESENTATION,
        _ => &[],
    }
}

/// Sequence-valued keys beyond the Type 1 ones that are copied when present
/// (PS3.3 F.5.23/F.5.49 and Table 10-12; Type 1C/Type 3).
fn optional_sequences(kind: &RecordType) -> &'static [Tag] {
    const PRESENTATION: &[Tag] = &[
        Tag::REFERENCED_SERIES_SEQUENCE,
        Tag::BLENDING_SEQUENCE,
        Tag::CONCEPT_NAME_CODE_SEQUENCE,
        Tag::ALTERNATE_CONTENT_DESCRIPTION_SEQUENCE,
        Tag::CONTENT_CREATOR_IDENTIFICATION_CODE_SEQUENCE,
    ];
    const WF_PRESENTATION: &[Tag] = &[
        Tag::REFERENCED_SERIES_SEQUENCE,
        Tag::CONCEPT_NAME_CODE_SEQUENCE,
        Tag::ALTERNATE_CONTENT_DESCRIPTION_SEQUENCE,
        Tag::CONTENT_CREATOR_IDENTIFICATION_CODE_SEQUENCE,
    ];
    match kind {
        RecordType::Presentation => PRESENTATION,
        RecordType::Other(_) if kind.is_waveform_presentation() => WF_PRESENTATION,
        _ => &[],
    }
}

/// Rejects a source missing any Type 1 key of `kind` before anything is built.
fn validate_source_type_one(source: &Dataset, kind: &RecordType) -> Result<(), Error> {
    for key in type_one_attributes(kind) {
        if !has_key(source, &key.tag) {
            return Err(record_error(format!(
                "{} directory record source is missing its Type 1 attribute {} {}{}",
                kind.as_str(),
                key.name,
                key.tag,
                if key.vr == Vr::Sq {
                    " (needs at least one sequence item)"
                } else {
                    ""
                }
            )));
        }
    }
    if kind.is_waveform_presentation()
        && source
            .try_get_sequence(&Tag::REFERENCED_SERIES_SEQUENCE)
            .is_none_or(|s| s.items().is_empty())
    {
        return Err(record_error(format!(
            "{} directory record source is missing its required attribute ReferencedSeriesSequence {} (PS3.3 F.5.49)",
            kind.as_str(),
            Tag::REFERENCED_SERIES_SEQUENCE
        )));
    }
    // PS3.3 F.5.25 Table F.5-25 / F.5.26 Table F.5-26: Concept Name Code
    // Sequence carries a single Item ("Only a single Item shall be included");
    // a non-conformant source must not be copied into the record.
    if matches!(kind, RecordType::SrDocument | RecordType::KeyObject) {
        let count = source
            .try_get_sequence(Tag::CONCEPT_NAME_CODE_SEQUENCE)
            .map_or(0, |sequence| sequence.items().len());
        if count != 1 {
            return Err(record_error(format!(
                "{} directory record source must have exactly one item in its Type 1 attribute ConceptNameCodeSequence {} (PS3.3 §F.5), found {count}",
                kind.as_str(),
                Tag::CONCEPT_NAME_CODE_SEQUENCE
            )));
        }
    }
    Ok(())
}

/// PS3.3 C.17.2 and F.5.25: the source has one timestamp per observer,
/// whereas the directory has a single top-level key. Compare instants before
/// building the record, retaining the winning timestamp's original precision.
fn latest_verification(source: &Dataset, kind: &RecordType) -> Result<Option<String>, Error> {
    if !matches!(kind, RecordType::SrDocument)
        || !source
            .try_get_str(Tag::VERIFICATION_FLAG)
            .is_some_and(|flag| flag.trim().eq_ignore_ascii_case("VERIFIED"))
    {
        return Ok(None);
    }
    let missing = || {
        record_error(
            "VERIFIED SR requires VerificationDateTime in each VerifyingObserverSequence item",
        )
    };
    let observers = source
        .try_get_sequence(Tag::VERIFYING_OBSERVER_SEQUENCE)
        .filter(|seq| !seq.items().is_empty())
        .ok_or_else(missing)?;
    let zone = source
        .try_get_str(Tag::TIMEZONE_OFFSET_FROM_UTC)
        .unwrap_or_default();
    let zone = zone.trim();
    let mut latest = None;
    for observer in observers.items() {
        let mut dt = observer
            .try_get_str(Tag::VERIFICATION_DATE_TIME)
            .filter(|s| !s.is_empty())
            .ok_or_else(missing)?;
        // VerificationDateTime is a stored DT, not a query value: validate the
        // observer's own value first so a range, open end or legacy `&` offset
        // is never repaired or masked by the source timezone below.
        crate::validation::validate_stored_temporal(Vr::Dt, &dt).map_err(|reason| {
            record_error(format!(
                "VerificationDateTime is not a valid stored DT: {reason}"
            ))
        })?;
        if !dt.contains(['+', '-']) && !zone.is_empty() {
            // TimezoneOffsetFromUTC is used only when the observer carries no
            // offset. It must itself be a bare +HHMM/-HHMM offset: a non-offset
            // string (for example digits that extend a partial DT) would
            // otherwise concatenate into a different valid DT.
            if !(zone.len() == 5
                && zone.starts_with(['+', '-'])
                && zone.as_bytes()[1..].iter().all(u8::is_ascii_digit))
            {
                return Err(record_error(format!(
                    "TimezoneOffsetFromUTC {zone:?} is not a valid UTC offset: expected +HHMM or -HHMM"
                )));
            }
            dt.push_str(zone);
            // The appended offset must still make a single, in-range stored DT.
            crate::validation::validate_stored_temporal(Vr::Dt, &dt).map_err(|reason| {
                record_error(format!(
                    "TimezoneOffsetFromUTC {zone:?} is not a valid UTC offset: {reason}"
                ))
            })?;
        }
        let range = crate::model::dicom_datetime::parse_dt(&dt)?;
        let point = range.min;
        let zoned = point.offset.is_some();
        let instant = point.to_fixed().map_or(point.naive, |dt| dt.naive_utc());
        if let Some((time, known_offset, _)) = &latest {
            if zoned != *known_offset {
                return Err(record_error(
                    "Cannot compare local and offset VerificationDateTime values without TimezoneOffsetFromUTC",
                ));
            }
            if instant <= *time {
                continue;
            }
        }
        latest = Some((instant, zoned, dt));
    }
    Ok(latest.map(|(_, _, dt)| dt))
}

fn validate_type_one(record: &Dataset, kind: &RecordType) -> Result<(), Error> {
    for key in type_one_attributes(kind) {
        if !has_key(record, &key.tag) {
            return Err(record_error(format!(
                "{} directory record is missing its Type 1 attribute {} {}",
                kind.as_str(),
                key.name,
                key.tag
            )));
        }
    }
    Ok(())
}

/// Maps an I/O failure of [`DicomDirectory::save`] to a file error.
fn save_io_error(path: &Path, action: &str, error: std::io::Error) -> Error {
    Error::File(FileError::Other(format!(
        "{} {action}: {error}",
        path.display()
    )))
}

fn required(dataset: &Dataset, tag: Tag, what: &str) -> Result<String, Error> {
    dataset
        .try_get_str(tag)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| record_error(format!("{what} is required for a directory record")))
}

/// `\`-separated File ID from a path, validated against the File ID grammar.
///
/// PS3.10: each File ID component is 1-8 characters drawn from `A-Z`,
/// `0-9` and `_`; caps a File ID at 8 components. A path that cannot be
/// expressed as a conformant File ID is rejected instead of being written into
/// the DICOMDIR verbatim.
///
/// The components of `(0004,1500)` are separated by `\`, so a File ID is not a
/// host path: splitting with [`Path::components`] made the accepted spelling
/// depend on the build host (on Unix a backslash is not a separator, so a
/// correctly formed `SUB\IMG001` was rejected as one long component). Both `\`
/// and `/` are accepted on every host.
fn path_to_file_id(path: &Path) -> Result<String, Error> {
    let text = path.to_str().ok_or_else(|| {
        record_error(format!(
            "Referenced File ID {} is not valid UTF-8",
            path.display()
        ))
    })?;
    let mut components = Vec::new();
    for part in text.split(['\\', '/']) {
        if part.is_empty() || part == "." || part == ".." {
            return Err(record_error(format!(
                "Referenced File ID {} must be a relative path",
                path.display()
            )));
        }
        if part.len() > 8
            || !part
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        {
            return Err(record_error(format!(
        "Referenced File ID component {part:?} must be 1-8 characters of A-Z, 0-9 or _ (PS3.10)"
            )));
        }
        components.push(part);
    }
    if components.len() > 8 {
        return Err(record_error(format!(
            "Referenced File ID {} must have 1-8 components (PS3.10)",
            path.display()
        )));
    }
    Ok(components.join("\\"))
}

fn record_error(message: impl Into<String>) -> Error {
    Error::File(FileError::Other(message.into()))
}

/// A record offset is stored in a UL attribute (`OffsetNext`/`OffsetPrevious`,
/// PS3.3 F.4), so a file-set over 4 GiB cannot be described. Failing is the only
/// correct answer: truncating the offset silently pointed records into the middle
/// of the file.
fn record_offset(cursor: u64) -> Result<u32, Error> {
    u32::try_from(cursor).map_err(|_| {
        record_error(format!(
            "DICOMDIR record offset {cursor} does not fit the 32-bit UL range"
        ))
    })
}

/// Byte positions of a DICOMDIR's offset attributes in its own encoding.
struct EncodedOffsets {
    /// Absolute offset of every directory-record item header, in sequence order.
    items: Vec<usize>,
    /// Absolute offset of each record's next-sibling value.
    next: Vec<usize>,
    /// Absolute offset of each record's first-child value.
    lower: Vec<usize>,
    /// Absolute offset of the dataset's first and last root values.
    first_root: usize,
    last_root: usize,
}

/// Locates the directory-record items and the four offset attributes in an
/// encoded DICOMDIR.
///
/// This is a structural walk, not a byte search: elements are skipped by their
/// own headers, so a tag-looking value is never mistaken for an element, and an
/// item nested in a record (an `IconImageSequence`) is skipped with its sequence
/// instead of counting as a record.
fn encoded_offsets(
    bytes: &[u8],
    dataset_start: usize,
    little_endian: bool,
    explicit_vr: bool,
) -> Option<EncodedOffsets> {
    let mut cursor = dataset_start;
    let (mut first_root, mut last_root) = (None, None);
    let sequence = loop {
        let (group, element) = read_tag(bytes, cursor, little_endian)?;
        if (group, element)
            == (
                tags::DIR_RECORD_SEQUENCE.group(),
                tags::DIR_RECORD_SEQUENCE.element(),
            )
        {
            break cursor;
        }
        let (length, body, end) = element_span(bytes, cursor, little_endian, explicit_vr)?;
        // a UL is four bytes; anything else cannot be the offset attribute
        if length == 4 && group == tags::OFFSET_FIRST_ROOT.group() {
            if element == tags::OFFSET_FIRST_ROOT.element() {
                first_root = Some(body);
            } else if element == tags::OFFSET_LAST_ROOT.element() {
                last_root = Some(body);
            }
        }
        cursor = end;
    };

    let (_, mut cursor, sequence_end) = element_span(bytes, sequence, little_endian, explicit_vr)?;
    let mut items = Vec::new();
    let mut next = Vec::new();
    let mut lower = Vec::new();
    while cursor + 8 <= sequence_end {
        let (group, element) = read_tag(bytes, cursor, little_endian)?;
        if (group, element) == (0xFFFE, 0xE0DD) {
            break; // delimiter of the undefined-length sequence form
        }
        if (group, element) != (0xFFFE, 0xE000) {
            return None;
        }
        let (item_next, item_lower, item_end) =
            record_field_offsets(bytes, cursor, little_endian, explicit_vr)?;
        items.push(cursor);
        next.push(item_next);
        lower.push(item_lower);
        cursor = item_end;
    }
    Some(EncodedOffsets {
        items,
        next,
        lower,
        first_root: first_root?,
        last_root: last_root?,
    })
}

/// Scans one record item's own elements, returning the value offsets of its
/// next-sibling and first-child links and the position just past the item.
///
/// Nested sequences are skipped by their headers, so a lookalike tag inside an
/// icon cannot be mistaken for the record's own link.
fn record_field_offsets(
    bytes: &[u8],
    item: usize,
    little_endian: bool,
    explicit_vr: bool,
) -> Option<(usize, usize, usize)> {
    let length = read_u32(bytes, item + 4, little_endian)?;
    let defined_end = if length == u32::MAX {
        None
    } else {
        Some((item + 8).checked_add(length as usize)?)
    };
    let mut cursor = item + 8;
    let (mut next, mut lower) = (None, None);
    loop {
        if let Some(end) = defined_end {
            if cursor >= end {
                break;
            }
            if cursor + 8 > end {
                return None;
            }
        }
        let (group, element) = read_tag(bytes, cursor, little_endian)?;
        if (group, element) == (0xFFFE, 0xE00D) {
            cursor += 8;
            break;
        }
        if group == 0xFFFE {
            return None;
        }
        let (length, body, end) = element_span(bytes, cursor, little_endian, explicit_vr)?;
        if length == 4 && group == tags::OFFSET_NEXT.group() {
            if element == tags::OFFSET_NEXT.element() {
                next = Some(body);
            } else if element == tags::OFFSET_LOWER.element() {
                lower = Some(body);
            }
        }
        cursor = end;
    }
    Some((next?, lower?, cursor))
}

/// The length, value offset and end offset of the dataset element at `cursor`.
fn element_span(
    bytes: &[u8],
    cursor: usize,
    little_endian: bool,
    explicit_vr: bool,
) -> Option<(u32, usize, usize)> {
    let (length, body) = if explicit_vr {
        let vr = [*bytes.get(cursor + 4)?, *bytes.get(cursor + 5)?];
        if has_long_length_field(&vr) {
            (read_u32(bytes, cursor + 8, little_endian)?, cursor + 12)
        } else {
            let raw: [u8; 2] = bytes.get(cursor + 6..cursor + 8)?.try_into().ok()?;
            let length = if little_endian {
                u16::from_le_bytes(raw)
            } else {
                u16::from_be_bytes(raw)
            };
            (u32::from(length), cursor + 8)
        }
    } else {
        // implicit VR: tag (4) + a 4-byte length for every element
        (read_u32(bytes, cursor + 4, little_endian)?, cursor + 8)
    };
    let end = if length == u32::MAX {
        // only a sequence uses the undefined length; skip to its delimiter
        skip_sequence(bytes, body, little_endian)?
    } else {
        body.checked_add(length as usize)
            .filter(|end| *end <= bytes.len())?
    };
    Some((length, body, end))
}

/// Writes a UL value in place, in the byte order the directory was encoded with.
fn write_u32(bytes: &mut [u8], at: usize, value: u32, little_endian: bool) {
    let raw = if little_endian {
        value.to_le_bytes()
    } else {
        value.to_be_bytes()
    };
    bytes[at..at + 4].copy_from_slice(&raw);
}

/// Rebuilds the hierarchy from the record offsets.
///
/// Offsets are byte positions inside the file, so the tree is stitched from
/// the positions the records actually occupy in `bytes`. The stored links are
/// `parent → child`; inverting them gives the tree view. A link that names an
/// unknown offset is ignored rather than failing the load, which keeps dirty
/// DICOMDIRs readable (tolerance).
fn stitch(
    bytes: &[u8],
    dataset: &Dataset,
    little_endian: bool,
) -> (Vec<DirectoryRecord>, Vec<usize>) {
    let items: Vec<Dataset> = dataset
        .try_get_sequence(tags::DIR_RECORD_SEQUENCE)
        .map(|sequence| sequence.items().to_vec())
        .unwrap_or_default();
    if items.is_empty() {
        return (Vec::new(), Vec::new());
    }

    // positions of the record items in the file; fall back to item order when
    // the raw bytes cannot be scanned (e.g. round-tripped through a dataset)
    let (offsets, matched) = record_offsets(bytes, dataset, &items, little_endian);
    if !matched {
        // The stored links are absolute file offsets, but the fallback positions
        // are record indices, not offsets. A stored value that happens to land in
        // 0..count (a deflated payload, or a layout-incompatible source with more
        // records than the smallest offset) would then name the wrong record.
        // Keep the records in file order and flatten the hierarchy; only
        // a directory that *stores* links is worth the warning.
        if has_stored_links(dataset, &items) {
            tracing::warn!(
                target: crate::logging::targets::MEDIA,
                "DICOMDIR record offsets do not match the file layout; the directory hierarchy is flattened",
            );
        }
        let count = items.len();
        let records = items
            .into_iter()
            .map(|dataset| DirectoryRecord {
                dataset,
                parent: None,
            })
            .collect();
        return (records, (0..count).collect());
    }
    // A zero link means "none" (PS3.3 F.4), so it never names a record.
    let mut by_offset = HashMap::with_capacity(offsets.len());
    for (index, offset) in offsets.into_iter().enumerate() {
        if offset != 0 {
            by_offset.entry(offset).or_insert(index);
        }
    }
    let index_of = |offset| by_offset.get(&offset).copied();
    let next_of = |index: usize| -> Option<usize> {
        items[index]
            .get::<u32>(tags::OFFSET_NEXT)
            .ok()
            .filter(|next| *next != 0)
            .and_then(index_of)
    };

    // The hierarchy is the sibling chain (next) rooted at each parent's first
    // child (lower). Walk it once from every offset that no other
    // record points at, which yields parent links and roots together.
    let mut parents: Vec<Option<usize>> = vec![None; items.len()];
    let pointed: Vec<bool> = {
        let mut pointed = vec![false; items.len()];
        for item in &items {
            if let Ok(lower) = item.get::<u32>(tags::OFFSET_LOWER) {
                if let Some(index) = index_of(lower) {
                    pointed[index] = true;
                }
            }
        }
        pointed
    };

    let mut roots = Vec::new();
    // a record is a root when nothing points at it via lower, and it is not
    // itself reached as a sibling (checked by walking the sibling chains)
    let mut reached = vec![false; items.len()];
    for (index, item) in items.iter().enumerate() {
        if let Ok(lower) = item.get::<u32>(tags::OFFSET_LOWER) {
            if let Some(first_child) = index_of(lower) {
                let mut cursor = Some(first_child);
                while let Some(child) = cursor {
                    if reached[child] {
                        break;
                    }
                    reached[child] = true;
                    parents[child] = Some(index);
                    cursor = next_of(child);
                }
            }
        }
    }

    // roots: the stored first-root chain, else every unreached record
    if let Ok(first) = dataset.get::<u32>(tags::OFFSET_FIRST_ROOT) {
        let mut seen = vec![false; items.len()];
        let mut cursor = index_of(first);
        while let Some(index) = cursor {
            if seen[index] {
                break;
            }
            seen[index] = true;
            roots.push(index);
            reached[index] = true;
            cursor = next_of(index);
        }
    }
    if roots.is_empty() {
        roots = (0..items.len())
            .filter(|i| !reached[*i] && !pointed[*i])
            .collect();
        // last resort for a malformed file: anything still untouched
        if roots.is_empty() {
            roots = (0..items.len()).filter(|i| parents[*i].is_none()).collect();
        }
    }

    let records: Vec<DirectoryRecord> = items
        .into_iter()
        .zip(parents)
        .map(|(dataset, parent)| DirectoryRecord { dataset, parent })
        .collect();
    (records, roots)
}

/// Whether any record names another through a stored offset, or the dataset
/// names a first/last root. Used to tell a real hierarchy from a flat one.
fn has_stored_links(dataset: &Dataset, items: &[Dataset]) -> bool {
    items.iter().any(|item| {
        [tags::OFFSET_NEXT, tags::OFFSET_LOWER]
            .into_iter()
            .any(|tag| item.get::<u32>(tag).is_ok_and(|offset| offset != 0))
    }) || [tags::OFFSET_FIRST_ROOT, tags::OFFSET_LAST_ROOT]
        .into_iter()
        .any(|tag| dataset.get::<u32>(tag).is_ok_and(|offset| offset != 0))
}

/// Positions of the record items in `bytes`, in sequence order, plus
/// whether they were matched exactly (false for the item-order fallback).
///
/// Tests only the item positions named by stored links to avoid scanning value
/// payloads, including icons. When links do not identify every record, the
/// fallback walks the direct children of Directory Record Sequence (0004,1220).
fn record_offsets(
    bytes: &[u8],
    dataset: &Dataset,
    items: &[Dataset],
    little_endian: bool,
) -> (Vec<u32>, bool) {
    // (FFFE,E000) as stored: little endian in every conformant DICOMDIR, the
    // byte-reversed form in a big-endian source.
    let item_tag: [u8; 4] = if little_endian {
        [0xFE, 0xFF, 0x00, 0xE0]
    } else {
        [0xFF, 0xFE, 0xE0, 0x00]
    };
    let mut linked = HashSet::new();
    for item in items {
        for tag in [tags::OFFSET_NEXT, tags::OFFSET_LOWER] {
            if let Ok(offset) = item.get::<u32>(tag) {
                if offset != 0 {
                    linked.insert(offset);
                }
            }
        }
    }
    for tag in [tags::OFFSET_FIRST_ROOT, tags::OFFSET_LAST_ROOT] {
        if let Ok(offset) = dataset.get::<u32>(tag) {
            linked.insert(offset);
        }
    }

    let mut named: Vec<u32> = linked
        .into_iter()
        .filter(|&position| {
            bytes
                .get(position as usize..)
                .is_some_and(|tail| tail.len() > item_tag.len() && tail.starts_with(&item_tag))
        })
        .collect();
    if named.len() == items.len() {
        named.sort_unstable();
        return (named, true);
    }
    // A dirty file with a broken chain no longer names every record, so the raw
    // item headers are read structurally: only the items that are direct children
    // of Directory Record Sequence (0004,1220) count. A blind header scan also
    // finds the items nested in each record's IconImageSequence (0088,0200) and
    // shifted the child links to the wrong records.
    if let Some(offsets) = record_sequence_item_offsets(bytes, little_endian) {
        if offsets.len() == items.len() {
            return (offsets, true);
        }
    }
    // No reliable byte layout (a dataset round-trip, a deflated payload, or items
    // this scan cannot skip): fall back to item order, which at least keeps the
    // records in file order instead of guessing positions from trailing headers.
    ((0..items.len()).map(|index| index as u32).collect(), false)
}

/// Byte offsets of the items that are direct children of the Directory Record
/// Sequence, in sequence order.
///
/// The scan follows the source's byte order (a DICOMDIR is Explicit VR Little
/// Endian per PS3.10, but non-conformant big-endian sources are readable).
/// Nested sequences (icons) are skipped by their own header, whichever length
/// form they use. Returns `None` when the bytes are not the expected layout.
fn record_sequence_item_offsets(bytes: &[u8], little_endian: bool) -> Option<Vec<u32>> {
    // (0004,1220) SQ as it appears on the wire: tag, "SQ", reserved, 4-byte length.
    let sequence_header: [u8; 6] = if little_endian {
        [0x04, 0x00, 0x20, 0x12, b'S', b'Q']
    } else {
        [0x00, 0x04, 0x12, 0x20, b'S', b'Q']
    };
    let start = bytes
        .windows(sequence_header.len())
        .position(|window| window == sequence_header)?;
    // tag (4) + VR (2) + reserved (2) + length (4): the items start after all 12.
    let mut cursor = start + 12;
    let length = read_u32(bytes, start + 8, little_endian)?;
    let sequence_end = if length == u32::MAX {
        bytes.len()
    } else {
        cursor.checked_add(length as usize)?.min(bytes.len())
    };
    let mut offsets = Vec::new();
    while cursor + 8 <= sequence_end {
        let (group, element) = read_tag(bytes, cursor, little_endian)?;
        if (group, element) == (0xFFFE, 0xE0DD) {
            break; // sequence delimiter
        }
        if (group, element) != (0xFFFE, 0xE000) {
            return None;
        }
        offsets.push(cursor as u32);
        cursor = skip_item(bytes, cursor, little_endian)?;
    }
    if offsets.is_empty() {
        None
    } else {
        Some(offsets)
    }
}

/// Skips one item header and the item's contents, returning the offset just past
/// it (after its delimitation item for the undefined-length form).
fn skip_item(bytes: &[u8], header: usize, little_endian: bool) -> Option<usize> {
    let length = read_u32(bytes, header + 4, little_endian)?;
    if length != u32::MAX {
        return (header + 8)
            .checked_add(length as usize)
            .filter(|end| *end <= bytes.len());
    }
    // undefined length: walk the item's elements until its item delimiter
    let mut cursor = header + 8;
    while cursor + 8 <= bytes.len() {
        let (group, element) = read_tag(bytes, cursor, little_endian)?;
        if (group, element) == (0xFFFE, 0xE00D) {
            return Some(cursor + 8);
        }
        if group == 0xFFFE {
            return None; // an item header where an element header belongs
        }
        // One element-header parse for the whole module: `element_span` owns the
        // long/short length field and the undefined-length sequence form, so this
        // fallback scan cannot drift from the writer's `encoded_offsets` walk.
        // A DICOMDIR is Explicit VR (PS3.10) regardless of the source byte order.
        let vr = [*bytes.get(cursor + 4)?, *bytes.get(cursor + 5)?];
        let (length, _body, end) = element_span(bytes, cursor, little_endian, true)?;
        if length == u32::MAX && &vr != b"SQ" {
            return None; // only sequences may use the undefined length here
        }
        cursor = end;
    }
    None
}

/// Skips an undefined-length sequence body, returning the offset past its
/// sequence delimiter.
fn skip_sequence(bytes: &[u8], mut cursor: usize, little_endian: bool) -> Option<usize> {
    loop {
        let (group, element) = read_tag(bytes, cursor, little_endian)?;
        if (group, element) == (0xFFFE, 0xE0DD) {
            return Some(cursor + 8);
        }
        if (group, element) != (0xFFFE, 0xE000) {
            return None;
        }
        cursor = skip_item(bytes, cursor, little_endian)?;
    }
}

fn read_tag(bytes: &[u8], at: usize, little_endian: bool) -> Option<(u16, u16)> {
    let pair = |raw: [u8; 2]| {
        if little_endian {
            u16::from_le_bytes(raw)
        } else {
            u16::from_be_bytes(raw)
        }
    };
    let group = pair(bytes.get(at..at + 2)?.try_into().ok()?);
    let element = pair(bytes.get(at + 2..at + 4)?.try_into().ok()?);
    Some((group, element))
}

fn read_u32(bytes: &[u8], at: usize, little_endian: bool) -> Option<u32> {
    let raw = bytes.get(at..at + 4)?.try_into().ok()?;
    Some(if little_endian {
        u32::from_le_bytes(raw)
    } else {
        u32::from_be_bytes(raw)
    })
}

/// PS3.5 Table 7.1-1: VRs whose explicit-VR header has a 2-byte reserved field
/// and a 4-byte length instead of a 2-byte length.
fn has_long_length_field(vr: &[u8; 2]) -> bool {
    matches!(
        vr,
        b"OB"
            | b"OD"
            | b"OF"
            | b"OL"
            | b"OV"
            | b"OW"
            | b"SQ"
            | b"SV"
            | b"UC"
            | b"UR"
            | b"UT"
            | b"UN"
            | b"UV"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::io::writer::DicomWriter;

    const CT: &str = "1.2.840.10008.5.1.4.1.1.2";

    fn instance(
        patient_id: &str,
        study: &str,
        series: &str,
        sop_class: &str,
        instance_uid: &str,
    ) -> DicomFile {
        let mut dataset = Dataset::new();
        dataset.insert_str(tags::PATIENT_ID, Vr::Lo, patient_id);
        dataset.insert_str(tags::PATIENT_NAME, Vr::Pn, "Doe^John");
        dataset.insert_str(tags::STUDY_INSTANCE_UID, Vr::Ui, study);
        dataset.insert_str(tags::SERIES_INSTANCE_UID, Vr::Ui, series);
        dataset.insert_str(tags::SOP_CLASS_UID, Vr::Ui, sop_class);
        dataset.insert_str(tags::SOP_INSTANCE_UID, Vr::Ui, instance_uid);
        // PS3.3 F.5: Type 1 directory-record keys
        dataset.insert_str(Tag::STUDY_DATE, Vr::Da, "20240101");
        dataset.insert_str(Tag::STUDY_TIME, Vr::Tm, "120000");
        dataset.insert_str(Tag::STUDY_ID, Vr::Sh, "S1");
        dataset.insert_str(Tag::MODALITY, Vr::Cs, "CT");
        dataset.insert_value(Tag::SERIES_NUMBER, 1i32);
        dataset.insert_value(Tag::INSTANCE_NUMBER, 1i32);
        dataset.set_transfer_syntax(syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone());
        DicomFile::from_dataset(dataset)
    }

    fn temp_path(name: &str) -> PathBuf {
        // unique per (process, monotonic counter, name) so concurrent test
        // binaries or a recycled PID can never collide on the same file
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "radicom-dicomdir-{}-{seq}-{name}.dcm",
            std::process::id()
        ))
    }

    /// An 8x8 8-bit MONOCHROME2 image instance (enough for an icon).
    fn image_instance(
        patient_id: &str,
        study: &str,
        series: &str,
        instance_uid: &str,
    ) -> DicomFile {
        let mut dataset = Dataset::new();
        dataset.insert_str(tags::PATIENT_ID, Vr::Lo, patient_id);
        dataset.insert_str(tags::STUDY_INSTANCE_UID, Vr::Ui, study);
        dataset.insert_str(tags::SERIES_INSTANCE_UID, Vr::Ui, series);
        dataset.insert_str(tags::SOP_CLASS_UID, Vr::Ui, CT);
        dataset.insert_str(tags::SOP_INSTANCE_UID, Vr::Ui, instance_uid);
        dataset.insert_str(Tag::STUDY_DATE, Vr::Da, "20240101");
        dataset.insert_str(Tag::STUDY_TIME, Vr::Tm, "120000");
        dataset.insert_str(Tag::STUDY_ID, Vr::Sh, "S1");
        dataset.insert_str(Tag::MODALITY, Vr::Cs, "CT");
        dataset.insert_value(Tag::SERIES_NUMBER, 1i32);
        dataset.insert_value(Tag::INSTANCE_NUMBER, 1i32);
        dataset.set_transfer_syntax(syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone());
        dataset.insert_value(Tag::SAMPLES_PER_PIXEL, 1u16);
        dataset.insert_str(Tag::PHOTOMETRIC_INTERPRETATION, Vr::Cs, "MONOCHROME2");
        dataset.insert_value(Tag::ROWS, 8u16);
        dataset.insert_value(Tag::COLUMNS, 8u16);
        dataset.insert_value(Tag::BITS_ALLOCATED, 8u16);
        dataset.insert_value(Tag::BITS_STORED, 8u16);
        dataset.insert_value(Tag::HIGH_BIT, 7u16);
        dataset.insert_value(Tag::PIXEL_REPRESENTATION, 0u16);
        dataset.insert_str(Tag::NUMBER_OF_FRAMES, Vr::Cs, "1");
        dataset.insert_or_update(crate::model::item::DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(
                Tag::PIXEL_DATA,
                Vr::Ob,
                std::sync::Arc::new(crate::model::buffer::MemoryBuffer::from(vec![128u8; 64])),
            ),
        ));
        DicomFile::from_dataset(dataset)
    }

    /// A Comprehensive SR instance carrying every SR DOCUMENT directory key.
    fn sr_instance(patient_id: &str, study: &str, series: &str, instance_uid: &str) -> DicomFile {
        let mut file = instance(
            patient_id,
            study,
            series,
            crate::uids::COMPREHENSIVE_SR_STORAGE,
            instance_uid,
        );
        let ds = &mut file.dataset;
        ds.insert_str(Tag::INSTANCE_NUMBER, Vr::Is, "7");
        ds.insert_str(Tag::COMPLETION_FLAG, Vr::Cs, "COMPLETE");
        ds.insert_str(Tag::VERIFICATION_FLAG, Vr::Cs, "UNVERIFIED");
        ds.insert_str(Tag::CONTENT_DATE, Vr::Da, "20260101");
        ds.insert_str(Tag::CONTENT_TIME, Vr::Tm, "120000");
        let mut concept = Dataset::new();
        concept.insert_str(Tag::CODE_VALUE, Vr::Sh, "12345");
        ds.insert_sequence(Tag::CONCEPT_NAME_CODE_SEQUENCE)
            .push(concept);
        file
    }

    /// A Key Object Selection Document instance.
    fn key_object_instance(
        patient_id: &str,
        study: &str,
        series: &str,
        instance_uid: &str,
    ) -> DicomFile {
        let mut file = sr_instance(patient_id, study, series, instance_uid);
        file.dataset.insert_str(
            Tag::SOP_CLASS_UID,
            Vr::Ui,
            crate::uids::KEY_OBJECT_SELECTION_DOCUMENT_STORAGE,
        );
        file.dataset.remove(&Tag::COMPLETION_FLAG);
        file.dataset.remove(&Tag::VERIFICATION_FLAG);
        let mut modifier = Dataset::new();
        modifier.insert_str(Tag::RELATIONSHIP_TYPE, Vr::Cs, "HAS CONCEPT MOD");
        modifier.insert_str(Tag::VALUE_TYPE, Vr::Cs, "CODE");
        let mut child = Dataset::new();
        child.insert_str(Tag::RELATIONSHIP_TYPE, Vr::Cs, "CONTAINS");
        child.insert_str(Tag::VALUE_TYPE, Vr::Cs, "TEXT");
        let sequence = file.dataset.insert_sequence(Tag::CONTENT_SEQUENCE);
        sequence.push(modifier);
        sequence.push(child);
        file
    }

    /// A Grayscale Softcopy Presentation State instance carrying every
    /// PRESENTATION directory key (ContentDescription is the Type 2 key).
    fn presentation_instance(
        patient_id: &str,
        study: &str,
        series: &str,
        instance_uid: &str,
    ) -> DicomFile {
        let mut file = instance(
            patient_id,
            study,
            series,
            crate::uids::GRAYSCALE_SOFTCOPY_PRESENTATION_STATE_STORAGE,
            instance_uid,
        );
        let ds = &mut file.dataset;
        ds.insert_str(Tag::INSTANCE_NUMBER, Vr::Is, "3");
        ds.insert_str(Tag::PRESENTATION_CREATION_DATE, Vr::Da, "20260101");
        ds.insert_str(Tag::PRESENTATION_CREATION_TIME, Vr::Tm, "120000");
        ds.insert_str(Tag::CONTENT_LABEL, Vr::Cs, "PRES");
        file
    }

    /// A Basic Structured Display instance (PS3.3 F.5.23 PRESENTATION keys).
    fn basic_structured_display_instance(
        patient_id: &str,
        study: &str,
        series: &str,
        instance_uid: &str,
    ) -> DicomFile {
        let mut file = presentation_instance(patient_id, study, series, instance_uid);
        file.dataset.insert_str(
            Tag::SOP_CLASS_UID,
            Vr::Ui,
            crate::uids::BASIC_STRUCTURED_DISPLAY_STORAGE,
        );
        file
    }

    /// A Waveform Presentation State instance with the F.5.49 series reference.
    fn waveform_presentation_instance(
        patient_id: &str,
        study: &str,
        series: &str,
        instance_uid: &str,
        sop_class: &str,
    ) -> DicomFile {
        let mut file = presentation_instance(patient_id, study, series, instance_uid);
        let ds = &mut file.dataset;
        ds.insert_str(Tag::SOP_CLASS_UID, Vr::Ui, sop_class);
        let mut referenced_series = Dataset::new();
        referenced_series.insert_str(Tag::SERIES_INSTANCE_UID, Vr::Ui, series);
        ds.insert_sequence(Tag::REFERENCED_SERIES_SEQUENCE)
            .push(referenced_series);
        // F.5.49 does not include BlendingSequence; ensure it is not copied.
        ds.insert_sequence(Tag::BLENDING_SEQUENCE)
            .push(Dataset::new());
        file
    }

    #[test]
    fn an_empty_file_set_id_is_legal_but_an_invalid_one_is_not() {
        // PS3.3 F.3.2: File-set ID is Type 2, so an empty value is conformant...
        let empty = DicomDirectory::new("");
        assert_eq!(empty.file_set_id().as_deref(), Some(""));
        assert!(empty.validate().is_ok(), "an empty File-set ID validates");
        //... while the CS rules (16 characters, [A-Z0-9_ ]) still apply.
        assert!(DicomDirectory::try_new("SEVENTEEN_CHARS_X").is_err());
        assert!(DicomDirectory::try_new("lower case").is_err());
        assert!(DicomDirectory::try_new("A_VALID_ID").is_ok());
    }

    #[test]
    fn a_record_offset_beyond_the_ul_range_is_an_error_not_a_truncation() {
        assert_eq!(record_offset(0).unwrap(), 0);
        assert_eq!(record_offset(u64::from(u32::MAX)).unwrap(), u32::MAX);
        assert!(record_offset(u64::from(u32::MAX) + 1).is_err());
    }

    #[test]
    fn a_new_directory_names_itself_and_is_empty() {
        let dir = DicomDirectory::new("MYFS");
        assert_eq!(dir.file_set_id().as_deref(), Some("MYFS"));
        assert!(dir.records().is_empty());
        assert!(dir.roots().is_empty());
        assert_eq!(
            dir.file()
                .file_meta
                .try_get_str(Tag::MEDIA_STORAGE_SOP_CLASS_UID)
                .unwrap(),
            MEDIA_STORAGE_DIRECTORY_SOP_CLASS
        );
        // FJ-05: FileSetID (0004,1130) is CS, not SH (PS3.6).
        assert_eq!(
            dir.file()
                .dataset
                .get_element(tags::FILE_SET_ID)
                .unwrap()
                .vr(),
            Vr::Cs,
            "FileSetID must be encoded as CS"
        );
    }

    #[test]
    fn add_file_builds_the_patient_study_series_chain() {
        let mut dir = DicomDirectory::new("MYFS");
        dir.add_file(
            &instance("P1", "1.2.3", "1.2.3.4", CT, "1.2.3.4.5"),
            "IMG0001",
        )
        .unwrap();

        assert_eq!(dir.records().len(), 4, "PATIENT, STUDY, SERIES, IMAGE");
        assert_eq!(dir.roots().len(), 1);
        assert_eq!(dir.records()[0].record_type(), RecordType::Patient);
        assert_eq!(dir.records()[1].record_type(), RecordType::Study);
        assert_eq!(dir.records()[2].record_type(), RecordType::Series);
        assert_eq!(dir.records()[3].record_type(), RecordType::Image);

        let image = &dir.records()[3];
        assert_eq!(image.referenced_file_id(), Some(PathBuf::from("IMG0001")));
        assert_eq!(image.sop_instance_uid().as_deref(), Some("1.2.3.4.5"));
        assert_eq!(
            image.transfer_syntax_uid().as_deref(),
            Some("1.2.840.10008.1.2.1")
        );
        assert_eq!(image.parent, Some(2));

        assert_eq!(dir.children(0), vec![1]);
        assert_eq!(dir.children(1), vec![2]);
        assert_eq!(dir.children(2), vec![3]);
        assert!(dir.children(3).is_empty());
    }

    #[test]
    fn children_index_stays_correct_with_many_records() {
        // Regression for the O(n²) full-table scan in `children`: build a few
        // hundred records and verify the adjacency (order included) is right.
        let mut dir = DicomDirectory::new("MANY");
        let n = 200usize;
        for i in 0..n {
            let series = format!("1.2.3.4.{i}");
            let instance_uid = format!("1.2.3.4.5.{i}");
            dir.add_file(
                &instance("P1", "1.2.3", &series, CT, &instance_uid),
                format!("IMG{i:04}"),
            )
            .unwrap();
        }
        // 1 patient + 1 study + n series + n images
        assert_eq!(dir.records().len(), 2 + 2 * n);
        let patient = 0usize;
        assert_eq!(
            dir.children(patient),
            vec![1],
            "one study under the patient"
        );
        let study = dir.children(patient)[0];
        let series = dir.children(study);
        assert_eq!(series.len(), n, "every series is a child of the study");
        assert!(
            series.windows(2).all(|w| w[0] < w[1]),
            "sibling order is ascending record index"
        );
        for &s in &series {
            assert_eq!(dir.children(s).len(), 1, "one image per series");
        }
        assert_eq!(
            dir.walk().len(),
            dir.records().len(),
            "walk reaches every record exactly once"
        );
    }

    #[test]
    fn a_trailing_space_in_the_patient_id_does_not_duplicate_the_hierarchy() {
        // FJ-D-03: `find_patient` compares trimmed IDs, so the key must be
        // trimmed before lookup/insertion or "P1 " creates a second patient.
        let mut dir = DicomDirectory::new("MYFS");
        for _ in 0..2 {
            dir.add_file(
                &instance("P1 ", "1.2.3", "1.2.3.4", CT, "1.2.3.4.5"),
                "IMG0001",
            )
            .unwrap();
        }

        assert_eq!(dir.records().len(), 4, "one PATIENT/STUDY/SERIES/IMAGE set");
        assert_eq!(dir.roots().len(), 1);
        assert_eq!(
            dir.records()[0].dataset.get_str(tags::PATIENT_ID).unwrap(),
            "P1",
            "the stored patient ID is trimmed"
        );
    }

    #[test]
    fn add_file_entry_returns_the_four_record_indices() {
        let mut dir = DicomDirectory::new("MYFS");
        let entry = dir
            .add_file_entry(
                &instance("P1", "1.2.3", "1.2.3.4", CT, "1.2.3.4.5"),
                "IMG0001",
            )
            .unwrap();

        assert_eq!(
            (entry.patient, entry.study, entry.series, entry.instance),
            (0, 1, 2, 3)
        );

        let reused = dir
            .add_file_entry(
                &instance("P1", "1.2.3", "1.2.3.4", CT, "1.2.3.4.6"),
                "IMG0002",
            )
            .unwrap();
        assert_eq!(
            (reused.patient, reused.study, reused.series, reused.instance),
            (0, 1, 2, 4)
        );
    }

    #[test]
    fn records_copy_the_specific_character_set_and_round_trip_non_ascii_names() {
        // fo-dicom copies (0008,0005) into every record (DicomDirectory.cs:719-727);
        // without it a non-ASCII PatientName has no declared encoding.
        let mut file = instance("P1", "1.2.3", "1.2.3.4", CT, "1.2.3.4.5");
        file.dataset
            .insert_str(Tag::SPECIFIC_CHARACTER_SET, Vr::Cs, "ISO_IR 192");
        file.dataset
            .insert_str(tags::PATIENT_NAME, Vr::Pn, "Müller^Jörg");

        let mut dir = DicomDirectory::new("MYFS");
        dir.add_file(&file, "IMG0001").unwrap();
        for record in dir.records() {
            assert_eq!(
                record
                    .dataset
                    .try_get_str(Tag::SPECIFIC_CHARACTER_SET)
                    .as_deref(),
                Some("ISO_IR 192"),
                "{:?} record must declare the charset",
                record.record_type()
            );
        }

        let bytes = dir.to_bytes().unwrap();
        let reopened = DicomDirectory::from_bytes(&bytes).unwrap();
        assert_eq!(
            reopened.records()[0]
                .dataset
                .try_get_str(tags::PATIENT_NAME)
                .as_deref(),
            Some("Müller^Jörg"),
            "the PATIENT record keeps its name through the DICOMDIR round trip"
        );
    }

    #[test]
    fn record_offsets_are_absolute_positions_of_item_tags() {
        // PS3.3 F.3.2.2: DICOMDIR record offsets are byte counts from the first
        // byte of the file (including the preamble, DICM prefix and file meta).
        let mut dir = DicomDirectory::new("MYFS");
        dir.add_file(
            &instance("P1", "1.2.3", "1.2.3.4", CT, "1.2.3.4.5"),
            "IMG0001",
        )
        .unwrap();
        let bytes = dir.to_bytes().unwrap();

        // absolute positions of every item tag (FFFE,E000) in the serialized file
        let item_positions: Vec<u32> = (0..bytes.len().saturating_sub(4))
            .filter(|i| {
                bytes[*i] == 0xFE
                    && bytes[*i + 1] == 0xFF
                    && bytes[*i + 2] == 0x00
                    && bytes[*i + 3] == 0xE0
            })
            .map(|i| i as u32)
            .collect();
        assert_eq!(
            item_positions.len(),
            dir.records().len(),
            "one item tag per record"
        );

        // the stored first-root offset equals the absolute position of the first item tag
        let first_root = dir
            .file()
            .dataset
            .get::<u32>(tags::OFFSET_FIRST_ROOT)
            .unwrap();
        assert_eq!(
            first_root, item_positions[0],
            "first-root offset is absolute from file start"
        );

        // every next/child offset a record carries names a real item-tag position
        for record in dir.records() {
            for tag in [tags::OFFSET_NEXT, tags::OFFSET_LOWER] {
                if let Ok(offset) = record.dataset.get::<u32>(tag) {
                    if offset != 0 {
                        assert!(
                            item_positions.contains(&offset),
                            "offset {offset} points at an item tag"
                        );
                    }
                }
            }
        }
    }

    /// The absolute record positions the old two-pass scheme derived from the
    /// writer's length calculator. It is the independent oracle for "encode once,
    /// patch in place": the bytes must carry exactly these values.
    fn pre_measure_positions(dir: &DicomDirectory) -> Vec<u32> {
        let options = WriteOptions::default();
        let syntax = dir.file.dataset.transfer_syntax();
        let writer = DicomWriter::new(options.clone());
        let mut ahead = Dataset::new();
        for item in dir.file.dataset.items() {
            if item.tag() < &tags::DIR_RECORD_SEQUENCE {
                ahead.insert_or_update(item.clone());
            }
        }
        let before_sequence = dir.file.encoded_prefix_len(&options).unwrap();
        let sequence_header = if syntax.is_explicit_vr() { 12 } else { 8 };
        let mut cursor =
            before_sequence + writer.dataset_length(&ahead, &syntax).unwrap() + sequence_header;
        let item_delimiter = if options.explicit_length_sequence_items {
            0
        } else {
            8
        };
        let mut positions = Vec::with_capacity(dir.records.len());
        for record in &dir.records {
            positions.push(record_offset(cursor).unwrap());
            cursor += 8 + writer.dataset_length(&record.dataset, &syntax).unwrap() + item_delimiter;
        }
        positions
    }

    /// Asserts every offset read back from `bytes` is the position the pre-measure
    /// scheme derived for that link, and that the encoded tree is `dir`'s tree.
    fn assert_patched_offsets(dir: &DicomDirectory, bytes: &[u8], expected: &[u32]) {
        let reopened = DicomDirectory::from_bytes(bytes).unwrap();
        assert_eq!(reopened.records().len(), dir.records().len());
        let children = build_children_map(&dir.records);
        let mut next_sibling = vec![None; dir.records.len()];
        for list in children.values() {
            for pair in list.windows(2) {
                next_sibling[pair[0]] = Some(pair[1]);
            }
        }
        for pair in dir.roots.windows(2) {
            next_sibling[pair[0]] = Some(pair[1]);
        }
        for (index, record) in reopened.records().iter().enumerate() {
            let expected_next = next_sibling[index].map_or(0, |target| expected[target]);
            let expected_lower = children
                .get(&index)
                .and_then(|children| children.first())
                .map_or(0, |&target| expected[target]);
            assert_eq!(
                record.dataset.get::<u32>(tags::OFFSET_NEXT).unwrap_or(0),
                expected_next,
                "record {index} next offset"
            );
            assert_eq!(
                record.dataset.get::<u32>(tags::OFFSET_LOWER).unwrap_or(0),
                expected_lower,
                "record {index} lower offset"
            );
        }
        let dataset = &reopened.file().dataset;
        assert_eq!(
            dataset.get::<u32>(tags::OFFSET_FIRST_ROOT).unwrap(),
            dir.roots.first().map_or(0, |&target| expected[target]),
            "first root offset"
        );
        assert_eq!(
            dataset.get::<u32>(tags::OFFSET_LAST_ROOT).unwrap(),
            dir.roots.last().map_or(0, |&target| expected[target]),
            "last root offset"
        );
        assert_eq!(reopened.walk(), dir.walk());
    }

    #[test]
    fn one_encode_patches_the_offsets_the_pre_measure_pass_derived() {
        // Small directory: one patient chain with two image leaves.
        let mut dir = DicomDirectory::new("MYFS");
        dir.add_file(
            &instance("P1", "1.2.3", "1.2.3.4", CT, "1.2.3.4.5"),
            "IMG0001",
        )
        .unwrap();
        dir.add_file(
            &instance("P1", "1.2.3", "1.2.3.4", CT, "1.2.3.4.6"),
            "IMG0002",
        )
        .unwrap();
        let bytes = dir.to_bytes().unwrap();
        let expected = pre_measure_positions(&dir);
        assert_patched_offsets(&dir, &bytes, &expected);

        // Larger directory whose leaves carry icons: the nested items must not be
        // counted as records and must not shift the patched offsets.
        use crate::media::icon::BasicIconGenerator;
        let mut with_icons = DicomDirectory::new("MYFS");
        for index in 0..3u32 {
            with_icons
                .add_file_with_icon(
                    &image_instance("P1", "1.2.3", "1.2.3.4", &format!("1.2.3.4.{}", index + 5)),
                    format!("IMG{index:04}"),
                    &BasicIconGenerator,
                )
                .unwrap();
        }
        let bytes = with_icons.to_bytes().unwrap();
        let expected = pre_measure_positions(&with_icons);
        assert_patched_offsets(&with_icons, &bytes, &expected);

        // The real 80-record fixture written by another implementation: the
        // re-encoded offsets must again be the ones the pre-measure scheme
        // derived from the writer's own layout.
        let path =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests-data/media/DICOMDIR");
        let mut fixture = DicomDirectory::open(&path).unwrap();
        let bytes = fixture.to_bytes().unwrap();
        let expected = pre_measure_positions(&fixture);
        assert_patched_offsets(&fixture, &bytes, &expected);
    }

    #[test]
    fn a_second_instance_shares_the_chain() {
        let mut dir = DicomDirectory::new("MYFS");
        dir.add_file(
            &instance("P1", "1.2.3", "1.2.3.4", CT, "1.2.3.4.5"),
            "IMG0001",
        )
        .unwrap();
        dir.add_file(
            &instance("P1", "1.2.3", "1.2.3.4", CT, "1.2.3.4.6"),
            "IMG0002",
        )
        .unwrap();

        assert_eq!(dir.records().len(), 5);
        assert_eq!(
            dir.children(2).len(),
            2,
            "both images hang under one series"
        );
        assert_eq!(
            dir.records()[4].referenced_file_id(),
            Some(PathBuf::from("IMG0002"))
        );
    }

    #[test]
    fn adding_the_same_instance_twice_does_not_duplicate_the_leaf() {
        // FEAT-14: fo-dicom CreateImageRecord returns the existing record.
        let mut dir = DicomDirectory::new("MYFS");
        let entry = dir
            .add_file_entry(
                &instance("P1", "1.2.3", "1.2.3.4", CT, "1.2.3.4.5"),
                "IMG0001",
            )
            .unwrap();
        let before = dir.records().len();
        let again = dir
            .add_file_entry(
                &instance("P1", "1.2.3", "1.2.3.4", CT, "1.2.3.4.5"),
                "IMG0001",
            )
            .unwrap();
        assert_eq!(dir.records().len(), before, "no second IMAGE record");
        assert_eq!(again.instance, entry.instance, "the same leaf is returned");
        assert_eq!(dir.children(entry.series).len(), 1);
    }

    #[test]
    fn the_same_instance_under_a_new_hierarchy_returns_its_existing_owner() {
        let mut dir = DicomDirectory::new("MYFS");
        let mut file = instance("P1", "1.2.3", "1.2.4", CT, "1.2.5");
        let entry = dir.add_file_entry(&file, "IMG0001").unwrap();
        let before_bytes = dir.to_bytes().unwrap();
        let before_records = dir.records().len();

        file.dataset.insert_str(tags::PATIENT_ID, Vr::Lo, "P2");
        file.dataset
            .insert_str(tags::STUDY_INSTANCE_UID, Vr::Ui, "2.2.3");
        file.dataset
            .insert_str(tags::SERIES_INSTANCE_UID, Vr::Ui, "2.2.4");
        let again = dir.add_file_entry(&file, "IMG0001").unwrap();
        assert_eq!(again, entry, "the existing owning hierarchy is returned");
        assert_eq!(dir.records().len(), before_records);
        assert_eq!(dir.find_patient("P2"), None, "no new hierarchy was created");
        assert_eq!(
            dir.to_bytes().unwrap(),
            before_bytes,
            "the directory is unchanged"
        );
    }

    #[test]
    fn legacy_key_object_sr_document_leaves_remain_idempotent() {
        let file = key_object_instance("P1", "1.2.3", "1.2.4", "1.2.5");
        let mut dir = DicomDirectory::new("MYFS");
        let entry = dir.add_file_entry(&file, "KO0001").unwrap();
        let mut bytes = dir.to_bytes().unwrap();
        let header = [0x04u8, 0x00, 0x30, 0x14, b'C', b'S', 0x0e, 0x00];
        let needle = b"KEY OBJECT DOC";
        let position = bytes
            .windows(header.len() + needle.len())
            .rposition(|window| {
                window.starts_with(&header) && window[header.len()..].starts_with(needle)
            })
            .expect("the KEY OBJECT DOC record type is present");
        let replacement = [0x04u8, 0x00, 0x30, 0x14, b'C', b'S', 0x0c, 0x00]
            .into_iter()
            .chain(*b"SR DOCUMENT ");
        bytes.splice(
            position..position + header.len() + needle.len(),
            replacement,
        );

        let mut legacy = DicomDirectory::from_bytes(&bytes).unwrap();
        assert_eq!(
            legacy.records()[entry.instance].record_type(),
            RecordType::SrDocument
        );
        let before_records = legacy.records().len();
        let before_dump = legacy.records()[entry.instance].dataset.to_dump_string();
        for file_id in ["KO0001", "NEWKO1"] {
            let again = legacy.add_file_entry(&file, file_id).unwrap();
            assert_eq!(again.instance, entry.instance, "{file_id}");
            assert_eq!(legacy.records().len(), before_records, "{file_id}");
            assert_eq!(
                legacy.records()[entry.instance].dataset.to_dump_string(),
                before_dump,
                "{file_id}: the legacy leaf is untouched"
            );
        }

        let mut other = file.clone();
        other
            .dataset
            .insert_str(tags::SOP_INSTANCE_UID, Vr::Ui, "1.2.5.9");
        let error = legacy
            .add_file_entry(&other, "KO0001")
            .expect_err("a different instance reusing the file ID is a duplicate");
        assert!(error.to_string().contains("duplicate"), "{error}");
        assert_eq!(legacy.records().len(), before_records);
    }

    #[test]
    fn a_rejected_duplicate_file_id_from_a_new_patient_leaves_records_and_lookup_unchanged() {
        let mut dir = DicomDirectory::new("MYFS");
        let entry = dir
            .add_file_entry(
                &instance("P1", "1.2.3", "1.2.3.4", CT, "1.2.3.4.5"),
                "IMG0001",
            )
            .unwrap();
        let before_bytes = dir.to_bytes().unwrap();

        let duplicate = instance("P2", "1.2.9", "1.2.9.4", CT, "1.2.9.4.5");
        let error = dir
            .add_file_entry(&duplicate, "IMG0001")
            .expect_err("duplicate ReferencedFileID is rejected");
        assert!(error.to_string().contains("duplicate"), "{error}");

        assert_eq!(
            dir.records().len(),
            4,
            "no PATIENT/STUDY/SERIES record was created"
        );
        assert_eq!(dir.roots(), &[0], "no second patient root was created");
        assert_eq!(dir.find_patient("P1"), Some(entry.patient));
        assert_eq!(
            dir.find_patient("P2"),
            None,
            "the new patient was not indexed"
        );
        assert_eq!(dir.find_study("1.2.3"), Some(entry.study));
        assert_eq!(
            dir.find_study("1.2.9"),
            None,
            "the new study was not indexed"
        );
        assert_eq!(dir.find_series("1.2.3.4"), Some(entry.series));
        assert_eq!(
            dir.find_series("1.2.9.4"),
            None,
            "the new series was not indexed"
        );
        assert_eq!(dir.children(entry.series).len(), 1);
        assert_eq!(
            dir.to_bytes().unwrap(),
            before_bytes,
            "the directory is unchanged"
        );
    }

    #[test]
    fn re_adding_an_instance_under_another_instances_file_id_is_rejected() {
        let mut dir = DicomDirectory::new("MYFS");
        let first = instance("P1", "1.2.3", "1.2.3.4", CT, "1.2.3.4.5");
        let entry = dir.add_file_entry(&first, "IMG0001").unwrap();
        dir.add_file_entry(
            &instance("P1", "1.2.3", "1.2.3.4", CT, "1.2.3.4.6"),
            "IMG0002",
        )
        .unwrap();
        let before_bytes = dir.to_bytes().unwrap();
        let before_records = dir.records().len();

        let error = dir
            .add_file_entry(&first, "IMG0002")
            .expect_err("another record's File ID is not an idempotent repeat");
        assert!(error.to_string().contains("duplicate"), "{error}");
        assert_eq!(dir.records().len(), before_records);
        assert_eq!(
            dir.to_bytes().unwrap(),
            before_bytes,
            "the directory is unchanged"
        );

        // The same instance under its own file ID, or a new unused one, still
        // returns the existing leaf without changing the directory.
        for file_id in ["IMG0001", "IMG0003"] {
            let again = dir.add_file_entry(&first, file_id).unwrap();
            assert_eq!(again.instance, entry.instance);
            assert_eq!(dir.records().len(), before_records);
            assert_eq!(dir.to_bytes().unwrap(), before_bytes);
        }
    }

    #[test]
    fn sr_and_presentation_states_map_to_their_record_types() {
        // FEAT-13: classes beyond the original six hard-coded SR UIDs.
        use crate::uids;
        for uid in [
            uids::BASIC_TEXT_SR_STORAGE,
            uids::X_RAY_RADIATION_DOSE_SR_STORAGE,
            uids::CHEST_CADSR_STORAGE,
            uids::COLON_CADSR_STORAGE,
            uids::ACQUISITION_CONTEXT_SR_STORAGE,
            uids::PATIENT_RADIATION_DOSE_SR_STORAGE,
        ] {
            assert_eq!(
                StorageCategory::of_sop_class(uid),
                StorageCategory::SrDocument,
                "{uid}"
            );
        }
        assert_eq!(
            StorageCategory::of_sop_class(crate::uids::KEY_OBJECT_SELECTION_DOCUMENT_STORAGE),
            StorageCategory::KeyObject,
            "PS3.3 F.5.26 gives Key Object Selection its own record type"
        );
        for uid in [
            uids::GRAYSCALE_SOFTCOPY_PRESENTATION_STATE_STORAGE,
            uids::VOLUME_RENDERING_VOLUMETRIC_PRESENTATION_STATE_STORAGE,
            uids::VARIABLE_MODALITY_LUT_SOFTCOPY_PRESENTATION_STATE_STORAGE,
        ] {
            assert_eq!(
                StorageCategory::of_sop_class(uid),
                StorageCategory::Presentation,
                "{uid}"
            );
        }
        // surrounding whitespace is tolerated, CT stays an image
        assert_eq!(
            StorageCategory::of_sop_class(" 1.2.840.10008.5.1.4.1.1.88.67 "),
            StorageCategory::SrDocument
        );
        assert_eq!(StorageCategory::of_sop_class(CT), StorageCategory::Image);
    }

    #[test]
    fn leaf_and_level_records_copy_the_identifying_attributes() {
        // FEAT-15: fo-dicom DicomDirectoryRecordType attribute sets.
        let mut file = instance(
            "P1",
            "1.2.3",
            "1.2.3.4",
            crate::uids::COMPREHENSIVE_SR_STORAGE,
            "1.2.3.4.5",
        );
        let ds = &mut file.dataset;
        ds.insert_str(Tag::INSTANCE_NUMBER, Vr::Is, "7");
        ds.insert_str(Tag::COMPLETION_FLAG, Vr::Cs, "COMPLETE");
        ds.insert_str(Tag::VERIFICATION_FLAG, Vr::Cs, "UNVERIFIED");
        ds.insert_str(Tag::CONTENT_DATE, Vr::Da, "20260101");
        ds.insert_str(Tag::CONTENT_TIME, Vr::Tm, "120000");
        ds.insert_str(Tag::PATIENT_BIRTH_DATE, Vr::Da, "19700101");
        ds.insert_str(Tag::PATIENT_SEX, Vr::Cs, "M");
        ds.insert_str(Tag::SERIES_DATE, Vr::Da, "20260101");
        ds.insert_str(Tag::SERIES_TIME, Vr::Tm, "120000");
        ds.insert_str(Tag::SERIES_DESCRIPTION, Vr::Lo, "Report series");
        let mut concept = Dataset::new();
        concept.insert_str(Tag::CODE_VALUE, Vr::Sh, "12345");
        ds.insert_sequence(Tag::CONCEPT_NAME_CODE_SEQUENCE)
            .push(concept);

        let mut dir = DicomDirectory::new("MYFS");
        dir.add_file(&file, "SR0001").unwrap();

        let patient = &dir.records()[0];
        assert_eq!(
            patient
                .dataset
                .try_get_str(Tag::PATIENT_BIRTH_DATE)
                .as_deref(),
            Some("19700101")
        );
        assert_eq!(
            patient.dataset.try_get_str(Tag::PATIENT_SEX).as_deref(),
            Some("M")
        );

        let series = &dir.records()[2];
        assert_eq!(
            series.dataset.try_get_str(Tag::SERIES_DATE).as_deref(),
            Some("20260101")
        );
        assert_eq!(
            series.dataset.try_get_str(Tag::SERIES_TIME).as_deref(),
            Some("120000")
        );
        assert_eq!(
            series
                .dataset
                .try_get_str(Tag::SERIES_DESCRIPTION)
                .as_deref(),
            Some("Report series")
        );

        let leaf = dir.records().last().unwrap();
        assert_eq!(leaf.record_type(), RecordType::SrDocument);
        assert_eq!(
            leaf.dataset.try_get_str(Tag::INSTANCE_NUMBER).as_deref(),
            Some("7")
        );
        assert_eq!(
            leaf.dataset.try_get_str(Tag::COMPLETION_FLAG).as_deref(),
            Some("COMPLETE")
        );
        assert_eq!(
            leaf.dataset.try_get_str(Tag::VERIFICATION_FLAG).as_deref(),
            Some("UNVERIFIED")
        );
        assert_eq!(
            leaf.dataset.try_get_str(Tag::CONTENT_DATE).as_deref(),
            Some("20260101")
        );
        let concept = leaf
            .dataset
            .try_get_sequence(Tag::CONCEPT_NAME_CODE_SEQUENCE)
            .expect("concept name sequence copied");
        assert_eq!(
            concept.items()[0].try_get_str(Tag::CODE_VALUE).as_deref(),
            Some("12345")
        );
    }

    #[test]
    fn a_new_study_shares_the_patient() {
        let mut dir = DicomDirectory::new("MYFS");
        dir.add_file(&instance("P1", "1.2.3", "1.2.3.4", CT, "1.2.3.4.5"), "A")
            .unwrap();
        dir.add_file(&instance("P1", "1.2.9", "1.2.9.4", CT, "1.2.9.4.5"), "B")
            .unwrap();
        assert_eq!(dir.records().len(), 7);
        assert_eq!(dir.roots().len(), 1, "one patient");
        assert_eq!(dir.children(0).len(), 2, "two studies");
    }

    #[test]
    fn a_new_series_shares_the_study() {
        let mut dir = DicomDirectory::new("MYFS");
        dir.add_file(&instance("P1", "1.2.3", "1.2.3.4", CT, "1.2.3.4.5"), "A")
            .unwrap();
        dir.add_file(&instance("P1", "1.2.3", "1.2.3.9", CT, "1.2.3.9.5"), "B")
            .unwrap();
        assert_eq!(dir.records().len(), 6);
        assert_eq!(dir.children(1).len(), 2, "one study, two series");
        assert_eq!(dir.children(0).len(), 1);
    }

    #[test]
    fn a_different_patient_is_a_second_root() {
        let mut dir = DicomDirectory::new("MYFS");
        dir.add_file(&instance("P1", "1.2.3", "1.2.3.4", CT, "1.2.3.4.5"), "A")
            .unwrap();
        dir.add_file(&instance("P2", "1.2.9", "1.2.9.4", CT, "1.2.9.4.5"), "B")
            .unwrap();
        assert_eq!(dir.roots().len(), 2);
        assert_eq!(dir.roots(), &[0, 4]);
    }

    #[test]
    fn storage_category_selects_the_leaf_record_type() {
        let mut dir = DicomDirectory::new("MYFS");
        dir.add_file(&sr_instance("P1", "1.2.3", "1.2.3.4", "9.9.9"), "SR1")
            .unwrap();
        dir.add_file(
            &presentation_instance("P1", "1.2.3", "1.2.3.4", "8.8.8"),
            "GS1",
        )
        .unwrap();
        dir.add_file(&instance("P1", "1.2.3", "1.2.3.4", CT, "7.7.7"), "CT1")
            .unwrap();

        let kinds: Vec<RecordType> = dir
            .records()
            .iter()
            .filter(|r| r.parent == Some(2))
            .map(|r| r.record_type())
            .collect();
        assert_eq!(
            kinds,
            vec![
                RecordType::SrDocument,
                RecordType::Presentation,
                RecordType::Image
            ]
        );
    }

    #[test]
    fn repeated_serialization_reuses_file_sequence_items() {
        let mut directory = DicomDirectory::new("FS");
        directory
            .add_file(&instance("P1", "1.2.3", "1.2.4", CT, "1.2.5"), "IMG1")
            .unwrap();
        let bytes = directory.to_bytes().unwrap();
        let items_address = directory
            .file()
            .dataset
            .try_get_sequence(tags::DIR_RECORD_SEQUENCE)
            .unwrap()
            .items()
            .as_ptr();

        assert_eq!(directory.to_bytes().unwrap(), bytes);
        assert_eq!(
            directory
                .file()
                .dataset
                .try_get_sequence(tags::DIR_RECORD_SEQUENCE)
                .unwrap()
                .items()
                .as_ptr(),
            items_address,
            "saving an unchanged directory should reuse its existing sequence items"
        );
    }

    #[test]
    fn reopened_indexes_keep_uid_matching_scoped_to_the_parent() {
        let mut directory = DicomDirectory::new("FS");
        directory
            .add_file(&instance("P1", "1.2.3", "1.2.4", CT, "1.2.5"), "IMG1")
            .unwrap();
        let mut reopened = DicomDirectory::from_bytes(&directory.to_bytes().unwrap()).unwrap();
        let second = reopened
            .add_file_entry(&instance("P2", "1.2.3", "1.2.4", CT, "1.2.5"), "IMG2")
            .unwrap();
        assert_eq!(
            second,
            DicomDirectoryEntry {
                patient: 4,
                study: 5,
                series: 6,
                instance: 7,
            }
        );
        assert_eq!(reopened.find_study("1.2.3"), Some(1));
        assert_eq!(reopened.find_series("1.2.4"), Some(2));
        assert_eq!(
            reopened
                .add_file_entry(&instance("P1", "1.2.3", "1.2.4", CT, "1.2.5"), "IMG2")
                .unwrap()
                .instance,
            3
        );
        assert!(reopened
            .add_file_entry(&instance("P2", "1.2.3", "1.2.4", CT, "1.2.6"), "IMG1")
            .is_err());
        let reloaded = DicomDirectory::from_bytes(&reopened.to_bytes().unwrap()).unwrap();
        assert_eq!(reloaded.roots(), &[0, 4]);
        assert_eq!(reloaded.children(2), [3]);
        assert_eq!(reloaded.children(6), [7]);
    }

    #[test]
    fn save_and_open_round_trip_the_tree() {
        let path = temp_path("roundtrip");
        let mut dir = DicomDirectory::new("MYFS");
        dir.add_file(
            &instance("P1", "1.2.3", "1.2.3.4", CT, "1.2.3.4.5"),
            "IMG0001",
        )
        .unwrap();
        dir.add_file(
            &instance("P1", "1.2.3", "1.2.3.4", CT, "1.2.3.4.6"),
            "IMG0002",
        )
        .unwrap();
        dir.save(&path).unwrap();

        let reopened = DicomDirectory::open(&path).unwrap();
        assert_eq!(reopened.records().len(), 5, "every record survived");
        assert_eq!(reopened.roots(), &[0]);
        assert_eq!(reopened.records()[0].record_type(), RecordType::Patient);
        assert_eq!(reopened.children(2).len(), 2, "the sibling chain survived");
        assert_eq!(
            reopened.records()[4].referenced_file_id(),
            Some(PathBuf::from("IMG0002"))
        );
        assert_eq!(reopened.file_set_id().as_deref(), Some("MYFS"));

        let dataset = &reopened.file().dataset;
        assert!(dataset.get::<u32>(tags::OFFSET_FIRST_ROOT).unwrap() > 0);
        assert!(dataset.get::<u32>(tags::OFFSET_LAST_ROOT).unwrap() > 0);

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn save_uses_a_sibling_temp_file_and_cleans_it_up_on_failure() {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "radicom-dicomdir-atomic-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let mut directory = DicomDirectory::new("MYFS");
        directory
            .add_file(&instance("P1", "1.2.3", "1.2.4", CT, "1.2.5"), "IMG0001")
            .unwrap();

        // A successful save leaves only the destination, never its temp file.
        let target = dir.join("DICOMDIR");
        directory.save(&target).unwrap();
        let mut names: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, vec!["DICOMDIR"], "the temp file was renamed away");

        // A failed rename (the destination is a directory) removes the temp
        // file and leaves the destination in place.
        let blocked = dir.join("BLOCKED");
        std::fs::create_dir(&blocked).unwrap();
        let error = directory
            .save(&blocked)
            .expect_err("renaming a file onto a directory fails");
        assert!(error.to_string().contains("rename"), "{error}");
        assert!(blocked.is_dir(), "the destination was not removed");
        let mut names: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(
            names,
            vec!["BLOCKED", "DICOMDIR"],
            "the failed save cleaned up its temp file"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_big_endian_dicomdir_keeps_its_hierarchy() {
        // PS3.10 pins the media directory to Explicit VR Little Endian, but
        // a non-conformant big-endian source must still load with its tree: the
        // record positions are scanned out of the source bytes in its byte order.
        let mut dir = DicomDirectory::new("MYFS");
        dir.add_file(
            &instance("P1", "1.2.3", "1.2.3.4", CT, "1.2.3.4.5"),
            "IMG0001",
        )
        .unwrap();
        dir.add_file(
            &instance("P1", "1.2.3", "1.2.3.4", CT, "1.2.3.4.6"),
            "IMG0002",
        )
        .unwrap();
        dir.file
            .dataset
            .set_transfer_syntax(syntaxes::EXPLICIT_VR_BIG_ENDIAN.clone());
        let bytes = dir.to_bytes().unwrap();
        assert!(
            bytes
                .windows(4)
                .any(|window| window == [0xFF, 0xFE, 0xE0, 0x00]),
            "a big-endian source stores the item tag byte-reversed"
        );

        let reopened = DicomDirectory::from_bytes(&bytes).unwrap();
        assert_eq!(reopened.records().len(), 5, "every record survived");
        assert_eq!(
            reopened.roots(),
            &[0],
            "the stored first-root link matched a real position"
        );
        assert_eq!(reopened.children(2).len(), 2, "the sibling chain survived");
        assert_eq!(
            reopened.file().dataset.transfer_syntax().uid(),
            syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.uid(),
            "a re-save is normalized to Explicit VR Little Endian"
        );
    }

    #[test]
    fn a_deflated_directory_keeps_file_order_and_flattens_the_tree() {
        // A deflated payload has no byte positions the stored offsets can name,
        // so the records cannot be stitched. Enough records also make
        // some absolute offsets small enough to be mistaken for record indices;
        // trusting them used to invent parents and skip roots, corrupting the
        // tree instead of flattening it.
        let mut dir = DicomDirectory::new("MYFS");
        for index in 0..800u32 {
            dir.add_file(
                &instance(
                    "P1",
                    "1.2.3",
                    "1.2.3.4",
                    CT,
                    &format!("1.2.3.4.{}", index + 5),
                ),
                format!("IMG{index:04}"),
            )
            .unwrap();
        }
        let record_count = dir.records().len();
        // rebuild while readable, write the positions the old scheme derived,
        // then deflate the dataset: the stored offsets still name the
        // uncompressed layout the scan cannot find again
        dir.rebuild().unwrap();
        let positions = pre_measure_positions(&dir);
        let links = dir.links();
        assert!(
            links.iter().any(|&(next, _)| next.is_some()),
            "the deflated test must store at least one nonzero link"
        );
        dir.patch_offsets(&links, &positions);
        dir.file
            .dataset
            .set_transfer_syntax(syntaxes::DEFLATED_EXPLICIT_VR_LITTLE_ENDIAN.clone());
        let bytes = dir.file.to_bytes(&WriteOptions::default()).unwrap();

        let reopened = DicomDirectory::from_bytes(&bytes).unwrap();
        assert_eq!(
            reopened.records().len(),
            record_count,
            "every record survived"
        );
        assert_eq!(
            reopened.roots(),
            (0..record_count).collect::<Vec<_>>(),
            "an unmatched layout keeps file order and flattens the hierarchy"
        );
        assert!(
            reopened
                .records()
                .iter()
                .all(|record| record.parent.is_none()),
            "no record gets a parent it cannot prove"
        );
        reopened.validate().expect("a flat directory is valid");
    }

    #[test]
    fn a_deep_record_chain_walks_and_validates_without_recursion() {
        // A crafted directory can nest tens of thousands of levels; walk() and
        // validate() used one stack frame per level and overflowed the thread
        // stack. The walk is iterative now, so depth is bounded by memory.
        let depth = 20_000usize;
        let mut dir = DicomDirectory::new("MYFS");
        for index in 0..depth {
            let mut record = Dataset::new();
            record.insert_str(tags::RECORD_TYPE, Vr::Cs, "PATIENT");
            dir.records.push(DirectoryRecord {
                dataset: record,
                parent: index.checked_sub(1),
            });
        }
        dir.roots = vec![0];
        dir.children_by_parent = build_children_map(&dir.records);

        let walked = dir.walk();
        assert_eq!(walked.len(), depth);
        assert_eq!(walked[0], (0, 0));
        assert_eq!(walked[depth - 1], (depth - 1, depth - 1));
        dir.validate().expect("a single deep chain is valid");
    }

    #[test]
    fn written_offsets_are_real_byte_positions() {
        // offsets must point at record items, which is what a reader follows
        let mut dir = DicomDirectory::new("MYFS");
        dir.add_file(&instance("P1", "1.2.3", "1.2.3.4", CT, "1.2.3.4.5"), "A")
            .unwrap();
        dir.add_file(&instance("P1", "1.2.3", "1.2.3.4", CT, "1.2.3.4.6"), "B")
            .unwrap();
        let bytes = dir.to_bytes().unwrap();

        // locate every item header (FFFE,E000) after the record sequence starts
        let mut item_positions = Vec::new();
        for index in 0..bytes.len().saturating_sub(4) {
            if bytes[index] == 0xFE
                && bytes[index + 1] == 0xFF
                && bytes[index + 2] == 0x00
                && bytes[index + 3] == 0xE0
            {
                item_positions.push(index as u32);
            }
        }
        assert_eq!(item_positions.len(), 5, "one item per record");

        // every stored offset must name a real item header position
        let reopened = DicomDirectory::from_bytes(&bytes).unwrap();
        let sequence = reopened
            .file()
            .dataset
            .try_get_sequence(tags::DIR_RECORD_SEQUENCE)
            .unwrap();
        for item in sequence.items() {
            if let Ok(lower) = item.get::<u32>(tags::OFFSET_LOWER) {
                if lower != 0 {
                    assert!(
                        item_positions.contains(&lower),
                        "lower offset {lower} is not an item position"
                    );
                }
            }
            if let Ok(next) = item.get::<u32>(tags::OFFSET_NEXT) {
                if next != 0 {
                    assert!(
                        item_positions.contains(&next),
                        "next offset {next} is not an item position"
                    );
                }
            }
        }

        // and the root offsets name the first and last root items
        let first_root = reopened
            .file()
            .dataset
            .get::<u32>(tags::OFFSET_FIRST_ROOT)
            .unwrap();
        assert_eq!(
            first_root, item_positions[0],
            "the first root offset names the first item"
        );
    }

    #[test]
    fn add_file_with_icon_attaches_a_preview_that_survives_save() {
        use crate::media::icon::BasicIconGenerator;

        let path = temp_path("icon");
        let mut dir = DicomDirectory::new("MYFS");
        dir.add_file_with_icon(
            &image_instance("P1", "1.2.3", "1.2.3.4", "1.2.3.4.5"),
            "IMG0001",
            &BasicIconGenerator,
        )
        .unwrap();

        // the leaf record carries the icon sequence
        let leaf = &dir.records()[3];
        let icon_sequence = leaf
            .dataset
            .try_get_sequence(Tag::ICON_IMAGE_SEQUENCE)
            .unwrap();
        assert_eq!(icon_sequence.items().len(), 1);
        let icon = &icon_sequence.items()[0];
        assert_eq!(
            icon.try_get_str(Tag::PHOTOMETRIC_INTERPRETATION).as_deref(),
            Some("MONOCHROME2")
        );

        // and the icon survives a save/open round-trip
        dir.save(&path).unwrap();
        let reopened = DicomDirectory::open(&path).unwrap();
        let leaf = &reopened.records()[3];
        let icon_sequence = leaf
            .dataset
            .try_get_sequence(Tag::ICON_IMAGE_SEQUENCE)
            .unwrap();
        assert_eq!(icon_sequence.items().len(), 1, "the icon round-trips");
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn a_failing_icon_generator_only_costs_the_preview() {
        // fo-dicom's AddIconSequence swallows icon errors: the record is added
        // without a preview rather than failing the whole directory
        struct Failing;
        impl IconGenerator for Failing {
            fn generate(&self, _dataset: &Dataset) -> Result<Option<Dataset>, Error> {
                Err(record_error("the icon could not be built"))
            }

            fn generate_frame(
                &self,
                _dataset: &Dataset,
                _frame: u32,
            ) -> Result<Option<Dataset>, Error> {
                Err(record_error("the icon could not be built"))
            }
        }

        let mut dir = DicomDirectory::new("MYFS");
        dir.add_file_with_icon(
            &image_instance("P1", "1.2.3", "1.2.3.4", "1.2.3.4.5"),
            "IMG0001",
            &Failing,
        )
        .expect("a failing icon generator must not abort the build");

        assert_eq!(dir.records().len(), 4, "the IMAGE record is still added");
        assert_eq!(dir.records()[3].record_type(), RecordType::Image);
        assert!(
            dir.records()[3]
                .dataset
                .try_get_sequence(Tag::ICON_IMAGE_SEQUENCE)
                .is_none(),
            "no icon sequence is attached"
        );

        // and the directory still writes and reopens as a valid four-record tree
        let bytes = dir.to_bytes().unwrap();
        let reopened = DicomDirectory::from_bytes(&bytes).unwrap();
        assert_eq!(reopened.walk(), vec![(0, 0), (1, 1), (2, 2), (3, 3)]);
    }

    /// Byte position of every record item whose `DirectoryRecordType` is
    /// `record_type`, in file order.
    ///
    /// Independent of the offsets under test: it finds the `(0004,1430)` CS
    /// element in the raw bytes and walks back to the item header that owns it.
    fn record_item_positions(bytes: &[u8], record_type: &str) -> Vec<u32> {
        let mut value = record_type.as_bytes().to_vec();
        if value.len() % 2 == 1 {
            value.push(b' '); // CS values are padded to even length
        }
        let mut needle = vec![0x04, 0x00, 0x30, 0x14, b'C', b'S'];
        needle.extend_from_slice(&(value.len() as u16).to_ne_bytes());
        needle.extend_from_slice(&value);

        let mut positions = Vec::new();
        let mut from = 0;
        while let Some(offset) = bytes[from..]
            .windows(needle.len())
            .position(|w| w == needle)
        {
            let element = from + offset;
            let header = (0..element)
                .rev()
                .find(|i| {
                    bytes[*i] == 0xFE
                        && bytes[*i + 1] == 0xFF
                        && bytes[*i + 2] == 0x00
                        && bytes[*i + 3] == 0xE0
                })
                .expect("the record type element is inside an item");
            positions.push(header as u32);
            from = element + needle.len();
        }
        positions
    }

    #[test]
    fn offsets_name_the_records_not_the_items_nested_in_them() {
        use crate::media::icon::BasicIconGenerator;

        // two 4-level chains; each leaf carries an IconImageSequence, so the
        // file holds more item headers than records
        let mut dir = DicomDirectory::new("MYFS");
        dir.add_file_with_icon(
            &image_instance("P1", "1.2.3", "1.2.3.4", "1.2.3.4.5"),
            "IMG0001",
            &BasicIconGenerator,
        )
        .unwrap();
        dir.add_file_with_icon(
            &image_instance("P2", "9.8.7", "9.8.7.6", "9.8.7.6.5"),
            "IMG0002",
            &BasicIconGenerator,
        )
        .unwrap();
        let bytes = dir.to_bytes().unwrap();

        let patients = record_item_positions(&bytes, "PATIENT");
        let studies = record_item_positions(&bytes, "STUDY");
        let series = record_item_positions(&bytes, "SERIES");
        let images = record_item_positions(&bytes, "IMAGE");
        assert_eq!(
            (patients.len(), studies.len(), series.len(), images.len()),
            (2, 2, 2, 2)
        );
        let item_headers = bytes
            .windows(4)
            .filter(|w| w[0] == 0xFE && w[1] == 0xFF && w[2] == 0x00 && w[3] == 0xE0)
            .count();
        assert_eq!(
            item_headers,
            8 + 2,
            "the two icons add one item header each"
        );

        // PS3.3 F.2.2: the root offsets name the first and last PATIENT record
        let dataset = &dir.file().dataset;
        assert_eq!(
            dataset.get::<u32>(tags::OFFSET_FIRST_ROOT).unwrap(),
            patients[0]
        );
        assert_eq!(
            dataset.get::<u32>(tags::OFFSET_LAST_ROOT).unwrap(),
            patients[1]
        );

        // and each level record points at its own child, not at a nested item
        let records = dir.records();
        assert_eq!(
            records[0].dataset.get::<u32>(tags::OFFSET_LOWER).unwrap(),
            studies[0]
        );
        assert_eq!(
            records[1].dataset.get::<u32>(tags::OFFSET_LOWER).unwrap(),
            series[0]
        );
        assert_eq!(
            records[2].dataset.get::<u32>(tags::OFFSET_LOWER).unwrap(),
            images[0]
        );
        assert_eq!(
            records[0].dataset.get::<u32>(tags::OFFSET_NEXT).unwrap(),
            patients[1],
            "the first patient links the second root"
        );
        assert_eq!(
            records[3].dataset.get::<u32>(tags::OFFSET_LOWER).unwrap(),
            0,
            "the leaf has no children"
        );
        assert_eq!(
            records[3].dataset.get::<u32>(tags::OFFSET_NEXT).unwrap(),
            0,
            "the leaf ends the chain"
        );

        // reopening maps the offsets back to the records: a full 8-record tree
        let reopened = DicomDirectory::from_bytes(&bytes).unwrap();
        assert_eq!(reopened.roots(), &[0, 4], "both PATIENT records are roots");
        assert_eq!(
            reopened.walk(),
            vec![
                (0, 0),
                (1, 1),
                (2, 2),
                (3, 3),
                (4, 0),
                (5, 1),
                (6, 2),
                (7, 3)
            ],
            "each patient owns its own four-level chain"
        );
    }

    #[test]
    fn a_real_dicomdir_opens_with_the_whole_tree() {
        // tests-data/media/DICOMDIR: 20 patients, one STUDY/SERIES/IMAGE each,
        // written by another implementation, so the stored offsets are the only
        // thing tying the records together.
        let path =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests-data/media/DICOMDIR");
        let dir = DicomDirectory::open(&path).unwrap();

        assert_eq!(dir.records().len(), 80, "four levels for twenty patients");
        assert_eq!(
            dir.roots(),
            &(0..20).map(|i| i * 4).collect::<Vec<usize>>()[..],
            "one root per patient"
        );
        assert_eq!(
            dir.walk().len(),
            80,
            "every record is reachable from a root"
        );
        for (index, depth) in dir.walk() {
            assert_eq!(depth, index % 4, "records are laid out patient to image");
            let expected = match index % 4 {
                0 => RecordType::Patient,
                1 => RecordType::Study,
                2 => RecordType::Series,
                _ => RecordType::Image,
            };
            assert_eq!(
                dir.records()[index].record_type(),
                expected,
                "record {index}"
            );
        }
    }

    #[test]
    fn written_offsets_point_at_the_next_sibling_and_first_child() {
        //(b): asserting `offset != 0` proves a number was written, not that
        // it names the right record. Compare against item positions recovered
        // independently from the record-type values.
        let mut dir = DicomDirectory::new("MYFS");
        dir.add_file(&instance("P1", "1.2.3", "1.2.3.4", CT, "1.2.3.4.5"), "A")
            .unwrap();
        dir.add_file(&instance("P1", "1.2.3", "1.2.3.4", CT, "1.2.3.4.6"), "B")
            .unwrap();
        let bytes = dir.to_bytes().unwrap();

        let studies = record_item_positions(&bytes, "STUDY");
        let images = record_item_positions(&bytes, "IMAGE");
        assert_eq!(
            (studies.len(), images.len()),
            (1, 2),
            "one study, two images"
        );

        let reopened = DicomDirectory::from_bytes(&bytes).unwrap();
        assert_eq!(
            reopened.records()[0]
                .dataset
                .get::<u32>(tags::OFFSET_LOWER)
                .unwrap(),
            studies[0],
            "the PATIENT points at its own STUDY record"
        );
        assert_eq!(
            reopened.records()[3]
                .dataset
                .get::<u32>(tags::OFFSET_NEXT)
                .unwrap(),
            images[1],
            "the first IMAGE links the second IMAGE record"
        );
        let second_image = reopened.records()[4]
            .dataset
            .get::<u32>(tags::OFFSET_NEXT)
            .ok();
        assert!(
            second_image.is_none() || second_image == Some(0),
            "the last image ends the chain"
        );
    }

    #[test]
    fn lookups_find_records_by_key() {
        let mut dir = DicomDirectory::new("MYFS");
        dir.add_file(&instance("P1", "1.2.3", "1.2.3.4", CT, "1.2.3.4.5"), "A")
            .unwrap();
        assert_eq!(dir.find_patient("P1"), Some(0));
        assert_eq!(dir.find_patient("P9"), None);
        assert_eq!(dir.find_study("1.2.3"), Some(1));
        assert_eq!(dir.find_series("1.2.3.4"), Some(2));
    }

    #[test]
    fn walk_visits_depth_first_with_depths() {
        let mut dir = DicomDirectory::new("MYFS");
        dir.add_file(&instance("P1", "1.2.3", "1.2.3.4", CT, "1.2.3.4.5"), "A")
            .unwrap();
        dir.add_file(&instance("P1", "1.2.3", "1.2.3.4", CT, "1.2.3.4.6"), "B")
            .unwrap();
        let visited = dir.walk();
        assert_eq!(visited.len(), 5);
        assert_eq!(visited[0], (0, 0), "the patient is a root");
        assert_eq!(visited[3], (3, 3), "the image sits three levels down");
        assert_eq!(
            visited[4],
            (4, 3),
            "a record added later hangs under the same series"
        );
        // walk and validate read the adjacency maintained by the mutations
        dir.validate()
            .expect("the maintained adjacency is consistent");
    }

    #[test]
    fn a_missing_identifying_key_is_rejected() {
        let mut dataset = Dataset::new();
        dataset.insert_str(tags::SOP_CLASS_UID, Vr::Ui, CT);
        dataset.insert_str(tags::SOP_INSTANCE_UID, Vr::Ui, "1.2.3");
        dataset.set_transfer_syntax(syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone());
        let file = DicomFile::from_dataset(dataset);

        let mut dir = DicomDirectory::new("MYFS");
        let error = dir.add_file(&file, "X").unwrap_err();
        assert!(
            error.to_string().contains("Study Instance UID"),
            "got {error}"
        );
        assert!(
            dir.records().is_empty(),
            "a failed add leaves no partial records"
        );
    }

    #[test]
    fn file_ids_use_backslashes() {
        assert_eq!(
            path_to_file_id(Path::new("STUDY1/SERIES1/IMG0001")).unwrap(),
            "STUDY1\\SERIES1\\IMG0001"
        );
        assert_eq!(path_to_file_id(Path::new("IMG0001")).unwrap(), "IMG0001");
    }

    #[test]
    fn nonconformant_file_ids_are_rejected() {
        // PS3.10 : lowercase letters, the dot of a file name and a
        // component longer than 8 characters are all invalid File IDs.
        for bad in ["img.dcm", "Img0001", "TOOLONGCOMPONENT", "A/B/c"] {
            let error = path_to_file_id(Path::new(bad)).unwrap_err();
            assert!(error.to_string().contains("File ID"), "{bad}: got {error}");
        }
        //: at most 8 components.
        let deep = (0..9).map(|_| "A").collect::<Vec<_>>().join("/");
        assert!(path_to_file_id(Path::new(&deep)).is_err());
        assert!(path_to_file_id(Path::new("../A")).is_err());
    }

    #[test]
    fn record_types_round_trip_including_unknown_ones() {
        for kind in [
            RecordType::Patient,
            RecordType::Study,
            RecordType::Series,
            RecordType::Image,
            RecordType::SrDocument,
            RecordType::KeyObject,
            RecordType::Presentation,
        ] {
            assert_eq!(RecordType::parse(kind.as_str()), kind);
        }
        let unknown = RecordType::parse("PRIVATE");
        assert_eq!(
            unknown.as_str(),
            "PRIVATE",
            "unknown types are kept verbatim"
        );
    }

    #[test]
    fn a_record_renders_as_its_dataset_dump() {
        let mut dataset = Dataset::new();
        dataset.insert_str(tags::PATIENT_ID, Vr::Lo, "PAT-1");
        let record = DirectoryRecord {
            dataset,
            parent: None,
        };
        let text = record.to_string();
        assert!(
            text.contains("PAT-1"),
            "Display renders the record dataset: {text}"
        );
    }

    #[test]
    fn an_empty_directory_validates() {
        let dir = DicomDirectory::new("MYFS");
        dir.validate().unwrap();
    }

    #[test]
    fn a_built_directory_validates() {
        let mut dir = DicomDirectory::new("MYFS");
        dir.add_file(&instance("P1", "1.2.3", "1.2.3.4", CT, "1.2.3.4.5"), "A")
            .unwrap();
        dir.validate().unwrap();
    }

    #[test]
    fn a_parent_cycle_is_reported_and_walk_terminates() {
        let mut dir = DicomDirectory::new("MYFS");
        dir.add_file(&instance("P1", "1.2.3", "1.2.3.4", CT, "1.2.3.4.5"), "A")
            .unwrap();
        // records 2 (series) and 3 (image) link to each other, forming a cycle.
        // The adjacency is a maintained cache, so a direct record edit must
        // refresh it the way a mutation would.
        dir.records[2].parent = Some(3);
        dir.records[3].parent = Some(2);
        dir.children_by_parent = build_children_map(&dir.records);
        let error = dir.validate().unwrap_err();
        assert!(
            format!("{error:?}").contains("not reachable"),
            "a cycle leaves records unreachable: {error:?}"
        );
        assert!(
            dir.walk().len() <= dir.records.len(),
            "walk must not recurse forever"
        );
    }

    #[test]
    fn an_out_of_range_parent_is_reported() {
        let mut dir = DicomDirectory::new("MYFS");
        dir.add_file(&instance("P1", "1.2.3", "1.2.3.4", CT, "1.2.3.4.5"), "A")
            .unwrap();
        dir.records[1].parent = Some(99);
        let error = dir.validate().unwrap_err();
        assert!(
            format!("{error:?}").contains("invalid parent"),
            "got {error:?}"
        );
    }

    #[test]
    fn an_empty_directory_saves_required_zero_root_offsets_and_consistency_flag() {
        let mut dir = DicomDirectory::new("MYFS");
        let bytes = dir.to_bytes().unwrap();
        let reopened = DicomDirectory::from_bytes(&bytes).unwrap();
        assert!(reopened.records().is_empty());
        assert!(reopened.roots().is_empty());
        let ds = &reopened.file().dataset;
        assert_eq!(ds.get::<u16>(tags::FILE_SET_CONSISTENCY_FLAG).unwrap(), 0);
        assert_eq!(ds.get::<u32>(tags::OFFSET_FIRST_ROOT).unwrap(), 0);
        assert_eq!(ds.get::<u32>(tags::OFFSET_LAST_ROOT).unwrap(), 0);
    }

    #[test]
    fn a_corrupt_lower_offset_is_tolerated() {
        // a dirty DICOMDIR names an offset that does not exist (tolerance)
        let mut dir = DicomDirectory::new("MYFS");
        dir.add_file(&instance("P1", "1.2.3", "1.2.3.4", CT, "1.2.3.4.5"), "A")
            .unwrap();
        let mut bytes = dir.to_bytes().unwrap();

        // patch the first record's lower offset to an impossible value
        let mut file = DicomFile::from_bytes(&bytes, &ReadOptions::default()).unwrap();
        {
            let mut items: Vec<Dataset> = file
                .dataset
                .try_get_sequence(tags::DIR_RECORD_SEQUENCE)
                .map(|s| s.items().to_vec())
                .unwrap();
            items[0].insert_value(tags::OFFSET_LOWER, 999_999u32);
            *file
                .dataset
                .insert_sequence(tags::DIR_RECORD_SEQUENCE)
                .items_mut() = items;
        }
        bytes = file.to_bytes(&WriteOptions::default()).unwrap();

        let reopened = DicomDirectory::from_bytes(&bytes).unwrap();
        assert_eq!(reopened.records().len(), 4, "records still load");
        assert!(
            reopened.roots().contains(&0),
            "the patient becomes a root instead of failing"
        );
    }

    #[test]
    fn malformed_bytes_are_a_typed_error() {
        assert!(DicomDirectory::from_bytes(&[0u8; 4]).is_err());
    }

    #[test]
    fn entries_expose_the_referenced_ids_and_sop_uids() {
        let mut dir = DicomDirectory::new("FS");
        let file = instance("P1", "1.2.3", "1.2.4", CT, "1.2.5");
        let entry = dir
            .add_file_entry(&file, "SUB\\IMG001")
            .expect("entry added");
        let leaf = &dir.records()[entry.instance];
        assert_eq!(
            leaf.referenced_file_id(),
            Some(PathBuf::from("SUB").join("IMG001"))
        );
        assert_eq!(leaf.sop_class_uid().as_deref(), Some(CT));
        assert_eq!(leaf.sop_instance_uid().as_deref(), Some("1.2.5"));
        assert_eq!(
            leaf.transfer_syntax_uid().as_deref(),
            Some("1.2.840.10008.1.2.1")
        );
    }

    #[test]
    fn a_file_id_is_split_the_same_on_every_host() {
        // PS3.10 separates the components of (0004,1500) with "\", so both
        // spellings must produce the same File ID on every host; splitting with
        // `Path::components` accepted "\" only where it is a host separator.
        // A duplicated File ID is rejected, so each spelling gets its own
        // directory to prove both normalize to the same record path.
        let first = instance("P1", "1.2.3", "1.2.4", CT, "1.2.5");
        let mut backslash_dir = DicomDirectory::new("FS");
        let backslash = backslash_dir.add_file_entry(&first, "SUB\\IMG001").unwrap();
        let second = instance("P1", "1.2.3", "1.2.4", CT, "1.2.6");
        let mut slash_dir = DicomDirectory::new("FS");
        let slash = slash_dir.add_file_entry(&second, "SUB/IMG001").unwrap();
        assert_eq!(
            backslash_dir.records()[backslash.instance].referenced_file_id(),
            Some(PathBuf::from("SUB").join("IMG001"))
        );
        assert_eq!(
            slash_dir.records()[slash.instance].referenced_file_id(),
            Some(PathBuf::from("SUB").join("IMG001"))
        );
        // A second record may not claim the same File ID.
        let duplicate = instance("P1", "1.2.3", "1.2.4", CT, "1.2.7");
        let error = slash_dir
            .add_file_entry(&duplicate, "SUB\\IMG001")
            .expect_err("duplicate ReferencedFileID is rejected");
        assert!(error.to_string().contains("duplicate"), "{error}");
        let mut dir = DicomDirectory::new("FS");
        // a path that is not relative is still rejected, whichever separator
        // (a fresh SOP instance each time: an already recorded one short-circuits)
        for (suffix, id) in [
            ("1.2.7", "/ABS"),
            ("1.2.8", "SUB/../IMG"),
            ("1.2.9", "SUB\\IMG.TXT"),
        ] {
            let file = instance("P1", "1.2.3", "1.2.4", CT, suffix);
            assert!(
                dir.add_file_entry(&file, id).is_err(),
                "{id} must be rejected"
            );
        }
        // caps a File ID at 8 components
        let deep = instance("P1", "1.2.3", "1.2.4", CT, "1.2.10");
        assert!(
            dir.add_file_entry(&deep, "A/B/C/D/E/F/G/H/I").is_err(),
            "nine components exceed the File ID limit"
        );
    }

    #[test]
    fn add_file_with_icon_attaches_an_icon() {
        let mut dir = DicomDirectory::new("FS");
        let file = image_instance("P1", "1.2.3", "1.2.4", "1.2.5");
        dir.add_file_with_icon(&file, "IMG001", &BasicIconGenerator)
            .expect("icon file added");
        let leaf = dir
            .records()
            .iter()
            .find(|record| record.record_type() == RecordType::Image)
            .expect("image leaf");
        assert!(
            leaf.dataset
                .try_get_sequence(Tag::ICON_IMAGE_SEQUENCE)
                .is_some(),
            "the icon sequence is attached"
        );

        let mut dir = DicomDirectory::new("FS");
        let entry = dir
            .add_file_entry_with_icon(&file, "IMG002", &BasicIconGenerator)
            .expect("icon entry added");
        assert_eq!(
            dir.records()[entry.instance].record_type(),
            RecordType::Image
        );
    }

    #[test]
    fn a_directory_without_records_writes_and_reopens_empty() {
        let mut dir = DicomDirectory::new("EMPTY");
        let bytes = dir.to_bytes().expect("empty directory writes");
        let reopened = DicomDirectory::from_bytes(&bytes).expect("empty directory opens");
        assert!(reopened.records().is_empty());
        assert!(reopened.roots().is_empty());
        assert_eq!(reopened.file_set_id().as_deref(), Some("EMPTY"));
    }

    #[test]
    fn validate_rejects_broken_record_trees() {
        // an out-of-range parent
        let mut dir = DicomDirectory::new("FS");
        dir.records.push(DirectoryRecord {
            dataset: Dataset::new(),
            parent: Some(9),
        });
        let err = dir.validate().unwrap_err().to_string();
        assert!(err.contains("invalid parent"), "{err}");

        // a root with a parent
        let mut dir = DicomDirectory::new("FS");
        dir.records.push(DirectoryRecord {
            dataset: Dataset::new(),
            parent: None,
        });
        dir.records.push(DirectoryRecord {
            dataset: Dataset::new(),
            parent: Some(0),
        });
        dir.roots.push(1);
        let err = dir.validate().unwrap_err().to_string();
        assert!(err.contains("has a parent"), "{err}");

        // a root offset past the record list
        let mut dir = DicomDirectory::new("FS");
        dir.roots.push(4);
        let err = dir.validate().unwrap_err().to_string();
        assert!(err.contains("out of range"), "{err}");

        // a record no root can reach
        let mut dir = DicomDirectory::new("FS");
        dir.records.push(DirectoryRecord {
            dataset: Dataset::new(),
            parent: None,
        });
        let err = dir.validate().unwrap_err().to_string();
        assert!(err.contains("not reachable"), "{err}");
    }

    /// Asserts every non-zero stored offset names an item header in `bytes`.
    fn assert_offsets_name_item_headers(bytes: &[u8], dataset: &Dataset) {
        let mut offsets = Vec::new();
        for item in dataset
            .try_get_sequence(tags::DIR_RECORD_SEQUENCE)
            .expect("a record sequence")
            .items()
        {
            for tag in [tags::OFFSET_NEXT, tags::OFFSET_LOWER] {
                if let Ok(value) = item.get::<u32>(tag) {
                    if value != 0 {
                        offsets.push(value);
                    }
                }
            }
        }
        for tag in [tags::OFFSET_FIRST_ROOT, tags::OFFSET_LAST_ROOT] {
            if let Ok(value) = dataset.get::<u32>(tag) {
                if value != 0 {
                    offsets.push(value);
                }
            }
        }
        assert!(!offsets.is_empty(), "the directory stores offsets");
        for offset in offsets {
            let at = offset as usize;
            assert_eq!(
                &bytes[at..at + 4],
                &[0xFE, 0xFF, 0x00, 0xE0],
                "offset {offset} must point at an item header"
            );
        }
    }

    #[test]
    fn the_directory_identity_is_the_file_meta_not_the_dataset() {
        // PS3.3 F.3: the Basic Directory IOD has no SOP Common module, so a
        // dataset (0008,0018) is not part of a DICOMDIR; its identity is the
        // meta's MediaStorageSOPInstanceUID (0002,0003).
        let mut dir = DicomDirectory::new("FS");
        dir.add_file(&instance("P1", "1.2.3", "1.2.4", CT, "1.2.5"), "A")
            .unwrap();
        let bytes = dir.to_bytes().unwrap();
        let file = DicomFile::from_bytes(&bytes, &ReadOptions::default()).unwrap();
        assert!(
            file.dataset.item(&Tag::SOP_INSTANCE_UID).is_none(),
            "a DICOMDIR dataset carries no SOP Instance UID"
        );
        let identity = file
            .file_meta
            .try_get_str(Tag::MEDIA_STORAGE_SOP_INSTANCE_UID)
            .expect("the media storage identity is present");

        // A re-save keeps the same value, so references to the directory stay valid.
        let mut reopened = DicomDirectory::from_bytes(&bytes).unwrap();
        let again = reopened.to_bytes().unwrap();
        let reparsed = DicomFile::from_bytes(&again, &ReadOptions::default()).unwrap();
        assert_eq!(
            reparsed
                .file_meta
                .try_get_str(Tag::MEDIA_STORAGE_SOP_INSTANCE_UID)
                .as_deref(),
            Some(identity.as_str()),
            "the directory identity is stable across saves"
        );
        assert!(reparsed.dataset.item(&Tag::SOP_INSTANCE_UID).is_none());
    }

    #[test]
    fn a_directory_without_a_media_storage_identity_gets_one_on_load() {
        // A source that omitted (0002,0003) cannot be re-saved as-is, so loading
        // supplies one. It must then stay stable.
        let mut dir = DicomDirectory::new("FS");
        dir.add_file(&instance("P1", "1.2.3", "1.2.4", CT, "1.2.5"), "A")
            .unwrap();
        let mut bytes = dir.to_bytes().unwrap();
        // Splice the element out of the serialized file meta (a structured source
        // without it cannot be produced through DicomFile, which always writes
        // one) and keep the group length consistent.
        let at = bytes
            .windows(4)
            .position(|window| window == [0x02, 0x00, 0x03, 0x00])
            .expect("the meta identity is present");
        let value_len = u16::from_le_bytes([bytes[at + 6], bytes[at + 7]]) as usize;
        let removed = 8 + value_len;
        let group_length = bytes
            .windows(8)
            .position(|window| window == [0x02, 0x00, 0x00, 0x00, b'U', b'L', 0x04, 0x00])
            .expect("the file meta group length is present");
        let old = u32::from_le_bytes([
            bytes[group_length + 8],
            bytes[group_length + 9],
            bytes[group_length + 10],
            bytes[group_length + 11],
        ]);
        bytes[group_length + 8..group_length + 12]
            .copy_from_slice(&(old - removed as u32).to_le_bytes());
        bytes.drain(at..at + removed);

        let mut reopened = DicomDirectory::from_bytes(&bytes).unwrap();
        let first = reopened
            .file()
            .file_meta
            .try_get_str(Tag::MEDIA_STORAGE_SOP_INSTANCE_UID)
            .expect("loading generates a missing identity");
        let again = reopened.to_bytes().unwrap();
        let reparsed = DicomFile::from_bytes(&again, &ReadOptions::default()).unwrap();
        assert_eq!(
            reparsed
                .file_meta
                .try_get_str(Tag::MEDIA_STORAGE_SOP_INSTANCE_UID)
                .as_deref(),
            Some(first.as_str())
        );
    }

    #[test]
    fn a_record_missing_its_type_1_key_is_an_error_not_invented() {
        // PS3.3 F.5.1-F.5.4 Tables F.5-1..F.5-4 Type 1 keys: the directory
        // cannot invent PatientID, StudyDate/Time/ID, Modality, SeriesNumber
        // or InstanceNumber.
        for (tag, name) in [
            (Tag::PATIENT_ID, "PatientID"),
            (Tag::STUDY_DATE, "StudyDate"),
            (Tag::STUDY_TIME, "StudyTime"),
            (Tag::STUDY_ID, "StudyID"),
            (Tag::MODALITY, "Modality"),
            (Tag::SERIES_NUMBER, "SeriesNumber"),
            (Tag::INSTANCE_NUMBER, "InstanceNumber"),
        ] {
            let mut dir = DicomDirectory::new("FS");
            let mut file = instance("P1", "1.2.3", "1.2.4", CT, "1.2.5");
            file.dataset.remove(&tag);
            let error = dir
                .add_file(&file, "A")
                .expect_err(&format!("{name} is Type 1"));
            assert!(
                error.to_string().contains(name),
                "{name} must be named in {error}"
            );
        }

        // An empty value is not a key either.
        let mut dir = DicomDirectory::new("FS");
        let mut file = instance("P1", "1.2.3", "1.2.4", CT, "1.2.5");
        file.dataset.insert_str(Tag::STUDY_ID, Vr::Sh, "");
        let error = dir.add_file(&file, "A").expect_err("empty StudyID");
        assert!(error.to_string().contains("StudyID"), "{error}");
    }

    #[test]
    fn absent_type_two_keys_are_written_zero_length_and_present_ones_copied() {
        // PS3.3 F.5: a Type 2 key shall be present, with zero length when unknown.
        let mut file = instance("P1", "1.2.3", "1.2.4", CT, "1.2.5");
        file.dataset.remove(&Tag::PATIENT_NAME);
        file.dataset.remove(&Tag::STUDY_DESCRIPTION);
        file.dataset.remove(&Tag::ACCESSION_NUMBER);
        let mut dir = DicomDirectory::new("MYFS");
        dir.add_file(&file, "IMG0001").unwrap();
        assert!(
            dir.records()[0]
                .dataset
                .get_element(Tag::PATIENT_NAME)
                .unwrap()
                .is_empty(),
            "PatientName is Type 2 in the PATIENT record"
        );
        assert!(
            dir.records()[1]
                .dataset
                .get_element(Tag::STUDY_DESCRIPTION)
                .unwrap()
                .is_empty(),
            "StudyDescription is Type 2 in the STUDY record"
        );
        assert!(
            dir.records()[1]
                .dataset
                .get_element(Tag::ACCESSION_NUMBER)
                .unwrap()
                .is_empty(),
            "AccessionNumber is Type 2 in the STUDY record"
        );
        // The zero-length Type 2 values survive a DICOMDIR round trip.
        let bytes = dir.to_bytes().unwrap();
        let reopened = DicomDirectory::from_bytes(&bytes).unwrap();
        assert!(reopened.records()[0]
            .dataset
            .get_element(Tag::PATIENT_NAME)
            .unwrap()
            .is_empty());
        assert!(reopened.records()[1]
            .dataset
            .get_element(Tag::STUDY_DESCRIPTION)
            .unwrap()
            .is_empty());
        assert!(reopened.records()[1]
            .dataset
            .get_element(Tag::ACCESSION_NUMBER)
            .unwrap()
            .is_empty());

        let mut file = instance("P1", "1.2.3", "1.2.4", CT, "1.2.5");
        file.dataset
            .insert_str(Tag::PATIENT_NAME, Vr::Pn, "Doe^Jane");
        file.dataset
            .insert_str(Tag::STUDY_DESCRIPTION, Vr::Lo, "Chest");
        file.dataset
            .insert_str(Tag::ACCESSION_NUMBER, Vr::Sh, "ACC1");
        let mut dir = DicomDirectory::new("MYFS");
        dir.add_file(&file, "IMG0001").unwrap();
        assert_eq!(
            dir.records()[0]
                .dataset
                .try_get_str(Tag::PATIENT_NAME)
                .as_deref(),
            Some("Doe^Jane")
        );
        assert_eq!(
            dir.records()[1]
                .dataset
                .try_get_str(Tag::STUDY_DESCRIPTION)
                .as_deref(),
            Some("Chest")
        );
        assert_eq!(
            dir.records()[1]
                .dataset
                .try_get_str(Tag::ACCESSION_NUMBER)
                .as_deref(),
            Some("ACC1")
        );
    }

    #[test]
    fn sr_records_require_and_copy_their_type_one_keys() {
        // PS3.3 F.5.25 Table F.5-25.
        let mut dir = DicomDirectory::new("MYFS");
        dir.add_file(&sr_instance("P1", "1.2.3", "1.2.4", "1.2.5"), "SR0001")
            .unwrap();
        let leaf = dir.records().last().unwrap();
        assert_eq!(leaf.record_type(), RecordType::SrDocument);
        for (tag, name, expected) in [
            (Tag::INSTANCE_NUMBER, "InstanceNumber", "7"),
            (Tag::COMPLETION_FLAG, "CompletionFlag", "COMPLETE"),
            (Tag::VERIFICATION_FLAG, "VerificationFlag", "UNVERIFIED"),
            (Tag::CONTENT_DATE, "ContentDate", "20260101"),
            (Tag::CONTENT_TIME, "ContentTime", "120000"),
        ] {
            assert_eq!(
                leaf.dataset.try_get_str(tag).as_deref(),
                Some(expected),
                "{name} copied into the SR DOCUMENT record"
            );
        }
        let concept = leaf
            .dataset
            .try_get_sequence(Tag::CONCEPT_NAME_CODE_SEQUENCE)
            .expect("ConceptNameCodeSequence copied");
        assert_eq!(
            concept.items()[0].try_get_str(Tag::CODE_VALUE).as_deref(),
            Some("12345")
        );

        for (tag, name) in [
            (Tag::INSTANCE_NUMBER, "InstanceNumber"),
            (Tag::COMPLETION_FLAG, "CompletionFlag"),
            (Tag::VERIFICATION_FLAG, "VerificationFlag"),
            (Tag::CONTENT_DATE, "ContentDate"),
            (Tag::CONTENT_TIME, "ContentTime"),
            (Tag::CONCEPT_NAME_CODE_SEQUENCE, "ConceptNameCodeSequence"),
        ] {
            let mut dir = DicomDirectory::new("MYFS");
            let mut file = sr_instance("P1", "1.2.3", "1.2.4", "1.2.5");
            file.dataset.remove(&tag);
            let error = dir.add_file(&file, "SR0001").expect_err(name);
            assert!(error.to_string().contains(name), "{name}: {error}");
            assert!(
                dir.records().is_empty(),
                "missing {name} must not leave partial records"
            );
        }
    }

    #[test]
    fn verification_comparison_needs_a_common_time_basis() {
        let mut file = sr_instance("P1", "1.2.3", "1.2.4", "1.2.5");
        file.dataset
            .insert_str(Tag::VERIFICATION_FLAG, Vr::Cs, "VERIFIED");
        let observers = file
            .dataset
            .insert_sequence(Tag::VERIFYING_OBSERVER_SEQUENCE);
        for dt in ["20260101120000+0000", "20260101113000.1"] {
            let mut item = Dataset::new();
            item.insert_str(Tag::VERIFICATION_DATE_TIME, Vr::Dt, dt);
            observers.push(item);
        }
        let mut dir = DicomDirectory::new("MYFS");
        // An unknown local offset cannot be assumed to be UTC.
        assert!(dir.add_file(&file, "SR0001").is_err());
        assert!(dir.records().is_empty());
        file.dataset
            .insert_str(Tag::TIMEZONE_OFFSET_FROM_UTC, Vr::Sh, "-0200");
        dir.add_file(&file, "SR0001").unwrap();
        assert_eq!(
            dir.records()
                .last()
                .unwrap()
                .dataset
                .get_str(Tag::VERIFICATION_DATE_TIME)
                .unwrap(),
            "20260101113000.1-0200"
        );
    }

    #[test]
    fn invalid_verification_datetimes_leave_the_directory_empty() {
        for bad in [
            // Equal-endpoint query range.
            "20260101120000-20260101120000",
            // Open-end and open-start query ranges.
            "20260101120000-",
            "-20260101120000",
            // Legacy '&' offset.
            "20260101120000&+0500",
        ] {
            let mut file = sr_instance("P1", "1.2.3", "1.2.4", "1.2.5");
            file.dataset
                .insert_str(Tag::VERIFICATION_FLAG, Vr::Cs, "VERIFIED");
            let mut item = Dataset::new();
            item.insert_str(Tag::VERIFICATION_DATE_TIME, Vr::Dt, bad);
            file.dataset
                .insert_sequence(Tag::VERIFYING_OBSERVER_SEQUENCE)
                .push(item);
            let mut dir = DicomDirectory::new("MYFS");
            let error = dir
                .add_file(&file, "SR0001")
                .expect_err("VerificationDateTime must be a single stored DT");
            assert!(
                error.to_string().contains("VerificationDateTime"),
                "{bad}: {error}"
            );
            assert!(
                dir.records().is_empty(),
                "{bad} must not create directory records"
            );
        }
    }

    #[test]
    fn malformed_source_timezone_is_rejected_for_local_verification_datetimes() {
        for (dt, zone) in [
            // These would concatenate into different valid DTs.
            ("2026", "0101"),
            ("20260101", "1200"),
            // These are not valid UTC offsets.
            ("20260101120000", "0500"),
            // A truncated offset and fraction-like digits are not UTC offsets.
            ("20260101120000", "+050"),
            ("20260101120000", ".1234"),
            ("20260101120000", "&+0500"),
            ("20260101120000", "+1500"),
            ("20260101120000", "-0000"),
        ] {
            let mut file = sr_instance("P1", "1.2.3", "1.2.4", "1.2.5");
            file.dataset
                .insert_str(Tag::VERIFICATION_FLAG, Vr::Cs, "VERIFIED");
            file.dataset
                .insert_str(Tag::TIMEZONE_OFFSET_FROM_UTC, Vr::Sh, zone);
            let mut item = Dataset::new();
            item.insert_str(Tag::VERIFICATION_DATE_TIME, Vr::Dt, dt);
            file.dataset
                .insert_sequence(Tag::VERIFYING_OBSERVER_SEQUENCE)
                .push(item);
            let mut dir = DicomDirectory::new("MYFS");
            let error = dir
                .add_file(&file, "SR0001")
                .expect_err("a malformed source timezone must be rejected");
            assert!(
                error.to_string().contains("TimezoneOffsetFromUTC"),
                "{zone}: {error}"
            );
            assert!(
                dir.records().is_empty(),
                "{zone} must not create directory records"
            );
        }
    }

    #[test]
    fn a_verified_sr_requires_and_copies_verification_datetime() {
        // PS3.3 F.5.25: VerificationDateTime is Type 1C, required when
        // VerificationFlag is VERIFIED.
        let mut file = sr_instance("P1", "1.2.3", "1.2.4", "1.2.5");
        file.dataset
            .insert_str(Tag::VERIFICATION_FLAG, Vr::Cs, "VERIFIED");
        let mut dir = DicomDirectory::new("MYFS");
        let error = dir
            .add_file(&file, "SR0001")
            .expect_err("VERIFIED requires VerificationDateTime");
        assert!(
            error.to_string().contains("VerificationDateTime"),
            "{error}"
        );
        assert!(dir.records().is_empty());

        // A top-level copy alone cannot satisfy the SR Document General Module.
        file.dataset
            .insert_str(Tag::VERIFICATION_DATE_TIME, Vr::Dt, "20260101120000");
        assert!(dir.add_file(&file, "SR0001").is_err());
        file.dataset.remove(Tag::VERIFICATION_DATE_TIME);
        let observers = file
            .dataset
            .insert_sequence(Tag::VERIFYING_OBSERVER_SEQUENCE);
        for dt in [
            "20260101120000+0000",
            "20260101113000.1-0200",
            "20260101140000+0200",
        ] {
            let mut item = Dataset::new();
            item.insert_str(Tag::VERIFICATION_DATE_TIME, Vr::Dt, dt);
            observers.push(item);
        }
        dir.add_file(&file, "SR0001").unwrap();
        let leaf = dir.records().last().unwrap();
        assert_eq!(
            leaf.dataset
                .try_get_str(Tag::VERIFICATION_DATE_TIME)
                .as_deref(),
            Some("20260101113000.1-0200")
        );
    }

    #[test]
    fn sr_content_sequence_keeps_only_has_concept_mod_items() {
        // PS3.3 F.5.25: the record's ContentSequence carries all, and only, the
        // root Content Items joined by HAS CONCEPT MOD.
        let mut file = sr_instance("P1", "1.2.3", "1.2.4", "1.2.5");
        let mut modifier = Dataset::new();
        modifier.insert_str(Tag::RELATIONSHIP_TYPE, Vr::Cs, "HAS CONCEPT MOD");
        modifier.insert_str(Tag::VALUE_TYPE, Vr::Cs, "CODE");
        let mut child = Dataset::new();
        child.insert_str(Tag::RELATIONSHIP_TYPE, Vr::Cs, "CONTAINS");
        child.insert_str(Tag::VALUE_TYPE, Vr::Cs, "TEXT");
        let sequence = file.dataset.insert_sequence(Tag::CONTENT_SEQUENCE);
        sequence.push(modifier);
        sequence.push(child);

        let mut dir = DicomDirectory::new("MYFS");
        dir.add_file(&file, "SR0001").unwrap();
        let leaf = dir.records().last().unwrap();
        let copied = leaf
            .dataset
            .try_get_sequence(Tag::CONTENT_SEQUENCE)
            .expect("ContentSequence copied when the root has modifiers");
        assert_eq!(copied.items().len(), 1);
        assert_eq!(
            copied.items()[0]
                .try_get_str(Tag::RELATIONSHIP_TYPE)
                .as_deref(),
            Some("HAS CONCEPT MOD")
        );

        // Without HAS CONCEPT MOD children the record carries no ContentSequence.
        let file = sr_instance("P1", "1.2.3", "1.2.4", "1.2.5");
        let mut dir = DicomDirectory::new("MYFS");
        dir.add_file(&file, "SR0001").unwrap();
        assert!(dir
            .records()
            .last()
            .unwrap()
            .dataset
            .try_get_sequence(Tag::CONTENT_SEQUENCE)
            .is_none());
    }

    #[test]
    fn sr_concept_name_code_sequence_must_contain_exactly_one_item() {
        let mut file = sr_instance("P1", "1.2.3", "1.2.4", "1.2.5");
        let mut extra = Dataset::new();
        extra.insert_str(Tag::CODE_VALUE, Vr::Sh, "999");
        file.dataset
            .sequence_mut(Tag::CONCEPT_NAME_CODE_SEQUENCE)
            .unwrap()
            .push(extra);
        let mut dir = DicomDirectory::new("MYFS");
        let error = dir
            .add_file(&file, "SR0001")
            .expect_err("the key is a single-item sequence");
        assert!(
            error.to_string().contains("ConceptNameCodeSequence"),
            "{error}"
        );
        assert!(dir.records().is_empty());
    }

    #[test]
    fn key_object_selection_records_use_f5_26_keys() {
        // PS3.3 F.5.26 Table F.5-26: KEY OBJECT DOC requires InstanceNumber,
        // ContentDate, ContentTime and a single-item ConceptNameCodeSequence;
        // CompletionFlag/VerificationFlag/VerificationDateTime are not its
        // keys, and ContentSequence carries only the root HAS CONCEPT MOD items.
        let mut file = sr_instance("P1", "1.2.3", "1.2.4", "1.2.5");
        file.dataset.insert_str(
            Tag::SOP_CLASS_UID,
            Vr::Ui,
            crate::uids::KEY_OBJECT_SELECTION_DOCUMENT_STORAGE,
        );
        file.dataset.remove(&Tag::COMPLETION_FLAG);
        file.dataset.remove(&Tag::VERIFICATION_FLAG);
        let mut modifier = Dataset::new();
        modifier.insert_str(Tag::RELATIONSHIP_TYPE, Vr::Cs, "HAS CONCEPT MOD");
        modifier.insert_str(Tag::VALUE_TYPE, Vr::Cs, "CODE");
        let mut child = Dataset::new();
        child.insert_str(Tag::RELATIONSHIP_TYPE, Vr::Cs, "CONTAINS");
        child.insert_str(Tag::VALUE_TYPE, Vr::Cs, "TEXT");
        {
            let sequence = file.dataset.insert_sequence(Tag::CONTENT_SEQUENCE);
            sequence.push(modifier);
            sequence.push(child);
        }

        let mut dir = DicomDirectory::new("MYFS");
        dir.add_file(&file, "KO0001").unwrap();
        let leaf = dir.records().last().unwrap();
        assert_eq!(leaf.record_type(), RecordType::KeyObject);
        assert_eq!(leaf.record_type().as_str(), "KEY OBJECT DOC");
        assert_eq!(
            leaf.dataset.try_get_str(Tag::INSTANCE_NUMBER).as_deref(),
            Some("7")
        );
        assert_eq!(
            leaf.dataset.try_get_str(Tag::CONTENT_DATE).as_deref(),
            Some("20260101")
        );
        assert_eq!(
            leaf.dataset.try_get_str(Tag::CONTENT_TIME).as_deref(),
            Some("120000")
        );
        assert!(leaf.dataset.item(&Tag::COMPLETION_FLAG).is_none());
        let copied = leaf
            .dataset
            .try_get_sequence(Tag::CONTENT_SEQUENCE)
            .expect("root HAS CONCEPT MOD items copied");
        assert_eq!(copied.items().len(), 1);
        assert_eq!(
            copied.items()[0]
                .try_get_str(Tag::RELATIONSHIP_TYPE)
                .as_deref(),
            Some("HAS CONCEPT MOD")
        );

        for (tag, name) in [
            (Tag::INSTANCE_NUMBER, "InstanceNumber"),
            (Tag::CONTENT_DATE, "ContentDate"),
            (Tag::CONTENT_TIME, "ContentTime"),
            (Tag::CONCEPT_NAME_CODE_SEQUENCE, "ConceptNameCodeSequence"),
        ] {
            let mut dir = DicomDirectory::new("MYFS");
            let mut file = sr_instance("P1", "1.2.3", "1.2.4", "1.2.5");
            file.dataset.insert_str(
                Tag::SOP_CLASS_UID,
                Vr::Ui,
                crate::uids::KEY_OBJECT_SELECTION_DOCUMENT_STORAGE,
            );
            file.dataset.remove(&tag);
            let error = dir.add_file(&file, "KO0001").expect_err(name);
            assert!(error.to_string().contains(name), "{name}: {error}");
            assert!(dir.records().is_empty(), "missing {name} leaves no records");
        }
    }

    #[test]
    fn presentation_records_require_type_one_keys_and_write_type_two_keys() {
        // PS3.3 F.5.23 Table F.5-23, Content Identification Macro Table 10-12.
        let mut dir = DicomDirectory::new("MYFS");
        dir.add_file(
            &presentation_instance("P1", "1.2.3", "1.2.4", "1.2.5"),
            "PR0001",
        )
        .unwrap();
        let leaf = dir.records().last().unwrap();
        assert_eq!(leaf.record_type(), RecordType::Presentation);
        for (tag, expected) in [
            (Tag::PRESENTATION_CREATION_DATE, "20260101"),
            (Tag::PRESENTATION_CREATION_TIME, "120000"),
            (Tag::INSTANCE_NUMBER, "3"),
            (Tag::CONTENT_LABEL, "PRES"),
        ] {
            assert_eq!(
                leaf.dataset.try_get_str(tag).as_deref(),
                Some(expected),
                "Type 1 key copied into the PRESENTATION record"
            );
        }
        assert!(
            leaf.dataset
                .get_element(Tag::CONTENT_DESCRIPTION)
                .unwrap()
                .is_empty(),
            "ContentDescription is Type 2 and must be present zero-length"
        );
        // PS3.6: ContentLabel (0070,0080) is CS, not SH.
        assert_eq!(
            leaf.dataset.get_element(Tag::CONTENT_LABEL).unwrap().vr(),
            Vr::Cs,
            "ContentLabel must be encoded as CS"
        );
        let path = temp_path("presentation-content-label");
        dir.save(&path).unwrap();
        let reopened = DicomDirectory::open(&path).unwrap();
        let record = &reopened.records()[3];
        assert_eq!(
            record.dataset.get_element(Tag::CONTENT_LABEL).unwrap().vr(),
            Vr::Cs,
            "ContentLabel must stay CS after a file write/reopen"
        );
        assert_eq!(
            record.dataset.try_get_str(Tag::CONTENT_LABEL).as_deref(),
            Some("PRES")
        );
        let _ = std::fs::remove_file(path);

        // A present Type 2 value is copied.
        let mut file = presentation_instance("P1", "1.2.3", "1.2.4", "1.2.5");
        file.dataset
            .insert_str(Tag::CONTENT_DESCRIPTION, Vr::Lo, "Softcopy presentation");
        let mut dir = DicomDirectory::new("MYFS");
        dir.add_file(&file, "PR0001").unwrap();
        assert_eq!(
            dir.records()
                .last()
                .unwrap()
                .dataset
                .try_get_str(Tag::CONTENT_DESCRIPTION)
                .as_deref(),
            Some("Softcopy presentation")
        );

        for (tag, name) in [
            (Tag::PRESENTATION_CREATION_DATE, "PresentationCreationDate"),
            (Tag::PRESENTATION_CREATION_TIME, "PresentationCreationTime"),
            (Tag::INSTANCE_NUMBER, "InstanceNumber"),
            (Tag::CONTENT_LABEL, "ContentLabel"),
        ] {
            let mut dir = DicomDirectory::new("MYFS");
            let mut file = presentation_instance("P1", "1.2.3", "1.2.4", "1.2.5");
            file.dataset.remove(&tag);
            let error = dir.add_file(&file, "PR0001").expect_err(name);
            assert!(error.to_string().contains(name), "{name}: {error}");
            assert!(
                dir.records().is_empty(),
                "missing {name} must not leave partial records"
            );
        }
    }

    #[test]
    fn basic_structured_display_uses_presentation_keys_and_roundtrips() {
        let sop_class = crate::uids::BASIC_STRUCTURED_DISPLAY_STORAGE;
        assert_eq!(
            StorageCategory::of_sop_class(sop_class),
            StorageCategory::Presentation
        );
        let file = basic_structured_display_instance("P1", "1.2.3", "1.2.4", "1.2.5");
        let mut dir = DicomDirectory::new("MYFS");
        let entry = dir.add_file_entry(&file, "SD0001").unwrap();
        let leaf = &dir.records()[entry.instance];
        assert_eq!(leaf.record_type(), RecordType::Presentation);
        for (tag, expected) in [
            (Tag::PRESENTATION_CREATION_DATE, "20260101"),
            (Tag::PRESENTATION_CREATION_TIME, "120000"),
            (Tag::INSTANCE_NUMBER, "3"),
            (Tag::CONTENT_LABEL, "PRES"),
        ] {
            assert_eq!(
                leaf.dataset.try_get_str(tag).as_deref(),
                Some(expected),
                "PRESENTATION key copied for Basic Structured Display"
            );
        }

        let bytes = dir.to_bytes().unwrap();
        let mut reopened = DicomDirectory::from_bytes(&bytes).unwrap();
        let reloaded = &reopened.records()[entry.instance];
        assert_eq!(reloaded.record_type(), RecordType::Presentation);
        assert_eq!(
            reloaded.dataset.try_get_str(Tag::CONTENT_LABEL).as_deref(),
            Some("PRES")
        );
        let again = reopened.add_file_entry(&file, "SD0001").unwrap();
        assert_eq!(again.instance, entry.instance);
        assert_eq!(reopened.records().len(), 4);
    }

    #[test]
    fn waveform_presentation_uses_wf_presentation_keys_and_roundtrips() {
        for sop_class in [
            crate::uids::WAVEFORM_PRESENTATION_STATE_STORAGE,
            crate::uids::WAVEFORM_ACQUISITION_PRESENTATION_STATE_STORAGE,
        ] {
            assert_eq!(
                StorageCategory::of_sop_class(sop_class),
                StorageCategory::Presentation
            );
            let file = waveform_presentation_instance("P1", "1.2.3", "1.2.4", "1.2.5", sop_class);
            let mut dir = DicomDirectory::new("MYFS");
            let entry = dir.add_file_entry(&file, "WF0001").unwrap();
            let leaf = &dir.records()[entry.instance];
            assert_eq!(
                leaf.record_type(),
                RecordType::Other("WF PRESENTATION".into())
            );
            assert_eq!(leaf.record_type().as_str(), "WF PRESENTATION");
            for (tag, expected) in [
                (Tag::PRESENTATION_CREATION_DATE, "20260101"),
                (Tag::PRESENTATION_CREATION_TIME, "120000"),
                (Tag::INSTANCE_NUMBER, "3"),
                (Tag::CONTENT_LABEL, "PRES"),
            ] {
                assert_eq!(
                    leaf.dataset.try_get_str(tag).as_deref(),
                    Some(expected),
                    "F.5.49 key copied into the WF PRESENTATION record"
                );
            }
            let refs = leaf
                .dataset
                .try_get_sequence(Tag::REFERENCED_SERIES_SEQUENCE)
                .expect("ReferencedSeriesSequence copied");
            assert_eq!(refs.items().len(), 1);
            assert_eq!(
                refs.items()[0]
                    .try_get_str(Tag::SERIES_INSTANCE_UID)
                    .as_deref(),
                Some("1.2.4")
            );
            assert!(leaf
                .dataset
                .try_get_sequence(Tag::BLENDING_SEQUENCE)
                .is_none());

            let bytes = dir.to_bytes().unwrap();
            let mut reopened = DicomDirectory::from_bytes(&bytes).unwrap();
            let reloaded = &reopened.records()[entry.instance];
            assert_eq!(
                reloaded.record_type(),
                RecordType::Other("WF PRESENTATION".into())
            );
            assert_eq!(
                reloaded.dataset.try_get_str(Tag::CONTENT_LABEL).as_deref(),
                Some("PRES")
            );
            let again = reopened.add_file_entry(&file, "WF0001").unwrap();
            assert_eq!(again.instance, entry.instance);
            assert_eq!(reopened.records().len(), 4);
        }
    }

    #[test]
    fn waveform_presentation_requires_nonempty_referenced_series_before_mutation() {
        #[derive(Clone, Copy, Debug)]
        enum Case {
            Missing,
            EmptySequence,
            WrongVr,
        }

        for sop_class in [
            crate::uids::WAVEFORM_PRESENTATION_STATE_STORAGE,
            crate::uids::WAVEFORM_ACQUISITION_PRESENTATION_STATE_STORAGE,
        ] {
            for case in [Case::Missing, Case::EmptySequence, Case::WrongVr] {
                let mut file = presentation_instance("P1", "1.2.3", "1.2.4", "1.2.5");
                file.dataset
                    .insert_str(Tag::SOP_CLASS_UID, Vr::Ui, sop_class);
                match case {
                    Case::Missing => {}
                    Case::EmptySequence => {
                        file.dataset
                            .insert_sequence(Tag::REFERENCED_SERIES_SEQUENCE);
                    }
                    Case::WrongVr => {
                        file.dataset
                            .insert_str(Tag::REFERENCED_SERIES_SEQUENCE, Vr::Lo, "1.2.3");
                    }
                }
                let mut dir = DicomDirectory::new("MYFS");
                let error = dir
                    .add_file(&file, "WF0001")
                    .expect_err("ReferencedSeriesSequence is required for WF PRESENTATION");
                assert!(
                    error.to_string().contains("ReferencedSeriesSequence"),
                    "{sop_class} ({case:?}): {error}"
                );
                assert!(
                    dir.records().is_empty(),
                    "rejected source creates no records"
                );
            }
        }
    }

    #[test]
    fn legacy_image_records_for_reclassified_classes_remain_idempotent() {
        use crate::uids;
        let cases = [
            (
                uids::BASIC_STRUCTURED_DISPLAY_STORAGE,
                "SD0001",
                basic_structured_display_instance("P1", "1.2.3", "1.2.4", "1.2.5"),
            ),
            (
                uids::WAVEFORM_PRESENTATION_STATE_STORAGE,
                "WF0001",
                waveform_presentation_instance(
                    "P1",
                    "1.2.3",
                    "1.2.4",
                    "1.2.5",
                    uids::WAVEFORM_PRESENTATION_STATE_STORAGE,
                ),
            ),
            (
                uids::WAVEFORM_ACQUISITION_PRESENTATION_STATE_STORAGE,
                "WFA001",
                waveform_presentation_instance(
                    "P1",
                    "1.2.3",
                    "1.2.4",
                    "1.2.5",
                    uids::WAVEFORM_ACQUISITION_PRESENTATION_STATE_STORAGE,
                ),
            ),
        ];
        for (sop_class, file_id, file) in cases {
            // Build the legacy IMAGE leaf the old classification wrote, then
            // round-trip it so the reopened index is built from legacy bytes.
            let legacy_source = instance("P1", "1.2.3", "1.2.4", CT, "1.2.5");
            let mut legacy = DicomDirectory::new("MYFS");
            let entry = legacy.add_file_entry(&legacy_source, file_id).unwrap();
            legacy.records[entry.instance].dataset.insert_str(
                tags::REFERENCED_SOP_CLASS,
                Vr::Ui,
                sop_class,
            );
            assert_eq!(
                legacy.records[entry.instance].record_type(),
                RecordType::Image
            );
            let mut dir = DicomDirectory::from_bytes(&legacy.to_bytes().unwrap()).unwrap();
            let records_before = dir.records().len();
            let legacy_dump = dir.records()[entry.instance].dataset.to_dump_string();

            for path in [file_id, "NEWLEG01"] {
                let again = dir.add_file_entry(&file, path).unwrap();
                assert_eq!(again.instance, entry.instance, "{sop_class} {path}");
                assert_eq!(dir.records().len(), records_before, "{sop_class} {path}");
                assert_eq!(
                    dir.records()[entry.instance].dataset.to_dump_string(),
                    legacy_dump,
                    "{sop_class} {path}: legacy record must stay untouched"
                );
            }

            // A different instance reusing the legacy file ID is still a
            // duplicate, not a fallback match.
            let mut other = file.clone();
            other
                .dataset
                .insert_str(tags::SOP_INSTANCE_UID, Vr::Ui, "1.2.5.9");
            let error = dir
                .add_file_entry(&other, file_id)
                .expect_err("duplicate ReferencedFileID is still rejected");
            assert!(
                error.to_string().contains("duplicate"),
                "{sop_class}: {error}"
            );
            assert_eq!(dir.records().len(), records_before);

            // A legacy IMAGE leaf whose stored Referenced SOP Class UID does
            // not match the source class is not a fallback match.
            let mut legacy_wrong = DicomDirectory::new("MYFS");
            let wrong_entry = legacy_wrong
                .add_file_entry(&legacy_source, file_id)
                .unwrap();
            legacy_wrong.records[wrong_entry.instance]
                .dataset
                .insert_str(tags::REFERENCED_SOP_CLASS, Vr::Ui, CT);
            let mut wrong_class =
                DicomDirectory::from_bytes(&legacy_wrong.to_bytes().unwrap()).unwrap();
            let error = wrong_class
                .add_file_entry(&file, file_id)
                .expect_err("mismatched stored ReferencedSOPClass must not match");
            assert!(
                error.to_string().contains("duplicate"),
                "{sop_class}: {error}"
            );
            assert_eq!(wrong_class.records().len(), records_before);
        }
    }

    #[test]
    fn a_broken_link_chain_still_finds_the_record_items_beneath_an_icon() {
        // A dirty file no longer names every record, so the child links are read
        // from the record-sequence item headers — not from a blind header scan,
        // which also sees the item nested in IconImageSequence (0088,0200) and
        // then points the links at the wrong records.
        use crate::media::icon::BasicIconGenerator;
        let mut dir = DicomDirectory::new("FS");
        dir.add_file_with_icon(
            &image_instance("P1", "1.2.3", "1.2.4", "1.2.5"),
            "IMG001",
            &BasicIconGenerator,
        )
        .unwrap();
        let mut bytes = dir.to_bytes().unwrap();

        let mut file = DicomFile::from_bytes(&bytes, &ReadOptions::default()).unwrap();
        {
            let mut items: Vec<Dataset> = file
                .dataset
                .try_get_sequence(tags::DIR_RECORD_SEQUENCE)
                .expect("a record sequence")
                .items()
                .to_vec();
            items[0].insert_value(tags::OFFSET_NEXT, 123_456u32);
            *file
                .dataset
                .insert_sequence(tags::DIR_RECORD_SEQUENCE)
                .items_mut() = items;
            file.dataset.insert_value(tags::OFFSET_FIRST_ROOT, 7u32);
            file.dataset.insert_value(tags::OFFSET_LAST_ROOT, 7u32);
        }
        bytes = file.to_bytes(&WriteOptions::default()).unwrap();

        let reopened = DicomDirectory::from_bytes(&bytes).unwrap();
        assert_eq!(reopened.records().len(), 4, "records still load");
        assert_eq!(reopened.roots(), [0], "the patient is the root");
        assert_eq!(
            reopened
                .records()
                .iter()
                .map(|r| r.parent)
                .collect::<Vec<_>>(),
            [None, Some(0), Some(1), Some(2)],
            "the child links still name the records, not the nested icon item"
        );
    }

    #[test]
    fn offsets_stay_correct_when_a_record_inherits_the_directory_charset() {
        // PS3.3 F.5.1: record items inherit the directory dataset's charset. A
        // record without its own (0008,0005) used to be measured as ASCII, so
        // every offset after non-ASCII text was wrong.
        let mut source = instance("P1", "1.2.3", "1.2.4", CT, "1.2.5");
        source
            .dataset
            .insert_str(Tag::SPECIFIC_CHARACTER_SET, Vr::Cs, "ISO_IR 100");
        source
            .dataset
            .insert_str(tags::PATIENT_NAME, Vr::Pn, "Müller^Jörg");
        let mut dir = DicomDirectory::new("FS");
        dir.add_file(&source, "A").unwrap();
        dir.file
            .dataset
            .insert_str(Tag::SPECIFIC_CHARACTER_SET, Vr::Cs, "ISO_IR 100");
        // Simulate a foreign directory whose records rely on the inherited charset.
        for record in &mut dir.records {
            record.dataset.remove(&Tag::SPECIFIC_CHARACTER_SET);
        }

        let bytes = dir.to_bytes().unwrap();
        let file = DicomFile::from_bytes(&bytes, &ReadOptions::default()).unwrap();
        assert_offsets_name_item_headers(&bytes, &file.dataset);

        let reopened = DicomDirectory::from_bytes(&bytes).unwrap();
        assert_eq!(
            reopened.records()[0]
                .dataset
                .try_get_str(tags::PATIENT_NAME)
                .as_deref(),
            Some("Müller^Jörg"),
            "the inherited charset still decodes the name"
        );
        assert_eq!(reopened.roots(), [0], "the tree still stitches");
    }

    #[test]
    fn record_elements_with_sv_and_uv_long_length_headers_keep_offsets_valid() {
        // PS3.5 Table 7.1-1: SV/UV use the reserved + 4-byte length form, like
        // OV/UN and the other long VRs. Missing them from the layout scan made
        // a directory with such a record fail to re-save with a layout error.
        for vr in [Vr::Sv, Vr::Uv, Vr::Ov, Vr::Un] {
            let mut dir = DicomDirectory::new("MYFS");
            dir.add_file(&instance("P1", "1.2.3", "1.2.4", CT, "1.2.5"), "IMG0001")
                .unwrap();
            dir.to_bytes().unwrap();
            let mut ds = dir.file().dataset.clone();
            let mut items = ds
                .try_get_sequence(tags::DIR_RECORD_SEQUENCE)
                .unwrap()
                .items()
                .to_vec();
            items[0].insert_or_update(crate::model::item::DicomItem::Element(
                crate::model::element::DicomElement::new_bytes(
                    Tag::new(0x0008, 0x0428),
                    vr,
                    std::sync::Arc::new(crate::model::buffer::MemoryBuffer::from(vec![1u8; 8])),
                ),
            ));
            ds.remove(&tags::DIR_RECORD_SEQUENCE);
            {
                let seq = ds.insert_sequence(tags::DIR_RECORD_SEQUENCE);
                for item in items {
                    seq.push(item);
                }
            }
            let mut file = DicomFile::from_dataset(ds);
            file.file_meta = dir.file().file_meta.clone();
            file.format = FileFormat::Dicom3;
            let bytes = file.to_bytes(&WriteOptions::default()).unwrap();
            let mut reopened = DicomDirectory::from_bytes(&bytes).unwrap();
            assert_eq!(reopened.records().len(), 4, "{vr:?}");
            reopened
                .to_bytes()
                .unwrap_or_else(|e| panic!("{vr:?}: {e}"));
        }
    }
}
