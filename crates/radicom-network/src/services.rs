//! Services: C-ECHO and C-STORE (SRV-02/03).
//!
//! Providers are the SCP-side hooks. The built-in `VerificationProvider`
//! answers C-ECHO; everything else is user code.

use crate::association::{sop_class, transfer_syntax};
use crate::dimse::{status, Command, CommandField, StatusState};
use crate::error::{NetworkError, Result};
use async_trait::async_trait;
use radicom::io::file::DicomFile;

/// The peer's association identity, exposed to provider hooks (fo-dicom
/// `DicomRequest.Association`).
///
/// The calling AE is peer-asserted: it is useful for routing, audit and
/// per-caller policy, but it is not an authentication result. Use TLS client
/// certificates or User Identity when the identity must be proven.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AssociationInfo {
    /// The AE title that opened the association (A-ASSOCIATE-RQ Calling-AE-Title).
    pub calling_ae: String,
    /// The AE title the peer addressed (A-ASSOCIATE-RQ Called-AE-Title).
    pub called_ae: String,
}

/// A C-ECHO request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CEchoRequest {
    /// Message ID; zero asks high-level send APIs to allocate one.
    pub message_id: u16,
    /// The Verification SOP Class UID the peer should answer for.
    pub affected_sop_class_uid: String,
}

impl CEchoRequest {
    /// Builds the command for this request.
    pub fn to_command(&self) -> Command {
        let mut command = Command::request(CommandField::CEchoRq, self.message_id);
        command.affected_sop_class_uid = Some(self.affected_sop_class_uid.clone());
        // C-ECHO never carries a dataset, so (0000,0800) must say so
        command.no_dataset = true;
        command
    }

    /// Reads a request off the wire.
    pub fn from_command(command: &Command) -> Result<Self> {
        if command.field != CommandField::CEchoRq {
            return Err(NetworkError::protocol("not a C-ECHO request"));
        }
        Ok(CEchoRequest {
            message_id: command.message_id,
            affected_sop_class_uid: command.affected_sop_class_uid.clone().unwrap_or_default(),
        })
    }
}

/// A C-ECHO response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CEchoResponse {
    /// `(0000,0120) Message ID Being Responded To` copied from the request.
    pub message_id_being_responded_to: u16,
    /// The status code, typically `0x0000` for a successful verification.
    pub status: u16,
    /// The Verification SOP Class UID echoed back, or empty when omitted.
    pub affected_sop_class_uid: String,
}

impl CEchoResponse {
    /// A Success response echoing the request's Message ID and class UID.
    pub fn success(request: &CEchoRequest) -> Self {
        CEchoResponse {
            message_id_being_responded_to: request.message_id,
            status: status::SUCCESS,
            affected_sop_class_uid: request.affected_sop_class_uid.clone(),
        }
    }

    /// A response carrying `code` as its status, e.g. `SOP_CLASS_NOT_SUPPORTED`.
    pub fn failure(request: &CEchoRequest, code: u16) -> Self {
        CEchoResponse {
            message_id_being_responded_to: request.message_id,
            status: code,
            affected_sop_class_uid: request.affected_sop_class_uid.clone(),
        }
    }

    /// The CEchoRsp command for this response; no dataset follows.
    pub fn to_command(&self) -> Command {
        let mut command =
            Command::request(CommandField::CEchoRsp, self.message_id_being_responded_to);
        command.message_id_being_responded_to = Some(self.message_id_being_responded_to);
        command.status = Some(self.status);
        command.affected_sop_class_uid =
            (!self.affected_sop_class_uid.is_empty()).then(|| self.affected_sop_class_uid.clone());
        command.no_dataset = true;
        command
    }

    /// Reads a response off the wire, requiring the Status field.
    pub fn from_command(command: &Command) -> Result<Self> {
        if command.field != CommandField::CEchoRsp {
            return Err(NetworkError::protocol("not a C-ECHO response"));
        }
        // PS3.7 Table 9.3-4 / Annex C: Status is the only carrier of the
        // verification outcome, so its absence is a request-scoped protocol
        // fault, not a failed verification (the command set is fully parsed).
        let message_id_being_responded_to = command.message_id_being_responded_to.unwrap_or(0);
        let status = command
            .status
            .ok_or_else(|| NetworkError::missing_status("C-ECHO", message_id_being_responded_to))?;
        Ok(CEchoResponse {
            message_id_being_responded_to,
            status,
            affected_sop_class_uid: command.affected_sop_class_uid.clone().unwrap_or_default(),
        })
    }

    /// Classifies the status code into success, pending, cancel or failure.
    pub fn state(&self) -> StatusState {
        crate::dimse::classify(self.status)
    }
}

/// A C-STORE request.
#[derive(Debug, Clone)]
pub struct CStoreRequest {
    /// Message ID; zero asks high-level send APIs to allocate one.
    pub message_id: u16,
    /// `(0000,0002) Affected SOP Class UID` of the instance.
    pub affected_sop_class_uid: String,
    /// `(0000,1000) Affected SOP Instance UID` of the instance.
    pub affected_sop_instance_uid: String,
    /// The requested `(0000,0700) Priority` of the storage operation.
    pub priority: crate::dimse::Priority,
    /// The instance to hand to the SCP; it supplies the dataset bytes.
    pub file: DicomFile,
    /// Set when the SCP is receiving a C-MOVE sub-operation.
    pub move_originator_ae_title: Option<String>,
    /// `(0000,1030) Move Originator Message ID`, for a C-MOVE sub-operation.
    pub move_originator_message_id: Option<u16>,
}

impl CStoreRequest {
    /// The command for this request; the dataset travels separately.
    pub fn to_command(&self) -> Command {
        let mut command = Command::request(CommandField::CStoreRq, self.message_id);
        command.affected_sop_class_uid = Some(self.affected_sop_class_uid.clone());
        command.affected_sop_instance_uid = Some(self.affected_sop_instance_uid.clone());
        command.priority = self.priority;
        command.move_originator_ae_title = self.move_originator_ae_title.clone();
        command.move_originator_message_id = self.move_originator_message_id;
        command.no_dataset = false;
        command
    }

