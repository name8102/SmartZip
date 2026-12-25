use super::*;
use smartzip_sevenzip::{Control, OutputFactory, Session};
use std::{
    io::Write,
    sync::{Arc, Mutex},
};

#[derive(Debug, Serialize, Deserialize)]
pub struct Comparison {
    pub equal: usize,
    pub differences: Vec<Difference>,
}
#[derive(Debug, Serialize, Deserialize)]
pub struct Difference {
    pub name: String,
    pub left: Vec<Member>,
    pub right: Vec<Member>,
}

type Digests = Arc<Mutex<BTreeMap<u32, (u64, String)>>>;
struct Hashes(Digests);
struct Content {
    result: Digests,
    index: u32,
    hasher: blake3::Hasher,
}
impl Write for Content {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.hasher.update(data);
        Ok(data.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        self.result
            .lock()
            .map_err(|_| io::Error::other("checksum failed"))?
            .insert(
                self.index,
                (self.hasher.count(), self.hasher.finalize().to_string()),
            );
        Ok(())
    }
}
impl OutputFactory for Hashes {
    fn open(&self, index: u32) -> io::Result<Option<Box<dyn Write + Send>>> {
        Ok(Some(Box::new(Content {
            result: self.0.clone(),
            index,
            hasher: blake3::Hasher::new(),
        })))
    }
}
pub(super) fn hash(
    session: &mut Session,
    members: &mut [Member],
    progress: Arc<dyn Control>,
) -> io::Result<()> {
    let digests = Digests::default();
    let report = session
        .run(None, false, Arc::new(Hashes(digests.clone())), progress)
        .map_err(io::Error::other)?;
    let ok = crate::worker::successful_indices(&report)
        .ok_or_else(|| io::Error::other("not all members are verifiable"))?;
    let mut hashes = digests
        .lock()
        .map_err(|_| io::Error::other("checksum failed"))?;
    for m in members.iter_mut().filter(|m| !m.directory) {
        let index = m.original_index.unwrap();
        if !ok.contains(&index) {
            return Err(io::Error::other("missing verification result"));
        }
        let Some((size, digest)) = hashes.remove(&index) else {
            return Err(io::Error::other("missing content digest"));
        };
        m.blake3 = Some(digest);
        m.size = size;
    }
    Ok(())
}
/// Compare names and uncompressed bytes, not compressed layout or timestamps.
pub async fn compare(
    left: Source,
    right: Source,
    cancel: CancellationToken,
) -> io::Result<Comparison> {
    let mut groups = BTreeMap::<String, [Vec<Member>; 2]>::new();
    for (side, source) in [left, right].into_iter().enumerate() {
        for member in verified_manifest(source, cancel.clone()).await?.members {
            groups.entry(member.name.clone()).or_default()[side].push(member);
        }
    }
    let key = |m: &Member| (m.directory, m.symlink, m.size, m.blake3.clone());
    let mut result = Comparison {
        equal: 0,
        differences: Vec::new(),
    };
    for (name, [mut left, mut right]) in groups {
        left.sort_by_key(key);
        right.sort_by_key(key);
        if left.iter().map(key).eq(right.iter().map(key)) {
            result.equal += left.len()
        } else {
            result.differences.push(Difference { name, left, right })
        }
    }
    Ok(result)
}
