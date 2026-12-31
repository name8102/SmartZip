//! Line-framed session protocol. Never log requests: open can carry a password.
use crate::Protocol;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub const MAX_REPORT: usize = 64 * 1024 * 1024;
pub const MAX_MEMBERS: usize = 100_000;

/// Hosts can serialize their original paths and member lists directly.
/// The receiver narrows wire indices to native u32 during deserialization.
pub type Outgoing<'a> = Request<&'a str, &'a str, u64, &'a [u64]>;

#[derive(Deserialize, Serialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request<Text = String, Path = PathBuf, Index = u32, Members = Vec<u32>> {
    Open {
        protocol: Protocol,
        payload: Option<Text>,
        inputs: Vec<Path>,
        password: Option<Text>,
        encoding: Option<Text>,
        temporary: Option<bool>,
        max_bytes: Option<u64>,
    },
    Read {
        index: Index,
        offset: u64,
        length: usize,
    },
    Prefix {
        index: Index,
        length: usize,
    },
    ExtractPartialControlled(Extraction<Members, Path>),
    ExtractControlled(Extraction<Members, Path>),
    ExtractPartial(Extraction<Members, Path>),
    Extract(Extraction<Members, Path>),
    Test {
        members: Option<Members>,
    },
    Metrics,
    Release,
    Close,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Extraction<Members, Path> {
    pub members: Members,
    pub output: Path,
}

impl<Text, Path, Index, Members> Request<Text, Path, Index, Members> {
    pub fn extract(members: Members, output: Path, partial: bool, controlled: bool) -> Self {
        let data = Extraction { members, output };
        match (partial, controlled) {
            (false, false) => Self::Extract(data),
            (true, false) => Self::ExtractPartial(data),
            (false, true) => Self::ExtractControlled(data),
            (true, true) => Self::ExtractPartialControlled(data),
        }
    }

    pub fn controlled(&self) -> bool {
        matches!(
            self,
            Self::ExtractControlled(_) | Self::ExtractPartialControlled(_)
        )
    }

    pub fn partial(&self) -> bool {
        matches!(
            self,
            Self::ExtractPartial(_) | Self::ExtractPartialControlled(_)
        )
    }
}

/// Serialize borrowed catalog strings one member at a time; clients own decoded rows.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Entry<Text = String> {
    pub index: u64,
    pub path: Text,
    pub size: Option<u64>,
    pub directory: bool,
    pub kind: Text,
    pub compressed_size: Option<u64>,
    pub encrypted: Option<bool>,
    pub crc: Option<u32>,
    pub modified: Option<u64>,
}

#[test]
fn extraction_frames_keep_the_existing_tags_and_native_bounds() {
    for (partial, controlled, op) in [
        (false, false, "extract"),
        (true, false, "extract_partial"),
        (false, true, "extract_controlled"),
        (true, true, "extract_partial_controlled"),
    ] {
        let frame = Outgoing::extract(&[0, 7], "/out", partial, controlled);
        let mut wire = serde_json::to_value(frame).unwrap();
        assert_eq!(
            wire,
            serde_json::json!({"op": op, "members": [0, 7], "output": "/out"})
        );
        let request: Request = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(
            (request.partial(), request.controlled()),
            (partial, controlled)
        );
        wire["unexpected"] = true.into();
        assert!(serde_json::from_value::<Request>(wire).is_err());
    }
    let wide = Outgoing::extract(&[1 << 32], "/out", false, false);
    assert!(serde_json::from_slice::<Request>(&serde_json::to_vec(&wide).unwrap()).is_err());
}