    /// The instance UID, falling back to the dataset when the command lacks it.
    ///
    /// A request built by a peer normally carries `(0000,1000)`, so the fallback
    /// only serves callers that assembled a request from a dataset alone (NET-27).
    pub fn instance_uid(&self) -> &str {
        if !self.affected_sop_instance_uid.is_empty() {
            return &self.affected_sop_instance_uid;
        }
        self.file
            .dataset
            .try_get_str_ref(radicom::model::tag::Tag::SOP_INSTANCE_UID)
            .map(str::trim)
            .unwrap_or("")
    }
}

/// A C-STORE response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CStoreResponse {
    /// `(0000,0120) Message ID Being Responded To` copied from the request.
    pub message_id_being_responded_to: u16,
    /// The storage outcome, typically `0x0000` when the instance was stored.
    pub status: u16,
    /// Affected SOP Class UID echoed back, or empty when not supplied.
    pub affected_sop_class_uid: String,
    /// Affected SOP Instance UID echoed back, or empty when not supplied.
    pub affected_sop_instance_uid: String,
    /// `(0000,0902) Error Comment`, only set for failures and capped at LO.
    pub error_comment: Option<String>,
}

impl CStoreResponse {
    /// A Success response copying the request's Message ID and UIDs.
    pub fn success(request: &CStoreRequest) -> Self {
        CStoreResponse {
            message_id_being_responded_to: request.message_id,
            status: status::SUCCESS,
            affected_sop_class_uid: request.affected_sop_class_uid.clone(),
            affected_sop_instance_uid: request.affected_sop_instance_uid.clone(),
            error_comment: None,
        }
    }

    /// A failure whose comment is truncated to the LO limit.
    pub fn failure(request: &CStoreRequest, code: u16, comment: impl Into<String>) -> Self {
        CStoreResponse {
            message_id_being_responded_to: request.message_id,
            status: code,
            affected_sop_class_uid: request.affected_sop_class_uid.clone(),
            affected_sop_instance_uid: request.affected_sop_instance_uid.clone(),
            error_comment: Some(crate::dimse::truncate_lo(&comment.into())),
        }
    }

    /// The CStoreRsp command for this response; no dataset follows.
    pub fn to_command(&self) -> Command {
        let mut command =
            Command::request(CommandField::CStoreRsp, self.message_id_being_responded_to);
        command.message_id_being_responded_to = Some(self.message_id_being_responded_to);
        command.status = Some(self.status);
        command.affected_sop_class_uid =
            (!self.affected_sop_class_uid.is_empty()).then(|| self.affected_sop_class_uid.clone());
        command.affected_sop_instance_uid = (!self.affected_sop_instance_uid.is_empty())
            .then(|| self.affected_sop_instance_uid.clone());
        command.error_comment = self.error_comment.clone();
        command.no_dataset = true;
        command
    }

    /// Reads a response off the wire, requiring the Message ID and Status fields.
    pub fn from_command(command: &Command) -> Result<Self> {
        if command.field != CommandField::CStoreRsp {
            return Err(NetworkError::protocol("not a C-STORE response"));
        }
        let message_id_being_responded_to =
            command
                .message_id_being_responded_to
                .ok_or(NetworkError::protocol(
                    "C-STORE response has no valid Message ID Being Responded To",
                ))?;
        // PS3.7 Table 9.3-4 / Annex C: Status alone carries the storage outcome.
        let status = command.status.ok_or_else(|| {
            NetworkError::missing_status("C-STORE", message_id_being_responded_to)
        })?;
        let affected_sop_class_uid = command.affected_sop_class_uid.clone().unwrap_or_default();
        let affected_sop_instance_uid = command
            .affected_sop_instance_uid
            .clone()
            .unwrap_or_default();
        Ok(CStoreResponse {
            message_id_being_responded_to,
            status,
            affected_sop_class_uid,
            affected_sop_instance_uid,
            error_comment: command.error_comment.clone(),
        })
    }

    /// Classifies the status code into success, pending, cancel or failure.
    pub fn state(&self) -> StatusState {
        crate::dimse::classify(self.status)
    }
}

/// The SCP-side hook set.
#[async_trait]
pub trait ServiceProvider: Send + Sync {
    /// Abstract syntaxes this provider serves; drives PC negotiation.
    ///
    /// A C-GET provider must also list the storage classes it will push back,
    /// because those presentation contexts are what the reverse C-STORE
    /// sub-operations travel on.
    fn supported_sop_classes(&self) -> Vec<String>;

    /// Answers C-ECHO.
    async fn on_c_echo(&self, _request: &CEchoRequest) -> Result<CEchoResponse> {
        Err(NetworkError::protocol(
            "C-ECHO is not supported by this provider",
        ))
    }

    /// Handles a received instance.
    async fn on_c_store(&self, request: &CStoreRequest) -> Result<CStoreResponse> {
        let _ = request;
        Err(NetworkError::protocol(
            "C-STORE is not supported by this provider",
        ))
    }

