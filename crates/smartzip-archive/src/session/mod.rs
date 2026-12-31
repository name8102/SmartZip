//! A catalog and its live decoder. A session is scoped to one source version and
//! one authorization, independent of GUI windows, databases and network clients.
mod ranges;
mod staging;
pub use staging::{MemberIssue, MemberProblem, StageControl, StagedMember, VerifiedBatch};

use crate::{
    ArchiveAdapter, ArchiveEntry, ArchiveListing, EntryKind, EntryRef, ListRequest,
    SevenZipBackend, SevenZipLocator,
};
use smartzip_core::{
    ArchiveFormat, ArchiveInput, EncodingMode, Result, SmartZipError, TaskExecutionContext,
};
use std::{
    path::Path,
    sync::{
        atomic::{AtomicU64, Ordering::Relaxed},
        Arc,
    },
};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

pub const MAX_RANGE: usize = 8 * 1024 * 1024;
pub const DEFAULT_BYTE_LIMIT: u64 = 8 * 1024 * 1024 * 1024;

/// The input is explicit. Hosts handling remote paths must construct the
/// volume map from authorized objects, never discover siblings by filename.
#[derive(Clone)]
pub struct OpenOptions {
    pub input: ArchiveInput,
    pub format: Option<ArchiveFormat>,
    pub encoding: EncodingMode,
    pub password: Option<String>,
    pub byte_limit: u64,
}

impl OpenOptions {
    pub fn new(input: ArchiveInput) -> Self {
        Self {
            input,
            format: None,
            encoding: EncodingMode::PerMember(Default::default()),
            password: None,
            byte_limit: DEFAULT_BYTE_LIMIT,
        }
    }

    /// Local desktop entry point; discovers adjacent volumes.
    pub fn local(path: &Path) -> Result<Self> {
        crate::volumes::ordered::local(path).map(Self::new)
    }

    /// Use only these authorized files. Standard names are ordered by disk;
    /// renamed files must be supplied from the first physical part to the last.
    pub fn authorized(paths: Vec<std::path::PathBuf>) -> Result<Self> {
        crate::volumes::ordered::authorized(paths).map(Self::new)
    }
}

#[derive(Debug, Default)]
pub(crate) struct Counters {
    spawns: AtomicU64,
    opens: AtomicU64,
    received: AtomicU64,
    source: AtomicU64,
    decodes: AtomicU64,
    tests: AtomicU64,
    hits: AtomicU64,
    direct: AtomicU64,
    disk: AtomicU64,
}

impl Counters {
    pub(crate) fn opened(&self) {
        self.opens.fetch_add(1, Relaxed);
    }
    pub(crate) fn spawned(&self) {
        self.spawns.fetch_add(1, Relaxed);
    }
    pub(crate) fn completed(&self, read: u64, decode: bool, verify: bool) {
        self.source.fetch_add(read, Relaxed);
        self.decodes.fetch_add(u64::from(decode), Relaxed);
        self.tests.fetch_add(u64::from(verify), Relaxed);
    }
    pub(crate) fn received(&self, bytes: usize) {
        self.received.fetch_add(bytes as u64, Relaxed);
    }
}

#[derive(Debug, Clone, Copy, serde::Serialize)]
pub struct SessionMetrics {
    pub workers_started: u64,
    pub catalogs_opened: u64,
    /// Reads on the worker's logical source stream for completed operations.
    /// Excludes optional metadata readers and separately opened RAR volumes.
    pub worker_source_bytes: u64,
    pub decode_calls: u64,
    pub test_calls: u64,
    /// Bytes delivered by the decoder, not a measure of internal solid-block work.
    pub decoded_bytes: u64,
    pub cache_hits: u64,
    pub direct_bytes: u64,
    pub temporary_bytes_written: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AccessCost {
    /// A stored member with matching ZIP local and central metadata.
    Direct,
    /// Decode once into a bounded memory cache.
    Memory,
    /// Decode into private storage and serve subsequent ranges from it.
    Materialize,
}

#[derive(Debug)]
pub struct Chunk {
    pub bytes: Vec<u8>,
    /// The whole member, not just this byte range, passed the handler's checks.
    pub verified: bool,
    pub eof: bool,
}

pub struct ArchiveSession {
    options: OpenOptions,
    listing: Arc<ArchiveListing>,
    catalog_id: String,
    backend: SevenZipBackend,
    context: TaskExecutionContext,
    cache: Arc<Mutex<ranges::Cache>>,
    names: Arc<std::sync::OnceLock<Arc<crate::zip_names::NameCatalog>>>,
}

impl std::fmt::Debug for ArchiveSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ArchiveSession")
            .field("catalog_id", &self.catalog_id)
            .field("members", &self.listing.entries.len())
            .finish_non_exhaustive()
    }
}

