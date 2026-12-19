//! A restart with `--save-dir` resumes from the save file (ADR-0027):
//! the first run saves, the second resumes and answers as PostgreSQL
//! does, and once the server removed the WAL from the saved redo point,
//! the next start loads in full and deletes the file. A clean stop saves
//! once more, and a kill does not.

use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use super::compose::{Service, Stack};
use super::{
    PostgresContainer, Running, SPEC, Scratch, TABLES, Until, output, postgres, run, set_up_reload,
    straum, tag,
};

/// PostgreSQL with `wal_level = replica`, which the physical stream reads.
/// `wal_keep_size` is 0, so a checkpoint removes the WAL before its redo
/// point.
fn physical_postgres() -> PostgresContainer {
    let service = Service::new(&tag())
        .with_password("postgres")
        .with_cmd(&["-c", "wal_level=replica"]);
    PostgresContainer {
        container: Stack::start(&service),
    }
}

/// Runs each statement of `straum plan --wal physical` as a superuser.
fn set_up_physical(pg: &PostgresContainer, spec: &str) {
    let mut plan = straum(&["plan", "--wal", "physical", spec]);
    plan.env("STRAUM_DSN", pg.dsn("straum"));
    let (code, plan, stderr) = output(&mut plan);
    assert_eq!(code, Some(0), "{stderr}");
    for statement in super::as_superuser(&plan) {
        pg.psql(statement);
    }
}

/// Inserts trip `id`.
fn trip(pg: &PostgresContainer, id: u32) {
    pg.psql(&format!(
        "INSERT INTO shop.trips VALUES ({id}, '2024-01-02 00:10Z', 'cab', 2, {id}.25)"
    ));
}

/// Writes trips from `next` on, each after a checkpoint and a log of the
/// running transactions, until Straum logs one more save than `saves`.
/// A save needs a checkpoint redo point that the stream knows.
fn until_saved(pg: &PostgresContainer, straum: &Running, next: &mut u32) {
    let saves = straum.log().matches("straum: saved the store at ").count();
    let start = Instant::now();
    while straum.log().matches("straum: saved the store at ").count() == saves {
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "no save; Straum's log:\n{}",
            straum.log()
        );
        pg.psql("CHECKPOINT");
        pg.psql("SELECT pg_log_standby_snapshot()");
        trip(pg, *next);
        *next += 1;
        thread::sleep(Duration::from_millis(300));
    }
}

/// Writes trips and checkpoints until the server removed the WAL of
/// each save so far: each checkpoint removes the WAL before its redo
/// point.
fn remove_wal(pg: &PostgresContainer, next: &mut u32) {
    for _ in 0..2 {
        for _ in 0..3 {
            trip(pg, *next);
            *next += 1;
            pg.psql("SELECT pg_switch_wal()");
        }
        pg.psql("CHECKPOINT");
    }
}

/// An LSN written as in `0/16B3740`.
fn lsn(text: &str) -> u64 {
    let (high, low) = text.split_once('/').unwrap();
    (u64::from_str_radix(high, 16).unwrap() << 32) | u64::from_str_radix(low, 16).unwrap()
}

/// The LSN after `marker` in the log.
fn logged_lsn(log: &str, marker: &str) -> u64 {
    let (_, after) = log.split_once(marker).unwrap_or_else(|| panic!("{log}"));
    lsn(after.split([' ', ';', '\n']).next().unwrap())
}

/// With saves only each hour, a SIGTERM saves the store with the last
/// write, and the restart resumes from that save. A SIGKILL saves
/// nothing, so the start after it loads in full.
#[test]
fn a_clean_stop_saves_and_a_kill_does_not() {
    let pg = physical_postgres();
    let scratch = Scratch::new();
    let spec = scratch.file("spec.sql", SPEC);
    pg.psql(TABLES);
    set_up_physical(&pg, &spec);
    let directory = scratch.path.join("save");
    let saved = directory.join("straum.save");
    let directory = directory.to_str().unwrap();
    let dsn = pg.dsn("straum");
    let args = [
        "run",
        &spec,
        "--save-dir",
        directory,
        "--wal",
        "physical",
        "--listen",
        "127.0.0.1:0",
        "--save-every",
        "3600",
    ];

    for (signal, next) in [("-KILL", 100), ("-TERM", 200)] {
        let mut straum = run(&args, &dsn);
        straum.wait_for_rows(&pg, "the full load");
        // The first start has no file, and the kill left none.
        let log = straum.log();
        assert!(
            log.contains("straum: loads each table in full: no save file reads whole"),
            "{log}"
        );
        // A redo point that the stream knows, then the last write.
        pg.psql("CHECKPOINT");
        pg.psql("SELECT pg_log_standby_snapshot()");
        let before = lsn(&pg.psql("SELECT pg_current_wal_lsn()"));
        trip(&pg, next);
        straum.wait_for_rows(&pg, "the last write");
        let (code, log) = straum.stop(signal);
        if signal == "-KILL" {
            assert!(!log.contains("straum: saved the store at "), "{log}");
            assert!(!exists(&saved), "{log}");
            continue;
        }
        assert_eq!(code, Some(0), "{log}");
        let saved_at = logged_lsn(&log, "straum: saved the store at ");
        assert!(
            saved_at > before,
            "the save is before the last write:\n{log}"
        );
        assert!(exists(&saved), "{log}");

        let mut again = run(&args, &dsn);
        again.wait_for_rows(&pg, "the resume");
        let log = again.log();
        let resumed_at = logged_lsn(&log, "straum: resumes from the save file at ");
        assert_eq!(resumed_at, saved_at, "{log}");
        assert!(!log.contains("loaded every table"), "{log}");
    }
}

