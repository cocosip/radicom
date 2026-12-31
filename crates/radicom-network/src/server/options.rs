//! Server and client option structs.

use super::*;

/// Server options.
#[derive(Debug, Clone)]
pub struct ServerOptions {
    /// Called AE title accepted by the SCP; `None` accepts any title.
    pub called_ae_title: Option<String>,
    /// 0 = unlimited.
    pub max_clients: usize,
    /// Peer maximum PDU length advertised in the association accept.
    pub max_pdu_length: u32,
    /// How many PDVs may share one P-DATA-TF this SCP writes (L7).
    ///
    /// fo-dicom `DicomServiceOptions.MaxPDVsPerPDU`; the default 16 is the
    /// interop workaround knob for peers that mishandle batched PDVs.
    pub max_pdvs_per_pdu: usize,
    /// Optional cap on one command PDV value this SCP writes (L7, fo-dicom
    /// `MaxCommandBuffer`). `None` fills the negotiated PDU.
    pub max_command_buffer: Option<u32>,
    /// Optional cap on one dataset PDV value this SCP writes (L7, fo-dicom
    /// `MaxDataBuffer`). `None` fills the negotiated PDU.
    pub max_data_buffer: Option<u32>,
    /// Maximum simultaneous operations this endpoint invokes/performs. Zero
    /// requests unlimited; accepted server windows and echo batches cap at 64.
    pub async_operations: crate::pdu::AsyncOperations,
    /// Transfer syntaxes accepted for every supported SOP class. Empty uses
    /// the standard uncompressed syntaxes (Implicit VR LE, Explicit VR LE,
    /// Explicit VR Big Endian) plus Deflated Explicit VR LE, matching the
    /// transfer syntaxes fo-dicom supports by default.
    pub supported_transfer_syntaxes: Vec<String>,
    /// Whether offered order or this server's order wins during negotiation.
    ///
    /// The default [`SyntaxPriority::Offered`](crate::association::SyntaxPriority::Offered)
    /// takes the peer's offered order, so a peer offering Deflated Explicit VR
    /// Little Endian first negotiates it. With `Preferred`, the default
    /// `supported_transfer_syntaxes` order wins (uncompressed syntaxes first,
    /// deflated last).
    pub syntax_priority: crate::association::SyntaxPriority,
    /// How long to wait for the peer's A-ASSOCIATE-RQ.
    pub association_timeout: Duration,
    /// How long the TLS handshake may take before the connection is dropped.
    /// It starts before the association timeout, while the client slot is
    /// already held, so a silent peer cannot occupy it forever (review #14).
    #[cfg(feature = "tls")]
    pub tls_handshake_timeout: Duration,
    /// Socket options applied to every accepted connection.
    pub tcp: TcpOptions,
    /// Where incoming C-STORE instances are put before the provider sees them.
    pub store_sink: crate::store::StoreSink,
    /// How a received C-STORE dataset is streamed to disk before it is parsed
    /// (H3). Memory is bounded by the PDU size, not by the instance size.
    pub store_spool: crate::assembler::SpoolConfig,
    /// Send a dataset whose syntax cannot be transcoded as-is, in its own
    /// source syntax, instead of failing the sub-operation (L3, fo-dicom
    /// `IgnoreUnsupportedTransferSyntaxChange`).
    ///
    /// Default `false`: a C-GET whose instance syntax no registered codec can
    /// convert fails that sub-operation, which is the safe answer. With `true`
    /// the bytes go out unchanged under the negotiated presentation context —
    /// PixelData is never stripped — and the peer decides what to do with a
    /// dataset in a syntax it did not negotiate. That is what fo-dicom's flag
    /// is for: interoperating with peers that mislabel their syntax.
    pub ignore_unsupported_syntax_change: bool,
    /// Fallback character set for received text that carries no (0008,0005)
    /// (H1), as a DICOM Defined Term such as `"ISO_IR 100"` (Latin-1).
    ///
    /// Applies to every dataset this SCP parses (C-STORE instances, C-FIND /
    /// C-MOVE / C-GET identifiers, and N-service requests). `None` keeps the
    /// default repertoire (ISO-IR 6), which is what a peer that omits the
    /// element declares. An unknown term is ignored rather than guessed.
    pub fallback_encoding: Option<&'static str>,
    /// Reinterpret a received fixed-width binary value whose length is not a
    /// whole multiple of its VR unit as `UN`, preserving its raw bytes
    /// (pydicom's `convert_wrong_length_to_UN`). Default `false`: such a value
    /// keeps its VR and fails when a strict writer tries to re-encode it.
    pub convert_wrong_length_to_un: bool,
    /// Core writer options for datasets this endpoint sends or relays.
    ///
    /// The default is [`radicom::io::writer::WriteOptions::default()`] (strict
    /// VR normalization and fixed-width length checks). A relay that forwards
    /// legacy data parsed leniently can set
    /// `vr_normalization: VrNormalization::Preserve` and/or
    /// `wrong_length_binary: WrongLengthBinary::WriteAsUn`; dataset group
    /// lengths are always dropped on the wire regardless of this value.
    pub outbound_write_options: radicom::io::writer::WriteOptions,
    /// How long an SCP-issued request waits for the peer's response (H2/M8).
    ///
    /// Applies to reverse C-STORE sub-operations and to N-EVENT-REPORT requests
    /// sent on this association; `None` keeps the wait unbounded.
    pub request_timeout: Option<Duration>,
    /// How long a peer may stay silent *inside* an unfinished message.
    ///
    /// A peer that sends a command (or the first dataset PDVs) and then stalls
    /// would otherwise hold the association and its client slot forever. The
    /// bound applies only while a message is incomplete — a command waiting for
    /// its dataset, or a partially received command/dataset — and it is measured
    /// per PDU, so a slow but progressing transfer is never cut off. An idle
    /// association stays unbounded. `None` disables the check.
    ///
    /// The default 60 s is deliberately generous: raise it for links whose peers
    /// legitimately pause mid-dataset, or set `None` where an idle-association
    /// watchdog exists instead.
    pub progress_timeout: Option<Duration>,
    /// How long one socket write may make no progress (default 60 s).
    ///
    /// A peer that completes association negotiation and then stops reading
    /// pins this connection — and its `max_clients` slot — forever, because
    /// every socket write was unbounded. This bounds each write attempt of every
    /// path (association accept/reject, release, command, dataset and flush);
    /// progress restarts the clock, so a slow transfer is never cut off. On
    /// expiry the connection fails with [`crate::NetworkError::WriteTimedOut`],
    /// which is fatal. `None` restores the unbounded behaviour.
    pub write_timeout: Option<Duration>,
    /// Answers SOP Class Extended Negotiation requests.
    pub extended_negotiation: crate::extended::ExtendedNegotiationPolicy,
    /// User identity types this SCP accepts, and the response to echo.
    pub user_identity: UserIdentityPolicy,
    /// TLS material; `None` serves plain TCP (NET-01, `tls` feature).
    #[cfg(feature = "tls")]
    pub tls: Option<crate::tls::TlsOptions>,
    /// Optional metrics collector (OBS-01); `None` disables instrumentation.
    pub metrics: Option<std::sync::Arc<dyn crate::observability::MetricsCollector>>,
}

