//! A spec table that stops being the one Straum loaded, with no change
//! the stream reads to say so: left out of the publication, its rows or
//! an action filtered out by the publication, also for a time only,
//! renamed away with another table made under its name, a parent of a
//! table that inherits from it, a label of an enum it reads renamed, a
//! column it reads rewritten to its own type or put at another place
//! under its name. Each reading of the WAL checks the tables, so Straum
//! stops, and the setup check of the next start names the problem. A
//! reading after the stream failed gives the stream's error.

use std::thread;
use std::time::{Duration, Instant};

use straum_app::{Change, Drift, Source};
use straum_domain::{Ask, Value};

use super::references::{SPEC, TABLES, TASKS, TASKS_SPEC};
use super::support::*;
use crate::catalog;
use crate::source::{AfterRead, Postgres, Replication, Settings, hold_tables, read_in_time};

/// Opens a source of `db` over the spec `text` and loads it.
fn loaded(db: &Db, text: &str) -> Postgres {
    let spec = db.spec(text);
    let mut source = db.pg();
    source.open(&spec).unwrap();
    load_all(&mut source, &spec).unwrap();
    source
}

/// The next reading of the WAL fails with `text`.
fn assert_stops(source: &mut Postgres, db: &Db, text: &str) {
    assert_eq!(source.wal().unwrap_err().to_string(), db.sql(text));
}

/// The table made again under its name: the same columns as the one
/// renamed away, published.
const MADE_AGAIN: &str = "
ALTER TABLE $S.trips RENAME TO trips_old;
CREATE TABLE $S.trips (LIKE $S.trips_old INCLUDING ALL);
ALTER TABLE $S.trips REPLICA IDENTITY FULL;
ALTER PUBLICATION $S ADD TABLE $S.trips;
";

#[test]
fn a_table_left_out_of_the_publication_stops_the_stream() {
    let pg = postgres();
    let mut db = Db::new(&pg, "unpublished", TABLES);
    let mut source = loaded(&db, SPEC);
    assert!(source.wal().is_ok());
    db.run("ALTER PUBLICATION $S DROP TABLE $S.trips");
    assert_stops(
        &mut source,
        &db,
        r#"trips: publication $S leaves out $S.trips: ALTER PUBLICATION "$S" ADD TABLE "$S"."trips""#,
    );
}

/// A publication altered to leave out an action, or to filter a table's
/// rows, sends nothing the stream reads, and the totals would drift: the
/// reading of the WAL finds it. All four actions again stop the stream
/// too: an update made between did not come.
#[test]
fn a_publication_narrowed_stops_the_stream() {
    let pg = postgres();
    let mut db = Db::new(&pg, "narrowed", TABLES);
    let mut source = loaded(&db, SPEC);
    db.run("ALTER PUBLICATION $S SET (publish = 'insert')");
    assert_stops(
        &mut source,
        &db,
        "publication $S must publish insert, update, delete and truncate",
    );
    db.run("ALTER PUBLICATION $S SET (publish = 'insert, update, delete, truncate')");
    assert_stops(&mut source, &db, CHANGED);
    db.run(
        "ALTER PUBLICATION $S DROP TABLE $S.trips;
         ALTER PUBLICATION $S ADD TABLE $S.trips WHERE (fare > 0)",
    );
    assert_stops(
        &mut source,
        &db,
        "trips: publication $S filters the rows of $S.trips; Straum needs every row",
    );
}

/// The publication changes and changes back before the next reading of
/// the WAL, with a change of `trips` between. pgoutput reads each change
/// with the publication of its time and does not send that change. The
/// publication is then as Straum loaded it, but the totals drift: the
/// reading of the WAL finds the change. A `SET TABLE` with the same
/// tables changes nothing and keeps the stream.
const UNDONE: [[&str; 3]; 3] = [
    [
        "ALTER PUBLICATION $S DROP TABLE $S.trips",
        "INSERT INTO $S.trips VALUES (2, now(), NULL, 1, 10.00, NULL, 1)",
        "ALTER PUBLICATION $S ADD TABLE $S.trips",
    ],
    [
        "ALTER PUBLICATION $S SET (publish = 'insert')",
        "UPDATE $S.trips SET tip = tip + 1",
        "ALTER PUBLICATION $S SET (publish = 'insert, update, delete, truncate')",
    ],
    [
        "ALTER PUBLICATION $S SET TABLE $S.zones, $S.trips WHERE (fare > 50), $S.logins",
        "INSERT INTO $S.trips VALUES (2, now(), NULL, 1, 10.00, NULL, 1)",
        "ALTER PUBLICATION $S SET TABLE $S.zones, $S.trips, $S.logins",
    ],
];

