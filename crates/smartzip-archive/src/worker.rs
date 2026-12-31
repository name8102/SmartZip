//! Private same-release worker protocol. Passwords travel only over stdin.
use serde::{Deserialize, Serialize};

// The first byte rejects an older worker before it can execute a request.
pub(crate) const REQUEST_V2: u8 = b'2';
use smartzip_sevenzip::{Control, Entry, Error, Library, OpenOptions, OutputFactory, RunReport};
use std::{
    collections::HashSet,
    io::{self, BufWriter, Read, Write},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
};

#[derive(Serialize, Deserialize)]
pub(crate) struct OsPath(Vec<u8>);
impl From<&std::path::Path> for OsPath {
    fn from(path: &std::path::Path) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            Self(path.as_os_str().as_bytes().to_vec())
        }
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStrExt;
            Self(
                path.as_os_str()
                    .encode_wide()
                    .flat_map(u16::to_le_bytes)
                    .collect(),
            )
        }
    }
}
impl OsPath {
    fn path(self) -> PathBuf {
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            std::ffi::OsString::from_vec(self.0).into()
        }
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStringExt;
            std::ffi::OsString::from_wide(
                &self
                    .0
                    .chunks_exact(2)
                    .map(|b| u16::from_le_bytes([b[0], b[1]]))
                    .collect::<Vec<_>>(),
            )
            .into()
        }
    }
}
#[derive(Serialize, Deserialize)]
pub(crate) struct WireInput {
    path: OsPath,
    offset: u64,
    length: Option<u64>,
    volumes: Vec<(String, OsPath)>,
}
impl From<&smartzip_core::ArchiveInput> for WireInput {
    fn from(i: &smartzip_core::ArchiveInput) -> Self {
        Self {
            path: (&*i.path).into(),
            offset: i.offset,
            length: i.length,
            volumes: i
                .volumes
                .iter()
                .map(|(n, p)| (n.clone(), p.as_path().into()))
                .collect(),
        }
    }
}
impl WireInput {
    fn input(self) -> smartzip_core::ArchiveInput {
        smartzip_core::ArchiveInput {
            path: self.path.path(),
            offset: self.offset,
            length: self.length,
            volumes: self
                .volumes
                .into_iter()
                .map(|(n, p)| (n, p.path()))
                .collect(),
        }
    }
}
#[derive(Serialize, Deserialize)]
pub(crate) struct Request {
    pub library: OsPath,
    pub catalog_id: String,
    pub header_password: Option<String>,
    pub paused: bool,
    pub input: WireInput,
    pub name: String,
    pub format: Option<String>,
    pub password: Option<String>,
    pub operation: Operation,
    pub inline_small: bool,
    pub sync_output: bool,
    pub direct_output: Option<OsPath>,
    pub signature_patterns: Option<Vec<Vec<u8>>>,
}
#[derive(Serialize, Deserialize)]
pub(crate) enum Operation {
    Probe,
    List,
    Verify {
        indices: Option<Vec<u32>>,
    },
    Read {
        indices: Vec<u32>,
    },
    Decode {
        indices: Option<Vec<u32>>,
        report_members: bool,
    },
}
pub(crate) type IndexedOutput = (u32, Option<u32>, Option<u64>);

#[derive(Serialize, Deserialize)]
pub(crate) enum Event {
    Opened,
    Done {
        read: u64,
    },
    Probe {
        format: String,
        encrypted: Option<bool>,
    },
    Catalog {
        physical: smartzip_sevenzip::PhysicalArchive,
        format: String,
        item_count: u32,
        header_password_requested: bool,
        entries: Vec<Entry>,
    },
    Indexed {
        format: String,
        encrypted: Option<bool>,
        encrypted_indices: Vec<u32>,
        outputs: Vec<IndexedOutput>,
    },
    Parked(bool),
    Progress {
        completed: u64,
        total: Option<u64>,
    },
    Report {
        report: RunReport,
        verification: Option<Verification>,
        signature_hits: Option<std::collections::BTreeSet<u32>>,
    },
    Error(Error),
}
#[derive(Serialize, Deserialize)]
pub(crate) struct Verification {
    pub format: String,
    pub item_count: u32,
    pub encrypted: Option<bool>,
    pub complete: bool,
    pub failures: Vec<Entry>,
}

pub(crate) fn successful_indices(report: &RunReport) -> Option<HashSet<u32>> {
    (report.hresult == 0
        && report.flags.errors.unwrap_or(0) == 0
        && report.stream_errors.is_empty()
        && report.extra_results.iter().all(|item| item.result == 0)
        && report.items.iter().all(|item| item.result == 0))
    .then(|| report.items.iter().map(|item| item.index).collect())
}

