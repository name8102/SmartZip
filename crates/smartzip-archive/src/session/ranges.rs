use super::*;
use crate::{source::InputReader, zip_names, ReadExtent};
use std::{
    collections::VecDeque,
    io::{Read, Seek, SeekFrom},
};

const RAM_BUDGET: usize = 32 * 1024 * 1024;
const RAM_ITEMS: usize = 32;

#[derive(Default)]
pub(super) struct Cache {
    // One large, seekable member per session. Switching media drops the old
    // file before decoding the next, including on cancellation or disk full.
    disk: Option<VerifiedBatch>,
    memory: VecDeque<(u32, Vec<u8>)>,
    stored: Option<Vec<zip_names::ZipName>>,
    last_preview: Option<u32>,
}

impl Cache {
    fn insert(&mut self, index: u32, bytes: Vec<u8>) {
        let mut size = bytes.len() + self.memory.iter().map(|v| v.1.len()).sum::<usize>();
        while size > RAM_BUDGET || self.memory.len() >= RAM_ITEMS {
            if let Some((_, v)) = self.memory.pop_back() {
                size -= v.len()
            } else {
                break;
            }
        }
        self.memory.push_front((index, bytes));
    }

    fn hit(&mut self, index: u32) -> Option<&[u8]> {
        let pos = self.memory.iter().position(|(i, _)| *i == index)?;
        if pos != 0 {
            let member = self.memory.remove(pos)?;
            self.memory.push_front(member);
        }
        self.memory.front().map(|v| v.1.as_slice())
    }
}

fn read(
    mut reader: impl Read + Seek,
    start: u64,
    offset: u64,
    size: u64,
    len: usize,
    verified: bool,
) -> Result<Chunk> {
    let n = (len as u64).min(size.saturating_sub(offset)) as usize;
    let mut bytes = vec![0; n];
    if n != 0 {
        let pos = start
            .checked_add(offset)
            .ok_or_else(|| limit("invalid byte range"))?;
        reader
            .seek(SeekFrom::Start(pos))
            .and_then(|_| reader.read_exact(&mut bytes))
            .map_err(|e| SmartZipError::io(None, e))?;
    }
    Ok(Chunk {
        bytes,
        eof: offset.saturating_add(n as u64) >= size,
        verified,
    })
}

impl ArchiveSession {
    /// Warm a caller-selected display window in one native call, particularly
    /// useful for a solid block. Only complete, verified items enter the LRU.
    /// Unknown-length or over-budget requests are rejected before decoding.
    pub async fn prefetch(&self, indices: &[u32], cancel: CancellationToken) -> Result<usize> {
        let mut cache = self.begin(&cancel).await?;
        self.prefetch_locked(&mut cache, indices, cancel).await
    }

    /// Warm a solid page only when the focused member itself is missing.
    /// Sliding a window by one on every keypress would have to decode the
    /// entire block prefix again just to fill its trailing edge.
    pub async fn prefetch_preview(&self, index: u32, cancel: CancellationToken) -> Result<usize> {
        let focused = self.file(index)?;
        if !focused
            .native
            .as_ref()
            .is_some_and(|n| n.block.is_some() && n.encrypted != Some(true))
        {
            return Ok(0);
        }
        let mut cache = self.begin(&cancel).await?;
        let reverse = cache
            .last_preview
            .replace(index)
            .is_some_and(|previous| index < previous);
        if cache.hit(index).is_some() {
            return Ok(0);
        }
        let mut keys = self.window_from(index, reverse);
        // Starting on the last item of a solid block is common on reverse navigation.
        if keys.len() < 2 && !reverse {
            keys = self.window_from(index, true);
        }
        if keys.len() < 2 {
            return Ok(0);
        }
        self.prefetch_locked(&mut cache, &keys, cancel).await
    }

    async fn prefetch_locked(
        &self,
        cache: &mut Cache,
        indices: &[u32],
        cancel: CancellationToken,
    ) -> Result<usize> {
        if indices.len() > RAM_ITEMS {
            return Err(limit("too many preview entries"));
        }
        let mut keys = indices.to_vec();
        keys.sort_unstable();
        keys.dedup();
        let mut expected = 0u64;
        let mut entries = vec![];
        for index in keys {
            if cache.memory.iter().any(|(i, _)| *i == index) {
                continue;
            }
            let n = self
                .file(index)?
                .uncompressed_size
                .filter(|n| *n <= MAX_RANGE as u64)
                .ok_or_else(|| limit("member not suitable for prefetch"))?;
            expected += n;
            entries.push(self.reference(index)?.clone());
        }
        let count = entries.len();
        if count == 0 {
            return Ok(0);
        }
        if expected > self.options.byte_limit.min(RAM_BUDGET as u64) {
            return Err(limit("prefetch exceeds session budget"));
        }
        let keys = entries.iter().map(|r| r.index).collect::<Vec<_>>();
        let mut batch = self
            .backend
            .read_batch(
                &self.options.input.path,
                entries,
                self.options.password.as_deref(),
                expected as usize,
                Arc::new(self.context.clone().with_cancellation(cancel.clone())),
            )
            .await?;
        cancelled(&cancel)?;
        self.validate()?;
        for &index in &keys {
            if self.file(index)?.uncompressed_size
                != Some(batch.get(&index).map_or(0, |v| v.len() as u64))
            {
                return Err(SmartZipError::CorruptedArchive {
                    path: self.options.input.path.clone(),
                    detail: "incorrect batch member size".into(),
                });
            }
        }
        for index in keys {
            cache.insert(index, batch.remove(&index).unwrap_or_default());
        }
        Ok(count)
    }

