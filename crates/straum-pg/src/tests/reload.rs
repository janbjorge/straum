//! Reload mode: a source reads every table in one snapshot on one plain
//! connection, with no slot and no replication connection. The role
//! needs only `SELECT`. Each round opens a new snapshot.

use std::sync::atomic::Ordering;
use std::time::{Duration, Instant, UNIX_EPOCH};

use straum_app::{App, LoadCounts, Lsn, Origin, Source, SourceError, Step, Writer};
use straum_domain::{Spec, Store};

use super::references::*;
use super::support::*;
use crate::Dsn;
use crate::error::Error;
use crate::source::{Postgres, Replication};
use crate::wire::{Connection, ConnectionKind};

/// Whether `error` is [`Error::Stopped`].
fn stopped(error: &SourceError) -> bool {
    matches!(error.downcast_ref::<Error>(), Some(Error::Stopped))
}

/// An insert of login `id`.
fn login(rng: &mut Rng, id: u64) -> String {
    format!(
        "INSERT INTO $S.logins VALUES ({id}, to_timestamp({}), {});",
        rng.time(),
        1 + rng.below(6)
    )
}

/// Zones, 100 trips and 20 logins drawn from `seed`.
fn fill(db: &mut Db, seed: u64) -> Rng {
    let mut rng = Rng::new(seed);
    insert_zones(db, &mut rng);
    for id in 0..100 {
        db.run(&rng.trip(id));
    }
    for id in 0..20 {
        db.run(&login(&mut rng, id));
    }
    rng
}

/// A reload source over `dsn` for the schema of `db`.
fn reload_source(db: &Db, dsn: Dsn) -> Postgres {
    source_over(dsn, &db.name, RELOAD)
}

/// A writer for `SPEC` that reloads every [`EVERY`].
fn reload_writer(db: &Db, dsn: Dsn) -> Writer<Postgres> {
    Writer::new(App::new(db.spec(SPEC), LIMITS), reload_source(db, dsn)).reloading(EVERY)
}

/// The next step, which must swap in a new store; gives its position.
fn reloaded(writer: &mut Writer<Postgres>) -> Lsn {
    match writer.step() {
        Ok(Step::Reloaded(lsn)) => lsn,
        other => panic!("expected a reload, got {other:?}"),
    }
}

/// Opens `source` and loads each table of `spec` into a new store.
fn load_round(source: &mut Postgres, spec: &Spec) -> (Store, Lsn) {
    let start = source.open(spec).unwrap().start;
    let mut store = Store::new(spec.clone());
    for table in ["zones", "trips", "logins"] {
        let loaded = source.load(&[id(table)], &mut store, &LoadCounts::default());
        loaded.unwrap();
    }
    (store, start)
}

/// The trips, the logins and the zones that `store` counts.
fn counted(store: &Store) -> Vec<Option<String>> {
    let zones = store.dim_rows("zones").unwrap().to_string();
    vec![
        measured(store, "trips", "trips"),
        measured(store, "logins", "logins"),
        Some(zones),
    ]
}

/// The one value of `measure` of `view` that `store` gives.
fn measured(store: &Store, view: &str, measure: &str) -> Option<String> {
    let answer = store.ask(&ask(view, &[measure], &[])).unwrap();
    printed(&answer, &[0])[0][0].clone()
}

/// What PostgreSQL counts of the same rows as [`counted`].
fn counted_in(db: &mut Db) -> Vec<Option<String>> {
    db.rows(
        "SELECT (SELECT count(*) FROM $S.trips), (SELECT count(*) FROM $S.logins),
                (SELECT count(*) FROM $S.zones)",
    )[0]
    .clone()
}

#[test]
fn reload_loads_the_references() {
    let pg = postgres();
    let mut db = Db::new(&pg, "reloadrefs", TABLES);
    fill(&mut db, 41);
    let mut writer = reload_writer(&db, db.dsn.clone());
    reloaded(&mut writer);
    compare(&mut db, writer.app(), &taxi_oracles(2)).expect("ready after the reload");
}

