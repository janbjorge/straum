//! The tests of the driver that need no server. A test that reads the
//! environment runs this binary again, alone, with the variables it
//! chooses and a home directory of its own.

use std::fs;
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Command;
use std::thread;

use super::*;

/// The variables of libpq's that these tests give values of their own.
const OVERRIDDEN: [&str; 7] = [
    "PGHOST",
    "PGPORT",
    "PGUSER",
    "PGDATABASE",
    "PGPASSWORD",
    "PGPASSFILE",
    "PGSSLMODE",
];

/// Set in a run of this binary that a test of its own starts, with the
/// environment that the test chose.
const CHILD: &str = "STRAUM_LIBPQ_TEST_CHILD";

/// The keys that these tests give for each variable in [`OVERRIDDEN`]:
/// nothing reaches a server, and no file of the tester's is read. The
/// empty password still makes libpq look in the password file.
const EXPLICIT: &str = "host=127.0.0.1 port=1 user=straum dbname=straum password='' \
                        passfile=/nonexistent sslmode=disable";

/// Fails at once, naming the variable, when the environment sets a
/// variable that libpq reads and that these tests do not override.
fn environment_is_overridden() {
    if std::env::var_os(CHILD).is_some() {
        return;
    }
    for name in environment_variables() {
        assert!(
            std::env::var_os(&name).is_none() || OVERRIDDEN.contains(&name.as_str()),
            "{name} is set, and these tests do not override it; unset it"
        );
    }
}

/// [`EXPLICIT`] with `keys` after it, once the environment is checked.
fn explicit(keys: &str) -> Conninfo {
    environment_is_overridden();
    Conninfo::parse(&format!("{EXPLICIT} {keys}")).unwrap()
}

/// A directory of a test's own in the temp directory, removed when
/// dropped.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Scratch {
        let path = std::env::temp_dir().join(format!("straum-libpq-{}-{name}", std::process::id()));
        fs::create_dir_all(&path).unwrap();
        Scratch(path)
    }

    /// Writes `text` to the file `name` with the permissions `mode`.
    fn file(&self, name: &str, text: &str, mode: u32) -> String {
        let path = self.0.join(name);
        fs::write(&path, text).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
        path.to_str().unwrap().to_owned()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A run of `test` alone in this binary, with no variable that starts
/// with PG but `variables`, and `home` as its home directory.
fn run_alone(test: &str, home: &Scratch, variables: &[(&str, &str)]) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command.args(["--exact", test]).env("HOME", &home.0);
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("PG") {
            command.env_remove(name);
        }
    }
    command.envs(variables.iter().copied());
    command
}

/// Runs `test` alone as [`run_alone`] does, and fails unless it passed.
fn passes_alone(test: &str, home: &Scratch, variables: &[(&str, &str)]) {
    let output = run_alone(test, home, variables).output().unwrap();
    let printed = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{variables:?}: {printed}");
    assert!(printed.contains("1 passed"), "{variables:?}: {printed}");
}

/// libpq's variables are those of its keys and the few it reads apart
/// from them; a variable of the server's is none of them. Each starts
/// with PG, so a test that removes those removes them all.
#[test]
fn libpq_names_its_variables() {
    let variables = environment_variables();
    for read in [
        "PGHOST",
        "PGSERVICE",
        "PGSSLCERT",
        "PGSERVICEFILE",
        "PGTZ",
        "PGREQUIRESSL",
    ] {
        assert!(variables.iter().any(|name| name == read), "{read}");
    }
    assert!(!variables.iter().any(|name| name == "PGDATA"));
    for name in &variables {
        assert!(name.starts_with("PG"), "{name}");
    }
}

/// Run alone, passes when the environment sets no variable of libpq's
/// that these tests do not override. A test starts it with others.
#[test]
fn the_environment_is_the_tests_own() {
    environment_is_overridden();
}

/// A variable that libpq does not read, as PGDATA, leaves the tests
/// alone. One that it reads and these tests do not override, as
/// PGSERVICE, stops them, naming it.
#[test]
fn only_libpqs_variables_stop_the_tests() {
    let home = Scratch::new("stop");
    let test = "tests::the_environment_is_the_tests_own";
    passes_alone(test, &home, &[("PGDATA", "/nonexistent")]);
    let output = run_alone(test, &home, &[("PGSERVICE", "nonexistent")])
        .output()
        .unwrap();
    let printed = String::from_utf8_lossy(&output.stdout);
    assert!(!output.status.success(), "{printed}");
    assert!(printed.contains("PGSERVICE is set"), "{printed}");
}

#[test]
fn libpq_text_reads_as_one_line() {
    let text = "connection to server at \"h\", port 1 failed: Connection refused\n\
                \tIs the server running on that host?\n";
    assert_eq!(
        one_line(text),
        "connection to server at \"h\", port 1 failed: Connection refused \
         Is the server running on that host?"
    );
    assert_eq!(one_line("\n\t\n"), "");
    // One space after a label of libpq's; two elsewhere stay two.
    let refused = "connection to server at \"h\", port 1 failed: FATAL:  no entry\n\
                   DETAIL:  a:  b\n";
    assert_eq!(
        one_line(refused),
        "connection to server at \"h\", port 1 failed: FATAL: no entry DETAIL: a:  b"
    );
}