/// The error of a publication altered after the load.
const CHANGED: &str =
    "publication $S was altered after the load; a change made in between can be missing";

#[test]
fn a_publication_changed_and_changed_back_stops_the_stream() {
    let pg = postgres();
    let mut readings = Vec::new();
    let mut expected = Vec::new();
    for (index, [change, write, back]) in UNDONE.into_iter().enumerate() {
        let mut db = Db::new(&pg, &format!("changedback{index}"), TABLES);
        db.run(&Rng::new(3).trip(1));
        let mut source = loaded(&db, SPEC);
        db.run("ALTER PUBLICATION $S SET TABLE $S.zones, $S.trips, $S.logins");
        assert!(source.wal().is_ok());
        db.run(change);
        db.run(write);
        db.run(back);
        readings.push((change, source.wal().err().map(|error| error.to_string())));
        expected.push((change, Some(db.sql(CHANGED))));
    }
    assert_eq!(readings, expected);
}

/// A rename of a column not read, and labels added before others until the
/// enum is numbered again, change nothing Straum reads.
#[test]
fn an_unread_rename_and_a_renumbered_enum_keep_the_stream() {
    let pg = postgres();
    let mut db = Db::new(&pg, "unreadrename", TABLES);
    let mut source = loaded(&db, SPEC);
    db.run("ALTER TABLE $S.trips RENAME id TO trip_id");
    db.run("INSERT INTO $S.trips (trip_id, at, zone_id, tip) VALUES (1, now(), 1, 2)");
    let commit = source.next_commit(LONG).unwrap().unwrap();
    assert!(
        matches!(commit.changes[0], Change::Insert { .. }),
        "{:?}",
        commit.changes
    );

    let mut db = Db::new(&pg, "renumbered", TASKS);
    let mut source = loaded(&db, TASKS_SPEC);
    for index in 0..40 {
        db.run(&format!(
            "ALTER TYPE $S.kind ADD VALUE 'v{index}' BEFORE 'shelf'"
        ));
        assert!(source.wal().is_ok(), "value {index}");
    }
}

/// A column read that swaps names with an earlier one not read, and back.
#[test]
fn a_swap_with_an_unread_column_and_back_does_not_read_as_loaded() {
    let pg = postgres();
    let mut db = Db::new(&pg, "swapunread", TABLES);
    db.run(
        "ALTER TABLE $S.trips DROP tip; ALTER TABLE $S.trips ADD unused int;
         ALTER TABLE $S.trips ADD tip int",
    );
    let mut source = loaded(&db, SPEC);
    db.run("ALTER TABLE $S.trips RENAME tip TO t; ALTER TABLE $S.trips RENAME unused TO tip");
    db.run("INSERT INTO $S.trips (id, at, tip, t) VALUES (1, now(), 777, 2)");
    db.run("ALTER TABLE $S.trips RENAME tip TO unused; ALTER TABLE $S.trips RENAME t TO tip");
    let commit = source.next_commit(LONG).unwrap().unwrap();
    assert!(
        matches!(commit.changes[0], Change::Unfit { .. }),
        "{:?}",
        commit.changes
    );
}

/// The same, where the two swap in one reading, and back.
#[test]
fn a_full_swap_with_an_earlier_column_and_back_does_not_read_as_loaded() {
    let pg = postgres();
    let mut db = Db::new(&pg, "fullswap", TABLES);
    db.run(
        "ALTER TABLE $S.trips DROP tip; ALTER TABLE $S.trips ADD unused int;
         ALTER TABLE $S.trips ADD tip int",
    );
    let mut source = loaded(&db, SPEC);
    let swap = "ALTER TABLE $S.trips RENAME unused TO t; \
                ALTER TABLE $S.trips RENAME tip TO unused; \
                ALTER TABLE $S.trips RENAME t TO tip";
    db.run(swap);
    db.run("INSERT INTO $S.trips (id, at, unused, tip) VALUES (1, now(), 2, 777)");
    db.run(swap);
    let commit = source.next_commit(LONG).unwrap().unwrap();
    assert!(
        matches!(commit.changes[0], Change::Unfit { .. }),
        "{:?}",
        commit.changes
    );
}

