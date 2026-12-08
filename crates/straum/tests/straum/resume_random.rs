//! A randomized restart test of the resume (ADR-0027). PostgreSQL stays
//! the source of truth: after each start, each answer of the restarted
//! Straum must equal the answer of a fresh Straum that loads in full, and
//! the answer of the view body in PostgreSQL. Each seed runs random
//! inserts, updates and deletes on a fact and a dim, transactions held
//! open across saves and stops, checkpoints, short save intervals, and
//! stops with SIGTERM and SIGKILL. A second test changes the server
//! between runs, and each change must give a full load with its reason.
//!
//! A failure prints its seed. `STRAUM_TEST_SEED_FROM=N STRAUM_TEST_SEEDS=1`
//! runs that seed again, and `STRAUM_TEST_SEEDS=20` runs more seeds.

use std::fmt::Write as _;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::process::{Child, ChildStdin, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use super::compose::{Service, Stack};
use super::{ASK, PostgresContainer, Running, STATUS_CODE, Scratch, output, run, straum, tag};

/// The trips view of the other tests, and a view of the same fact by day
/// and zone, whose min and max a delete can change.
const SPEC: &str = "
CREATE VIEW trips AS
SELECT buckets(t.at, '1 hour') AS bucket,
       t.kind AS kind,
       t.zone_id AS zone_id,
       zone.borough AS borough,
       count(*) AS trips,
       sum(t.fare) AS fare
FROM shop.trips AS t
LEFT OUTER JOIN shop.zones AS zone ON zone.id = t.zone_id
GROUP BY 1, 2, 3, 4;

CREATE VIEW fares AS
SELECT buckets(t.at, '1 day') AS bucket,
       t.zone_id AS zone_id,
       count(*) AS trips,
       min(t.fare) AS low,
       max(t.fare) AS high,
       count(DISTINCT t.kind) AS kinds
FROM shop.trips AS t
GROUP BY 1, 2;
";

const TABLES: &str = "
CREATE SCHEMA shop;
CREATE TABLE shop.zones (id int PRIMARY KEY, borough text);
CREATE TABLE shop.trips (
    id bigint PRIMARY KEY,
    at timestamptz NOT NULL,
    kind text,
    zone_id int,
    fare numeric(8, 2)
);
INSERT INTO shop.zones VALUES (1, 'Bronx'), (2, 'Queens'), (3, NULL);
INSERT INTO shop.trips
SELECT i, '2024-01-01'::timestamptz + i * interval '37 minutes',
       (ARRAY['cab', 'van', NULL])[i % 3 + 1], nullif(i % 5, 4), i * 1.25
FROM generate_series(1, 80) AS i;
";

/// The superuser in the container.
const SUPERUSER: &str = "postgres://postgres:postgres@127.0.0.1/postgres";

/// The asks that each check sends, each with the view body in
/// PostgreSQL that gives the same rows in Straum's order.
const FARES: &str = concat!(
    r#"{"query": "SELECT zone_id, trips, low, high, kinds FROM fares "#,
    r#"WHERE bucket >= $1 AND bucket < $2 GROUP BY zone_id", "#,
    r#""parameters": [0, "2100-01-01T00:00:00Z"]}"#
);
const FARES_EXPECTED: &str = "
SELECT coalesce(string_agg(row, ',' ORDER BY zone_id NULLS FIRST), '')
  FROM (SELECT zone_id,
               json_build_object('zone_id', zone_id, 'trips', count(*),
                                 'low', min(fare), 'high', max(fare),
                                 'kinds', count(DISTINCT kind))::text AS row
          FROM shop.trips GROUP BY 1) v
";
const HOURS: &str = concat!(
    r#"{"query": "SELECT bucket, kind, zone_id, borough, trips, fare FROM trips "#,
    r#"WHERE bucket >= $1 AND bucket < $2 GROUP BY bucket, kind, zone_id, borough", "#,
    r#""parameters": [0, "2100-01-01T00:00:00Z"]}"#
);
const HOURS_EXPECTED: &str = r#"
SELECT coalesce(string_agg(row, ',' ORDER BY bucket, kind COLLATE "C" NULLS FIRST,
                                             zone_id NULLS FIRST,
                                             borough COLLATE "C" NULLS FIRST), '')
  FROM (SELECT date_trunc('hour', t.at) AS bucket, kind, zone_id, borough,
               json_build_object(
                   'bucket', to_char(date_trunc('hour', t.at) AT TIME ZONE 'UTC',
                                     'YYYY-MM-DD"T"HH24:MI:SS"Z"'),
                   'kind', kind, 'zone_id', zone_id, 'borough', borough,
                   'trips', count(*), 'fare', sum(fare))::text AS row
          FROM shop.trips t
          LEFT JOIN shop.zones zone ON zone.id = t.zone_id
         GROUP BY 1, 2, 3, 4) v
"#;
const TRIPS_EXPECTED: &str = r#"
SELECT coalesce(string_agg(row, ',' ORDER BY kind COLLATE "C" NULLS FIRST,
                                             borough COLLATE "C" NULLS FIRST), '')
  FROM (SELECT kind, borough,
               json_build_object('kind', kind, 'borough', borough,
                                 'trips', count(*), 'fare', sum(fare))::text AS row
          FROM shop.trips t
          LEFT JOIN shop.zones zone ON zone.id = t.zone_id
         GROUP BY 1, 2) v
"#;
const ASKS: [(&str, &str); 3] = [
    (ASK, TRIPS_EXPECTED),
    (FARES, FARES_EXPECTED),
    (HOURS, HOURS_EXPECTED),
];

/// The log line of a save.
const SAVED: &str = "straum: saved the store at ";
const RESUMES: &str = "straum: resumes from the save file at ";
const RESUMED: &str = "straum: resumed from the save file; streaming from ";
const LOADS: &str = "straum: loads each table in full: ";
const NO_FILE: &str = "no save file reads whole";
const SCHEMA: &str = "a spec table, column or type is not as saved";
const REMOVED: &str = "the server no longer holds the WAL from the saved redo point";

/// Trips with an id below this are the random workload's; the held
/// transaction writes only ids at or above it, so neither waits for a
/// lock that the other holds.
const HELD_IDS: u64 = 10_000;

/// splitmix64, as in the other random tests.
struct Rng(u64);

impl Rng {
    fn below(&mut self, bound: u64) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut bits = self.0;
        bits = (bits ^ (bits >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        bits = (bits ^ (bits >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        (bits ^ (bits >> 31)) % bound
    }

    /// True one time in `n`.
    fn one_in(&mut self, n: u64) -> bool {
        self.below(n) == 0
    }

    fn pick<'a>(&mut self, items: &[&'a str]) -> &'a str {
        items[usize::try_from(self.below(items.len() as u64)).unwrap()]
    }

    fn at(&mut self) -> String {
        let day = 1 + self.below(3);
        let hour = self.below(24);
        let minute = self.below(60);
        format!("'2024-01-0{day} {hour:02}:{minute:02}Z'")
    }

    fn kind(&mut self) -> &'static str {
        self.pick(&["NULL", "'cab'", "'van'", "'bus'"])
    }

    fn zone(&mut self) -> String {
        match self.below(8) {
            0 => "NULL".to_owned(),
            zone => zone.to_string(),
        }
    }

    fn fare(&mut self) -> String {
        if self.one_in(6) {
            return "NULL".to_owned();
        }
        let cents = i64::try_from(self.below(6000)).unwrap() - 500;
        format!("{cents} / 100.0")
    }

    fn borough(&mut self) -> &'static str {
        self.pick(&["NULL", "'Bronx'", "'Queens'", "'Kings'"])
    }

    fn trip(&mut self, id: u64) -> String {
        format!(
            "INSERT INTO shop.trips VALUES ({id}, {}, {}, {}, {}) ON CONFLICT (id) DO NOTHING;",
            self.at(),
            self.kind(),
            self.zone(),
            self.fare()
        )
    }

    /// One statement of the random workload, on ids below `HELD_IDS`.
    fn statement(&mut self) -> String {
        let id = 1 + self.below(120);
        match self.below(10) {
            0 | 1 => self.trip(id),
            2 => format!("DELETE FROM shop.trips WHERE id = {id};"),
            3 => format!(
                "DELETE FROM shop.trips WHERE id % {} = {} AND id < {HELD_IDS};",
                7 + self.below(5),
                self.below(7)
            ),
            4 => format!(
                "UPDATE shop.trips SET kind = {} WHERE id = {id};",
                self.kind()
            ),
            5 => format!(
                "UPDATE shop.trips SET zone_id = {}, at = {} WHERE id = {id};",
                self.zone(),
                self.at()
            ),
            6 => format!(
                "UPDATE shop.trips SET fare = {} WHERE id % {} = {} AND id < {HELD_IDS};",
                self.fare(),
                5 + self.below(5),
                self.below(5)
            ),
            7 => format!(
                "INSERT INTO shop.zones VALUES ({}, {}) \
                 ON CONFLICT (id) DO UPDATE SET borough = EXCLUDED.borough;",
                1 + self.below(7),
                self.borough()
            ),
            8 => format!("DELETE FROM shop.zones WHERE id = {};", 1 + self.below(7)),
            _ => format!(
                "UPDATE shop.zones SET borough = {} WHERE id = {};",
                self.borough(),
                1 + self.below(7)
            ),
        }
    }

    /// Transactions of one to four statements, some rolled back, and at
    /// times a checkpoint or a log of the running transactions.
    fn batch(&mut self) -> String {
        let mut sql = String::new();
        for _ in 0..=self.below(5) {
            sql.push_str("BEGIN;\n");
            for _ in 0..=self.below(3) {
                sql.push_str(&self.statement());
                sql.push('\n');
            }
            sql.push_str(if self.one_in(6) {
                "ROLLBACK;\n"
            } else {
                "COMMIT;\n"
            });
            if self.one_in(4) {
                sql.push_str("CHECKPOINT;\n");
            }
            if self.one_in(3) {
                sql.push_str("SELECT pg_log_standby_snapshot();\n");
            }
        }
        sql
    }
}