/// A role with only `SELECT`, no `REPLICATION`, no publication and the
/// default replica identity reloads; the logical stream refuses it.
#[test]
fn reload_needs_only_select() {
    let pg = postgres();
    let mut db = Db::new(&pg, "reloadselect", &unpublished_tables());
    fill(&mut db, 42);
    db.run(
        "CREATE ROLE reloadselect LOGIN PASSWORD 'r'; GRANT USAGE ON SCHEMA $S TO reloadselect;
         GRANT SELECT ON ALL TABLES IN SCHEMA $S TO reloadselect",
    );
    let dsn = pg.dsn_as("reloadselect", "r");
    let mut writer = reload_writer(&db, dsn.clone());
    reloaded(&mut writer);
    compare(&mut db, writer.app(), &taxi_oracles(2)).expect("ready after the reload");
    let mut logical = source_over(dsn, &db.name, Replication::Logical);
    let error = logical.open(&db.spec(SPEC)).unwrap_err().to_string();
    assert!(error.contains("WAL sender"), "{error}");
}

/// A table the role may not read is a setup problem that names it.
#[test]
fn reload_refuses_a_table_without_select() {
    let pg = postgres();
    let mut db = Db::new(&pg, "reloadgrant", &unpublished_tables());
    db.run(
        "CREATE ROLE reloadgrant LOGIN PASSWORD 'r'; GRANT USAGE ON SCHEMA $S TO reloadgrant;
         GRANT SELECT ON $S.zones, $S.trips TO reloadgrant",
    );
    let spec = db.spec(SPEC);
    let mut source = reload_source(&db, pg.dsn_as("reloadgrant", "r"));
    let error = source.open(&spec).unwrap_err().to_string();
    assert!(
        error.contains(
            "Straum's role can't read reloadgrant.logins: GRANT SELECT ON reloadgrant.logins"
        ),
        "{error}"
    );
    assert!(!error.contains("reloadgrant.trips"), "{error}");
}

/// When the server refuses the insert position, the setup check names
/// the fix. With the setup whole, the error of the server stays.
#[test]
fn a_refused_position_gives_the_setup_problem() {
    let pg = postgres();
    let mut db = Db::new(&pg, "reloadrefused", &unpublished_tables());
    db.run(
        "REVOKE EXECUTE ON FUNCTION pg_current_wal_insert_lsn() FROM PUBLIC;
         CREATE ROLE reloadpart LOGIN PASSWORD 'r'; CREATE ROLE reloadall LOGIN PASSWORD 'r';
         GRANT USAGE ON SCHEMA $S TO reloadpart, reloadall;
         GRANT SELECT ON $S.zones, $S.trips TO reloadpart;
         GRANT SELECT ON ALL TABLES IN SCHEMA $S TO reloadall",
    );
    let spec = db.spec(SPEC);
    let mut part = reload_source(&db, pg.dsn_as("reloadpart", "r"));
    let error = part.open(&spec).unwrap_err().to_string();
    let fix = "GRANT SELECT ON reloadrefused.logins";
    assert!(error.contains(fix), "{error}");
    assert!(!error.contains("permission denied for function"), "{error}");
    let mut whole = reload_source(&db, pg.dsn_as("reloadall", "r"));
    let error = whole.open(&spec).unwrap_err().to_string();
    let refused = "permission denied for function pg_current_wal_insert_lsn";
    assert!(error.contains(refused), "{error}");
}

/// A commit made between two loads of one round is in neither.
#[test]
fn reload_tables_agree_in_one_snapshot() {
    let pg = postgres();
    let mut db = Db::new(&pg, "reloadonce", TABLES);
    fill(&mut db, 43);
    let before = counted_in(&mut db);
    let spec = db.spec(SPEC);
    let mut source = reload_source(&db, db.dsn.clone());
    source.open(&spec).unwrap();
    let mut store = Store::new(spec.clone());
    let counts = LoadCounts::default();
    source.load(&[id("zones")], &mut store, &counts).unwrap();
    let mut other = db.another_connection();
    other.run(
        "INSERT INTO $S.zones VALUES (5, 'Queens', 1.0);
         INSERT INTO $S.trips (id, at, zone_id) VALUES (1000, to_timestamp(1705276800), 5);
         INSERT INTO $S.logins VALUES (1000, to_timestamp(1705276800), 5);",
    );
    source.load(&[id("trips")], &mut store, &counts).unwrap();
    source.load(&[id("logins")], &mut store, &counts).unwrap();
    assert_eq!(counted(&store), before);
    assert_ne!(counted_in(&mut db), before);
}

