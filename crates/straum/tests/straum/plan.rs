//! `straum plan`: the setup SQL, printed or written, with the role and
//! password that libpq reads from the DSN, its variables or the password
//! file, the tables of several specs, and the copy scripts.

use std::fs;
use std::io;
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::time::Duration;

use crate::{SPEC, Scratch, output, straum};

/// `straum plan --wal logical` with `arguments` after it, and with
/// `variables` set.
fn plan_with(arguments: &[&str], variables: &[(&str, &str)]) -> (Option<i32>, String, String) {
    let mut command = straum(&["plan", "--wal", "logical"]);
    output(command.args(arguments).envs(variables.iter().copied()))
}

/// `plan --copy` writes both scripts for every spec into the directory,
/// made if missing, and needs no database.
#[test]
fn plan_copy_writes_the_scripts() {
    let scratch = Scratch::new();
    let spec = scratch.file("spec.sql", SPEC);
    let other = scratch.file("other.sql", SPEC);
    let directory = scratch.path.join("copy/my out");
    let directory = directory.to_str().unwrap();
    let mut plan = straum(&["plan", &spec, &other, "--copy", directory]);
    let (code, stdout, stderr) = output(&mut plan);
    assert_eq!((code, stderr.as_str()), (Some(0), ""));
    let full = fs::canonicalize(directory).unwrap();
    let full = full.to_str().unwrap();
    let parsed = straum_notation::parse(SPEC).unwrap();
    let scripts = straum_pg::copy_scripts(&[parsed.clone(), parsed], full);
    assert_eq!(
        fs::read_to_string(format!("{full}/export.sql")).unwrap(),
        scripts.export
    );
    assert_eq!(
        fs::read_to_string(format!("{full}/load.sql")).unwrap(),
        scripts.load
    );
    assert!(
        stdout.contains(&format!("psql \"$SOURCE\" -f '{full}/export.sql'\n")),
        "{stdout}"
    );

    // A spec that doesn't parse writes nothing and names its file.
    let broken = scratch.file("broken.sql", "CREATE VIEW");
    let elsewhere = scratch.path.join("never");
    let elsewhere = elsewhere.to_str().unwrap();
    let mut refused = straum(&["plan", &spec, &broken, "--copy", elsewhere]);
    let (code, _, stderr) = output(&mut refused);
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stderr.contains("broken.sql"), "{stderr}");
    assert!(!std::path::Path::new(elsewhere).exists());
}

/// `plan --tables` names each table of several specs once.
#[test]
fn plan_tables_names_each_table_once() {
    let scratch = Scratch::new();
    let spec = scratch.file("spec.sql", SPEC);
    let other = scratch.file("other.sql", SPEC);
    let parsed = straum_notation::parse(SPEC).unwrap();
    let mut expected = straum_pg::table_names(&parsed).join("\n");
    expected.push('\n');
    let (code, stdout, stderr) = output(&mut straum(&["plan", &spec, &other, "--tables"]));
    assert_eq!((code, stderr.as_str()), (Some(0), ""));
    assert_eq!(stdout, expected);
    let (code, _, stderr) = plan_with(&[&spec, &other], &[]);
    assert_eq!(code, Some(2), "{stderr}");
}

