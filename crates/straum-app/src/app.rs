//! The read side of Straum: one store, kept up to date by the `Writer`,
//! and read by asks through `App`. An ask takes the store's lock for
//! reading and answers from it, with how fresh the answer is. The
//! writer's progress, and so the status, go behind a lock of their own,
//! so they never wait on an ask.

use std::collections::VecDeque;
use std::fmt;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::{Duration, Instant, SystemTime};

use straum_domain::{Answer, Ask, AskError, Cut, Spec, Store, Touched, Window, WindowAnswer};

use crate::lag::Lag;
use crate::loading::Loading;
use crate::memory::{Memory, MemoryReadings};
use crate::rate::{Applying, Rate};
use crate::source::{LoadCounts, Lsn, Wal};

/// The store may be half updated, so nothing reads it again.
const POISONED: &str = "the writer panicked while it held the store";

const PROGRESS_POISONED: &str = "a thread panicked while it held the writer's progress";

/// The store's lock is taken before the progress's, never after, so
/// while an ask holds the store with a stream applied the progress
/// follows that stream.
const FOLLOWING: &str = "the progress follows a stream while the store has one applied";

/// `State::touched` keeps what each of this many last commits touched. An
/// ask since an older commit runs in full.
const TOUCHED_COMMITS: usize = 1_024;

/// How far behind the server Straum may fall.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Past this, Straum is not ready, though asks still answer.
    pub max_lag: Duration,
    /// Bytes of WAL the server may keep for Straum's slot. Past this,
    /// Straum stops, so a Straum that can't keep up doesn't fill the
    /// server's disk.
    pub max_retained_wal: u64,
    /// Bytes of commits the stream may hold while the tables load, and
    /// bytes of rows one transaction may hold. The source stops past it;
    /// the status shows how close the load is.
    pub max_stream_memory: usize,
    /// Rows one dim may hold. Straum keeps every row of a dim in memory,
    /// so a load of a dim past this stops Straum instead of filling its
    /// memory.
    pub max_dim_rows: usize,
}

/// Values that asks and status checks read without taking the store or
/// progress lock.
struct Live {
    /// Readers waiting for the store's read lock, so the writer can yield
    /// between commits instead of holding a long batch.
    waiting_readers: AtomicUsize,
    /// `true` while a stream is applied.
    has_applied: AtomicBool,
    /// Last applied LSN, valid when `has_applied` is `true`.
    applied_lsn: AtomicU64,
    /// Reference point for `caught_up_nanos`.
    epoch: Instant,
    /// `true` while a stream has a lag bound.
    has_caught_up: AtomicBool,
    /// Nanoseconds after `epoch` when Straum was last known to be caught up.
    /// Negative for a time before `epoch`.
    caught_up_nanos: AtomicI64,
}

impl Live {
    fn new() -> Live {
        Live {
            waiting_readers: AtomicUsize::new(0),
            has_applied: AtomicBool::new(false),
            applied_lsn: AtomicU64::new(0),
            epoch: Instant::now(),
            has_caught_up: AtomicBool::new(false),
            caught_up_nanos: AtomicI64::new(0),
        }
    }

    fn applied(&self) -> Option<Lsn> {
        if !self.has_applied.load(Ordering::Acquire) {
            return None;
        }
        Some(Lsn(self.applied_lsn.load(Ordering::Acquire)))
    }

    fn caught_up(&self) -> Option<Instant> {
        if !self.has_caught_up.load(Ordering::Acquire) {
            return None;
        }
        let nanos = self.caught_up_nanos.load(Ordering::Acquire);
        let offset = Duration::from_nanos(nanos.unsigned_abs());
        // A negative offset is a save older than the process.
        let at = if nanos < 0 {
            self.epoch.checked_sub(offset)
        } else {
            self.epoch.checked_add(offset)
        };
        Some(at.unwrap_or(self.epoch))
    }

