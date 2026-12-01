//! The PostgreSQL client against a fake server: the start, queries,
//! copies and the replication stream. Each error that a broken or hostile
//! server can cause is here, and the reading of the server's WAL.
//! What the stream reports is tested apart from any server, in
//! `stream.rs`.

use std::env;
use std::io::Write;
use std::net::TcpListener;
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use std::{slice, thread};

use straum_app::{LoadCounts, Lsn, Source};
use straum_domain::{Spec, Store};

use super::references::*;
use super::support::*;
use crate::Dsn;
use crate::decode::Decoder;
use crate::source::{Replication, WAL_READ_TIMEOUT, plain, read_wal};
use crate::stream::{Reader, Stream};
use crate::wire::{CONNECT_TIMEOUT, Connection, ConnectionKind};

#[test]
fn connection_errors() {
    let pg = postgres();
    let spec = straum_notation::parse(&SPEC.replace("$S", "p")).unwrap();
    sign_in_needs_the_right_password(&pg, &spec);
    let mut db = Db::new(&pg, "errors", "");
    a_failed_query_keeps_the_connection(&mut db);
    nothing_listens_on_port_1(&spec);
    an_error_brings_its_detail(&mut db);
    nothing_to_read_before_open(&db, &spec);
}

/// A wrong password, and a DSN with none, fail to sign in. The role's
/// password is new to this run, so no password in the environment or a
/// password file knows it.
fn sign_in_needs_the_right_password(pg: &PostgresContainer, spec: &Spec) {
    let mut source = source_over(pg.dsn_as("postgres", "wrong"), "p", Replication::Logical);
    let error = source.open(spec).unwrap_err().to_string();
    assert!(
        error.contains("password authentication failed for user \"postgres\""),
        "{error}"
    );

    let since = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    let mut admin = Connection::connect(&pg.dsn, ConnectionKind::Sql).unwrap();
    admin
        .execute(&format!(
            "CREATE ROLE unknown LOGIN PASSWORD 'p{}'",
            since.as_nanos()
        ))
        .unwrap();
    let bare = pg.dsn_text("unknown", "x").replace(" password=x", "");
    let error = source_over(Dsn::parse(&bare).unwrap(), "p", Replication::Logical)
        .open(spec)
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("no password supplied")
            || error.contains("password authentication failed for user \"unknown\""),
        "{error}"
    );
}

fn a_failed_query_keeps_the_connection(db: &mut Db) {
    let error = db
        .connection
        .execute("SELECT nope")
        .unwrap_err()
        .to_string();
    assert!(
        error.starts_with("PostgreSQL: column \"nope\" does not exist (42703)"),
        "{error}"
    );
    assert_eq!(db.rows("SELECT 1"), [[Some("1".to_owned())]]);
}

/// A connection that fails names where it tried: a port nothing
/// listens on, and a host no name server knows.
fn nothing_listens_on_port_1(spec: &Spec) {
    // libpq's text names a connection that it started; Straum's prefix
    // names one that never started.
    for (dsn, start) in [
        (
            "postgres://straum@127.0.0.1:1/straum",
            "connection to server at \"127.0.0.1\", port 1 failed: ",
        ),
        (
            "postgres://straum@nowhere.invalid:5432/straum",
            "connection to PostgreSQL: could not translate host name \"nowhere.invalid\" to \
             address: ",
        ),
    ] {
        let error = source_over(Dsn::parse(dsn).unwrap(), "p", Replication::Logical)
            .open(spec)
            .unwrap_err()
            .to_string();
        assert!(error.starts_with(start), "{error}");
    }
}

fn an_error_brings_its_detail(db: &mut Db) {
    db.run("CREATE TABLE $S.u (id int PRIMARY KEY); INSERT INTO $S.u VALUES (1)");
    let error = db
        .connection
        .execute("INSERT INTO errors.u VALUES (1)")
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "PostgreSQL: duplicate key value violates unique constraint \"u_pkey\": \
         Key (id)=(1) already exists. (23505)"
    );
}

