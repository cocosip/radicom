//! PDU codec (NET-02).
//!
//! Every PDU is `type(1) reserved(1) length(4, big endian)` followed by
//! `length` bytes of body. Decoding is total: any malformed input becomes a
//! typed error, never a panic (fuzz requirement).

use crate::error::{AbortSource, NetworkError, RejectResult, RejectSource, Result};
use bytes::Bytes;
use radicom::model::padding::{trim_ae_title, trim_trailing_padding};

/// Upper bound for a received PDU's variable field, excluding its six-byte header.
///
/// A peer may send a P-DATA-TF up to the Max-PDU-Length *we advertise*, so
/// [`clamp_max_pdu_length`] clamps every advertised value to this constant: the
/// read side then rejects only what we never promised to accept.
///
/// 256 KiB matches fo-dicom's default `DicomServiceOptions.MaxPDULength`
/// (262144). The P-DATA-TF length field is 32-bit, so the old 65535 ceiling
/// needlessly rejected compliant large PDUs (03-network-protocol).
pub const MAX_PDU_SIZE: u32 = 256 * 1024;

/// Clamps a configured max-PDU length to what this implementation can receive.
///
/// 0 means "unlimited" on the wire (PS3.8 §9.3.2), which this implementation
/// cannot honour, so it becomes [`MAX_PDU_SIZE`].
pub fn clamp_max_pdu_length(configured: u32) -> u32 {
    if configured == 0 {
        MAX_PDU_SIZE
    } else {
        configured.min(MAX_PDU_SIZE)
    }
}

/// The Application Context Name every DICOM association uses.
///
/// Bound to the generated constant so a dictionary regeneration keeps the
/// negotiation identity in step.
pub const APPLICATION_CONTEXT: &str = radicom::uids::DICOM_APPLICATION_CONTEXT;

/// PDU type codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum PduType {
    /// A-ASSOCIATE-RQ (`0x01`): the association request.
    AssociateRq = 0x01,
    /// A-ASSOCIATE-AC (`0x02`): the association acceptance.
    AssociateAc = 0x02,
    /// A-ASSOCIATE-RJ (`0x03`): the association rejection.
    AssociateRj = 0x03,
    /// P-DATA-TF (`0x04`): command and dataset PDVs.
    PDataTf = 0x04,
    /// A-RELEASE-RQ (`0x05`): the release request.
    ReleaseRq = 0x05,
    /// A-RELEASE-RP (`0x06`): the release response.
    ReleaseRp = 0x06,
    /// A-ABORT (`0x07`): an association abort.
    Abort = 0x07,
}

impl PduType {
    /// Parses the one-byte PDU type; `None` for a code this crate does not know.
    pub fn from_code(code: u8) -> Option<Self> {
        Some(match code {
            0x01 => PduType::AssociateRq,
            0x02 => PduType::AssociateAc,
            0x03 => PduType::AssociateRj,
            0x04 => PduType::PDataTf,
            0x05 => PduType::ReleaseRq,
            0x06 => PduType::ReleaseRp,
            0x07 => PduType::Abort,
            _ => return None,
        })
    }
}

/// A decoded PDU.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pdu {
    /// A-ASSOCIATE-RQ body.
    AssociateRq(Associate),
    /// A-ASSOCIATE-AC body.
    AssociateAc(Associate),
    /// A-ASSOCIATE-RJ body.
    AssociateRj(AssociateRj),
    /// P-DATA-TF body.
    PData(PData),
    /// A-RELEASE-RQ, which has no body.
    ReleaseRq,
    /// A-RELEASE-RP, which has no body.
    ReleaseRp,
    /// A-ABORT body.
    Abort(Abort),
}

impl Pdu {
    /// The wire type code of this PDU.
    pub fn pdu_type(&self) -> PduType {
        match self {
            Pdu::AssociateRq(_) => PduType::AssociateRq,
            Pdu::AssociateAc(_) => PduType::AssociateAc,
            Pdu::AssociateRj(_) => PduType::AssociateRj,
            Pdu::PData(_) => PduType::PDataTf,
            Pdu::ReleaseRq => PduType::ReleaseRq,
            Pdu::ReleaseRp => PduType::ReleaseRp,
            Pdu::Abort(_) => PduType::Abort,
        }
    }
}

/// Item type codes used inside A-ASSOCIATE and user information.
mod item {
    pub const APPLICATION_CONTEXT: u8 = 0x10;
    pub const PRESENTATION_CONTEXT_RQ: u8 = 0x20;
    pub const PRESENTATION_CONTEXT_AC: u8 = 0x21;
    pub const ABSTRACT_SYNTAX: u8 = 0x30;
    pub const TRANSFER_SYNTAX: u8 = 0x40;
    pub const USER_INFORMATION: u8 = 0x50;
    pub const MAX_PDU_LENGTH: u8 = 0x51;
    pub const IMPLEMENTATION_CLASS_UID: u8 = 0x52;
    pub const ASYNC_OPERATIONS: u8 = 0x53;
    pub const ROLE_SELECTION: u8 = 0x54;
    pub const IMPLEMENTATION_VERSION_NAME: u8 = 0x55;
    pub const SOP_CLASS_EXTENDED_NEGOTIATION: u8 = 0x56;
    pub const SOP_CLASS_COMMON_EXTENDED: u8 = 0x57;
    pub const USER_IDENTITY_RQ: u8 = 0x58;
    pub const USER_IDENTITY_AC: u8 = 0x59;
}

/// One proposed or accepted presentation context.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PresentationContext {
    /// Odd, 1..=255.
    pub id: u8,
    /// The proposed abstract syntax UID.
    pub abstract_syntax: String,
    /// Proposed transfer syntax UIDs; an accepted context names the chosen one.
    pub transfer_syntaxes: Vec<String>,
    /// AC only: 0 = acceptance, otherwise the reject reason.
    pub result: u8,
}

impl PresentationContext {
    /// A proposed context with the acceptance result `0`.
    pub fn new(id: u8, abstract_syntax: impl Into<String>, transfer_syntaxes: Vec<String>) -> Self {
        PresentationContext {
            id,
            abstract_syntax: abstract_syntax.into(),
            transfer_syntaxes,
            result: 0,
        }
    }

    /// True when `result` is `0`, the acceptance code.
    pub fn is_accepted(&self) -> bool {
        self.result == 0
    }
}

/// Role selection pair for one abstract syntax.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleSelection {
    /// The abstract syntax this role pair applies to.
    pub sop_class: String,
    /// True when the SCU role is proposed (RQ) or accepted (AC).
    pub scu_role: bool,
    /// True when the SCP role is proposed (RQ) or accepted (AC).
    pub scp_role: bool,
}

/// Extended negotiation for one SOP class.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtendedNegotiation {
    /// The SOP class this extended negotiation applies to.
    pub sop_class: String,
    /// Service Class Application Information, raw across the wire: the byte at
    /// index `n - 1` is field `n`, one byte per field, no length prefixes
    /// (PS3.7 §D.3.3.5).
    pub requested: Vec<u8>,
    /// AC only.
    pub accepted: Vec<u8>,
}

/// Asynchronous operations window (item 0x53).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AsyncOperations {
    /// Concurrency the requestor may invoke on the acceptor.
    pub invoked: u16,
    /// Concurrency the acceptor may perform for the requestor.
    pub performed: u16,
}

impl Default for AsyncOperations {
    fn default() -> Self {
        // (1,1) is the default and is not encoded on the wire
        AsyncOperations {
            invoked: 1,
            performed: 1,
        }
    }
}

impl AsyncOperations {
    /// The item is only present when the pair differs from (1,1).
    pub fn is_default(&self) -> bool {
        self.invoked == 1 && self.performed == 1
    }

    /// Negotiates a requestor's offer against this acceptor's own capacities.
    /// Zero is unlimited, so a finite capacity always wins over zero.
    pub fn negotiate_as_acceptor(self, offered: Self) -> Self {
        fn limit(a: u16, b: u16) -> u16 {
            match (a, b) {
                (0, other) | (other, 0) => other,
                _ => a.min(b),
            }
        }
        Self {
            invoked: limit(offered.invoked, self.performed),
            performed: limit(offered.performed, self.invoked),
        }
    }

    /// Refuses an answer that grants more than the requestor offered.
    pub fn validate_answer(self, answer: Self) -> Result<()> {
        if (self.invoked != 0 && (answer.invoked == 0 || answer.invoked > self.invoked))
            || (self.performed != 0 && (answer.performed == 0 || answer.performed > self.performed))
        {
            return Err(NetworkError::protocol(
                "asynchronous-operation answer exceeds the offered window",
            ));
        }
        Ok(())
    }
}

/// User identity negotiation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserIdentity {
    /// 1 = username, 2 = username+passcode, 3 = Kerberos, 4 = SAML, 5 = JWT.
    pub identity_type: u8,
    /// The primary identity field, length-prefixed on the wire (§D.3.3.7).
    pub primary: Vec<u8>,
    /// Only meaningful for type 2.
    pub secondary: Vec<u8>,
    /// True when the requestor asks for a positive response item (§D.3.3.7).
    pub positive_response_requested: bool,
}

impl UserIdentity {
    /// Validation rule: a secondary field is only allowed for type 2.
    pub fn validate(&self) -> Result<()> {
        if !(1..=5).contains(&self.identity_type) {
            return Err(NetworkError::protocol("user identity type must be 1..=5"));
        }
        if self.identity_type != 2 && !self.secondary.is_empty() {
            return Err(NetworkError::protocol(
                "user identity passcode requires type 2",
            ));
        }
        Ok(())
    }
}

/// User information sub-items.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct UserInformation {
    /// Maximum PDU length this side receives; `0` means unlimited on the wire.
    pub max_pdu_length: u32,
    /// Implementation Class UID sub-item (`0x52`), omitted when `None`.
    pub implementation_class_uid: Option<String>,
    /// Implementation Version Name sub-item (`0x55`), omitted when `None`.
    pub implementation_version_name: Option<String>,
    /// Asynchronous operations window (`0x53`), omitted at the `(1,1)` default.
    pub async_operations: Option<AsyncOperations>,
    /// Role selection sub-items (`0x54`), one per abstract syntax.
    pub role_selections: Vec<RoleSelection>,
    /// SOP class extended negotiation sub-items (`0x56`), one per SOP class.
    pub extended_negotiations: Vec<ExtendedNegotiation>,
    /// Common extended negotiation items, one per SOP class (RQ only).
    pub common_extended: Vec<CommonExtended>,
    /// User identity request sub-item (`0x58`), RQ only.
    pub user_identity: Option<UserIdentity>,
    /// AC only: the server's answer to a user identity request.
    pub user_identity_response: Option<Vec<u8>>,
}

/// SOP class common extended negotiation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommonExtended {
    /// SOP class whose service class and generalizations are identified.
    pub sop_class_uid: String,
    /// Service class of `sop_class_uid`.
    pub service_class_uid: String,
    /// Related general SOP classes; an empty list is permitted.
    pub related_general_sop_classes: Vec<String>,
}

impl UserInformation {
    /// A minimal user information item with the given maximum PDU size.
    pub fn new(max_pdu_length: u32) -> Self {
        UserInformation {
            max_pdu_length,
            ..Default::default()
        }
    }
}

/// A-ASSOCIATE-RQ or A-ASSOCIATE-AC body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Associate {
    /// Protocol version, `1` in the current standard.
    pub protocol_version: u16,
    /// The called AE title, the SCP the association addresses.
    pub called_ae: String,
    /// The calling AE title, the SCU opening the association.
    pub calling_ae: String,
    /// The application context UID; always [`APPLICATION_CONTEXT`].
    pub application_context: String,
    /// The proposed (RQ) or accepted (AC) presentation contexts.
    pub presentation_contexts: Vec<PresentationContext>,
    /// The user information item.
    pub user_information: UserInformation,
}

impl Associate {
    /// A fresh association with the standard application context.
    pub fn new(called_ae: impl Into<String>, calling_ae: impl Into<String>) -> Self {
        Associate {
            protocol_version: 1,
            called_ae: into_ae(called_ae),
            calling_ae: into_ae(calling_ae),
            application_context: APPLICATION_CONTEXT.to_string(),
            presentation_contexts: Vec::new(),
            user_information: UserInformation::new(16384),
        }
    }
}

/// A-ASSOCIATE-RJ body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssociateRj {
    /// Permanent or transient rejection.
    pub result: RejectResult,
    /// Who rejected: the called AE, the ACSE provider or the presentation provider.
    pub source: RejectSource,
    /// Reason code, whose wording depends on `source`.
    pub reason: u8,
}

/// One PDV inside a P-DATA-TF.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pdv {
    /// The presentation context ID this PDV belongs to.
    pub context_id: u8,
    /// True for a command PDV, false for a dataset PDV.
    pub is_command: bool,
    /// True when this PDV completes the message unit.
    pub is_last: bool,
    /// The PDV value. `Bytes` so a decoded PDV shares its frame's buffer
    /// instead of copying it.
    pub data: Bytes,
}

/// P-DATA-TF body.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PData {
    /// The PDVs in wire order, each tagged as command or dataset.
    pub pdvs: Vec<Pdv>,
}

/// A-ABORT body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Abort {
    /// Who aborted: the service user (`0`) or the service provider (`2`).
    pub source: AbortSource,
    /// Abort reason code, carried through unchanged.
    pub reason: u8,
}

// -- decoding ------------------------------------------------------------

/// Decodes one PDU from a complete frame (header included).
///
/// Borrowed convenience wrapper; the transport uses [`decode_bytes`] so a
/// P-DATA frame is not copied.
pub fn decode(bytes: &[u8]) -> Result<Pdu> {
    decode_bytes(Bytes::copy_from_slice(bytes))
}

