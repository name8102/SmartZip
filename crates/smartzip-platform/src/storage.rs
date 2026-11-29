//! Best-effort storage identity for I/O scheduling, not a filesystem safety check.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
use linux as native;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
use macos as native;

macro_rules! classification {
    ($(#[$meta:meta])* $name:ident { $($variant:ident = $value:literal),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum $name { $($variant),+ }

        impl $name {
            pub const fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $value),+ }
            }
        }
    };
}

classification! {
    /// Media type or storage class. `Unknown` does not imply local or fast.
    StorageKind {
        SolidState = "solid_state",
        Rotational = "rotational",
        Mixed = "mixed",
        Network = "network",
        Memory = "memory",
        Unknown = "unknown",
    }
}

classification! {
    /// Whether the filesystem was identified as local or network-backed.
    StorageLocality {
        Local = "local",
        Network = "network",
        Unknown = "unknown",
    }
}

classification! {
    /// Evidence of a shared or disjoint I/O domain.
    StorageRelation {
        SameFilesystem = "same_filesystem",
        SharedDevice = "shared_device",
        SameServer = "same_server",
        Independent = "independent",
        Unknown = "unknown",
    }
}

impl StorageRelation {
    pub const fn is_shared(self) -> bool {
        matches!(
            self,
            Self::SameFilesystem | Self::SharedDevice | Self::SameServer
        )
    }
}

