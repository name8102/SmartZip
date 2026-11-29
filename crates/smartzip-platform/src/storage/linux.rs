use super::{describe, nearest, network_server, Devices, Medium, StorageInfo, StorageLocality};
use std::{
    collections::{HashMap, HashSet},
    ffi::{CString, OsStr, OsString},
    fs::{self, OpenOptions},
    io,
    os::{
        fd::AsRawFd,
        unix::{
            ffi::{OsStrExt, OsStringExt},
            fs::{MetadataExt, OpenOptionsExt},
        },
    },
    path::{Path, PathBuf},
};

#[derive(Default)]
pub(super) struct Probe {
    mounts: Option<HashMap<u64, Mount>>,
    resolved_mounts: HashMap<u64, StorageInfo>,
    block_devices: HashMap<(u32, u32), Devices>,
    btrfs_devices: HashMap<[u8; 16], Devices>,
}

#[derive(Debug)]
struct Mount {
    device: (u32, u32),
    path: PathBuf,
    fs_type: String,
    source: OsString,
    super_options: Vec<u8>,
}

impl Probe {
    pub(super) fn probe(&mut self, path: &Path) -> StorageInfo {
        let Ok(location) = nearest(path, location) else {
            return StorageInfo::default();
        };
        let mounts = self.mounts.get_or_insert_with(mount_table);
        if location.id.is_some_and(|id| !mounts.contains_key(&id)) {
            // A mount may have appeared since the first path was probed.
            *mounts = mount_table();
            self.resolved_mounts.clear();
        }
        let mount = match location.id {
            Some(id) => mounts.get_key_value(&id),
            None => location.legacy_path.as_ref().and_then(|path| {
                // Older kernels lack STATX_MNT_ID. Cross-check the canonical
                // path and st_dev instead of guessing across overlay mounts.
                mounts
                    .iter()
                    .filter(|(_, m)| m.device == location.device && path.starts_with(&m.path))
                    .max_by_key(|(_, m)| m.path.as_os_str().len())
            }),
        };
        let Some((&id, mount)) = mount else {
            return StorageInfo::default();
        };
        self.resolved_mounts
            .entry(id)
            .or_insert_with(|| classify(mount, &mut self.block_devices, &mut self.btrfs_devices))
            .clone()
    }
}

struct Location {
    id: Option<u64>,
    device: (u32, u32),
    legacy_path: Option<PathBuf>,
}

fn location(path: &Path) -> io::Result<Location> {
    let name = CString::new(path.as_os_str().as_bytes())?;
    let mut stat = std::mem::MaybeUninit::zeroed();
    // AT_STATX_DONT_SYNC avoids forcing a network metadata refresh merely to
    // classify a path; normal filesystem access still happens at execution.
    let result = unsafe {
        libc::statx(
            libc::AT_FDCWD,
            name.as_ptr(),
            libc::AT_STATX_DONT_SYNC,
            libc::STATX_MNT_ID | libc::STATX_TYPE,
            stat.as_mut_ptr(),
        )
    };
    if result == 0 {
        let stat = unsafe { stat.assume_init() };
        if stat.stx_mask & libc::STATX_MNT_ID != 0 {
            return Ok(Location {
                id: Some(stat.stx_mnt_id),
                device: (stat.stx_dev_major, stat.stx_dev_minor),
                legacy_path: None,
            });
        }
    } else {
        let error = io::Error::last_os_error();
        if !matches!(
            error.raw_os_error(),
            Some(libc::ENOSYS | libc::EINVAL | libc::EPERM)
        ) {
            return Err(error);
        }
    }
    let canonical = path.canonicalize()?;
    let dev = fs::metadata(&canonical)?.dev();
    Ok(Location {
        id: None,
        device: (libc::major(dev), libc::minor(dev)),
        legacy_path: Some(canonical),
    })
}

fn mount_table() -> HashMap<u64, Mount> {
    fs::read("/proc/self/mountinfo")
        .unwrap_or_default()
        .split(|byte| *byte == b'\n')
        .filter_map(parse_mount)
        .collect()
}

