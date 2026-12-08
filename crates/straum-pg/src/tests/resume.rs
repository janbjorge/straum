//! A resume of the physical stream from a save (ADR-0027): a new
//! temporary slot streams from a saved redo point, and skips each commit
//! at or below the saved LSN. The cells come from a store that the test
//! keeps, as the save file will hold them.

use std::slice;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use straum_app::{Change, Commit, LoadCounts, Lsn, Reason, Source, WalRemoved, refused};
use straum_domain::{Spec, Store};

use super::references::*;
use super::support::*;
use crate::source::{Postgres, parse_lsn};

/// How long a step of a test waits for each commit.
const COMMIT_WAIT: Duration = Duration::from_millis(100);

/// A resume from the redo point that the stream gave applies each commit
/// after the save and no other: its store answers as a full load of the
/// tables after them does, and as SQL does. A transaction open at the save
/// keeps the redo point before its first change, and comes whole.
#[test]
fn a_resume_applies_each_commit_after_the_save() {
    let pg = postgres_at_replica(&tag());
    let mut db = Db::new(&pg, "resumed", TABLES);
    let mut rng = Rng::new(43);
    let spec = start_tables(&mut db, &mut rng);
    let mut first = source_over(db.dsn.clone(), &db.name, PHYSICAL);
    let mut store = loaded(&mut first, &spec);
    let mut next = 100;
    let (_, early) = safe_point(&mut db, &mut first, &mut store, &mut rng, &mut next);
    // Open at the save: it changes rows before the next checkpoint.
    let mut open = db.another_connection();
    let before_open = open.insert_lsn();
    open.run("BEGIN");
    next += 1;
    open.run(&rng.trip(next));
    db.run("CHECKPOINT");
    let late = last_redo(&mut db);
    db.run("SELECT pg_log_standby_snapshot()");
    let mut written = Lsn(0);
    for _ in 0..5 {
        next += 1;
        let changes = format!(
            "{} UPDATE $S.trips SET tip = tip + 1 WHERE id = {}",
            rng.trip(next),
            next - 3
        );
        written = db.run_committed(&changes);
    }
    let saved = apply_through(&mut first, &mut store, written)
        .last()
        .unwrap()
        .lsn;
    let redo = first.redo(saved).unwrap();
    assert!(early <= redo && redo <= before_open, "{redo}");
    assert!(redo < late, "{redo} {late}");
    // As a crash: the slot goes with the stream.
    drop(first);
    open.run("COMMIT");
    db.run("DELETE FROM $S.trips WHERE id % 5 = 0");
    db.run("UPDATE $S.zones SET borough = 'Brooklyn' WHERE id = 2");
    next += 1;
    let last = db.run_committed(&rng.trip(next));
    let mut second = source_over(db.dsn.clone(), &db.name, PHYSICAL);
    second.resume(&spec, redo, saved).unwrap();
    // The first status update holds the WAL from the redo point, before
    // the newer checkpoint that the new slot reserved from.
    holds_wal_from(&mut db, redo);
    let resumed = apply_through(&mut second, &mut store, last);
    assert!(resumed.iter().all(|commit| commit.lsn > saved));
    let mut third = source_over(db.dsn.clone(), &db.name, PHYSICAL);
    let fresh = loaded(&mut third, &spec);
    for Reference { sql, ask, scales } in taxi_oracles(2) {
        let ours = sorted(printed(&store.ask(&ask).unwrap(), &scales));
        let loaded = sorted(printed(&fresh.ask(&ask).unwrap(), &scales));
        assert_eq!(ours, loaded, "{}", ask.view);
        assert_eq!(ours, sorted(db.rows(&sql)), "{}", ask.view);
    }
}

