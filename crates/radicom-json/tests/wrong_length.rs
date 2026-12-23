//! Compatibility regression for malformed numeric lengths (issue #1):
//! `ReadOptions::convert_wrong_length_to_un` reinterprets a value whose byte
//! length is not a whole number of VR units as `UN`, mirroring pydicom's
//! `convert_wrong_length_to_UN`, so JSON/XML emit it as `InlineBinary`.

use base64::Engine as _;
use radicom::io::file::{DicomFile, ReadOptions};
use radicom::model::tag::Tag;
use radicom::model::vr::Vr;
use radicom_json::{dataset_to_json, dataset_to_xml, JsonOptions};

fn dicom_with_element(tag: (u16, u16), vr: Vr, value: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&[0u8; 128]);
    out.extend_from_slice(b"DICM");

    // (0002,0010) TransferSyntaxUID = Explicit VR Little Endian
    let ts = b"1.2.840.10008.1.2.1\0";
    let mut meta = Vec::new();
    meta.extend_from_slice(&[0x02, 0x00, 0x10, 0x00]);
    meta.extend_from_slice(b"UI");
    meta.extend_from_slice(&(ts.len() as u16).to_le_bytes());
    meta.extend_from_slice(ts);

    // (0002,0000) FileMetaInformationGroupLength
    out.extend_from_slice(&[0x02, 0x00, 0x00, 0x00]);
    out.extend_from_slice(b"UL");
    out.extend_from_slice(&4u16.to_le_bytes());
    out.extend_from_slice(&(meta.len() as u32).to_le_bytes());
    out.extend_from_slice(&meta);

    out.extend_from_slice(&tag.0.to_le_bytes());
    out.extend_from_slice(&tag.1.to_le_bytes());
    out.extend_from_slice(vr.code().as_bytes());
    if vr.is_16bit_length() {
        out.extend_from_slice(&(value.len() as u16).to_le_bytes());
    } else {
        out.extend_from_slice(&[0, 0]);
        out.extend_from_slice(&(value.len() as u32).to_le_bytes());
    }
    out.extend_from_slice(value);
    out
}

fn lenient_options() -> ReadOptions {
    ReadOptions {
        convert_wrong_length_to_un: true,
        ..ReadOptions::default()
    }
}

#[test]
fn wrong_length_numeric_values_convert_to_un_and_serialize() {
    // The nine numeric/AT VRs the JSON/XML serializers reject, plus the four
    // `Other` VRs `Dataset::validate` rejects for the same length rule.
    let vrs = [
        Vr::At,
        Vr::Us,
        Vr::Ss,
        Vr::Ul,
        Vr::Sl,
        Vr::Fl,
        Vr::Fd,
        Vr::Sv,
        Vr::Uv,
        Vr::Od,
        Vr::Of,
        Vr::Ol,
        Vr::Ov,
    ];
    for vr in vrs {
        let value: Vec<u8> = (0..vr.unit_size() - 1).map(|i| 0xA0 + i as u8).collect();
        let bytes = dicom_with_element((0x0008, 0x1163), vr, &value);
        let tag = Tag::new(0x0008, 0x1163);

        // Default: the reader keeps the declared VR and the value bytes; the
        // strict validator rejects the malformed length.
        let strict = DicomFile::from_bytes(&bytes, &ReadOptions::default()).unwrap();
        let element = strict.dataset.get_element(&tag).unwrap();
        assert_eq!(element.vr(), vr, "{vr}: default read keeps the declared VR");
        assert!(
            strict.dataset.validate().is_err(),
            "{vr}: default validation rejects the malformed length"
        );
        if !matches!(vr, Vr::Od | Vr::Of | Vr::Ol | Vr::Ov) {
            assert!(
                dataset_to_json(&strict.dataset, &JsonOptions::default()).is_err(),
                "{vr}: default JSON serialization rejects the malformed length"
            );
            assert!(
                dataset_to_xml(&strict.dataset).is_err(),
                "{vr}: default XML serialization rejects the malformed length"
            );
        }

        // Opt-in: the element is UN with the exact raw bytes and every
        // downstream consumer accepts it as InlineBinary.
        let lenient = DicomFile::from_bytes(&bytes, &lenient_options()).unwrap();
        let element = lenient.dataset.get_element(&tag).unwrap();
        assert_eq!(element.vr(), Vr::Un, "{vr}: converted to UN");
        let buffer = element.value().as_buffer().unwrap();
        assert_eq!(
            buffer.data().unwrap().as_ref(),
            value.as_slice(),
            "{vr}: raw bytes are preserved"
        );
        assert!(
            lenient.dataset.validate().is_ok(),
            "{vr}: converted value validates"
        );
        let json = dataset_to_json(&lenient.dataset, &JsonOptions::default()).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        let attr = &parsed["00081163"];
        assert_eq!(attr["vr"], "UN", "{vr}: JSON VR");
        assert_eq!(
            attr["InlineBinary"],
            base64::engine::general_purpose::STANDARD.encode(&value),
            "{vr}: JSON InlineBinary carries the raw bytes"
        );
        assert!(attr.get("Value").is_none(), "{vr}: no numeric Value array");
        assert!(
            dataset_to_xml(&lenient.dataset).is_ok(),
            "{vr}: XML serialization succeeds"
        );
    }
}

#[test]
fn whole_unit_values_stay_typed_when_conversion_is_enabled() {
    let tag = Tag::new(0x0008, 0x2134); // EventTimeOffset, FD, VM 1
    let bytes = dicom_with_element((0x0008, 0x2134), Vr::Fd, &1.5f64.to_le_bytes());
    let file = DicomFile::from_bytes(&bytes, &lenient_options()).unwrap();
    let element = file.dataset.get_element(&tag).unwrap();
    assert_eq!(element.vr(), Vr::Fd);
    assert!(file.dataset.validate().is_ok());
    let json = dataset_to_json(&file.dataset, &JsonOptions::default()).unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(parsed["00082134"]["vr"], "FD");
    assert_eq!(parsed["00082134"]["Value"][0], 1.5);
}
