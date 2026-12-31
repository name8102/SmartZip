//! Bounded, cancellable test-process output. Text supplies candidates; local
//! checksum readers supply confirmed physical-volume evidence.
use crate::integrity::{BackendTestDiagnostics, Coverage, TestFailure};
use crate::{BackendCommandOutput, TestResult};
use smartzip_core::Result;
use std::path::Path;

pub(crate) async fn run(
    executable: &Path,
    id: &str,
    args: &[String],
    token: &tokio_util::sync::CancellationToken,
) -> Result<(BackendCommandOutput, bool)> {
    crate::process::run_bounded(
        executable,
        id,
        args,
        token,
        crate::process::Mode::Diagnostic,
    )
    .await
}

/// Only diagnostic lines participate in classification, never displayed names.
pub(crate) fn diagnostic_text(combined: &str) -> String {
    combined
        .lines()
        .filter_map(|line| {
            let line = line.trim().to_ascii_lowercase();
            let message = line.strip_prefix("error: ").unwrap_or(&line);
            let message = message.rsplit_once(" - ").map_or(message, |(_, tail)| tail);
            const PREFIXES: &[&str] = &[
                "missing volume",
                "cannot find volume",
                "cannot open next volume",
                "cannot find the file specified",
                "cannot open",
                "can not open",
                "wrong password",
                "incorrect password",
                "password is incorrect",
                "password required",
                "password is required",
                "enter password",
                "unsupported method",
                "unknown method",
                "unsupported archive",
                "is not archive",
                "no such file",
                "the system cannot find",
                "file not found",
                "data error",
                "crc failed",
                "crc error",
                "checksum error",
                "headers error",
                "unexpected end",
                "corrupt",
                "permission denied",
                "access is denied",
                "user break",
                "break signaled",
            ];
            let is_diagnostic = |message: &str| {
                PREFIXES.iter().any(|prefix| {
                    message.strip_prefix(prefix).is_some_and(|rest| {
                        rest.is_empty() || rest.starts_with([' ', '?', ':']) || rest == "."
                    })
                })
            };
            let first = message.split(" : ").next().unwrap_or(message);
            if is_diagnostic(first) {
                return Some(first.to_owned());
            }
            None
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub(crate) fn report(id: &str, output: BackendCommandOutput, truncated: bool) -> TestResult {
    let combined = format!("{}\n{}", output.stdout, output.stderr);
    let lower = diagnostic_text(&combined);
    let password_failure = lower.lines().any(|message| {
        [
            "wrong password",
            "incorrect password",
            "password is incorrect",
            "password required",
            "password is required",
            "enter password",
            "cannot open encrypted archive",
            "can not open encrypted archive",
            "data error in encrypted file",
            "crc failed in encrypted file",
            "checksum error in the encrypted file",
        ]
        .iter()
        .any(|prefix| message.starts_with(prefix))
    });
    let ok = output.status == Some(0);
    let encrypted = ok.then_some(false);
    let failure = if ok {
        None
    } else if output.status == Some(255) || output.status == Some(10) && lower.contains("break") {
        Some(TestFailure::Cancelled)
    } else if lower.contains("missing volume")
        || lower.contains("cannot find volume")
        || lower.contains("cannot open next volume")
        || lower.contains("cannot find the file specified")
    {
        Some(TestFailure::MissingVolume)
    } else if password_failure {
        Some(TestFailure::PasswordRequired)
    } else if lower.contains("permission denied")
        || lower.contains("access is denied")
        || lower.contains("cannot open") && !lower.contains("as archive")
    {
        Some(TestFailure::Io)
    } else if lower.contains("crc failed")
        || lower.contains("crc error")
        || lower.contains("checksum error")
        || lower.contains("data error")
        || lower.contains("headers error")
        || lower.contains("unexpected end")
        || lower.contains("corrupt")
    {
        Some(TestFailure::Corruption)
    } else {
        Some(TestFailure::Unknown)
    };
    let version: Option<String> = combined
        .lines()
        .find(|line| line.starts_with("UNRAR "))
        .map(|s| s.chars().take(160).collect());
    TestResult {
        ok,
        encrypted,
        diagnostics: BackendTestDiagnostics {
            adapter_id: id.into(),
            family: "unrar".into(),
            version,
            failure,
            coverage: if ok {
                Coverage::Complete
            } else {
                Coverage::Partial
            },
            damaged_files: Vec::new(),
            detail: crate::integrity::BackendDiagnosticDetail::Process {
                exit_code: output.status,
                stdout: output.stdout,
                stderr: output.stderr,
                output_truncated: truncated,
            },
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_volume_precedes_cascading_crc_and_encryption_requires_native_retry() {
        let run = |stderr: &str| {
            report(
                "unrar",
                BackendCommandOutput {
                    status: Some(3),
                    stdout: String::new(),
                    stderr: stderr.into(),
                },
                false,
            )
        };
        assert_eq!(
            run("Cannot find volume a.part2.rar\nchecksum error")
                .diagnostics
                .failure,
            Some(TestFailure::MissingVolume)
        );
        assert_eq!(
            run("Data error in encrypted file. Wrong password?")
                .diagnostics
                .failure,
            Some(TestFailure::PasswordRequired)
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn cancelling_run_kills_the_child_process() {
        let dir = tempfile::tempdir().unwrap();
        let pid_path = dir.path().join("pid");
        let args = vec![
            "-c".into(),
            "echo $$ > \"$1\"; exec sleep 60".into(),
            "test".into(),
            pid_path.to_string_lossy().into_owned(),
        ];
        let token = tokio_util::sync::CancellationToken::new();
        let child_token = token.clone();
        let pending =
            tokio::spawn(
                async move { run(Path::new("/bin/sh"), "test", &args, &child_token).await },
            );
        let pid = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                if let Ok(pid) = std::fs::read_to_string(&pid_path) {
                    if let Ok(pid) = pid.trim().parse::<u32>() {
                        break pid;
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        token.cancel();
        assert!(matches!(
            pending.await.unwrap(),
            Err(smartzip_core::SmartZipError::Cancelled)
        ));
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while Path::new(&format!("/proc/{pid}")).exists() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("cancelled test subprocess was not reaped");
    }
}
