//! Passive, bounded member viewing. No shell, network, or local document
//! resources are invoked just because the selection changed.
use gpui::RenderImage;
use smartzip_archive::session::{AccessCost, ArchiveSession};
use smartzip_core::SmartZipError;
use smartzip_files::PreviewKind;
use std::{
    collections::VecDeque,
    io::{Cursor, Read},
    sync::{Arc, LazyLock},
};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

const IMAGE_LIMIT: usize = 64 * 1024 * 1024;
const TEXT_LIMIT: usize = 512 * 1024;
const PIXELS: u64 = 64 * 1024 * 1024;
const RENDER_BUDGET: usize = 96 * 1024 * 1024;
static DECODERS: LazyLock<Semaphore> = LazyLock::new(|| Semaphore::new(2));

#[derive(Clone)]
pub(crate) enum Content {
    Picture {
        image: Arc<RenderImage>,
        thumb: Arc<RenderImage>,
        width: u32,
        height: u32,
    },
    Text {
        kind: PreviewKind,
        text: gpui::SharedString,
        clipped: bool,
        encoding: String,
    },
    Media(AccessCost),
    Container,
    External,
}
impl Content {
    fn weight(&self) -> usize {
        match self {
            Self::Picture { image, thumb, .. } => [image, thumb]
                .into_iter()
                .map(|i| i.as_bytes(0).map_or(0, <[u8]>::len))
                .sum(),
            Self::Text { text, .. } => text.len(),
            _ => 0,
        }
    }
    fn release(self, cx: &mut gpui::App) {
        if let Content::Picture { image, thumb, .. } = self {
            cx.drop_image(image, None);
            cx.drop_image(thumb, None);
        }
    }
}

#[derive(Debug)]
pub(crate) enum Issue {
    Password,
    Cancelled,
    Message(String),
}
impl From<SmartZipError> for Issue {
    fn from(value: SmartZipError) -> Self {
        match value {
            SmartZipError::Cancelled => Self::Cancelled,
            SmartZipError::PasswordRequired { .. }
            | SmartZipError::PasswordIndeterminate { .. }
            | SmartZipError::WrongPassword { .. } => Self::Password,
            SmartZipError::ResourceLimit { .. } => {
                Self::Message("文件超过预览限额，可选择提取后打开".into())
            }
            e => Self::Message(e.to_string()),
        }
    }
}
impl From<String> for Issue {
    fn from(value: String) -> Self {
        Self::Message(value)
    }
}

#[derive(Default)]
pub(crate) struct Cache {
    items: VecDeque<(u64, Content)>,
    size: usize,
    focused: Option<u64>,
    thumbs: VecDeque<(u64, Option<Arc<RenderImage>>)>,
}
impl Cache {
    pub fn pin(&mut self, index: Option<u64>) {
        self.focused = index;
    }
    pub fn thumbnail(&self, index: u64) -> Option<Arc<RenderImage>> {
        if let Some(Content::Picture { thumb, .. }) = self.get(index) {
            return Some(thumb.clone());
        }
        self.thumbs
            .iter()
            .find(|v| v.0 == index)
            .and_then(|v| v.1.clone())
    }
    pub fn attempted(&self, index: u64) -> bool {
        self.get(index).is_some() || self.thumbs.iter().any(|v| v.0 == index)
    }
    pub fn store_thumb(&mut self, index: u64, item: Option<Arc<RenderImage>>, cx: &mut gpui::App) {
        if self.thumbs.iter().any(|v| v.0 == index) {
            return;
        }
        self.thumbs.push_front((index, item));
        while self.thumbs.len() > 160 {
            if let Some((_, Some(image))) = self.thumbs.pop_back() {
                cx.drop_image(image, None)
            }
        }
    }
    pub fn get(&self, index: u64) -> Option<&Content> {
        self.items.iter().find(|v| v.0 == index).map(|v| &v.1)
    }
    pub fn touch(&mut self, index: u64) -> bool {
        if let Some(pos) = self.items.iter().position(|v| v.0 == index) {
            let item = self.items.remove(pos).unwrap();
            self.items.push_front(item);
            true
        } else {
            false
        }
    }
    pub fn push(&mut self, index: u64, item: Content, cx: &mut gpui::App) {
        if self.touch(index) {
            return;
        }
        self.size += item.weight();
        self.items.push_front((index, item));
        while self.items.len() > 1 && (self.items.len() > 64 || self.size > RENDER_BUDGET) {
            let Some(pos) = self
                .items
                .iter()
                .rposition(|(key, _)| Some(*key) != self.focused)
            else {
                break;
            };
            let (key, old) = self.items.remove(pos).expect("position in cache");
            self.size -= old.weight();
            if let Content::Picture { image, thumb, .. } = old {
                cx.drop_image(image, None);
                if self.thumbs.iter().any(|(k, _)| *k == key) {
                    cx.drop_image(thumb, None)
                } else {
                    self.store_thumb(key, Some(thumb), cx)
                }
            } else {
                old.release(cx)
            }
        }
    }
    pub fn clear(&mut self, cx: &mut gpui::App) {
        for (_, item) in self.items.drain(..) {
            item.release(cx)
        }
        for (_, image) in self.thumbs.drain(..) {
            if let Some(img) = image {
                cx.drop_image(img, None)
            }
        }
        self.size = 0;
        self.focused = None;
    }
}

