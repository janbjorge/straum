//! [`Postgres`], the [`Source`] over PostgreSQL, where straum-pg meets
//! `straum-app`. Logical: a temporary replication slot (PostgreSQL's
//! bookmark in its WAL) exports its snapshot, a plain connection takes it
//! up for the loads, then the slot's connection streams from its
//! consistent point while they run. The stream's thread reads beside the
//! loads, and each load checks it has not failed. A plain connection on
//! the side reads the server's WAL position. A reload reads every table in
//! one snapshot on one plain connection, with no slot and no stream.
//! The first connection of a start picks the server from the DSN, and each
//! later connection of that start reaches that server.

use std::mem;
use std::process;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use postgres_protocol::escape::{escape_identifier, escape_literal};
use straum_app::{Commit, Estimate, LoadCounts, Lsn, Opened, Origin, Source, SourceError, Wal};
use straum_domain::{Identifier, Spec, Store};

use crate::Dsn;
use crate::catalog::{self, Checked, Followed, Logical, Tables};
use crate::decode::Decoder;
use crate::error::Error;
use crate::load;
use crate::origin;
use crate::problem::{Problem, TableProblem, WaitProblem};
use crate::stream::Stream;
use crate::unexpected::Unexpected;
use crate::watchdog::{Closers, SlotGuard, UNWATCHED, Watching};
use crate::wire::{Connection, ConnectionKind, first_row_value, plain_connection};

/// How Straum follows PostgreSQL: logical decoding's changes through a
/// publication, or a reload of every table each round.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Replication {
    /// Logical decoding's changes, through the publication.
    Logical,
    /// No WAL: each round reads every table again in one snapshot. The
    /// writer keeps `every`; this crate does not read it. The interval
    /// rides here, so one value selects the mode of the source and of
    /// the writer.
    Reload { every: Duration },
}

/// Why a logical source refuses [`Source::resume`]: a new logical slot
/// cannot decode older WAL.
const LOGICAL_CANNOT_RESUME: &str = "the logical stream cannot resume from a save file";
/// Why a reload source refuses [`Source::resume`]: a reload has no
/// stream to resume.
const RELOAD_CANNOT_RESUME: &str = "a reload does not resume";
/// The server's clock as the load's transaction began, in whole
/// seconds: `now()` holds still through a transaction.
const SNAPSHOT_TIME: &str = "SELECT floor(extract(epoch FROM now()))::int8";
/// The server's clock now, rounded up to the second, so that the age
/// of a save from [`SNAPSHOT_TIME`] is never too short.
const CLOCK: &str = "SELECT ceil(extract(epoch FROM clock_timestamp()))::int8";

/// How long a start waits for PostgreSQL to make its slot.
const CONSISTENT_WAIT: Duration = Duration::from_secs(60);
/// Where a logical slot's WAL counts from for the watchdog: all of it,
/// as the slot keeps WAL only from its consistent point on.
const LOGICAL_FROM: Lsn = Lsn(0);
/// How long a reading of the WAL position waits for its answer: as long
/// as the watchdog gives the slot's.
pub(crate) const WAL_READ_TIMEOUT: Duration = Duration::from_secs(10);
/// How long each read of a reload waits for the server. No watchdog
/// reads beside a reload, so a server that does not answer would hold
/// a round for ever.
const RELOAD_READ_TIMEOUT: Duration = Duration::from_secs(60);
/// How long a start waits for a lock on a spec table as it reads the
/// catalog and holds the tables. A lock request queues behind a waiting
/// `ALTER TABLE`, which may itself wait on a long transaction.
const LOCK_WAIT: Duration = Duration::from_secs(5);
/// How long the check of each reading of the WAL waits for a lock:
/// `pg_publication_tables` locks each table it reads, and an
/// `ALTER TABLE` holds its lock until it commits. The writer reads the
/// WAL each second.
const CHECK_LOCK_WAIT: Duration = Duration::from_millis(200);
/// The SQLSTATE of a statement that gave up at `lock_timeout`.
const LOCK_NOT_AVAILABLE: &str = "55P03";
/// `XLOG_BLCKSZ`, the size of a WAL page.
const WAL_PAGE_SIZE: u64 = 8192;
/// `SizeOfXLogShortPHD`: the header of a WAL page, past the first page
/// of a segment, aligned to 8.
const SHORT_PAGE_HEADER: u64 = 24;
/// `SizeOfXLogLongPHD`: the header of the first page of a segment,
/// aligned to 8.
const LONG_PAGE_HEADER: u64 = 40;

/// What a catalog read under the lock timeout goes on to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AfterRead {
    Nothing,
    /// Hold the tables until the snapshot's transaction ends.
    HoldTables,
}

/// Slots made by this process, for unique names.
static SLOTS: AtomicU64 = AtomicU64::new(0);

