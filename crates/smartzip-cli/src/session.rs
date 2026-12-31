//! One process per caller-owned catalog. No ambient database, automatic path
//! discovery, stdout diagnostics, or passwords in process arguments.
use serde::Deserialize;
use serde_json::{json, Value};
use smartzip_archive::{
    session::{ArchiveSession, OpenOptions, StageControl},
    EntryKind,
};
use smartzip_core::{EncodingMode, SmartZipError};
use std::{
    io::{self, BufRead, Read, Write},
    path::PathBuf,
};
use tokio_util::sync::CancellationToken;

const MAX_CONTROL: u64 = 4 * 1024 * 1024;
const MAX_REPORT: usize = 64 * 1024 * 1024;
const MAX_MEMBERS: usize = 100_000;
type WireResult<T> = Result<T, &'static str>;

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    Open {
        protocol: smartzip_sdk::Protocol,
        payload: Option<String>,
        inputs: Vec<PathBuf>,
        password: Option<String>,
        encoding: Option<String>,
        temporary: Option<bool>,
        max_bytes: Option<u64>,
    },
    Read {
        index: u32,
        offset: u64,
        length: usize,
    },
    Prefix {
        index: u32,
        length: usize,
    },
    ExtractPartialControlled {
        members: Vec<u32>,
        output: PathBuf,
    },
    ExtractControlled {
        members: Vec<u32>,
        output: PathBuf,
    },
    ExtractPartial {
        members: Vec<u32>,
        output: PathBuf,
    },
    Extract {
        members: Vec<u32>,
        output: PathBuf,
    },
    Test {
        members: Option<Vec<u32>>,
    },
    Metrics,
    Release,
    Close,
}

fn error(e: SmartZipError) -> &'static str {
    use SmartZipError::*;
    match e {
        PasswordRequired { .. }
        | WrongPassword { .. }
        | PasswordIndeterminate { .. }
        | PasswordAttemptsExhausted { .. } => "password_required",
        UnsupportedCodec { .. } | UnsupportedFormat { .. } | UnsupportedContainer { .. } => {
            "unsupported"
        }
        Io { source, .. } if source.kind() == io::ErrorKind::AlreadyExists => "conflict",
        Io { .. } => "io",
        BackendProtocolError { backend, .. } if backend == "session" => "changed",
        ResourceLimit { .. } => "limit",
        CorruptedArchive { .. } | IncompleteVolumes { .. } | AmbiguousVolumes { .. } => "corrupt",
        UnsafeArchivePath { .. } => "invalid_member",
        StaleCatalog => "stale_catalog",
        Cancelled => "cancelled",
        _ => "unavailable",
    }
}

fn explicit(inputs: Vec<PathBuf>) -> WireResult<OpenOptions> {
    if inputs.len() > 4096 {
        return Err("limit");
    }
    let mut names = std::collections::HashSet::new();
    for path in &inputs {
        let name = path.file_name().ok_or("invalid_request")?;
        if !path.is_absolute() || !names.insert(name) {
            return Err("invalid_request");
        }
    }
    if inputs.is_empty() {
        return Err("invalid_request");
    }
    OpenOptions::authorized(inputs).map_err(error)
}

struct Reply {
    header: Vec<u8>,
    body: Vec<u8>,
}

impl Reply {
    fn json(value: Value) -> Self {
        Self {
            header: value.to_string().into_bytes(),
            body: vec![],
        }
    }
    fn catalog(session: &ArchiveSession) -> WireResult<Self> {
        if session.listing().entries.len() > MAX_MEMBERS {
            return Err("limit");
        }
        // Enforce the report limit before building another copy of the catalog.
        let mut header = format!(
            r#"{{"ok":true,"catalog_id":"{}","entries":["#,
            session.catalog_id()
        )
        .into_bytes();
        for (i, e) in session.listing().entries.iter().enumerate() {
            let n = e.native.as_ref().ok_or("unsupported")?;
            let kind = match n.kind {
                EntryKind::File => "file",
                EntryKind::Directory => "directory",
                EntryKind::HardLink => "hardlink",
                EntryKind::SymbolicLink => "symlink",
                EntryKind::Special => "special",
            };
            if i != 0 {
                header.push(b',');
            }
            serde_json::to_writer(&mut header,&json!({
                "index":n.reference.index,"path":e.path.to_string_lossy(),"kind":kind,
                "directory":n.kind==EntryKind::Directory,"size":e.uncompressed_size,
                "compressed_size":e.compressed_size,"encrypted":n.encrypted,"crc":n.crc,"modified":n.modified,
            })).map_err(|_|"invalid_member")?;
            if header.len() + 3 > MAX_REPORT {
                return Err("limit");
            }
        }
        header.extend_from_slice(b"]}");
        Ok(Self {
            header,
            body: vec![],
        })
    }
}