/// A drop of a column not read, a row, and then a column added change
/// nothing Straum reads.
#[test]
fn an_unread_drop_and_a_later_add_keep_the_stream() {
    let pg = postgres();
    let mut db = Db::new(&pg, "dropadd", TABLES);
    db.run(
        "ALTER TABLE $S.trips DROP tip; ALTER TABLE $S.trips ADD unused int;
         ALTER TABLE $S.trips ADD tip int",
    );
    let mut source = loaded(&db, SPEC);
    for (id, change) in [
        (1, "ALTER TABLE $S.trips DROP unused"),
        (2, "ALTER TABLE $S.trips ADD other int"),
    ] {
        db.run(change);
        db.run(&format!(
            "INSERT INTO $S.trips (id, at, tip) VALUES ({id}, now(), 2)"
        ));
    }
    for _ in 0..2 {
        let commit = source.next_commit(LONG).unwrap().unwrap();
        assert!(
            matches!(commit.changes[0], Change::Insert { .. }),
            "{:?}",
            commit.changes
        );
    }
}

/// A rename back in the transaction that adds a label still shows.
#[test]
fn a_label_renamed_back_with_an_add_stops_the_stream() {
    let pg = postgres();
    let mut db = Db::new(&pg, "renameadd", TASKS);
    let mut source = loaded(&db, TASKS_SPEC);
    db.run("ALTER TYPE $S.kind RENAME VALUE 'shelf' TO 'rack'");
    db.run(
        "BEGIN; ALTER TYPE $S.kind RENAME VALUE 'rack' TO 'shelf';
         ALTER TYPE $S.kind ADD VALUE 'zzz'; COMMIT",
    );
    assert!(source.wal().is_err());
}

/// A column that changes to a collation which compares unlike its bytes
/// stops the stream.
#[test]
fn a_changed_collation_stops_the_stream() {
    let pg = postgres();
    let mut db = Db::new(&pg, "recollate", TABLES);
    let mut source = loaded(&db, SPEC);
    db.run(
        "CREATE COLLATION $S.ci (provider = icu, locale = 'und-u-ks-level2',
                                 deterministic = false);
         ALTER TABLE $S.zones ALTER borough TYPE text COLLATE $S.ci",
    );
    assert!(source.wal().is_err());
}

/// A change made and undone before the next reading of the WAL leaves the
/// catalog as it was loaded. The stream still brings the change under the
/// names of its time, and that stops Straum.
#[test]
fn columns_swapped_and_back_do_not_read_as_loaded() {
    let pg = postgres();
    let mut db = Db::new(&pg, "swapped", TABLES);
    let mut source = loaded(&db, SPEC);
    let swap = "ALTER TABLE $S.trips RENAME tip TO t; ALTER TABLE $S.trips RENAME zone_id TO tip;
                ALTER TABLE $S.trips RENAME t TO zone_id;";
    db.run(swap);
    db.run("INSERT INTO $S.trips (id, at, zone_id, tip) VALUES (1, now(), 1, 99)");
    db.run(swap);
    let commit = source.next_commit(LONG).unwrap().unwrap();
    assert!(
        matches!(commit.changes[0], Change::Unfit { .. }),
        "{:?}",
        commit.changes
    );
}

#[test]
fn a_label_renamed_and_back_stops_the_stream() {
    let pg = postgres();
    let mut db = Db::new(&pg, "relabelback", TASKS);
    let mut source = loaded(&db, TASKS_SPEC);
    assert!(source.wal().is_ok());
    db.run("ALTER TYPE $S.kind RENAME VALUE 'shelf' TO 'rack'");
    db.run("ALTER TYPE $S.kind RENAME VALUE 'rack' TO 'shelf'");
    assert!(source.wal().is_err());
}

#[test]
fn a_publication_via_the_partition_root_is_refused() {
    let pg = postgres();
    let mut db = Db::new(&pg, "viaroot", TABLES);
    db.run("ALTER PUBLICATION $S SET (publish_via_partition_root = true)");
    let error = db.pg().open(&db.spec(SPEC)).unwrap_err().to_string();
    assert_eq!(
        error,
        db.sql(
            "publication $S has publish_via_partition_root: \
             ALTER PUBLICATION \"$S\" SET (publish_via_partition_root = false)"
        )
    );
}

/// The table renamed away still sends its changes, under its new name:
/// they no longer read as the spec's. The reading of the WAL finds
/// another table under the name.
#[test]
fn a_table_renamed_away_and_made_again_stops_the_stream() {
    let pg = postgres();
    let mut db = Db::new(&pg, "replaced", TABLES);
    let mut source = loaded(&db, SPEC);
    db.run(MADE_AGAIN);
    db.run(&Rng::new(1).trip(1).replace("$S.trips", "$S.trips_old"));
    let commit = source.next_commit(LONG).unwrap().unwrap();
    assert_eq!(
        commit.changes,
        [Change::Unfit {
            table: id("trips"),
            drift: Drift::Altered,
        }]
    );
    assert_stops(
        &mut source,
        &db,
        "trips: $S.trips is another table than the one Straum loaded",
    );
}

