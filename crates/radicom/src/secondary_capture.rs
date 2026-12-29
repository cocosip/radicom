//! Secondary Capture dataset builder from a rendered image (design §13 F11).
//!
//! This is dataset construction, not rendering: it turns a [`RenderedImage`]
//! into a new Secondary Capture Image Storage instance that can be saved with
//! the normal `DicomFile` writer. Gray output is stored as 8-bit
//! `MONOCHROME2`, colour output as 8-bit interleaved `RGB`.

use std::path::Path;

use crate::error::Error;
use crate::io::file::DicomFile;
use crate::model::dataset::Dataset;
use crate::model::item::DicomItem;
use crate::model::transfer_syntax::syntaxes;
use crate::model::uid::Uid;
use crate::model::vr::Vr;
use crate::pixel::PixelData;
use crate::render::RenderedImage;
use crate::{uids, Tag};

/// Patient/study context copied from a source dataset.
const CONTEXT_TAGS: &[Tag] = &[
    // Copied so non-ASCII patient/study text stays decodable in the SC instance
    // (the context tags are re-encoded with the same declaration).
    Tag::SPECIFIC_CHARACTER_SET,
    Tag::PATIENT_NAME,
    Tag::PATIENT_ID,
    Tag::PATIENT_BIRTH_DATE,
    Tag::PATIENT_SEX,
    Tag::STUDY_INSTANCE_UID,
    Tag::STUDY_DATE,
    Tag::STUDY_TIME,
    Tag::STUDY_ID,
    Tag::ACCESSION_NUMBER,
    Tag::REFERRING_PHYSICIAN_NAME,
    Tag::STUDY_DESCRIPTION,
];

/// Builds a Secondary Capture dataset from `image`.
///
/// # Examples
///
/// ```
/// use radicom::render::DicomImage;
/// use radicom::{secondary_capture, Tag};
/// # use radicom::model::dataset::Dataset;
/// # use radicom::model::vr::Vr;
/// # fn sample() -> Dataset {
/// #     let mut dataset = Dataset::new();
/// #     dataset.insert_value(Tag::ROWS, 2u16);
/// #     dataset.insert_value(Tag::COLUMNS, 2u16);
/// #     dataset.insert_value(Tag::SAMPLES_PER_PIXEL, 1u16);
/// #     dataset.insert_str(Tag::PHOTOMETRIC_INTERPRETATION, Vr::Cs, "MONOCHROME2");
/// #     dataset.insert_value(Tag::BITS_ALLOCATED, 8u16);
/// #     dataset.insert_value(Tag::BITS_STORED, 8u16);
/// #     dataset.insert_value(Tag::HIGH_BIT, 7u16);
/// #     dataset.insert_str(Tag::WINDOW_CENTER, Vr::Ds, "128");
/// #     dataset.insert_str(Tag::WINDOW_WIDTH, Vr::Ds, "256");
/// #     dataset.set_transfer_syntax(
/// #         radicom::model::transfer_syntax::syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone(),
/// #     );
/// #     radicom::pixel::PixelData::create_new(&mut dataset)
/// #         .unwrap()
/// #         .add_frame([10u8, 40, 70, 100])
/// #         .unwrap();
/// #     dataset
/// # }
/// # fn demo() -> Result<(), radicom::Error> {
/// let image = DicomImage::from_dataset(&sample())?;
/// let rendered = image.render_with_info()?;
///
/// let dataset = secondary_capture::to_dataset(&rendered)?;
/// assert!(dataset.contains(&Tag::PIXEL_DATA));
/// assert!(dataset.contains(&Tag::SOP_CLASS_UID));
/// # Ok(())
/// # }
/// # demo().unwrap();
/// ```
pub fn to_dataset(image: &RenderedImage) -> Result<Dataset, Error> {
    build(image, None)
}

/// Builds a Secondary Capture dataset, copying patient/study context from
/// `source` when given.
pub fn to_dataset_with_source(image: &RenderedImage, source: &Dataset) -> Result<Dataset, Error> {
    build(image, Some(source))
}