/// A resume from a redo point after the first change of a transaction
/// that commits after the save stops at that commit, as the WAL it reads
/// lacks part of it. The stream never gives such a redo point.
#[test]
fn a_resume_stops_at_a_transaction_from_before_its_redo_point() {
    let pg = postgres_at_replica(&tag());
    let mut db = Db::new(&pg, "unresumed", TABLES);
    let mut rng = Rng::new(47);
    let spec = start_tables(&mut db, &mut rng);
    let mut first = source_over(db.dsn.clone(), &db.name, PHYSICAL);
    let mut store = loaded(&mut first, &spec);
    let mut open = db.another_connection();
    open.run("BEGIN");
    open.run(&rng.trip(100));
    db.run("CHECKPOINT");
    let late = last_redo(&mut db);
    db.run("SELECT pg_log_standby_snapshot()");
    let written = db.run_committed(&rng.trip(101));
    let saved = apply_through(&mut first, &mut store, written)
        .last()
        .unwrap()
        .lsn;
    // The checkpoint after its first change is not safe while it runs.
    let given = first.redo(saved);
    assert!(given.is_none_or(|redo| redo < late), "{given:?} {late}");
    drop(first);
    open.run("COMMIT");
    db.run(&rng.trip(102));
    let mut second = source_over(db.dsn.clone(), &db.name, PHYSICAL);
    second.resume(&spec, late, saved).unwrap();
    let error = failure(&mut second).to_string();
    assert!(
        error.ends_with("has a commit whose transaction started before the saved redo point"),
        "{error}"
    );
}

/// When the server removed the WAL from the saved redo point, the resume
/// fails with the LSN it reached, before the saved LSN, so a full load
/// follows.
#[test]
fn a_resume_from_removed_wal_says_how_far_it_read() {
    let pg = postgres_at_replica(&tag());
    let mut db = Db::new(&pg, "removed", TABLES);
    let mut rng = Rng::new(53);
    let spec = start_tables(&mut db, &mut rng);
    let mut first = source_over(db.dsn.clone(), &db.name, PHYSICAL);
    let mut store = loaded(&mut first, &spec);
    let mut next = 100;
    let (saved, redo) = safe_point(&mut db, &mut first, &mut store, &mut rng, &mut next);
    drop(first);
    // wal_keep_size is 0, so each checkpoint removes the WAL before its
    // redo point.
    for _ in 0..2 {
        for _ in 0..3 {
            next += 1;
            db.run(&rng.trip(next));
            db.run("SELECT pg_switch_wal()");
        }
        db.run("CHECKPOINT");
    }
    let kept = db.rows(&format!(
        "SELECT count(*) FROM pg_ls_waldir() WHERE name = pg_walfile_name('{redo}')"
    ));
    assert_eq!(kept[0][0].as_deref(), Some("0"));
    let mut second = source_over(db.dsn.clone(), &db.name, PHYSICAL);
    let error = match second.resume(&spec, redo, saved) {
        Ok(()) => failure(&mut second),
        Err(error) => error,
    };
    let Some(removed) = error.downcast_ref::<WalRemoved>() else {
        panic!("{error}");
    };
    assert!(removed.reached <= redo, "{removed}");
    assert_eq!(refused(saved, removed.reached), Some(Reason::Removed));
}

/// Two reads of one server, spec and tables give one origin, with the
/// system identifier and the timeline of the server. A rewrite of a
/// table, a new column and another spec each change it.
#[test]
fn the_origin_follows_the_spec_and_the_tables() {
    let pg = postgres_at_replica(&tag());
    let mut db = Db::new(&pg, "origin", TABLES);
    let mut rng = Rng::new(59);
    let spec = start_tables(&mut db, &mut rng);
    let mut source = source_over(db.dsn.clone(), &db.name, PHYSICAL);
    let first = source.origin(&spec).unwrap();
    assert_eq!(source.origin(&spec).unwrap(), first);
    let system = db.rows("SELECT system_identifier::text FROM pg_control_system()");
    assert_eq!(Some(first.system.to_string()), system[0][0]);
    assert_eq!(first.timeline, 1);
    assert_eq!(first.format, Store::FORMAT_FINGERPRINT);
    db.run("VACUUM FULL $S.trips");
    let rewritten = source.origin(&spec).unwrap();
    assert_ne!(rewritten.schema, first.schema);
    assert_eq!(rewritten.spec_hash, first.spec_hash);
    db.run("ALTER TABLE $S.zones ADD COLUMN note text");
    let added = source.origin(&spec).unwrap();
    assert_ne!(added.schema, rewritten.schema);
    let other = db.spec(&SPEC.replace("'1 hour', '1 day'", "'1 hour'"));
    let respecified = source.origin(&other).unwrap();
    assert_ne!(respecified.spec_hash, added.spec_hash);
    assert_eq!(respecified.system, first.system);
}

