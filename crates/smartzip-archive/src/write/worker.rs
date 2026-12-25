use super::*;
use crate::{source::InputReader, worker::successful_indices, SevenZipLocator};
use smartzip_core::ArchiveInput;
use smartzip_sevenzip::{
    Control, Library, OpenOptions, OutputFactory, Session, UpdateItem, WriteData, WriterOptions,
};
use std::{
    collections::{BTreeSet, HashSet},
    fs::File,
    io::{Read, Write},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

fn send(event: Event) -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    serde_json::to_writer(&mut stdout, &event)?;
    stdout.write_all(b"\n")?;
    stdout.flush()
}
struct Progress {
    phase: &'static str,
    last: Mutex<Option<Instant>>,
}
fn control(phase: &'static str) -> Arc<Progress> {
    Arc::new(Progress {
        phase,
        last: Mutex::new(None),
    })
}
impl Control for Progress {
    fn progress(&self, completed: u64, total: Option<u64>) {
        let mut last = self.last.lock().unwrap_or_else(|e| e.into_inner());
        if last.is_some_and(|at| at.elapsed() < Duration::from_millis(70))
            && Some(completed) != total
        {
            return;
        }
        *last = Some(Instant::now());
        let _ = send(Event::Progress(WriteProgress {
            phase: self.phase.into(),
            completed,
            total,
        }));
    }
}
fn native(e: smartzip_sevenzip::Error) -> io::Error {
    if let Some(error) = e.stream_errors.first() {
        let kind = error
            .os_code
            .map(io::Error::from_raw_os_error)
            .map_or(io::ErrorKind::Other, |e| e.kind());
        io::Error::new(kind, format!("{}: {}", error.operation, error.message))
    } else {
        io::Error::other(e)
    }
}

struct Limit {
    file: File,
    left: Arc<AtomicU64>,
}
impl Write for Limit {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.left
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |v| {
                v.checked_sub(data.len() as u64)
            })
            .map_err(|_| io::Error::other("intermediate output exceeds conversion budget"))?;
        self.file.write_all(data)?;
        Ok(data.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}
struct Scratch {
    dir: PathBuf,
    selected: BTreeSet<u32>,
    left: Arc<AtomicU64>,
}
impl OutputFactory for Scratch {
    fn open(&self, index: u32) -> io::Result<Option<Box<dyn Write + Send>>> {
        if !self.selected.contains(&index) {
            return Ok(None);
        }
        let file = staged_file(&self.dir.join(index.to_string()))?;
        Ok(Some(Box::new(Limit {
            file,
            left: self.left.clone(),
        })))
    }
}
fn unpack(
    s: &mut Session,
    selected: BTreeSet<u32>,
    dir: &Path,
    left: &Arc<AtomicU64>,
) -> io::Result<()> {
    if selected.is_empty() {
        return Ok(());
    }
    {
        let _registration = REGISTERING.lock().unwrap_or_else(|e| e.into_inner());
        lease().create_dir(dir)?;
    }
    let indices: Vec<_> = selected.iter().copied().collect();
    let factory = Arc::new(Scratch {
        dir: dir.to_owned(),
        selected,
        left: left.clone(),
    });
    let report = s
        .run(Some(&indices), false, factory, control("reading"))
        .map_err(native)?;
    let Some(ok) = successful_indices(&report) else {
        return Err(io::Error::other(
            "could not verify retained members; check the source and its password",
        ));
    };
    if !indices
        .iter()
        .all(|i| ok.contains(i) && dir.join(i.to_string()).is_file())
    {
        return Err(io::Error::other("incomplete retained member data"));
    }
    Ok(())
}
fn source_input(source: &Source) -> io::Result<(String, ArchiveInput)> {
    let mut input = ArchiveInput {
        path: source.path.clone(),
        offset: 0,
        length: None,
        volumes: BTreeMap::new(),
    };
    let mut name = source
        .path
        .file_name()
        .ok_or_else(|| invalid("missing source name"))?
        .to_string_lossy()
        .into_owned();
    if name.ends_with(".001") {
        input.volumes.insert(name.clone(), source.path.clone());
        for (path, _) in &source.remaining_volumes {
            input.volumes.insert(
                path.file_name().unwrap().to_string_lossy().into_owned(),
                path.clone(),
            );
        }
        name.truncate(name.len() - 4);
    }
    Ok((name, input))
}
fn open(lib: &Library, source: &Source) -> io::Result<Session> {
    let (name, input) = source_input(source)?;
    let reader = InputReader::open(&input)?;
    lib.open(
        Box::new(reader),
        OpenOptions {
            name,
            password: source.password.clone(),
            ..Default::default()
        },
        control("opening"),
    )
    .map_err(native)
}

