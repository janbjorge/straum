//! What a person reads when the command line is wrong or asks for help:
//! help and version, usage errors with exit 2, and the errors of a run
//! that can't start.

use std::ffi::OsStr;
use std::net::TcpListener;
use std::os::unix::ffi::OsStrExt;

use crate::{SPEC, Scratch, output, straum};

#[test]
fn refuses_an_argument_that_is_not_utf8() {
    let mut command = straum(&["inspect"]);
    command.arg(OsStr::from_bytes(b"bad\xff"));
    let (code, _, stderr) = output(&mut command);
    assert_eq!(code, Some(2));
    assert_eq!(stderr, "straum: argument \"bad\u{fffd}\" is not UTF-8\n");
}

/// A set variable that Straum can't read must not fall back to a default.
#[test]
fn refuses_a_variable_that_is_not_utf8() {
    for name in ["STRAUM_URL", "STRAUM_DSN", "STRAUM_SAVE_DIR"] {
        let mut command = straum(&["status"]);
        command.env(name, OsStr::from_bytes(b"x\xff"));
        let (code, _, stderr) = output(&mut command);
        assert_eq!(code, Some(2), "{name}");
        assert_eq!(stderr, format!("straum: {name} is not UTF-8\n"));
    }
}

#[test]
fn prints_help_and_version() {
    let (code, stdout, _) = output(&mut straum(&["help"]));
    assert_eq!(code, Some(0));
    assert!(stdout.contains("usage: straum <command>"), "{stdout}");
    let (code, stdout, _) = output(&mut straum(&["version"]));
    assert_eq!(code, Some(0));
    assert_eq!(stdout, format!("straum {}\n", env!("CARGO_PKG_VERSION")));
    // The unit tests of the command line cover the help of each command.
    let (code, stdout, _) = output(&mut straum(&["ask", "--help"]));
    assert_eq!(code, Some(0));
    assert!(
        stdout.starts_with("usage: straum ask [flags] QUERY"),
        "{stdout}"
    );
}

#[test]
fn rejects_bad_usage() {
    let (code, _, stderr) = output(&mut straum(&[]));
    assert_eq!(code, Some(2));
    assert!(stderr.contains("usage: straum <command>"), "{stderr}");
    let (code, _, stderr) = output(&mut straum(&["run", "--port", "1"]));
    assert_eq!(code, Some(2));
    assert_eq!(
        stderr,
        "straum: straum run takes no \"--port\"\ntry: straum run --help\n"
    );
}

#[test]
fn says_what_is_wrong() {
    let scratch = Scratch::new();
    let spec = scratch.file("spec.sql", SPEC);
    let bad = scratch.file("bad.sql", "CREATE VIEW v AS SELECT 1;\n");
    let missing = scratch.path.join("missing").to_str().unwrap().to_owned();
    let taken = TcpListener::bind("127.0.0.1:0").unwrap();
    let taken = taken.local_addr().unwrap().to_string();
    let not_found = format!("straum: reading {missing}: No such file or directory (os error 2)\n");

    let cases: &[(&[&str], Option<&str>, String)] = &[
        (&["plan", &missing], None, not_found.clone()),
        (&["plan", &bad], None, format!("straum: {bad}: line 1: ")),
        (
            &["run", &spec],
            Some("mysql://straum:secret@db/straum"),
            "straum: DSN: missing \"=\" after \"...\"\n".to_owned(),
        ),
        (
            &["check", &spec],
            Some("host=db password=my secret"),
            "straum: DSN: missing \"=\" after \"...\"\n".to_owned(),
        ),
        (
            &["run", &spec, "--dsn-file", &missing],
            Some("postgres://straum@db/straum"),
            not_found,
        ),
        (
            &["run", &spec, "--listen", "nowhere"],
            Some("postgres://straum@db/straum"),
            "straum: listening on nowhere: invalid socket address\n".to_owned(),
        ),
        (
            &["run", &spec, "--listen", &taken],
            Some("postgres://straum:secret@db/straum"),
            format!("straum: listening on {taken}: Address already in use"),
        ),
        (
            &["run", &spec, "--health-listen", &taken],
            Some("postgres://straum@db/straum"),
            format!("straum: listening on {taken}: Address already in use"),
        ),
    ];
    for (args, dsn, error) in cases {
        let mut command = straum(args);
        if let Some(dsn) = dsn {
            command.env("STRAUM_DSN", dsn);
        }
        let (code, stdout, stderr) = output(&mut command);
        assert_eq!(code, Some(1), "{args:?}: {stderr}");
        assert_eq!(stdout, "");
        assert!(
            stderr.starts_with(error.as_str()),
            "{args:?}: {stderr:?} is not {error:?}"
        );
        assert!(!stderr.contains("secret"), "{stderr}");
    }
}

/// The plain-text warning comes once, before the connect.
/// A DSN with `sslmode=disable` gets none.
#[test]
fn warns_once_that_the_connection_can_be_plain_text() {
    let scratch = Scratch::new();
    let spec = scratch.file("spec.sql", SPEC);
    let stderr = |dsn: &str| {
        let mut command = straum(&["check", &spec]);
        output(command.env("STRAUM_DSN", dsn)).2
    };
    let warned = stderr("postgres://straum@db.invalid/straum");
    let count = warned.matches("can fall back to plain text").count();
    assert_eq!(count, 1, "{warned}");
    let quiet = stderr("postgres://straum@db.invalid/straum?sslmode=disable");
    assert!(!quiet.contains("plain text"), "{quiet}");
}
