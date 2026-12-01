//! Connections over TLS: Straum follows a server with ssl on, and each
//! sslmode means what it means to psql. A closer on another thread wakes
//! a read that waits on the server, over TLS, over plain TCP and over a
//! Unix socket.

use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

use super::references::*;
use super::support::*;
use crate::Dsn;
use crate::error::Error;
use crate::wire::{Closer, Connection, ConnectionKind, first_row_value};

#[test]
fn follows_the_database_over_tls() {
    let pg = postgres_tls();
    let mut db = Db::new(&pg, "tls", TABLES);
    let mut rng = Rng::new(11);
    db.run("INSERT INTO $S.zones VALUES (1, 'Queens', 1.5), (2, 'Bronx', NULL)");
    for id in 0..50 {
        db.run(&rng.trip(id));
    }
    db.run(&format!(
        "INSERT INTO $S.logins VALUES (1, to_timestamp({START}), 1)"
    ));
    let mut writer = db.writer(SPEC);
    started(&mut writer);
    compare(&mut db, writer.app(), &taxi_oracles(2)).expect("ready after the load");
    for id in 50..60 {
        db.run(&rng.trip(id));
        applied(&mut writer);
    }
    // Past wal_sender_timeout (4 s): reads time out and keepalives are
    // answered, over TLS.
    thread::sleep(Duration::from_secs(6));
    // An altered table stops the writer; the next one loads again, on a
    // new TLS connection. The new Relation comes with the next change to
    // the table.
    db.run("ALTER TABLE $S.logins ADD COLUMN note text");
    db.run(&format!(
        "INSERT INTO $S.logins VALUES (2, to_timestamp({START}), 1)"
    ));
    applied_or_started_again(&db, SPEC, &mut writer);
    for id in 60..70 {
        db.run(&rng.trip(id));
        applied(&mut writer);
    }
    compare(&mut db, writer.app(), &taxi_oracles(2)).expect("ready");
    let tls = db.rows(
        "SELECT DISTINCT a.backend_type, s.ssl FROM pg_stat_activity a
         JOIN pg_stat_ssl s USING (pid) WHERE a.application_name = 'straum' ORDER BY 1",
    );
    assert_eq!(tls, [over_tls("client backend"), over_tls("walsender")]);
}

/// A `pg_stat_activity` row of `backend_type` that runs over TLS.
fn over_tls(backend_type: &str) -> Vec<Option<String>> {
    vec![Some(backend_type.to_owned()), Some("t".to_owned())]
}

/// Whether the session `dsn` opens runs over TLS, as `pg_stat_ssl` says.
fn ssl(dsn: &str) -> Result<String, Error> {
    let mut connection = Connection::connect(&Dsn::parse(dsn).unwrap(), ConnectionKind::Sql)?;
    let rows = connection.rows("SELECT ssl FROM pg_stat_ssl WHERE pid = pg_backend_pid()")?;
    Ok(rows[0][0].clone().unwrap())
}

/// A DSN of the TLS server at `host`, with `keys` after the sign-in.
pub(super) fn tls_dsn(pg: &PostgresContainer, host: &str, keys: &str) -> String {
    let port = pg.container.port;
    format!("host={host} port={port} user=postgres password={PASSWORD} dbname=postgres {keys}")
}