    /// Answers a C-FIND with a stream of Pending items and one terminal
    /// response. The default refuses, so a provider opts in explicitly.
    fn on_c_find<'a>(
        &'a self,
        request: &'a crate::cfind::CFindRequest,
    ) -> futures::stream::BoxStream<'a, Result<crate::cfind::CFindResponse>> {
        let _ = request;
        Box::pin(futures::stream::once(async {
            Err(NetworkError::protocol(
                "C-FIND is not supported by this provider",
            ))
        }))
    }

    /// Answers a C-MOVE with a stream of Pending progress and one terminal
    /// response.
    ///
    /// The provider resolves the destination AE title and pushes the instances
    /// itself with [`crate::cmove::store_to_destination`]; the engine only
    /// relays the responses.
    fn on_c_move<'a>(
        &'a self,
        request: &'a crate::cmove::CMoveRequest,
    ) -> futures::stream::BoxStream<'a, Result<crate::cmove::CMoveResponse>> {
        let _ = request;
        Box::pin(futures::stream::once(async {
            Err(NetworkError::protocol(
                "C-MOVE is not supported by this provider",
            ))
        }))
    }

    /// Answers a C-GET.
    ///
    /// The provider yields instances; the engine turns each into a reverse
    /// C-STORE sub-operation on the same association, so a provider never
    /// writes to the socket itself. Pending [`crate::cget::CGetResponse`] events
    /// should carry the provider's remaining-sub-operation count; the engine
    /// forwards them while consuming the stream.
    fn on_c_get<'a>(
        &'a self,
        request: &'a crate::cget::CGetRequest,
    ) -> futures::stream::BoxStream<'a, Result<crate::cget::CGetEvent>> {
        let _ = request;
        Box::pin(futures::stream::once(async {
            Err(NetworkError::protocol(
                "C-GET is not supported by this provider",
            ))
        }))
    }

    /// Answers an N-EVENT-REPORT. Defaults to unsupported.
    async fn on_n_event_report(
        &self,
        _request: &crate::nservice::NServiceRequest,
    ) -> Result<crate::nservice::NServiceResponse> {
        Err(NetworkError::protocol(
            "N-EVENT-REPORT is not supported by this provider",
        ))
    }

    /// Answers an N-GET. Defaults to unsupported.
    async fn on_n_get(
        &self,
        _request: &crate::nservice::NServiceRequest,
    ) -> Result<crate::nservice::NServiceResponse> {
        Err(NetworkError::protocol(
            "N-GET is not supported by this provider",
        ))
    }

    /// Answers an N-SET. Defaults to unsupported.
    async fn on_n_set(
        &self,
        _request: &crate::nservice::NServiceRequest,
    ) -> Result<crate::nservice::NServiceResponse> {
        Err(NetworkError::protocol(
            "N-SET is not supported by this provider",
        ))
    }

    /// Answers an N-ACTION. Defaults to unsupported.
    async fn on_n_action(
        &self,
        _request: &crate::nservice::NServiceRequest,
    ) -> Result<crate::nservice::NServiceResponse> {
        Err(NetworkError::protocol(
            "N-ACTION is not supported by this provider",
        ))
    }

    /// N-EVENT-REPORT requests to push after an N-ACTION response (H2).
    ///
    /// Mirrors fo-dicom `IDicomNEventReportRequestProvider
    ///.OnSendNEventReportRequestAsync`: the SCP of the service class answers
    /// N-ACTION, then reports the resulting event to the SCU on the *same*
    /// association. The engine assigns each request's message ID and sends it
    /// only when this side holds the service class's SCP role (— the
    /// acceptor by default; with role selection the `AcceptedContexts::can_scu`
    /// predicate decides). A peer that rejected the report's status is not
    /// treated as a failure of the N-ACTION, which was already answered.
    ///
    /// Defaults to sending nothing, so existing providers are unaffected.
    async fn on_send_n_event_report(
        &self,
        _request: &crate::nservice::NServiceRequest,
    ) -> Result<Vec<crate::nservice::NServiceRequest>> {
        Ok(Vec::new())
    }

    /// Answers an N-CREATE. Defaults to unsupported.
    async fn on_n_create(
        &self,
        _request: &crate::nservice::NServiceRequest,
    ) -> Result<crate::nservice::NServiceResponse> {
        Err(NetworkError::protocol(
            "N-CREATE is not supported by this provider",
        ))
    }

    /// Answers an N-DELETE. Defaults to unsupported.
    async fn on_n_delete(
        &self,
        _request: &crate::nservice::NServiceRequest,
    ) -> Result<crate::nservice::NServiceResponse> {
        Err(NetworkError::protocol(
            "N-DELETE is not supported by this provider",
        ))
    }

    /// C-ECHO with the peer's association identity.
    ///
    /// Defaults to [`ServiceProvider::on_c_echo`]. Override this method when
    /// the handler needs the calling/called AE (audit, routing, per-caller
    /// policy); the calling AE is peer-asserted (see [`AssociationInfo`]).
    async fn on_c_echo_with(
        &self,
        request: &CEchoRequest,
        peer: &AssociationInfo,
    ) -> Result<CEchoResponse> {
        let _ = peer;
        self.on_c_echo(request).await
    }

    /// C-STORE with the peer's association identity.
    ///
    /// Defaults to [`ServiceProvider::on_c_store`].
    async fn on_c_store_with(
        &self,
        request: &CStoreRequest,
        peer: &AssociationInfo,
    ) -> Result<CStoreResponse> {
        let _ = peer;
        self.on_c_store(request).await
    }

    /// C-FIND with the peer's association identity.
    ///
    /// Defaults to [`ServiceProvider::on_c_find`].
    fn on_c_find_with<'a>(
        &'a self,
        request: &'a crate::cfind::CFindRequest,
        peer: &'a AssociationInfo,
    ) -> futures::stream::BoxStream<'a, Result<crate::cfind::CFindResponse>> {
        let _ = peer;
        self.on_c_find(request)
    }

    /// C-MOVE with the peer's association identity.
    ///
    /// Defaults to [`ServiceProvider::on_c_move`].
    fn on_c_move_with<'a>(
        &'a self,
        request: &'a crate::cmove::CMoveRequest,
        peer: &'a AssociationInfo,
    ) -> futures::stream::BoxStream<'a, Result<crate::cmove::CMoveResponse>> {
        let _ = peer;
        self.on_c_move(request)
    }

    /// C-GET with the peer's association identity.
    ///
    /// Defaults to [`ServiceProvider::on_c_get`].
    fn on_c_get_with<'a>(
        &'a self,
        request: &'a crate::cget::CGetRequest,
        peer: &'a AssociationInfo,
    ) -> futures::stream::BoxStream<'a, Result<crate::cget::CGetEvent>> {
        let _ = peer;
        self.on_c_get(request)
    }

    /// N-EVENT-REPORT with the peer's association identity.
    ///
    /// Defaults to [`ServiceProvider::on_n_event_report`].
    async fn on_n_event_report_with(
        &self,
        request: &crate::nservice::NServiceRequest,
        peer: &AssociationInfo,
    ) -> Result<crate::nservice::NServiceResponse> {
        let _ = peer;
        self.on_n_event_report(request).await
    }

    /// N-GET with the peer's association identity.
    ///
    /// Defaults to [`ServiceProvider::on_n_get`].
    async fn on_n_get_with(
        &self,
        request: &crate::nservice::NServiceRequest,
        peer: &AssociationInfo,
    ) -> Result<crate::nservice::NServiceResponse> {
        let _ = peer;
        self.on_n_get(request).await
    }

    /// N-SET with the peer's association identity.
    ///
    /// Defaults to [`ServiceProvider::on_n_set`].
    async fn on_n_set_with(
        &self,
        request: &crate::nservice::NServiceRequest,
        peer: &AssociationInfo,
    ) -> Result<crate::nservice::NServiceResponse> {
        let _ = peer;
        self.on_n_set(request).await
    }

    /// N-ACTION with the peer's association identity.
    ///
    /// Defaults to [`ServiceProvider::on_n_action`].
    async fn on_n_action_with(
        &self,
        request: &crate::nservice::NServiceRequest,
        peer: &AssociationInfo,
    ) -> Result<crate::nservice::NServiceResponse> {
        let _ = peer;
        self.on_n_action(request).await
    }

    /// N-CREATE with the peer's association identity.
    ///
    /// Defaults to [`ServiceProvider::on_n_create`].
    async fn on_n_create_with(
        &self,
        request: &crate::nservice::NServiceRequest,
        peer: &AssociationInfo,
    ) -> Result<crate::nservice::NServiceResponse> {
        let _ = peer;
        self.on_n_create(request).await
    }

    /// N-DELETE with the peer's association identity.
    ///
    /// Defaults to [`ServiceProvider::on_n_delete`].
    async fn on_n_delete_with(
        &self,
        request: &crate::nservice::NServiceRequest,
        peer: &AssociationInfo,
    ) -> Result<crate::nservice::NServiceResponse> {
        let _ = peer;
        self.on_n_delete(request).await
    }

    /// Pushed N-EVENT-REPORTs with the peer's association identity.
    ///
    /// Defaults to [`ServiceProvider::on_send_n_event_report`].
    async fn on_send_n_event_report_with(
        &self,
        request: &crate::nservice::NServiceRequest,
        peer: &AssociationInfo,
    ) -> Result<Vec<crate::nservice::NServiceRequest>> {
        let _ = peer;
        self.on_send_n_event_report(request).await
    }
}