/// Opaque resource key for counting concurrent I/O claims. Compare keys from
/// the same host and probe lifetime; do not persist them.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct StorageResource(Resource);

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Resource {
    Device(String),
    Server(String),
    Mount(PathBuf),
    Filesystem(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Description {
    fs_type: Option<String>,
    mount_point: Option<PathBuf>,
    locality: StorageLocality,
    kind: StorageKind,
    resources: Vec<StorageResource>,
    complete_devices: bool,
    fs_identity: Option<String>,
    network_server: Option<String>,
}

/// Storage observed for an existing path or the nearest existing ancestor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageInfo(Arc<Description>);

impl Default for StorageInfo {
    fn default() -> Self {
        Self(Arc::new(Description {
            fs_type: None,
            mount_point: None,
            locality: StorageLocality::Unknown,
            kind: StorageKind::Unknown,
            resources: Vec::new(),
            complete_devices: false,
            fs_identity: None,
            network_server: None,
        }))
    }
}

impl StorageInfo {
    pub fn fs_type(&self) -> Option<&str> {
        self.0.fs_type.as_deref()
    }

    pub fn mount_point(&self) -> Option<&Path> {
        self.0.mount_point.as_deref()
    }

    pub fn kind(&self) -> StorageKind {
        self.0.kind
    }

    pub fn locality(&self) -> StorageLocality {
        self.0.locality
    }

    /// Normalized server from the mount source where available; no DNS or
    /// server probing. Different names may refer to the same server.
    pub fn network_server(&self) -> Option<&str> {
        self.0.network_server.as_deref()
    }

    /// Identified devices, a network server, or a filesystem/mount fallback.
    /// An empty list means no resource identity could be established.
    pub fn resources(&self) -> &[StorageResource] {
        &self.0.resources
    }

    /// Identified backing device keys for diagnostics; an incomplete probe may
    /// return only the devices it confirmed.
    pub fn device_ids(&self) -> impl Iterator<Item = &str> {
        self.resources()
            .iter()
            .filter_map(|resource| match &resource.0 {
                Resource::Device(id) => Some(id.as_str()),
                _ => None,
            })
    }

    pub fn relation(&self, other: &Self) -> StorageRelation {
        if self.mount_point().is_some() && self.mount_point() == other.mount_point()
            || self.0.fs_identity.is_some() && self.0.fs_identity == other.0.fs_identity
        {
            StorageRelation::SameFilesystem
        } else if self.network_server().is_some() && self.network_server() == other.network_server()
        {
            StorageRelation::SameServer
        } else if self
            .resources()
            .iter()
            .any(|r| other.resources().contains(r))
        {
            StorageRelation::SharedDevice
        } else if self.0.complete_devices && other.0.complete_devices {
            StorageRelation::Independent
        } else {
            StorageRelation::Unknown
        }
    }

    #[doc(hidden)]
    pub fn synthetic(kind: StorageKind, mount: Option<&str>, resources: &[&str]) -> Self {
        let locality = match kind {
            StorageKind::Network => StorageLocality::Network,
            StorageKind::Unknown => StorageLocality::Unknown,
            _ => StorageLocality::Local,
        };
        let mount_point = mount.map(PathBuf::from);
        let complete_devices = matches!(
            kind,
            StorageKind::SolidState | StorageKind::Rotational | StorageKind::Mixed
        ) && !resources.is_empty();
        let mut keys: Vec<_> = resources
            .iter()
            .map(|id| {
                if kind == StorageKind::Network {
                    StorageResource(Resource::Server((*id).into()))
                } else {
                    StorageResource(Resource::Device((*id).into()))
                }
            })
            .collect();
        if keys.is_empty() {
            keys.extend(
                mount_point
                    .clone()
                    .map(Resource::Mount)
                    .map(StorageResource),
            );
        }
        Self(Arc::new(Description {
            fs_type: None,
            mount_point,
            locality,
            kind,
            resources: keys,
            complete_devices,
            fs_identity: None,
            network_server: (kind == StorageKind::Network)
                .then(|| resources.first().map(|id| (*id).into()))
                .flatten(),
        }))
    }
}

/// A short-lived probe. Mount and device discovery are cached for the current
/// scheduling batch; construct a new probe after changes to mounted storage.
#[derive(Default)]
pub struct StorageProbe {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    native: native::Probe,
}

impl StorageProbe {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn probe(&mut self, path: &Path) -> StorageInfo {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            self.native.probe(path)
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = path;
            StorageInfo::default()
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[derive(Debug, Default, Clone)]
struct Devices {
    parts: Vec<(StorageResource, Option<Medium>)>,
    complete: bool,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Medium {
    SolidState,
    Rotational,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl Devices {
    fn device(id: String, medium: Option<Medium>) -> Self {
        Self {
            parts: vec![(StorageResource(Resource::Device(id)), medium)],
            complete: true,
        }
    }

    fn merge(&mut self, other: Self) {
        self.complete &= other.complete;
        for (id, medium) in other.parts {
            if !self.parts.iter().any(|(key, _)| *key == id) {
                self.parts.push((id, medium));
            }
        }
    }

    fn kind(&self) -> StorageKind {
        let solid = self
            .parts
            .iter()
            .any(|(_, m)| *m == Some(Medium::SolidState));
        let rotating = self
            .parts
            .iter()
            .any(|(_, m)| *m == Some(Medium::Rotational));
        if solid && rotating {
            StorageKind::Mixed
        } else if !self.complete || self.parts.iter().any(|(_, m)| m.is_none()) {
            StorageKind::Unknown
        } else if solid {
            StorageKind::SolidState
        } else if rotating {
            StorageKind::Rotational
        } else {
            StorageKind::Unknown
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn describe(
    fs_type: String,
    mount_point: PathBuf,
    locality: StorageLocality,
    devices: Devices,
    fs_identity: Option<String>,
    network_server: Option<String>,
) -> StorageInfo {
    let kind = if locality == StorageLocality::Network {
        StorageKind::Network
    } else if matches!(fs_type.as_str(), "tmpfs" | "ramfs") {
        StorageKind::Memory
    } else {
        devices.kind()
    };
    let mut resources: Vec<_> = devices.parts.into_iter().map(|(key, _)| key).collect();
    if let Some(server) = &network_server {
        resources.push(StorageResource(Resource::Server(server.clone())));
    } else if !devices.complete {
        resources.push(StorageResource(fs_identity.clone().map_or_else(
            || Resource::Mount(mount_point.clone()),
            Resource::Filesystem,
        )));
    }
    StorageInfo(Arc::new(Description {
        fs_type: Some(fs_type),
        mount_point: Some(mount_point),
        locality,
        kind,
        complete_devices: devices.complete && !resources.is_empty(),
        resources,
        fs_identity,
        network_server,
    }))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn nearest<T>(
    path: &Path,
    mut lookup: impl FnMut(&Path) -> std::io::Result<T>,
) -> std::io::Result<T> {
    let path = std::path::absolute(path)?;
    for candidate in path.ancestors() {
        match lookup(candidate) {
            Ok(value) => return Ok(value),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Err(std::io::ErrorKind::NotFound.into())
}

#[cfg(any(test, target_os = "linux", target_os = "macos"))]
fn network_server(fs_type: &str, source: &str) -> Option<String> {
    let is_url = source.contains("://");
    let source = if let Some((_, authority)) = source.split_once("://") {
        authority
    } else {
        source
    };
    let unc = source.starts_with("//");
    let source = source.trim_start_matches("//");
    let host = if is_url || unc || matches!(fs_type, "smbfs" | "cifs" | "smb3" | "afpfs") {
        let authority = source.split('/').next()?;
        authority.rsplit('@').next()?
    } else {
        // NFS and SSHFS use [user@]host:/export or [IPv6]:/export.
        let (authority, _) = source.split_once(":/")?;
        authority.rsplit('@').next()?
    };
    let host = if let Some(host) = host.strip_prefix('[') {
        let (host, _) = host.split_once(']')?;
        host
    } else if is_url || unc {
        host.split(':').next()?
    } else {
        host
    };
    let host = host.trim_end_matches('.');
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        return Some(ip.to_string());
    }
    if host.is_empty()
        || !host
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
    {
        return None;
    }
    Some(host.to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relationships_require_complete_topology_for_independence() {
        let a = StorageInfo::synthetic(StorageKind::SolidState, Some("/a"), &["1", "2"]);
        let b = StorageInfo::synthetic(StorageKind::Rotational, Some("/b"), &["2"]);
        let c = StorageInfo::synthetic(StorageKind::Rotational, Some("/c"), &["3"]);
        let unknown_b = StorageInfo::synthetic(StorageKind::Unknown, Some("/b"), &[]);
        assert_eq!(a.relation(&b), StorageRelation::SharedDevice);
        assert_eq!(a.relation(&c), StorageRelation::Independent);
        assert_eq!(a.relation(&unknown_b), StorageRelation::Unknown);
        assert_eq!(unknown_b.relation(&b), StorageRelation::SameFilesystem);
        assert_eq!(
            a.relation(&StorageInfo::default()),
            StorageRelation::Unknown
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn probes_missing_target_under_existing_ancestor() {
        let root = tempfile::tempdir().unwrap();
        let mut probe = StorageProbe::new();
        let existing = probe.probe(root.path());
        let target = probe.probe(&root.path().join("new/output"));
        assert!(existing.fs_type().is_some());
        assert_eq!(existing, target);
        assert_eq!(existing.relation(&target), StorageRelation::SameFilesystem);
    }

    #[test]
    fn network_server_groups_exports_without_exposing_credentials() {
        assert_eq!(
            network_server("nfs", "NAS.local.:/a").as_deref(),
            Some("nas.local")
        );
        assert_eq!(
            network_server("nfs4", "[2001:0db8::1]:/b").as_deref(),
            Some("2001:db8::1")
        );
        assert_eq!(
            network_server("smbfs", "//user:secret@NAS.local:445/files").as_deref(),
            Some("nas.local")
        );
        assert_eq!(
            network_server("fuse.sshfs", "user@nas.local:/files").as_deref(),
            Some("nas.local")
        );
        assert_eq!(network_server("nfs", "unknown"), None);
    }
}
