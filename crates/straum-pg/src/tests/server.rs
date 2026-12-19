//! The server's part of the setup check: its version, its `wal_level`,
//! whether it is a standby and whether `synchronous_standby_names` could
//! name Straum, from the catalog Straum reads at each start, and the
//! timeouts each connection turns off. Each reading of the WAL checks
//! `synchronous_standby_names` again.

use std::thread;
use std::time::{Duration, Instant};

use straum_app::Source;
use straum_domain::Spec;

use super::references::*;
use super::support::*;
use crate::Dsn;
use crate::catalog::{self, Catalog, PublicationState};
use crate::source::Replication;
use crate::wire::{Connection, ConnectionKind};

#[test]
fn says_to_set_wal_level_logical() {
    for tag in ["17", "18"] {
        let pg = postgres_at_replica(tag);
        let db = Db::new(&pg, "replica", TABLES);
        let error = db.pg().open(&db.spec(SPEC)).unwrap_err().to_string();
        assert!(
            error.contains("wal_level is replica; Straum needs logical, which takes a restart"),
            "{tag}: {error}"
        );
    }
}

/// PostgreSQL 16 lacks `transaction_timeout` and ends a startup that
/// names it. Straum starts again without it, and the check says that the
/// server is too old, not that a setting is unknown.
#[test]
fn says_postgresql_16_is_too_old() {
    let pg = postgres_at_replica("16");
    let db = Db::new(&pg, "old", "");
    let error = db.pg().open(&db.spec(SPEC)).unwrap_err().to_string();
    assert!(
        error.contains("PostgreSQL 16 is too old; Straum needs 17 or newer"),
        "{error}"
    );
}

/// A `synchronous_standby_names` that could name Straum's connection
/// fails the check, naming the setting; one naming other standbys
/// passes. Nothing commits while either is set: no standby answers.
#[test]
fn refuses_synchronous_standby_names_that_name_straum() {
    let pg = postgres();
    let mut db = Db::new(&pg, "syncnames", TABLES);
    let spec = db.spec(SPEC);
    let named = "synchronous_standby_names is 'ANY 1 (*)', which names Straum's connection, \
                 application_name straum: a commit only Straum confirmed could be lost on \
                 failover; name your standbys there, not * or straum";
    for (setting, expected) in [("ANY 1 (*)", Some(named)), ("FIRST 1 (replica1)", None)] {
        reload_standby_names(&mut db, setting);
        let catalog = catalog::query(&mut db.connection, &spec, &db.name).unwrap();
        let lines = check_lines(&spec, &catalog, &db.name, Replication::Logical);
        assert_eq!(
            lines,
            expected.map(|line| vec![line.to_owned()]),
            "{setting}"
        );
    }
}

/// A `synchronous_standby_names` reloaded while Straum streams could
/// name its connection too: the reading of the WAL finds it, and the
/// stream stops. One that names other standbys keeps the stream. The
/// test's commits wait for no standby.
#[test]
fn a_synchronous_standby_names_reloaded_stops_the_stream() {
    let named = "synchronous_standby_names is '*', which names Straum's connection, \
                 application_name straum: a commit only Straum confirmed could be lost on \
                 failover; name your standbys there, not * or straum";
    let pg = postgres();
    let mut db = Db::new(&pg, "syncreload", TABLES);
    let mut writer = db.writer(SPEC);
    started(&mut writer);
    db.run("SET synchronous_commit = local");
    let mut rng = Rng::new(5);
    let mut trip = 0;
    reload_standby_names(&mut db, "FIRST 1 (replica1)");
    let kept = Instant::now();
    while kept.elapsed() < Duration::from_secs(2) {
        trip += 1;
        db.run(&rng.trip(trip));
        applied(&mut writer);
    }
    reload_standby_names(&mut db, "*");
    let wait = Wait::new("the writer to stop");
    let error = loop {
        wait.check();
        trip += 1;
        db.run(&rng.trip(trip));
        if let Err(error) = writer.step() {
            break error.to_string();
        }
    };
    assert_eq!(error, named);
}

