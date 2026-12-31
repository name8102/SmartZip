use std::path::PathBuf;

/// Convenient result alias for SmartZip core operations.
pub type Result<T> = std::result::Result<T, SmartZipError>;

/// Domain errors shared by the CLI, GUI, and backend crates.
#[derive(Debug, thiserror::Error)]
pub enum SmartZipError {
    #[error("I/O error at {path:?}: {source}")]
    Io {
        path: Option<PathBuf>,
        #[source]
        source: std::io::Error,
    },

    #[error("unsupported archive format for {path}")]
    UnsupportedFormat {
        path: PathBuf,
        format: Option<String>,
    },

    #[error("backend {backend} does not support container {container:?} for {path}")]
    UnsupportedContainer {
        backend: String,
        path: PathBuf,
        container: Option<String>,
    },

    #[error("backend {backend} does not support codec {codec:?} for {path}")]
    UnsupportedCodec {
        backend: String,
        path: PathBuf,
        codec: Option<String>,
    },

    #[error("password required for {path}")]
    PasswordRequired { path: PathBuf },

    #[error(
        "wrong password or damaged encrypted data for {path}; test could not distinguish them"
    )]
    PasswordIndeterminate { path: PathBuf },

    #[error("wrong password for {path}")]
    WrongPassword { path: PathBuf },

    #[error(
        "password attempts exhausted for {path:?} after {attempts} password attempt(s); last diagnostic: {diagnostic}"
    )]
    PasswordAttemptsExhausted {
        path: PathBuf,
        attempts: usize,
        diagnostic: String,
    },

    #[error("incomplete archive volumes for {path}: {detail}; supply the missing parts in order or use recovery")]
    IncompleteVolumes { path: PathBuf, detail: String },

    #[error("ambiguous archive volumes for {path}: {detail}; select the parts in order")]
    AmbiguousVolumes { path: PathBuf, detail: String },

    #[error("corrupted archive {path}: {detail}")]
    CorruptedArchive { path: PathBuf, detail: String },

    #[error("unsafe archive entry path: {entry}")]
    UnsafeArchivePath { entry: String },

    #[error("archive backend unavailable: {backend}")]
    BackendUnavailable { backend: String },

    #[error("archive backend {backend} failed with exit code {exit_code:?}: {stderr}")]
    BackendFailed {
        backend: String,
        exit_code: Option<i32>,
        stderr: String,
    },

    #[error("archive backend {backend} protocol error: {detail}")]
    BackendProtocolError { backend: String, detail: String },

    #[error("the catalog or selected payload has changed; reopen the source")]
    StaleCatalog,

    #[error("choose one of the discovered payloads before selecting members")]
    PayloadRequired { payloads: Vec<crate::PayloadRef> },

    #[error("filename interpretation requires a decision")]
    NameDecisionRequired,

    #[error("incompatible SmartZip protocol")]
    IncompatibleProtocol,

    #[error("ambiguous embedded archives at {path:?}: {count} findings")]
    EmbeddedArchiveAmbiguous { path: PathBuf, count: usize },

    #[error("embedded archive at {path:?} offset {offset} not extractable: {detail}")]
    EmbeddedArchiveDetectedButNotExtractable {
        path: PathBuf,
        offset: u64,
        detail: String,
    },

    #[error("failed to carve embedded archive at {path:?} offset {offset}: {detail}")]
    EmbeddedArchiveCarveFailed {
        path: PathBuf,
        offset: u64,
        detail: String,
    },

    #[error("large file scan requires confirmation: {path:?} ({file_size} bytes, threshold {threshold})")]
    LargeEmbeddedScanRequiresConfirmation {
        path: PathBuf,
        file_size: u64,
        threshold: u64,
    },

    #[error("extraction resource limit: {detail}")]
    ResourceLimit { detail: String },

    #[error("operation cancelled")]
    Cancelled,
}

impl SmartZipError {
    pub fn category(&self) -> &'static str {
        match self {
            Self::StaleCatalog => "stale_catalog",
            Self::PayloadRequired { .. } | Self::EmbeddedArchiveAmbiguous { .. } => {
                "ambiguous_payload"
            }
            Self::NameDecisionRequired => "needs_name_decision",
            Self::IncompatibleProtocol => "protocol_mismatch",
            Self::Io { source, .. } => io_category(source),
            Self::UnsupportedCodec { .. } => "unsupported_method",
            Self::UnsupportedFormat { .. } | Self::UnsupportedContainer { .. } => {
                "unsupported_format"
            }
            Self::PasswordRequired { .. } => "password_required",
            Self::WrongPassword { .. } => "wrong_password",
            Self::PasswordIndeterminate { .. } | Self::PasswordAttemptsExhausted { .. } => {
                "password_indeterminate"
            }
            Self::UnsafeArchivePath { .. } => "unsafe_path",
            Self::CorruptedArchive { .. } => "corrupt_archive",
            Self::IncompleteVolumes { .. } => "incomplete_volumes",
            Self::AmbiguousVolumes { .. } => "ambiguous_volumes",
            Self::ResourceLimit { .. } => "resource_limit",
            Self::Cancelled => "cancelled",
            Self::BackendProtocolError { .. } => "backend_protocol",
            Self::BackendUnavailable { .. } => "backend_unavailable",
            _ => "backend_error",
        }
    }

    pub fn io(path: impl Into<Option<PathBuf>>, source: std::io::Error) -> Self {
        Self::Io {
            path: path.into(),
            source,
        }
    }
}

/// Categorize real filesystem errors; do not infer from a localized message.
pub fn io_category(error: &std::io::Error) -> &'static str {
    if let Some(domain) = error
        .get_ref()
        .and_then(|e| e.downcast_ref::<SmartZipError>())
    {
        return domain.category();
    }
    let code = error.raw_os_error();
    #[cfg(unix)]
    if code == Some(libc::ENAMETOOLONG) {
        return "name_too_long";
    }
    #[cfg(windows)]
    if code == Some(206) {
        return "name_too_long";
    }
    match error.kind() {
        std::io::ErrorKind::PermissionDenied => "permission_denied",
        std::io::ErrorKind::StorageFull => "no_space",
        std::io::ErrorKind::AlreadyExists => "output_conflict",
        _ => "io",
    }
}
