//! File glyphs use flat fills at all sizes. The sidebar uses the unframed
//! folder mark; the app tile is reserved for OS surfaces.
use gpui::{img, prelude::*, px, Image, ImageFormat, Img};
use smartzip_files::{Node, PreviewKind};
use std::sync::{Arc, LazyLock};

macro_rules! badge {
    ($name:ident, $source:literal) => {
        pub(crate) fn $name(size: f32) -> Img {
            static ICON: LazyLock<Arc<Image>> = LazyLock::new(|| {
                Arc::new(Image::from_bytes(
                    ImageFormat::Svg,
                    include_bytes!(concat!("../../../resources/icons/files/", $source, ".svg"))
                        .to_vec(),
                ))
            });
            img(ICON.clone()).size(px(size)).flex_shrink_0()
        }
    };
}
badge!(app, "brand");
badge!(folder, "folder");
badge!(archive, "archive");
badge!(picture, "picture");
badge!(video, "video");
badge!(audio, "audio");
badge!(text, "text");
badge!(document, "document");
badge!(unknown, "unknown");

pub(crate) fn file(node: &Node, size: f32) -> Img {
    if node.directory {
        return folder(size);
    }
    match PreviewKind::for_name(&node.name) {
        PreviewKind::Image => picture(size),
        PreviewKind::Archive => archive(size),
        PreviewKind::Media => {
            if matches!(
                node.extension(),
                "aac" | "mp3" | "opus" | "flac" | "ogg" | "oga" | "wav" | "wma" | "m4a"
            ) {
                audio(size)
            } else {
                video(size)
            }
        }
        PreviewKind::Document => document(size),
        PreviewKind::Plain | PreviewKind::Html | PreviewKind::Markdown => text(size),
        _ => unknown(size),
    }
}
