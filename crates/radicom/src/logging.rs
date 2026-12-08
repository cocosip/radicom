//! Logging facade.
//!
//! A thin `tracing` facade so the whole library logs through one dependency with
//! consistent, categorized targets. Subscribers filter by target
//! (e.g. `radicom::io=debug`). Also exposes dataset dump-to-log helpers on top
//! of the [`crate::dump`] formatter.

use crate::dump::{dump_dataset, dump_file, DumpOptions};
use crate::io::file::DicomFile;
use crate::model::dataset::Dataset;

/// Categorized log targets. Use these in `tracing` macros via `target:`.
///
/// A `tracing` event without an explicit `target:` already carries its module
/// path (`radicom::media::scanner`), which these prefixes cover, so a filter
/// like `radicom::media=debug` works either way. Use the constants where a
/// message crosses module boundaries or must not follow a refactor.
pub mod targets {
    /// Target for network (DIMSE) events.
    pub const NETWORK: &str = "radicom::network";
    /// Target for codec and transcoding events.
    pub const CODEC: &str = "radicom::codec";
    /// Target for file and dataset I/O events; the dump-to-log helpers log here.
    pub const IO: &str = "radicom::io";
    /// Target for character-set encoding and decoding events.
    pub const ENCODING: &str = "radicom::encoding";
    /// Target for print management events.
    pub const PRINT: &str = "radicom::print";
    /// Target for media storage and directory scanning events.
    pub const MEDIA: &str = "radicom::media";
}

/// Log level for [`Dataset::write_to_log`] and [`DicomFile::write_to_log`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogLevel {
    /// Most verbose level; the dump passes the lowest filter threshold.
    Trace,
    /// Detail useful while diagnosing parse or encode behavior.
    Debug,
    /// Notable lifecycle events.
    Info,
    /// Recoverable problems; the operation still produced a result.
    Warn,
    /// A failure that stopped the operation.
    Error,
}

fn emit(level: LogLevel, text: &str) {
    match level {
        LogLevel::Trace => tracing::trace!(target: targets::IO, "{text}"),
        LogLevel::Debug => tracing::debug!(target: targets::IO, "{text}"),
        LogLevel::Info => tracing::info!(target: targets::IO, "{text}"),
        LogLevel::Warn => tracing::warn!(target: targets::IO, "{text}"),
        LogLevel::Error => tracing::error!(target: targets::IO, "{text}"),
    }
}

impl Dataset {
    /// Renders this dataset with the default [`DumpOptions`] (INF-03/04).
    pub fn to_dump_string(&self) -> String {
        dump_dataset(self, &DumpOptions::default())
    }

    /// Renders this dataset with explicit [`DumpOptions`] (INF-03/04).
    pub fn to_dump_string_with(&self, options: &DumpOptions) -> String {
        dump_dataset(self, options)
    }

    /// Logs the dataset dump at `level` on the `radicom::io` target (INF-03).
    ///
    /// One event carries the whole multi-line dump; subscribers that want it
    /// split can format the returned [`to_dump_string`](Dataset::to_dump_string)
    /// themselves.
    pub fn write_to_log(&self, level: LogLevel) {
        emit(level, &self.to_dump_string());
    }
}

impl DicomFile {
    /// Renders the whole file — file-meta group then dataset — with the
    /// default [`DumpOptions`] (INF-03/04).
    pub fn to_dump_string(&self) -> String {
        dump_file(self, &DumpOptions::default())
    }

    /// Renders the whole file with explicit [`DumpOptions`] (INF-03/04).
    pub fn to_dump_string_with(&self, options: &DumpOptions) -> String {
        dump_file(self, options)
    }

    /// Logs the whole file dump at `level` on the `radicom::io` target
    /// (INF-03), walking the file-meta group like fo-dicom's
    /// `WriteToLog(DicomFile)`.
    pub fn write_to_log(&self, level: LogLevel) {
        emit(level, &self.to_dump_string());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::tag::Tag;
    use crate::model::vr::Vr;

    fn sample() -> Dataset {
        let mut ds = Dataset::new();
        ds.insert_str(Tag::PATIENT_NAME, Vr::Pn, "Doe^John");
        ds.insert_str(Tag::MODALITY, Vr::Cs, "CT");
        ds
    }

    #[test]
    fn to_dump_string_renders_elements() {
        let text = sample().to_dump_string();
        assert!(text.contains("(0010,0010)"), "dump shows the tag: {text}");
        assert!(text.contains("Doe^John"), "dump shows the value: {text}");
    }

    #[test]
    fn to_dump_string_with_options_respects_truncation() {
        let mut ds = Dataset::new();
        ds.insert_str(Tag::PATIENT_NAME, Vr::Pn, "Averyveryverylongvalue");
        let options = DumpOptions {
            max_value_chars: 4,
            ..Default::default()
        };
        let text = ds.to_dump_string_with(&options);
        assert!(
            !text.contains("Averyveryverylongvalue"),
            "value must be elided: {text}"
        );
    }

    #[test]
    fn write_to_log_does_not_panic() {
        // with no subscriber installed the event is a no-op; the call must be safe
        sample().write_to_log(LogLevel::Debug);
    }

    #[test]
    fn write_to_log_covers_every_level() {
        let ds = sample();
        for level in [
            LogLevel::Trace,
            LogLevel::Debug,
            LogLevel::Info,
            LogLevel::Warn,
            LogLevel::Error,
        ] {
            ds.write_to_log(level);
        }
    }

    #[test]
    fn a_file_dump_starts_with_the_file_meta_group() {
        let mut ds = Dataset::new();
        ds.insert_str(Tag::SOP_CLASS_UID, Vr::Ui, "1.2.840.10008.5.1.4.1.1.7");
        ds.insert_str(Tag::SOP_INSTANCE_UID, Vr::Ui, "1.2.3.4.5");
        let path = std::env::temp_dir().join(format!("radicom-log-{}.dcm", std::process::id()));
        DicomFile::from_dataset(ds).save(&path).unwrap();
        let file = DicomFile::open(&path).unwrap();
        let text = file.to_dump_string();
        assert!(text.contains("(0002,0010)"), "meta is dumped: {text}");
        let meta = text.find("(0002,").unwrap();
        let patient = text.find("(0008,0018)").unwrap();
        assert!(meta < patient, "meta precedes the dataset: {text}");
        file.write_to_log(LogLevel::Debug);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn file_to_dump_string_with_custom_options() {
        let mut ds = Dataset::new();
        ds.insert_str(Tag::SOP_CLASS_UID, Vr::Ui, "1.2.840.10008.5.1.4.1.1.7");
        ds.insert_str(Tag::SOP_INSTANCE_UID, Vr::Ui, "1.2.3.4.5");
        ds.insert_str(Tag::PATIENT_NAME, Vr::Pn, "AVERYVERYLONGNAME");
        let file = DicomFile::from_dataset(ds);
        let options = DumpOptions {
            max_value_chars: 4,
            ..Default::default()
        };
        let text = file.to_dump_string_with(&options);
        assert!(text.contains("(0008,0018)"), "dataset is dumped: {text}");
        assert!(!text.contains("AVERYVERYLONGNAME"), "value elided: {text}");
    }

    #[test]
    fn target_constants_are_stable() {
        assert_eq!(targets::NETWORK, "radicom::network");
        assert_eq!(targets::CODEC, "radicom::codec");
        assert_eq!(targets::IO, "radicom::io");
        assert_eq!(targets::ENCODING, "radicom::encoding");
        assert_eq!(targets::PRINT, "radicom::print");
        assert_eq!(targets::MEDIA, "radicom::media");
    }
}