#[test]
fn plan_prints_the_setup_sql() {
    let scratch = Scratch::new();
    let spec = scratch.file("spec.sql", SPEC);
    let parsed = straum_notation::parse(SPEC).unwrap();
    let (code, stdout, stderr) = plan_with(&[&spec], &[]);
    assert_eq!((code, stderr.as_str()), (Some(0), ""));
    assert_eq!(
        stdout,
        straum_pg::plan(
            &parsed,
            "straum",
            "straum",
            None,
            straum_pg::Replication::Logical
        )
    );
    let (_, stdout, _) = plan_with(&["--publication", "p", &spec, "--role", "r"], &[]);
    assert_eq!(
        stdout,
        straum_pg::plan(&parsed, "p", "r", None, straum_pg::Replication::Logical)
    );

    // With a DSN the role is its user, with its password as a verifier;
    // --role still names the role. The password has a hyphen, which no
    // base64 verifier can contain, so the check can't trip on chance.
    let dsn = scratch.file("dsn", "postgres://reader:plain-pw@db/app\n");
    let (code, stdout, stderr) = plan_with(&[&spec, "--dsn-file", &dsn], &[]);
    assert_eq!((code, stderr.as_str()), (Some(0), ""));
    let role = "CREATE ROLE \"reader\" LOGIN PASSWORD 'SCRAM-SHA-256$4096:";
    assert!(stdout.contains(role), "{stdout}");
    assert!(
        !stdout.contains("plain-pw") && !stdout.contains("\\password"),
        "{stdout}"
    );
    let named = [("STRAUM_DSN", "postgres://reader@db/app")];
    let (_, stdout, _) = plan_with(&[&spec, "--role", "r"], &named);
    assert!(stdout.contains("CREATE ROLE \"r\" LOGIN;\n"), "{stdout}");
    // A line break in the role would end a comment line and start a
    // statement: refused, from the flag or the DSN's user.
    let broken = "r\nDROP TABLE t; --";
    let (code, stdout, stderr) = plan_with(&[&spec, "--role", broken], &[]);
    assert_eq!((code, stdout.as_str()), (Some(1), ""));
    assert_eq!(
        stderr,
        "straum: the role \"r\\nDROP TABLE t; --\" holds a control character\n"
    );
    let from_dsn = [("STRAUM_DSN", "postgres://r%0ADROP@db/app")];
    assert_eq!(plan_with(&[&spec], &from_dsn).0, Some(1));
    let (code, _, stderr) = plan_with(&[&spec], &[("STRAUM_DSN", "mysql://reader@db/app")]);
    assert_eq!(code, Some(1));
    assert_eq!(stderr, "straum: DSN: missing \"=\" after \"...\"\n");
}

/// The role and its password come from a DSN of `key=value` pairs as from
/// a URL, and from the password file in the home directory when the DSN
/// has no password. A file that others may read gives none, as libpq
/// warns. The password is never printed, only its verifier.
#[test]
fn plan_takes_the_password_as_libpq_reads_it() {
    let scratch = Scratch::new();
    let spec = scratch.file("spec.sql", SPEC);
    let verifier = "CREATE ROLE \"reader\" LOGIN PASSWORD 'SCRAM-SHA-256$4096:";
    let pairs = [(
        "STRAUM_DSN",
        "host=db user=reader password='plain-pw' dbname=app",
    )];
    let (code, stdout, stderr) = plan_with(&[&spec], &pairs);
    assert_eq!((code, stderr.as_str()), (Some(0), ""));
    assert!(stdout.contains(verifier), "{stdout}");
    assert!(!stdout.contains("plain-pw"), "{stdout}");
    let passfile = scratch.file(".pgpass", "db:5432:app:reader:file-pw\n");
    let home = [
        ("STRAUM_DSN", "host=db user=reader dbname=app"),
        ("HOME", scratch.path.to_str().unwrap()),
    ];
    fs::set_permissions(&passfile, fs::Permissions::from_mode(0o600)).unwrap();
    let (code, stdout, stderr) = plan_with(&[&spec], &home);
    assert_eq!((code, stderr.as_str()), (Some(0), ""));
    assert!(stdout.contains(verifier), "{stdout}");
    assert!(!stdout.contains("file-pw"), "{stdout}");
    fs::set_permissions(&passfile, fs::Permissions::from_mode(0o644)).unwrap();
    let (code, stdout, stderr) = plan_with(&[&spec], &home);
    assert_eq!(code, Some(0), "{stderr}");
    assert!(stderr.contains("has group or world access"), "{stderr}");
    assert!(
        stdout.contains("CREATE ROLE \"reader\" LOGIN;\n"),
        "{stdout}"
    );
}

/// A raw `@` or `/` in the password of a URL is refused, with no part of
/// the DSN in the error: libpq would read a part of the password as the
/// host or the database. A percent-encoded password is taken.
#[test]
fn plan_refuses_a_raw_at_in_a_url_password() {
    let scratch = Scratch::new();
    let spec = scratch.file("spec.sql", SPEC);
    // A `/` in the password ends the host part, so the text after the first
    // `:` reads as a port; the error says so, and shows no part of the DSN.
    let stray = "straum: DSN has an @ past its host; percent-encode @, ? and / in the \
                 password as %40, %3F and %2F\n";
    let port = "straum: DSN has a port that is not a number; if it is a password, write \
                user:password@host and percent-encode @, ? and / in it\n";
    for (dsn, refused) in [
        ("postgres://reader:p@ss@db.example.com/app", stray),
        ("postgres://reader:pa/ss@db.example.com/app", port),
    ] {
        let (code, stdout, stderr) = plan_with(&[&spec], &[("STRAUM_DSN", dsn)]);
        assert_eq!(
            (code, stdout.as_str(), stderr.as_str()),
            (Some(1), "", refused)
        );
    }
    let encoded = [(
        "STRAUM_DSN",
        "postgres://reader:p%40ss%2F@db.example.com/app",
    )];
    let (code, stdout, stderr) = plan_with(&[&spec], &encoded);
    assert_eq!((code, stderr.as_str()), (Some(0), ""));
    let verifier = "CREATE ROLE \"reader\" LOGIN PASSWORD 'SCRAM-SHA-256$4096:";
    assert!(stdout.contains(verifier), "{stdout}");
}