#[test]
fn each_error_says_what_stopped() {
    let cases = [
        (
            Error::Server {
                code: "42P01".into(),
                message: "relation \"x\" does not exist".into(),
            },
            "relation \"x\" does not exist (42P01)",
        ),
        (Error::Libpq("timeout expired".into()), "timeout expired"),
        (
            Error::TimedOut,
            "the server sent nothing within the read timeout",
        ),
        (Error::CopyEnded, "the server ended the copy"),
    ];
    for (error, said) in cases {
        assert_eq!(error.to_string(), said);
    }
}

#[test]
fn only_the_lock_timeout_sqlstate_is_a_lock_timeout() {
    let server = |code: &str| Error::Server {
        code: code.to_owned(),
        message: "x".to_owned(),
    };
    assert!(server("55P03").is_lock_timeout());
    assert!(!server("57014").is_lock_timeout());
    assert!(!Error::TimedOut.is_lock_timeout());
    assert!(!Error::Libpq("55P03".to_owned()).is_lock_timeout());
}

/// libpq takes a URL, `key=value` pairs, quotes, several hosts, a Unix
/// socket, a service and the empty string, which leaves each key to it.
/// `Debug` shows no part of the string.
#[test]
fn a_connection_string_is_what_psql_takes() {
    for text in [
        "postgres://u:secret@db.example:6543/app?sslmode=verify-full&sslrootcert=system",
        "postgresql://u@[::1]/app",
        "postgres://%2Fvar%2Frun%2Fpostgresql/app",
        "host=db1.example,db2.example port=5432,5433 user=u password='se cret' dbname=app",
        "host=/var/run/postgresql dbname=app",
        "hostaddr=127.0.0.1 service=reader connect_timeout=3 options='-c work_mem=7MB'",
        "",
    ] {
        let parsed = Conninfo::parse(text).unwrap();
        assert_eq!(format!("{parsed:?}"), "Conninfo(..)");
    }
}

/// A string that libpq refuses fails with libpq's words, up to the first
/// part of the string, which may be a password. Each of its messages
/// keeps no part of the string.
#[test]
fn a_refused_string_never_shows_its_parts() {
    let cases = [
        ("host=db password=my s3cret", "missing \"=\" after \"...\""),
        ("host=db s3cret=x", "invalid connection option \"...\""),
        (
            "host=db password='s3cret",
            "unterminated quoted string in connection info string",
        ),
        (
            "postgres://u:s3cret@[::1/app",
            "end of string reached when looking for matching \"]\" in IPv6 host address \
             in URI: \"...\"",
        ),
        (
            "postgres://u:s3cret@db/app?sslmode",
            "missing key/value separator \"=\" in URI query parameter: \"...\"",
        ),
        (
            "postgres://u:s3cret@db/app?s3cret=x",
            "invalid URI query parameter: \"...\"",
        ),
        (
            "postgres://u:s3cret%zz@db/app",
            "invalid percent-encoded token: \"...\"",
        ),
        ("host=a\0b", "a connection key or value holds a NUL byte"),
    ];
    for (text, said) in cases {
        let error = Conninfo::parse(text).unwrap_err();
        assert_eq!(error, Error::Libpq(said.to_owned()), "{text}");
    }
    // A first quote that is the string's, and a message with no quote.
    assert_eq!(
        without_the_string("unexpected character \"s\" at 9: \"u:s3cret\""),
        "unexpected character \"...\""
    );
    assert_eq!(without_the_string("out of memory"), "out of memory");
    assert_eq!(without_the_string("a \"=\" b"), "a \"=\" b");
}

/// The keys of the string come first; libpq fills the rest. A password
/// file that only its owner may read gives the password; one that others
/// may read is passed over, as libpq warns.
#[test]
fn resolve_reads_the_string_then_the_password_file() {
    let scratch = Scratch::new("resolve");
    let line = "127.0.0.1:1:straum:reader:from-the-file\n";
    let passfile = scratch.file("pgpass", line, 0o600);
    let keys =
        format!("user=reader passfile={passfile} options='-c work_mem=7MB' connect_timeout=3");
    let resolved = explicit(&keys).resolve().unwrap();
    assert_eq!(resolved.user, "reader");
    assert_eq!(resolved.password.as_deref(), Some("from-the-file"));
    assert_eq!(resolved.options.as_deref(), Some("-c work_mem=7MB"));
    assert_eq!(resolved.connect_timeout.as_deref(), Some("3"));
    let given = explicit(&format!("{keys} password=given"));
    assert_eq!(given.resolve().unwrap().password.as_deref(), Some("given"));
    let open = scratch.file("pgpass", line, 0o644);
    let passed_over = explicit(&format!("user=reader passfile={open}"));
    let resolved = passed_over.resolve().unwrap();
    assert_eq!(resolved.password, None);
    assert_eq!(resolved.options, None);
    assert_eq!(resolved.connect_timeout, None);
}

