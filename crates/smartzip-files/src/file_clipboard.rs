//! File offers are independent of GPUI's text/image clipboard. One worker
//! owns the native connection across windows, serializing copy, ownership
//! checks and paste without blocking drawing on another clipboard owner.
use anyhow::{Context, Result};
use std::{future::Future, os::unix::ffi::OsStringExt};
use std::{path::PathBuf, sync::LazyLock};

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Files {
    pub paths: Vec<PathBuf>,
    pub others: Vec<String>,
    pub cut: bool,
}

#[cfg(any(target_os = "macos", target_os = "linux", test))]
fn parse<'a>(lines: impl Iterator<Item = &'a str>, cut: bool) -> Option<Files> {
    let mut files = Files {
        cut,
        ..Default::default()
    };
    for line in lines.filter(|s| !s.is_empty() && !s.starts_with('#')) {
        if let Some(path) = local_path_of(line)
            .filter(|p| p.is_absolute() && !p.as_os_str().as_encoded_bytes().contains(&0))
        {
            files.paths.push(path);
        } else {
            files.others.push(line.to_owned());
        }
    }
    if !files.others.is_empty() {
        files.cut = false;
    }
    (!files.paths.is_empty() || !files.others.is_empty()).then_some(files)
}

type Action = Box<dyn FnOnce(&mut native::Board) + Send>;
static QUEUE: LazyLock<Result<flume::Sender<Action>, std::io::Error>> = LazyLock::new(|| {
    let (send, receive) = flume::bounded::<Action>(16);
    std::thread::Builder::new()
        .name("file-clipboard".into())
        .spawn(move || {
            let mut board = native::Board::default();
            while let Ok(action) = receive.recv() {
                #[cfg(target_os = "macos")]
                objc2::rc::autoreleasepool(|_| action(&mut board));
                #[cfg(not(target_os = "macos"))]
                action(&mut board);
            }
        })?;
    Ok(send)
});

fn request<T: Send + 'static>(
    op: impl FnOnce(&mut native::Board) -> Result<T> + Send + 'static,
) -> impl Future<Output = Result<T>> + Send + 'static {
    // Queue at the call, not the first poll: an immediate Paste must see
    // the Copy that preceded it even when the window has since closed.
    let (send, receive) = flume::bounded(1);
    let queued = QUEUE.as_ref().is_ok_and(|q| {
        q.try_send(Box::new(move |board| {
            let _ = send.send(op(board));
        }))
        .is_ok()
    });
    async move {
        anyhow::ensure!(queued, "file clipboard unavailable");
        receive
            .recv_async()
            .await
            .context("file clipboard stopped")?
    }
}

pub fn read() -> impl Future<Output = Result<Option<Files>>> {
    request(native::Board::read)
}
pub fn write(paths: Vec<PathBuf>, cut: bool) -> impl Future<Output = Result<()>> {
    request(move |board| {
        anyhow::ensure!(
            !paths.is_empty() && paths.iter().all(|path| path.is_absolute()),
            "expected local paths"
        );
        board.write(&paths, cut)
    })
}
pub fn owns() -> impl Future<Output = Result<bool>> {
    request(native::Board::owns)
}
pub fn clear() -> impl Future<Output = Result<()>> {
    request(native::Board::clear)
}

#[cfg(target_os = "macos")]
mod native {
    use super::*;
    use objc2::runtime::ProtocolObject;
    use objc2_app_kit::{NSPasteboard, NSPasteboardWriting};
    use objc2_foundation::{NSArray, NSString, NSURL};

    pub(super) struct Board {
        pasteboard: objc2::rc::Retained<NSPasteboard>,
        written: Option<isize>,
    }

    impl Default for Board {
        fn default() -> Self {
            Self {
                pasteboard: NSPasteboard::generalPasteboard(),
                written: None,
            }
        }
    }