/// A snapshot handle for the number of accepted connections that are still
/// being served by an SCP.
#[derive(Clone, Debug)]
pub struct ConnectedClients {
    /// The live connection count, shared with the connection guards.
    pub count: Arc<AtomicUsize>,
}

impl ConnectedClients {
    /// Returns the current number of live connection tasks.
    pub fn count(&self) -> usize {
        self.count.load(Ordering::Acquire)
    }
}

pub struct ConnectionCountGuard {
    pub count: Arc<AtomicUsize>,
}

impl Drop for ConnectionCountGuard {
    fn drop(&mut self) {
        self.count.fetch_sub(1, Ordering::Release);
    }
}

/// How an SCP handles User Identity negotiation.
#[derive(Debug, Clone, Default)]
pub enum UserIdentityPolicy {
    /// Reject the association when a user identity is requested.
    #[default]
    Reject,
    /// Accept any well-formed identity. When the request asked for a positive
    /// response, the AC carries an empty one (PS3.8 §D.3.3.7 requires it).
    Accept,
    /// Accept and echo this response byte string back (type 1–5 payload).
    Answer(Vec<u8>),
}

impl UserIdentityPolicy {
    /// The answer to `identity`, or `None` to reject the association.
    pub fn answer(&self, identity: &crate::pdu::UserIdentity) -> Option<Option<Vec<u8>>> {
        match self {
            UserIdentityPolicy::Reject => None,
            // PS3.8 §D.3.3.7: a requested positive response must be returned;
            // the empty response acknowledges the identity without comment.
            UserIdentityPolicy::Accept => Some(identity.positive_response_requested.then(Vec::new)),
            UserIdentityPolicy::Answer(response) => {
                // a response only means something when the peer asked for one
                if identity.positive_response_requested {
                    Some(Some(response.clone()))
                } else {
                    Some(None)
                }
            }
        }
    }
}