/// Straum's [`Source`] over PostgreSQL 17 and newer with
/// `wal_level = logical`, or `replica` from 19 (ADR-0007).
pub struct Postgres {
    pub(crate) settings: Settings,
    /// Keeps the slot from holding more WAL than `--max-retained-wal`,
    /// whatever the stream and the writer are doing.
    pub(crate) guard: SlotGuard,
    state: State,
    /// The slot of the last [`Source::open`].
    slot: String,
    /// Where that slot's retained WAL counts from, as the watchdog counts.
    from: Lsn,
    /// The spec's tables as the last [`Source::open`] checked them, which
    /// each reading of the WAL checks are still those tables.
    followed: Followed,
    /// The DSN of the last [`Source::open`], kept on the server that its
    /// first connection reached.
    server: Dsn,
    /// Reads the server's WAL, since the stream's connection is busy
    /// streaming. Connects again after an error.
    plain: Option<Connection>,
    /// Cached `wal_segment_size` from the first WAL reading on this open/resume.
    wal_segment_size: Option<u64>,
    /// The DSN of the last [`Source::origin`], kept on the server that it
    /// reached. The next open or resume takes it, so that the stream
    /// comes from the server of the origin (ADR-0027).
    pinned: Option<Dsn>,
}

/// What every start reads PostgreSQL with, fixed when the source is made.
pub(crate) struct Settings {
    pub(crate) dsn: Dsn,
    pub(crate) publication: String,
    /// The most rows one transaction may change in the spec's tables; past
    /// it Straum stops, so a bulk update costs a load and not the
    /// write lock for all of it.
    pub(crate) max_transaction_rows: usize,
    pub(crate) replication: Replication,
    /// The bytes of commits the stream may hold while the tables load, and
    /// the bytes of rows one transaction may hold; past it Straum stops.
    pub(crate) max_stream_memory: usize,
    /// How long a start waits for its slot.
    pub(crate) consistent_wait: Duration,
    /// How long each read of a reload waits for the server.
    pub(crate) reload_read_timeout: Duration,
}

impl Settings {
    /// Waits `CONSISTENT_WAIT` for a slot.
    pub(crate) fn new(
        dsn: Dsn,
        publication: &str,
        max_transaction_rows: usize,
        replication: Replication,
        max_stream_memory: usize,
    ) -> Settings {
        Settings {
            dsn,
            publication: publication.to_owned(),
            max_transaction_rows,
            replication,
            max_stream_memory,
            consistent_wait: CONSISTENT_WAIT,
            reload_read_timeout: RELOAD_READ_TIMEOUT,
        }
    }
}

/// Where the source is between `open` and the stream.
enum State {
    Closed,
    /// Every dim and fact loads in the snapshot of the slot the stream
    /// starts from. Boxed: it outweighs the other states many times.
    /// A reload has no slot: its snapshot is its own.
    Loading(Box<Snapshot>),
    Streaming(Stream),
}

/// A plain connection in a read-only, repeatable-read transaction that
/// sees the database as of where the stream starts, beside the stream
/// already reading.
/// A reload has no stream, and its transaction takes its own snapshot.
struct Snapshot {
    connection: Connection,
    /// The DSN, kept on the server of the slot.
    /// A reload has no slot and keeps it on the server it reached.
    server: Dsn,
    slot: String,
    /// Where the slot's retained WAL counts from, as the watchdog counts.
    /// A reload holds no WAL and keeps [`LOGICAL_FROM`].
    from: Lsn,
    at: Lsn,
    /// The server's clock as the transaction began.
    taken: SystemTime,
    tables: Tables,
    /// What only a logical stream follows, as the snapshot sees it.
    logical: Option<Logical>,
    /// Tables not loaded yet. The transaction ends with the last load, so
    /// it pins xmin and blocks DDL on the tables no longer than it must.
    unloaded: Vec<Identifier>,
    /// The stream, which reads on while the tables load. A reload has
    /// none.
    stream: Option<Stream>,
}

impl Postgres {
    /// Nothing connects until [`Source::open`].
    pub fn new(
        dsn: Dsn,
        publication: &str,
        max_transaction_rows: usize,
        max_retained_wal: u64,
        replication: Replication,
        max_stream_memory: usize,
    ) -> Postgres {
        let settings = Settings::new(
            dsn,
            publication,
            max_transaction_rows,
            replication,
            max_stream_memory,
        );
        Postgres {
            settings,
            guard: SlotGuard::new(Watching {
                max_retained_wal,
                unwatched: UNWATCHED,
            }),
            state: State::Closed,
            slot: String::new(),
            from: LOGICAL_FROM,
            followed: Followed::default(),
            server: Dsn::default(),
            plain: None,
            wal_segment_size: None,
            pinned: None,
        }
    }
}

