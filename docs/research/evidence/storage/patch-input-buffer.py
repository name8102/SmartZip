#!/usr/bin/env python3
"""Apply the Linux-only input buffering experiment in a disposable checkout."""
from pathlib import Path
import sys


def replace(path, before, after):
    text = path.read_text()
    assert text.count(before) == 1, path
    path.write_text(text.replace(before, after))


root = Path(sys.argv[1]) / "crates/smartzip-archive/src"
replace(
    root / "worker.rs",
    """        let session = library.as_ref().unwrap().open(
            Box::new(stream),""",
    """        let stream: Box<dyn smartzip_sevenzip::ReadSeek + Send> =
            match std::env::var("SMARTZIP_INPUT_BUFFER").as_deref() {
                Ok("64k") => Box::new(io::BufReader::with_capacity(64 * 1024, stream)),
                Ok("1m") => Box::new(io::BufReader::with_capacity(1024 * 1024, stream)),
                Ok("sequential") => {
                    stream.advise_sequential().unwrap();
                    Box::new(stream)
                }
                _ => Box::new(stream),
            };
        let session = library.as_ref().unwrap().open(
            stream,""",
)
replace(
    root / "source.rs",
    "impl InputReader {",
    """impl InputReader {
    pub(crate) fn advise_sequential(&self) -> io::Result<()> {
        use std::os::fd::AsRawFd;
        if let Some(active) = &self.active {
            let code = unsafe { libc::posix_fadvise(active.file.as_raw_fd(), 0, 0, libc::POSIX_FADV_SEQUENTIAL) };
            if code != 0 {
                return Err(io::Error::from_raw_os_error(code));
            }
        }
        Ok(())
    }
""",
)
