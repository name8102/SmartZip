//! Archive backend abstractions and concrete archive implementations.

pub mod backend;
pub mod diagnostic;
pub mod integrity;
mod locator;
pub mod member;
pub mod paths;
mod process;
pub mod router;
pub mod safety;
pub mod session;
pub mod sevenzip;
pub mod source;
mod test_output;
pub mod types;
mod unrar;
pub mod volume_probe;
pub mod volumes;
#[doc(hidden)]
pub mod worker;
pub mod write;
pub mod zip_names;

pub use backend::{ArchiveAdapter, ArchiveExecutor};
pub use member::{MemberReadRequest, MemberReadResult, ReadExtent};
pub use router::BackendRouter;
pub use sevenzip::{SevenZipBackend, SevenZipLocator};
pub use smartzip_sevenzip::PhysicalArchive;
pub use types::*;

#[cfg(all(test, target_os = "linux"))]
mod process_contract_tests;
