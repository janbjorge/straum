//! Straum's PostgreSQL adapter: the [`straum_app::Source`] over logical
//! replication or the physical WAL. Start at `source.rs`: it checks the
//! setup (`catalog/`), hands a thread the stream (`stream.rs`), which
//! turns pgoutput (`pgoutput.rs`, `decode.rs`) or WAL records
//! (`physical.rs`, `wal/`) into commits, and loads each table with one
//! `COPY` (`load.rs`) while the thread reads on, as `watchdog.rs` keeps
//! the slot from holding too much WAL. `source::check` runs the setup
//! check alone, for `straum check`. `origin.rs` reads what a save file
//! must agree with before a start resumes from it.
//! `wire.rs` is the connection under all of it, on libpq through
//! `straum-libpq`. `copy_scripts.rs` writes the psql scripts that copy
//! the spec's tables into another database.

// The test build counts allocations with the one `unsafe` it allows,
// in `wal/test_support.rs` (ADR-0013); `forbid` would refuse even that.
#![cfg_attr(not(test), forbid(unsafe_code))]
#![cfg_attr(test, deny(unsafe_code))]

mod catalog;
mod copy_scripts;
mod decode;
mod error;
mod load;
mod major;
mod origin;
mod pgoutput;
mod physical;
mod plan;
mod problem;
mod report;
mod source;
mod stream;
#[cfg(test)]
#[path = "../../straum-domain/src/test_rng.rs"]
mod test_rng;
#[cfg(test)]
mod tests;
mod unexpected;
mod value;
mod wal;
mod watchdog;
// An ignored benchmark, never run by the tests that measure coverage;
// cargo-llvm-cov sets `coverage`.
#[cfg(all(test, not(coverage)))]
mod wal_bench;
mod wire;

pub use copy_scripts::{CopyScripts, copy_scripts};
pub use plan::{plan, table_names};
pub use source::{Postgres, Replication, check};
/// The DSN: a connection string as psql takes it, which libpq checks and
/// reads.
pub use straum_libpq::Conninfo as Dsn;
/// True when libpq can fall back to plain text for this `sslmode` and
/// these hosts.
pub use straum_libpq::can_fall_back_to_plain_text;
