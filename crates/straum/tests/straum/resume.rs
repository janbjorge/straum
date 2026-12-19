//! A reload with `--save-dir` saves after each swap, and a restart
//! serves a young save (ADR-0027). A start after a save as old as the
//! interval, or older, loads in full.

use std::thread;
use std::time::{Duration, Instant};

use super::compose::{Service, Stack};
use super::{
    PostgresContainer, Running, SPEC, Scratch, TABLES, Until, output, postgres, run, set_up_reload,
    straum, tag,
};

/// PostgreSQL with `wal_level = replica`. Below 19, logical decoding
/// does not run at this level.
fn replica_postgres() -> PostgresContainer {
    let service = Service::new(&tag())
        .with_password("postgres")
        .with_cmd(&["-c", "wal_level=replica"]);
    PostgresContainer {
        container: Stack::start(&service),
    }
}

/// Inserts trip `id`.
fn trip(pg: &PostgresContainer, id: u32) {
    pg.psql(&format!(
        "INSERT INTO shop.trips VALUES ({id}, '2024-01-02 00:10Z', 'cab', 2, {id}.25)"
    ));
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

/// The problems that `straum check` names without `--reload-every` for
/// a reload setup at `wal_level = replica`: no publication, and before
/// 19 the level.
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
    let pg = replica_postgres();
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
    let mut logical = straum(&["check", &spec]);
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