/// The next round opens a new snapshot, which reads the rows committed
/// since the last one, at a later position.
#[test]
fn a_second_round_reads_the_new_rows() {
    let pg = postgres();
    let mut db = Db::new(&pg, "reloadagain", TABLES);
    let mut rng = fill(&mut db, 44);
    let spec = db.spec(SPEC);
    let mut source = reload_source(&db, db.dsn.clone());
    let (first, first_at) = load_round(&mut source, &spec);
    assert_eq!(counted(&first), counted_in(&mut db));
    for id in 100..110 {
        db.run(&rng.trip(id));
    }
    let (second, second_at) = load_round(&mut source, &spec);
    assert_eq!(counted(&second), counted_in(&mut db));
    assert_ne!(counted(&second), counted(&first));
    assert!(second_at > first_at, "{second_at} after {first_at}");
}

/// No slot and no replication connection, during a round or after it.
#[test]
fn reload_opens_no_slot_and_no_replication_connection() {
    let pg = postgres();
    let mut db = Db::new(&pg, "reloadnoslot", TABLES);
    fill(&mut db, 45);
    let spec = db.spec(SPEC);
    let mut source = reload_source(&db, db.dsn.clone());
    source.open(&spec).unwrap();
    no_replication(&mut db);
    let mut store = Store::new(spec.clone());
    source
        .load(&[id("zones")], &mut store, &LoadCounts::default())
        .unwrap();
    no_replication(&mut db);
    load_round(&mut source, &spec);
    source.wal().unwrap();
    no_replication(&mut db);
}

/// Fails unless the server has no slot and no replication connection.
fn no_replication(db: &mut Db) {
    for table in ["pg_replication_slots", "pg_stat_replication"] {
        let rows = db.rows(&format!("SELECT count(*) FROM {table}"));
        assert_eq!(rows, [[Some("0".to_owned())]], "{table}");
    }
}

/// After the loads, the WAL reading gives the server's insert position,
/// the position of the round as applied, and no retained WAL.
#[test]
fn reload_wal_reads_the_insert_position() {
    let pg = postgres();
    let mut db = Db::new(&pg, "reloadwal", TABLES);
    let mut rng = fill(&mut db, 46);
    let spec = db.spec(SPEC);
    let mut source = reload_source(&db, db.dsn.clone());
    let (_, start) = load_round(&mut source, &spec);
    db.run(&rng.trip(100));
    let moved = db.insert_lsn();
    let wal = source.wal().unwrap();
    assert!(wal.written >= moved, "{} below {moved}", wal.written);
    assert!(moved > start);
    assert_eq!(wal.applied, start);
    assert_eq!(wal.restart, wal.written);
}

/// A load that fails stops the round; the next open starts a new one.
#[test]
fn reload_opens_again_after_a_failed_load() {
    let pg = postgres();
    let mut db = Db::new(&pg, "reloadfails", TABLES);
    fill(&mut db, 47);
    let spec = db.spec(SPEC);
    let mut source = reload_source(&db, db.dsn.clone());
    source.open(&spec).unwrap();
    db.run(
        "SELECT pg_terminate_backend(pid) FROM pg_stat_activity
          WHERE application_name = 'straum' AND pid <> pg_backend_pid()",
    );
    let mut store = Store::new(spec.clone());
    let failed = source.load(&[id("zones")], &mut store, &LoadCounts::default());
    assert!(failed.is_err());
    let error = source.wal().unwrap_err();
    assert!(stopped(&error), "{error}");
    let (store, _) = load_round(&mut source, &spec);
    assert_eq!(counted(&store), counted_in(&mut db));
    source.wal().unwrap();
}