async fn handle(
    state: &mut Option<ArchiveSession>,
    request: Request,
    cancel: CancellationToken,
    control: Option<&StageControl>,
) -> WireResult<Reply> {
    if let Request::Open {
        protocol: smartzip_sdk::Protocol::V2,
        payload,
        inputs,
        password,
        encoding,
        temporary,
        max_bytes,
    } = request
    {
        if state.is_some() {
            return Err("invalid_request");
        }
        if temporary == Some(false) {
            return Err("unsupported");
        }
        if payload.is_some() && inputs.len() != 1 {
            return Err("invalid_request");
        }
        let discover = payload.is_none() && inputs.len() == 1;
        let mut options = explicit(inputs)?;
        let scanner = || {
            std::sync::Arc::new(smartzip_scanner::EmbeddedScanner::new(
                smartzip_scanner::ScannerConfig {
                    mode: smartzip_scanner::ScanMode::Deep,
                    ..Default::default()
                },
            ))
        };
        // Bind discovery and native open across the gap between their own
        // snapshot checks; a replacement must not inherit the chosen range.
        let path = options.input.path.clone();
        let stamp = || {
            std::fs::metadata(&path)
                .and_then(|m| smartzip_archive::write::Version::from_metadata(&m))
                .map_err(|_| "stale_catalog")
        };
        let mut version = payload.as_ref().map(|_| stamp()).transpose()?;
        if let Some(id) = payload {
            let selected = smartzip_engine::payload::selected(
                &options.input.path,
                scanner(),
                &id,
                cancel.clone(),
            )
            .await
            .map_err(error)?;
            options.input.offset = selected.offset;
            options.input.length = selected.size;
            options.format = Some(selected.format);
        }
        options.password = password;
        if let Some(value) = encoding.filter(|s| !s.eq_ignore_ascii_case("auto")) {
            if value.len() > 64 {
                return Err("invalid_request");
            }
            options.encoding = if value.eq_ignore_ascii_case("backend") {
                EncodingMode::Auto
            } else {
                EncodingMode::Override(value)
            };
        }
        if let Some(limit) = max_bytes {
            options.byte_limit = limit;
        }
        let opened = ArchiveSession::open(options.clone(), cancel.clone()).await;
        // A native decoder can successfully open only the last ZIP of a carrier.
        // Keep ordinary whole archives on the single-open, no-scan path.
        let inspect = match &opened {
            Ok(session) => {
                let listing = session.listing();
                let physical = &listing.physical;
                listing.format != Some(smartzip_core::ArchiveFormat::Tar)
                    && (physical.offset.unwrap_or_default() != 0
                        || physical.tail_size.unwrap_or_default() != 0
                        || physical
                            .size
                            .is_some_and(|n| std::fs::metadata(&path).is_ok_and(|m| m.len() > n)))
            }
            // A prepended ZIP and the final directory can have different entry counts.
            Err(SmartZipError::BackendProtocolError { backend, .. })
                if backend == "native-name-view" =>
            {
                true
            }
            Err(e) => matches!(
                e,
                SmartZipError::UnsupportedFormat { .. }
                    | SmartZipError::UnsupportedContainer { .. }
                    | SmartZipError::CorruptedArchive { .. }
                    | SmartZipError::PasswordRequired { .. }
            ),
        };
        let session = if discover && inspect {
            version = Some(stamp()?);
            let mut choices = smartzip_engine::payload::choices(&path, scanner(), cancel.clone())
                .await
                .map_err(error)?;
            if choices.len() > 1 {
                if choices.len() > MAX_MEMBERS {
                    return Err("limit");
                }
                return Ok(Reply::json(json!({"ok":true,"payloads":choices})));
            }
            if let Some(choice) = choices.pop().filter(|_| opened.is_err()) {
                options.input.offset = choice.offset;
                options.input.length = choice.size;
                options.format = Some(choice.format);
                ArchiveSession::open(options, cancel).await.map_err(error)?
            } else {
                opened.map_err(error)?
            }
        } else {
            opened.map_err(error)?
        };
        if let Some(before) = version {
            if stamp()? != before {
                return Err("stale_catalog");
            }
            session.validate().map_err(error)?;
        }
        let response = Reply::catalog(&session)?;
        *state = Some(session);
        return Ok(response);
    }
    let session = state.as_ref().ok_or("invalid_request")?;
    let partial = matches!(
        request,
        Request::ExtractPartial { .. } | Request::ExtractPartialControlled { .. }
    );
    match request {
        Request::Read { .. } | Request::Prefix { .. } => {
            let chunk = match request {
                Request::Read {
                    index,
                    offset,
                    length,
                } => session.read_range(index, offset, length, cancel).await,
                Request::Prefix { index, length } => session.prefix(index, length, cancel).await,
                _ => unreachable!(),
            }
            .map_err(error)?;
            let mut reply = Reply::json(
                json!({"ok":true,"length":chunk.bytes.len(),"verified":chunk.verified,"eof":chunk.eof}),
            );
            reply.body = chunk.bytes;
            Ok(reply)
        }
        Request::ExtractPartialControlled { members, output }
        | Request::ExtractControlled { members, output }
        | Request::ExtractPartial { members, output }
        | Request::Extract { members, output } => {
            if members.is_empty()
                || members.len() > MAX_MEMBERS
                || !output.is_absolute()
                || output.file_name().is_none()
            {
                return Err("invalid_request");
            }
            let parent = output.parent().ok_or("invalid_request")?;
            if output.try_exists().map_err(|_| "io")? {
                return Err("conflict");
            }
            let batch = if let Some(control) = control {
                session
                    .stage_controlled(&members, parent, partial, cancel.clone(), control)
                    .await
            } else if partial {
                session
                    .stage_partial(&members, Some(parent), cancel.clone())
                    .await
            } else {
                session.stage(&members, Some(parent), cancel.clone()).await
            }
            .map_err(error)?;
            let reply =
                Reply::json(json!({"ok":true,"files":batch.members(),"failed":batch.failed()}));
            if reply.header.len() + 1 > MAX_REPORT {
                return Err("limit");
            }
            session.validate().map_err(error)?;
            batch.publish(&output, &cancel).map_err(error)?;
            Ok(reply)
        }
        Request::Test { members } => {
            let mut members = members.unwrap_or_else(|| {
                session
                    .listing()
                    .entries
                    .iter()
                    .filter_map(|e| {
                        e.native
                            .as_ref()
                            .filter(|n| n.kind == EntryKind::File)
                            .map(|n| n.reference.index)
                    })
                    .collect()
            });
            members.sort_unstable();
            members.dedup();
            if !members.is_empty() {
                session.verify(&members, cancel).await.map_err(error)?;
            } else {
                session.validate().map_err(error)?;
            }
            Ok(Reply::json(json!({"ok":true,"verified":members.len()})))
        }
        Request::Metrics => Ok(Reply::json(json!({"ok":true,"metrics":session.metrics()}))),
        Request::Release => {
            session.release_idle().await;
            Ok(Reply::json(json!({"ok":true})))
        }
        Request::Close => {
            *state = None;
            Ok(Reply::json(json!({"ok":true})))
        }
        Request::Open { .. } => unreachable!(),
    }
}