/// The error of a spec table that another table inherits from.
const CHILDREN: &str = "trips: tables inherit from $S.trips; Straum reads a table without children";

/// A child made after the load: a query of `trips` counts the child's
/// rows, but their changes come under the child's name. The reading of
/// the WAL finds the child.
#[test]
fn a_child_made_after_the_load_stops_the_logical_stream() {
    let pg = postgres();
    let mut db = Db::new(&pg, "child_logical", TABLES);
    let mut source = loaded(&db, SPEC);
    assert!(source.wal().is_ok());
    db.run("CREATE TABLE $S.trips_child () INHERITS ($S.trips)");
    db.run(&Rng::new(7).trip(100).replace("$S.trips", "$S.trips_child"));
    assert_stops(&mut source, &db, CHILDREN);
}

/// A table made a child of a spec table after the load is a child too.
#[test]
fn a_table_made_to_inherit_from_a_spec_table_stops_the_logical_stream() {
    let pg = postgres();
    let mut db = Db::new(&pg, "inherit_logical", TABLES);
    db.run("CREATE TABLE $S.extra (LIKE $S.trips)");
    let mut source = loaded(&db, SPEC);
    assert!(source.wal().is_ok());
    db.run("ALTER TABLE $S.extra INHERIT $S.trips");
    assert_stops(&mut source, &db, CHILDREN);
}

/// A spec table made a child of another table still reads its own rows
/// alone: the stream keeps on.
#[test]
fn a_spec_table_made_a_child_keeps_the_logical_stream() {
    let pg = postgres();
    let mut db = Db::new(&pg, "inherit_parent", TABLES);
    db.run("CREATE TABLE $S.base ()");
    let mut source = loaded(&db, SPEC);
    db.run("ALTER TABLE $S.trips INHERIT $S.base");
    source.wal().unwrap();
}

/// Tasks in two groups, one of each kind of task, so the view holds both
/// labels of `kind`.
const SOME_TASKS: &str = "
INSERT INTO $S.taskgroups VALUES (1, 1, 'pick'), (1, 2, 'pack');
INSERT INTO $S.tasks VALUES
    (1, 1, 1, '2024-01-15 10:00', NULL, 3, 'grid'),
    (2, 1, 2, '2024-01-15 11:00', NULL, 4, 'shelf');
";

/// A label renamed leaves the rows loaded with the old one, and sends
/// nothing the logical stream reads: the reading of the WAL finds it.
#[test]
fn a_label_renamed_stops_the_logical_stream() {
    let pg = postgres();
    let mut db = Db::new(&pg, "relabelled", TASKS);
    db.run(SOME_TASKS);
    let mut source = loaded(&db, TASKS_SPEC);
    assert!(source.wal().is_ok());
    // A label added is nothing: no row loaded holds it.
    db.run("ALTER TYPE $S.kind ADD VALUE 'bin'");
    assert!(source.wal().is_ok());
    db.run("ALTER TYPE $S.kind RENAME VALUE 'shelf' TO 'rack'");
    assert_stops(
        &mut source,
        &db,
        "tasks: a label of an enum $S.tasks reads was renamed",
    );
}

/// A rewrite gives its rows the xid of the transaction that made it, so
/// a snapshot taken before sees the table empty, and the logical stream
/// sends nothing of it. A start holds its tables until the load ends: a
/// rewrite asked for meanwhile waits for it, and the load reads every row.
#[test]
fn a_rewrite_during_the_load_waits_for_it() {
    let pg = postgres();
    let mut db = Db::new(&pg, "rewritten", TABLES);
    let mut rng = Rng::new(3);
    for id in 1..=5 {
        db.run(&rng.trip(id));
    }
    let spec = db.spec(SPEC);
    let mut source = db.pg();
    source.open(&spec).unwrap();
    let mut other = db.another_connection();
    let rewrite = thread::spawn(move || {
        other.run("ALTER TABLE $S.trips ALTER COLUMN tip TYPE int USING tip + 0");
    });
    // Time for the rewrite to reach the lock, or, without one, to end.
    thread::sleep(Duration::from_millis(500));
    let store = load_all(&mut source, &spec).unwrap();
    rewrite.join().unwrap();
    let every_trip = Ask {
        view: id("trips"),
        measures: vec![id("trips")],
        keys: Vec::new(),
        filter: Vec::new(),
        having: Vec::new(),
        from: None,
        to: None,
        bounded: None,
        bound_zone: straum_domain::BoundZone::Utc,
    };
    let counted = store.ask(&every_trip).unwrap().rows[0].values[0].clone();
    assert_eq!(counted, Value::Int(5), "the load read the table empty");
}