/// A new temporary logical slot streaming from its consistent point, and a
/// transaction on a plain connection in the snapshot the slot exported.
/// It connects with `dsn`.
fn snapshot(
    settings: &Settings,
    dsn: &Dsn,
    spec: &Spec,
    guard: &mut SlotGuard,
) -> Result<Snapshot, Error> {
    let wait = settings.consistent_wait;
    let mut replication = Connection::connect(dsn, ConnectionKind::Replication)?;
    let server = replication.same_server(dsn);
    let dsn = &server;
    let slot = slot_name();
    // PostgreSQL makes the slot once every transaction that writes and
    // was open when it began has ended: at most `wait`, then the start
    // names them.
    replication.set_read_timeout(wait);
    let created = replication.rows(&format!(
        "CREATE_REPLICATION_SLOT {slot} TEMPORARY LOGICAL pgoutput (SNAPSHOT 'export')"
    ));
    if let Err(Error::TimedOut) = &created {
        return Err(waited_for(wait.as_secs(), slot_wait(dsn, &slot)?));
    }
    replication.clear_read_timeout();
    let created = match created {
        Ok(created) => created,
        // Without the wal_level logical decoding needs, PostgreSQL's error
        // names no fix; the setup check says what to change.
        Err(error) => {
            read_in_time(&mut replication, spec, settings, AfterRead::Nothing)?;
            return Err(error);
        }
    };
    let at = (first_row_value(&created, 1).and_then(parse_lsn))
        .ok_or(Error::Protocol(Unexpected::SlotWithoutConsistentPoint))?;
    let exported =
        first_row_value(&created, 2).ok_or(Error::Protocol(Unexpected::SlotWithoutSnapshot))?;
    let mut connection = Connection::connect(dsn, ConnectionKind::Sql)?;
    let closers = Closers {
        stream: vec![replication.closer()?],
        load: Some(connection.closer()?),
    };
    guard.watch(dsn, &slot, LOGICAL_FROM, closers)?;
    begin_in_snapshot(&mut connection, exported)?;
    let taken = snapshot_time(&mut connection)?;
    let tables = read_in_time(&mut connection, spec, settings, AfterRead::HoldTables)?;
    let versions = catalog::column_versions(&mut connection, &checked(&tables))?;
    let publication =
        catalog::publication_version(&mut connection, &checked(&tables), &settings.publication)?;
    // After the import: the slot's connection keeps its snapshot only
    // until its next command.
    let names = replication_literal(&escape_identifier(&settings.publication));
    replication.copy_both(&format!(
        "START_REPLICATION SLOT {slot} LOGICAL {at} (proto_version '1', publication_names {names})"
    ))?;
    let decoder = Decoder::new(
        checked(&tables),
        settings.max_transaction_rows,
        settings.max_stream_memory,
    );
    let stream = Stream::start(replication, decoder, at, settings.max_stream_memory)?;
    let unloaded = unloaded(&tables);
    Ok(Snapshot {
        connection,
        server,
        slot,
        from: LOGICAL_FROM,
        at,
        taken,
        tables,
        logical: Some(Logical {
            versions,
            publication,
        }),
        unloaded,
        stream: Some(stream),
    })
}

/// The server's clock as the load's transaction on `connection` began:
/// `now()` holds still through a transaction, and reads the clock each
/// commit's time is stamped by.
fn snapshot_time(connection: &mut Connection) -> Result<SystemTime, Error> {
    server_time(connection, SNAPSHOT_TIME)
}

/// The time in Unix seconds that `sql` reads on `connection`.
fn server_time(connection: &mut Connection, sql: &str) -> Result<SystemTime, Error> {
    let rows = connection.rows(sql)?;
    let Some(Ok(seconds)) = first_row_value(&rows, 0).map(str::parse::<i64>) else {
        return Err(Error::Protocol(Unexpected::SnapshotShape));
    };
    let since = Duration::from_secs(seconds.unsigned_abs());
    let taken = if seconds < 0 {
        UNIX_EPOCH.checked_sub(since)
    } else {
        UNIX_EPOCH.checked_add(since)
    };
    taken.ok_or(Error::Protocol(Unexpected::SnapshotShape))
}

/// Begins the load's transaction on `connection` in the snapshot a slot
/// exported as `exported`.
fn begin_in_snapshot(connection: &mut Connection, exported: &str) -> Result<(), Error> {
    connection.execute("BEGIN READ ONLY ISOLATION LEVEL REPEATABLE READ")?;
    connection.execute(&format!(
        "SET TRANSACTION SNAPSHOT {}",
        escape_literal(exported)
    ))
}

/// A transaction on a plain connection that reads every table in one
/// snapshot, with no slot and no stream. It connects with `dsn`.
fn reload_snapshot(settings: &Settings, dsn: &Dsn, spec: &Spec) -> Result<Snapshot, Error> {
    let mut connection = Connection::connect(dsn, ConnectionKind::Sql)?;
    let server = connection.same_server(dsn);
    // shortcut: a read that gives nothing for 60 s fails the round; use a
    // probe beside the load if a load can be silent that long.
    connection.set_read_timeout(settings.reload_read_timeout);
    // Read before the snapshot, so that each commit made after the
    // snapshot ends above it.
    let at = match insert_lsn(&mut connection) {
        Ok(at) => at,
        // A standby refuses the position with an error that names no
        // fix; the setup check says what to change.
        Err(error) => {
            read_in_time(&mut connection, spec, settings, AfterRead::Nothing)?;
            return Err(error);
        }
    };
    connection.execute("BEGIN READ ONLY ISOLATION LEVEL REPEATABLE READ")?;
    let taken = snapshot_time(&mut connection)?;
    let tables = read_in_time(&mut connection, spec, settings, AfterRead::HoldTables)?;
    let unloaded = unloaded(&tables);
    Ok(Snapshot {
        connection,
        server,
        slot: String::new(),
        from: LOGICAL_FROM,
        at,
        taken,
        tables,
        logical: None,
        unloaded,
        stream: None,
    })
}

/// The server's WAL insert position (ADR-0005).
fn insert_lsn(connection: &mut Connection) -> Result<Lsn, Error> {
    let rows = connection.rows("SELECT pg_current_wal_insert_lsn()")?;
    (first_row_value(&rows, 0).and_then(parse_lsn))
        .ok_or(Error::Protocol(Unexpected::NoWalPosition))
}