/// Only the variables that name the server or the sign-in make libpq's
/// user the role: `PGTZ` alone leaves the role `straum`. libpq's error
/// about a variable says that it is libpq's, not the DSN's.
#[test]
fn plan_takes_the_role_from_the_connection_variables() {
    let scratch = Scratch::new();
    let spec = scratch.file("spec.sql", SPEC);
    let (code, stdout, stderr) = plan_with(&[&spec], &[("PGTZ", "UTC")]);
    assert_eq!((code, stderr.as_str()), (Some(0), ""));
    assert!(
        stdout.contains("CREATE ROLE \"straum\" LOGIN;\n"),
        "{stdout}"
    );
    let (code, stdout, stderr) = plan_with(&[&spec], &[("PGUSER", "reader")]);
    assert_eq!((code, stderr.as_str()), (Some(0), ""));
    assert!(
        stdout.contains("CREATE ROLE \"reader\" LOGIN;\n"),
        "{stdout}"
    );
    let wrong = [("PGUSER", "reader"), ("PGSSLMODE", "x")];
    let (code, stdout, stderr) = plan_with(&[&spec], &wrong);
    assert_eq!((code, stdout.as_str()), (Some(1), ""));
    assert_eq!(stderr, "straum: libpq: invalid sslmode value: \"x\"\n");
}

/// A DSN file that is empty, or holds only blanks, fails: a secret mounted
/// empty by mistake must not fall back to libpq's variables.
#[test]
fn plan_refuses_an_empty_dsn_file() {
    let scratch = Scratch::new();
    let spec = scratch.file("spec.sql", SPEC);
    let reader = [("PGUSER", "reader")];
    for (name, text) in [("empty", ""), ("blank", " \n\t\n")] {
        let file = scratch.file(name, text);
        let (code, stdout, stderr) = plan_with(&[&spec, "--dsn-file", &file], &reader);
        assert_eq!((code, stdout.as_str()), (Some(1), ""));
        assert_eq!(stderr, format!("straum: the DSN file {file} is empty\n"));
    }
    let file = scratch.file("dsn", "host=db user=owner dbname=app\n");
    let (code, stdout, stderr) = plan_with(&[&spec, "--dsn-file", &file], &reader);
    assert_eq!((code, stderr.as_str()), (Some(0), ""));
    assert!(stdout.contains("CREATE ROLE \"owner\""), "{stdout}");
}

/// `straum plan` reads the DSN and opens no connection: the server that
/// it names sees none. `straum check` with the same DSN does connect.
#[test]
fn plan_opens_no_connection() {
    let scratch = Scratch::new();
    let spec = scratch.file("spec.sql", SPEC);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let dsn = format!("host=127.0.0.1 port={port} user=reader password=p connect_timeout=2");
    let (code, stdout, stderr) = plan_with(&[&spec], &[("STRAUM_DSN", &dsn)]);
    assert_eq!((code, stderr.as_str()), (Some(0), ""));
    assert!(stdout.contains("CREATE ROLE \"reader\""), "{stdout}");
    let error = listener.accept().unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
    let mut check = straum(&["check", "--wal", "logical", &spec]);
    let (code, _, stderr) = output(check.env("STRAUM_DSN", &dsn));
    assert_eq!(code, Some(1), "{stderr}");
    assert!(listener.accept().is_ok(), "{stderr}");
}

