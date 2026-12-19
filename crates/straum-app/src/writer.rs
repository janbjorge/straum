//! The write loop: `Writer` keeps an `App`'s store in step with the
//! `Source`. It loads every table, then applies the commits that the
//! source has queued, all under one lock of the store. It takes the lock
//! only to apply what it has read, never while it waits on PostgreSQL, so
//! asks never wait on the database. Its readings of the server's WAL go
//! behind the progress's lock, so they never wait on an ask. The store is
//! advanced to the snapshot's time before the load, and to each commit's
//! time before its changes, so a width kept only for a time drops what
//! falls behind it. With a [`Saved`] port, a start resumes from the save
//! file when [`decide`] allows it, and the writer saves the store at an
//! interval and once more at a clean stop (ADR-0027). A reloading writer
//! serves the save when [`serve`] allows it, and saves after each swap.

use std::fmt;
use std::mem;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use straum_domain::{Identifier, RowError, Spec, Store};

use crate::app::{App, Following, Progress, State, Touches};
use crate::lag::Lag;
use crate::loading::{Load, Loading, loaded, loads, planned};
use crate::memory::Memory;
use crate::rate::Applying;
use crate::resume::{Origin, Reason, Save, Start, WalRemoved, decide, refused, serve};
use crate::saved::{SaveError, Saved};
use crate::source::{Change, Commit, Drift, Lsn, Opened, Source, SourceError, Wal};

const STARTED: &str = "the writer applies commits only to a started stream";

const FAILED: &str = "a writer that failed takes no more steps: start a new one";

const SAVING: &str = "the writer resumes only with a save file";

/// How long after a reading of the server's WAL ends the writer reads it
/// again. The lag can look up to this much longer than it is.
const WAL_EVERY: Duration = Duration::from_secs(1);

/// Maximum time one exclusive write-lock batch runs before yielding.
const APPLY_BUDGET: Duration = Duration::from_millis(10);

const BYTES_PER_MIB: u32 = 1 << 20;

/// How often a writer that waits for a reload round reads the stop flag.
const STOP_POLL: Duration = Duration::from_millis(100);

/// How many stores live during a reload round: the served store and
/// the new store.
const STORES_IN_A_ROUND: u64 = 2;

/// The redo point of a reload save. A stream that took the file by
/// mistake would ask for WAL from 0/0, which the server no longer holds.
const RELOAD_REDO: Lsn = Lsn(0);

/// Reads the source and keeps an [`App`] in step with it: the loop that
/// does the I/O. One writer per app, and one stream per writer: a writer
/// that failed takes no more steps.
// Generic over the source: the binary runs it on PostgreSQL, the tests on
// an in-memory fake.
pub struct Writer<S> {
    source: S,
    app: App,
    phase: Phase,
    /// When the server's WAL was last read: the time before the reading.
    wal_read_at: Instant,
    /// When the next reading of the WAL falls due: `WAL_EVERY` after the
    /// last reading ended, so a slow reading leaves time to apply. A batch
    /// ends later than it by the time that the writer waited for the lock.
    wal_due_at: Instant,
    /// Where the start says what it is doing, line by line.
    report: Report,
    /// The save file, when the writer saves. `None` loads each start in
    /// full and saves nothing.
    saving: Option<Saving>,
    /// Set by another thread at a clean stop: see [`Writer::stopper`].
    stop: Arc<AtomicBool>,
    /// The interval of reload rounds, when the writer reloads in place of
    /// a stream: see [`Writer::reloading`].
    reload: Option<Reload>,
}

/// The interval of reload rounds and when the next round falls due.
struct Reload {
    every: Duration,
    /// When the next round falls due: one interval after the last round
    /// started.
    due_at: Instant,
    /// Set when a round succeeds: from then on, the memory guard
    /// checks no round.
    fitted: bool,
    /// The snapshot time of the served store, which each save writes.
    taken: Option<SystemTime>,
}

/// The save file and when the next save falls due.
struct Saving {
    saved: Box<dyn Saved + Send>,
    every: Duration,
    /// The interval after the last save ends, or after the start.
    due_at: Instant,
    /// What the start read from the source, written in each save.
    origin: Option<Origin>,
}

/// Where a writer is in its one run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// Nothing loaded yet: the next step loads every table.
    Loading,
    /// Every table loaded: the next step applies the next commit. A
    /// reloading writer waits for the next round.
    Following,
    /// A step failed. Straum starts again in a new process, from a new
    /// stream, so this writer never loads again.
    Failed,
}

/// Takes one line saying what the writer is doing: the binary logs it.
pub type Report = fn(&str);

/// Says nothing.
fn report_nothing(_line: &str) {}

/// What one [`Writer::step`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Loaded every table from a new stream that starts here.
    Started(Lsn),
    /// Took the cells from the save file, and applied each commit after
    /// it up to here, where the server stood as the resume began.
    Resumed(Lsn),
    /// Applied the commits queued, the last of which ends here.
    Applied(Lsn),
    /// Read the server's WAL, saved the store once if saves are on, and
    /// applied nothing: the stop that [`Writer::stopper`] asked for. A
    /// reloading writer reads no WAL and saves nothing at a stop.
    Stopped,
    /// Loaded every table again and swapped in the new store, which
    /// holds each commit up to here.
    Reloaded(Lsn),
    /// Took the store from the save file of a reload, at this saved
    /// position. The next round loads every table again.
    Served(Lsn),
    /// A reload round failed or was skipped: the last store stays in
    /// service.
    Kept,
}

impl Progress {
    fn following(&mut self) -> &mut Following {
        self.following.as_mut().expect(STARTED)
    }
}

impl State {
    /// Applies the commit to every fact and dim, or names the first table
    /// it no longer fits, and why. Returns any evicted `Touches` so the
    /// caller can drop it outside the store's write lock.
    fn apply(&mut self, commit: &Commit) -> Result<Option<Touches>, Error> {
        if let Err(error) = apply_commit(&mut self.store, &mut self.last_advanced, commit) {
            // The earlier changes of this commit are in the store. Clear
            // the stream before the write guard drops, so an ask waiting
            // on it cannot read them.
            self.applied = None;
            return Err(error);
        }
        self.applied = Some(commit.lsn);
        Ok(self.remember(commit.lsn))
    }
}

/// Applies the commit to every fact and dim of `store`, or names the
/// first table it no longer fits, and why. Skips `store.advance` when
/// the commit's second does not move past `last_advanced`.
fn apply_commit(
    store: &mut Store,
    last_advanced: &mut Option<i64>,
    commit: &Commit,
) -> Result<(), Error> {
    // Before the changes, so a row older than the horizon makes no
    // narrow cell that the next advance would drop.
    let second = unix_seconds(commit.committed);
    if !last_advanced.is_some_and(|previous| second <= previous) {
        store.advance(second);
        *last_advanced = Some(second);
    }
    for change in &commit.changes {
        let table = change.table();
        let spec = store.spec();
        // The publication may carry tables the spec doesn't name.
        if spec.fact(table.as_str()).is_none() && spec.dim(table.as_str()).is_none() {
            continue;
        }
        if let Err(why) = apply_change(store, change) {
            return Err(Error::Unfit {
                table: table.clone(),
                why,
            });
        }
    }
    Ok(())
}

/// The full load that a refusal of the WAL of a resume gives, when the
/// stream had not reached the saved LSN `skip_through` (ADR-0027).
fn removed(error: &Error, skip_through: Lsn) -> Option<Reason> {
    let Error::Source(error) = error else {
        return None;
    };
    let removed = error.downcast_ref::<WalRemoved>()?;
    refused(skip_through, removed.reached)
}