    fn set_applied(&self, lsn: Lsn) {
        self.applied_lsn.store(lsn.0, Ordering::Release);
        self.has_applied.store(true, Ordering::Release);
    }

    fn set_caught_up(&self, lag: &Lag) {
        let now = Instant::now();
        let behind = lag.behind(now);
        let since_epoch = now.saturating_duration_since(self.epoch);
        let offset = i128::try_from(since_epoch.as_nanos()).unwrap_or(i128::MAX)
            - i128::try_from(behind.as_nanos()).unwrap_or(i128::MAX);
        let nanos = i64::try_from(offset).unwrap_or(if offset < 0 { i64::MIN } else { i64::MAX });
        self.caught_up_nanos.store(nanos, Ordering::Release);
        self.has_caught_up.store(true, Ordering::Release);
    }

    fn clear(&self) {
        self.has_applied.store(false, Ordering::Release);
        self.has_caught_up.store(false, Ordering::Release);
    }
}

/// Decrements `waiting_readers` once the read lock is acquired or on unwind.
// Borrows the counter so each read avoids an `Arc` clone.
struct WaitingReader<'a>(&'a AtomicUsize);

impl Drop for WaitingReader<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Release);
    }
}

/// The store as the writer last left it, for asks. Clones share it.
#[derive(Clone)]
pub struct App {
    state: Arc<RwLock<State>>,
    /// Behind a lock of its own, so the status and the writer's readings
    /// of the WAL never wait on the store's: a long ask holds it for
    /// reading, and a writer waiting for it holds back every new reader.
    progress: Arc<Mutex<Progress>>,
    /// Lock-free mirror of applied LSN, caught-up time, and waiting readers.
    live: Arc<Live>,
    /// What the table loading now has read, counted by the source while
    /// the writer waits on it, so read without a lock.
    pub(crate) counts: Arc<LoadCounts>,
    /// The store's spec, which never changes, read without its lock.
    pub(crate) spec: Arc<Spec>,
    pub(crate) limits: Limits,
    /// The binary's memory watch records here; the status reads it.
    memory: MemoryReadings,
}

/// Behind the store's lock: the store, and the commit it holds up to.
pub(crate) struct State {
    pub(crate) store: Store,
    /// Every commit up to here is in the store. `None` until every table
    /// is loaded, and again after a failure.
    pub(crate) applied: Option<Lsn>,
    /// What each commit after `floor` touched, oldest first: the last
    /// [`TOUCHED_COMMITS`] at most. It holds no rows and no values.
    pub(crate) touched: VecDeque<Touches>,
    /// `touched` holds every commit after this one, up to `applied`.
    pub(crate) floor: Lsn,
    /// Last Unix second passed to [`Store::advance`], so duplicate or
    /// earlier commit timestamps skip redundant horizon checks.
    pub(crate) last_advanced: Option<i64>,
}

/// What one commit touched of each view.
#[derive(Debug)]
pub(crate) struct Touches {
    lsn: Lsn,
    views: Vec<Touched>,
}

impl State {
    /// Keeps what the commit at `lsn` touched, and returns the oldest
    /// commit forgotten past [`TOUCHED_COMMITS`] so the caller can drop it
    /// outside the store's write lock.
    pub(crate) fn remember(&mut self, lsn: Lsn) -> Option<Touches> {
        let evicted = if self.touched.len() == TOUCHED_COMMITS {
            self.touched.pop_front()
        } else {
            None
        };
        if let Some(oldest) = &evicted {
            self.floor = oldest.lsn;
        }
        let views = self.store.take_touched();
        self.touched.push_back(Touches { lsn, views });
        evicted
    }

