//! Network error type.
//!
//! Every failure mode of the protocol engine maps onto this set; nothing
//! escapes as a generic IO error when a specific variant applies.

use std::io;

/// Result alias for the network crate.
pub type Result<T> = std::result::Result<T, NetworkError>;

/// The result of an association rejection: permanent or transient.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RejectResult {
    /// 1 — permanent rejection: retrying the same request cannot succeed.
    Permanent,
    /// 2 — transient rejection: the peer may accept a later attempt.
    Transient,
}

impl RejectResult {
    /// The reject-result value carried in the A-ASSOCIATE-RJ PDU.
    pub fn code(self) -> u8 {
        match self {
            RejectResult::Permanent => 1,
            RejectResult::Transient => 2,
        }
    }

    /// Decodes a reject result; `None` for any value other than 1 or 2.
    pub fn from_code(code: u8) -> Option<Self> {
        match code {
            1 => Some(RejectResult::Permanent),
            2 => Some(RejectResult::Transient),
            _ => None,
        }
    }
}

/// Who rejected the association.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RejectSource {
    /// 1 — the called AE (service user).
    User,
    /// 2 — the ACSE provider.
    ProviderAcse,
    /// 3 — the presentation provider.
    ProviderPresentation,
}

impl RejectSource {
    /// The reject-source value carried in the A-ASSOCIATE-RJ PDU.
    pub fn code(self) -> u8 {
        match self {
            RejectSource::User => 1,
            RejectSource::ProviderAcse => 2,
            RejectSource::ProviderPresentation => 3,
        }
    }

    /// Decodes a reject source; `None` for any value outside 1/2/3.
    pub fn from_code(code: u8) -> Option<Self> {
        match code {
            1 => Some(RejectSource::User),
            2 => Some(RejectSource::ProviderAcse),
            3 => Some(RejectSource::ProviderPresentation),
            _ => None,
        }
    }
}

/// A-ABORT source (PS3.8 §9.3.8).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AbortSource {
    /// 0 — the service user (DUL user).
    User,
    /// 2 — the service provider.
    Provider,
}

impl AbortSource {
    /// The abort-source value carried in the A-ABORT PDU.
    pub fn code(self) -> u8 {
        match self {
            AbortSource::User => 0,
            AbortSource::Provider => 2,
        }
    }

    /// `None` for 1 (reserved) and for anything outside 0/2: a malformed abort
    /// must not decode as a valid source.
    pub fn from_code(code: u8) -> Option<Self> {
        match code {
            0 => Some(AbortSource::User),
            2 => Some(AbortSource::Provider),
            _ => None,
        }
    }
}

