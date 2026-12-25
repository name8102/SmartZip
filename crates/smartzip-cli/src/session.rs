//! One process per caller-owned catalog. No ambient database, automatic path
//! discovery, stdout diagnostics, or passwords in process arguments.
use serde::Deserialize;
use serde_json::{json, Value};
use smartzip_archive::{
    session::{ArchiveSession, OpenOptions},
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

async fn handle(state: &mut Option<ArchiveSession>, request: Request) -> WireResult<Reply> {
    let cancel = CancellationToken::new();
    if let Request::Open {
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
        let mut options = explicit(inputs)?;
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
        let session = ArchiveSession::open(options, cancel).await.map_err(error)?;
        let response = Reply::catalog(&session)?;
        *state = Some(session);
        return Ok(response);
    }
    let session = state.as_ref().ok_or("invalid_request")?;
    let partial = matches!(request, Request::ExtractPartial { .. });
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
        Request::ExtractPartial { members, output } | Request::Extract { members, output } => {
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
            let batch = if partial {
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

pub(super) async fn run() -> io::Result<()> {
    let mut state = None;
    let mut stdin = io::stdin().lock();
    let mut stdout = io::BufWriter::new(io::stdout().lock());
    let mut line = vec![];
    loop {
        line.clear();
        let n = stdin
            .by_ref()
            .take(MAX_CONTROL + 1)
            .read_until(b'\n', &mut line)?;
        if n == 0 {
            break;
        }
        let too_large = n as u64 > MAX_CONTROL;
        let response = if too_large {
            Err("limit")
        } else {
            match serde_json::from_slice(&line) {
                Ok(request) => handle(&mut state, request).await,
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