fn changed() -> SmartZipError {
    SmartZipError::BackendProtocolError {
        backend: "session".into(),
        detail: "archive source changed; reopen the catalog".into(),
    }
}
fn limit(detail: &str) -> SmartZipError {
    SmartZipError::ResourceLimit {
        detail: detail.into(),
    }
}
fn invalid_member(index: u32) -> SmartZipError {
    SmartZipError::UnsafeArchivePath {
        entry: format!("member #{index}"),
    }
}
fn cancelled(cancel: &CancellationToken) -> Result<()> {
    if cancel.is_cancelled() {
        Err(SmartZipError::Cancelled)
    } else {
        Ok(())
    }
}

/// Native per-member codes from the same verification pass. Only a fully
/// successful verdict covers *all* requested members, including stream errors
/// and aggregate checksums; missing result entries never imply success.
#[derive(Debug)]
pub struct SelectionVerification {
    pub verdict: Result<()>,
    pub items: Vec<(u32, i32)>,
}

impl ArchiveSession {
    pub async fn open(options: OpenOptions, cancel: CancellationToken) -> Result<Self> {
        let backend = SevenZipBackend::locate(&SevenZipLocator::default())?;
        Self::open_with(backend, options, cancel).await
    }

    pub async fn open_with(
        backend: SevenZipBackend,
        options: OpenOptions,
        cancel: CancellationToken,
    ) -> Result<Self> {
        cancelled(&cancel)?;
        let backend = backend.isolate(None);
        let context = TaskExecutionContext::detached().with_archive_input(options.input.clone());
        let id = crate::source::catalog_id(&options.input, backend.library())
            .map_err(|e| SmartZipError::io(Some(options.input.path.clone()), e))?;
        let listing = backend
            .list_with_context(
                ListRequest {
                    names: None,
                    archive: options.input.path.clone(),
                    format: options.format.clone(),
                    password: options.password.clone(),
                    encoding: options.encoding.clone(),
                },
                Arc::new(context.clone().with_cancellation(cancel)),
            )
            .await?;
        Self::bind(options, backend, context, listing, id)
    }

    /// Adopt the engine's already listed catalog. No directory is re-read.
    fn bind(
        options: OpenOptions,
        backend: SevenZipBackend,
        context: TaskExecutionContext,
        listing: ArchiveListing,
        catalog_id: String,
    ) -> Result<Self> {
        if listing.entries.iter().enumerate().any(|(position, e)| {
            e.native.as_ref().is_none_or(|n| {
                n.reference.catalog_id != catalog_id || n.reference.index as usize != position
            })
        }) {
            return Err(changed());
        }
        let mut context = context.with_archive_input(options.input.clone());
        if listing.header_password_verified {
            if let Some(key) = options.password.as_deref() {
                context = context.with_header_password(Arc::from(key));
            }
        }
        let names = std::sync::OnceLock::new();
        if let Some(catalog) = backend.name_catalog(context.task_id(), &catalog_id) {
            let _ = names.set(catalog);
        }
        let session = Self {
            options,
            listing: Arc::new(listing),
            catalog_id,
            backend,
            context,
            cache: Default::default(),
            names: Arc::new(names),
        };
        session.validate()?;
        Ok(session)
    }

    /// A data password may differ from the header password. Never reuse
    /// plaintext or an open handler across a change in authorization.
    pub fn with_data_password(&self, password: String) -> Result<Self> {
        self.validate()?;
        let mut options = self.options.clone();
        options.password = Some(password);
        let mut context =
            TaskExecutionContext::detached().with_archive_input(options.input.clone());
        if let Some(key) = self.context.header_password() {
            context = context.with_header_password(Arc::from(key));
        }
        Ok(Self {
            options,
            listing: self.listing.clone(),
            catalog_id: self.catalog_id.clone(),
            backend: self.backend.isolate(None),
            context,
            cache: Default::default(),
            names: Default::default(),
        })
    }

