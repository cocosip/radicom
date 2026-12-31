//! DIMSE command model and status codes (DIMSE-01).
//!
//! Commands always travel as Implicit VR Little Endian datasets. This module
//! builds and parses the command set; the dataset that follows a command is
//! handled by the protocol engine.

use crate::error::{NetworkError, Result};
use once_cell::sync::Lazy;
use radicom::model::buffer::MemoryBuffer;
use radicom::model::dataset::Dataset;
use radicom::model::element::DicomElement;
use radicom::model::item::DicomItem;
use radicom::model::padding::{trim_ae_title, trim_trailing_padding, trim_uid};
use radicom::model::tag::Tag;
use radicom::model::vr::Vr;
use std::collections::HashMap;
use std::sync::{Arc, RwLock};

/// Command set tags.
pub mod tag {
    use radicom::model::tag::Tag;

    /// Command Group Length (`(0000,0000)`).
    pub const COMMAND_GROUP_LENGTH: Tag = Tag::COMMAND_GROUP_LENGTH;
    /// Affected SOP Class UID (`(0000,0002)`).
    pub const AFFECTED_SOP_CLASS_UID: Tag = Tag::AFFECTED_SOP_CLASS_UID;
    /// Requested SOP Class UID (`(0000,0003)`).
    pub const REQUESTED_SOP_CLASS_UID: Tag = Tag::REQUESTED_SOP_CLASS_UID;
    /// Command Field (`(0000,0100)`).
    pub const COMMAND_FIELD: Tag = Tag::COMMAND_FIELD;
    /// Message ID (`(0000,0110)`).
    pub const MESSAGE_ID: Tag = Tag::MESSAGE_ID;
    /// Message ID Being Responded To (`(0000,0120)`).
    pub const MESSAGE_ID_BEING_RESPONDED_TO: Tag = Tag::MESSAGE_ID_BEING_RESPONDED_TO;
    /// Move Destination (`(0000,0600)`).
    pub const MOVE_DESTINATION: Tag = Tag::MOVE_DESTINATION;
    /// Priority (`(0000,0700)`).
    pub const PRIORITY: Tag = Tag::PRIORITY;
    /// Command Data Set Type (`(0000,0800)`).
    pub const COMMAND_DATA_SET_TYPE: Tag = Tag::COMMAND_DATA_SET_TYPE;
    /// Status (`(0000,0900)`).
    pub const STATUS: Tag = Tag::STATUS;
    /// Error Comment (`(0000,0902)`).
    pub const ERROR_COMMENT: Tag = Tag::ERROR_COMMENT;
    /// Affected SOP Instance UID (`(0000,1000)`).
    pub const AFFECTED_SOP_INSTANCE_UID: Tag = Tag::AFFECTED_SOP_INSTANCE_UID;
    /// Requested SOP Instance UID (`(0000,1001)`).
    pub const REQUESTED_SOP_INSTANCE_UID: Tag = Tag::REQUESTED_SOP_INSTANCE_UID;
    /// Event Type ID (`(0000,1002)`).
    pub const EVENT_TYPE_ID: Tag = Tag::EVENT_TYPE_ID;
    /// Attribute Identifier List (`(0000,1005)`).
    pub const ATTRIBUTE_IDENTIFIER_LIST: Tag = Tag::ATTRIBUTE_IDENTIFIER_LIST;
    /// Action Type ID (`(0000,1008)`).
    pub const ACTION_TYPE_ID: Tag = Tag::ACTION_TYPE_ID;
    /// Number of Remaining Sub-operations (`(0000,1020)`).
    pub const NUMBER_OF_REMAINING_SUBOPERATIONS: Tag = Tag::NUMBER_OF_REMAINING_SUBOPERATIONS;
    /// Number of Completed Sub-operations (`(0000,1021)`).
    pub const NUMBER_OF_COMPLETED_SUBOPERATIONS: Tag = Tag::NUMBER_OF_COMPLETED_SUBOPERATIONS;
    /// Number of Failed Sub-operations (`(0000,1022)`).
    pub const NUMBER_OF_FAILED_SUBOPERATIONS: Tag = Tag::NUMBER_OF_FAILED_SUBOPERATIONS;
    /// Number of Warning Sub-operations (`(0000,1023)`).
    pub const NUMBER_OF_WARNING_SUBOPERATIONS: Tag = Tag::NUMBER_OF_WARNING_SUBOPERATIONS;
    /// Move Originator Application Entity Title (`(0000,1030)`).
    pub const MOVE_ORIGINATOR_APPLICATION_ENTITY_TITLE: Tag =
        Tag::MOVE_ORIGINATOR_APPLICATION_ENTITY_TITLE;
    /// Move Originator Message ID (`(0000,1031)`).
    pub const MOVE_ORIGINATOR_MESSAGE_ID: Tag = Tag::MOVE_ORIGINATOR_MESSAGE_ID;
}

/// `(0000,0800)` value meaning "no dataset follows".
pub const NO_DATA_SET: u16 = 0x0101;

/// Priority element values (PS3.7 Table E.1-1): `MEDIUM = 0`, `HIGH = 1`,
/// `LOW = 2`. Declaration order follows the numeric order, so the derived `Ord`
/// means "medium before high before low".
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub enum Priority {
    #[default]
    /// Medium priority (`0`), the default when no value is sent.
    Medium,
    /// High priority (`1`).
    High,
    /// Low priority (`2`).
    Low,
}

impl Priority {
    /// The `(0000,0700)` element value for this priority.
    pub fn code(self) -> u16 {
        match self {
            Priority::Medium => 0,
            Priority::High => 1,
            Priority::Low => 2,
        }
    }

    /// Parses the `(0000,0700)` value; MEDIUM (0) is also the standard default
    /// when the element is absent or unknown.
    pub fn from_code(code: u16) -> Self {
        match code {
            1 => Priority::High,
            2 => Priority::Low,
            _ => Priority::Medium,
        }
    }
}

/// The 22 command fields, requests `bit15 = 0`, responses `bit15 = 1`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandField {
    /// C-STORE request (`0x0001`).
    CStoreRq,
    /// C-STORE response (`0x8001`).
    CStoreRsp,
    /// C-GET request (`0x0010`).
    CGetRq,
    /// C-GET response (`0x8010`).
    CGetRsp,
    /// C-FIND request (`0x0020`).
    CFindRq,
    /// C-FIND response (`0x8020`).
    CFindRsp,
    /// C-MOVE request (`0x0021`).
    CMoveRq,
    /// C-MOVE response (`0x8021`).
    CMoveRsp,
    /// C-ECHO request (`0x0030`).
    CEchoRq,
    /// C-ECHO response (`0x8030`).
    CEchoRsp,
    /// C-CANCEL request (`0x0FFF`).
    CCancelRq,
    /// N-EVENT-REPORT request (`0x0100`).
    NEventReportRq,
    /// N-EVENT-REPORT response (`0x8100`).
    NEventReportRsp,
    /// N-GET request (`0x0110`).
    NGetRq,
    /// N-GET response (`0x8110`).
    NGetRsp,
    /// N-SET request (`0x0120`).
    NSetRq,
    /// N-SET response (`0x8120`).
    NSetRsp,
    /// N-ACTION request (`0x0130`).
    NActionRq,
    /// N-ACTION response (`0x8130`).
    NActionRsp,
    /// N-CREATE request (`0x0140`).
    NCreateRq,
    /// N-CREATE response (`0x8140`).
    NCreateRsp,
    /// N-DELETE request (`0x0150`).
    NDeleteRq,
    /// N-DELETE response (`0x8150`).
    NDeleteRsp,
}

impl CommandField {
    /// The `(0000,0100)` value encoding this command.
    pub fn code(self) -> u16 {
        match self {
            CommandField::CStoreRq => 0x0001,
            CommandField::CStoreRsp => 0x8001,
            CommandField::CGetRq => 0x0010,
            CommandField::CGetRsp => 0x8010,
            CommandField::CFindRq => 0x0020,
            CommandField::CFindRsp => 0x8020,
            CommandField::CMoveRq => 0x0021,
            CommandField::CMoveRsp => 0x8021,
            CommandField::CEchoRq => 0x0030,
            CommandField::CEchoRsp => 0x8030,
            CommandField::CCancelRq => 0x0FFF,
            CommandField::NEventReportRq => 0x0100,
            CommandField::NEventReportRsp => 0x8100,
            CommandField::NGetRq => 0x0110,
            CommandField::NGetRsp => 0x8110,
            CommandField::NSetRq => 0x0120,
            CommandField::NSetRsp => 0x8120,
            CommandField::NActionRq => 0x0130,
            CommandField::NActionRsp => 0x8130,
            CommandField::NCreateRq => 0x0140,
            CommandField::NCreateRsp => 0x8140,
            CommandField::NDeleteRq => 0x0150,
            CommandField::NDeleteRsp => 0x8150,
        }
    }

    /// Parses a `(0000,0100)` value; `None` for an unknown command.
    pub fn from_code(code: u16) -> Option<Self> {
        Some(match code {
            0x0001 => CommandField::CStoreRq,
            0x8001 => CommandField::CStoreRsp,
            0x0010 => CommandField::CGetRq,
            0x8010 => CommandField::CGetRsp,
            0x0020 => CommandField::CFindRq,
            0x8020 => CommandField::CFindRsp,
            0x0021 => CommandField::CMoveRq,
            0x8021 => CommandField::CMoveRsp,
            0x0030 => CommandField::CEchoRq,
            0x8030 => CommandField::CEchoRsp,
            0x0FFF => CommandField::CCancelRq,
            0x0100 => CommandField::NEventReportRq,
            0x8100 => CommandField::NEventReportRsp,
            0x0110 => CommandField::NGetRq,
            0x8110 => CommandField::NGetRsp,
            0x0120 => CommandField::NSetRq,
            0x8120 => CommandField::NSetRsp,
            0x0130 => CommandField::NActionRq,
            0x8130 => CommandField::NActionRsp,
            0x0140 => CommandField::NCreateRq,
            0x8140 => CommandField::NCreateRsp,
            0x0150 => CommandField::NDeleteRq,
            0x8150 => CommandField::NDeleteRsp,
            _ => return None,
        })
    }

    /// True when bit 15 is clear, i.e. this is a request rather than a response.
    pub fn is_request(self) -> bool {
        self.code() & 0x8000 == 0
    }

    /// True when `(0000,0110) Message ID` belongs in this command set.
    ///
    /// PS3.7 Table E.1-1 lists Message ID for requests only: responses carry
    /// `(0000,0120) Message ID Being Responded To` instead, and C-CANCEL names
    /// the request it cancels with `(0000,0120)` too.
    pub fn writes_message_id(self) -> bool {
        self.is_request() && self != CommandField::CCancelRq
    }

    /// True when `(0000,0700) Priority` belongs in this command set.
    ///
    /// PS3.7 Table E.1-1 puts Priority on the four storage/query requests only
    /// (C-STORE, C-FIND, C-MOVE, C-GET). Responses, C-ECHO and the N-services
    /// have no such attribute, and sending one is a conformance defect that a
    /// strict peer may reject (NET-21).
    pub fn writes_priority(self) -> bool {
        matches!(
            self,
            CommandField::CStoreRq
                | CommandField::CFindRq
                | CommandField::CMoveRq
                | CommandField::CGetRq
        )
    }
}

/// A DIMSE command message: the typed view of a command dataset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Command {
    /// The `(0000,0100)` command field, always present.
    pub field: CommandField,
    /// `(0000,0002)` for requests, echoed back on responses.
    pub affected_sop_class_uid: Option<String>,
    /// `(0000,0003)`, N-services only.
    pub requested_sop_class_uid: Option<String>,
    /// `(0000,0110)` Message ID; requests only, answered via `(0000,0120)`.
    pub message_id: u16,
    /// `(0000,0120)`; on a response, and on a C-CANCEL request.
    pub message_id_being_responded_to: Option<u16>,
    /// `(0000,0900)`, responses only.
    pub status: Option<u16>,
    /// `(0000,0902)` Error Comment, truncated to the 64-byte LO limit.
    pub error_comment: Option<String>,
    /// `(0000,0700)` Priority, written by the four storage/query requests only.
    pub priority: Priority,
    /// True when `(0000,0800)` says no dataset follows.
    pub no_dataset: bool,
    /// `(0000,0600)` Move Destination, C-MOVE requests only.
    pub move_destination: Option<String>,
    /// `(0000,1000)` Affected SOP Instance UID; N-services reuse it on responses.
    pub affected_sop_instance_uid: Option<String>,
    /// `(0000,1001)` Requested SOP Instance UID, N-services only.
    pub requested_sop_instance_uid: Option<String>,
    /// `(0000,1005)` Attribute Identifier List, used by N-GET requests.
    pub attribute_identifier_list: Option<Vec<Tag>>,
    /// `(0000,1002)` Event Type ID, N-EVENT-REPORT messages.
    pub event_type_id: Option<u16>,
    /// `(0000,1008)` Action Type ID, N-ACTION messages.
    pub action_type_id: Option<u16>,
    /// `(0000,1030)` Move Originator AE Title, C-STORE requests from a C-MOVE.
    pub move_originator_ae_title: Option<String>,
    /// `(0000,1031)` Move Originator Message ID, C-STORE requests from a C-MOVE.
    pub move_originator_message_id: Option<u16>,
    /// `(0000,1020)` sub-operations still to run, C-GET/C-MOVE responses.
    pub remaining_suboperations: Option<u16>,
    /// `(0000,1021)` sub-operations completed, C-GET/C-MOVE responses.
    pub completed_suboperations: Option<u16>,
    /// `(0000,1022)` sub-operations failed, C-GET/C-MOVE responses.
    pub failed_suboperations: Option<u16>,
    /// `(0000,1023)` sub-operations with warnings, C-GET/C-MOVE responses.
    pub warning_suboperations: Option<u16>,
}

