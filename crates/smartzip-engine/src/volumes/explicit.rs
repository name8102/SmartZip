//! Caller-confirmed order, including renamed parts in unrelated directories.
//! Never scan siblings of an explicitly chosen part or create alias files.
use super::*;
use smartzip_archive::volumes::{OrderedVolumes, VolumeFamily, VolumeSet as Observed};
use smartzip_core::ArchiveInput;
use std::{fs, io};

#[derive(Clone, Debug)]
pub struct ExplicitVolumes {
    observed: Observed,
    set: VolumeSet,
}

fn invalid(detail: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, detail.into())
}

impl ExplicitVolumes {
    /// Include the first part. Structural problems are retained for diagnostics
    /// and recovery; ordinary reads require a complete, unchanged selection.
    pub fn ordered(paths: Vec<PathBuf>) -> io::Result<Self> {
        let OrderedVolumes {
            observed,
            expected_logical_size,
            expected_volume_count,
        } = OrderedVolumes::ordered(paths)?;
        let format = observed
            .format
            .clone()
            .ok_or_else(|| invalid("missing format"))?;
        let zip_kind = if format != ArchiveFormat::Zip {
            None
        } else if observed.family == VolumeFamily::ZipSplit {
            Some(ZipSplitKind::Spanned)
        } else {
            Some(ZipSplitKind::Raw)
        };
        let members = observed
            .members
            .iter()
            .map(|snapshot| VolumeMember {
                path: snapshot.path.clone(),
                filename_ordinal: Some(snapshot.number.into()),
                logical_index: snapshot.number.checked_sub(1),
            })
            .collect();
        let set = VolumeSet {
            format,
            entrypoint: observed.entrypoint.clone(),
            members,
            expected_logical_size,
            expected_volume_count,
            zip_kind,
        };
        Ok(Self { observed, set })
    }
    pub fn paths(&self) -> Vec<PathBuf> {
        self.observed.paths()
    }
    pub fn entrypoint(&self) -> &Path {
        &self.set.entrypoint
    }
    pub fn format(&self) -> &ArchiveFormat {
        &self.set.format
    }
    pub fn volume_set(&self) -> io::Result<Observed> {
        for member in &self.observed.members {
            if !member.unchanged() || !fs::symlink_metadata(&member.path)?.is_file() {
                return Err(invalid(format!(
                    "archive part changed; select parts again: {}",
                    member.path.display()
                )));
            }
        }
        Ok(self.observed.clone())
    }
    fn mapped(&self) -> (PathBuf, ArchiveInput) {
        if self.observed.family == VolumeFamily::ByteSplit && self.set.format == ArchiveFormat::Rar
        {
            let volumes = self
                .observed
                .members
                .iter()
                .map(|m| (format!("payload.rar.{:03}", m.number), m.path.clone()))
                .collect();
            (
                "payload.rar.001".into(),
                ArchiveInput {
                    path: self.set.entrypoint.clone(),
                    volumes,
                    offset: 0,
                    length: None,
                },
            )
        } else {
            volume_input(&self.set)
        }
    }
    pub fn input(&self) -> ArchiveInput {
        self.mapped().1
    }
    pub(crate) fn validate_root(&self, paths: &[PathBuf]) -> smartzip_core::Result<()> {
        let first = &self.observed.members[0].path;
        let result = (|| -> io::Result<()> {
            if paths.len() != 1 || fs::canonicalize(&paths[0])? != *first {
                return Err(invalid(
                    "specify exactly the first part as the root archive",
                ));
            }
            self.volume_set()?;
            Ok(())
        })();
        result.map_err(|source| smartzip_core::SmartZipError::Io {
            path: Some(first.clone()),
            source,
        })?;
        if !self.observed.issues.is_empty() {
            return Err(smartzip_core::SmartZipError::IncompleteVolumes {
                path: first.clone(),
                detail: self.observed.issues.join("; "),
            });
        }
        Ok(())
    }
    pub(crate) fn prepare(
        &self,
        mut candidate: crate::types::ExtractionCandidate,
    ) -> VolumePreparation {
        let (archive_path, input) = self.mapped();
        candidate.detected_format = Some(self.set.format.clone());
        VolumePreparation::Resolved {
            candidate,
            archive_path,
            input,
            set: self.set.clone(),
            warnings: if !matches!(
                self.set.format,
                ArchiveFormat::Zip | ArchiveFormat::SevenZip
            ) {
                vec![VolumeWarning::UnverifiedLength]
            } else {
                Vec::new()
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    fn split(dir: &Path) -> Vec<PathBuf> {
        let mut data = [0; 47];
        data[..6].copy_from_slice(b"7z\xbc\xaf\x27\x1c");
        data[12..20].copy_from_slice(&10u64.to_le_bytes());
        data[20..28].copy_from_slice(&5u64.to_le_bytes());
        let crc = crc32fast::hash(&data[12..32]);
        data[8..12].copy_from_slice(&crc.to_le_bytes());
        let paths = [dir.join("首.jpg"), dir.join("尾.png")];
        fs::write(&paths[0], &data[..15]).unwrap();
        fs::write(&paths[1], &data[15..]).unwrap();
        paths.to_vec()
    }

    #[test]
    fn joined_header_and_identity_are_checked_before_dispatch() {
        let dir = tempfile::tempdir().unwrap();
        let paths = split(dir.path());
        let group = ExplicitVolumes::ordered(paths.clone()).unwrap();
        assert!(group.volume_set().unwrap().issues.is_empty());
        group.validate_root(&paths[..1]).unwrap();
        assert!(group.validate_root(&paths[1..]).is_err());
        let mut reader = smartzip_archive::source::InputReader::open(&group.input()).unwrap();
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes.len(), 47);
        let old = dir.path().join("before");
        fs::rename(&paths[1], &old).unwrap();
        fs::copy(old, &paths[1]).unwrap();
        assert!(group.volume_set().is_err());
    }

    #[test]
    fn damaged_parts_can_be_diagnosed_but_not_delivered_as_complete() {
        let dir = tempfile::tempdir().unwrap();
        let paths = split(dir.path());
        fs::OpenOptions::new()
            .write(true)
            .open(&paths[1])
            .unwrap()
            .set_len(28)
            .unwrap();
        let group = ExplicitVolumes::ordered(paths.clone()).unwrap();
        assert!(group.volume_set().unwrap().issues[0].contains("47 bytes"));
        assert_eq!(
            group.validate_root(&paths[..1]).unwrap_err().category(),
            "incomplete_volumes"
        );
        assert!(ExplicitVolumes::ordered(vec![paths[0].clone(), paths[0].clone()]).is_err());
        assert!(ExplicitVolumes::ordered(paths.iter().rev().cloned().collect()).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn aliases_cannot_duplicate_a_part() {
        let dir = tempfile::tempdir().unwrap();
        let paths = split(dir.path());
        for is_symlink in [true, false] {
            let alias = dir.path().join(format!("alias-{is_symlink}"));
            if is_symlink {
                std::os::unix::fs::symlink(&paths[1], &alias).unwrap();
            } else {
                fs::hard_link(&paths[0], &alias).unwrap();
            }
            assert!(ExplicitVolumes::ordered(vec![paths[0].clone(), alias]).is_err());
        }
    }
}