pub(crate) enum Frame<'a> {
    Event(Event),
    Data { index: u32, bytes: &'a [u8] },
    End(u32),
    Item { index: u32, result: i32 },
}

pub const DATA_CHUNK: usize = 64 * 1024;

pub(crate) fn write_json(writer: &mut impl Write, value: &impl Serialize) -> io::Result<()> {
    let data = serde_json::to_vec(value).map_err(io::Error::other)?;
    writer.write_all(&(data.len() as u64).to_le_bytes())?;
    writer.write_all(&data)?;
    writer.flush()
}
struct Pipe {
    output: Mutex<BufWriter<io::Stdout>>,
    failed: AtomicBool,
    last_progress: Mutex<Option<std::time::Instant>>,
    control: Arc<ControlGate>,
    report_members: bool,
}
impl Pipe {
    fn event(&self, event: &Event) -> io::Result<()> {
        let mut out = self
            .output
            .lock()
            .map_err(|_| io::Error::other("protocol lock poisoned"))?;
        out.write_all(&[0])?;
        write_json(&mut *out, event)
    }
    fn data(&self, index: u32, bytes: &[u8]) -> io::Result<()> {
        let mut out = self
            .output
            .lock()
            .map_err(|_| io::Error::other("protocol lock poisoned"))?;
        let mut header = [1; 9];
        header[1..5].copy_from_slice(&index.to_le_bytes());
        header[5..].copy_from_slice(&(bytes.len() as u32).to_le_bytes());
        out.write_all(&header)?;
        out.write_all(bytes)
    }
    fn end(&self, index: u32) -> io::Result<()> {
        let mut out = self
            .output
            .lock()
            .map_err(|_| io::Error::other("protocol lock poisoned"))?;
        let mut frame = [2; 5];
        frame[1..].copy_from_slice(&index.to_le_bytes());
        out.write_all(&frame)
    }
}
impl Control for Pipe {
    fn cancelled(&self) -> bool {
        if self.failed.load(Ordering::Relaxed) {
            return true;
        }
        let (state, wake) = &*self.control;
        // The control reader runs independently from the native decoder.
        let mut state = state.lock().unwrap();
        if *state == b'p' {
            if self.event(&Event::Parked(true)).is_err() {
                return true;
            }
            state = wake.wait_while(state, |state| *state == b'p').unwrap();
            if self.event(&Event::Parked(false)).is_err() {
                return true;
            }
        }
        *state == b'c'
    }
    fn item_result(&self, index: u32, result: i32) {
        if self.report_members {
            // Fixed-size frames stay buffered until a progress/report flush.
            let mut frame = [3; 9];
            frame[1..5].copy_from_slice(&index.to_le_bytes());
            frame[5..].copy_from_slice(&result.to_le_bytes());
            if self.output.lock().unwrap().write_all(&frame).is_err() {
                self.failed.store(true, Ordering::Relaxed);
            }
        }
    }
    fn progress(&self, completed: u64, total: Option<u64>) {
        let publish = if let Ok(mut last) = self.last_progress.lock() {
            let now = std::time::Instant::now();
            if last.is_none_or(|t| now.duration_since(t) >= std::time::Duration::from_millis(100))
                || total.is_some_and(|n| completed >= n)
            {
                *last = Some(now);
                true
            } else {
                false
            }
        } else {
            false
        };
        if !publish {
            return;
        }
        if self.event(&Event::Progress { completed, total }).is_err() {
            self.failed.store(true, Ordering::Relaxed);
        }
    }
}
struct Factory(Arc<Pipe>);
impl OutputFactory for Factory {
    fn open(&self, index: u32) -> io::Result<Option<Box<dyn Write + Send>>> {
        Ok(Some(Box::new(Stream {
            pipe: self.0.clone(),
            index,
        })))
    }
}
struct Stream {
    pipe: Arc<Pipe>,
    index: u32,
}
impl Drop for Stream {
    fn drop(&mut self) {
        let _ = self.pipe.end(self.index);
    }
}
impl Write for Stream {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        for chunk in bytes.chunks(DATA_CHUNK) {
            self.pipe.data(self.index, chunk)?;
        }
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
/// Only numeric files in a caller-owned private directory. The worker does
/// not interpret archive names or have access to destination paths.
struct DiskFactory {
    sync_output: bool,
    root: PathBuf,
    output_indices: std::collections::HashMap<u32, (Option<u32>, Option<u64>, bool)>,
    pipe: Arc<Pipe>,
    scanner: Option<Arc<StreamSignatures>>,
}
struct StreamSignatures {
    matcher: aho_corasick::AhoCorasick,
    overlap: usize,
    hits: Mutex<std::collections::BTreeSet<u32>>,
}
impl StreamSignatures {
    fn new(patterns: Vec<Vec<u8>>) -> Option<Self> {
        let overlap = patterns.iter().map(Vec::len).max()?.saturating_sub(1);
        if overlap > 16 {
            return None;
        }
        Some(Self {
            matcher: aho_corasick::AhoCorasick::new(patterns).ok()?,
            overlap,
            hits: Mutex::default(),
        })
    }
}
/// Buffer at most one protocol frame. If actual output exceeds it, spill to
/// the same private numeric file used for ordinary large members.
enum MemberSink {
    Disk(std::fs::File),
    Inline {
        bytes: Vec<u8>,
        pipe: Arc<Pipe>,
        path: PathBuf,
    },
}

struct DiskStream {
    sync_output: bool,
    sink: MemberSink,
    scanner: Option<Arc<StreamSignatures>>,
    mode: Option<u32>,
    modified: Option<u64>,
    index: u32,
    tail: [u8; 32],
    tail_len: usize,
    hit: bool,
}
fn new_staged_file(path: impl AsRef<std::path::Path>) -> io::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
}

