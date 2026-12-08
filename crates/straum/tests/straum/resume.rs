//! A restart with `--save-dir` resumes from the save file (ADR-0027):
//! the first run saves, the second resumes and answers as PostgreSQL
//! does, and once the server removed the WAL from the saved redo point,
//! the next start loads in full and deletes the file. A clean stop saves
//! once more, and a kill does not.

use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use super::compose::{Service, Stack};
use super::{PostgresContainer, Running, SPEC, Scratch, TABLES, Until, output, run, straum, tag};

/// PostgreSQL with `wal_level = replica`, which the physical stream reads.
/// `wal_keep_size` is 0, so a checkpoint removes the WAL before its redo
/// point.
fn physical_postgres() -> PostgresContainer {
    let service = Service::new(&tag())
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "scram-sha-256")
        .with_cmd(&["-c", "wal_level=replica"]);
    PostgresContainer {
        container: Stack::start(&service),
    }
}

/// Runs each statement of `straum plan --wal physical`.
fn set_up_physical(pg: &PostgresContainer, spec: &str) {
    let mut plan = straum(&["plan", "--wal", "physical", spec]);
    plan.env("STRAUM_DSN", pg.dsn("straum"));
    let (code, plan, stderr) = output(&mut plan);
    assert_eq!(code, Some(0), "{stderr}");
    for statement in plan.lines() {
        if !statement.starts_with("--") && !statement.is_empty() {
            pg.psql(statement);
        }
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
