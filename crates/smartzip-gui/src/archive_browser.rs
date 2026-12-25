//! Immutable source catalog, independent of tab navigation, preview, or edits.
use crate::member_preview::Issue;
use smartzip_archive::{
    session::{ArchiveSession, OpenOptions},
    write::Source,
    ArchiveListing,
};
use smartzip_files::{Catalog, Entry};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio_util::sync::CancellationToken;

pub(crate) struct ArchiveView {
    pub path: PathBuf,
    pub session: Option<Arc<ArchiveSession>>,
    pub catalog: Arc<Catalog>,
    pub encoding: String,
    /// Version captured at open, never just before Save.
    pub original: Option<Source>,
    _nested: Option<Arc<NestedFile>>,
}
impl std::fmt::Debug for ArchiveView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ArchiveView")
            .field("path", &self.path)
            .field("count", &self.catalog.count())
            .finish_non_exhaustive()
    }
}

fn unix_time(filetime: u64) -> Option<i64> {
    i64::try_from(filetime / 10_000_000)
        .ok()?
        .checked_sub(11_644_473_600)
}

pub(crate) fn files(listing: &ArchiveListing) -> Arc<Catalog> {
    Arc::new(Catalog::new(listing.entries.iter().enumerate().map(
        |(position, e)| {
            let n = e.native.as_ref();
            Entry {
                index: n.map_or(position as u64, |n| u64::from(n.reference.index)),
                path: e.path.to_string_lossy().into_owned(),
                directory: e.is_dir,
                size: e.uncompressed_size,
                packed: e.compressed_size,
                modified: n.and_then(|v| v.modified).and_then(unix_time),
                method: n.and_then(|v| v.method.clone()),
                encrypted: n.and_then(|v| v.encrypted).unwrap_or(false),
                crc: n.and_then(|v| v.crc),
            }
        },
    )))
}

impl ArchiveView {
    pub(crate) fn new(result: smartzip_engine::OpenedArchive) -> Result<Self, String> {
        let catalog = files(result.catalog.listing());
        let session = result.catalog.session().cloned();
        let original = if let Some(s) = &session {
            let original = s.write_source().ok();
            s.validate().map_err(|e| e.to_string())?;
            original
        } else {
            None
        };
        Ok(Self {
            path: result.path,
            session,
            catalog,
            original,
            encoding: result.encoding,
            _nested: None,
        })
    }

    pub async fn saved(path: PathBuf, password: Option<String>) -> Result<Self, String> {
        let mut options = OpenOptions::local(&path).map_err(|e| e.to_string())?;
        options.password = password;
        let session = Arc::new(
            ArchiveSession::open(options, CancellationToken::new())
                .await
                .map_err(|e| e.to_string())?,
        );
        let catalog = files(session.listing());
        Ok(Self {
            path,
            original: session.write_source().ok(),
            catalog,
            encoding: "auto".into(),
            session: Some(session),
            _nested: None,
        })
    }

    pub fn name(&self) -> String {
        self.path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned()
    }
}

/// A verified child survives a password prompt, not a tab switch. Its parent
/// is never decoded again just to open the child's header.
pub(crate) struct NestedFile {
    path: PathBuf,
    _root: tempfile::TempDir,
}
impl NestedFile {
    pub async fn prepare(
        session: &ArchiveSession,
        index: u32,
        cancel: CancellationToken,
    ) -> Result<Arc<Self>, Issue> {
        let root = smartzip_archive::safety::private_directory()
            .prefix("smartzip-nested-")
            .tempdir()
            .map_err(|e| e.to_string())?;
        let path = verified_file(session, index, root.path(), cancel).await?;
        Ok(Arc::new(Self { path, _root: root }))
    }

    pub async fn open(
        self: &Arc<Self>,
        password: Option<String>,
        cancel: CancellationToken,
    ) -> Result<ArchiveView, Issue> {
        let mut options = OpenOptions::local(&self.path).map_err(|e| e.to_string())?;
        options.password = password;
        let session = ArchiveSession::open(options, cancel).await?;
        let catalog = files(session.listing());
        Ok(ArchiveView {
            path: self.path.clone(),
            session: Some(Arc::new(session)),
            catalog,
            encoding: "auto".into(),
            original: None,
            _nested: Some(self.clone()),
        })
    }
}

pub(crate) async fn export(
    session: &ArchiveSession,
    index: u32,
    parent: &Path,
    cancel: CancellationToken,
) -> Result<PathBuf, String> {
    verified_file(session, index, parent, cancel)
        .await
        .map_err(|e| match e {
            Issue::Cancelled => "已取消".into(),
            Issue::Password => "请先用正确的密码打开归档成员".into(),
            Issue::Message(text) => text,
        })
}

async fn verified_file(
    session: &ArchiveSession,
    index: u32,
    parent: &Path,
    cancel: CancellationToken,
) -> Result<PathBuf, Issue> {
    let batch = session
        .stage(&[index], Some(parent), cancel.clone())
        .await?;
    let root = parent.join("contents");
    let files = batch.publish(&root, &cancel)?;
    let file = files
        .first()
        .ok_or_else(|| "未生成已验证的文件".to_string())?;
    Ok(root.join(&file.path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use smartzip_archive::write::{self, WriteOptions, WriteRequest};

    #[tokio::test]
    #[ignore = "requires native archive worker"]
    async fn protected_nested_file_uses_the_verified_copy_until_tab_closes() {
        let tmp = tempfile::tempdir().unwrap();
        let input = tmp.path().join("说明.txt");
        std::fs::write(&input, b"nested").unwrap();
        let child = tmp.path().join("inner.7z");
        let parent = tmp.path().join("outer.zip");
        let credential = format!("test-{}", std::process::id());
        let cancel = CancellationToken::new();
        for (source, target, encrypted) in
            [(input, child.clone(), true), (child, parent.clone(), false)]
        {
            write::execute(
                WriteRequest {
                    inputs: vec![source],
                    output: target,
                    options: WriteOptions {
                        password: encrypted.then(|| credential.clone()),
                        encrypt_headers: encrypted.then_some(true),
                        ..Default::default()
                    },
                    ..Default::default()
                },
                cancel.clone(),
                |_| {},
            )
            .await
            .unwrap();
        }
        let session = ArchiveSession::open(OpenOptions::local(&parent).unwrap(), cancel.clone())
            .await
            .unwrap();
        let file = NestedFile::prepare(&session, 0, cancel.clone())
            .await
            .unwrap();
        let staged = file.path.clone();
        assert!(matches!(
            file.open(None, cancel.clone()).await,
            Err(Issue::Password)
        ));
        let view = file.open(Some(credential), cancel.clone()).await.unwrap();
        assert!(view.original.is_none());
        drop(file);
        assert!(staged.exists());
        assert_eq!(
            view.session
                .as_ref()
                .unwrap()
                .read_complete(0, 1024, cancel)
                .await
                .unwrap(),
            b"nested"
        );
        drop(view);
        assert!(!staged.exists());
    }
}
