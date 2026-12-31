//! Normal archive operations always run in the native worker. UnRAR is
//! independent evidence for an inconclusive RAR integrity check, never a retry.
use crate::{types::*, ArchiveAdapter, ArchiveExecutor, SevenZipBackend, SevenZipLocator};
use async_trait::async_trait;
use smartzip_core::{
    ArchiveFacts, ArchiveFormat, Result, RouteEvent, SmartZipError, TaskExecutionContext,
};
use std::{future::Future, path::Path, sync::Arc};

#[derive(Clone)]
pub struct BackendRouter {
    pub(crate) native: SevenZipBackend,
    rar_diagnostics: bool,
}

impl BackendRouter {
    pub fn native() -> Result<Self> {
        Ok(Self {
            native: SevenZipBackend::locate(&SevenZipLocator::default())?,
            rar_diagnostics: false,
        })
    }

    pub fn with_rar_diagnostics(mut self) -> Self {
        self.rar_diagnostics = true;
        self
    }

    pub fn diagnostics(&self) -> Vec<serde_json::Value> {
        let info = self.native.runtime_diagnostics();
        vec![serde_json::json!({
            "id": self.native.id(), "family": "7z", "library": self.native.library(),
            "version": info.pointer("/runtime/version"), "error": info.get("error"),
            "runtime": info.get("runtime"), "capabilities": self.native.capabilities()
        })]
    }

    async fn run<T>(
        &self,
        context: &TaskExecutionContext,
        operation: impl Future<Output = Result<T>> + Send,
    ) -> Result<T> {
        if context.is_cancelled() {
            return Err(SmartZipError::Cancelled);
        }
        let adapter_id = self.native.id().to_owned();
        context.emit_route(RouteEvent::BackendAttemptStarted {
            adapter_id: adapter_id.clone(),
        });
        let result = operation.await;
        context.emit_route(match &result {
            Ok(_) => RouteEvent::BackendSelected { adapter_id },
            Err(error) => RouteEvent::BackendAttemptFailed {
                adapter_id,
                class: error_class(error).into(),
            },
        });
        result
    }
}

#[async_trait]
impl ArchiveExecutor for BackendRouter {
    async fn probe_with_context(
        &self,
        path: &Path,
        context: Arc<TaskExecutionContext>,
    ) -> Result<ArchiveProbe> {
        self.run(&context, async {
            let probe = self
                .native
                .probe_with_context(path, context.clone())
                .await?;
            if !probe.supported {
                return Err(SmartZipError::UnsupportedContainer {
                    backend: self.native.id().into(),
                    path: probe.path,
                    container: probe.format.map(|format| format.as_str().to_owned()),
                });
            }
            Ok(probe)
        })
        .await
    }
    async fn list_with_context(
        &self,
        request: ListRequest,
        context: Arc<TaskExecutionContext>,
    ) -> Result<ArchiveListing> {
        self.run(
            &context,
            self.native.list_with_context(request, context.clone()),
        )
        .await
    }
    async fn test_with_context(
        &self,
        request: TestRequest,
        context: Arc<TaskExecutionContext>,
    ) -> Result<TestResult> {
        let mut result = self
            .run(
                &context,
                self.native.test_with_context(request, context.clone()),
            )
            .await?;
        result.diagnostics.adapter_id = self.native.id().into();
        result.diagnostics.family = "7z".into();
        Ok(result)
    }
    async fn diagnose_test_with_context(
        &self,
        request: TestRequest,
        _: &crate::integrity::BackendTestDiagnostics,
        context: Arc<TaskExecutionContext>,
    ) -> Result<Option<TestResult>> {
        if !self.rar_diagnostics
            || request.password.as_deref().is_some_and(|p| !p.is_empty())
            || request
                .format
                .or_else(|| format_from_extension(&request.archive))
                != Some(ArchiveFormat::Rar)
        {
            return Ok(None);
        }
        crate::unrar::diagnose(&request.archive, &context).await
    }
    async fn extract_with_facts_and_context(
        &self,
        request: ExtractArchiveRequest,
        _: &ArchiveFacts,
        context: Arc<TaskExecutionContext>,
    ) -> Result<ExtractArchiveResult> {
        self.run(&context, async {
            ensure_empty_output_dir(&request.output_dir)?;
            self.native
                .extract_with_context(request, context.clone())
                .await
        })
        .await
    }
}

fn error_class(error: &SmartZipError) -> &'static str {
    match error {
        SmartZipError::UnsupportedContainer { .. } => "unsupported-container",
        SmartZipError::UnsupportedCodec { .. } => "unsupported-codec",
        SmartZipError::BackendUnavailable { .. } => "backend-unavailable",
        SmartZipError::BackendProtocolError { .. } => "backend-protocol-error",
        SmartZipError::WrongPassword { .. } => "wrong-password",
        SmartZipError::PasswordRequired { .. } => "password-required",
        SmartZipError::CorruptedArchive { .. } => "corrupted-archive",
        SmartZipError::UnsafeArchivePath { .. } => "unsafe-path",
        SmartZipError::Cancelled => "cancelled",
        SmartZipError::Io { .. } => "io",
        _ => "terminal-backend-error",
    }
}

fn ensure_empty_output_dir(path: &Path) -> Result<()> {
    std::fs::create_dir_all(path)
        .map_err(|source| SmartZipError::io(Some(path.to_path_buf()), source))?;
    let mut entries = std::fs::read_dir(path)
        .map_err(|source| SmartZipError::io(Some(path.to_path_buf()), source))?;
    if entries
        .next()
        .transpose()
        .map_err(|source| SmartZipError::io(Some(path.to_path_buf()), source))?
        .is_some()
    {
        return Err(SmartZipError::BackendProtocolError {
            backend: "router".into(),
            detail: format!(
                "routed extraction requires an empty staging directory: {}",
                path.display()
            ),
        });
    }
    Ok(())
}

pub fn format_from_extension(path: impl AsRef<Path>) -> Option<ArchiveFormat> {
    let extension = path
        .as_ref()
        .extension()
        .and_then(|extension| extension.to_str())?
        .to_ascii_lowercase();
    match extension.as_str() {
        "zip" => Some(ArchiveFormat::Zip),
        "7z" => Some(ArchiveFormat::SevenZip),
        "rar" => Some(ArchiveFormat::Rar),
        "tar" => Some(ArchiveFormat::Tar),
        "gz" | "tgz" => Some(ArchiveFormat::Gzip),
        "bz2" | "tbz2" => Some(ArchiveFormat::Bzip2),
        "xz" | "txz" => Some(ArchiveFormat::Xz),
        "zst" | "zstd" => Some(ArchiveFormat::Zstd),
        "cab" => Some(ArchiveFormat::Cab),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn format_from_extension_covers_supported_aliases() {
        assert_eq!(format_from_extension("a.7z"), Some(ArchiveFormat::SevenZip));
        assert_eq!(format_from_extension("a.tgz"), Some(ArchiveFormat::Gzip));
        assert_eq!(
            format_from_extension("a.tar.zst"),
            Some(ArchiveFormat::Zstd)
        );
        assert_eq!(format_from_extension("a.unknown"), None);
    }
}