    /// The spans of `ask` that commits after `since`, up to `applied`,
    /// touched, as [`Store::spans`] gives them. `None` when `touched` can
    /// lack such a commit.
    fn spans(&self, ask: &Ask, since: Lsn, applied: Lsn) -> Option<Vec<Range<i64>>> {
        if since < self.floor || since > applied {
            return None;
        }
        let start = self.touched.partition_point(|entry| entry.lsn <= since);
        let mut commits = Vec::with_capacity(self.touched.len() - start);
        for commit in self.touched.range(start..) {
            commits.push(commit.views.as_slice());
        }
        self.store.spans(&commits, ask)
    }
}

/// What the writer did, beside the store.
pub(crate) struct Progress {
    /// `None` until every table is loaded, and again after a failure.
    pub(crate) following: Option<Following>,
    /// The table loading now. `None` before the first and once every
    /// table is loaded or the load failed.
    pub(crate) loading: Option<Loading>,
    /// When the last save of the store worked. `None` when saves are off
    /// or none worked yet.
    pub(crate) last_save: Option<SystemTime>,
    /// Why the last save failed, and when. A good save clears it.
    pub(crate) save_error: Option<(String, SystemTime)>,
}

/// Where a stream with every table loaded stands.
#[derive(Debug)]
pub(crate) struct Following {
    /// Every commit up to here is applied.
    pub(crate) applied: Lsn,
    /// When the commit at `applied` committed. `None` when `applied` is
    /// where the stream started, and always in the reload mode.
    pub(crate) committed: Option<SystemTime>,
    /// How far behind the server the stream is.
    pub(crate) lag: Lag,
    /// The last reading of the server's WAL.
    pub(crate) wal: Wal,
    /// What the writer applied since that reading, and how fast it
    /// applied before it.
    pub(crate) applying: Applying,
}

/// An ask's answer, and how fresh it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answered {
    pub answer: Answer,
    /// Where the answer's rows lie among all it has: every one, unless
    /// asked for a window of them.
    pub cut: Cut,
    /// The answer reflects every commit up to here and none after.
    pub applied: Lsn,
    /// Every commit made before this, by Straum's clock, is in the answer:
    /// when Straum was last known to have applied all the WAL there
    /// was. Unlike the time of the commit at `applied`, it moves on while
    /// the database is idle.
    pub as_of: SystemTime,
}

/// What [`App::ask_since`] gives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Since {
    /// No commit after the LSN given touched what the ask reads. So the
    /// answer at this applied LSN is the answer at that LSN.
    Same(Lsn),
    /// Commits after the LSN given touched only the rows whose time is in
    /// `spans`. `part` holds these rows of the answer, sorted by row key.
    /// Each other row is as it was at that LSN.
    Part {
        part: Answered,
        spans: Vec<Range<i64>>,
    },
    /// The answer, as [`App::ask_window`] gives it.
    Whole(Answered),
}

/// What [`App::status`] reports, read at one moment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    /// Every table is loaded, and Straum is at most [`Limits::max_lag`]
    /// behind the server.
    pub ready: bool,
    /// Every commit up to here is applied. `None` until every table is
    /// loaded, and again after a failure.
    pub applied: Option<Lsn>,
    /// When the commit at `applied` committed. `None` when `applied` is
    /// where the stream started, and always in the reload mode.
    pub committed: Option<SystemTime>,
    /// As [`Answered::as_of`]. `None` until every table is loaded.
    pub as_of: Option<SystemTime>,
    /// The time since Straum was last known to have applied all
    /// the WAL there was. `None` until every table is loaded.
    pub lag: Option<Duration>,
    /// The last reading of the server's WAL, while a stream runs.
    pub wal: Option<Wal>,
    /// How fast the writer applied between the last two readings of the
    /// server's WAL. `None` until a second reading after the load.
    pub applying: Option<Rate>,
    /// How far the load is, while a table loads.
    pub loading: Option<Loading>,
    /// The last reading of resident memory; `None` when nothing watches
    /// it.
    pub memory: Option<Memory>,
    /// When the last save of the store worked. `None` when saves are
    /// off or none worked yet.
    pub last_save: Option<SystemTime>,
    /// Why the last save failed. `None` when saves are off, or when the
    /// last save worked. A failed save leaves Straum ready.
    pub save_error: Option<String>,
    /// When the last save failed. `None` when `save_error` is `None`.
    pub save_error_at: Option<SystemTime>,
    pub limits: Limits,
}