/// A rewrite that ended after the snapshot but before the start held
/// its tables is found, and the start fails, to be made again; with
/// none, the tables are held.
#[test]
fn a_rewrite_before_the_tables_are_held_fails_the_start() {
    let pg = postgres();
    let mut db = Db::new(&pg, "rewritten_before", TABLES);
    let spec = db.spec(SPEC);
    for rewrite in [false, true] {
        let mut connection = sql_connection(&db.dsn);
        connection
            .execute("BEGIN READ ONLY ISOLATION LEVEL REPEATABLE READ")
            .unwrap();
        let tables = catalog::read(&mut connection, &spec, &db.name, Replication::Logical).unwrap();
        if rewrite {
            db.run("ALTER TABLE $S.trips ALTER COLUMN tip TYPE int USING tip + 0");
        }
        let held = hold_tables(&mut connection, &tables);
        if !rewrite {
            held.unwrap();
            continue;
        }
        assert_eq!(
            held.unwrap_err().to_string(),
            db.sql("trips: $S.trips was rewritten as Straum started")
        );
    }
}

/// A table dropped and made again under its name, after the snapshot and
/// before the start held its tables, is a rewrite too: the lock takes the
/// new table, and the snapshot sees the old one.
#[test]
fn a_table_made_again_before_the_tables_are_held_fails_the_start() {
    let pg = postgres();
    let mut db = Db::new(&pg, "remade_before", TABLES);
    let spec = db.spec(SPEC);
    let mut connection = sql_connection(&db.dsn);
    connection
        .execute("BEGIN READ ONLY ISOLATION LEVEL REPEATABLE READ")
        .unwrap();
    let tables = catalog::read(&mut connection, &spec, &db.name, Replication::Logical).unwrap();
    db.run(
        "CREATE TABLE $S.trips_new (LIKE $S.trips INCLUDING ALL);
         DROP TABLE $S.trips; ALTER TABLE $S.trips_new RENAME TO trips",
    );
    let held = hold_tables(&mut connection, &tables);
    assert_eq!(
        held.unwrap_err().to_string(),
        db.sql("trips: $S.trips was rewritten as Straum started")
    );
}

/// A table another session locks, or waits to lock, against a read fails
/// the start at the lock timeout, naming the table, rather than hanging
/// it; once let go, the tables are read and held, and what follows waits
/// on no lock timeout. A whole start would wait first on the locker's
/// transaction as its slot is made, so the reading runs alone.
#[test]
fn a_table_locked_away_fails_the_start_in_time() {
    let pg = postgres();
    let db = Db::new(&pg, "lockedaway", TABLES);
    let spec = db.spec(SPEC);
    let mut locker = db.another_connection();
    locker.run("BEGIN; LOCK TABLE $S.trips IN ACCESS EXCLUSIVE MODE");
    let mut connection = sql_connection(&db.dsn);
    // A hang would otherwise outlast the test.
    let hang = Duration::from_secs(30);
    connection.set_read_timeout(hang);
    let begin = "BEGIN READ ONLY ISOLATION LEVEL REPEATABLE READ";
    connection.execute(begin).unwrap();
    let logical = Replication::Logical;
    let settings = Settings::new(db.dsn.clone(), &db.name, ROW_LIMIT, logical, STREAM_MEMORY);
    let clock = Instant::now();
    let read = read_in_time(&mut connection, &spec, &settings, AfterRead::HoldTables);
    assert!(clock.elapsed() < hang, "the start waited out the lock");
    assert_eq!(
        read.err().unwrap().to_string(),
        db.sql(
            "the start waited 5 s for a lock on $S.trips; another session holds or waits \
             for one that blocks a read, as ALTER TABLE takes"
        )
    );
    locker.run("ROLLBACK");
    connection.execute(begin).unwrap();
    read_in_time(&mut connection, &spec, &settings, AfterRead::HoldTables).unwrap();
    let shown = connection.rows("SHOW lock_timeout").unwrap();
    assert_eq!(shown, [[Some("0".to_owned())]]);
}