struct Sink;
impl OutputFactory for Sink {
    fn open(&self, _: u32) -> io::Result<Option<Box<dyn Write + Send>>> {
        Ok(None)
    }
}

fn verify(
    lib: &Library,
    path: &Path,
    format: &str,
    password: Option<String>,
    expected: &[Member],
) -> io::Result<()> {
    let mut arc = lib
        .open(
            Box::new(File::open(path)?),
            OpenOptions {
                format: Some(options::handler(format).to_owned()),
                name: format!("output.{format}"),
                password: password.clone(),
                ..Default::default()
            },
            control("verifying"),
        )
        .map_err(native)?;
    if !arc.format().eq_ignore_ascii_case(options::handler(format)) {
        return Err(io::Error::other(format!(
            "output type mismatch: {}",
            arc.format()
        )));
    }
    let entries = arc.entries().map_err(native)?;
    if !options::single(format) {
        let written: BTreeMap<_, _> = entries
            .iter()
            .map(|e| (e.name.trim_end_matches('/'), e))
            .collect();
        for item in expected {
            let Some(e) = written.get(item.name.as_str()) else {
                return Err(io::Error::other(format!(
                    "missing member in encoded archive: {}",
                    item.name
                )));
            };
            if item.symlink != plan::entry(e).symlink
                || item.directory != e.is_dir
                || !e.is_dir && e.size != Some(item.size)
            {
                return Err(io::Error::other(format!(
                    "metadata mismatch for {}",
                    item.name
                )));
            }
            if !item.symlink && item.crc32.zip(e.crc).is_some_and(|(a, b)| a != b) {
                return Err(io::Error::other(format!(
                    "retained data changed for {}",
                    item.name
                )));
            }
            if !e.is_dir && item.size > 0 && password.is_some() && e.encrypted != Some(true) {
                return Err(io::Error::other("output member was not encrypted"));
            }
        }
    } else if entries.len() != 1 {
        return Err(io::Error::other("unexpected stream member count"));
    }
    let report = arc
        .run(None, true, Arc::new(Sink), control("verifying"))
        .map_err(native)?;
    let Some(ok) = successful_indices(&report) else {
        return Err(io::Error::other("new archive did not pass verification"));
    };
    if arc.missing_file_results(&ok).map_err(native)? {
        return Err(io::Error::other("new archive verification incomplete"));
    }
    Ok(())
}

fn write_stream(
    lib: &Library,
    path: &Path,
    item: UpdateItem,
    format: &str,
    options: &WriteOptions,
) -> io::Result<()> {
    let mut file = staged_file(path)?;
    if format == "zst" {
        let mut stream =
            zstd::stream::write::Encoder::new(&mut file, options.level.unwrap_or(3) as i32)?;
        stream.include_checksum(true)?;
        stream.set_pledged_src_size(Some(item.size))?;
        if let Some(threads) = options.threads {
            if threads > 1 {
                stream.multithread(threads)?;
            }
        }
        let mut input = item.data.reader(item.size)?;
        let mut buf = vec![0; 1024 * 1024];
        let notify = control("writing");
        let mut done = 0;
        loop {
            let n = input.read(&mut buf)?;
            if n == 0 {
                break;
            }
            stream.write_all(&buf[..n])?;
            done += n as u64;
            notify.progress(done, Some(item.size));
        }
        stream.finish()?;
        return Ok(());
    }
    lib.write(
        None,
        file,
        vec![item],
        options::parameters(format, options)?,
        control("writing"),
    )
    .map_err(native)
}

