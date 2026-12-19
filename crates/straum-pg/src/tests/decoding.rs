//! Random workloads on the logical stream and in reload mode, each checked
//! against the view body of the spec, run in PostgreSQL. Over a random
//! workload, the parts of each subscription give the answers.

use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use straum_app::{App, Since, Step, Writer};
use straum_domain::{Answer, Ask, AskKey, Datum, Start, Width, Window};

use super::references::*;
use super::streams::*;
use super::support::*;
use crate::source::Postgres;

/// Random workloads, a seed each, over sessions whose transactions
/// interleave: inserts, HOT and other updates, keys changing, deletes,
/// savepoints kept and rolled back, aborts, two-phase commit, columns
/// added and dropped, `VACUUM` and checkpoints between. Straum makes its
/// logical slot at a random step, with transactions open, prepared or
/// committing all around. Each commit its load did not see then comes
/// once, so its views equal SQL's. `STRAUM_TEST_SEEDS` sets how many.
#[test]
fn follows_random_workloads_from_a_random_logical_start() {
    let pg = plain(image(&tag()).with_cmd(&[
        "-c",
        "wal_level=logical",
        "-c",
        "max_prepared_transactions=8",
    ]));
    let mut done = Done::default();
    for seed in seeds() {
        let name = format!("logical{seed}");
        done.add(follow_from_a_random_start(&pg, &name, seed, Db::writer));
    }
    assert!(done.all_ran(), "seeds {:?}: {done:?}", seeds());
}

/// The same workloads in reload mode. Before each round a part of the
/// workload runs, and transactions stay open or prepared across it.
/// After each round every view equals its SQL, at a position at or
/// above the server's position before the round.
#[test]
fn reloads_follow_random_workloads() {
    let pg = plain(image(&tag()).with_cmd(&["-c", "max_prepared_transactions=8"]));
    let mut done = Done::default();
    for seed in seeds() {
        let mut rng = Rng::new(5_000 + seed);
        let mut db = random_db(&pg, &format!("reload{seed}"), &mut rng);
        let source = source_over(db.dsn.clone(), &db.name, RELOAD);
        let app = App::new(db.spec(SPEC), LIMITS);
        let mut writer = Writer::new(app, source).reloading(EVERY, None);
        let mut workload = Workload::new(&db);
        let mut last = None;
        for round in 0..ROUNDS {
            let before = db.insert_lsn();
            let step = writer.step();
            let Ok(Step::Reloaded(lsn)) = step else {
                panic!("seed {seed}, round {round}: {step:?}");
            };
            let context = format!("seed {seed}, round {round}: {lsn}");
            assert!(
                lsn >= before && last < Some(lsn),
                "{context}, {before}, {last:?}"
            );
            last = Some(lsn);
            compare_after(&mut db, writer.app(), &taxi_oracles(2), &context);
            for _ in 0..STEPS / ROUNDS {
                workload.step(&mut rng, &mut db);
            }
        }
        // A prepared transaction outlives its session, so end each one.
        workload.finish(&mut db);
        done.add(workload.done);
    }
    assert!(done.all_ran(), "seeds {:?}: {done:?}", seeds());
}

/// Rounds of each workload in reload mode.
const ROUNDS: u64 = 8;

/// Runs the workload of `seed` over schema `name` on another thread,
/// starts the writer `writer_for` makes at a random step of it, goes on
/// while it streams, and checks its views equal SQL's at the end. Gives
/// the steps that ran.
fn follow_from_a_random_start(
    pg: &PostgresContainer,
    name: &str,
    seed: u64,
    writer_for: fn(&Db, &str) -> Writer<Postgres>,
) -> Done {
    let mut rng = Rng::new(2_000 + seed);
    let mut db = random_db(pg, name, &mut rng);
    let start_at = rng.below(STEPS);
    let (starting, start) = std::sync::mpsc::channel();
    let started = Arc::new(AtomicBool::new(false));
    let streaming = Arc::clone(&started);
    let mut worker = db.another_connection();
    let mut worker_rng = Rng::new(3_000 + seed);
    let workload = thread::spawn(move || {
        let mut workload = Workload::new(&worker);
        for _ in 0..start_at {
            workload.step(&mut worker_rng, &mut worker);
        }
        starting.send(()).unwrap();
        // On through Straum's start, then as many steps again while it
        // streams.
        while !streaming.load(Ordering::Acquire) {
            workload.step(&mut worker_rng, &mut worker);
        }
        for _ in 0..STEPS / 2 {
            workload.step(&mut worker_rng, &mut worker);
        }
        workload.finish(&mut worker);
        workload.done
    });
    start.recv().unwrap();
    let mut writer = writer_for(&db, SPEC);
    let step = writer.step();
    assert!(
        matches!(step, Ok(Step::Started(_))),
        "seed {seed}: {step:?}"
    );
    started.store(true, Ordering::Release);
    let done = workload.join().unwrap();
    let mut next = FIRST_ID_AFTER_THE_WORKLOAD;
    catch_up(&mut db, &mut writer, &mut rng, &mut next);
    done
}

