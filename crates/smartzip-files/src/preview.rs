use gpui::{div, img, prelude::*, px, AnyElement, ElementId, ImageSource, ObjectFit, SharedString};
use gpui_base::text::TextView;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviewKind {
    Image,
    Plain,
    Markdown,
    Html,
    Document,
    Media,
    Archive,
    Unknown,
}
impl PreviewKind {
    pub fn for_name(name: &str) -> Self {
        let ext = name
            .rsplit(['.', '/', '\\'])
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        match ext.as_str() {
            "jpeg" | "jpg" | "png" | "gif" | "webp" | "bmp" | "ico" | "tiff" | "tif" | "avif"
            | "heic" | "heif" | "svg" => Self::Image,
            "md" | "markdown" | "mdown" | "mkd" => Self::Markdown,
            "html" | "htm" | "xhtml" => Self::Html,
            "pdf" | "doc" | "docx" | "xlsx" | "pptx" | "rtf" | "odt" | "epub" | "ods" | "odp" => {
                Self::Document
            }
            "mp4" | "mov" | "m4v" | "mkv" | "webm" | "avi" | "wmv" | "m4a" | "mp3" | "aac"
            | "flac" | "wav" | "opus" | "ogg" | "oga" | "ts" | "m2ts" | "wma" => Self::Media,
            "zip" | "7z" | "rar" | "gz" | "bz2" | "xz" | "zst" | "tar" | "tgz" | "tbz" | "iso"
            | "dmg" | "001" | "wim" | "cbz" | "cbr" | "cb7" | "jar" | "apk" | "xar" | "lha"
            | "lzh" => Self::Archive,
            "txt" | "rs" | "py" | "tsv" | "js" | "jsx" | "tsx" | "css" | "sql" | "log" | "json"
            | "jsonl" | "xml" | "csv" | "java" | "c" | "h" | "cpp" | "sh" | "ini" | "toml"
            | "yaml" | "yml" | "nix" | "go" | "srt" | "ass" | "vtt" | "conf" | "license"
            | "readme" => Self::Plain,
            _ => Self::Unknown,
        }
    }
}

pub fn picture(source: impl Into<ImageSource>, zoom: f32) -> AnyElement {
    let image = img(source).size_full().object_fit(ObjectFit::Contain);
    if (zoom - 1.).abs() < 0.01 {
        return image.into_any_element();
    }
    div()
        .id("zoomed-picture")
        .size_full()
        .overflow_scroll()
        .child(
            div()
                .w(gpui::relative(zoom))
                .h(gpui::relative(zoom))
                .flex_shrink_0()
                .child(image),
        )
        .into_any_element()
}

/// Archive contents cannot load local or network resources while being drawn.
/// Link activation is explicit, and shell/application URL schemes are excluded.
pub fn document(
    id: impl Into<ElementId>,
    kind: PreviewKind,
    text: impl Into<SharedString>,
) -> AnyElement {
    let text = text.into();
    let page = match kind {
        PreviewKind::Markdown => TextView::markdown(id, text).markdown_raw_html(false),
        PreviewKind::Html => TextView::html(id, text),
        _ => {
            let escaped = text
                .replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('>', "&gt;");
            TextView::html(id, format!("<pre><code>{escaped}</code></pre>"))
        }
    };
    div()
        .size_full()
        .min_h_0()
        .p(px(8.))
        .child(
            page.selectable(true)
                .scrollable(true)
                .image_source(|_| ImageSource::Custom(std::sync::Arc::new(|_, _| None)))
                .on_link_click(|url, _, _, cx| {
                    if url.starts_with("https://") || url.starts_with("http://") {
                        cx.open_url(url);
                    }
                }),
        )
        .into_any_element()
}