/// `ALTER COLUMN .. TYPE` to the same type, `USING` an expression,
/// rewrites every row and sends nothing the logical stream reads: the
/// reading of the WAL finds the column's catalog row written anew. A
/// `VACUUM FULL` rewrites the rows with the same values and a column
/// added is no column Straum reads: neither stops Straum.
#[test]
fn a_column_altered_to_its_own_type_stops_the_logical_stream() {
    let pg = postgres();
    let mut db = Db::new(&pg, "usingsame", TABLES);
    let mut rng = Rng::new(3);
    for id in 1..=5 {
        db.run(&rng.trip(id));
    }
    let mut source = loaded(&db, SPEC);
    db.run("VACUUM FULL $S.trips");
    db.run("ALTER TABLE $S.trips ADD COLUMN note text");
    assert!(source.wal().is_ok());
    db.run("ALTER TABLE $S.trips ALTER COLUMN fare TYPE numeric(10, 2) USING fare + 1");
    assert_stops(
        &mut source,
        &db,
        "trips: a column Straum reads of $S.trips was altered",
    );
}

/// A grant on a column, its statistics target, its storage, a first
/// default and a NOT NULL set or dropped write its catalog row anew and
/// leave its values and type as they were: none stops Straum. A type of
/// another width does.
#[test]
fn a_column_granted_keeps_the_logical_stream_and_one_retyped_stops_it() {
    let pg = postgres();
    let mut db = Db::new(&pg, "granted", TABLES);
    db.run(&Rng::new(3).trip(1));
    let mut source = loaded(&db, SPEC);
    for kept in [
        "GRANT SELECT (fare) ON $S.trips TO PUBLIC",
        "ALTER TABLE $S.trips ALTER COLUMN fare SET STATISTICS 500",
        "ALTER TABLE $S.trips ALTER COLUMN rider SET STORAGE EXTERNAL",
        "ALTER TABLE $S.trips ALTER COLUMN tip SET DEFAULT 0",
        "ALTER TABLE $S.trips ALTER COLUMN at SET NOT NULL",
        "ALTER TABLE $S.trips ALTER COLUMN at DROP NOT NULL",
    ] {
        db.run(kept);
        source
            .wal()
            .unwrap_or_else(|error| panic!("{kept}: {error}"));
    }
    db.run("ALTER TABLE $S.trips ALTER COLUMN fare TYPE numeric(12, 2)");
    assert_stops(
        &mut source,
        &db,
        "trips: a column Straum reads of $S.trips was altered",
    );
}

/// The DDL that puts a column the spec reads at another place under its
/// name, of its type: the rows loaded hold another value under that name.
const MOVED: [&str; 2] = [
    "ALTER TABLE $S.trips RENAME tip TO tip_old; ALTER TABLE $S.trips RENAME extra TO tip",
    "ALTER TABLE $S.trips DROP tip; ALTER TABLE $S.trips ADD tip int",
];

/// A column read at another place sends a Relation with the same names
/// and types: the reading of the WAL finds the move. `tip` is the last
/// column read, so the order of the columns read stays the same. A column
/// the spec skips, dropped and added again, keeps the stream.
#[test]
fn a_column_read_at_another_place_stops_the_logical_stream() {
    let pg = postgres();
    for (index, moved) in MOVED.into_iter().enumerate() {
        let mut db = Db::new(&pg, &format!("moved{index}"), TABLES);
        db.run(&Rng::new(3).trip(1));
        db.run("ALTER TABLE $S.trips ADD extra int");
        let mut source = loaded(&db, SPEC);
        db.run("ALTER TABLE $S.trips DROP extra; ALTER TABLE $S.trips ADD extra int");
        assert!(source.wal().is_ok());
        db.run(moved);
        let error = source.wal().unwrap_err().to_string();
        assert_eq!(
            error,
            db.sql("trips: a column Straum reads of $S.trips was altered"),
            "{moved}"
        );
    }
}

/// The tables of [`TABLES`], plus a published table the spec does not
/// read.
fn with_other(db: &mut Db) {
    db.run("CREATE TABLE $S.other (id int); ALTER PUBLICATION $S ADD TABLE $S.other");
}

/// An `ALTER TABLE` that holds its lock on a spec table, or a lock on
/// another published table, keeps the reading of the WAL: it skips the
/// check of the publication's tables at the lock timeout and does not
/// wait out the read timeout.
#[test]
fn a_lock_on_a_published_table_keeps_the_reading_of_the_wal() {
    let pg = postgres();
    let mut db = Db::new(&pg, "lockedreading", TABLES);
    with_other(&mut db);
    let mut source = loaded(&db, SPEC);
    let mut locker = db.another_connection();
    for lock in [
        "ALTER TABLE $S.trips ADD COLUMN note text",
        "LOCK TABLE $S.other IN ACCESS EXCLUSIVE MODE",
    ] {
        locker.run(&format!("BEGIN; {lock}"));
        let clock = Instant::now();
        source
            .wal()
            .unwrap_or_else(|error| panic!("{lock}: {error}"));
        let waited = clock.elapsed();
        assert!(waited < Duration::from_secs(2), "{lock}: waited {waited:?}");
        locker.run("ROLLBACK");
    }
}