fn parse_mount(line: &[u8]) -> Option<(u64, Mount)> {
    // mountinfo escapes space, tab, newline and backslash as octal.
    let mut tokens = line.split(|b| *b == b' ');
    let id = std::str::from_utf8(tokens.next()?).ok()?.parse().ok()?;
    tokens.next()?; // parent ID
    let device = parse_device(std::str::from_utf8(tokens.next()?).ok()?)?;
    tokens.next()?; // filesystem-relative root
    let path = PathBuf::from(unescape(tokens.next()?));
    tokens.find(|token| *token == b"-")?;
    let fs_type = std::str::from_utf8(tokens.next()?).ok()?.into();
    let source = unescape(tokens.next()?);
    let super_options = tokens.next()?.to_vec();
    Some((
        id,
        Mount {
            device,
            path,
            fs_type,
            source,
            super_options,
        },
    ))
}

fn unescape(mut token: &[u8]) -> OsString {
    let mut value = Vec::with_capacity(token.len());
    while let Some((&byte, rest)) = token.split_first() {
        token = rest;
        if byte == b'\\'
            && rest.len() >= 3
            && rest[0] <= b'3'
            && rest[..3].iter().all(|b| matches!(b, b'0'..=b'7'))
        {
            value.push((rest[0] - b'0') * 64 + (rest[1] - b'0') * 8 + (rest[2] - b'0'));
            token = &rest[3..];
        } else {
            value.push(byte);
        }
    }
    OsString::from_vec(value)
}

fn parse_device(text: &str) -> Option<(u32, u32)> {
    let (major, minor) = text.trim().split_once(':')?;
    Some((major.parse().ok()?, minor.parse().ok()?))
}

fn classify(
    mount: &Mount,
    blocks: &mut HashMap<(u32, u32), Devices>,
    btrfs: &mut HashMap<[u8; 16], Devices>,
) -> StorageInfo {
    use StorageLocality::{Local, Network, Unknown};
    let mut devices = Devices::default();
    let mut server = None;
    let mut fs_identity = Some(format!("linux-fs:{}:{}", mount.device.0, mount.device.1));
    let locality = match mount.fs_type.as_str() {
        "nfs" | "nfs4" | "cifs" | "smb3" | "smbfs" | "ceph" | "glusterfs" | "lustre" | "afs"
        | "fuse.sshfs" | "fuse.glusterfs" | "fuse.rclone" | "fuse.s3fs" => {
            // NFS/CIFS may record the resolved address in mountinfo; use it
            // to coalesce aliases without making a DNS or network request.
            server = mount
                .super_options
                .split(|b| *b == b',')
                .filter_map(|option| {
                    option
                        .strip_prefix(b"addr=")
                        .or_else(|| option.strip_prefix(b"ip="))
                })
                .filter_map(|addr| std::str::from_utf8(addr).ok())
                .find_map(|addr| {
                    addr.parse::<std::net::IpAddr>()
                        .ok()
                        .map(|ip| ip.to_string())
                })
                .or_else(|| {
                    mount
                        .source
                        .to_str()
                        .and_then(|source| network_server(&mount.fs_type, source))
                });
            Network
        }
        "tmpfs" | "ramfs" => Local,
        "btrfs" => {
            if let Ok(info) = btrfs_info(&mount.path) {
                let uuid = format_uuid(info.fsid);
                fs_identity = Some(format!("btrfs:{uuid}"));
                devices = btrfs
                    .entry(info.fsid)
                    .or_insert_with(|| {
                        sysfs_btrfs_devices(Path::new("/sys"), &uuid, info.num_devices, blocks)
                    })
                    .clone();
            }
            Local
        }
        "ext2" | "ext3" | "ext4" | "xfs" | "exfat" | "vfat" | "msdos" | "ntfs" | "ntfs3"
        | "hfs" | "hfsplus" | "iso9660" | "udf" | "bfs" | "jfs" | "nilfs2" | "reiserfs" => {
            let sys = Path::new("/sys");
            devices = block_devices(sys, mount.device, blocks, &mut HashSet::new());
            // XFS can use extra log/realtime block devices. Where the kernel
            // exposes their paths, include them instead of assuming one disk.
            for option in mount.super_options.split(|b| *b == b',') {
                if let Some(path) = option
                    .strip_prefix(b"logdev=")
                    .or_else(|| option.strip_prefix(b"rtdev="))
                {
                    let extra = fs::metadata(OsStr::from_bytes(path))
                        .ok()
                        .filter(|m| std::os::unix::fs::FileTypeExt::is_block_device(&m.file_type()))
                        .map(|m| m.rdev())
                        .map(|dev| {
                            block_devices(
                                sys,
                                (libc::major(dev), libc::minor(dev)),
                                blocks,
                                &mut HashSet::new(),
                            )
                        })
                        .unwrap_or_default();
                    devices.merge(extra);
                }
            }
            Local
        }
        // These have local filesystem semantics but potentially a spanning
        // or virtual backing topology, so don't infer independent devices.
        "zfs" | "bcachefs" | "f2fs" | "overlay" => Local,
        _ => Unknown,
    };
    describe(
        mount.fs_type.clone(),
        mount.path.clone(),
        locality,
        devices,
        fs_identity,
        server,
    )
}

