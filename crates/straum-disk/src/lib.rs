//! The file that Straum saves its state in (ADR-0026). `file.rs` writes
//! and reads the bytes, and does not know what the save frames hold.
//! `save.rs` makes a save durable in a directory.

#![forbid(unsafe_code)]

mod file;
mod save;

pub use file::{
    FRAME_MAX, FRAMES_AT, FileWriter, Header, ReadError, Report, VERSION, inspect, read_frame,
};
pub use save::{Directory, LOCK_NAME, LockError, SYNC_STEP, TempFile};