/// Trip ids from here on are past every id a workload gives.
const FIRST_ID_AFTER_THE_WORKLOAD: u64 = 1 << 40;

/// Each ask of a feed across a random workload on the logical stream.
/// After each step and a trip, the part that `App::ask_since` gives since
/// the last LSN, merged into the rows at that LSN, is the answer of
/// `App::ask`. The asks read trips by the hour, trips by the day and the
/// borough of a zone, logins by the day, and trips by the hour to an open
/// end.
#[test]
fn parts_merged_into_the_last_answer_follow_a_random_workload() {
    let pg = plain(image(&tag()).with_cmd(&[
        "-c",
        "wal_level=logical",
        "-c",
        "max_prepared_transactions=8",
    ]));
    let every_row = Window {
        start: Start::FromFirst(0),
        count: usize::MAX,
    };
    let mut parts = 0;
    for seed in seeds() {
        let mut rng = Rng::new(4_000 + seed);
        let mut db = random_db(&pg, &format!("parts{seed}"), &mut rng);
        let mut writer = db.writer(SPEC);
        started(&mut writer);
        let app = writer.app().clone();
        let asks = part_asks();
        let mut held = Vec::new();
        for ask in &asks {
            held.push(app.ask(ask).unwrap());
        }
        let mut workload = Workload::new(&db);
        let mut next = FIRST_ID_AFTER_THE_WORKLOAD;
        for step in 0..STEPS / 2 {
            workload.step(&mut rng, &mut db);
            next += 1;
            let written = db.run_committed(&rng.trip(next));
            apply_through(
                &mut writer,
                written,
                &Wait::new(&format!("{written} applied")),
            );
            for (ask, held) in asks.iter().zip(&mut held) {
                match app.ask_since(ask, every_row, held.applied).unwrap() {
                    Since::Same(applied) => held.applied = applied,
                    Since::Part { part, spans } => {
                        held.answer = merged(&held.answer, &part.answer, &spans);
                        held.applied = part.applied;
                        parts += 1;
                    }
                    Since::Whole(whole) => *held = whole,
                }
                let now = app.ask(ask).unwrap().answer;
                assert_eq!(held.answer, now, "seed {seed}, step {step}, {ask:?}");
            }
        }
        // A prepared transaction would hold up the slot of the next seed.
        workload.finish(&mut db);
    }
    assert!(parts > 1_000, "{parts} parts");
}

/// The asks of [`parts_merged_into_the_last_answer_follow_a_random_workload`].
fn part_asks() -> Vec<Ask> {
    let by_hour = ask(
        "trips",
        &["trips", "fare", "riders", "fare_median"],
        &["bucket", "kind"],
    );
    let mut by_day = ask("trips", &["trips", "tips"], &["borough"]);
    by_day.keys.insert(
        0,
        AskKey::WiderBucket {
            name: by_hour.keys[0].name().clone(),
            width: Width { seconds: 86_400 },
        },
    );
    let logins = ask("logins", &["logins"], &["bucket", "zone_id"]);
    let open = Ask {
        to: None,
        ..by_hour.clone()
    };
    vec![by_hour, by_day, logins, open]
}

/// The rows of `then` outside `spans` and the rows of `part`, sorted by
/// row key, as a client merges a part into the rows that it has.
fn merged(then: &Answer, part: &Answer, spans: &[Range<i64>]) -> Answer {
    let time = then.columns.iter().position(|column| column.is_time);
    let mut rows = part.rows.clone();
    for row in &then.rows {
        let Datum::Int(seconds) = row.keys[time.unwrap()] else {
            panic!("a time key is a bucket start");
        };
        if !spans.iter().any(|span| span.contains(&seconds)) {
            rows.push(row.clone());
        }
    }
    rows.sort_by(|left, right| left.keys.cmp(&right.keys));
    Answer {
        columns: part.columns.clone(),
        rows,
    }
}

/// The seeds the random workloads run: `STRAUM_TEST_SEEDS` of them (a
/// few by default) from `STRAUM_TEST_SEED_FROM` (0), so CI can try new
/// ones each run and a failure names the seed that replays it.
fn seeds() -> std::ops::Range<u64> {
    let from = env_number("STRAUM_TEST_SEED_FROM", 0);
    from..from + env_number("STRAUM_TEST_SEEDS", 6)
}