impl App {
    /// An empty store that answers not ready until a [`Writer`](crate::Writer) has loaded
    /// it.
    pub fn new(spec: Spec, limits: Limits) -> App {
        App {
            spec: Arc::new(spec.clone()),
            state: Arc::new(RwLock::new(State {
                store: Store::new(spec),
                applied: None,
                touched: VecDeque::with_capacity(TOUCHED_COMMITS),
                floor: Lsn(0),
                last_advanced: None,
            })),
            progress: Arc::new(Mutex::new(Progress {
                last_save: None,
                save_error: None,
                following: None,
                loading: None,
            })),
            live: Arc::new(Live::new()),
            counts: Arc::new(LoadCounts::default()),
            limits,
            memory: MemoryReadings::default(),
        }
    }

    /// Where a memory watch records its readings for the status.
    pub fn memory_readings(&self) -> MemoryReadings {
        self.memory.clone()
    }

    /// Answers once every table is loaded, building only the rows `window`
    /// shows. An ask with HAVING stops with `AskError::GroupsPastBytes` when
    /// `hold`, which it calls with the bytes of its partials as they grow,
    /// says no.
    pub fn ask_window_within(
        &self,
        ask: &Ask,
        window: Window,
        hold: &mut dyn FnMut(usize) -> bool,
    ) -> Result<Answered, AnswerError> {
        // An ask the spec refuses is refused without taking the store's
        // lock, and even while loading; only a load knows the types the
        // store checks.
        self.spec.check_ask(ask).map_err(AnswerError::Invalid)?;
        self.answer_checked(&self.read(), ask, Some(window), hold)
    }

    /// As [`App::ask_window_within`], unless commits after `since` touched
    /// only some buckets of what the ask reads. With no bucket touched, the
    /// answer is the one at `since`, and no cell is read. Else an ask by
    /// the time with both ends reads only the spans of those buckets. An
    /// error or a window that cuts their rows reads the whole ask. One
    /// lock holds the store, the applied LSN and what each commit
    /// touched, so they agree. The `hold` is that of
    /// [`App::ask_window_within`].
    pub fn ask_since_within(
        &self,
        ask: &Ask,
        window: Window,
        since: Lsn,
        hold: &mut dyn FnMut(usize) -> bool,
    ) -> Result<Since, AnswerError> {
        self.spec.check_ask(ask).map_err(AnswerError::Invalid)?;
        let state = self.read();
        let applied = state.applied.ok_or(AnswerError::NotReady)?;
        if let Some(spans) = state.spans(ask, since, applied) {
            if spans.is_empty() {
                return Ok(Since::Same(applied));
            }
            if let Ok(read) = state
                .store
                .ask_spans_within(ask, &spans, Some(window), &mut *hold)
                && read.cut.count == read.cut.total
            {
                let part = self.answered(read, applied);
                return Ok(Since::Part { part, spans });
            }
        }
        self.answer_checked(&state, ask, Some(window), hold)
            .map(Since::Whole)
    }

    /// As [`App::ask_window_within`], from the store that `state` holds.
    pub(crate) fn answer_in(
        &self,
        state: &State,
        ask: &Ask,
        window: Option<Window>,
    ) -> Result<Answered, AnswerError> {
        self.spec.check_ask(ask).map_err(AnswerError::Invalid)?;
        self.answer_checked(state, ask, window, &mut |_| true)
    }

