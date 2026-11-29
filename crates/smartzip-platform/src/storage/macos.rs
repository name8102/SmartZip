use super::{describe, nearest, network_server, Devices, Medium, StorageInfo, StorageLocality};
use core_foundation::{
    base::{CFAllocatorRef, CFType, CFTypeRef, TCFType},
    boolean::CFBoolean,
    dictionary::{CFDictionary, CFDictionaryRef},
    string::{CFString, CFStringRef},
};
use serde::Deserialize;
use std::{
    collections::HashMap,
    ffi::{CStr, CString},
    io,
    os::unix::ffi::{OsStrExt, OsStringExt},
    path::{Path, PathBuf},
    process::Command,
};

#[derive(Default)]
pub(super) struct Probe {
    mounted: HashMap<PathBuf, StorageInfo>,
    apfs: Option<HashMap<String, Vec<String>>>,
    disks: HashMap<String, Devices>,
}

impl Probe {
    pub(super) fn probe(&mut self, path: &Path) -> StorageInfo {
        let Ok(stat) = nearest(path, statfs) else {
            return StorageInfo::default();
        };
        let mount_point = PathBuf::from(std::ffi::OsString::from_vec(
            c_str(&stat.f_mntonname).to_bytes().to_vec(),
        ));
        if mount_point.as_os_str().is_empty() {
            return StorageInfo::default();
        }
        if let Some(info) = self.mounted.get(&mount_point) {
            return info.clone();
        }
        let fs_type = c_str(&stat.f_fstypename).to_string_lossy();
        let source = c_str(&stat.f_mntfromname);
        let source = source.to_str().unwrap_or_default();
        // Automounter and pseudo mounts lack MNT_LOCAL without themselves
        // being network filesystems.
        let locality = if stat.f_flags & libc::MNT_LOCAL as u32 != 0 {
            StorageLocality::Local
        } else if matches!(fs_type.as_ref(), "autofs" | "devfs") {
            StorageLocality::Unknown
        } else {
            StorageLocality::Network
        };
        let mut server = None;
        let mut devices = Devices::default();
        match locality {
            StorageLocality::Network => server = network_server(&fs_type, source),
            StorageLocality::Local => {
                if let Some(disk) = source.strip_prefix("/dev/disk") {
                    let disk = format!("disk{disk}");
                    devices = self.resolve_devices(&fs_type, &disk);
                }
            }
            StorageLocality::Unknown => {}
        }

        let info = describe(
            fs_type.into_owned(),
            mount_point.clone(),
            locality,
            devices,
            None,
            server,
        );
        self.mounted.insert(mount_point, info.clone());
        info
    }

    fn resolve_devices(&mut self, fs_type: &str, disk: &str) -> Devices {
        let apfs = fs_type == "apfs";
        match registry_device(disk, apfs) {
            RegistryDevice::Physical(devices) => return devices,
            RegistryDevice::Unknown if !apfs => return Devices::default(),
            RegistryDevice::Unknown => {}
        }

        // Composited APFS may have several stores. The registry parent alone
        // would show only one, so use the full container topology in that case.
        let stores = self
            .apfs
            .get_or_insert_with(|| disk_list().map(apfs_volumes).unwrap_or_default())
            .get(disk)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let mut devices = Devices {
            complete: !stores.is_empty(),
            ..Devices::default()
        };
        for store in stores {
            devices.merge(
                self.disks
                    .entry(store.clone())
                    .or_insert_with(|| match registry_device(store, false) {
                        RegistryDevice::Physical(devices) => devices,
                        RegistryDevice::Unknown => Devices::default(),
                    })
                    .clone(),
            );
        }
        devices
    }
}

fn statfs(path: &Path) -> io::Result<libc::statfs> {
    let name = CString::new(path.as_os_str().as_bytes())?;
    let mut stat = std::mem::MaybeUninit::zeroed();
    if unsafe { libc::statfs(name.as_ptr(), stat.as_mut_ptr()) } == 0 {
        Ok(unsafe { stat.assume_init() })
    } else {
        Err(io::Error::last_os_error())
    }
}