/// PostgreSQL with `wal_level = replica`, which the physical stream reads.
/// `wal_keep_size` is 0, so a checkpoint removes the WAL before its redo
/// point once no slot holds it.
fn physical_postgres() -> PostgresContainer {
    let service = Service::new(&tag())
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "scram-sha-256")
        .with_cmd(&["-c", "wal_level=replica"]);
    PostgresContainer {
        container: Stack::start(&service),
    }
}

/// Makes the tables and runs each statement of `straum plan --wal physical`.
fn set_up(pg: &PostgresContainer, spec: &str) {
    pg.psql(TABLES);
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

/// Runs `sql` as a psql script: each statement on its own, so BEGIN and
/// COMMIT in it make the transactions.
fn script(pg: &PostgresContainer, sql: &str) {
    let mut child = pg
        .container
        .exec_command(&["psql", SUPERUSER, "-q", "-v", "ON_ERROR_STOP=1", "-f", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(sql.as_bytes())
        .unwrap();
    let done = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&done.stderr);
    assert!(done.status.success(), "{sql}: {stderr}");
}

/// A psql session that holds a transaction open across saves and stops.
struct Held {
    child: Child,
    stdin: ChildStdin,
    open: bool,
}

const HELD_NAME: &str = "straum-test-held";

impl Held {
    fn new(pg: &PostgresContainer) -> Held {
        let url = format!("{SUPERUSER}?application_name={HELD_NAME}");
        let mut child = pg
            .container
            .exec_command(&["psql", &url, "-q", "-v", "ON_ERROR_STOP=1"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let held = Held {
            child,
            stdin,
            open: false,
        };
        Held::wait_for(pg, "idle");
        held
    }

    /// Opens a transaction that writes trips at and above `HELD_IDS`,
    /// and waits until the writes are done.
    fn open(&mut self, pg: &PostgresContainer, rng: &mut Rng, next: &mut u64) {
        let mut sql = String::from("BEGIN;\n");
        for _ in 0..=rng.below(2) {
            sql.push_str(&rng.trip(*next));
            sql.push('\n');
            *next += 1;
        }
        let old = HELD_IDS + rng.below(*next - HELD_IDS);
        writeln!(
            sql,
            "UPDATE shop.trips SET kind = {}, fare = {} WHERE id = {old};",
            rng.kind(),
            rng.fare()
        )
        .unwrap();
        let old = HELD_IDS + rng.below(*next - HELD_IDS);
        writeln!(sql, "DELETE FROM shop.trips WHERE id = {old};").unwrap();
        self.send(&sql);
        Held::wait_for(pg, "idle in transaction");
        self.open = true;
    }

    /// Commits or rolls back the open transaction, and waits for it.
    fn close(&mut self, pg: &PostgresContainer, commit: bool) {
        self.send(if commit { "COMMIT;\n" } else { "ROLLBACK;\n" });
        Held::wait_for(pg, "idle");
        self.open = false;
    }

    fn send(&mut self, sql: &str) {
        self.stdin.write_all(sql.as_bytes()).unwrap();
        self.stdin.flush().unwrap();
    }

    fn wait_for(pg: &PostgresContainer, state: &str) {
        let query =
            format!("SELECT state FROM pg_stat_activity WHERE application_name = '{HELD_NAME}'");
        let start = Instant::now();
        while pg.psql(&query) != state {
            assert!(
                start.elapsed() < Duration::from_secs(30),
                "the held session is not {state}"
            );
            thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        self.child.kill().ok();
        self.child.wait().ok();
    }
}

/// A `pg_lsn` such as `0/17BE3F8` as a number.
fn lsn(text: &str) -> u64 {
    let (high, low) = text.split_once('/').unwrap();
    (u64::from_str_radix(high, 16).unwrap() << 32) | u64::from_str_radix(low, 16).unwrap()
}

/// `caught_up` from `GET /status` in JSON, or `None` while it is null.
fn caught_up(straum: &Running) -> Option<u64> {
    let mut stream = TcpStream::connect(straum.address).unwrap();
    write!(
        stream,
        "GET /status HTTP/1.1\r\nhost: {}\r\nconnection: close\r\n\
         accept: application/json\r\n\r\n",
        straum.address
    )
    .unwrap();
    let mut reply = String::new();
    stream.read_to_string(&mut reply).unwrap();
    let (head, body) = reply.split_once("\r\n\r\n").unwrap();
    if &head[STATUS_CODE] != "200" {
        return None;
    }
    let status: serde_json::Value = serde_json::from_str(body).unwrap();
    status["caught_up"].as_str().map(lsn)
}

/// Waits until `straum` is ready and has each commit up to `target`.
fn catch_up(straum: &mut Running, target: u64, what: &str) {
    let start = Instant::now();
    loop {
        assert!(
            straum.running(),
            "{what}: Straum exited; its log:\n{}",
            straum.log()
        );
        if caught_up(straum).is_some_and(|at| at >= target) {
            return;
        }
        super::wait(&mut straum.child, &straum.log, what, start);
    }
}

/// The rows of an answer: the end of its body from `"rows"` on.
fn rows(body: &str) -> &str {
    &body[body.rfind("\"rows\":").unwrap_or(0)..]
}

/// A Straum that loads in full, with no save directory.
fn fresh(spec: &str, dsn: &str) -> Running {
    let line = ["run", spec, "--wal", "physical", "--listen", "127.0.0.1:0"];
    run(&line, dsn)
}

/// Compares each answer of `straum` with a fresh Straum's and with
/// PostgreSQL's, once both have each commit up to the current LSN.
fn check(pg: &PostgresContainer, straum: &mut Running, spec: &str, what: &str) {
    let target = lsn(&pg.psql("SELECT pg_current_wal_lsn()"));
    let mut full = fresh(spec, &pg.dsn("straum"));
    catch_up(straum, target, what);
    catch_up(&mut full, target, &format!("{what}: the fresh Straum"));
    for (ask, expected) in ASKS {
        let rows_of_pg = pg.psql(expected).replace(", ", ",").replace(" : ", ":");
        let rows_of_pg = format!("\"rows\":[{rows_of_pg}]}}\n");
        let (status, body) = straum.call("POST", "/ask", ask);
        assert_eq!(status, 200, "{what}: {body}");
        let (status, fresh_body) = full.call("POST", "/ask", ask);
        assert_eq!(status, 200, "{what}: {fresh_body}");
        assert_eq!(
            rows(&fresh_body),
            rows_of_pg,
            "{what}: a fresh Straum disagrees with PostgreSQL on {ask}"
        );
        assert_eq!(
            rows(&body),
            rows_of_pg,
            "{what}: the restarted Straum disagrees with PostgreSQL on {ask}; its log:\n{}",
            straum.log()
        );
    }
}

/// Writes and checkpoints until `straum` logs one more save, or
/// returns false after `limit`.
fn until_saved(pg: &PostgresContainer, straum: &Running, rng: &mut Rng, limit: Duration) -> bool {
    let saves = straum.log().matches(SAVED).count();
    let start = Instant::now();
    while straum.log().matches(SAVED).count() == saves {
        if start.elapsed() > limit {
            return false;
        }
        let id = 1 + rng.below(120);
        script(
            pg,
            &format!(
                "{}\nCHECKPOINT;\nSELECT pg_log_standby_snapshot();\n",
                rng.trip(id)
            ),
        );
        thread::sleep(Duration::from_millis(200));
    }
    true
}

/// `straum run` with a save each second, in `directory`.
fn saving(spec: &str, directory: &Path, dsn: &str) -> Running {
    let directory = directory.to_str().unwrap();
    let line = [
        "run",
        spec,
        "--wal",
        "physical",
        "--listen",
        "127.0.0.1:0",
        "--save-dir",
        directory,
        "--save-every",
        "1",
    ];
    run(&line, dsn)
}

/// Waits until the log has one of `lines`, and gives the log.
fn logged(straum: &mut Running, lines: &[&str]) -> String {
    let start = Instant::now();
    loop {
        let log = straum.log();
        if lines.iter().any(|line| log.contains(line)) {
            return log;
        }
        super::wait(&mut straum.child, &straum.log, "the start", start);
    }
}

/// Waits until the start ended: it resumed, or it loads in full.
fn chosen(straum: &mut Running) -> String {
    logged(straum, &[RESUMED, LOADS])
}

/// The seeds that run: `STRAUM_TEST_SEEDS` of them (one by default) from
/// `STRAUM_TEST_SEED_FROM` (0).
fn seeds() -> std::ops::Range<u64> {
    let number = |name, default| match std::env::var(name) {
        Ok(text) => text.parse().unwrap_or(default),
        Err(_) => default,
    };
    let from = number("STRAUM_TEST_SEED_FROM", 0);
    from..from + number("STRAUM_TEST_SEEDS", 1)
}

/// Restarts in each round of a seed.
const ROUNDS: u64 = 5;

/// PostgreSQL set up for the spec, and a scratch directory with the spec
/// in it.
fn started() -> (PostgresContainer, Scratch, String) {
    let pg = physical_postgres();
    let scratch = Scratch::new();
    let spec = scratch.file("spec.sql", SPEC);
    set_up(&pg, &spec);
    (pg, scratch, spec)
}

#[test]
fn a_restart_answers_as_a_full_load_at_random() {
    for seed in seeds() {
        println!("seed {seed}: STRAUM_TEST_SEED_FROM={seed} STRAUM_TEST_SEEDS=1 repeats it");
        one_seed(seed);
    }
}

fn one_seed(seed: u64) {
    let began = Instant::now();
    let mut rng = Rng(seed);
    let (pg, scratch, spec) = started();
    let directory = scratch.path.join("save");
    let dsn = pg.dsn("straum");
    let mut held = Held::new(&pg);
    let mut next_held = HELD_IDS;
    let mut resumes = 0;
    let mut straum = saving(&spec, &directory, &dsn);
    for round in 0..ROUNDS {
        let what = format!("seed {seed}, round {round}");
        if !held.open && rng.one_in(2) {
            held.open(&pg, &mut rng, &mut next_held);
        }
        for _ in 0..=rng.below(3) {
            script(&pg, &rng.batch());
            thread::sleep(Duration::from_millis(rng.below(500)));
        }
        if rng.below(4) != 0 {
            until_saved(&pg, &straum, &mut rng, Duration::from_secs(10));
        }
        if held.open && rng.one_in(2) {
            held.close(&pg, rng.one_in(3));
        }
        stop_at_random(straum, &mut rng, &what);
        // While Straum is down.
        if rng.one_in(2) {
            script(&pg, &rng.batch());
        }
        straum = saving(&spec, &directory, &dsn);
        let log = logged(&mut straum, &[RESUMES, LOADS]);
        let killed = log.contains(RESUMES) && rng.one_in(4);
        if killed {
            straum.signal("-KILL");
        }
        // A full load waits for each transaction open at its start, and
        // a resume does not. So the transaction ends only after the
        // start chose.
        if held.open {
            held.close(&pg, rng.one_in(2));
        }
        if killed {
            // The start deleted the file, so the next start loads in full.
            straum = saving(&spec, &directory, &dsn);
            let log = chosen(&mut straum);
            let reason = format!("{LOADS}{NO_FILE}");
            assert!(log.contains(&reason), "{what}: a resume ran again:\n{log}");
        }
        chosen(&mut straum);
        check(&pg, &mut straum, &spec, &what);
        if straum.log().contains(RESUMED) {
            resumes += 1;
        }
    }
    assert!(resumes > 0, "seed {seed}: no start resumed");
    println!(
        "seed {seed}: {resumes} of {ROUNDS} starts resumed in {:.0} s",
        began.elapsed().as_secs_f64()
    );
}

/// Stops `straum` with SIGTERM, with SIGKILL now, or with SIGKILL at a
/// random time after the next save starts, so that some kills come in a
/// save.
fn stop_at_random(straum: Running, rng: &mut Rng, what: &str) {
    match rng.below(3) {
        0 => {
            let (code, log) = straum.stop("-TERM");
            assert_eq!(code, Some(0), "{what}: {log}");
        }
        1 => {
            straum.stop("-KILL");
        }
        _ => {
            let saves = straum.log().matches(SAVED).count();
            let start = Instant::now();
            while straum.log().matches(SAVED).count() == saves
                && start.elapsed() < Duration::from_secs(3)
            {
                thread::sleep(Duration::from_millis(5));
            }
            thread::sleep(Duration::from_millis(rng.below(1000)));
            straum.stop("-KILL");
        }
    }
}

/// Stops `straum` after a save, runs `change` on the server and starts
/// again. Each change must give a full load for `reason`, and answers
/// that agree with PostgreSQL.
fn after_a_save(
    pg: &PostgresContainer,
    straum: Running,
    rng: &mut Rng,
    (spec, directory): (&str, &Path),
    change: &dyn Fn(&PostgresContainer),
    reason: &str,
) -> Running {
    assert!(
        until_saved(pg, &straum, rng, Duration::from_secs(30)),
        "no save; Straum's log:\n{}",
        straum.log()
    );
    let (code, log) = straum.stop("-TERM");
    assert_eq!(code, Some(0), "{log}");
    assert!(directory.join("straum.save").try_exists().unwrap());
    change(pg);
    script(pg, &rng.batch());
    let mut straum = saving(spec, directory, &pg.dsn("straum"));
    let log = chosen(&mut straum);
    assert!(
        log.contains(&format!("{LOADS}{reason}")),
        "{reason}:\n{log}"
    );
    check(pg, &mut straum, spec, reason);
    straum
}

#[test]
fn a_restart_resumes_across_a_kill_and_an_open_transaction() {
    let mut rng = Rng(7);
    let (pg, scratch, spec) = started();
    let directory = scratch.path.join("save");
    let dsn = pg.dsn("straum");
    let mut straum = saving(&spec, &directory, &dsn);
    chosen(&mut straum);

    // Nothing changed, so the start resumes. A kill in the resume, before
    // its first save, leaves no file, so the next start loads in full.
    assert!(until_saved(&pg, &straum, &mut rng, Duration::from_secs(30)));
    straum.stop("-KILL");
    script(&pg, &rng.batch());
    straum = saving(&spec, &directory, &dsn);
    let log = logged(&mut straum, &[RESUMES, LOADS]);
    assert!(log.contains(RESUMES), "{log}");
    straum.signal("-KILL");
    straum = saving(&spec, &directory, &dsn);
    let log = chosen(&mut straum);
    assert!(log.contains(&format!("{LOADS}{NO_FILE}")), "{log}");
    check(&pg, &mut straum, &spec, "a load after a kill in the resume");

    // A transaction open across a save and a stop: its writes are
    // before the saved LSN and its commit is after it. The resume streams
    // from the redo point before its start, so it reads them all.
    let mut held = Held::new(&pg);
    let mut next_held = HELD_IDS;
    script(&pg, &rng.trip(next_held));
    next_held += 1;
    held.open(&pg, &mut rng, &mut next_held);
    assert!(
        until_saved(&pg, &straum, &mut rng, Duration::from_secs(30)),
        "{}",
        straum.log()
    );
    let (code, log) = straum.stop("-TERM");
    assert_eq!(code, Some(0), "{log}");
    script(&pg, &rng.batch());
    straum = saving(&spec, &directory, &dsn);
    let log = logged(&mut straum, &[RESUMES, LOADS]);
    assert!(log.contains(RESUMES), "{log}");
    held.close(&pg, true);
    let log = chosen(&mut straum);
    assert!(log.contains(RESUMED), "{log}");
    let what = "a resume across an open transaction";
    check(&pg, &mut straum, &spec, what);
}

#[test]
fn a_change_of_the_server_between_runs_loads_in_full() {
    let mut rng = Rng(11);
    let (pg, scratch, spec) = started();
    let directory = scratch.path.join("save");
    let paths = (spec.as_str(), directory.as_path());
    let mut straum = saving(&spec, &directory, &pg.dsn("straum"));
    chosen(&mut straum);

    // A rewrite gives a table a new file node, and a new column changes
    // its columns.
    let truncate = "TRUNCATE shop.zones; INSERT INTO shop.zones VALUES (1, 'Bronx');";
    let rewrites: [&dyn Fn(&PostgresContainer); 3] = [
        &|pg| script(pg, "VACUUM FULL shop.trips;"),
        &|pg| script(pg, truncate),
        &|pg| script(pg, "ALTER TABLE shop.trips ADD COLUMN note text;"),
    ];
    for rewrite in rewrites {
        straum = after_a_save(&pg, straum, &mut rng, paths, rewrite, SCHEMA);
    }

    // Checkpoints after WAL switches remove the WAL from the saved redo
    // point, since no slot holds it while Straum is stopped.
    let switches = "SELECT pg_switch_wal();\nSELECT pg_switch_wal();\nCHECKPOINT;";
    let remove = |pg: &PostgresContainer| {
        script(pg, switches);
        script(pg, switches);
    };
    straum = after_a_save(&pg, straum, &mut rng, paths, &remove, REMOVED);

    // A damaged file counts as no file.
    let saved = directory.join("straum.save");
    let damage = |_: &PostgresContainer| {
        let mut bytes = fs::read(&saved).unwrap();
        let middle = bytes.len() / 2;
        bytes[middle] ^= 0x10;
        fs::write(&saved, bytes).unwrap();
    };
    straum = after_a_save(&pg, straum, &mut rng, paths, &damage, NO_FILE);
    assert!(straum.log().contains("straum: cannot use the save file: "));
}