// A single bounded reader owns stdin throughout the catalog lifetime. A
// cancelled async read must never eat the first bytes of the next request.
type Lines = tokio::sync::mpsc::Receiver<io::Result<Vec<u8>>>;
fn lines() -> Lines {
    let (send, receive) = tokio::sync::mpsc::channel(2);
    std::thread::spawn(move || {
        let mut input = io::stdin().lock();
        loop {
            let mut line = vec![];
            match input
                .by_ref()
                .take(MAX_CONTROL + 1)
                .read_until(b'\n', &mut line)
            {
                Ok(0) => break,
                Ok(n) => {
                    if send.blocking_send(Ok(line)).is_err() || n as u64 > MAX_CONTROL {
                        break;
                    }
                }
                Err(e) => {
                    let _ = send.blocking_send(Err(e));
                    break;
                }
            }
        }
    });
    receive
}

fn command(line: &[u8]) -> Option<u8> {
    match line {
        b"p\n" | b"r\n" | b"c\n" | b"p\r\n" | b"r\r\n" | b"c\r\n" => Some(line[0]),
        _ => None,
    }
}

async fn controlled(
    session: &mut Option<ArchiveSession>,
    request: Request,
    input: &mut Lines,
    pending: &mut Option<io::Result<Vec<u8>>>,
    output: &mut impl Write,
) -> io::Result<WireResult<Reply>> {
    let control = StageControl::default();
    let cancel = CancellationToken::new();
    let operation = handle(session, request, cancel.clone(), Some(&control));
    tokio::pin!(operation);
    let mut sequence = 0u64;
    let mut waiting = None;
    // Serialize opposing transitions so a prior park cannot acknowledge a
    // later pause. Cancellation and disconnect can interrupt either wait.
    let mut deferred = None;
    loop {
        let state = tokio::select! {
            result = &mut operation => return Ok(result),
            line = async {
                match deferred.take() {
                    Some(line) => Some(line),
                    None => input.recv().await,
                }
            }, if pending.is_none() && !cancel.is_cancelled() && (waiting.is_none() || deferred.is_none()) => {
                let Some(line) = line else {
                    waiting = None;
                    cancel.cancel();
                    continue;
                };
                let Some(byte) = line.as_ref().ok().and_then(|l| command(l)) else {
                    *pending = Some(line);
                    if waiting == Some(true) || control.parked() { cancel.cancel(); waiting = None; }
                    continue;
                };
                if waiting.is_some() && byte != b'c' {
                    deferred = Some(line);
                    continue;
                }
                sequence += 1;
                match byte {
                    b'c' => { waiting = None; cancel.cancel(); "cancelling" }
                    _ => {
                        let pause = byte == b'p';
                        control.pause(pause);
                        if control.parked() != pause {
                            waiting = Some(pause);
                            continue;
                        }
                        if pause { "paused" } else { "running" }
                    }
                }
            }
            _ = tokio::time::sleep(std::time::Duration::from_millis(10)), if waiting.is_some() => {
                let parked = control.parked();
                if waiting != Some(parked) { continue; }
                waiting = None;
                if parked { "paused" } else { "running" }
            }
        };
        if let Err(e) = writeln!(
            output,
            "{}",
            json!({"event":"control","sequence":sequence,"state":state})
        )
        .and_then(|_| output.flush())
        {
            cancel.cancel();
            let _ = operation.await;
            return Err(e);
        }
    }
}

