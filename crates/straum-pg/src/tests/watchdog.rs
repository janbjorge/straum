//! The watchdog: whatever the writer does, Straum's slot never holds more
//! WAL than `--max-retained-wal` for longer than a watchdog round, and a
//! watchdog that can't read the slot ends the stream. The tests against
//! PostgreSQL run as a role with only `REPLICATION` and `SELECT`, as on a
//! managed server, so ending its own session must work without a
//! superuser. The clock's test runs against fake servers that never
//! answer.

use std::thread;
use std::time::{Duration, Instant};

use straum_app::Source;

use super::references::*;
use super::support::*;
use crate::Dsn;
use crate::error::Error;
use crate::source::{Postgres, Replication};
use crate::watchdog::{UNWATCHED, Verdict, Watchdog, Watching, past_limit};
use crate::wire::{CONNECT_TIMEOUT, Connection, ConnectionKind};

/// A `--max-retained-wal` the filler passes: 8 MiB.
const SMALL_LIMIT_BYTES: u64 = 8 << 20;
/// About 20 MiB of WAL, written by the superuser beside Straum.
const FILLER: &str = "CREATE TABLE $S.filler AS
    SELECT repeat('x', 1000) AS pad FROM generate_series(1, 20000)";
/// Commits that the stream's queue holds, and that the stuck writer does
/// not apply.
const UNAPPLIED_COMMITS: u64 = 100;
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
    let mut stream = sql_connection(&stream_server.dsn);
    stream.set_read_timeout(SHORT_UNWATCHED);
    let load_server = scripted(vec![later(SILENCE, Vec::new())]);
    let mut load = sql_connection(&load_server.dsn);
    load.set_read_timeout(SHORT_UNWATCHED);
    let watching = Watching {
        max_retained_wal: SMALL_LIMIT_BYTES,
        unwatched: SHORT_UNWATCHED,
    };
    let clock = Instant::now();
    let closers = vec![stream.closer().unwrap(), load.closer().unwrap()];
    let watchdog = Watchdog::start(&stalled.dsn, "straum_stalled", watching, closers).unwrap();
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
    let watchdog = Watchdog::start(&dsn, "straum_owned", watching, Vec::new()).unwrap();
    db.run(FILLER);
    wait_for_no_slot(&mut db);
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
    let watchdog = Watchdog::start(&dsn, "straum_kept", watching, Vec::new()).unwrap();
    db.run(FILLER);
    thread::sleep(ROUNDS);
    assert_eq!(watchdog.verdict(), None);
    assert_eq!(straum_slots(&mut db), 1, "the slot ended within the limit");
    owner.execute("SELECT 1").unwrap();
}

/// A writer that stops applying leaves the stream's thread answering the
/// server with the same position, which keeps `wal_sender_timeout` from
/// ever ending the session: only the watchdog ends the slot.
#[test]
fn ends_a_slot_that_a_stuck_writer_holds() {
    let pg = postgres();
    let mut db = Db::new(&pg, "stuck", TABLES);
    let mut source = Postgres::new(
        reader(&mut db, &pg),
        "stuck",
        ROW_LIMIT,
        SMALL_LIMIT_BYTES,
        Replication::Logical,
        STREAM_MEMORY,
    );
    let spec = db.spec(SPEC);
    source.open(&spec).unwrap();
    load_all(&mut source, &spec).unwrap();
    // The first call starts the stream; nothing applies after it.
    source.next_commit(Duration::ZERO).unwrap();
    for id in 1..=UNAPPLIED_COMMITS {
        db.run(&format!(
            "INSERT INTO $S.trips (id, at) VALUES ({id}, '2024-01-15')"
        ));
    }
    db.run(FILLER);
    wait_for_no_slot(&mut db);
    // The writer takes what was queued, then the reason.
    let wait = Wait::new("the stream to end");
    let error = loop {
        wait.check();
        match source.next_commit(Duration::from_millis(100)) {
            Ok(_) => {}
            Err(error) => break error.to_string(),
        }
    };
    assert!(error.contains("--max-retained-wal"), "{error}");
}

/// A watchdog that can't connect again ends the stream rather than leave
/// the slot unwatched.
#[test]
fn ends_the_stream_when_the_watchdog_cannot_read_the_slot() {
    let pg = postgres();
    let mut db = Db::new(&pg, "unwatched", TABLES);
    let mut source = watched(&mut db, &pg);
    db.run("ALTER ROLE reader CONNECTION LIMIT 0");
    end_watchdog_session(&mut db);
    wait_for_no_slot(&mut db);
    let error = load_all(&mut source, &db.spec(SPEC)).unwrap_err();
    let error = error.to_string();
    assert!(error.contains("couldn't read Straum's slot"), "{error}");
}

/// A watchdog whose session ends connects again, and the stream goes on.
#[test]
fn keeps_the_stream_when_the_watchdog_connects_again() {
    let pg = postgres();
    let mut db = Db::new(&pg, "rewatched", TABLES);
    let mut source = watched(&mut db, &pg);
    end_watchdog_session(&mut db);
    thread::sleep(SHORT_UNWATCHED + ROUNDS);
    assert_eq!(straum_slots(&mut db), 1, "the stream ended");
    load_all(&mut source, &db.spec(SPEC)).unwrap();
}

/// The sessions on which the watchdog reads the slot.
const WATCHDOG_SESSIONS: &str = "FROM pg_stat_activity
    WHERE usename = 'reader' AND query LIKE '%pg_replication_slots%'";

/// An open source whose watchdog has read the slot on a session of its
/// own, and may go unread for [`SHORT_UNWATCHED`].
fn watched(db: &mut Db, pg: &PostgresContainer) -> Postgres {
    let mut source = source_logical(reader(db, pg), &db.name);
    source.guard.watching.unwatched = SHORT_UNWATCHED;
    source.open(&db.spec(SPEC)).unwrap();
    wait_for(&mut db.connection, &format!("SELECT 1 {WATCHDOG_SESSIONS}"));
    source
}

/// Ends the session on which the watchdog reads the slot.
fn end_watchdog_session(db: &mut Db) {
    db.run(&format!(
        "SELECT pg_terminate_backend(pid) {WATCHDOG_SESSIONS}"
    ));
}

/// A DSN for a role with only what `straum plan` grants, made after a
/// checkpoint so a new slot starts out holding little WAL.
fn reader(db: &mut Db, pg: &PostgresContainer) -> Dsn {
    db.run(
        "CREATE ROLE reader LOGIN REPLICATION PASSWORD 'r'; GRANT USAGE ON SCHEMA $S TO reader;
         GRANT SELECT ON ALL TABLES IN SCHEMA $S TO reader;
         CHECKPOINT",
    );
    pg.dsn_as("reader", "r")
}

/// Straum's slots on the server.
fn straum_slots(db: &mut Db) -> usize {
    let rows = db.rows("SELECT count(*) FROM pg_replication_slots WHERE slot_name LIKE 'straum%'");
    rows[0][0].as_deref().unwrap().parse().unwrap()
}

/// Waits for Straum's slot to go.
fn wait_for_no_slot(db: &mut Db) {
    let wait = Wait::new("Straum's slot to go");
    while straum_slots(db) > 0 {
        wait.poll();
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
        .watch(&stalled.dsn, "straum_blamed", Vec::new())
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