    /// Answers `ask` from `state` once the spec has accepted it.
    fn answer_checked(
        &self,
        state: &State,
        ask: &Ask,
        window: Option<Window>,
        hold: &mut dyn FnMut(usize) -> bool,
    ) -> Result<Answered, AnswerError> {
        let applied = state.applied.ok_or(AnswerError::NotReady)?;
        let read = (state.store)
            .ask_window_within(ask, window, hold)
            .map_err(AnswerError::Invalid)?;
        Ok(self.answered(read, applied))
    }

    /// `read`, which the store gave at `applied`, and how fresh it is.
    fn answered(&self, read: WindowAnswer, applied: Lsn) -> Answered {
        // Straum never counts as applied what the store lacks, so the time
        // the progress was last caught up is never ahead of the answer.
        let caught_up = self.live.caught_up().expect(FOLLOWING);
        let since = Instant::now().saturating_duration_since(caught_up);
        let as_of = time_ago(since);
        Answered {
            answer: read.answer,
            cut: read.cut,
            applied,
            as_of,
        }
    }

    /// How Straum stands now: loaded or not, how far behind.
    pub fn status(&self) -> Status {
        let progress = self.progress();
        let Some(following) = &progress.following else {
            return Status {
                ready: false,
                applied: None,
                committed: None,
                as_of: None,
                lag: None,
                wal: None,
                applying: None,
                loading: self.loading(progress.loading.as_ref()),
                last_save: progress.last_save,
                save_error: progress.save_error.as_ref().map(|(text, _)| text.clone()),
                save_error_at: progress.save_error.as_ref().map(|(_, at)| *at),
                memory: self.memory.last(),
                limits: self.limits,
            };
        };
        let lag = following.lag.behind(Instant::now());
        Status {
            ready: lag <= self.limits.max_lag,
            applied: Some(following.applied),
            committed: following.committed,
            as_of: Some(following.as_of()),
            lag: Some(lag),
            wal: Some(following.wal),
            applying: following.applying.rate,
            last_save: progress.last_save,
            save_error: progress.save_error.as_ref().map(|(text, _)| text.clone()),
            save_error_at: progress.save_error.as_ref().map(|(_, at)| *at),
            loading: None,
            memory: self.memory.last(),
            limits: self.limits,
        }
    }

    /// Every commit up to here is applied, as [`Status::applied`]. It
    /// takes no lock, so neither an ask nor a progress update delays it.
    pub fn applied(&self) -> Option<Lsn> {
        self.live.applied()
    }

    /// `loading` with what the source has counted of it so far.
    fn loading(&self, loading: Option<&Loading>) -> Option<Loading> {
        let loading = loading?;
        Some(Loading {
            rows_read: self.counts.rows.load(Ordering::Relaxed),
            held_bytes: self.counts.held_bytes.load(Ordering::Relaxed),
            max_stream_memory: self.limits.max_stream_memory,
            ..loading.clone()
        })
    }

    pub(crate) fn read(&self) -> RwLockReadGuard<'_, State> {
        self.live.waiting_readers.fetch_add(1, Ordering::AcqRel);
        let waiting = WaitingReader(&self.live.waiting_readers);
        let guard = self.state.read().expect(POISONED);
        drop(waiting);
        guard
    }

    /// Whether at least one reader is waiting for the store's read lock.
    pub(crate) fn has_waiting_readers(&self) -> bool {
        self.live.waiting_readers.load(Ordering::Acquire) > 0
    }

    pub(crate) fn publish_applied(&self, lsn: Lsn) {
        self.live.set_applied(lsn);
    }

    pub(crate) fn publish_caught_up(&self, lag: &Lag) {
        self.live.set_caught_up(lag);
    }

    pub(crate) fn clear_live(&self) {
        self.live.clear();
    }

    pub(crate) fn write(&self) -> RwLockWriteGuard<'_, State> {
        self.state.write().expect(POISONED)
    }

    pub(crate) fn progress(&self) -> MutexGuard<'_, Progress> {
        self.progress.lock().expect(PROGRESS_POISONED)
    }
}