fn nothing_to_read_before_open(db: &Db, spec: &Spec) {
    let mut idle = db.pg();
    let stopped = "the replication stream stopped";
    let error = idle.next_commit(Duration::ZERO).unwrap_err();
    assert_eq!(error.to_string(), stopped);
    assert_eq!(idle.wal().unwrap_err().to_string(), stopped);
    let mut store = Store::new(spec.clone());
    let trips = spec.fact("trips").unwrap();
    let error = idle.load(
        slice::from_ref(&trips.name),
        &mut store,
        &LoadCounts::default(),
    );
    assert_eq!(error.unwrap_err().to_string(), stopped);
}

/// Each startup turns the session's timeouts off in its options, so a
/// setting on the database or the role never ends the connection before
/// that. It names Straum, UTF-8 and no replication. The dates follow
/// as a `SET`, and no timeout does.
#[test]
fn the_startup_turns_the_timeouts_off() {
    let server = scripted(Vec::new());
    drop(Connection::connect(&server.dsn, ConnectionKind::Sql).unwrap());
    let received = String::from_utf8_lossy(&server.received.join().unwrap()).into_owned();
    for sent in [
        "-c statement_timeout=0 ",
        "-c idle_session_timeout=0 -c transaction_timeout=0\u{0}",
        "application_name\u{0}straum\u{0}",
        "client_encoding\u{0}UTF8\u{0}",
        "SET DateStyle = 'ISO'; SET TimeZone = 'UTC'",
    ] {
        assert!(received.contains(sent), "{sent}: {received:?}");
    }
    assert!(
        !received.contains("SET transaction_timeout"),
        "{received:?}"
    );
    assert!(
        !received.contains("replication\u{0}database"),
        "{received:?}"
    );
}

/// PostgreSQL 16 lacks `transaction_timeout` and ends a startup that names
/// it. Straum then starts again without it, so the setup check can say
/// that the server is too old. Another unknown name fails the start.
#[test]
fn a_server_without_the_transaction_timeout_gets_a_second_startup() {
    let unknown = error_response(
        "42704",
        "unrecognized configuration parameter \"transaction_timeout\"",
    );
    let (dsn, received) = served_twice(&unknown);
    drop(Connection::connect(&dsn, ConnectionKind::Sql).unwrap());
    let [first, second] = received
        .join()
        .unwrap()
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned());
    assert!(first.contains("-c transaction_timeout=0"), "{first:?}");
    assert!(!second.contains("transaction_timeout"), "{second:?}");
    assert!(second.contains("-c statement_timeout=0"), "{second:?}");

    // Another unknown setting fails the start, which no second start
    // follows.
    let other = error_response("42704", "unrecognized configuration parameter \"nope\"");
    let (dsn, _) = served_twice(&other);
    let error = Connection::connect(&dsn, ConnectionKind::Sql)
        .err()
        .unwrap()
        .to_string();
    assert!(
        error.starts_with("connection to server at \"127.0.0.1\"")
            && error.ends_with("ERROR: unrecognized configuration parameter \"nope\""),
        "{error}"
    );
}

/// A fake server that answers its first client's startup with `start`
/// and signs the next one in, and returns what each sent.
fn served_twice(start: &[u8]) -> (Dsn, thread::JoinHandle<[Vec<u8>; 2]>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let dsn = fake_dsn(&listener);
    let start = start.to_vec();
    let received = thread::spawn(move || {
        [
            serve(&listener, &start, now(set_done()), Vec::new()),
            serve(&listener, &signed_in(), now(set_done()), Vec::new()),
        ]
    });
    (dsn, received)
}

/// A server that takes the socket and then says nothing fails the start
/// at the connect timeout, not never, naming the server's host and port.
#[test]
fn a_silent_server_fails_the_start() {
    let silence = CONNECT_TIMEOUT * 6;
    let server = silent(silence);
    let clock = Instant::now();
    let error = Connection::connect(&server.dsn, ConnectionKind::Sql)
        .err()
        .unwrap();
    assert!(clock.elapsed() < silence, "the start waited out the server");
    assert_eq!(
        error.to_string(),
        format!(
            "connection to server at \"127.0.0.1\", port {} failed: \
             timeout expired",
            server.port
        )
    );
}

/// What a wait for a timeout may end before it.
const SLACK: Duration = Duration::from_millis(100);

