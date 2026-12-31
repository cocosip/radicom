//! SR content items (SR-01).
//!
//! An SR is a tree of content items. Each item is one `Dataset` inside a
//! `ContentSequence` (0040,A730) carrying a `ConceptNameCodeSequence`
//! (0040,A043), a `ValueType` (0040,A040), a `RelationshipType` (0040,A010,
//! absent on the root) and a type-specific value tag. This module builds and
//! reads that shape with the value type checked at construction time.

use crate::error::{DataError, Error};
use crate::model::dataset::Dataset;
use crate::model::vr::Vr;
use crate::sr::code_item::CodeItem;

/// Tags used by a content item.
pub mod tags {
    use crate::model::tag::Tag;

    /// (0040,A730) ContentSequence.
    pub const CONTENT_SEQUENCE: Tag = Tag::CONTENT_SEQUENCE;
    /// (0040,A040) ValueType.
    pub const VALUE_TYPE: Tag = Tag::VALUE_TYPE;
    /// (0040,A010) RelationshipType.
    pub const RELATIONSHIP_TYPE: Tag = Tag::RELATIONSHIP_TYPE;
    /// (0040,A043) ConceptNameCodeSequence.
    pub const CONCEPT_NAME: Tag = Tag::CONCEPT_NAME_CODE_SEQUENCE;
    /// (0040,A160) TextValue.
    pub const TEXT_VALUE: Tag = Tag::TEXT_VALUE;
    /// (0040,A123) PersonName.
    pub const PERSON_NAME: Tag = Tag::PERSON_NAME;
    /// (0040,A120) DateTime.
    pub const DATE_TIME: Tag = Tag::DATE_TIME;
    /// (0040,A121) Date.
    pub const DATE: Tag = Tag::DATE;
    /// (0040,A122) Time.
    pub const TIME: Tag = Tag::TIME;
    /// (0040,A124) UID.
    pub const UID: Tag = Tag::UID;
    /// (0040,A168) ConceptCodeSequence.
    pub const CONCEPT_CODE_SEQUENCE: Tag = Tag::CONCEPT_CODE_SEQUENCE;
    /// (0040,A300) MeasuredValueSequence.
    pub const MEASURED_VALUE_SEQUENCE: Tag = Tag::MEASURED_VALUE_SEQUENCE;
    /// (0040,A30A) NumericValue (DS), inside a MeasuredValueSequence item.
    pub const NUMERIC_VALUE: Tag = Tag::NUMERIC_VALUE;
    /// (0040,A301) NumericValueQualifierCodeSequence: required when the
    /// MeasuredValueSequence is empty (PS3.3 Table C.18.1-1).
    pub const NUMERIC_VALUE_QUALIFIER_CODE_SEQUENCE: Tag =
        Tag::NUMERIC_VALUE_QUALIFIER_CODE_SEQUENCE;
    /// (0040,08EA) MeasurementUnitsCodeSequence.
    pub const MEASUREMENT_UNITS_CODE_SEQUENCE: Tag = Tag::MEASUREMENT_UNITS_CODE_SEQUENCE;
    /// (0008,1199) ReferencedSOPSequence.
    pub const REFERENCED_SOP_SEQUENCE: Tag = Tag::REFERENCED_SOP_SEQUENCE;
    /// (0008,1150) ReferencedSOPClassUID.
    pub const REFERENCED_SOP_CLASS_UID: Tag = Tag::REFERENCED_SOP_CLASS_UID;
    /// (0008,1155) ReferencedSOPInstanceUID.
    pub const REFERENCED_SOP_INSTANCE_UID: Tag = Tag::REFERENCED_SOP_INSTANCE_UID;
    /// (0008,1160) Referenced Frame Number (IS, 1-n) of an image reference.
    pub const REFERENCED_FRAME_NUMBER: Tag = Tag::REFERENCED_FRAME_NUMBER;
    /// (0062,000B) Referenced Segment Number (US, 1-n) of an image reference.
    pub const REFERENCED_SEGMENT_NUMBER: Tag = Tag::REFERENCED_SEGMENT_NUMBER;
    /// (0048,0301) Pixel Origin Interpretation (CS, FRAME/VOLUME) of SCOORD.
    pub const PIXEL_ORIGIN_INTERPRETATION: Tag = Tag::PIXEL_ORIGIN_INTERPRETATION;
    /// (0040,A801) Tabulated Values Sequence of a TABLE content item.
    pub const TABULATED_VALUES_SEQUENCE: Tag = Tag::TABULATED_VALUES_SEQUENCE;
    /// (0040,A802) Number of Table Rows (UL) of a TABLE content item.
    pub const NUMBER_OF_TABLE_ROWS: Tag = Tag::NUMBER_OF_TABLE_ROWS;
    /// (0040,A803) Number of Table Columns (UL) of a TABLE content item.
    pub const NUMBER_OF_TABLE_COLUMNS: Tag = Tag::NUMBER_OF_TABLE_COLUMNS;
    /// (0040,A804) Table Row Number (UL) of a TABLE cell value.
    pub const TABLE_ROW_NUMBER: Tag = Tag::TABLE_ROW_NUMBER;
    /// (0040,A805) Table Column Number (UL) of a TABLE cell value.
    pub const TABLE_COLUMN_NUMBER: Tag = Tag::TABLE_COLUMN_NUMBER;
    /// (0040,A808) Cell Values Sequence of a TABLE content item.
    pub const CELL_VALUES_SEQUENCE: Tag = Tag::CELL_VALUES_SEQUENCE;
    /// (0040,A050) ContinuityOfContent of a CONTAINER item.
    pub const CONTINUITY_OF_CONTENT: Tag = Tag::CONTINUITY_OF_CONTENT;
    /// (0070,0022) GraphicData: the 2D pairs or 3D triplets of a SCOORD item.
    pub const GRAPHIC_DATA: Tag = Tag::GRAPHIC_DATA;
    /// (0070,0023) GraphicType: shared by SCOORD and SCOORD3D.
    pub const GRAPHIC_TYPE: Tag = Tag::GRAPHIC_TYPE;
    /// (3006,0024) ReferencedFrameOfReferenceUID: Type 1 for SCOORD3D.
    pub const REFERENCED_FRAME_OF_REFERENCE_UID: Tag = Tag::REFERENCED_FRAME_OF_REFERENCE_UID;
    /// (0040,A130) TemporalRangeType of a TCOORD item.
    pub const TEMPORAL_RANGE_TYPE: Tag = Tag::TEMPORAL_RANGE_TYPE;
    /// (0040,A132) ReferencedSamplePositions (UL).
    pub const REFERENCED_SAMPLE_POSITIONS: Tag = Tag::REFERENCED_SAMPLE_POSITIONS;
    /// (0040,A138) ReferencedTimeOffsets (DS).
    pub const REFERENCED_TIME_OFFSETS: Tag = Tag::REFERENCED_TIME_OFFSETS;
    /// (0040,A13A) ReferencedDateTime (DT).
    pub const REFERENCED_DATE_TIME: Tag = Tag::REFERENCED_DATE_TIME;
    /// (0040,A0B0) ReferencedWaveformChannels (US, 2-2n).
    pub const REFERENCED_WAVEFORM_CHANNELS: Tag = Tag::REFERENCED_WAVEFORM_CHANNELS;
    /// (0040,A491) CompletionFlag of the SR document.
    pub const COMPLETION_FLAG: Tag = Tag::COMPLETION_FLAG;
    /// (0040,A493) VerificationFlag of the SR document.
    pub const VERIFICATION_FLAG: Tag = Tag::VERIFICATION_FLAG;
    /// (0040,DB73) ReferencedContentItemIdentifier: the target of a by-reference
    /// relationship, which carries no ValueType (Table C.17-6).
    pub const REFERENCED_CONTENT_ITEM_IDENTIFIER: Tag = Tag::REFERENCED_CONTENT_ITEM_IDENTIFIER;
}

/// The 16 SR value types (PS3.3 C.17.3.3, Table C.17-5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValueType {
    /// CONTAINER: a node whose children are further content items.
    Container,
    /// TEXT: a free-text value (TextValue).
    Text,
    /// CODE: a coded concept from a ConceptCodeSequence.
    Code,
    /// NUM: a numeric measurement with its units.
    Num,
    /// PNAME: a person name.
    PersonName,
    /// DATE: a calendar date.
    Date,
    /// TIME: a time of day.
    Time,
    /// DATETIME: a date and time.
    DateTime,
    /// UIDREF: a UID value.
    UidRef,
    /// COMPOSITE: a reference to a composite (image or other) object.
    Composite,
    /// IMAGE: a reference to an image object.
    Image,
    /// WAVEFORM: a reference to a waveform object's channels.
    Waveform,
    /// SCOORD: 2D coordinates in an image, as (column,row) pairs.
    Scoord,
    /// SCOORD3D: 3D coordinates in a frame of reference.
    Scoord3D,
    /// TCOORD: temporal coordinates of a time-based object.
    Tcoord,
    /// TABLE: a two-dimensional array of tabulated values (C.18.10).
    Table,
}

impl ValueType {
    /// The DICOM CS text of this value type (for example `CONTAINER`).
    pub fn as_str(self) -> &'static str {
        match self {
            ValueType::Container => "CONTAINER",
            ValueType::Text => "TEXT",
            ValueType::Code => "CODE",
            ValueType::Num => "NUM",
            ValueType::PersonName => "PNAME",
            ValueType::Date => "DATE",
            ValueType::Time => "TIME",
            ValueType::DateTime => "DATETIME",
            ValueType::UidRef => "UIDREF",
            ValueType::Composite => "COMPOSITE",
            ValueType::Image => "IMAGE",
            ValueType::Waveform => "WAVEFORM",
            ValueType::Scoord => "SCOORD",
            ValueType::Scoord3D => "SCOORD3D",
            ValueType::Tcoord => "TCOORD",
            ValueType::Table => "TABLE",
        }
    }

    /// Parses a ValueType CS text; `None` for an unknown name.
    pub fn parse(text: &str) -> Option<ValueType> {
        Some(match text.trim() {
            "CONTAINER" => ValueType::Container,
            "TEXT" => ValueType::Text,
            "CODE" => ValueType::Code,
            "NUM" => ValueType::Num,
            "PNAME" => ValueType::PersonName,
            "DATE" => ValueType::Date,
            "TIME" => ValueType::Time,
            "DATETIME" => ValueType::DateTime,
            "UIDREF" => ValueType::UidRef,
            "COMPOSITE" => ValueType::Composite,
            "IMAGE" => ValueType::Image,
            "WAVEFORM" => ValueType::Waveform,
            "SCOORD" => ValueType::Scoord,
            "SCOORD3D" => ValueType::Scoord3D,
            "TCOORD" => ValueType::Tcoord,
            "TABLE" => ValueType::Table,
            _ => return None,
        })
    }
}

/// The 7 relationship types (PS3.3 C.18.1); a root item carries none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Relationship {
    /// CONTAINS: the target is a child of this item.
    Contains,
    /// HAS PROPERTIES: the target item describes properties of this one.
    HasProperties,
    /// INFERRED FROM: the target is evidence this item was inferred from.
    InferredFrom,
    /// SELECTED FROM: the target is the object this item selects a region in.
    SelectedFrom,
    /// HAS OBS CONTEXT: the target gives observation context, such as the observer.
    HasObsContext,
    /// HAS ACQ CONTEXT: the target gives acquisition context.
    HasAcqContext,
    /// HAS CONCEPT MOD: the target modifies this item's concept name.
    HasConceptMod,
}

impl Relationship {
    /// The DICOM CS text of this relationship (for example `CONTAINS`).
    pub fn as_str(self) -> &'static str {
        match self {
            Relationship::Contains => "CONTAINS",
            Relationship::HasProperties => "HAS PROPERTIES",
            Relationship::InferredFrom => "INFERRED FROM",
            Relationship::SelectedFrom => "SELECTED FROM",
            Relationship::HasObsContext => "HAS OBS CONTEXT",
            Relationship::HasAcqContext => "HAS ACQ CONTEXT",
            Relationship::HasConceptMod => "HAS CONCEPT MOD",
        }
    }

    /// Parses a RelationshipType CS text; `None` for an unknown name.
    pub fn parse(text: &str) -> Option<Relationship> {
        Some(match text.trim() {
            "CONTAINS" => Relationship::Contains,
            "HAS PROPERTIES" => Relationship::HasProperties,
            "INFERRED FROM" => Relationship::InferredFrom,
            "SELECTED FROM" => Relationship::SelectedFrom,
            "HAS OBS CONTEXT" => Relationship::HasObsContext,
            "HAS ACQ CONTEXT" => Relationship::HasAcqContext,
            "HAS CONCEPT MOD" => Relationship::HasConceptMod,
            _ => return None,
        })
    }
}

/// The 2D graphic types of a SCOORD item (PS3.3 C.18.6.1.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GraphicType {
    /// POINT: a single (column,row) pair.
    Point,
    /// MULTIPOINT: one or more unordered points.
    Multipoint,
    /// POLYLINE: an open path through the points.
    Polyline,
    /// CIRCLE: a circle given by two points.
    Circle,
    /// ELLIPSE: an ellipse given by four points.
    Ellipse,
}

impl GraphicType {
    /// The DICOM CS text of this graphic type.
    pub fn as_str(self) -> &'static str {
        match self {
            GraphicType::Point => "POINT",
            GraphicType::Multipoint => "MULTIPOINT",
            GraphicType::Polyline => "POLYLINE",
            GraphicType::Circle => "CIRCLE",
            GraphicType::Ellipse => "ELLIPSE",
        }
    }

    /// Parses a GraphicType CS text; `None` for an unknown name.
    pub fn parse(text: &str) -> Option<GraphicType> {
        Some(match text.trim() {
            "POINT" => GraphicType::Point,
            "MULTIPOINT" => GraphicType::Multipoint,
            "POLYLINE" => GraphicType::Polyline,
            "CIRCLE" => GraphicType::Circle,
            "ELLIPSE" => GraphicType::Ellipse,
            _ => return None,
        })
    }

    /// How many (column,row) pairs this type requires (C.18.6.1.2).
    pub(crate) fn point_range(self) -> (usize, Option<usize>) {
        match self {
            GraphicType::Point => (1, Some(1)),
            GraphicType::Multipoint => (1, None),
            GraphicType::Polyline => (2, None),
            GraphicType::Circle => (2, Some(2)),
            GraphicType::Ellipse => (4, Some(4)),
        }
    }
}

/// The 3D graphic types of a SCOORD3D item (PS3.3 C.18.9.1.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GraphicType3D {
    /// POINT: a single (x,y,z) triplet.
    Point,
    /// MULTIPOINT: one or more unordered 3D points.
    Multipoint,
    /// POLYLINE: an open 3D path through the points.
    Polyline,
    /// POLYGON: a closed 3D path whose first and last vertex coincide.
    Polygon,
    /// ELLIPSE: an ellipse in 3D space given by four points.
    Ellipse,
    /// ELLIPSOID: an ellipsoid given by six points.
    Ellipsoid,
}