/// Decodes one PDU from an owned frame, letting each P-DATA PDV share the
/// frame's buffer (`Bytes::slice`) instead of copying it.
pub fn decode_bytes(frame: Bytes) -> Result<Pdu> {
    if frame.len() < 6 {
        return Err(NetworkError::protocol(
            "PDU is shorter than its 6-byte header",
        ));
    }
    let pdu_type =
        PduType::from_code(frame[0]).ok_or(NetworkError::protocol("unknown PDU type"))?;
    let length = u32::from_be_bytes([frame[2], frame[3], frame[4], frame[5]]);
    if length > MAX_PDU_SIZE {
        return Err(NetworkError::protocol(
            "PDU length exceeds the 262144-byte receive limit",
        ));
    }
    let end = 6 + length as usize;
    if frame.len() < end {
        return Err(NetworkError::protocol("PDU body is truncated"));
    }
    if frame.len() != end {
        return Err(NetworkError::protocol("bytes remain after the PDU body"));
    }
    let body = frame.slice(6..end);

    Ok(match pdu_type {
        PduType::AssociateRq => Pdu::AssociateRq(decode_associate(&body, true)?),
        PduType::AssociateAc => Pdu::AssociateAc(decode_associate(&body, false)?),
        PduType::AssociateRj => Pdu::AssociateRj(decode_associate_rj(&body)?),
        PduType::PDataTf => Pdu::PData(decode_pdata_bytes(body)?),
        PduType::ReleaseRq => Pdu::ReleaseRq,
        PduType::ReleaseRp => Pdu::ReleaseRp,
        PduType::Abort => Pdu::Abort(decode_abort(&body)?),
    })
}

/// Reads a big-endian `u16` at `at`.
fn u16_at(bytes: &[u8], at: usize) -> Result<u16> {
    let slice = bytes
        .get(at..at + 2)
        .ok_or(NetworkError::protocol("truncated u16"))?;
    Ok(u16::from_be_bytes([slice[0], slice[1]]))
}

/// Reads a big-endian `u32` at `at`.
fn u32_at(bytes: &[u8], at: usize) -> Result<u32> {
    let slice = bytes
        .get(at..at + 4)
        .ok_or(NetworkError::protocol("truncated u32"))?;
    Ok(u32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

/// AE titles are 16 bytes, space padded.
fn decode_ae(bytes: &[u8]) -> String {
    trim_ae_title(&String::from_utf8_lossy(bytes)).to_string()
}

pub(crate) fn validate_ae_title(value: &str) -> Result<()> {
    let value = trim_ae_title(value);
    let bytes = value.as_bytes();
    if bytes.is_empty()
        || bytes.len() > 16
        || bytes
            .iter()
            .any(|byte| !(0x20..=0x7e).contains(byte) || *byte == b'\\')
    {
        return Err(NetworkError::protocol(
            "AE title must contain 1..=16 printable ASCII bytes",
        ));
    }
    Ok(())
}

/// Compares two AE titles after trimming insignificant padding.
pub(crate) fn ae_titles_match(left: &str, right: &str) -> bool {
    trim_ae_title(left) == trim_ae_title(right)
}

/// Trims insignificant leading/trailing spaces and NUL padding from an AE
/// title (PS3.5 Table 6.2-1). Encoding validates the 16-byte limit instead of
/// silently truncating a caller's title.
fn into_ae(value: impl Into<String>) -> String {
    let value: String = value.into();
    trim_ae_title(&value).to_string()
}

fn encode_ae(value: &str) -> [u8; 16] {
    let mut out = [b' '; 16];
    for (i, b) in value.as_bytes().iter().take(16).enumerate() {
        out[i] = *b;
    }
    out
}

fn encode_ae_reserved(value: &str) -> [u8; 16] {
    if validate_ae_title(value).is_ok() {
        encode_ae(value)
    } else {
        [b' '; 16]
    }
}

fn decode_associate(body: &[u8], is_rq: bool) -> Result<Associate> {
    if body.len() < 68 {
        return Err(NetworkError::protocol("A-ASSOCIATE body is truncated"));
    }
    let protocol_version = u16_at(body, 0)?;
    let called_ae = decode_ae(&body[4..20]);
    let calling_ae = decode_ae(&body[20..36]);

    let mut offset = 68usize;
    let mut application_context = String::new();
    let mut presentation_contexts = Vec::new();
    let mut user_information = UserInformation::default();

    while offset < body.len() {
        let (item_type, start, end) = item_header(body, offset)?;
        let value = &body[start..end];
        match item_type {
            item::APPLICATION_CONTEXT => {
                application_context = decode_string(value);
            }
            item::PRESENTATION_CONTEXT_RQ => {
                if !is_rq {
                    return Err(NetworkError::protocol(
                        "presentation-context RQ item inside an A-ASSOCIATE-AC",
                    ));
                }
                presentation_contexts.push(decode_presentation_context(value, false)?);
            }
            item::PRESENTATION_CONTEXT_AC => {
                if is_rq {
                    return Err(NetworkError::protocol(
                        "presentation-context AC item inside an A-ASSOCIATE-RQ",
                    ));
                }
                presentation_contexts.push(decode_presentation_context(value, true)?);
            }
            item::USER_INFORMATION => {
                user_information = decode_user_information(value, is_rq)?;
            }
            // unknown top-level items are skipped by length
            _ => {}
        }
        offset = end;
    }

    Ok(Associate {
        protocol_version,
        called_ae,
        calling_ae,
        application_context,
        presentation_contexts,
        user_information,
    })
}

/// Decodes a presentation-context item.
///
/// The RQ item (PS3.8 Table 9-13) has three reserved bytes where the AC item
/// (Table 9-18) has its Result/Reason field; a reserved byte must not be
/// tested when received, so `result` is only read for an AC item.
fn decode_presentation_context(value: &[u8], is_ac: bool) -> Result<PresentationContext> {
    if value.len() < 4 {
        return Err(NetworkError::protocol("presentation context is truncated"));
    }
    let id = value[0];
    // AC: ID(1) Reserved(1) Result/Reason(1) Reserved(1) — PS3.8 §9.3.3.2.
    // RQ: ID(1) Reserved(1) Reserved(1) Reserved(1) — PS3.8 §9.3.2.2.
    let result = if is_ac { value[2] } else { 0 };
    let mut abstract_syntax = String::new();
    let mut transfer_syntaxes = Vec::new();

    let mut offset = 4usize;
    while offset < value.len() {
        let (item_type, start, end) = item_header(value, offset)?;
        let uid = decode_string(&value[start..end]);
        match item_type {
            item::ABSTRACT_SYNTAX => abstract_syntax = uid,
            item::TRANSFER_SYNTAX => transfer_syntaxes.push(uid),
            _ => {}
        }
        offset = end;
    }

    Ok(PresentationContext {
        id,
        abstract_syntax,
        transfer_syntaxes,
        result,
    })
}

/// Decodes the user-information sub-items.
///
/// Item 0x56 means "requested" in an RQ and "accepted" in an AC: the wire
/// cannot say which, so the association direction decides.
fn decode_user_information(value: &[u8], is_rq: bool) -> Result<UserInformation> {
    let mut out = UserInformation::default();
    let mut offset = 0usize;
    while offset < value.len() {
        let (item_type, start, end) = item_header(value, offset)?;
        let raw = &value[start..end];
        match item_type {
            item::MAX_PDU_LENGTH => {
                if raw.len() != 4 {
                    return Err(NetworkError::protocol(
                        "Maximum Length Received item must be four bytes",
                    ));
                }
                out.max_pdu_length = u32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]);
            }
            item::IMPLEMENTATION_CLASS_UID => {
                out.implementation_class_uid = Some(decode_string(raw));
            }
            item::IMPLEMENTATION_VERSION_NAME => {
                out.implementation_version_name = Some(decode_string(raw));
            }
            item::ASYNC_OPERATIONS => {
                if raw.len() != 4 {
                    return Err(NetworkError::protocol(
                        "Asynchronous Operations item must be four bytes",
                    ));
                }
                out.async_operations = Some(AsyncOperations {
                    invoked: u16::from_be_bytes([raw[0], raw[1]]),
                    performed: u16::from_be_bytes([raw[2], raw[3]]),
                });
            }
            item::ROLE_SELECTION => {
                // [uid_len u16][uid][scu][scp] — PS3.8 §D.3.3.4
                if raw.len() < 4 {
                    return Err(NetworkError::protocol("role selection is truncated"));
                } else {
                    let uid_len = u16::from_be_bytes([raw[0], raw[1]]) as usize;
                    let uid = raw.get(2..2 + uid_len).ok_or(NetworkError::protocol(
                        "role selection UID runs past the item",
                    ))?;
                    let scu = *raw
                        .get(2 + uid_len)
                        .ok_or(NetworkError::protocol("role selection has no SCU role"))?;
                    let scp = *raw
                        .get(3 + uid_len)
                        .ok_or(NetworkError::protocol("role selection has no SCP role"))?;
                    out.role_selections.push(RoleSelection {
                        sop_class: decode_string(uid),
                        scu_role: scu != 0,
                        scp_role: scp != 0,
                    });
                    if raw.len() != 4 + uid_len
                        && !(raw.len() == 5 + uid_len && raw.last() == Some(&0))
                    {
                        return Err(NetworkError::protocol("role selection has trailing bytes"));
                    }
                }
            }
            item::SOP_CLASS_EXTENDED_NEGOTIATION => {
                let mut ext = decode_extended_negotiation(raw)?;
                if !is_rq {
                    // the decoder fills `requested`; in an AC those bytes are the answer
                    ext.accepted = std::mem::take(&mut ext.requested);
                }
                out.extended_negotiations.push(ext);
            }
            item::SOP_CLASS_COMMON_EXTENDED => {
                // common extended negotiation is RQ-only (PS3.7)
                if is_rq {
                    out.common_extended.push(decode_common_extended(raw)?);
                }
            }
            item::USER_IDENTITY_RQ => {
                // type(1) positive(1) primary_len(2) primary
                // secondary_len(2) secondary — PS3.8 §D.3.3.7
                if raw.len() < 4 {
                    return Err(NetworkError::protocol("user identity request is truncated"));
                } else {
                    // Trust boundary: the type is one of 1..=5 (§D.3.3.7).
                    if !(1..=5).contains(&raw[0]) {
                        return Err(NetworkError::protocol("user identity type must be 1..=5"));
                    }
                    let primary_len = u16::from_be_bytes([raw[2], raw[3]]) as usize;
                    let primary = raw
                        .get(4..4 + primary_len)
                        .ok_or(NetworkError::protocol(
                            "user identity primary field runs past the item",
                        ))?
                        .to_vec();
                    let secondary_at = 4 + primary_len;
                    let secondary_len = u16_at(raw, secondary_at)? as usize;
                    let secondary = raw
                        .get(secondary_at + 2..secondary_at + 2 + secondary_len)
                        .ok_or(NetworkError::protocol(
                            "user identity secondary field runs past the item",
                        ))?
                        .to_vec();
                    let identity = UserIdentity {
                        identity_type: raw[0],
                        primary,
                        secondary,
                        positive_response_requested: raw[1] != 0,
                    };
                    identity.validate()?;
                    out.user_identity = Some(identity);
                    if secondary_at + 2 + secondary_len != raw.len()
                        && !(secondary_at + 3 + secondary_len == raw.len()
                            && raw.last() == Some(&0))
                    {
                        return Err(NetworkError::protocol(
                            "user identity request has trailing bytes",
                        ));
                    }
                }
            }
            item::USER_IDENTITY_AC => {
                // PS3.8 §D.3.3.7: the item body is a length-prefixed server
                // response, `[server-response-length u16][response bytes]`.
                let server_len = u16_at(raw, 0)? as usize;
                let response = raw.get(2..2 + server_len).ok_or(NetworkError::protocol(
                    "user identity server response runs past the item",
                ))?;
                if raw.len() != 2 + server_len
                    && !(raw.len() == 3 + server_len && raw.last() == Some(&0))
                {
                    return Err(NetworkError::protocol(
                        "user identity response has trailing bytes",
                    ));
                }
                out.user_identity_response = Some(response.to_vec());
            }
            // unknown sub-items are skipped by length
            _ => {}
        }
        offset = end;
    }
    Ok(out)
}

fn decode_extended_negotiation(raw: &[u8]) -> Result<ExtendedNegotiation> {
    if raw.len() < 2 {
        return Err(NetworkError::protocol("extended negotiation is truncated"));
    }
    let uid_len = u16::from_be_bytes([raw[0], raw[1]]) as usize;
    let uid = raw.get(2..2 + uid_len).ok_or(NetworkError::protocol(
        "extended negotiation UID runs past the item",
    ))?;
    let requested = raw[2 + uid_len..].to_vec();
    Ok(ExtendedNegotiation {
        sop_class: decode_string(uid),
        requested,
        accepted: Vec::new(),
    })
}