/// A server that falls silent after the sign-in, before it answers the
/// `SET` of the dates, fails the start. It fails at the connect timeout,
/// as a server silent before the sign-in does. An answer within the
/// timeout starts the connection.
#[test]
fn a_server_silent_after_the_sign_in_fails_the_start() {
    let silence = CONNECT_TIMEOUT * 3;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let dsn = fake_dsn(&listener);
    let port = listener.local_addr().unwrap().port();
    thread::spawn(move || {
        serve(
            &listener,
            &signed_in(),
            later(silence, set_done()),
            Vec::new(),
        )
    });
    let clock = Instant::now();
    let error = Connection::connect(&dsn, ConnectionKind::Sql)
        .err()
        .unwrap();
    assert!(clock.elapsed() < silence, "the start waited out the server");
    // The poll counts whole milliseconds, so it may end one early.
    assert!(
        clock.elapsed() >= CONNECT_TIMEOUT.saturating_sub(SLACK),
        "{:?}",
        clock.elapsed()
    );
    assert_eq!(
        error.to_string(),
        format!(
            "connection to PostgreSQL: PostgreSQL at 127.0.0.1:{port} sent nothing for 10 s \
             while the connection started"
        )
    );
    assert!(crate::wire::timed_out(&match error {
        crate::error::Error::Io(error) => error,
        other => panic!("{other}"),
    }));

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let dsn = fake_dsn(&listener);
    let quick = Duration::from_secs(1);
    thread::spawn(move || {
        serve(
            &listener,
            &signed_in(),
            later(quick, set_done()),
            Vec::new(),
        )
    });
    assert!(Connection::connect(&dsn, ConnectionKind::Sql).is_ok());
}

/// The start takes `PGOPTIONS` before Straum's options, so Straum's win,
/// and `PGCONNECT_TIMEOUT` instead of Straum's 10 s. A test starts this one
/// with the variables set and unset. Run alone, it reads the tester's
/// environment, which `environment_is_overridden` keeps free of them.
#[test]
fn the_start_takes_the_environment() {
    let server = scripted(Vec::new());
    drop(Connection::connect(&server.dsn, ConnectionKind::Sql).unwrap());
    let received = String::from_utf8_lossy(&server.received.join().unwrap()).into_owned();
    let straums = "-c row_security=off";
    let options = match env::var("PGOPTIONS") {
        Ok(user) if !user.is_empty() => format!("options\0{user} {straums}"),
        _ => format!("options\0{straums}"),
    };
    assert!(received.contains(&options), "{received:?}");
    let Ok(seconds) = env::var("PGCONNECT_TIMEOUT") else {
        return;
    };
    let wait = Duration::from_secs(seconds.parse().unwrap());
    let server = silent(CONNECT_TIMEOUT * 3);
    let clock = Instant::now();
    let error = Connection::connect(&server.dsn, ConnectionKind::Sql)
        .err()
        .unwrap()
        .to_string();
    assert!(error.ends_with("timeout expired"), "{error}");
    // libpq's poll counts whole milliseconds, so it may end one early.
    let waited = clock.elapsed();
    assert!(
        wait.saturating_sub(SLACK) <= waited && waited < CONNECT_TIMEOUT,
        "{waited:?}"
    );
}

/// A run with `PGOPTIONS` and `PGCONNECT_TIMEOUT` set, and one with
/// neither, of [`the_start_takes_the_environment`].
#[test]
fn the_environment_reaches_the_start() {
    let set = [
        ("PGOPTIONS", "-c search_path=pg_catalog"),
        ("PGCONNECT_TIMEOUT", "2"),
    ];
    for variables in [&set[..], &[]] {
        let test = "tests::protocol::the_start_takes_the_environment";
        let output = run_alone(test, variables).env(CHILD, "1").output().unwrap();
        let printed = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{variables:?}: {printed}");
        assert!(printed.contains("1 passed"), "{variables:?}: {printed}");
    }
}