impl GraphicType3D {
    /// The DICOM CS text of this graphic type.
    pub fn as_str(self) -> &'static str {
        match self {
            GraphicType3D::Point => "POINT",
            GraphicType3D::Multipoint => "MULTIPOINT",
            GraphicType3D::Polyline => "POLYLINE",
            GraphicType3D::Polygon => "POLYGON",
            GraphicType3D::Ellipse => "ELLIPSE",
            GraphicType3D::Ellipsoid => "ELLIPSOID",
        }
    }

    /// Parses a GraphicType CS text as a 3D graphic type; `None` when unknown.
    pub fn parse(text: &str) -> Option<GraphicType3D> {
        Some(match text.trim() {
            "POINT" => GraphicType3D::Point,
            "MULTIPOINT" => GraphicType3D::Multipoint,
            "POLYLINE" => GraphicType3D::Polyline,
            "POLYGON" => GraphicType3D::Polygon,
            "ELLIPSE" => GraphicType3D::Ellipse,
            "ELLIPSOID" => GraphicType3D::Ellipsoid,
            _ => return None,
        })
    }

    /// How many (x,y,z) triplets this type requires (C.18.9.1.2).
    pub(crate) fn point_range(self) -> (usize, Option<usize>) {
        match self {
            GraphicType3D::Point => (1, Some(1)),
            GraphicType3D::Multipoint => (1, None),
            GraphicType3D::Polyline => (2, None),
            GraphicType3D::Polygon => (3, None),
            GraphicType3D::Ellipse => (4, Some(4)),
            GraphicType3D::Ellipsoid => (6, Some(6)),
        }
    }
}

/// Pixel Origin Interpretation (0048,0301) of a SCOORD item (PS3.3
/// Table C.18.6-1): whether the Graphic Data values are relative to the
/// individual frame pixel origin or to the total pixel matrix (tiled volume).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelOriginInterpretation {
    /// FRAME: relative to the individual Frame pixel origin.
    Frame,
    /// VOLUME: relative to the Total Pixel Matrix origin.
    Volume,
}

impl PixelOriginInterpretation {
    /// The DICOM CS text of this value (for example `FRAME`).
    pub fn as_str(self) -> &'static str {
        match self {
            PixelOriginInterpretation::Frame => "FRAME",
            PixelOriginInterpretation::Volume => "VOLUME",
        }
    }

    /// Parses a Pixel Origin Interpretation CS text; `None` when unknown.
    pub fn parse(text: &str) -> Option<PixelOriginInterpretation> {
        Some(match text.trim() {
            "FRAME" => PixelOriginInterpretation::Frame,
            "VOLUME" => PixelOriginInterpretation::Volume,
            _ => return None,
        })
    }
}

/// The temporal extent of a TCOORD item (PS3.3 C.18.7.1.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TemporalRangeType {
    /// POINT: one temporal position.
    Point,
    /// MULTIPOINT: one or more temporal positions.
    Multipoint,
    /// SEGMENT: two positions bounding a single interval.
    Segment,
    /// MULTISEGMENT: an even list of positions bounding several intervals.
    Multisegment,
    /// BEGIN: the beginning of the data.
    Begin,
    /// END: the end of the data.
    End,
}

impl TemporalRangeType {
    /// The DICOM CS text of this temporal range type.
    pub fn as_str(self) -> &'static str {
        match self {
            TemporalRangeType::Point => "POINT",
            TemporalRangeType::Multipoint => "MULTIPOINT",
            TemporalRangeType::Segment => "SEGMENT",
            TemporalRangeType::Multisegment => "MULTISEGMENT",
            TemporalRangeType::Begin => "BEGIN",
            TemporalRangeType::End => "END",
        }
    }

    /// Parses a TemporalRangeType CS text; `None` for an unknown name.
    pub fn parse(text: &str) -> Option<TemporalRangeType> {
        Some(match text.trim() {
            "POINT" => TemporalRangeType::Point,
            "MULTIPOINT" => TemporalRangeType::Multipoint,
            "SEGMENT" => TemporalRangeType::Segment,
            "MULTISEGMENT" => TemporalRangeType::Multisegment,
            "BEGIN" => TemporalRangeType::Begin,
            "END" => TemporalRangeType::End,
            _ => return None,
        })
    }

    /// How many temporal points this range type requires (C.18.7.1.1).
    fn point_range(self) -> (usize, Option<usize>) {
        match self {
            TemporalRangeType::Point | TemporalRangeType::Begin | TemporalRangeType::End => {
                (1, Some(1))
            }
            TemporalRangeType::Segment => (2, Some(2)),
            TemporalRangeType::Multipoint => (1, None),
            TemporalRangeType::Multisegment => (2, None),
        }
    }
}

/// Narrows a numeric value read from a binary element to an unsigned integer.
/// A non-integral, negative or out-of-range value is corrupt data, not a value
/// to wrap.
fn unsigned<T: TryFrom<u32>>(value: f64) -> Option<T> {
    if value.is_finite() && value >= 0.0 && value.fract() == 0.0 && value <= u32::MAX as f64 {
        T::try_from(value as u32).ok()
    } else {
        None
    }
}

/// Whether a coordinate survives the f32 round trip the FL writer performs. A
/// value that overflows f32, or is NaN/infinity, has no FL form.
fn fits_f32(value: f64) -> bool {
    (value as f32).is_finite()
}

/// Checks a point count against the type's requirement.
pub(crate) fn check_count(
    kind: &str,
    count: usize,
    (min, max): (usize, Option<usize>),
) -> Result<(), Error> {
    let fits = count >= min && max.is_none_or(|max| count <= max);
    if fits {
        return Ok(());
    }
    let expected = match max {
        Some(max) if max == min => format!("exactly {min}"),
        Some(max) => format!("{min} to {max}"),
        None => format!("at least {min}"),
    };
    Err(Error::Data(DataError::Other {
        message: format!("{kind} needs {expected} points, got {count}"),
    }))
}

/// A SCOORD value: the graphic type plus (column,row) pairs (PS3.3 C.18.6).
#[derive(Debug, Clone, PartialEq)]
pub struct SpatialCoordinates {
    /// GraphicType: how `points` are interpreted.
    pub graphic_type: GraphicType,
    /// GraphicData (column,row) pairs, in image pixel coordinates.
    pub points: Vec<(f64, f64)>,
    /// (0048,0301) Pixel Origin Interpretation, Type 1C for tiled images.
    pub pixel_origin_interpretation: Option<PixelOriginInterpretation>,
}

impl SpatialCoordinates {
    /// Validates the point count and that every coordinate is finite: FL has no
    /// form for NaN or infinity (C.18.6.1.2).
    pub fn new(graphic_type: GraphicType, points: &[(f64, f64)]) -> Result<Self, Error> {
        check_count("SCOORD", points.len(), graphic_type.point_range())?;
        // FL cannot hold a value that overflows f32, nor NaN/infinity, so reject
        // a coordinate the writer would silently turn into infinity (C.18.6.1.2)
        if points
            .iter()
            .any(|(column, row)| !fits_f32(*column) || !fits_f32(*row))
        {
            return Err(Error::Data(DataError::Other {
                message: "SCOORD coordinates must be finite".into(),
            }));
        }
        Ok(SpatialCoordinates {
            graphic_type,
            points: points.to_vec(),
            pixel_origin_interpretation: None,
        })
    }

    /// Sets the optional Pixel Origin Interpretation (0048,0301).
    pub fn with_pixel_origin_interpretation(
        mut self,
        interpretation: PixelOriginInterpretation,
    ) -> Self {
        self.pixel_origin_interpretation = Some(interpretation);
        self
    }
}

/// A SCOORD3D value: the graphic type, (x,y,z) triplets and their frame of
/// reference (PS3.3 C.18.9).
#[derive(Debug, Clone, PartialEq)]
pub struct SpatialCoordinates3D {
    /// GraphicType: how `points` are interpreted.
    pub graphic_type: GraphicType3D,
    /// GraphicData (x,y,z) triplets in the referenced frame of reference.
    pub points: Vec<(f64, f64, f64)>,
    /// (3006,0024) Referenced Frame of Reference UID, Type 1 in C.18.9.
    pub frame_of_reference_uid: String,
}

impl SpatialCoordinates3D {
    /// Validates the point count and, for POLYGON, that the first and last
    /// vertices are the same (C.18.9.1.2).
    pub fn new(
        graphic_type: GraphicType3D,
        points: &[(f64, f64, f64)],
        frame_of_reference_uid: impl Into<String>,
    ) -> Result<Self, Error> {
        check_count("SCOORD3D", points.len(), graphic_type.point_range())?;
        if points
            .iter()
            .any(|(x, y, z)| !fits_f32(*x) || !fits_f32(*y) || !fits_f32(*z))
        {
            return Err(Error::Data(DataError::Other {
                message: "SCOORD3D coordinates must be finite".into(),
            }));
        }
        let frame_of_reference_uid = frame_of_reference_uid.into();
        if !crate::model::uid::Uid::is_valid(&frame_of_reference_uid) {
            return Err(Error::Data(DataError::Other {
                message: "SCOORD3D needs a Referenced Frame of Reference UID".into(),
            }));
        }
        if graphic_type == GraphicType3D::Polygon && points.first() != points.last() {
            return Err(Error::Data(DataError::Other {
                message: "SCOORD3D POLYGON needs the first and last vertices to be the same".into(),
            }));
        }
        Ok(SpatialCoordinates3D {
            graphic_type,
            points: points.to_vec(),
            frame_of_reference_uid,
        })
    }
}

/// The temporal points of a TCOORD item (PS3.3 C.18.7); exactly one form.
#[derive(Debug, Clone, PartialEq)]
pub enum TemporalRange {
    /// (0040,A132) ReferencedSamplePositions, 1-based.
    SamplePositions(Vec<u32>),
    /// (0040,A138) ReferencedTimeOffsets, seconds after the start of the data.
    TimeOffsets(Vec<f64>),
    /// (0040,A13A) ReferencedDateTime.
    DateTimes(Vec<String>),
}

impl TemporalRange {
    /// The number of temporal points the range holds.
    pub fn len(&self) -> usize {
        match self {
            TemporalRange::SamplePositions(values) => values.len(),
            TemporalRange::TimeOffsets(values) => values.len(),
            TemporalRange::DateTimes(values) => values.len(),
        }
    }

    /// True when the range holds no temporal points.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// A TCOORD value: the temporal range type plus its points (PS3.3 C.18.7).
#[derive(Debug, Clone, PartialEq)]
pub struct TemporalCoordinates {
    /// TemporalRangeType: how `range` is interpreted.
    pub range_type: TemporalRangeType,
    /// The referenced sample positions, time offsets or date-times.
    pub range: TemporalRange,
}

impl TemporalCoordinates {
    /// Validates the point count, the even MULTISEGMENT count, finite time
    /// offsets and the DT values.
    pub fn new(range_type: TemporalRangeType, range: TemporalRange) -> Result<Self, Error> {
        check_count("TCOORD", range.len(), range_type.point_range())?;
        if range_type == TemporalRangeType::Multisegment && !range.len().is_multiple_of(2) {
            return Err(Error::Data(DataError::Other {
                message: format!(
                    "TCOORD MULTISEGMENT needs an even number of points, got {}",
                    range.len()
                ),
            }));
        }
        match &range {
            // DS has no form for NaN or infinity
            TemporalRange::TimeOffsets(values) => {
                if values.iter().any(|value| !value.is_finite()) {
                    return Err(Error::Data(DataError::Other {
                        message: "TCOORD time offsets must be finite".into(),
                    }));
                }
            }
            TemporalRange::DateTimes(values) => {
                for value in values {
                    crate::validation::validate_stored_temporal(Vr::Dt, value).map_err(
                        |message| {
                            Error::Data(DataError::Other {
                                message: format!("invalid TCOORD Referenced DateTime: {message}"),
                            })
                        },
                    )?;
                }
            }
            TemporalRange::SamplePositions(values) => {
                if values.contains(&0) {
                    return Err(Error::Data(DataError::Other {
                        message: "TCOORD sample positions are 1-based".into(),
                    }));
                }
            }
        }
        Ok(TemporalCoordinates { range_type, range })
    }
}

/// The typed value of a content item (PS3.3 C.18.1): one variant per ValueType.
#[derive(Debug, Clone, PartialEq)]
pub enum ContentValue {
    /// A CONTAINER item; read its children with [`ContentItem::children`].
    Container,
    /// TEXT: the free-text value.
    Text(String),
    /// CODE: the coded concept.
    Code(CodeItem),
    /// NUM: the numeric measurement with its units.
    Num(MeasuredValue),
    /// PNAME: the person name.
    PersonName(String),
    /// DATE: the DICOM date string.
    Date(String),
    /// TIME: the DICOM time string.
    Time(String),
    /// DATETIME: the DICOM date-time string.
    DateTime(String),
    /// UIDREF: the UID string.
    UidRef(String),
    /// COMPOSITE / IMAGE: the referenced SOP instances.
    References(Vec<ReferencedSop>),
    /// WAVEFORM: the referenced SOP instances and their (multiplex group,
    /// channel) pairs; an empty list means every channel.
    Waveform {
        /// The referenced waveform SOP instances.
        references: Vec<ReferencedSop>,
        /// The (multiplex group, channel) pairs to select; empty selects all.
        channels: Vec<(u16, u16)>,
    },
    /// SCOORD: 2D coordinates in an image.
    Scoord(SpatialCoordinates),
    /// SCOORD3D: 3D coordinates and their frame of reference.
    Scoord3D(SpatialCoordinates3D),
    /// TCOORD: temporal coordinates.
    Tcoord(TemporalCoordinates),
    /// TABLE: the tabulated values sequence item (PS3.3 C.18.10).
    Table(TableValue),
}

/// A TABLE value: the single item of the Tabulated Values Sequence
/// (PS3.3 Table C.18.10-1).
///
/// The item is kept whole so the optional Table Row/Column Definition
/// Sequences and every cell attribute round-trip unchanged. It carries
/// NumberOfTableRows (0040,A802), NumberOfTableColumns (0040,A803) and the
/// Type 1 Cell Values Sequence (0040,A808).
#[derive(Debug, Clone, PartialEq)]
pub struct TableValue {
    tabulated: Dataset,
}

impl TableValue {
    /// Builds a TABLE value from its dimensions and populated cells.
    ///
    /// Rows and columns must be positive and at least one cell item is
    /// required (Cell Values Sequence is Type 1 with one or more items).
    pub fn new(rows: u32, columns: u32, cell_values: Vec<Dataset>) -> Result<Self, Error> {
        let mut tabulated = Dataset::new();
        tabulated.insert_value_with_vr(tags::NUMBER_OF_TABLE_ROWS, Vr::Ul, rows);
        tabulated.insert_value_with_vr(tags::NUMBER_OF_TABLE_COLUMNS, Vr::Ul, columns);
        let sequence = tabulated.insert_sequence(tags::CELL_VALUES_SEQUENCE);
        for cell in cell_values {
            sequence.push(cell);
        }
        let value = TableValue { tabulated };
        value.validate()?;
        Ok(value)
    }