impl Default for ServerOptions {
    fn default() -> Self {
        ServerOptions {
            called_ae_title: None,
            max_clients: 64,
            max_pdu_length: 16384,
            max_pdvs_per_pdu: 16,
            max_command_buffer: None,
            max_data_buffer: None,
            async_operations: crate::pdu::AsyncOperations::default(),
            supported_transfer_syntaxes: vec![
                syntaxes::IMPLICIT_VR_LITTLE_ENDIAN.uid().to_string(),
                syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.uid().to_string(),
                syntaxes::EXPLICIT_VR_BIG_ENDIAN.uid().to_string(),
                syntaxes::DEFLATED_EXPLICIT_VR_LITTLE_ENDIAN
                    .uid()
                    .to_string(),
            ],
            syntax_priority: crate::association::SyntaxPriority::Offered,
            association_timeout: Duration::from_secs(10),
            #[cfg(feature = "tls")]
            tls_handshake_timeout: Duration::from_secs(10),
            tcp: TcpOptions::default(),
            store_sink: crate::store::StoreSink::default(),
            store_spool: crate::assembler::SpoolConfig::default(),
            ignore_unsupported_syntax_change: false,
            fallback_encoding: None,
            convert_wrong_length_to_un: false,
            outbound_write_options: radicom::io::writer::WriteOptions::default(),
            request_timeout: None,
            progress_timeout: Some(Duration::from_secs(60)),
            write_timeout: Some(Duration::from_secs(60)),
            extended_negotiation: crate::extended::ExtendedNegotiationPolicy::decline_all(),
            user_identity: UserIdentityPolicy::default(),
            #[cfg(feature = "tls")]
            tls: None,
            metrics: None,
        }
    }
}