pub(crate) async fn load(
    session: &ArchiveSession,
    index: u32,
    name: &str,
    cancel: CancellationToken,
) -> Result<Content, Issue> {
    let kind = PreviewKind::for_name(name);
    let size = session.file(index)?.uncompressed_size;
    if kind == PreviewKind::Media {
        return Ok(Content::Media(session.access_cost(index).await?));
    }
    if kind == PreviewKind::Archive {
        return Ok(Content::Container);
    }
    if matches!(kind, PreviewKind::Document | PreviewKind::Image)
        && size.is_some_and(|n| n > IMAGE_LIMIT as u64)
    {
        return Ok(Content::External);
    }
    // A faulty neighbor must not prevent reading the selected member.
    if let Err(SmartZipError::Cancelled) = session.prefetch_preview(index, cancel.clone()).await {
        return Err(Issue::Cancelled);
    }
    let (bytes, clipped) = if matches!(kind, PreviewKind::Image | PreviewKind::Document)
        || size.is_some_and(|n| n <= TEXT_LIMIT as u64)
    {
        (
            session
                .read_complete(index, IMAGE_LIMIT, cancel.clone())
                .await?,
            false,
        )
    } else {
        let prefix = session.prefix(index, TEXT_LIMIT, cancel.clone()).await?;
        (prefix.bytes, !prefix.eof)
    };
    render(bytes, name.to_owned(), kind, clipped, cancel).await
}
pub(crate) async fn load_local(
    path: std::path::PathBuf,
    version: smartzip_archive::write::Version,
    name: String,
    cancel: CancellationToken,
) -> Result<Content, Issue> {
    let kind = PreviewKind::for_name(&name);
    if matches!(kind, PreviewKind::Media | PreviewKind::Archive) {
        return Ok(Content::External);
    }
    let limit = if matches!(kind, PreviewKind::Image | PreviewKind::Document) {
        IMAGE_LIMIT
    } else {
        TEXT_LIMIT
    };
    if version.bytes > limit as u64 && limit == IMAGE_LIMIT {
        return Ok(Content::External);
    }
    let (bytes, clipped) = tokio::task::spawn_blocking(move || -> Result<_, String> {
        use std::io::Read;
        if smartzip_archive::write::Version::read(&path).map_err(|e| e.to_string())? != version {
            return Err("外部文件已更改，请重新添加".into());
        }
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW);
        }
        let file = options.open(path).map_err(|e| e.to_string())?;
        let mut bytes = Vec::new();
        file.take(limit as u64)
            .read_to_end(&mut bytes)
            .map_err(|e| e.to_string())?;
        Ok((bytes, version.bytes > limit as u64))
    })
    .await
    .map_err(|e| Issue::Message(e.to_string()))??;
    render(bytes, name, kind, clipped, cancel).await
}
async fn render(
    bytes: Vec<u8>,
    name: String,
    kind: PreviewKind,
    clipped: bool,
    cancel: CancellationToken,
) -> Result<Content, Issue> {
    let permit = tokio::select! {
        _=cancel.cancelled()=>return Err(Issue::Cancelled),
        p=DECODERS.acquire()=>p.map_err(|_|Issue::Cancelled)?,
    };
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        if cancel.is_cancelled() {
            return Err(Issue::Cancelled);
        }
        let result = decode(&bytes, &name, kind, clipped);
        if cancel.is_cancelled() {
            Err(Issue::Cancelled)
        } else {
            result.map_err(Into::into)
        }
    })
    .await
    .map_err(|e| Issue::Message(e.to_string()))?
}

fn render_image(mut pixels: image::RgbaImage) -> Arc<RenderImage> {
    for pixel in pixels.pixels_mut() {
        pixel.0.swap(0, 2)
    }
    Arc::new(RenderImage::new(vec![image::Frame::new(pixels)]))
}

