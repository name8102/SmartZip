//! SZS1: one native session lists a container and decodes the retained indices.
//! Output is provisional until the worker confirms the complete batch.
use anyhow::{ensure, Context};
use serde::Deserialize;
use std::{
    io::{self, BufRead, BufReader, Read, Write},
    os::fd::AsRawFd,
    path::Path,
    process::{Child, ChildStdout, Command, Stdio},
};

#[derive(Deserialize)]
pub struct Member {
    pub index: usize,
    pub name: String,
    pub size: u64,
    pub is_dir: bool,
    encrypted: Option<bool>,
    pub crc: Option<u32>,
}

struct Pipe {
    output: ChildStdout,
    cancelled: Box<dyn Fn() -> bool + Send>,
}
impl Read for Pipe {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        // Solid archives can spend a long time skipping unselected blocks
        // without emitting a byte. Do not wait for the next frame to cancel.
        let mut fd = libc::pollfd {
            fd: self.output.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        while !(self.cancelled)() {
            match unsafe { libc::poll(&mut fd, 1, 100) } {
                0 => continue,
                -1 => {
                    let err = io::Error::last_os_error();
                    if err.kind() != io::ErrorKind::Interrupted {
                        return Err(err);
                    }
                }
                _ => return self.output.read(buf),
            }
        }
        Err(io::Error::other("Archive operation cancelled"))
    }
}

#[must_use = "Call finish() before publishing decoded members"]
pub struct Decoder {
    child: Child,
    stream: BufReader<Pipe>,
}
impl Drop for Decoder {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Decoder {
    pub fn open(path: &Path) -> anyhow::Result<(Self, Vec<Member>)> {
        Self::open_package(path, 8 << 30, |_| Ok(()), || false)
    }

    pub fn open_zip(path: &Path) -> anyhow::Result<(Self, Vec<Member>)> {
        Self::open_with(
            path,
            |cmd| {
                cmd.arg("--zip");
                Ok(())
            },
            || false,
        )
    }

    pub fn open_package(
        path: &Path,
        tar_limit: u64,
        prepare: impl FnOnce(&mut Command) -> io::Result<()>,
        cancelled: impl Fn() -> bool + Send + 'static,
    ) -> anyhow::Result<(Self, Vec<Member>)> {
        Self::open_with(
            path,
            |cmd| {
                cmd.arg("--tar-limit").arg(tar_limit.to_string());
                prepare(cmd)
            },
            cancelled,
        )
    }

    fn open_with(
        path: &Path,
        prepare: impl FnOnce(&mut Command) -> io::Result<()>,
        cancelled: impl Fn() -> bool + Send + 'static,
    ) -> anyhow::Result<(Self, Vec<Member>)> {
        ensure!(!cancelled(), "Archive operation cancelled");
        let mut command = Command::new(
            std::env::var_os("SMARTZIP_STREAM").unwrap_or_else(|| "smartzip-stream".into()),
        );
        command
            .arg(path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        prepare(&mut command)?;
        let mut child = command
            .spawn()
            .context("Could not launch SmartZip stream worker")?;
        let output = child.stdout.take().expect("piped stdout");
        let mut decoder = Self {
            child,
            stream: BufReader::new(Pipe {
                output,
                cancelled: Box::new(cancelled),
            }),
        };
        let mut header = Vec::new();
        decoder
            .stream
            .by_ref()
            .take(64 << 20)
            .read_until(b'\n', &mut header)?;
        ensure!(
            header.starts_with(b"SZS1") && header.ends_with(b"\n"),
            "Missing or oversized SmartZip catalog"
        );
        let members: Vec<Member> = serde_json::from_slice(&header[4..])?;
        let mut names = std::collections::HashSet::new();
        for (index, member) in members.iter().enumerate() {
            ensure!(member.index == index, "Invalid archive index");
            let name = member.name.replace('\\', "/");
            ensure!(
                !name.is_empty()
                    && !name.starts_with('/')
                    && !name.contains([':', '\0'])
                    && !name.split('/').any(|part| part == ".."),
                "Unsafe archive path"
            );
            ensure!(
                names.insert(Path::new(&name).to_path_buf()),
                "Duplicate archive path"
            );
            ensure!(
                member.encrypted != Some(true),
                "Encrypted archive entries are unsupported"
            );
        }
        Ok((decoder, members))
    }

    /// Select regular files once, in catalog order. Skip this for listing only.
    pub fn select(&mut self, indices: impl Iterator<Item = usize>) -> anyhow::Result<()> {
        let indices: Vec<_> = indices.collect();
        ensure!(
            indices.windows(2).all(|pair| pair[0] < pair[1]),
            "Invalid SmartZip selection order"
        );
        let mut request = serde_json::to_vec(&indices)?;
        request.push(b'\n');
        self.child
            .stdin
            .take()
            .context("Already sent SmartZip selection")?
            .write_all(&request)?;
        Ok(())
    }

    pub fn read_member(
        &mut self,
        expected_index: usize,
        expected_size: u64,
        consume: impl FnOnce(&mut dyn Read) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        ensure!(self.child.stdin.is_none(), "Missing SmartZip selection");
        let mut index = [0; 4];
        let mut size = [0; 8];
        self.stream.read_exact(&mut index)?;
        self.stream.read_exact(&mut size)?;
        ensure!(
            u32::from_le_bytes(index) as usize == expected_index
                && u64::from_le_bytes(size) == expected_size,
            "Unexpected SmartZip frame for member {expected_index}"
        );
        let mut reader = self.stream.by_ref().take(expected_size);
        consume(&mut reader)?;
        ensure!(
            reader.limit() == 0,
            "Incomplete SmartZip member {expected_index}"
        );
        Ok(())
    }

    pub fn finish(mut self) -> anyhow::Result<()> {
        drop(self.child.stdin.take());
        ensure!(self.stream.read(&mut [0])? == 0, "Unexpected SmartZip data");
        let status = self.child.wait()?;
        ensure!(status.success(), "SmartZip rejected the archive: {status}");
        Ok(())
    }
}