impl Command {
    /// A minimal request of the given field.
    ///
    /// `(0000,0800)` defaults to "no dataset follows": a request carries a
    /// dataset only when its service says so, and every service path that sends
    /// one assigns the field explicitly (C-FIND/C-MOVE/C-GET Identifiers,
    /// C-STORE datasets, N-service bodies). A bare request therefore never
    /// advertises a dataset that the peer would wait for (PS3.7 Table 9.3-5).
    pub fn request(field: CommandField, message_id: u16) -> Self {
        Command {
            field,
            affected_sop_class_uid: None,
            requested_sop_class_uid: None,
            message_id,
            message_id_being_responded_to: None,
            status: None,
            error_comment: None,
            priority: Priority::default(),
            no_dataset: true,
            move_destination: None,
            affected_sop_instance_uid: None,
            requested_sop_instance_uid: None,
            attribute_identifier_list: None,
            event_type_id: None,
            action_type_id: None,
            move_originator_ae_title: None,
            move_originator_message_id: None,
            remaining_suboperations: None,
            completed_suboperations: None,
            failed_suboperations: None,
            warning_suboperations: None,
        }
    }

    /// A minimal response echoing `request`.
    ///
    /// `None` when `request` has no response counterpart (a response field, or
    /// C-CANCEL): answering it is meaningless, and the caller decides between
    /// aborting the association and dropping the message.
    pub fn response(request: &Command, status: u16) -> Option<Self> {
        let field = response_field(request.field)?;
        let mut out = Command::request(field, request.message_id);
        out.message_id_being_responded_to = Some(request.message_id);
        out.status = Some(status);
        let requested = crate::nservice::uses_requested_uids(request.field);
        out.affected_sop_class_uid = request.affected_sop_class_uid.clone().or_else(|| {
            requested
                .then(|| request.requested_sop_class_uid.clone())
                .flatten()
        });
        out.affected_sop_instance_uid = request.affected_sop_instance_uid.clone().or_else(|| {
            requested
                .then(|| request.requested_sop_instance_uid.clone())
                .flatten()
        });
        // PS3.7: an N-ACTION / N-EVENT-REPORT reply carries the Action Type ID /
        // Event Type ID the request supplied, even on a failure reply.
        if request.field == CommandField::NEventReportRq {
            out.event_type_id = request.event_type_id;
        }
        if request.field == CommandField::NActionRq {
            out.action_type_id = request.action_type_id;
        }
        out.no_dataset = true;
        Some(out)
    }

    /// Builds the command dataset in wire order.
    ///
    /// `(0000,0000)` is not stored here: the writer inserts it when the command
    /// set is encoded, so it can never disagree with the encoded bytes.
    pub fn to_dataset(&self) -> Dataset {
        let mut ds = Dataset::new();
        // required ordering: group length first, then ascending tags
        // PS3.7 §6.3 requires (0000,0000) in every command set. The writer
        // recalculates a group length that is present but no longer invents a
        // missing one (L2), so the placeholder goes in here.
        ds.insert_value_with_vr(tag::COMMAND_GROUP_LENGTH, Vr::Ul, 0u32);
        insert_us(&mut ds, tag::COMMAND_FIELD, self.field.code());
        if let Some(uid) = &self.affected_sop_class_uid {
            ds.insert_str(tag::AFFECTED_SOP_CLASS_UID, Vr::Ui, uid);
        }
        if let Some(uid) = &self.requested_sop_class_uid {
            ds.insert_str(tag::REQUESTED_SOP_CLASS_UID, Vr::Ui, uid);
        }
        if self.field.writes_message_id() {
            insert_us(&mut ds, tag::MESSAGE_ID, self.message_id);
        }
        if let Some(id) = self.message_id_being_responded_to {
            insert_us(&mut ds, tag::MESSAGE_ID_BEING_RESPONDED_TO, id);
        }
        if let Some(status) = self.status {
            insert_us(&mut ds, tag::STATUS, status);
        }
        if let Some(comment) = &self.error_comment {
            // PS3.7 §6.3: a command set uses the default character repertoire
            // and cannot carry (0008,0005), so non-ASCII text (a localized OS
            // error, for instance) is downgraded instead of making the whole
            // command set unencodable. Sanitize before truncating so the full
            // LO budget of 64 bytes stays usable.
            ds.insert_str(
                tag::ERROR_COMMENT,
                Vr::Lo,
                truncate_lo(&ascii_lossy(comment)),
            );
        }
        // PS3.7 Table E.1-1: only the four storage/query requests carry it
        if self.field.writes_priority() {
            insert_us(&mut ds, tag::PRIORITY, self.priority.code());
        }
        // C-CANCEL-RQ never carries a dataset and must report 0101H here
        // (PS3.7 §9.3.2.3 Table 9.3-5); force it regardless of `no_dataset`.
        if self.no_dataset || self.field == CommandField::CCancelRq {
            insert_us(&mut ds, tag::COMMAND_DATA_SET_TYPE, NO_DATA_SET);
        } else {
            // 0x0001 = "dataset follows, not UID-addressed"
            insert_us(&mut ds, tag::COMMAND_DATA_SET_TYPE, 0x0001u16);
        }
        if let Some(dest) = &self.move_destination {
            ds.insert_str(tag::MOVE_DESTINATION, Vr::Ae, dest);
        }
        if let Some(uid) = &self.affected_sop_instance_uid {
            ds.insert_str(tag::AFFECTED_SOP_INSTANCE_UID, Vr::Ui, uid);
        }
        if let Some(uid) = &self.requested_sop_instance_uid {
            ds.insert_str(tag::REQUESTED_SOP_INSTANCE_UID, Vr::Ui, uid);
        }
        if let Some(tags) = &self.attribute_identifier_list {
            let mut bytes = Vec::with_capacity(tags.len() * 4);
            for tag in tags {
                // The dataset buffer is host order in memory (docs); the writer
                // encodes the wire order for the transfer syntax.
                bytes.extend_from_slice(&tag.group().to_ne_bytes());
                bytes.extend_from_slice(&tag.element().to_ne_bytes());
            }
            ds.insert_or_update(DicomItem::Element(DicomElement::new_bytes(
                tag::ATTRIBUTE_IDENTIFIER_LIST,
                Vr::At,
                Arc::new(MemoryBuffer::from(bytes)),
            )));
        }
        if let Some(id) = self.event_type_id {
            insert_us(&mut ds, tag::EVENT_TYPE_ID, id);
        }
        if let Some(id) = self.action_type_id {
            insert_us(&mut ds, tag::ACTION_TYPE_ID, id);
        }
        if let Some(ae) = &self.move_originator_ae_title {
            ds.insert_str(tag::MOVE_ORIGINATOR_APPLICATION_ENTITY_TITLE, Vr::Ae, ae);
        }
        if let Some(id) = self.move_originator_message_id {
            insert_us(&mut ds, tag::MOVE_ORIGINATOR_MESSAGE_ID, id);
        }
        if let Some(n) = self.remaining_suboperations {
            insert_us(&mut ds, tag::NUMBER_OF_REMAINING_SUBOPERATIONS, n);
        }
        if let Some(n) = self.completed_suboperations {
            insert_us(&mut ds, tag::NUMBER_OF_COMPLETED_SUBOPERATIONS, n);
        }
        if let Some(n) = self.failed_suboperations {
            insert_us(&mut ds, tag::NUMBER_OF_FAILED_SUBOPERATIONS, n);
        }
        if let Some(n) = self.warning_suboperations {
            insert_us(&mut ds, tag::NUMBER_OF_WARNING_SUBOPERATIONS, n);
        }

        // The group length is not computed here: the writer recalculates it
        // when the command set is encoded (NET-15). Encoding it twice per
        // message was pure overhead.
        ds
    }

    /// Encodes this command set directly as Implicit VR Little Endian.
    ///
    /// Byte-for-byte what a generic writer produces for [`Command::to_dataset`]
    /// with group lengths kept, but without building the `Dataset` or one
    /// `MemoryBuffer` per field: the send path allocates only the output vector.
    ///
    /// `(0000,0000)` is written first (PS3.7 §6.3) and backpatched with the
    /// encoded size of everything after itself (PS3.5 §7.2). Text is limited to
    /// the default repertoire, which is why a non-ASCII UID/AE is an error while
    /// an Error Comment is downgraded by `ascii_lossy` like `to_dataset` does.
    ///
    /// `out` is left unchanged when encoding fails.
    pub fn encode_into(&self, out: &mut Vec<u8>) -> Result<()> {
        let start = out.len();
        match self.encode_into_inner(out) {
            Ok(()) => Ok(()),
            Err(error) => {
                out.truncate(start);
                Err(error)
            }
        }
    }

    fn encode_into_inner(&self, out: &mut Vec<u8>) -> Result<()> {
        // (0000,0000) is a 12-byte UL element: tag, length, placeholder value.
        // The body length is only known after the rest is written, so the value
        // is backpatched below instead of being reserved as a nested dataset.
        out.extend_from_slice(&tag::COMMAND_GROUP_LENGTH.group().to_le_bytes());
        out.extend_from_slice(&tag::COMMAND_GROUP_LENGTH.element().to_le_bytes());
        out.extend_from_slice(&4u32.to_le_bytes());
        let value_at = out.len();
        out.extend_from_slice(&0u32.to_le_bytes());
        let body_start = out.len();

        // Ascending tag order, the same order `Dataset` sorts into (PS3.5 §7.1).
        if let Some(uid) = &self.affected_sop_class_uid {
            write_text(out, tag::AFFECTED_SOP_CLASS_UID, Vr::Ui, uid)?;
        }
        if let Some(uid) = &self.requested_sop_class_uid {
            write_text(out, tag::REQUESTED_SOP_CLASS_UID, Vr::Ui, uid)?;
        }
        write_us(out, tag::COMMAND_FIELD, self.field.code())?;
        if self.field.writes_message_id() {
            write_us(out, tag::MESSAGE_ID, self.message_id)?;
        }
        if let Some(id) = self.message_id_being_responded_to {
            write_us(out, tag::MESSAGE_ID_BEING_RESPONDED_TO, id)?;
        }
        if let Some(dest) = &self.move_destination {
            write_text(out, tag::MOVE_DESTINATION, Vr::Ae, dest)?;
        }
        // PS3.7 Table E.1-1: only the four storage/query requests carry it
        if self.field.writes_priority() {
            write_us(out, tag::PRIORITY, self.priority.code())?;
        }
        // C-CANCEL-RQ never carries a dataset and must report 0101H here
        // (PS3.7 §9.3.2.3 Table 9.3-5); force it regardless of `no_dataset`.
        let data_set_type = if self.no_dataset || self.field == CommandField::CCancelRq {
            NO_DATA_SET
        } else {
            // 0x0001 = "dataset follows, not UID-addressed"
            0x0001u16
        };
        write_us(out, tag::COMMAND_DATA_SET_TYPE, data_set_type)?;
        if let Some(status) = self.status {
            write_us(out, tag::STATUS, status)?;
        }
        if let Some(comment) = &self.error_comment {
            // Same downgrade as `to_dataset`: the command set cannot declare a
            // character set (PS3.7 §6.3), and sanitizing before truncating keeps
            // the whole 64-byte LO budget.
            write_text(
                out,
                tag::ERROR_COMMENT,
                Vr::Lo,
                &truncate_lo(&ascii_lossy(comment)),
            )?;
        }
        if let Some(uid) = &self.affected_sop_instance_uid {
            write_text(out, tag::AFFECTED_SOP_INSTANCE_UID, Vr::Ui, uid)?;
        }
        if let Some(uid) = &self.requested_sop_instance_uid {
            write_text(out, tag::REQUESTED_SOP_INSTANCE_UID, Vr::Ui, uid)?;
        }
        if let Some(id) = self.event_type_id {
            write_us(out, tag::EVENT_TYPE_ID, id)?;
        }
        if let Some(tags) = &self.attribute_identifier_list {
            let mut bytes = Vec::with_capacity(tags.len() * 4);
            for tag in tags {
                // the wire is Little Endian, unlike the dataset buffer's host order
                bytes.extend_from_slice(&tag.group().to_le_bytes());
                bytes.extend_from_slice(&tag.element().to_le_bytes());
            }
            write_command_element(out, tag::ATTRIBUTE_IDENTIFIER_LIST, Vr::At, &bytes)?;
        }
        if let Some(id) = self.action_type_id {
            write_us(out, tag::ACTION_TYPE_ID, id)?;
        }
        if let Some(n) = self.remaining_suboperations {
            write_us(out, tag::NUMBER_OF_REMAINING_SUBOPERATIONS, n)?;
        }
        if let Some(n) = self.completed_suboperations {
            write_us(out, tag::NUMBER_OF_COMPLETED_SUBOPERATIONS, n)?;
        }
        if let Some(n) = self.failed_suboperations {
            write_us(out, tag::NUMBER_OF_FAILED_SUBOPERATIONS, n)?;
        }
        if let Some(n) = self.warning_suboperations {
            write_us(out, tag::NUMBER_OF_WARNING_SUBOPERATIONS, n)?;
        }
        if let Some(ae) = &self.move_originator_ae_title {
            write_text(
                out,
                tag::MOVE_ORIGINATOR_APPLICATION_ENTITY_TITLE,
                Vr::Ae,
                ae,
            )?;
        }
        if let Some(id) = self.move_originator_message_id {
            write_us(out, tag::MOVE_ORIGINATOR_MESSAGE_ID, id)?;
        }

        let body_len = u32::try_from(out.len() - body_start)
            .map_err(|_| NetworkError::protocol("command set is too large to encode"))?;
        out[value_at..value_at + 4].copy_from_slice(&body_len.to_le_bytes());
        Ok(())
    }