/// Each sslmode means what it means to psql. No sslmode is libpq's
/// prefer: TLS, with no check of the certificate. require checks none
/// either. verify-ca checks the chain and not the host name; verify-full
/// checks both. The test's CA is unknown to the system's roots, and the
/// certificate names 127.0.0.1, not localhost. A root file that does not
/// exist stands in for a home directory without one.
#[test]
fn each_sslmode_means_what_it_means_to_psql() {
    let pg = postgres_tls();
    let ca = pg.ca.as_ref().unwrap().0.display().to_string();
    let no_roots = "sslrootcert=/nonexistent";
    let cases = [
        ("127.0.0.1", no_roots.to_owned(), "t"),
        ("127.0.0.1", "sslmode=disable".to_owned(), "f"),
        ("127.0.0.1", format!("sslmode=require {no_roots}"), "t"),
        (
            "127.0.0.1",
            format!("sslmode=verify-full sslrootcert={ca}"),
            "t",
        ),
        (
            "localhost",
            format!("sslmode=verify-ca sslrootcert={ca}"),
            "t",
        ),
    ];
    for (host, keys, over_tls) in cases {
        let dsn = tls_dsn(&pg, host, &keys);
        assert_eq!(ssl(&dsn).unwrap(), over_tls, "{host} {keys}");
    }
    let wrong_name = tls_dsn(
        &pg,
        "localhost",
        &format!("sslmode=verify-full sslrootcert={ca}"),
    );
    let error = ssl(&wrong_name).unwrap_err().to_string();
    assert!(
        error.contains("does not match host name \"localhost\""),
        "{error}"
    );
    let unknown_ca = tls_dsn(&pg, "127.0.0.1", "sslmode=verify-full sslrootcert=system");
    let error = ssl(&unknown_ca).unwrap_err().to_string();
    let refused = "connection to server at \"127.0.0.1\"";
    assert!(
        error.starts_with(refused) && error.ends_with("SSL error: certificate verify failed"),
        "{error}"
    );
}

/// A DSN with verify-full and no sslrootcert fails as psql does: libpq
/// looks for the roots in the home directory, which has none. A test runs
/// this one alone, with the server in libpq's variables.
#[test]
#[ignore = "verify_full_looks_in_the_home_directory runs it with its own environment"]
fn verify_full_needs_roots() {
    let home = std::env::var("HOME").unwrap();
    let error = ssl("sslmode=verify-full").unwrap_err().to_string();
    let missing = format!("root certificate file \"{home}/.postgresql/root.crt\" does not exist");
    assert!(error.contains(&missing), "{error}");
    assert_eq!(ssl("").unwrap(), "t");
}

/// A run of [`verify_full_needs_roots`] against the TLS server, with a home
/// directory that holds no roots.
#[test]
fn verify_full_looks_in_the_home_directory() {
    let pg = postgres_tls();
    let port = pg.container.port.to_string();
    let variables = [
        (CHILD, "1"),
        ("PGHOST", "127.0.0.1"),
        ("PGPORT", port.as_str()),
        ("PGUSER", "postgres"),
        ("PGPASSWORD", PASSWORD),
        ("PGDATABASE", "postgres"),
    ];
    let test = "tests::tls::verify_full_needs_roots";
    let output = run_alone(test, &variables)
        .arg("--ignored")
        .output()
        .unwrap();
    let printed = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{printed}");
    assert!(printed.contains("1 passed"), "{printed}");
}

/// With no sslmode, libpq asks for TLS, and goes on without it when the
/// server has none, as it does for psql.
#[test]
fn without_sslmode_a_server_without_tls_is_taken() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port().to_string();
    let server = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let mut received = Vec::new();
        assert!(read_frame(&mut socket, &mut received, Frame::Startup));
        socket.write_all(b"N").unwrap();
        play(
            &mut socket,
            &mut received,
            &signed_in(),
            now(set_done()),
            Vec::new(),
        );
        received
    });
    let dsn =
        fake_dsn_text("127.0.0.1", &port).replace("sslmode=disable", "sslrootcert=/nonexistent");
    Connection::connect(&Dsn::parse(&dsn).unwrap(), ConnectionKind::Sql).unwrap();
    // The request for TLS: its length, 8, and its code, 80877103.
    let asked = [0, 0, 0, 8, 4, 210, 22, 47];
    assert_eq!(server.join().unwrap()[..8], asked);
}

/// A TLS connection refuses a server that answers N to its request for
/// TLS: no startup goes out without TLS, so no password does.
#[test]
fn a_server_without_tls_is_refused() {
    environment_is_overridden();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = thread::spawn(move || serve(&listener, b"N", now(set_done()), Vec::new()));
    let dsn = fake_dsn_text("127.0.0.1", &port.to_string()).replace("disable", "require");
    let error = ssl(&dsn).unwrap_err().to_string();
    assert!(
        error.ends_with("server does not support SSL, but SSL was required"),
        "{error}"
    );
    // The request for TLS, 8 bytes, and nothing after it.
    assert_eq!(server.join().unwrap().len(), 8);
}

