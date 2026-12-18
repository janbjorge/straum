//! The watchdog: whatever the writer does, Straum's slot never holds more
//! WAL than `--max-retained-wal` for longer than a watchdog round, and a
//! watchdog that can't read the slot ends the stream. The tests against
//! PostgreSQL run as a role with only `REPLICATION` and `SELECT`, as on a
//! managed server, so ending its own session must work without a
//! superuser. The clock's test runs against fake servers that never
//! answer.

use std::fmt::Write as _;
use std::io;
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use straum_app::{Lsn, Source};

use super::references::*;
use super::support::*;
use crate::Dsn;
use crate::error::Error;
use crate::source::{Postgres, Replication, parse_lsn};
use crate::watchdog::{Closers, UNWATCHED, Verdict, Watchdog, Watching, past_limit};
use crate::wire::{CONNECT_TIMEOUT, Connection, ConnectionKind};

/// Counts every byte of WAL a slot keeps, as for a logical slot.
const ALL_WAL: Lsn = Lsn(0);
/// A `--max-retained-wal` the filler passes: 8 MiB.
const SMALL_LIMIT_BYTES: u64 = 8 << 20;
/// About 20 MiB of WAL, written by the superuser beside Straum.
const FILLER: &str = "CREATE TABLE $S.filler AS
    SELECT repeat('x', 1000) AS pad FROM generate_series(1, 20000)";
/// About 20 MiB more WAL into the filler's table.
const FILLER_MORE: &str = "INSERT INTO $S.filler
    SELECT repeat('x', 1000) FROM generate_series(1, 20000)";
/// How often [`stream_reading_nothing`] looks at the walsender.
const STUCK_SAMPLE: Duration = Duration::from_millis(500);
/// Samples in a row a walsender must sit still to count as blocked.
const STUCK_SAMPLES: u32 = 3;
/// `net.ipv4.tcp_wmem` in the server's container: send buffers of at
/// most 16 KiB, far below one message of WAL, so a walsender whose client
/// reads nothing has no room for its FATAL either.
const SMALL_SEND_BUFFERS: &str = "4096 16384 16384";
/// Commits more than the stream's queue holds, so its thread waits on a
/// writer that applies nothing.
const QUEUE_FILLING_COMMITS: u64 = 100;
/// Watchdog rounds a slot within its limit is left to run.
const ROUNDS: Duration = Duration::from_secs(3);
/// How long the watchdog may go unread in the tests that cut it off.
const SHORT_UNWATCHED: Duration = Duration::from_secs(2);
/// How long the fakes in the clock's test stay silent: longer than any
/// timeout of Straum's.
const SILENCE: Duration = Duration::from_secs(60);

/// The limit itself is within it; one byte more is past.
#[test]
fn a_slot_is_past_the_limit_only_above_it() {
    let limit = SMALL_LIMIT_BYTES;
    assert_eq!(past_limit(0, limit), None);
    assert_eq!(past_limit(limit, limit), None);
    assert_eq!(
        past_limit(limit + 1, limit),
        Some(Verdict::Retained {
            retained: limit + 1,
            limit
        })
    );
}