    /// Parses a command dataset (: always Implicit VR Little Endian).
    pub fn from_dataset(ds: &Dataset) -> Result<Self> {
        let code: u16 = ds
            .get(tag::COMMAND_FIELD)
            .map_err(|_| NetworkError::protocol("command set has no CommandField"))?;
        let field =
            CommandField::from_code(code).ok_or(NetworkError::protocol("unknown command field"))?;

        let attribute_identifier_list = if ds.contains(&tag::ATTRIBUTE_IDENTIFIER_LIST) {
            let element = ds
                .get_element(tag::ATTRIBUTE_IDENTIFIER_LIST)
                .map_err(|_| {
                    NetworkError::protocol("Attribute Identifier List is not an element")
                })?;
            let Some(buffer) = element.value().as_buffer() else {
                return Err(NetworkError::protocol(
                    "Attribute Identifier List is not binary",
                ));
            };
            let bytes = buffer.data()?;
            if bytes.len() % 4 != 0 {
                return Err(NetworkError::protocol(
                    "Attribute Identifier List has an invalid length",
                ));
            }
            let tags = bytes
                .as_chunks::<4>()
                .0
                .iter()
                .map(|chunk| {
                    Tag::new(
                        u16::from_ne_bytes([chunk[0], chunk[1]]),
                        u16::from_ne_bytes([chunk[2], chunk[3]]),
                    )
                })
                .collect();
            Some(tags)
        } else {
            None
        };
        let data_set_type: u16 = ds
            .get(tag::COMMAND_DATA_SET_TYPE)
            .map_err(|_| NetworkError::protocol("command set has no Command Data Set Type"))?;
        // PS3.7: only 0101H means absent; fo-dicom uses 0202H for a dataset.
        let message_id = ds.get(tag::MESSAGE_ID).ok();
        if field.writes_message_id() && message_id.is_none() {
            return Err(NetworkError::protocol("request Message ID is missing"));
        }
        let message_id_being_responded_to = ds.get(tag::MESSAGE_ID_BEING_RESPONDED_TO).ok();
        if (!field.is_request() || field == CommandField::CCancelRq)
            && message_id_being_responded_to.is_none()
        {
            return Err(NetworkError::protocol(
                "response Message ID Being Responded To is missing",
            ));
        }
        // PS3.7 Table 9.3-4 / Annex C: a response is interpreted only through
        // Status (0000,0900), whose absence is enforced by each service's
        // `from_command` (a request-only decode must not require it). Deliberately
        // not rejected here: this decoder runs before an announced dataset has
        // been consumed, so failing here would turn a request-scoped fault into
        // an association-level one (and leave the dataset unread). (0000,0800)
        // *is* required above: without it this side cannot know whether a dataset
        // follows, which is a genuine PS3.8 protocol error.

        Ok(Command {
            field,
            affected_sop_class_uid: ds
                .try_get_str(tag::AFFECTED_SOP_CLASS_UID)
                .map(|value| trim_uid(&value).to_string()),
            requested_sop_class_uid: ds
                .try_get_str(tag::REQUESTED_SOP_CLASS_UID)
                .map(|value| trim_uid(&value).to_string()),
            message_id: message_id.unwrap_or(0),
            message_id_being_responded_to,
            status: ds.get(tag::STATUS).ok(),
            error_comment: ds
                .try_get_str(tag::ERROR_COMMENT)
                .map(|value| trim_trailing_padding(&value).to_string()),
            priority: Priority::from_code(ds.get_or(tag::PRIORITY, 0u16)),
            no_dataset: data_set_type == NO_DATA_SET,
            move_destination: ds
                .try_get_str(tag::MOVE_DESTINATION)
                .map(|value| trim_ae_title(&value).to_string()),
            affected_sop_instance_uid: ds
                .try_get_str(tag::AFFECTED_SOP_INSTANCE_UID)
                .map(|value| trim_uid(&value).to_string()),
            requested_sop_instance_uid: ds
                .try_get_str(tag::REQUESTED_SOP_INSTANCE_UID)
                .map(|value| trim_uid(&value).to_string()),
            attribute_identifier_list,
            event_type_id: ds.get(tag::EVENT_TYPE_ID).ok(),
            action_type_id: ds.get(tag::ACTION_TYPE_ID).ok(),
            move_originator_ae_title: ds
                .try_get_str(tag::MOVE_ORIGINATOR_APPLICATION_ENTITY_TITLE)
                .map(|value| trim_ae_title(&value).to_string()),
            move_originator_message_id: ds.get(tag::MOVE_ORIGINATOR_MESSAGE_ID).ok(),
            remaining_suboperations: ds.get(tag::NUMBER_OF_REMAINING_SUBOPERATIONS).ok(),
            completed_suboperations: ds.get(tag::NUMBER_OF_COMPLETED_SUBOPERATIONS).ok(),
            failed_suboperations: ds.get(tag::NUMBER_OF_FAILED_SUBOPERATIONS).ok(),
            warning_suboperations: ds.get(tag::NUMBER_OF_WARNING_SUBOPERATIONS).ok(),
        })
    }
}

/// The response counterpart of a request field.
pub fn response_field(request: CommandField) -> Option<CommandField> {
    Some(match request {
        CommandField::CStoreRq => CommandField::CStoreRsp,
        CommandField::CGetRq => CommandField::CGetRsp,
        CommandField::CFindRq => CommandField::CFindRsp,
        CommandField::CMoveRq => CommandField::CMoveRsp,
        CommandField::CEchoRq => CommandField::CEchoRsp,
        CommandField::NEventReportRq => CommandField::NEventReportRsp,
        CommandField::NGetRq => CommandField::NGetRsp,
        CommandField::NSetRq => CommandField::NSetRsp,
        CommandField::NActionRq => CommandField::NActionRsp,
        CommandField::NCreateRq => CommandField::NCreateRsp,
        CommandField::NDeleteRq => CommandField::NDeleteRsp,
        // responses and C-CANCEL have no counterpart
        _ => return None,
    })
}

/// Inserts a `u16` as a binary US value.
///
/// `Dataset::insert_value` maps integers through their string preference
/// (`Vr::Is`), which is right for ordinary datasets but wrong for the command
/// set, where PS3.5 §7.7 fixes every field's VR.
fn insert_us(ds: &mut Dataset, tag: Tag, value: u16) -> &mut Dataset {
    ds.insert_or_update(DicomItem::Element(DicomElement::new_bytes(
        tag,
        Vr::Us,
        // host order in memory (docs), not the wire order
        Arc::new(MemoryBuffer::from(value.to_ne_bytes().to_vec())),
    )))
}

/// Writes one leaf element of a command set directly as Implicit VR Little
/// Endian (PS3.5 §7.8): tag, 32-bit length, value, even-length pad.
fn write_command_element(out: &mut Vec<u8>, tag: Tag, vr: Vr, value: &[u8]) -> Result<()> {
    let padded = value.len() + value.len() % 2;
    let length = u32::try_from(padded)
        .map_err(|_| NetworkError::protocol("command set value is too large to encode"))?;
    if length == u32::MAX {
        return Err(NetworkError::protocol(
            "command set value collides with the undefined length marker",
        ));
    }
    out.extend_from_slice(&tag.group().to_le_bytes());
    out.extend_from_slice(&tag.element().to_le_bytes());
    out.extend_from_slice(&length.to_le_bytes());
    out.extend_from_slice(value);
    if padded != value.len() {
        out.push(vr.padding());
    }
    Ok(())
}

/// A `u16` command value as wire-order US.
fn write_us(out: &mut Vec<u8>, tag: Tag, value: u16) -> Result<()> {
    write_command_element(out, tag, Vr::Us, &value.to_le_bytes())
}

/// A command-set text value in the default repertoire: non-ASCII text is an
/// error, as it is for the generic writer under the command set's implicit
/// ISO-IR 6 (PS3.7 §6.3).
fn write_text(out: &mut Vec<u8>, tag: Tag, vr: Vr, text: &str) -> Result<()> {
    let value = command_text_value(&tag, vr, text)?;
    write_command_element(out, tag, vr, value.as_bytes())
}

/// Canonicalizes and validates a command-set text value exactly as the
/// generic writer does for the same tag, except that command AE/UI fields are
/// single-valued (PS3.7 Table E.1-1).
pub(crate) fn command_text_value<'a>(_tag: &Tag, vr: Vr, text: &'a str) -> Result<&'a str> {
    match vr {
        Vr::Ae => {
            if text.is_empty() {
                return Ok("");
            }
            let value = trim_ae_title(text);
            if value.is_empty() || value.contains('\\') {
                return Err(NetworkError::protocol(
                    "command set AE title is invalid (single-valued 1..=16 printable ASCII)",
                ));
            }
            radicom::validation::validate_single(Vr::Ae, value).map_err(|_| {
                NetworkError::protocol(
                    "command set AE title is invalid (single-valued 1..=16 printable ASCII)",
                )
            })?;
            Ok(value)
        }
        Vr::Ui => {
            let value = trim_uid(text);
            if value.is_empty() {
                return Ok("");
            }
            if value.contains('\\') {
                return Err(NetworkError::protocol(
                    "command set UID is invalid (single-valued valid UID)",
                ));
            }
            radicom::validation::validate_single(Vr::Ui, value).map_err(|_| {
                NetworkError::protocol("command set UID is invalid (single-valued valid UID)")
            })?;
            Ok(value)
        }
        _ => {
            if !text.is_ascii() || text.contains('\0') {
                return Err(NetworkError::protocol(
                    "command set text requires the default character repertoire",
                ));
            }
            Ok(text)
        }
    }
}

/// Truncates an error comment to the LO length limit of 64 bytes.
pub fn truncate_lo(comment: &str) -> String {
    const LIMIT: usize = 64;
    if comment.len() <= LIMIT {
        return comment.to_string();
    }
    // cut on a char boundary so multi-byte text stays valid
    let mut end = LIMIT;
    while end > 0 && !comment.is_char_boundary(end) {
        end -= 1;
    }
    comment[..end].to_string()
}

/// Downgrades text to the default character repertoire: every non-ASCII
/// character becomes `?`.
///
/// A command set cannot declare a character set (PS3.7 §6.3), so localized
/// text such as an OS error would otherwise fail the writer's default-repertoire
/// check and take the association down with it.
fn ascii_lossy(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_ascii() { c } else { '?' })
        .collect()
}

/// Classification of a status code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusState {
    /// `0x0000`: the operation completed successfully.
    Success,
    /// `0xFF00`/`0xFF01`: more responses will follow.
    Pending,
    /// `0xFE00`: the peer cancelled the operation.
    Cancel,
    /// `0x0001`, `0x0107`, `0x0116` or the `Bxxx` family: completed with warnings.
    Warning,
    /// Any other code: the operation failed.
    Failure,
}

impl StatusState {
    /// True when the peer will send more responses for this message.
    pub fn is_pending(self) -> bool {
        self == StatusState::Pending
    }
}

/// Service-class context for status descriptions whose wording differs by
/// operation family.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StatusServiceClass {
    /// Use the generic PS3.7/PS3.4 wording.
    Generic,
    /// Storage service classes (C-STORE and related operations).
    Storage,
    /// Query/Retrieve service classes (C-FIND, C-GET and C-MOVE).
    QueryRetrieve,
    /// Print Management service classes (PS3.4 Annex H).
    ///
    /// Their exact status codes share the `Bxxx`/`Cxxx` ranges with other
    /// services (`0xB000` is both a Query/Retrieve sub-operation warning and a
    /// Print Management warning), so only the service class tells them apart.
    PrintManagement,
    /// Media Creation Management (PS3.4 Annex I).
    MediaCreation,
}