/// Sets `synchronous_standby_names` to `setting` and returns once a
/// session shows it.
fn reload_standby_names(db: &mut Db, setting: &str) {
    db.run(&format!(
        "ALTER SYSTEM SET synchronous_standby_names = '{setting}'"
    ));
    db.run("SELECT pg_reload_conf()");
    let wait = Wait::new("the reloaded setting");
    let shown = Some(setting.to_owned());
    while db
        .connection
        .rows("SHOW synchronous_standby_names")
        .unwrap()[0][0]
        != shown
    {
        wait.poll();
    }
}

/// A timeout set on the database would cancel a long load: from 17 on,
/// each connection turns `transaction_timeout` off for itself.
#[test]
fn a_connection_turns_the_transaction_timeout_off() {
    let pg = postgres();
    let mut db = Db::new(&pg, "timeouts", "");
    db.run("ALTER DATABASE postgres SET transaction_timeout = '5s'");
    let mut fresh = db.another_connection();
    assert_eq!(
        fresh.rows("SHOW transaction_timeout"),
        [[Some("0".to_owned())]]
    );
    let mut replication = Connection::connect(&pg.dsn, ConnectionKind::Replication).unwrap();
    let shown = replication.rows("SHOW transaction_timeout").unwrap();
    assert_eq!(shown, [[Some("0".to_owned())]]);
}

/// What each session of Straum's runs under, as one row.
const SESSION: &str = "SELECT current_setting('TimeZone'), current_setting('DateStyle'),
    current_setting('statement_timeout'), current_setting('lock_timeout'),
    current_setting('idle_in_transaction_session_timeout'),
    current_setting('idle_session_timeout'), current_setting('transaction_timeout'),
    current_setting('row_security'), current_setting('work_mem')";

/// Straum's session settings win over the role's and over the options
/// of the DSN, on both kinds of connection. The role's
/// `idle_session_timeout` never ends a connection of Straum's, and an
/// option of the DSN's that Straum doesn't set stays. A connection
/// without Straum's settings takes the role's.
#[test]
fn the_session_settings_win_over_the_role_and_the_options() {
    let pg = postgres();
    let mut db = Db::new(&pg, "settings", "");
    db.run(
        "CREATE ROLE settled LOGIN REPLICATION PASSWORD 's';
         ALTER ROLE settled SET statement_timeout = '1ms';
         ALTER ROLE settled SET lock_timeout = '7s';
         ALTER ROLE settled SET idle_in_transaction_session_timeout = '5min';
         ALTER ROLE settled SET idle_session_timeout = '100ms';
         ALTER ROLE settled SET transaction_timeout = '1min';
         ALTER ROLE settled SET row_security = on;
         ALTER ROLE settled SET TimeZone = 'Asia/Tokyo';
         ALTER ROLE settled SET DateStyle = 'SQL, DMY'",
    );
    let options = "-c TimeZone=America/New_York -c statement_timeout=2ms -c work_mem=7MB";
    let with_options = format!("{} options='{options}'", pg.dsn_text("settled", "s"));
    let dsn = Dsn::parse(&with_options).unwrap();
    for kind in [ConnectionKind::Sql, ConnectionKind::Replication] {
        let mut connection = Connection::connect(&dsn, kind).unwrap();
        thread::sleep(Duration::from_millis(300));
        let session = connection.rows(SESSION).unwrap();
        let expected = ["UTC", "ISO, DMY", "0", "0", "0", "0", "0", "off", "7MB"];
        assert_eq!(
            session[0],
            expected.map(|value| Some(value.to_owned())),
            "{kind:?}"
        );
        connection.execute("SELECT pg_sleep(0.05)").unwrap();
    }
    let mut bare = straum_libpq::connect(&pg.dsn_as("settled", "s")).unwrap();
    let shown = bare.rows("SHOW TimeZone").unwrap();
    assert_eq!(shown, [[Some("Asia/Tokyo".to_owned())]]);
    thread::sleep(Duration::from_millis(300));
    assert!(
        bare.execute("SELECT 1").is_err(),
        "the role's idle timeout spared it"
    );
}