/// A closer on another thread wakes a read that waits on the server, over
/// TLS and plain TCP. The read is a query, or a stream read with no
/// timeout. Until the closer shuts its socket, each read waits.
#[test]
fn a_closer_wakes_a_waiting_read() {
    let pg = postgres_tls();
    let dsn = pg.dsn_text("postgres", PASSWORD);
    for (round, text) in [dsn.clone(), format!("{dsn} sslmode=disable")]
        .iter()
        .enumerate()
    {
        let dsn = Dsn::parse(text).unwrap();
        let mut sleeper = Connection::connect(&dsn, ConnectionKind::Sql).unwrap();
        let closer = sleeper.closer().unwrap();
        woken(&closer, move || sleeper.execute("SELECT pg_sleep(60)"));

        let mut stream = Connection::connect(&dsn, ConnectionKind::Replication).unwrap();
        let created = stream
            .rows(&format!(
                "CREATE_REPLICATION_SLOT woken_{round} TEMPORARY LOGICAL pgoutput \
                 (SNAPSHOT 'nothing')"
            ))
            .unwrap();
        let at = first_row_value(&created, 1).unwrap();
        stream
            .copy_both(&format!(
                "START_REPLICATION SLOT woken_{round} LOGICAL {at} \
                 (proto_version '1', publication_names 'none')"
            ))
            .unwrap();
        let closer = stream.closer().unwrap();
        woken(&closer, move || {
            loop {
                stream.try_read()?;
            }
        });
    }
}

/// Runs `reading` on a thread, which must wait until `closer` shuts the
/// socket, then end at once with an error.
fn woken(closer: &Closer, reading: impl FnOnce() -> Result<(), Error> + Send + 'static) {
    let reader = thread::spawn(reading);
    thread::sleep(Duration::from_millis(500));
    assert!(!reader.is_finished(), "the read ended before the closer");
    closer.close();
    let clock = Instant::now();
    while !reader.is_finished() {
        assert!(clock.elapsed() < LONG, "the read stayed blocked");
        thread::sleep(Duration::from_millis(20));
    }
    assert!(reader.join().unwrap().is_err());
}

/// A connection reaches a server on a Unix socket that the DSN names by
/// its directory and port, and reads its answer. A closer wakes the read
/// after it, which the server never answers.
#[test]
fn a_unix_socket_connects_and_a_closer_wakes_its_read() {
    let directory = SocketDirectory::new("closer");
    let port = "5999";
    let socket_file = directory.0.join(format!(".s.PGSQL.{port}"));
    let listener = UnixListener::bind(socket_file).unwrap();
    let server = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let mut received = Vec::new();
        play(
            &mut socket,
            &mut received,
            &signed_in(),
            now(set_done()),
            vec![now(set_done())],
        );
        // The second query has no answer: the client hangs up first.
        let _ = socket.read_to_end(&mut received);
        received
    });
    let text = fake_dsn_text(directory.0.to_str().unwrap(), port);
    let mut connection =
        Connection::connect(&Dsn::parse(&text).unwrap(), ConnectionKind::Sql).unwrap();
    connection.execute("SET search_path = straum").unwrap();
    let place = format!("{}/.s.PGSQL.{port}", directory.0.display());
    assert_eq!(connection.place(), place);
    let closer = connection.closer().unwrap();
    woken(&closer, move || connection.execute("SELECT pg_sleep(60)"));
    let received = String::from_utf8_lossy(&server.join().unwrap()).into_owned();
    assert!(received.contains("SELECT pg_sleep(60)"), "{received:?}");
}

/// A directory of a test's own for a Unix socket, removed when dropped.
/// Its path is short: a socket's path has a limit near 100 bytes.
pub(super) struct SocketDirectory(pub(super) PathBuf);

impl SocketDirectory {
    /// A directory named after `name` and this process.
    pub(super) fn new(name: &str) -> SocketDirectory {
        let path = PathBuf::from(format!("/tmp/straum-{}-{name}", std::process::id()));
        fs::create_dir_all(&path).unwrap();
        SocketDirectory(path)
    }
}

impl Drop for SocketDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