/// A status code with its classification and optional comment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    /// The numeric status code carried in `(0000,0900)`.
    pub code: u16,
    /// The classification derived from `code`.
    pub state: StatusState,
    /// Optional detail the handler supplied when it built the status.
    pub comment: Option<String>,
}

impl Status {
    /// A status for `code`, with the classification derived from it.
    pub fn new(code: u16) -> Self {
        Status {
            code,
            state: classify(code),
            comment: None,
        }
    }

    /// A status for `code` carrying `comment` as its detail.
    pub fn with_comment(code: u16, comment: impl Into<String>) -> Self {
        Status {
            code,
            state: classify(code),
            comment: Some(comment.into()),
        }
    }

    /// True when this is the success status (`0x0000`).
    pub fn is_success(&self) -> bool {
        self.state == StatusState::Success
    }

    /// True when more responses are expected for this message.
    pub fn is_pending(&self) -> bool {
        self.state == StatusState::Pending
    }

    /// Returns the standard generic description for this status code.
    ///
    /// Some DICOM service classes assign different wording to the same code
    /// (for example `A900`); callers that need that distinction should keep
    /// the service class alongside the numeric code.
    pub fn description(&self) -> &'static str {
        status_description(self.code)
    }

    /// Returns a description using the supplied service-class context.
    pub fn description_for(&self, service_class: StatusServiceClass) -> &'static str {
        status_description_for_service_class(self.code, service_class)
    }

    /// The fo-dicom-style wildcard pattern for this code (`Bxxx`, `Cxxx`,
    /// `A7xx`, `A9xx`) or its exact four-digit form, e.g. for logging.
    pub fn pattern(&self) -> String {
        status_pattern(self.code)
    }
}

/// Returns a generic PS3.7/PS3.4 description for a DIMSE status code.
///
/// Mirrors fo-dicom `DicomStatus.Lookup`: exact codes first, then the
/// wildcard families (`A7xx`, `A9xx`, `Bxxx`, `Cxxx`).
pub fn status_description(code: u16) -> &'static str {
    match code {
        0x0000 => "Success",
        0x0001 => "Warning",
        0x0107 => "Attribute list error",
        0x0116 => "Attribute Value Out of Range",
        0x0106 => "Invalid attribute value",
        0x0110 => "Processing failure",
        0x0111 => "Duplicate SOP instance",
        0x0112 => "No Such object instance",
        0x0113 => "No such event type",
        0x0114 => "No such argument",
        0x0115 => "Invalid argument value",
        0x0117 => "Invalid object instance",
        0x0118 => "No Such SOP class",
        0x0119 => "Class-instance conflict",
        0x0120 => "Missing attribute",
        0x0121 => "Missing attribute value",
        0x0122 => "Refused: SOP class not supported",
        0x0123 => "No such action type",
        0x0210 => "Duplicate invocation",
        0x0211 => "Unrecognized operation",
        0x0212 => "Mistyped argument",
        0x0213 => "Resource limitation",
        0xFE00 => "Cancel",
        0xFF00 => "Pending",
        0xFF01 => "Pending with warning",
        0xA700 => "Out of resources",
        0xA701 => "Unable to calculate number of matches",
        0xA702 => "Unable to perform sub-operations",
        0xA703..=0xA7FF => "Out of resources",
        0xA801 => "Move destination unknown",
        0xA900..=0xA9FF => "Identifier or data set does not match SOP class",
        0xB000..=0xBFFF => "Completed with warnings",
        0xC000..=0xCFFF => "Unable to process",
        _ => "Unknown status",
    }
}

/// The fo-dicom-style pattern for a status code: fixed hex nibbles with `x`
/// wildcards for the mask families, otherwise the exact four-digit code.
pub fn status_pattern(code: u16) -> String {
    match code {
        0xB000..=0xBFFF => "Bxxx".to_string(),
        0xC000..=0xCFFF => "Cxxx".to_string(),
        0xA700..=0xA7FF => "A7xx".to_string(),
        0xA900..=0xA9FF => "A9xx".to_string(),
        _ => format!("{code:04X}"),
    }
}

/// Caller-registered status descriptions, keyed by code and service class.
///
/// Mirrors fo-dicom's `DicomStatus.AddKnownDicomStatuses`: applications can add
/// wording for private or newer status codes without rebuilding the crate.
static STATUS_DESCRIPTIONS: Lazy<RwLock<HashMap<(u16, StatusServiceClass), &'static str>>> =
    Lazy::new(|| RwLock::new(HashMap::new()));

/// Registers a description for `(code, service_class)`, overriding the built-in
/// wording. Descriptions are `&'static str` so the lookup stays allocation-free.
pub fn register_status_description(
    code: u16,
    service_class: StatusServiceClass,
    description: &'static str,
) {
    STATUS_DESCRIPTIONS
        .write()
        .unwrap_or_else(|poison| poison.into_inner())
        .insert((code, service_class), description);
}

/// Returns a status description with service-class-specific wording where the
/// DICOM standard assigns different meanings to the same numeric code.
///
/// A description registered through [`register_status_description`] wins over
/// the built-in table.
pub fn status_description_for_service_class(
    code: u16,
    service_class: StatusServiceClass,
) -> &'static str {
    if let Some(description) = STATUS_DESCRIPTIONS
        .read()
        .unwrap_or_else(|poison| poison.into_inner())
        .get(&(code, service_class))
    {
        return description;
    }
    match (code, service_class) {
        (0xA900, StatusServiceClass::Storage) => "Data set does not match SOP class",
        (0xA900, StatusServiceClass::QueryRetrieve) => "Identifier does not match SOP class",
        (code, StatusServiceClass::PrintManagement) => {
            print_management_description(code).unwrap_or_else(|| status_description(code))
        }
        (code, StatusServiceClass::MediaCreation) => {
            media_creation_description(code).unwrap_or_else(|| status_description(code))
        }
        _ => status_description(code),
    }
}

/// Print Management statuses (PS3.4 H.4, fo-dicom `DicomStatus` print family).
fn print_management_description(code: u16) -> Option<&'static str> {
    Some(match code {
        0xB000 => "Memory allocation not supported",
        0xB601 => "Film session printing (collation) is not supported",
        0xB602 => {
            "Film session SOP instance hierarchy does not contain image box SOP instances (empty page)"
        }
        0xB603 => {
            "Film box SOP instance hierarchy does not contain image box SOP instances (empty page)"
        }
        0xB604 => "Image size is larger than image box size, the image has been demagnified",
        0xB605 => {
            "Requested min density or max density outside of printer's operating range"
        }
        0xB609 => "Image size is larger than the image box size, the Image has been cropped to fit",
        0xB60A => {
            "Image size or combined print image size is larger than the image box size, image or combined print image has been decimated to fit"
        }
        0xC600 => "Film session SOP instance hierarchy does not contain film box SOP instances",
        0xC601 => "Unable to create Print Job SOP Instance; print queue is full",
        0xC603 => "Image size is larger than image box size",
        0xC605 => "Insufficient memory in printer to store the image",
        0xC613 => "Combined Print Image size is larger than the Image Box size",
        0xC616 => {
            "There is an existing film box that has not been printed and N-ACTION at the Film Session level is not supported."
        }
        _ => return None,
    })
}

/// Media Creation Management statuses (PS3.4 I.4, fo-dicom `DicomStatus`).
fn media_creation_description(code: u16) -> Option<&'static str> {
    Some(match code {
        0xA510 => {
            "Refused because an Initiate Media Creation action has already been received for this SOP Instance"
        }
        0xC201 => "Media creation request already completed",
        0xC202 => "Media creation request already in progress and cannot be interrupted",
        0xC203 => "Cancellation denied for unspecified reason",
        _ => return None,
    })
}

/// Classifies a status code, resolving mask classes best-match.
pub fn classify(code: u16) -> StatusState {
    // exact matches first
    if let Some(state) = exact_state(code) {
        return state;
    }
    // then the mask families: Bxxx warnings, Cxxx failures
    if code & 0xF000 == 0xB000 {
        return StatusState::Warning;
    }
    if code & 0xF000 == 0xC000 {
        return StatusState::Failure;
    }
    // every other code is a failure (PS3.7 only defines FF00/FF01 as pending)
    StatusState::Failure
}

fn exact_state(code: u16) -> Option<StatusState> {
    Some(match code {
        0x0000 => StatusState::Success,
        // 0x0001 (Warning), 0x0107 (Attribute List Error) and 0x0116 (Attribute
        // Value Out of Range) are the only PS3.7 Annex C warning codes. 0x0002
        // and 0x0108 are not defined there (fo-dicom's Lookup falls back to
        // ProcessingFailure), so an unknown code is a failure, not a warning.
        0x0001 | 0x0107 | 0x0116 => StatusState::Warning,
        // 0xFF00/0xFF01 are the only pending statuses; DIMSE-N codes such as
        // 0x0106 (Invalid attribute value) are failures, not pending
        0xFF00 | 0xFF01 => StatusState::Pending,
        0xFE00 => StatusState::Cancel,
        _ => return None,
    })
}