/// Where the last record before `insert` ends, which is where a stream
/// that has read all WAL so far stands. `pg_current_wal_insert_lsn()` at
/// the start of a page points past the page header, where no record
/// ends: the long header at the start of a `segment_bytes` segment, the
/// short one elsewhere. A record that ends on a page holds at least a
/// byte of it, aligned to 8, so it ends past either.
fn record_end(insert: Lsn, segment_bytes: u64) -> Lsn {
    let Lsn(at) = insert;
    let in_page = at % WAL_PAGE_SIZE;
    let header = if segment_bytes > 0 && at % segment_bytes == in_page {
        LONG_PAGE_HEADER
    } else {
        SHORT_PAGE_HEADER
    };
    if in_page == header {
        Lsn(at - in_page)
    } else {
        insert
    }
}

/// `straum check`: the checks of a start, with no slot and no load. The
/// setup check reads the catalog, then a replication connection shows
/// that the role may stream. A reload opens no replication connection.
pub fn check(
    dsn: Dsn,
    spec: &Spec,
    publication: &str,
    replication: Replication,
) -> Result<(), SourceError> {
    // A check streams and loads nothing, so no limit applies.
    let settings = Settings::new(dsn, publication, 0, replication, 0);
    let mut connection = Connection::connect(&settings.dsn, ConnectionKind::Sql)?;
    read_in_time(&mut connection, spec, &settings, AfterRead::Nothing)?;
    let server = connection.same_server(&settings.dsn);
    if !matches!(replication, Replication::Reload { .. }) {
        drop(Connection::connect(&server, ConnectionKind::Replication)?);
    }
    Ok(())
}

/// Reads the catalog, and holds the tables when `after` says so, waiting
/// at most `LOCK_WAIT` for each lock: `pg_publication_tables` locks each
/// table it reads. Later statements wait on no lock timeout.
pub(crate) fn read_in_time(
    connection: &mut Connection,
    spec: &Spec,
    settings: &Settings,
    after: AfterRead,
) -> Result<Tables, Error> {
    connection.execute(&format!("SET lock_timeout = '{}s'", LOCK_WAIT.as_secs()))?;
    let read = catalog::read(
        connection,
        spec,
        &settings.publication,
        settings.replication,
    );
    let tables = match read {
        Ok(tables) => tables,
        Err(error) => {
            return Err(name_locked(error, connection, spec, &settings.publication));
        }
    };
    if after == AfterRead::HoldTables
        && let Err(error) = hold_tables(connection, &tables)
    {
        return Err(name_locked(error, connection, spec, &settings.publication));
    }
    connection.execute("SET lock_timeout = 0")?;
    Ok(tables)
}

/// `error`, or, when it gave up at the lock timeout, the spec tables and
/// the tables of `publication` that another session locks against a read.
fn name_locked(error: Error, connection: &mut Connection, spec: &Spec, publication: &str) -> Error {
    let Error::Server { code, .. } = &error else {
        return error;
    };
    if code != LOCK_NOT_AVAILABLE {
        return error;
    }
    // The failed statement ended any transaction; the locks read outside.
    if connection.execute("ROLLBACK").is_err() {
        return error;
    }
    let Ok(tables) = catalog::locked_tables(connection, spec, publication) else {
        return error;
    };
    if tables.is_empty() {
        return error;
    }
    waited_for(LOCK_WAIT.as_secs(), WaitProblem::Locked(tables))
}

/// Holds every spec table against a rewrite until the snapshot's
/// transaction ends with the last load, and fails when one was rewritten
/// since the snapshot was taken. A rewrite gives its rows the xid of the
/// transaction that rewrote them, so the snapshot sees the table empty,
/// and the logical stream sends nothing of it.
pub(crate) fn hold_tables(connection: &mut Connection, tables: &Tables) -> Result<(), Error> {
    let mut names = Vec::new();
    let mut oids = Vec::new();
    for table in tables.facts.iter().chain(&tables.dims) {
        names.push(catalog::escaped(&table.schema, &table.table_name));
        oids.push(table.oid.to_string());
    }
    if names.is_empty() {
        return Ok(());
    }
    connection.execute(&format!(
        "LOCK TABLE {} IN ACCESS SHARE MODE",
        names.join(", ")
    ))?;
    // The snapshot reads `pg_class` as it was; the function reads the
    // file the table has now, the lock having taken in what changed.
    let rewritten = connection.rows(&format!(
        "SELECT c.oid FROM pg_class c
          WHERE c.oid IN ({}) AND c.relfilenode <> pg_relation_filenode(c.oid)",
        oids.join(", ")
    ))?;
    let mut problems = Vec::new();
    for table in tables.facts.iter().chain(&tables.dims) {
        let oid = table.oid.to_string();
        for row in &rewritten {
            if row.first().and_then(Option::as_deref) == Some(oid.as_str()) {
                problems.push(table.names().table_problem(TableProblem::Rewritten));
            }
        }
    }
    if problems.is_empty() {
        return Ok(());
    }
    Err(Error::Setup(problems))
}

/// What the logical slot `slot` waited for in vain: the transactions open
/// with an xid, prepared ones included. Ends the session of the slot.
fn slot_wait(dsn: &Dsn, slot: &str) -> Result<WaitProblem, Error> {
    let mut connection = Connection::connect(dsn, ConnectionKind::Sql)?;
    let rows = connection.rows(
        "SELECT backend_xid::text FROM pg_stat_activity WHERE backend_xid IS NOT NULL
         UNION SELECT transaction::text FROM pg_prepared_xacts",
    )?;
    // The session of the slot waits for those transactions and does not
    // see that Straum closed its socket. Until they end, it uses one of
    // the max_wal_senders.
    let _ = connection.execute(&format!(
        "SELECT pg_terminate_backend(active_pid) FROM pg_replication_slots
          WHERE slot_name = {} AND active_pid IS NOT NULL",
        escape_literal(slot)
    ));
    let mut xids = Vec::new();
    for row in rows {
        let Some(Some(text)) = row.into_iter().next() else {
            continue;
        };
        if let Ok(xid) = text.parse() {
            xids.push(xid);
        }
    }
    xids.sort_unstable();
    Ok(WaitProblem::SlotCreation(xids))
}