/// `at` in Unix seconds, rounded down, so a time before 1970 falls in the
/// second it is in; a time past `i64` stops at its end.
fn unix_seconds(at: SystemTime) -> i64 {
    match at.duration_since(UNIX_EPOCH) {
        Ok(after) => i64::try_from(after.as_secs()).unwrap_or(i64::MAX),
        Err(before) => {
            let before = before.duration();
            let whole = i64::try_from(before.as_secs()).unwrap_or(i64::MAX);
            if before.subsec_nanos() == 0 {
                -whole
            } else {
                -whole - 1
            }
        }
    }
}

/// Applies one change, or says why it no longer fits. Facts and dims need
/// the whole old row: a fact to take it out of its cell, a dim because a
/// key change is the old row out and the new one in.
fn apply_change(store: &mut Store, change: &Change) -> Result<(), Unfitting> {
    match change {
        Change::Insert { table, row } => store.add_row(table.as_str(), row),
        Change::Update { table, old, new } => store.update_row(table.as_str(), old, new),
        Change::Delete { table, old } => store.remove_row(table.as_str(), old),
        Change::Truncate { table } => {
            store.clear(table.as_str());
            return Ok(());
        }
        Change::Unfit { drift, .. } => return Err(Unfitting::Drifted(*drift)),
    }
    .map_err(Unfitting::Row)
}

impl<S: Source> Writer<S> {
    /// A writer that has loaded nothing yet; its first step loads.
    pub fn new(app: App, source: S) -> Writer<S> {
        Writer {
            source,
            app,
            phase: Phase::Loading,
            wal_read_at: Instant::now(),
            wal_due_at: Instant::now(),
            report: report_nothing,
            saving: None,
            stop: Arc::default(),
            reload: None,
        }
    }

    /// The writer, with each start reading `saved` and each `every` a
    /// save to it. The physical stream resumes from the file, and a
    /// reloading writer serves it. The logical stream cannot resume.
    #[must_use]
    pub fn saving(self, saved: Box<dyn Saved + Send>, every: Duration) -> Writer<S> {
        let saving = Saving {
            saved,
            every,
            due_at: Instant::now() + every,
            origin: None,
        };
        Writer {
            saving: Some(saving),
            ..self
        }
    }

    /// The writer, loading every table again each `every` in place of
    /// a stream, and swapping in each new store. A failed round keeps the
    /// last store in service, and the next round tries again (ADR-0009).
    /// With [`Writer::saving`], each swap saves the store, and a start
    /// serves a save younger than `every` (ADR-0027).
    #[must_use]
    pub fn reloading(self, every: Duration) -> Writer<S> {
        let reload = Reload {
            every,
            due_at: Instant::now() + every,
            fitted: false,
            taken: None,
        };
        Writer {
            reload: Some(reload),
            ..self
        }
    }

    /// The writer, saying through `report` what each start does: the
    /// stream it opened and each table as it loads.
    #[must_use]
    pub fn reporting(self, report: Report) -> Writer<S> {
        Writer { report, ..self }
    }