/// The generic status codes (/ PS3.7 Annex C), usable as constants.
///
/// A few numeric codes carry a service-class-specific name: `0xA900` is
/// "Identifier does not match SOP Class" in Query/Retrieve and "Data Set does
/// not match SOP Class" in Storage, and `0xA700` is "Refused: Out of resources"
/// in both. Those shared values are kept as separate, correctly named constants
/// rather than collapsed into an opaque alias.
pub mod status {
    /// Success (`0x0000`), the terminal success status (PS3.7 Annex C).
    pub const SUCCESS: u16 = 0x0000;
    /// Cancel (`0xFE00`), the reply to C-CANCEL (PS3.7 Annex C).
    pub const CANCEL: u16 = 0xFE00;
    /// Pending (`0xFF00`): the operation is still running (PS3.7 Annex C).
    pub const PENDING: u16 = 0xFF00;
    /// Pending with warning (`0xFF01`): more responses follow (PS3.7 Annex C).
    pub const PENDING_WARNING: u16 = 0xFF01;
    /// Processing failure (`0x0110`), a generic failure (PS3.7 Annex C).
    pub const PROCESSING_FAILURE: u16 = 0x0110;
    /// "Refused: SOP Class Not Supported" (`0x0122`) (PS3.7 Annex C).
    pub const SOP_CLASS_NOT_SUPPORTED: u16 = 0x0122;
    /// "Refused: Out of Resources" (`0xA700`), shared by all service classes.
    pub const OUT_OF_RESOURCES: u16 = 0xA700;
    /// "Unable to process" (`0xC000`), the head of the `Cxxx` failure family.
    pub const UNABLE_TO_PROCESS: u16 = 0xC000;
    /// Query/Retrieve: "Identifier does not match SOP Class" (PS3.7 Annex C).
    pub const IDENTIFIER_DOES_NOT_MATCH_SOP_CLASS: u16 = 0xA900;
    // storage
    /// Storage: "Refused: Out of Resources" (PS3.7 Annex C).
    pub const STORAGE_FAILURE: u16 = 0xA700;
    /// Storage: "Refused: Out of Resources", the same value as `STORAGE_FAILURE`.
    pub const STORAGE_OUT_OF_RESOURCES: u16 = 0xA700;
    /// Storage: "Data Set does not match SOP Class" (PS3.7 Annex C).
    pub const STORAGE_DATA_SET_DOES_NOT_MATCH_SOP_CLASS: u16 = 0xA900;
    // query/retrieve
    /// Query/Retrieve: "Refused: Out of Resources" (PS3.7 Annex C).
    pub const REFUSED_OUT_OF_RESOURCES: u16 = 0xA700;
    /// Query/Retrieve: "Refused: SOP Class Not Supported" (PS3.7 Annex C).
    pub const REFUSED_SOP_CLASS_NOT_SUPPORTED: u16 = 0x0122;
    /// Query/Retrieve: the operation was cancelled (PS3.7 Annex C).
    pub const CANCELLED: u16 = 0xFE00;
    /// Query/Retrieve: "Move Destination unknown" (PS3.7 Annex C).
    pub const MOVE_DESTINATION_UNKNOWN: u16 = 0xA801;
    /// Query/Retrieve: sub-operations completed with warnings (the `Bxxx` family).
    pub const SUBOPERATIONS_COMPLETED_WITH_WARNINGS: u16 = 0xB000;
    /// No sub-operation succeeded (PS3.4 C-GET/C-MOVE terminal failure).
    pub const UNABLE_TO_PERFORM_SUBOPERATIONS: u16 = 0xA702;
    /// C-GET: "Refused: Out of Resources - Unable to calculate number of
    /// matches" (PS3.7 Annex C / PS3.4 C.4.3). Previously the opaque
    /// `OUT_OF_RESOURCES_2`, which named neither the service nor the meaning.
    pub const UNABLE_TO_CALCULATE_MATCH_COUNT: u16 = 0xA701;
    // Generic DIMSE-N / Q/R statuses (PS3.7 Annex C; fo-dicom DicomStatus table).
    /// Warning (`0x0001`): the operation completed with a warning.
    pub const WARNING: u16 = 0x0001;
    /// Attribute list error (`0x0107`), a warning (PS3.7 Annex C).
    pub const ATTRIBUTE_LIST_ERROR: u16 = 0x0107;
    /// Attribute value out of range (`0x0116`), a warning (PS3.7 Annex C).
    pub const ATTRIBUTE_VALUE_OUT_OF_RANGE: u16 = 0x0116;
    /// Invalid attribute value (`0x0106`) (PS3.7 Annex C).
    pub const INVALID_ATTRIBUTE_VALUE: u16 = 0x0106;
    /// Duplicate SOP instance (`0x0111`) (PS3.7 Annex C).
    pub const DUPLICATE_SOP_INSTANCE: u16 = 0x0111;
    /// No such object instance (`0x0112`) (PS3.7 Annex C).
    pub const NO_SUCH_OBJECT_INSTANCE: u16 = 0x0112;
    /// No such event type (`0x0113`) (PS3.7 Annex C).
    pub const NO_SUCH_EVENT_TYPE: u16 = 0x0113;
    /// No such argument (`0x0114`) (PS3.7 Annex C).
    pub const NO_SUCH_ARGUMENT: u16 = 0x0114;
    /// Invalid argument value (`0x0115`) (PS3.7 Annex C).
    pub const INVALID_ARGUMENT_VALUE: u16 = 0x0115;
    /// Invalid object instance (`0x0117`) (PS3.7 Annex C).
    pub const INVALID_OBJECT_INSTANCE: u16 = 0x0117;
    /// No such SOP class (`0x0118`) (PS3.7 Annex C).
    pub const NO_SUCH_SOP_CLASS: u16 = 0x0118;
    /// Class-instance conflict (`0x0119`) (PS3.7 Annex C).
    pub const CLASS_INSTANCE_CONFLICT: u16 = 0x0119;
    /// Missing attribute (`0x0120`) (PS3.7 Annex C).
    pub const MISSING_ATTRIBUTE: u16 = 0x0120;
    /// Missing attribute value (`0x0121`) (PS3.7 Annex C).
    pub const MISSING_ATTRIBUTE_VALUE: u16 = 0x0121;
    /// No such action type (`0x0123`) (PS3.7 Annex C).
    pub const NO_SUCH_ACTION_TYPE: u16 = 0x0123;
    /// Duplicate invocation (`0x0210`) (PS3.7 Annex C).
    pub const DUPLICATE_INVOCATION: u16 = 0x0210;
    /// Unrecognized operation (`0x0211`) (PS3.7 Annex C).
    pub const UNRECOGNIZED_OPERATION: u16 = 0x0211;
    /// Mistyped argument (`0x0212`) (PS3.7 Annex C).
    pub const MISTYPED_ARGUMENT: u16 = 0x0212;
    /// Resource limitation (`0x0213`) (PS3.7 Annex C).
    pub const RESOURCE_LIMITATION: u16 = 0x0213;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_fields_round_trip() {
        for field in [
            CommandField::CStoreRq,
            CommandField::CStoreRsp,
            CommandField::CGetRq,
            CommandField::CGetRsp,
            CommandField::CFindRq,
            CommandField::CFindRsp,
            CommandField::CMoveRq,
            CommandField::CMoveRsp,
            CommandField::CEchoRq,
            CommandField::CEchoRsp,
            CommandField::CCancelRq,
            CommandField::NEventReportRq,
            CommandField::NEventReportRsp,
            CommandField::NGetRq,
            CommandField::NGetRsp,
            CommandField::NSetRq,
            CommandField::NSetRsp,
            CommandField::NActionRq,
            CommandField::NActionRsp,
            CommandField::NCreateRq,
            CommandField::NCreateRsp,
            CommandField::NDeleteRq,
            CommandField::NDeleteRsp,
        ] {
            assert_eq!(
                CommandField::from_code(field.code()),
                Some(field),
                "{field:?}"
            );
        }
        assert_eq!(CommandField::from_code(0x0099), None);
    }

    #[test]
    fn request_and_response_flags_follow_bit_15() {
        assert!(CommandField::CEchoRq.is_request());
        assert!(!CommandField::CEchoRsp.is_request());
        assert!(CommandField::CStoreRq.is_request());
        assert!(!CommandField::CStoreRsp.is_request());
    }

    #[test]
    fn priority_codes_follow_ps3_7() {
        // PS3.7 Table E.1-1: MEDIUM = 0, HIGH = 1, LOW = 2 — not the
        // intuitive order, and MEDIUM is the default.
        assert_eq!(Priority::Medium.code(), 0);
        assert_eq!(Priority::High.code(), 1);
        assert_eq!(Priority::Low.code(), 2);
        assert_eq!(Priority::from_code(0), Priority::Medium);
        assert_eq!(Priority::from_code(1), Priority::High);
        assert_eq!(Priority::from_code(2), Priority::Low);
        assert_eq!(
            Priority::from_code(7),
            Priority::Medium,
            "an unknown value reads as the default"
        );
        assert_eq!(Priority::default(), Priority::Medium);
        assert!(
            Priority::Medium < Priority::High && Priority::High < Priority::Low,
            "Ord follows the codes"
        );
    }

    #[test]
    fn priority_lands_in_0000_0700_with_the_standard_value() {
        use crate::test_wire::{command_bytes, element_value};

        for (priority, code) in [
            (Priority::Medium, 0u16),
            (Priority::High, 1),
            (Priority::Low, 2),
        ] {
            let mut command = Command::request(CommandField::CFindRq, 1);
            command.priority = priority;
            let bytes = command_bytes(&command);
            assert_eq!(
                element_value(&bytes, 0x0000, 0x0700),
                Some(code.to_le_bytes().to_vec()),
                "{priority:?} must encode as {code} in (0000,0700)"
            );
        }

        // an absent (0000,0700) reads as MEDIUM
        let mut ds = Dataset::new();
        ds.insert_value(tag::COMMAND_FIELD, CommandField::CFindRq.code());
        ds.insert_value(tag::MESSAGE_ID, 1u16);
        ds.insert_value(tag::COMMAND_DATA_SET_TYPE, NO_DATA_SET);
        assert_eq!(
            Command::from_dataset(&ds).unwrap().priority,
            Priority::Medium
        );
    }

    #[test]
    fn responses_do_not_write_message_id() {
        use crate::test_wire::{command_bytes, element_value};

        // PS3.7 Table E.1-1: Message ID (0000,0110) is a request element;
        // responses name the request in (0000,0120).
        let request = Command::request(CommandField::CEchoRq, 7);
        let bytes = command_bytes(&request);
        assert_eq!(
            element_value(&bytes, 0x0000, 0x0110),
            Some(7u16.to_le_bytes().to_vec()),
            "a request keeps it"
        );

        let response = Command::response(&request, status::SUCCESS).expect("C-ECHO has a response");
        let bytes = command_bytes(&response);
        assert_eq!(
            element_value(&bytes, 0x0000, 0x0110),
            None,
            "a response must not carry Message ID"
        );
        assert_eq!(
            element_value(&bytes, 0x0000, 0x0120),
            Some(7u16.to_le_bytes().to_vec())
        );

        // C-CANCEL identifies the cancelled request in (0000,0120) only
        let mut cancel = Command::request(CommandField::CCancelRq, 7);
        cancel.message_id_being_responded_to = Some(7);
        let bytes = command_bytes(&cancel);
        assert_eq!(
            element_value(&bytes, 0x0000, 0x0110),
            None,
            "C-CANCEL has no Message ID"
        );
        assert_eq!(
            element_value(&bytes, 0x0000, 0x0120),
            Some(7u16.to_le_bytes().to_vec())
        );
        // PS3.7 §9.3.2.3 Table 9.3-5: C-CANCEL-RQ is always 0101H (no dataset)
        assert_eq!(
            element_value(&bytes, 0x0000, 0x0800),
            Some(NO_DATA_SET.to_le_bytes().to_vec()),
            "C-CANCEL-RQ Command Data Set Type must be 0101H"
        );
    }

    #[test]
    fn a_bare_request_advertises_no_dataset() {
        use crate::test_wire::{command_bytes, element_value};
        // PS3.7 Table 9.3-5: 0101H means "no dataset follows". A request carries
        // a dataset only when its service path sets the bit, so the default must
        // be "none" — otherwise the peer waits for a dataset that never comes.
        for field in [
            CommandField::CEchoRq,
            CommandField::CStoreRq,
            CommandField::NGetRq,
        ] {
            let request = Command::request(field, 1);
            assert!(request.no_dataset, "{field:?} advertises no dataset");
            let bytes = command_bytes(&request);
            assert_eq!(
                element_value(&bytes, 0x0000, 0x0800),
                Some(NO_DATA_SET.to_le_bytes().to_vec()),
                "{field:?} writes 0101H"
            );
        }
    }

    #[test]
    fn echo_request_round_trips_through_a_dataset() {
        let mut request = Command::request(CommandField::CEchoRq, 42);
        request.affected_sop_class_uid = Some("1.2.840.10008.1.1".into());
        let ds = request.to_dataset();
        let back = Command::from_dataset(&ds).unwrap();
        assert_eq!(back.field, CommandField::CEchoRq);
        assert_eq!(back.message_id, 42);
        assert_eq!(
            back.affected_sop_class_uid.as_deref(),
            Some("1.2.840.10008.1.1")
        );
        assert!(
            back.no_dataset,
            "a bare C-ECHO request carries no dataset and must say so (PS3.7 Table 9.3-5)"
        );
    }

    #[test]
    fn group_length_counts_the_rest_of_the_group() {
        let mut request = Command::request(CommandField::CStoreRq, 7);
        request.affected_sop_class_uid = Some("1.2.840.10008.5.1.4.1.1.7".into());
        // the wire form is what matters: the writer computes (0000,0000) at
        // encode time, and it must cover everything after itself (PS3.5 §7.2)
        let bytes = crate::server::command_bytes(&request).unwrap();
        let ds = crate::message::decode_command(&bytes).unwrap();
        let declared: u32 = ds.get(tag::COMMAND_GROUP_LENGTH).unwrap();
        assert_eq!(
            declared as usize,
            bytes.len() - 12,
            "(0000,0000) covers everything after itself"
        );
        // NET-15/NET-28: a zero group length is the defect this pins
        assert!(declared > 0, "the group length is the real body size");
    }

    #[test]
    fn priority_is_written_only_where_ps3_7_lists_it() {
        // PS3.7 Table E.1-1: (0000,0700) belongs to the four storage/query
        // requests, never to a response, C-ECHO or an N-service (NET-21)
        let requests = [
            (CommandField::CStoreRq, true),
            (CommandField::CFindRq, true),
            (CommandField::CMoveRq, true),
            (CommandField::CGetRq, true),
            (CommandField::CEchoRq, false),
            (CommandField::CCancelRq, false),
            (CommandField::CStoreRsp, false),
            (CommandField::CFindRsp, false),
            (CommandField::NActionRq, false),
            (CommandField::NGetRq, false),
        ];
        for (field, expected) in requests {
            let command = Command::request(field, 3);
            let bytes = crate::server::command_bytes(&command).unwrap();
            let ds = crate::message::decode_command(&bytes).unwrap();
            assert_eq!(
                ds.get::<u16>(tag::PRIORITY).is_ok(),
                expected,
                "Priority presence for {field:?}"
            );
        }
    }

    #[test]
    fn response_echoes_the_request() {
        let mut request = Command::request(CommandField::CFindRq, 11);
        request.affected_sop_class_uid = Some("1.2.840.10008.5.1.4.1.2.1.1".into());
        let response = Command::response(&request, status::PENDING).expect("C-FIND has a response");
        assert_eq!(response.field, CommandField::CFindRsp);
        assert_eq!(response.message_id_being_responded_to, Some(11));
        assert_eq!(response.status, Some(status::PENDING));
        assert_eq!(
            response.affected_sop_class_uid.as_deref(),
            Some("1.2.840.10008.5.1.4.1.2.1.1"),
            "affected SOP class is echoed on responses"
        );

        let back = Command::from_dataset(&response.to_dataset()).unwrap();
        assert_eq!(back.field, CommandField::CFindRsp);
        assert_eq!(back.message_id_being_responded_to, Some(11));
        assert_eq!(back.status, Some(status::PENDING));
    }