/// What the server's socket of a session uses, as one row. The server
/// reads each value from the socket, in seconds or milliseconds.
const TCP: &str = "SELECT current_setting('tcp_keepalives_idle'),
    current_setting('tcp_keepalives_interval'), current_setting('tcp_keepalives_count'),
    current_setting('tcp_user_timeout')";

/// Each session of Straum's, on both kinds of connection, uses Straum's
/// TCP times. A time that the DSN's options set replaces Straum's time.
#[test]
fn the_tcp_times_are_straums_unless_the_dsn_sets_them() {
    let pg = postgres();
    let changed = format!(
        "{} options='-c tcp_user_timeout=5000 -c tcp_keepalives_idle=30'",
        pg.dsn_text("postgres", PASSWORD)
    );
    let changed = Dsn::parse(&changed).unwrap();
    for kind in [ConnectionKind::Sql, ConnectionKind::Replication] {
        let mut connection = Connection::connect(&pg.dsn, kind).unwrap();
        let expected = ["60", "10", "6", "60000"];
        let shown = connection.rows(TCP).unwrap();
        assert_eq!(
            shown[0],
            expected.map(|value| Some(value.to_owned())),
            "{kind:?}"
        );
        let mut connection = Connection::connect(&changed, kind).unwrap();
        let expected = ["30", "10", "6", "5000"];
        let shown = connection.rows(TCP).unwrap();
        assert_eq!(
            shown[0],
            expected.map(|value| Some(value.to_owned())),
            "{kind:?}"
        );
    }
}

/// The service that `PGSERVICE` names gives the server and the role, and
/// startup options that Straum's settings win over. An option that
/// Straum doesn't set stays. A test runs this one alone, with the service
/// file in libpq's variables.
#[test]
#[ignore = "straums_settings_win_over_a_service runs it with its own environment"]
fn a_service_gives_the_server() {
    let mut connection = Connection::connect(&Dsn::default(), ConnectionKind::Sql).unwrap();
    let shown = connection
        .rows("SELECT current_setting('statement_timeout'), current_setting('work_mem')")
        .unwrap();
    assert_eq!(shown, [[Some("0".to_owned()), Some("7MB".to_owned())]]);
}

/// A run of [`a_service_gives_the_server`] with `PGSERVICE` naming a
/// service whose options set `statement_timeout` and `work_mem`.
#[test]
fn straums_settings_win_over_a_service() {
    let pg = postgres();
    let port = pg.container.port;
    let service = format!(
        "[straum_real]\nhost=127.0.0.1\nport={port}\nuser=postgres\npassword={PASSWORD}\n\
         dbname=postgres\nsslmode=disable\noptions=-c statement_timeout=1ms -c work_mem=7MB\n"
    );
    let file = TempFile::new(&format!("service-{port}.conf"), service.as_bytes());
    let file = file.0.to_str().unwrap();
    let variables = [("PGSERVICEFILE", file), ("PGSERVICE", "straum_real")];
    passes_alone("tests::server::a_service_gives_the_server", &variables);
}

/// The catalog read gives the server's version and passes; changed by
/// hand, it gives each problem a version, a `wal_level` or a standby
/// makes.
#[test]
fn reports_the_server_version_and_wal_level() {
    let pg = postgres();
    let mut db = Db::new(&pg, "access", TABLES);
    let spec = db.spec(SPEC);
    let mut catalog = catalog::query(&mut db.connection, &spec, "access").unwrap();
    assert!(!catalog.in_recovery);
    assert!(catalog::check(&spec, &catalog, "access", Replication::Logical).is_ok());
    assert_eq!(catalog.server_version / 10_000, major());
    the_wal_level_each_major_needs(&spec, &mut catalog);
    a_reload_needs_no_wal_setting(&spec, &mut catalog);
    too_old_and_standby_say_so_alone(&spec, &mut catalog);
}

