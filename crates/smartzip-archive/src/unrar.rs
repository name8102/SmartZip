use crate::backend::ArchiveAdapter;
use crate::locator;
use crate::types::*;
use async_trait::async_trait;
use smartzip_core::{ArchiveFormat, Result, SmartZipError, TaskExecutionContext};
use std::path::{Path, PathBuf};
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone)]
pub struct UnrarLocator {
    bundled: Option<PathBuf>,
    candidates: Vec<String>,
}

impl Default for UnrarLocator {
    fn default() -> Self {
        Self {
            bundled: None,
            candidates: vec!["unrar".into()],
        }
    }
}

impl UnrarLocator {
    pub fn bundled(path: PathBuf) -> Self {
        Self {
            bundled: Some(path),
            ..Default::default()
        }
    }

    pub fn locate(&self) -> Option<PathBuf> {
        locate_executable(self.bundled.as_ref(), &self.candidates)
    }
}

#[derive(Debug, Clone)]
pub struct UnrarBackend {
    id: String,
    executable: PathBuf,
}

impl UnrarBackend {
    pub fn new(executable: PathBuf) -> Self {
        let id = format!("unrar:{}", executable.display());
        Self { id, executable }
    }

    pub fn with_id(mut self, id: impl Into<String>) -> Self {
        self.id = id.into();
        self
    }

    pub fn locate(locator: &UnrarLocator) -> Result<Self> {
        locator
            .locate()
            .map(Self::new)
            .ok_or_else(|| SmartZipError::BackendUnavailable {
                backend: "unrar".into(),
            })
    }

    pub fn executable(&self) -> &Path {
        &self.executable
    }

    async fn validate_before_extract(
        &self,
        archive: &Path,
        password: &Option<String>,
        token: &CancellationToken,
    ) -> Result<Option<bool>> {
        let args = vec![
            "lt".into(),
            "-cfg-".into(),
            "-c-".into(),
            Self::password_arg(password),
            "--".into(),
            archive.to_string_lossy().into_owned(),
        ];
        let output = self.run_with_token(&args, token).await?;
        if output.status != Some(0) || not_rar(&output, archive) {
            return Err(
                crate::test_output::password_error(&output, password.as_deref(), archive)
                    .unwrap_or_else(|| self.map_failure(&output, archive)),
            );
        }
        validate_extraction_listing(&output.stdout)?;
        let encrypted = output.stdout.lines().any(|line| {
            line.trim_start()
                .strip_prefix("Flags:")
                .is_some_and(|flags| flags.split_whitespace().any(|flag| flag == "encrypted"))
        });
        Ok(Some(encrypted))
    }

    async fn run_with_token(
        &self,
        args: &[String],
        token: &CancellationToken,
    ) -> Result<BackendCommandOutput> {
        crate::process::run_bounded(
            &self.executable,
            &self.id,
            args,
            token,
            crate::process::Mode::Ordinary,
        )
        .await
        .map(|(output, _)| output)
    }

    fn password_arg(password: &Option<String>) -> String {
        match password {
            Some(password) => format!("-p{password}"),
            None => "-p-".into(),
        }
    }

    fn map_failure(&self, output: &BackendCommandOutput, path: &Path) -> SmartZipError {
        let combined = format!("{}\n{}", output.stdout, output.stderr);
        let lower = crate::test_output::diagnostic_text(&combined);
        if lower.contains("wrong password") || lower.contains("incorrect password") {
            SmartZipError::WrongPassword {
                path: path.to_path_buf(),
            }
        } else if lower.contains("password") && lower.contains("required") {
            SmartZipError::PasswordRequired {
                path: path.to_path_buf(),
            }
        } else if lower.contains("unknown method") {
            SmartZipError::UnsupportedCodec {
                backend: self.id.clone(),
                path: path.to_path_buf(),
                codec: None,
            }
        } else if lower.contains("unsupported") || not_rar(output, path) {
            SmartZipError::UnsupportedContainer {
                backend: self.id.clone(),
                path: path.to_path_buf(),
                container: Some("rar".into()),
            }
        } else if lower.contains("checksum") || lower.contains("corrupt") {
            SmartZipError::CorruptedArchive {
                path: path.to_path_buf(),
                detail: combined,
            }
        } else {
            SmartZipError::BackendFailed {
                backend: self.id.clone(),
                exit_code: output.status,
                stderr: combined,
            }
        }
    }
}