impl Write for DiskStream {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        match &mut self.sink {
            MemberSink::Disk(file) => file.write_all(bytes)?,
            MemberSink::Inline { bytes: buf, .. } if bytes.len() <= DATA_CHUNK - buf.len() => {
                buf.extend_from_slice(bytes)
            }
            MemberSink::Inline {
                bytes: buf, path, ..
            } => {
                let mut file = new_staged_file(path)?;
                file.write_all(buf)?;
                file.write_all(bytes)?;
                self.sink = MemberSink::Disk(file);
            }
        }
        let Some(scanner) = self.scanner.as_ref().filter(|_| !self.hit) else {
            return Ok(bytes.len());
        };
        let overlap = scanner.overlap;
        let boundary = bytes.len().min(overlap);
        self.tail[self.tail_len..self.tail_len + boundary].copy_from_slice(&bytes[..boundary]);
        let combined = self.tail_len + boundary;
        self.hit = scanner.matcher.is_match(bytes)
            || (self.tail_len != 0 && scanner.matcher.is_match(&self.tail[..combined]));
        if self.hit {
            scanner.hits.lock().unwrap().insert(self.index);
        } else if bytes.len() >= overlap {
            self.tail[..overlap].copy_from_slice(&bytes[bytes.len() - overlap..]);
            self.tail_len = overlap;
        } else {
            self.tail_len = combined.min(overlap);
            self.tail.copy_within(combined - self.tail_len..combined, 0);
        }
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        match &self.sink {
            MemberSink::Disk(file) => {
                crate::sevenzip::finish_file(file, self.mode, self.modified, self.sync_output)
            }
            MemberSink::Inline { bytes, pipe, .. } => pipe.data(self.index, bytes),
        }
    }
}
impl OutputFactory for DiskFactory {
    fn open(&self, index: u32) -> io::Result<Option<Box<dyn Write + Send>>> {
        let Some(&(mode, modified, inline)) = self.output_indices.get(&index) else {
            return Ok(None);
        };
        let path = self.root.join(index.to_string());
        let sink = if inline {
            MemberSink::Inline {
                bytes: Vec::new(),
                pipe: self.pipe.clone(),
                path,
            }
        } else {
            MemberSink::Disk(new_staged_file(path)?)
        };
        Ok(Some(Box::new(DiskStream {
            sync_output: self.sync_output,
            sink,
            scanner: self.scanner.clone(),
            mode,
            modified,
            index,
            tail: [0; 32],
            tail_len: 0,
            hit: false,
        })))
    }
}

type ControlGate = (Mutex<u8>, std::sync::Condvar);

