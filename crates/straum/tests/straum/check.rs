//! `straum check`: the checks of a start against PostgreSQL, with no
//! slot and no load.

use std::fs;
use std::os::unix::fs::PermissionsExt;

use crate::{
    PostgresContainer, SPEC, Scratch, TABLES, output, postgres, set_up, set_up_reload, straum,
};

/// `straum check` fails with exit 1 where a start would, and logs each
/// problem. It passes once the setup is whole. `--wal` reaches the
/// check: the physical WAL needs no publication. A role that may not
/// stream fails it too, which no catalog read shows.
#[test]
fn check_fails_where_a_start_would() {
    let pg = postgres();
    pg.psql(TABLES);
    let scratch = Scratch::new();
    let spec = scratch.file("spec.sql", SPEC);
    let publication = set_up(&pg, &spec, Some("CREATE PUBLICATION"));
    let check = |wal: &str| {
        let mut command = straum(&["check", "--wal", wal, &spec]);
        output(command.env("STRAUM_DSN", pg.dsn("straum")))
    };
    let passed = (
        Some(0),
        format!("{spec}: the setup check found no problem\n"),
        String::new(),
    );
    let missing = "straum: publication straum does not exist; run the SQL straum plan prints\n";
    assert_eq!(
        check("logical"),
        (Some(1), String::new(), missing.to_owned())
    );
    assert_eq!(check("physical"), passed);
    pg.psql(&publication[0]);
    assert_eq!(check("logical"), passed);
    pg.psql("ALTER ROLE straum NOREPLICATION");
    let (code, stdout, stderr) = check("logical");
    assert_eq!((code, stdout.as_str()), (Some(1), ""), "{stderr}");
    assert!(stderr.contains("WAL sender"), "{stderr}");
}

/// `straum check` with `dsn` as `STRAUM_DSN`, if there is one, and with
/// `variables` set.
fn check_with(
    spec: &str,
    dsn: Option<&str>,
    variables: &[(&str, &str)],
) -> (Option<i32>, String, String) {
    let mut command = straum(&["check", "--wal", "physical", spec]);
    if let Some(dsn) = dsn {
        command.env("STRAUM_DSN", dsn);
    }
    command.envs(variables.iter().copied());
    output(&mut command)
}

/// Each part of a connection reaches `straum check` as it reaches psql: a
/// DSN of `key=value` pairs, libpq's variables for what the DSN leaves
/// out, the password file in the home directory, a service file, and the
/// variables alone with no DSN. Each has its negative: a DSN that does not
/// parse, a key of the DSN that wins over a variable, a password file that
/// others may read, a service that is not in the file, and nothing set.
#[test]
fn check_connects_as_psql_does() {
    let pg = postgres();
    pg.psql(TABLES);
    let scratch = Scratch::new();
    let spec = scratch.file("spec.sql", SPEC);
    set_up(&pg, &spec, None);
    let passed = (
        Some(0),
        format!("{spec}: the setup check found no problem\n"),
        String::new(),
    );
    let port = pg.container.port.to_string();
    let host = format!("host=127.0.0.1 port={port} dbname=postgres sslmode=disable");
    let pairs = format!("{host} user=straum password=straum");
    assert_eq!(check_with(&spec, Some(&pairs), &[]), passed);
    // A password with a space and no quotes: libpq quotes its tail.
    let malformed = format!("{host} user=straum password=my secret");
    let (code, _, stderr) = check_with(&spec, Some(&malformed), &[]);
    assert_eq!(code, Some(1));
    assert_eq!(stderr, "straum: DSN: missing \"=\" after \"...\"\n");
    a_password_may_hold_an_at_and_a_slash(&pg, &spec, &host, &passed);
    libpqs_variables_fill_the_dsn(&spec, &port, &passed);
    the_home_directory_holds_the_password(&pg, &scratch, &spec, &passed);
    a_service_names_the_server(&scratch, &spec, &port, &passed);
}

/// A password with `@`, `/` and `?` signs in when the URL percent-encodes
/// it, and as it is in `key=value` text.
fn a_password_may_hold_an_at_and_a_slash(
    pg: &PostgresContainer,
    spec: &str,
    host: &str,
    passed: &(Option<i32>, String, String),
) {
    pg.psql("ALTER ROLE straum PASSWORD 'p@ss/w?rd'");
    let port = pg.container.port;
    let url =
        format!("postgres://straum:p%40ss%2Fw%3Frd@127.0.0.1:{port}/postgres?sslmode=disable");
    assert_eq!(&check_with(spec, Some(&url), &[]), passed);
    let pairs = format!("{host} user=straum password='p@ss/w?rd'");
    assert_eq!(&check_with(spec, Some(&pairs), &[]), passed);
    pg.psql("ALTER ROLE straum PASSWORD 'straum'");
}

