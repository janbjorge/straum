//! What the tests of a stream share: a writer applying commits until it
//! has caught up with the database.

use straum_app::{Lsn, Writer};

use super::references::*;
use super::support::*;
use crate::source::Postgres;

/// Applies commits until Straum is ready and its views equal SQL's. A
/// trip goes in each round, so there is a commit to wait for.
pub(super) fn catch_up(db: &mut Db, writer: &mut Writer<Postgres>, rng: &mut Rng, next: &mut u64) {
    let wait = Wait::new("Straum to catch up");
    loop {
        wait.check();
        *next += 1;
        let written = db.run_committed(&rng.trip(*next));
        apply_through(writer, written, &wait.then(&format!("{written} applied")));
        if compare(db, writer.app(), &taxi_oracles(2)).is_some() {
            return;
        }
    }
}

/// Applies commits until `writer` has applied every one up to `written`,
/// failing when `wait` ends first.
pub(super) fn apply_through(writer: &mut Writer<Postgres>, written: Lsn, wait: &Wait) {
    while !applied_through(writer, written) {
        wait.check();
        applied(writer);
    }
}

/// Whether `writer` has applied every commit up to `written`.
fn applied_through(writer: &Writer<Postgres>, written: Lsn) -> bool {
    match writer.app().status().applied {
        Some(applied) => applied >= written,
        None => false,
    }
}