fn read_requests(send: std::sync::mpsc::Sender<Request>, gate: &ControlGate) -> io::Result<()> {
    let mut input = io::stdin().lock();
    let mut command = [0];
    while input.read_exact(&mut command).is_ok() {
        let action = match command[0] {
            REQUEST_V2 => {
                let mut length = [0; 8];
                input.read_exact(&mut length)?;
                let length =
                    usize::try_from(u64::from_le_bytes(length)).map_err(io::Error::other)?;
                let mut bytes = vec![0; length];
                input.read_exact(&mut bytes)?;
                let request: Request = serde_json::from_slice(&bytes)
                    .map_err(|_| io::Error::other("invalid worker request"))?;
                *gate.0.lock().unwrap() = if request.paused { b'p' } else { b'r' };
                send.send(request).map_err(io::Error::other)?;
                continue;
            }
            b'p' | b'r' | b'c' => command[0],
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "unknown worker command",
                ))
            }
        };
        *gate.0.lock().unwrap() = action;
        gate.1.notify_all();
    }
    Ok(())
}

/// Worker entry point, not an application API.
pub fn run() -> io::Result<()> {
    let gate = Arc::new((Mutex::new(b'r'), std::sync::Condvar::new()));
    let (send, receive) = std::sync::mpsc::channel();
    let reader = gate.clone();
    std::thread::spawn(move || {
        let _ = read_requests(send, &reader);
        *reader.0.lock().unwrap() = b'c';
        reader.1.notify_all();
    });
    let mut library = None;
    let mut cached = None;
    for request in receive {
        let pipe = Arc::new(Pipe {
            output: Mutex::new(BufWriter::with_capacity(2 * DATA_CHUNK, io::stdout())),
            failed: AtomicBool::new(false),
            last_progress: Mutex::new(None),
            control: gate.clone(),
            report_members: matches!(
                request.operation,
                Operation::Decode {
                    report_members: true,
                    ..
                }
            ),
        });
        match serve(request, &pipe, &mut library, &mut cached) {
            Ok(Some(event)) => pipe.event(&event)?,
            Ok(None) => {}
            Err(error) => pipe.event(&Event::Error(error))?,
        }
        let read = cached
            .as_ref()
            .map_or(0, |v| v.reads.swap(0, Ordering::Relaxed));
        pipe.event(&Event::Done { read })?;
    }
    Ok(())
}

struct OpenCatalog {
    reads: Arc<AtomicU64>,
    id: String,
    session: smartzip_sevenzip::Session,
    entries: Option<Vec<Entry>>,
}