/// A reader stuck in a start that never ends still leaves the stream a
/// bound. The clock ends it after `unwatched`, long before the connect
/// timeout gives up, and shuts the stream's sockets.
#[test]
fn the_clock_ends_the_stream_while_the_reader_hangs() {
    let stalled = silent(SILENCE);
    let stream_server = scripted(vec![later(SILENCE, Vec::new())]);
    let mut stream = Connection::connect(&stream_server.dsn, ConnectionKind::Sql).unwrap();
    stream.set_read_timeout(SHORT_UNWATCHED);
    let load_server = scripted(vec![later(SILENCE, Vec::new())]);
    let mut load = Connection::connect(&load_server.dsn, ConnectionKind::Sql).unwrap();
    load.set_read_timeout(SHORT_UNWATCHED);
    let watching = Watching {
        max_retained_wal: SMALL_LIMIT_BYTES,
        unwatched: SHORT_UNWATCHED,
    };
    let clock = Instant::now();
    let closers = Closers {
        stream: vec![stream.closer().unwrap()],
        load: Some(load.closer().unwrap()),
    };
    let watchdog =
        Watchdog::start(&stalled.dsn, "straum_stalled", ALL_WAL, watching, closers).unwrap();
    let verdict = loop {
        if let Some(verdict) = watchdog.verdict() {
            break verdict;
        }
        assert!(
            clock.elapsed() < CONNECT_TIMEOUT,
            "the clock waited on the reader"
        );
        thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(
        verdict,
        Verdict::Unwatched {
            unwatched: SHORT_UNWATCHED
        }
    );
    // A shut socket fails at once rather than at its read timeout.
    for (name, connection) in [("stream", &mut stream), ("load", &mut load)] {
        let clock = Instant::now();
        assert!(connection.execute("SELECT 1").is_err(), "{name}");
        assert!(
            clock.elapsed() < SHORT_UNWATCHED,
            "the {name} socket stayed open"
        );
    }
}

/// A session that keeps its socket open, whatever its client does, still
/// loses the slot: PostgreSQL ends it at the watchdog's word.
#[test]
fn ends_the_session_that_owns_the_slot() {
    let pg = postgres();
    let mut db = Db::new(&pg, "owner", TABLES);
    let dsn = reader(&mut db, &pg);
    let mut owner = Connection::connect(&dsn, ConnectionKind::Replication).unwrap();
    owner
        .rows("CREATE_REPLICATION_SLOT straum_owned TEMPORARY LOGICAL pgoutput")
        .unwrap();
    let watching = Watching {
        max_retained_wal: SMALL_LIMIT_BYTES,
        unwatched: UNWATCHED,
    };
    let watchdog =
        Watchdog::start(&dsn, "straum_owned", ALL_WAL, watching, Closers::default()).unwrap();
    db.run(FILLER);
    assert_slot_goes(&mut db, "the slot outlived the limit");
    assert!(matches!(
        watchdog.verdict(),
        Some(Verdict::Retained {
            limit: SMALL_LIMIT_BYTES,
            ..
        })
    ));
    assert!(
        owner.execute("SELECT 1").is_err(),
        "the owner's session lived"
    );
}

/// Within the limit the watchdog leaves the owner's session alone.
#[test]
fn leaves_the_session_that_owns_a_slot_within_the_limit() {
    let pg = postgres();
    let mut db = Db::new(&pg, "ownerkept", TABLES);
    let dsn = reader(&mut db, &pg);
    let mut owner = Connection::connect(&dsn, ConnectionKind::Replication).unwrap();
    owner
        .rows("CREATE_REPLICATION_SLOT straum_kept TEMPORARY LOGICAL pgoutput")
        .unwrap();
    let watching = Watching {
        max_retained_wal: MAX_RETAINED_WAL_BYTES,
        unwatched: UNWATCHED,
    };
    let watchdog =
        Watchdog::start(&dsn, "straum_kept", ALL_WAL, watching, Closers::default()).unwrap();
    db.run(FILLER);
    thread::sleep(ROUNDS);
    assert_eq!(watchdog.verdict(), None);
    assert_eq!(straum_slots(&mut db), 1, "the slot ended within the limit");
    owner.execute("SELECT 1").unwrap();
}

/// A walsender whose client reads nothing takes one
/// `pg_terminate_backend`, then blocks sending the client its FATAL and
/// keeps the slot. The watchdog asks each round until the slot is gone,
/// so even that walsender ends, with no socket of its stream to shut.
/// Whether the first ask falls short is left untested: Docker's port
/// forwarder on the host sometimes takes in the full socket's bytes, and
/// then the FATAL goes out and the walsender ends at the first ask.
#[test]
fn ends_a_walsender_whose_client_reads_nothing() {
    let pg = postgres_with_small_send_buffers();
    let mut db = Db::new(&pg, "endedagain", TABLES);
    let dsn = reader(&mut db, &pg);
    let (_stream, _) = stream_reading_nothing(&mut db, &dsn, "straum_endedagain");
    let watching = Watching {
        max_retained_wal: SMALL_LIMIT_BYTES,
        unwatched: UNWATCHED,
    };
    let watchdog = Watchdog::start(
        &dsn,
        "straum_endedagain",
        ALL_WAL,
        watching,
        Closers::default(),
    )
    .unwrap();
    assert_slot_goes(&mut db, "the walsender outlived the watchdog");
    assert!(matches!(watchdog.verdict(), Some(Verdict::Retained { .. })));
}

/// A physical slot keeps WAL from the redo point, before it was made;
/// that WAL is the server's to recycle at its next checkpoint, so the
/// watchdog counts only what came after. Past the limit after it, the
/// slot still ends.
#[test]
fn counts_a_physical_slots_wal_from_where_it_was_made() {
    let pg = postgres_at_replica(&tag());
    let mut db = Db::new(&pg, "made", TABLES);
    let dsn = reader(&mut db, &pg);
    db.run("CHECKPOINT");
    db.run(FILLER);
    let mut owner = Connection::connect(&dsn, ConnectionKind::Replication).unwrap();
    owner
        .rows("CREATE_REPLICATION_SLOT straum_made TEMPORARY PHYSICAL (RESERVE_WAL)")
        .unwrap();
    let made = db.rows("SELECT pg_current_wal_lsn()::text");
    let made = parse_lsn(made[0][0].as_deref().unwrap()).unwrap();
    let watching = Watching {
        max_retained_wal: SMALL_LIMIT_BYTES,
        unwatched: UNWATCHED,
    };
    let watchdog =
        Watchdog::start(&dsn, "straum_made", made, watching, Closers::default()).unwrap();
    thread::sleep(ROUNDS);
    assert_eq!(watchdog.verdict(), None, "older WAL counted");
    assert_eq!(straum_slots(&mut db), 1, "the slot ended for older WAL");
    db.run(FILLER_MORE);
    assert_slot_goes(&mut db, "the slot outlived the limit");
    assert!(matches!(watchdog.verdict(), Some(Verdict::Retained { .. })));
}

/// A writer that stops applying leaves the stream's thread answering the
/// server with the same position, which keeps `wal_sender_timeout` from
/// ever ending the session: only the watchdog ends the slot.
#[test]
fn ends_a_logical_slot_a_stuck_writer_holds() {
    let pg = postgres();
    writer_stuck(&pg, "logicalstuck", Replication::Logical);
}

/// The same on the physical stream.
#[test]
fn ends_a_physical_slot_a_stuck_writer_holds() {
    let pg = postgres_at_replica(&tag());
    writer_stuck(&pg, "physicalstuck", PHYSICAL);
}

/// A watchdog that can't connect again ends the stream rather than leave
/// the slot unwatched.
#[test]
fn ends_the_stream_when_the_watchdog_cannot_read_the_slot() {
    let pg = postgres_at_replica(&tag());
    watchdog_cut_off(&pg, "unwatched", Reconnect::Refused);
}

/// A watchdog whose session ends connects again, and the stream goes on.
#[test]
fn keeps_the_stream_when_the_watchdog_connects_again() {
    let pg = postgres_at_replica(&tag());
    watchdog_cut_off(&pg, "rewatched", Reconnect::Allowed);
}

/// Loads, fills the stream's queue with commits nobody applies, writes
/// the filler, and checks the slot ends and the writer then hears why.
fn writer_stuck(pg: &PostgresContainer, name: &str, replication: Replication) {
    let mut db = Db::new(pg, name, TABLES);
    let mut source = Postgres::new(
        reader(&mut db, pg),
        name,
        ROW_LIMIT,
        SMALL_LIMIT_BYTES,
        replication,
        STREAM_MEMORY,
    );
    let spec = db.spec(SPEC);
    source.open(&spec).unwrap();
    load_all(&mut source, &spec).unwrap();
    // The first call starts the stream; nothing applies after it.
    source.next_commit(Duration::ZERO).unwrap();
    for id in 1..=QUEUE_FILLING_COMMITS {
        db.run(&format!(
            "INSERT INTO $S.trips (id, at) VALUES ({id}, '2024-01-15')"
        ));
    }
    db.run(FILLER);
    if let Err(timeline) = slot_timeline(&mut db) {
        // The verdict the watchdog recorded, if any, or the stream's error.
        let watchdog = source.guard.blame(Error::Stopped);
        panic!("{name}: the slot outlived the limit; watchdog: {watchdog}\n{timeline}");
    }
    // The writer wakes, takes what was queued, then the reason.
    let wait = Wait::new(&format!("{name}: the stream to end"));
    let error = loop {
        wait.check();
        match source.next_commit(Duration::from_millis(100)) {
            Ok(_) => {}
            Err(error) => break error.to_string(),
        }
    };
    assert!(error.contains("--max-retained-wal"), "{name}: {error}");
}

/// Whether the watchdog may connect again after its session ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reconnect {
    Allowed,
    Refused,
}