/// The service file that the DSN names gives the keys that it leaves out,
/// with its startup options and its `connect_timeout`. The options go
/// before Straum's, so Straum's win. A test runs this one alone, with
/// `PGSERVICEFILE` naming a service of a fake server and one of a silent
/// server.
#[test]
#[ignore = "a_service_file_reaches_the_start runs it with its own environment"]
fn a_service_gives_its_keys() {
    let scripted = Dsn::parse("service=straum_scripted").unwrap();
    drop(Connection::connect(&scripted, ConnectionKind::Sql).unwrap());
    let silent = Dsn::parse("service=straum_silent").unwrap();
    let clock = Instant::now();
    let error = Connection::connect(&silent, ConnectionKind::Sql)
        .err()
        .unwrap()
        .to_string();
    assert!(error.ends_with("timeout expired"), "{error}");
    // The service's 2 s, well before Straum's 10 s.
    assert!(
        clock.elapsed() < CONNECT_TIMEOUT / 2,
        "{:?}",
        clock.elapsed()
    );
}

/// A run of [`a_service_gives_its_keys`], whose services set a
/// `connect_timeout` of 2 s and startup options of their own.
#[test]
fn a_service_file_reaches_the_start() {
    let server = scripted(Vec::new());
    let silent = silent(CONNECT_TIMEOUT * 3);
    let mut services = Vec::new();
    for (name, port) in [
        ("straum_scripted", server.port),
        ("straum_silent", silent.port),
    ] {
        services.push(format!(
            "[{name}]\nhost=127.0.0.1\nport={port}\nuser=straum\npassword={PASSWORD}\n\
             dbname=straum\nsslmode=disable\nconnect_timeout=2\noptions=-c work_mem=7MB\n"
        ));
    }
    let file = TempFile::new("services.conf", services.concat().as_bytes());
    let file = file.0.to_str().unwrap();
    let test = "tests::protocol::a_service_gives_its_keys";
    let variables = [(CHILD, "1"), ("PGSERVICEFILE", file)];
    let output = run_alone(test, &variables)
        .arg("--ignored")
        .output()
        .unwrap();
    let printed = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{printed}");
    assert!(printed.contains("1 passed"), "{printed}");
    let received = String::from_utf8_lossy(&server.received.join().unwrap()).into_owned();
    let options = "options\0-c work_mem=7MB -c row_security=off";
    assert!(received.contains(options), "{received:?}");
}

/// A DSN may list several hosts. libpq tries each in turn, and the
/// connection reaches the first that takes it. When none does, the error
/// names each.
#[test]
fn a_list_of_hosts_reaches_the_first_that_answers() {
    let closed = [closed_port(), closed_port()];
    let server = scripted(Vec::new());
    let hosts = "127.0.0.1,127.0.0.1";
    let ports = format!("{},{}", closed[0], server.port);
    let dsn = Dsn::parse(&fake_dsn_text(hosts, &ports)).unwrap();
    let connection = Connection::connect(&dsn, ConnectionKind::Sql).unwrap();
    assert_eq!(connection.place(), format!("127.0.0.1:{}", server.port));
    drop(connection);
    server.received.join().unwrap();
    let ports = format!("{},{}", closed[0], closed[1]);
    let dsn = Dsn::parse(&fake_dsn_text(hosts, &ports)).unwrap();
    let error = Connection::connect(&dsn, ConnectionKind::Sql)
        .err()
        .unwrap()
        .to_string();
    for port in closed {
        let failed = format!("connection to server at \"127.0.0.1\", port {port} failed");
        assert!(error.contains(&failed), "{error}");
    }
}

/// A port on which nothing listens, as far as a test can tell.
fn closed_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

/// Run alone, passes when the environment sets no variable of libpq's
/// that the tests do not override. A test starts it with others.
#[test]
fn the_environment_is_the_tests_own() {
    environment_is_overridden();
}

/// A variable that libpq does not read, as PGDATA, leaves the tests
/// alone. One that it reads and the tests do not override, as PGSERVICE,
/// stops them, naming it.
#[test]
fn only_libpqs_variables_stop_the_tests() {
    let test = "tests::protocol::the_environment_is_the_tests_own";
    let output = run_alone(test, &[("PGDATA", "/nonexistent")])
        .output()
        .unwrap();
    let printed = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{printed}");
    let output = run_alone(test, &[("PGSERVICE", "nonexistent")])
        .output()
        .unwrap();
    let printed = String::from_utf8_lossy(&output.stdout);
    assert!(!output.status.success(), "{printed}");
    assert!(printed.contains("PGSERVICE is set"), "{printed}");
}