    /// Find a bounded neighborhood of *the same* solid block, never a
    /// potentially expensive collection of unrelated files or protected data.
    pub fn solid_window(&self, index: u32) -> Vec<u32> {
        self.window_from(index, false)
    }

    fn window_from(&self, index: u32, reverse: bool) -> Vec<u32> {
        let Ok(entry) = self.file(index) else {
            return vec![];
        };
        let Some(block) = entry.native.as_ref().and_then(|n| n.block) else {
            return vec![];
        };
        let mut remaining = self.options.byte_limit.min(12 * 1024 * 1024);
        let mut keys = vec![];
        for offset in 0..12 {
            let Some(next) = (if reverse {
                index.checked_sub(offset)
            } else {
                index.checked_add(offset)
            }) else {
                break;
            };
            let Ok(e) = self.file(next) else { break };
            if !e
                .native
                .as_ref()
                .is_some_and(|n| n.block == Some(block) && n.encrypted != Some(true))
            {
                break;
            }
            let Some(n) = e
                .uncompressed_size
                .filter(|n| *n <= remaining && *n <= MAX_RANGE as u64)
            else {
                break;
            };
            keys.push(next);
            remaining -= n;
        }
        keys
    }

    fn direct(&self, cache: &mut Cache, index: u32) -> Option<(InputReader, u64, u64)> {
        let input = &self.options.input;
        let entry = self.file(index).ok()?;
        let native = entry.native.as_ref()?;
        if self.listing.format != Some(ArchiveFormat::Zip)
            || input.volumes.len() > 1
            || native.encrypted == Some(true)
            || entry.compressed_size != entry.uncompressed_size
        {
            return None;
        }
        let names = cache
            .stored
            .get_or_insert_with(|| zip_names::read(input).unwrap_or_default());
        if names.len() != self.listing.entries.len() {
            return None;
        }
        let mut reader = InputReader::open(input).ok()?;
        let size = entry.uncompressed_size?;
        let start = names
            .get(index as usize)?
            .stored_offset(&mut reader, size, native.crc?)?;
        Some((reader, start, size))
    }

    pub async fn access_cost(&self, index: u32) -> Result<AccessCost> {
        let mut cache = self.cache.lock().await;
        self.validate()?;
        let entry = self.file(index)?;
        Ok(if self.direct(&mut cache, index).is_some() {
            AccessCost::Direct
        } else if entry
            .uncompressed_size
            .is_some_and(|n| n <= MAX_RANGE as u64)
        {
            AccessCost::Memory
        } else {
            AccessCost::Materialize
        })
    }

    /// Read a complete, verified member into bounded memory. For unbounded
    /// consumers prefer stage() or read_range(), never a caller-sized Vec.
    pub async fn read_complete(
        &self,
        index: u32,
        max_bytes: usize,
        cancel: CancellationToken,
    ) -> Result<Vec<u8>> {
        let mut cache = self.begin(&cancel).await?;
        let max_bytes =
            max_bytes.min(usize::try_from(self.options.byte_limit).unwrap_or(usize::MAX));
        if max_bytes == 0
            || self
                .file(index)?
                .uncompressed_size
                .is_some_and(|n| n > max_bytes as u64)
        {
            return Err(limit("member exceeds preview limit"));
        }
        if let Some(bytes) = cache.hit(index) {
            if bytes.len() > max_bytes {
                return Err(limit("member exceeds preview limit"));
            }
            self.backend.counters.hits.fetch_add(1, Relaxed);
            return Ok(bytes.to_owned());
        }
        let bytes = self
            .decode(index, ReadExtent::Complete { max_bytes }, &cancel)
            .await?
            .bytes;
        if bytes.len() <= MAX_RANGE {
            cache.insert(index, bytes.clone());
        }
        Ok(bytes)
    }

