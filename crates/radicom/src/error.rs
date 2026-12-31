//! Error hierarchy (feature INF-01, architecture).
//!
//! Every error carries context where available (tag, VR, value fragment,
//! byte position). Network errors are subtyped so reconnect policies can
//! discriminate. Panics are never used to signal data problems.

use std::fmt;

/// A DICOM tag in `(GGGG,EEEE)` form, used for error context.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TagRef(pub u16, pub u16);

impl fmt::Display for TagRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "({:04X},{:04X})", self.0, self.1)
    }
}

/// Data-level failures (dataset reads/writes, value conversion).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DataError {
    /// A dataset lookup found no element under the requested tag.
    #[error("tag {tag} not found")]
    TagNotFound {
        /// The tag that was looked up.
        tag: TagRef,
    },
    /// An insert tried to store a tag the dataset already holds.
    #[error("tag {tag} already exists")]
    TagAlreadyExists {
        /// The tag that is already present.
        tag: TagRef,
    },
    /// A typed accessor found a value whose VR differs from the one it reads.
    #[error("tag {tag}: value of {expected} expected, found {found}")]
    UnexpectedType {
        /// The element that was read.
        tag: TagRef,
        /// The VR the accessor requires.
        expected: &'static str,
        /// The VR the stored value actually carries.
        found: &'static str,
    },
    /// A value lookup used an index the element's value list does not have.
    #[error("tag {tag}: value index {index} out of range (count {count})")]
    IndexOutOfRange {
        /// The element that was indexed.
        tag: TagRef,
        /// The requested value index.
        index: usize,
        /// Number of values the element holds.
        count: usize,
    },
    /// A dictionary-style private tag found no free private creator block.
    #[error("tag {tag}: private creator block exhausted")]
    PrivateTagResolution {
        /// The private tag that could not be bound to a creator.
        tag: TagRef,
    },
    /// A value could not be decoded or encoded under the active character set.
    // CORE-25: the tag's display form is derived from `tag`, not stored twice.
    #[error(
        "charset error: {message} (tag: {})",
        .tag.map(|t| t.to_string()).unwrap_or_else(|| "none".into())
    )]
    Encoding {
        /// The element being converted, or `None` when none is attributable.
        tag: Option<TagRef>,
        /// What went wrong decoding or encoding the text.
        message: String,
    },
    /// A data failure reported as free-form text rather than a dedicated kind.
    #[error("{message}")]
    Other {
        /// The failure description.
        message: String,
    },
}

impl DataError {
    /// Constructor for [`DataError::Encoding`].
    pub fn encoding(tag: Option<TagRef>, message: impl Into<String>) -> Self {
        DataError::Encoding {
            tag,
            message: message.into(),
        }
    }
}

/// Validation failures carry the offending content and VR (VAL-*).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{tag} {vr}: content \"{content}\" does not validate: {reason}")]
pub struct ValidationFailure {
    /// The element whose value failed.
    pub tag: TagRef,
    /// The value's VR code, such as `SH`.
    pub vr: &'static str,
    /// The offending value text.
    pub content: String,
    /// Why the value is not conformant.
    pub reason: String,
}

/// File-level failures (open/save, format detection, meta information).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FileError {
    /// The file could not be recognized or split into meta and dataset.
    #[error("invalid DICOM file: {0}")]
    InvalidFormat(String),
    /// The detected on-disk format has no supported encoding for saving.
    #[error("format {0} cannot be saved")]
    FormatNotSaveable(String),
    /// The file meta information a save or replace needs is absent.
    #[error("missing file meta information: {0}")]
    MissingMeta(String),
    /// A file failure reported as free-form text.
    #[error("{0}")]
    Other(String),
    /// An underlying file-system I/O failure; `kind` preserves the error
    /// classification for callers that distinguish resource failures from
    /// malformed data.
    #[error("{message}")]
    Io {
        /// The original [`std::io::ErrorKind`].
        kind: std::io::ErrorKind,
        /// Context and message.
        message: String,
    },
}

/// Parser failures carry the byte position where parsing failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ReaderError {
    /// The stream is not structured as the parser expects at `position`.
    #[error("invalid DICOM stream at byte offset {position}: {message}")]
    Invalid {
        /// What the parser found instead of a valid construct.
        message: String,
        /// Byte offset where the parse failed.
        position: u64,
    },
    /// Sequence nesting went past the configured depth cap.
    #[error("sequence nesting deeper than {limit} at byte offset {position}")]
    TooDeep {
        /// The maximum nesting depth that was exceeded.
        limit: u32,
        /// Byte offset at which the overflow was detected.
        position: u64,
    },
    /// The source ended before a value of the declared length was available.
    #[error("unexpected end of stream at byte offset {position} (needed {needed} more bytes)")]
    Eof {
        /// Byte offset of the read that ran out of bytes.
        position: u64,
        /// Number of bytes the read required.
        needed: u64,
    },
    /// A parse failure reported as free-form text.
    #[error("{0}")]
    Other(String),
}