#[test]
fn plan_reads_the_libpq_variables() {
    let scratch = Scratch::new();
    let spec = scratch.file("spec.sql", SPEC);
    let variables = [
        ("PGHOST", "db.example"),
        ("PGUSER", "reader"),
        ("PGPASSWORD", "secret"),
        ("PGDATABASE", "app"),
        ("PGSSLMODE", "disable"),
    ];
    let (code, stdout, stderr) = plan_with(&[&spec], &variables);
    assert_eq!((code, stderr.as_str()), (Some(0), ""));
    assert!(
        stdout.contains("CREATE ROLE \"reader\" LOGIN PASSWORD "),
        "{stdout}"
    );
    assert!(!stdout.contains("secret"), "{stdout}");
    let owner = "postgres://owner@db.example/app?sslmode=disable";
    let both = [
        ("STRAUM_DSN", owner),
        ("PGUSER", "reader"),
        ("PGHOST", "other.example"),
    ];
    let (code, stdout, stderr) = plan_with(&[&spec], &both);
    assert_eq!((code, stderr.as_str()), (Some(0), ""));
    assert!(stdout.contains("CREATE ROLE \"owner\""), "{stdout}");
    assert!(!stdout.contains("\"reader\""), "{stdout}");
    // An empty STRAUM_DSN is unset, as an empty STRAUM_ variable is.
    let empty = [
        ("STRAUM_DSN", ""),
        ("PGHOST", "db.example"),
        ("PGUSER", "reader"),
    ];
    let (code, stdout, stderr) = plan_with(&[&spec], &empty);
    assert_eq!((code, stderr.as_str()), (Some(0), ""));
    assert!(stdout.contains("CREATE ROLE \"reader\""), "{stdout}");
}

#[test]
fn plan_gives_the_dsn_password_only_to_its_user() {
    let scratch = Scratch::new();
    let spec = scratch.file("spec.sql", SPEC);
    let admin = [
        ("PGHOST", "db.example"),
        ("PGUSER", "postgres"),
        ("PGPASSWORD", "adminpw"),
    ];
    let (code, stdout, stderr) = plan_with(&[&spec, "--role", "postgres"], &admin);
    assert_eq!((code, stderr.as_str()), (Some(0), ""));
    let verifier = "CREATE ROLE \"postgres\" LOGIN PASSWORD 'SCRAM-SHA-256$";
    assert!(stdout.contains(verifier), "{stdout}");
    // The password is the DSN user's, so another role gets none.
    let (code, stdout, stderr) = plan_with(&[&spec, "--role", "straum"], &admin);
    assert_eq!((code, stderr.as_str()), (Some(0), ""));
    assert!(
        stdout.contains("CREATE ROLE \"straum\" LOGIN;\n"),
        "{stdout}"
    );
    assert!(!stdout.contains("PASSWORD"), "{stdout}");
}

#[test]
fn plan_can_write_the_setup_sql() {
    let scratch = Scratch::new();
    let spec = scratch.file("spec.sql", SPEC);
    let out = scratch.path.join("setup.sql");
    let out = out.to_str().unwrap();
    let parsed = straum_notation::parse(SPEC).unwrap();
    let (code, stdout, stderr) = plan_with(&[&spec, "--out", out], &[]);
    assert_eq!((code, stdout.as_str(), stderr.as_str()), (Some(0), "", ""));
    let wrote = fs::read_to_string(out).unwrap();
    assert_eq!(
        wrote,
        straum_pg::plan(
            &parsed,
            "straum",
            "straum",
            None,
            straum_pg::Replication::Logical
        )
    );
    let missing = scratch.path.join("missing").join("setup.sql");
    let missing = missing.to_str().unwrap();
    let (code, stdout, stderr) = plan_with(&[&spec, "--out", missing], &[]);
    assert_eq!((code, stdout.as_str()), (Some(1), ""));
    let start = format!("straum: writing {missing}: ");
    assert!(stderr.starts_with(&start), "{stderr}");
}

/// `--reload-every` prints the role and its grants only: no WAL setting,
/// no replication, no publication and no replica identity.
#[test]
fn plan_prints_the_reload_setup() {
    let scratch = Scratch::new();
    let spec = scratch.file("spec.sql", SPEC);
    let parsed = straum_notation::parse(SPEC).unwrap();
    let (code, stdout, stderr) = output(&mut straum(&["plan", &spec, "--reload-every", "60"]));
    assert_eq!((code, stderr.as_str()), (Some(0), ""));
    let reload = straum_pg::Replication::Reload {
        every: Duration::from_secs(60),
    };
    assert_eq!(
        stdout,
        straum_pg::plan(&parsed, "straum", "straum", None, reload)
    );
    let line = "-- --reload-every: no WAL setting; the role needs only SELECT on the tables.\n";
    assert!(stdout.contains(line), "{stdout}");
    for absent in [
        "REPLICATION",
        "PUBLICATION",
        "REPLICA IDENTITY",
        "wal_level",
    ] {
        assert!(!stdout.contains(absent), "{absent}: {stdout}");
    }
}