    #[test]
    fn file_urls_are_read_as_copies_and_lost_ownership_never_clears_the_new_offer() {
        let board = NSPasteboard::pasteboardWithUniqueName();
        let mut source = Board {
            pasteboard: board.clone(),
            written: None,
        };
        let mut other = Board {
            pasteboard: board.clone(),
            written: None,
        };
        let dir = tempfile::tempdir().unwrap();
        let files = [
            dir.path().join("foo#1 ??.txt"),
            dir.path().join("资料 🦀.txt"),
        ];
        for path in &files {
            std::fs::write(path, "demo").unwrap();
        }
        source.write(&files, true).unwrap();
        assert!(source.owns().unwrap());
        let read = other.read().unwrap().unwrap();
        assert_eq!(read.paths, files);
        assert!(!read.cut);
        other.write(&files[1..], false).unwrap();
        assert!(!source.owns().unwrap());
        source.clear().unwrap();
        assert_eq!(other.read().unwrap().unwrap().paths, files[1..]);
        other.clear().unwrap();
        assert!(source.read().unwrap().is_none());
    }
    impl Board {
        pub fn write(&mut self, paths: &[PathBuf], _: bool) -> Result<()> {
            let urls = paths
                .iter()
                .map(NSURL::from_file_path)
                .collect::<Option<Vec<_>>>()
                .context("file URL")?;
            let items = urls
                .iter()
                .map(|url| ProtocolObject::<dyn NSPasteboardWriting>::from_ref(&**url))
                .collect::<Vec<_>>();
            let board = &self.pasteboard;
            board.clearContents();
            anyhow::ensure!(
                board.writeObjects(&NSArray::from_slice(&items)),
                "cannot publish file URLs"
            );
            self.written = Some(board.changeCount());
            Ok(())
        }

        pub fn read(&mut self) -> Result<Option<Files>> {
            let board = &self.pasteboard;
            let before = board.changeCount();
            let Some(items) = board.pasteboardItems() else {
                return Ok(None);
            };
            let file = NSString::from_str("public.file-url");
            let urls = items
                .iter()
                .filter_map(|item| item.stringForType(&file).map(|url| url.to_string()))
                .collect::<Vec<_>>();
            anyhow::ensure!(before == board.changeCount(), "clipboard changed");
            // Finder publishes file URLs as a copy. Cut is internal only.
            Ok(parse(urls.iter().map(String::as_str), false))
        }