/// Once started, a connection waits on a quiet server past the connect
/// timeout, as a replication connection on a quiet database must.
#[test]
fn a_started_connection_waits_past_the_connect_timeout() {
    let mut done = message(b'C', b"SELECT 1\0");
    done.extend(message(b'Z', b"I"));
    let quiet = CONNECT_TIMEOUT + Duration::from_secs(1);
    let mut connection = connect(vec![later(quiet, done)], ConnectionKind::Sql).unwrap();
    connection.execute("SELECT 1").unwrap();
}

/// The errors of a query: what the server sends that a query can't take,
/// and a hang-up. A FATAL error before the hang-up says why.
#[test]
fn query_errors() {
    // CopyInResponse: Straum never copies in.
    let mut connection =
        connect(vec![now(message(b'G', &[0, 0, 0]))], ConnectionKind::Sql).unwrap();
    let error = connection.execute("SELECT 1").unwrap_err().to_string();
    assert_eq!(error, "connection to PostgreSQL: the query started a copy");

    let mut row = 1_i16.to_be_bytes().to_vec();
    row.extend(1_i32.to_be_bytes());
    row.push(0xff);
    let mut reply = text_columns(1);
    reply.extend(message(b'D', &row));
    reply.extend(message(b'C', b"SELECT 1\0"));
    reply.extend(message(b'Z', b"I"));
    let mut connection = connect(vec![now(reply)], ConnectionKind::Sql).unwrap();
    let error = connection.execute("SELECT 1").unwrap_err().to_string();
    assert_eq!(
        error,
        "connection to PostgreSQL: the server sent a value that is not UTF-8"
    );

    // The server hangs up mid-query, between messages and inside one.
    for parts in [Vec::new(), vec![now(b"D".to_vec())]] {
        let mut connection = connect(parts, ConnectionKind::Sql).unwrap();
        let error = connection.execute("SELECT 1").unwrap_err().to_string();
        assert!(
            error
                .starts_with("connection to PostgreSQL: server closed the connection unexpectedly"),
            "{error}"
        );
        // libpq has let the socket go: there is none left to shut.
        assert!(connection.closer().is_err());
    }
    // A FATAL error, then the hang-up: the error says why.
    let fatal = error_response("57P01", "terminating connection");
    let mut connection = connect(vec![now(fatal)], ConnectionKind::Sql).unwrap();
    let error = connection.execute("SELECT 1").unwrap_err().to_string();
    assert_eq!(error, "PostgreSQL: terminating connection (57P01)");
}

#[test]
fn copy_both_errors() {
    let cases = [
        (
            error_response("42704", "replication slot \"x\" does not exist"),
            "PostgreSQL: replication slot \"x\" does not exist (42704)",
        ),
        (
            message(b'C', b"SELECT 1\0"),
            "connection to PostgreSQL: the server started no copy",
        ),
    ];
    for (reply, expected) in cases {
        let mut connection = connect(vec![now(reply)], ConnectionKind::Replication).unwrap();
        let error = connection.copy_both("START_REPLICATION").unwrap_err();
        assert_eq!(error.to_string(), expected);
    }
}

/// A message cut by a read timeout reads whole once the rest comes: each
/// read that times out gives nothing, and loses nothing.
#[test]
fn a_message_split_across_a_read_timeout_reads_whole() {
    // Its tag and its length.
    const MESSAGE_HEADER_BYTES: usize = 5;
    let whole = keepalive(0x18);
    let (first, rest) = whole.split_at(whole.len() / 2);
    let mut started = message(b'W', &[0, 0, 0]);
    started.extend(first);
    let rest = rest.to_vec();
    let (send_rest, rest_asked) = mpsc::channel();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let dsn = fake_dsn(&listener);
    // The server holds the rest back until the test asks for it, so the
    // reads before that see half a message on any machine, however slow.
    let server = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let mut received = Vec::new();
        for (frame, answer) in [
            (Frame::Startup, signed_in()),
            (Frame::Message, set_done()),
            (Frame::Message, started),
        ] {
            assert!(read_frame(&mut socket, &mut received, frame));
            socket.write_all(&answer).unwrap();
        }
        rest_asked.recv().unwrap();
        socket.write_all(&rest).unwrap();
        socket
    });
    let mut connection = Connection::connect(&dsn, ConnectionKind::Replication).unwrap();
    connection.copy_both("START_REPLICATION").unwrap();
    connection.set_read_timeout(Duration::from_millis(50));
    for _ in 0..2 {
        assert!(connection.try_read().unwrap().is_none());
    }
    send_rest.send(()).unwrap();
    let wait = Wait::new("the rest of the message");
    let data = loop {
        if let Some(data) = connection.try_read().unwrap() {
            break data;
        }
        wait.check();
    };
    assert_eq!(data.data(), &whole[MESSAGE_HEADER_BYTES..]);
    drop(server.join().unwrap());
}