/// All network failures.
#[derive(Debug, thiserror::Error)]
pub enum NetworkError {
    /// The peer answered A-ASSOCIATE-RJ.
    #[error("association rejected (result {result}, source {source_code}, reason {reason})")]
    Reject {
        /// Reject result (1 permanent, 2 transient), see [`RejectResult`].
        result: u8,
        /// Who rejected the association, see [`RejectSource`].
        source_code: u8,
        /// Provider-specific reject reason code.
        reason: u8,
    },
    /// One side sent A-ABORT, ending the association.
    #[error("association aborted (source {source_code}, reason {reason})")]
    Abort {
        /// The abort source (0 user, 2 provider), see [`AbortSource`].
        source_code: u8,
        /// Provider-specific abort reason code.
        reason: u8,
    },
    /// Every attempt to open the association inside the retry budget timed out.
    #[error("association request timed out after {attempts} attempt(s)")]
    AssociationRequestTimedOut {
        /// How many attempts were made before giving up.
        attempts: u32,
    },
    /// A request's response did not arrive inside the configured timeout.
    #[error("request {message_id} timed out")]
    RequestTimedOut {
        /// `(0000,0110) Message ID` of the request that went unanswered.
        message_id: u16,
    },
    /// The TCP connect did not complete inside `ClientOptions::connect_timeout`.
    #[error("TCP connect timed out after {timeout_ms} ms")]
    ConnectTimedOut {
        /// The configured connect timeout, in milliseconds.
        timeout_ms: u64,
    },
    /// The A-RELEASE-RP answer was not received in time.
    #[error("A-RELEASE-RP did not arrive within {timeout_ms} ms")]
    ReleaseTimedOut {
        /// The release timeout that elapsed, in milliseconds.
        timeout_ms: u64,
    },
    /// A socket write made no progress inside `write_timeout`.
    ///
    /// The transport is pinned: a peer that negotiated an association and then
    /// stops reading used to hold the connection task and its client slot
    /// forever. Fatal — the association must be dropped.
    #[error("socket write timed out after {timeout_ms} ms")]
    WriteTimedOut {
        /// The write timeout that elapsed, in milliseconds.
        timeout_ms: u64,
    },
    /// A DIMSE message (or the aggregate buffered set) exceeded the configured
    /// receive ceiling. A resource shortfall, not a malformed command: the
    /// C-STORE path answers `0xA700` (OUT_OF_RESOURCES).
    #[error("DIMSE message exceeds the maximum size")]
    MessageTooLarge,
    /// The peer closed the transport before the exchange finished.
    #[error("connection closed prematurely")]
    ClosedPrematurely {
        /// The underlying error, when one was observed on the way down.
        source: Option<Box<NetworkError>>,
    },
    /// The peer sent bytes that violate the protocol; fatal to the association.
    #[error("protocol violation: {0}")]
    Protocol(&'static str),
    /// A response command set omitted the mandatory Status field.
    ///
    /// PS3.7 Table 9.3-4 lists Status `(0000,0900)` as a required response
    /// field and Annex C makes it the only carrier of the operation's outcome,
    /// so such a response cannot be interpreted at all. Unlike
    /// [`Self::Protocol`], this leaves the association usable: the command set
    /// (and any dataset it announced) was parsed in full before the service
    /// rejected it, so the PDU stream is still in step and only the request
    /// fails.
    #[error(
        "{response} response {message_id} has no Status (0000,0900), which PS3.7 Table 9.3-4 requires"
    )]
    MissingStatus {
        /// The response service, e.g. `C-FIND`.
        response: &'static str,
        /// `(0000,0120) Message ID Being Responded To`.
        message_id: u16,
    },
    /// A user callback returned an error.
    ///
    /// This is the caller's business error, not a transport failure: the batch
    /// and single-request streaming APIs stop invoking the callback for the
    /// rest of that request, drain the remaining responses so the association
    /// stays synchronized and usable, and return the first callback error once
    /// the request completes.
    #[error("response callback failed: {0}")]
    Callback(String),
    /// The peer broke DIMSE by sending a response where a request belongs.
    ///
    /// The layer that noticed has already sent A-ABORT (PS3.8 §9.3.8), so the
    /// connection wrapper must not abort a second time (NET-26).
    #[error("DIMSE violation: {0}")]
    PeerViolation(&'static str),
    /// A socket or transport error with no more specific mapping.
    #[error("io error: {0}")]
    Io(io::Error),
    /// C-GET/C-MOVE sub-operation handlers must be registered up front.
    #[error("no reverse C-STORE handler registered (required for C-GET)")]
    ReverseStoreHandlerMissing,
    /// A request needs a presentation context the peer did not accept.
    #[error("SOP class {sop_class} is not supported by the association")]
    SopClassNotSupported {
        /// The affected SOP class UID.
        sop_class: String,
    },
    /// The peer did not grant this side the SCU role for the class.
    #[error("SOP class {sop_class}: the peer did not grant this side the SCU role")]
    ScuRoleNotNegotiated {
        /// The SOP class whose SCU role was refused.
        sop_class: String,
    },
    /// TLS setup failed (bad PEM, unusable key, handshake configuration).
    #[error("TLS error: {0}")]
    Tls(String),
    /// The TLS handshake did not finish inside `tls_handshake_timeout`.
    #[error("TLS handshake timed out after {timeout_ms} ms")]
    TlsHandshakeTimedOut {
        /// The handshake timeout that elapsed, in milliseconds.
        timeout_ms: u64,
    },
}

