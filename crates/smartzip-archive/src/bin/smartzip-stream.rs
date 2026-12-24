//! Read-only, single-session stream for consumers that supply their own writers.
//! The process exit status commits the entire stream; never publish a prefix.
use smartzip_sevenzip::{Control, Entry, Library, OpenOptions, OutputFactory};
use std::{
    env,
    error::Error,
    fs::File,
    io::{self, BufRead, BufWriter, Read, Write},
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

fn main() -> Result<(), Box<dyn Error>> {
    #[cfg(target_os = "linux")]
    unsafe {
        // Release any inherited disk leases if the host process disappears.
        libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
        if libc::getppid() == 1 {
            return Err("parent exited".into());
        }
    }
    let path = PathBuf::from(env::args_os().nth(1).ok_or("missing archive")?);
    let library = Library::load(&PathBuf::from(
        env::var_os("SMARTZIP_7Z_LIBRARY").ok_or("missing packaged 7-Zip library")?,
    ))?;
    let source = File::open(&path)?;
    if !source.metadata()?.is_file() {
        return Err("expected a regular file".into());
    }
    let mut session = library.open(
        Box::new(source),
        OpenOptions {
            name: path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
            ..Default::default()
        },
        Arc::new(Batch(Vec::new())),
    )?;
    if session.item_count()? > 1_000_000 {
        return Err("too many members".into());
    }
    let entries = session.entries()?;
    for e in &entries {
        if e.link.is_some()
            || e.hard_link.is_some()
            || e.unix_mode
                .is_some_and(|m| !matches!(m & 0o170000, 0 | 0o040000 | 0o100000))
            || session.special_member(e.index)?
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
