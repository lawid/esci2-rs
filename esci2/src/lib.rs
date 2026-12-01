//! Epson network scanning: the **IS** transport (TCP 1865) and the
//! **ESC/I-2** command protocol that runs on top of it.
//!
//! Layering (see `PROTOCOL.md` at the repository root):
//!
//! * [`is`]     – 12-byte `"IS"` frames, connect/StartJob/EndJob, data stream, async events
//! * [`codec`]  – ESC/I-2 value encoding (`#KEY`, `d`, `i`, `x`, `h`, 4-char codes)
//! * [`esci2`]  – modes, request/reply sequence, commands and the image transfer loop
//! * [`pages`]  – page file naming and renumbering; [`pdf`] – a minimal PDF writer

#[macro_use]
pub mod trace;
pub mod codec;
pub mod config;
pub mod error;
pub mod esci2;
pub mod is;
/// A fake scanner for tests (feature `mock`).
#[cfg(any(test, feature = "mock"))]
pub mod mock;
pub mod pages;
pub mod pdf;
/// Epson's image plugins (blank pages, auto colour, crop, punch holes).
pub mod postprocess;

pub use codec::{Code, Entry, Token};
pub use config::DaemonConfig;
pub use error::{Error, Result};
pub use esci2::{BackgroundLevel, DoubleFeed, Page, Progress, Reply, ScanParams, Scanner, Source};
pub use is::{ConnectOptions, ConnectStatus, Event, IsConnection};