/// A stream from a fake server that sends `parts` once it has started.
fn scripted_stream(parts: Vec<Part>) -> Stream {
    let mut start = message(b'N', b"SNOTICE\0Mstarting\0\0");
    start.extend(message(b'W', &[0, 0, 0]));
    let mut script = vec![now(start)];
    script.extend(parts);
    let server = scripted(script);
    let mut connection = Connection::connect(&server.dsn, ConnectionKind::Replication).unwrap();
    connection.copy_both("START_REPLICATION").unwrap();
    Stream::start(
        connection,
        Reader::Logical(Decoder::new(Vec::new(), ROW_LIMIT, STREAM_MEMORY)),
        Lsn(0x10),
        STREAM_MEMORY,
    )
    .unwrap()
}

#[test]
fn stream_errors() {
    let cases = [
        (copy_data(b"x"), "unknown pgoutput tag 'x'"),
        (copy_data(b"w"), "pgoutput message ends early"),
        (
            error_response("57P01", "terminating connection"),
            "PostgreSQL: terminating connection (57P01)",
        ),
        (
            message(b'c', b""),
            "PostgreSQL sent a message that ended the stream",
        ),
        (
            Vec::new(),
            "connection to PostgreSQL: server closed the connection unexpectedly",
        ),
    ];
    for (reply, expected) in cases {
        let mut fake = scripted_stream(vec![now(reply)]);
        let error = fake.next(LONG).unwrap_err().to_string();
        assert!(error.starts_with(expected), "{error}");
    }
}

/// A load checks the stream between batches: a stream that failed gives
/// its error, one that is only quiet gives nothing.
#[test]
fn a_check_of_the_stream_gives_its_failure() {
    let mut quiet = scripted_stream(vec![later(LONG, Vec::new())]);
    assert!(quiet.check().is_ok());
    let fatal = error_response("57P01", "terminating connection");
    let mut failed = scripted_stream(vec![now(fatal)]);
    let wait = Wait::new("the stream to fail");
    let error = loop {
        if let Err(error) = failed.check() {
            break error;
        }
        wait.poll();
    };
    assert_eq!(
        error.to_string(),
        "PostgreSQL: terminating connection (57P01)"
    );
}

/// A walsender's notice or a setting it reports, which any backend may
/// send at any time, passes by: the stream goes on.
#[test]
fn notices_and_settings_on_the_stream_pass_by() {
    let quiet = later(Duration::from_secs(2), keepalive(0x18));
    let mut fake = scripted_stream(vec![
        now(message(b'N', b"SWARNING\0Mwatch out\0\0")),
        now(message(b'S', b"TimeZone\0UTC\0")),
        quiet,
    ]);
    assert_eq!(fake.next(Duration::from_millis(300)).unwrap(), None);
    // Any other message still ends it.
    let mut ended = scripted_stream(vec![now(message(b'c', b""))]);
    assert!(ended.next(LONG).is_err());
}