/// Ends the watchdog's session, refusing the role new connections or
/// not, and checks the stream ends only when the watchdog can't come back.
fn watchdog_cut_off(pg: &PostgresContainer, name: &str, reconnect: Reconnect) {
    let mut db = Db::new(pg, name, TABLES);
    let mut source = source_over(reader(&mut db, pg), name, PHYSICAL);
    source.guard.watching.unwatched = SHORT_UNWATCHED;
    let spec = db.spec(SPEC);
    source.open(&spec).unwrap();
    // The watchdog connects on its own thread after `open` returns: a
    // limit set before it has its session would keep it from ever
    // reading the slot.
    await_watchdog_session(&mut db);
    if reconnect == Reconnect::Refused {
        db.run("ALTER ROLE reader CONNECTION LIMIT 0");
    }
    end_watchdog_session(&mut db);
    if reconnect == Reconnect::Refused {
        assert_slot_goes(&mut db, &format!("{name}: the slot outlived its watchdog"));
        let error = load_all(&mut source, &spec).unwrap_err().to_string();
        assert!(
            error.contains("couldn't read Straum's slot"),
            "{name}: {error}"
        );
    } else {
        thread::sleep(SHORT_UNWATCHED + ROUNDS);
        assert_eq!(straum_slots(&mut db), 1, "{name}: the stream ended");
        load_all(&mut source, &spec).unwrap();
    }
}