/// Builds a Secondary Capture dataset and saves it to `path`.
pub fn save(image: &RenderedImage, path: impl AsRef<Path>) -> Result<(), Error> {
    DicomFile::from_dataset(to_dataset(image)?).save(path)
}

fn build(image: &RenderedImage, source: Option<&Dataset>) -> Result<Dataset, Error> {
    let raw = &image.image;
    let rows = u16::try_from(raw.height())
        .map_err(|_| Error::other("a Secondary Capture is limited to 65535 rows"))?;
    let columns = u16::try_from(raw.width())
        .map_err(|_| Error::other("a Secondary Capture is limited to 65535 columns"))?;
    let color = raw
        .as_bytes()
        .as_chunks::<4>()
        .0
        .iter()
        .any(|pixel| pixel[0] != pixel[1] || pixel[1] != pixel[2]);

    let mut ds = Dataset::new();
    if let Some(source) = source {
        for tag in CONTEXT_TAGS {
            if let Ok(element) = source.get_element(tag) {
                ds.insert_or_update(DicomItem::Element(element.clone()));
            }
        }
    }
    ds.insert_value(Tag::SOP_CLASS_UID, uids::SECONDARY_CAPTURE_IMAGE_STORAGE);
    ds.insert_str(Tag::SOP_INSTANCE_UID, Vr::Ui, Uid::generate_value());
    if !ds.contains(&Tag::STUDY_INSTANCE_UID) {
        ds.insert_str(Tag::STUDY_INSTANCE_UID, Vr::Ui, Uid::generate_value());
    }
    ds.insert_str(Tag::SERIES_INSTANCE_UID, Vr::Ui, Uid::generate_value());
    ds.insert_str(Tag::MODALITY, Vr::Cs, "OT");
    ds.insert_str(Tag::CONVERSION_TYPE, Vr::Cs, "WSD");
    ds.insert_str(Tag::MANUFACTURER, Vr::Lo, "radicom");
    ds.insert_str(Tag::SERIES_DESCRIPTION, Vr::Lo, "Secondary Capture");
    ds.insert_value(Tag::SERIES_NUMBER, 1i32);
    ds.insert_value(Tag::INSTANCE_NUMBER, 1i32);
    // Type 1 date/time attributes: keep the source's when present, otherwise
    // write empty values so the instance stays structurally complete.
    for (tag, vr) in [
        (Tag::STUDY_DATE, Vr::Da),
        (Tag::STUDY_TIME, Vr::Tm),
        (Tag::CONTENT_DATE, Vr::Da),
        (Tag::CONTENT_TIME, Vr::Tm),
    ] {
        if !ds.contains(&tag) {
            ds.insert_str(tag, vr, "");
        }
    }

    ds.insert_value(Tag::ROWS, rows);
    ds.insert_value(Tag::COLUMNS, columns);
    ds.insert_value(Tag::SAMPLES_PER_PIXEL, if color { 3u16 } else { 1u16 });
    ds.insert_str(
        Tag::PHOTOMETRIC_INTERPRETATION,
        Vr::Cs,
        if color { "RGB" } else { "MONOCHROME2" },
    );
    ds.insert_value(Tag::BITS_ALLOCATED, 8u16);
    ds.insert_value(Tag::BITS_STORED, 8u16);
    ds.insert_value(Tag::HIGH_BIT, 7u16);
    ds.insert_value(Tag::PIXEL_REPRESENTATION, 0u16);
    if color {
        ds.insert_value(Tag::PLANAR_CONFIGURATION, 0u16);
    }
    ds.set_transfer_syntax(syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone());

    let mut frame = Vec::with_capacity(raw.as_bytes().len());
    if color {
        for pixel in raw.as_bytes().as_chunks::<4>().0 {
            frame.extend_from_slice(&[pixel[2], pixel[1], pixel[0]]);
        }
    } else {
        for pixel in raw.as_bytes().as_chunks::<4>().0 {
            frame.push(pixel[0]);
        }
    }
    let mut pixel = PixelData::create_new(&mut ds)?;
    pixel.add_frame(frame)?;
    Ok(ds)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::model::buffer::{MemoryBuffer, SharedBuffer};
    use crate::model::element::DicomElement;
    use crate::pixel::PixelDataRef;
    use crate::render::DicomImage;

    fn gray_dataset(samples: &[u8]) -> Dataset {
        let mut ds = Dataset::new();
        ds.insert_value(Tag::SAMPLES_PER_PIXEL, 1u16);
        ds.insert_str(Tag::PHOTOMETRIC_INTERPRETATION, Vr::Cs, "MONOCHROME2");
        ds.insert_value(Tag::ROWS, 2u16);
        ds.insert_value(Tag::COLUMNS, 2u16);
        ds.insert_value(Tag::BITS_ALLOCATED, 8u16);
        ds.insert_value(Tag::BITS_STORED, 8u16);
        ds.insert_value(Tag::HIGH_BIT, 7u16);
        ds.insert_value(Tag::PIXEL_REPRESENTATION, 0u16);
        ds.insert_str(Tag::WINDOW_CENTER, Vr::Ds, "128");
        ds.insert_str(Tag::WINDOW_WIDTH, Vr::Ds, "256");
        let buffer: SharedBuffer = Arc::new(MemoryBuffer::from(samples.to_vec()));
        ds.insert_or_update(DicomItem::Element(DicomElement::new_bytes(
            Tag::PIXEL_DATA,
            Vr::Ob,
            buffer,
        )));
        ds.set_transfer_syntax(syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone());
        ds
    }

    fn color_dataset() -> Dataset {
        let mut ds = Dataset::new();
        ds.insert_value(Tag::SAMPLES_PER_PIXEL, 3u16);
        ds.insert_str(Tag::PHOTOMETRIC_INTERPRETATION, Vr::Cs, "RGB");
        ds.insert_value(Tag::ROWS, 1u16);
        ds.insert_value(Tag::COLUMNS, 2u16);
        ds.insert_value(Tag::BITS_ALLOCATED, 8u16);
        ds.insert_value(Tag::BITS_STORED, 8u16);
        ds.insert_value(Tag::HIGH_BIT, 7u16);
        ds.insert_value(Tag::PIXEL_REPRESENTATION, 0u16);
        ds.insert_value(Tag::PLANAR_CONFIGURATION, 0u16);
        let buffer: SharedBuffer = Arc::new(MemoryBuffer::from(vec![255, 0, 0, 0, 255, 0]));
        ds.insert_or_update(DicomItem::Element(DicomElement::new_bytes(
            Tag::PIXEL_DATA,
            Vr::Ob,
            buffer,
        )));
        ds.set_transfer_syntax(syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone());
        ds
    }

    fn rendered(dataset: &Dataset) -> RenderedImage {
        DicomImage::from_dataset(dataset)
            .unwrap()
            .render_with_info()
            .unwrap()
    }

    fn frame_bytes(dataset: &Dataset) -> Vec<u8> {
        PixelDataRef::from_dataset(dataset)
            .unwrap()
            .get_frame(0)
            .unwrap()
            .data()
            .unwrap()
            .to_vec()
    }

    #[test]
    fn a_gray_render_becomes_monochrome_secondary_capture() {
        let source = gray_dataset(&[0, 50, 100, 255]);
        let image = rendered(&source);
        let sc = to_dataset(&image).unwrap();
        assert_eq!(
            sc.get_str(Tag::SOP_CLASS_UID).unwrap(),
            uids::SECONDARY_CAPTURE_IMAGE_STORAGE
        );
        assert_eq!(sc.get::<u16>(Tag::ROWS).unwrap(), 2);
        assert_eq!(sc.get::<u16>(Tag::COLUMNS).unwrap(), 2);
        assert_eq!(sc.get::<u16>(Tag::SAMPLES_PER_PIXEL).unwrap(), 1);
        assert_eq!(
            sc.get_str(Tag::PHOTOMETRIC_INTERPRETATION).unwrap(),
            "MONOCHROME2"
        );
        let expected: Vec<u8> = image
            .image
            .as_bytes()
            .as_chunks::<4>()
            .0
            .iter()
            .map(|pixel| pixel[0])
            .collect();
        assert_eq!(frame_bytes(&sc), expected);
    }

    #[test]
    fn a_colour_render_becomes_rgb_secondary_capture() {
        let source = color_dataset();
        let image = rendered(&source);
        let sc = to_dataset(&image).unwrap();
        assert_eq!(sc.get::<u16>(Tag::SAMPLES_PER_PIXEL).unwrap(), 3);
        assert_eq!(sc.get_str(Tag::PHOTOMETRIC_INTERPRETATION).unwrap(), "RGB");
        assert_eq!(frame_bytes(&sc), vec![255, 0, 0, 0, 255, 0]);
    }

    #[test]
    fn source_patient_and_study_context_is_copied() {
        let mut source = gray_dataset(&[0, 50, 100, 255]);
        source.insert_str(Tag::PATIENT_NAME, Vr::Pn, "Doe^Jane");
        source.insert_str(Tag::STUDY_INSTANCE_UID, Vr::Ui, "1.2.3.4");
        source.insert_str(Tag::SOP_INSTANCE_UID, Vr::Ui, "1.2.3.5");
        let image = rendered(&source);
        let sc = to_dataset_with_source(&image, &source).unwrap();
        assert_eq!(sc.get_str(Tag::PATIENT_NAME).unwrap(), "Doe^Jane");
        assert_eq!(sc.get_str(Tag::STUDY_INSTANCE_UID).unwrap(), "1.2.3.4");
        assert_ne!(sc.get_str(Tag::SOP_INSTANCE_UID).unwrap(), "1.2.3.5");
        assert_ne!(sc.get_str(Tag::SERIES_INSTANCE_UID).unwrap(), "1.2.3.4");
    }

    #[test]
    fn source_specific_character_set_is_copied_and_non_ascii_saves() {
        use crate::io::file::ReadOptions;
        use crate::io::writer::WriteOptions;

        let mut source = gray_dataset(&[0, 50, 100, 255]);
        source.insert_str(Tag::SPECIFIC_CHARACTER_SET, Vr::Cs, "ISO_IR 192");
        source.insert_str(Tag::PATIENT_NAME, Vr::Pn, "山田^太郎");
        let image = rendered(&source);
        let sc = to_dataset_with_source(&image, &source).unwrap();
        assert_eq!(
            sc.get_str(Tag::SPECIFIC_CHARACTER_SET).unwrap(),
            "ISO_IR 192"
        );
        assert_eq!(sc.get_str(Tag::PATIENT_NAME).unwrap(), "山田^太郎");
        let bytes = DicomFile::from_dataset(sc)
            .to_bytes(&WriteOptions::default())
            .expect("UTF-8 PatientName must save with the copied charset");
        let back = DicomFile::from_bytes(&bytes, &ReadOptions::default()).unwrap();
        assert_eq!(
            back.dataset.get_str(Tag::SPECIFIC_CHARACTER_SET).unwrap(),
            "ISO_IR 192"
        );
        assert_eq!(
            back.dataset.get_str(Tag::PATIENT_NAME).unwrap(),
            "山田^太郎"
        );
    }

    #[test]
    fn save_writes_a_readable_secondary_capture() {
        let image = rendered(&gray_dataset(&[0, 50, 100, 255]));
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path =
            std::env::temp_dir().join(format!("radicom-sc-{}-{nanos}.dcm", std::process::id()));
        save(&image, &path).unwrap();
        let file = DicomFile::open(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(
            file.dataset.get_str(Tag::SOP_CLASS_UID).unwrap(),
            uids::SECONDARY_CAPTURE_IMAGE_STORAGE
        );
        assert_eq!(
            frame_bytes(&file.dataset),
            frame_bytes(&to_dataset(&image).unwrap())
        );
    }
}
