//! Structured Report document (SR-01/02).
//!
//! A `StructuredReport` wraps a `DicomFile` whose dataset holds the SR content
//! tree. `open` reads a file, `save` writes it with explicit-length sequences,
//! matching fo-dicom's behaviour.

use crate::error::Error;
use crate::io::file::DicomFile;
use crate::io::writer::WriteOptions;
use crate::model::dataset::Dataset;
use crate::model::tag::Tag;
use crate::model::vr::Vr;
use crate::sr::code_item::CodeItem;
use crate::sr::content_item::{
    children_of, concept_name_of, has_value_of, pixel_origin_interpretation_of, relationship_of,
    scoord3d_value_of, scoord_value_of, tags, tcoord_value_of, value_type_of,
    waveform_references_of, ContentItem, MeasuredValue, ReferencedSop, SpatialCoordinates,
    SpatialCoordinates3D, TableValue, TemporalCoordinates, ValueType,
};
use std::path::Path;

/// Basic Text SR Storage, the SOP class a `StructuredReport` document is.
pub const BASIC_TEXT_SR_STORAGE: &str = crate::uids::BASIC_TEXT_SR_STORAGE;

/// A structured report document.
#[derive(Debug, Clone)]
pub struct StructuredReport {
    file: DicomFile,
}

impl StructuredReport {
    /// Wraps an already-built `DicomFile`.
    pub fn from_file(file: DicomFile) -> Self {
        StructuredReport { file }
    }

    /// Wraps a dataset in a minimal SR file.
    ///
    /// The document's own identity is filled in when the dataset does not carry
    /// it: a Basic Text SR instance must name its SOP class, the file meta
    /// group is built from it (review #8), and the document ValueType is
    /// CONTAINER (Type 1 in the SR Document Content Module).
    pub fn from_dataset(mut dataset: Dataset) -> Self {
        if !dataset.contains(&Tag::SOP_CLASS_UID) {
            dataset.insert_str(Tag::SOP_CLASS_UID, Vr::Ui, BASIC_TEXT_SR_STORAGE);
        }
        if !dataset.contains(&Tag::SOP_INSTANCE_UID) {
            dataset.insert_str(
                Tag::SOP_INSTANCE_UID,
                Vr::Ui,
                crate::model::uid::Uid::generate_value(),
            );
        }
        if !dataset.contains(&Tag::VALUE_TYPE) {
            dataset.insert_str(Tag::VALUE_TYPE, Vr::Cs, "CONTAINER");
        }
        StructuredReport {
            file: DicomFile::from_dataset(dataset),
        }
    }

