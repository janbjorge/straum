//! The redo point that a save can resume from (ADR-0027). A resume
//! streams from a checkpoint redo point and skips each commit at or below
//! the saved LSN. `transactions.rs` then reads a commit whole only when
//! the first `RUNNING_XACTS` after the redo point lets it. So a redo
//! point is safe for a save when such a resume reads each commit after
//! the saved LSN whole.
//!
//! The rule: the first `RUNNING_XACTS` after a checkpoint record gives
//! `next_xid`. When a `RUNNING_XACTS` at or after it has an oldest
//! running xid at or past that `next_xid`, the redo point of that
//! checkpoint is safe for each save from the end of that record on.
//! PostgreSQL holds `XidGenLock` until `RUNNING_XACTS` is in the WAL
//! (`LogStandbySnapshot`), so each transaction that runs then wrote no
//! record before the redo point. A resume then reads it whole.
//! The rule is never too late: a long transaction only keeps an older
//! redo point. A resume that still finds a commit it cannot read whole
//! stops (`pipeline.rs`).

use std::collections::VecDeque;
use std::mem;

use straum_app::Lsn;

use super::TransactionId;
use super::transactions::follows;
use super::xact::Running;

/// A redo point that a save at `from` or later can resume from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Safe {
    pub(crate) redo: Lsn,
    /// The end of the `RUNNING_XACTS` that made `redo` safe.
    pub(crate) from: Lsn,
}

/// The checkpoints and `RUNNING_XACTS` that one stream reads, and the
/// safe redo points that they give.
#[derive(Debug, Default)]
pub(crate) struct RedoPoints {
    /// The first record read. The stream did not read the WAL before it,
    /// so a redo point before it is not used.
    start: Option<u64>,
    /// The redo point of the last checkpoint record, not safe yet.
    pending: Option<Pending>,
    /// Safe redo points that the stream thread did not take yet.
    found: Vec<Safe>,
}

/// A checkpoint's redo point that waits for its `RUNNING_XACTS`.
#[derive(Debug, Clone, Copy)]
struct Pending {
    redo: u64,
    /// From the first `RUNNING_XACTS` after the checkpoint record.
    next_xid: Option<TransactionId>,
}

impl RedoPoints {
    /// Reads a record that starts at `lsn`.
    pub(crate) fn read(&mut self, lsn: u64) {
        self.start.get_or_insert(lsn);
    }

    /// Reads a checkpoint record that names `redo`. A newer checkpoint
    /// replaces one that is not safe yet.
    pub(crate) fn checkpoint(&mut self, redo: u64) {
        let read = self.start.is_some_and(|start| start <= redo);
        self.pending = read.then_some(Pending {
            redo,
            next_xid: None,
        });
    }

    /// Reads a `RUNNING_XACTS` record that ends at `end`.
    pub(crate) fn running(&mut self, running: &Running, end: u64) {
        let Some(pending) = &mut self.pending else {
            return;
        };
        let next_xid = *pending.next_xid.get_or_insert(running.next_xid);
        if follows(running.oldest_xid, next_xid) {
            self.found.push(Safe {
                redo: Lsn(pending.redo),
                from: Lsn(end),
            });
            self.pending = None;
        }
    }

    /// The safe redo points found since the last call, oldest first.
    pub(crate) fn take(&mut self) -> Vec<Safe> {
        mem::take(&mut self.found)
    }
}

/// The safe redo points of a stream, which the writer asks for.
#[derive(Debug, Default)]
pub(crate) struct SafePoints(VecDeque<Safe>);

impl SafePoints {
    /// Adds the points that [`RedoPoints::take`] gave.
    pub(crate) fn extend(&mut self, found: Vec<Safe>) {
        self.0.extend(found);
    }

