//! PDU byte-stream golden baselines (docs/development-guide.md §3.4;
//! docs/architecture.md §11.1).
//!
//! The hex fixtures under `tests-data/goldens/` are produced by
//! `cargo run --package xtask -- regen-goldens`. Whitespace is ignored, so the
//! comparison pins the exact encoded byte sequence regardless of line wrapping.
//!
//! Both this test and the generator build the bytes from
//! `radicom_network::fixtures`, so a regenerated golden can never be compared
//! against a second, separately maintained definition of the same fixture.

use std::path::PathBuf;

// The fixture definition is shared verbatim with `xtask regen-goldens` so a
// golden can never be regenerated from one definition and compared against
// another.
#[path = "fixtures/pdu.rs"]
mod pdu;

use pdu::{associate_rq_user_info, hex_lines, pdu_goldens};

fn goldens_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests-data/goldens")
}

fn normalized(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_whitespace())
        .collect::<String>()
        .to_uppercase()
}

fn check(golden: &str, bytes: Vec<u8>) {
    let produced = hex_lines(&bytes);
    let expected = std::fs::read_to_string(goldens_dir().join(golden))
        .unwrap_or_else(|e| panic!("read golden {golden}: {e}"));
    assert_eq!(
        normalized(&produced),
        normalized(&expected),
        "PDU golden {golden} is stale; run `cargo run --package xtask -- regen-goldens`"
    );
}

#[test]
fn every_golden_matches_its_fixture() {
    for (name, bytes) in pdu_goldens() {
        check(name, bytes);
    }
}

#[test]
fn real_association_request_carries_implementation_identity() {
    // The user information of a real RQ must carry Implementation Class UID
    // (0x52) and Version Name (0x55), not just Max PDU Length.
    let bytes = associate_rq_user_info();
    let radicom_network::pdu::Pdu::AssociateRq(request) =
        radicom_network::pdu::decode(&bytes).expect("decode RQ")
    else {
        panic!("expected an A-ASSOCIATE-RQ");
    };
    assert_eq!(
        request.user_information.implementation_class_uid.as_deref(),
        Some("1.2.826.0.1.3680043.10.1330.2")
    );
    assert_eq!(
        request
            .user_information
            .implementation_version_name
            .as_deref(),
        Some("RADICOM_0_1")
    );
    check("associate_rq_user_info.hex", bytes);
}