    async fn decode(
        &self,
        index: u32,
        extent: ReadExtent,
        cancel: &CancellationToken,
    ) -> Result<crate::MemberReadResult> {
        let request = self.reference(index)?.clone();
        let result = self
            .backend
            .read_scoped(
                self.options.input.path.clone(),
                request,
                self.options.password.as_deref(),
                extent,
                Arc::new(self.context.clone().with_cancellation(cancel.clone())),
            )
            .await?;
        cancelled(cancel)?;
        self.validate()?;
        if result.complete
            && self
                .file(index)?
                .uncompressed_size
                .is_some_and(|n| n != result.bytes.len() as u64)
        {
            return Err(SmartZipError::CorruptedArchive {
                path: self.options.input.path.clone(),
                detail: "incorrect decoded size".into(),
            });
        }
        Ok(result)
    }

    /// Bounded inspection without materializing a large compressed member.
    pub async fn prefix(
        &self,
        index: u32,
        bytes: usize,
        cancel: CancellationToken,
    ) -> Result<Chunk> {
        if bytes == 0 || bytes > MAX_RANGE || bytes as u64 > self.options.byte_limit {
            return Err(limit("invalid prefix length"));
        }
        if self
            .file(index)?
            .uncompressed_size
            .is_some_and(|n| n <= bytes as u64)
        {
            return self.read_range(index, 0, bytes, cancel).await;
        }
        let mut cache = self.begin(&cancel).await?;
        if let Some(data) = cache.hit(index) {
            self.backend.counters.hits.fetch_add(1, Relaxed);
            return read(
                std::io::Cursor::new(data),
                0,
                0,
                data.len() as u64,
                bytes,
                true,
            );
        }
        if let Some((reader, start, size)) = self.direct(&mut cache, index) {
            let chunk = read(reader, start, 0, size, bytes, false)?;
            self.validate()?;
            self.backend
                .counters
                .direct
                .fetch_add(chunk.bytes.len() as u64, Relaxed);
            return Ok(chunk);
        }
        let r = self
            .decode(index, ReadExtent::Prefix { bytes }, &cancel)
            .await?;
        Ok(Chunk {
            bytes: r.bytes,
            eof: r.complete,
            verified: r.complete,
        })
    }

    /// A bounded, seekable preview. Partial stored reads deliberately carry
    /// verified=false; a full export must go through a verified operation.
    pub async fn read_range(
        &self,
        index: u32,
        offset: u64,
        length: usize,
        cancel: CancellationToken,
    ) -> Result<Chunk> {
        if length > MAX_RANGE {
            return Err(limit("range exceeds 8 MiB"));
        }
        let mut cache = self.begin(&cancel).await?;
        let size = self.file(index)?.uncompressed_size;
        if length == 0 || size.is_some_and(|n| n > 0 && offset >= n) {
            return Ok(Chunk {
                bytes: vec![],
                verified: false,
                eof: size.is_some_and(|n| offset >= n),
            });
        }
        if let Some(bytes) = cache.hit(index) {
            self.backend.counters.hits.fetch_add(1, Relaxed);
            return read(
                std::io::Cursor::new(bytes),
                0,
                offset,
                bytes.len() as u64,
                length,
                true,
            );
        }
        if let Some((reader, start, size)) = (offset != 0
            || size.is_some_and(|n| n > length as u64))
        .then(|| self.direct(&mut cache, index))
        .flatten()
        {
            if (length as u64).min(size.saturating_sub(offset)) > self.options.byte_limit {
                return Err(limit("range exceeds limit"));
            }
            let chunk = read(reader, start, offset, size, length, false)?;
            self.validate()?;
            self.backend
                .counters
                .direct
                .fetch_add(chunk.bytes.len() as u64, Relaxed);
            return Ok(chunk);
        }
        if size.is_some_and(|n| n > self.options.byte_limit) {
            return Err(limit("member exceeds materialization limit"));
        }
        if size.is_some_and(|n| n <= MAX_RANGE as u64) {
            let max_bytes = self.options.byte_limit.min(MAX_RANGE as u64) as usize;
            if max_bytes == 0 {
                return Err(limit("zero budget"));
            }
            let bytes = self
                .decode(index, ReadExtent::Complete { max_bytes }, &cancel)
                .await?
                .bytes;
            let chunk = read(
                std::io::Cursor::new(&bytes),
                0,
                offset,
                bytes.len() as u64,
                length,
                true,
            )?;
            cache.insert(index, bytes);
            return Ok(chunk);
        }
        if cache
            .disk
            .as_ref()
            .is_none_or(|b| b.members()[0].index != index)
        {
            cache.disk = None;
            cache.disk = Some(self.stage_locked(&[index], None, &cancel).await?);
        } else {
            self.backend.counters.hits.fetch_add(1, Relaxed);
        }
        let batch = cache.disk.as_ref().unwrap();
        let chunk = read(
            batch.open(index)?,
            0,
            offset,
            batch.members()[0].size,
            length,
            true,
        )?;
        self.validate()?;
        Ok(chunk)
    }
}
