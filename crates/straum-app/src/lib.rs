//! Straum's use cases: load every table, apply the change stream, stop
//! when a change no longer fits or the server holds too much WAL for
//! Straum, and answer asks while that goes on.
//! PostgreSQL sits behind the [`Source`] port and the save file behind
//! the [`Saved`] port; the [`Writer`] is the loop that reads the source,
//! and [`App`] is what asks read.

#![forbid(unsafe_code)]

mod app;
mod held;
mod lag;
mod loading;
mod memory;
mod rate;
mod resume;
mod saved;
mod source;
#[cfg(test)]
#[path = "../../straum-domain/src/test_rng.rs"]
mod test_rng;
mod writer;

pub use app::{AnswerError, Answered, App, Limits, Since, Status};
pub use held::{Held, HeldDim, HeldKept, HeldKey, HeldView, ViewKey};
pub use loading::Loading;
pub use memory::{Memory, MemoryReadings};
pub use rate::Rate;
pub use resume::{Origin, Reason, Save, Start, WalRemoved, decide, refused, serve};
pub use saved::{SaveError, Saved};
pub use source::{
    Change, Commit, Drift, Estimate, LoadCounts, Lsn, Opened, Source, SourceError, Wal,
};
pub use writer::{Error, Step, Unfitting, Writer, format_mebibytes};