/// The setup error of a start that waited `waited_seconds` in vain.
pub(crate) fn waited_for(waited_seconds: u64, problem: WaitProblem) -> Error {
    Error::Setup(vec![Problem::Wait {
        waited_seconds,
        problem,
    }])
}

fn unloaded(tables: &Tables) -> Vec<Identifier> {
    let mut names = Vec::new();
    for table in tables.dims.iter().chain(&tables.facts) {
        names.push(table.name.clone());
    }
    names
}

/// Every table of `tables`, the facts then the dims, as the decoder takes
/// them.
fn checked(tables: &Tables) -> Vec<Checked> {
    let mut checked = tables.facts.clone();
    checked.extend(tables.dims.iter().cloned());
    checked
}

/// A slot name no other Straum process or slot of this one has.
pub(crate) fn slot_name() -> String {
    // A clock before 1970 still names a slot; the counter keeps it unique.
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    let nanos = since.unwrap_or_default().as_nanos();
    format!(
        "straum_{}_{nanos}_{}",
        process::id(),
        SLOTS.fetch_add(1, Ordering::Relaxed)
    )
}

/// The plain connection the WAL is read on, made on first use and after a
/// failure.
// 'c: the connection returned is the one held in `plain`.
pub(crate) fn plain<'c>(
    plain: &'c mut Option<Connection>,
    dsn: &Dsn,
) -> Result<&'c mut Connection, Error> {
    // A server that stops answering must fail the reading, so the lag it
    // no longer moves can grow.
    plain_connection(plain, dsn, WAL_READ_TIMEOUT)
}

impl Source for Postgres {
    fn open(&mut self, spec: &Spec) -> Result<Opened, SourceError> {
        // The old stream goes first, and its slot with it.
        self.guard.stop();
        self.state = State::Closed;
        self.plain = None;
        self.wal_segment_size = None;
        let dsn = self.dsn();
        let settings = &self.settings;
        let opened = match settings.replication {
            Replication::Logical => snapshot(settings, &dsn, spec, &mut self.guard),
            Replication::Reload { .. } => reload_snapshot(settings, &dsn, spec),
        };
        let snapshot = match opened {
            Ok(snapshot) => snapshot,
            Err(error) => return Err(self.failed(error)),
        };
        let start = snapshot.at;
        let at = snapshot.taken;
        self.server.clone_from(&snapshot.server);
        self.slot.clone_from(&snapshot.slot);
        self.from = snapshot.from;
        self.followed = Followed {
            tables: checked(&snapshot.tables),
            labels: snapshot.tables.labels.clone(),
            logical: snapshot.logical.clone(),
        };
        self.state = State::Loading(Box::new(snapshot));
        Ok(Opened { start, at })
    }

    /// Read in the snapshot's transaction, between the copies.
    fn estimate(&mut self, tables: &[Identifier]) -> Result<Estimate, SourceError> {
        let State::Loading(snapshot) = &mut self.state else {
            return Err(Error::Stopped.into());
        };
        let Some(first) = tables.first() else {
            return Ok(Estimate {
                rows: Some(0),
                bytes: 0,
            });
        };
        let table = snapshot.tables.get(first);
        match load::estimate(&mut snapshot.connection, table) {
            Ok(estimate) => Ok(estimate),
            Err(error) => Err(self.failed(error)),
        }
    }

    fn load(
        &mut self,
        tables: &[Identifier],
        store: &mut Store,
        counts: &LoadCounts,
    ) -> Result<(), SourceError> {
        let State::Loading(snapshot) = &mut self.state else {
            return Err(Error::Stopped.into());
        };
        match load_tables(
            snapshot,
            tables,
            store,
            counts,
            self.settings.max_stream_memory,
        ) {
            Ok(()) => Ok(()),
            Err(error) => Err(self.failed(error)),
        }
    }

    fn next_commit(&mut self, wait: Duration) -> Result<Option<Commit>, SourceError> {
        match self.next(wait) {
            Ok(commit) => Ok(commit),
            Err(error) => Err(self.failed(error)),
        }
    }

    fn wal(&mut self) -> Result<Wal, SourceError> {
        if matches!(self.state, State::Closed) {
            return Err(Error::Stopped.into());
        }
        if let Replication::Reload { .. } = self.settings.replication {
            return match self.reload_wal() {
                Ok(wal) => Ok(wal),
                Err(error) => Err(self.failed(error)),
            };
        }
        // A reading's connection may die on its own, terminated or cut,
        // while the stream is whole: one more try, on a new connection,
        // before Straum stops for it. A setup failure comes from a live
        // connection and needs no retry.
        let error = match self.read_wal_once() {
            Ok(wal) => return Ok(wal),
            Err(error @ Error::Setup(_)) => error,
            Err(_) => match self.read_wal_once() {
                Ok(wal) => return Ok(wal),
                Err(error) => error,
            },
        };
        // A stream thread that fails closes its connection, and PostgreSQL
        // then drops the temporary slot. A reading fails after that, and
        // the stream's error gives the cause. The thread records its
        // failure before it closes the connection. Thus a check after the
        // last reading always finds a failure that removed the slot.
        match self.stream_error() {
            Some(cause) => Err(self.failed(cause)),
            None => Err(self.guard.blame(error).into()),
        }
    }