/// The number the environment variable `name` holds, or `default`.
fn env_number(name: &str, default: u64) -> u64 {
    let Ok(text) = std::env::var(name) else {
        return default;
    };
    text.parse().unwrap_or(default)
}

/// Steps of each random workload.
const STEPS: u64 = 400;

/// A schema for a random workload: a zone per session, rows before the
/// start, and `tip` dropped and added again with a default, so older rows
/// lack a column the spec reads.
fn random_db(pg: &PostgresContainer, name: &str, rng: &mut Rng) -> Db {
    let mut db = Db::new(pg, name, TABLES);
    db.run("CREATE TABLE $S.other (id int, note text)");
    db.run(&format!(
        "INSERT INTO $S.zones SELECT i, 'z' || i, i FROM generate_series(1, {SESSIONS}) AS i"
    ));
    for id in 0..60 {
        db.run(&rng.trip(id));
    }
    db.run("ALTER TABLE $S.trips DROP COLUMN tip, ADD tip int DEFAULT 7");
    db
}

/// Sessions of [`Workload`]; each changes only its own rows, so one thread
/// drives them all without waiting on a lock.
const SESSIONS: u64 = 4;

/// Several sessions in one thread. Session `s` owns the trips whose id is
/// `s` modulo [`SESSIONS`] and zone `s + 1`.
struct Workload {
    sessions: Vec<Session>,
    next_id: u64,
    added: Vec<String>,
    columns: u64,
    gids: u64,
    done: Done,
}

/// How often each kind of step ran. One seed can miss a kind by chance,
/// so a test checks the sum over all its seeds.
#[derive(Debug, Default, Clone, Copy)]
struct Done {
    insert: u32,
    update: u32,
    key_change: u32,
    delete: u32,
    savepoint: u32,
    commit: u32,
    abort: u32,
    prepare: u32,
    ddl: u32,
    checkpoint: u32,
    vacuum: u32,
}

impl Done {
    /// Adds the steps of `other`.
    fn add(&mut self, other: Done) {
        self.insert += other.insert;
        self.update += other.update;
        self.key_change += other.key_change;
        self.delete += other.delete;
        self.savepoint += other.savepoint;
        self.commit += other.commit;
        self.abort += other.abort;
        self.prepare += other.prepare;
        self.ddl += other.ddl;
        self.checkpoint += other.checkpoint;
        self.vacuum += other.vacuum;
    }

    /// Whether every kind of step ran at least once.
    fn all_ran(&self) -> bool {
        let counts = [
            self.insert,
            self.update,
            self.key_change,
            self.delete,
            self.savepoint,
            self.commit,
            self.abort,
            self.prepare,
            self.ddl,
            self.checkpoint,
            self.vacuum,
        ];
        for count in counts {
            if count == 0 {
                return false;
            }
        }
        true
    }
}

/// One session of a workload: its connection, whether a transaction is
/// open, how deep its savepoints go.
struct Session {
    db: Db,
    open: bool,
    savepoints: u32,
    /// A prepared transaction of this session, holding its rows.
    prepared: Option<String>,
}

impl Workload {
    /// A workload of [`SESSIONS`] sessions over `db`'s schema.
    fn new(db: &Db) -> Workload {
        let mut sessions = Vec::new();
        for _ in 0..SESSIONS {
            sessions.push(Session {
                db: db.another_connection(),
                open: false,
                savepoints: 0,
                prepared: None,
            });
        }
        Workload {
            sessions,
            next_id: 1_000,
            added: Vec::new(),
            columns: 0,
            gids: 0,
            done: Done::default(),
        }
    }

    /// A new trip id that `session` owns.
    fn id(&mut self, session: u64) -> u64 {
        self.next_id += 1;
        self.next_id * SESSIONS + session
    }

    /// One random step of one session, or one between transactions.
    fn step(&mut self, rng: &mut Rng, db: &mut Db) {
        if rng.chance(6) {
            return self.between(rng, db);
        }
        let session = rng.below(SESSIONS);
        let index = usize::try_from(session).unwrap();
        if let Some(gid) = self.sessions[index].prepared.take() {
            let end = if rng.chance(70) { "COMMIT" } else { "ROLLBACK" };
            db.run(&format!("{end} PREPARED '{gid}'"));
            return;
        }
        // Picks which of the session's rows a statement changes.
        let residue = rng.below(7);
        let statement = match rng.below(12) {
            0..=2 => {
                self.done.insert += 1;
                let mut inserts = String::new();
                for _ in 0..=rng.below(4) {
                    let id = self.id(session);
                    inserts.push_str(&rng.trip(id));
                }
                inserts
            }
            3 | 4 => {
                self.done.update += 1;
                random_update(rng, session, residue)
            }
            5 => {
                self.done.key_change += 1;
                format!(
                    "UPDATE $S.trips SET id = id + {} WHERE id % {SESSIONS} = {session} AND id % 11 = {residue};",
                    SESSIONS * 1_000_000
                )
            }
            6 => {
                self.done.delete += 1;
                format!(
                    "DELETE FROM $S.trips WHERE id % {SESSIONS} = {session} AND id % 13 = {residue};"
                )
            }
            7 => {
                let id = self.id(session);
                format!(
                    "INSERT INTO $S.logins VALUES ({id}, now(), {}); INSERT INTO $S.other VALUES ({id}, 'x');",
                    session + 1
                )
            }
            _ => return self.transaction(rng, db, index),
        };
        let session = &mut self.sessions[index];
        if !session.open && rng.chance(50) {
            session.db.run("BEGIN");
            session.open = true;
        }
        session.db.run(&statement);
    }