/// A spec table left out of the publication while a lock holds the check
/// of the publication's tables stops the stream all the same: the version
/// of the publication changed.
#[test]
fn a_table_left_out_under_a_lock_stops_the_stream() {
    let pg = postgres();
    let mut db = Db::new(&pg, "leftunderlock", TABLES);
    with_other(&mut db);
    let mut source = loaded(&db, SPEC);
    let mut locker = db.another_connection();
    locker.run("BEGIN; LOCK TABLE $S.other IN ACCESS EXCLUSIVE MODE");
    db.run("ALTER PUBLICATION $S DROP TABLE $S.trips");
    assert_stops(&mut source, &db, CHANGED);
}

/// A lock on one spec table holds the check of the publication. A column
/// of another spec table altered under that lock stops the stream at the
/// next reading of the WAL all the same: the check of the columns waits
/// on no table lock.
#[test]
fn a_column_altered_while_another_table_is_locked_stops_the_logical_stream() {
    let pg = postgres();
    let mut db = Db::new(&pg, "alteredunderlock", TABLES);
    db.run(&Rng::new(3).trip(1));
    let mut source = loaded(&db, SPEC);
    let mut locker = db.another_connection();
    locker.run("BEGIN; LOCK TABLE $S.zones IN ACCESS EXCLUSIVE MODE");
    db.run("ALTER TABLE $S.trips ALTER COLUMN fare TYPE numeric(10, 2) USING fare + 1");
    let read = source.wal().map_err(|error| error.to_string());
    assert_eq!(
        read.err(),
        Some(db.sql("trips: a column Straum reads of $S.trips was altered"))
    );
}

/// A lock on a published table that the spec does not read holds the
/// read of the publication's tables too: the start fails at the lock
/// timeout and names that table.
#[test]
fn a_lock_on_a_table_the_spec_does_not_read_is_named_at_the_start() {
    let pg = postgres();
    let mut db = Db::new(&pg, "otherlocked", TABLES);
    with_other(&mut db);
    let spec = db.spec(SPEC);
    let mut locker = db.another_connection();
    locker.run("BEGIN; LOCK TABLE $S.other IN ACCESS EXCLUSIVE MODE");
    let mut connection = sql_connection(&db.dsn);
    connection
        .execute("BEGIN READ ONLY ISOLATION LEVEL REPEATABLE READ")
        .unwrap();
    let logical = Replication::Logical;
    let settings = Settings::new(db.dsn.clone(), &db.name, ROW_LIMIT, logical, STREAM_MEMORY);
    let read = read_in_time(&mut connection, &spec, &settings, AfterRead::HoldTables);
    assert_eq!(
        read.err().map(|error| error.to_string()),
        Some(db.sql(
            "the start waited 5 s for a lock on $S.other; another session holds or waits \
             for one that blocks a read, as ALTER TABLE takes"
        ))
    );
}

/// After a column is dropped, the stream is whole and a reading gives its
/// own reason. A later change fails the stream, and PostgreSQL drops the
/// temporary slot. The next reading then gives the stream's reason.
#[test]
fn a_reading_after_the_stream_failed_says_why() {
    reading_after_the_stream_failed("slot_gone", true);
}

/// As [`a_reading_after_the_stream_failed_says_why`], after the last load
/// and before the first commit. Straum reads the WAL there once.
#[test]
fn a_reading_after_the_stream_failed_before_the_first_commit_says_why() {
    reading_after_the_stream_failed("slot_gone_loaded", false);
}