    /// The number of rows in the table (0040,A802).
    pub fn rows(&self) -> u32 {
        // `new` and `read_from` validate the Type 1 value, so the fallback is
        // unreachable for a constructed value.
        self.tabulated
            .get_at::<u32>(tags::NUMBER_OF_TABLE_ROWS, 0)
            .unwrap_or_default()
    }

    /// The number of columns in the table (0040,A803).
    pub fn columns(&self) -> u32 {
        self.tabulated
            .get_at::<u32>(tags::NUMBER_OF_TABLE_COLUMNS, 0)
            .unwrap_or_default()
    }

    /// The Cell Values Sequence (0040,A808) items.
    pub fn cell_values(&self) -> &[Dataset] {
        self.tabulated
            .try_get_sequence(tags::CELL_VALUES_SEQUENCE)
            .map(|sequence| sequence.items())
            .unwrap_or_default()
    }

    /// The backing Tabulated Values Sequence item, for definitions and cell
    /// attributes beyond the typed accessors.
    pub fn dataset(&self) -> &Dataset {
        &self.tabulated
    }

    /// Reads a TABLE value from one Tabulated Values Sequence item.
    pub fn read_from(tabulated: &Dataset) -> Result<Self, Error> {
        let value = TableValue {
            tabulated: tabulated.clone(),
        };
        value.validate()?;
        Ok(value)
    }

    /// Checks the Type 1 attributes of Table C.18.10-1.
    fn validate(&self) -> Result<(), Error> {
        let rows = self.dimension(tags::NUMBER_OF_TABLE_ROWS, "NumberOfTableRows")?;
        let columns = self.dimension(tags::NUMBER_OF_TABLE_COLUMNS, "NumberOfTableColumns")?;
        let cells = self
            .tabulated
            .try_get_sequence(tags::CELL_VALUES_SEQUENCE)
            .ok_or_else(|| {
                Error::Data(DataError::Other {
                    message: "TABLE value lacks CellValuesSequence".into(),
                })
            })?;
        if cells.items().is_empty() {
            return Err(Error::Data(DataError::Other {
                message: "TABLE CellValuesSequence must hold at least one item".into(),
            }));
        }
        for (index, cell) in cells.items().iter().enumerate() {
            self.validate_cell(cell, index, rows, columns)?;
        }
        Ok(())
    }

    fn validate_cell(
        &self,
        cell: &Dataset,
        index: usize,
        rows: u32,
        columns: u32,
    ) -> Result<(), Error> {
        let position = |tag: crate::model::tag::Tag, name: &str, limit: u32| -> Result<(), Error> {
            let element = cell.get_element(&tag).map_err(|_| {
                invalid_table(format!(
                    "TABLE cell {index} lacks {name} (PS3.3 Table C.18.10-1)"
                ))
            })?;
            if element.vr() != Vr::Ul {
                return Err(invalid_table(format!(
                    "TABLE cell {index} {name} must be UL"
                )));
            }
            if cell.value_count(&tag)? != 1 {
                return Err(invalid_table(format!(
                    "TABLE cell {index} {name} must have a single value"
                )));
            }
            let value = cell.get_at::<u32>(&tag, 0)?;
            if value == 0 || value > limit {
                return Err(invalid_table(format!(
                    "TABLE cell {index} {name} {value} is outside 1..={limit}"
                )));
            }
            Ok(())
        };
        position(tags::TABLE_ROW_NUMBER, "TableRowNumber", rows)?;
        position(tags::TABLE_COLUMN_NUMBER, "TableColumnNumber", columns)?;
        let selector_vr_element = cell
            .get_element(&crate::model::tag::Tag::SELECTOR_ATTRIBUTE_VR)
            .map_err(|_| {
                invalid_table(format!(
                    "TABLE cell {index} lacks SelectorAttributeVR (PS3.3 Table C.18.10-1)"
                ))
            })?;
        if selector_vr_element.vr() != Vr::Cs {
            return Err(invalid_table(format!(
                "TABLE cell {index} SelectorAttributeVR must be CS"
            )));
        }
        if cell.value_count(&crate::model::tag::Tag::SELECTOR_ATTRIBUTE_VR)? != 1 {
            return Err(invalid_table(format!(
                "TABLE cell {index} SelectorAttributeVR must be single-valued"
            )));
        }
        let selector_vr_text = cell
            .try_get_str(crate::model::tag::Tag::SELECTOR_ATTRIBUTE_VR)
            .unwrap_or_default();
        let selector_vr_text = selector_vr_text.trim();
        let code = selector_vr_text.as_bytes();
        let selector_vr = if code.len() == 2 {
            Vr::try_parse(&[code[0], code[1]])
        } else {
            None
        }
        .ok_or_else(|| {
            invalid_table(format!(
                "TABLE cell {index} SelectorAttributeVR `{selector_vr_text}` is not a VR code"
            ))
        })?;
        let has_selector_value = cell.items().any(|item| {
            let tag = item.tag();
            tag.group() == 0x0072
                && (0x005E..=0x0083).contains(&tag.element())
                && item.vr() == selector_vr
                && !item.is_empty_value()
        });
        if !has_selector_value {
            return Err(invalid_table(format!(
                "TABLE cell {index} lacks a non-empty selector value matching {selector_vr_text}"
            )));
        }
        Ok(())
    }

    /// Validates one Type 1 table dimension (UL, single value, at least 1).
    fn dimension(&self, tag: crate::model::tag::Tag, name: &str) -> Result<u32, Error> {
        let element = self.tabulated.get_element(&tag).map_err(|_| {
            Error::Data(DataError::Other {
                message: format!("TABLE value lacks {name}"),
            })
        })?;
        if element.vr() != Vr::Ul {
            return Err(Error::Data(DataError::Other {
                message: format!("TABLE {name} must be UL"),
            }));
        }
        if self.tabulated.value_count(&tag)? != 1 {
            return Err(Error::Data(DataError::Other {
                message: format!("TABLE {name} must have a single value"),
            }));
        }
        let value = self.tabulated.get_at::<u32>(&tag, 0)?;
        if value == 0 {
            return Err(Error::Data(DataError::Other {
                message: format!("TABLE {name} must be at least 1"),
            }));
        }
        Ok(value)
    }
}

fn invalid_table(message: String) -> Error {
    Error::Data(DataError::Other { message })
}

/// A NUM measured value: a numeric value plus its measurement units.
#[derive(Debug, Clone, PartialEq)]
pub struct MeasuredValue {
    /// The measured number.
    pub value: f64,
    /// The units code (MeasurementUnitsCodeSequence).
    pub units: CodeItem,
}

impl MeasuredValue {
    /// Builds a measured value from its number and units.
    pub fn new(value: f64, units: CodeItem) -> Self {
        MeasuredValue { value, units }
    }

    /// The DS text of [`value`](Self::value) (PS3.5 §6.2: at most 16 bytes).
    ///
    /// Uses the crate's DS formatter (the one `IntoElement for f64` uses), so
    /// the result is always a legal DS of at most 16 characters — values that
    /// need more are demoted to 10 significant digits, as fo-dicom's
    /// `ToDecimalString` does. A non-finite value has no DS form at all and is
    /// rejected rather than written.
    pub fn numeric_value_text(&self) -> Result<String, Error> {
        if !self.value.is_finite() {
            return Err(no_ds_form(self.value, "it is not a finite number"));
        }
        Ok(crate::model::person_name::format_ds(self.value))
    }

    /// Writes NumericValue (DS) and MeasurementUnitsCodeSequence into `dataset`
    /// (the item of a MeasuredValueSequence).
    pub fn write_into(&self, dataset: &mut Dataset) -> Result<(), Error> {
        let text = self.numeric_value_text()?;
        dataset.insert_str(tags::NUMERIC_VALUE, Vr::Ds, text);
        let mut units = Dataset::new();
        self.units.write_into(&mut units);
        dataset
            .insert_sequence(tags::MEASUREMENT_UNITS_CODE_SEQUENCE)
            .push(units);
        Ok(())
    }

    /// Reads a measured value from a MeasuredValueSequence item.
    pub fn read_from(dataset: &Dataset) -> Result<Self, Error> {
        let text = dataset.try_get_str(tags::NUMERIC_VALUE).ok_or_else(|| {
            Error::Data(DataError::Other {
                message: "measured value lacks NumericValue".into(),
            })
        })?;
        let value = text.trim().parse::<f64>().map_err(|_| {
            Error::Data(DataError::Other {
                message: format!("numeric value `{text}` is not a number"),
            })
        })?;
        let units = dataset
            .try_get_sequence(tags::MEASUREMENT_UNITS_CODE_SEQUENCE)
            .and_then(|sequence| sequence.items().first())
            .and_then(|item| CodeItem::read_from(item).ok())
            .ok_or_else(|| {
                Error::Data(DataError::Other {
                    message: "measured value lacks units".into(),
                })
            })?;
        Ok(MeasuredValue { value, units })
    }
}

/// The error for a numeric value with no legal DS form.
fn no_ds_form(value: f64, why: &str) -> Error {
    Error::Data(DataError::Other {
        message: format!("numeric value {value} has no DS form within 16 characters: {why}"),
    })
}

/// A reference to a SOP instance (COMPOSITE / IMAGE content items).
///
/// The Image Reference Macro (PS3.3 C.18.4) additionally carries Referenced
/// Frame Number (0008,1160, IS, 1-n) and Referenced Segment Number (0062,000B,
/// US, 1-n), both Type 1C. They are empty when absent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReferencedSop {
    /// ReferencedSOPClassUID of the referenced instance.
    pub class_uid: String,
    /// ReferencedSOPInstanceUID of the referenced instance.
    pub instance_uid: String,
    /// (0008,1160) 1-based frame numbers the reference applies to; empty when
    /// the reference applies to the whole instance (or is not a frame limit).
    pub referenced_frame_numbers: Vec<u32>,
    /// (0062,000B) segment numbers the reference applies to; empty when absent.
    pub referenced_segment_numbers: Vec<u16>,
}

impl ReferencedSop {
    /// Builds a reference from a SOP class UID and a SOP instance UID.
    pub fn new(class_uid: impl Into<String>, instance_uid: impl Into<String>) -> Self {
        ReferencedSop {
            class_uid: class_uid.into(),
            instance_uid: instance_uid.into(),
            referenced_frame_numbers: Vec::new(),
            referenced_segment_numbers: Vec::new(),
        }
    }

    /// Sets the Referenced Frame Number list (0008,1160). Frame numbers are
    /// 1-based; a zero is rejected when the reference is validated or read.
    pub fn with_referenced_frame_numbers(mut self, frames: impl Into<Vec<u32>>) -> Self {
        self.referenced_frame_numbers = frames.into();
        self
    }

    /// Sets the Referenced Segment Number list (0062,000B).
    pub fn with_referenced_segment_numbers(mut self, segments: impl Into<Vec<u16>>) -> Self {
        self.referenced_segment_numbers = segments.into();
        self
    }

    /// Validates the reference: both UIDs must be legal UIDs and frame/segment
    /// numbers must be 1-based (PS3.3 C.18.4).
    pub fn validate(&self) -> Result<(), Error> {
        if !crate::model::uid::Uid::is_valid(&self.class_uid) {
            return Err(Error::Data(DataError::Other {
                message: format!(
                    "ReferencedSOPClassUID `{}` is not a valid UID",
                    self.class_uid
                ),
            }));
        }
        if !crate::model::uid::Uid::is_valid(&self.instance_uid) {
            return Err(Error::Data(DataError::Other {
                message: format!(
                    "ReferencedSOPInstanceUID `{}` is not a valid UID",
                    self.instance_uid
                ),
            }));
        }
        if let Some(frame) = self
            .referenced_frame_numbers
            .iter()
            .find(|frame| **frame == 0)
        {
            return Err(Error::Data(DataError::Other {
                message: format!("Referenced Frame Number {frame} is not 1-based"),
            }));
        }
        if let Some(segment) = self
            .referenced_segment_numbers
            .iter()
            .find(|segment| **segment == 0)
        {
            return Err(Error::Data(DataError::Other {
                message: format!("Referenced Segment Number {segment} is not 1-based"),
            }));
        }
        Ok(())
    }

    /// Validates the reference before writing its attributes.
    pub fn try_write_into(&self, dataset: &mut Dataset) -> Result<(), Error> {
        self.validate()?;
        self.write_into(dataset);
        Ok(())
    }

    /// Writes ReferencedSOPClassUID / ReferencedSOPInstanceUID into `dataset`
    /// (an item of a ReferencedSOPSequence), plus the frame/segment numbers
    /// when present.
    pub fn write_into(&self, dataset: &mut Dataset) {
        dataset.insert_str(
            tags::REFERENCED_SOP_CLASS_UID,
            Vr::Ui,
            self.class_uid.as_str(),
        );
        dataset.insert_str(
            tags::REFERENCED_SOP_INSTANCE_UID,
            Vr::Ui,
            self.instance_uid.as_str(),
        );
        if !self.referenced_frame_numbers.is_empty() {
            let text = self
                .referenced_frame_numbers
                .iter()
                .map(u32::to_string)
                .collect::<Vec<_>>()
                .join("\\");
            dataset.insert_str(tags::REFERENCED_FRAME_NUMBER, Vr::Is, text);
        }
        if !self.referenced_segment_numbers.is_empty() {
            let bytes = self
                .referenced_segment_numbers
                .iter()
                .flat_map(|segment| segment.to_ne_bytes())
                .collect::<Vec<_>>();
            insert_bytes(dataset, tags::REFERENCED_SEGMENT_NUMBER, Vr::Us, bytes);
        }
    }

    /// Reads a reference from a ReferencedSOPSequence item.
    pub fn read_from(dataset: &Dataset) -> Result<Self, Error> {
        let class_uid = dataset
            .try_get_str(tags::REFERENCED_SOP_CLASS_UID)
            .ok_or_else(|| {
                Error::Data(DataError::Other {
                    message: "reference lacks ReferencedSOPClassUID".into(),
                })
            })?;
        let instance_uid = dataset
            .try_get_str(tags::REFERENCED_SOP_INSTANCE_UID)
            .ok_or_else(|| {
                Error::Data(DataError::Other {
                    message: "reference lacks ReferencedSOPInstanceUID".into(),
                })
            })?;
        let referenced_frame_numbers = if dataset.contains(&tags::REFERENCED_FRAME_NUMBER) {
            let element = dataset.get_element(tags::REFERENCED_FRAME_NUMBER)?;
            if element.vr() != Vr::Is {
                return Err(Error::Data(DataError::Other {
                    message: "Referenced Frame Number (0008,1160) must be IS".into(),
                }));
            }
            let text = dataset
                .try_get_str(tags::REFERENCED_FRAME_NUMBER)
                .ok_or_else(|| {
                    Error::Data(DataError::Other {
                        message: "Referenced Frame Number has no value".into(),
                    })
                })?;
            parse_frame_numbers(&text)?
        } else {
            Vec::new()
        };
        let referenced_segment_numbers = if dataset.contains(&tags::REFERENCED_SEGMENT_NUMBER) {
            let element = dataset.get_element(tags::REFERENCED_SEGMENT_NUMBER)?;
            if element.vr() != Vr::Us {
                return Err(Error::Data(DataError::Other {
                    message: "Referenced Segment Number (0062,000B) must be US".into(),
                }));
            }
            let count = dataset.value_count(tags::REFERENCED_SEGMENT_NUMBER)?;
            if count == 0 {
                return Err(Error::Data(DataError::Other {
                    message: "Referenced Segment Number has no value".into(),
                }));
            }
            (0..count)
                .map(|index| dataset.get_at::<u16>(tags::REFERENCED_SEGMENT_NUMBER, index))
                .collect::<Result<Vec<u16>, Error>>()?
        } else {
            Vec::new()
        };
        let reference = ReferencedSop {
            class_uid: class_uid.trim().to_string(),
            instance_uid: instance_uid.trim().to_string(),
            referenced_frame_numbers,
            referenced_segment_numbers,
        };
        reference.validate()?;
        Ok(reference)
    }
}