impl From<io::Error> for NetworkError {
    /// Keeps [`NetworkError::WriteTimedOut`] a typed failure instead of a bare
    /// IO error: the transport wrapper tags its own timeout, and every write
    /// path maps an IO error through this conversion.
    fn from(error: io::Error) -> Self {
        if error.kind() == io::ErrorKind::TimedOut {
            if let Some(timeout) = error
                .get_ref()
                .and_then(|inner| inner.downcast_ref::<crate::transport::WriteTimeout>())
            {
                return NetworkError::WriteTimedOut {
                    timeout_ms: timeout.timeout_ms,
                };
            }
        }
        NetworkError::Io(error)
    }
}

impl NetworkError {
    /// Wraps a protocol violation with a static message.
    pub fn protocol(message: &'static str) -> Self {
        NetworkError::Protocol(message)
    }

    /// A response that omitted the mandatory Status field (PS3.7 Table 9.3-4).
    ///
    /// Not [`Self::Protocol`]: the message was parsed in full, so the
    /// association stays usable and only the request fails.
    pub fn missing_status(response: &'static str, message_id: u16) -> Self {
        NetworkError::MissingStatus {
            response,
            message_id,
        }
    }

    /// Wraps a TLS setup failure.
    pub fn protocol_tls(message: impl Into<String>) -> Self {
        NetworkError::Tls(message.into())
    }

    /// Wraps an application response-callback error.
    ///
    /// The callback is the caller's own code: its failure is not a protocol
    /// fault, so the association stays usable; the batch still drains the
    /// remaining responses before returning this (see [`Self::Callback`]).
    pub fn callback(error: std::io::Error) -> Self {
        NetworkError::Callback(error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reject_codes_round_trip() {
        assert_eq!(
            RejectResult::from_code(RejectResult::Permanent.code()),
            Some(RejectResult::Permanent)
        );
        assert_eq!(
            RejectResult::from_code(RejectResult::Transient.code()),
            Some(RejectResult::Transient)
        );
        assert_eq!(RejectResult::from_code(0), None);
        assert_eq!(RejectResult::from_code(3), None);

        for source in [
            RejectSource::User,
            RejectSource::ProviderAcse,
            RejectSource::ProviderPresentation,
        ] {
            assert_eq!(RejectSource::from_code(source.code()), Some(source));
        }
        assert_eq!(RejectSource::from_code(4), None);
    }

    #[test]
    fn abort_codes_cover_only_the_defined_sources() {
        assert_eq!(AbortSource::User.code(), 0);
        assert_eq!(AbortSource::Provider.code(), 2);
        for source in [AbortSource::User, AbortSource::Provider] {
            assert_eq!(AbortSource::from_code(source.code()), Some(source));
        }
        // PS3.8 §9.3.8: 1 is reserved, everything outside 0/2 is malformed
        assert_eq!(AbortSource::from_code(1), None, "1 is reserved");
        assert_eq!(AbortSource::from_code(9), None);
    }

    #[test]
    fn display_names_the_failure() {
        let err = NetworkError::RequestTimedOut { message_id: 7 };
        assert!(err.to_string().contains("request 7 timed out"), "got {err}");
        let err = NetworkError::protocol("bad PDU type");
        assert!(err.to_string().contains("bad PDU type"));
        // a peer violation is a distinct variant: only `Protocol` makes the
        // connection layer send its own A-ABORT (NET-26)
        let err = NetworkError::PeerViolation("peer sent a response");
        assert!(err.to_string().contains("peer sent a response"));
        assert!(!matches!(err, NetworkError::Protocol(_)));
    }

    #[test]
    fn message_too_large_is_a_typed_ceiling() {
        // a size ceiling must not be re-recognised by matching its message
        let error = NetworkError::MessageTooLarge;
        assert_eq!(error.to_string(), "DIMSE message exceeds the maximum size");
        assert!(matches!(error, NetworkError::MessageTooLarge));
    }

    #[test]
    fn io_errors_convert() {
        let err: NetworkError = io::Error::new(io::ErrorKind::UnexpectedEof, "short").into();
        assert!(matches!(err, NetworkError::Io(_)));
    }
}