    /// The flag that stops the writer. Set it at a clean stop: the next
    /// step that follows the stream reads the server's WAL, saves once
    /// if saves are on, and gives [`Step::Stopped`]. A load or a resume
    /// in progress ends first. A failed step saves nothing.
    pub fn stopper(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.stop)
    }

    /// The app this writer keeps in step, for asks.
    pub fn app(&self) -> &App {
        &self.app
    }

    /// Loads every table when nothing is loaded yet, else applies the next
    /// commit, waiting for one and reading the server's WAL meanwhile. Under
    /// the same lock, it applies each commit queued after it, until the
    /// queue is empty or a reading of the WAL is due. The wait for the lock
    /// does not count, so a long ask delays the reading and not the batch.
    /// After an error Straum is not ready and the writer is done: Straum
    /// starts again with a new app and writer, from a new stream. Once the
    /// flag of [`Writer::stopper`] is set, a step that follows the stream
    /// gives [`Step::Stopped`]. A writer of [`Writer::reloading`] waits
    /// for the next round in place of a commit.
    ///
    /// # Panics
    ///
    /// On a step after one that failed.
    pub fn step(&mut self) -> Result<Step, Error> {
        let step = match self.phase {
            Phase::Loading => self.start(),
            Phase::Following => match &self.reload {
                Some(reload) => Ok(self.reload_next(reload.due_at)),
                None => self.apply_next(),
            },
            Phase::Failed => panic!("{FAILED}"),
        };
        if step.is_err() {
            self.phase = Phase::Failed;
            // No state of a failed run is answered from.
            let mut state = self.app.write();
            state.applied = None;
            self.app.clear_live();
            let mut progress = self.app.progress();
            progress.following = None;
            progress.loading = None;
        } else {
            self.phase = Phase::Following;
        }
        step
    }

    /// Loads every dim and fact into a new store outside the lock, then
    /// swaps it in. A reloading writer then saves it.
    fn start(&mut self) -> Result<Step, Error> {
        let spec = Spec::clone(&self.app.spec);
        let every = self.reload.as_ref().map(|reload| reload.every);
        if self.saving.is_some() {
            match every {
                Some(every) => {
                    if let Some(lsn) = self.served(&spec, every)? {
                        return Ok(Step::Served(lsn));
                    }
                }
                None => {
                    if let Some(lsn) = self.resumed(&spec)? {
                        return Ok(Step::Resumed(lsn));
                    }
                }
            }
        }
        let lsn = self.load_all(&spec)?;
        if self.reload.is_some() {
            self.save_swapped();
            Ok(Step::Reloaded(lsn))
        } else {
            Ok(Step::Started(lsn))
        }
    }

    /// Reads the header of the save file, then deletes the file, so that
    /// a start that fails on it never repeats: the next start loads in
    /// full. A header that cannot be used counts as no file.
    fn header(&mut self) -> Result<Option<Save>, Error> {
        let saving = self.saving.as_mut().expect(SAVING);
        let header = match saving.saved.header() {
            Ok(header) => header,
            Err(error) => {
                (self.report)(&format!("cannot use the save file: {error}"));
                None
            }
        };
        saving.saved.delete().map_err(Error::Save)?;
        Ok(header)
    }

    /// Reads the save file, then deletes it, so that a resume that fails
    /// never repeats: the next start loads in full. Resumes when
    /// [`decide`] allows it, and gives where the stream stands. `None`
    /// loads each table in full.
    fn resumed(&mut self, spec: &Spec) -> Result<Option<Lsn>, Error> {
        let origin = self.source.origin(spec)?;
        self.saving.as_mut().expect(SAVING).origin = Some(origin);
        let header = self.header()?;
        let saving = self.saving.as_mut().expect(SAVING);
        // The store decodes only after `decide` accepts the header.
        let reason = match decide(header.as_ref(), &origin) {
            Start::Resume { from, skip_through } => match saving.saved.store(spec) {
                Ok(store) => {
                    (self.report)(&format!(
                        "resumes from the save file at {skip_through}; streams from the redo point {from}"
                    ));
                    match self.resume(spec, store, from, skip_through) {
                        Ok(lsn) => return Ok(Some(lsn)),
                        Err(error) => match removed(&error, skip_through) {
                            Some(reason) => reason,
                            None => return Err(error),
                        },
                    }
                }
                Err(error) => {
                    (self.report)(&format!("cannot use the save file: {error}"));
                    Reason::NoFile
                }
            },
            Start::Load { reason } => {
                saving.saved.forget();
                reason
            }
        };

        (self.report)(&format!("loads each table in full: {reason}"));
        Ok(None)
    }

    /// Reads the save file of a reload, then deletes it, and serves its
    /// store when [`serve`] allows it, with the age of the save as the
    /// lag. The next round falls due one interval after the saved
    /// snapshot. Gives the saved position, or `None` to load each table
    /// in full. Both times come from the clock of the server.
    fn served(&mut self, spec: &Spec, every: Duration) -> Result<Option<Lsn>, Error> {
        let origin = self.source.origin(spec)?;
        let clock = self.source.clock()?;
        let checked_at = Instant::now();
        self.saving.as_mut().expect(SAVING).origin = Some(origin);
        let header = self.header()?;
        let saving = self.saving.as_mut().expect(SAVING);
        // The store decodes only after `serve` accepts the header.
        let reason = match serve(header.as_ref(), &origin, clock, every) {
            Ok(age) => {
                let opened = checked_at.checked_sub(age);
                if let (Some(save), Some(opened)) = (header, opened) {
                    match saving.saved.store(spec) {
                        Ok(store) => {
                            self.swap_saved(store, &save, opened, every);
                            return Ok(Some(save.lsn));
                        }
                        Err(error) => {
                            (self.report)(&format!("cannot use the save file: {error}"));
                            Reason::NoFile
                        }
                    }
                } else {
                    saving.saved.forget();
                    Reason::Uptime
                }
            }
            Err(reason) => {
                saving.saved.forget();
                reason
            }
        };
        (self.report)(&format!("loads each table in full: {reason}"));
        Ok(None)
    }

    /// Swaps in `store` of the reload save `save`, whose snapshot the
    /// monotonic clock places at `opened`, and writes the save again, so
    /// that a second start before the next swap still finds it.
    fn swap_saved(&mut self, store: Store, save: &Save, opened: Instant, every: Duration) {
        let lsn = save.lsn;
        // No reading exists: the store is as of the saved position.
        let wal = Wal {
            written: lsn,
            applied: lsn,
            restart: lsn,
        };
        let advanced = save.taken.map(unix_seconds);
        self.swap(store, lsn, Lag::new(opened), wal, advanced);
        if let Some(reload) = &mut self.reload {
            reload.due_at = opened + every;
            reload.taken = save.taken;
        }
        self.save_swapped();
    }

    /// Streams from the redo point `from` and applies each commit after
    /// `skip_through` to the saved store outside the lock, until the
    /// stream reaches where the server stood as the resume began. Asks
    /// get not ready until then, as during a load. Then it swaps the
    /// store in.
    fn resume(
        &mut self,
        spec: &Spec,
        mut store: Store,
        from: Lsn,
        skip_through: Lsn,
    ) -> Result<Lsn, Error> {
        let opened = Instant::now();
        self.source.resume(spec, from, skip_through)?;
        let target = self.read_wal()?.written;
        let mut applied = skip_through;
        let mut last_advanced = None;
        // The first reading after the queue is empty is due at once.
        self.wal_due_at = Instant::now();
        loop {
            while let Some(commit) = self.source.next_commit(Duration::ZERO)? {
                apply_commit(&mut store, &mut last_advanced, &commit)?;
                applied = commit.lsn;
            }
            // Check WAL right away once `applied` reaches `target` so the
            // resume does not wait out `WAL_EVERY`.
            if (applied >= target || Instant::now() >= self.wal_due_at)
                && self.read_wal()?.applied >= target
            {
                break;
            }
            let wait = self.wal_due_at.saturating_duration_since(Instant::now());
            if let Some(commit) = self.source.next_commit(wait)? {
                apply_commit(&mut store, &mut last_advanced, &commit)?;
                applied = commit.lsn;
            }
        }
        self.follow(store, applied, opened, last_advanced)?;
        Ok(applied)
    }

    /// Loads every dim and fact into a new store outside the lock, then
    /// swaps it in.
    fn load_all(&mut self, spec: &Spec) -> Result<Lsn, Error> {
        if let Some(reload) = &mut self.reload {
            reload.due_at = Instant::now() + reload.every;
        }
        // WAL the server writes from here on waits for the load.
        let opened = Instant::now();
        let Opened { start, at } = self.source.open(spec)?;
        // A swap at the position of the last one still gives a new
        // position, so an ask since the last one gets a whole answer.
        let start = self
            .app
            .applied()
            .map_or(start, |last| start.max(Lsn(last.0.saturating_add(1))));
        let loads = loads(spec);
        let mut estimates = Vec::new();
        for load in &loads {
            estimates.push(self.source.estimate(&load.names)?);
        }
        let plan = planned(&loads, &estimates);
        let opened_what = if self.reload.is_some() {
            "a snapshot"
        } else {
            "a stream"
        };
        (self.report)(&format!("opened {opened_what} at {start}; {plan}"));
        let mut store = Store::new(spec.clone());
        // Before the load, so no row older than the horizon makes a
        // narrow cell, and the load holds only what the store keeps.
        let advanced = unix_seconds(at);
        store.advance(advanced);
        for (index, (load, estimate)) in loads.iter().zip(estimates).enumerate() {
            let loading = Loading {
                table: load.table.clone(),
                position: index + 1,
                tables: loads.len(),
                estimate,
                rows_read: 0,
                held_bytes: 0,
                max_stream_memory: self.app.limits.max_stream_memory,
            };
            self.load(load, loading, &mut store)?;
        }
        self.follow(store, start, opened, Some(advanced))?;
        if let Some(reload) = &mut self.reload {
            reload.taken = Some(at);
        }
        Ok(start)
    }

    /// Swaps `store` in, which holds each commit up to `start` and
    /// nothing written after `opened` that the stream has not given,
    /// and follows the stream from there.
    /// A reload gives a label, not this: see [`Opened::start`].
    fn follow(
        &mut self,
        store: Store,
        start: Lsn,
        opened: Instant,
        last_advanced: Option<i64>,
    ) -> Result<(), Error> {
        let wal = self.read_wal()?;
        let mut lag = Lag::new(opened);
        lag.read(&wal, self.wal_read_at);
        self.swap(store, start, lag, wal, last_advanced);
        Ok(())
    }

    /// Swaps `store` in at `start`, with `lag` and the reading `wal`,
    /// then drops the old store outside the lock.
    fn swap(
        &mut self,
        mut store: Store,
        start: Lsn,
        lag: Lag,
        wal: Wal,
        last_advanced: Option<i64>,
    ) {
        let mut state = self.app.write();
        // The load touched every view before any ask could read it.
        store.take_touched();
        let old = mem::replace(&mut state.store, store);
        state.applied = Some(start);
        state.touched.clear();
        state.floor = start;
        state.last_advanced = last_advanced;
        self.app.publish_applied(start);
        self.app.publish_caught_up(&lag);
        let mut progress = self.app.progress();
        progress.loading = None;
        progress.following = Some(Following {
            applied: start,
            committed: None,
            lag,
            wal,
            applying: Applying::starting(self.wal_read_at),
        });
        drop(progress);
        drop(state);
        // Outside the lock: a large store takes long to free.
        drop(old);
    }

    /// Loads one dim, or the views of one fact table together, showing
    /// how far it is in the status meanwhile, then saying how long it took
    /// and how many rows it read.
    fn load(&mut self, load: &Load, loading: Loading, store: &mut Store) -> Result<(), Error> {
        let counts = &self.app.counts;
        counts.rows.store(0, Ordering::Relaxed);
        let bytes = loading.estimate.bytes;
        self.app.progress().loading = Some(loading);
        let clock = Instant::now();
        self.source.load(&load.names, store, counts)?;
        let seconds = clock.elapsed().as_secs_f64();
        let rows = counts.rows.load(Ordering::Relaxed);
        (self.report)(&loaded(load, rows, bytes, seconds));
        Ok(())
    }

    /// Waits until the round falls due at `due_at`, then runs it. A stop
    /// ends the wait, but not a round in progress.
    fn reload_next(&mut self, due_at: Instant) -> Step {
        loop {
            if self.stop.load(Ordering::Relaxed) {
                return Step::Stopped;
            }
            let now = Instant::now();
            if now >= due_at {
                return self.round();
            }
            thread::sleep((due_at - now).min(STOP_POLL));
        }
    }

    /// Loads every table into a new store beside the served one, then
    /// swaps it in. A failure leaves no state to reset: the served store
    /// stays, and the next round tries again. Until one round succeeds,
    /// a round that two stores would push past the memory limit is skipped.
    fn round(&mut self) -> Step {
        // shortcut: only the rounds before the first one that fits are
        // checked; a later round that outgrows the memory limit costs one
        // restart, then this check holds the new process.
        if let Some(reload) = &mut self.reload
            && !reload.fitted
            && let Some(Memory {
                resident_bytes,
                limit_bytes: Some(limit),
            }) = self.app.memory_readings().last()
            && resident_bytes.saturating_mul(STORES_IN_A_ROUND) > limit
        {
            reload.due_at = Instant::now() + reload.every;
            (self.report)(&format!(
                "skipped a reload: two stores need about {} of resident memory, \
                 and the memory limit is {}",
                format_mebibytes(resident_bytes.saturating_mul(STORES_IN_A_ROUND)),
                format_mebibytes(limit)
            ));
            return Step::Kept;
        }
        let spec = Spec::clone(&self.app.spec);
        match self.load_all(&spec) {
            Ok(lsn) => {
                if let Some(reload) = &mut self.reload {
                    reload.fitted = true;
                }
                self.save_swapped();
                Step::Reloaded(lsn)
            }
            Err(error) => {
                let mut progress = self.app.progress();
                progress.loading = None;
                let applied = progress.following().applied;
                drop(progress);
                (self.report)(&format!(
                    "the reload failed, and Straum serves the store at {applied}: {error}"
                ));
                Step::Kept
            }
        }
    }

    fn apply_next(&mut self) -> Result<Step, Error> {
        loop {
            let stopping = self.stop.load(Ordering::Relaxed);
            // At a stop, the reading shows that the stream still works:
            // a failed reading fails the step and saves nothing.
            if stopping || Instant::now() >= self.wal_due_at {
                self.take_wal_reading()?;
            }
            if stopping {
                self.save();
                return Ok(Step::Stopped);
            }
            self.save_if_due();
            let wait = self.wal_due_at.saturating_duration_since(Instant::now());
            if let Some(first) = self.source.next_commit(wait)? {
                return self.apply_batch(first).map(Step::Applied);
            }
        }
    }

    /// Applies `first` and any queued commits under one write lock, up to
    /// [`APPLY_BUDGET`], the next WAL reading, or a waiting reader. Updates
    /// progress once for the batch and drops evicted touch records after
    /// releasing the store lock.
    fn apply_batch(&mut self, first: Commit) -> Result<Lsn, Error> {
        // One wait for the lock applies a batch of queued commits, so a
        // long ask delays a batch and not each commit.
        let asked = Instant::now();
        let mut evicted = Vec::new();
        let mut state = self.app.write();
        // The wait for the lock is the time of an ask, not of the batch.
        let due_at = self.wal_due_at + asked.elapsed();
        let batch_deadline = Instant::now() + APPLY_BUDGET;
        let mut commit = first;
        let mut commits: u64 = 0;
        let mut changes: u64 = 0;
        let mut last_lsn;
        let mut last_committed;
        loop {
            if let Some(oldest) = state.apply(&commit)? {
                evicted.push(oldest);
            }
            commits = commits.saturating_add(1);
            let change_count = u64::try_from(commit.changes.len()).unwrap_or(u64::MAX);
            changes = changes.saturating_add(change_count);
            last_lsn = commit.lsn;
            last_committed = commit.committed;
            self.app.publish_applied(last_lsn);
            let now = Instant::now();
            // Yield to a waiting reader, once the batch budget ends, or
            // when a reading of the WAL falls due.
            if self.app.has_waiting_readers() || now >= batch_deadline || now >= due_at {
                break;
            }
            match self.source.next_commit(Duration::ZERO)? {
                Some(next) => commit = next,
                None => break,
            }
        }
        let mut progress = self.app.progress();
        let following = progress.following();
        following.applied = last_lsn;
        following.committed = Some(last_committed);
        following.applying.count_batch(commits, changes);
        drop(progress);
        drop(state);
        drop(evicted);
        Ok(last_lsn)
    }

    /// Saves the store once the interval has passed since the last save
    /// ended.
    fn save_if_due(&mut self) {
        if let Some(saving) = &self.saving
            && Instant::now() >= saving.due_at
        {
            self.save();
        }
    }

    /// Saves the store after a swap of a reload, unless a stop came: the
    /// reload mode makes no last save.
    fn save_swapped(&mut self) {
        if !self.stop.load(Ordering::Relaxed) {
            self.save();
        }
    }

    /// Saves the store at the last commit applied, when saves are on. A
    /// save holds the store's lock for reading: asks go on, and the writer
    /// applies nothing until it ends. A save of a stream needs a redo
    /// point from the stream, and the save is skipped without one. A save
    /// of a reload holds the snapshot time of the store in its place. A
    /// failed save keeps the old file, and Straum goes on.
    fn save(&mut self) {
        let Some(saving) = &mut self.saving else {
            return;
        };
        // The start reads the origin, so a writer that follows has it.
        let Some(origin) = saving.origin else {
            return;
        };
        let state = self.app.read();
        let lsn = state.applied.expect(STARTED);
        let taken = self.reload.as_ref().and_then(|reload| reload.taken);
        let redo = match taken {
            Some(_) => Some(RELOAD_REDO),
            None => self.source.redo(lsn),
        };
        let line = match redo {
            None => format!("skipped a save at {lsn}: the stream knows no safe redo point yet"),
            Some(redo) => {
                let clock = Instant::now();
                let save = Save {
                    lsn,
                    redo,
                    origin,
                    taken,
                };
                let point = match taken {
                    Some(_) => String::new(),
                    None => format!(" with the redo point {redo}"),
                };
                match saving.saved.write(&save, &state.store) {
                    Ok(()) => format!(
                        "saved the store at {lsn}{point} in {:.1} s",
                        clock.elapsed().as_secs_f64()
                    ),
                    Err(error) => format!("the save at {lsn} failed: {error}"),
                }
            }
        };
        drop(state);
        saving.due_at = Instant::now() + saving.every;
        (self.report)(&line);
    }

    /// Reads the server's WAL into the lag, without the store's lock.
    fn take_wal_reading(&mut self) -> Result<(), Error> {
        let wal = self.read_wal()?;
        let mut progress = self.app.progress();
        let following = progress.following();
        following.lag.read(&wal, self.wal_read_at);
        self.app.publish_caught_up(&following.lag);
        following.wal = wal;
        following.applying.close(self.wal_read_at);
        Ok(())
    }

    /// Reads the server's WAL, and fails once the slot retains more of it
    /// than [`Limits::max_retained_wal`](crate::Limits::max_retained_wal).
    fn read_wal(&mut self) -> Result<Wal, Error> {
        // Taken before the read, so the reading holds all WAL written by then.
        let at = Instant::now();
        let wal = self.source.wal()?;
        self.wal_read_at = at;
        self.wal_due_at = Instant::now() + WAL_EVERY;
        let retained = wal.retained();
        let limit = self.app.limits.max_retained_wal;
        if retained > limit {
            return Err(Error::Retained { retained, limit });
        }
        Ok(wal)
    }
}