/// The built-in Verification SCP: answers C-ECHO with Success.
#[derive(Debug, Clone, Default)]
pub struct VerificationProvider;

#[async_trait]
impl ServiceProvider for VerificationProvider {
    fn supported_sop_classes(&self) -> Vec<String> {
        vec![sop_class::VERIFICATION.to_string()]
    }

    async fn on_c_echo(&self, request: &CEchoRequest) -> Result<CEchoResponse> {
        // accept only the Verification abstract syntax
        if request.affected_sop_class_uid != sop_class::VERIFICATION {
            return Ok(CEchoResponse::failure(
                request,
                status::SOP_CLASS_NOT_SUPPORTED,
            ));
        }
        Ok(CEchoResponse::success(request))
    }
}

/// The built-in Storage SCP: writes every received instance into a directory.
///
/// This is the built-in equivalent of fo-dicom's `SimpleCStoreProvider`: a
/// caller that only wants to archive incoming images builds one and passes it
/// to [`crate::server::DicomServer::bind`], with no boilerplate provider of its
/// own. [`Self::supported_sop_classes`] lists every registered Storage SOP
/// Class, so a peer's storage presentation contexts are all accepted instead
/// of the whole association being rejected for an unlisted class.
#[derive(Debug, Clone)]
pub struct FileStoreProvider {
    directory: std::path::PathBuf,
}

impl FileStoreProvider {
    /// Writes instances into `directory` (created on the first C-STORE).
    pub fn to_dir(directory: impl Into<std::path::PathBuf>) -> Self {
        FileStoreProvider {
            directory: directory.into(),
        }
    }

    /// The directory received instances are written into.
    pub fn directory(&self) -> &std::path::Path {
        &self.directory
    }

    /// Every registered Storage SOP Class UID (computed once).
    pub fn storage_sop_classes() -> &'static [String] {
        static CLASSES: once_cell::sync::Lazy<Vec<String>> = once_cell::sync::Lazy::new(|| {
            radicom::model::uid::Uid::enumerate()
                .into_iter()
                .filter(|uid| uid.storage_category() != radicom::StorageCategory::None)
                .map(|uid| uid.value().to_string())
                .collect()
        });
        &CLASSES
    }
}

/// Reduces a peer-supplied UID to a safe single path component.
fn store_file_name(instance_uid: &str) -> String {
    let cleaned: String = instance_uid
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    // A stem must not end in a dot or a space: Windows silently drops both, so
    // "1.2.3." and "1.2.3" would name the same file.
    let cleaned = cleaned
        .trim_start_matches('.')
        .trim_end_matches(['.', ' '])
        .to_string();
    if cleaned.is_empty() {
        return "instance".to_string();
    }
    // The peer controls this string: `CON` (or `NUL`, `COM1`,...) would open a
    // device instead of a file, so the stem is prefixed to keep it a plain name.
    if is_windows_device_name(&cleaned) {
        return format!("_{cleaned}");
    }
    cleaned
}

/// True when Windows reserves `stem` as a device name.
///
/// The reserved set applies with or without an extension (`CON`, `CON.txt`), so
/// the part before the first dot is what decides.
fn is_windows_device_name(stem: &str) -> bool {
    let base = stem.split('.').next().unwrap_or(stem);
    let upper = base.to_ascii_uppercase();
    if matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL") {
        return true;
    }
    match upper.split_at_checked(3) {
        Some((prefix, digit)) if prefix == "COM" || prefix == "LPT" => {
            digit.len() == 1 && matches!(digit.as_bytes()[0], b'1'..=b'9')
        }
        _ => false,
    }
}