    /// Read ZIP metadata once on demand using this session's authorized
    /// volumes, offset and length. No content or decoder is opened here.
    pub fn name_catalog(&self) -> Result<Arc<crate::zip_names::NameCatalog>> {
        self.validate()?;
        if self.listing.format != Some(ArchiveFormat::Zip) {
            return Err(SmartZipError::UnsupportedContainer {
                backend: "zip-names".into(),
                container: None,
                path: self.options.input.path.clone(),
            });
        }
        if let Some(names) = self.names.get() {
            return Ok(names.clone());
        }
        let catalog = crate::zip_names::NameCatalog::open(self.input())?;
        if catalog.len() != self.listing.entries.len() {
            return Err(changed());
        }
        self.validate()?;
        Ok(self.names.get_or_init(|| Arc::new(catalog)).clone())
    }

    pub fn name_rules(&self) -> smartzip_core::NameRules {
        match &self.options.encoding {
            EncodingMode::PerMember(rules) => rules.clone(),
            EncodingMode::Override(codec) => smartzip_core::NameRules {
                default: Some(codec.clone()),
                ..Default::default()
            },
            EncodingMode::Auto => Default::default(),
        }
    }

    /// Change only the view. Index-scoped content caches, access rights and
    /// validated identities stay the same; the original view remains usable.
    pub fn with_name_rules(&self, rules: smartzip_core::NameRules) -> Result<Self> {
        let catalog = self.name_catalog()?;
        catalog.check(&rules)?;
        let previous = self.name_rules();
        let mut listing = (*self.listing).clone();
        let mut apply = |index: u32| -> Result<()> {
            listing
                .entries
                .rename(index as usize, catalog.name(index, &rules)?.into());
            Ok(())
        };
        if self.options.encoding == EncodingMode::Auto || previous.default != rules.default {
            // Switching from the backend's native view or replacing the global
            // codec can affect all records, including those without overrides.
            for index in 0..catalog.len() as u32 {
                apply(index)?;
            }
        } else {
            for (&index, rule) in &rules.overrides {
                if previous.overrides.get(&index) != Some(rule) {
                    apply(index)?;
                }
            }
            for &index in previous.overrides.keys() {
                if !rules.overrides.contains_key(&index) {
                    apply(index)?;
                }
            }
        }
        let mut options = self.options.clone();
        options.encoding = EncodingMode::PerMember(rules);
        self.validate()?;
        Ok(Self {
            options,
            listing: Arc::new(listing),
            catalog_id: self.catalog_id.clone(),
            backend: self.backend.clone(),
            context: self.context.clone(),
            names: self.names.clone(),
            cache: self.cache.clone(),
        })
    }

    /// Only a whole, stable source is eligible for writing. In particular an
    /// embedded archive must never replace its carrier.
    pub fn write_source(&self) -> Result<crate::write::Source> {
        self.validate()?;
        let input = &self.options.input;
        // The detector may give a ZIP's exact physical bounds even when
        // they cover the whole file. Never grant write access to a slice.
        if input.offset != 0
            || self
                .listing
                .physical
                .offset
                .is_some_and(|offset| offset != 0)
            || self
                .listing
                .physical
                .tail_size
                .is_some_and(|tail| tail != 0)
            || input
                .length
                .is_some_and(|len| std::fs::metadata(&input.path).map_or(true, |m| m.len() != len))
        {
            return Err(SmartZipError::UnsupportedContainer {
                backend: "embedded".into(),
                container: None,
                path: input.path.clone(),
            });
        }
        let mut source = crate::write::Source::capture_input(input, self.options.password.clone())
            .map_err(|e| SmartZipError::io(Some(input.path.clone()), e))?;
        if self.listing.format == Some(ArchiveFormat::Zip) {
            source.name_rules = self.name_rules();
        }
        self.validate()?;
        Ok(source)
    }

    /// Indicates whether a credential is already bound, without exposing it.
    pub fn has_password(&self) -> bool {
        self.options.password.is_some()
    }

    pub fn listing(&self) -> &ArchiveListing {
        &self.listing
    }
    pub fn input(&self) -> &ArchiveInput {
        &self.options.input
    }
    pub fn catalog_id(&self) -> &str {
        &self.catalog_id
    }

    pub fn validate(&self) -> Result<()> {
        if crate::source::catalog_id(&self.options.input, self.backend.library())
            .ok()
            .as_deref()
            != Some(self.catalog_id.as_str())
        {
            return Err(changed());
        }
        Ok(())
    }