/// `PGPORT`, `PGUSER` and `PGPASSWORD` fill what the DSN leaves out, and
/// with no DSN the variables alone name the server. A key of the DSN wins
/// over its variable. With nothing set, libpq's own error says where it
/// looked.
fn libpqs_variables_fill_the_dsn(spec: &str, port: &str, passed: &(Option<i32>, String, String)) {
    let filled = [
        ("PGPORT", port),
        ("PGUSER", "straum"),
        ("PGPASSWORD", "straum"),
        ("PGSSLMODE", "disable"),
    ];
    let dsn = "host=127.0.0.1 dbname=postgres";
    assert_eq!(&check_with(spec, Some(dsn), &filled), passed);
    let (code, _, stderr) = check_with(spec, Some(&format!("{dsn} port=1")), &filled);
    assert_eq!(code, Some(1));
    assert!(stderr.contains("port 1 failed"), "{stderr}");
    let mut alone = filled.to_vec();
    alone.extend([("PGHOST", "127.0.0.1"), ("PGDATABASE", "postgres")]);
    assert_eq!(&check_with(spec, None, &alone), passed);
    // No server listens in an empty directory, where a server of the
    // tester's at the default socket can't answer.
    let empty = Scratch::new();
    let directory = empty.path.to_str().unwrap();
    let (code, _, stderr) = check_with(spec, None, &[("PGHOST", directory)]);
    assert_eq!(code, Some(1));
    let socket =
        format!("straum: connection to server on socket \"{directory}/.s.PGSQL.5432\" failed");
    assert!(stderr.starts_with(&socket), "{stderr}");
}

/// A DSN without a password takes it from `.pgpass` in the home
/// directory, if only its owner may read the file.
fn the_home_directory_holds_the_password(
    pg: &PostgresContainer,
    scratch: &Scratch,
    spec: &str,
    passed: &(Option<i32>, String, String),
) {
    let port = pg.container.port;
    let passfile = scratch.file(
        ".pgpass",
        &format!("127.0.0.1:{port}:postgres:straum:straum\n"),
    );
    let home = scratch.path.to_str().unwrap();
    let dsn = format!("host=127.0.0.1 port={port} user=straum dbname=postgres sslmode=disable");
    fs::set_permissions(&passfile, fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(&check_with(spec, Some(&dsn), &[("HOME", home)]), passed);
    fs::set_permissions(&passfile, fs::Permissions::from_mode(0o644)).unwrap();
    let (code, stdout, stderr) = check_with(spec, Some(&dsn), &[("HOME", home)]);
    assert_eq!((code, stdout.as_str()), (Some(1), ""), "{stderr}");
    assert!(stderr.contains("has group or world access"), "{stderr}");
    assert!(stderr.contains("no password supplied"), "{stderr}");
    fs::remove_file(passfile).unwrap();
}

/// A service file gives the server and the role to a DSN that names the
/// service, and to `PGSERVICE` with no DSN. A service that the file lacks
/// fails in libpq's words.
fn a_service_names_the_server(
    scratch: &Scratch,
    spec: &str,
    port: &str,
    passed: &(Option<i32>, String, String),
) {
    let services = format!(
        "[straum_check]\nhost=127.0.0.1\nport={port}\nuser=straum\npassword=straum\n\
         dbname=postgres\nsslmode=disable\n"
    );
    let file = scratch.file("services.conf", &services);
    let named = [("PGSERVICEFILE", file.as_str())];
    assert_eq!(
        &check_with(spec, Some("service=straum_check"), &named),
        passed
    );
    let variable = [
        ("PGSERVICEFILE", file.as_str()),
        ("PGSERVICE", "straum_check"),
    ];
    assert_eq!(&check_with(spec, None, &variable), passed);
    let (code, _, stderr) = check_with(spec, Some("service=missing"), &named);
    assert_eq!(code, Some(1));
    assert!(
        stderr.contains("definition of service \"missing\" not found"),
        "{stderr}"
    );
}

/// A role with only SELECT, on tables with no publication and the default
/// replica identity, passes the checks of a reload and fails those of the
/// logical stream.
#[test]
fn check_takes_reload_every() {
    let pg = postgres();
    pg.psql(TABLES);
    let scratch = Scratch::new();
    let spec = scratch.file("spec.sql", SPEC);
    set_up_reload(&pg, &spec);
    let passed = (
        Some(0),
        format!("{spec}: the setup check found no problem\n"),
        String::new(),
    );
    assert_eq!(check_in(&pg, &spec, &["--reload-every", "60"]), passed);
    let (code, stdout, stderr) = check_in(&pg, &spec, &["--wal", "logical"]);
    assert_eq!((code, stdout.as_str()), (Some(1), ""), "{stderr}");
}

/// The output of `straum check` with `mode` as the role `straum` of `pg`.
fn check_in(pg: &PostgresContainer, spec: &str, mode: &[&str]) -> (Option<i32>, String, String) {
    let mut command = straum(&["check", spec]);
    output(command.args(mode).env("STRAUM_DSN", pg.dsn("straum")))
}