    /// Read on a connection of its own, with no slot: a replication
    /// connection for a stream, a plain one for a reload. The next open
    /// or resume connects to the server that it reached.
    fn origin(&mut self, spec: &Spec) -> Result<Origin, SourceError> {
        let (origin, server) = match self.settings.replication {
            Replication::Reload { .. } => match origin::read_plain(&self.settings.dsn, spec) {
                Ok(read) => read,
                Err(error) => return Err(self.refused_origin(spec, error).into()),
            },
            Replication::Logical => origin::read(&self.settings.dsn, spec)?,
        };
        self.pinned = Some(server);
        Ok(origin)
    }

    /// Read on a plain connection of its own, to the server of the last
    /// origin.
    fn clock(&mut self) -> Result<SystemTime, SourceError> {
        let dsn = self
            .pinned
            .clone()
            .unwrap_or_else(|| self.settings.dsn.clone());
        let mut connection = Connection::connect(&dsn, ConnectionKind::Sql)?;
        Ok(server_time(&mut connection, CLOCK)?)
    }

    /// No stream resumes: a new logical slot cannot decode older WAL, and
    /// a reload has no stream. Drops any stream before it.
    fn resume(&mut self, _spec: &Spec, _from: Lsn, _skip_through: Lsn) -> Result<(), SourceError> {
        self.guard.stop();
        self.state = State::Closed;
        self.plain = None;
        self.wal_segment_size = None;
        self.pinned = None;
        match self.settings.replication {
            Replication::Reload { .. } => Err(RELOAD_CANNOT_RESUME.into()),
            Replication::Logical => Err(LOGICAL_CANNOT_RESUME.into()),
        }
    }
}

impl Postgres {
    /// The error of a reload origin that failed with `error`. The setup
    /// check of a reload comes first, as on a refused position: a standby
    /// or a table that the role may not read names its own fix.
    fn refused_origin(&self, spec: &Spec, error: Error) -> Error {
        let Ok(mut connection) = Connection::connect(&self.settings.dsn, ConnectionKind::Sql)
        else {
            return error;
        };
        connection.set_read_timeout(self.settings.reload_read_timeout);
        if let Err(problems) =
            read_in_time(&mut connection, spec, &self.settings, AfterRead::Nothing)
        {
            return problems;
        }
        origin::refused(&mut connection, error)
    }

    /// The DSN of a new stream: the server of the last origin once, else
    /// the DSN of the settings, from which libpq picks a server.
    fn dsn(&mut self) -> Dsn {
        self.pinned
            .take()
            .unwrap_or_else(|| self.settings.dsn.clone())
    }

    /// Ends the snapshot or the stream after `error`, which starts Straum
    /// over: kept through the backoff, a snapshot would hold its tables'
    /// locks and the vacuum horizon, and the slot its WAL, up to a minute.
    fn failed(&mut self, error: Error) -> SourceError {
        let error = self.guard.blame(error);
        self.guard.stop();
        self.state = State::Closed;
        error.into()
    }

    /// One reading of the WAL, and a check that the spec's tables are
    /// still the ones loaded and published; its connection goes after a
    /// failure.
    fn read_wal_once(&mut self) -> Result<Wal, Error> {
        // Taken before the server's position, so the lag a reading gives
        // is never shorter than it is.
        let applied = match &self.state {
            State::Loading(snapshot) => match &snapshot.stream {
                Some(stream) => stream.caught_up(),
                None => return Err(Error::Stopped),
            },
            State::Streaming(stream) => stream.caught_up(),
            State::Closed => return Err(Error::Stopped),
        };
        let wal = match plain(&mut self.plain, &self.server) {
            Ok(connection) => read_wal_and_check(
                connection,
                &self.slot,
                self.from,
                applied,
                &self.followed,
                &self.settings,
                &mut self.wal_segment_size,
            ),
            Err(error) => Err(error),
        };
        if wal.is_err() {
            self.plain = None;
        }
        wal
    }

    /// The stream's error, if the stream thread failed.
    fn stream_error(&mut self) -> Option<Error> {
        match &mut self.state {
            State::Loading(snapshot) => snapshot.stream.as_mut()?.check().err(),
            State::Streaming(stream) => stream.check().err(),
            State::Closed => None,
        }
    }

    /// The insert position on the connection of a reload's snapshot,
    /// idle after the last load. A reload holds no WAL.
    fn reload_wal(&mut self) -> Result<Wal, Error> {
        let State::Loading(snapshot) = &mut self.state else {
            return Err(Error::Stopped);
        };
        let written = insert_lsn(&mut snapshot.connection)?;
        Ok(Wal {
            written,
            applied: snapshot.at,
            restart: written,
        })
    }
}

impl Postgres {
    /// The next commit, streaming once the last table is loaded.
    fn next(&mut self, wait: Duration) -> Result<Option<Commit>, Error> {
        self.state = match mem::replace(&mut self.state, State::Closed) {
            State::Loading(snapshot) => {
                let stream = stream(*snapshot)?;
                self.guard.loaded();
                State::Streaming(stream)
            }
            other => other,
        };
        let State::Streaming(stream) = &mut self.state else {
            return Err(Error::Stopped);
        };
        stream.next(wait)
    }
}