        #[allow(
            clippy::unnecessary_wraps,
            reason = "same worker entry point as fallible Linux clipboard queries"
        )]
        pub fn owns(&mut self) -> Result<bool> {
            Ok(self.written == Some(self.pasteboard.changeCount()))
        }

        pub fn clear(&mut self) -> Result<()> {
            if self.owns()? {
                self.pasteboard.clearContents();
            }
            self.written = None;
            Ok(())
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod native {
    use super::*;
    #[derive(Default)]
    pub(super) struct Board;
    impl Board {
        pub fn write(&mut self, _: &[PathBuf], _: bool) -> Result<()> {
            anyhow::bail!("system file clipboard unavailable")
        }
        pub fn read(&mut self) -> Result<Option<Files>> {
            Ok(None)
        }
        pub fn owns(&mut self) -> Result<bool> {
            Ok(false)
        }
        pub fn clear(&mut self) -> Result<()> {
            Ok(())
        }
    }
}

#[cfg(any(target_os = "linux", test))]
fn text_of(paths: &[PathBuf]) -> String {
    paths
        .iter()
        .map(|path| path.to_str().map_or_else(|| file_uri(path), str::to_owned))
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(any(target_os = "linux", test))]
fn gnome(data: &str) -> Option<Files> {
    let mut lines = data.lines();
    let cut = match lines.next()? {
        "cut" => true,
        "copy" => false,
        _ => return None,
    };
    parse(lines, cut)
}

#[cfg(target_os = "linux")]
mod native {
    use super::*;
    use clipboard_rs::{Clipboard, ClipboardContent, ClipboardContext};
    const GNOME: &str = "x-special/gnome-copied-files";
    const KDE: &str = "application/x-kde-cutselection";
    const URIS: &str = "text/uri-list";
    const OWNER: &str = "application/x-fileflux-file-offer";

    #[derive(Default)]
    pub(super) struct Board {
        clip: Option<ClipboardContext>,
        serial: u64,
        written: Option<Vec<u8>>,
    }
    impl Board {
        fn clipboard(&mut self) -> Result<&ClipboardContext> {
            if self.clip.is_none() {
                self.clip = Some(ClipboardContext::new().map_err(anyhow::Error::from_boxed)?);
            }
            Ok(self.clip.as_ref().expect("opened clipboard"))
        }

        pub fn write(&mut self, paths: &[PathBuf], cut: bool) -> Result<()> {
            let uris = paths.iter().map(|path| file_uri(path)).collect::<Vec<_>>();
            self.serial = self.serial.wrapping_add(1);
            let token = format!("{}:{}", std::process::id(), self.serial).into_bytes();
            let offer = |kind: &str, data: Vec<u8>| ClipboardContent::Other(kind.to_owned(), data);
            let action = if cut { "cut" } else { "copy" };
            self.clipboard()?
                .set(vec![
                    offer(GNOME, format!("{action}\n{}", uris.join("\n")).into_bytes()),
                    offer(KDE, vec![if cut { b'1' } else { b'0' }]),
                    offer(URIS, format!("{}\r\n", uris.join("\r\n")).into_bytes()),
                    offer(OWNER, token.clone()),
                    ClipboardContent::Text(text_of(paths)),
                ])
                .map_err(anyhow::Error::from_boxed)?;
            self.written = Some(token);
            Ok(())
        }

        pub fn read(&mut self) -> Result<Option<Files>> {
            let clip = self.clipboard()?;
            let formats = clip
                .available_formats()
                .map_err(anyhow::Error::from_boxed)?;
            let has = |kind: &str| formats.iter().any(|f| f == kind);
            let get = |kind: &str| clip.get_buffer(kind).map_err(anyhow::Error::from_boxed);
            if has(GNOME) {
                return Ok(gnome(std::str::from_utf8(&get(GNOME)?)?));
            }
            if !has(URIS) {
                return Ok(None);
            }
            let urls = get(URIS)?;
            let cut = has(KDE) && get(KDE)? == b"1";
            // KDE publishes the action separately. Never apply it to paths
            // read from a previous clipboard owner.
            if cut {
                anyhow::ensure!(urls == get(URIS)?, "clipboard changed");
            }
            Ok(parse(std::str::from_utf8(&urls)?.lines(), cut))
        }
        pub fn owns(&mut self) -> Result<bool> {
            let Some(token) = self.written.clone() else {
                return Ok(false);
            };
            let clip = self.clipboard()?;
            if !clip
                .available_formats()
                .map_err(anyhow::Error::from_boxed)?
                .iter()
                .any(|f| f == OWNER)
            {
                return Ok(false);
            }
            Ok(clip.get_buffer(OWNER).map_err(anyhow::Error::from_boxed)? == token)
        }
        pub fn clear(&mut self) -> Result<()> {
            if self.owns()? {
                self.clipboard()?
                    .clear()
                    .map_err(anyhow::Error::from_boxed)?;
            }
            self.written = None;
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn move_needs_an_unambiguous_local_offer() {
        let paths = vec![PathBuf::from("/a b"), PathBuf::from("/双#1")];
        let offer = gnome("cut\nfile:///a%20b\nfile://localhost/%E5%8F%8C%231").unwrap();
        assert_eq!(offer.paths, paths);
        assert!(offer.cut);
        let mixed = gnome(
            "cut\r\nfile:///ok\r\nsftp://server/secret\r\nfile://elsewhere/n\r\nfile:///bad%00name",
        )
        .unwrap();
        assert_eq!(mixed.paths, vec![PathBuf::from("/ok")]);
        assert_eq!(mixed.others.len(), 3);
        assert!(!mixed.cut);
        assert!(gnome("cut").is_none());
        assert!(gnome("move\nfile:///n").is_none());
        assert!(
            !parse("#comment\r\nfile:///ok\r\n".lines(), false)
                .unwrap()
                .cut
        );
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_paths_round_trip_without_loss() {
        let paths = vec![
            PathBuf::from("/data/a b.txt"),
            PathBuf::from(std::ffi::OsString::from_vec(b"/data/lat\xe9.txt".to_vec())),
        ];
        assert_eq!(text_of(&paths), "/data/a b.txt\nfile:///data/lat%E9.txt");
        assert_eq!(
            gnome("copy\nfile:///data/a%20b.txt\nfile:///data/lat%E9.txt")
                .unwrap()
                .paths,
            paths
        );
    }
}

fn local_path_of(line: &str) -> Option<PathBuf> {
    let rest = line.strip_prefix("file://")?;
    let (host, path) = rest.split_at(rest.find('/')?);
    if !host.is_empty()
        && !host.eq_ignore_ascii_case("localhost")
        && !rustix::system::uname()
            .nodename()
            .to_bytes()
            .eq_ignore_ascii_case(host.as_bytes())
    {
        return None;
    }
    Some(std::ffi::OsString::from_vec(percent_encoding::percent_decode_str(path).collect()).into())
}
#[cfg(any(target_os = "linux", test))]
fn file_uri(path: &std::path::Path) -> String {
    use percent_encoding::{percent_encode, NON_ALPHANUMERIC};
    const SAFE: &percent_encoding::AsciiSet = &NON_ALPHANUMERIC
        .remove(b'/')
        .remove(b'-')
        .remove(b'.')
        .remove(b'_')
        .remove(b'~');
    format!(
        "file://{}",
        percent_encode(path.as_os_str().as_encoded_bytes(), SAFE)
    )
}