/// Logical decoding needs `wal_level = logical` before 19, and `replica`
/// from 19 on.
fn the_wal_level_each_major_needs(spec: &Spec, catalog: &mut Catalog) {
    for (version, wal_level, needs) in [
        (170_000, "replica", Some("logical")),
        (170_000, "logical", None),
        (180_000, "replica", Some("logical")),
        (180_000, "logical", None),
        (190_000, "replica", None),
        (190_000, "logical", None),
        (190_000, "minimal", Some("replica or logical")),
        (200_000, "replica", None),
    ] {
        catalog.server_version = version;
        catalog.wal_level = wal_level.into();
        let mut expected = None;
        if let Some(needs) = needs {
            expected = Some(vec![format!(
                "wal_level is {wal_level}; Straum needs {needs}, which takes a restart"
            )]);
        }
        assert_eq!(
            check_lines(spec, catalog, "access", Replication::Logical),
            expected,
            "{version} {wal_level}"
        );
    }
}

/// A reload reads no WAL and no publication: no `wal_level`, missing
/// publication or `synchronous_standby_names` stops it, as each stops the
/// logical stream.
fn a_reload_needs_no_wal_setting(spec: &Spec, catalog: &mut Catalog) {
    let (version, level) = (catalog.server_version, catalog.wal_level.clone());
    let (publication, names) = (
        catalog.publication,
        catalog.synchronous_standby_names.clone(),
    );
    catalog.server_version = 180_000;
    catalog.wal_level = "minimal".into();
    catalog.publication = PublicationState::Missing;
    catalog.synchronous_standby_names = "ANY 1 (*)".into();
    assert_eq!(check_lines(spec, catalog, "access", RELOAD), None);
    let logical = check_lines(spec, catalog, "access", Replication::Logical).unwrap();
    assert_eq!(logical.len(), 3, "{logical:?}");
    catalog.server_version = version;
    catalog.wal_level = level;
    catalog.publication = publication;
    catalog.synchronous_standby_names = names;
}

/// A server too old, or a standby, is all the check says.
fn too_old_and_standby_say_so_alone(spec: &Spec, catalog: &mut Catalog) {
    catalog.server_version = 160_009;
    catalog.wal_level = "logical".into();
    assert_eq!(
        check_lines(spec, catalog, "access", Replication::Logical),
        Some(vec![
            "PostgreSQL 16 is too old; Straum needs 17 or newer".to_owned()
        ])
    );
    // A reload reads no WAL, but a server too old or a standby is no
    // source for it either.
    assert_eq!(
        check_lines(spec, catalog, "access", RELOAD),
        Some(vec![
            "PostgreSQL 16 is too old; Straum needs 17 or newer".to_owned()
        ])
    );
    // A standby is no source, whatever else it is.
    catalog.server_version = 180_000;
    catalog.in_recovery = true;
    assert_eq!(
        check_lines(spec, catalog, "access", Replication::Logical),
        Some(vec![
            "the server is a standby in recovery; give Straum the primary's DSN".to_owned()
        ])
    );
    assert_eq!(
        check_lines(spec, catalog, "access", RELOAD),
        Some(vec![
            "the server is a standby in recovery; give Straum the primary's DSN".to_owned()
        ])
    );
    catalog.in_recovery = false;
    // A server too old has its tables left unread, whose columns its
    // catalog may lack: the check names the version alone.
    catalog.server_version = 160_009;
    let tables = std::mem::take(&mut catalog.classes);
    let too_old = catalog::check(spec, catalog, "access", Replication::Logical);
    assert_eq!(too_old.unwrap_err().len(), 1);
    catalog.server_version = 170_000;
    let unread = catalog::check(spec, catalog, "access", Replication::Logical);
    assert!(unread.unwrap_err().len() > 1);
    catalog.classes = tables;
}