    #[test]
    fn n_service_response_does_not_echo_requested_uids() {
        let mut request = Command::request(CommandField::NGetRq, 11);
        request.requested_sop_class_uid = Some("1.2.3".into());
        request.requested_sop_instance_uid = Some("1.2.3.4".into());

        let response =
            Command::response(&request, status::PROCESSING_FAILURE).expect("N-GET has a response");

        assert!(response.requested_sop_class_uid.is_none());
        assert!(response.requested_sop_instance_uid.is_none());
        assert_eq!(response.affected_sop_class_uid.as_deref(), Some("1.2.3"));
        assert_eq!(
            response.affected_sop_instance_uid.as_deref(),
            Some("1.2.3.4")
        );
        assert!(response
            .to_dataset()
            .get::<String>(tag::REQUESTED_SOP_CLASS_UID)
            .is_err());
        assert!(response
            .to_dataset()
            .get::<String>(tag::REQUESTED_SOP_INSTANCE_UID)
            .is_err());
    }

    #[test]
    fn response_is_none_without_a_counterpart() {
        // a peer can send any of these as a "request": none may panic, and
        // none has a meaningful response
        for field in [
            CommandField::CStoreRsp,
            CommandField::CFindRsp,
            CommandField::CEchoRsp,
            CommandField::NGetRsp,
            CommandField::CCancelRq,
        ] {
            let request = Command::request(field, 1);
            assert_eq!(
                Command::response(&request, status::SUCCESS),
                None,
                "{field:?}"
            );
        }
    }

    #[test]
    fn response_field_covers_every_request() {
        for field in [
            CommandField::CStoreRq,
            CommandField::CGetRq,
            CommandField::CFindRq,
            CommandField::CMoveRq,
            CommandField::CEchoRq,
            CommandField::NEventReportRq,
            CommandField::NGetRq,
            CommandField::NSetRq,
            CommandField::NActionRq,
            CommandField::NCreateRq,
            CommandField::NDeleteRq,
        ] {
            let response =
                response_field(field).unwrap_or_else(|| panic!("{field:?} has a response"));
            assert!(!response.is_request(), "{response:?} must be a response");
            assert_eq!(
                response.code() & 0x7FFF,
                field.code(),
                "{field:?} pairs with {response:?}"
            );
        }
        assert_eq!(response_field(CommandField::CEchoRsp), None);
        assert_eq!(response_field(CommandField::CCancelRq), None);
    }

    #[test]
    fn dataset_type_flag_distinguishes_none_from_present() {
        let mut request = Command::request(CommandField::CStoreRq, 1);
        request.no_dataset = true;
        let ds = request.to_dataset();
        assert_eq!(
            ds.get::<u16>(tag::COMMAND_DATA_SET_TYPE).unwrap(),
            NO_DATA_SET
        );
        assert!(Command::from_dataset(&ds).unwrap().no_dataset);

        let mut request = Command::request(CommandField::CStoreRq, 1);
        request.no_dataset = false;
        let ds = request.to_dataset();
        assert_ne!(
            ds.get::<u16>(tag::COMMAND_DATA_SET_TYPE).unwrap(),
            NO_DATA_SET
        );
        assert!(!Command::from_dataset(&ds).unwrap().no_dataset);
    }

    #[test]
    fn malformed_command_headers_are_rejected() {
        let mut ds = Dataset::new();
        ds.insert_value(tag::COMMAND_FIELD, CommandField::CFindRq.code());
        ds.insert_value(tag::MESSAGE_ID, 1u16);
        assert!(Command::from_dataset(&ds).is_err());

        ds.insert_value(tag::COMMAND_DATA_SET_TYPE, NO_DATA_SET);
        ds.remove(&tag::MESSAGE_ID);
        assert!(Command::from_dataset(&ds).is_err());

        let mut response = Dataset::new();
        response.insert_value(tag::COMMAND_FIELD, CommandField::CFindRsp.code());
        response.insert_value(tag::COMMAND_DATA_SET_TYPE, NO_DATA_SET);
        assert!(Command::from_dataset(&response).is_err());

        response.insert_value(tag::MESSAGE_ID_BEING_RESPONDED_TO, 0u16);
        // A10, an intentional behaviour change: a response without Status is no
        // longer rejected here. This decoder runs before an announced dataset has
        // been consumed, so failing here would turn a request-scoped fault into an
        // association-level abort and leave a dataset unread. It parses the
        // command set (status: None) and the service parser — which runs once the
        // message is complete — rejects it with a request-scoped error.
        let decoded = Command::from_dataset(&response).expect("the command set still parses");
        assert_eq!(decoded.status, None);
        assert!(matches!(
            crate::cfind::CFindResponse::from_command(&decoded, None),
            Err(NetworkError::MissingStatus { .. })
        ));
    }

    #[test]
    fn error_comment_is_truncated_to_lo_length() {
        let long = "x".repeat(200);
        let truncated = truncate_lo(&long);
        assert_eq!(truncated.len(), 64);

        // multi-byte text is cut on a char boundary
        let wide = "é".repeat(100);
        let truncated = truncate_lo(&wide);
        assert!(truncated.len() <= 64);
        assert!(truncated.chars().all(|c| c == 'é'), "no broken characters");
        assert_eq!(truncate_lo("short"), "short");
    }

    #[test]
    fn non_ascii_error_comment_still_encodes_as_a_legal_command_set() {
        // PS3.7 §6.3: the command set uses the default repertoire and cannot
        // declare (0008,0005), so a localized Error Comment must be downgraded
        // instead of making the whole response unencodable.
        let responses = [
            CommandField::CEchoRsp,
            CommandField::CStoreRsp,
            CommandField::CFindRsp,
            CommandField::CGetRsp,
            CommandField::CMoveRsp,
            CommandField::NEventReportRsp,
            CommandField::NGetRsp,
            CommandField::NSetRsp,
            CommandField::NActionRsp,
            CommandField::NCreateRsp,
            CommandField::NDeleteRsp,
        ];
        for field in responses {
            let mut response = Command::request(field, 1);
            response.message_id_being_responded_to = Some(1);
            response.status = Some(status::STORAGE_FAILURE);
            response.error_comment = Some("文件存在。 (os error 80)".to_string());

            let bytes = crate::message::encode_command(&response.to_dataset())
                .unwrap_or_else(|error| panic!("{field:?}: {error}"));
            let decoded = Command::from_dataset(
                &crate::message::decode_command(&bytes).expect("the command set decodes"),
            )
            .expect("the decoded command set is valid");

            let comment = decoded.error_comment.expect("the comment survives");
            assert!(
                comment.is_ascii(),
                "{field:?}: the wire comment must be ASCII: {comment:?}"
            );
            assert!(
                comment.len() <= 64,
                "{field:?}: LO stays within 64 bytes: {comment:?}"
            );
            assert_eq!(
                comment, "????? (os error 80)",
                "{field:?}: the ASCII text is preserved"
            );
        }

        // Sanitizing before truncating keeps the whole 64-byte LO budget.
        let mut response = Command::request(CommandField::CStoreRsp, 1);
        response.message_id_being_responded_to = Some(1);
        response.status = Some(status::STORAGE_FAILURE);
        response.error_comment = Some("中".repeat(100));
        let bytes = crate::message::encode_command(&response.to_dataset())
            .expect("long non-ASCII Error Comment encodes");
        let decoded = crate::message::decode_command(&bytes).expect("the command set decodes");
        let comment = Command::from_dataset(&decoded)
            .expect("the decoded command set is valid")
            .error_comment
            .expect("the comment survives");
        assert_eq!(comment.len(), 64, "LO truncates to 64 bytes");
        assert!(
            comment.chars().all(|c| c == '?'),
            "every non-ASCII character is downgraded: {comment:?}"
        );
    }

    /// Every command field, for the direct-encoding differential test.
    fn all_command_fields() -> [CommandField; 23] {
        [
            CommandField::CStoreRq,
            CommandField::CStoreRsp,
            CommandField::CGetRq,
            CommandField::CGetRsp,
            CommandField::CFindRq,
            CommandField::CFindRsp,
            CommandField::CMoveRq,
            CommandField::CMoveRsp,
            CommandField::CEchoRq,
            CommandField::CEchoRsp,
            CommandField::CCancelRq,
            CommandField::NEventReportRq,
            CommandField::NEventReportRsp,
            CommandField::NGetRq,
            CommandField::NGetRsp,
            CommandField::NSetRq,
            CommandField::NSetRsp,
            CommandField::NActionRq,
            CommandField::NActionRsp,
            CommandField::NCreateRq,
            CommandField::NCreateRsp,
            CommandField::NDeleteRq,
            CommandField::NDeleteRsp,
        ]
    }

    /// The reference encoding: the generic writer over `to_dataset`, keeping the
    /// recomputed group length.
    fn generic_writer_bytes(command: &Command) -> Vec<u8> {
        use radicom::io::writer::{DicomWriter, WriteOptions};
        use radicom::model::transfer_syntax::syntaxes;

        let mut out = Vec::new();
        DicomWriter::new(WriteOptions {
            keep_group_lengths: true,
            ..Default::default()
        })
        .write_dataset(
            &command.to_dataset(),
            &syntaxes::IMPLICIT_VR_LITTLE_ENDIAN,
            &mut out,
        )
        .expect("the reference encoder accepts a command set");
        out
    }

    fn direct_bytes(command: &Command) -> Vec<u8> {
        let mut out = Vec::new();
        command
            .encode_into(&mut out)
            .unwrap_or_else(|error| panic!("{command:?}: {error}"));
        out
    }

    #[test]
    fn direct_encoding_matches_the_generic_writer_for_every_command_field() {
        for field in all_command_fields() {
            // 0 = minimal, 1 = every optional field, 2 = odd lengths and
            // non-ASCII text, 3 = long comment and an empty attribute list
            for preset in 0..4 {
                let mut command = Command::request(field, 7);
                command.priority = Priority::High;
                if !field.writes_message_id() {
                    // responses and C-CANCEL identify the request in (0000,0120)
                    command.message_id_being_responded_to = Some(7);
                    command.status = Some(status::PENDING);
                }
                match preset {
                    0 => {}
                    1 => {
                        command.no_dataset = false;
                        command.affected_sop_class_uid = Some("1.2.840.10008.1.1".into());
                        command.requested_sop_class_uid =
                            Some("1.2.840.10008.5.1.4.1.1.88.1".into());
                        command.move_destination = Some("DEST-AE".into());
                        command.affected_sop_instance_uid = Some("1.2.3".into());
                        command.requested_sop_instance_uid = Some("1.2.3.4.5".into());
                        command.event_type_id = Some(2);
                        command.action_type_id = Some(1);
                        command.attribute_identifier_list =
                            Some(vec![Tag::PATIENT_NAME, Tag::new(0x0008, 0x1030)]);
                        command.move_originator_ae_title = Some("ORIGIN".into());
                        command.move_originator_message_id = Some(99);
                        command.remaining_suboperations = Some(3);
                        command.completed_suboperations = Some(1);
                        command.failed_suboperations = Some(0);
                        command.warning_suboperations = Some(2);
                        command.error_comment = Some("failed".into());
                    }
                    2 => {
                        // "1.2.3" and "AE1" are odd, so UI/AE pad one byte;
                        // the comment is downgraded, not rejected.
                        command.affected_sop_class_uid = Some("1.2.3".into());
                        command.affected_sop_instance_uid = Some("1.2.34567".into());
                        command.move_destination = Some("AE1".into());
                        command.error_comment = Some("文件存在。 (os error 80)".into());
                    }
                    _ => {
                        command.error_comment = Some("中".repeat(100));
                        command.attribute_identifier_list = Some(Vec::new());
                    }
                }
                assert_eq!(
                    direct_bytes(&command),
                    generic_writer_bytes(&command),
                    "{field:?} preset {preset}"
                );
            }
        }
    }

    #[test]
    fn direct_and_generic_command_encoding_share_ae_and_ui_rules() {
        let mut padded = Command::request(CommandField::CMoveRq, 7);
        padded.affected_sop_class_uid = Some(" 1.2.840.10008.5.1.4.1.2.2.2\0".into());
        padded.affected_sop_instance_uid = Some("1.2.3\0".into());
        padded.move_destination = Some(" DEST ".into());
        padded.move_originator_ae_title = Some("ORIG\0".into());
        let direct = direct_bytes(&padded);
        let generic = crate::message::encode_command(&padded.to_dataset()).unwrap();
        assert_eq!(direct, generic, "normalized AE/UI bytes match");
        let back =
            Command::from_dataset(&crate::message::decode_command(&direct).unwrap()).unwrap();
        assert_eq!(back.move_destination.as_deref(), Some("DEST"));
        assert_eq!(back.move_originator_ae_title.as_deref(), Some("ORIG"));
        assert_eq!(
            back.affected_sop_class_uid.as_deref(),
            Some("1.2.840.10008.5.1.4.1.2.2.2")
        );
        assert_eq!(back.affected_sop_instance_uid.as_deref(), Some("1.2.3"));

        type CommandMutation = fn(&mut Command);
        let invalid_cases: Vec<(&str, CommandMutation)> = vec![
            ("backslash AE", |command| {
                command.move_destination = Some("A\\B".into())
            }),
            ("all-blank AE", |command| {
                command.move_destination = Some("   ".into())
            }),
            ("overlong AE", |command| {
                command.move_destination = Some("ABCDEFGHIJKLMNOPQ".into())
            }),
            ("embedded NUL AE", |command| {
                command.move_destination = Some("DE\0ST".into())
            }),
            ("invalid UID", |command| {
                command.affected_sop_instance_uid = Some("not-a-uid".into())
            }),
            ("multi-valued UID", |command| {
                command.affected_sop_instance_uid = Some("1.2.3\\1.2.4".into())
            }),
        ];
        for (label, apply) in invalid_cases {
            let mut command = Command::request(CommandField::CMoveRq, 7);
            apply(&mut command);
            let mut out = vec![0xAA, 0xBB];
            assert!(
                matches!(
                    command.encode_into(&mut out),
                    Err(NetworkError::Protocol(_))
                ),
                "{label}: direct encoder must reject the value"
            );
            assert_eq!(
                out,
                [0xAA, 0xBB],
                "{label}: failed encode leaves `out` untouched"
            );
            assert!(
                crate::message::encode_command(&command.to_dataset()).is_err(),
                "{label}: generic encoder must reject the same value"
            );
        }
    }

