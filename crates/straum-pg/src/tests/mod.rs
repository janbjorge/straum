//! straum-pg against PostgreSQL in Docker, one Compose project per test:
//! 18, or the major `STRAUM_TEST_POSTGRES` names. Every answer is checked
//! against the view body of the spec, run in PostgreSQL. `compose`,
//! `support`, `streams` and `references` hold what the subject files
//! share.

mod between_loads;
pub(crate) mod compose;
mod copy;
mod decoding;
mod followed;
mod hosts;
mod joins;
mod load;
mod logical;
mod protocol;
mod references;
mod reload;
mod retention;
mod server;
mod setup;
mod streams;
pub(crate) mod support;
mod taxi_month;
mod tls;
mod types;
mod watchdog;
mod wide_rows;