fn block_devices(
    sys: &Path,
    disk: (u32, u32),
    cache: &mut HashMap<(u32, u32), Devices>,
    visiting: &mut HashSet<(u32, u32)>,
) -> Devices {
    if let Some(devices) = cache.get(&disk) {
        return devices.clone();
    }
    if !visiting.insert(disk) {
        return Devices::default();
    }
    let devices = sys
        .join(format!("dev/block/{}:{}", disk.0, disk.1))
        .canonicalize()
        .ok()
        .map(|node| resolve_node(sys, &node, disk, cache, visiting))
        .unwrap_or_default();
    visiting.remove(&disk);
    cache.insert(disk, devices.clone());
    devices
}

fn resolve_node(
    sys: &Path,
    node: &Path,
    disk: (u32, u32),
    cache: &mut HashMap<(u32, u32), Devices>,
    visiting: &mut HashSet<(u32, u32)>,
) -> Devices {
    if node.join("partition").exists() {
        return node
            .parent()
            .and_then(read_disk)
            .map(|parent| block_devices(sys, parent, cache, visiting))
            .unwrap_or_default();
    }

    let Ok(entries) = fs::read_dir(node.join("slaves")) else {
        return Devices::default();
    };
    let mut devices = Devices {
        complete: true,
        ..Devices::default()
    };
    let mut has_slaves = false;
    for entry in entries {
        has_slaves = true;
        let child = entry
            .ok()
            .and_then(|e| read_disk(&e.path()))
            .map(|child| block_devices(sys, child, cache, visiting))
            .unwrap_or_default();
        devices.merge(child);
    }
    if has_slaves {
        if let Ok(degraded) = fs::read_to_string(node.join("md/degraded")) {
            devices.complete &= degraded.trim() == "0";
        }
        return devices;
    }
    // Loop, NBD, zram, and unexpanded mapper/RAID devices are not independent
    // physical disks just because Linux assigned different major/minor pairs.
    if node.starts_with(sys.join("devices/virtual")) {
        return Devices::default();
    }
    let medium = fs::read_to_string(node.join("queue/rotational"))
        .ok()
        .and_then(|v| match v.trim() {
            "0" => Some(Medium::SolidState),
            "1" => Some(Medium::Rotational),
            _ => None,
        });
    Devices::device(format!("linux-block:{}:{}", disk.0, disk.1), medium)
}

fn read_disk(node: &Path) -> Option<(u32, u32)> {
    parse_device(&fs::read_to_string(node.join("dev")).ok()?)
}

fn sysfs_btrfs_devices(
    sys: &Path,
    uuid: &str,
    count: u64,
    blocks: &mut HashMap<(u32, u32), Devices>,
) -> Devices {
    let Ok(entries) = fs::read_dir(sys.join("fs/btrfs").join(uuid).join("devices")) else {
        return Devices::default();
    };
    let mut devices = Devices {
        complete: true,
        ..Devices::default()
    };
    let mut seen = 0;
    let mut visiting = HashSet::new();
    for entry in entries {
        seen += 1;
        let child = entry
            .ok()
            .and_then(|e| read_disk(&e.path()))
            .map(|dev| block_devices(sys, dev, blocks, &mut visiting))
            .unwrap_or_default();
        devices.merge(child);
    }
    // The ioctl includes devices not currently exposed in sysfs, e.g. in
    // a degraded filesystem. Observed overlaps still count; disjointness
    // is not proved in that case.
    devices.complete &= seen != 0 && seen == count;
    devices
}