    #[test]
    fn directly_encoded_commands_decode_like_the_dataset_path() {
        let mut store = Command::request(CommandField::CStoreRq, 42);
        store.affected_sop_class_uid = Some("1.2.840.10008.5.1.4.1.1.7".into());
        store.affected_sop_instance_uid = Some("1.2.3.4".into());
        store.move_destination = Some("DEST-AE".into());
        store.move_originator_ae_title = Some("ORIG".into());
        store.move_originator_message_id = Some(9);
        store.priority = Priority::Low;
        store.no_dataset = false;
        store.error_comment = Some("failed".into());

        let mut get = Command::request(CommandField::NGetRq, 3);
        get.requested_sop_class_uid = Some("1.2.840.10008.5.1.4.1.1.88.1".into());
        get.requested_sop_instance_uid = Some("1.2.3".into());
        get.attribute_identifier_list = Some(vec![Tag::PATIENT_NAME, Tag::PATIENT_ID]);

        let mut move_response = Command::request(CommandField::CMoveRsp, 0);
        move_response.message_id_being_responded_to = Some(5);
        move_response.status = Some(status::PENDING);
        move_response.affected_sop_class_uid = Some("1.2.840.10008.5.1.4.1.2.1.2".into());
        move_response.remaining_suboperations = Some(3);
        move_response.completed_suboperations = Some(2);
        move_response.failed_suboperations = Some(0);
        move_response.warning_suboperations = Some(1);

        let mut cancel = Command::request(CommandField::CCancelRq, 0);
        cancel.message_id_being_responded_to = Some(7);
        // forced to 0101H on the wire regardless of this flag
        cancel.no_dataset = false;

        for command in [store, get, move_response, cancel] {
            let encoded = direct_bytes(&command);
            let dataset =
                crate::message::decode_command(&encoded).expect("the command set decodes");
            let decoded =
                Command::from_dataset(&dataset).expect("the decoded command set is valid");

            assert_eq!(
                decoded,
                Command::from_dataset(&command.to_dataset()).unwrap(),
                "{:?}: the direct and dataset paths read back the same command",
                command.field
            );
            assert_eq!(decoded.field, command.field);
            assert_eq!(decoded.status, command.status);
            assert_eq!(
                decoded.affected_sop_class_uid,
                command.affected_sop_class_uid
            );
            assert_eq!(
                decoded.requested_sop_class_uid,
                command.requested_sop_class_uid
            );
            assert_eq!(
                decoded.affected_sop_instance_uid,
                command.affected_sop_instance_uid
            );
            assert_eq!(
                decoded.requested_sop_instance_uid,
                command.requested_sop_instance_uid
            );
            assert_eq!(
                dataset.get::<u32>(tag::COMMAND_GROUP_LENGTH).unwrap() as usize,
                encoded.len() - 12,
                "(0000,0000) covers everything after itself"
            );
        }
    }

    #[test]
    fn a_directly_encoded_error_comment_is_downgraded_and_truncated() {
        let mut response = Command::request(CommandField::CStoreRsp, 1);
        response.message_id_being_responded_to = Some(1);
        response.status = Some(status::STORAGE_FAILURE);
        response.error_comment = Some("文件存在。 (os error 80)".into());

        let decoded = Command::from_dataset(
            &crate::message::decode_command(&direct_bytes(&response)).expect("the command decodes"),
        )
        .expect("the decoded command set is valid");
        assert_eq!(
            decoded.error_comment.as_deref(),
            Some("????? (os error 80)"),
            "non-ASCII text is downgraded to '?', not rejected"
        );

        // Sanitizing before truncating keeps the whole 64-byte LO budget.
        response.error_comment = Some("中".repeat(100));
        let decoded = Command::from_dataset(
            &crate::message::decode_command(&direct_bytes(&response)).expect("the command decodes"),
        )
        .expect("the decoded command set is valid");
        let comment = decoded.error_comment.expect("the comment survives");
        assert_eq!(comment.len(), 64, "LO truncates to 64 bytes");
        assert!(comment.chars().all(|c| c == '?'), "{comment:?}");
    }

    #[test]
    fn a_non_ascii_uid_is_rejected_by_direct_encoding() {
        // PS3.7 §6.3: the command set cannot declare a character set, so a
        // non-ASCII UID is unencodable (the Error Comment is the only field that
        // is downgraded instead).
        let mut command = Command::request(CommandField::CEchoRq, 1);
        command.affected_sop_class_uid = Some("医院".into());
        let mut out = vec![0xAA, 0xBB];
        assert!(matches!(
            command.encode_into(&mut out),
            Err(NetworkError::Protocol(_))
        ));
        assert_eq!(out, [0xAA, 0xBB], "a failed encode leaves `out` untouched");
    }

    #[test]
    fn status_classification_covers_the_families() {
        assert_eq!(classify(status::SUCCESS), StatusState::Success);
        assert_eq!(classify(status::PENDING), StatusState::Pending);
        assert_eq!(classify(status::CANCEL), StatusState::Cancel);
        assert_eq!(
            classify(status::SUBOPERATIONS_COMPLETED_WITH_WARNINGS),
            StatusState::Warning
        );
        assert_eq!(classify(status::PROCESSING_FAILURE), StatusState::Failure);

        // DIMSE-N codes are failures, not the pending family
        assert_eq!(
            classify(status::INVALID_ATTRIBUTE_VALUE),
            StatusState::Failure
        );
        assert_eq!(
            classify(status::ATTRIBUTE_VALUE_OUT_OF_RANGE),
            StatusState::Warning
        );
        // PS3.7 Annex C: 0x0107 is the Attribute List Error warning
        assert_eq!(classify(status::ATTRIBUTE_LIST_ERROR), StatusState::Warning);
        // 0x0108 and 0x0002 are not PS3.7 warning codes (fo-dicom -> Failure)
        assert_eq!(
            classify(0x0108),
            StatusState::Failure,
            "0x0108 is not a defined warning code"
        );
        assert_eq!(
            classify(0x0002),
            StatusState::Failure,
            "0x0002 is not a defined warning code"
        );
        assert_eq!(
            status_description(0x0108),
            "Unknown status",
            "an undefined code has no description"
        );
        assert_eq!(
            classify(0x0100),
            StatusState::Failure,
            "only FF00/FF01 are pending"
        );
    }

    #[test]
    fn status_patterns_and_descriptions_cover_the_wildcard_families() {
        assert_eq!(status_pattern(0xB123), "Bxxx");
        assert_eq!(status_pattern(0xC001), "Cxxx");
        assert_eq!(status_pattern(0xA703), "A7xx");
        assert_eq!(status_pattern(0xA9FF), "A9xx");
        assert_eq!(status_pattern(0x0110), "0110");
        assert_eq!(Status::new(0xB000).pattern(), "Bxxx");

        assert_eq!(status_description(0xA7FF), "Out of resources");
        assert_eq!(
            status_description(0xA701),
            "Unable to calculate number of matches",
            "exact wins"
        );
        assert_eq!(
            status_description(0xA9FF),
            "Identifier or data set does not match SOP class"
        );
        assert_eq!(
            status_description(status::MISSING_ATTRIBUTE),
            "Missing attribute"
        );
    }

    #[test]
    fn mask_classes_resolve_by_family() {
        // Bxxx is the warning mask class
        assert_eq!(classify(0xB000), StatusState::Warning);
        assert_eq!(classify(0xB001), StatusState::Warning);
        assert_eq!(classify(0xB123), StatusState::Warning);
        // Cxxx is the failure mask class
        assert_eq!(classify(0xC000), StatusState::Failure);
        assert_eq!(classify(0xC999), StatusState::Failure);
        // unknown codes fall back to failure
        assert_eq!(classify(0xE123), StatusState::Failure);
    }

    #[test]
    fn status_constants_match_ps37_annex_c_literals() {
        // Every constant is spelled out against its PS3.7 Annex C / PS3.4 value
        // with a literal, so a changed or mistyped constant fails here rather
        // than silently agreeing with itself.
        use status::*;
        assert_eq!(SUCCESS, 0x0000);
        assert_eq!(CANCEL, 0xFE00);
        assert_eq!(CANCELLED, 0xFE00);
        assert_eq!(PENDING, 0xFF00);
        assert_eq!(PENDING_WARNING, 0xFF01);
        assert_eq!(PROCESSING_FAILURE, 0x0110);
        assert_eq!(SOP_CLASS_NOT_SUPPORTED, 0x0122);
        assert_eq!(REFUSED_SOP_CLASS_NOT_SUPPORTED, 0x0122);
        assert_eq!(UNABLE_TO_PROCESS, 0xC000);
        // 0xA700: Refused - Out of resources (Storage and Query/Retrieve alike)
        assert_eq!(OUT_OF_RESOURCES, 0xA700);
        assert_eq!(STORAGE_OUT_OF_RESOURCES, 0xA700);
        assert_eq!(STORAGE_FAILURE, 0xA700);
        assert_eq!(REFUSED_OUT_OF_RESOURCES, 0xA700);
        // C-GET: out of resources - unable to calculate matches / sub-operations
        assert_eq!(UNABLE_TO_CALCULATE_MATCH_COUNT, 0xA701);
        assert_eq!(UNABLE_TO_PERFORM_SUBOPERATIONS, 0xA702);
        assert_eq!(MOVE_DESTINATION_UNKNOWN, 0xA801);
        // 0xA900: does not match SOP Class (Q/R Identifier, Storage Data Set)
        assert_eq!(IDENTIFIER_DOES_NOT_MATCH_SOP_CLASS, 0xA900);
        assert_eq!(STORAGE_DATA_SET_DOES_NOT_MATCH_SOP_CLASS, 0xA900);
        assert_eq!(SUBOPERATIONS_COMPLETED_WITH_WARNINGS, 0xB000);
        assert_eq!(WARNING, 0x0001);
        assert_eq!(ATTRIBUTE_LIST_ERROR, 0x0107);
        assert_eq!(ATTRIBUTE_VALUE_OUT_OF_RANGE, 0x0116);
        assert_eq!(INVALID_ATTRIBUTE_VALUE, 0x0106);
        assert_eq!(DUPLICATE_SOP_INSTANCE, 0x0111);
        assert_eq!(NO_SUCH_OBJECT_INSTANCE, 0x0112);
        assert_eq!(NO_SUCH_EVENT_TYPE, 0x0113);
        assert_eq!(NO_SUCH_ARGUMENT, 0x0114);
        assert_eq!(INVALID_ARGUMENT_VALUE, 0x0115);
        assert_eq!(INVALID_OBJECT_INSTANCE, 0x0117);
        assert_eq!(NO_SUCH_SOP_CLASS, 0x0118);
        assert_eq!(CLASS_INSTANCE_CONFLICT, 0x0119);
        assert_eq!(MISSING_ATTRIBUTE, 0x0120);
        assert_eq!(MISSING_ATTRIBUTE_VALUE, 0x0121);
        assert_eq!(NO_SUCH_ACTION_TYPE, 0x0123);
        assert_eq!(DUPLICATE_INVOCATION, 0x0210);
        assert_eq!(UNRECOGNIZED_OPERATION, 0x0211);
        assert_eq!(MISTYPED_ARGUMENT, 0x0212);
        assert_eq!(RESOURCE_LIMITATION, 0x0213);
    }

    #[test]
    fn status_helpers() {
        let status = Status::new(0x0000);
        assert!(status.is_success());
        assert!(!status.is_pending());
        assert_eq!(status.description(), "Success");
        let status = Status::with_comment(0xC000, "boom");
        assert_eq!(status.comment.as_deref(), Some("boom"));
        assert_eq!(status.state, StatusState::Failure);
        assert_eq!(status.description(), "Unable to process");
        assert_eq!(Status::new(0xB123).description(), "Completed with warnings");
        assert_eq!(Status::new(0xDEAD).description(), "Unknown status");
    }