/// The time `since` ago. A clock set before 1970 gets the earliest time
/// there is, which is still true.
fn time_ago(since: Duration) -> SystemTime {
    SystemTime::now()
        .checked_sub(since)
        .unwrap_or(SystemTime::UNIX_EPOCH)
}

impl Following {
    /// As [`Answered::as_of`].
    fn as_of(&self) -> SystemTime {
        let since = self.lag.behind(Instant::now());
        time_ago(since)
    }
}

/// Why an ask got no answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AnswerError {
    /// The tables are loading.
    NotReady,
    Invalid(Vec<AskError>),
}

impl fmt::Display for AnswerError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AnswerError::NotReady => formatter.write_str("not ready"),
            // Their words name Straum SQL, so the adapter that knows it
            // says each (ADR-0002).
            AnswerError::Invalid(errors) => {
                write!(formatter, "errors in the ask: {}", errors.len())
            }
        }
    }
}

impl std::error::Error for AnswerError {}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::mpsc;
    use std::thread;
    use std::time::{Duration, Instant, SystemTime};

    use straum_domain::{Ask, AskError, Cut, Identifier, Instead, Start, Window};

    use super::{AnswerError, Answered, App, Following, Limits, Lsn, Wal};
    use crate::lag::Lag;
    use crate::rate::Applying;

    pub(crate) fn id(name: &str) -> Identifier {
        Identifier::new(name).unwrap()
    }

    const BYTES_PER_GIB: u64 = 1 << 30;

    #[test]
    fn answer_error_display() {
        assert_eq!(AnswerError::NotReady.to_string(), "not ready");
        let invalid = AnswerError::Invalid(vec![
            AskError::UnknownMeasure {
                name: id("nope"),
                instead: Instead::Every(vec![]),
            },
            AskError::NoMeasures,
        ]);
        // Each error's words name Straum SQL, so straum-notation says them.
        assert_eq!(invalid.to_string(), "errors in the ask: 2");
    }

    fn spec() -> straum_domain::Spec {
        straum_notation::parse(
            "CREATE VIEW trips AS
             SELECT buckets(t.at, '1 hour') AS bucket,
                    count(*) AS trips
             FROM public.trips AS t
             GROUP BY 1;",
        )
        .unwrap()
    }

    pub(crate) fn app() -> App {
        App::new(
            spec(),
            Limits {
                max_lag: std::time::Duration::from_secs(30),
                max_retained_wal: 4 * BYTES_PER_GIB,
                max_stream_memory: 1 << 30,
                max_dim_rows: 5_000_000,
            },
        )
    }

    pub(crate) fn follow(app: &App) {
        follow_at(app, Lsn(1));
    }

    pub(crate) fn count() -> Ask {
        Ask {
            view: id("trips"),
            measures: vec![id("trips")],
            keys: Vec::new(),
            filter: Vec::new(),
            having: Vec::new(),
            from: Some(0),
            to: Some(3_600),
            bounded: None,
            bound_zone: straum_domain::BoundZone::Utc,
        }
    }

    /// `App::ask_window_within` over every row, with no limit on the
    /// bytes of partials, as most tests ask.
    pub(crate) trait AskEveryRow {
        fn ask(&self, ask: &Ask) -> Result<Answered, AnswerError>;
    }

    impl AskEveryRow for App {
        fn ask(&self, ask: &Ask) -> Result<Answered, AnswerError> {
            let every_row = Window {
                start: Start::FromFirst(0),
                count: usize::MAX,
            };
            self.ask_window_within(ask, every_row, &mut |_| true)
        }
    }

    /// How long a call here may take before it counts as waiting on the
    /// store's lock.
    pub(crate) const WAITING: Duration = Duration::from_millis(500);

    /// An ask does wait on the store's lock: the writer holds it to apply.
    #[test]
    fn an_ask_waits_while_the_writer_holds_the_store() {
        let app = app();
        follow(&app);
        let held = app.write();
        let (done, finished) = mpsc::channel();
        let asking = app.clone();
        let reader = thread::spawn(move || {
            done.send(asking.ask(&count()).is_ok()).unwrap();
        });
        assert!(finished.recv_timeout(WAITING).is_err());
        assert!(app.has_waiting_readers());
        drop(held);
        assert_eq!(finished.recv_timeout(WAITING * 4), Ok(true));
        reader.join().unwrap();
        assert!(!app.has_waiting_readers());
    }

    /// The applied LSN does not wait for the store's lock, and is none
    /// until every table is loaded.
    #[test]
    fn the_applied_lsn_does_not_wait_while_the_writer_holds_the_store() {
        let app = app();
        assert_eq!(app.applied(), None);
        follow(&app);
        let held = app.write();
        let (done, finished) = mpsc::channel();
        let reading = app.clone();
        let reader = thread::spawn(move || {
            done.send(reading.applied()).unwrap();
        });
        assert_eq!(finished.recv_timeout(WAITING), Ok(Some(Lsn(1))));
        drop(held);
        reader.join().unwrap();
    }

    /// A window of the answer builds its rows and says where they lie.
    #[test]
    fn a_window_of_an_answer_says_where_its_rows_lie() {
        let app = app();
        follow(&app);
        let window = Window {
            start: Start::FromLast(5),
            count: 1,
        };
        let answered = app
            .ask_window_within(&count(), window, &mut |_| true)
            .unwrap();
        assert_eq!(answered.answer.rows.len(), 1);
        let cut = Cut {
            first: 0,
            count: 1,
            total: 1,
        };
        assert_eq!(answered.cut, cut);
        assert_eq!(app.ask(&count()).unwrap().cut, Cut::whole(1));
    }

    fn time_apart(first: SystemTime, second: SystemTime) -> Duration {
        (first.duration_since(second)).unwrap_or_else(|earlier| earlier.duration())
    }

    fn one_span(start: i64, end: i64) -> Vec<super::Range<i64>> {
        vec![super::Range { start, end }]
    }

    fn follow_at(app: &App, lsn: Lsn) {
        let mut state = app.write();
        state.applied = Some(lsn);
        let lag = Lag::new(Instant::now());
        app.publish_applied(lsn);
        app.publish_caught_up(&lag);
        app.progress().following = Some(Following {
            applied: lsn,
            committed: None,
            lag,
            wal: Wal {
                written: lsn,
                applied: lsn,
                restart: lsn,
            },
            applying: Applying::starting(Instant::now()),
        });
    }

    /// `App::applied()` and `App::answered()` take zero mutexes, handle LSN 0,
    /// and match `status()` before and after lag updates and clear.
    #[test]
    fn lock_free_applied_and_answered_match_status_without_taking_progress_lock() {
        let app = app();
        assert_eq!(app.applied(), None);
        assert_eq!(app.live.caught_up(), None);

        // LSN 0 is valid and must not be confused with None.
        follow_at(&app, Lsn(0));
        assert_eq!(app.applied(), Some(Lsn(0)));

        // Holding the progress mutex must not block applied() or ask()/answered().
        let progress_guard = app.progress();
        assert_eq!(app.applied(), Some(Lsn(0)));
        let answered = app.ask(&count()).unwrap();
        assert_eq!(answered.applied, Lsn(0));
        drop(progress_guard);

        let status = app.status();
        assert_eq!(status.applied, Some(Lsn(0)));
        assert!(time_apart(answered.as_of, status.as_of.unwrap()) < Duration::from_millis(20));

        // Advance WAL caught-up time and applied LSN, verify parity again.
        thread::sleep(Duration::from_millis(30));
        {
            let mut state = app.write();
            state.applied = Some(Lsn(42));
            app.publish_applied(Lsn(42));
            let mut progress = app.progress();
            let following = progress.following.as_mut().unwrap();
            let wal = Wal {
                written: Lsn(42),
                applied: Lsn(42),
                restart: Lsn(42),
            };
            following.applied = Lsn(42);
            following.lag.read(&wal, Instant::now());
            app.publish_caught_up(&following.lag);
        }
        let after = app.ask(&count()).unwrap();
        let status_after = app.status();
        assert_eq!(app.applied(), Some(Lsn(42)));
        assert_eq!(after.applied, Lsn(42));
        assert!(after.as_of >= answered.as_of);
        assert!(time_apart(after.as_of, status_after.as_of.unwrap()) < Duration::from_millis(20));

        app.clear_live();
        assert_eq!(app.applied(), None);
        assert_eq!(app.live.caught_up(), None);
    }

    /// An ask rejected by the spec fails before acquiring the store's lock.
    #[test]
    fn invalid_ask_fails_without_taking_the_store_lock() {
        let app = app();
        follow(&app);
        let bad = Ask {
            view: id("missing_view"),
            ..count()
        };
        let window = Window {
            start: Start::FromFirst(0),
            count: 10,
        };
        let held = app.write();
        assert!(matches!(app.ask(&bad), Err(super::AnswerError::Invalid(_))));
        assert!(matches!(
            app.ask_window_within(&bad, window, &mut |_| true),
            Err(super::AnswerError::Invalid(_))
        ));
        assert!(matches!(
            app.ask_since_within(&bad, window, Lsn(1), &mut |_| true),
            Err(super::AnswerError::Invalid(_))
        ));
        drop(held);
    }

    /// `State::spans` handles `since == applied`, exact `partition_point`
    /// boundaries, and `State::remember` returns evicted touches.
    #[test]
    fn state_spans_handles_all_boundaries_and_remember_evicts() {
        use straum_domain::{AskKey, Datum};

        let app = app();
        let by_bucket = Ask {
            view: id("trips"),
            measures: vec![id("trips")],
            keys: vec![AskKey::Key(id("bucket"))],
            filter: Vec::new(),
            having: Vec::new(),
            from: Some(0),
            to: Some(20_000),
            bounded: None,
            bound_zone: straum_domain::BoundZone::Utc,
        };
        let mut state = app.write();
        state.floor = Lsn(5);
        for (index, lsn) in [10_u64, 20, 30, 40].into_iter().enumerate() {
            let hour = i64::try_from(index + 1).unwrap() * 3_600;
            state.store.add_row("trips", &[Datum::Int(hour)]).unwrap();
            assert!(state.remember(Lsn(lsn)).is_none());
        }
        let applied = Lsn(40);
        state.applied = Some(applied);

        let empty_range = Ask {
            from: Some(3_600),
            to: Some(3_600),
            ..by_bucket.clone()
        };
        assert_eq!(state.spans(&empty_range, Lsn(40), applied), None);

        let cases = [
            (Lsn(4), None),
            (Lsn(41), None),
            (Lsn(5), Some(one_span(3_600, 18_000))),
            (Lsn(10), Some(one_span(7_200, 18_000))),
            (Lsn(15), Some(one_span(7_200, 18_000))),
            (Lsn(20), Some(one_span(10_800, 18_000))),
            (Lsn(25), Some(one_span(10_800, 18_000))),
            (Lsn(30), Some(one_span(14_400, 18_000))),
            (Lsn(35), Some(one_span(14_400, 18_000))),
            (Lsn(40), Some(Vec::new())),
        ];
        for (since, expected) in cases {
            assert_eq!(state.spans(&by_bucket, since, applied), expected, "{since}");
        }

        for extra in 4..super::TOUCHED_COMMITS {
            let lsn = Lsn(100 + u64::try_from(extra).unwrap());
            assert!(state.remember(lsn).is_none());
        }
        assert!(state.remember(Lsn(10_000)).is_some());
        assert_eq!(state.floor, Lsn(10));
    }
}
