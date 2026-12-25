//! Shared file interaction for SmartZip Desktop and FileFlux Browser.
//! The host owns I/O, authorization, windows, tasks, and global shortcuts.
mod catalog;
mod navigation;
#[cfg(feature = "ui")]
mod preview;
#[cfg(feature = "ui")]
mod rows;

pub use catalog::*;
pub use navigation::*;
#[cfg(feature = "ui")]
pub use preview::*;
#[cfg(feature = "ui")]
pub use rows::*;

#[cfg(all(feature = "clipboard", unix))]
pub mod file_clipboard;
