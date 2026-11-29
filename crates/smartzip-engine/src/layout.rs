//! Map catalog names to the final layout before making output.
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

pub(crate) struct Layout {
    pub prefix: PathBuf,
    strip: Option<PathBuf>,
    replacement: Option<PathBuf>,
}

impl Layout {
    pub fn new<'a>(
        paths: impl Iterator<Item = (&'a Path, bool)>,
        stem: &Path,
        policy: OutputLayoutPolicy,
        naming: SingleRootNamePolicy,
    ) -> Self {
        let mut top = std::collections::BTreeMap::new();
        for (path, dir) in paths {
            let mut components = path.components();
            if let Some(first) = components.next() {
                let is_folder = dir || components.next().is_some();
                top.entry(PathBuf::from(first.as_os_str()))
                    .and_modify(|previous| *previous |= is_folder)
                    .or_insert(is_folder);
            }
        }
        let mut layout = Self {
            prefix: stem.into(),
            strip: None,
            replacement: None,
        };
        if top.len() != 1
            || policy == OutputLayoutPolicy::Raw
            || naming == SingleRootNamePolicy::PreserveBoth
        {
            return layout;
        }
        let (name, directory) = top.into_iter().next().unwrap();
        if policy == OutputLayoutPolicy::Conservative && !directory {
            return layout;
        }
        if naming == SingleRootNamePolicy::PreferArchiveName
            || policy == OutputLayoutPolicy::Conservative
        {
            layout.strip = Some(name.clone());
            if !directory {
                layout.prefix.clear();
                layout.replacement = Some(with_file_extension(stem, &name));
            }
        } else {
            layout.prefix.clear();
            if directory {
                layout.prefix = name;
                layout.strip = Some(layout.prefix.clone());
            }
        }
        layout
    }

    pub fn map(&self, path: &Path) -> PathBuf {
        if let Some(remainder) = self.strip.as_ref().and_then(|s| path.strip_prefix(s).ok()) {
            if let Some(name) = &self.replacement {
                return self.prefix.join(name);
            }
            if remainder.as_os_str().is_empty() {
                return self.prefix.clone();
            }
            return self.prefix.join(remainder);
        }
        self.prefix.join(path)
    }
}

fn with_file_extension(stem: &Path, inner: &Path) -> PathBuf {
    inner
        .extension()
        .map_or_else(|| stem.into(), |ext| stem.with_extension(ext))
}