    /// Opens an SR from a file.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, Error> {
        Ok(StructuredReport {
            file: DicomFile::open(path)?,
        })
    }

    /// Opens an SR from any seekable reader (fo-dicom's `Stream` overload).
    pub fn open_reader<R: std::io::Read + std::io::Seek>(reader: &mut R) -> Result<Self, Error> {
        Ok(StructuredReport {
            file: DicomFile::from_reader(reader, &crate::io::file::ReadOptions::default())?,
        })
    }

    /// Reads an SR from bytes.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, Error> {
        Ok(StructuredReport {
            file: DicomFile::from_bytes(bytes, &crate::io::file::ReadOptions::default())?,
        })
    }

    /// The underlying file.
    pub fn file(&self) -> &DicomFile {
        &self.file
    }

    /// The document dataset.
    pub fn dataset(&self) -> &Dataset {
        &self.file.dataset
    }

    /// The content items of the root container: the top-level (0040,A730)
    /// ContentSequence.
    ///
    /// The document dataset itself *is* the root content item (PS3.3 C.17.2:
    /// ValueType, ConceptNameCodeSequence and ContinuityOfContent live at the
    /// top level), so every item here is a child and carries a
    /// RelationshipType.
    pub fn content_items(&self) -> Vec<ContentItem> {
        self.file
            .dataset
            .try_get_sequence(tags::CONTENT_SEQUENCE)
            .map(|sequence| {
                sequence
                    .items()
                    .iter()
                    .map(|item| ContentItem::from_dataset(item.clone()))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Replaces the content items of the root container.
    pub fn set_content_items(&mut self, items: Vec<ContentItem>) -> &mut Self {
        let sequence = self.file.dataset.insert_sequence(tags::CONTENT_SEQUENCE);
        sequence.items_mut().clear();
        for item in items {
            sequence.push(item.into_dataset());
        }
        self
    }

    /// Writes `root` as the document's root container: its ValueType, concept
    /// name and ContinuityOfContent become top-level attributes and its children
    /// become the ContentSequence (PS3.3 C.17.2).
    pub fn set_root(&mut self, root: ContentItem) -> &mut Self {
        // The root item is consumed here, so its attributes move into the
        // document instead of being cloned one by one.
        let mut root = root.into_dataset();
        for tag in [
            Tag::VALUE_TYPE,
            tags::CONCEPT_NAME,
            tags::CONTINUITY_OF_CONTENT,
        ] {
            self.file.dataset.remove(&tag);
            if let Some(item) = root.remove(&tag) {
                self.file.dataset.insert_or_update(item);
            }
        }
        // The document dataset *is* the root content item, so it carries no
        // RelationshipType and exactly one value macro. A previous root's value
        // attributes must not survive the hoist (PS3.3 C.17.2): leaving them made
        // validate() fail or the document carry two kinds of value at once.
        for tag in [
            Tag::RELATIONSHIP_TYPE,
            Tag::DATE_TIME,
            Tag::DATE,
            Tag::TIME,
            Tag::PERSON_NAME,
            Tag::UID,
            Tag::TEXT_VALUE,
            Tag::NUMERIC_VALUE,
            Tag::MEASURED_VALUE_SEQUENCE,
            // Sequence-valued macros leak the same way a scalar one does: a
            // document re-rooted from a SCOORD would keep GraphicData next to its
            // new CONTAINER value type.
            tags::CONCEPT_CODE_SEQUENCE,
            tags::REFERENCED_SOP_SEQUENCE,
            tags::GRAPHIC_TYPE,
            tags::GRAPHIC_DATA,
            tags::REFERENCED_FRAME_OF_REFERENCE_UID,
            tags::TEMPORAL_RANGE_TYPE,
            tags::REFERENCED_SAMPLE_POSITIONS,
            tags::REFERENCED_TIME_OFFSETS,
            tags::REFERENCED_DATE_TIME,
            tags::NUMERIC_VALUE_QUALIFIER_CODE_SEQUENCE,
            tags::PIXEL_ORIGIN_INTERPRETATION,
            tags::TABULATED_VALUES_SEQUENCE,
        ] {
            self.file.dataset.remove(&tag);
        }
        let children: Vec<ContentItem> = root
            .remove(&tags::CONTENT_SEQUENCE)
            .and_then(|item| match item {
                crate::model::item::DicomItem::Sequence(mut sequence) => {
                    Some(std::mem::take(sequence.items_mut()))
                }
                _ => None,
            })
            .unwrap_or_default()
            .into_iter()
            .map(ContentItem::from_dataset)
            .collect();
        self.set_content_items(children)
    }

    /// The document's own value type, which is CONTAINER for an SR.
    pub fn root_value_type(&self) -> Option<ValueType> {
        self.file
            .dataset
            .try_get_str(Tag::VALUE_TYPE)
            .and_then(|text| ValueType::parse(&text))
    }

    /// The root container's concept name.
    pub fn root_concept_name(&self) -> Option<CodeItem> {
        let sequence = self.file.dataset.try_get_sequence(tags::CONCEPT_NAME)?;
        sequence
            .items()
            .first()
            .and_then(|item| CodeItem::read_from(item).ok())
    }

    /// Validates the document against the SR IOD (; PS3.3 C.17.2, C.18.1).
    ///
    /// The document dataset is the root content item, so it must carry the Type 1
    /// attributes of the SR Document Content module — ValueType CONTAINER, a
    /// concept name and ContinuityOfContent — plus the SR Document General
    /// module's SOP identity and CompletionFlag. Every top-level ContentSequence
    /// item is then validated as a child: a known ValueType, a concept name, a
    /// RelationshipType, the value its ValueType requires, and the same rules for
    /// its own children.
    pub fn validate(&self) -> Result<(), Error> {
        let dataset = &self.file.dataset;
        for tag in [Tag::SOP_CLASS_UID, Tag::SOP_INSTANCE_UID] {
            required_text(dataset, tag, Vr::Ui)?;
        }
        match dataset.try_get_str(Tag::VALUE_TYPE).as_deref() {
            Some("CONTAINER") => {}
            Some(other) => {
                return Err(invalid(format!(
                    "the SR document ValueType is `{other}`, not CONTAINER"
                )))
            }
            None => return Err(invalid("the SR document lacks a ValueType".into())),
        }
        if self.root_concept_name().is_none() {
            return Err(invalid(
                "the SR document lacks a ConceptNameCodeSequence".into(),
            ));
        }
        match dataset.try_get_str(tags::CONTINUITY_OF_CONTENT).as_deref() {
            Some("SEPARATE") | Some("CONTINUOUS") => {}
            Some(other) => {
                return Err(invalid(format!(
                    "ContinuityOfContent `{other}` is neither SEPARATE nor CONTINUOUS"
                )))
            }
            None => {
                return Err(invalid(
                    "the SR document lacks a ContinuityOfContent".into(),
                ))
            }
        }
        match dataset.try_get_str(tags::COMPLETION_FLAG).as_deref() {
            Some("PARTIAL") | Some("COMPLETE") => {}
            Some(other) => {
                return Err(invalid(format!(
                    "CompletionFlag `{other}` is neither PARTIAL nor COMPLETE"
                )))
            }
            None => return Err(invalid("the SR lacks a CompletionFlag".into())),
        }
        let flag = dataset
            .try_get_str(tags::VERIFICATION_FLAG)
            .ok_or_else(|| invalid("the SR lacks a VerificationFlag".into()))?;
        if flag != "VERIFIED" && flag != "UNVERIFIED" {
            return Err(invalid(format!("invalid VerificationFlag `{flag}`")));
        }
        for (tag, vr) in [
            (Tag::CONTENT_DATE, Vr::Da),
            (Tag::CONTENT_TIME, Vr::Tm),
            (Tag::INSTANCE_NUMBER, Vr::Is),
        ] {
            required_text(dataset, tag, vr)?;
        }
        if flag == "VERIFIED" {
            if self.completion_flag().as_deref() != Some("COMPLETE") {
                return Err(invalid("VERIFIED requires COMPLETE".into()));
            }
            let observers = required_sequence(dataset, Tag::VERIFYING_OBSERVER_SEQUENCE, 1, None)?;
            for observer in observers.items() {
                for (tag, vr) in [
                    (Tag::VERIFYING_OBSERVER_NAME, Vr::Pn),
                    (Tag::VERIFYING_ORGANIZATION, Vr::Lo),
                    (Tag::VERIFICATION_DATE_TIME, Vr::Dt),
                ] {
                    required_text(observer, tag, vr)?;
                }
                let identification = required_sequence(
                    observer,
                    Tag::VERIFYING_OBSERVER_IDENTIFICATION_CODE_SEQUENCE,
                    0,
                    Some(1),
                )?;
                for code in identification.items() {
                    CodeItem::validate_dataset(code)?;
                }
            }
        }
        for tag in [
            tags::VALUE_TYPE,
            tags::COMPLETION_FLAG,
            tags::VERIFICATION_FLAG,
            tags::CONTINUITY_OF_CONTENT,
        ] {
            required_text(dataset, tag, Vr::Cs)?;
        }
        validate_code_sequence(dataset, tags::CONCEPT_NAME)?;
        for code in
            required_sequence(dataset, Tag::PERFORMED_PROCEDURE_CODE_SEQUENCE, 0, None)?.items()
        {
            CodeItem::validate_dataset(code)?;
        }
        if dataset.contains(&tags::CONTENT_SEQUENCE) {
            required_sequence(dataset, tags::CONTENT_SEQUENCE, 0, None)?;
        }
        for (tag, vr) in [
            (Tag::STUDY_INSTANCE_UID, Vr::Ui),
            (Tag::SERIES_INSTANCE_UID, Vr::Ui),
            (Tag::MODALITY, Vr::Cs),
        ] {
            required_text(dataset, tag, vr)?;
        }
        // SeriesNumber (0020,0011) is Type 1 in Table C.17-1: required and non-empty.
        required_text(dataset, Tag::SERIES_NUMBER, Vr::Is)?;
        if dataset.try_get_str(Tag::MODALITY).as_deref() != Some("SR") {
            return Err(invalid("SR Modality must be SR".into()));
        }
        for (tag, vr) in [
            (Tag::PATIENT_NAME, Vr::Pn),
            (Tag::PATIENT_ID, Vr::Lo),
            (Tag::PATIENT_BIRTH_DATE, Vr::Da),
            (Tag::PATIENT_SEX, Vr::Cs),
            (Tag::STUDY_DATE, Vr::Da),
            (Tag::STUDY_TIME, Vr::Tm),
            (Tag::REFERRING_PHYSICIAN_NAME, Vr::Pn),
            (Tag::STUDY_ID, Vr::Sh),
            (Tag::ACCESSION_NUMBER, Vr::Sh),
            (Tag::MANUFACTURER, Vr::Lo),
        ] {
            let element = dataset.get_element(&tag)?;
            if element.vr() != vr {
                return Err(invalid(format!("incorrect VR for Type 2 {tag}")));
            }
            let value = dataset.get_str(&tag)?;
            if matches!(vr, Vr::Da | Vr::Tm | Vr::Dt) && !value.is_empty() {
                crate::validation::validate_stored_temporal(vr, &value).map_err(invalid)?;
            }
            let decoded = crate::model::element::DicomElement::new_str(tag, vr, value);
            crate::validation::validate_element(&decoded)?;
        }
        if dataset
            .try_get_str(Tag::PATIENT_SEX)
            .is_some_and(|sex| !matches!(sex.as_str(), "" | "M" | "F" | "O"))
        {
            return Err(invalid("invalid PatientSex".into()));
        }
        required_sequence(
            dataset,
            Tag::REFERENCED_PERFORMED_PROCEDURE_STEP_SEQUENCE,
            0,
            None,
        )?;
        for (index, item) in children_of(dataset).iter().enumerate() {
            validate_item(item, dataset, &[1, index as u32 + 1], 1)?;
        }
        Ok(())
    }

    /// Sets `(0040,A491)` CompletionFlag: `PARTIAL` or `COMPLETE`.
    pub fn set_completion_flag(&mut self, value: impl Into<String>) -> &mut Self {
        self.file
            .dataset
            .insert_str(tags::COMPLETION_FLAG, Vr::Cs, value);
        self
    }

    /// The CompletionFlag, when present.
    pub fn completion_flag(&self) -> Option<String> {
        self.file.dataset.try_get_str(tags::COMPLETION_FLAG)
    }

    /// Sets `(0040,A493)` VerificationFlag: `VERIFIED` or `UNVERIFIED`.
    pub fn set_verification_flag(&mut self, value: impl Into<String>) -> &mut Self {
        self.file
            .dataset
            .insert_str(tags::VERIFICATION_FLAG, Vr::Cs, value);
        self
    }

    /// The VerificationFlag, when present.
    pub fn verification_flag(&self) -> Option<String> {
        self.file.dataset.try_get_str(tags::VERIFICATION_FLAG)
    }

    /// The write options matching fo-dicom's SR behaviour.
    fn write_options() -> WriteOptions {
        WriteOptions {
            explicit_length_sequences: true,
            explicit_length_sequence_items: true,
            keep_group_lengths: false,
            ..Default::default()
        }
    }

    /// Saves with explicit-length sequences/items (fo-dicom behaviour).
    pub fn save(&self, path: impl AsRef<Path>) -> Result<(), Error> {
        let bytes = self.file.to_bytes(&Self::write_options())?;
        std::fs::write(path, bytes).map_err(|e| {
            Error::File(crate::error::FileError::Io {
                kind: e.kind(),
                message: format!("write: {e}"),
            })
        })
    }

    /// Writes the SR to any writer (fo-dicom's `Stream` overload), using the
    /// same explicit-length options as [`Self::save`].
    pub fn write_to<W: std::io::Write>(&self, writer: &mut W) -> Result<(), Error> {
        self.file.write(writer, &Self::write_options())
    }
}

/// A validation failure of the SR document or one of its content items.
fn invalid(message: String) -> Error {
    Error::Data(crate::error::DataError::Other { message })
}

fn required_text(dataset: &Dataset, tag: Tag, vr: Vr) -> Result<String, Error> {
    let value = dataset
        .try_get_str(&tag)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| invalid(format!("missing or empty Type 1 {tag}")))?;
    if dataset.get_element(&tag)?.vr() != vr || (vr.is_multi_value() && value.contains('\\')) {
        return Err(invalid(format!("incorrect VR or multiplicity for {tag}")));
    }
    if matches!(vr, Vr::Da | Vr::Tm | Vr::Dt) {
        crate::validation::validate_stored_temporal(vr, &value).map_err(invalid)?;
    } else {
        crate::validation::validate_single(vr, &value).map_err(invalid)?;
    }
    Ok(value)
}

fn required_numeric(dataset: &Dataset, tag: Tag, vr: Vr) -> Result<(), Error> {
    let element = dataset.get_element(&tag)?;
    if element.vr() != vr {
        return Err(invalid(format!("incorrect numeric VR for {tag}")));
    }
    if let crate::model::element::ElementValue::Bytes(buffer) = element.value() {
        if !buffer.size().is_multiple_of(vr.unit_size() as u64) {
            return Err(invalid(format!("truncated numeric value for {tag}")));
        }
    }
    Ok(())
}

fn required_sequence(
    dataset: &Dataset,
    tag: Tag,
    min: usize,
    max: Option<usize>,
) -> Result<&crate::model::item::DicomSequence, Error> {
    let sequence = dataset
        .try_get_sequence(&tag)
        .ok_or_else(|| invalid(format!("missing sequence {tag}")))?;
    if sequence.items().len() < min || max.is_some_and(|max| sequence.items().len() > max) {
        return Err(invalid(format!("incorrect item count for {tag}")));
    }
    Ok(sequence)
}

fn validate_code_sequence(dataset: &Dataset, tag: Tag) -> Result<(), Error> {
    let sequence = required_sequence(dataset, tag, 1, Some(1))?;
    CodeItem::validate_dataset(&sequence.items()[0])
}

/// ConceptNameCodeSequence is Type 1C (Table C.17-5): required for these value
/// types; a CONTAINER without a heading, and the reference value types whose
/// concept name only conveys a purpose of reference, may omit it.
fn concept_name_required(value_type: ValueType) -> bool {
    matches!(
        value_type,
        ValueType::Text
            | ValueType::Num
            | ValueType::Code
            | ValueType::DateTime
            | ValueType::Date
            | ValueType::Time
            | ValueType::UidRef
            | ValueType::PersonName
            | ValueType::Table
    )
}

/// Validates one content item and its children (; PS3.3 C.17.3, C.18.1).
///
/// Every content item is a child of the document root (or of another item), so
/// each one needs a RelationshipType, the concept name the standard makes
/// conditional and the value its ValueType requires. Any item may carry children
/// (Table C.17-6), and a CONTAINER must state its ContinuityOfContent.
fn validate_item(item: &Dataset, root: &Dataset, path: &[u32], depth: u32) -> Result<(), Error> {
    // The reader refuses a dataset nested deeper than MAX_SEQUENCE_DEPTH, but a
    // content tree can also be built through the API, so this walk needs the
    // same bound instead of trusting the input.
    if depth > crate::io::reader::MAX_SEQUENCE_DEPTH {
        return Err(invalid(format!(
            "content tree exceeds the maximum sequence depth ({})",
            crate::io::reader::MAX_SEQUENCE_DEPTH
        )));
    }
    required_text(item, tags::RELATIONSHIP_TYPE, Vr::Cs)
        .map_err(|error| invalid(format!("invalid RelationshipType: {error}")))?;
    // Table C.17-6: a by-reference target carries only a RelationshipType and the
    // identifier of the target item - no ValueType, concept name or value.
    if item.contains(&tags::REFERENCED_CONTENT_ITEM_IDENTIFIER) {
        if relationship_of(item).is_none() {
            return Err(invalid(
                "a by-reference content item lacks a RelationshipType".into(),
            ));
        }
        let dataset = item;
        for field in dataset.items() {
            if field.tag() != &tags::RELATIONSHIP_TYPE
                && field.tag() != &tags::REFERENCED_CONTENT_ITEM_IDENTIFIER
            {
                return Err(invalid(
                    "a by-reference item carries by-value attributes".into(),
                ));
            }
        }
        let tag = tags::REFERENCED_CONTENT_ITEM_IDENTIFIER;
        if dataset.get_element(&tag)?.vr() != Vr::Ul {
            return Err(invalid("reference identifier must be UL".into()));
        }
        let count = dataset.value_count(&tag)?;
        let identifiers = (0..count)
            .map(|index| dataset.get_at::<u32>(&tag, index))
            .collect::<Result<Vec<_>, _>>()?;
        if identifiers.first() != Some(&1)
            || identifiers.contains(&0)
            || path.starts_with(&identifiers)
        {
            return Err(invalid("invalid by-reference target path".into()));
        }
        let mut target = root;
        for index in &identifiers[1..] {
            target = target
                .try_get_sequence(tags::CONTENT_SEQUENCE)
                .and_then(|sequence| sequence.items().get(*index as usize - 1))
                .ok_or_else(|| invalid("by-reference target is outside the content tree".into()))?;
        }
        if target.contains(&tags::REFERENCED_CONTENT_ITEM_IDENTIFIER) {
            return Err(invalid(
                "a by-reference item cannot target another reference".into(),
            ));
        }
        return Ok(());
    }
    let value_type = value_type_of(item)
        .ok_or_else(|| invalid("a content item lacks a known ValueType".into()))?;
    required_text(item, tags::VALUE_TYPE, Vr::Cs)?;
    let name = value_type.as_str();
    if concept_name_required(value_type) && concept_name_of(item).is_none() {
        return Err(invalid(format!(
            "a {name} item lacks a ConceptNameCodeSequence"
        )));
    }
    if relationship_of(item).is_none() {
        return Err(invalid(format!("a {name} item lacks a RelationshipType")));
    }
    if !has_value_of(item, value_type) {
        return Err(invalid(format!("a {name} item lacks its value tag")));
    }
    let dataset = item;
    if dataset.contains(&tags::CONCEPT_NAME) {
        validate_code_sequence(dataset, tags::CONCEPT_NAME)?;
    }
    match value_type {
        ValueType::Text => {
            required_text(dataset, tags::TEXT_VALUE, Vr::Ut)?;
        }
        ValueType::PersonName => {
            required_text(dataset, tags::PERSON_NAME, Vr::Pn)?;
        }
        ValueType::Date => {
            required_text(dataset, tags::DATE, Vr::Da)?;
        }
        ValueType::Time => {
            required_text(dataset, tags::TIME, Vr::Tm)?;
        }
        ValueType::DateTime => {
            required_text(dataset, tags::DATE_TIME, Vr::Dt)?;
        }
        ValueType::UidRef => {
            required_text(dataset, tags::UID, Vr::Ui)?;
        }
        ValueType::Code => validate_code_sequence(dataset, tags::CONCEPT_CODE_SEQUENCE)?,
        ValueType::Num => {
            let sequence = required_sequence(dataset, tags::MEASURED_VALUE_SEQUENCE, 0, Some(1))?;
            // PS3.3 Table C.18.1-1: an empty Measured Value Sequence conveys a
            // measurement with no known value, and then the Type 1C Numeric
            // Value Qualifier Code Sequence explains the absence.
            if sequence.items().is_empty() {
                validate_code_sequence(dataset, tags::NUMERIC_VALUE_QUALIFIER_CODE_SEQUENCE)?;
            }
            for measured in sequence.items() {
                required_text(measured, tags::NUMERIC_VALUE, Vr::Ds)?;
                let value = MeasuredValue::read_from(measured)?;
                value.numeric_value_text()?;
                validate_code_sequence(measured, tags::MEASUREMENT_UNITS_CODE_SEQUENCE)?;
            }
        }
        ValueType::Composite | ValueType::Image | ValueType::Waveform => {
            let references = required_sequence(dataset, tags::REFERENCED_SOP_SEQUENCE, 1, Some(1))?;
            for reference in references.items() {
                required_text(reference, tags::REFERENCED_SOP_CLASS_UID, Vr::Ui)?;
                required_text(reference, tags::REFERENCED_SOP_INSTANCE_UID, Vr::Ui)?;
                ReferencedSop::read_from(reference)?;
            }
            if value_type == ValueType::Waveform
                && (dataset.contains(&tags::REFERENCED_WAVEFORM_CHANNELS)
                    || waveform_references_of(dataset).is_none())
            {
                return Err(invalid("malformed WAVEFORM channels".into()));
            }
        }
        ValueType::Tcoord => {
            required_text(dataset, tags::TEMPORAL_RANGE_TYPE, Vr::Cs)?;
            for (tag, vr) in [
                (tags::REFERENCED_SAMPLE_POSITIONS, Vr::Ul),
                (tags::REFERENCED_TIME_OFFSETS, Vr::Ds),
                (tags::REFERENCED_DATE_TIME, Vr::Dt),
            ] {
                if dataset.contains(&tag) {
                    required_numeric(dataset, tag, vr)?;
                }
            }
            let value =
                tcoord_value_of(dataset).ok_or_else(|| invalid("malformed TCOORD".into()))?;
            TemporalCoordinates::new(value.range_type, value.range)?;
        }
        ValueType::Table => {
            // Table C.18.10-1: exactly one Tabulated Values Sequence item,
            // carrying the Type 1 row/column counts and Cell Values Sequence.
            let sequence = required_sequence(dataset, tags::TABULATED_VALUES_SEQUENCE, 1, Some(1))?;
            TableValue::read_from(&sequence.items()[0])?;
        }
        _ => {}
    }
    // C.18.6.1.2 / C.18.9.1.2: the GraphicType fixes how many coordinates the
    // value must have, so a wrong count is a conformance failure, not just a
    // renderer's guess.
    match value_type {
        ValueType::Scoord => {
            required_text(dataset, tags::GRAPHIC_TYPE, Vr::Cs)?;
            required_numeric(dataset, tags::GRAPHIC_DATA, Vr::Fl)?;
            pixel_origin_interpretation_of(dataset)?;
            let value = scoord_value_of(dataset)
                .ok_or_else(|| invalid("a SCOORD item has malformed GraphicData".into()))?;
            SpatialCoordinates::new(value.graphic_type, &value.points)?;
        }
        ValueType::Scoord3D => {
            required_text(dataset, tags::GRAPHIC_TYPE, Vr::Cs)?;
            required_text(dataset, tags::REFERENCED_FRAME_OF_REFERENCE_UID, Vr::Ui)?;
            required_numeric(dataset, tags::GRAPHIC_DATA, Vr::Fl)?;
            let value = scoord3d_value_of(dataset)
                .ok_or_else(|| invalid("a SCOORD3D item has malformed GraphicData".into()))?;
            SpatialCoordinates3D::new(
                value.graphic_type,
                &value.points,
                value.frame_of_reference_uid,
            )?;
        }
        _ => {}
    }
    let children = children_of(dataset);
    if value_type == ValueType::Container {
        required_text(dataset, tags::CONTINUITY_OF_CONTENT, Vr::Cs)?;
        match dataset.try_get_str(tags::CONTINUITY_OF_CONTENT).as_deref() {
            Some("SEPARATE") | Some("CONTINUOUS") => {}
            Some(other) => {
                return Err(invalid(format!(
                    "a CONTAINER item has ContinuityOfContent `{other}`"
                )))
            }
            None => {
                return Err(invalid(
                    "a CONTAINER item lacks a ContinuityOfContent".into(),
                ))
            }
        }
    }
    // Table C.17-6: a ContentSequence holds one or more items
    if dataset.contains(&tags::CONTENT_SEQUENCE) && children.is_empty() {
        return Err(invalid(format!(
            "a {name} item has an empty ContentSequence"
        )));
    }
    for (index, child) in children.iter().enumerate() {
        let mut child_path = path.to_vec();
        child_path.push(index as u32 + 1);
        validate_item(child, root, &child_path, depth + 1)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sr::code_item::CodeItem;
    use crate::sr::content_item::{
        ContentValue, GraphicType, GraphicType3D, PixelOriginInterpretation, ReferencedSop,
        Relationship, SpatialCoordinates, SpatialCoordinates3D, TableValue, TemporalCoordinates,
        TemporalRange, TemporalRangeType,
    };

    #[test]
    fn required_document_attributes_and_verified_conditions_are_checked() {
        for tag in [
            Tag::VERIFICATION_FLAG,
            Tag::CONTENT_DATE,
            Tag::CONTENT_TIME,
            Tag::INSTANCE_NUMBER,
        ] {
            let mut report = report_with(container());
            report.file.dataset.remove(&tag);
            assert!(report.validate().is_err(), "missing {tag}");
        }
        let mut report = report_with(container());
        report.set_verification_flag("VERIFIED");
        assert!(report.validate().is_err(), "PARTIAL cannot be VERIFIED");
        report.set_completion_flag("COMPLETE");
        assert!(report.validate().is_err(), "VERIFIED needs an observer");
    }

    #[test]
    fn series_number_is_type_one_and_required() {
        let mut report = report_with(container());
        // Type 1: present with a non-empty IS value.
        report.validate().unwrap();
        // ...zero-length is an error.
        report
            .file
            .dataset
            .insert_str(Tag::SERIES_NUMBER, Vr::Is, "");
        assert!(
            report.validate().is_err(),
            "SeriesNumber is Type 1 non-empty"
        );
        //...but absent is still an error.
        report.file.dataset.remove(&Tag::SERIES_NUMBER);
        assert!(
            report.validate().is_err(),
            "SeriesNumber is Type 1 and must be present"
        );
    }

    #[test]
    fn stored_temporal_values_do_not_allow_query_ranges() {
        for (tag, vr, bad) in [
            (Tag::CONTENT_DATE, Vr::Da, "20260101-20260102"),
            (Tag::CONTENT_TIME, Vr::Tm, "120000-130000"),
            (Tag::PATIENT_BIRTH_DATE, Vr::Da, "20260101-"),
            (Tag::STUDY_DATE, Vr::Da, "-20260101"),
            (Tag::STUDY_TIME, Vr::Tm, "-120000"),
        ] {
            let mut report = report_with(container());
            report.file.dataset.insert_str(tag.clone(), vr, bad);
            assert!(report.validate().is_err(), "{tag} {bad}");
        }
        // A valid stored DT with a negative UTC offset is accepted.
        let name = CodeItem::new("121071", "DCM").with_meaning("Finding");
        let mut root = container();
        root.add_child(ContentItem::date_time(
            name.clone(),
            Relationship::Contains,
            "20260101120000-0500",
        ));
        report_with(root).validate().unwrap();
        // DATETIME content values and TCOORD referenced DTs reject query ranges.
        let mut root = container();
        root.add_child(ContentItem::date_time(
            name.clone(),
            Relationship::Contains,
            "-20260101120000+0000",
        ));
        assert!(report_with(root).validate().is_err());
        let mut tcoord = ContentItem::tcoord(
            name,
            Relationship::Contains,
            TemporalCoordinates::new(
                TemporalRangeType::Point,
                TemporalRange::DateTimes(vec!["20260101120000-0500".into()]),
            )
            .unwrap(),
        )
        .into_dataset();
        tcoord.insert_str(
            tags::REFERENCED_DATE_TIME,
            Vr::Dt,
            "20260101120000-20260101130000",
        );
        let mut root = container();
        root.add_child(ContentItem::from_dataset(tcoord));
        assert!(report_with(root).validate().is_err());
    }

    #[test]
    fn imported_empty_text_and_malformed_temporal_values_are_rejected() {
        let mut root = container();
        root.add_child(ContentItem::text(
            CodeItem::new("1", "TEST").with_meaning("Finding"),
            Relationship::Contains,
            "",
        ));
        assert!(report_with(root).validate().is_err());
        let mut root = container();
        let mut child = ContentItem::tcoord(
            CodeItem::new("1", "TEST").with_meaning("Time"),
            Relationship::Contains,
            TemporalCoordinates::new(
                TemporalRangeType::Point,
                TemporalRange::SamplePositions(vec![1]),
            )
            .unwrap(),
        )
        .into_dataset();
        child.insert_str(tags::TEMPORAL_RANGE_TYPE, Vr::Cs, "SEGMENT");
        root.add_child(ContentItem::from_dataset(child));
        assert!(report_with(root).validate().is_err());
    }

    #[test]
    fn imported_values_obey_constructor_rules_and_type_two_num_is_valid() {
        let mut root = container();
        let mut child = Dataset::new();
        child.insert_str(tags::VALUE_TYPE, Vr::Cs, "NUM");
        child.insert_str(tags::RELATIONSHIP_TYPE, Vr::Cs, "CONTAINS");
        let mut name = Dataset::new();
        CodeItem::new("1", "TEST")
            .with_meaning("Measurement")
            .write_into(&mut name);
        child.insert_sequence(tags::CONCEPT_NAME).push(name);
        child.insert_sequence(tags::MEASURED_VALUE_SEQUENCE);
        root.add_child(ContentItem::from_dataset(child.clone()));
        // PS3.3 Table C.18.1-1: a Type 2 (empty) Measured Value Sequence is
        // legal only with the Type 1C Numeric Value Qualifier Code Sequence.
        assert!(report_with(root).validate().is_err());

        let mut qualifier = Dataset::new();
        CodeItem::new("114000", "DCM")
            .with_meaning("Not a number")
            .write_into(&mut qualifier);
        child
            .insert_sequence(tags::NUMERIC_VALUE_QUALIFIER_CODE_SEQUENCE)
            .push(qualifier);
        let mut root = container();
        root.add_child(ContentItem::from_dataset(child));
        report_with(root).validate().unwrap();

        let name = CodeItem::new("1", "TEST").with_meaning("Region");
        let mut bad_spatial = ContentItem::scoord(
            name.clone(),
            Relationship::Contains,
            SpatialCoordinates::new(GraphicType::Point, &[(1.0, 1.0)]).unwrap(),
        )
        .into_dataset();
        bad_spatial.insert_or_update(crate::model::element::DicomElement::new_bytes(
            tags::GRAPHIC_DATA,
            Vr::Fl,
            std::sync::Arc::new(crate::model::buffer::MemoryBuffer::new(
                [f32::NAN.to_ne_bytes(), 1f32.to_ne_bytes()].concat(),
            )),
        ));
        let mut root = container();
        root.add_child(ContentItem::from_dataset(bad_spatial));
        assert!(report_with(root).validate().is_err());
        let mut root = container();
        root.add_child(ContentItem::uid_ref(
            name,
            Relationship::Contains,
            "not-a-uid",
        ));
        assert!(report_with(root).validate().is_err());
        assert!(TemporalCoordinates::new(
            TemporalRangeType::Point,
            TemporalRange::SamplePositions(vec![0])
        )
        .is_err());
    }

    #[test]
    fn a_content_item_past_the_depth_cap_is_rejected() {
        // The reader refuses nesting deeper than MAX_SEQUENCE_DEPTH, but a
        // content tree can also be built through the API, so the walk bounds
        // itself instead of overflowing the stack. The two levels are entered
        // at the cap, so the walk's own `depth + 1` is what crosses it; a real
        // 257-level tree would need a stack far larger than the test thread's.
        let name = CodeItem::new("126000", "DCM").with_meaning("Imaging Measurement Report");
        let container =
            || ContentItem::container(name.clone(), Some(Relationship::Contains), Some("SEPARATE"));
        let mut parent = container();
        parent.add_child(container());
        let parent = parent.into_dataset();
        let base = crate::io::reader::MAX_SEQUENCE_DEPTH;
        // The child lands exactly on the cap: still valid.
        validate_item(&parent, &parent, &[1], base - 1).unwrap();
        // One level further is the typed error.
        let error = validate_item(&parent, &parent, &[1], base).unwrap_err();
        assert!(
            error.to_string().contains("maximum sequence depth"),
            "{error}"
        );
    }

    #[test]
    fn verified_reports_need_complete_observer_attributes() {
        let mut report = report_with(container());
        report
            .set_completion_flag("COMPLETE")
            .set_verification_flag("VERIFIED");
        let mut observer = Dataset::new();
        observer.insert_str(Tag::VERIFYING_OBSERVER_NAME, Vr::Pn, "Doe^Jane");
        observer.insert_str(Tag::VERIFYING_ORGANIZATION, Vr::Lo, "Hospital");
        observer.insert_str(Tag::VERIFICATION_DATE_TIME, Vr::Dt, "20261030120000");
        observer.insert_sequence(Tag::VERIFYING_OBSERVER_IDENTIFICATION_CODE_SEQUENCE);
        report
            .file
            .dataset
            .insert_sequence(Tag::VERIFYING_OBSERVER_SEQUENCE)
            .push(observer.clone());
        report.validate().unwrap();
        observer.remove(Tag::VERIFYING_ORGANIZATION);
        report.file.dataset.remove(Tag::VERIFYING_OBSERVER_SEQUENCE);
        report
            .file
            .dataset
            .insert_sequence(Tag::VERIFYING_OBSERVER_SEQUENCE)
            .push(observer);
        assert!(report.validate().is_err());
    }

    #[test]
    fn invalid_type_two_values_and_by_reference_targets_are_rejected() {
        let mut report = report_with(container());
        report
            .file
            .dataset
            .insert_str(Tag::PATIENT_BIRTH_DATE, Vr::Da, "not-a-date");
        assert!(report.validate().is_err());
        for target in [vec![], vec![0u32], vec![1, 9], vec![1, 1]] {
            let mut child = Dataset::new();
            child.insert_str(tags::RELATIONSHIP_TYPE, Vr::Cs, "INFERRED FROM");
            child.insert_or_update(crate::model::element::DicomElement::new_bytes(
                tags::REFERENCED_CONTENT_ITEM_IDENTIFIER,
                Vr::Ul,
                std::sync::Arc::new(crate::model::buffer::MemoryBuffer::new(
                    target
                        .iter()
                        .flat_map(|n| n.to_ne_bytes())
                        .collect::<Vec<_>>(),
                )),
            ));
            let mut root = container();
            root.add_child(ContentItem::from_dataset(child));
            assert!(
                report_with(root).validate().is_err(),
                "invalid target {target:?}"
            );
        }
    }

    #[test]
    fn imported_vrs_and_byte_backed_values_are_checked() {
        for tag in [
            tags::VALUE_TYPE,
            tags::COMPLETION_FLAG,
            tags::VERIFICATION_FLAG,
            tags::CONTINUITY_OF_CONTENT,
        ] {
            let mut report = report_with(container());
            let value = report.dataset().get_str(&tag).unwrap();
            report.file.dataset.insert_str(tag, Vr::Lo, value);
            assert!(report.validate().is_err());
        }
        let mut report = report_with(container());
        report
            .file
            .dataset
            .insert_str(tags::CONTENT_SEQUENCE, Vr::Lo, "bad");
        assert!(report.validate().is_err());
        let mut report = report_with(container());
        report
            .file
            .dataset
            .insert_sequence(Tag::PERFORMED_PROCEDURE_CODE_SEQUENCE)
            .push(Dataset::new());
        assert!(report.validate().is_err());
        for (text, valid) in [("x", false), ("20240101", true), ("", true)] {
            let mut report = report_with(container());
            report
                .file
                .dataset
                .insert_or_update(crate::model::element::DicomElement::new_bytes(
                    Tag::PATIENT_BIRTH_DATE,
                    Vr::Da,
                    std::sync::Arc::new(crate::model::buffer::MemoryBuffer::new(
                        text.as_bytes().to_vec(),
                    )),
                ));
            assert_eq!(
                report.validate().is_ok(),
                valid,
                "byte-backed date {text:?}"
            );
        }
        let mut report = report_with(container());
        report
            .file
            .dataset
            .insert_or_update(crate::model::element::DicomElement::new_bytes(
                Tag::CONTENT_DATE,
                Vr::Da,
                std::sync::Arc::new(crate::model::buffer::MemoryBuffer::new(
                    b"20240101".to_vec(),
                )),
            ));
        report.validate().unwrap();
        let mut child = ContentItem::scoord(
            CodeItem::new("1", "TEST").with_meaning("Point"),
            Relationship::Contains,
            SpatialCoordinates::new(GraphicType::Point, &[(1.0, 1.0)]).unwrap(),
        )
        .into_dataset();
        child.insert_str(tags::GRAPHIC_DATA, Vr::Ds, "1\\1");
        let mut root = container();
        root.add_child(ContentItem::from_dataset(child));
        assert!(report_with(root).validate().is_err());
    }

    #[test]
    fn re_rooting_removes_the_previous_roots_value_attributes() {
        // A previously hoisted root of another value type leaves its value macro
        // and relationship attributes on the document dataset. The new root must
        // not inherit them (else validate() fails or the document carries two
        // kinds of value at once).
        let mut report = report_with(container());
        for (tag, vr, value) in [
            (Tag::DATE_TIME, Vr::Dt, "20240101120000"),
            (Tag::DATE, Vr::Da, "20240101"),
            (Tag::TIME, Vr::Tm, "120000"),
            (Tag::PERSON_NAME, Vr::Pn, "Doe^John"),
            (Tag::UID, Vr::Ui, "1.2.3.4"),
            (Tag::TEXT_VALUE, Vr::Ut, "old root"),
            (Tag::NUMERIC_VALUE, Vr::Ds, "1"),
            (Tag::RELATIONSHIP_TYPE, Vr::Cs, "CONTAINS"),
        ] {
            report.file.dataset.insert_str(tag, vr, value);
        }
        report
            .file
            .dataset
            .insert_sequence(Tag::MEASURED_VALUE_SEQUENCE)
            .push(Dataset::new());
        // Sequence-valued macros leak the same way: a SCOORD/CODE root leaves a
        // GraphicType/GraphicData pair or a ConceptCodeSequence behind.
        report
            .file
            .dataset
            .insert_str(tags::GRAPHIC_TYPE, Vr::Cs, "POINT");
        report.file.dataset.insert_value(tags::GRAPHIC_DATA, 1.0f32);
        report
            .file
            .dataset
            .insert_sequence(tags::CONCEPT_CODE_SEQUENCE)
            .push(Dataset::new());
        report
            .file
            .dataset
            .insert_str(tags::PIXEL_ORIGIN_INTERPRETATION, Vr::Cs, "FRAME");
        report
            .file
            .dataset
            .insert_sequence(tags::TABULATED_VALUES_SEQUENCE)
            .push(Dataset::new());

        report.set_root(container());

        for tag in [
            Tag::DATE_TIME,
            Tag::DATE,
            Tag::TIME,
            Tag::PERSON_NAME,
            Tag::UID,
            Tag::TEXT_VALUE,
            Tag::NUMERIC_VALUE,
            Tag::MEASURED_VALUE_SEQUENCE,
            Tag::RELATIONSHIP_TYPE,
            tags::GRAPHIC_TYPE,
            tags::GRAPHIC_DATA,
            tags::CONCEPT_CODE_SEQUENCE,
            tags::PIXEL_ORIGIN_INTERPRETATION,
            tags::TABULATED_VALUES_SEQUENCE,
        ] {
            assert!(
                report.file.dataset.item(&tag).is_none(),
                "{tag} from the previous root must be gone"
            );
        }
        assert_eq!(report.root_value_type(), Some(ValueType::Container));
        report.validate().unwrap();
    }

    fn container() -> ContentItem {
        ContentItem::container(
            CodeItem::new("126000", "DCM").with_meaning("Imaging Measurement Report"),
            None,
            Some("SEPARATE"),
        )
    }

    /// A conformant document: SOP identity and document ValueType from
    /// `from_dataset`, plus the Type 1 flags.
    fn report_with(root: ContentItem) -> StructuredReport {
        let mut dataset = Dataset::new();
        for (tag, vr, value) in [
            (Tag::CONTENT_DATE, Vr::Da, "20261030"),
            (Tag::CONTENT_TIME, Vr::Tm, "120000"),
            (Tag::INSTANCE_NUMBER, Vr::Is, "1"),
            (Tag::STUDY_INSTANCE_UID, Vr::Ui, "1.2.3"),
            (Tag::SERIES_INSTANCE_UID, Vr::Ui, "1.2.4"),
            (Tag::MODALITY, Vr::Cs, "SR"),
            (Tag::SERIES_NUMBER, Vr::Is, "1"),
            (Tag::PATIENT_NAME, Vr::Pn, ""),
            (Tag::PATIENT_ID, Vr::Lo, ""),
            (Tag::PATIENT_BIRTH_DATE, Vr::Da, ""),
            (Tag::PATIENT_SEX, Vr::Cs, ""),
            (Tag::STUDY_DATE, Vr::Da, ""),
            (Tag::STUDY_TIME, Vr::Tm, ""),
            (Tag::REFERRING_PHYSICIAN_NAME, Vr::Pn, ""),
            (Tag::STUDY_ID, Vr::Sh, ""),
            (Tag::ACCESSION_NUMBER, Vr::Sh, ""),
            (Tag::MANUFACTURER, Vr::Lo, ""),
        ] {
            dataset.insert_str(tag, vr, value);
        }
        dataset.insert_sequence(Tag::PERFORMED_PROCEDURE_CODE_SEQUENCE);
        dataset.insert_sequence(Tag::REFERENCED_PERFORMED_PROCEDURE_STEP_SEQUENCE);
        let mut report = StructuredReport::from_dataset(dataset);
        report.set_completion_flag("PARTIAL");
        report.set_verification_flag("UNVERIFIED");
        report.set_root(root);
        report
    }

    #[test]
    fn a_report_round_trips_through_bytes() {
        let mut root = container();
        root.add_child(ContentItem::text(
            CodeItem::new("121071", "DCM").with_meaning("Finding"),
            Relationship::Contains,
            "Mass in the left lung",
        ));

        let report = report_with(root);
        report.validate().unwrap();
        assert_eq!(report.root_value_type(), Some(ValueType::Container));
        assert_eq!(report.completion_flag().as_deref(), Some("PARTIAL"));

        let bytes = {
            let options = WriteOptions {
                explicit_length_sequences: true,
                explicit_length_sequence_items: true,
                keep_group_lengths: false,
                ..Default::default()
            };
            report.file().to_bytes(&options).unwrap()
        };
        let reopened = StructuredReport::from_bytes(&bytes).unwrap();
        reopened.validate().unwrap();
        let items = reopened.content_items();
        assert_eq!(items.len(), 1, "the root container has one child");
        assert_eq!(
            items[0].text_value().as_deref(),
            Some("Mass in the left lung")
        );
        assert_eq!(
            reopened.root_concept_name().map(|code| code.value),
            Some("126000".to_string()),
            "the root concept name lives at the top level"
        );
    }

    #[test]
    fn a_document_without_a_root_heading_fails_validation() {
        let report = StructuredReport::from_dataset(Dataset::new());
        let error = report.validate().unwrap_err().to_string();
        assert!(
            error.contains("ConceptNameCodeSequence"),
            "the root needs its document title, got {error}"
        );
        assert_eq!(report.root_value_type(), Some(ValueType::Container));
        assert_eq!(report.root_concept_name(), None);
    }

    #[test]
    fn a_text_root_fails_validation() {
        let report = report_with(ContentItem::text(
            CodeItem::new("121071", "DCM").with_meaning("Finding"),
            Relationship::Contains,
            "not a container",
        ));
        let error = report.validate().unwrap_err().to_string();
        assert!(
            error.contains("not CONTAINER"),
            "a TEXT document is not an SR, got {error}"
        );
    }

    #[test]
    fn a_report_without_a_completion_flag_fails_validation() {
        let mut root = container();
        root.add_child(ContentItem::text(
            CodeItem::new("121071", "DCM").with_meaning("Finding"),
            Relationship::Contains,
            "ok",
        ));
        let mut report = StructuredReport::from_dataset(Dataset::new());
        report.set_root(root);
        let error = report.validate().unwrap_err().to_string();
        assert!(error.contains("CompletionFlag"), "got {error}");

        // and a value outside PARTIAL/COMPLETE is rejected too
        report.set_completion_flag("DONE");
        let error = report.validate().unwrap_err().to_string();
        assert!(error.contains("DONE"), "got {error}");
    }

    #[test]
    fn a_child_without_a_relationship_type_fails_validation() {
        let mut root = container();
        // a child built without a relationship: a CONTAINER with `None`
        root.add_child(ContentItem::container(
            CodeItem::new("121071", "DCM").with_meaning("Finding"),
            None,
            None,
        ));
        let report = report_with(root);
        let error = report.validate().unwrap_err().to_string();
        assert!(error.contains("RelationshipType"), "got {error}");
    }

    #[test]
    fn a_scoord_with_the_wrong_point_count_fails_validation() {
        // a POLYLINE with two points, then relabelled POINT (which needs exactly one)
        let item = ContentItem::scoord(
            CodeItem::new("111030", "DCM").with_meaning("Region"),
            Relationship::Contains,
            SpatialCoordinates::new(GraphicType::Polyline, &[(0.0, 0.0), (1.0, 1.0)]).unwrap(),
        );
        let mut dataset = item.into_dataset();
        dataset.insert_str(tags::GRAPHIC_TYPE, Vr::Cs, "POINT");
        let mut root = container();
        root.add_child(ContentItem::from_dataset(dataset));
        let report = report_with(root);
        let error = report.validate().unwrap_err().to_string();
        assert!(
            error.contains("points"),
            "the point count is checked against the GraphicType, got {error}"
        );
    }

    #[test]
    fn an_item_without_its_value_tag_fails_validation() {
        let mut root = container();
        // a TEXT item whose TextValue was dropped
        let mut child = ContentItem::text(
            CodeItem::new("121071", "DCM").with_meaning("Finding"),
            Relationship::Contains,
            "lost",
        );
        let mut dataset = child.into_dataset();
        dataset.remove(tags::TEXT_VALUE);
        child = ContentItem::from_dataset(dataset);
        root.add_child(child);
        let report = report_with(root);
        let error = report.validate().unwrap_err().to_string();
        assert!(
            error.contains("TEXT") && error.contains("value"),
            "got {error}"
        );
    }

    #[test]
    fn graphic_and_temporal_values_survive_a_write_and_read() {
        let mut root = container();
        let name = CodeItem::new("121071", "DCM").with_meaning("Finding");
        let scoord = SpatialCoordinates::new(
            GraphicType::Ellipse,
            &[(1.0, 2.0), (3.0, 4.0), (5.0, 6.0), (7.0, 8.0)],
        )
        .unwrap();
        root.add_child(ContentItem::scoord(
            name.clone(),
            Relationship::Contains,
            scoord.clone(),
        ));
        let scoord3d = SpatialCoordinates3D::new(
            GraphicType3D::Polyline,
            &[(1.0, 2.0, 3.0), (4.0, 5.0, 6.0)],
            "1.2.840.10008.1.2.3",
        )
        .unwrap();
        root.add_child(ContentItem::scoord3d(
            name.clone(),
            Relationship::Contains,
            scoord3d.clone(),
        ));
        let tcoord = TemporalCoordinates::new(
            TemporalRangeType::Segment,
            TemporalRange::SamplePositions(vec![1, 5]),
        )
        .unwrap();
        root.add_child(ContentItem::tcoord(
            name.clone(),
            Relationship::Contains,
            tcoord.clone(),
        ));
        let reference = ReferencedSop::new("1.2.840.10008.5.1.4.1.1.9.1.1", "1.2.3");
        root.add_child(ContentItem::waveform(
            name,
            Relationship::Contains,
            reference.clone(),
            &[(1, 2)],
        ));

        let report = report_with(root);
        let mut bytes = Vec::new();
        report.write_to(&mut bytes).unwrap();
        let reopened = StructuredReport::from_bytes(&bytes).unwrap();
        reopened.validate().unwrap();

        let children = reopened.content_items();
        assert_eq!(children.len(), 4);
        assert_eq!(children[0].scoord_value(), Some(scoord));
        assert_eq!(children[1].scoord3d_value(), Some(scoord3d));
        assert_eq!(children[2].tcoord_value(), Some(tcoord));
        assert_eq!(
            children[3].value(),
            Some(ContentValue::Waveform {
                references: vec![reference],
                channels: vec![(1, 2)],
            })
        );
    }

    #[test]
    fn save_writes_a_file_that_opens_back() {
        let mut root = container();
        root.add_child(ContentItem::text(
            CodeItem::new("121071", "DCM").with_meaning("Finding"),
            Relationship::Contains,
            "ok",
        ));
        let report = report_with(root);

        let path = std::env::temp_dir().join(format!("radicom-sr-{}.dcm", std::process::id()));
        report.save(&path).unwrap();
        let reopened = StructuredReport::open(&path).unwrap();
        reopened.validate().unwrap();
        assert_eq!(reopened.content_items().len(), 1);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn a_report_round_trips_through_a_writer_and_reader() {
        let mut root = container();
        root.add_child(ContentItem::text(
            CodeItem::new("121071", "DCM").with_meaning("Finding"),
            Relationship::Contains,
            "stream",
        ));
        let report = report_with(root);

        let mut bytes = Vec::new();
        report.write_to(&mut bytes).unwrap();
        let mut cursor = std::io::Cursor::new(bytes);
        let reopened = StructuredReport::open_reader(&mut cursor).unwrap();
        reopened.validate().unwrap();
        assert_eq!(
            reopened.content_items()[0].text_value().as_deref(),
            Some("stream")
        );
    }

    /// The reference SR is written with explicit VR little endian, so a big
    /// endian round trip is the one case that exercises the writer's byte swap
    /// for GraphicData (FL) and ReferencedSamplePositions (UL).
    #[test]
    fn graphic_and_temporal_values_survive_a_big_endian_round_trip() {
        let mut root = container();
        let name = CodeItem::new("121071", "DCM").with_meaning("Finding");
        let scoord =
            SpatialCoordinates::new(GraphicType::Polyline, &[(1.0, 2.0), (3.0, 4.5)]).unwrap();
        root.add_child(ContentItem::scoord(
            name.clone(),
            Relationship::Contains,
            scoord.clone(),
        ));
        let tcoord = TemporalCoordinates::new(
            TemporalRangeType::Segment,
            TemporalRange::SamplePositions(vec![1, 5]),
        )
        .unwrap();
        root.add_child(ContentItem::tcoord(
            name,
            Relationship::Contains,
            tcoord.clone(),
        ));

        let mut dataset = Dataset::new();
        dataset.set_transfer_syntax(
            crate::model::transfer_syntax::syntaxes::EXPLICIT_VR_BIG_ENDIAN.clone(),
        );
        let mut report = StructuredReport::from_dataset(dataset);
        report.set_completion_flag("COMPLETE");
        report.set_root(root);

        let mut bytes = Vec::new();
        report.write_to(&mut bytes).unwrap();
        let reopened = StructuredReport::from_bytes(&bytes).unwrap();
        assert_eq!(
            reopened.dataset().transfer_syntax().uid(),
            "1.2.840.10008.1.2.2",
            "the document kept its big endian syntax"
        );
        let items = reopened.content_items();
        assert_eq!(items[0].scoord_value(), Some(scoord));
        assert_eq!(items[1].tcoord_value(), Some(tcoord));
    }

    /// The DCMTK reference SR has the root container in the dataset itself and
    /// every ContentSequence item with a RelationshipType (PS3.3 C.17.2).
    #[test]
    fn a_real_sr_document_validates() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests-data/sr/test_SR.dcm");
        let Ok(bytes) = std::fs::read(&path) else {
            return; // packaged crate without the corpus
        };
        let report = StructuredReport::from_bytes(&bytes).unwrap();
        report
            .validate()
            .expect("the reference SR is a conformant document");
        assert_eq!(report.root_value_type(), Some(ValueType::Container));
        assert_eq!(
            report.root_concept_name().map(|code| code.value),
            Some("1111".to_string()),
            "the root concept name is the top-level one"
        );
        let items = report.content_items();
        assert_eq!(items.len(), 5);
        assert!(
            items.iter().all(|item| item.relationship().is_some()),
            "every top-level item carries a RelationshipType"
        );
    }

    fn table_value() -> TableValue {
        let mut cell = Dataset::new();
        cell.insert_value_with_vr(tags::TABLE_ROW_NUMBER, Vr::Ul, 1u32);
        cell.insert_value_with_vr(tags::TABLE_COLUMN_NUMBER, Vr::Ul, 1u32);
        cell.insert_str(Tag::SELECTOR_ATTRIBUTE_VR, Vr::Cs, "DS");
        cell.insert_str(Tag::SELECTOR_DS_VALUE, Vr::Ds, "1.5\\2.5");
        TableValue::new(2, 2, vec![cell]).unwrap()
    }

    #[test]
    fn table_items_validate_and_round_trip() {
        let name = CodeItem::new("126000", "DCM").with_meaning("Table");
        let mut root = container();
        root.add_child(ContentItem::table(
            name.clone(),
            Relationship::Contains,
            table_value(),
        ));
        let report = report_with(root);
        report.validate().unwrap();

        let mut bytes = Vec::new();
        report.write_to(&mut bytes).unwrap();
        let reopened = StructuredReport::from_bytes(&bytes).unwrap();
        reopened.validate().unwrap();
        assert_eq!(
            reopened.content_items()[0].table_value(),
            Some(table_value())
        );

        // Missing Type 1 NumberOfTableRows inside the tabulated item.
        let mut child =
            ContentItem::table(name.clone(), Relationship::Contains, table_value()).into_dataset();
        child
            .sequence_mut(tags::TABULATED_VALUES_SEQUENCE)
            .unwrap()
            .items_mut()[0]
            .remove(tags::NUMBER_OF_TABLE_ROWS);
        let mut root = container();
        root.add_child(ContentItem::from_dataset(child));
        assert!(report_with(root).validate().is_err());

        // Wrong VR for Type 1 NumberOfTableColumns.
        let mut child =
            ContentItem::table(name.clone(), Relationship::Contains, table_value()).into_dataset();
        child
            .sequence_mut(tags::TABULATED_VALUES_SEQUENCE)
            .unwrap()
            .items_mut()[0]
            .insert_value_with_vr(tags::NUMBER_OF_TABLE_COLUMNS, Vr::Us, 2u16);
        let mut root = container();
        root.add_child(ContentItem::from_dataset(child));
        assert!(report_with(root).validate().is_err());

        // Missing Type 1 CellValuesSequence.
        let mut child =
            ContentItem::table(name.clone(), Relationship::Contains, table_value()).into_dataset();
        child
            .sequence_mut(tags::TABULATED_VALUES_SEQUENCE)
            .unwrap()
            .items_mut()[0]
            .remove(tags::CELL_VALUES_SEQUENCE);
        let mut root = container();
        root.add_child(ContentItem::from_dataset(child));
        assert!(report_with(root).validate().is_err());

        // More than one Tabulated Values Sequence item (C.18.10 allows one).
        let mut child =
            ContentItem::table(name.clone(), Relationship::Contains, table_value()).into_dataset();
        child
            .sequence_mut(tags::TABULATED_VALUES_SEQUENCE)
            .unwrap()
            .push(Dataset::new());
        let mut root = container();
        root.add_child(ContentItem::from_dataset(child));
        assert!(report_with(root).validate().is_err());

        // TABLE requires a ConceptNameCodeSequence (C.17-5).
        let mut child =
            ContentItem::table(name, Relationship::Contains, table_value()).into_dataset();
        child.remove(tags::CONCEPT_NAME);
        let mut root = container();
        root.add_child(ContentItem::from_dataset(child));
        assert!(report_with(root).validate().is_err());
    }

    #[test]
    fn referenced_frame_and_segment_numbers_validate() {
        let name = CodeItem::new("121071", "DCM").with_meaning("Finding");
        let reference = ReferencedSop::new("1.2.840.10008.5.1.4.1.1.2", "1.2.3")
            .with_referenced_frame_numbers(vec![1, 2]);
        let image = || {
            ContentItem::referenced_sop(
                name.clone(),
                Relationship::Contains,
                ValueType::Image,
                reference.clone(),
            )
        };
        let mut root = container();
        root.add_child(image());
        report_with(root).validate().unwrap();

        // Frame 0 is invalid (frames are 1-based).
        let mut child = image().into_dataset();
        child
            .sequence_mut(tags::REFERENCED_SOP_SEQUENCE)
            .unwrap()
            .items_mut()[0]
            .insert_str(tags::REFERENCED_FRAME_NUMBER, Vr::Is, "0");
        let mut root = container();
        root.add_child(ContentItem::from_dataset(child));
        assert!(report_with(root).validate().is_err());

        // Frame and segment attributes must carry their VRs (IS / US).
        let mut child = image().into_dataset();
        child
            .sequence_mut(tags::REFERENCED_SOP_SEQUENCE)
            .unwrap()
            .items_mut()[0]
            .insert_str(tags::REFERENCED_FRAME_NUMBER, Vr::Lo, "1");
        let mut root = container();
        root.add_child(ContentItem::from_dataset(child));
        assert!(report_with(root).validate().is_err());

        let mut child = image().into_dataset();
        child
            .sequence_mut(tags::REFERENCED_SOP_SEQUENCE)
            .unwrap()
            .items_mut()[0]
            .insert_str(tags::REFERENCED_SEGMENT_NUMBER, Vr::Is, "2");
        let mut root = container();
        root.add_child(ContentItem::from_dataset(child));
        assert!(report_with(root).validate().is_err());

        // Valid segment numbers pass, and the whole reference round-trips.
        let with_segments = reference
            .clone()
            .with_referenced_segment_numbers(vec![2, 4]);
        let mut root = container();
        root.add_child(ContentItem::referenced_sop(
            name,
            Relationship::Contains,
            ValueType::Image,
            with_segments.clone(),
        ));
        let report = report_with(root);
        report.validate().unwrap();
        let mut bytes = Vec::new();
        report.write_to(&mut bytes).unwrap();
        let reopened = StructuredReport::from_bytes(&bytes).unwrap();
        reopened.validate().unwrap();
        assert_eq!(
            reopened.content_items()[0].referenced_sops(),
            vec![with_segments]
        );
    }

    #[test]
    fn pixel_origin_interpretation_validates_and_round_trips() {
        let name = CodeItem::new("121071", "DCM").with_meaning("Finding");
        let scoord2d = SpatialCoordinates::new(GraphicType::Point, &[(1.0, 1.0)])
            .unwrap()
            .with_pixel_origin_interpretation(PixelOriginInterpretation::Frame);
        let scoord3d = SpatialCoordinates3D::new(
            GraphicType3D::Point,
            &[(0.0, 0.0, 0.0)],
            "1.2.840.10008.1.2.3",
        )
        .unwrap();

        let mut root = container();
        root.add_child(ContentItem::scoord(
            name.clone(),
            Relationship::Contains,
            scoord2d.clone(),
        ));
        root.add_child(ContentItem::scoord3d(
            name.clone(),
            Relationship::Contains,
            scoord3d.clone(),
        ));
        let report = report_with(root);
        report.validate().unwrap();
        let mut bytes = Vec::new();
        report.write_to(&mut bytes).unwrap();
        let reopened = StructuredReport::from_bytes(&bytes).unwrap();
        reopened.validate().unwrap();
        let items = reopened.content_items();
        assert_eq!(items[0].scoord_value(), Some(scoord2d));
        assert_eq!(items[1].scoord3d_value(), Some(scoord3d));

        // An invalid enumerated value fails validation with a typed error.
        let mut child = ContentItem::scoord(
            name.clone(),
            Relationship::Contains,
            SpatialCoordinates::new(GraphicType::Point, &[(1.0, 1.0)]).unwrap(),
        )
        .into_dataset();
        child.insert_str(tags::PIXEL_ORIGIN_INTERPRETATION, Vr::Cs, "BOGUS");
        let mut root = container();
        root.add_child(ContentItem::from_dataset(child));
        let error = report_with(root).validate().unwrap_err().to_string();
        assert!(error.contains("Pixel Origin Interpretation"), "{error}");
    }
}