/// Waits until the watchdog has read the slot on a session of its own.
fn await_watchdog_session(db: &mut Db) {
    let wait = Wait::new("the watchdog to read the slot");
    loop {
        let sessions = db.rows(
            "SELECT count(*) FROM pg_stat_activity
             WHERE usename = 'reader' AND query LIKE '%pg_replication_slots%'
               AND query NOT LIKE '%pg_stat_activity%'",
        );
        if sessions[0][0].as_deref() != Some("0") {
            return;
        }
        wait.poll();
    }
}

/// Ends the session the watchdog reads the slot on, once it has read it.
fn end_watchdog_session(db: &mut Db) {
    let wait = Wait::new("the watchdog to read the slot");
    loop {
        let ended = db.rows(
            "SELECT count(pg_terminate_backend(pid)) FROM pg_stat_activity
             WHERE usename = 'reader' AND query LIKE '%pg_replication_slots%'
               AND query NOT LIKE '%pg_terminate_backend%'",
        );
        if ended[0][0].as_deref() != Some("0") {
            return;
        }
        wait.poll();
    }
}

/// A DSN for a role with only what `straum plan` grants, made after a
/// checkpoint so a new slot starts out holding little WAL.
fn reader(db: &mut Db, pg: &PostgresContainer) -> Dsn {
    db.run(
        "CREATE ROLE reader LOGIN REPLICATION PASSWORD 'r'; GRANT USAGE ON SCHEMA $S TO reader;
         GRANT SELECT ON ALL TABLES IN SCHEMA $S TO reader;
         GRANT EXECUTE ON FUNCTION pg_log_standby_snapshot() TO reader;
         CHECKPOINT",
    );
    pg.dsn_as("reader", "r")
}