/// Fails the stream after the load, and checks the reasons that the
/// readings give. The first commit is asked for when `committed`.
fn reading_after_the_stream_failed(schema: &str, committed: bool) {
    let pg = postgres();
    let mut db = Db::new(&pg, schema, TABLES);
    db.run(&Rng::new(3).trip(1));
    let mut source = loaded(&db, SPEC);
    if committed {
        assert_eq!(source.next_commit(Duration::ZERO).unwrap(), None);
    }
    // The query of the stream's walsender names the publication, and the
    // publication has the name of the schema.
    let slot = db.rows(
        "SELECT s.slot_name FROM pg_replication_slots s
           JOIN pg_stat_activity a ON a.pid = s.active_pid
          WHERE a.backend_type = 'walsender' AND strpos(a.query, '$S') > 0",
    )[0][0]
        .clone()
        .unwrap();

    db.run("ALTER TABLE $S.trips DROP COLUMN rider");
    assert_stops(
        &mut source,
        &db,
        "trips: a column Straum reads of $S.trips was altered",
    );

    db.run(
        "INSERT INTO $S.trips (id, at, kind, zone_id, fare, tip) VALUES (2, now(), 'cab', 1, 1, 1)",
    );
    let wait = Wait::new("the failed stream's slot to go");
    let left = format!("SELECT 1 FROM pg_replication_slots WHERE slot_name = '{slot}'");
    while !db.rows(&left).is_empty() {
        wait.poll();
    }
    assert_stops(
        &mut source,
        &db,
        "trips: column rider of $S.trips was dropped or changed type",
    );
}

/// A table with a single column that Straum reads.
const ONE_COLUMN_TABLE: &str = "
CREATE TABLE $S.events (id bigint PRIMARY KEY, at timestamptz);
ALTER TABLE $S.events REPLICA IDENTITY FULL;
CREATE PUBLICATION $S FOR TABLE $S.events;
";

/// A spec that reads only `at` from `events`.
const ONE_COLUMN_SPEC: &str = "
CREATE VIEW events AS
SELECT buckets(e.at, '1 day', '7 days') AS bucket,
       count(*) AS events
FROM $S.events AS e
GROUP BY 1;
";

/// When every column Straum reads of a table is renamed or dropped, the
/// reading of the WAL still reports the table as altered. An unread column
/// does not stop the stream, and a dropped table reports missing, not
/// altered.
#[test]
fn dropping_or_renaming_all_read_columns_stops_the_logical_stream() {
    let pg = postgres();
    for (index, ddl) in [
        "ALTER TABLE $S.events RENAME COLUMN at TO created_at",
        "ALTER TABLE $S.events DROP COLUMN at",
    ]
    .into_iter()
    .enumerate()
    {
        let mut db = Db::new(&pg, &format!("allcols{index}"), ONE_COLUMN_TABLE);
        let mut source = loaded(&db, ONE_COLUMN_SPEC);
        db.run(
            "ALTER TABLE $S.events ADD COLUMN note text; ALTER TABLE $S.events DROP COLUMN note",
        );
        assert!(source.wal().is_ok());
        db.run(ddl);
        let error = source.wal().unwrap_err().to_string();
        assert_eq!(
            error,
            db.sql("events: a column Straum reads of $S.events was altered"),
            "{ddl}"
        );
    }

    let mut db = Db::new(&pg, "allcols_dropped", ONE_COLUMN_TABLE);
    let mut source = loaded(&db, ONE_COLUMN_SPEC);
    db.run("DROP TABLE $S.events");
    let error = source.wal().unwrap_err().to_string();
    assert_eq!(error, db.sql("events: table $S.events does not exist"));
}

/// A dead plain connection reconnects once and succeeds, while a catalog
/// setup failure returns at once without opening a second connection.
#[test]
fn a_setup_failure_during_wal_read_does_not_reconnect() {
    let pg = postgres();
    let mut db = Db::new(&pg, "noretry", TABLES);
    let tracker = super::watchdog::SocketTracker::to(pg.container.port);
    let spec = db.spec(SPEC);
    let mut source = source_logical(tracker.dsn(), &db.name);
    source.open(&spec).unwrap();
    load_all(&mut source, &spec).unwrap();
    source.wal().unwrap();
    // Replication, load, watchdog and plain: four connections.
    let wait = Wait::new("all four connections to open");
    while tracker.taken() < 4 {
        wait.poll();
    }
    assert_eq!(tracker.taken(), 4);

    // A terminated plain connection reconnects once and succeeds.
    let ended = db.rows(
        "SELECT count(pg_terminate_backend(pid, 5000)) FROM pg_stat_activity
          WHERE application_name = 'straum' AND backend_type = 'client backend'
            AND state = 'idle' AND query = 'COMMIT' AND pid <> pg_backend_pid()",
    );
    assert_ne!(ended[0][0].as_deref(), Some("0"));
    source.wal().unwrap();
    assert_eq!(tracker.taken(), 5);

    // A catalog setup failure must not open another connection to retry.
    db.run("ALTER PUBLICATION $S DROP TABLE $S.trips");
    assert_stops(
        &mut source,
        &db,
        r#"trips: publication $S leaves out $S.trips: ALTER PUBLICATION "$S" ADD TABLE "$S"."trips""#,
    );
    assert_eq!(tracker.taken(), 5);
}