fn c_str(value: &[libc::c_char]) -> &CStr {
    // c_char has one byte per element regardless of signedness. Bound the
    // C-string search by the kernel's fixed-size field.
    let bytes = unsafe { std::slice::from_raw_parts(value.as_ptr().cast(), value.len()) };
    CStr::from_bytes_until_nul(bytes).unwrap_or(c"")
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct DiskList {
    all_disks_and_partitions: Vec<Disk>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Disk {
    #[serde(default, rename = "APFSPhysicalStores")]
    apfs_physical_stores: Vec<Entry>,
    #[serde(default, rename = "APFSVolumes")]
    apfs_volumes: Vec<Entry>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Entry {
    device_identifier: String,
    #[serde(default)]
    mounted_snapshots: Vec<Snapshot>,
}

#[derive(Deserialize)]
struct Snapshot {
    #[serde(rename = "SnapshotBSD")]
    bsd: String,
}

fn disk_list() -> Option<DiskList> {
    let result = Command::new("/usr/sbin/diskutil")
        .args(["list", "-plist"])
        .output()
        .ok()?;
    if !result.status.success() {
        return None;
    }
    plist::from_bytes(&result.stdout).ok()
}

fn apfs_volumes(list: DiskList) -> HashMap<String, Vec<String>> {
    let mut volumes = HashMap::new();
    for disk in list.all_disks_and_partitions {
        let stores: Vec<_> = disk
            .apfs_physical_stores
            .into_iter()
            .map(|p| p.device_identifier)
            .collect();
        for volume in disk.apfs_volumes {
            volumes.insert(volume.device_identifier, stores.clone());
            for snapshot in volume.mounted_snapshots {
                volumes.insert(snapshot.bsd, stores.clone());
            }
        }
    }
    volumes
}

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IOBSDNameMatching(port: u32, options: u32, name: *const libc::c_char) -> CFDictionaryRef;
    fn IOServiceGetMatchingService(port: u32, matching: CFDictionaryRef) -> u32;
    fn IOObjectConformsTo(object: u32, class: *const libc::c_char) -> libc::c_int;
    fn IORegistryEntryGetParentEntry(
        entry: u32,
        plane: *const libc::c_char,
        parent: *mut u32,
    ) -> libc::c_int;
    fn IORegistryEntryCreateCFProperty(
        entry: u32,
        key: CFStringRef,
        allocator: CFAllocatorRef,
        options: u32,
    ) -> CFTypeRef;
    fn IORegistryEntrySearchCFProperty(
        entry: u32,
        plane: *const libc::c_char,
        key: CFStringRef,
        allocator: CFAllocatorRef,
        options: u32,
    ) -> CFTypeRef;
    fn IOObjectRelease(object: u32) -> libc::c_int;
}

struct RegistryEntry(u32);

impl RegistryEntry {
    fn for_disk(disk: &str) -> Option<Self> {
        let name = CString::new(disk).ok()?;
        let service = unsafe {
            let matching = IOBSDNameMatching(0, 0, name.as_ptr());
            if matching.is_null() {
                return None;
            }
            // IOServiceGetMatchingService consumes the matching dictionary.
            IOServiceGetMatchingService(0, matching)
        };
        (service != 0).then(|| Self(service))
    }

    fn parent(&self) -> Option<Self> {
        let mut parent = 0;
        let result =
            unsafe { IORegistryEntryGetParentEntry(self.0, c"IOService".as_ptr(), &mut parent) };
        (result == 0 && parent != 0).then(|| Self(parent))
    }

    fn is(&self, class: &CStr) -> bool {
        unsafe { IOObjectConformsTo(self.0, class.as_ptr()) != 0 }
    }

    fn property(&self, key: &str, ancestors: bool) -> Option<CFType> {
        let key = CFString::new(key);
        unsafe {
            let key = key.as_concrete_TypeRef();
            let value = if ancestors {
                // kIORegistryIterateRecursively | kIORegistryIterateParents
                IORegistryEntrySearchCFProperty(
                    self.0,
                    c"IOService".as_ptr(),
                    key,
                    std::ptr::null(),
                    1 | 2,
                )
            } else {
                IORegistryEntryCreateCFProperty(self.0, key, std::ptr::null(), 0)
            };
            if value.is_null() {
                None
            } else {
                Some(CFType::wrap_under_create_rule(value))
            }
        }
    }

    fn boolean(&self, key: &str) -> Option<bool> {
        let value = self.property(key, false)?.downcast_into::<CFBoolean>()?;
        Some(bool::from(value))
    }
}

impl Drop for RegistryEntry {
    fn drop(&mut self) {
        unsafe { IOObjectRelease(self.0) };
    }
}

enum RegistryDevice {
    Physical(Devices),
    Unknown,
}

fn registry_device(disk: &str, apfs: bool) -> RegistryDevice {
    let mut entry = RegistryEntry::for_disk(disk);
    let mut reached_store = !apfs;
    while let Some(current) = entry {
        if current.is(c"AppleAPFSContainerScheme") {
            // Do not infer a single store merely because a parent exists.
            if reached_store || current.boolean("APFSComposited") != Some(false) {
                return RegistryDevice::Unknown;
            }
            reached_store = true;
        } else if reached_store && current.is(c"IOMedia") && current.boolean("Whole") == Some(true)
        {
            if let Some(devices) = physical_device(&current) {
                return RegistryDevice::Physical(devices);
            }
            // The candidate is a whole *virtual* device. Don't walk beyond it
            // and attribute the VM/image to an unrelated physical drive.
            return RegistryDevice::Unknown;
        }
        entry = current.parent();
    }
    RegistryDevice::Unknown
}

fn physical_device(entry: &RegistryEntry) -> Option<Devices> {
    let disk = entry
        .property("BSD Name", false)?
        .downcast_into::<CFString>()?;
    let protocol = entry
        .property("Protocol Characteristics", true)?
        .downcast_into::<CFDictionary>()?;
    let interconnect = dictionary_string(&protocol, "Physical Interconnect")?;
    if matches!(
        interconnect.as_str(),
        "Virtual Interface" | "Disk Image" | "Unknown"
    ) {
        return None;
    }
    let medium = entry
        .property("Device Characteristics", true)
        .and_then(CFType::downcast_into::<CFDictionary>)
        .and_then(|values| dictionary_string(&values, "Medium Type"))
        .and_then(|medium| match medium.as_str() {
            "Solid State" => Some(Medium::SolidState),
            "Rotational" => Some(Medium::Rotational),
            _ => None,
        });
    Some(Devices::device(format!("macos-disk:{disk}"), medium))
}

fn dictionary_string(dictionary: &CFDictionary, key: &str) -> Option<String> {
    let key = CFString::new(key);
    let value = dictionary.find(key.as_CFTypeRef())?;
    let value = unsafe { CFType::wrap_under_get_rule(*value) }.downcast_into::<CFString>()?;
    Some(value.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_apfs_volumes_and_snapshots_to_all_container_stores() {
        let list = DiskList {
            all_disks_and_partitions: vec![Disk {
                apfs_physical_stores: vec![
                    Entry {
                        device_identifier: "disk0s2".into(),
                        mounted_snapshots: vec![],
                    },
                    Entry {
                        device_identifier: "disk1s2".into(),
                        mounted_snapshots: vec![],
                    },
                ],
                apfs_volumes: vec![Entry {
                    device_identifier: "disk2s1".into(),
                    mounted_snapshots: vec![Snapshot {
                        bsd: "disk2s1s1".into(),
                    }],
                }],
            }],
        };
        let volumes = apfs_volumes(list);
        assert_eq!(volumes["disk2s1"], ["disk0s2", "disk1s2"]);
        assert_eq!(volumes["disk2s1s1"], volumes["disk2s1"]);
    }
}