/// A commit before open is in the store; one after open is not, and it
/// ends above the position that open gave.
#[test]
fn a_commit_after_open_is_not_in_the_store() {
    let pg = postgres();
    let mut db = Db::new(&pg, "reloadafter", TABLES);
    let mut rng = fill(&mut db, 48);
    db.run(&rng.trip(100));
    let before = counted_in(&mut db);
    let spec = db.spec(SPEC);
    let mut source = reload_source(&db, db.dsn.clone());
    let start = source.open(&spec).unwrap().start;
    db.run(&rng.trip(101));
    assert!(db.insert_lsn() > start);
    let mut store = Store::new(spec.clone());
    for table in ["zones", "trips", "logins"] {
        let loaded = source.load(&[id(table)], &mut store, &LoadCounts::default());
        loaded.unwrap();
    }
    assert_eq!(counted(&store), before);
}

/// A virtual generated column, from 18, has no value on disk; a reload
/// reads it through `SELECT` as any other column.
#[test]
fn reload_loads_a_virtual_column() {
    if major() < 18 {
        return;
    }
    let pg = postgres();
    let tables = TABLES.replace(
        "    kind text,\n",
        "    raw text,\n    kind text GENERATED ALWAYS AS (upper(raw)) VIRTUAL,\n",
    );
    let mut db = Db::new(&pg, "reloadvirtual", &tables);
    insert_zones(&mut db, &mut Rng::new(49));
    db.run(
        "INSERT INTO $S.trips (id, at, raw, zone_id, fare, rider, tip)
         SELECT n, to_timestamp(1705276800 + n * 600), (ARRAY['cab', 'van'])[1 + n % 2],
                1 + n % 5, n % 70, 'ann', n % 9
           FROM generate_series(1, 50) n",
    );
    let mut writer = reload_writer(&db, db.dsn.clone());
    reloaded(&mut writer);
    compare(&mut db, writer.app(), &taxi_oracles(2)).expect("ready after the reload");
}

/// A reloading writer swaps in a store at each round, and after each
/// round every view equals its SQL in PostgreSQL.
#[test]
fn a_reloading_writer_follows_postgresql() {
    let pg = postgres();
    let mut db = Db::new(&pg, "reloadfollows", TABLES);
    let mut rng = fill(&mut db, 50);
    let mut writer = reload_writer(&db, db.dsn.clone());
    let mut last = reloaded(&mut writer);
    compare(&mut db, writer.app(), &taxi_oracles(2)).expect("ready after the first load");
    let mut next = 100;
    for round in 0..4 {
        for _ in 0..10 {
            db.run(&rng.trip(next));
            next += 1;
        }
        db.run(&login(&mut rng, next));
        db.run(&format!(
            "UPDATE $S.trips SET fare = fare + 1 WHERE id % 7 = {round};
             DELETE FROM $S.trips WHERE id % 11 = {round};
             UPDATE $S.zones SET borough = 'Queens' WHERE id = {};",
            1 + round
        ));
        let lsn = reloaded(&mut writer);
        assert!(lsn > last, "{lsn} after {last}");
        last = lsn;
        compare_after(
            &mut db,
            writer.app(),
            &taxi_oracles(2),
            &format!("round {round}"),
        );
    }
}

/// The last load commits: between rounds the snapshot pins no xmin and
/// holds no lock.
#[test]
fn the_last_load_ends_the_transaction() {
    let pg = postgres();
    let mut db = Db::new(&pg, "reloadends", TABLES);
    fill(&mut db, 51);
    let spec = db.spec(SPEC);
    let mut source = reload_source(&db, db.dsn.clone());
    load_round(&mut source, &spec);
    let backend = db.rows(
        "SELECT state, backend_xmin IS NULL FROM pg_stat_activity
          WHERE application_name = 'straum' AND pid <> pg_backend_pid()",
    );
    assert_eq!(backend, [[Some("idle".to_owned()), Some("t".to_owned())]]);
}

/// A reload counts each row that it reads, as a stream's load does.
#[test]
fn a_reload_counts_its_rows() {
    let pg = postgres();
    let mut db = Db::new(&pg, "reloadcounts", TABLES);
    fill(&mut db, 52);
    let spec = db.spec(SPEC);
    let mut source = reload_source(&db, db.dsn.clone());
    source.open(&spec).unwrap();
    let mut store = Store::new(spec.clone());
    let counts = LoadCounts::default();
    source.load(&[id("trips")], &mut store, &counts).unwrap();
    let trips = db.rows("SELECT count(*) FROM $S.trips")[0][0].clone();
    assert_eq!(Some(counts.rows.load(Ordering::Relaxed).to_string()), trips);
}