fn exists(path: &Path) -> bool {
    path.try_exists().unwrap()
}

#[test]
fn a_restart_resumes_from_the_save_file_until_the_wal_is_gone() {
    let pg = physical_postgres();
    let scratch = Scratch::new();
    let spec = scratch.file("spec.sql", SPEC);
    pg.psql(TABLES);
    set_up_physical(&pg, &spec);
    let directory = scratch.path.join("save");
    let saved = directory.join("straum.save");
    let directory = directory.to_str().unwrap();
    let dsn = pg.dsn("straum");
    let run_line = "--wal physical --listen 127.0.0.1:0 --save-every";
    let args = |every| {
        let mut line = vec!["run", spec.as_str(), "--save-dir", directory];
        line.extend(run_line.split(' '));
        line.push(every);
        line
    };
    let mut next = 100;

    let mut first = run(&args("1"), &dsn);
    first.wait_for_rows(&pg, "the first load");
    assert!(
        first
            .log()
            .contains("straum: loads each table in full: no save file reads whole")
    );
    until_saved(&pg, &first, &mut next);
    let (code, _) = first.stop("-TERM");
    assert_eq!(code, Some(0));
    assert!(exists(&saved));
    for _ in 0..3 {
        trip(&pg, next);
        next += 1;
    }
    pg.psql("DELETE FROM shop.trips WHERE id = 1");
    pg.psql("UPDATE shop.zones SET borough = 'Brooklyn' WHERE id = 2");

    let mut second = run(&args("1"), &dsn);
    second.wait_for("the resume", &Until::Ready);
    second.wait_for_rows(&pg, "the resume");
    let log = second.log();
    assert!(
        log.contains("straum: resumes from the save file at "),
        "{log}"
    );
    assert!(
        log.contains("straum: resumed from the save file; streaming from "),
        "{log}"
    );
    assert!(!log.contains("loaded every table"), "{log}");
    until_saved(&pg, &second, &mut next);
    second.wait_for_rows(&pg, "the commits after the resume");
    let (code, _) = second.stop("-TERM");
    assert_eq!(code, Some(0));

    remove_wal(&pg, &mut next);
    let mut third = run(&args("3600"), &dsn);
    third.wait_for_rows(&pg, "the full load");
    let log = third.log();
    let removed = "straum: loads each table in full: the server no longer holds the WAL \
                   from the saved redo point";
    assert!(log.contains(removed), "{log}");
    assert!(
        log.contains("straum: loaded every table; streaming from "),
        "{log}"
    );
    assert!(!exists(&saved), "{log}");
}

/// The marker of a save in the log.
const SAVED: &str = "straum: saved the store at ";

/// Waits until Straum logs `text` at least `count` times.
fn until_logged(straum: &Running, text: &str, count: usize) {
    let start = Instant::now();
    while straum.log().matches(text).count() < count {
        let log = straum.log();
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "no {text}:\n{log}"
        );
        thread::sleep(Duration::from_millis(100));
    }
}

/// Waits until Straum logs at least `saves` saves.
fn until_saves(straum: &Running, saves: usize) {
    until_logged(straum, SAVED, saves);
}

/// The line of a run over `spec` that reloads each `every` seconds
/// and saves to `directory`.
fn reload_args<'a>(spec: &'a str, directory: &'a str, every: &'a str) -> Vec<&'a str> {
    let mut args = vec!["run", spec, "--save-dir", directory];
    args.extend("--max-lag 60 --listen 127.0.0.1:0 --reload-every".split(' '));
    args.push(every);
    args
}

