//! Read-only, single-session stream for consumers that supply their own writers.
//! The process exit status commits the entire stream; never publish a prefix.
use smartzip_sevenzip::{Control, Entry, Library, OpenOptions, OutputFactory, RunReport, Session};
use std::{
    env,
    error::Error,
    fs::File,
    io::{self, BufRead, BufWriter, Read, Seek, Write},
    path::PathBuf,
    sync::Arc,
};

struct Batch(Vec<Entry>);
impl Control for Batch {}
impl OutputFactory for Batch {
    fn open(&self, index: u32) -> io::Result<Option<Box<dyn Write + Send>>> {
        let size = self
            .0
            .get(index as usize)
            .and_then(|entry| entry.size)
            .ok_or_else(|| io::Error::other("missing member size"))?;
        let mut output = BufWriter::new(io::stdout());
        output.write_all(&index.to_le_bytes())?;
        output.write_all(&size.to_le_bytes())?;
        Ok(Some(Box::new(Member {
            output,
            remaining: size,
        })))
    }
}

struct Member {
    output: BufWriter<io::Stdout>,
    remaining: u64,
}
impl Write for Member {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.len() as u64 > self.remaining {
            return Err(io::Error::other("member larger than declared"));
        }
        let n = self.output.write(buf)?;
        self.remaining -= n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        // 7-Zip's operation-result callback closes the logical member.
        if self.remaining != 0 {
            return Err(io::Error::other("truncated member"));
        }
        self.output.flush()
    }
}

// A compressed tar is one logical archive. Spool its sequential wrapper
// anonymously, checking *actual* bytes even when the format declares no size.
struct Wrapper(File, u64);
impl Control for Wrapper {}
impl OutputFactory for Wrapper {
    fn open(&self, index: u32) -> io::Result<Option<Box<dyn Write + Send>>> {
        if index != 0 {
            return Err(io::Error::other("multiple compressed streams"));
        }
        Ok(Some(Box::new(Wrapper(self.0.try_clone()?, self.1))))
    }
}
impl Write for Wrapper {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() as u64 > self.1 {
            return Err(io::Error::other("tar wrapper exceeds the byte limit"));
        }
        let n = self.0.write(bytes)?;
        self.1 -= n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

fn unwrap_tar(
    library: &Library,
    mut session: Session,
    limit: u64,
) -> Result<Session, Box<dyn Error>> {
    if !matches!(
        session.format().to_ascii_lowercase().as_str(),
        "gzip" | "bzip2" | "xz" | "zstd"
    ) {
        return Ok(session);
    }
    if session.item_count()? != 1 || session.entries()?[0].size.is_some_and(|n| n > limit) {
        return Err("invalid or oversized tar wrapper".into());
    }
    let mut file = tempfile::tempfile()?;
    let target = Arc::new(Wrapper(file.try_clone()?, limit));
    let report = session.run(Some(&[0]), false, target.clone(), target)?;
    verify(report, &[0])?;
    drop(session);
    if file.metadata()?.len() > limit {
        return Err("tar wrapper exceeds the byte limit".into());
    }
    file.rewind()?;
    let inner = library.open(
        Box::new(file),
        OpenOptions {
            format: Some("tar".into()),
            name: "payload.tar".into(),
            ..Default::default()
        },
        Arc::new(Batch(Vec::new())),
    )?;
    if !inner.format().eq_ignore_ascii_case("tar") {
        return Err("compressed stream is not a tar archive".into());
    }
    Ok(inner)
}

fn main() -> Result<(), Box<dyn Error>> {
    #[cfg(target_os = "linux")]
    unsafe {
        // Release any inherited disk leases if the host process disappears.
        libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
        if libc::getppid() == 1 {
            return Err("parent exited".into());
        }
    }
    let mut args = env::args_os().skip(1);
    let path = PathBuf::from(args.next().ok_or("missing archive")?);
    let mut options = OpenOptions {
        name: path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned(),
        ..Default::default()
    };
    let tar_limit = match args.next().as_deref().and_then(|v| v.to_str()) {
        Some("--tar-limit") => Some(
            args.next()
                .ok_or("missing limit")?
                .to_string_lossy()
                .parse()?,
        ),
        Some("--zip") => {
            options.format = Some("zip".into());
            None
        }
        None => None,
        _ => return Err("invalid stream option".into()),
    };
    if args.next().is_some() {
        return Err("too many arguments".into());
    }
    let library = Library::load(&PathBuf::from(
        env::var_os("SMARTZIP_7Z_LIBRARY").ok_or("missing packaged 7-Zip library")?,
    ))?;
    let source = File::open(&path)?;
    if !source.metadata()?.is_file() {
        return Err("expected a regular file".into());
    }
    let zip_only = options.format.is_some();
    let mut session = library.open(Box::new(source), options, Arc::new(Batch(Vec::new())))?;
    if zip_only && !session.format().eq_ignore_ascii_case("zip") {
        return Err("expected a ZIP archive".into());
    }
    if let Some(limit) = tar_limit {
        session = unwrap_tar(&library, session, limit)?;
    }
    if session.item_count()? > 1_000_000 {
        return Err("too many members".into());
    }
    let entries = session.entries()?;
    for e in &entries {
        if e.link.is_some()
            || e.hard_link.is_some()
            || e.unix_mode
                .is_some_and(|m| !matches!(m & 0o170000, 0 | 0o040000 | 0o100000))
            || e.special
        {
            return Err("unsupported special member".into());
        }
    }
    let mut output = io::stdout().lock();
    output.write_all(b"SZS1")?;
    serde_json::to_writer(&mut output, &entries)?;
    output.write_all(b"\n")?;
    output.flush()?;
    drop(output);

    // EOF after listing is a successful catalog-only operation.
    let mut selection = String::new();
    if io::stdin()
        .lock()
        .take(16 * 1024 * 1024)
        .read_line(&mut selection)?
        == 0
    {
        return Ok(());
    }
    if !selection.ends_with('\n') {
        return Err("unterminated or oversized selection".into());
    }
    let indices: Vec<u32> = serde_json::from_str(&selection)?;
    if indices.is_empty() {
        return Ok(());
    }
    for &index in &indices {
        let e = entries.get(index as usize).ok_or("invalid member index")?;
        if e.is_dir || e.size.is_none() || e.encrypted == Some(true) {
            return Err("expected a regular unencrypted member with known length".into());
        }
    }
    let batch = Arc::new(Batch(entries));
    let report = session.run(Some(&indices), false, batch.clone(), batch)?;
    verify(report, &indices)
}

fn verify(report: RunReport, indices: &[u32]) -> Result<(), Box<dyn Error>> {
    if report.hresult != 0
        || report.flags.errors.unwrap_or(0) != 0
        || !report.stream_errors.is_empty()
        || report.extra_results.iter().any(|item| item.result != 0)
        || report.items.iter().any(|item| item.result != 0)
    {
        return Err("7-Zip failed to verify the batch".into());
    }
    let seen: std::collections::HashSet<_> = report.items.iter().map(|item| item.index).collect();
    if indices.iter().any(|i| !seen.contains(i)) {
        return Err("missing member result".into());
    }
    Ok(())
}
