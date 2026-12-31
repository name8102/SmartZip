//! Count bytes returned by actual scanner reads, including overlapping windows
//! and metadata seeks. Search extent, decoder I/O and cache hits are distinct.
use std::{
    io::{self, Read, Seek, SeekFrom},
    sync::atomic::{AtomicU64, Ordering::Relaxed},
};

#[derive(Default)]
pub struct ReadBudget {
    limit: Option<u64>,
    charged: AtomicU64,
}

impl ReadBudget {
    pub fn new(limit: Option<u64>) -> Self {
        Self {
            limit,
            ..Self::default()
        }
    }
    pub fn used(&self) -> u64 {
        self.charged.load(Relaxed)
    }
    pub fn reader<'a, R: Read + Seek + 'a>(&'a self, source: R) -> impl Read + Seek + 'a {
        Meter {
            source,
            budget: self,
        }
    }
}

struct Meter<'a, R> {
    source: R,
    budget: &'a ReadBudget,
}
impl<R: Seek> Seek for Meter<'_, R> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.source.seek(pos)
    }
}

#[derive(Debug)]
pub struct Exhausted;
impl std::fmt::Display for Exhausted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("scan read limit exceeded")
    }
}
impl std::error::Error for Exhausted {}

impl<R: Read> Read for Meter<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let limit = self.budget.limit.unwrap_or(u64::MAX);
        let counter = &self.budget.charged;
        // Reserve before I/O across concurrent lanes, without holding a lock
        // over a network read. Return any short-read remainder immediately.
        let mut start = counter.load(Relaxed);
        let reserved = loop {
            if start >= limit {
                return Err(io::Error::other(Exhausted));
            }
            let n = (limit - start).min(buf.len() as u64);
            match counter.compare_exchange_weak(start, start + n, Relaxed, Relaxed) {
                Ok(_) => break n as usize,
                Err(actual) => start = actual,
            }
        };
        let read = self.source.read(&mut buf[..reserved]);
        let actual = read.as_ref().copied().unwrap_or(0);
        if actual < reserved {
            counter.fetch_sub((reserved - actual) as u64, Relaxed);
        }
        read
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rereads_consume_allowance_short_reads_return_unused_reservation() {
        let budget = ReadBudget::new(Some(5));
        let mut file = budget.reader(io::Cursor::new([1, 2, 3]));
        let mut buf = [0; 8];
        assert_eq!(file.read(&mut buf).unwrap(), 3);
        file.rewind().unwrap();
        assert_eq!(file.read(&mut buf).unwrap(), 2);
        assert_eq!(budget.used(), 5);
        assert!(file
            .read(&mut buf)
            .unwrap_err()
            .get_ref()
            .unwrap()
            .is::<Exhausted>());
    }
}