/// A reload with a save directory saves after each swap. After a kill,
/// the restart serves the save: ready before any round, with the same
/// answer, and a change in PostgreSQL shows after the next round. A
/// start after more than the interval loads in full and says why.
#[test]
fn a_reload_restart_serves_the_save_until_it_is_too_old() {
    let pg = postgres();
    pg.psql(TABLES);
    let scratch = Scratch::new();
    let spec = scratch.file("spec.sql", SPEC);
    set_up_reload(&pg, &spec);
    let directory = scratch.path.join("save");
    let directory = directory.to_str().unwrap();
    let dsn = pg.dsn("straum");
    // Long, so that the second start comes well inside the interval.
    let every = "30";

    let mut first = run(&reload_args(&spec, directory, every), &dsn);
    first.wait_for_rows(&pg, "the first load");
    until_saves(&first, 1);
    let (_, log) = first.stop("-KILL");
    assert!(
        log.contains("loads each table in full: no save file reads whole"),
        "{log}"
    );

    let mut second = run(&reload_args(&spec, directory, every), &dsn);
    second.wait_for("the serve", &Until::Ready);
    until_logged(&second, "straum: served the save file; serving ", 1);
    let log = second.log();
    assert!(!log.contains("loaded every table"), "{log}");
    second.wait_for_rows(&pg, "the served store");
    trip(&pg, 100);
    second.wait_for_rows(&pg, "the next round");
    until_logged(&second, "loaded every table", 1);
    // The save of the serve, then the save of the round.
    until_saves(&second, 2);
    let (_, log) = second.stop("-KILL");

    // The save is now older than an interval of 1 s.
    thread::sleep(Duration::from_secs(2));
    let mut third = run(&reload_args(&spec, directory, "1"), &dsn);
    third.wait_for_rows(&pg, "the full load");
    let old = "loads each table in full: the saved snapshot is as old as the reload \
               interval or older";
    assert!(third.log().contains(old), "{}\n{log}", third.log());
}

/// The role `straum` as one line: superuser, replication, BYPASSRLS,
/// member of `pg_monitor`, CREATE on the schema, then each table grant.
const ROLE_SHAPE: &str = "
SELECT rolsuper, rolreplication, rolbypassrls, pg_has_role(oid, 'pg_monitor', 'MEMBER'),
       has_schema_privilege(oid, 'shop', 'CREATE'),
       (SELECT string_agg(table_schema || '.' || table_name || ' ' || privilege_type, ','
                          ORDER BY table_name, privilege_type)
          FROM information_schema.role_table_grants WHERE grantee = 'straum')
  FROM pg_roles WHERE rolname = 'straum'
";

/// The first major where logical decoding runs at `wal_level = replica`.
const LOGICAL_AT_REPLICA: u32 = 19;

/// The problems `straum check --wal logical` names for a reload setup at
/// `wal_level = replica`: no publication, and before 19 the level.
fn logical_problems() -> Vec<&'static str> {
    let mut problems = vec!["publication straum does not exist"];
    let digits: String = tag().chars().take_while(char::is_ascii_digit).collect();
    if digits.parse::<u32>().unwrap() < LOGICAL_AT_REPLICA {
        problems.push("wal_level is replica; Straum needs logical, which takes a restart");
    }
    problems
}

/// The shape of a managed server: PostgreSQL at `wal_level = replica`
/// and a role with only USAGE and SELECT, no superuser, no replication
/// and no monitor role. A reload passes the check, loads, serves and
/// saves, and a restart serves the save. The logical stream refuses it.
#[test]
fn a_reload_needs_only_select_at_wal_level_replica() {
    let pg = physical_postgres();
    assert_eq!(pg.psql("SHOW wal_level"), "replica");
    pg.psql(TABLES);
    let scratch = Scratch::new();
    let spec = scratch.file("spec.sql", SPEC);
    set_up_reload(&pg, &spec);
    let shape = "f|f|f|f|f|shop.trips SELECT,shop.zones SELECT";
    assert_eq!(pg.psql(ROLE_SHAPE), shape);
    let dsn = pg.dsn("straum");

    let mut check = straum(&["check", &spec, "--reload-every", "60"]);
    let passed = format!("{spec}: the setup check found no problem\n");
    let reply = output(check.env("STRAUM_DSN", &dsn));
    assert_eq!(reply, (Some(0), passed, String::new()));
    let mut logical = straum(&["check", &spec, "--wal", "logical"]);
    let (code, stdout, stderr) = output(logical.env("STRAUM_DSN", &dsn));
    assert_eq!((code, stdout.as_str()), (Some(1), ""), "{stderr}");
    for problem in logical_problems() {
        assert!(stderr.contains(problem), "{problem}: {stderr}");
    }

    let directory = scratch.path.join("save");
    let directory = directory.to_str().unwrap();
    let mut first = run(&reload_args(&spec, directory, "30"), &dsn);
    first.wait_for_rows(&pg, "the load");
    until_saves(&first, 1);
    until_logged(&first, "straum: loaded every table; serving ", 1);
    first.stop("-KILL");
    let mut second = run(&reload_args(&spec, directory, "30"), &dsn);
    until_logged(&second, "straum: served the save file; serving ", 1);
    second.wait_for_rows(&pg, "the served store");
    assert!(
        !second.log().contains("loaded every table"),
        "{}",
        second.log()
    );
}