pub(super) async fn run() -> io::Result<()> {
    let mut state = None;
    let mut stdin = lines();
    let mut pending: Option<io::Result<Vec<u8>>> = None;
    let mut stdout = io::BufWriter::new(io::stdout().lock());
    loop {
        let line = match pending.take() {
            Some(line) => line?,
            None => match stdin.recv().await {
                Some(line) => line?,
                None => break,
            },
        };
        // A command can cross the terminal reply in the other pipe.
        if command(&line).is_some() {
            continue;
        }
        let too_large = line.len() as u64 > MAX_CONTROL;
        let response = if too_large {
            Err("limit")
        } else {
            match serde_json::from_slice(&line) {
                Ok(
                    request @ (Request::ExtractControlled { .. }
                    | Request::ExtractPartialControlled { .. }),
                ) => controlled(&mut state, request, &mut stdin, &mut pending, &mut stdout).await?,
                Ok(request) => handle(&mut state, request, CancellationToken::new(), None).await,
                Err(_) => Err("invalid_request"),
            }
        }
        .unwrap_or_else(|code| Reply::json(json!({"ok":false,"error":code})));
        stdout.write_all(&response.header)?;
        stdout.write_all(b"\n")?;
        stdout.write_all(&response.body)?;
        stdout.flush()?;
        if too_large {
            break;
        }
    }
    Ok(())
}