/// Under `synchronous_commit = off` a commit is acknowledged before its
/// WAL is written, so the reading counts WAL as inserted: Straum is behind
/// until it has the commit, and catches up once the WAL writer writes it.
#[test]
fn an_asynchronous_commit_counts_before_it_is_written() {
    let pg = postgres();
    let mut db = Db::new(&pg, "async", TABLES);
    db.run("ALTER SYSTEM SET wal_writer_delay = '10s'");
    db.run("SELECT pg_reload_conf()");
    let spec = db.spec(SPEC);
    let mut source = db.pg();
    source.open(&spec).unwrap();
    db.run(&format!(
        "SET synchronous_commit = off; {}",
        Rng::new(1).trip(1)
    ));
    let acknowledged = db.insert_lsn();
    let wal = source.wal().unwrap();
    assert!(wal.written >= acknowledged, "{wal:?} {acknowledged:?}");
    assert!(wal.applied < wal.written, "{wal:?}");

    let commit = source.next_commit(3 * LONG).unwrap().unwrap();
    assert!(commit.lsn <= acknowledged);
    assert_eq!(
        source.next_commit(Duration::from_millis(100)).unwrap(),
        None
    );
    // Written out, not a `Wait`: a failure here shows the reading that
    // never caught up.
    let deadline = Instant::now() + 3 * LONG;
    loop {
        let wal = source.wal().unwrap();
        if wal.applied >= wal.written {
            break;
        }
        assert!(Instant::now() < deadline, "never caught up: {wal:?}");
        thread::sleep(WAIT_POLL);
    }
}

/// A commit with no changes, as `XLogData` messages.
#[test]
fn reads_the_servers_wal() {
    let pg = postgres();
    let mut db = Db::new(&pg, "wal", TABLES);
    let spec = db.spec(SPEC);
    let mut source = db.pg();
    let start = source.open(&spec).unwrap().start;
    // Everything before the start is applied, and idle WAL after it may
    // be since.
    let wal = source.wal().unwrap();
    assert!(wal.applied >= start, "{wal:?}");
    assert!(wal.restart <= start && start <= wal.written, "{wal:?}");

    db.run(&Rng::new(1).trip(1));
    let commit = source.next_commit(LONG).unwrap().unwrap();
    assert!(source.wal().unwrap().written >= commit.lsn);
    // Asking for the next commit says this one is applied, and the stream
    // counts it within a status interval.
    assert_eq!(
        source.next_commit(Duration::from_millis(100)).unwrap(),
        None
    );
    let wait = Wait::new("the commit to count as applied");
    while source.wal().unwrap().applied < commit.lsn {
        wait.poll();
    }

    // The reading's connection dies; the next reading connects again.
    db.run(
        "SELECT pg_terminate_backend(pid) FROM pg_stat_activity
          WHERE backend_type = 'client backend' AND application_name = 'straum'
            AND pid <> pg_backend_pid()",
    );
    // The reading tries once more on a new connection, and gets through.
    assert!(source.wal().unwrap().applied >= commit.lsn);

    // A slot the server doesn't have.
    let mut connection = Connection::connect(&pg.dsn, ConnectionKind::Sql).unwrap();
    let error = read_wal(&mut connection, "nope", Lsn(0), start)
        .unwrap_err()
        .to_string();
    assert_eq!(
        error,
        "slot nope is gone: PostgreSQL ended its session; the server log says why"
    );
}