/// Zones and trips before the first stream, and the spec over them.
fn start_tables(db: &mut Db, rng: &mut Rng) -> Spec {
    db.run(
        "INSERT INTO $S.zones VALUES (1, 'Queens', 1.5), (2, 'Bronx', NULL), (3, 'Manhattan', 9.5)",
    );
    for id in 0..20 {
        db.run(&rng.trip(id));
    }
    db.spec(SPEC)
}

/// Each table of `spec` loaded from a new stream of `source`, as the
/// writer loads them.
fn loaded(source: &mut Postgres, spec: &Spec) -> Store {
    let opened = source.open(spec).unwrap();
    let mut store = Store::new(spec.clone());
    store.advance(seconds(opened.at));
    for dim in spec.dims() {
        let names = slice::from_ref(&dim.name);
        source
            .load(names, &mut store, &LoadCounts::default())
            .unwrap();
    }
    for views in spec.facts_by_table() {
        source
            .load(&views, &mut store, &LoadCounts::default())
            .unwrap();
    }
    store
}

/// Commits a trip, then logs which transactions run, until the stream
/// knows a redo point that is safe for what it applied. Returns the
/// last commit applied and that redo point.
fn safe_point(
    db: &mut Db,
    source: &mut Postgres,
    store: &mut Store,
    rng: &mut Rng,
    next: &mut u64,
) -> (Lsn, Lsn) {
    db.run("CHECKPOINT");
    let wait = Wait::new("a safe redo point");
    loop {
        wait.check();
        db.run("SELECT pg_log_standby_snapshot()");
        *next += 1;
        let written = db.run_committed(&rng.trip(*next));
        let applied = apply_through(source, store, written).last().unwrap().lsn;
        if let Some(redo) = source.redo(applied) {
            return (applied, redo);
        }
    }
}

/// The redo point of the last checkpoint.
fn last_redo(db: &mut Db) -> Lsn {
    let rows = db.rows("SELECT redo_lsn FROM pg_control_checkpoint()");
    parse_lsn(rows[0][0].as_deref().unwrap()).unwrap()
}

/// Waits until the newest slot holds the WAL from `redo` or before it.
fn holds_wal_from(db: &mut Db, redo: Lsn) {
    let wait = Wait::within(Duration::from_secs(1), &format!("a slot from {redo}"));
    loop {
        wait.check();
        let rows = db.rows(
            "SELECT restart_lsn FROM pg_replication_slots WHERE active
             ORDER BY slot_name DESC LIMIT 1",
        );
        let restart = rows
            .first()
            .and_then(|row| row[0].as_deref())
            .and_then(parse_lsn);
        if restart.is_some_and(|restart| restart <= redo) {
            return;
        }
        wait.poll();
    }
}

/// The commits that `source` streams until one at or past `written`,
/// each applied to `store` as the writer applies it.
fn apply_through(source: &mut Postgres, store: &mut Store, written: Lsn) -> Vec<Commit> {
    let wait = Wait::new(&format!("a commit past {written}"));
    let mut commits = Vec::new();
    loop {
        wait.check();
        let Some(commit) = source.next_commit(COMMIT_WAIT).unwrap() else {
            continue;
        };
        apply(store, &commit);
        let done = commit.lsn >= written;
        commits.push(commit);
        if done {
            return commits;
        }
    }
}

fn apply(store: &mut Store, commit: &Commit) {
    store.advance(seconds(commit.committed));
    for change in &commit.changes {
        match change {
            Change::Insert { table, row } => store.add_row(table.as_str(), row).unwrap(),
            Change::Update { table, old, new } => {
                store.update_row(table.as_str(), old, new).unwrap();
            }
            Change::Delete { table, old } => store.remove_row(table.as_str(), old).unwrap(),
            Change::Truncate { table } => store.clear(table.as_str()),
            Change::Unfit { table, drift } => panic!("{table}: {drift}"),
        }
    }
}

/// The error that ends the stream of `source`.
fn failure(source: &mut Postgres) -> straum_app::SourceError {
    let wait = Wait::new("the stream to fail");
    loop {
        wait.check();
        if let Err(error) = source.next_commit(COMMIT_WAIT) {
            return error;
        }
    }
}

fn seconds(time: SystemTime) -> i64 {
    let since = time.duration_since(UNIX_EPOCH).unwrap();
    i64::try_from(since.as_secs()).unwrap()
}

fn sorted(mut rows: Vec<Vec<Option<String>>>) -> Vec<Vec<Option<String>>> {
    rows.sort();
    rows
}