// UNRAR 7.30 can return success from "lt" for a non-RAR. Match the
// diagnostic for the input, never an arbitrary member in a valid catalog.
fn not_rar(output: &BackendCommandOutput, path: &Path) -> bool {
    let message = format!("{} is not RAR archive", path.display());
    output
        .stdout
        .lines()
        .chain(output.stderr.lines())
        .any(|line| line.trim() == message)
}

#[async_trait]
impl ArchiveAdapter for UnrarBackend {
    fn id(&self) -> &str {
        &self.id
    }
    fn executable_path(&self) -> Option<&Path> {
        Some(&self.executable)
    }
    fn diagnostic_family(&self) -> Option<&'static str> {
        Some("unrar")
    }

    async fn probe_with_context(
        &self,
        path: &Path,
        context: std::sync::Arc<TaskExecutionContext>,
    ) -> Result<ArchiveProbe> {
        let _input = crate::source::MaterializedInput::new(path, context.archive_input())?;
        let path = _input.path.as_path();
        let args = vec![
            "lt".into(),
            "-cfg-".into(),
            "-c-".into(),
            "-p-".into(),
            "--".into(),
            path.to_string_lossy().into_owned(),
        ];
        let output = self
            .run_with_token(&args, &context.cancellation_token())
            .await?;
        let result = if output.status == Some(0) && !not_rar(&output, path) {
            Ok(output.stdout.lines().any(|line| {
                line.trim_start()
                    .strip_prefix("Flags:")
                    .is_some_and(|flags| flags.split_whitespace().any(|flag| flag == "encrypted"))
            }))
        } else {
            Err(crate::test_output::password_error(&output, None, path)
                .unwrap_or_else(|| self.map_failure(&output, path)))
        };
        let (supported, encrypted) = match result {
            Ok(encrypted) => (true, Some(encrypted)),
            Err(SmartZipError::WrongPassword { .. })
            | Err(SmartZipError::PasswordRequired { .. }) => (true, Some(true)),
            Err(SmartZipError::UnsupportedContainer { .. }) => (false, None),
            Err(error) => return Err(error),
        };
        Ok(ArchiveProbe {
            path: path.to_path_buf(),
            format: Some(ArchiveFormat::Rar),
            encrypted,
            supported,
        })
    }

    async fn list_with_context(
        &self,
        mut request: ListRequest,
        context: std::sync::Arc<TaskExecutionContext>,
    ) -> Result<ArchiveListing> {
        let _input =
            crate::source::MaterializedInput::new(&request.archive, context.archive_input())?;
        request.archive = _input.path.clone();
        let token = context.cancellation_token();
        let args = vec![
            "lb".to_string(),
            "-idq".to_string(),
            Self::password_arg(&request.password),
            request.archive.to_string_lossy().into_owned(),
        ];
        let output = self.run_with_token(&args, &token).await?;
        if output.status != Some(0) {
            return Err(self.map_failure(&output, &request.archive));
        }
        let entries = output
            .stdout
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| ArchiveEntry {
                native: None,
                path: PathBuf::from(line),
                compressed_size: None,
                uncompressed_size: None,
                is_dir: line.ends_with('/') || line.ends_with('\\'),
            })
            .collect::<Vec<_>>()
            .into();
        Ok(ArchiveListing {
            header_password_verified: false,
            physical: Default::default(),
            format: Some(ArchiveFormat::Rar),
            entries,
        })
    }

    async fn test_with_context(
        &self,
        mut request: TestRequest,
        context: std::sync::Arc<TaskExecutionContext>,
    ) -> Result<TestResult> {
        let _input =
            crate::source::MaterializedInput::new(&request.archive, context.archive_input())?;
        request.archive = _input.path.clone();
        if request
            .format
            .as_ref()
            .is_some_and(|format| *format != ArchiveFormat::Rar)
        {
            return Err(SmartZipError::UnsupportedContainer {
                backend: self.id.clone(),
                path: request.archive,
                container: request.format.map(|format| format.as_str().to_string()),
            });
        }
        let args = vec![
            "t".to_string(),
            "-y".to_string(),
            "-idp".to_string(),
            Self::password_arg(&request.password),
            "--".to_string(),
            request.archive.to_string_lossy().into_owned(),
        ];
        let (output, truncated) = crate::test_output::run(
            &self.executable,
            &self.id,
            &args,
            &context.cancellation_token(),
        )
        .await?;
        if output.status != Some(0)
            && format!("{}\n{}", output.stdout, output.stderr)
                .to_ascii_lowercase()
                .contains("unknown method")
        {
            return Err(self.map_failure(&output, &request.archive));
        }
        Ok(crate::test_output::report(
            &self.id,
            output,
            truncated,
            request.password.as_deref(),
        ))
    }

    async fn extract_with_context(
        &self,
        mut request: ExtractArchiveRequest,
        context: std::sync::Arc<TaskExecutionContext>,
    ) -> Result<ExtractArchiveResult> {
        if request.selection.is_some() {
            return Err(SmartZipError::UnsupportedContainer {
                backend: self.id.clone(),
                path: request.archive,
                container: Some("indexed extraction requires native 7-Zip".into()),
            });
        }

        let _input =
            crate::source::MaterializedInput::new(&request.archive, context.archive_input())?;
        request.archive = _input.path.clone();
        let encrypted = self
            .validate_before_extract(
                &request.archive,
                &request.password,
                &context.cancellation_token(),
            )
            .await?;
        std::fs::create_dir_all(&request.output_dir)
            .map_err(|source| SmartZipError::io(Some(request.output_dir.clone()), source))?;
        let args = vec![
            "x".to_string(),
            "-cfg-".to_string(),
            "-ol-".to_string(),
            "-y".to_string(),
            "-o+".to_string(),
            "-idq".to_string(),
            Self::password_arg(&request.password),
            request.archive.to_string_lossy().into_owned(),
            request.output_dir.to_string_lossy().into_owned(),
        ];
        let token = context.cancellation_token();
        let output = self.run_with_token(&args, &token).await?;
        if output.status != Some(0) {
            return Err(crate::test_output::password_error(
                &output,
                request.password.as_deref(),
                &request.archive,
            )
            .unwrap_or_else(|| self.map_failure(&output, &request.archive)));
        }
        Ok(ExtractArchiveResult {
            members: None,
            manifest: None,
            output_dir: request.output_dir,
            encrypted,
        })
    }

    fn capabilities(&self) -> smartzip_core::AdapterCapabilities {
        crate::router::unrar_capabilities()
    }
}

