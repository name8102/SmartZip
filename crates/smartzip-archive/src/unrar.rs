//! UnRAR may add volume evidence, but never receives credentials or publishes files.
use crate::{locator, TestResult};
use smartzip_core::{Result, SmartZipError, TaskExecutionContext};
use std::path::Path;

pub(crate) async fn diagnose(
    archive: &Path,
    context: &TaskExecutionContext,
) -> Result<Option<TestResult>> {
    let Some(executable) = locator::ordered_executables(
        which::which("unrar"),
        locator::known_macos_executables("unrar"),
    )
    .into_iter()
    .next() else {
        return Ok(None);
    };
    let input = crate::source::MaterializedInput::new(archive, context.archive_input())?;
    let args = [
        "t".into(),
        "-cfg-".into(),
        "-y".into(),
        "-idp".into(),
        "-p-".into(),
        "--".into(),
        input.path.to_string_lossy().into_owned(),
    ];
    let id = format!("unrar:{}", executable.display());
    let (output, truncated) =
        crate::test_output::run(&executable, &id, &args, &context.cancellation_token()).await?;
    if output.status != Some(0)
        && format!("{}\n{}", output.stdout, output.stderr)
            .to_ascii_lowercase()
            .contains("unknown method")
    {
        return Err(SmartZipError::UnsupportedCodec {
            backend: id,
            path: archive.into(),
            codec: None,
        });
    }
    Ok(Some(crate::test_output::report(&id, output, truncated)))
}