fn decode_common_extended(raw: &[u8]) -> Result<CommonExtended> {
    let mut offset = 0;
    let read_uid = |offset: &mut usize, message| -> Result<String> {
        let len = u16_at(raw, *offset)? as usize;
        let start = *offset + 2;
        let uid = raw
            .get(start..start + len)
            .ok_or(NetworkError::protocol(message))?;
        *offset = start + len;
        Ok(decode_string(uid))
    };
    let sop_class_uid = read_uid(
        &mut offset,
        "common extended SOP class UID runs past the item",
    )?;
    let service_class_uid = read_uid(
        &mut offset,
        "common extended service class UID runs past the item",
    )?;
    let related_len = u16_at(raw, offset)? as usize;
    offset += 2;
    if offset + related_len != raw.len() {
        return Err(NetworkError::protocol(
            "common extended related SOP class aggregate length does not match the item",
        ));
    }
    let mut related = Vec::new();
    while offset < raw.len() {
        related.push(read_uid(
            &mut offset,
            "common extended related SOP class runs past the item",
        )?);
    }
    let common = CommonExtended {
        sop_class_uid,
        service_class_uid,
        related_general_sop_classes: related,
    };
    crate::extended::validate_common_extended(&common)?;
    Ok(common)
}

fn decode_associate_rj(body: &[u8]) -> Result<AssociateRj> {
    // reserved(1) result(1) source(1) reason(1)
    if body.len() < 4 {
        return Err(NetworkError::protocol("A-ASSOCIATE-RJ body is truncated"));
    }
    let result =
        RejectResult::from_code(body[1]).ok_or(NetworkError::protocol("unknown reject result"))?;
    let source =
        RejectSource::from_code(body[2]).ok_or(NetworkError::protocol("unknown reject source"))?;
    Ok(AssociateRj {
        result,
        source,
        reason: body[3],
    })
}

fn decode_pdata_bytes(body: Bytes) -> Result<PData> {
    // A streaming peer usually sends one PDV, even when its value fills the PDU.
    let mut pdvs = Vec::with_capacity(1);
    let mut offset = 0usize;
    while offset < body.len() {
        let len = u32_at(body.as_ref(), offset)? as usize;
        let start = offset + 4;
        let end = start
            .checked_add(len)
            .ok_or(NetworkError::protocol("PDV length overflow"))?;
        if end > body.len() || len < 2 {
            return Err(NetworkError::protocol("PDV runs past the PDU"));
        }
        let context_id = body[start];
        let header = body[start + 1];
        // PS3.8 §9.3.2: a presentation-context-id is odd and 1..=255.
        if context_id == 0 || context_id & 1 == 0 {
            return Err(NetworkError::protocol(
                "PDV has an invalid presentation context id",
            ));
        }
        // PS3.8 §E.2: bits 2-7 of the message control header are reserved and
        // the receiver must not check them, so only bits 0/1 are read.
        // The PDV value is even-padded on the wire and the pad byte is
        // indistinguishable from real data at this layer, so it is kept.
        // The DIMSE assembler delimits real content by the command group
        // length and by dataset parsing, which tolerate trailing padding.
        // `slice` shares the frame buffer: no per-PDV copy.
        let value = body.slice(start + 2..end);
        pdvs.push(Pdv {
            context_id,
            is_command: header & 0x01 != 0,
            is_last: header & 0x02 != 0,
            data: value,
        });
        offset = end;
    }
    Ok(PData { pdvs })
}

fn decode_abort(body: &[u8]) -> Result<Abort> {
    if body.len() < 4 {
        return Err(NetworkError::protocol("A-ABORT body is truncated"));
    }
    let source =
        AbortSource::from_code(body[2]).ok_or(NetworkError::protocol("unknown abort source"))?;
    Ok(Abort {
        source,
        reason: body[3],
    })
}

// -- encoding ------------------------------------------------------------

/// Encodes a PDU into a complete frame (header included).
///
/// Fails when an A-ASSOCIATE item value does not fit its 16-bit Item-length
/// (PS3.8 §9.3.2): writing a wrapped length would corrupt the PDU silently.
pub fn encode(pdu: &Pdu) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    encode_into(pdu, &mut out)?;
    Ok(out)
}

/// Appends one encoded frame to `out`.
///
/// P-DATA is encoded straight into `out` (the hot send path allocates no
/// intermediate body buffer); the other, rare PDU kinds build their body first.
pub fn encode_into(pdu: &Pdu, out: &mut Vec<u8>) -> Result<()> {
    if let Pdu::PData(p) = pdu {
        return encode_pdata_into(p, out);
    }
    let body = encode_body(pdu)?;
    out.reserve(body.len() + 6);
    out.push(pdu.pdu_type() as u8);
    out.push(0);
    out.extend_from_slice(&(body.len() as u32).to_be_bytes());
    out.extend_from_slice(&body);
    Ok(())
}

fn encode_body(pdu: &Pdu) -> Result<Vec<u8>> {
    Ok(match pdu {
        Pdu::AssociateRq(a) => encode_associate(a, true)?,
        Pdu::AssociateAc(a) => encode_associate(a, false)?,
        Pdu::AssociateRj(rj) => vec![0, rj.result.code(), rj.source.code(), rj.reason],
        Pdu::PData(_) => unreachable!("P-DATA is encoded directly by encode_into"),
        Pdu::ReleaseRq | Pdu::ReleaseRp => vec![0, 0, 0, 0],
        Pdu::Abort(a) => vec![0, 0, a.source.code(), a.reason],
    })
}

/// `type(1) reserved(1) length(2) value`, the item framing used inside A-ASSOCIATE
/// (PS3.8 §9.3.2: items carry a 16-bit Item-length, unlike P-DATA PDVs whose
/// length is 32-bit). UL item values use their actual length without padding.
fn push_item(out: &mut Vec<u8>, item_type: u8, value: &[u8]) -> Result<()> {
    let len = u16::try_from(value.len()).map_err(|_| {
        NetworkError::protocol("A-ASSOCIATE item value exceeds the 16-bit item length")
    })?;
    out.push(item_type);
    out.push(0); // reserved
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(value);
    Ok(())
}

/// Converts a byte length to one of the 16-bit lengths used by UL sub-items.
///
/// A number of association sub-items carry an embedded length in addition to
/// the enclosing item length.  Truncating those fields would leave a peer
/// desynchronised while the encoder still appeared to succeed, so every such
/// conversion must be checked.
fn checked_u16_len(len: usize) -> Result<u16> {
    u16::try_from(len).map_err(|_| {
        NetworkError::protocol("association sub-item embedded length exceeds the 16-bit limit")
    })
}

/// Reads a DICOM UL item header at `at`: type(1) reserved(1) length(2).
/// Returns `(item_type, value_start, value_end)`.
fn item_header(buf: &[u8], at: usize) -> Result<(u8, usize, usize)> {
    let hdr = buf
        .get(at..at + 4)
        .ok_or(NetworkError::protocol("truncated item header"))?;
    let len = u16::from_be_bytes([hdr[2], hdr[3]]) as usize;
    let start = at + 4;
    let end = start
        .checked_add(len)
        .ok_or(NetworkError::protocol("item length overflow"))?;
    if end > buf.len() {
        return Err(NetworkError::protocol("item runs past its parent"));
    }
    Ok((hdr[0], start, end))
}

/// Tolerates UID/string padding from nonconforming peers on the read path.
fn decode_string(raw: &[u8]) -> String {
    trim_trailing_padding(&String::from_utf8_lossy(raw)).to_string()
}

fn encode_associate(a: &Associate, is_rq: bool) -> Result<Vec<u8>> {
    let called_ae = trim_ae_title(&a.called_ae);
    let calling_ae = trim_ae_title(&a.calling_ae);
    let (called_wire, calling_wire) = if is_rq {
        validate_ae_title(called_ae).map_err(|_| {
            NetworkError::protocol("called AE title must contain 1..=16 printable ASCII bytes")
        })?;
        validate_ae_title(calling_ae).map_err(|_| {
            NetworkError::protocol("calling AE title must contain 1..=16 printable ASCII bytes")
        })?;
        (encode_ae(called_ae), encode_ae(calling_ae))
    } else {
        // PS3.8 Table 9-17: the AC AE-title fields are reserved. A peer's
        // malformed request AE must not prevent the AC from being encoded: echo
        // a valid title, otherwise encode the reserved all-space form.
        (
            encode_ae_reserved(called_ae),
            encode_ae_reserved(calling_ae),
        )
    };
    let mut out = Vec::new();
    out.extend_from_slice(&a.protocol_version.to_be_bytes());
    out.extend_from_slice(&[0, 0]);
    out.extend_from_slice(&called_wire);
    out.extend_from_slice(&calling_wire);
    out.extend_from_slice(&[0u8; 32]);

    push_item(
        &mut out,
        item::APPLICATION_CONTEXT,
        a.application_context.as_bytes(),
    )?;

    for pc in &a.presentation_contexts {
        let mut body = Vec::new();
        // ID(1) Reserved(1) Result/Reason(1) Reserved(1) — PS3.8 §9.3.3.2
        body.push(pc.id);
        body.push(0);
        body.push(if is_rq { 0 } else { pc.result });
        body.push(0);
        if is_rq {
            push_item(
                &mut body,
                item::ABSTRACT_SYNTAX,
                pc.abstract_syntax.as_bytes(),
            )?;
            for syntax in &pc.transfer_syntaxes {
                push_item(&mut body, item::TRANSFER_SYNTAX, syntax.as_bytes())?;
            }
        } else {
            // PS3.8 Table 9-18: the Transfer Syntax sub-item is mandatory in an
            // AC context item; when Result/Reason is not acceptance the value
            // "shall not be significant and its value shall not be tested when
            // received". So a rejected context must still carry one, and the
            // placeholder is the named UID constant, not a second copy.
            let syntax = if pc.result == 0 {
                pc.transfer_syntaxes
                    .first()
                    .map(String::as_str)
                    .ok_or(NetworkError::protocol(
                        "accepted presentation context has no transfer syntax",
                    ))?
            } else {
                radicom::uids::IMPLICIT_VR_LITTLE_ENDIAN
            };
            // an A-ASSOCIATE-AC carries exactly one accepted transfer syntax and
            // never repeats the abstract syntax
            push_item(&mut body, item::TRANSFER_SYNTAX, syntax.as_bytes())?;
        }
        push_item(
            &mut out,
            if is_rq {
                item::PRESENTATION_CONTEXT_RQ
            } else {
                item::PRESENTATION_CONTEXT_AC
            },
            &body,
        )?;
    }

    let mut user = Vec::new();
    push_item(
        &mut user,
        item::MAX_PDU_LENGTH,
        &clamp_max_pdu_length(a.user_information.max_pdu_length).to_be_bytes(),
    )?;
    if let Some(uid) = &a.user_information.implementation_class_uid {
        push_item(&mut user, item::IMPLEMENTATION_CLASS_UID, uid.as_bytes())?;
    }
    if let Some(version) = &a.user_information.implementation_version_name {
        // PS3.7 §D.3.3.2.2: Implementation Version Name is SH, at most 16 bytes.
        if version.len() > 16 {
            return Err(NetworkError::protocol(
                "Implementation Version Name exceeds the 16-byte SH limit",
            ));
        }
        push_item(
            &mut user,
            item::IMPLEMENTATION_VERSION_NAME,
            version.as_bytes(),
        )?;
    }
    if let Some(async_ops) = a.user_information.async_operations {
        if !async_ops.is_default() {
            let mut value = Vec::with_capacity(4);
            value.extend_from_slice(&async_ops.invoked.to_be_bytes());
            value.extend_from_slice(&async_ops.performed.to_be_bytes());
            push_item(&mut user, item::ASYNC_OPERATIONS, &value)?;
        }
    }
    for role in &a.user_information.role_selections {
        // [uid_len u16][uid][scu][scp] — PS3.8 §D.3.3.4
        let mut value = Vec::with_capacity(4 + role.sop_class.len());
        value.extend_from_slice(&checked_u16_len(role.sop_class.len())?.to_be_bytes());
        value.extend_from_slice(role.sop_class.as_bytes());
        value.push(u8::from(role.scu_role));
        value.push(u8::from(role.scp_role));
        push_item(&mut user, item::ROLE_SELECTION, &value)?;
    }
    for ext in &a.user_information.extended_negotiations {
        let info = if is_rq { &ext.requested } else { &ext.accepted };
        let mut value = Vec::with_capacity(2 + ext.sop_class.len() + info.len());
        value.extend_from_slice(&checked_u16_len(ext.sop_class.len())?.to_be_bytes());
        value.extend_from_slice(ext.sop_class.as_bytes());
        // flat Service Class Application Information, one byte per field
        value.extend_from_slice(info);
        push_item(&mut user, item::SOP_CLASS_EXTENDED_NEGOTIATION, &value)?;
    }
    if is_rq {
        for common in &a.user_information.common_extended {
            crate::extended::validate_common_extended(common)?;
            let mut value = Vec::new();
            value.extend_from_slice(&checked_u16_len(common.sop_class_uid.len())?.to_be_bytes());
            value.extend_from_slice(common.sop_class_uid.as_bytes());
            value
                .extend_from_slice(&checked_u16_len(common.service_class_uid.len())?.to_be_bytes());
            value.extend_from_slice(common.service_class_uid.as_bytes());
            let related_len =
                common
                    .related_general_sop_classes
                    .iter()
                    .try_fold(0usize, |total, uid| {
                        let uid_len = checked_u16_len(uid.len())?;
                        total.checked_add(2 + usize::from(uid_len)).ok_or_else(|| {
                            NetworkError::protocol(
                                "common extended related SOP classes length overflows",
                            )
                        })
                    })?;
            let related_len = checked_u16_len(related_len)?;
            value.extend_from_slice(&related_len.to_be_bytes());
            for uid in &common.related_general_sop_classes {
                value.extend_from_slice(&checked_u16_len(uid.len())?.to_be_bytes());
                value.extend_from_slice(uid.as_bytes());
            }
            push_item(&mut user, item::SOP_CLASS_COMMON_EXTENDED, &value)?;
        }
    }
    if let Some(identity) = &a.user_information.user_identity {
        if is_rq {
            identity.validate()?;
            // type(1) positive(1) primary_len(2) primary
            // secondary_len(2) secondary — PS3.8 §D.3.3.7
            let mut value = Vec::new();
            value.push(identity.identity_type);
            value.push(u8::from(identity.positive_response_requested));
            value.extend_from_slice(&checked_u16_len(identity.primary.len())?.to_be_bytes());
            value.extend_from_slice(&identity.primary);
            value.extend_from_slice(&checked_u16_len(identity.secondary.len())?.to_be_bytes());
            value.extend_from_slice(&identity.secondary);
            push_item(&mut user, item::USER_IDENTITY_RQ, &value)?;
        }
    }
    if let Some(response) = &a.user_information.user_identity_response {
        if !is_rq {
            // PS3.8 §D.3.3.7: server-response-length (u16) then the response
            if response.len() > u16::MAX as usize {
                return Err(NetworkError::protocol(
                    "user identity server response exceeds 65535 bytes",
                ));
            }
            let mut value = Vec::with_capacity(2 + response.len());
            value.extend_from_slice(&(response.len() as u16).to_be_bytes());
            value.extend_from_slice(response);
            push_item(&mut user, item::USER_IDENTITY_AC, &value)?;
        }
    }
    push_item(&mut out, item::USER_INFORMATION, &user)?;
    Ok(out)
}

