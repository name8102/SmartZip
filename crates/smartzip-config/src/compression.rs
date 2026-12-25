//! One format table for the CLI, presets and desktop controls. A writable
//! suffix is not a claim that the handler supports every compression setting.
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, Serialize)]
pub struct Capabilities {
    pub format: &'static str,
    pub single: bool,
    /// Maximum level, or None for an uncompressed container.
    pub levels: Option<u8>,
    pub methods: &'static [&'static str],
    pub threads: bool,
    pub dictionary: bool,
    pub solid: bool,
    pub encryption: bool,
    pub headers: bool,
    pub comment: bool,
}
const fn base() -> Capabilities {
    Capabilities {
        format: "",
        single: false,
        levels: None,
        methods: &[],
        threads: false,
        dictionary: false,
        solid: false,
        encryption: false,
        headers: false,
        comment: false,
    }
}
const fn stream(single: bool, methods: &'static [&'static str], dictionary: bool) -> Capabilities {
    Capabilities {
        single,
        levels: Some(9),
        methods,
        threads: true,
        dictionary,
        ..base()
    }
}
const fn zstd(single: bool) -> Capabilities {
    Capabilities {
        levels: Some(22),
        ..stream(single, &[], false)
    }
}
macro_rules! formats {
    ($($fmt:literal => $caps:expr),+ $(,)?)=>{
        pub const FORMATS:&[&str]=&[$($fmt),+];
        pub const CAPABILITIES:&[Capabilities]=&[$(Capabilities{format:$fmt,..$caps}),+];
    }
}
formats! {
    "7z"=>Capabilities{solid:true,headers:true,encryption:true,..stream(false,&["LZMA2","LZMA","PPMd","BZip2","Deflate","Deflate64","Copy"],true)},
    "zip"=>Capabilities{comment:true,encryption:true,..stream(false,&["Deflate","Deflate64","BZip2","LZMA","PPMd","Copy"],true)},
    "tar"=>base(),
    "wim"=>base(),
    "gz"=>stream(true,&["Deflate"],false),
    "bz2"=>stream(true,&["BZip2"],true),
    "xz"=>stream(true,&["LZMA2"],true),
    "zst"=>zstd(true),
    "tar.gz"=>stream(false,&["Deflate"],false),
    "tar.bz2"=>stream(false,&["BZip2"],true),
    "tar.xz"=>stream(false,&["LZMA2"],true),
    "tar.zst"=>zstd(false),
}
pub fn capabilities(format: &str) -> Option<&'static Capabilities> {
    CAPABILITIES
        .iter()
        .find(|v| format.eq_ignore_ascii_case(v.format))
}

// Presets cross machines. Never start by serializing a live request (even if
// secrets are stripped afterwards), and reject fields outside this allowlist.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CompressionPreset {
    pub format: String,
    pub level: Option<u8>,
    pub method: Option<String>,
    pub dictionary_bytes: Option<u64>,
    pub threads: Option<u32>,
    pub solid: Option<bool>,
    pub volume_bytes: Option<u64>,
    pub encrypt_headers: Option<bool>,
    pub properties: BTreeMap<String, String>,
    pub include: Vec<String>,
    pub exclude: Vec<String>,
    pub contents_only: bool,
    pub flatten: bool,
}

pub fn portable_method(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_-.:=+".contains(&c))
}
pub fn portable_property(key: &str, value: &str) -> bool {
    // Only codec properties. Do not forward arbitrary native properties
    // originating on another device.
    matches!(
        key.to_ascii_lowercase()
            .trim_start_matches(|c: char| c.is_ascii_digit()),
        "" | "d"
            | "m"
            | "mem"
            | "memuse"
            | "fb"
            | "mc"
            | "lc"
            | "lp"
            | "pb"
            | "mf"
            | "pass"
            | "o"
            | "a"
            | "f"
            | "hc"
            | "qs"
            | "crc"
            | "tc"
            | "ta"
            | "tm"
            | "tr"
            | "tp"
            | "cu"
            | "cl"
            | "cp"
            | "mtf"
            | "b"
            | "rs"
            | "reduction"
            | "yx"
    ) && portable_method(value)
}
pub fn portable_pattern(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 1024
        && !s.contains(['\\', ':', '\0'])
        && !s.starts_with('/')
        && !s.split('/').any(|v| v == "..")
}

impl CompressionPreset {
    pub fn validate(&self) -> std::io::Result<()> {
        if (!self.format.is_empty() && capabilities(&self.format).is_none())
            || self.method.as_ref().is_some_and(|m| !portable_method(m))
            || self
                .properties
                .iter()
                .any(|(k, v)| !portable_property(k, v))
            || self
                .include
                .iter()
                .chain(&self.exclude)
                .any(|v| !portable_pattern(v))
            || self.level.is_some_and(|l| l > 22)
            || self.threads == Some(0)
            || self.volume_bytes == Some(0)
        {
            return Err(crate::resolve::invalid("nonportable compression preset"));
        }
        Ok(())
    }
}