/// A publication whose name holds a backslash and a quote streams: the
/// grammar of a replication command does not accept an `E'...'` string.
#[test]
fn a_publication_named_with_a_backslash_streams() {
    let pg = postgres();
    let mut db = Db::new(&pg, "backslash", TABLES);
    db.run(r#"CREATE PUBLICATION "a\b'c" FOR TABLE $S.zones, $S.trips, $S.logins"#);
    let spec = db.spec(SPEC);
    let mut source = source_over(db.dsn.clone(), r"a\b'c", Replication::Logical);
    source.open(&spec).unwrap();
    let before_commit = db.run_committed(&Rng::new(1).trip(1));
    let commit = source.next_commit(LONG).unwrap().unwrap();
    assert!(commit.lsn > before_commit, "{commit:?}");

    // A name one character off is not that publication.
    let mut other = source_over(db.dsn.clone(), r"a\b'd", Replication::Logical);
    let error = other.open(&spec).unwrap_err().to_string();
    assert_eq!(
        error,
        r"publication a\b'd does not exist; run the SQL straum plan prints"
    );
}

/// The reply to the reading of the WAL: the insert position, the slot's
/// restart position, and the segment size.
fn wal_reply() -> Vec<u8> {
    wal_reply_of(["0/3000000", "0/1000000", "16777216"])
}

/// The reply to the reading of the WAL, with `columns` as its row.
fn wal_reply_of(columns: [&str; 3]) -> Vec<u8> {
    let mut row = i16::try_from(columns.len()).unwrap().to_be_bytes().to_vec();
    for value in columns {
        row.extend(i32::try_from(value.len()).unwrap().to_be_bytes());
        row.extend(value.as_bytes());
    }
    let mut reply = text_columns(columns.len());
    reply.extend(message(b'D', &row));
    reply.extend(message(b'C', b"SELECT 1\0"));
    reply.extend(message(b'Z', b"I"));
    reply
}

/// `RowDescription` of `width` text columns.
fn text_columns(width: usize) -> Vec<u8> {
    let mut description = i16::try_from(width).unwrap().to_be_bytes().to_vec();
    for column in 0..width {
        description.extend(format!("c{column}\0").as_bytes());
        // Table, column number, type, length, modifier, text format.
        description.extend([0; 4]);
        description.extend([0; 2]);
        description.extend(25_i32.to_be_bytes());
        description.extend((-1_i16).to_be_bytes());
        description.extend((-1_i32).to_be_bytes());
        description.extend([0; 2]);
    }
    message(b'T', &description)
}

/// The reading of the WAL fails once its server stays silent for the
/// read timeout, so the lag it no longer moves can grow; a server that
/// answers within the timeout is read.
#[test]
fn a_silent_server_fails_the_reading_of_the_wal() {
    let slack = Duration::from_secs(2);
    let just_within = WAL_READ_TIMEOUT.saturating_sub(slack);
    let quiet = scripted(vec![later(WAL_READ_TIMEOUT * 3, Vec::new())]);
    let mut connection = None;
    let reading = plain(&mut connection, &quiet.dsn).unwrap();
    let clock = Instant::now();
    assert!(read_wal(reading, "straum", Lsn(0), Lsn(0)).is_err());
    assert!(clock.elapsed() >= just_within);
    assert!(
        clock.elapsed() < WAL_READ_TIMEOUT + slack,
        "the reading waited out the server"
    );

    let slow = scripted(vec![later(just_within, wal_reply())]);
    let mut connection = None;
    let reading = plain(&mut connection, &slow.dsn).unwrap();
    let wal = read_wal(reading, "straum", Lsn(0), Lsn(0x200_0000)).unwrap();
    assert_eq!(
        (wal.applied, wal.restart),
        (Lsn(0x200_0000), Lsn(0x100_0000))
    );
}

/// Retained WAL counts from where the slot was made, as the watchdog
/// counts it: a physical slot's restart point before that is the
/// server's to recycle. A restart point after it counts from there.
#[test]
fn retained_wal_counts_from_where_the_slot_was_made() {
    let restart = Lsn(0x100_0000);
    for (from, counted_from) in [
        (Lsn(0x180_0000), Lsn(0x180_0000)),
        (Lsn(0x80_0000), restart),
    ] {
        let server = scripted(vec![now(wal_reply())]);
        let mut connection = None;
        let reading = plain(&mut connection, &server.dsn).unwrap();
        let wal = read_wal(reading, "straum", from, Lsn(0)).unwrap();
        assert_eq!(wal.restart, counted_from, "from {from}");
    }
}

/// A row for the slot whose values do not read is no WAL position, not a
/// slot that is gone.
#[test]
fn a_slot_row_that_does_not_read_is_no_wal_position() {
    let reply = wal_reply_of(["x", "0/1000000", "16777216"]);
    let server = scripted(vec![now(reply)]);
    let mut connection = None;
    let reading = plain(&mut connection, &server.dsn).unwrap();
    let error = read_wal(reading, "straum", Lsn(0), Lsn(0))
        .unwrap_err()
        .to_string();
    assert_eq!(error, "PostgreSQL sent no WAL position for slot straum");
}

#[test]
fn the_stream_waits_at_most_the_wait() {
    // The server stays quiet past the wait.
    let quiet = later(Duration::from_secs(2), keepalive(0x18));
    let mut fake = scripted_stream(vec![quiet]);
    let clock = Instant::now();
    assert_eq!(fake.next(Duration::from_millis(200)).unwrap(), None);
    assert!(clock.elapsed() >= Duration::from_millis(200));
}
