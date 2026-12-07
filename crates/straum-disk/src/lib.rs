//! The container of the file that Straum saves its state in (ADR-0026).
//! A file is a magic, a version, a file id, sections and END. Each section
//! holds frames, and a CRC-32C covers each frame. The container does not
//! know what a section holds, except the HEADER section.
//!
//! `crc.rs` computes the CRC. `format.rs` holds the fixed parts and the
//! CRC seeds. `write.rs` writes a file to any writer, `read.rs` reads one
//! back and `inspect.rs` reports on one, for a person. `save.rs` makes a
//! save durable in a directory.

#![forbid(unsafe_code)]

mod crc;
mod format;
mod inspect;
mod read;
mod save;
mod write;

pub use crc::{Crc32c, crc32c};
pub use format::{CRITICAL, END, FRAME_MAX, FileId, HEADER, HEADER_LENGTH, Header, MAGIC, VERSION};
pub use inspect::{EndReport, FrameReport, Report, SectionReport, inspect};
pub use read::{Corrupt, FileReader, Problem, ReadError, SectionInfo, Unsupported};
pub use save::{Directory, LOCK_NAME, LockError, SYNC_STEP, TempFile};
pub use write::{Criticality, EndEntry, FileWriter, WriteError};
