//! Map validated catalog paths before applying filesystem collision policy.
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum OutputLayoutPolicy {
    Smart,
    Raw,
    #[default]
    Conservative,
    FlatSingle,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SingleRootNamePolicy {
    PreferArchiveName,
    PreferInnerName,
    #[default]
    Auto,
    PreserveBoth,
    AskWhenAmbiguous,
}

impl From<smartzip_config::Layout> for OutputLayoutPolicy {
    fn from(value: smartzip_config::Layout) -> Self {
        use smartzip_config::Layout::*;
        match value {
            Conservative => Self::Conservative,
            Smart => Self::Smart,
            Raw => Self::Raw,
            FlatSingle => Self::FlatSingle,
        }
    }
}
impl From<smartzip_config::SingleRootName> for SingleRootNamePolicy {
    fn from(value: smartzip_config::SingleRootName) -> Self {
        use smartzip_config::SingleRootName::*;
        match value {
            Auto => Self::Auto,
            Archive => Self::PreferArchiveName,
            Inner => Self::PreferInnerName,
            PreserveBoth => Self::PreserveBoth,
        }
    }
}

pub(crate) struct Layout {
    pub prefix: PathBuf,
    strip: PathBuf,
    replacement: Option<(PathBuf, PathBuf)>,
}

impl Layout {
    pub fn direct(prefix: PathBuf) -> Self {
        Self {
            prefix,
            strip: PathBuf::new(),
            replacement: None,
        }
    }

    pub fn new<'a>(
        paths: impl Iterator<Item = (&'a Path, bool)>,
        stem: &Path,
        policy: OutputLayoutPolicy,
        naming: SingleRootNamePolicy,
    ) -> Self {
        let mut layout = Self::direct(stem.to_owned());
        if policy == OutputLayoutPolicy::Raw || naming == SingleRootNamePolicy::PreserveBoth {
            return layout;
        }
        let paths: Vec<_> = paths.collect();
        let mut files = paths.iter().filter(|(_, dir)| !dir).map(|(p, _)| *p);
        let Some(first) = files.next() else {
            return layout;
        };
        let mut common = first.parent().unwrap_or(Path::new(""));
        let mut single = true;
        for file in files {
            single = false;
            while !file.starts_with(common) {
                common = common.parent().unwrap_or(Path::new(""));
            }
        }
        // Explicit parent directory records need not prevent collapsing a
        // chain. An unrelated empty directory is still user content.
        for (dir, is_dir) in paths {
            if !is_dir || common.starts_with(dir) {
                continue;
            }
            single = false;
            while !dir.starts_with(common) {
                common = common.parent().unwrap_or(Path::new(""));
            }
        }
        if policy == OutputLayoutPolicy::Conservative {
            if let Some(first) = common.iter().next() {
                layout.strip = first.into();
            }
            return layout;
        }
        layout.strip = common.to_owned();
        if single {
            layout.prefix.clear();
            if naming == SingleRootNamePolicy::PreferArchiveName {
                layout.replacement = Some((first.to_owned(), with_file_extension(stem, first)));
            }
        } else if naming != SingleRootNamePolicy::PreferArchiveName {
            if let Some(inner) = common.file_name() {
                let generic = matches!(
                    inner.to_string_lossy().to_ascii_lowercase().as_str(),
                    "data" | "files" | "untitled" | "archive" | "新建文件夹" | "文件" | "解压"
                );
                if !generic || naming == SingleRootNamePolicy::PreferInnerName {
                    layout.prefix = PathBuf::from(inner);
                }
            }
        }
        layout
    }

    pub fn collapsed_parent(&self, path: &Path) -> bool {
        self.strip != path && self.strip.starts_with(path)
    }

    pub fn map(&self, path: &Path) -> PathBuf {
        if self.strip.starts_with(path) {
            return self.prefix.clone();
        }
        if let Some((original, name)) = &self.replacement {
            if path == original {
                return self.prefix.join(name);
            }
        }
        self.prefix
            .join(path.strip_prefix(&self.strip).unwrap_or(path))
    }
}

fn with_file_extension(stem: &Path, inner: &Path) -> PathBuf {
    let mut value = stem.as_os_str().to_owned();
    if let Some(extension) = inner.extension() {
        value.push(".");
        value.push(extension);
    }
    value.into()
}