/// Parses a `\`-separated list of 1-based frame numbers (IS, VM 1-n).
fn parse_frame_numbers(text: &str) -> Result<Vec<u32>, Error> {
    let mut frames = Vec::new();
    for part in text.split('\\') {
        let frame = part
            .trim()
            .parse::<u32>()
            .ok()
            .filter(|frame| *frame >= 1)
            .ok_or_else(|| {
                Error::Data(DataError::Other {
                    message: format!("invalid Referenced Frame Number `{part}`"),
                })
            })?;
        frames.push(frame);
    }
    Ok(frames)
}

/// A waveform reference and its channel selection (empty means all channels).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaveformReference {
    /// The referenced waveform SOP instance.
    pub reference: ReferencedSop,
    /// The (multiplex group, channel) pairs; empty means every channel.
    pub channels: Vec<(u16, u16)>,
}

/// One content item: the tagged dataset plus its typed value.
#[derive(Debug, Clone)]
pub struct ContentItem {
    dataset: Dataset,
}

impl ContentItem {
    /// Starts a container with a concept name.
    ///
    /// ContinuityOfContent is Type 1 for a CONTAINER, so an absent value is
    /// written as `SEPARATE` (fo-dicom's default) rather than left missing.
    pub fn container(
        concept_name: CodeItem,
        relationship: Option<Relationship>,
        continuity: Option<&str>,
    ) -> Self {
        let mut item = Self::base(concept_name, ValueType::Container, relationship);
        item.dataset.insert_str(
            tags::CONTINUITY_OF_CONTENT,
            Vr::Cs,
            continuity.unwrap_or("SEPARATE"),
        );
        item
    }

    /// A TEXT value.
    pub fn text(
        concept_name: CodeItem,
        relationship: Relationship,
        text: impl Into<String>,
    ) -> Self {
        let mut item = Self::base(concept_name, ValueType::Text, Some(relationship));
        item.dataset.insert_str(tags::TEXT_VALUE, Vr::Ut, text);
        item
    }

    /// A CODE value: the code is written as a ConceptCodeSequence item.
    pub fn code(concept_name: CodeItem, relationship: Relationship, code: CodeItem) -> Self {
        let mut item = Self::base(concept_name, ValueType::Code, Some(relationship));
        let mut coded = Dataset::new();
        code.write_into(&mut coded);
        item.dataset
            .insert_sequence(tags::CONCEPT_CODE_SEQUENCE)
            .push(coded);
        item
    }

    /// A PNAME value.
    pub fn person_name(
        concept_name: CodeItem,
        relationship: Relationship,
        name: impl Into<String>,
    ) -> Self {
        let mut item = Self::base(concept_name, ValueType::PersonName, Some(relationship));
        item.dataset.insert_str(tags::PERSON_NAME, Vr::Pn, name);
        item
    }

    /// A DATETIME value.
    pub fn date_time(
        concept_name: CodeItem,
        relationship: Relationship,
        value: impl Into<String>,
    ) -> Self {
        let mut item = Self::base(concept_name, ValueType::DateTime, Some(relationship));
        item.dataset.insert_str(tags::DATE_TIME, Vr::Dt, value);
        item
    }

    /// A DATE value.
    pub fn date(
        concept_name: CodeItem,
        relationship: Relationship,
        value: impl Into<String>,
    ) -> Self {
        let mut item = Self::base(concept_name, ValueType::Date, Some(relationship));
        item.dataset.insert_str(tags::DATE, Vr::Da, value);
        item
    }

    /// A TIME value.
    pub fn time(
        concept_name: CodeItem,
        relationship: Relationship,
        value: impl Into<String>,
    ) -> Self {
        let mut item = Self::base(concept_name, ValueType::Time, Some(relationship));
        item.dataset.insert_str(tags::TIME, Vr::Tm, value);
        item
    }

    /// A UIDREF value.
    pub fn uid_ref(
        concept_name: CodeItem,
        relationship: Relationship,
        uid: impl Into<String>,
    ) -> Self {
        let mut item = Self::base(concept_name, ValueType::UidRef, Some(relationship));
        item.dataset.insert_str(tags::UID, Vr::Ui, uid);
        item
    }

    /// A NUM value: one MeasuredValueSequence item.
    ///
    /// Fails when the value has no legal DS form (see
    /// [`MeasuredValue::numeric_value_text`]).
    pub fn num(
        concept_name: CodeItem,
        relationship: Relationship,
        measured: MeasuredValue,
    ) -> Result<Self, Error> {
        let mut item = Self::base(concept_name, ValueType::Num, Some(relationship));
        let mut measured_item = Dataset::new();
        measured.write_into(&mut measured_item)?;
        item.dataset
            .insert_sequence(tags::MEASURED_VALUE_SEQUENCE)
            .push(measured_item);
        Ok(item)
    }

    /// A COMPOSITE/IMAGE value: the single ReferencedSOPSequence item that
    /// PS3.3 C.18.3/C.18.4 permit.
    pub fn referenced_sop(
        concept_name: CodeItem,
        relationship: Relationship,
        value_type: ValueType,
        reference: ReferencedSop,
    ) -> Self {
        let mut item = Self::base(concept_name, value_type, Some(relationship));
        let sequence = item.dataset.insert_sequence(tags::REFERENCED_SOP_SEQUENCE);
        let mut reference_item = Dataset::new();
        reference.write_into(&mut reference_item);
        sequence.push(reference_item);
        item
    }

    /// The backing dataset, for reading value tags.
    pub fn dataset(&self) -> &Dataset {
        &self.dataset
    }

    /// A SCOORD value: GraphicType and GraphicData (PS3.3 C.18.6). The point
    /// count is checked by [`SpatialCoordinates::new`].
    pub fn scoord(
        concept_name: CodeItem,
        relationship: Relationship,
        value: SpatialCoordinates,
    ) -> Self {
        let mut item = Self::base(concept_name, ValueType::Scoord, Some(relationship));
        item.dataset
            .insert_str(tags::GRAPHIC_TYPE, Vr::Cs, value.graphic_type.as_str());
        let mut bytes = Vec::with_capacity(value.points.len() * 8);
        for (column, row) in &value.points {
            bytes.extend_from_slice(&(*column as f32).to_ne_bytes());
            bytes.extend_from_slice(&(*row as f32).to_ne_bytes());
        }
        insert_bytes(&mut item.dataset, tags::GRAPHIC_DATA, Vr::Fl, bytes);
        if let Some(interpretation) = value.pixel_origin_interpretation {
            item.dataset.insert_str(
                tags::PIXEL_ORIGIN_INTERPRETATION,
                Vr::Cs,
                interpretation.as_str(),
            );
        }
        item
    }

    /// A SCOORD3D value: GraphicType, GraphicData triplets and the referenced
    /// frame of reference (PS3.3 C.18.9).
    pub fn scoord3d(
        concept_name: CodeItem,
        relationship: Relationship,
        value: SpatialCoordinates3D,
    ) -> Self {
        let mut item = Self::base(concept_name, ValueType::Scoord3D, Some(relationship));
        item.dataset
            .insert_str(tags::GRAPHIC_TYPE, Vr::Cs, value.graphic_type.as_str());
        item.dataset.insert_str(
            tags::REFERENCED_FRAME_OF_REFERENCE_UID,
            Vr::Ui,
            value.frame_of_reference_uid.as_str(),
        );
        let mut bytes = Vec::with_capacity(value.points.len() * 12);
        for (x, y, z) in &value.points {
            bytes.extend_from_slice(&(*x as f32).to_ne_bytes());
            bytes.extend_from_slice(&(*y as f32).to_ne_bytes());
            bytes.extend_from_slice(&(*z as f32).to_ne_bytes());
        }
        insert_bytes(&mut item.dataset, tags::GRAPHIC_DATA, Vr::Fl, bytes);
        item
    }

    /// A TABLE value: the single Tabulated Values Sequence item
    /// (PS3.3 C.18.10).
    pub fn table(concept_name: CodeItem, relationship: Relationship, value: TableValue) -> Self {
        let mut item = Self::base(concept_name, ValueType::Table, Some(relationship));
        item.dataset
            .insert_sequence(tags::TABULATED_VALUES_SEQUENCE)
            .push(value.tabulated);
        item
    }

    /// A TCOORD value: TemporalRangeType plus one of the three reference lists
    /// (PS3.3 C.18.7).
    pub fn tcoord(
        concept_name: CodeItem,
        relationship: Relationship,
        value: TemporalCoordinates,
    ) -> Self {
        let mut item = Self::base(concept_name, ValueType::Tcoord, Some(relationship));
        item.dataset
            .insert_str(tags::TEMPORAL_RANGE_TYPE, Vr::Cs, value.range_type.as_str());
        match &value.range {
            TemporalRange::SamplePositions(values) => {
                let mut bytes = Vec::with_capacity(values.len() * 4);
                for value in values {
                    bytes.extend_from_slice(&value.to_ne_bytes());
                }
                insert_bytes(
                    &mut item.dataset,
                    tags::REFERENCED_SAMPLE_POSITIONS,
                    Vr::Ul,
                    bytes,
                );
            }
            TemporalRange::TimeOffsets(values) => {
                let text = values
                    .iter()
                    .map(|value| crate::model::person_name::format_ds(*value))
                    .collect::<Vec<_>>()
                    .join("\\");
                item.dataset
                    .insert_str(tags::REFERENCED_TIME_OFFSETS, Vr::Ds, text);
            }
            TemporalRange::DateTimes(values) => {
                item.dataset
                    .insert_str(tags::REFERENCED_DATE_TIME, Vr::Dt, values.join("\\"));
            }
        }
        item
    }

    /// A WAVEFORM value: the single composite object reference plus the
    /// optional (multiplex group, channel) pairs (PS3.3 C.18.5).
    pub fn waveform(
        concept_name: CodeItem,
        relationship: Relationship,
        reference: ReferencedSop,
        channels: &[(u16, u16)],
    ) -> Self {
        let mut item = Self::base(concept_name, ValueType::Waveform, Some(relationship));
        let sequence = item.dataset.insert_sequence(tags::REFERENCED_SOP_SEQUENCE);
        let mut reference_item = Dataset::new();
        reference.write_into(&mut reference_item);
        if !channels.is_empty() {
            let mut bytes = Vec::with_capacity(channels.len() * 4);
            for (group, channel) in channels {
                bytes.extend_from_slice(&group.to_ne_bytes());
                bytes.extend_from_slice(&channel.to_ne_bytes());
            }
            insert_bytes(
                &mut reference_item,
                tags::REFERENCED_WAVEFORM_CHANNELS,
                Vr::Us,
                bytes,
            );
        }
        sequence.push(reference_item);
        item
    }

    /// Consumes the item, yielding its backing dataset.
    pub fn into_dataset(self) -> Dataset {
        self.dataset
    }

    /// Wraps an existing dataset as a content item (used when reading a tree).
    pub fn from_dataset(dataset: Dataset) -> Self {
        ContentItem { dataset }
    }

    /// The ValueType (0040,A040) of the item; `None` when absent or unknown.
    pub fn value_type(&self) -> Option<ValueType> {
        value_type_of(&self.dataset)
    }

    /// The RelationshipType (0040,A010) of the item; `None` on a root item.
    pub fn relationship(&self) -> Option<Relationship> {
        relationship_of(&self.dataset)
    }

    /// The concept name code, when present.
    pub fn concept_name(&self) -> Option<CodeItem> {
        concept_name_of(&self.dataset)
    }

    /// The text value, if this is a TEXT item.
    pub fn text_value(&self) -> Option<String> {
        self.dataset.try_get_str(tags::TEXT_VALUE)
    }

    /// The measured value, if this is a NUM item.
    pub fn measured_value(&self) -> Option<MeasuredValue> {
        self.dataset
            .try_get_sequence(tags::MEASURED_VALUE_SEQUENCE)
            .and_then(|sequence| sequence.items().first())
            .and_then(|item| MeasuredValue::read_from(item).ok())
    }