/// Loads `tables`, which read one table of PostgreSQL, in the snapshot,
/// with one copy of it.
fn load_tables(
    snapshot: &mut Snapshot,
    tables: &[Identifier],
    store: &mut Store,
    counts: &LoadCounts,
    max_stream_memory: usize,
) -> Result<(), Error> {
    let mut checked = Vec::new();
    for table in tables {
        checked.push(snapshot.tables.get(table));
    }
    load::tables(
        &mut snapshot.connection,
        &checked,
        store,
        snapshot.stream.as_mut(),
        counts,
        max_stream_memory,
    )?;
    loaded(snapshot, tables)
}

/// The tables are loaded; the snapshot's transaction ends with the last
/// one.
fn loaded(snapshot: &mut Snapshot, tables: &[Identifier]) -> Result<(), Error> {
    snapshot
        .unloaded
        .retain(|unloaded| !tables.contains(unloaded));
    if snapshot.unloaded.is_empty() {
        snapshot.connection.execute("COMMIT")?;
    }
    Ok(())
}

/// The server's WAL position, then a check that the spec's tables are
/// still followed. A table lock held past `CHECK_LOCK_WAIT` skips the
/// check of the publication's tables alone.
fn read_wal_and_check(
    connection: &mut Connection,
    slot: &str,
    from: Lsn,
    applied: Lsn,
    followed: &Followed,
    settings: &Settings,
    wal_segment_size: &mut Option<u64>,
) -> Result<Wal, Error> {
    let wal = read_wal_cached(connection, slot, from, applied, wal_segment_size)?;
    connection.execute(&format!(
        "BEGIN; SET LOCAL lock_timeout = '{}ms'",
        CHECK_LOCK_WAIT.as_millis()
    ))?;
    match catalog::still_followed(connection, followed, &settings.publication) {
        Ok(()) => connection.execute("COMMIT")?,
        // A lock held on a published table stops the check of the
        // publication's tables, never the reading: the next reading checks
        // again. The checks that read no table found nothing.
        Err(Error::Server { code, .. }) if code == LOCK_NOT_AVAILABLE => {
            connection.execute("ROLLBACK")?;
        }
        Err(error) => return Err(error),
    }
    Ok(wal)
}

/// The server's WAL position and where the slot's retained WAL counts
/// from, never before `from`, beside `applied`, how far the stream has
/// applied.
#[cfg(test)]
pub(crate) fn read_wal(
    connection: &mut Connection,
    slot: &str,
    from: Lsn,
    applied: Lsn,
) -> Result<Wal, Error> {
    read_wal_cached(connection, slot, from, applied, &mut None)
}

/// Builds the WAL position SQL query, omitting the `pg_settings` lookup
/// once `wal_segment_size` is cached.
fn read_wal_sql(slot: &str, cached_segment_size: bool) -> String {
    let slot = escape_literal(slot);
    if cached_segment_size {
        format!(
            "SELECT pg_current_wal_insert_lsn(), restart_lsn \
             FROM pg_replication_slots WHERE slot_name = {slot}"
        )
    } else {
        format!(
            "SELECT pg_current_wal_insert_lsn(), restart_lsn, \
                    (SELECT setting FROM pg_settings WHERE name = 'wal_segment_size') \
             FROM pg_replication_slots WHERE slot_name = {slot}"
        )
    }
}

/// Reads the WAL position, caching `wal_segment_size` after the first query.
fn read_wal_cached(
    connection: &mut Connection,
    slot: &str,
    from: Lsn,
    applied: Lsn,
    wal_segment_size: &mut Option<u64>,
) -> Result<Wal, Error> {
    // The insert position, not the write position: a commit is
    // acknowledged once inserted under synchronous_commit = off, and
    // as_of must not lead it (ADR-0005).
    let sql = read_wal_sql(slot, wal_segment_size.is_some());
    let rows = connection.rows(&sql)?;
    let Some(row) = rows.first() else {
        return Err(Error::SlotGone(slot.to_owned()));
    };
    let (inserted, restart, segment_bytes) = if let Some(cached) = *wal_segment_size {
        let [inserted, restart] = row.as_slice() else {
            return Err(no_wal_position(slot));
        };
        let (Some(inserted), Some(restart)) = (
            inserted.as_deref().and_then(parse_lsn),
            restart.as_deref().and_then(parse_lsn),
        ) else {
            return Err(no_wal_position(slot));
        };
        (inserted, restart, cached)
    } else {
        let (inserted, restart, segment_bytes) = uncached_wal_row(slot, row)?;
        *wal_segment_size = Some(segment_bytes);
        (inserted, restart, segment_bytes)
    };
    Ok(Wal {
        written: record_end(inserted, segment_bytes),
        applied,
        // A logical slot keeps WAL from its consistent point on, and
        // `from` counts from 0, so this is the slot's own restart.
        restart: restart.max(from),
    })
}

