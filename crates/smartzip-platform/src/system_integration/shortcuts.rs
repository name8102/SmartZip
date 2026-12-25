//! Device-local menu, separate from synchronized preset definitions. Only
//! structured arguments cross the platform boundary, never command templates.
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum QuickIntent {
    Browse,
    Create,
    Extract,
}

impl QuickIntent {
    pub fn flag(self) -> &'static str {
        match self {
            Self::Browse => "--browse",
            Self::Create => "--create",
            Self::Extract => "--quick-extract",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuickAction {
    pub action: QuickIntent,
    pub preset: Option<String>,
    pub label: String,
}

pub fn default_quick_actions() -> Vec<QuickAction> {
    use QuickIntent::*;
    [
        (Browse, "浏览归档"),
        (Extract, "快速解压"),
        (Create, "新建压缩包"),
    ]
    .into_iter()
    .map(|(action, label)| QuickAction {
        action,
        label: label.into(),
        preset: None,
    })
    .collect()
}

pub const MAX_ACTIONS: usize = 32;

pub fn validate_actions(items: &[QuickAction]) -> io::Result<()> {
    if items.len() > MAX_ACTIONS {
        return Err(io::Error::other("快捷操作最多 32 项"));
    }
    for (i, item) in items.iter().enumerate() {
        if item.label.trim().is_empty()
            || item.label.len() > 128
            || item.label.chars().any(char::is_control)
        {
            return Err(io::Error::other(
                "操作名称不能为空、含控制字符或超过 128 字节",
            ));
        }
        if items[..i].iter().any(|other| other.label == item.label) {
            return Err(io::Error::other("快捷操作名称不能重复"));
        }
        if let Some(name) = &item.preset {
            if item.action == QuickIntent::Browse
                || name.is_empty()
                || name.starts_with("--")
                || name.len() > 80
                || !name
                    .chars()
                    .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_'))
            {
                return Err(io::Error::other("快捷操作绑定的预设名无效"));
            }
        }
    }
    Ok(())
}

fn menu_path() -> io::Result<PathBuf> {
    Ok(crate::PlatformPaths::try_new()?
        .config_dir
        .join("quick-actions.json"))
}

fn read(path: &Path) -> io::Result<Vec<QuickAction>> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(default_quick_actions()),
        Err(error) => return Err(error),
    };
    let items: Vec<QuickAction> = serde_json::from_slice(&bytes)
        .map_err(|_| io::Error::other("快捷菜单配置无效，请检查 quick-actions.json"))?;
    validate_actions(&items)?;
    Ok(items)
}

pub fn quick_actions() -> io::Result<Vec<QuickAction>> {
    read(&menu_path()?)
}

pub fn save_quick_actions(items: &[QuickAction]) -> io::Result<()> {
    write(&menu_path()?, items)
}

fn write(path: &Path, items: &[QuickAction]) -> io::Result<()> {
    validate_actions(items)?;
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("快捷菜单路径无效"))?;
    fs::create_dir_all(parent)?;
    if path.is_symlink() {
        return Err(io::Error::other("拒绝替换快捷菜单符号链接"));
    }
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    file.write_all(&serde_json::to_vec_pretty(items)?)?;
    file.as_file().sync_all()?;
    file.persist(path).map_err(|e| e.error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn preserves_custom_order_and_all_disabled_across_restarts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("menu.json");
        let mut items = read(&path).unwrap();
        items.reverse();
        items[0].preset = Some("我的方案_1".into());
        items[0].label = "主机 / ‘归档’ $%".into();
        write(&path, &items).unwrap();
        assert_eq!(read(&path).unwrap(), items);
        let mut invalid = items.clone();
        invalid[0].preset = Some("invalid\nExec=sh".into());
        assert!(write(&path, &invalid).is_err());
        invalid[0].preset = None;
        invalid[0].label = invalid[1].label.clone();
        assert!(write(&path, &invalid).is_err());
        assert_eq!(read(&path).unwrap(), items);
        write(&path, &[]).unwrap();
        assert!(read(&path).unwrap().is_empty());
    }
}