    /// Savepoints and ends of a session's transaction.
    fn transaction(&mut self, rng: &mut Rng, db: &mut Db, index: usize) {
        let session = &mut self.sessions[index];
        if !session.open {
            session.db.run("BEGIN");
            session.open = true;
            return;
        }
        let sql = match rng.below(10) {
            0 | 1 => {
                self.done.savepoint += 1;
                session.savepoints += 1;
                format!("SAVEPOINT p{}", session.savepoints)
            }
            2 if session.savepoints > 0 => {
                self.done.savepoint += 1;
                // The savepoint stays, its changes gone.
                format!("ROLLBACK TO p{}", session.savepoints)
            }
            3 if session.savepoints > 0 => {
                self.done.savepoint += 1;
                let sql = format!("RELEASE p{}", session.savepoints);
                session.savepoints -= 1;
                sql
            }
            4 => {
                self.done.abort += 1;
                session.open = false;
                session.savepoints = 0;
                "ROLLBACK".to_owned()
            }
            5 => {
                self.done.prepare += 1;
                self.gids += 1;
                let gid = format!("{}_{}", db.name, self.gids);
                session.open = false;
                session.savepoints = 0;
                session.prepared = Some(gid.clone());
                format!("PREPARE TRANSACTION '{gid}'")
            }
            _ => {
                self.done.commit += 1;
                session.open = false;
                session.savepoints = 0;
                "COMMIT".to_owned()
            }
        };
        session.db.run(&sql);
    }

    /// What runs between transactions: DDL, once every session's
    /// transaction ends, `VACUUM` and checkpoints.
    fn between(&mut self, rng: &mut Rng, db: &mut Db) {
        match rng.below(3) {
            0 => {
                self.done.ddl += 1;
                self.finish(db);
                if self.added.len() < 3 && (self.added.is_empty() || rng.chance(60)) {
                    self.columns += 1;
                    let column = format!("added{}", self.columns);
                    let default = if rng.chance(50) { " DEFAULT 'd'" } else { "" };
                    db.run(&format!("ALTER TABLE $S.trips ADD {column} text{default}"));
                    self.added.push(column);
                } else {
                    let at = rng.index(self.added.len());
                    let column = self.added.remove(at);
                    db.run(&format!("ALTER TABLE $S.trips DROP COLUMN {column}"));
                }
            }
            1 => {
                self.done.checkpoint += 1;
                db.run("CHECKPOINT");
            }
            _ => {
                self.done.vacuum += 1;
                db.run("VACUUM $S.trips");
            }
        }
    }

    /// Ends every transaction, committing.
    fn finish(&mut self, db: &mut Db) {
        for session in &mut self.sessions {
            if session.open {
                session.db.run("COMMIT");
                session.open = false;
                session.savepoints = 0;
            }
            if let Some(gid) = session.prepared.take() {
                db.run(&format!("COMMIT PREPARED '{gid}'"));
            }
        }
    }
}

/// An update to the rows of `session` that `residue` picks, or to its
/// zone.
fn random_update(rng: &mut Rng, session: u64, residue: u64) -> String {
    match rng.below(4) {
        0 => format!(
            "UPDATE $S.trips SET fare = fare + 1 WHERE id % {SESSIONS} = {session} AND id % 7 = {residue};"
        ),
        1 => format!(
            "UPDATE $S.trips SET tip = coalesce(tip, 0) + 1, kind = left(coalesce(kind, '') || 'x', 30) WHERE id % {SESSIONS} = {session} AND id % 5 = {};",
            residue % 5
        ),
        2 => format!(
            "UPDATE $S.trips SET rider = NULL, zone_id = {} WHERE id % {SESSIONS} = {session} AND id % 9 = {residue};",
            session + 1
        ),
        _ => format!(
            "UPDATE $S.zones SET toll = toll + 0.5, borough = borough || '.' WHERE id = {};",
            session + 1
        ),
    }
}
