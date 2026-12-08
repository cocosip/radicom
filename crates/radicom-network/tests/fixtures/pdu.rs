//! Deterministic wire fixtures for the PDU golden snapshots
//! (docs/development-guide.md §3.4).
//!
//! Both the drift check (`crates/radicom-network/tests/goldens.rs`) and the
//! generator (`cargo run --package xtask -- regen-goldens`) build the same byte
//! sequences. They live here, once, so a fixture cannot be regenerated from one
//! definition and compared against another — the two used to be copies held
//! together only by a "keep in sync" comment.
//!
//! Both consumers include the file by path (`#[path = "fixtures/pdu.rs"]`), so
//! it is compiled only into the two test and generator binaries and never into
//! the library.

use radicom::model::dataset::Dataset;
use radicom_network::{
    pdu::encode, Associate, CFindRequest, CFindResponse, Command, CommandField, PData, Pdu, Pdv,
    PresentationContext,
};

/// One golden: the file name under `tests-data/goldens/` and its bytes.
pub type Golden = (&'static str, Vec<u8>);

/// Every PDU/command golden, in the order the generator writes them.
pub fn pdu_goldens() -> Vec<Golden> {
    vec![
        ("associate_rq.hex", associate_rq()),
        ("associate_ac.hex", associate_ac()),
        ("associate_rj.hex", associate_rj()),
        ("release_rq.hex", release_rq()),
        ("pdata_cecho.hex", pdata_cecho()),
        ("associate_rq_user_info.hex", associate_rq_user_info()),
        ("cmd_n_get_rq.hex", command_n_get_rq()),
        (
            "cmd_cget_reverse_store_rq.hex",
            command_cget_reverse_store_rq(),
        ),
        ("cmd_cfind_pending_rsp.hex", command_cfind_pending_rsp()),
    ]
}

/// 16 hex bytes per line, uppercase, trailing newline. Whitespace is ignored by
/// the comparison, so only the byte sequence matters.
pub fn hex_lines(bytes: &[u8]) -> String {
    use std::fmt::Write as _;

    let mut s = String::new();
    for chunk in bytes.chunks(16) {
        for (i, b) in chunk.iter().enumerate() {
            if i > 0 {
                s.push(' ');
            }
            let _ = write!(s, "{b:02X}");
        }
        s.push('\n');
    }
    s
}

fn associate_rq() -> Vec<u8> {
    let mut associate = Associate::new("RADICOM_SCP", "RADICOM_SCU");
    associate
        .presentation_contexts
        .push(PresentationContext::new(
            1,
            "1.2.840.10008.1.1",
            vec!["1.2.840.10008.1.2.1".to_string()],
        ));
    encode(&Pdu::AssociateRq(associate)).expect("encode")
}

/// An association request carrying user information: pins that an RQ carries
/// Implementation Class UID (0x52) and Version Name (0x55), not an empty user
/// item. The name is a fixed fixture value, not the crate version, so this
/// golden pins the wire format instead of changing on every release bump.
pub fn associate_rq_user_info() -> Vec<u8> {
    let mut associate = Associate::new("RADICOM_SCP", "RADICOM_SCU");
    associate
        .presentation_contexts
        .push(PresentationContext::new(
            1,
            "1.2.840.10008.1.1",
            vec!["1.2.840.10008.1.2.1".to_string()],
        ));
    associate.user_information = radicom_network::association::build_user_information(
        16384,
        "1.2.826.0.1.3680043.10.1330.2",
        "RADICOM_0_1",
        Vec::new(),
    );
    encode(&Pdu::AssociateRq(associate)).expect("encode")
}

fn pdata_cecho() -> Vec<u8> {
    let mut command = Command::request(CommandField::CEchoRq, 1);
    command.affected_sop_class_uid = Some("1.2.840.10008.1.1".to_string());
    let command_bytes = radicom_network::message::encode_command_set(&command).expect("encode");
    let pdv = Pdv {
        context_id: 1,
        is_command: true,
        is_last: true,
        data: command_bytes.into(),
    };
    encode(&Pdu::PData(PData { pdvs: vec![pdv] })).expect("encode")
}

/// A command set for an N-service request (N-GET uses Requested UIDs).
fn command_n_get_rq() -> Vec<u8> {
    let mut request = radicom_network::nservice::NServiceRequest::new(CommandField::NGetRq, 7);
    request.sop_class_uid = Some("1.2.840.10008.1.20.1".to_string());
    request.sop_instance_uid = Some("1.2.3.4.5".to_string());
    radicom_network::server::command_bytes(&request.to_command()).expect("encode")
}

/// The command set the SCP sends as a reverse C-STORE sub-operation during a
/// C-GET (§11.4): a C-STORE-RQ naming the instance as Affected.
fn command_cget_reverse_store_rq() -> Vec<u8> {
    let mut command = Command::request(CommandField::CStoreRq, 1);
    command.affected_sop_class_uid = Some("1.2.840.10008.1.2.4.50".to_string());
    command.affected_sop_instance_uid = Some("1.2.3.4.5.6".to_string());
    command.no_dataset = false;
    radicom_network::server::command_bytes(&command).expect("encode")
}

/// A Pending C-FIND response command set (status 0xFF00) carrying no dataset in
/// the command itself; the match Identifier follows in the data PDV.
fn command_cfind_pending_rsp() -> Vec<u8> {
    let request = CFindRequest::study_query(1);
    let response = CFindResponse::pending(&request, Dataset::new());
    radicom_network::server::command_bytes(&response.to_command()).expect("encode")
}

/// The association accept an SCP builds for an accepted context (§9.3.3): the AE
/// titles repeat the request, the abstract syntax is omitted, one transfer
/// syntax and the user information are present.
fn associate_ac() -> Vec<u8> {
    let mut accept = Associate::new("RADICOM_SCP", "RADICOM_SCU");
    accept.presentation_contexts.push(PresentationContext {
        id: 1,
        abstract_syntax: String::new(),
        transfer_syntaxes: vec!["1.2.840.10008.1.2.1".to_string()],
        result: 0,
    });
    accept.user_information = radicom_network::association::build_user_information(
        16384,
        "1.2.826.0.1.3680043.10.1330.2",
        "RADICOM_0_1",
        Vec::new(),
    );
    encode(&Pdu::AssociateAc(accept)).expect("encode")
}

/// A permanent service-user rejection with reason 1 (no reason given).
fn associate_rj() -> Vec<u8> {
    encode(&Pdu::AssociateRj(radicom_network::AssociateRj {
        result: radicom_network::RejectResult::Permanent,
        source: radicom_network::RejectSource::User,
        reason: 1,
    }))
    .expect("encode")
}

fn release_rq() -> Vec<u8> {
    encode(&Pdu::ReleaseRq).expect("encode")
}
