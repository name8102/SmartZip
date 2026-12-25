use gpui::AssetSource;
use rust_embed::RustEmbed;

/// Local flat symbols take precedence only at the corresponding GPUI icon
/// paths. Input controls and other components keep their standard resources.
#[derive(RustEmbed)]
#[folder = "../../resources/icons/actions"]
#[prefix = "icons/"]
struct SmartZipIcons;

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Assets;

impl AssetSource for Assets {
    fn load(&self, path: &str) -> gpui::Result<Option<std::borrow::Cow<'static, [u8]>>> {
        if let Some(image) = SmartZipIcons::get(path) {
            return Ok(Some(image.data));
        }
        gpui::assets::Assets.load(path)
    }

    fn list(&self, path: &str) -> gpui::Result<Vec<gpui::SharedString>> {
        let mut paths = gpui::assets::Assets.list(path)?;
        paths.extend(
            SmartZipIcons::iter()
                .filter(|name| name.starts_with(path))
                .map(gpui::SharedString::from),
        );
        paths.sort();
        paths.dedup();
        paths.sort();
        paths.dedup();
        Ok(paths)
    }
}

#[cfg(test)]
mod tests {
    use super::{Assets, SmartZipIcons};
    use gpui::assets::IconName;
    use gpui::AssetSource;

    #[test]
    fn every_smartzip_icon_is_embedded() {
        let assets = Assets;
        for icon in [
            IconName::Check,
            IconName::File,
            IconName::ArrowUp,
            IconName::Archive,
            IconName::Copy,
            IconName::Download,
            IconName::Eye,
            IconName::ExternalLink,
            IconName::Folder,
            IconName::FolderPlus,
            IconName::Grid2x2,
            IconName::List,
            IconName::Lock,
            IconName::Maximize,
            IconName::Minus,
            IconName::PanelRight,
            IconName::Pencil,
            IconName::Play,
            IconName::Redo2,
            IconName::Save,
            IconName::Search,
            IconName::Trash,
            IconName::Undo2,
            IconName::ZoomIn,
            IconName::ZoomOut,
            IconName::ChevronUp,
            IconName::AppWindow,
            IconName::ChevronLeft,
            IconName::Clock,
            IconName::Cpu,
            IconName::Ellipsis,
            IconName::X,
            IconName::FileArchive,
            IconName::ChevronDown,
            IconName::ChevronRight,
            IconName::FolderOpen,
            IconName::FolderSearch,
            IconName::KeyRound,
            IconName::Layers,
            IconName::PackageOpen,
            IconName::PanelLeftOpen,
            IconName::Plus,
            IconName::ScanSearch,
            IconName::ShieldCheck,
            IconName::SlidersHorizontal,
        ] {
            assert!(
                assets.load(&icon.path()).unwrap().is_some()
                    && SmartZipIcons::get(&icon.path()).is_some(),
                "{}",
                icon.path()
            );
        }
    }
}

/// A static regular face avoids platform variable-font weight differences.
pub(crate) fn load_fonts(cx: &mut gpui::App) {
    if let Err(error) = cx.text_system().add_fonts(vec![std::borrow::Cow::Borrowed(
        include_bytes!("../../../resources/fonts/NotoSansCJKsc-Regular.otf").as_slice(),
    )]) {
        eprintln!("无法加载界面字体：{error}");
    }
}