fn write_archive(
    lib: &Library,
    path: &Path,
    req: &WriteRequest,
    plan: &mut plan::Plan,
    mut session: Option<Session>,
    left: Arc<AtomicU64>,
    comment: &[u8],
) -> io::Result<()> {
    let opt = &req.options;
    let format = options::format(req)?;
    let stage = path.parent().unwrap();
    let mut direct = false;
    if let Some(s) = session.as_mut() {
        direct = matches!(format, "zip" | "7z" | "tar")
            && s.format().eq_ignore_ascii_case(format)
            && opt.password.is_none()
            && !opt.decrypt
            && !opt.recompress
            && opt.level.is_none()
            && opt.solid.is_none()
            && opt.method.is_none()
            && opt.dictionary_bytes.is_none()
            && opt.properties.is_empty();
        let dir = stage.join("retained");
        let mut seen = HashSet::new();
        let mut extract = BTreeSet::new();
        for item in &mut plan.items {
            let WriteData::Original { index, .. } = item.data else {
                continue;
            };
            if direct && seen.insert(index) {
                continue;
            }
            if item.directory {
                item.data = WriteData::Directory;
                continue;
            }
            extract.insert(index);
            item.data = WriteData::File(dir.join(index.to_string()));
        }
        unpack(s, extract, &dir, &left)?;
        for item in &mut plan.items {
            if let WriteData::File(p) = &item.data {
                if p.starts_with(&dir) {
                    item.size = fs::metadata(p)?.len();
                }
            }
        }
        for (member, item) in plan.manifest.members.iter_mut().zip(&plan.items) {
            member.size = item.size
        }
    }
    let mut items = std::mem::take(&mut plan.items);
    if let Some(compression) = format.strip_prefix("tar.") {
        let tar = stage.join("payload.tar");
        lib.write(
            None,
            staged_file(&tar)?,
            items,
            WriterOptions {
                format: "tar".into(),
                ..Default::default()
            },
            control("packing"),
        )
        .map_err(native)?;
        verify(lib, &tar, "tar", None, &plan.manifest.members)?;
        let size = fs::metadata(&tar)?.len();
        let item = UpdateItem {
            name: "payload.tar".into(),
            data: WriteData::File(tar),
            size,
            directory: false,
            unix_mode: None,
            modified: None,
        };
        write_stream(lib, path, item, compression, opt)?;
        verify(lib, path, compression, None, &[])?;
    } else if options::single(format) {
        write_stream(lib, path, items.pop().unwrap(), format, opt)?;
        verify(lib, path, format, None, &[])?;
    } else {
        lib.write(
            if direct { session.as_mut() } else { None },
            staged_file(path)?,
            items,
            options::parameters(format, opt)?,
            control("writing"),
        )
        .map_err(native)?;
        if format == "zip" {
            zip::set(path, comment)?;
        }
        verify(
            lib,
            path,
            format,
            opt.password.clone(),
            &plan.manifest.members,
        )?;
    }
    Ok(())
}