/// PostgreSQL at `wal_level = replica` with [`SMALL_SEND_BUFFERS`].
fn postgres_with_small_send_buffers() -> PostgresContainer {
    plain(
        image(&tag())
            .with_cmd(&["-c", "wal_level=replica"])
            // The sysctl belongs to the container's own network namespace.
            .with_sysctl("net.ipv4.tcp_wmem", SMALL_SEND_BUFFERS),
    )
}

/// A physical stream on `slot` that reads nothing once started, and its
/// walsender's pid, returned once the walsender's sends have stopped on
/// the full socket. Filler goes on until they do, since how much the
/// sockets between hold differs from host to host.
fn stream_reading_nothing(db: &mut Db, dsn: &Dsn, slot: &str) -> (Connection, String) {
    let mut stream = Connection::connect(dsn, ConnectionKind::Replication).unwrap();
    stream
        .rows(&format!(
            "CREATE_REPLICATION_SLOT {slot} TEMPORARY PHYSICAL RESERVE_WAL"
        ))
        .unwrap();
    let from = db.rows("SELECT pg_current_wal_lsn()")[0][0]
        .clone()
        .unwrap();
    stream
        .copy_both(&format!("START_REPLICATION SLOT {slot} PHYSICAL {from}"))
        .unwrap();
    let walsender = db.rows(&format!(
        "SELECT active_pid FROM pg_replication_slots WHERE slot_name = '{slot}'"
    ))[0][0]
        .clone()
        .unwrap();
    db.run(FILLER);
    // Behind, idle and not sending for a while: a walsender merely slow
    // on a busy host moves within one sample, or reads WAL meanwhile.
    let sent = format!(
        "SELECT r.sent_lsn::text,
            pg_wal_lsn_diff(pg_current_wal_flush_lsn(), r.sent_lsn) > 0,
            a.wait_event = 'WalSenderMain'
         FROM pg_stat_replication r JOIN pg_stat_activity a USING (pid)
         WHERE r.pid = {walsender}"
    );
    let wait = Wait::new("the walsender's sends to stop");
    let mut before = db.rows(&sent);
    let mut steady = 0;
    loop {
        wait.check();
        thread::sleep(STUCK_SAMPLE);
        let now = db.rows(&sent);
        let behind = now[0][1].as_deref() == Some("t");
        let idle = now[0][2].as_deref() == Some("t");
        steady = if behind && idle && now == before {
            steady + 1
        } else {
            0
        };
        if steady == STUCK_SAMPLES {
            return (stream, walsender);
        }
        if !behind {
            db.run(FILLER_MORE);
        }
        before = now;
    }
}

/// Straum's slots on the server.
fn straum_slots(db: &mut Db) -> usize {
    let rows = db.rows("SELECT count(*) FROM pg_replication_slots WHERE slot_name LIKE 'straum%'");
    rows[0][0].as_deref().unwrap().parse().unwrap()
}