/// Why a [`Writer::step`] failed; the writer takes no more steps.
#[derive(Debug)]
pub enum Error {
    Source(SourceError),
    /// A change no longer fits the table: a row that doesn't fit, a change
    /// without the old row, a dim row Straum never held, an altered table.
    Unfit {
        table: Identifier,
        why: Unfitting,
    },
    /// The server holds more WAL for Straum's slot than
    /// [`Limits::max_retained_wal`](crate::Limits::max_retained_wal), in
    /// bytes.
    Retained {
        retained: u64,
        limit: u64,
    },
    /// The save file could not be deleted at the start. A resume that
    /// fails could then repeat, so Straum stops.
    Save(SaveError),
}

/// Why a change no longer fits its table.
#[derive(Debug)]
pub enum Unfitting {
    /// The store turned the row away.
    Row(RowError),
    /// The table no longer reads as Straum holds it.
    Drifted(Drift),
}

impl fmt::Display for Unfitting {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Unfitting::Row(error) => error.fmt(formatter),
            Unfitting::Drifted(drift) => drift.fmt(formatter),
        }
    }
}

impl From<SourceError> for Error {
    fn from(error: SourceError) -> Error {
        Error::Source(error)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Source(error) | Error::Save(error) => write!(formatter, "{error}"),
            Error::Unfit { table, why } => {
                write!(formatter, "a change no longer fits {table}: {why}")
            }
            Error::Retained { retained, limit } => write!(
                formatter,
                "PostgreSQL holds {} of WAL for Straum's slot, past the limit of {}",
                format_mebibytes(*retained),
                format_mebibytes(*limit)
            ),
        }
    }
}