fn encode_pdata_into(p: &PData, out: &mut Vec<u8>) -> Result<()> {
    // Validate and measure before touching `out`, so an invalid P-DATA value
    // cannot leave a partially appended frame behind.  The receive side uses
    // the same 256 KiB body ceiling (PS3.8 Maximum Length Received).
    let mut body_len = 0usize;
    for pdv in &p.pdvs {
        if pdv.context_id == 0 || pdv.context_id & 1 == 0 {
            return Err(NetworkError::protocol(
                "PDV has an invalid presentation context id",
            ));
        }
        let value_len = pdv
            .data
            .len()
            .checked_add(pdv.data.len() % 2)
            .ok_or(NetworkError::protocol("PDV value length overflows"))?;
        let pdv_len = value_len
            .checked_add(2)
            .ok_or(NetworkError::protocol("PDV length overflows"))?;
        if pdv_len > u32::MAX as usize {
            return Err(NetworkError::protocol(
                "PDV length exceeds the 32-bit limit",
            ));
        }
        body_len = body_len
            .checked_add(4)
            .and_then(|length| length.checked_add(pdv_len))
            .ok_or(NetworkError::protocol("P-DATA body length overflows"))?;
        if body_len > MAX_PDU_SIZE as usize {
            return Err(NetworkError::protocol(
                "P-DATA body exceeds the 262144-byte receive limit",
            ));
        }
    }
    // header placeholder: type(1) reserved(1) length(4), patched below
    let start = out.len();
    out.reserve(6 + body_len);
    out.extend_from_slice(&[0x04, 0, 0, 0, 0, 0]);
    for pdv in &p.pdvs {
        // value is padded to an even length on the wire
        let pad = pdv.data.len() % 2;
        let value_len = pdv.data.len() + pad;
        out.extend_from_slice(&((value_len + 2) as u32).to_be_bytes());
        out.push(pdv.context_id);
        let mut header = 0u8;
        if pdv.is_command {
            header |= 0x01;
        }
        if pdv.is_last {
            header |= 0x02;
        }
        out.push(header);
        out.extend_from_slice(&pdv.data);
        if pad == 1 {
            out.push(0);
        }
    }
    let body_len = u32::try_from(out.len() - start - 6)
        .map_err(|_| NetworkError::protocol("P-DATA body length exceeds the 32-bit limit"))?;
    out[start + 2..start + 6].copy_from_slice(&body_len.to_be_bytes());
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_large_p_data_with_one_pdv_keeps_one_slot() {
        let pdata = super::PData {
            pdvs: vec![super::Pdv {
                context_id: 1,
                is_command: false,
                is_last: true,
                data: vec![0; 16 * 1024].into(),
            }],
        };
        let encoded = super::encode(&super::Pdu::PData(pdata)).unwrap();
        let super::Pdu::PData(decoded) = super::decode(&encoded).unwrap() else {
            panic!("expected P-DATA");
        };
        assert_eq!(decoded.pdvs.capacity(), 1);
    }

    use super::*;

    #[test]
    fn standard_common_extended_fixture_has_sop_service_and_related_lengths() {
        // PS3.7 Table D.3-12: SOP UID, service UID, aggregate related length.
        let raw = b"\x00\x051.2.3\x00\x051.2.4\x00\x07\x00\x051.2.5";
        let common = super::decode_common_extended(raw).unwrap();
        assert_eq!(common.sop_class_uid, "1.2.3");
        assert_eq!(common.service_class_uid, "1.2.4");
        let mut rq = Associate::new("SCP", "SCU");
        rq.user_information.common_extended.push(common.clone());
        assert_eq!(
            item_value(
                &user_items(&encode(&Pdu::AssociateRq(rq))),
                item::SOP_CLASS_COMMON_EXTENDED
            )
            .unwrap(),
            raw
        );
        assert_eq!(common.related_general_sop_classes, ["1.2.5"]);
    }

    #[test]
    fn standard_common_extended_retains_multiple_items() {
        let raw = b"\x57\x00\x00\x13\x00\x051.2.3\x00\x051.2.4\x00\x03\x00\x011\x57\x00\x00\x13\x00\x051.2.6\x00\x051.2.4\x00\x03\x00\x012";
        let user = super::decode_user_information(raw, true).unwrap();
        assert_eq!(user.common_extended.len(), 2);
        assert_eq!(user.common_extended[0].sop_class_uid, "1.2.3");
        assert_eq!(user.common_extended[1].sop_class_uid, "1.2.6");
        let empty = super::decode_common_extended(b"\x00\x051.2.7\x00\x051.2.4\x00\x00").unwrap();
        assert!(empty.related_general_sop_classes.is_empty());
        let mut rq = Associate::new("SCP", "SCU");
        rq.user_information.common_extended = user.common_extended;
        rq.user_information.common_extended.push(empty);
        let wire = encode(&Pdu::AssociateRq(rq));
        assert_eq!(
            &user_items(&wire)[8..],
            [
                raw.as_slice(),
                b"\x57\x00\x00\x10\x00\x051.2.7\x00\x051.2.4\x00\x00"
            ]
            .concat()
        );
        let Pdu::AssociateRq(back) = decode(&wire).unwrap() else {
            panic!("expected RQ")
        };
        assert_eq!(back.user_information.common_extended.len(), 3);
    }

    #[test]
    fn standard_common_extended_rejects_inconsistent_related_lengths() {
        for raw in [
            &b"\x00\x051.2.3\x00\x051.2.4\x00\x04\x00\x011"[..], // aggregate overrun
            &b"\x00\x051.2.3\x00\x051.2.4\x00\x02\x00\x011"[..], // aggregate underrun
            &b"\x00\x051.2.3\x00\x051.2.4\x00\x01\x00"[..],      // partial length
            &b"\x00\x051.2.3\x00\x051.2.4\x00\x03\x00\x021"[..], // UID overrun
        ] {
            assert!(super::decode_common_extended(raw).is_err(), "{raw:?}");
        }
        let mut rq = Associate::new("SCP", "SCU");
        rq.user_information.common_extended.push(CommonExtended {
            sop_class_uid: "1.2.3".into(),
            service_class_uid: "1.2.4".into(),
            related_general_sop_classes: vec!["1".repeat(65_534)],
        });
        assert!(super::encode(&Pdu::AssociateRq(rq)).is_err());
    }

    #[test]
    fn standard_extended_fixture_preserves_a_zero_final_field() {
        let ext = super::decode_extended_negotiation(b"\x00\x051.2.3\x01\x01\x00").unwrap();
        assert_eq!(ext.requested, [1, 1, 0]);
    }

    #[test]
    fn standard_role_items_keep_exact_odd_lengths_and_adjacent_headers() {
        let mut rq = Associate::new("SCP", "SCU");
        for uid in ["1.2.840.10008.5.1.4.1.1.2", "1.2.840.10008.5.1.4.1.1.4"] {
            rq.user_information.role_selections.push(RoleSelection {
                sop_class: uid.into(),
                scu_role: false,
                scp_role: true,
            });
        }
        let wire = encode(&Pdu::AssociateRq(rq));
        let user = user_items(&wire);
        let expected = b"\x54\x00\x00\x1d\x00\x191.2.840.10008.5.1.4.1.1.2\x00\x01\x54\x00\x00\x1d\x00\x191.2.840.10008.5.1.4.1.1.4\x00\x01";
        assert!(user.windows(expected.len()).any(|bytes| bytes == expected));
        assert_eq!(
            super::decode_user_information(expected, true)
                .unwrap()
                .role_selections
                .len(),
            2
        );
    }

    #[test]
    fn standard_rejected_ac_context_contains_a_transfer_syntax_placeholder() {
        let mut ac = Associate::new("SCP", "SCU");
        let mut pc = PresentationContext::new(1, "1.2.3", vec![]);
        pc.result = 3;
        ac.presentation_contexts.push(pc);
        let wire = encode(&Pdu::AssociateAc(ac));
        assert_eq!(
            item_value(&wire[74..], item::PRESENTATION_CONTEXT_AC).unwrap(),
            b"\x01\x00\x03\x00\x40\x00\x00\x111.2.840.10008.1.2"
        );
    }
    /// An item header plus body, as it appears inside a user-information item.
    fn user_item(item_type: u8, body: &[u8]) -> Vec<u8> {
        let mut out = vec![item_type, 0x00];
        out.extend_from_slice(&(body.len() as u16).to_be_bytes());
        out.extend_from_slice(body);
        out
    }

    #[test]
    fn a_truncated_presentation_context_is_rejected() {
        let error = decode_presentation_context(&[0x01, 0x00, 0x00], false)
            .expect_err("three bytes is not a context header");
        assert!(error.to_string().contains("truncated"), "{error}");

        // an unknown sub-item is skipped by its length, not fatal
        let mut value = vec![0x01, 0x00, 0x00, 0x00];
        value.extend_from_slice(&[0x99, 0x00, 0x00, 0x02, 0xAA, 0xBB]);
        let context = decode_presentation_context(&value, false).unwrap();
        assert_eq!(context.id, 1);
        assert!(context.abstract_syntax.is_empty());
    }

    #[test]
    fn malformed_user_information_items_are_rejected() {
        // role selection: a UID length that runs past the item
        let item = user_item(item::ROLE_SELECTION, &[0x00, 0x09, b'x', 0, 0]);
        assert!(decode_user_information(&item, true)
            .unwrap_err()
            .to_string()
            .contains("runs past"));
        // role selection: no SCU byte
        let item = user_item(item::ROLE_SELECTION, &[0x00, 0x02, b'a', b'b']);
        assert!(decode_user_information(&item, true)
            .unwrap_err()
            .to_string()
            .contains("no SCU role"));
        // role selection: no SCP byte
        let item = user_item(item::ROLE_SELECTION, &[0x00, 0x02, b'a', b'b', 1]);
        assert!(decode_user_information(&item, true)
            .unwrap_err()
            .to_string()
            .contains("no SCP role"));

        // extended negotiation: truncated and UID-past-item
        let item = user_item(item::SOP_CLASS_EXTENDED_NEGOTIATION, &[0x00]);
        assert!(decode_user_information(&item, true)
            .unwrap_err()
            .to_string()
            .contains("truncated"));
        let item = user_item(item::SOP_CLASS_EXTENDED_NEGOTIATION, &[0x00, 0x05, b'a']);
        assert!(decode_user_information(&item, true)
            .unwrap_err()
            .to_string()
            .contains("runs past"));

        // common extended negotiation: truncated
        let item = user_item(item::SOP_CLASS_COMMON_EXTENDED, &[0x00]);
        assert!(decode_user_information(&item, true)
            .unwrap_err()
            .to_string()
            .contains("truncated"));

        // user identity: primary and secondary fields past the item
        let item = user_item(item::USER_IDENTITY_RQ, &[1, 1, 0x00, 0x09, b'a']);
        assert!(decode_user_information(&item, true)
            .unwrap_err()
            .to_string()
            .contains("primary field runs past"));
        let item = user_item(
            item::USER_IDENTITY_RQ,
            &[1, 1, 0x00, 0x01, b'a', 0x00, 0x09],
        );
        assert!(decode_user_information(&item, true)
            .unwrap_err()
            .to_string()
            .contains("secondary field runs past"));

        // user identity answer: a length that runs past the item
        let item = user_item(item::USER_IDENTITY_AC, &[0xFF, 0xFF]);
        assert!(decode_user_information(&item, false)
            .unwrap_err()
            .to_string()
            .contains("runs past"));

        // an unknown item is skipped
        let item = user_item(0x7F, &[0xAA, 0xBB]);
        assert!(decode_user_information(&item, true).is_ok());
    }

    #[test]
    fn identity_and_extended_items_round_trip_through_encoding() {
        let mut association = Associate::new("CALLED", "CALLING");
        association.user_information.user_identity = Some(UserIdentity {
            identity_type: 2,
            positive_response_requested: true,
            primary: b"user".to_vec(),
            secondary: b"pass".to_vec(),
        });
        association.user_information.common_extended = vec![CommonExtended {
            sop_class_uid: "1.2.3".into(),
            service_class_uid: "1.2.3".to_string(),
            related_general_sop_classes: vec!["1.2.840.10008.5.1.4.1.1.7".to_string()],
        }];
        association.user_information.extended_negotiations = vec![ExtendedNegotiation {
            sop_class: "1.2.840.10008.5.1.4.1.1.7".to_string(),
            requested: vec![1, 0],
            accepted: vec![1, 0],
        }];
        let wire = super::encode(&Pdu::AssociateRq(association)).unwrap();
        let decoded = decode_bytes(wire.into()).unwrap();
        let Pdu::AssociateRq(back) = decoded else {
            panic!("expected an RQ")
        };
        assert_eq!(
            back.user_information.user_identity,
            Some(UserIdentity {
                identity_type: 2,
                positive_response_requested: true,
                primary: b"user".to_vec(),
                secondary: b"pass".to_vec(),
            })
        );
        assert_eq!(
            back.user_information.common_extended[0].service_class_uid,
            "1.2.3"
        );
        assert_eq!(back.user_information.extended_negotiations.len(), 1);

        // an A-ASSOCIATE-AC carries the answer, and an oversized one is refused
        let mut accept = Associate::new("CALLED", "CALLING");
        accept.user_information.user_identity_response = Some(vec![0u8; 70_000]);
        let error =
            super::encode(&Pdu::AssociateAc(accept)).expect_err("too long for the u16 length");
        assert!(error.to_string().contains("65535"), "{error}");
        let mut accept = Associate::new("CALLED", "CALLING");
        accept.user_information.user_identity_response = Some(vec![7, 8, 9]);
        let wire = super::encode(&Pdu::AssociateAc(accept)).unwrap();
        let Pdu::AssociateAc(back) = decode_bytes(wire.into()).unwrap() else {
            panic!("expected an AC")
        };
        assert_eq!(
            back.user_information.user_identity_response,
            Some(vec![7, 8, 9])
        );
    }

    #[test]
    fn user_identity_secondary_is_rejected_for_non_passcode_types() {
        let item = user_item(item::USER_IDENTITY_RQ, &[1, 0, 0, 1, b'a', 0, 1, b'b']);
        let error = decode_user_information(&item, true)
            .expect_err("type 1 must not carry a secondary passcode field");
        assert!(error.to_string().contains("passcode"), "{error}");

        let mut association = Associate::new("CALLED", "CALLING");
        association.user_information.user_identity = Some(UserIdentity {
            identity_type: 3,
            primary: b"kerberos".to_vec(),
            secondary: b"unexpected".to_vec(),
            positive_response_requested: false,
        });
        assert!(
            super::encode(&Pdu::AssociateRq(association)).is_err(),
            "the encoder must reject a secondary field for type 3"
        );
    }

    #[test]
    fn association_embedded_lengths_reject_overflow_instead_of_wrapping() {
        let huge = "x".repeat(usize::from(u16::MAX) + 1);

        let mut role = Associate::new("CALLED", "CALLING");
        role.user_information.role_selections.push(RoleSelection {
            sop_class: huge.clone(),
            scu_role: true,
            scp_role: false,
        });
        assert!(super::encode(&Pdu::AssociateRq(role)).is_err());

        let mut extended = Associate::new("CALLED", "CALLING");
        extended
            .user_information
            .extended_negotiations
            .push(ExtendedNegotiation {
                sop_class: huge.clone(),
                requested: Vec::new(),
                accepted: Vec::new(),
            });
        assert!(super::encode(&Pdu::AssociateRq(extended)).is_err());

        let mut identity = Associate::new("CALLED", "CALLING");
        identity.user_information.user_identity = Some(UserIdentity {
            identity_type: 1,
            primary: huge.into_bytes(),
            secondary: Vec::new(),
            positive_response_requested: false,
        });
        assert!(super::encode(&Pdu::AssociateRq(identity)).is_err());
    }

    #[test]
    fn every_pdu_reports_its_wire_type() {
        assert_eq!(Pdu::PData(PData::default()).pdu_type(), PduType::PDataTf);
        assert_eq!(Pdu::ReleaseRq.pdu_type(), PduType::ReleaseRq);
        assert_eq!(Pdu::ReleaseRp.pdu_type(), PduType::ReleaseRp);
        assert_eq!(
            Pdu::Abort(Abort {
                source: AbortSource::User,
                reason: 0
            })
            .pdu_type(),
            PduType::Abort
        );
        assert_eq!(
            encode(&Pdu::ReleaseRq).len(),
            10,
            "A-RELEASE-RQ is a fixed 10-byte frame"
        );
    }

    /// The encoder, for the tests that expect a well-formed PDU.
    fn encode(pdu: &Pdu) -> Vec<u8> {
        super::encode(pdu).expect("encode")
    }

    fn round_trip(pdu: Pdu) -> Pdu {
        let bytes = encode(&pdu);
        assert_eq!(
            bytes.len(),
            6 + u32::from_be_bytes([bytes[2], bytes[3], bytes[4], bytes[5]]) as usize
        );
        decode(&bytes).expect("decode")
    }

    #[test]
    fn encode_into_appends_the_same_bytes_as_encode() {
        let pdu = Pdu::PData(PData {
            pdvs: vec![Pdv {
                context_id: 3,
                is_command: true,
                is_last: true,
                data: vec![1, 2, 3].into(),
            }],
        });
        let frame = encode(&pdu);
        let mut buffer = vec![0xAA];
        super::encode_into(&pdu, &mut buffer).expect("encode");
        assert_eq!(
            &buffer[1..],
            &frame[..],
            "encode_into matches encode byte for byte"
        );
        super::encode_into(&pdu, &mut buffer).expect("encode");
        assert_eq!(
            &buffer[1 + frame.len()..],
            &frame[..],
            "a second frame appends cleanly"
        );
    }

    /// Storage SOP class used by the byte-layout fixtures below.
    const STORAGE_CLASS: &str = "1.2.840.10008.5.1.4.1.1.7";

    /// `type(1) reserved(1) length(2) value`, without UL padding.
    ///
    /// Hand-built on purpose: the wire-layout tests must not reuse the encoder
    /// under test, or a shared wrong assumption would stay invisible.
    fn item(item_type: u8, value: &[u8]) -> Vec<u8> {
        let mut out = vec![item_type, 0];
        out.extend_from_slice(&(value.len() as u16).to_be_bytes());
        out.extend_from_slice(value);
        out
    }

    fn ae(title: &str) -> Vec<u8> {
        let mut out = vec![b' '; 16];
        out[..title.len()].copy_from_slice(title.as_bytes());
        out
    }

    /// A complete A-ASSOCIATE frame from PS3.8 field layouts only.
    fn associate_frame(pdu_type: u8, items: &[Vec<u8>]) -> Vec<u8> {
        let mut body = vec![0x00, 0x01, 0x00, 0x00]; // protocol version, reserved
        body.extend_from_slice(&ae("CALLED"));
        body.extend_from_slice(&ae("CALLING"));
        body.extend_from_slice(&[0u8; 32]);
        for item in items {
            body.extend_from_slice(item);
        }
        let mut frame = vec![pdu_type, 0];
        frame.extend_from_slice(&(body.len() as u32).to_be_bytes());
        frame.extend_from_slice(&body);
        frame
    }

    /// The value of the first item of `item_type` in `buf`.
    fn item_value(buf: &[u8], item_type: u8) -> Option<Vec<u8>> {
        let mut offset = 0usize;
        while offset + 4 <= buf.len() {
            let len = u16::from_be_bytes([buf[offset + 2], buf[offset + 3]]) as usize;
            let start = offset + 4;
            let end = start + len;
            if end > buf.len() {
                return None;
            }
            if buf[offset] == item_type {
                return Some(buf[start..end].to_vec());
            }
            offset = end;
        }
        None
    }

    /// The user-information item value of an encoded A-ASSOCIATE.
    fn user_items(bytes: &[u8]) -> Vec<u8> {
        item_value(&bytes[6 + 68..], item::USER_INFORMATION).expect("user information item")
    }

    #[test]
    fn release_pdus_round_trip() {
        assert_eq!(round_trip(Pdu::ReleaseRq), Pdu::ReleaseRq);
        assert_eq!(round_trip(Pdu::ReleaseRp), Pdu::ReleaseRp);
        let bytes = encode(&Pdu::ReleaseRq);
        assert_eq!(bytes, vec![0x05, 0x00, 0x00, 0x00, 0x00, 0x04, 0, 0, 0, 0]);
    }

    #[test]
    fn abort_round_trips() {
        let abort = Abort {
            source: AbortSource::Provider,
            reason: 2,
        };
        assert_eq!(round_trip(Pdu::Abort(abort.clone())), Pdu::Abort(abort));
        let bytes = encode(&Pdu::Abort(Abort {
            source: AbortSource::User,
            reason: 0,
        }));
        assert_eq!(bytes, vec![0x07, 0x00, 0x00, 0x00, 0x00, 0x04, 0, 0, 0, 0]);
    }

    #[test]
    fn reject_round_trips() {
        let rj = AssociateRj {
            result: RejectResult::Permanent,
            source: RejectSource::ProviderAcse,
            reason: 7,
        };
        assert_eq!(
            round_trip(Pdu::AssociateRj(rj.clone())),
            Pdu::AssociateRj(rj)
        );
    }

    #[test]
    fn presentation_context_items_must_match_the_pdu_kind() {
        let mut assoc = Associate::new("STORE-SCP", "MY-SCU");
        assoc.presentation_contexts.push(PresentationContext::new(
            1,
            "1.2.840.10008.1.1",
            vec!["1.2.840.10008.1.2".to_string()],
        ));
        // A body encoded as AC carries a presentation-context-AC item; decoding
        // it as an RQ must be rejected (PS3.8 §9.3.3).
        let ac_body = encode_associate(&assoc, false).unwrap();
        assert!(decode_associate(&ac_body, true).is_err());
        // A body encoded as RQ carries a presentation-context-RQ item; decoding
        // it as an AC must be rejected.
        let rq_body = encode_associate(&assoc, true).unwrap();
        assert!(decode_associate(&rq_body, false).is_err());
    }

    #[test]
    fn associate_rq_round_trips() {
        let mut assoc = Associate::new("STORE-SCP", "MY-SCU");
        assoc.presentation_contexts.push(PresentationContext::new(
            1,
            "1.2.840.10008.1.1",
            vec![
                "1.2.840.10008.1.2".to_string(),
                "1.2.840.10008.1.2.1".to_string(),
            ],
        ));
        assoc.user_information.implementation_class_uid = Some("1.2.3.4".into());
        assoc.user_information.implementation_version_name = Some("RADICOM_0_1".into());
        assoc.user_information.max_pdu_length = 32768;

        match round_trip(Pdu::AssociateRq(assoc.clone())) {
            Pdu::AssociateRq(back) => {
                assert_eq!(back.called_ae, "STORE-SCP");
                assert_eq!(back.calling_ae, "MY-SCU");
                assert_eq!(back.protocol_version, 1);
                assert_eq!(back.application_context, APPLICATION_CONTEXT);
                assert_eq!(back.presentation_contexts, assoc.presentation_contexts);
                assert_eq!(back.user_information.max_pdu_length, 32768);
                assert_eq!(
                    back.user_information.implementation_class_uid.as_deref(),
                    Some("1.2.3.4")
                );
            }
            other => panic!("expected AssociateRq, got {other:?}"),
        }
    }

    #[test]
    fn associate_ac_carries_results_and_one_syntax() {
        let mut assoc = Associate::new("STORE-SCP", "MY-SCU");
        let mut accepted = PresentationContext::new(
            1,
            "1.2.840.10008.1.1",
            vec!["1.2.840.10008.1.2".to_string()],
        );
        accepted.result = 0;
        let mut rejected = PresentationContext::new(
            3,
            "1.2.840.10008.5.1.4.1.1.7",
            vec!["1.2.840.10008.1.2".to_string()],
        );
        rejected.result = 3; // abstract syntax not supported
        assoc.presentation_contexts = vec![accepted, rejected];

        match round_trip(Pdu::AssociateAc(assoc)) {
            Pdu::AssociateAc(back) => {
                assert!(back.presentation_contexts[0].is_accepted());
                assert_eq!(
                    back.presentation_contexts[0].transfer_syntaxes.len(),
                    1,
                    "exactly one syntax on accept"
                );
                assert_eq!(back.presentation_contexts[1].result, 3);
                assert!(!back.presentation_contexts[1].is_accepted());
            }
            other => panic!("expected AssociateAc, got {other:?}"),
        }
    }

    #[test]
    fn ae_titles_are_padded_and_trimmed() {
        assert_eq!(decode_ae(b" SCP\0 \0"), "SCP");
        let assoc = Associate::new(" SHORT ", "A-VERY-LONG-AE");
        let bytes = encode(&Pdu::AssociateRq(assoc));
        // called AE occupies bytes 6+4.. 6+20 and must be space padded
        assert_eq!(&bytes[10..26], b"SHORT           ");
        assert_eq!(&bytes[26..42], b"A-VERY-LONG-AE  ");
        match decode(&bytes).unwrap() {
            Pdu::AssociateRq(back) => {
                assert_eq!(back.called_ae, "SHORT", "trailing spaces trimmed");
                assert_eq!(back.calling_ae, "A-VERY-LONG-AE");
            }
            other => panic!("expected AssociateRq, got {other:?}"),
        }
    }

    #[test]
    fn ae_titles_over_16_bytes_or_non_ascii_are_rejected_on_encode() {
        // PS3.8 §9.3.2: an AE title is 1..=16 printable ASCII bytes. Encoding
        // must not silently truncate an over-long title.
        let long = "A-VERY-LONG-AE-TITLE";
        assert_eq!(Associate::new("SHORT", long).calling_ae, long);
        match super::encode(&Pdu::AssociateRq(Associate::new("SHORT", long))) {
            Err(NetworkError::Protocol(message)) => {
                assert!(message.contains("16"), "got {message}")
            }
            other => panic!("expected protocol error, got {other:?}"),
        }
        let wide = "日本語日本語日本語"; // 9 chars, 27 bytes
        let assoc = Associate::new(wide, "SCU");
        assert_eq!(assoc.called_ae, wide, "no silent mangle/truncation");
        match super::encode(&Pdu::AssociateRq(assoc)) {
            Err(NetworkError::Protocol(message)) => {
                assert!(message.contains("printable ASCII"), "got {message}")
            }
            other => panic!("expected protocol error, got {other:?}"),
        }
    }

    #[test]
    fn associate_ac_reserved_ae_fields_tolerate_a_malformed_request_title() {
        let malformed = "MODALITY\u{FFFD}";
        let assoc = Associate::new("SCP", malformed);
        let bytes = super::encode(&Pdu::AssociateAc(assoc)).unwrap();
        assert_eq!(&bytes[10..26], b"SCP             ");
        assert_eq!(
            &bytes[26..42],
            b"                ",
            "a reserved AC AE field that cannot be echoed is encoded as spaces"
        );
        match decode(&bytes).unwrap() {
            Pdu::AssociateAc(back) => {
                assert_eq!(back.called_ae, "SCP");
                assert_eq!(back.calling_ae, "");
            }
            other => panic!("expected AssociateAc, got {other:?}"),
        }

        // A valid title is still echoed, as common peers expect.
        let bytes = super::encode(&Pdu::AssociateAc(Associate::new("SCP", "SCU"))).unwrap();
        assert_eq!(&bytes[10..26], b"SCP             ");
        assert_eq!(&bytes[26..42], b"SCU             ");
    }

    #[test]
    fn an_oversized_associate_item_is_a_protocol_error() {
        // An item value that does not fit the 16-bit Item-length must be
        // refused, not written with a wrapped length (PS3.8 §9.3.2).
        let mut assoc = Associate::new("SCP", "SCU");
        let uid = "1.2.840.10008.5.1.4.1.1.7.1.1.1.1.1.1.1.1.1.1.1.1";
        for _ in 0..2000 {
            assoc.user_information.role_selections.push(RoleSelection {
                sop_class: uid.to_string(),
                scu_role: true,
                scp_role: false,
            });
        }
        match super::encode(&Pdu::AssociateRq(assoc)) {
            Err(NetworkError::Protocol(message)) => {
                assert!(message.contains("16-bit item length"), "got {message}")
            }
            other => panic!(
                "expected a Protocol error, got {:?}",
                other.map(|b| b.len())
            ),
        }
    }

    #[test]
    fn association_uid_items_are_not_padded() {
        let mut assoc = Associate::new("NETGATE", "NETPUSH");
        assoc.presentation_contexts.push(PresentationContext::new(
            1,
            "1.2.840.10008.1.1",
            vec!["1.2.840.10008.1.2.1".into()],
        ));
        let bytes = encode(&Pdu::AssociateRq(assoc));
        assert_eq!(
            item_value(&bytes[74..], item::APPLICATION_CONTEXT).unwrap(),
            b"1.2.840.10008.3.1.1.1"
        );
        assert_eq!(
            item_value(&bytes[74..], item::PRESENTATION_CONTEXT_RQ).unwrap(),
            b"\x01\x00\x00\x00\x30\x00\x00\x111.2.840.10008.1.1\x40\x00\x00\x131.2.840.10008.1.2.1"
        );
        let Pdu::AssociateRq(back) = decode(&bytes).unwrap() else {
            panic!("expected RQ")
        };
        assert_eq!(
            back.presentation_contexts[0].abstract_syntax,
            "1.2.840.10008.1.1"
        );
    }

    #[test]
    fn associate_ac_omits_abstract_syntax_and_carries_one_syntax() {
        let mut ac = Associate::new("SCU", "SCP");
        let mut pc = PresentationContext::new(
            1,
            "1.2.840.10008.5.1.4.1.1.7",
            vec!["1.2.840.10008.1.2".into(), "1.2.840.10008.1.2.1".into()],
        );
        pc.result = 0;
        ac.presentation_contexts.push(pc);
        let bytes = encode(&Pdu::AssociateAc(ac));
        //: an AC context answers with the result and exactly one accepted
        // transfer syntax; it never repeats the abstract syntax.
        match decode(&bytes).unwrap() {
            Pdu::AssociateAc(back) => {
                let p = &back.presentation_contexts[0];
                assert_eq!(p.id, 1);
                assert_eq!(p.result, 0);
                assert!(p.abstract_syntax.is_empty(), "AC omits the abstract syntax");
                assert_eq!(p.transfer_syntaxes, vec!["1.2.840.10008.1.2".to_string()]);
            }
            other => panic!("expected AssociateAc, got {other:?}"),
        }
    }

    #[test]
    fn associate_rj_body_is_reserved_result_source_reason() {
        let rj = AssociateRj {
            result: crate::error::RejectResult::Permanent,
            source: crate::error::RejectSource::User,
            reason: 3,
        };
        let bytes = encode(&Pdu::AssociateRj(rj.clone()));
        // header(6) + reserved(00) result(01) source(01) reason(03)
        assert_eq!(&bytes[6..10], &[0x00, 0x01, 0x01, 0x03]);
        assert!(matches!(decode(&bytes).unwrap(), Pdu::AssociateRj(back) if back == rj));
    }

    #[test]
    fn user_information_sub_items_round_trip() {
        let mut assoc = Associate::new("SCP", "SCU");
        assoc.user_information.async_operations = Some(AsyncOperations {
            invoked: 4,
            performed: 2,
        });
        assoc.user_information.role_selections.push(RoleSelection {
            sop_class: "1.2.840.10008.5.1.4.1.1.7".into(),
            scu_role: true,
            scp_role: false,
        });
        assoc
            .user_information
            .extended_negotiations
            .push(ExtendedNegotiation {
                sop_class: "1.2.840.10008.5.1.4.1.2.1.1".into(),
                requested: vec![1, 0, 1],
                accepted: Vec::new(),
            });
        assoc.user_information.common_extended = vec![CommonExtended {
            sop_class_uid: "1.2.3".into(),
            service_class_uid: "1.2.840.10008.4.2".into(),
            related_general_sop_classes: vec!["1.2.840.10008.5.1.4.1.1.7".into()],
        }];
        assoc.user_information.user_identity = Some(UserIdentity {
            identity_type: 2,
            primary: b"alice".to_vec(),
            secondary: b"secret".to_vec(),
            positive_response_requested: true,
        });

        match round_trip(Pdu::AssociateRq(assoc)) {
            Pdu::AssociateRq(back) => {
                let ui = back.user_information;
                assert_eq!(
                    ui.async_operations,
                    Some(AsyncOperations {
                        invoked: 4,
                        performed: 2
                    })
                );
                assert!(ui.role_selections[0].scu_role);
                assert!(!ui.role_selections[0].scp_role);
                assert_eq!(ui.extended_negotiations[0].requested, vec![1, 0, 1]);
                assert_eq!(ui.common_extended[0].service_class_uid, "1.2.840.10008.4.2");
                let identity = ui.user_identity.unwrap();
                assert_eq!(identity.identity_type, 2);
                assert_eq!(identity.primary, b"alice");
                assert_eq!(identity.secondary, b"secret");
                assert!(identity.positive_response_requested);
            }
            other => panic!("expected AssociateRq, got {other:?}"),
        }
    }

    #[test]
    fn extended_negotiation_lands_on_the_side_matching_the_pdu() {
        // item 0x56 carries "requested" in an RQ and "accepted" in an AC; the
        // wire cannot say which, so the PDU type must decide
        let mut assoc = Associate::new("SCP", "SCU");
        assoc
            .user_information
            .extended_negotiations
            .push(ExtendedNegotiation {
                sop_class: "1.2.840.10008.5.1.4.1.1.7".into(),
                requested: vec![1],
                accepted: Vec::new(),
            });
        match round_trip(Pdu::AssociateRq(assoc.clone())) {
            Pdu::AssociateRq(back) => {
                let ext = &back.user_information.extended_negotiations[0];
                assert_eq!(ext.requested, vec![1], "an RQ keeps the request");
                assert!(ext.accepted.is_empty());
            }
            other => panic!("expected AssociateRq, got {other:?}"),
        }

        assoc.user_information.extended_negotiations[0].requested = Vec::new();
        assoc.user_information.extended_negotiations[0].accepted = vec![1, 0, 1];
        match round_trip(Pdu::AssociateAc(assoc)) {
            Pdu::AssociateAc(back) => {
                let ext = &back.user_information.extended_negotiations[0];
                assert_eq!(ext.accepted, vec![1, 0, 1], "an AC keeps the answer");
                assert!(ext.requested.is_empty());
            }
            other => panic!("expected AssociateAc, got {other:?}"),
        }
    }

    #[test]
    fn default_async_operations_are_not_encoded() {
        let mut assoc = Associate::new("SCP", "SCU");
        assoc.user_information.async_operations = Some(AsyncOperations::default());
        let bytes = encode(&Pdu::AssociateRq(assoc));
        // item 0x53 must be absent: scan for the byte pattern after a 0x53
        assert!(
            !bytes
                .windows(1)
                .enumerate()
                .any(|(i, w)| w[0] == 0x53 && bytes.get(i + 1..i + 5) == Some(&[0, 0, 0, 4])),
            "(1,1) is the default and is omitted"
        );
    }

    #[test]
    fn pdata_round_trips_and_pads_values() {
        let pdata = PData {
            pdvs: vec![
                Pdv {
                    context_id: 1,
                    is_command: true,
                    is_last: true,
                    data: vec![1, 2, 3, 4].into(),
                },
                Pdv {
                    context_id: 1,
                    is_command: false,
                    is_last: false,
                    data: vec![9, 8, 7].into(),
                },
            ],
        };
        match round_trip(Pdu::PData(pdata)) {
            Pdu::PData(back) => {
                assert_eq!(back.pdvs.len(), 2);
                assert!(back.pdvs[0].is_command && back.pdvs[0].is_last);
                assert_eq!(&back.pdvs[0].data[..], &[1, 2, 3, 4]);
                assert!(!back.pdvs[1].is_command && !back.pdvs[1].is_last);
                assert_eq!(
                    &back.pdvs[1].data[..],
                    &[9, 8, 7, 0],
                    "pad byte is kept at the PDU layer"
                );
            }
            other => panic!("expected PData, got {other:?}"),
        }
    }

    #[test]
    fn pdata_encoder_rejects_invalid_context_ids_and_oversized_bodies() {
        let invalid = Pdu::PData(PData {
            pdvs: vec![Pdv {
                context_id: 2,
                is_command: true,
                is_last: true,
                data: Bytes::from_static(&[1, 2]),
            }],
        });
        let mut unchanged = vec![0xAA];
        assert!(super::encode_into(&invalid, &mut unchanged).is_err());
        assert_eq!(unchanged, [0xAA], "failed encoding must not append bytes");

        let oversized = Pdu::PData(PData {
            pdvs: vec![Pdv {
                context_id: 1,
                is_command: false,
                is_last: true,
                data: vec![0u8; MAX_PDU_SIZE as usize].into(),
            }],
        });
        let error = super::encode(&oversized).expect_err("P-DATA body is over the receive cap");
        assert!(error.to_string().contains("262144"), "{error}");
    }

    #[test]
    fn pdata_decode_ignores_the_reserved_control_bits() {
        // PS3.8 §E.2: bits 2-7 of the message control header are reserved and
        // "never checked by the receiver"; a conformant peer may leave them set.
        let body = Bytes::from_static(&[
            0x00, 0x00, 0x00, 0x04, // PDV length 4 = id(1) + header(1) + 2 bytes
            0x03, // context id 3 (odd, valid)
            0xFF, // bits 0/1 set, bits 2-7 set: must be ignored
            0xAA, 0xBB,
        ]);
        let pdata = decode_pdata_bytes(body).expect("reserved bits are not an error");
        assert_eq!(pdata.pdvs.len(), 1);
        assert!(pdata.pdvs[0].is_command, "bit 0 still selects the stream");
        assert!(pdata.pdvs[0].is_last, "bit 1 still marks the message end");
        assert_eq!(&pdata.pdvs[0].data[..], &[0xAA, 0xBB]);
    }

    #[test]
    fn decode_bytes_matches_decode_and_preserves_pdvs() {
        // the zero-copy owned-frame path must decode exactly like the
        // borrowed one (same PDVs, same bytes).
        let pdata = PData {
            pdvs: vec![
                Pdv {
                    context_id: 1,
                    is_command: true,
                    is_last: true,
                    data: vec![1, 2, 3, 4].into(),
                },
                Pdv {
                    context_id: 3,
                    is_command: false,
                    is_last: false,
                    data: vec![9, 8, 7].into(),
                },
            ],
        };
        let frame = encode(&Pdu::PData(pdata.clone()));
        let owned = super::decode_bytes(bytes::Bytes::from(frame.clone())).expect("decode_bytes");
        let borrowed = super::decode(&frame).expect("decode");
        assert_eq!(owned, borrowed, "both decode paths yield the same PDU");
        let Pdu::PData(back) = owned else {
            panic!("expected PData")
        };
        assert_eq!(&back.pdvs[0].data[..], &[1, 2, 3, 4]);
        assert_eq!(
            &back.pdvs[1].data[..],
            &[9, 8, 7, 0],
            "pad byte kept, as on the wire"
        );
    }

    #[test]
    fn pdata_odd_value_is_even_on_the_wire() {
        let pdata = PData {
            pdvs: vec![Pdv {
                context_id: 1,
                is_command: true,
                is_last: true,
                data: vec![0xAA].into(),
            }],
        };
        let bytes = encode(&Pdu::PData(pdata));
        // pdv-length(4) + id(1) + header(1) + value(2)
        assert_eq!(
            u32::from_be_bytes([bytes[6], bytes[7], bytes[8], bytes[9]]),
            4
        );
        assert_eq!(bytes[12], 0xAA);
        assert_eq!(bytes[13], 0x00, "pad byte appended");
    }

    #[test]
    fn unknown_items_are_skipped_by_length() {
        // hand-build an A-ASSOCIATE-RQ with an unknown top-level item 0x99
        let mut assoc = Associate::new("SCP", "SCU");
        assoc.presentation_contexts.push(PresentationContext::new(
            1,
            "1.2.840.10008.1.1",
            vec!["1.2.840.10008.1.2".into()],
        ));
        let mut bytes = encode(&Pdu::AssociateRq(assoc));
        // locate the user-information item (type 0x50) by walking top-level
        // items — each header is type(1) reserved(1) length(2) — from the end of
        // the 6-byte PDU header + 68-byte fixed part.
        let mut insert_at = None;
        let mut offset = 6 + 68;
        while offset + 4 <= bytes.len() {
            let t = bytes[offset];
            let len = u16::from_be_bytes([bytes[offset + 2], bytes[offset + 3]]) as usize;
            if t == 0x50 {
                insert_at = Some(offset);
                break;
            }
            offset += 4 + len;
        }
        let insert_at = insert_at.expect("user information item present");
        // unknown item: type 0x99, reserved 0, 16-bit length of an even value
        let mut unknown = vec![0x99, 0x00];
        unknown.extend_from_slice(&6u16.to_be_bytes());
        unknown.extend_from_slice(b"junk!!");
        bytes.splice(insert_at..insert_at, unknown);
        // fix the PDU length
        let new_len = (bytes.len() - 6) as u32;
        bytes[2..6].copy_from_slice(&new_len.to_be_bytes());

        match decode(&bytes).expect("unknown item skipped") {
            Pdu::AssociateRq(back) => {
                assert_eq!(
                    back.presentation_contexts.len(),
                    1,
                    "known items still decoded"
                );
                assert_eq!(back.user_information.max_pdu_length, 16384);
            }
            other => panic!("expected AssociateRq, got {other:?}"),
        }
    }

    #[test]
    fn malformed_input_never_panics() {
        // every truncation of a valid association must fail or succeed cleanly
        let mut assoc = Associate::new("SCP", "SCU");
        assoc.presentation_contexts.push(PresentationContext::new(
            1,
            "1.2.840.10008.1.1",
            vec!["1.2.840.10008.1.2".into()],
        ));
        let bytes = encode(&Pdu::AssociateRq(assoc));
        for cut in 0..bytes.len() {
            let _ = decode(&bytes[..cut]);
        }
        // unknown PDU type
        assert!(matches!(
            decode(&[0x99, 0, 0, 0, 0, 0]),
            Err(NetworkError::Protocol(_))
        ));
        // header shorter than 6 bytes
        assert!(matches!(
            decode(&[0x01, 0x00]),
            Err(NetworkError::Protocol(_))
        ));
        // declared length beyond the buffer
        assert!(matches!(
            decode(&[0x05, 0, 0, 0, 0, 8, 0, 0]),
            Err(NetworkError::Protocol(_))
        ));
        // length above the 262144 limit
        assert!(matches!(
            decode(&[0x05, 0, 0x00, 0x04, 0x00, 0x01]),
            Err(NetworkError::Protocol(_))
        ));
    }

    #[test]
    fn random_bytes_do_not_panic() {
        // a small deterministic sweep over the first byte, which selects the
        // decoder, plus adversarial lengths
        for first in 0u8..=255 {
            for len in [0u8, 1, 2, 4, 8, 255] {
                let mut bytes = vec![first, 0, 0, 0, 0, len];
                bytes.extend(std::iter::repeat_n(0xAB, len as usize));
                let _ = decode(&bytes);
            }
        }
    }

    #[test]
    fn user_identity_validation_rules() {
        let mut identity = UserIdentity {
            identity_type: 1,
            primary: b"alice".to_vec(),
            secondary: b"secret".to_vec(),
            positive_response_requested: false,
        };
        assert!(
            identity.validate().is_err(),
            "type 1 must not carry a passcode"
        );
        identity.secondary.clear();
        assert!(identity.validate().is_ok());

        identity.identity_type = 6;
        assert!(identity.validate().is_err(), "type must be 1..=5");
    }

    #[test]
    fn an_out_of_range_user_identity_type_is_rejected_on_receive() {
        // PS3.8 §D.3.3.7: the identity type is 1..=5. A received out-of-range
        // type is a trust-boundary violation, not something to pass through.
        let mut identity = vec![6u8, 0];
        identity.extend_from_slice(&0u16.to_be_bytes()); // primary length
        identity.extend_from_slice(&0u16.to_be_bytes()); // secondary length
        let frame = associate_frame(
            0x01,
            &[
                item(item::APPLICATION_CONTEXT, APPLICATION_CONTEXT.as_bytes()),
                item(
                    item::USER_INFORMATION,
                    &[
                        item(item::MAX_PDU_LENGTH, &16384u32.to_be_bytes()),
                        item(item::USER_IDENTITY_RQ, &identity),
                    ]
                    .concat(),
                ),
            ],
        );
        match decode(&frame) {
            Err(NetworkError::Protocol(message)) => {
                assert!(message.contains("user identity type"), "got {message}")
            }
            other => panic!("expected a Protocol error, got {other:?}"),
        }
    }

    #[test]
    fn asynchronous_operation_answers_never_increase_finite_offers() {
        let offer = AsyncOperations {
            invoked: 2,
            performed: 1,
        };
        assert!(offer
            .validate_answer(AsyncOperations {
                invoked: 3,
                performed: 1
            })
            .is_err());
        assert!(offer
            .validate_answer(AsyncOperations {
                invoked: 0,
                performed: 1
            })
            .is_err());
        assert!(offer
            .validate_answer(AsyncOperations {
                invoked: 1,
                performed: 2
            })
            .is_err());
        assert!(offer.validate_answer(AsyncOperations::default()).is_ok());
        let unlimited = AsyncOperations {
            invoked: 0,
            performed: 0,
        };
        assert_eq!(unlimited.negotiate_as_acceptor(offer), offer);
        assert_eq!(
            offer.negotiate_as_acceptor(unlimited),
            AsyncOperations {
                invoked: 1,
                performed: 2
            }
        );
        assert_eq!(unlimited.negotiate_as_acceptor(unlimited), unlimited);
    }

    #[test]
    fn max_pdu_length_is_big_endian() {
        let mut assoc = Associate::new("SCP", "SCU");
        assoc.user_information.max_pdu_length = 0x1234;
        let bytes = encode(&Pdu::AssociateRq(assoc));
        let value = item_value(&user_items(&bytes), item::MAX_PDU_LENGTH).expect("max PDU item");
        assert_eq!(value, vec![0x00, 0x00, 0x12, 0x34]);
    }

    #[test]
    fn advertised_max_pdu_is_clamped_to_what_we_can_receive() {
        // A peer may send a P-DATA-TF up to the value we advertise, so a
        // larger configured value must never reach the wire: it would be
        // self-reported capacity this side then rejects on read.
        for configured in [MAX_PDU_SIZE + 1, u32::MAX, 0] {
            let mut assoc = Associate::new("SCP", "SCU");
            assoc.user_information.max_pdu_length = configured;
            let bytes = encode(&Pdu::AssociateRq(assoc));
            let value =
                item_value(&user_items(&bytes), item::MAX_PDU_LENGTH).expect("max PDU item");
            let advertised = u32::from_be_bytes([value[0], value[1], value[2], value[3]]);
            assert_eq!(
                advertised, MAX_PDU_SIZE,
                "configured {configured} is clamped"
            );
        }
        // A value at or below the ceiling is advertised verbatim.
        let mut assoc = Associate::new("SCP", "SCU");
        assoc.user_information.max_pdu_length = 131072;
        let bytes = encode(&Pdu::AssociateRq(assoc));
        let value = item_value(&user_items(&bytes), item::MAX_PDU_LENGTH).expect("max PDU item");
        assert_eq!(
            u32::from_be_bytes([value[0], value[1], value[2], value[3]]),
            131072
        );
    }

    #[test]
    fn associate_ac_result_lives_at_offset_two() {
        // PS3.8 §9.3.3.2: ID(1) Reserved(1) Result/Reason(1) Reserved(1).
        // Context 1 is accepted, context 3 is rejected with reason 3.
        let pc = |id: u8, result: u8| {
            let mut value = vec![id, 0x00, result, 0x00];
            value.extend_from_slice(&item(item::TRANSFER_SYNTAX, b"1.2.840.10008.1.2.1"));
            item(item::PRESENTATION_CONTEXT_AC, &value)
        };
        let frame = associate_frame(
            0x02,
            &[
                item(item::APPLICATION_CONTEXT, APPLICATION_CONTEXT.as_bytes()),
                pc(1, 0),
                pc(3, 3),
                item(
                    item::USER_INFORMATION,
                    &item(item::MAX_PDU_LENGTH, &131072u32.to_be_bytes()),
                ),
            ],
        );
        assert_eq!(
            frame.len(),
            173,
            "the standard A-ASSOCIATE-AC fixture uses unpadded UIDs"
        );

        match decode(&frame).expect("decode") {
            Pdu::AssociateAc(ac) => {
                assert_eq!(ac.presentation_contexts.len(), 2);
                assert_eq!(ac.presentation_contexts[0].result, 0);
                assert!(ac.presentation_contexts[0].is_accepted());
                assert_eq!(ac.presentation_contexts[1].id, 3);
                assert_eq!(
                    ac.presentation_contexts[1].result, 3,
                    "the result is at offset 2"
                );
                assert!(!ac.presentation_contexts[1].is_accepted());
                assert_eq!(
                    ac.user_information.max_pdu_length, 131072,
                    "the peer's value decodes as-is"
                );
            }
            other => panic!("expected AssociateAc, got {other:?}"),
        }
    }

    #[test]
    fn an_rq_presentation_context_reserved_byte_is_not_a_result() {
        // PS3.8 Table 9-13: an RQ presentation-context item has three reserved
        // bytes where an AC has its Result/Reason; a nonzero reserved byte must
        // not be decoded (or later tested) as a result.
        let mut value = vec![0x01, 0x00, 0x7F, 0x00]; // id, reserved, reserved!=0, reserved
        value.extend_from_slice(&item(item::ABSTRACT_SYNTAX, APPLICATION_CONTEXT.as_bytes()));
        value.extend_from_slice(&item(item::TRANSFER_SYNTAX, b"1.2.840.10008.1.2"));
        let frame = associate_frame(
            0x01,
            &[
                item(item::APPLICATION_CONTEXT, APPLICATION_CONTEXT.as_bytes()),
                item(item::PRESENTATION_CONTEXT_RQ, &value),
                item(
                    item::USER_INFORMATION,
                    &item(item::MAX_PDU_LENGTH, &16384u32.to_be_bytes()),
                ),
            ],
        );
        match decode(&frame).expect("a nonzero reserved byte is not an error") {
            Pdu::AssociateRq(rq) => {
                assert_eq!(rq.presentation_contexts[0].id, 1);
                assert_eq!(
                    rq.presentation_contexts[0].result, 0,
                    "the RQ reserved byte is not a result code"
                );
            }
            other => panic!("expected AssociateRq, got {other:?}"),
        }
    }

    #[test]
    fn presentation_context_encoder_writes_id_reserved_result_reserved() {
        let mut ac = Associate::new("SCP", "SCU");
        let mut rejected =
            PresentationContext::new(3, STORAGE_CLASS, vec!["1.2.840.10008.1.2.1".into()]);
        rejected.result = 3;
        ac.presentation_contexts = vec![rejected];
        let bytes = encode(&Pdu::AssociateAc(ac));
        let body = item_value(&bytes[6 + 68..], item::PRESENTATION_CONTEXT_AC)
            .expect("presentation context");
        assert_eq!(
            &body[..4],
            &[0x03, 0x00, 0x03, 0x00],
            "ID, Reserved, Result, Reserved"
        );

        // the RQ direction is the same layout with a zero result
        let mut rq = Associate::new("SCP", "SCU");
        rq.presentation_contexts = vec![PresentationContext::new(
            1,
            STORAGE_CLASS,
            vec!["1.2.840.10008.1.2.1".into()],
        )];
        let bytes = encode(&Pdu::AssociateRq(rq));
        let body = item_value(&bytes[6 + 68..], item::PRESENTATION_CONTEXT_RQ)
            .expect("presentation context");
        assert_eq!(&body[..4], &[0x01, 0x00, 0x00, 0x00]);
    }

    #[test]
    fn role_selection_is_uid_length_then_uid_then_roles() {
        // PS3.8 §D.3.3.4: uid_len(2) + UID + SCU(1) + SCP(1)
        let mut value = Vec::new();
        value.extend_from_slice(&(STORAGE_CLASS.len() as u16).to_be_bytes());
        value.extend_from_slice(STORAGE_CLASS.as_bytes());
        value.push(1); // SCU role
        value.push(0); // SCP role
        let frame = associate_frame(
            0x01,
            &[
                item(item::APPLICATION_CONTEXT, APPLICATION_CONTEXT.as_bytes()),
                item(
                    item::USER_INFORMATION,
                    &[
                        item(item::MAX_PDU_LENGTH, &16384u32.to_be_bytes()),
                        item(item::ROLE_SELECTION, &value),
                    ]
                    .concat(),
                ),
            ],
        );
        match decode(&frame).expect("decode") {
            Pdu::AssociateRq(rq) => {
                let role = &rq.user_information.role_selections[0];
                assert_eq!(role.sop_class, STORAGE_CLASS, "the UID is not shifted");
                assert!(role.scu_role);
                assert!(!role.scp_role, "the SCP role is the last byte");
            }
            other => panic!("expected AssociateRq, got {other:?}"),
        }

        // encode direction: the same field order
        let mut rq = Associate::new("SCP", "SCU");
        rq.user_information.role_selections.push(RoleSelection {
            sop_class: STORAGE_CLASS.into(),
            scu_role: true,
            scp_role: false,
        });
        let bytes = encode(&Pdu::AssociateRq(rq));
        let value = item_value(&user_items(&bytes), item::ROLE_SELECTION).expect("role selection");
        assert_eq!(
            u16::from_be_bytes([value[0], value[1]]) as usize,
            STORAGE_CLASS.len(),
            "the UID length leads"
        );
        assert_eq!(&value[2..2 + STORAGE_CLASS.len()], STORAGE_CLASS.as_bytes());
        assert_eq!(
            &value[2 + STORAGE_CLASS.len()..4 + STORAGE_CLASS.len()],
            &[1, 0],
            "SCU then SCP"
        );
    }

    #[test]
    fn role_and_extended_uids_trim_trailing_padding() {
        let mut padded_uid = STORAGE_CLASS.as_bytes().to_vec();
        padded_uid.extend_from_slice(b" \0");
        let uid_len = padded_uid.len() as u16;

        let mut role = Vec::new();
        role.extend_from_slice(&uid_len.to_be_bytes());
        role.extend_from_slice(&padded_uid);
        role.extend_from_slice(&[1, 0]);
        let role_item = user_item(item::ROLE_SELECTION, &role);
        let decoded = decode_user_information(&role_item, true).unwrap();
        assert_eq!(decoded.role_selections[0].sop_class, STORAGE_CLASS);

        let mut extended = Vec::new();
        extended.extend_from_slice(&uid_len.to_be_bytes());
        extended.extend_from_slice(&padded_uid);
        extended.extend_from_slice(&[0, 1]);
        let extended_item = user_item(item::SOP_CLASS_EXTENDED_NEGOTIATION, &extended);
        let decoded = decode_user_information(&extended_item, true).unwrap();
        assert_eq!(decoded.extended_negotiations[0].sop_class, STORAGE_CLASS);

        let mut common = Vec::new();
        common.extend_from_slice(&uid_len.to_be_bytes());
        common.extend_from_slice(&padded_uid);
        common.extend_from_slice(&uid_len.to_be_bytes());
        common.extend_from_slice(&padded_uid);
        common.extend_from_slice(&0u16.to_be_bytes());
        let common_item = user_item(item::SOP_CLASS_COMMON_EXTENDED, &common);
        let decoded = decode_user_information(&common_item, true).unwrap();
        assert_eq!(decoded.common_extended[0].sop_class_uid, STORAGE_CLASS);
        assert_eq!(decoded.common_extended[0].service_class_uid, STORAGE_CLASS);
    }

    #[test]
    fn extended_negotiation_is_a_flat_field_array() {
        // PS3.7 §D.3.3.5: uid_len(2) + UID + one byte per field, no lengths
        let mut value = Vec::new();
        value.extend_from_slice(&(STORAGE_CLASS.len() as u16).to_be_bytes());
        value.extend_from_slice(STORAGE_CLASS.as_bytes());
        value.extend_from_slice(&[0, 1, 4]);
        let frame = associate_frame(
            0x01,
            &[
                item(item::APPLICATION_CONTEXT, APPLICATION_CONTEXT.as_bytes()),
                item(
                    item::USER_INFORMATION,
                    &[
                        item(item::MAX_PDU_LENGTH, &16384u32.to_be_bytes()),
                        item(item::SOP_CLASS_EXTENDED_NEGOTIATION, &value),
                    ]
                    .concat(),
                ),
            ],
        );
        match decode(&frame).expect("decode") {
            Pdu::AssociateRq(rq) => {
                let ext = &rq.user_information.extended_negotiations[0];
                assert_eq!(ext.sop_class, STORAGE_CLASS);
                assert_eq!(
                    ext.requested,
                    vec![0, 1, 4],
                    "the flat array is field 1..=3"
                );
            }
            other => panic!("expected AssociateRq, got {other:?}"),
        }

        // encode direction: three fields are three bytes
        let mut rq = Associate::new("SCP", "SCU");
        rq.user_information
            .extended_negotiations
            .push(ExtendedNegotiation {
                sop_class: STORAGE_CLASS.into(),
                requested: vec![1, 0, 1],
                accepted: Vec::new(),
            });
        let bytes = encode(&Pdu::AssociateRq(rq));
        let value = item_value(&user_items(&bytes), item::SOP_CLASS_EXTENDED_NEGOTIATION)
            .expect("extended item");
        assert_eq!(
            value.len(),
            2 + STORAGE_CLASS.len() + 3,
            "no per-field length prefixes"
        );
        assert_eq!(&value[2 + STORAGE_CLASS.len()..], &[1, 0, 1]);
    }

    #[test]
    fn user_identity_is_type_positive_then_length_prefixed_fields() {
        // PS3.8 §D.3.3.7
        let mut value = vec![0x02, 0x01];
        value.extend_from_slice(&5u16.to_be_bytes());
        value.extend_from_slice(b"alice");
        value.extend_from_slice(&6u16.to_be_bytes());
        value.extend_from_slice(b"secret");
        let frame = associate_frame(
            0x01,
            &[
                item(item::APPLICATION_CONTEXT, APPLICATION_CONTEXT.as_bytes()),
                item(
                    item::USER_INFORMATION,
                    &[
                        item(item::MAX_PDU_LENGTH, &16384u32.to_be_bytes()),
                        item(item::USER_IDENTITY_RQ, &value),
                    ]
                    .concat(),
                ),
            ],
        );
        match decode(&frame).expect("decode") {
            Pdu::AssociateRq(rq) => {
                let identity = rq.user_information.user_identity.expect("identity");
                assert_eq!(identity.identity_type, 2);
                assert!(
                    identity.positive_response_requested,
                    "positive follows the type"
                );
                assert_eq!(identity.primary, b"alice");
                assert_eq!(identity.secondary, b"secret");
            }
            other => panic!("expected AssociateRq, got {other:?}"),
        }

        // encode direction: the exact standard bytes
        let mut rq = Associate::new("SCP", "SCU");
        rq.user_information.user_identity = Some(UserIdentity {
            identity_type: 2,
            primary: b"alice".to_vec(),
            secondary: b"secret".to_vec(),
            positive_response_requested: true,
        });
        let bytes = encode(&Pdu::AssociateRq(rq));
        let value = item_value(&user_items(&bytes), item::USER_IDENTITY_RQ).expect("identity item");
        let expected = b"\x02\x01\x00\x05alice\x00\x06secret".to_vec();
        assert_eq!(
            &value[..expected.len()],
            &expected[..],
            "type, positive, then each length+value"
        );
    }

    #[test]
    fn user_identity_server_response_is_length_prefixed_and_validated() {
        // PS3.8 §D.3.3.7: the AC item body is `[server-response-length u16][bytes]`.
        let mut response = Vec::new();
        response.extend_from_slice(&2u16.to_be_bytes());
        response.extend_from_slice(b"OK");
        let frame = associate_frame(
            0x02,
            &[
                item(item::APPLICATION_CONTEXT, APPLICATION_CONTEXT.as_bytes()),
                item(
                    item::USER_INFORMATION,
                    &[
                        item(item::MAX_PDU_LENGTH, &16384u32.to_be_bytes()),
                        item(item::USER_IDENTITY_AC, &response),
                    ]
                    .concat(),
                ),
            ],
        );
        match decode(&frame).expect("decode") {
            Pdu::AssociateAc(ac) => {
                assert_eq!(
                    ac.user_information.user_identity_response.as_deref(),
                    Some(&b"OK"[..])
                )
            }
            other => panic!("expected AssociateAc, got {other:?}"),
        }

        // a declared length past the item is malformed, not silently truncated
        let mut bad = Vec::new();
        bad.extend_from_slice(&9u16.to_be_bytes());
        bad.extend_from_slice(b"OK");
        let bad_frame = associate_frame(
            0x02,
            &[
                item(item::APPLICATION_CONTEXT, APPLICATION_CONTEXT.as_bytes()),
                item(
                    item::USER_INFORMATION,
                    &[
                        item(item::MAX_PDU_LENGTH, &16384u32.to_be_bytes()),
                        item(item::USER_IDENTITY_AC, &bad),
                    ]
                    .concat(),
                ),
            ],
        );
        assert!(
            decode(&bad_frame).is_err(),
            "an overlong server response is rejected"
        );

        // encode direction: the item body carries the u16 length prefix
        let mut ac = Associate::new("SCP", "SCU");
        ac.user_information.user_identity_response = Some(b"OK".to_vec());
        let bytes = encode(&Pdu::AssociateAc(ac));
        let value = item_value(&user_items(&bytes), item::USER_IDENTITY_AC).expect("response item");
        assert_eq!(
            value, b"\x00\x02OK",
            "server-response-length precedes the bytes"
        );
    }

    #[test]
    fn common_extended_rejects_truncated_uid_and_length_fields() {
        let complete = b"\x00\x051.2.3\x00\x051.2.4\x00\x07\x00\x051.2.5";
        for end in 0..complete.len() {
            assert!(
                super::decode_common_extended(&complete[..end]).is_err(),
                "end {end}"
            );
        }
        assert!(super::decode_common_extended(complete).is_ok());
    }

    #[test]
    fn strict_pdu_and_association_validation_rejects_malformed_items() {
        let mut release = encode(&Pdu::ReleaseRq);
        release.push(0);
        assert!(
            decode(&release).is_err(),
            "bytes after a PDU are not ignored"
        );

        for title in ["", "12345678901234567", "bad\n"] {
            assert!(validate_ae_title(title).is_err(), "invalid title {title:?}");
        }
        assert!(validate_ae_title("VALID_AE").is_ok());

        let mut assoc = associate_frame(
            0x01,
            &[item(
                item::APPLICATION_CONTEXT,
                APPLICATION_CONTEXT.as_bytes(),
            )],
        );
        assoc.push(0);
        let length = (assoc.len() - 6) as u32;
        assoc[2..6].copy_from_slice(&length.to_be_bytes());
        assert!(
            decode(&assoc).is_err(),
            "trailing association bytes are rejected"
        );

        let mut pc = vec![1, 0, 0, 0, 0];
        pc.extend_from_slice(&item(item::ABSTRACT_SYNTAX, APPLICATION_CONTEXT.as_bytes()));
        let malformed_pc = associate_frame(
            0x01,
            &[
                item(item::APPLICATION_CONTEXT, APPLICATION_CONTEXT.as_bytes()),
                item(item::PRESENTATION_CONTEXT_RQ, &pc),
            ],
        );
        assert!(
            decode(&malformed_pc).is_err(),
            "trailing PC bytes are rejected"
        );

        let max = item(item::MAX_PDU_LENGTH, &16384u32.to_be_bytes());
        let mut user = max.clone();
        user.push(0);
        assert!(decode_user_information(&user, true).is_err());
        let raw_item = |kind: u8, value: &[u8]| {
            let mut out = vec![kind, 0];
            out.extend_from_slice(&(value.len() as u16).to_be_bytes());
            out.extend_from_slice(value);
            out
        };
        assert!(
            decode_user_information(&raw_item(item::MAX_PDU_LENGTH, &[0, 0, 0]), true).is_err()
        );
        assert!(
            decode_user_information(&raw_item(item::ASYNC_OPERATIONS, &[0, 0, 0]), true).is_err()
        );
        assert!(
            decode_user_information(&raw_item(item::ROLE_SELECTION, &[0, 1, b'x']), true).is_err()
        );

        let role = vec![0, 1, b'x', 1, 0, 9];
        assert!(decode_user_information(&item(item::ROLE_SELECTION, &role), true).is_err());
        assert!(
            decode_user_information(&raw_item(item::USER_IDENTITY_RQ, &[1, 0, 0]), true).is_err()
        );
        let identity = [1, 0, 0, 0, 0, 0, 1];
        assert!(decode_user_information(&item(item::USER_IDENTITY_RQ, &identity), true).is_err());
        let response = [0, 1, b'x', 1];
        assert!(decode_user_information(&item(item::USER_IDENTITY_AC, &response), false).is_err());

        let bad_context = bytes::Bytes::from_static(&[0, 0, 0, 2, 0, 0]);
        assert!(decode_pdata_bytes(bad_context).is_err());
        // bits 2-7 of the control header are reserved and never checked (§E.2)
        let reserved_bits = bytes::Bytes::from_static(&[0, 0, 0, 2, 1, 4]);
        assert!(decode_pdata_bytes(reserved_bits).is_ok());

        let mut ac = Associate::new("SCP", "SCU");
        let mut accepted = PresentationContext::new(1, STORAGE_CLASS, Vec::new());
        accepted.result = 0;
        ac.presentation_contexts.push(accepted);
        assert!(super::encode(&Pdu::AssociateAc(ac)).is_err());
    }
}