    #[test]
    fn status_descriptions_can_use_the_service_class_context() {
        assert_eq!(
            status_description_for_service_class(0xA900, StatusServiceClass::Storage),
            "Data set does not match SOP class"
        );
        assert_eq!(
            status_description_for_service_class(0xA900, StatusServiceClass::QueryRetrieve),
            "Identifier does not match SOP class"
        );
        assert_eq!(
            status_description_for_service_class(0xA701, StatusServiceClass::QueryRetrieve),
            "Unable to calculate number of matches"
        );
        assert_eq!(
            Status::new(0xA900).description_for(StatusServiceClass::Storage),
            "Data set does not match SOP class"
        );
    }

    #[test]
    fn a_custom_status_description_can_be_registered() {
        // a private/new code the built-in table does not know
        assert_eq!(
            status_description_for_service_class(0xEE01, StatusServiceClass::QueryRetrieve),
            "Unknown status"
        );
        register_status_description(
            0xEE01,
            StatusServiceClass::QueryRetrieve,
            "Custom query status",
        );
        assert_eq!(
            status_description_for_service_class(0xEE01, StatusServiceClass::QueryRetrieve),
            "Custom query status"
        );
        // only the registered service class is overridden
        assert_eq!(
            status_description_for_service_class(0xEE01, StatusServiceClass::Storage),
            "Unknown status"
        );
    }

    #[test]
    fn missing_command_field_is_an_error() {
        let ds = Dataset::new();
        match Command::from_dataset(&ds) {
            Err(NetworkError::Protocol(message)) => {
                assert!(message.contains("CommandField"), "got {message}")
            }
            other => panic!("expected Protocol error, got {other:?}"),
        }
    }

    #[test]
    fn unknown_command_field_is_an_error() {
        let mut ds = Dataset::new();
        ds.insert_value(tag::COMMAND_FIELD, 0x0099u16);
        assert!(matches!(
            Command::from_dataset(&ds),
            Err(NetworkError::Protocol(_))
        ));
    }

    #[test]
    fn move_and_suboperation_fields_survive_a_round_trip() {
        let mut request = Command::request(CommandField::CMoveRq, 5);
        request.move_destination = Some("DEST-AE".into());
        request.affected_sop_instance_uid = Some("1.2.3.4".into());
        request.remaining_suboperations = Some(3);
        request.completed_suboperations = Some(1);
        request.failed_suboperations = Some(0);
        request.warning_suboperations = Some(2);
        request.move_originator_ae_title = Some("ORIGIN".into());
        request.move_originator_message_id = Some(99);

        let back = Command::from_dataset(&request.to_dataset()).unwrap();
        assert_eq!(back.move_destination.as_deref(), Some("DEST-AE"));
        assert_eq!(back.affected_sop_instance_uid.as_deref(), Some("1.2.3.4"));
        assert_eq!(back.remaining_suboperations, Some(3));
        assert_eq!(back.completed_suboperations, Some(1));
        assert_eq!(back.failed_suboperations, Some(0));
        assert_eq!(back.warning_suboperations, Some(2));
        assert_eq!(back.move_originator_ae_title.as_deref(), Some("ORIGIN"));
        assert_eq!(back.move_originator_message_id, Some(99));
    }

    #[test]
    fn n_service_fields_survive_a_round_trip() {
        let mut request = Command::request(CommandField::NActionRq, 3);
        request.requested_sop_class_uid = Some("1.2.840.10008.5.1.4.1.1.88.1".into());
        request.requested_sop_instance_uid = Some("1.2.3".into());
        request.event_type_id = Some(2);
        request.action_type_id = Some(1);

        let back = Command::from_dataset(&request.to_dataset()).unwrap();
        assert_eq!(
            back.requested_sop_class_uid.as_deref(),
            Some("1.2.840.10008.5.1.4.1.1.88.1")
        );
        assert_eq!(back.requested_sop_instance_uid.as_deref(), Some("1.2.3"));
        assert_eq!(back.event_type_id, Some(2));
        assert_eq!(back.action_type_id, Some(1));
    }

    #[test]
    fn a_response_keeps_the_action_and_event_type_id_on_failure() {
        let mut event = Command::request(CommandField::NEventReportRq, 1);
        event.event_type_id = Some(2);
        let resp = Command::response(&event, status::PROCESSING_FAILURE).unwrap();
        assert_eq!(resp.event_type_id, Some(2));

        let mut action = Command::request(CommandField::NActionRq, 1);
        action.action_type_id = Some(7);
        let resp = Command::response(&action, status::PROCESSING_FAILURE).unwrap();
        assert_eq!(resp.action_type_id, Some(7));
    }

    #[test]
    fn every_documented_status_code_has_a_description() {
        // PS3.7 Annex C and PS3.4 status families, as fo-dicom's DicomStatus
        // table describes them.
        let codes = [
            0x0000u16, 0x0001, 0x0107, 0x0116, 0x0106, 0x0110, 0x0111, 0x0112, 0x0113, 0x0114,
            0x0115, 0x0117, 0x0118, 0x0119, 0x0120, 0x0121, 0x0122, 0x0123, 0x0210, 0x0211, 0x0212,
            0x0213, 0xFE00, 0xFF00, 0xFF01, 0xA700, 0xA701, 0xA702, 0xA7FF, 0xA801, 0xA9FF, 0xB123,
            0xC456, 0x1234,
        ];
        let mut seen = std::collections::HashSet::new();
        for code in codes {
            let description = status_description(code);
            assert!(!description.is_empty());
            // the generic and the service-class-aware entry point agree unless
            // the application overrode the wording
            assert_eq!(
                Status::new(code).description(),
                description,
                "code {code:04X} disagrees between entry points"
            );
            if code != 0x1234 {
                seen.insert(description);
            }
        }
        assert!(seen.len() > 20, "each exact code maps to its own wording");
        assert_eq!(status_description(0x1234), "Unknown status");
    }

    #[test]
    fn status_patterns_use_the_fo_dicom_wildcards() {
        assert_eq!(status_pattern(0xB123), "Bxxx");
        assert_eq!(status_pattern(0xC456), "Cxxx");
        assert_eq!(status_pattern(0xA701), "A7xx");
        assert_eq!(status_pattern(0xA900), "A9xx");
        assert_eq!(status_pattern(0x0110), "0110");
        assert_eq!(Status::new(0xA702).pattern(), "A7xx");
    }

    #[test]
    fn an_attribute_identifier_list_that_is_not_an_element_is_rejected() {
        let mut ds = Dataset::new();
        insert_us(&mut ds, tag::COMMAND_FIELD, CommandField::NGetRq.code());
        ds.insert_or_update(radicom::DicomItem::Sequence(radicom::DicomSequence::new(
            tag::ATTRIBUTE_IDENTIFIER_LIST,
        )));
        let error = Command::from_dataset(&ds).expect_err("a sequence is not an AT list");
        assert!(error.to_string().contains("not an element"), "{error}");
    }

    #[test]
    fn an_attribute_identifier_list_that_is_not_binary_is_rejected() {
        let mut ds = Dataset::new();
        insert_us(&mut ds, tag::COMMAND_FIELD, CommandField::NGetRq.code());
        ds.insert_str(tag::ATTRIBUTE_IDENTIFIER_LIST, Vr::Ui, "1.2.3");
        let error = Command::from_dataset(&ds).expect_err("a text value is not an AT list");
        assert!(error.to_string().contains("not binary"), "{error}");
    }

    #[test]
    fn an_attribute_identifier_list_with_an_odd_length_is_rejected() {
        let mut ds = Dataset::new();
        insert_us(&mut ds, tag::COMMAND_FIELD, CommandField::NGetRq.code());
        ds.insert_or_update(radicom::DicomItem::Element(
            radicom::DicomElement::new_bytes(
                tag::ATTRIBUTE_IDENTIFIER_LIST,
                Vr::At,
                std::sync::Arc::new(radicom::model::buffer::MemoryBuffer::from(vec![0u8; 3])),
            ),
        ));
        let error = Command::from_dataset(&ds).expect_err("3 bytes is not a tag list");
        assert!(error.to_string().contains("invalid length"), "{error}");
    }

    #[test]
    fn print_and_media_status_names_are_resolved_per_service_class() {
        use crate::dimse::{status_description_for_service_class, StatusServiceClass};
        assert_eq!(
            status_description_for_service_class(0xB000, StatusServiceClass::PrintManagement),
            "Memory allocation not supported"
        );
        assert_eq!(
            status_description_for_service_class(0xB000, StatusServiceClass::QueryRetrieve),
            "Completed with warnings",
            "the shared B000 keeps the Query/Retrieve wording"
        );
        assert_eq!(
            status_description_for_service_class(0xB603, StatusServiceClass::PrintManagement),
            "Film box SOP instance hierarchy does not contain image box SOP instances (empty page)"
        );
        assert_eq!(
            status_description_for_service_class(0xC202, StatusServiceClass::MediaCreation),
            "Media creation request already in progress and cannot be interrupted"
        );
        assert_eq!(
            status_description_for_service_class(0xB6FF, StatusServiceClass::PrintManagement),
            "Completed with warnings",
            "an unnamed print warning keeps the generic family wording"
        );
        assert_eq!(
            status_description_for_service_class(0xC605, StatusServiceClass::Storage),
            "Unable to process",
            "print failure codes stay generic for storage"
        );
    }

    #[test]
    fn truncate_lo_cuts_multibyte_text_on_a_char_boundary() {
        // Three-byte characters: byte 64 is not a char boundary, so the loop
        // walks back to the previous one instead of splitting a character.
        let wide = "中".repeat(50);
        let truncated = truncate_lo(&wide);
        assert!(truncated.len() <= 64);
        assert!(truncated.len() < 64, "it must round down to a boundary");
        assert!(
            truncated.chars().all(|c| c == '中'),
            "no broken character: {truncated:?}"
        );
    }

    #[test]
    fn status_state_pending_predicate() {
        assert!(StatusState::Pending.is_pending());
        assert!(!StatusState::Success.is_pending());
        assert!(!StatusState::Failure.is_pending());
    }

    #[test]
    fn every_print_and_media_status_code_has_its_wording() {
        use StatusServiceClass::{MediaCreation, PrintManagement};
        let print = [
            (0xB000u16, "Memory allocation not supported"),
            (
                0xB601,
                "Film session printing (collation) is not supported",
            ),
            (
                0xB602,
                "Film session SOP instance hierarchy does not contain image box SOP instances (empty page)",
            ),
            (
                0xB603,
                "Film box SOP instance hierarchy does not contain image box SOP instances (empty page)",
            ),
            (
                0xB604,
                "Image size is larger than image box size, the image has been demagnified",
            ),
            (
                0xB605,
                "Requested min density or max density outside of printer's operating range",
            ),
            (
                0xB609,
                "Image size is larger than the image box size, the Image has been cropped to fit",
            ),
            (
                0xB60A,
                "Image size or combined print image size is larger than the image box size, image or combined print image has been decimated to fit",
            ),
            (
                0xC600,
                "Film session SOP instance hierarchy does not contain film box SOP instances",
            ),
            (
                0xC601,
                "Unable to create Print Job SOP Instance; print queue is full",
            ),
            (0xC603, "Image size is larger than image box size"),
            (0xC605, "Insufficient memory in printer to store the image"),
            (
                0xC613,
                "Combined Print Image size is larger than the Image Box size",
            ),
            (
                0xC616,
                "There is an existing film box that has not been printed and N-ACTION at the Film Session level is not supported.",
            ),
        ];
        for (code, wording) in print {
            assert_eq!(
                status_description_for_service_class(code, PrintManagement),
                wording,
                "{code:04X}"
            );
        }
        let media = [
            (
                0xA510u16,
                "Refused because an Initiate Media Creation action has already been received for this SOP Instance",
            ),
            (0xC201, "Media creation request already completed"),
            (
                0xC202,
                "Media creation request already in progress and cannot be interrupted",
            ),
            (0xC203, "Cancellation denied for unspecified reason"),
        ];
        for (code, wording) in media {
            assert_eq!(
                status_description_for_service_class(code, MediaCreation),
                wording,
                "{code:04X}"
            );
        }
    }

    #[test]
    fn command_fields_trim_leading_trailing_spaces_and_nul_padding() {
        let mut ds = Command::request(CommandField::CMoveRq, 7).to_dataset();
        ds.set_validation(false);
        ds.insert_str(tag::MOVE_DESTINATION, Vr::Ae, " DESTX\0");
        ds.insert_str(tag::AFFECTED_SOP_CLASS_UID, Vr::Ui, "1.2.3 ");
        ds.insert_str(
            tag::MOVE_ORIGINATOR_APPLICATION_ENTITY_TITLE,
            Vr::Ae,
            "ORIG\0",
        );
        ds.insert_str(tag::ERROR_COMMENT, Vr::Lo, "oops\0");
        let command = Command::from_dataset(&ds).unwrap();
        assert_eq!(command.move_destination.as_deref(), Some("DESTX"));
        assert_eq!(command.affected_sop_class_uid.as_deref(), Some("1.2.3"));
        assert_eq!(command.move_originator_ae_title.as_deref(), Some("ORIG"));
        assert_eq!(command.error_comment.as_deref(), Some("oops"));
    }
}