#[repr(C)]
struct BtrfsFsInfo {
    max_id: u64,
    num_devices: u64,
    fsid: [u8; 16],
    rest: [u8; 992],
}

fn btrfs_info(mount: &Path) -> io::Result<BtrfsFsInfo> {
    let fd = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY)
        .open(mount)?;
    let mut info = std::mem::MaybeUninit::<BtrfsFsInfo>::zeroed();
    // linux/btrfs.h: BTRFS_IOC_FS_INFO = _IOR(0x94, 31, ...).
    let result = unsafe {
        libc::ioctl(
            fd.as_raw_fd(),
            libc::_IOR::<BtrfsFsInfo>(0x94, 31),
            info.as_mut_ptr(),
        )
    };
    if result == 0 {
        Ok(unsafe { info.assume_init() })
    } else {
        Err(io::Error::last_os_error())
    }
}

fn format_uuid(uuid: [u8; 16]) -> String {
    use std::fmt::Write;
    let mut text = String::with_capacity(36);
    for (idx, byte) in uuid.iter().enumerate() {
        if matches!(idx, 4 | 6 | 8 | 10) {
            text.push('-');
        }
        let _ = write!(text, "{byte:02x}");
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::StorageKind;
    use std::os::unix::fs::symlink;

    #[test]
    fn mountinfo_preserves_unix_path_bytes_and_optional_fields() {
        let record =
            br"41 8 0:31 /@foo /mnt/a\040b\134c rw shared:4 - btrfs /dev/nvme0n1p2 rw,subvol=/@foo";
        let (id, mount) = parse_mount(record).unwrap();
        assert_eq!(id, 41);
        assert_eq!(mount.device, (0, 31));
        assert_eq!(mount.path, Path::new("/mnt/a b\\c"));
        assert_eq!(mount.fs_type, "btrfs");
        assert_eq!(mount.source, "/dev/nvme0n1p2");
        assert_eq!(unescape(br"test\377").as_bytes(), b"test\xff");
    }

    #[test]
    fn btrfs_expands_stacked_devices_without_counting_partitions_as_disks() {
        let temp = tempfile::tempdir().unwrap();
        let sys = temp.path();
        let disk_a = sys.join("devices/pci/block/sda");
        let disk_b = sys.join("devices/pci/block/sdb");
        let part_a = disk_a.join("sda1");
        let part_b = disk_b.join("sdb1");
        let dm = sys.join("devices/virtual/block/dm-1");
        for (node, dev) in [
            (&disk_a, "8:0"),
            (&part_a, "8:1"),
            (&disk_b, "8:16"),
            (&part_b, "8:17"),
            (&dm, "252:1"),
        ] {
            fs::create_dir_all(node.join("slaves")).unwrap();
            fs::write(node.join("dev"), dev).unwrap();
            fs::create_dir_all(sys.join("dev/block")).unwrap();
            symlink(node, sys.join("dev/block").join(dev)).unwrap();
        }
        for (node, rotating) in [(&disk_a, "0\n"), (&disk_b, "1\n")] {
            fs::create_dir_all(node.join("queue")).unwrap();
            fs::write(node.join("queue/rotational"), rotating).unwrap();
        }
        for node in [&part_a, &part_b] {
            fs::write(node.join("partition"), "1\n").unwrap();
        }
        symlink(&part_a, dm.join("slaves/sda1")).unwrap();
        let devices_dir = sys.join("fs/btrfs/test-uuid/devices");
        fs::create_dir_all(&devices_dir).unwrap();
        symlink(&dm, devices_dir.join("dm-1")).unwrap();
        symlink(&part_b, devices_dir.join("sdb1")).unwrap();

        let mut cache = HashMap::new();
        let devices = sysfs_btrfs_devices(sys, "test-uuid", 2, &mut cache);
        assert!(devices.complete);
        assert_eq!(devices.kind(), StorageKind::Mixed);
        assert_eq!(devices.parts.len(), 2);
        assert_eq!(
            block_devices(sys, (8, 1), &mut cache, &mut HashSet::new()).parts[0],
            block_devices(sys, (8, 0), &mut cache, &mut HashSet::new()).parts[0],
        );
        let degraded = sysfs_btrfs_devices(sys, "test-uuid", 3, &mut cache);
        assert!(!degraded.complete);
        assert_eq!(degraded.parts.len(), 2);
    }
}