#[async_trait]
impl ServiceProvider for FileStoreProvider {
    fn supported_sop_classes(&self) -> Vec<String> {
        Self::storage_sop_classes().to_vec()
    }

    async fn on_c_store(&self, request: &CStoreRequest) -> Result<CStoreResponse> {
        let directory = self.directory.clone();
        let file = request.file.clone();
        let name = store_file_name(&request.affected_sop_instance_uid);
        // the write is blocking file IO: keep it off the runtime worker
        let written = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            std::fs::create_dir_all(&directory)?;
            let target = directory.join(format!("{name}.dcm"));
            let options = radicom::io::writer::WriteOptions::default();
            // a spooled bare dataset is copied verbatim (no parse → encode
            // round trip); anything else re-encodes through the dataset
            let result = if file.has_spooled_dataset() {
                file.save_received(target, &options)
            } else {
                file.save_with(target, &options)
            };
            result.map_err(|error| std::io::Error::other(error.to_string()))
        })
        .await;
        match written {
            Ok(Ok(())) => Ok(CStoreResponse::success(request)),
            Ok(Err(error)) => Ok(crate::store::failure_response(
                request,
                &NetworkError::Io(error),
            )),
            Err(join_error) => Ok(crate::store::failure_response(
                request,
                &NetworkError::Io(std::io::Error::other(join_error.to_string())),
            )),
        }
    }
}