    /// The referenced SOP instances of a COMPOSITE/IMAGE item.
    pub fn referenced_sops(&self) -> Vec<ReferencedSop> {
        self.dataset
            .try_get_sequence(tags::REFERENCED_SOP_SEQUENCE)
            .map(|sequence| {
                sequence
                    .items()
                    .iter()
                    .filter_map(|item| ReferencedSop::read_from(item).ok())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The code value of a CODE item: ConceptCodeSequence.
    pub fn code_value(&self) -> Option<CodeItem> {
        let sequence = self.dataset.try_get_sequence(tags::CONCEPT_CODE_SEQUENCE)?;
        sequence
            .items()
            .first()
            .and_then(|item| CodeItem::read_from(item).ok())
    }

    /// The PersonName of a PNAME item.
    pub fn person_name_value(&self) -> Option<String> {
        self.dataset.try_get_str(tags::PERSON_NAME)
    }

    /// The Date of a DATE item.
    pub fn date_value(&self) -> Option<String> {
        self.dataset.try_get_str(tags::DATE)
    }

    /// The Time of a TIME item.
    pub fn time_value(&self) -> Option<String> {
        self.dataset.try_get_str(tags::TIME)
    }

    /// The DateTime of a DATETIME item.
    pub fn date_time_value(&self) -> Option<String> {
        self.dataset.try_get_str(tags::DATE_TIME)
    }

    /// The UID of a UIDREF item.
    pub fn uid_value(&self) -> Option<String> {
        self.dataset.try_get_str(tags::UID)
    }

    /// The SCOORD value of a SCOORD item (PS3.3 C.18.6).
    pub fn scoord_value(&self) -> Option<SpatialCoordinates> {
        scoord_value_of(&self.dataset)
    }

    /// The SCOORD3D value of a SCOORD3D item (PS3.3 C.18.9).
    pub fn scoord3d_value(&self) -> Option<SpatialCoordinates3D> {
        scoord3d_value_of(&self.dataset)
    }

    /// The TCOORD value of a TCOORD item (PS3.3 C.18.7).
    ///
    /// Exactly one of the three reference lists is required, so an item carrying
    /// two of them is malformed rather than ambiguously readable.
    pub fn tcoord_value(&self) -> Option<TemporalCoordinates> {
        tcoord_value_of(&self.dataset)
    }

    /// The TABLE value of a TABLE item (PS3.3 C.18.10).
    pub fn table_value(&self) -> Option<TableValue> {
        let sequence = self
            .dataset
            .try_get_sequence(tags::TABULATED_VALUES_SEQUENCE)?;
        if sequence.items().len() != 1 {
            return None;
        }
        TableValue::read_from(&sequence.items()[0]).ok()
    }

    /// Channel selections grouped by their referenced SOP, preserving their identity.
    /// `None` means a malformed reference or channel list.
    pub fn waveform_references(&self) -> Option<Vec<WaveformReference>> {
        waveform_references_of(&self.dataset)
    }

    /// All channel pairs flattened across references. Use [`Self::waveform_references`]
    /// when a content item contains references with distinct channel selections.
    pub fn waveform_channels(&self) -> Vec<(u16, u16)> {
        self.waveform_references()
            .unwrap_or_default()
            .into_iter()
            .flat_map(|reference| reference.channels)
            .collect()
    }

    /// The item's typed value (PS3.3 C.18.1); `None` when the value tag is
    /// missing or malformed.
    pub fn value(&self) -> Option<ContentValue> {
        Some(match self.value_type()? {
            ValueType::Container => ContentValue::Container,
            ValueType::Text => ContentValue::Text(self.text_value()?),
            ValueType::Code => ContentValue::Code(self.code_value()?),
            ValueType::Num => ContentValue::Num(self.measured_value()?),
            ValueType::PersonName => ContentValue::PersonName(self.person_name_value()?),
            ValueType::Date => ContentValue::Date(self.date_value()?),
            ValueType::Time => ContentValue::Time(self.time_value()?),
            ValueType::DateTime => ContentValue::DateTime(self.date_time_value()?),
            ValueType::UidRef => ContentValue::UidRef(self.uid_value()?),
            ValueType::Composite | ValueType::Image => {
                ContentValue::References(self.referenced_sops())
            }
            ValueType::Waveform => {
                let references = self.waveform_references()?;
                let channels = references.first()?.channels.clone();
                if references
                    .iter()
                    .any(|reference| reference.channels != channels)
                {
                    return None;
                }
                ContentValue::Waveform {
                    references: references
                        .into_iter()
                        .map(|reference| reference.reference)
                        .collect(),
                    channels,
                }
            }
            ValueType::Scoord => ContentValue::Scoord(self.scoord_value()?),
            ValueType::Scoord3D => ContentValue::Scoord3D(self.scoord3d_value()?),
            ValueType::Tcoord => ContentValue::Tcoord(self.tcoord_value()?),
            ValueType::Table => ContentValue::Table(self.table_value()?),
        })
    }

    /// The children of a container, read from ContentSequence.
    ///
    /// Owns every child, so it deep-clones each child dataset. Use
    /// [`Self::children_borrowed`] when the children are only read.
    pub fn children(&self) -> Vec<ContentItem> {
        children_of(&self.dataset)
            .iter()
            .cloned()
            .map(ContentItem::from_dataset)
            .collect()
    }

    /// The child datasets of a container, borrowed from its ContentSequence.
    ///
    /// Zero-copy: no child dataset is cloned. Mutating a child requires
    /// [`Self::children`], which owns (and clones) them.
    pub fn children_borrowed(&self) -> &[Dataset] {
        children_of(&self.dataset)
    }

    /// Appends a child item to a container's ContentSequence.
    ///
    /// Pushes into the existing sequence item in place (O(1)); reusing the
    /// stored sequence keeps the earlier children. The old code cloned every
    /// child into a fresh sequence on each append (O(N²)).
    pub fn add_child(&mut self, child: ContentItem) -> &mut Self {
        match self.dataset.sequence_mut(tags::CONTENT_SEQUENCE) {
            Some(sequence) => sequence.push(child.dataset),
            None => {
                self.dataset
                    .insert_sequence(tags::CONTENT_SEQUENCE)
                    .push(child.dataset);
            }
        }
        self
    }

    /// The shared header: concept name, value type and relationship.
    fn base(
        concept_name: CodeItem,
        value_type: ValueType,
        relationship: Option<Relationship>,
    ) -> Self {
        let mut dataset = Dataset::new();
        dataset.insert_str(tags::VALUE_TYPE, Vr::Cs, value_type.as_str());
        if let Some(relationship) = relationship {
            dataset.insert_str(tags::RELATIONSHIP_TYPE, Vr::Cs, relationship.as_str());
        }
        let mut concept = Dataset::new();
        concept_name.write_into(&mut concept);
        dataset.insert_sequence(tags::CONCEPT_NAME).push(concept);
        ContentItem { dataset }
    }
}

// Borrowed readers over a content-item dataset. Validation walks a whole tree,
// so it uses these instead of [`ContentItem::children`], which owns (and deep
// clones) every child.

/// Reads the ValueType (0040,A040) of a content-item dataset (PS3.3 C.18.1).
pub(crate) fn value_type_of(dataset: &Dataset) -> Option<ValueType> {
    dataset
        .try_get_str(tags::VALUE_TYPE)
        .and_then(|s| ValueType::parse(&s))
}

/// Reads the RelationshipType (0040,A010) of a content-item dataset.
pub(crate) fn relationship_of(dataset: &Dataset) -> Option<Relationship> {
    dataset
        .try_get_str(tags::RELATIONSHIP_TYPE)
        .and_then(|s| Relationship::parse(&s))
}

/// Reads the ConceptNameCodeSequence (0040,A043) of a content-item dataset.
pub(crate) fn concept_name_of(dataset: &Dataset) -> Option<CodeItem> {
    let sequence = dataset.try_get_sequence(tags::CONCEPT_NAME)?;
    sequence
        .items()
        .first()
        .and_then(|item| CodeItem::read_from(item).ok())
}

/// Whether the dataset carries the value `value_type` requires.
///
/// A CONTAINER needs no value tag (children are optional), but every
/// sequence-valued item needs a non-empty sequence, since an empty one carries
/// nothing.
pub(crate) fn has_value_of(dataset: &Dataset, value_type: ValueType) -> bool {
    let has = |tag: crate::model::tag::Tag| dataset.contains(&tag);
    let has_items =
        |tag: crate::model::tag::Tag| dataset.value_count(&tag).is_ok_and(|count| count > 0);
    match value_type {
        ValueType::Container => true,
        ValueType::Text => has(tags::TEXT_VALUE),
        ValueType::Code => has_items(tags::CONCEPT_CODE_SEQUENCE),
        // Table C.18.1-1 makes MeasuredValueSequence Type 2: present, but
        // legitimately empty when the value is unknown or a failure
        ValueType::Num => has(tags::MEASURED_VALUE_SEQUENCE),
        ValueType::PersonName => has(tags::PERSON_NAME),
        ValueType::Date => has(tags::DATE),
        ValueType::Time => has(tags::TIME),
        ValueType::DateTime => has(tags::DATE_TIME),
        ValueType::UidRef => has(tags::UID),
        ValueType::Composite | ValueType::Image | ValueType::Waveform => {
            has_items(tags::REFERENCED_SOP_SEQUENCE)
        }
        ValueType::Scoord => has(tags::GRAPHIC_DATA) && has(tags::GRAPHIC_TYPE),
        ValueType::Scoord3D => {
            has(tags::GRAPHIC_DATA)
                && has(tags::GRAPHIC_TYPE)
                && has(tags::REFERENCED_FRAME_OF_REFERENCE_UID)
        }
        ValueType::Tcoord => {
            let lists = [
                tags::REFERENCED_SAMPLE_POSITIONS,
                tags::REFERENCED_TIME_OFFSETS,
                tags::REFERENCED_DATE_TIME,
            ]
            .into_iter()
            .filter(|tag| dataset.contains(tag))
            .count();
            has(tags::TEMPORAL_RANGE_TYPE) && lists == 1
        }
        ValueType::Table => has_items(tags::TABULATED_VALUES_SEQUENCE),
    }
}

/// Every value of a numeric element as `f64` (FL/UL/US/...).
fn numbers(dataset: &Dataset, tag: crate::model::tag::Tag) -> Option<Vec<f64>> {
    let element = dataset.get_element(&tag).ok()?;
    let count = element.count();
    let mut values = Vec::with_capacity(count);
    let vr = element.vr();
    if vr.is_string() {
        let text = element.text_value();
        if text.is_empty() {
            return Some(values);
        }
        let separator = |c: char| c == '\\' && vr.is_multi_value();
        for part in text.split(separator) {
            let value = match vr {
                Vr::Ds => crate::model::person_name::parse_ds(part).ok()?,
                Vr::Is => crate::model::person_name::parse_is(part).ok()? as f64,
                _ => part.trim().parse::<f64>().ok()?,
            };
            values.push(value);
        }
    } else {
        for index in 0..count {
            values.push(element.get(Some(index)).ok()?);
        }
    }
    Some(values)
}

/// The SCOORD value of a SCOORD dataset (PS3.3 C.18.6).
pub(crate) fn scoord_value_of(dataset: &Dataset) -> Option<SpatialCoordinates> {
    let graphic_type = GraphicType::parse(&dataset.try_get_str(tags::GRAPHIC_TYPE)?)?;
    let values = numbers(dataset, tags::GRAPHIC_DATA)?;
    // a trailing half-pair is corrupt data: refusing it beats silently dropping
    // the last coordinate
    if !values.len().is_multiple_of(2) {
        return None;
    }
    Some(SpatialCoordinates {
        graphic_type,
        points: values
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| (pair[0], pair[1]))
            .collect(),
        pixel_origin_interpretation: pixel_origin_interpretation_of(dataset).ok()?,
    })
}

/// Reads and validates Pixel Origin Interpretation (0048,0301): CS, VM 1,
/// enumerated FRAME or VOLUME (PS3.3 Table C.18.6-1). `Ok(None)` when absent;
/// an invalid value or VR is an error.
pub(crate) fn pixel_origin_interpretation_of(
    dataset: &Dataset,
) -> Result<Option<PixelOriginInterpretation>, Error> {
    if !dataset.contains(&tags::PIXEL_ORIGIN_INTERPRETATION) {
        return Ok(None);
    }
    let element = dataset.get_element(tags::PIXEL_ORIGIN_INTERPRETATION)?;
    if element.vr() != Vr::Cs {
        return Err(Error::Data(DataError::Other {
            message: "Pixel Origin Interpretation (0048,0301) must be CS".into(),
        }));
    }
    let text = dataset
        .try_get_str(tags::PIXEL_ORIGIN_INTERPRETATION)
        .ok_or_else(|| {
            Error::Data(DataError::Other {
                message: "Pixel Origin Interpretation has no value".into(),
            })
        })?;
    PixelOriginInterpretation::parse(&text)
        .map(Some)
        .ok_or_else(|| {
            Error::Data(DataError::Other {
                message: format!(
                    "Pixel Origin Interpretation `{text}` is neither FRAME nor VOLUME"
                ),
            })
        })
}

/// The SCOORD3D value of a SCOORD3D dataset (PS3.3 C.18.9).
pub(crate) fn scoord3d_value_of(dataset: &Dataset) -> Option<SpatialCoordinates3D> {
    let graphic_type = GraphicType3D::parse(&dataset.try_get_str(tags::GRAPHIC_TYPE)?)?;
    let values = numbers(dataset, tags::GRAPHIC_DATA)?;
    // a trailing partial triplet is corrupt data: refuse it rather than dropping
    // the last point
    if !values.len().is_multiple_of(3) {
        return None;
    }
    Some(SpatialCoordinates3D {
        graphic_type,
        points: values
            .as_chunks::<3>()
            .0
            .iter()
            .map(|triplet| (triplet[0], triplet[1], triplet[2]))
            .collect(),
        frame_of_reference_uid: dataset.try_get_str(tags::REFERENCED_FRAME_OF_REFERENCE_UID)?,
    })
}

/// The TCOORD value of a TCOORD dataset (PS3.3 C.18.7).
///
/// Exactly one of the three reference lists is required, so a dataset carrying
/// two of them is malformed rather than ambiguously readable.
pub(crate) fn tcoord_value_of(dataset: &Dataset) -> Option<TemporalCoordinates> {
    let range_type = TemporalRangeType::parse(&dataset.try_get_str(tags::TEMPORAL_RANGE_TYPE)?)?;
    let present = [
        tags::REFERENCED_SAMPLE_POSITIONS,
        tags::REFERENCED_TIME_OFFSETS,
        tags::REFERENCED_DATE_TIME,
    ]
    .into_iter()
    .filter(|tag| dataset.contains(tag))
    .count();
    if present != 1 {
        return None;
    }
    let range = if dataset.contains(&tags::REFERENCED_SAMPLE_POSITIONS) {
        TemporalRange::SamplePositions(
            numbers(dataset, tags::REFERENCED_SAMPLE_POSITIONS)?
                .into_iter()
                .map(unsigned::<u32>)
                .collect::<Option<Vec<u32>>>()?,
        )
    } else if let Some(text) = dataset.try_get_str(tags::REFERENCED_TIME_OFFSETS) {
        let mut offsets = Vec::new();
        for part in text.split('\\') {
            offsets.push(crate::model::person_name::parse_ds(part).ok()?);
        }
        TemporalRange::TimeOffsets(offsets)
    } else {
        let text = dataset.try_get_str(tags::REFERENCED_DATE_TIME)?;
        TemporalRange::DateTimes(text.split('\\').map(str::to_string).collect())
    };
    Some(TemporalCoordinates { range_type, range })
}

/// The channel selections of a WAVEFORM dataset, grouped by referenced SOP.
pub(crate) fn waveform_references_of(dataset: &Dataset) -> Option<Vec<WaveformReference>> {
    let sequence = dataset.try_get_sequence(tags::REFERENCED_SOP_SEQUENCE)?;
    sequence
        .items()
        .iter()
        .map(|item| {
            let reference = ReferencedSop::read_from(item).ok()?;
            let mut channels = Vec::new();
            if item.contains(&tags::REFERENCED_WAVEFORM_CHANNELS) {
                let element = item.get_element(tags::REFERENCED_WAVEFORM_CHANNELS).ok()?;
                if element.vr() != Vr::Us {
                    return None;
                }
                if let crate::model::element::ElementValue::Bytes(buffer) = element.value() {
                    if !buffer.size().is_multiple_of(4) {
                        return None;
                    }
                }
                let count = item.value_count(&tags::REFERENCED_WAVEFORM_CHANNELS).ok()?;
                if count == 0 || !count.is_multiple_of(2) {
                    return None;
                }
                for index in (0..count).step_by(2) {
                    let group = item
                        .get_at::<u16>(&tags::REFERENCED_WAVEFORM_CHANNELS, index)
                        .ok()?;
                    let channel = item
                        .get_at::<u16>(&tags::REFERENCED_WAVEFORM_CHANNELS, index + 1)
                        .ok()?;
                    if group == 0 {
                        return None;
                    }
                    channels.push((group, channel));
                }
            }
            Some(WaveformReference {
                reference,
                channels,
            })
        })
        .collect()
}

/// The child datasets of a container, borrowed from its ContentSequence.
pub(crate) fn children_of(dataset: &Dataset) -> &[Dataset] {
    dataset
        .try_get_sequence(tags::CONTENT_SEQUENCE)
        .map(|sequence| sequence.items())
        .unwrap_or_default()
}

/// Writes a binary VR value from little-endian bytes (the in-memory order the
/// writer swaps from, see `IntoElement` for the numeric types).
fn insert_bytes(dataset: &mut Dataset, tag: crate::model::tag::Tag, vr: Vr, bytes: Vec<u8>) {
    dataset.insert_or_update(crate::model::item::DicomItem::Element(
        crate::model::element::DicomElement::new_bytes(
            tag,
            vr,
            std::sync::Arc::new(crate::model::buffer::MemoryBuffer::from(bytes)),
        ),
    ));
}

/// Builds a ContentItem from an existing dataset, checking its value type.
pub fn content_item_from_dataset(dataset: Dataset) -> Result<ContentItem, Error> {
    let item = ContentItem { dataset };
    match item.value_type() {
        Some(_) => Ok(item),
        None => Err(Error::Data(DataError::Other {
            message: "content item lacks a valid ValueType".into(),
        })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::tag::Tag;

    #[test]
    fn a_coordinate_beyond_f32_has_no_fl_form() {
        // FL would store 1e40 as infinity, so construction rejects it
        assert!(SpatialCoordinates::new(GraphicType::Point, &[(1e40, 0.0)]).is_err());
        assert!(SpatialCoordinates::new(GraphicType::Point, &[(f64::NAN, 0.0)]).is_err());
        assert!(
            SpatialCoordinates3D::new(GraphicType3D::Point, &[(0.0, 0.0, 1e40)], "1.2.3").is_err()
        );
        // an ordinary value is fine
        assert!(SpatialCoordinates::new(GraphicType::Point, &[(1.0, 2.0)]).is_ok());
    }

    #[test]
    fn truncated_graphic_data_reads_as_none_instead_of_dropping_a_point() {
        // a 2D value needs pairs: one trailing float is corrupt, not a point
        let item = ContentItem::scoord(
            CodeItem::new("111030", "DCM"),
            Relationship::Contains,
            SpatialCoordinates::new(GraphicType::Point, &[(1.0, 2.0)]).unwrap(),
        );
        let mut dataset = item.into_dataset();
        insert_bytes(&mut dataset, tags::GRAPHIC_DATA, Vr::Fl, vec![0u8; 4]);
        assert!(
            ContentItem::from_dataset(dataset).scoord_value().is_none(),
            "a half pair is rejected, not silently truncated"
        );

        // a 3D value needs triplets: two trailing floats are corrupt too
        let item = ContentItem::scoord3d(
            CodeItem::new("111030", "DCM"),
            Relationship::Contains,
            SpatialCoordinates3D::new(GraphicType3D::Point, &[(1.0, 2.0, 3.0)], "1.2.3").unwrap(),
        );
        let mut dataset = item.into_dataset();
        insert_bytes(&mut dataset, tags::GRAPHIC_DATA, Vr::Fl, vec![0u8; 8]);
        assert!(ContentItem::from_dataset(dataset)
            .scoord3d_value()
            .is_none());
    }

    #[test]
    fn an_odd_waveform_channel_list_reads_as_empty() {
        let mut reference_item = Dataset::new();
        ReferencedSop::new("1.2.3", "1.2.4").write_into(&mut reference_item);
        // one US value cannot be a (group, channel) pair
        insert_bytes(
            &mut reference_item,
            tags::REFERENCED_WAVEFORM_CHANNELS,
            Vr::Us,
            vec![0u8; 2],
        );
        let mut dataset = Dataset::new();
        dataset.insert_str(tags::VALUE_TYPE, Vr::Cs, "WAVEFORM");
        dataset
            .insert_sequence(tags::REFERENCED_SOP_SEQUENCE)
            .push(reference_item);
        let item = ContentItem::from_dataset(dataset);
        assert!(item.waveform_channels().is_empty());
    }

    fn concept() -> CodeItem {
        CodeItem::new("121071", "DCM").with_meaning("Finding")
    }

    #[test]
    fn a_text_item_carries_its_value_and_relationship() {
        let item = ContentItem::text(concept(), Relationship::Contains, "Mass");
        assert_eq!(item.value_type(), Some(ValueType::Text));
        assert_eq!(item.relationship(), Some(Relationship::Contains));
        assert_eq!(item.text_value().as_deref(), Some("Mass"));
        assert_eq!(item.concept_name(), Some(concept()));
    }

    #[test]
    fn a_num_item_carries_a_measured_value_and_units() {
        let units = CodeItem::new("mm", "UCUM").with_meaning("millimeter");
        let item = ContentItem::num(
            concept(),
            Relationship::Contains,
            MeasuredValue::new(12.5, units.clone()),
        )
        .unwrap();
        assert_eq!(item.value_type(), Some(ValueType::Num));
        let measured = item.measured_value().expect("a measured value round-trips");
        assert_eq!(measured.value, 12.5);
        assert_eq!(measured.units, units);
    }

    #[test]
    fn a_measured_value_writes_a_legal_ds_and_rejects_non_finite() {
        let units = CodeItem::new("mm", "UCUM");
        // 0.1 + 0.2 needs 19 characters to round-trip; the DS formatter demotes
        // it to 10 significant digits instead of writing an illegal length
        let awkward = MeasuredValue::new(0.1 + 0.2, units.clone());
        let text = awkward.numeric_value_text().unwrap();
        assert!(text.len() <= 16, "\"{text}\" must fit a DS");
        assert!(
            (crate::model::person_name::parse_ds(&text).unwrap() - 0.3).abs() < 1e-9,
            "the demoted text still reads as 0.3, got {text}"
        );
        let item = ContentItem::num(concept(), Relationship::Contains, awkward).unwrap();
        assert!((item.measured_value().unwrap().value - 0.3).abs() < 1e-9);

        // a value that fits keeps its exact shortest text
        let measured = MeasuredValue::new(12.5, units.clone());
        assert_eq!(measured.numeric_value_text().unwrap(), "12.5");
        let mut ds = Dataset::new();
        measured.write_into(&mut ds).unwrap();
        assert_eq!(ds.try_get_str(tags::NUMERIC_VALUE).as_deref(), Some("12.5"));

        // a large magnitude falls back to the exponent form DS allows
        let large = MeasuredValue::new(1e300, units.clone())
            .numeric_value_text()
            .unwrap();
        assert!(
            large.len() <= 16 && (large.contains('e') || large.contains('E')),
            "got {large}"
        );

        // a non-finite value has no DS form at all
        assert!(MeasuredValue::new(f64::NAN, units)
            .numeric_value_text()
            .is_err());
    }

    #[test]
    fn a_referenced_sop_item_carries_its_reference() {
        let reference = ReferencedSop::new("1.2.840.10008.5.1.4.1.1.2", "1.2.3.4");
        let item = ContentItem::referenced_sop(
            concept(),
            Relationship::Contains,
            ValueType::Image,
            reference.clone(),
        );
        assert_eq!(item.value_type(), Some(ValueType::Image));
        assert_eq!(item.referenced_sops(), vec![reference]);
        // PS3.3 C.18.3/C.18.4: only a single item is permitted.
        assert_eq!(
            item.dataset()
                .try_get_sequence(tags::REFERENCED_SOP_SEQUENCE)
                .unwrap()
                .items()
                .len(),
            1
        );
    }

    #[test]
    fn value_types_round_trip() {
        for value_type in [
            ValueType::Container,
            ValueType::Text,
            ValueType::Code,
            ValueType::Num,
            ValueType::PersonName,
            ValueType::Date,
            ValueType::Time,
            ValueType::DateTime,
            ValueType::UidRef,
            ValueType::Composite,
            ValueType::Image,
            ValueType::Waveform,
            ValueType::Scoord,
            ValueType::Scoord3D,
            ValueType::Tcoord,
            ValueType::Table,
        ] {
            assert_eq!(ValueType::parse(value_type.as_str()), Some(value_type));
        }
        assert_eq!(ValueType::parse("nonsense"), None);
    }

    #[test]
    fn relationships_round_trip() {
        for relationship in [
            Relationship::Contains,
            Relationship::HasProperties,
            Relationship::InferredFrom,
            Relationship::SelectedFrom,
            Relationship::HasObsContext,
            Relationship::HasAcqContext,
            Relationship::HasConceptMod,
        ] {
            assert_eq!(
                Relationship::parse(relationship.as_str()),
                Some(relationship)
            );
        }
    }

    #[test]
    fn a_container_holds_children_in_its_content_sequence() {
        let mut root = ContentItem::container(concept(), None, Some("SEPARATE"));
        root.add_child(ContentItem::text(
            concept(),
            Relationship::Contains,
            "child 1",
        ));
        root.add_child(ContentItem::text(
            concept(),
            Relationship::Contains,
            "child 2",
        ));

        let children = root.children();
        assert_eq!(children.len(), 2);
        assert_eq!(children[0].text_value().as_deref(), Some("child 1"));
        assert_eq!(children[1].text_value().as_deref(), Some("child 2"));
    }

    #[test]
    fn borrowed_children_match_the_owned_children() {
        let mut root = ContentItem::container(concept(), None, Some("SEPARATE"));
        root.add_child(ContentItem::text(
            concept(),
            Relationship::Contains,
            "child 1",
        ));
        root.add_child(ContentItem::uid_ref(
            concept(),
            Relationship::Contains,
            "1.2.3.4",
        ));

        let owned = root.children();
        let borrowed = root.children_borrowed();
        assert_eq!(borrowed.len(), owned.len());
        // Same child datasets, in the same order: tags and value UIDs agree.
        for (dataset, item) in borrowed.iter().zip(&owned) {
            let borrowed_tags: Vec<_> = dataset.items().map(|entry| entry.tag().clone()).collect();
            let owned_tags: Vec<_> = item
                .dataset()
                .items()
                .map(|entry| entry.tag().clone())
                .collect();
            assert_eq!(borrowed_tags, owned_tags);
            assert_eq!(
                dataset.try_get_str(tags::VALUE_TYPE),
                item.dataset().try_get_str(tags::VALUE_TYPE)
            );
        }
        assert_eq!(
            borrowed[1].try_get_str(tags::UID).as_deref(),
            Some("1.2.3.4")
        );
        assert_eq!(owned[1].uid_value().as_deref(), Some("1.2.3.4"));

        // Zero-copy: the slice points at the container's own sequence items.
        let stored = root
            .dataset()
            .try_get_sequence(tags::CONTENT_SEQUENCE)
            .unwrap()
            .items();
        assert_eq!(borrowed.as_ptr(), stored.as_ptr());

        // A container without a ContentSequence yields nothing either way.
        let leaf = ContentItem::container(concept(), None, None);
        assert!(leaf.children_borrowed().is_empty());
        assert!(leaf.children().is_empty());
    }

    #[test]
    fn a_root_container_has_no_relationship() {
        let root = ContentItem::container(concept(), None, None);
        assert_eq!(root.relationship(), None);
        assert_eq!(root.value_type(), Some(ValueType::Container));
    }

    #[test]
    fn a_code_item_writes_into_concept_code_sequence() {
        let item = ContentItem::code(
            concept(),
            Relationship::Contains,
            CodeItem::new("T-D0050", "SRT"),
        );
        assert_eq!(item.value_type(), Some(ValueType::Code));
        let sequence = item
            .dataset()
            .try_get_sequence(tags::CONCEPT_CODE_SEQUENCE)
            .unwrap();
        assert_eq!(
            CodeItem::read_from(&sequence.items()[0]).unwrap().value,
            "T-D0050"
        );
    }

    #[test]
    fn typed_scalar_items_write_their_value_tag() {
        let date = ContentItem::date(concept(), Relationship::HasObsContext, "20260101");
        assert_eq!(
            date.dataset().try_get_str(tags::DATE).as_deref(),
            Some("20260101")
        );
        let dt = ContentItem::date_time(concept(), Relationship::HasObsContext, "20260101120000");
        assert_eq!(
            dt.dataset().try_get_str(tags::DATE_TIME).as_deref(),
            Some("20260101120000")
        );
        let uid = ContentItem::uid_ref(concept(), Relationship::InferredFrom, "1.2.3");
        assert_eq!(
            uid.dataset().try_get_str(tags::UID).as_deref(),
            Some("1.2.3")
        );
    }

    #[test]
    fn building_from_a_dataset_without_a_value_type_errors() {
        assert!(content_item_from_dataset(Dataset::new()).is_err());
    }

    #[test]
    fn relationship_parse_rejects_unknown_phrases() {
        assert_eq!(
            Relationship::parse("CONTAINS"),
            Some(Relationship::Contains)
        );
        assert_eq!(
            Relationship::parse(" HAS CONCEPT MOD "),
            Some(Relationship::HasConceptMod)
        );
        assert_eq!(Relationship::parse("BOGUS"), None);
    }

    #[test]
    fn measured_value_read_reports_missing_or_bad_parts() {
        // no NumericValue at all
        assert!(MeasuredValue::read_from(&Dataset::new()).is_err());

        // NumericValue that is not a number
        let mut ds = Dataset::new();
        ds.insert_str(tags::NUMERIC_VALUE, Vr::Ds, "abc");
        assert!(MeasuredValue::read_from(&ds).is_err());

        // a number without units
        let mut ds = Dataset::new();
        ds.insert_str(tags::NUMERIC_VALUE, Vr::Ds, "12.5");
        assert!(MeasuredValue::read_from(&ds).is_err());
    }

    #[test]
    fn referenced_sop_read_reports_missing_uids() {
        assert!(ReferencedSop::read_from(&Dataset::new()).is_err());

        let mut ds = Dataset::new();
        ds.insert_str(tags::REFERENCED_SOP_CLASS_UID, Vr::Ui, "1.2.3");
        assert!(
            ReferencedSop::read_from(&ds).is_err(),
            "instance UID missing"
        );

        ds.insert_str(tags::REFERENCED_SOP_INSTANCE_UID, Vr::Ui, " 1.2.4 ");
        let sop = ReferencedSop::read_from(&ds).unwrap();
        assert_eq!(sop.class_uid, "1.2.3");
        assert_eq!(sop.instance_uid, "1.2.4", "surrounding space is trimmed");
    }

    #[test]
    fn typed_value_builders_set_the_matching_vr() {
        let concept = concept();
        let person = ContentItem::person_name(concept.clone(), Relationship::Contains, "Doe^J");
        assert_eq!(person.value_type(), Some(ValueType::PersonName));
        assert_eq!(
            person.dataset().try_get_str(tags::PERSON_NAME).as_deref(),
            Some("Doe^J")
        );

        let date_time =
            ContentItem::date_time(concept.clone(), Relationship::Contains, "20200101120000");
        assert_eq!(date_time.value_type(), Some(ValueType::DateTime));
        assert_eq!(
            date_time.dataset().try_get_str(tags::DATE_TIME).as_deref(),
            Some("20200101120000")
        );

        let date = ContentItem::date(concept.clone(), Relationship::Contains, "20200101");
        assert_eq!(date.value_type(), Some(ValueType::Date));
        assert_eq!(
            date.dataset().try_get_str(tags::DATE).as_deref(),
            Some("20200101")
        );

        let time = ContentItem::time(concept.clone(), Relationship::Contains, "120000");
        assert_eq!(time.value_type(), Some(ValueType::Time));
        assert_eq!(
            time.dataset().try_get_str(tags::TIME).as_deref(),
            Some("120000")
        );

        let uid = ContentItem::uid_ref(concept, Relationship::Contains, "1.2.3");
        assert_eq!(uid.value_type(), Some(ValueType::UidRef));
        assert_eq!(
            uid.dataset().try_get_str(tags::UID).as_deref(),
            Some("1.2.3")
        );
    }

    #[test]
    fn a_valid_dataset_becomes_a_content_item() {
        let item = ContentItem::text(concept(), Relationship::Contains, "Mass");
        let rebuilt = content_item_from_dataset(item.dataset().clone()).unwrap();
        assert_eq!(rebuilt.value_type(), Some(ValueType::Text));
    }

    #[test]
    fn a_scoord_item_writes_graphic_type_and_pairs() {
        let value =
            SpatialCoordinates::new(GraphicType::Polyline, &[(1.0, 2.0), (3.0, 4.5)]).unwrap();
        let item = ContentItem::scoord(concept(), Relationship::Contains, value.clone());
        assert_eq!(item.value_type(), Some(ValueType::Scoord));
        assert_eq!(
            item.dataset().try_get_str(tags::GRAPHIC_TYPE).as_deref(),
            Some("POLYLINE")
        );
        // FL: two pairs = four 4-byte values, and the VR really is FL (an FD
        // write would round-trip just as happily through value_count)
        assert_eq!(
            item.dataset().value_count(tags::GRAPHIC_DATA).unwrap(),
            4,
            "GraphicData holds one FL per coordinate"
        );
        assert_eq!(
            item.dataset().get_element(tags::GRAPHIC_DATA).unwrap().vr(),
            Vr::Fl,
            "C.18.6.1 makes GraphicData FL"
        );
        assert_eq!(item.scoord_value(), Some(value.clone()));
        assert_eq!(
            item.value(),
            Some(ContentValue::Scoord(value)),
            "the typed reader agrees with the builder"
        );
    }

    #[test]
    fn a_scoord3d_item_carries_its_frame_of_reference() {
        let value = SpatialCoordinates3D::new(
            GraphicType3D::Ellipsoid,
            &[
                (0.0, 0.0, 0.0),
                (1.0, 0.0, 0.0),
                (0.0, 2.0, 0.0),
                (0.0, 0.0, 2.0),
                (0.0, 0.0, 0.0),
                (0.0, 0.0, 3.0),
            ],
            "1.2.840.10008.1.2.3",
        )
        .unwrap();
        let item = ContentItem::scoord3d(concept(), Relationship::Contains, value.clone());
        assert_eq!(item.value_type(), Some(ValueType::Scoord3D));
        assert_eq!(
            item.dataset()
                .try_get_str(tags::REFERENCED_FRAME_OF_REFERENCE_UID)
                .as_deref(),
            Some("1.2.840.10008.1.2.3")
        );
        assert_eq!(
            item.dataset().value_count(tags::GRAPHIC_DATA).unwrap(),
            18,
            "six triplets are eighteen FL values"
        );
        assert_eq!(item.scoord3d_value(), Some(value));
    }

    #[test]
    fn a_tcoord_item_writes_one_reference_list() {
        let samples = TemporalCoordinates::new(
            TemporalRangeType::Segment,
            TemporalRange::SamplePositions(vec![1, 5]),
        )
        .unwrap();
        let item = ContentItem::tcoord(concept(), Relationship::Contains, samples.clone());
        assert_eq!(item.value_type(), Some(ValueType::Tcoord));
        assert_eq!(
            item.dataset()
                .value_count(tags::REFERENCED_SAMPLE_POSITIONS)
                .unwrap(),
            2
        );
        assert_eq!(
            item.dataset()
                .get_element(tags::REFERENCED_SAMPLE_POSITIONS)
                .unwrap()
                .vr(),
            Vr::Ul,
            "C.18.7.1 makes ReferencedSamplePositions UL"
        );
        assert_eq!(item.tcoord_value(), Some(samples));

        let offsets = TemporalCoordinates::new(
            TemporalRangeType::Point,
            TemporalRange::TimeOffsets(vec![0.5]),
        )
        .unwrap();
        let item = ContentItem::tcoord(concept(), Relationship::Contains, offsets.clone());
        assert_eq!(
            item.dataset()
                .try_get_str(tags::REFERENCED_TIME_OFFSETS)
                .as_deref(),
            Some("0.5")
        );
        assert_eq!(item.tcoord_value(), Some(offsets));

        let times = TemporalCoordinates::new(
            TemporalRangeType::Begin,
            TemporalRange::DateTimes(vec!["20260101120000".into()]),
        )
        .unwrap();
        let item = ContentItem::tcoord(concept(), Relationship::Contains, times.clone());
        assert_eq!(
            item.dataset()
                .try_get_str(tags::REFERENCED_DATE_TIME)
                .as_deref(),
            Some("20260101120000")
        );
        assert_eq!(item.tcoord_value(), Some(times));
    }

    #[test]
    fn a_waveform_item_carries_references_and_channels() {
        let reference = ReferencedSop::new("1.2.840.10008.5.1.4.1.1.9.1.1", "1.2.3");
        let item = ContentItem::waveform(
            concept(),
            Relationship::Contains,
            reference.clone(),
            &[(1, 0), (3, 2)],
        );
        assert_eq!(item.value_type(), Some(ValueType::Waveform));
        assert_eq!(item.referenced_sops(), vec![reference.clone()]);
        assert_eq!(item.waveform_channels(), vec![(1, 0), (3, 2)]);
        assert_eq!(
            item.dataset()
                .try_get_sequence(tags::REFERENCED_SOP_SEQUENCE)
                .unwrap()
                .items()[0]
                .get_element(tags::REFERENCED_WAVEFORM_CHANNELS)
                .unwrap()
                .vr(),
            Vr::Us,
            "C.18.5.1 makes ReferencedWaveformChannels US"
        );
        assert_eq!(
            item.value(),
            Some(ContentValue::Waveform {
                references: vec![reference],
                channels: vec![(1, 0), (3, 2)],
            })
        );
    }

    #[test]
    fn external_waveform_references_keep_distinct_channel_selections() {
        let mut dataset = Dataset::new();
        dataset.insert_str(tags::VALUE_TYPE, Vr::Cs, "WAVEFORM");
        for (instance, group, channel) in [("1.2.3", 1u16, 2u16), ("1.2.4", 2, 3)] {
            let mut reference = Dataset::new();
            reference.insert_str(
                tags::REFERENCED_SOP_CLASS_UID,
                Vr::Ui,
                "1.2.840.10008.5.1.4.1.1.9.1.1",
            );
            reference.insert_str(tags::REFERENCED_SOP_INSTANCE_UID, Vr::Ui, instance);
            insert_bytes(
                &mut reference,
                tags::REFERENCED_WAVEFORM_CHANNELS,
                Vr::Us,
                [group.to_ne_bytes(), channel.to_ne_bytes()].concat(),
            );
            match dataset.sequence_mut(tags::REFERENCED_SOP_SEQUENCE) {
                Some(sequence) => sequence.push(reference),
                None => dataset
                    .insert_sequence(tags::REFERENCED_SOP_SEQUENCE)
                    .push(reference),
            }
        }
        let item = ContentItem::from_dataset(dataset);
        let references = item.waveform_references().unwrap();
        assert_eq!(references[0].reference.instance_uid, "1.2.3");
        assert_eq!(references[0].channels, [(1, 2)]);
        assert_eq!(references[1].reference.instance_uid, "1.2.4");
        assert_eq!(references[1].channels, [(2, 3)]);
        assert!(
            item.value().is_none(),
            "legacy common-channel view must not merge different selections"
        );
    }

    #[test]
    fn waveform_channels_are_nested_in_the_referenced_sop_item() {
        let item = ContentItem::waveform(
            concept(),
            Relationship::Contains,
            ReferencedSop::new("1.2.3", "1.2.4"),
            &[(1, 2)],
        );
        assert!(!item.dataset().contains(&tags::REFERENCED_WAVEFORM_CHANNELS));
        let reference = &item
            .dataset()
            .try_get_sequence(tags::REFERENCED_SOP_SEQUENCE)
            .unwrap()
            .items()[0];
        assert_eq!(
            reference
                .get_at::<u16>(&tags::REFERENCED_WAVEFORM_CHANNELS, 1)
                .unwrap(),
            2
        );
    }

    #[test]
    fn graphic_values_reject_the_wrong_point_count() {
        // POINT is exactly one pair, ELLIPSE exactly four (C.18.6.1.2)
        assert!(SpatialCoordinates::new(GraphicType::Point, &[]).is_err());
        assert!(SpatialCoordinates::new(GraphicType::Point, &[(1.0, 1.0), (2.0, 2.0)]).is_err());
        assert!(SpatialCoordinates::new(GraphicType::Ellipse, &[(1.0, 1.0); 3]).is_err());
        assert!(SpatialCoordinates::new(GraphicType::Ellipse, &[(1.0, 1.0); 4]).is_ok());
        // POLYLINE needs at least two
        assert!(SpatialCoordinates::new(GraphicType::Polyline, &[(1.0, 1.0)]).is_err());
        // ELLIPSOID is exactly six triplets, POLYGON at least three
        assert!(SpatialCoordinates3D::new(
            GraphicType3D::Ellipsoid,
            &[(0.0, 0.0, 0.0); 5],
            "1.2.3"
        )
        .is_err());
        assert!(
            SpatialCoordinates3D::new(GraphicType3D::Polygon, &[(0.0, 0.0, 0.0); 2], "1.2.3")
                .is_err()
        );
    }

    #[test]
    fn a_polygon_must_close_and_a_scoord3d_needs_a_frame_of_reference() {
        let open = [
            (0.0, 0.0, 0.0),
            (1.0, 0.0, 0.0),
            (1.0, 1.0, 0.0),
            (0.0, 1.0, 0.0),
        ];
        let error = SpatialCoordinates3D::new(GraphicType3D::Polygon, &open, "1.2.3")
            .unwrap_err()
            .to_string();
        assert!(error.contains("first and last"), "got {error}");

        let mut closed = open.to_vec();
        closed.push(open[0]);
        assert!(SpatialCoordinates3D::new(GraphicType3D::Polygon, &closed, "1.2.3").is_ok());
        assert!(SpatialCoordinates3D::new(GraphicType3D::Polygon, &closed, " ").is_err());
    }

    #[test]
    fn temporal_coordinates_check_their_range_type() {
        // SEGMENT is exactly two points, MULTISEGMENT an even number
        assert!(TemporalCoordinates::new(
            TemporalRangeType::Segment,
            TemporalRange::SamplePositions(vec![1])
        )
        .is_err());
        assert!(TemporalCoordinates::new(
            TemporalRangeType::Multisegment,
            TemporalRange::SamplePositions(vec![1, 2, 3])
        )
        .is_err());
        assert!(TemporalCoordinates::new(
            TemporalRangeType::Multisegment,
            TemporalRange::SamplePositions(vec![1, 2, 3, 4])
        )
        .is_ok());
        // a DT value must parse
        assert!(TemporalCoordinates::new(
            TemporalRangeType::Point,
            TemporalRange::DateTimes(vec!["not a date".into()])
        )
        .is_err());
    }

    #[test]
    fn every_value_type_builds_and_reads_back() {
        let name = concept();
        let units = CodeItem::new("mm", "UCUM");
        let reference = ReferencedSop::new("1.2.840.10008.5.1.4.1.1.2", "1.2.3");
        let scoord =
            SpatialCoordinates::new(GraphicType::Circle, &[(1.0, 1.0), (2.0, 2.0)]).unwrap();
        let scoord3d = SpatialCoordinates3D::new(
            GraphicType3D::Polyline,
            &[(0.0, 0.0, 0.0), (1.0, 1.0, 1.0)],
            "1.2.3",
        )
        .unwrap();
        let tcoord = TemporalCoordinates::new(
            TemporalRangeType::Point,
            TemporalRange::SamplePositions(vec![7]),
        )
        .unwrap();
        let mut cell = Dataset::new();
        cell.insert_value_with_vr(tags::TABLE_ROW_NUMBER, Vr::Ul, 1u32);
        cell.insert_value_with_vr(tags::TABLE_COLUMN_NUMBER, Vr::Ul, 1u32);
        cell.insert_str(Tag::SELECTOR_ATTRIBUTE_VR, Vr::Cs, "DS");
        cell.insert_str(Tag::SELECTOR_DS_VALUE, Vr::Ds, "1.5\\2.5");
        let table = TableValue::new(2, 2, vec![cell]).unwrap();

        let items = vec![
            (
                ContentItem::container(
                    name.clone(),
                    Some(Relationship::Contains),
                    Some("SEPARATE"),
                ),
                ContentValue::Container,
            ),
            (
                ContentItem::text(name.clone(), Relationship::Contains, "t"),
                ContentValue::Text("t".into()),
            ),
            (
                ContentItem::code(name.clone(), Relationship::Contains, units.clone()),
                ContentValue::Code(units.clone()),
            ),
            (
                ContentItem::num(
                    name.clone(),
                    Relationship::Contains,
                    MeasuredValue::new(12.5, units),
                )
                .unwrap(),
                ContentValue::Num(MeasuredValue::new(12.5, CodeItem::new("mm", "UCUM"))),
            ),
            (
                ContentItem::person_name(name.clone(), Relationship::Contains, "Doe^J"),
                ContentValue::PersonName("Doe^J".into()),
            ),
            (
                ContentItem::date(name.clone(), Relationship::Contains, "20260101"),
                ContentValue::Date("20260101".into()),
            ),
            (
                ContentItem::time(name.clone(), Relationship::Contains, "120000"),
                ContentValue::Time("120000".into()),
            ),
            (
                ContentItem::date_time(name.clone(), Relationship::Contains, "20260101120000"),
                ContentValue::DateTime("20260101120000".into()),
            ),
            (
                ContentItem::uid_ref(name.clone(), Relationship::Contains, "1.2.3"),
                ContentValue::UidRef("1.2.3".into()),
            ),
            (
                ContentItem::referenced_sop(
                    name.clone(),
                    Relationship::Contains,
                    ValueType::Composite,
                    reference.clone(),
                ),
                ContentValue::References(vec![reference.clone()]),
            ),
            (
                ContentItem::referenced_sop(
                    name.clone(),
                    Relationship::Contains,
                    ValueType::Image,
                    reference.clone(),
                ),
                ContentValue::References(vec![reference.clone()]),
            ),
            (
                ContentItem::waveform(
                    name.clone(),
                    Relationship::Contains,
                    reference.clone(),
                    &[(1, 1)],
                ),
                ContentValue::Waveform {
                    references: vec![reference],
                    channels: vec![(1, 1)],
                },
            ),
            (
                ContentItem::scoord(name.clone(), Relationship::Contains, scoord.clone()),
                ContentValue::Scoord(scoord),
            ),
            (
                ContentItem::scoord3d(name.clone(), Relationship::Contains, scoord3d.clone()),
                ContentValue::Scoord3D(scoord3d),
            ),
            (
                ContentItem::tcoord(name, Relationship::Contains, tcoord.clone()),
                ContentValue::Tcoord(tcoord),
            ),
            (
                ContentItem::table(concept(), Relationship::Contains, table.clone()),
                ContentValue::Table(table),
            ),
        ];

        // all 16 value types, each one readable through `value()`
        assert_eq!(items.len(), 16);
        for (item, expected) in &items {
            assert_eq!(
                item.value().as_ref(),
                Some(expected),
                "{:?}",
                item.value_type()
            );
        }
    }

    #[test]
    fn a_table_item_carries_its_tabulated_values() {
        let mut cell = Dataset::new();
        cell.insert_value_with_vr(tags::TABLE_ROW_NUMBER, Vr::Ul, 1u32);
        cell.insert_value_with_vr(tags::TABLE_COLUMN_NUMBER, Vr::Ul, 1u32);
        cell.insert_str(Tag::SELECTOR_ATTRIBUTE_VR, Vr::Cs, "DS");
        cell.insert_str(Tag::SELECTOR_DS_VALUE, Vr::Ds, "1.5\\2.5");
        let value = TableValue::new(2, 3, vec![cell.clone()]).unwrap();
        assert_eq!(value.rows(), 2);
        assert_eq!(value.columns(), 3);
        assert_eq!(value.cell_values(), &[cell.clone()]);

        let item = ContentItem::table(concept(), Relationship::Contains, value.clone());
        assert_eq!(item.value_type(), Some(ValueType::Table));
        let sequence = item
            .dataset()
            .try_get_sequence(tags::TABULATED_VALUES_SEQUENCE)
            .unwrap();
        assert_eq!(sequence.items().len(), 1, "C.18.10: a single item only");
        assert_eq!(
            sequence.items()[0]
                .get_element(tags::NUMBER_OF_TABLE_ROWS)
                .unwrap()
                .vr(),
            Vr::Ul
        );
        assert_eq!(item.table_value(), Some(value.clone()));
        assert_eq!(
            item.value(),
            Some(ContentValue::Table(value)),
            "the typed reader exposes TABLE"
        );

        // A table needs a positive size and at least one cell item.
        assert!(TableValue::new(0, 1, vec![cell.clone()]).is_err());
        assert!(TableValue::new(1, 0, vec![cell.clone()]).is_err());
        assert!(TableValue::new(1, 1, Vec::new()).is_err());
    }

    #[test]
    fn a_malformed_table_value_is_rejected_on_read() {
        let mut cell = Dataset::new();
        cell.insert_value_with_vr(tags::TABLE_ROW_NUMBER, Vr::Ul, 1u32);
        cell.insert_value_with_vr(tags::TABLE_COLUMN_NUMBER, Vr::Ul, 1u32);
        cell.insert_str(Tag::SELECTOR_ATTRIBUTE_VR, Vr::Cs, "DS");
        cell.insert_str(Tag::SELECTOR_DS_VALUE, Vr::Ds, "1");
        let value = TableValue::new(1, 1, vec![cell]).unwrap();

        // Missing Type 1 NumberOfTableRows.
        let mut missing_rows = value.dataset().clone();
        missing_rows.remove(tags::NUMBER_OF_TABLE_ROWS);
        assert!(TableValue::read_from(&missing_rows).is_err());

        // NumberOfTableRows with the wrong VR (US instead of UL).
        let mut wrong_vr = value.dataset().clone();
        wrong_vr.insert_value_with_vr(tags::NUMBER_OF_TABLE_ROWS, Vr::Us, 1u16);
        assert!(TableValue::read_from(&wrong_vr).is_err());

        // Zero rows is not a table.
        let mut zero_rows = value.dataset().clone();
        zero_rows.insert_value_with_vr(tags::NUMBER_OF_TABLE_ROWS, Vr::Ul, 0u32);
        assert!(TableValue::read_from(&zero_rows).is_err());

        // Missing or empty Cell Values Sequence.
        let mut no_cells = value.dataset().clone();
        no_cells.remove(tags::CELL_VALUES_SEQUENCE);
        assert!(TableValue::read_from(&no_cells).is_err());
        let mut empty_cells = value.dataset().clone();
        empty_cells.insert_sequence(tags::CELL_VALUES_SEQUENCE);
        assert!(TableValue::read_from(&empty_cells).is_err());

        // A TABLE content item with more than one tabulated item is unreadable.
        let mut two_items =
            ContentItem::table(concept(), Relationship::Contains, value.clone()).into_dataset();
        two_items
            .sequence_mut(tags::TABULATED_VALUES_SEQUENCE)
            .unwrap()
            .push(Dataset::new());
        assert!(ContentItem::from_dataset(two_items).table_value().is_none());
    }

    #[test]
    fn table_cells_require_positions_and_selector_content() {
        let valid_cell = || {
            let mut cell = Dataset::new();
            cell.insert_value_with_vr(tags::TABLE_ROW_NUMBER, Vr::Ul, 1u32);
            cell.insert_value_with_vr(tags::TABLE_COLUMN_NUMBER, Vr::Ul, 1u32);
            cell.insert_str(Tag::SELECTOR_ATTRIBUTE_VR, Vr::Cs, "DS");
            cell.insert_str(Tag::SELECTOR_DS_VALUE, Vr::Ds, "1.5");
            cell
        };
        assert!(TableValue::new(2, 2, vec![Dataset::new()]).is_err());
        assert!(TableValue::new(2, 2, vec![valid_cell()]).is_ok());

        for (tag, value) in [
            (tags::TABLE_ROW_NUMBER, 0u32),
            (tags::TABLE_ROW_NUMBER, 3),
            (tags::TABLE_COLUMN_NUMBER, 0),
            (tags::TABLE_COLUMN_NUMBER, 3),
        ] {
            let mut cell = valid_cell();
            let label = format!("{tag} = {value}");
            cell.insert_value_with_vr(tag, Vr::Ul, value);
            assert!(TableValue::new(2, 2, vec![cell]).is_err(), "{label}");
        }

        let mut missing_position = valid_cell();
        missing_position.remove(tags::TABLE_ROW_NUMBER);
        assert!(TableValue::new(2, 2, vec![missing_position]).is_err());

        let mut missing_selector_vr = valid_cell();
        missing_selector_vr.remove(Tag::SELECTOR_ATTRIBUTE_VR);
        assert!(TableValue::new(2, 2, vec![missing_selector_vr]).is_err());

        let mut invalid_selector_vr = valid_cell();
        invalid_selector_vr.insert_str(Tag::SELECTOR_ATTRIBUTE_VR, Vr::Cs, "XX");
        assert!(TableValue::new(2, 2, vec![invalid_selector_vr]).is_err());

        let mut mismatched_value = valid_cell();
        mismatched_value.insert_str(Tag::SELECTOR_ATTRIBUTE_VR, Vr::Cs, "US");
        assert!(TableValue::new(2, 2, vec![mismatched_value]).is_err());

        let mut missing_value = valid_cell();
        missing_value.remove(Tag::SELECTOR_DS_VALUE);
        assert!(TableValue::new(2, 2, vec![missing_value]).is_err());
    }

    #[test]
    fn referenced_frame_and_segment_numbers_round_trip() {
        let reference = ReferencedSop::new("1.2.840.10008.5.1.4.1.1.2", "1.2.3.4")
            .with_referenced_frame_numbers(vec![1, 3, 7])
            .with_referenced_segment_numbers(vec![2, 5]);
        let mut dataset = Dataset::new();
        reference.write_into(&mut dataset);
        assert_eq!(
            dataset
                .get_element(tags::REFERENCED_FRAME_NUMBER)
                .unwrap()
                .vr(),
            Vr::Is
        );
        assert_eq!(
            dataset
                .try_get_str(tags::REFERENCED_FRAME_NUMBER)
                .as_deref(),
            Some("1\\3\\7")
        );
        assert_eq!(
            dataset
                .get_element(tags::REFERENCED_SEGMENT_NUMBER)
                .unwrap()
                .vr(),
            Vr::Us
        );
        assert_eq!(
            dataset
                .value_count(tags::REFERENCED_SEGMENT_NUMBER)
                .unwrap(),
            2
        );
        assert_eq!(
            dataset
                .get_at::<u16>(tags::REFERENCED_SEGMENT_NUMBER, 1)
                .unwrap(),
            5
        );
        assert_eq!(ReferencedSop::read_from(&dataset).unwrap(), reference);

        // The numbers survive the content-item builders and accessors.
        let item = ContentItem::referenced_sop(
            concept(),
            Relationship::Contains,
            ValueType::Image,
            reference.clone(),
        );
        assert_eq!(item.referenced_sops(), vec![reference.clone()]);
        assert_eq!(
            item.value(),
            Some(ContentValue::References(vec![reference]))
        );

        // Absent numbers write no tags (backward-compatible default).
        let plain = ReferencedSop::new("1.2.3", "1.2.4");
        let mut plain_dataset = Dataset::new();
        plain.write_into(&mut plain_dataset);
        assert!(!plain_dataset.contains(&tags::REFERENCED_FRAME_NUMBER));
        assert!(!plain_dataset.contains(&tags::REFERENCED_SEGMENT_NUMBER));
        assert_eq!(ReferencedSop::read_from(&plain_dataset).unwrap(), plain);
    }

    #[test]
    fn invalid_reference_numbers_are_rejected_on_read() {
        let mut base = Dataset::new();
        ReferencedSop::new("1.2.3", "1.2.4").write_into(&mut base);

        // Frames are 1-based: frame 0 is invalid.
        let mut zero = base.clone();
        zero.insert_str(tags::REFERENCED_FRAME_NUMBER, Vr::Is, "0");
        assert!(ReferencedSop::read_from(&zero).is_err());

        let mut non_numeric = base.clone();
        non_numeric.insert_str(tags::REFERENCED_FRAME_NUMBER, Vr::Is, "1\\x");
        assert!(ReferencedSop::read_from(&non_numeric).is_err());

        // Wrong VRs are rejected rather than silently read.
        let mut wrong_frame_vr = base.clone();
        wrong_frame_vr.insert_str(tags::REFERENCED_FRAME_NUMBER, Vr::Lo, "1");
        assert!(ReferencedSop::read_from(&wrong_frame_vr).is_err());

        let mut wrong_segment_vr = base.clone();
        wrong_segment_vr.insert_str(tags::REFERENCED_SEGMENT_NUMBER, Vr::Is, "2");
        assert!(ReferencedSop::read_from(&wrong_segment_vr).is_err());

        // An empty segment list violates VM 1-n.
        let mut empty_segments = base.clone();
        insert_bytes(
            &mut empty_segments,
            tags::REFERENCED_SEGMENT_NUMBER,
            Vr::Us,
            Vec::new(),
        );
        assert!(ReferencedSop::read_from(&empty_segments).is_err());

        // Segment 0 is not 1-based.
        let invalid = ReferencedSop::new("1.2.3", "1.2.4").with_referenced_segment_numbers(vec![0]);
        assert!(invalid.validate().is_err());
        let mut zero_segment = base;
        insert_bytes(
            &mut zero_segment,
            tags::REFERENCED_SEGMENT_NUMBER,
            Vr::Us,
            vec![0, 0],
        );
        assert!(ReferencedSop::read_from(&zero_segment).is_err());
        assert!(ReferencedSop::new("1.2.3", "1.2.4")
            .with_referenced_frame_numbers(vec![0])
            .validate()
            .is_err());
    }

    #[test]
    fn pixel_origin_interpretation_round_trips_for_scoord() {
        let points2d = [(1.0, 2.0)];
        let scoord = SpatialCoordinates::new(GraphicType::Point, &points2d)
            .unwrap()
            .with_pixel_origin_interpretation(PixelOriginInterpretation::Volume);
        assert_eq!(
            scoord.pixel_origin_interpretation,
            Some(PixelOriginInterpretation::Volume)
        );
        let item = ContentItem::scoord(concept(), Relationship::Contains, scoord.clone());
        assert_eq!(
            item.dataset()
                .try_get_str(tags::PIXEL_ORIGIN_INTERPRETATION)
                .as_deref(),
            Some("VOLUME")
        );
        assert_eq!(
            item.dataset()
                .get_element(tags::PIXEL_ORIGIN_INTERPRETATION)
                .unwrap()
                .vr(),
            Vr::Cs
        );
        assert_eq!(item.scoord_value(), Some(scoord));

        // Absent means absent: no tag is written by the old constructors.
        let plain = SpatialCoordinates::new(GraphicType::Point, &points2d).unwrap();
        assert_eq!(plain.pixel_origin_interpretation, None);
        let item = ContentItem::scoord(concept(), Relationship::Contains, plain);
        assert!(!item.dataset().contains(&tags::PIXEL_ORIGIN_INTERPRETATION));

        // An invalid enumerated value is rejected, not read as absent.
        let mut bad = item.into_dataset();
        bad.insert_str(tags::PIXEL_ORIGIN_INTERPRETATION, Vr::Cs, "BOGUS");
        assert!(ContentItem::from_dataset(bad.clone())
            .scoord_value()
            .is_none());
        assert!(pixel_origin_interpretation_of(&bad).is_err());

        // A wrong VR is rejected too.
        let mut bad_vr = ContentItem::scoord(
            concept(),
            Relationship::Contains,
            SpatialCoordinates::new(GraphicType::Point, &points2d).unwrap(),
        )
        .into_dataset();
        bad_vr.insert_str(tags::PIXEL_ORIGIN_INTERPRETATION, Vr::Lo, "FRAME");
        assert!(ContentItem::from_dataset(bad_vr.clone())
            .scoord_value()
            .is_none());
        assert!(pixel_origin_interpretation_of(&bad_vr).is_err());
    }

    #[test]
    fn tcoord_referenced_datetimes_are_stored_single_values() {
        let point = |value: &str| {
            TemporalCoordinates::new(
                TemporalRangeType::Point,
                TemporalRange::DateTimes(vec![value.into()]),
            )
        };
        assert!(point("20260101120000-0500").is_ok());
        for bad in [
            "-20260101120000+0000",
            "20260101120000-20260101130000",
            "20260101120000&+0500",
            "20260101120000-0000",
        ] {
            assert!(point(bad).is_err(), "{bad}");
        }
    }
}