impl std::error::Error for Error {}

/// Bytes as mebibytes, for messages.
#[expect(
    clippy::cast_precision_loss,
    reason = "f64 is exact up to 2^53 bytes, and the message shows one decimal"
)]
pub fn format_mebibytes(bytes: u64) -> String {
    format!("{:.1} MiB", bytes as f64 / f64::from(BYTES_PER_MIB))
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::mem;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, mpsc};
    use std::thread;
    use std::time::{Duration, Instant, SystemTime};

    use straum_domain::{Datum, Identifier, Spec, Store, Value};

    use super::{
        App, Change, Commit, Drift, Lsn, Step, WAL_EVERY, Wal, Writer, apply_commit, unix_seconds,
    };
    use crate::app::AnswerError;
    use crate::app::tests::{WAITING, app, count, follow, id};
    use crate::resume::{Origin, Save};
    use crate::saved::{SaveError, Saved};
    use crate::source::{Estimate, LoadCounts, Opened, Source, SourceError};

    /// A time rounds down to its second on either side of 1970, so a
    /// horizon worked out from it lands where the server's clock puts it.
    #[test]
    fn a_time_is_its_unix_second_rounded_down() {
        let epoch = SystemTime::UNIX_EPOCH;
        let half = Duration::from_millis(500);
        assert_eq!(unix_seconds(epoch), 0);
        assert_eq!(unix_seconds(epoch + Duration::from_secs(90) + half), 90);
        assert_eq!(unix_seconds(epoch - Duration::from_secs(90)), -90);
        assert_eq!(unix_seconds(epoch - Duration::from_secs(90) - half), -91);
    }

    #[test]
    fn a_failed_apply_hides_the_commit_before_the_lock_drops() {
        let app = app();
        follow(&app);
        let mut state = app.write();
        let applied = state.apply(&Commit {
            lsn: Lsn(2),
            committed: SystemTime::UNIX_EPOCH,
            changes: vec![
                Change::Insert {
                    table: id("trips"),
                    row: vec![Datum::Int(0)],
                },
                Change::Unfit {
                    table: id("trips"),
                    drift: Drift::Altered,
                },
            ],
        });
        assert!(applied.is_err());
        assert!(state.applied.is_none());
        // The insert landed. Nothing can answer it: the stream is already clear.
        assert!(state.store.cells("trips").unwrap() > 0);
        drop(state);
        assert!(matches!(app.ask(&count()), Err(AnswerError::NotReady)));
    }

    #[test]
    fn an_unfit_table_says_why() {
        for (drift, words) in [
            (Drift::Altered, "the table was altered or rewritten"),
            (
                Drift::Renamed,
                "a value of a column Straum reads was renamed",
            ),
            (
                Drift::OutOfLine,
                "a value of a column Straum reads is stored out of line",
            ),
        ] {
            let app = app();
            follow(&app);
            let error = app
                .write()
                .apply(&Commit {
                    lsn: Lsn(2),
                    committed: SystemTime::UNIX_EPOCH,
                    changes: vec![Change::Unfit {
                        table: id("trips"),
                        drift,
                    }],
                })
                .unwrap_err()
                .to_string();
            assert!(
                error.starts_with("a change no longer fits trips: "),
                "{error}"
            );
            assert!(error.contains(words), "{error}");
            if drift == Drift::OutOfLine {
                assert!(!error.contains("altered"), "{error}");
            }
        }
    }

    #[test]
    fn a_commit_that_fits_stays_readable() {
        let app = app();
        follow(&app);
        {
            let mut state = app.write();
            state
                .apply(&Commit {
                    lsn: Lsn(2),
                    committed: SystemTime::UNIX_EPOCH,
                    changes: vec![Change::Insert {
                        table: id("trips"),
                        row: vec![Datum::Int(0)],
                    }],
                })
                .unwrap();
            assert_eq!(state.applied, Some(Lsn(2)));
        }
        let answered = app.ask(&count()).unwrap();
        assert_eq!(answered.applied, Lsn(2));
        assert_eq!(answered.answer.rows[0].values[0], Value::Int(1));
    }

    /// A source whose server stands still: the WAL it reads never moves,
    /// and each commit it sends is empty.
    struct StandingStill;

    impl Source for StandingStill {
        fn open(&mut self, _spec: &Spec) -> Result<Opened, SourceError> {
            Ok(Opened {
                start: Lsn(1),
                at: SystemTime::UNIX_EPOCH,
            })
        }

        fn estimate(&mut self, _tables: &[Identifier]) -> Result<Estimate, SourceError> {
            Ok(Estimate {
                rows: Some(0),
                bytes: 0,
            })
        }

        fn load(
            &mut self,
            _tables: &[Identifier],
            _store: &mut Store,
            _counts: &LoadCounts,
        ) -> Result<(), SourceError> {
            Ok(())
        }

        fn next_commit(&mut self, _wait: Duration) -> Result<Option<Commit>, SourceError> {
            Ok(Some(Commit {
                lsn: Lsn(2),
                committed: SystemTime::UNIX_EPOCH,
                changes: Vec::new(),
            }))
        }

        fn wal(&mut self) -> Result<Wal, SourceError> {
            Ok(Wal {
                written: Lsn(1),
                applied: Lsn(1),
                restart: Lsn(1),
            })
        }
    }

    /// A save file that holds an empty store at LSN 200, and takes each
    /// write and delete.
    struct Kept;

    const ORIGIN: Origin = Origin {
        system: 1,
        timeline: 1,
        spec_hash: [1; 32],
        format: Store::FORMAT_FINGERPRINT,
        schema: [2; 32],
    };

    impl Saved for Kept {
        fn header(&mut self) -> Result<Option<Save>, SaveError> {
            Ok(Some(Save {
                lsn: Lsn(200),
                redo: Lsn(150),
                origin: ORIGIN,
                taken: None,
            }))
        }

        fn store(&mut self, spec: &Spec) -> Result<Store, SaveError> {
            Ok(Store::new(spec.clone()))
        }

        fn write(&mut self, _save: &Save, _store: &Store) -> Result<(), SaveError> {
            Ok(())
        }

        fn delete(&mut self) -> Result<(), SaveError> {
            Ok(())
        }
    }

    /// A save file of `origin` that counts the reads of its store, and
    /// the times that the writer drops the opened file.
    struct Counted(Origin, Arc<AtomicUsize>, Arc<AtomicUsize>);

    impl Saved for Counted {
        fn header(&mut self) -> Result<Option<Save>, SaveError> {
            Ok(Some(Save {
                lsn: Lsn(200),
                redo: Lsn(150),
                origin: self.0,
                taken: None,
            }))
        }

        fn store(&mut self, spec: &Spec) -> Result<Store, SaveError> {
            self.1.fetch_add(1, Ordering::SeqCst);
            Ok(Store::new(spec.clone()))
        }

        fn forget(&mut self) {
            self.2.fetch_add(1, Ordering::SeqCst);
        }

        fn write(&mut self, _save: &Save, _store: &Store) -> Result<(), SaveError> {
            Ok(())
        }

        fn delete(&mut self) -> Result<(), SaveError> {
            Ok(())
        }
    }

    /// A header that `decide` refuses never decodes the store.
    #[test]
    fn a_refused_header_never_reads_the_store() {
        let reads = Arc::new(AtomicUsize::new(0));
        let origin = Origin {
            timeline: 2,
            ..ORIGIN
        };
        let forgets = Arc::new(AtomicUsize::new(0));
        let saved = Counted(origin, reads.clone(), forgets.clone());
        let mut writer =
            Writer::new(app(), Behind { given: Lsn(200) }).saving(Box::new(saved), Duration::ZERO);
        assert!(matches!(writer.step().unwrap(), Step::Started(_)));
        assert_eq!(reads.load(Ordering::SeqCst), 0);
        assert_eq!(forgets.load(Ordering::SeqCst), 1);
    }

    /// A header that `decide` accepts reads the store once.
    #[test]
    fn an_accepted_header_reads_the_store_once() {
        let reads = Arc::new(AtomicUsize::new(0));
        let saved = Counted(ORIGIN, reads.clone(), Arc::default());
        let mut writer =
            Writer::new(app(), Behind { given: Lsn(200) }).saving(Box::new(saved), Duration::ZERO);
        assert_eq!(writer.step().unwrap(), Step::Resumed(Lsn(300)));
        assert_eq!(reads.load(Ordering::SeqCst), 1);
    }

    /// A resume whose stream gives its one commit, at 300, only after a
    /// wait: the server is at 300, and the stream reaches it only with
    /// that commit.
    struct Behind {
        given: Lsn,
    }

    impl Source for Behind {
        fn open(&mut self, spec: &Spec) -> Result<Opened, SourceError> {
            StandingStill.open(spec)
        }

        fn estimate(&mut self, tables: &[Identifier]) -> Result<Estimate, SourceError> {
            StandingStill.estimate(tables)
        }

        fn load(
            &mut self,
            tables: &[Identifier],
            store: &mut Store,
            counts: &LoadCounts,
        ) -> Result<(), SourceError> {
            StandingStill.load(tables, store, counts)
        }

        fn next_commit(&mut self, wait: Duration) -> Result<Option<Commit>, SourceError> {
            if wait.is_zero() {
                return Ok(None);
            }
            assert_ne!(
                self.given,
                Lsn(300),
                "resume waited {wait:?} after reaching target"
            );
            self.given = Lsn(300);
            Ok(Some(Commit {
                lsn: self.given,
                committed: SystemTime::UNIX_EPOCH,
                changes: Vec::new(),
            }))
        }

        fn wal(&mut self) -> Result<Wal, SourceError> {
            Ok(Wal {
                written: Lsn(300),
                applied: self.given,
                restart: Lsn(150),
            })
        }

        fn origin(&mut self, _spec: &Spec) -> Result<Origin, SourceError> {
            Ok(ORIGIN)
        }

        fn resume(&mut self, _spec: &Spec, _from: Lsn, _skip: Lsn) -> Result<(), SourceError> {
            Ok(())
        }
    }

    /// A resume waits for the stream until it reaches where the server
    /// stood, and asks stay not ready meanwhile.
    #[test]
    fn a_resume_waits_for_the_stream_to_reach_the_server() {
        let source = Behind { given: Lsn(200) };
        let mut writer = Writer::new(app(), source).saving(Box::new(Kept), Duration::ZERO);
        assert!(!writer.app().status().ready);
        assert_eq!(writer.step().unwrap(), Step::Resumed(Lsn(300)));
        assert_eq!(writer.app().status().applied, Some(Lsn(300)));
    }

    /// A source that cannot resume fails a start with a save file, and
    /// gives no redo point.
    #[test]
    fn a_source_without_a_resume_cannot_start_from_a_save_file() {
        let mut writer = Writer::new(app(), StandingStill).saving(Box::new(Kept), Duration::ZERO);
        let error = writer.step().unwrap_err().to_string();
        assert_eq!(error, "this source cannot resume from a save file");
        let spec = app().spec.as_ref().clone();
        let resumed = StandingStill.resume(&spec, Lsn(1), Lsn(2)).unwrap_err();
        assert_eq!(resumed.to_string(), error);
        assert_eq!(StandingStill.redo(Lsn(2)), None);
    }

    /// A source whose server never answers.
    struct Unreachable;

    impl Source for Unreachable {
        fn open(&mut self, _spec: &Spec) -> Result<Opened, SourceError> {
            Err("connection refused".into())
        }

        fn estimate(&mut self, _tables: &[Identifier]) -> Result<Estimate, SourceError> {
            Err("connection refused".into())
        }

        fn load(
            &mut self,
            _tables: &[Identifier],
            _store: &mut Store,
            _counts: &LoadCounts,
        ) -> Result<(), SourceError> {
            Err("connection refused".into())
        }

        fn next_commit(&mut self, _wait: Duration) -> Result<Option<Commit>, SourceError> {
            Err("connection refused".into())
        }

        fn wal(&mut self) -> Result<Wal, SourceError> {
            Err("connection refused".into())
        }
    }

    /// A source with a queue of commits, each of one insert into `trips`.
    /// It counts the readings of the WAL, and keeps the wait of each ask
    /// for a commit. An ask that finds the queue empty returns at once.
    struct Queued {
        commits: VecDeque<Commit>,
        /// Asks that find no commit before the queue hands one out.
        empty: usize,
        /// How long the next ask with a wait takes before its commit.
        pause: Duration,
        /// Delay on each zero-wait batch pull.
        per_commit: Duration,
        /// Fires once on the first zero-wait pull so a reader can wait on the lock.
        watch: Option<(App, mpsc::Sender<()>)>,
        asked: Vec<Duration>,
        readings: usize,
        /// How long each reading of the WAL takes.
        reading: Duration,
    }

    impl Queued {
        /// `count` commits at LSN 2 and on, each one second after the last.
        fn of(count: u64) -> Queued {
            let commits = (2..count + 2)
                .map(|lsn| Commit {
                    lsn: Lsn(lsn),
                    committed: SystemTime::UNIX_EPOCH + Duration::from_secs(lsn),
                    changes: vec![Change::Insert {
                        table: id("trips"),
                        row: vec![Datum::Int(0)],
                    }],
                })
                .collect();
            Queued {
                commits,
                empty: 0,
                pause: Duration::ZERO,
                per_commit: Duration::ZERO,
                watch: None,
                asked: Vec::new(),
                readings: 0,
                reading: Duration::ZERO,
            }
        }
    }

    impl Source for Queued {
        fn open(&mut self, spec: &Spec) -> Result<Opened, SourceError> {
            StandingStill.open(spec)
        }

        fn estimate(&mut self, tables: &[Identifier]) -> Result<Estimate, SourceError> {
            StandingStill.estimate(tables)
        }

        fn load(
            &mut self,
            tables: &[Identifier],
            store: &mut Store,
            counts: &LoadCounts,
        ) -> Result<(), SourceError> {
            StandingStill.load(tables, store, counts)
        }

        fn next_commit(&mut self, wait: Duration) -> Result<Option<Commit>, SourceError> {
            self.asked.push(wait);
            if self.empty > 0 {
                self.empty -= 1;
                return Ok(None);
            }
            if wait.is_zero() {
                if let Some((app, entered)) = self.watch.take() {
                    entered.send(()).unwrap();
                    let limit = Instant::now() + WAITING;
                    while !app.has_waiting_readers() && Instant::now() < limit {
                        thread::sleep(Duration::from_millis(1));
                    }
                }
                if !self.per_commit.is_zero() {
                    thread::sleep(self.per_commit);
                }
            } else {
                thread::sleep(mem::take(&mut self.pause));
            }
            Ok(self.commits.pop_front())
        }

        fn wal(&mut self) -> Result<Wal, SourceError> {
            self.readings += 1;
            thread::sleep(self.reading);
            StandingStill.wal()
        }
    }

    /// The writer applies every queued commit after one wait for the
    /// store's lock. Thus a long ask delays a batch, and not each commit.
    #[test]
    fn one_wait_for_the_lock_applies_every_queued_commit() {
        const QUEUED: u64 = 50;
        let app = app();
        let mut writer = Writer::new(app.clone(), Queued::of(QUEUED));
        assert_eq!(writer.step().unwrap(), Step::Started(Lsn(1)));
        let (held, holding) = mpsc::channel();
        let asker = {
            let app = app.clone();
            thread::spawn(move || {
                let guard = app.read();
                held.send(()).unwrap();
                thread::sleep(WAITING / 5);
                drop(guard);
            })
        };
        holding.recv().unwrap();
        let last = Lsn(QUEUED + 1);
        assert_eq!(writer.step().unwrap(), Step::Applied(last));
        asker.join().unwrap();

        let status = app.status();
        assert_eq!(status.applied, Some(last));
        assert_eq!(
            status.committed,
            Some(SystemTime::UNIX_EPOCH + Duration::from_secs(last.0))
        );
        assert_eq!(app.ask(&count()).unwrap().applied, last);
        // The interval began at the last reading. Closed one second after
        // that, its counts are its rates.
        let mut progress = app.progress();
        let applying = &mut progress.following.as_mut().unwrap().applying;
        applying.close(writer.wal_read_at + Duration::from_secs(1));
        let rate = applying.rate.unwrap();
        assert_eq!(rate.commits_per_second, QUEUED);
        assert_eq!(rate.changes_per_second, QUEUED);
    }

    /// With no commit queued, the writer waits for one up to the next
    /// reading of the WAL. It asks with a zero wait only after a commit.
    #[test]
    fn an_empty_queue_is_waited_for() {
        let mut source = Queued::of(1);
        source.empty = 1;
        let mut writer = Writer::new(app(), source);
        writer.step().unwrap();
        assert_eq!(writer.step().unwrap(), Step::Applied(Lsn(2)));
        let asked = &writer.source.asked;
        assert!(asked.len() <= 3, "{asked:?}");
        for wait in &asked[..2] {
            assert!(*wait > WAL_EVERY / 2, "{asked:?}");
        }
    }

    /// A reading of the WAL that falls due ends a batch: the reading
    /// never runs under the store's lock, so a long batch delays it at
    /// most one commit.
    #[test]
    fn a_due_reading_of_the_wal_ends_a_batch() {
        let mut source = Queued::of(3);
        source.pause = WAL_EVERY;
        let mut writer = Writer::new(app(), source);
        writer.step().unwrap();
        let readings = writer.source.readings;
        assert_eq!(writer.step().unwrap(), Step::Applied(Lsn(2)));
        assert_eq!(writer.source.readings, readings);
        assert_eq!(writer.step().unwrap(), Step::Applied(Lsn(4)));
        assert_eq!(writer.source.readings, readings + 1);
    }

    /// An ask that holds the store's lock past the due time of the WAL
    /// reading does not cut the batch. The wait for the lock is not time
    /// that the writer applies in. Thus a long ask delays a batch, and
    /// not each commit (ADR-0002).
    #[test]
    fn a_long_ask_delays_a_batch_and_not_each_commit() {
        const QUEUED: u64 = 50;
        let app = app();
        let mut writer = Writer::new(app.clone(), Queued::of(QUEUED));
        writer.step().unwrap();
        let (held, holding) = mpsc::channel();
        let asker = {
            let app = app.clone();
            thread::spawn(move || {
                let guard = app.read();
                held.send(()).unwrap();
                thread::sleep(WAL_EVERY + WAL_EVERY / 5);
                drop(guard);
            })
        };
        holding.recv().unwrap();
        assert_eq!(writer.step().unwrap(), Step::Applied(Lsn(QUEUED + 1)));
        asker.join().unwrap();
    }

    /// The next reading of the WAL falls due a second after the last one
    /// ends, not after it starts. Thus a reading slower than a second
    /// leaves time to apply a batch, and not only one commit.
    #[test]
    fn a_slow_reading_of_the_wal_leaves_time_for_a_batch() {
        const QUEUED: u64 = 5;
        let mut source = Queued::of(QUEUED);
        source.reading = WAL_EVERY + WAL_EVERY / 5;
        let mut writer = Writer::new(app(), source);
        writer.step().unwrap();
        let readings = writer.source.readings;
        assert_eq!(writer.step().unwrap(), Step::Applied(Lsn(QUEUED + 1)));
        assert_eq!(writer.source.readings, readings);
    }

    /// A writer that steps clean steps on; one that failed is done, and
    /// leaves its app not ready.
    #[test]
    fn a_failed_writer_leaves_its_app_not_ready() {
        let mut writer = Writer::new(app(), StandingStill);
        assert_eq!(writer.step().unwrap(), Step::Started(Lsn(1)));
        assert_eq!(writer.step().unwrap(), Step::Applied(Lsn(2)));
        assert_eq!(writer.step().unwrap(), Step::Applied(Lsn(2)));

        let mut failed = Writer::new(app(), Unreachable);
        assert_eq!(failed.step().unwrap_err().to_string(), "connection refused");
        assert!(!failed.app().status().ready);
        assert!(matches!(
            failed.app().ask(&count()),
            Err(AnswerError::NotReady)
        ));
    }

    #[test]
    #[should_panic(expected = "a writer that failed takes no more steps")]
    fn a_failed_writer_takes_no_more_steps() {
        let mut writer = Writer::new(app(), Unreachable);
        writer.step().unwrap_err();
        let _ = writer.step();
    }

    /// The writer's reading of the WAL and the status don't wait on the
    /// store's lock: a long ask holds it, and a writer that waited for it
    /// would hold back every ask after.
    #[test]
    fn a_reading_of_the_wal_and_the_status_wait_on_no_ask() {
        let app = app();
        let mut writer = Writer::new(app.clone(), StandingStill);
        assert_eq!(writer.step().unwrap(), Step::Started(Lsn(1)));
        let held = app.write();
        let (done, finished) = mpsc::channel();
        let reader = thread::spawn(move || {
            writer.take_wal_reading().unwrap();
            done.send(writer.app().status().ready).unwrap();
            writer
        });
        assert_eq!(finished.recv_timeout(WAITING), Ok(true));
        drop(held);
        let mut writer = reader.join().unwrap();
        assert_eq!(writer.step().unwrap(), Step::Applied(Lsn(2)));
        assert_eq!(app.status().applied, Some(Lsn(2)));
    }

    /// A reader calling `ask` during a stream of queued commits does not wait
    /// for `WAL_EVERY`: the writer yields its batch once a reader waits.
    #[test]
    fn a_waiting_reader_cuts_a_batch_short() {
        const QUEUED: u64 = 200;
        let app = app();
        let (entered, in_batch) = mpsc::channel();
        let mut source = Queued::of(QUEUED);
        source.per_commit = Duration::from_millis(5);
        source.watch = Some((app.clone(), entered));
        let mut writer = Writer::new(app.clone(), source);
        writer.step().unwrap();

        let reader_app = app.clone();
        let reader = thread::spawn(move || {
            in_batch.recv().unwrap();
            let started = Instant::now();
            let answered = reader_app.ask(&count()).unwrap();
            (answered.applied, started.elapsed())
        });

        let step = writer.step().unwrap();
        let (reader_applied, elapsed) = reader.join().unwrap();
        assert!(elapsed < WAL_EVERY / 2, "reader waited {elapsed:?}");
        assert!(
            matches!(step, Step::Applied(end) if end < Lsn(QUEUED + 1) && reader_applied >= end),
            "expected early yield before {}, got {step:?} (reader saw {reader_applied})",
            Lsn(QUEUED + 1),
        );
    }

    /// Without a waiting reader, a long batch still applies multiple commits
    /// and yields once `APPLY_BUDGET` expires rather than running for `WAL_EVERY`.
    #[test]
    fn a_long_batch_yields_after_the_apply_budget() {
        const QUEUED: u64 = 40;
        let mut source = Queued::of(QUEUED);
        source.per_commit = Duration::from_millis(2);
        let mut writer = Writer::new(app(), source);
        writer.step().unwrap();
        let step = writer.step().unwrap();
        assert!(
            matches!(step, Step::Applied(end) if end > Lsn(2) && end < Lsn(QUEUED + 1)),
            "expected batch > 1 commit and yield after APPLY_BUDGET, got {step:?}",
        );
    }

    fn retention_spec() -> Spec {
        straum_notation::parse(
            "CREATE VIEW trips AS
             SELECT buckets(t.at, keep('1 hour', '1 day'), '1 day') AS bucket,
                    count(*) AS trips
             FROM public.trips AS t
             GROUP BY 1;",
        )
        .unwrap()
    }

    fn commit_at(lsn: u64, seconds: u64) -> Commit {
        Commit {
            lsn: Lsn(lsn),
            committed: SystemTime::UNIX_EPOCH + Duration::from_secs(seconds),
            changes: Vec::new(),
        }
    }

    /// `apply_commit` skips `store.advance` on duplicate or earlier timestamps
    /// and advances only when a commit moves past `last_advanced`.
    #[test]
    fn apply_commit_skips_redundant_advance_and_advances_on_newer_timestamp() {
        const DAY: u64 = 86_400;
        let mut store = Store::new(retention_spec());
        // Seed `last_advanced` ahead of the store to prove <= skips `store.advance`.
        let mut last_advanced = Some(100 * i64::try_from(DAY).unwrap());
        apply_commit(&mut store, &mut last_advanced, &commit_at(1, 10 * DAY)).unwrap();
        assert_eq!(store.horizons("trips").unwrap()[0].kept_from, None);
        apply_commit(&mut store, &mut last_advanced, &commit_at(2, 100 * DAY)).unwrap();
        assert_eq!(store.horizons("trips").unwrap()[0].kept_from, None);
        // Newer timestamp advances the horizon and updates `last_advanced`.
        apply_commit(&mut store, &mut last_advanced, &commit_at(3, 101 * DAY)).unwrap();
        assert_eq!(last_advanced, Some(101 * i64::try_from(DAY).unwrap()));
        assert_eq!(
            store.horizons("trips").unwrap()[0].kept_from,
            Some(100 * i64::try_from(DAY).unwrap())
        );

        // Normal monotonic sequence from None.
        let mut fresh = Store::new(retention_spec());
        let mut fresh_advanced = None;
        apply_commit(&mut fresh, &mut fresh_advanced, &commit_at(1, 10 * DAY)).unwrap();
        assert_eq!(fresh_advanced, Some(10 * i64::try_from(DAY).unwrap()));
        assert_eq!(
            fresh.horizons("trips").unwrap()[0].kept_from,
            Some(9 * i64::try_from(DAY).unwrap())
        );
        apply_commit(&mut fresh, &mut fresh_advanced, &commit_at(2, 10 * DAY)).unwrap();
        apply_commit(&mut fresh, &mut fresh_advanced, &commit_at(3, 5 * DAY)).unwrap();
        assert_eq!(fresh_advanced, Some(10 * i64::try_from(DAY).unwrap()));
        apply_commit(&mut fresh, &mut fresh_advanced, &commit_at(4, 12 * DAY)).unwrap();
        assert_eq!(fresh_advanced, Some(12 * i64::try_from(DAY).unwrap()));
        assert_eq!(
            fresh.horizons("trips").unwrap()[0].kept_from,
            Some(11 * i64::try_from(DAY).unwrap())
        );
    }

    /// `Writer::resume` becomes ready promptly once `applied >= target`
    /// without waiting out a full `WAL_EVERY` interval.
    #[test]
    fn a_resume_finishes_promptly_once_applied_reaches_target() {
        let source = Behind { given: Lsn(200) };
        let mut writer = Writer::new(app(), source).saving(Box::new(Kept), Duration::ZERO);
        let started = Instant::now();
        assert_eq!(writer.step().unwrap(), Step::Resumed(Lsn(300)));
        let elapsed = started.elapsed();
        assert!(elapsed < WAL_EVERY / 2, "resume stalled for {elapsed:?}");
        assert_eq!(writer.app().applied(), Some(Lsn(300)));
    }
}