/// Writer failures.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("write error: {0}")]
pub struct WriterError(pub String);

/// Codec/transcoder failures. The single error channel across the
/// radicom ↔ radicom-codecs boundary.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CodecError {
    /// No codec was registered for the given transfer syntax UID.
    #[error("no codec registered for transfer syntax {0}")]
    NotRegistered(String),
    /// The codec cannot convert between the two transfer syntaxes.
    #[error("cannot transcode {from} to {to}")]
    UnsupportedTranscode {
        /// Transfer syntax UID of the input.
        from: String,
        /// Transfer syntax UID of the requested output.
        to: String,
    },
    /// A registered codec failed while encoding or decoding.
    #[error("codec {codec}: {message}")]
    Operation {
        /// Name of the codec that failed.
        codec: String,
        /// The codec's failure message.
        message: String,
    },
}

/// Pixel data / imaging failures.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("pixel data error: {0}")]
pub struct ImagingError(pub String);

/// Top-level error type for the whole library.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A dataset-level failure.
    #[error(transparent)]
    Data(#[from] DataError),
    /// A value failed validation.
    #[error("validation failed: {0}")]
    Validation(#[from] ValidationFailure),
    /// A file-level failure.
    #[error(transparent)]
    File(#[from] FileError),
    /// A parse failure.
    #[error(transparent)]
    Reader(#[from] ReaderError),
    /// A serialization failure.
    #[error(transparent)]
    Writer(#[from] WriterError),
    /// A codec or transcoding failure.
    #[error(transparent)]
    Codec(#[from] CodecError),
    /// A pixel data or imaging failure.
    #[error(transparent)]
    Imaging(#[from] ImagingError),
    /// An I/O failure from the underlying reader or writer.
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
}

impl Error {
    /// Convenience constructor for data errors with free-form context.
    pub fn other(message: impl Into<String>) -> Self {
        Error::Data(DataError::Other {
            message: message.into(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_carries_context() {
        let e = Error::Data(DataError::TagNotFound {
            tag: TagRef(0x0028, 0x0010),
        });
        assert_eq!(e.to_string(), "tag (0028,0010) not found");

        let v = Error::Validation(ValidationFailure {
            tag: TagRef(0x0008, 0x0050),
            vr: "SH",
            content: "TOOLONGACCESSSIONNUMBERX".into(),
            reason: "length 24 exceeds max 16".into(),
        });
        let s = v.to_string();
        assert!(s.contains("(0008,0050)") && s.contains("SH") && s.contains("does not validate"));
    }

    #[test]
    fn every_variant_has_a_display_form() {
        let tag = TagRef(0x0008, 0x0018);
        let errors = [
            Error::Data(DataError::TagAlreadyExists { tag }),
            Error::Data(DataError::UnexpectedType {
                tag,
                expected: "US",
                found: "IS",
            }),
            Error::Data(DataError::IndexOutOfRange {
                tag,
                index: 2,
                count: 1,
            }),
            Error::Data(DataError::PrivateTagResolution { tag }),
            Error::Data(DataError::Encoding {
                tag: Some(tag),
                message: "bad".into(),
            }),
            Error::Data(DataError::Encoding {
                tag: None,
                message: "bad".into(),
            }),
            Error::Data(DataError::Other {
                message: "other".into(),
            }),
            Error::File(FileError::InvalidFormat("bad".into())),
            Error::File(FileError::FormatNotSaveable("bad".into())),
            Error::File(FileError::MissingMeta("bad".into())),
            Error::File(FileError::Other("bad".into())),
            Error::Reader(ReaderError::Invalid {
                message: "bad".into(),
                position: 1,
            }),
            Error::Reader(ReaderError::TooDeep {
                limit: 2,
                position: 3,
            }),
            Error::Reader(ReaderError::Eof {
                position: 4,
                needed: 5,
            }),
            Error::Reader(ReaderError::Other("bad".into())),
            Error::Writer(WriterError("bad".into())),
            Error::Codec(CodecError::UnsupportedTranscode {
                from: "a".into(),
                to: "b".into(),
            }),
            Error::Codec(CodecError::Operation {
                codec: "c".into(),
                message: "bad".into(),
            }),
            Error::Imaging(ImagingError("bad".into())),
        ];
        for error in errors {
            assert!(!error.to_string().is_empty());
        }
    }

    #[test]
    fn constructors_are_usable() {
        let tag = TagRef(0x0008, 0x0018);
        assert!(DataError::encoding(Some(tag), "bad")
            .to_string()
            .contains("(0008,0018)"));
        assert!(DataError::encoding(None, "bad")
            .to_string()
            .contains("none"));
        assert!(Error::other("bad").to_string().contains("bad"));
    }

    #[test]
    fn conversions_compose() {
        let io: Error = std::io::Error::new(std::io::ErrorKind::NotFound, "gone").into();
        assert!(matches!(io, Error::Io(_)));
        let codec: Error = CodecError::NotRegistered("1.2.840.10008.1.2.4.57".into()).into();
        assert!(codec.to_string().contains("no codec registered"));
    }
}