/// Each round of [`assert_slot_goes`]: Straum's slots, what WAL they
/// hold and what their sessions wait on.
const SLOT_ROUND: &str = "SELECT s.slot_name, s.active_pid, s.restart_lsn,
        pg_wal_lsn_diff(pg_current_wal_lsn(), s.restart_lsn)::bigint,
        a.state, a.wait_event_type, a.wait_event
    FROM pg_replication_slots s LEFT JOIN pg_stat_activity a ON a.pid = s.active_pid
    WHERE s.slot_name LIKE 'straum%'";

/// Every [`SESSION_EVERY`] rounds: the sessions of Straum's role, the
/// watchdog's among them, and how long ago each began its last query.
const SESSIONS: &str = "SELECT pid, backend_type, state, wait_event,
        (extract(epoch FROM clock_timestamp() - query_start) * 1000)::bigint,
        left(query, 60)
    FROM pg_stat_activity WHERE usename = 'reader' ORDER BY pid";

/// Rounds between two lists of Straum's sessions: about a second.
const SESSION_EVERY: u32 = 10;

/// Waits for Straum's slot to go. Still there after [`LONG`], it fails
/// with `message` and what each round saw, so a failure on a slow runner
/// says where the slot stuck.
fn assert_slot_goes(db: &mut Db, message: &str) {
    if let Err(timeline) = slot_timeline(db) {
        panic!("{message}\n{timeline}");
    }
}

/// Waits for Straum's slot to go: what each round saw if it is still
/// there after [`LONG`].
fn slot_timeline(db: &mut Db) -> Result<(), String> {
    let start = Instant::now();
    let mut timeline = "ms since the wait began  slot  pid  restart_lsn  held  state  wait\n\
        then, each second, Straum's sessions: pid  type  state  wait  ms since its query  query\n"
        .to_owned();
    let mut round = 0;
    while start.elapsed() < LONG {
        let rows = db.rows(SLOT_ROUND);
        if rows.is_empty() {
            return Ok(());
        }
        write_rows(
            &mut timeline,
            &format!("{:>6} ms", start.elapsed().as_millis()),
            &rows,
        );
        if round % SESSION_EVERY == 0 {
            write_rows(&mut timeline, "        ", &db.rows(SESSIONS));
        }
        round += 1;
        thread::sleep(Duration::from_millis(100));
    }
    Err(timeline)
}

/// Writes each of `rows` as a line after `prefix`.
fn write_rows(timeline: &mut String, prefix: &str, rows: &[Vec<Option<String>>]) {
    for row in rows {
        timeline.push_str(prefix);
        for field in row {
            let _ = write!(timeline, "  {}", field.as_deref().unwrap_or("-"));
        }
        timeline.push('\n');
    }
}

/// A TCP forwarder to PostgreSQL that counts accepted connections and
/// connections whose client side is still open. Half-closes only, so
/// `open` drops only when the client closes every descriptor of its
/// socket and sends FIN.
pub(super) struct SocketTracker {
    port: u16,
    taken: Arc<AtomicUsize>,
    open: Arc<AtomicUsize>,
}

impl SocketTracker {
    pub(super) fn to(target: u16) -> SocketTracker {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let taken = Arc::new(AtomicUsize::new(0));
        let open = Arc::new(AtomicUsize::new(0));
        let accepted = Arc::clone(&taken);
        let active = Arc::clone(&open);
        thread::spawn(move || {
            for client in listener.incoming() {
                let Ok(client) = client else {
                    continue;
                };
                accepted.fetch_add(1, Ordering::SeqCst);
                active.fetch_add(1, Ordering::SeqCst);
                let remaining = Arc::clone(&active);
                thread::spawn(move || forward_socket(client, target, remaining));
            }
        });
        SocketTracker { port, taken, open }
    }

    pub(super) fn dsn(&self) -> Dsn {
        Dsn::parse(&format!(
            "host=127.0.0.1 port={} user=postgres password={PASSWORD} dbname=postgres \
             sslmode=disable",
            self.port
        ))
        .unwrap()
    }

    pub(super) fn taken(&self) -> usize {
        self.taken.load(Ordering::SeqCst)
    }