/// A reload reads its origin on a plain connection, which a role with
/// only `SELECT` may open, and it resumes nothing. The origin names the
/// server as a superuser reads it. An added column and a rewrite of a
/// table change only the schema hash, and another spec changes the spec
/// hash.
#[test]
fn the_origin_of_a_reload_is_the_identity_of_the_server() {
    let pg = postgres();
    let mut db = Db::new(&pg, "reloadorigin", &unpublished_tables());
    db.run(
        "CREATE ROLE reloadorigin LOGIN PASSWORD 'r'; GRANT USAGE ON SCHEMA $S TO reloadorigin;
         GRANT SELECT ON ALL TABLES IN SCHEMA $S TO reloadorigin",
    );
    let spec = db.spec(SPEC);
    let mut source = reload_source(&db, pg.dsn_as("reloadorigin", "r"));
    let origin = source.origin(&spec).unwrap();
    let identity = db.rows(IDENTITY);
    let system = identity[0][0].as_deref().unwrap().parse().unwrap();
    let timeline = u32::from_str_radix(identity[0][1].as_deref().unwrap(), 16).unwrap();
    assert_eq!((origin.system, origin.timeline), (system, timeline));
    assert_eq!(origin.timeline, 1);
    db.run("ALTER TABLE $S.trips ADD COLUMN note text");
    let altered = source.origin(&spec).unwrap();
    assert_ne!(altered.schema, origin.schema);
    assert_eq!(
        altered,
        Origin {
            schema: altered.schema,
            ..origin
        }
    );
    db.run("VACUUM FULL $S.trips");
    let rewritten = source.origin(&spec).unwrap();
    assert_ne!(rewritten.schema, altered.schema);
    assert_eq!(rewritten.spec_hash, origin.spec_hash);
    let other = db.spec(&SPEC.replace("'1 hour', '1 day'", "'1 hour'"));
    let respecified = source.origin(&other).unwrap();
    assert_ne!(respecified.spec_hash, rewritten.spec_hash);
    assert_eq!(respecified.system, origin.system);
    no_replication(&mut db);
    let resumed = source.resume(&spec, Lsn(1), Lsn(1)).unwrap_err();
    assert_eq!(resumed.to_string(), "a reload does not resume");
}

/// The clock of a reload is the clock of the server.
#[test]
fn the_clock_of_a_reload_is_the_clock_of_the_server() {
    let pg = postgres();
    let mut db = Db::new(&pg, "reloadclock", TABLES);
    let mut source = reload_source(&db, db.dsn.clone());
    let clock = source.clock().unwrap();
    let now = db.rows("SELECT extract(epoch FROM now())::float8")[0][0].clone();
    let now: f64 = now.unwrap().parse().unwrap();
    let clock = clock.duration_since(UNIX_EPOCH).unwrap().as_secs_f64();
    assert!((clock - now).abs() < 5.0, "{clock} and {now}");
}

/// A role that may not run `pg_control_system()` gets the fix, and
/// with the grant the origin reads.
#[test]
fn a_refused_identity_gives_the_setup_problem() {
    let pg = postgres();
    let mut db = Db::new(&pg, "reloadrevoked", &unpublished_tables());
    db.run(
        "REVOKE EXECUTE ON FUNCTION pg_control_system() FROM PUBLIC;
         CREATE ROLE reloadrevoked LOGIN PASSWORD 'r';
         GRANT USAGE ON SCHEMA $S TO reloadrevoked;
         GRANT SELECT ON ALL TABLES IN SCHEMA $S TO reloadrevoked",
    );
    let spec = db.spec(SPEC);
    let mut source = reload_source(&db, pg.dsn_as("reloadrevoked", "r"));
    let error = source.origin(&spec).unwrap_err().to_string();
    let fix = "Straum's role can't read the system identifier and the timeline for the \
               save file: GRANT EXECUTE ON FUNCTION pg_control_system(), \
               pg_walfile_name(pg_lsn), pg_current_wal_insert_lsn() TO reloadrevoked";
    assert_eq!(error, fix);
    db.run("GRANT EXECUTE ON FUNCTION pg_control_system() TO reloadrevoked");
    assert!(source.origin(&spec).is_ok());
}

