//! Connections over TLS: Straum follows a server with ssl on, and each
//! sslmode means what it means to psql. A closer on another thread wakes
//! a read that waits on the server, over TLS, over plain TCP and over a
//! Unix socket.

use std::fs;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::thread;
use std::time::Duration;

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
fn tls_dsn(pg: &PostgresContainer, host: &str, keys: &str) -> String {
    let port = pg.container.port;
    format!("host={host} port={port} user=postgres password={PASSWORD} dbname=postgres {keys}")
}

/// Each sslmode means what it means to psql. No sslmode is libpq's
/// prefer: TLS, with no check of the certificate. require checks none
/// either. verify-ca checks the chain and not the host name; verify-full
/// checks both. The test's CA is unknown to the system's roots, and the
/// certificate names 127.0.0.1, not localhost. A root file that does not
/// exist stands in for a home directory without one. sslrootcert=system
/// without sslmode is verify-full, so it refuses the test's CA. A
/// replication connection checks the host name as an SQL connection does.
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
    let wrong_name = Dsn::parse(&wrong_name).unwrap();
    for kind in [ConnectionKind::Sql, ConnectionKind::Replication] {
        let error = Connection::connect(&wrong_name, kind).err().unwrap();
        let error = error.to_string();
        assert!(
            error.contains("does not match host name \"localhost\""),
            "{kind:?}: {error}"
        );
    }
    let refused = "connection to server at \"127.0.0.1\"";
    for keys in [
        "sslmode=verify-full sslrootcert=system",
        "sslrootcert=system",
    ] {
        let unknown_ca = tls_dsn(&pg, "127.0.0.1", keys);
        let error = ssl(&unknown_ca).unwrap_err().to_string();
        assert!(
            error.starts_with(refused) && error.ends_with("SSL error: certificate verify failed"),
            "{keys}: {error}"
        );
    }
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
        let mut sleeper = sql_connection(&dsn);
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
    let wait = Wait::new("the closer to wake the read");
    while !reader.is_finished() {
        wait.poll();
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
    // The second query has no answer: the client hangs up first.
    let server =
        thread::spawn(move || answered(&mut listener.accept().unwrap().0, vec![now(set_done())]));
    let text = fake_dsn_text(directory.0.to_str().unwrap(), port);
    let mut connection = sql_connection(&Dsn::parse(&text).unwrap());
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