/// Client options (reduced to what M5/M6 need).
#[derive(Debug, Clone)]
pub struct ClientOptions {
    /// Maximum PDU length this endpoint receives.
    pub max_pdu_length: u32,
    /// How many PDVs may share one P-DATA-TF this side writes (L7, fo-dicom
    /// `MaxPDVsPerPDU`).
    pub max_pdvs_per_pdu: usize,
    /// Optional cap on one command PDV value this side writes (L7, fo-dicom
    /// `MaxCommandBuffer`). `None` fills the negotiated PDU.
    pub max_command_buffer: Option<u32>,
    /// Optional cap on one dataset PDV value this side writes (L7, fo-dicom
    /// `MaxDataBuffer`). `None` fills the negotiated PDU.
    pub max_data_buffer: Option<u32>,
    /// Maximum simultaneous operations this endpoint invokes/performs. Zero
    /// requests unlimited; accepted server windows and echo batches cap at 64.
    pub async_operations: crate::pdu::AsyncOperations,
    /// How long an association attempt may take before it fails (M7).
    pub association_timeout: Duration,
    /// How long the TCP connect may take before the attempt fails (M7).
    ///
    /// `None` keeps the operating system's default, which can be minutes on a
    /// host that silently drops SYNs.
    pub connect_timeout: Option<Duration>,
    /// How long the TLS handshake may take before the connection attempt fails
    /// (review #14).
    #[cfg(feature = "tls")]
    pub tls_handshake_timeout: Duration,
    /// Maximum quiet time while waiting for a response to one DIMSE request.
    /// `None` keeps the request wait unbounded.
    pub request_timeout: Option<Duration>,
    /// How long a peer may stay silent *inside* an unfinished message.
    ///
    /// The SCU counterpart of [`ServerOptions::progress_timeout`]: a peer that
    /// sends part of a PDU, or the first PDVs of a message, and then stalls
    /// would otherwise hold the client task forever. The bound applies only
    /// while a message is incomplete — a response command still awaiting its
    /// dataset, a partially received command/dataset, or a partly received PDU —
    /// and it is measured per PDU, so a slow but progressing transfer is never
    /// cut off. An idle association stays unbounded. `None` disables the check.
    ///
    /// On expiry the association is ended with A-ABORT and the operation fails
    /// with the same typed protocol error the SCP reports for a stalled peer.
    /// The default 60 s is deliberately generous: raise it for links whose peers
    /// legitimately pause mid-dataset, or set `None` where an idle-association
    /// watchdog exists instead.
    pub progress_timeout: Option<Duration>,
    /// How long one socket write may make no progress (default 60 s).
    ///
    /// The SCU counterpart of [`ServerOptions::write_timeout`]: a peer that
    /// negotiates an association and then stops reading would otherwise park
    /// this task inside a socket write forever. On expiry the write fails with
    /// [`crate::NetworkError::WriteTimedOut`]; `None` keeps it unbounded.
    pub write_timeout: Option<Duration>,
    /// Socket options applied to the connected stream.
    pub tcp: TcpOptions,
    /// How long a graceful release waits for the peer's A-RELEASE-RP before
    /// the association is reported as timed out.
    pub release_timeout: Duration,
    /// User identity to offer; validated before the association is attempted.
    pub user_identity: Option<crate::pdu::UserIdentity>,
    /// SOP Class Extended Negotiation items to offer.
    pub extended_negotiations: Vec<crate::pdu::ExtendedNegotiation>,
    /// Send a dataset whose syntax cannot be transcoded as-is, in its own
    /// source syntax (L3, fo-dicom `IgnoreUnsupportedTransferSyntaxChange`).
    ///
    /// The SCU-side counterpart of [`ServerOptions::ignore_unsupported_syntax_change`];
    /// a C-MOVE SCP forwards its own setting here when it pushes to a
    /// destination.
    pub ignore_unsupported_syntax_change: bool,
    /// Fallback character set for *received* text that carries no (0008,0005),
    /// as a DICOM Defined Term such as `"ISO_IR 192"` (UTF-8).
    ///
    /// Applies to the datasets this SCU parses: reverse C-STORE instances from a
    /// C-GET, C-FIND/C-MOVE/C-GET response identifiers, and N-service response
    /// datasets. `None` keeps the default repertoire (ISO-IR 6). Datasets this
    /// side sends are never re-decoded: the writer uses the dataset's own
    /// fallback list.
    pub fallback_encoding: Option<&'static str>,
    /// Reinterpret a received fixed-width binary value whose length is not a
    /// whole multiple of its VR unit as `UN`, preserving its raw bytes
    /// (pydicom's `convert_wrong_length_to_UN`). Default `false`.
    pub convert_wrong_length_to_un: bool,
    /// Core writer options for datasets this SCU sends or relays.
    ///
    /// The default is [`radicom::io::writer::WriteOptions::default()`] (strict
    /// VR normalization and fixed-width length checks). Relaying legacy data
    /// parsed leniently can set `vr_normalization: VrNormalization::Preserve`
    /// and/or `wrong_length_binary: WrongLengthBinary::WriteAsUn`; dataset group
    /// lengths are always dropped on the wire regardless of this value.
    pub outbound_write_options: radicom::io::writer::WriteOptions,
    /// Temporary-file spool for incoming reverse C-STORE instances (C-GET).
    ///
    /// The received instance is staged to `dir` (OS temp when `None`) and parsed
    /// off the async worker, mirroring the SCP's C-STORE receive path. `None`
    /// disables spilling and buffers the instance in memory, as before.
    pub reverse_spool: Option<crate::assembler::SpoolConfig>,
    /// SOP Class Common Extended Negotiation items to offer (PS3.7 §D.3.3.6).
    ///
    /// The item names a service class and its related general SOP classes, so
    /// an SCP can recognise a familiar family under a new class UID.
    pub common_extended: Vec<crate::pdu::CommonExtended>,
    /// Role selection items to propose.
    ///
    /// A peer may only send C-STORE requests to this side when the SCP role for
    /// that storage class was proposed here and granted in the accept
    /// (review #16).
    pub role_selections: Vec<crate::pdu::RoleSelection>,
    /// TLS material; `None` connects over plain TCP (NET-01, `tls` feature).
    #[cfg(feature = "tls")]
    pub tls: Option<crate::tls::TlsOptions>,
    /// Optional metrics collector (L6, fo-dicom `DicomServiceOptions` metrics).
    ///
    /// Counts bytes, connections and associations for this SCU's services, the
    /// same instrumentation the SCP already had.
    pub metrics: Option<std::sync::Arc<dyn crate::observability::MetricsCollector>>,
}

impl Default for ClientOptions {
    fn default() -> Self {
        ClientOptions {
            max_pdu_length: 16384,
            max_pdvs_per_pdu: 16,
            max_command_buffer: None,
            max_data_buffer: None,
            async_operations: crate::pdu::AsyncOperations::default(),
            association_timeout: Duration::from_secs(5),
            connect_timeout: None,
            #[cfg(feature = "tls")]
            tls_handshake_timeout: Duration::from_secs(10),
            request_timeout: None,
            progress_timeout: Some(Duration::from_secs(60)),
            write_timeout: Some(Duration::from_secs(60)),
            release_timeout: Duration::from_secs(10),
            tcp: TcpOptions::default(),
            user_identity: None,
            extended_negotiations: Vec::new(),
            ignore_unsupported_syntax_change: false,
            fallback_encoding: None,
            convert_wrong_length_to_un: false,
            outbound_write_options: radicom::io::writer::WriteOptions::default(),
            reverse_spool: Some(crate::assembler::SpoolConfig::default()),
            common_extended: Vec::new(),
            role_selections: Vec::new(),
            #[cfg(feature = "tls")]
            tls: None,
            metrics: None,
        }
    }
}