/// Transfer syntaxes a C-STORE request offers.
///
/// The instance's own syntax plus any additional ones, with Implicit VR LE
/// force-included unless the caller opts out.
pub fn c_store_transfer_syntaxes(
    source_syntax: &str,
    additional: &[String],
    omit_implicit_vr: bool,
) -> Vec<String> {
    let mut out = Vec::with_capacity(additional.len() + 2);
    out.push(source_syntax.to_string());
    for syntax in additional {
        if !out.iter().any(|s| s == syntax) {
            out.push(syntax.clone());
        }
    }
    if !omit_implicit_vr
        && !out
            .iter()
            .any(|s| s == transfer_syntax::IMPLICIT_VR_LITTLE_ENDIAN)
    {
        out.push(transfer_syntax::IMPLICIT_VR_LITTLE_ENDIAN.to_string());
    }
    // a deflated source also offers plain explicit VR LE
    if source_syntax == transfer_syntax::DEFLATED_EXPLICIT_VR_LITTLE_ENDIAN
        && !out
            .iter()
            .any(|s| s == transfer_syntax::EXPLICIT_VR_LITTLE_ENDIAN)
    {
        out.push(transfer_syntax::EXPLICIT_VR_LITTLE_ENDIAN.to_string());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use radicom::model::dataset::Dataset;
    use radicom::model::tag::Tag;
    use radicom::model::transfer_syntax::syntaxes;
    use radicom::model::vr::Vr;

    fn sample_file() -> DicomFile {
        let mut dataset = Dataset::new();
        dataset.insert_str(Tag::SOP_CLASS_UID, Vr::Ui, "1.2.840.10008.5.1.4.1.1.7");
        dataset.insert_str(Tag::SOP_INSTANCE_UID, Vr::Ui, "1.2.3.4.5");
        dataset.set_transfer_syntax(syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone());
        DicomFile::from_dataset(dataset)
    }

    #[test]
    fn echo_request_round_trips_through_a_command() {
        let request = CEchoRequest {
            message_id: 3,
            affected_sop_class_uid: sop_class::VERIFICATION.to_string(),
        };
        let command = request.to_command();
        assert_eq!(command.field, CommandField::CEchoRq);
        assert_eq!(CEchoRequest::from_command(&command).unwrap(), request);
    }

    #[test]
    fn echo_response_round_trips_through_a_command() {
        let request = CEchoRequest {
            message_id: 3,
            affected_sop_class_uid: sop_class::VERIFICATION.to_string(),
        };
        let response = CEchoResponse::success(&request);
        let command = response.to_command();
        assert_eq!(command.field, CommandField::CEchoRsp);
        assert_eq!(command.message_id_being_responded_to, Some(3));
        assert!(command.no_dataset, "a C-ECHO response carries no dataset");
        assert_eq!(CEchoResponse::from_command(&command).unwrap(), response);
    }

    #[test]
    fn echo_response_without_a_status_is_a_typed_protocol_fault() {
        // A10 (PS3.7 Table 9.3-4 / Annex C): the verification result travels in
        // Status only, so a response without it must not be read as a failed
        // verification. The error names the response and its message id.
        let request = CEchoRequest {
            message_id: 3,
            affected_sop_class_uid: sop_class::VERIFICATION.to_string(),
        };
        let mut command = CEchoResponse::success(&request).to_command();
        command.status = None;
        let error = CEchoResponse::from_command(&command).unwrap_err();
        assert!(
            matches!(error, NetworkError::MissingStatus { message_id: 3, .. }),
            "got {error:?}"
        );
        assert!(error.to_string().contains("C-ECHO"), "got {error}");
        assert!(error.to_string().contains("Status"), "got {error}");
    }

    #[test]
    fn wrong_command_fields_are_rejected() {
        let command = Command::request(CommandField::CFindRq, 1);
        assert!(CEchoRequest::from_command(&command).is_err());
        assert!(CEchoResponse::from_command(&command).is_err());
        assert!(CStoreResponse::from_command(&command).is_err());
    }

    #[tokio::test]
    async fn verification_provider_accepts_verification_only() {
        let provider = VerificationProvider;
        assert_eq!(
            provider.supported_sop_classes(),
            vec![sop_class::VERIFICATION.to_string()]
        );

        let request = CEchoRequest {
            message_id: 1,
            affected_sop_class_uid: sop_class::VERIFICATION.to_string(),
        };
        let response = provider.on_c_echo(&request).await.unwrap();
        assert_eq!(response.status, status::SUCCESS);
        assert_eq!(response.state(), StatusState::Success);

        let wrong = CEchoRequest {
            message_id: 2,
            affected_sop_class_uid: "9.9.9".to_string(),
        };
        let response = provider.on_c_echo(&wrong).await.unwrap();
        assert_eq!(response.status, status::SOP_CLASS_NOT_SUPPORTED);
        assert_eq!(response.state(), StatusState::Failure);
    }

    #[tokio::test]
    async fn verification_provider_does_not_implement_c_store() {
        let provider = VerificationProvider;
        let request = CStoreRequest {
            message_id: 1,
            affected_sop_class_uid: "1.2.840.10008.5.1.4.1.1.7".into(),
            affected_sop_instance_uid: "1.2.3".into(),
            priority: crate::dimse::Priority::High,
            file: sample_file(),
            move_originator_ae_title: None,
            move_originator_message_id: None,
        };
        assert!(
            provider.on_c_store(&request).await.is_err(),
            "C-STORE is not part of Verification"
        );
    }

    #[test]
    fn c_store_request_carries_the_move_originator() {
        let request = CStoreRequest {
            message_id: 9,
            affected_sop_class_uid: "1.2.840.10008.5.1.4.1.1.7".into(),
            affected_sop_instance_uid: "1.2.3".into(),
            priority: crate::dimse::Priority::Medium,
            file: sample_file(),
            move_originator_ae_title: Some("ORIGIN".into()),
            move_originator_message_id: Some(42),
        };
        let command = request.to_command();
        assert_eq!(command.move_originator_ae_title.as_deref(), Some("ORIGIN"));
        assert_eq!(command.move_originator_message_id, Some(42));
        assert_eq!(command.priority, crate::dimse::Priority::Medium);
        assert!(!command.no_dataset, "a C-STORE request carries a dataset");
    }

    #[test]
    fn c_store_response_round_trips_and_truncates_comments() {
        let request = CStoreRequest {
            message_id: 4,
            affected_sop_class_uid: "1.2.840.10008.5.1.4.1.1.7".into(),
            affected_sop_instance_uid: "1.2.3".into(),
            priority: crate::dimse::Priority::High,
            file: sample_file(),
            move_originator_ae_title: None,
            move_originator_message_id: None,
        };
        let ok = CStoreResponse::success(&request);
        assert_eq!(CStoreResponse::from_command(&ok.to_command()).unwrap(), ok);

        let failed = CStoreResponse::failure(&request, status::STORAGE_FAILURE, "x".repeat(200));
        let comment = failed.error_comment.as_deref().unwrap();
        assert_eq!(comment.len(), 64, "error comments are truncated to LO");
        assert_eq!(failed.state(), StatusState::Failure);
    }

    #[test]
    fn malformed_c_store_response_fields_are_rejected() {
        let mut command = Command::request(CommandField::CStoreRsp, 1);
        command.message_id_being_responded_to = Some(1);
        command.status = Some(status::SUCCESS);
        command.affected_sop_class_uid = Some("1.2.3".into());
        command.affected_sop_instance_uid = Some("1.2.3.4".into());
        assert!(CStoreResponse::from_command(&command).is_ok());

        command.message_id_being_responded_to = None;
        assert!(CStoreResponse::from_command(&command).is_err());
        command.message_id_being_responded_to = Some(1);
        command.status = None;
        // A10: a missing Status is a typed, request-scoped fault naming the
        // response — not a stored instance that failed.
        let error = CStoreResponse::from_command(&command).unwrap_err();
        assert!(
            matches!(error, NetworkError::MissingStatus { message_id: 1, .. }),
            "got {error:?}"
        );
        assert!(
            error.to_string().contains("C-STORE response"),
            "got {error}"
        );
        assert!(error.to_string().contains("Status"), "got {error}");
        command.status = Some(status::SUCCESS);
        command.affected_sop_class_uid = None;
        assert!(CStoreResponse::from_command(&command)
            .unwrap()
            .affected_sop_class_uid
            .is_empty());
        command.affected_sop_class_uid = Some("1.2.3".into());
        command.affected_sop_instance_uid = None;
        assert!(CStoreResponse::from_command(&command)
            .unwrap()
            .affected_sop_instance_uid
            .is_empty());
    }

    #[test]
    fn c_store_offers_the_source_syntax_plus_implicit() {
        let syntaxes =
            c_store_transfer_syntaxes(transfer_syntax::EXPLICIT_VR_LITTLE_ENDIAN, &[], false);
        assert_eq!(
            syntaxes,
            vec![
                transfer_syntax::EXPLICIT_VR_LITTLE_ENDIAN.to_string(),
                transfer_syntax::IMPLICIT_VR_LITTLE_ENDIAN.to_string()
            ]
        );
    }

    #[test]
    fn c_store_can_omit_implicit_vr() {
        let syntaxes =
            c_store_transfer_syntaxes(transfer_syntax::EXPLICIT_VR_LITTLE_ENDIAN, &[], true);
        assert_eq!(
            syntaxes,
            vec![transfer_syntax::EXPLICIT_VR_LITTLE_ENDIAN.to_string()]
        );
    }

    #[test]
    fn deflated_sources_also_offer_explicit_vr_le() {
        let syntaxes = c_store_transfer_syntaxes(
            transfer_syntax::DEFLATED_EXPLICIT_VR_LITTLE_ENDIAN,
            &[],
            false,
        );
        assert!(syntaxes.contains(&transfer_syntax::EXPLICIT_VR_LITTLE_ENDIAN.to_string()));
        assert_eq!(
            syntaxes[0],
            transfer_syntax::DEFLATED_EXPLICIT_VR_LITTLE_ENDIAN,
            "own syntax first"
        );
    }

    #[test]
    fn additional_syntaxes_are_deduplicated() {
        let additional = vec![transfer_syntax::EXPLICIT_VR_LITTLE_ENDIAN.to_string()];
        let syntaxes = c_store_transfer_syntaxes(
            transfer_syntax::EXPLICIT_VR_LITTLE_ENDIAN,
            &additional,
            false,
        );
        assert_eq!(
            syntaxes
                .iter()
                .filter(|s| *s == transfer_syntax::EXPLICIT_VR_LITTLE_ENDIAN)
                .count(),
            1,
            "no duplicates"
        );
    }

    /// A provider that implements only the required method: every optional
    /// service falls back to its refusing default.
    struct RefusingProvider;

    #[async_trait::async_trait]
    impl ServiceProvider for RefusingProvider {
        fn supported_sop_classes(&self) -> Vec<String> {
            Vec::new()
        }
    }

    #[tokio::test]
    async fn the_default_provider_methods_refuse_cleanly() {
        use futures::StreamExt;
        let provider = RefusingProvider;

        let echo = CEchoRequest {
            message_id: 1,
            affected_sop_class_uid: "1.2.840.10008.1.1".to_string(),
        };
        assert!(provider.on_c_echo(&echo).await.is_err());

        let mut dataset = Dataset::new();
        dataset.insert_str(Tag::SOP_CLASS_UID, Vr::Ui, "1.2.840.10008.5.1.4.1.1.7");
        dataset.insert_str(Tag::SOP_INSTANCE_UID, Vr::Ui, "1.2.3.4");
        dataset.set_transfer_syntax(syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone());
        let store = CStoreRequest {
            message_id: 1,
            affected_sop_class_uid: "1.2.840.10008.5.1.4.1.1.7".to_string(),
            affected_sop_instance_uid: "1.2.3.4".to_string(),
            priority: crate::dimse::Priority::Medium,
            file: radicom::io::file::DicomFile::from_dataset(dataset),
            move_originator_ae_title: None,
            move_originator_message_id: None,
        };
        assert_eq!(store.instance_uid(), "1.2.3.4");
        // NET-27: a request built without the command UID falls back to the
        // dataset, and an empty one stays empty
        let mut without_uid = store.clone();
        without_uid.affected_sop_instance_uid = String::new();
        assert_eq!(without_uid.instance_uid(), "1.2.3.4");
        let mut empty = without_uid.clone();
        empty.file.dataset.remove(Tag::SOP_INSTANCE_UID);
        assert_eq!(empty.instance_uid(), "");
        assert!(provider.on_c_store(&store).await.is_err());

        let find = crate::cfind::CFindRequest::study_query(1);
        assert!(provider
            .on_c_find(&find)
            .next()
            .await
            .expect("one refusing item")
            .is_err());

        let c_move = crate::cmove::CMoveRequest::study("1.2.3", "DEST", 1);
        assert!(provider
            .on_c_move(&c_move)
            .next()
            .await
            .expect("one refusing item")
            .is_err());

        let get = crate::cget::CGetRequest::study("1.2.3", 1);
        assert!(provider
            .on_c_get(&get)
            .next()
            .await
            .expect("one refusing item")
            .is_err());

        for field in [
            CommandField::NEventReportRq,
            CommandField::NGetRq,
            CommandField::NSetRq,
            CommandField::NActionRq,
            CommandField::NCreateRq,
            CommandField::NDeleteRq,
        ] {
            let request = crate::nservice::NServiceRequest::new(field, 1);
            let response = match field {
                CommandField::NEventReportRq => provider.on_n_event_report(&request).await,
                CommandField::NGetRq => provider.on_n_get(&request).await,
                CommandField::NSetRq => provider.on_n_set(&request).await,
                CommandField::NActionRq => provider.on_n_action(&request).await,
                CommandField::NCreateRq => provider.on_n_create(&request).await,
                _ => provider.on_n_delete(&request).await,
            };
            assert!(response.is_err(), "{field:?} must be refused");
        }
    }

    #[test]
    fn file_store_provider_lists_storage_classes_and_sanitizes_names() {
        let classes = FileStoreProvider::storage_sop_classes();
        assert!(
            classes.iter().any(|c| c == radicom::uids::CT_IMAGE_STORAGE),
            "the built-in provider accepts CT Storage"
        );
        assert!(
            !classes.iter().any(|c| c == sop_class::VERIFICATION),
            "Verification is not a Storage SOP Class"
        );
        assert_eq!(store_file_name("1.2.3.4"), "1.2.3.4");
        assert_eq!(store_file_name("../../etc/passwd"), "_.._etc_passwd");
        assert_eq!(store_file_name("..."), "instance");
    }

    #[test]
    fn file_store_provider_never_names_a_windows_device() {
        // The UID is peer-controlled: "CON" would open the console device, not a
        // file, so the stem is prefixed. "CONSOLE" is an ordinary name.
        for (uid, expected) in [
            ("CON", "_CON"),
            ("nul", "_nul"),
            ("COM1", "_COM1"),
            ("LPT9", "_LPT9"),
            ("CONSOLE", "CONSOLE"),
            ("1.2.3.4", "1.2.3.4"),
            // Windows reserves the device name with any extension too
            ("NUL.1.2.3", "_NUL.1.2.3"),
        ] {
            assert_eq!(store_file_name(uid), expected, "for {uid}");
        }
        assert_eq!(
            store_file_name("1.2.3.4."),
            "1.2.3.4",
            "a trailing dot is stripped, not carried into the file name"
        );
        assert_eq!(store_file_name("CON."), "_CON");
    }

    #[tokio::test]
    async fn file_store_provider_writes_the_instance_to_disk() {
        let dir = std::env::temp_dir().join(format!(
            "radicom-filestore-{}-{}",
            std::process::id(),
            radicom::model::uid::Uid::generate().value()
        ));
        let provider = FileStoreProvider::to_dir(dir.clone());
        assert_eq!(provider.directory(), dir.as_path());
        assert!(
            <FileStoreProvider as ServiceProvider>::supported_sop_classes(&provider)
                .iter()
                .any(|c| c == radicom::uids::CT_IMAGE_STORAGE),
            "the trait method advertises Storage classes"
        );
        let request = CStoreRequest {
            message_id: 1,
            affected_sop_class_uid: "1.2.840.10008.5.1.4.1.1.7".to_string(),
            affected_sop_instance_uid: "1.2.3.4.5".to_string(),
            priority: crate::dimse::Priority::Medium,
            file: sample_file(),
            move_originator_ae_title: None,
            move_originator_message_id: None,
        };
        let response = provider.on_c_store(&request).await.unwrap();
        assert_eq!(response.status, status::SUCCESS);
        let saved = dir.join("1.2.3.4.5.dcm");
        assert!(
            saved.exists(),
            "the instance was written to {}",
            saved.display()
        );
        let reopened = radicom::io::file::DicomFile::open(&saved).unwrap();
        assert_eq!(
            reopened
                .dataset
                .try_get_str(Tag::SOP_INSTANCE_UID)
                .as_deref(),
            Some("1.2.3.4.5")
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn file_store_provider_writes_a_spooled_instance() {
        use crate::pdu::PresentationContext;
        use crate::server::{Association, ClientOptions, DicomServer, ServerOptions};
        use std::sync::Arc;

        // the default 1 MiB receive threshold forces a spool, so the provider
        // gets a bare-dataset spool and is expected to take the save_received
        // branch. The byte-for-byte copy is pinned by the core save_received
        // tests; this covers the provider integration and the reopened file.
        let dir = std::env::temp_dir().join(format!(
            "radicom-filestore-spool-{}-{}",
            std::process::id(),
            radicom::model::uid::Uid::generate().value()
        ));
        let server = DicomServer::bind(
            "127.0.0.1:0",
            Arc::new(FileStoreProvider::to_dir(dir.clone())),
            ServerOptions::default(),
        )
        .await
        .unwrap();
        let addr = server.local_addr();
        let handle = tokio::spawn(async move { server.accept_one().await });

        let mut dataset = Dataset::new();
        dataset.insert_str(Tag::SOP_CLASS_UID, Vr::Ui, "1.2.840.10008.5.1.4.1.1.7");
        dataset.insert_str(Tag::SOP_INSTANCE_UID, Vr::Ui, "1.2.3.4.5.6.7");
        dataset.insert_str(Tag::PATIENT_NAME, Vr::Pn, "Doe^John");
        dataset.insert_value(Tag::ROWS, 1u16);
        dataset.insert_value(Tag::COLUMNS, 1u16);
        dataset.insert_value(Tag::SAMPLES_PER_PIXEL, 1u16);
        dataset.insert_value(Tag::BITS_ALLOCATED, 8u16);
        dataset.insert_value(Tag::BITS_STORED, 8u16);
        dataset.insert_value(Tag::HIGH_BIT, 7u16);
        dataset.insert_value(Tag::PIXEL_REPRESENTATION, 0u16);
        dataset.insert_str(Tag::PHOTOMETRIC_INTERPRETATION, Vr::Cs, "MONOCHROME2");
        dataset.insert_value_with_vr(
            Tag::PIXEL_DATA,
            Vr::Ob,
            (0..1024 * 1024 + 2)
                .map(|i| (i % 251) as u8)
                .collect::<Vec<u8>>(),
        );
        dataset.set_transfer_syntax(syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone());
        let file = DicomFile::from_dataset(dataset);

        let mut association = Association::open(
            addr,
            "SCU",
            "SCP",
            vec![PresentationContext::new(
                3,
                "1.2.840.10008.5.1.4.1.1.7",
                vec![transfer_syntax::EXPLICIT_VR_LITTLE_ENDIAN.to_string()],
            )],
            ClientOptions::default(),
        )
        .await
        .unwrap();
        let response = association.send_c_store(&file).await.unwrap();
        assert_eq!(response.status, status::SUCCESS);
        association.release().await.unwrap();
        handle.await.unwrap().unwrap();

        let saved = dir.join("1.2.3.4.5.6.7.dcm");
        let reopened = DicomFile::open(&saved).unwrap();
        assert_eq!(
            reopened.dataset.transfer_syntax().uid(),
            transfer_syntax::EXPLICIT_VR_LITTLE_ENDIAN
        );
        assert_eq!(
            reopened.dataset, file.dataset,
            "the saved dataset equals the dataset as sent"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn file_store_provider_reports_a_write_failure_without_dropping_the_association() {
        // a path that cannot be created as a directory (an existing file)
        let file_path = std::env::temp_dir().join(format!(
            "radicom-filestore-file-{}-{}",
            std::process::id(),
            radicom::model::uid::Uid::generate().value()
        ));
        std::fs::write(&file_path, b"x").unwrap();
        let provider = FileStoreProvider::to_dir(file_path.join("sub"));
        let request = CStoreRequest {
            message_id: 1,
            affected_sop_class_uid: "1.2.840.10008.5.1.4.1.1.7".to_string(),
            affected_sop_instance_uid: "1.2.3.4.5".to_string(),
            priority: crate::dimse::Priority::Medium,
            file: sample_file(),
            move_originator_ae_title: None,
            move_originator_message_id: None,
        };
        let response = provider.on_c_store(&request).await.unwrap();
        assert_ne!(response.status, status::SUCCESS);
        std::fs::remove_file(&file_path).ok();
    }

    #[test]
    fn c_store_transfer_syntaxes_append_new_offers_once() {
        let source = transfer_syntax::EXPLICIT_VR_LITTLE_ENDIAN;
        let additional = vec![
            transfer_syntax::EXPLICIT_VR_BIG_ENDIAN.to_string(),
            // a duplicate of the source and of the previous entry is skipped
            source.to_string(),
            transfer_syntax::EXPLICIT_VR_BIG_ENDIAN.to_string(),
        ];
        let offered = c_store_transfer_syntaxes(source, &additional, false);
        assert_eq!(offered[0], source);
        assert_eq!(
            offered
                .iter()
                .filter(|s| s.as_str() == transfer_syntax::EXPLICIT_VR_BIG_ENDIAN)
                .count(),
            1,
            "a repeated additional syntax is offered once"
        );
        assert!(
            offered
                .iter()
                .any(|s| s == transfer_syntax::IMPLICIT_VR_LITTLE_ENDIAN),
            "implicit VR stays in the offer"
        );
    }
}