fn serve(
    request: Request,
    pipe: &Arc<Pipe>,
    library: &mut Option<Library>,
    cached: &mut Option<OpenCatalog>,
) -> Result<Option<Event>, Error> {
    let direct_output = request.direct_output.map(OsPath::path);
    if library.is_none() {
        *library = Some(Library::load(&request.library.path())?);
    }
    let session_default_name = request.name.clone();
    // Member reporting controls the output protocol, not session lifetime.
    // A scoped read may use the same open catalog. A test, probe or new
    // listing must open independently even if the input identity matches.
    let reuse = (pipe.report_members || matches!(request.operation, Operation::Read { .. }))
        && cached
            .as_ref()
            .is_some_and(|catalog| catalog.id == request.catalog_id);
    if !reuse {
        *cached = None;
        let source = request.input.input();
        let stream = crate::source::InputReader::open(&source).map_err(|e| Error {
            message: e.to_string(),
            hresult: None,
            password_requested: false,
            flags: Default::default(),
            stream_errors: vec![],
        })?;
        let reads = Arc::new(AtomicU64::default());
        let session = library.as_ref().unwrap().open(
            Box::new(stream.counted(reads.clone())),
            OpenOptions {
                format: request.format,
                name: request.name,
                password: request.header_password.or_else(|| request.password.clone()),
                volumes: source.volumes,
            },
            pipe.clone(),
        )?;
        *cached = Some(OpenCatalog {
            reads,
            id: request.catalog_id,
            session,
            entries: None,
        });
    }
    let OpenCatalog {
        session,
        entries: catalog_entries,
        ..
    } = cached.as_mut().unwrap();
    let protocol_error = |e: io::Error| Error {
        message: e.to_string(),
        hresult: None,
        password_requested: false,
        flags: Default::default(),
        stream_errors: vec![],
    };
    if reuse {
        session.set_control(pipe.clone());
    } else {
        pipe.event(&Event::Opened).map_err(protocol_error)?;
    }
    let list = matches!(&request.operation, Operation::List);
    let (indices, test) = match request.operation {
        Operation::Probe => {
            pipe.event(&Event::Probe {
                format: session.format().to_owned(),
                encrypted: session.encrypted()?,
            })
            .map_err(protocol_error)?;
            return Ok(None);
        }
        Operation::Verify { indices } => (indices, true),
        Operation::Read { indices } => (Some(indices), false),
        Operation::List => (None, false),
        Operation::Decode { indices, .. } => (indices, false),
    };
    let name_entries = |entries: &mut [Entry]| {
        for entry in entries {
            if entry.name.is_empty() {
                entry.name = std::path::Path::new(&session_default_name)
                    .file_stem()
                    .filter(|s| !s.is_empty())
                    .unwrap_or(std::ffi::OsStr::new("data"))
                    .to_string_lossy()
                    .into_owned();
            }
        }
    };
    let mut output_indices = std::collections::HashMap::new();
    if !test {
        let load_entries = || match &indices {
            Some(indices) => session.entries_at(indices),
            None => session.entries(),
        };
        if pipe.report_members {
            let mut encrypted_indices = Vec::new();
            let mut outputs = Vec::new();
            let mut encrypted = None;
            let mut collect = |e: &Entry| {
                if let Some(value) = e.encrypted {
                    encrypted = Some(encrypted.unwrap_or(false) || value);
                    if value {
                        encrypted_indices.push(e.index);
                    }
                }
                if crate::sevenzip::has_indexed_payload(e) {
                    if direct_output.is_some() {
                        let inline = request.inline_small
                            && e.size.is_some_and(|n| n > 0 && n <= DATA_CHUNK as u64);
                        output_indices.insert(e.index, (e.unix_mode, e.modified, inline));
                    }
                    if direct_output.is_none() || e.size.is_none_or(|n| n == 0) {
                        outputs.push((e.index, e.unix_mode, e.modified));
                    }
                }
            };
            if let (Some(indices), Some(entries)) = (&indices, catalog_entries.as_ref()) {
                for &index in indices {
                    collect(entries.get(index as usize).ok_or_else(|| {
                        protocol_error(io::Error::other("archive index out of range"))
                    })?);
                }
            } else {
                for entry in &load_entries()? {
                    collect(entry);
                }
            }
            pipe.event(&Event::Indexed {
                format: session.format().to_owned(),
                encrypted,
                encrypted_indices,
                outputs,
            })
            .map_err(protocol_error)?;
        } else {
            let mut entries = match (&indices, catalog_entries.as_ref()) {
                (Some(indices), Some(catalog)) => indices
                    .iter()
                    .map(|&index| {
                        catalog.get(index as usize).cloned().ok_or_else(|| {
                            protocol_error(io::Error::other("archive index out of range"))
                        })
                    })
                    .collect::<Result<Vec<_>, _>>()?,
                _ => load_entries()?,
            };
            name_entries(&mut entries);
            if list {
                *catalog_entries = Some(entries.clone());
            }
            pipe.event(&Event::Catalog {
                physical: session.physical_archive()?,
                format: session.format().to_owned(),
                item_count: session.item_count()?,
                header_password_requested: list && session.requested_header_password(),
                entries,
            })
            .map_err(protocol_error)?;
        }
        if list {
            return Ok(None);
        }
    }
    let scanner = direct_output
        .as_ref()
        .and_then(|_| request.signature_patterns)
        .and_then(StreamSignatures::new)
        .map(Arc::new);
    let factory: Arc<dyn OutputFactory> = match direct_output {
        Some(root) => Arc::new(DiskFactory {
            sync_output: request.sync_output,
            root,
            output_indices,
            pipe: pipe.clone(),
            scanner: scanner.clone(),
        }),
        None => Arc::new(Factory(pipe.clone())),
    };
    let mut report = session.run_with_password(
        indices.as_deref(),
        test,
        factory,
        pipe.clone(),
        request.password,
    )?;
    let verification = if test {
        let complete = match successful_indices(&report) {
            Some(passed) => match &indices {
                Some(selection) => selection.iter().all(|i| passed.contains(i)),
                None => !session.missing_file_results(&passed)?,
            },
            None => false,
        };
        let mut failed: Vec<_> = report
            .items
            .iter()
            .filter(|i| i.result != 0)
            .map(|i| i.index)
            .collect();
        failed.sort_unstable();
        failed.dedup();
        let mut failures = session.entries_at(&failed)?;
        name_entries(&mut failures);
        Some(Verification {
            format: session.format().to_owned(),
            item_count: session.item_count()?,
            complete,
            encrypted: session.encrypted()?,
            failures,
        })
    } else {
        None
    };
    if pipe.report_members {
        report.items.retain(|item| item.result != 0);
    }
    Ok(Some(Event::Report {
        report,
        verification,
        signature_hits: scanner.map(|s| std::mem::take(&mut *s.hits.lock().unwrap())),
    }))
}