/// When the server refuses the identity, the setup check of a reload
/// comes first: a table the role may not read names its own fix. With
/// the setup whole, the identity grant is the fix.
#[test]
fn a_refused_identity_gives_the_setup_problem_first() {
    let pg = postgres();
    let mut db = Db::new(&pg, "reloadidcheck", &unpublished_tables());
    db.run(
        "REVOKE EXECUTE ON FUNCTION pg_control_system() FROM PUBLIC;
         CREATE ROLE reloadidpart LOGIN PASSWORD 'r'; CREATE ROLE reloadidall LOGIN PASSWORD 'r';
         GRANT USAGE ON SCHEMA $S TO reloadidpart, reloadidall;
         GRANT SELECT ON $S.zones, $S.trips TO reloadidpart;
         GRANT SELECT ON ALL TABLES IN SCHEMA $S TO reloadidall",
    );
    let spec = db.spec(SPEC);
    let identity = "GRANT EXECUTE ON FUNCTION pg_control_system()";
    let mut part = reload_source(&db, pg.dsn_as("reloadidpart", "r"));
    let error = part.origin(&spec).unwrap_err().to_string();
    assert!(
        error.contains("GRANT SELECT ON reloadidcheck.logins"),
        "{error}"
    );
    assert!(!error.contains(identity), "{error}");
    let mut whole = reload_source(&db, pg.dsn_as("reloadidall", "r"));
    let error = whole.origin(&spec).unwrap_err().to_string();
    assert!(error.contains(identity), "{error}");
}

/// The SQL that reads the system identifier and the timeline of the
/// server on a plain connection.
const IDENTITY: &str = "SELECT (pg_control_system()).system_identifier,
    substr(pg_walfile_name(pg_current_wal_insert_lsn()), 1, 8)";

/// A role with only `SELECT` reads the system identifier and the
/// timeline in one `SELECT` on a plain connection, and they agree with
/// what a superuser reads.
#[test]
fn a_select_role_reads_the_identity_of_the_server() {
    let pg = postgres();
    let mut db = Db::new(&pg, "reloadidentity", &unpublished_tables());
    db.run(
        "CREATE ROLE reloadidentity LOGIN PASSWORD 'r';
         GRANT USAGE ON SCHEMA $S TO reloadidentity;
         GRANT SELECT ON ALL TABLES IN SCHEMA $S TO reloadidentity",
    );
    let dsn = pg.dsn_as("reloadidentity", "r");
    let mut connection = Connection::connect(&dsn, ConnectionKind::Sql).unwrap();
    let read = connection.rows(IDENTITY).unwrap();
    let expected = db.rows(IDENTITY);
    assert_eq!(read, expected);
    assert!(read[0][0].is_some() && read[0][1].is_some(), "{read:?}");
}

/// A server that sends nothing fails the round at the read timeout, and
/// not later. A lock on a spec table holds the round; the source then
/// opens again once the lock is gone.
#[test]
fn a_server_that_does_not_answer_fails_the_round() {
    let pg = postgres();
    let mut db = Db::new(&pg, "reloadsilent", TABLES);
    fill(&mut db, 53);
    let spec = db.spec(SPEC);
    let mut source = reload_source(&db, db.dsn.clone());
    source.settings.reload_read_timeout = Duration::from_secs(1);
    let mut locker = db.another_connection();
    locker.run("BEGIN; LOCK TABLE $S.trips IN ACCESS EXCLUSIVE MODE");
    let clock = Instant::now();
    // Without the read timeout, the lock timeout of the catalog read
    // ends the open after 5 s with a different error.
    let Err(error) = source.open(&spec) else {
        panic!("a reload read a locked table");
    };
    let waited = clock.elapsed();
    locker.run("COMMIT");
    let timed_out = matches!(error.downcast_ref::<Error>(), Some(Error::TimedOut));
    assert!(timed_out, "{error}");
    assert!(waited < Duration::from_secs(4), "{waited:?}");
    let mut source = reload_source(&db, db.dsn.clone());
    let (store, _) = load_round(&mut source, &spec);
    assert_eq!(counted(&store), counted_in(&mut db));
}