    pub(super) fn open(&self) -> usize {
        self.open.load(Ordering::SeqCst)
    }
}

/// Forwards `client` to `target` with TCP half-close, decrementing `open`
/// only after the client's write half reaches EOF.
fn forward_socket(mut client: TcpStream, target: u16, open: Arc<AtomicUsize>) {
    let Ok(mut server) = TcpStream::connect(("127.0.0.1", target)) else {
        open.fetch_sub(1, Ordering::SeqCst);
        return;
    };
    let (Ok(mut from_client), Ok(mut to_server)) = (client.try_clone(), server.try_clone()) else {
        open.fetch_sub(1, Ordering::SeqCst);
        return;
    };
    thread::spawn(move || {
        let _ = io::copy(&mut from_client, &mut to_server);
        let _ = to_server.shutdown(Shutdown::Write);
        open.fetch_sub(1, Ordering::SeqCst);
    });
    let _ = io::copy(&mut server, &mut client);
    let _ = client.shutdown(Shutdown::Write);
}

/// Once loading ends and streaming begins, the load connection's socket
/// closes completely: the watchdog does not keep its cloned descriptor
/// open for the life of the stream, on either logical or physical streams.
#[test]
fn the_watchdog_releases_the_load_socket_when_streaming_starts() {
    for (name, replication, during_load) in [
        ("loadclose_logical", Replication::Logical, 3usize),
        ("loadclose_physical", PHYSICAL, 4usize),
    ] {
        let pg = match replication {
            Replication::Logical => postgres(),
            Replication::Physical { .. } => postgres_at_replica(&tag()),
            Replication::Reload { .. } => unreachable!("no case here reloads"),
        };
        let db = Db::new(&pg, name, TABLES);
        let tracker = SocketTracker::to(pg.container.port);
        let spec = db.spec(SPEC);
        let mut source = source_over(tracker.dsn(), name, replication);
        source.open(&spec).unwrap();
        let wait = Wait::new(&format!("{name}: watchdog connection to open"));
        while tracker.taken() < during_load {
            wait.poll();
        }
        assert_eq!(tracker.open(), during_load, "{name}");

        load_all(&mut source, &spec).unwrap();
        source.next_commit(Duration::ZERO).unwrap();

        let wait = Wait::within(
            Duration::from_secs(2),
            &format!("{name}: load socket to close"),
        );
        while tracker.open() != during_load - 1 {
            wait.poll();
        }
        assert_eq!(tracker.open(), during_load - 1, "{name}");
    }
}

/// When a WAL reading fails before the stream thread reports an error,
/// `wal()` still reports the watchdog's verdict.
#[test]
fn wal_reading_reports_watchdog_verdict_before_stream_error_arrives() {
    let pg = postgres();
    let mut db = Db::new(&pg, "walblame", TABLES);
    let spec = db.spec(SPEC);
    let mut source = db.pg();
    source.open(&spec).unwrap();
    load_all(&mut source, &spec).unwrap();
    source.next_commit(Duration::ZERO).unwrap();

    // Watch a silent server with no closers, so the watchdog records a
    // verdict while the stream thread stays alive and reports no error.
    let stalled = silent(SILENCE);
    source.guard.watching.unwatched = Duration::from_millis(100);
    source
        .guard
        .watch(&stalled.dsn, "straum_blamed", ALL_WAL, Closers::default())
        .unwrap();
    let wait = Wait::new("watchdog to time out");
    while !matches!(
        source.guard.blame(Error::Stopped),
        Error::Watchdog(Verdict::Unwatched { .. })
    ) {
        wait.poll();
    }

    db.run("ALTER PUBLICATION $S DROP TABLE $S.trips");
    let error = source.wal().unwrap_err().to_string();
    assert!(
        error.contains("couldn't read Straum's slot"),
        "expected watchdog blame, got: {error}"
    );
}