    /// The newest redo point that is safe for a save at `applied`, if
    /// one is known. The applied LSN never falls, so older points go.
    pub(crate) fn redo(&mut self, applied: Lsn) -> Option<Lsn> {
        while self.0.get(1).is_some_and(|next| next.from <= applied) {
            self.0.pop_front();
        }
        let first = self.0.front()?;
        (first.from <= applied).then_some(first.redo)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use crate::wal::test_support::Rng;
    use crate::wal::transactions::Transactions;
    use crate::wal::xact::{Ending, Event};

    /// The bytes of each generated record.
    const RECORD: u64 = 8;
    /// The LSN of the first generated record.
    const FIRST: u64 = 0x100;

    fn running(next_xid: TransactionId, oldest_xid: TransactionId) -> Running {
        Running {
            next_xid,
            oldest_xid,
            xids: Vec::new(),
        }
    }

    fn safe(points: &mut RedoPoints, applied: u64) -> Option<Lsn> {
        let mut safe = SafePoints::default();
        safe.extend(points.take());
        safe.redo(Lsn(applied))
    }

    #[test]
    fn a_checkpoint_is_safe_once_no_older_transaction_runs() {
        let mut points = RedoPoints::default();
        points.read(0x100);
        points.checkpoint(0x200);
        // The first one after the record gives next_xid 10; xid 7 runs.
        points.running(&running(10, 7), 0x310);
        assert_eq!(points.take(), []);
        points.running(&running(12, 10), 0x410);
        let found = points.take();
        assert_eq!(
            found,
            [Safe {
                redo: Lsn(0x200),
                from: Lsn(0x410),
            }]
        );
        let mut safe = SafePoints::default();
        safe.extend(found);
        assert_eq!(safe.redo(Lsn(0x40F)), None);
        assert_eq!(safe.redo(Lsn(0x410)), Some(Lsn(0x200)));
    }

    #[test]
    fn nothing_is_safe_before_a_checkpoint_record() {
        let mut points = RedoPoints::default();
        points.read(0x100);
        points.running(&running(10, 10), 0x210);
        assert_eq!(safe(&mut points, u64::MAX), None);
    }

    #[test]
    fn a_redo_point_before_the_first_record_is_not_used() {
        let mut points = RedoPoints::default();
        points.read(0x100);
        points.checkpoint(0xF8);
        points.running(&running(10, 10), 0x210);
        assert_eq!(safe(&mut points, u64::MAX), None);
    }

    #[test]
    fn a_long_transaction_keeps_the_older_redo_point() {
        let mut points = RedoPoints::default();
        let mut safe = SafePoints::default();
        points.read(0x100);
        points.checkpoint(0x100);
        points.running(&running(10, 10), 0x210);
        // Xid 10 starts, then the next checkpoint, then it runs on.
        points.checkpoint(0x300);
        points.running(&running(11, 10), 0x410);
        points.running(&running(15, 10), 0x510);
        safe.extend(points.take());
        assert_eq!(safe.redo(Lsn(0x600)), Some(Lsn(0x100)));
        // It ends.
        points.running(&running(15, 11), 0x710);
        safe.extend(points.take());
        assert_eq!(safe.redo(Lsn(0x700)), Some(Lsn(0x100)));
        assert_eq!(safe.redo(Lsn(0x710)), Some(Lsn(0x300)));
    }

    #[test]
    fn xids_that_wrap_compare_as_postgresql_does() {
        let mut points = RedoPoints::default();
        points.read(0x100);
        points.checkpoint(0x100);
        points.running(&running(u32::MAX, u32::MAX - 1), 0x210);
        points.running(&running(5, 3), 0x310);
        assert_eq!(safe(&mut points, 0x310), Some(Lsn(0x100)));
    }

    /// One record of the generated WAL.
    #[derive(Debug, Clone)]
    enum Kind {
        /// A change by a transaction.
        Write,
        Commit(TransactionId),
        Abort(TransactionId),
        Running(Running),
        /// Where a checkpoint starts: its redo point.
        Redo,
        Checkpoint(u64),
    }

    /// A server's WAL as a workload writes it, with what PostgreSQL knows
    /// and the stream does not.
    #[derive(Default)]
    struct Wal {
        records: Vec<(u64, Kind)>,
        next_xid: TransactionId,
        /// The transactions with an xid that did not end, oldest first.
        open: Vec<TransactionId>,
        /// The first record of each transaction.
        first: HashMap<TransactionId, u64>,
        /// Where each transaction ended: the end of its last record, or
        /// where a crash stopped it.
        ended: HashMap<TransactionId, u64>,
        /// The redo point of the checkpoint in progress.
        redo: Option<u64>,
        /// The redo point of each checkpoint record.
        checkpoints: Vec<u64>,
        /// The transaction whose ending is the last record: a
        /// `RUNNING_XACTS` can still name it (`snapbuild.c`).
        just_ended: Option<TransactionId>,
    }

    impl Wal {
        /// Where the next record starts.
        fn now(&self) -> u64 {
            FIRST + RECORD * self.records.len() as u64
        }

        fn push(&mut self, kind: Kind) {
            let lsn = self.now();
            self.records.push((lsn, kind));
        }

        fn write(&mut self, xid: TransactionId) {
            let lsn = self.now();
            self.first.entry(xid).or_insert(lsn);
            self.push(Kind::Write);
        }

        fn step(&mut self, rng: &mut Rng) {
            let just_ended = self.just_ended.take();
            let roll = rng.below(20);
            if self.open.is_empty() || roll < 3 {
                let xid = self.next_xid;
                self.next_xid = xid.wrapping_add(1);
                self.open.push(xid);
                // An xid can come with no record, as pg_current_xact_id()
                // gives one.
                if rng.below(2) == 0 {
                    self.write(xid);
                }
                return;
            }
            let pick = rng.below_usize(self.open.len());
            match roll {
                8..=10 => {
                    let xid = self.open.remove(pick);
                    let end = self.now() + RECORD;
                    match rng.below(10) {
                        0 => {
                            self.ended.insert(xid, self.now());
                            return;
                        }
                        1..=2 => self.push(Kind::Abort(xid)),
                        _ => self.push(Kind::Commit(xid)),
                    }
                    self.ended.insert(xid, end);
                    self.just_ended = Some(xid);
                }
                11..=12 => self.log_running(just_ended, rng),
                13 if self.redo.is_none() => {
                    self.redo = Some(self.now());
                    self.push(Kind::Redo);
                }
                14 if self.redo.is_some() => {
                    if rng.below(2) == 0 {
                        self.log_running(None, rng);
                    }
                    let redo = self.redo.take().unwrap();
                    self.checkpoints.push(redo);
                    self.push(Kind::Checkpoint(redo));
                }
                _ => self.write(self.open[pick]),
            }
        }

        /// A `RUNNING_XACTS`, which may name the transaction that ended
        /// just before it.
        fn log_running(&mut self, just_ended: Option<TransactionId>, rng: &mut Rng) {
            let mut xids = self.open.clone();
            if let Some(xid) = just_ended
                && rng.below(2) == 0
            {
                xids.push(xid);
            }
            let mut oldest = self.next_xid;
            for xid in &xids {
                if !follows(*xid, oldest) {
                    oldest = *xid;
                }
            }
            self.push(Kind::Running(Running {
                next_xid: self.next_xid,
                oldest_xid: oldest,
                xids,
            }));
        }

        /// Checks that a resume from `redo` that skips each commit at or
        /// below `applied` is correct.
        fn check(&self, redo: u64, applied: u64, context: &str) {
            assert!(
                self.checkpoints.contains(&redo),
                "not a redo point: {context}"
            );
            assert!(redo <= applied, "after the save: {context}");
            // The truth: a transaction that wrote before the redo point
            // ended by the save.
            for (xid, first) in &self.first {
                if *first < redo {
                    let ended = self.ended.get(xid).copied();
                    assert!(
                        ended.is_some_and(|ended| ended <= applied),
                        "xid {xid} at {first:#x} runs past the save: {context}"
                    );
                }
            }
            // The resume reads each commit after the save whole.
            let mut transactions = Transactions::new(1_000);
            for (lsn, kind) in &self.records {
                if *lsn < redo {
                    continue;
                }
                let event = match kind {
                    Kind::Commit(xid) => {
                        let end = lsn + RECORD;
                        let whole = transactions.whole(*xid);
                        assert!(end <= applied || whole, "xid {xid} not whole: {context}");
                        Event::Commit(ending(*xid))
                    }
                    Kind::Abort(xid) => Event::Abort(ending(*xid)),
                    Kind::Running(running) => Event::Running(running.clone()),
                    Kind::Write | Kind::Redo | Kind::Checkpoint(_) => continue,
                };
                let _ = transactions.event(event, *lsn, lsn + RECORD);
            }
        }
    }

    fn ending(xid: TransactionId) -> Ending {
        Ending {
            xid,
            subxacts: Vec::new(),
            time: 0,
            invalidated: Vec::new(),
            enums_changed: Vec::new(),
        }
    }

    /// Feeds `points` the records from `from` on.
    fn feed(points: &mut RedoPoints, records: &[(u64, Kind)]) {
        for (lsn, kind) in records {
            points.read(*lsn);
            match kind {
                Kind::Checkpoint(redo) => points.checkpoint(*redo),
                Kind::Running(running) => points.running(running, lsn + RECORD),
                _ => {}
            }
        }
    }

    /// Against a reference: the WAL that the workload wrote, and a resume
    /// from each redo point given, read by `transactions.rs`.
    #[test]
    fn each_redo_point_given_resumes_correctly() {
        let mut given = 0;
        let mut asked = 0;
        for seed in 0..2_000 {
            let mut rng = Rng::new(seed);
            let mut wal = Wal {
                next_xid: (u32::MAX - 40).wrapping_add(rng.below_u32(80)),
                ..Wal::default()
            };
            let mut points = RedoPoints::default();
            let mut safe = SafePoints::default();
            let mut fed = 0;
            let mut applied = FIRST;
            for step in 0..300 {
                wal.step(&mut rng);
                feed(&mut points, &wal.records[fed..]);
                fed = wal.records.len();
                safe.extend(points.take());
                if rng.below(4) != 0 {
                    continue;
                }
                // The writer lags the reader, and never goes back.
                let behind = (wal.now() - applied) / RECORD;
                applied += RECORD * rng.below(behind + 1);
                asked += 1;
                if let Some(redo) = safe.redo(Lsn(applied)) {
                    given += 1;
                    let context =
                        format!("seed {seed} step {step} redo {redo} applied {applied:#x}");
                    wal.check(redo.0, applied, &context);
                }
            }
        }
        // The rule is no use if it seldom gives a point.
        assert!(given * 4 > asked, "{given} of {asked}");
    }
}