/// Keys that `with` adds win over the keys of the string, at a resolve
/// and at a connection. The string without them stays as it was. A key
/// with a NUL byte fails the connection before it reaches any server.
#[test]
fn keys_added_win_over_the_string() {
    let info = explicit("password=old connect_timeout=3");
    let with = info.with(&[("password", "new"), ("connect_timeout", "4")]);
    let resolved = with.resolve().unwrap();
    assert_eq!(resolved.password.as_deref(), Some("new"));
    assert_eq!(resolved.connect_timeout.as_deref(), Some("4"));
    assert_eq!(format!("{with:?}"), "Conninfo(..)");
    let resolved = info.resolve().unwrap();
    assert_eq!(resolved.password.as_deref(), Some("old"));
    assert_eq!(resolved.connect_timeout.as_deref(), Some("3"));
    let refused = info.with(&[("sslmode", "sometimes")]);
    let error = Error::Libpq("invalid sslmode value: \"sometimes\"".into());
    assert_eq!(connect(&refused).err(), Some(error));
    let error = Error::Libpq("a connection key or value holds a NUL byte".into());
    assert_eq!(connect(&info.with(&[("a\0b", "")])).err(), Some(error));
}

/// A value that libpq refuses fails the resolve as it fails a
/// connection, in libpq's words.
#[test]
fn resolve_refuses_what_a_connection_refuses() {
    let refused = explicit("sslmode=sometimes");
    let error = Error::Libpq("invalid sslmode value: \"sometimes\"".into());
    assert_eq!(refused.resolve().err(), Some(error));
    let hosts = explicit("host=a,b port=1,2,3");
    let error = Error::Libpq("could not match 3 port numbers to 2 hosts".into());
    assert_eq!(hosts.resolve().err(), Some(error));
}

/// A resolve opens no connection: the server it names sees none. A
/// connection with the same string does reach that server.
#[test]
fn resolve_opens_no_connection() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let info = explicit(&format!("port={port} password=p"));
    let resolved = info.resolve().unwrap();
    assert_eq!(resolved.password.as_deref(), Some("p"));
    let error = listener.accept().unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
    listener.set_nonblocking(false).unwrap();
    let server = thread::spawn(move || drop(listener.accept().unwrap()));
    assert!(connect(&info).is_err());
    server.join().unwrap();
}

/// The resolve takes each key that the string leaves out from libpq's
/// variables, and the user from the system. A test starts this one with
/// the variables set and unset.
#[test]
fn resolve_follows_the_environment() {
    environment_is_overridden();
    let variable = |name: &str| std::env::var(name).ok().filter(|text| !text.is_empty());
    let resolved = Conninfo::parse("passfile=/nonexistent")
        .unwrap()
        .resolve()
        .unwrap();
    assert_eq!(resolved.connect_timeout, variable("PGCONNECT_TIMEOUT"));
    assert_eq!(resolved.options, variable("PGOPTIONS"));
    assert_eq!(resolved.password, variable("PGPASSWORD"));
    if let Some(user) = variable("PGUSER") {
        assert_eq!(resolved.user, user);
    }
    assert_ne!(resolved.user, "");
}

/// A run of [`resolve_follows_the_environment`] with libpq's variables
/// set, and one with none.
#[test]
fn the_environment_reaches_the_resolve() {
    let home = Scratch::new("environment");
    let set = [
        (CHILD, "1"),
        ("PGCONNECT_TIMEOUT", "7"),
        ("PGOPTIONS", "-c work_mem=7MB"),
        ("PGPASSWORD", "from-the-environment"),
        ("PGUSER", "reader"),
    ];
    let test = "tests::resolve_follows_the_environment";
    passes_alone(test, &home, &set);
    passes_alone(test, &home, &set[..1]);
}

/// A TCP host that is not a loopback address can fall back to plain text
/// with `prefer` and `allow`.
#[test]
fn plain_text_fallback_for_a_remote_host() {
    assert!(can_fall_back_to_plain_text("prefer", "db.example"));
    assert!(can_fall_back_to_plain_text("allow", "10.0.0.5"));
    assert!(can_fall_back_to_plain_text(
        "prefer",
        "/run/postgresql,@straum,db.example"
    ));
}

/// A stricter or explicit mode, a loopback host and a Unix socket, also an
/// abstract one, get no warning.
#[test]
fn no_plain_text_fallback_otherwise() {
    for mode in ["disable", "require", "verify-ca", "verify-full"] {
        assert!(!can_fall_back_to_plain_text(mode, "db.example"));
    }
    for host in [
        "localhost",
        "127.0.0.1",
        "::1",
        "/var/run/postgresql",
        "@straum",
        "",
    ] {
        assert!(!can_fall_back_to_plain_text("prefer", host));
    }
}

/// The resolve gives the `sslmode` and the hosts, and `hostaddr` wins.
#[test]
fn resolve_gives_sslmode_and_hosts() {
    let resolved = explicit("host=db.example hostaddr=127.0.0.1 sslmode=prefer")
        .resolve()
        .unwrap();
    assert_eq!(resolved.sslmode.as_deref(), Some("prefer"));
    assert_eq!(resolved.hosts.as_deref(), Some("127.0.0.1"));
}
