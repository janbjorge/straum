//! Connections over TLS: Straum follows a server with ssl on, and trusts
//! only the roots it is given. A closer on another thread wakes a read
//! that waits on the server, over TLS and over plain TCP.

use std::net::TcpListener;
use std::thread;
use std::time::{Duration, Instant};

use super::references::*;
use super::support::*;
use crate::dsn::Dsn;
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

#[test]
fn tls_trusts_only_its_roots() {
    let pg = postgres_tls();
    let dsn = dsn_text(&pg.dsn, "postgres", PASSWORD);
    assert_eq!(ssl(&dsn).unwrap(), "t");
    let (plain, _) = dsn.split_once('?').unwrap();
    assert_eq!(ssl(&format!("{plain}?sslmode=disable")).unwrap(), "f");

    // The system's roots don't know the test's CA.
    let error = ssl(&format!("{plain}?sslmode=require")).unwrap_err();
    let refused = "connection to server at \"127.0.0.1\"";
    let unknown = "SSL error: certificate verify failed";
    assert!(
        error.to_string().starts_with(refused) && error.to_string().ends_with(unknown),
        "{error}"
    );
    // The certificate names 127.0.0.1, not localhost; verify-ca checks the
    // name too.
    let localhost = dsn.replace("127.0.0.1", "localhost") + "&sslmode=verify-ca";
    let error = ssl(&localhost).unwrap_err().to_string();
    assert!(
        error.contains("does not match host name \"localhost\""),
        "{error}"
    );
}

/// A TLS connection refuses a server that answers N to its request for
/// TLS: no startup goes out without TLS, so no password does.
#[test]
fn a_server_without_tls_is_refused() {
    environment_is_overridden();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = thread::spawn(move || serve(&listener, b"N", now(set_done()), Vec::new()));
    let dsn = format!("postgres://straum:{PASSWORD}@127.0.0.1:{port}/straum?sslmode=require");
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
    let dsn = dsn_text(&pg.dsn, "postgres", PASSWORD);
    let (plain, _) = dsn.split_once('?').unwrap();
    for (round, text) in [dsn.clone(), format!("{plain}?sslmode=disable")]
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