fn serve(job: Job) -> io::Result<Event> {
    control("planning").progress(0, None);
    let mut req = job.request;
    let lib = Library::load(
        &SevenZipLocator::default()
            .locate()
            .ok_or_else(|| io::Error::other("7-Zip native library unavailable"))?,
    )
    .map_err(native)?;
    let mut entries = vec![];
    let mut session = None;
    let mut corrected_names = HashSet::new();
    let mut comment = vec![];
    let left = Arc::new(AtomicU64::new(
        req.options
            .max_unpacked_bytes
            .unwrap_or(64 * 1024 * 1024 * 1024),
    ));
    let stage = &job.stage;
    if let Some(source) = &req.source {
        source.check()?;
        let mut arc = open(&lib, source)?;
        let mut source_format = match arc.format().to_ascii_lowercase().as_str() {
            "gzip" => "gz".to_owned(),
            "bzip2" => "bz2".to_owned(),
            "zstd" => "zst".to_owned(),
            f => f.to_owned(),
        };
        let same_target = !job.inspect
            && (if req.options.volume_bytes.is_some()
                && req.output.extension().is_none_or(|e| e != "001")
            {
                part_name(&req.output, 1)
            } else {
                req.output.clone()
            })
            .canonicalize()
            .is_ok_and(|path| source.path.canonicalize().is_ok_and(|p| path == p));
        if same_target {
            let physical = arc.physical_archive().map_err(native)?;
            let total = source
                .remaining_volumes
                .iter()
                .try_fold(source.version.bytes, |total, (_, v)| {
                    total.checked_add(v.bytes)
                })
                .ok_or_else(|| invalid("source size overflow"))?;
            if physical.offset.unwrap_or(0) != 0
                || physical.tail_size.unwrap_or(0) != 0
                || physical.size.is_some_and(|size| size != total)
                || (!source.remaining_volumes.is_empty() && physical.size.is_none())
            {
                return Err(invalid(
                    "embedded, trailing or unconfirmed volume data; save as a new archive",
                ));
            }
            if !FORMATS.contains(&source_format.as_str()) {
                return Err(invalid(
                    "read-only formats must be converted to a new archive",
                ));
            }
        }
        if source_format == "zip" {
            comment = zip::read(InputReader::open(&source_input(source)?.1)?)?;
        }
        if format_for(&source.path).is_some_and(|f| f.starts_with("tar."))
            && options::single(&source_format)
        {
            let dir = stage.join("container");
            unpack(&mut arc, BTreeSet::from([0]), &dir, &left)?;
            arc = lib
                .open(
                    Box::new(File::open(dir.join("0"))?),
                    OpenOptions {
                        format: Some("tar".into()),
                        name: "payload.tar".into(),
                        ..Default::default()
                    },
                    control("opening"),
                )
                .map_err(native)?;
            if !arc.format().eq_ignore_ascii_case("tar") {
                return Err(invalid("the wrapped data is not TAR"));
            }
            source_format = format!("tar.{source_format}");
        }
        let hidden = arc.requested_header_password();
        entries = arc.entries().map_err(native)?;
        if source_format == "zip" {
            let catalog = crate::zip_names::NameCatalog::open(&source_input(source)?.1)
                .map_err(io::Error::other)?;
            if catalog.len() != entries.len() {
                return Err(invalid("native and ZIP entry counts differ"));
            }
            for (entry, mut name) in entries.iter_mut().zip(
                catalog
                    .names(&source.name_rules)
                    .map_err(io::Error::other)?,
            ) {
                if entry.is_dir && name.ends_with('/') {
                    name.pop();
                }
                // Some native builds recognize unflagged UTF-8 heuristically.
                // Emit an explicit UTF-8 name even if their spelling agreed.
                if entry.name != name
                    || !catalog.analysis().decisions[entry.index as usize].native
                    || source.name_rules.overrides.contains_key(&entry.index)
                {
                    entry.name = name;
                    corrected_names.insert(entry.index);
                }
            }
        } else if !source.name_rules.is_auto() {
            return Err(invalid("name rules require a ZIP source"));
        }
        if options::single(&source_format) && entries.len() == 1 && entries[0].name.is_empty() {
            entries[0].name = source
                .path
                .file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
        }
        if job.inspect {
            let mut members = entries.iter().map(plan::entry).collect::<Vec<_>>();
            if job.digest {
                compare::hash(&mut arc, &mut members, control("hashing"))?;
            }
            source.check()?;
            return Ok(Event::Manifest(Manifest {
                format: source_format,
                members,
                comment: (!comment.is_empty())
                    .then(|| String::from_utf8_lossy(&comment).into_owned()),
                warnings: vec![],
            }));
        }
        // ZIP/7z carry a symbolic link's text as member data, not a property.
        // Read that text into bounded scratch files, never through the filesystem link.
        let links: BTreeSet<_> = entries
            .iter()
            .filter(|e| e.link.is_none() && e.unix_mode.is_some_and(|m| m & 0o170000 == 0o120000))
            .map(|e| e.index)
            .collect();
        if !links.is_empty() {
            let dir = stage.join("links");
            if links
                .iter()
                .any(|i| entries[*i as usize].size.unwrap_or(u64::MAX) > 4096)
            {
                return Err(invalid("symbolic link target is too long"));
            }
            let limit = Arc::new(AtomicU64::new(
                (links.len() as u64 * 4096).min(left.load(Ordering::Relaxed)),
            ));
            let start = limit.load(Ordering::Relaxed);
            unpack(&mut arc, links.clone(), &dir, &limit)?;
            left.fetch_sub(start - limit.load(Ordering::Relaxed), Ordering::Relaxed);
            for i in links {
                let file = dir.join(i.to_string());
                if fs::metadata(&file)?.len() > 4096 {
                    return Err(invalid("symbolic link target is too long"));
                }
                entries[i as usize].link = Some(fs::read_to_string(file)?);
            }
        }
        if !req.options.decrypt && (hidden || entries.iter().any(|e| e.encrypted == Some(true))) {
            req.options.password = req.options.password.or_else(|| source.password.clone());
            if req.options.password.is_none() {
                return Err(invalid(
                    "encrypted input requires a password or explicit decryption",
                ));
            }
            if hidden && options::format(&req)? == "7z" && req.options.encrypt_headers.is_none() {
                req.options.encrypt_headers = Some(true)
            }
        }
        session = Some(arc);
    }
    let format = options::format(&req)?;
    options::validate(&req, format)?;
    if let Some(text) = &req.options.comment {
        comment = text.as_bytes().to_vec()
    }
    let mut plan = plan::build(
        &req,
        format,
        &entries,
        (format == "zip" && !comment.is_empty())
            .then(|| String::from_utf8_lossy(&comment).into_owned()),
    )?;
    for item in &mut plan.items {
        if let WriteData::Original { index, rename } = &mut item.data {
            *rename |= corrected_names.contains(index);
        }
    }
    if format != "zip" && !comment.is_empty() {
        plan.manifest
            .warnings
            .push("ZIP comment is not supported by the output format".to_owned())
    }
    if job.manifest {
        return Ok(Event::Manifest(plan.manifest));
    }
    let path = stage.join("encoded");
    write_archive(&lib, &path, &req, &mut plan, session, left, &comment)?;
    for (path, before) in &plan.inputs {
        if Version::read(path)? != *before {
            return Err(invalid(format!(
                "input changed during creation: {}",
                path.display()
            )));
        }
    }
    let bytes = fs::metadata(&path)?.len();
    let mut outputs = vec![];
    if let Some(volume) = req.options.volume_bytes {
        let count = bytes.div_ceil(volume).max(1);
        if count > 100_000 {
            return Err(invalid("too many output volumes"));
        }
        let mut input = File::open(&path)?;
        let mut left = bytes;
        let notify = control("splitting");
        for i in 0..count {
            let part = stage.join(format!("new-{i}"));
            let mut target = staged_file(&part)?;
            let n = io::copy(&mut Read::by_ref(&mut input).take(volume), &mut target)?;
            if n != volume.min(left) {
                return Err(io::Error::other("incomplete volume"));
            }
            left -= n;
            notify.progress(bytes - left, Some(bytes));
            outputs.push(part);
        }
    } else {
        let dest = stage.join("new-0");
        fs::rename(&path, &dest)?;
        outputs.push(dest)
    }
    Ok(Event::Done(WriteReport {
        outputs,
        bytes,
        members: plan.manifest.members.len() as u64,
        warnings: plan.manifest.warnings,
    }))
}

