//! Playback lasts for the lifetime of a tab or its player, whichever ends
//! first. The random loopback path serves exactly one known stored member.
//! Compressed members instead use a verified private file.
use smartzip_archive::session::{AccessCost, ArchiveSession};
use std::{io, process::Stdio, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    process::Command,
};
use tokio_util::sync::CancellationToken;

pub struct Playback {
    pub direct: bool,
    cancel: CancellationToken,
    pub done: Option<tokio::task::JoinHandle<Result<(), String>>>,
}
impl Drop for Playback {
    fn drop(&mut self) {
        self.cancel.cancel()
    }
}

fn player() -> Command {
    #[cfg(target_os = "macos")]
    {
        // Finder launches don't inherit the interactive shell's Nix PATH.
        for file in [
            std::env::var_os("HOME")
                .map(std::path::PathBuf::from)
                .unwrap_or_default()
                .join(".nix-profile/bin/mpv"),
            "/run/current-system/sw/bin/mpv".into(),
            "/opt/homebrew/bin/mpv".into(),
            "/usr/local/bin/mpv".into(),
        ] {
            if file.is_absolute() && file.is_file() {
                return Command::new(file);
            }
        }
    }
    Command::new("mpv")
}

pub async fn start(
    session: Arc<ArchiveSession>,
    index: u32,
    name: &str,
    size: u64,
    temporary: bool,
    cancel: CancellationToken,
) -> Result<Playback, String> {
    let direct = !temporary
        && size > 0
        && session
            .access_cost(index)
            .await
            .map_err(|e| e.to_string())?
            == AccessCost::Direct;
    let (mut server, mut file) = (None, None);
    let mut command = player();
    command
        .args([
            "--no-config",
            "--no-terminal",
            "--load-scripts=no",
            "--ytdl=no",
            "--autoload-files=no",
            "--demuxer=lavf",
            // mpv supplies the opened stream. Nested references in a media
            // container must not cause FFmpeg to fetch files or other URLs.
            "--demuxer-lavf-o=protocol_whitelist=data",
            "--force-window=immediate",
            "--title=SmartZip",
            "--",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    if direct {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .map_err(|e| e.to_string())?;
        let host = listener
            .local_addr()
            .map_err(|e| e.to_string())?
            .to_string();
        let path = format!("/{}/media", uuid::Uuid::new_v4().simple());
        command.arg(format!("http://{host}{path}"));
        server = Some((
            listener,
            Arc::new(Source {
                host,
                path,
                size,
                session,
                index,
                mime: mime(name),
                cancel: cancel.clone(),
            }),
        ));
    } else {
        let temp = smartzip_archive::safety::private_directory()
            .prefix("smartzip-play-")
            .tempdir()
            .map_err(|e| e.to_string())?;
        let path =
            crate::archive_browser::export(&session, index, temp.path(), cancel.clone()).await?;
        command.arg(path);
        file = Some(temp);
    }
    if cancel.is_cancelled() {
        return Err("已取消".into());
    }
    let mut child = command
        .spawn()
        .map_err(|e| format!("未能打开 mpv：{e}，可改用外部应用打开"))?;
    let token = cancel.clone();
    let done = tokio::spawn(async move {
        let _keep_file = file;
        let _stop = token.clone().drop_guard();
        let serve = async move {
            match server {
                Some((listener, source)) => serve(listener, source).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            _=token.cancelled()=>{let _=child.kill().await;Ok(())}
            res=child.wait()=>if res.map_err(|e|e.to_string())?.success(){Ok(())}else{Err("播放失败，可尝试提取后再播放".into())},
            error=serve=>Err(error.to_string()),
        }
    });
    Ok(Playback {
        direct,
        cancel,
        done: Some(done),
    })
}
fn mime(name: &str) -> &'static str {
    match name
        .rsplit('.')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "mp4" | "m4v" => "video/mp4",
        "mov" => "video/quicktime",
        "webm" => "video/webm",
        "mkv" => "video/x-matroska",
        "m4a" => "audio/mp4",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "flac" => "audio/flac",
        "ogg" => "audio/ogg",
        _ => "application/octet-stream",
    }
}
struct Source {
    host: String,
    path: String,
    mime: &'static str,
    size: u64,
    index: u32,
    session: Arc<ArchiveSession>,
    cancel: CancellationToken,
}

async fn serve(listener: TcpListener, source: Arc<Source>) -> io::Error {
    let mut clients = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            res=listener.accept()=>{
                let (stream,_)=match res{Ok(peer)=>peer,Err(error)=>return error};
                if clients.len()>=8 {continue}
                let source=source.clone();
                clients.spawn(async move{let _=respond(stream,&source).await;});
            }
            _=clients.join_next(),if !clients.is_empty()=>{}
        }
    }
}
fn range(text: &str, size: u64) -> Option<(u64, u64)> {
    let (a, b) = text.strip_prefix("bytes=")?.split_once('-')?;
    if a.is_empty() {
        let n = b.parse::<u64>().ok()?;
        return (n != 0 && size != 0).then_some((size.saturating_sub(n), size));
    }
    let first = a.parse::<u64>().ok()?;
    let end = if b.is_empty() {
        size
    } else {
        b.parse::<u64>().ok()?.saturating_add(1).min(size)
    };
    (first < end).then_some((first, end))
}
async fn respond(mut stream: TcpStream, source: &Source) -> io::Result<()> {
    let mut packet = [0; 8192];
    let len = tokio::time::timeout(Duration::from_secs(5), async {
        let mut pos = 0;
        while pos < packet.len() {
            let n = stream.read(&mut packet[pos..]).await?;
            if n == 0 {
                break;
            }
            pos += n;
            if packet[..pos].windows(4).any(|b| b == b"\r\n\r\n") {
                return Ok::<usize, io::Error>(pos);
            }
        }
        Ok(0)
    })
    .await??;
    let Some((request, _)) = std::str::from_utf8(&packet[..len])
        .ok()
        .and_then(|s| s.split_once("\r\n\r\n"))
    else {
        return Ok(());
    };
    let mut lines = request.split("\r\n");
    let mut fields = lines.next().unwrap_or_default().split_whitespace();
    let method = fields.next();
    let path = fields.next();
    let (mut host, mut requested) = (None, None);
    for (k, v) in lines.filter_map(|s| s.split_once(':')) {
        if k.eq_ignore_ascii_case("host") {
            host = Some(v.trim())
        }
        if k.eq_ignore_ascii_case("range") && requested.replace(v.trim()).is_some() {
            return Ok(());
        }
    }
    if host != Some(&source.host)
        || path != Some(&source.path)
        || !matches!(method, Some("GET" | "HEAD"))
    {
        return stream
            .write_all(b"HTTP/1.1 404 Not Found\r\nConnection: close\r\nContent-Length: 0\r\n\r\n")
            .await;
    }
    let size = source.size;
    let (mut pos, end, header) = if let Some(r) = requested {
        let Some((pos, end)) = range(r, size) else {
            return stream.write_all(format!("HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{size}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes()).await;
        };
        (
            pos,
            end,
            format!(
                "206 Partial Content\r\nContent-Range: bytes {pos}-{}/{size}",
                end - 1
            ),
        )
    } else {
        (0, size, "200 OK".to_owned())
    };
    stream.write_all(format!("HTTP/1.1 {header}\r\nAccept-Ranges: bytes\r\nCache-Control: no-store\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",source.mime,end-pos).as_bytes()).await?;
    if method == Some("HEAD") {
        return Ok(());
    }
    while pos < end {
        let Ok(chunk) = source
            .session
            .read_range(
                source.index,
                pos,
                (end - pos).min(256 * 1024) as usize,
                source.cancel.clone(),
            )
            .await
        else {
            break;
        };
        if chunk.bytes.is_empty() {
            break;
        }
        pos += chunk.bytes.len() as u64;
        stream.write_all(&chunk.bytes).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn seek_boundaries() {
        for (value, expected) in [
            ("bytes=7-", Some((7, 11))),
            ("bytes=-1", Some((10, 11))),
            ("bytes=-0", None),
            ("bytes=2-128", Some((2, 11))),
            ("bytes=11-", None),
            ("bytes=0-3,6-7", None),
            ("bytes=0-0", Some((0, 1))),
            ("bytes=7-4", None),
        ] {
            assert_eq!(super::range(value, 11), expected)
        }
    }
}

#[cfg(test)]
mod live {
    use super::*;
    use smartzip_archive::session::OpenOptions;
    use std::{fs, io::Write};
    use zip::{write::SimpleFileOptions, CompressionMethod, ZipWriter};
    async fn http(host: &str, request: &str) -> Vec<u8> {
        let mut connection = TcpStream::connect(host).await.unwrap();
        connection.write_all(request.as_bytes()).await.unwrap();
        let mut out = Vec::new();
        connection.read_to_end(&mut out).await.unwrap();
        out
    }
    #[tokio::test]
    #[ignore = "native worker, ffmpeg and mpv"]
    async fn stored_media_seeks_from_end_and_skips_materialization() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("zip.zip");
        let movie = temp.path().join("test.mp4");
        assert!(Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=duration=8:size=640x480:rate=30",
                "-c:v",
                "mpeg4"
            ])
            .arg(&movie)
            .status()
            .await
            .unwrap()
            .success());
        let source = fs::read(movie).unwrap();
        assert!(
            source.len() > 256 * 1024,
            "exercise several range requests, not the all-at-once verified branch"
        );
        let mut zip = ZipWriter::new(fs::File::create(&path).unwrap());
        for (n, method) in [
            ("raw", CompressionMethod::Stored),
            ("compressed", CompressionMethod::Deflated),
        ] {
            zip.start_file(
                format!("{n}.mp4"),
                SimpleFileOptions::default().compression_method(method),
            )
            .unwrap();
            zip.write_all(&source).unwrap();
        }
        zip.finish().unwrap();
        let session = Arc::new(
            ArchiveSession::open(OpenOptions::local(&path).unwrap(), CancellationToken::new())
                .await
                .unwrap(),
        );
        assert_eq!(session.access_cost(0).await.unwrap(), AccessCost::Direct);
        assert_ne!(session.access_cost(1).await.unwrap(), AccessCost::Direct);
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let host = listener.local_addr().unwrap().to_string();
        let object = Arc::new(Source {
            session: session.clone(),
            host: host.clone(),
            index: 0,
            size: source.len() as u64,
            path: "/test/media".into(),
            mime: "video/mp4",
            cancel: CancellationToken::new(),
        });
        let server = tokio::spawn(serve(listener, object));
        let response = http(
            &host,
            &format!("GET /test/media HTTP/1.1\r\nHost: {host}\r\nRange: bytes=-2048\r\n\r\n"),
        )
        .await;
        assert!(response.starts_with(b"HTTP/1.1 206"));
        assert!(response.ends_with(&source[source.len() - 2048..]));
        for (bad_host, bad_path) in [
            ("example.invalid", "/test/media"),
            (host.as_str(), "/other"),
        ] {
            let res = http(
                &host,
                &format!("GET {bad_path} HTTP/1.1\r\nHost: {bad_host}\r\n\r\n"),
            )
            .await;
            assert!(res.starts_with(b"HTTP/1.1 404"));
        }
        let mut decoder = player();
        decoder
            .args([
                "--no-config",
                "--no-audio",
                "--vo=null",
                "--frames=3",
                "--start=4",
                "--demuxer=lavf",
                "--demuxer-lavf-o=protocol_whitelist=data",
                "--",
            ])
            .arg(format!("http://{host}/test/media"))
            .kill_on_drop(true);
        let output = tokio::time::timeout(Duration::from_secs(12), decoder.output())
            .await
            .unwrap()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("Video"));
        server.abort();
        assert!(session.metrics().direct_bytes > 2048);
        assert_eq!(session.metrics().temporary_bytes_written, 0);
        assert_eq!(session.metrics().decode_calls, 0);
        let root = temp.path().join("play");
        fs::create_dir(&root).unwrap();
        let opened = crate::archive_browser::export(&session, 1, &root, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(fs::read(opened).unwrap(), source);
        assert_eq!(session.metrics().decode_calls, 1);
    }
}