/// `text` as a string in a replication command: in quotes, each quote
/// doubled. The grammar of a replication command does not accept the
/// `E'...'` form that `escape_literal` gives for a backslash.
fn replication_literal(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

fn no_wal_position(slot: &str) -> Error {
    Error::Protocol(Unexpected::NoWalPositionForSlot(slot.to_owned()))
}

/// `wal_segment_size` from the server. The insert position check divides
/// by it, and PostgreSQL allows only a power of two from 1 MiB to 1 GiB.
fn wal_segment_size(setting: Option<&str>) -> Result<u64, Error> {
    let size = (setting.map(str::parse::<u64>))
        .and_then(Result::ok)
        .ok_or(Error::Protocol(Unexpected::NoWalSegmentSize))?;
    if !(1 << 20..=1 << 30).contains(&size) || !size.is_power_of_two() {
        return Err(Error::Protocol(Unexpected::BadWalSegmentSize));
    }
    Ok(size)
}

/// The first reading of a slot's row: both positions and a checked `wal_segment_size`.
fn uncached_wal_row(slot: &str, row: &[Option<String>]) -> Result<(Lsn, Lsn, u64), Error> {
    let [inserted, restart, segment_bytes] = row else {
        return Err(no_wal_position(slot));
    };
    let (Some(inserted), Some(restart)) = (
        inserted.as_deref().and_then(parse_lsn),
        restart.as_deref().and_then(parse_lsn),
    ) else {
        return Err(no_wal_position(slot));
    };
    let size = wal_segment_size(segment_bytes.as_deref())?;
    Ok((inserted, restart, size))
}

/// The stream, its snapshot's transaction ended. Tables not loaded yet
/// can't load any more.
fn stream(mut snapshot: Snapshot) -> Result<Stream, Error> {
    if !snapshot.unloaded.is_empty() {
        snapshot.connection.execute("COMMIT")?;
    }
    snapshot.stream.ok_or(Error::Stopped)
}

/// `16/B374D848`, as PostgreSQL prints an LSN.
pub(crate) fn parse_lsn(text: &str) -> Option<Lsn> {
    let (high, low) = text.split_once('/')?;
    let high = u32::from_str_radix(high, 16).ok()?;
    let low = u32::from_str_radix(low, 16).ok()?;
    Some(Lsn(u64::from(high) << 32 | u64::from(low)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_lsns() {
        assert_eq!(parse_lsn("16/B374D848"), Some(Lsn(0x16_B374_D848)));
        assert_eq!(parse_lsn("0/0"), Some(Lsn(0)));
        assert_eq!(parse_lsn("FFFFFFFF/FFFFFFFF"), Some(Lsn(u64::MAX)));
        for bad in ["", "16", "16/", "/1", "1/2/3", "G/0", "100000000/0"] {
            assert_eq!(parse_lsn(bad), None, "{bad}");
        }
        let lsn = Lsn(0x16_B374_D848);
        assert_eq!(parse_lsn(&lsn.to_string()), Some(lsn));
    }

    #[test]
    fn quotes_replication_literals() {
        assert_eq!(replication_literal("pub"), "'pub'");
        assert_eq!(replication_literal("a'b"), "'a''b'");
        // A replication command has no E'...' form: a backslash stays.
        assert_eq!(replication_literal(r"a\b"), r"'a\b'");
    }

    #[test]
    fn the_first_wal_row_refuses_a_segment_size_that_is_not_a_power_of_two() {
        let row = |size: &str| vec![Some("0/1000".into()), Some("0/0".into()), Some(size.into())];
        assert!(matches!(
            uncached_wal_row("s", &row("16777216")),
            Ok((_, _, 16_777_216))
        ));
        for bad in ["0", "524288", "3145728", "2147483648"] {
            assert!(matches!(
                uncached_wal_row("s", &row(bad)),
                Err(Error::Protocol(Unexpected::BadWalSegmentSize))
            ));
        }
    }

    #[test]
    fn a_segment_size_that_is_not_a_power_of_two_from_1_mib_to_1_gib_is_refused() {
        assert!(matches!(wal_segment_size(Some("16777216")), Ok(16_777_216)));
        assert!(wal_segment_size(Some("1073741824")).is_ok());
        assert!(matches!(
            wal_segment_size(None),
            Err(Error::Protocol(Unexpected::NoWalSegmentSize))
        ));
        for bad in ["0", "524288", "3145728", "2147483648"] {
            assert!(matches!(
                wal_segment_size(Some(bad)),
                Err(Error::Protocol(Unexpected::BadWalSegmentSize))
            ));
        }
    }

    #[test]
    fn a_record_ends_before_the_next_page_header() {
        let segment = 16 << 20;
        for (insert, end) in [
            (0x1_0000_0110, 0x1_0000_0110),
            (0x1_0000_2018, 0x1_0000_2000),
            (0x1_0100_0028, 0x1_0100_0000),
            // Past a short header a record can end at 40, and at 24 is a
            // long header's inside.
            (0x1_0000_2028, 0x1_0000_2028),
            (0x1_0100_0018, 0x1_0100_0018),
        ] {
            assert_eq!(record_end(Lsn(insert), segment), Lsn(end), "{insert:x}");
        }
    }

    #[test]
    fn read_wal_sql_omits_pg_settings_when_segment_size_cached() {
        let uncached = read_wal_sql("slot_a", false);
        assert!(uncached.contains("pg_settings"));
        assert!(uncached.contains("wal_segment_size"));
        let cached = read_wal_sql("slot_a", true);
        assert!(!cached.contains("pg_settings"));
        assert!(!cached.contains("wal_segment_size"));
        assert!(cached.contains("pg_current_wal_insert_lsn()"));
        assert!(cached.contains("restart_lsn"));
    }
}