fn decode(bytes: &[u8], name: &str, kind: PreviewKind, clipped: bool) -> Result<Content, String> {
    use image::ImageDecoder;
    if let Ok(format) = image::guess_format(bytes) {
        let reader = image::ImageReader::with_format(Cursor::new(bytes), format);
        let mut decoder = reader
            .into_decoder()
            .map_err(|_| "无法读取图片，此格式可用外部程序打开")?;
        let (width, height) = decoder.dimensions();
        if width == 0
            || height == 0
            || u64::from(width) * u64::from(height) > PIXELS
            || decoder.total_bytes() > PIXELS * 4
        {
            return Err("图片尺寸超出安全预览范围".into());
        }
        let orientation = decoder.orientation().ok();
        let mut image =
            image::DynamicImage::from_decoder(decoder).map_err(|_| "图片已损坏或不受支持")?;
        if let Some(orientation) = orientation {
            image.apply_orientation(orientation)
        }
        if width.max(height) > 2800 {
            image = image.thumbnail(2800, 2800);
        }
        let thumb = render_image(image.thumbnail(210, 150).into_rgba8());
        return Ok(Content::Picture {
            image: render_image(image.into_rgba8()),
            thumb,
            width,
            height,
        });
    }
    if kind == PreviewKind::Document {
        if let Some(body) = office_text(bytes, name)? {
            return Ok(Content::Text {
                kind: PreviewKind::Plain,
                text: body.into(),
                clipped: false,
                encoding: "文档文字".into(),
            });
        }
        return Ok(Content::External);
    }
    if bytes.starts_with(b"PK\x03\x04")
        || bytes.starts_with(b"7z\xbc\xaf\x27\x1c")
        || bytes.starts_with(b"Rar!")
    {
        return Ok(Content::Container);
    }
    if kind == PreviewKind::Image {
        return Ok(Content::External);
    }
    let (text, encoding) = if let Some((enc, skip)) = encoding_rs::Encoding::for_bom(bytes) {
        (
            enc.decode(&bytes[skip..]).0.into_owned(),
            enc.name().to_owned(),
        )
    } else if let Ok(text) = std::str::from_utf8(bytes) {
        (text.to_owned(), "UTF-8".into())
    } else if clipped && std::str::from_utf8(&bytes[..bytes.len().saturating_sub(3)]).is_ok() {
        (String::from_utf8_lossy(bytes).into_owned(), "UTF-8".into())
    } else {
        let detected = smartzip_encoding::ArchiveEncodingDetector::new().detect(bytes);
        let Some(text) = smartzip_encoding::decode_name(bytes, &detected.selected) else {
            return Ok(Content::External);
        };
        (text, detected.selected)
    };
    if text
        .chars()
        .any(|ch| ch.is_control() && !matches!(ch, '\n' | '\r' | '\t' | '\u{c}'))
    {
        return Ok(Content::External);
    }
    Ok(Content::Text {
        kind,
        text: text.into(),
        clipped,
        encoding,
    })
}

/// A bounded text view of XML office packages; never follow relationships,
/// render macros, or resolve an entity against an external document.
fn office_text(data: &[u8], name: &str) -> Result<Option<String>, String> {
    let path = match name
        .rsplit('.')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "docx" => "word/document.xml",
        "odt" | "ods" | "odp" => "content.xml",
        "xlsx" => "xl/sharedStrings.xml",
        "pptx" => "ppt/slides/slide1.xml",
        _ => return Ok(None),
    };
    let mut zip = zip::ZipArchive::new(Cursor::new(data)).map_err(|_| "文档容器不可读")?;
    let Ok(file) = zip.by_name(path) else {
        return Ok(None);
    };
    let mut xml = String::new();
    file.take((TEXT_LIMIT * 4) as u64)
        .read_to_string(&mut xml)
        .map_err(|_| "文档编码不可读")?;
    let mut text = String::new();
    for part in xml.split('<').skip(1) {
        let Some((tag, body)) = part.split_once('>') else {
            continue;
        };
        if matches!(
            tag,
            "/w:p" | "/text:p" | "/text:h" | "/si" | "/a:p" | "/table:table-row"
        ) {
            text.push('\n');
        }
        if matches!(tag, "w:tab/" | "/w:tc" | "/table:table-cell") {
            text.push('\t')
        }
        text.push_str(body.trim_end_matches(['\n', '\r']));
        if text.len() > TEXT_LIMIT {
            break;
        }
    }
    let clean = text
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&");
    Ok((!clean.trim().is_empty()).then_some(clean))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn text_preview_and_binary_boundaries() {
        assert!(matches!(
            decode(b"# title\n- item", "a.md", PreviewKind::Markdown, false),
            Ok(Content::Text {
                kind: PreviewKind::Markdown,
                ..
            })
        ));
        assert!(matches!(
            decode(b"abc\0", "data", PreviewKind::Unknown, false),
            Ok(Content::External)
        ));
        assert!(
            matches!(decode(b"\xff\xfe\x2d\x4e","a.txt",PreviewKind::Plain,false),Ok(Content::Text{text,..}) if text.as_ref()=="中")
        );
    }
}