    pub fn file(&self, index: u32) -> Result<&ArchiveEntry> {
        self.listing
            .entries
            .get(index as usize)
            .filter(|e| e.native.as_ref().is_some_and(|n| n.kind == EntryKind::File))
            .ok_or_else(|| invalid_member(index))
    }

    pub fn reference(&self, index: u32) -> Result<&EntryRef> {
        Ok(&self.file(index)?.native.as_ref().unwrap().reference)
    }

    pub fn metrics(&self) -> SessionMetrics {
        let c = &self.backend.counters;
        SessionMetrics {
            workers_started: c.spawns.load(Relaxed),
            catalogs_opened: c.opens.load(Relaxed),
            worker_source_bytes: c.source.load(Relaxed),
            decode_calls: c.decodes.load(Relaxed),
            test_calls: c.tests.load(Relaxed),
            decoded_bytes: c.received.load(Relaxed),
            cache_hits: c.hits.load(Relaxed),
            direct_bytes: c.direct.load(Relaxed),
            temporary_bytes_written: c.disk.load(Relaxed),
        }
    }

    /// Release pipes and temporary media without invalidating the catalog.
    pub async fn release_idle(&self) {
        let mut cache = self.cache.lock().await;
        *cache = ranges::Cache::default();
        self.backend.release_idle();
    }

    async fn begin(
        &self,
        cancel: &CancellationToken,
    ) -> Result<tokio::sync::MutexGuard<'_, ranges::Cache>> {
        let guard = tokio::select! {biased;
            _=cancel.cancelled()=>return Err(SmartZipError::Cancelled),
            guard=self.cache.lock()=>guard
        };
        self.validate()?;
        Ok(guard)
    }

    pub async fn verify(&self, selection: &[u32], cancel: CancellationToken) -> Result<()> {
        self.verify_detailed(selection, cancel).await?.verdict
    }

    pub async fn verify_detailed(
        &self,
        selection: &[u32],
        cancel: CancellationToken,
    ) -> Result<SelectionVerification> {
        let _guard = self.begin(&cancel).await?;
        let mut indices = selection.to_vec();
        indices.sort_unstable();
        indices.dedup();
        for &index in &indices {
            self.file(index)?;
        }
        if indices.is_empty() {
            return Err(limit("empty verification selection"));
        }
        let report = self
            .backend
            .verify_selection(
                &self.options.input.path,
                indices,
                self.options.password.as_deref(),
                Arc::new(self.context.clone().with_cancellation(cancel.clone())),
            )
            .await?;
        cancelled(&cancel)?;
        self.validate()?;
        Ok(report)
    }
}

/// Catalogs from a path-only adapter remain useful for listing/extraction,
/// but may not silently acquire native member indices from a second listing.
#[derive(Debug)]
pub enum OpenCatalog {
    Native(Arc<ArchiveSession>),
    Listing(ArchiveListing),
}

impl OpenCatalog {
    pub fn listing(&self) -> &ArchiveListing {
        match self {
            Self::Native(s) => s.listing(),
            Self::Listing(l) => l,
        }
    }
    pub fn session(&self) -> Option<&Arc<ArchiveSession>> {
        match self {
            Self::Native(s) => Some(s),
            Self::Listing(_) => None,
        }
    }
}

impl crate::BackendRouter {
    /// Consume a routed listing on the exact native library and input view
    /// that issued its references. Routing logs are diagnostics, not state.
    pub fn attach_catalog(
        &self,
        options: OpenOptions,
        task: smartzip_core::TaskId,
        listing: ArchiveListing,
    ) -> Result<OpenCatalog> {
        let expected = match listing.entries.first() {
            Some(e) => match e.native.as_ref() {
                Some(n) => Some(n.reference.catalog_id.as_str()),
                None => return Ok(OpenCatalog::Listing(listing)),
            },
            None => None,
        };
        for adapter in self.native_readers() {
            let id = crate::source::catalog_id(&options.input, adapter.library())
                .map_err(|_| changed())?;
            if expected.is_some_and(|k| k != id) {
                continue;
            }
            let backend = adapter.isolate(Some((&task, &id)));
            let context = TaskExecutionContext::detached_for(task);
            return Ok(OpenCatalog::Native(Arc::new(ArchiveSession::bind(
                options, backend, context, listing, id,
            )?)));
        }
        if expected.is_none() {
            return Ok(OpenCatalog::Listing(listing));
        }
        Err(changed())
    }
}