fn locate_executable(bundled: Option<&PathBuf>, candidates: &[String]) -> Option<PathBuf> {
    if let Some(path) = bundled {
        if let Some(path) = locator::usable_executable(path) {
            return Some(path);
        }
    }

    let mut path_candidates = Vec::new();
    for candidate in candidates {
        if let Ok(found) = which::which(candidate) {
            path_candidates.push(found);
        }
    }
    let mut fallback_candidates = Vec::new();
    for candidate in candidates {
        for found in locator::known_macos_executables(candidate) {
            fallback_candidates.push(found);
        }
    }
    locator::ordered_executables(path_candidates, fallback_candidates)
        .into_iter()
        .next()
}

// Technical listing exposes the original paths and link entry types before
// the external process is allowed to create anything in staging.
fn validate_extraction_listing(stdout: &str) -> Result<()> {
    for line in stdout.lines().map(str::trim_start) {
        if let Some(name) = line.strip_prefix("Name: ") {
            if crate::safety::safe_entry_path(name.as_bytes()).is_none() {
                return Err(SmartZipError::UnsafeArchivePath { entry: name.into() });
            }
        }
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::sync::Arc;
    #[tokio::test]
    async fn successful_non_rar_diagnostic_is_not_positive_evidence() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let executable = root.path().join("unrar");
        std::fs::write(
            &executable,
            "#!/bin/sh\necho 'notes is not RAR archive' >&2\n",
        )
        .unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        let probe = UnrarBackend::new(executable)
            .probe_with_context(
                Path::new("notes"),
                Arc::new(TaskExecutionContext::detached()),
            )
            .await
            .unwrap();
        assert!(!probe.supported);
    }
    #[tokio::test]
    async fn probe_reads_metadata_without_testing_payload() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let executable = root.path().join("unrar");
        std::fs::write(
            &executable,
            r#"#!/bin/sh
[ "$1" = lt ] || exit 99
printf 'Name: secret.txt\nFlags: encrypted\n'
"#,
        )
        .unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        let probe = UnrarBackend::new(executable)
            .probe_with_context(
                Path::new("fixture.rar"),
                Arc::new(TaskExecutionContext::detached()),
            )
            .await
            .unwrap();
        assert!(probe.supported);
        assert_eq!(probe.encrypted, Some(true));
    }
}