// Each writer process handles precisely one request. This lease also covers
// the scratch files created from native OutputFactory callback threads.
// Parent death may land between create_new and registering the inode.
// Let that small critical section finish before terminating the process.
static REGISTERING: Mutex<()> = Mutex::new(());
fn staged_file(path: &Path) -> io::Result<File> {
    let _registration = REGISTERING.lock().unwrap_or_else(|e| e.into_inner());
    lease().create_file(path)
}
static LEASE: std::sync::OnceLock<recovery::WorkerLease> = std::sync::OnceLock::new();
fn lease() -> &'static recovery::WorkerLease {
    LEASE.get().expect("worker lease initialized")
}

// A home-directory backup must not include its own changing receipt.
pub(super) fn internal(path: &Path) -> bool {
    LEASE.get().is_some_and(|lease| lease.internal(path))
}

/// Called only from the isolated archive worker.
pub fn run() -> io::Result<()> {
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    if !line.ends_with('\n') {
        return Err(invalid("incomplete write job"));
    }
    let job: Job = serde_json::from_str(&line).map_err(|_| invalid("invalid write job"))?;
    drop(line);
    // Unlike polling a PID, a pipe cannot be confused by PID reuse and
    // detects SIGKILL even while 7-Zip is inside a non-interruptible callback.
    std::thread::Builder::new()
        .name("write-parent".into())
        .spawn(|| {
            let _ = io::stdin().read_exact(&mut [0u8; 1]);
            let _registration = REGISTERING.lock().unwrap_or_else(|e| e.into_inner());
            #[cfg(unix)]
            unsafe {
                libc::_exit(1);
            }
            #[cfg(not(unix))]
            std::process::exit(1);
        })?;
    let guard = recovery::worker_lease(&job.receipt, &job.stage)?;
    LEASE
        .set(guard)
        .map_err(|_| invalid("writer can only run once"))?;
    send(serve(job).unwrap_or_else(|e| match e.kind() {
        io::ErrorKind::StorageFull => Event::StorageFull(e.to_string()),
        _ => Event::Error(e.to_string()),
    }))
}
