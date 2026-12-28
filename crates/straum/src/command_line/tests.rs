//! The tests of `command_line.rs`: the `Command` that each line gives, or
//! its `Usage` error, and the help against the flags of the code.

use super::*;
use crate::testing::{args, server};

/// A command line read with no variable set.
fn command_of(line: &str) -> Result<Command, Usage> {
    command(&args(line), &Environment::default())
}

/// An environment that sets each `(name, value)` pair.
fn with_variables(variables: &[(&str, &str)]) -> Environment {
    let mut set = Environment::default();
    for (name, value) in variables {
        set.variables
            .push(((*name).to_owned(), (*value).to_owned()));
    }
    set
}

fn with_url(url: &str) -> Environment {
    Environment {
        url: Some(url.to_owned()),
        variables: Vec::new(),
    }
}

/// The `Run` of a line that `straum run` takes.
fn run_of(line: &str, environment: &Environment) -> Run {
    match command(&args(line), environment) {
        Ok(Command::Run(run)) => run,
        other => panic!("{line}: {other:?}"),
    }
}

/// The error of a line that Straum refuses.
fn usage_with(line: &str, environment: &Environment) -> String {
    match command(&args(line), environment) {
        Err(Usage::Wrong { error, .. }) => error.to_string(),
        other => panic!("{line}: {other:?}"),
    }
}

fn usage(line: &str) -> String {
    usage_with(line, &Environment::default())
}

fn reload(seconds: u64) -> Replication {
    Replication::Reload {
        every: Duration::from_secs(seconds),
    }
}

/// What `straum run s` gives.
fn default_run() -> Run {
    Run {
        spec: "s".into(),
        listen: LISTEN.into(),
        health_listen: None,
        allow_hosts: Vec::new(),
        replication: Replication::Logical,
        publication: PUBLICATION.into(),
        dsn_file: None,
        limits: LIMITS,
        max_transaction_rows: MAX_TRANSACTION_ROWS,
        max_answer_rows: MAX_ANSWER_ROWS,
        max_memory: None,
        save_dir: None,
    }
}

/// What `straum plan s` gives.
fn default_plan() -> Plan {
    Plan {
        specs: vec!["s".into()],
        publication: PUBLICATION.into(),
        role: None,
        dsn_file: None,
        out: None,
        printed: Printed::Setup {
            replication: Replication::Logical,
        },
    }
}

#[test]
fn reads_run() {
    assert_eq!(command_of("run s"), Ok(Command::Run(default_run())));
    // Straum has no authentication, so it serves only this host by default.
    let listen: std::net::SocketAddr = LISTEN.parse().unwrap();
    assert!(listen.ip().is_loopback());
    let every = "run --dsn-file d --listen 127.0.0.1:9 s --publication p \
                 --health-listen 127.0.0.1:10 --allow-hosts straum:8080,localhost \
                 --max-lag 5 --max-retained-wal 512Mi --max-transaction-rows 2500 \
                 --reload-every 4 --max-memory 2Gi --max-answer-rows 50 \
                 --max-stream-memory 512Mi --max-dim-rows 250000 --save-dir /data";
    assert_eq!(
        command_of(every),
        Ok(Command::Run(Run {
            spec: "s".into(),
            listen: "127.0.0.1:9".into(),
            health_listen: Some("127.0.0.1:10".into()),
            allow_hosts: vec!["straum:8080".into(), "localhost".into()],
            replication: reload(4),
            publication: "p".into(),
            dsn_file: Some("d".into()),
            limits: Limits {
                max_lag: Duration::from_secs(5),
                max_retained_wal: 512 << 20,
                max_stream_memory: 512 << 20,
                max_dim_rows: 250_000,
            },
            max_transaction_rows: 2500,
            max_answer_rows: 50,
            max_memory: Some(2 << 30),
            save_dir: Some("/data".into()),
        }))
    );
}

#[test]
fn reads_check() {
    let check = Check {
        spec: "s".into(),
        replication: Replication::Logical,
        publication: PUBLICATION.into(),
        dsn_file: None,
    };
    assert_eq!(command_of("check s"), Ok(Command::Check(check)));
    let check = Check {
        spec: "s".into(),
        replication: reload(86_400),
        publication: "p".into(),
        dsn_file: Some("d".into()),
    };
    assert_eq!(
        command_of("check --dsn-file d s --publication p --reload-every 86400"),
        Ok(Command::Check(check))
    );
}

/// `--copy` and `--tables` take several specs.
#[test]
fn reads_plan() {
    let several = || vec!["a".to_owned(), "b".to_owned()];
    for (line, plan) in [
        ("plan s", default_plan()),
        (
            "plan --role r s --publication p --dsn-file d --reload-every 60",
            Plan {
                publication: "p".into(),
                role: Some("r".into()),
                dsn_file: Some("d".into()),
                printed: Printed::Setup {
                    replication: reload(60),
                },
                ..default_plan()
            },
        ),
        (
            "plan s --out setup.sql",
            Plan {
                out: Some("setup.sql".into()),
                ..default_plan()
            },
        ),
        (
            "plan a b --tables --out t.txt",
            Plan {
                specs: several(),
                out: Some("t.txt".into()),
                printed: Printed::Tables,
                ..default_plan()
            },
        ),
        (
            "plan a b --copy out",
            Plan {
                specs: several(),
                printed: Printed::Copy {
                    directory: "out".into(),
                },
                ..default_plan()
            },
        ),
    ] {
        assert_eq!(command_of(line), Ok(Command::Plan(plan)), "{line}");
    }
    for mode in ["--tables", "--copy out"] {
        for flag in ["--role", "--publication", "--dsn-file", "--reload-every"] {
            let error = format!("{} and {flag} don't go together", args(mode)[0]);
            assert_eq!(usage(&format!("plan a b {mode} {flag} 60")), error);
        }
    }
}

#[test]
fn reads_the_commands_that_talk_to_a_running_straum() {
    let ask = |url, query: &str, parameters, output| Command::Ask {
        server: server(url),
        query: query.into(),
        parameters: args(parameters),
        output,
    };
    let (text, json) = (Output::Text, Output::Json);
    let there = "http://straum:9";
    for (line, command) in [
        (
            "status",
            Command::Status {
                server: server(URL),
                output: text,
            },
        ),
        (
            "status --json --url http://straum:9",
            Command::Status {
                server: server(there),
                output: json,
            },
        ),
        (
            "views --url=http://straum:9 --json",
            Command::Views {
                server: server(there),
                output: json,
            },
        ),
        (
            "shell",
            Command::Shell {
                server: server(URL),
            },
        ),
        ("ask SELECT", ask(URL, "SELECT", "", text)),
        // Each word after the query is a parameter.
        (
            "ask --url=http://straum:9 SELECT -h --url=x --json -7",
            ask(there, "SELECT", "-h --url=x --json -7", text),
        ),
        ("ask --json -- -x $1 -y", ask(URL, "-x", "$1 -y", json)),
    ] {
        assert_eq!(command_of(line), Ok(command), "{line}");
    }
}

/// After `--`, a word that starts with `-` is a spec. A value starts after
/// the first `=` of its word.
#[test]
fn a_spec_and_a_value_take_any_character() {
    let run = run_of("run --listen=a=b -- -h", &Environment::default());
    assert_eq!((run.spec.as_str(), run.listen.as_str()), ("-h", "a=b"));
}

/// The URL comes from `--url`, then from `STRAUM_URL`, then from the
/// default. The error of a bad URL names its source.
#[test]
fn the_url_is_the_flag_else_straum_url_else_the_default() {
    for (line, variable, url) in [
        (
            "status --url http://flag:1",
            "http://variable:2",
            "http://flag:1",
        ),
        ("status", "http://variable:2", "http://variable:2"),
        ("status", "", URL),
    ] {
        let status = Command::Status {
            server: server(url),
            output: Output::Text,
        };
        assert_eq!(command(&args(line), &with_url(variable)), Ok(status));
    }
    let takes = "takes http://HOST:PORT with a port, not \"localhost:8080\"";
    for (command, query) in [("status", ""), ("views", ""), ("shell", ""), ("ask", " q")] {
        let line = format!("{command} --url localhost:8080{query}");
        assert_eq!(usage(&line), format!("--url {takes}"), "{line}");
        let line = format!("{command}{query}");
        let error = usage_with(&line, &with_url("localhost:8080"));
        assert_eq!(error, format!("STRAUM_URL {takes}"), "{line}");
    }
}

#[test]
fn each_client_command_takes_a_timeout() {
    for (line, seconds) in [
        ("status --timeout 3", 3),
        ("views --timeout 3", 3),
        ("shell --timeout 3", 3),
        ("ask --timeout 86400 SELECT", 86_400),
        ("status", 10),
    ] {
        let (Command::Status { server, .. }
        | Command::Views { server, .. }
        | Command::Ask { server, .. }
        | Command::Shell { server }) = command_of(line).unwrap()
        else {
            panic!("{line}");
        };
        assert_eq!(server.timeout, Duration::from_secs(seconds), "{line}");
    }
}

/// Each flag of `straum run`, a value, and a different value.
const RUN_VALUES: [(&str, &str, &str); 14] = [
    ("--listen", "0.0.0.0:8080", "127.0.0.1:9"),
    ("--health-listen", "0.0.0.0:8081", "127.0.0.1:10"),
    ("--allow-hosts", "straum:8080,localhost:8080", "straum"),
    ("--reload-every", "10", "20"),
    ("--publication", "p", "q"),
    ("--dsn-file", "/run/secrets/dsn", "d"),
    ("--max-lag", "5", "6"),
    ("--max-retained-wal", "512Mi", "8589934592"),
    ("--max-transaction-rows", "2500", "7"),
    ("--max-answer-rows", "50", "8"),
    ("--max-stream-memory", "512Mi", "3Gi"),
    ("--max-dim-rows", "250000", "7"),
    ("--max-memory", "2Gi", "4Ki"),
    ("--save-dir", "/data", "/other"),
];

/// `--max-lag` is `STRAUM_MAX_LAG`. The variable gives the value that the
/// flag gives. A flag on the line wins, and an empty variable is not set.
#[test]
fn each_run_flag_reads_its_variable() {
    let mut flags = RUN_VALUES.map(|(flag, ..)| flag);
    let mut taken = Name::Run.flags().to_vec();
    flags.sort_unstable();
    taken.sort_unstable();
    assert_eq!(taken, flags);
    for (flag, value, other) in RUN_VALUES {
        let name = flag.trim_start_matches("--").replace('-', "_");
        let variable = format!("STRAUM_{}", name.to_uppercase());
        // `--save-dir` needs the reload mode.
        let line = if flag == SAVE_DIR_FLAG {
            "run s --reload-every 10"
        } else {
            "run s"
        };
        let none = Environment::default();
        let flagged = format!("{line} {flag} {value}");
        let run = run_of(&flagged, &none);
        assert_ne!(run, run_of(line, &none), "{flag}");
        let set = |value| with_variables(&[(variable.as_str(), value)]);
        assert_eq!(run_of(line, &set(value)), run, "{variable}");
        assert_eq!(run_of(&flagged, &set(other)), run, "{variable}");
        assert_eq!(run_of(line, &set("")), run_of(line, &none), "{variable}");
    }
}

#[test]
fn a_bad_variable_is_a_usage_error_that_names_it() {
    let set = with_variables(&[("STRAUM_MAX_MEMORY", "4XB")]);
    assert_eq!(
        command(&args("run s"), &set).unwrap_err().to_string(),
        "straum: STRAUM_MAX_MEMORY takes bytes above 0, as 4294967296 or 4Gi, \
         not \"4XB\"\ntry: straum run --help"
    );
    // Straum does not read a variable when the line has its flag.
    assert_eq!(
        run_of("run s --max-memory 1Gi", &set).max_memory,
        Some(1 << 30)
    );
}

/// Kubernetes sets `STRAUM_PORT` in a pod, so an unknown name is no error.
/// Only `straum run` reads the variables of its flags.
#[test]
fn other_variables_are_ignored() {
    let set = with_variables(&[("STRAUM_PORT", "tcp://10.0.0.1:8080"), ("MAX_MEMORY", "x")]);
    assert_eq!(run_of("run s", &set), default_run());
    let set = with_variables(&[("STRAUM_RELOAD_EVERY", "10"), ("STRAUM_DSN_FILE", "d")]);
    for line in ["plan s", "check s"] {
        assert_eq!(command(&args(line), &set), command_of(line), "{line}");
    }
}

/// The logical stream saves nothing. It refuses `--save-dir` and ignores
/// the variable, so one set of variables serves both modes.
#[test]
fn the_save_directory_applies_only_to_the_reload_mode() {
    let set = with_variables(&[("STRAUM_SAVE_DIR", "/data")]);
    assert_eq!(run_of("run s", &set), default_run());
    assert_eq!(
        usage("run s --save-dir /data"),
        "--save-dir takes --reload-every: the logical stream saves nothing"
    );
}

/// The lag grows until the next reload, so `--max-lag` is longer than the
/// interval. Its default is 30.
#[test]
fn max_lag_is_longer_than_reload_every() {
    let within = "--max-lag must be longer than --reload-every";
    assert_eq!(usage("run s --reload-every 10 --max-lag 10"), within);
    assert_eq!(usage("run s --reload-every 30"), within);
    for line in [
        "run s --reload-every 10 --max-lag 11",
        "run s --reload-every 29",
        "run s --max-lag 2",
    ] {
        assert!(command_of(line).is_ok(), "{line}");
    }
}

#[test]
fn a_flag_says_what_it_takes() {
    const BYTES: &str = "bytes above 0, as 4294967296 or 4Gi";
    const MEMORY: &str = "bytes above 0, as 1073741824 or 1Gi";
    const ROWS: &str = "a count of rows above 0";
    const DAY: &str = "whole seconds from 1 to 86400";
    const HOSTS: &str = "names with their port, as localhost:8080,127.0.0.1:8080";
    let days = ["0", "-1", "1.5", "10s", "86401", "18446744073709551615"];
    let sizes = ["0", "0Gi", "4GB", "4gi", "Gi", "16777216Ti", "-1"];
    let rows = ["0", "-1", "1.5", "10k", "1Ki"];
    let hosts = ["a:8080,", ",x", "a:x", ":8080", "http://straum:8080"];
    for (line, takes, refused) in [
        (
            "run s --max-lag",
            "whole seconds of 2 or more",
            &["0", "1", "30s"][..],
        ),
        ("run s --reload-every", DAY, &days),
        ("status --timeout", DAY, &days),
        ("run s --max-retained-wal", BYTES, &sizes),
        ("run s --max-memory", BYTES, &sizes),
        ("run s --max-stream-memory", MEMORY, &sizes),
        ("run s --max-transaction-rows", ROWS, &rows),
        ("run s --max-answer-rows", ROWS, &rows),
        ("run s --max-dim-rows", ROWS, &rows),
        ("run s --allow-hosts", HOSTS, &hosts),
    ] {
        let flag = line.split(' ').next_back().unwrap();
        for value in refused {
            let error = format!("{flag} takes {takes}, not {value:?}");
            assert_eq!(usage(&format!("{line} {value}")), error);
        }
    }
}

#[test]
fn reads_sizes() {
    for (text, expected) in [
        ("1", 1),
        ("4294967296", 4_294_967_296),
        ("1Ki", 1_024),
        ("3Mi", 3_145_728),
        ("4Gi", 4_294_967_296),
        ("2Ti", 2_199_023_255_552),
        ("16777215Ti", 18_446_742_974_197_923_840),
    ] {
        assert_eq!(bytes(text), Some(expected), "{text}");
    }
}

#[test]
fn reads_calls_for_help_and_the_version() {
    for (line, command) in [
        ("help", Command::Help(None)),
        ("--help", Command::Help(None)),
        ("-h", Command::Help(None)),
        ("version", Command::Version),
        ("--version", Command::Version),
        ("-V", Command::Version),
        ("help shell", Command::Help(Some(Name::Shell))),
        ("run s -h", Command::Help(Some(Name::Run))),
        ("plan --help", Command::Help(Some(Name::Plan))),
        ("status -h --url", Command::Help(Some(Name::Status))),
        ("ask --url u -h SELECT", Command::Help(Some(Name::Ask))),
    ] {
        assert_eq!(command_of(line), Ok(command), "{line}");
    }
}

/// The help of each command names the flags that it takes, and no other.
/// The command refuses each other flag.
#[test]
fn help_names_every_flag() {
    let flags_of = |name: Name| [name.flags(), name.switches()].concat();
    for name in Name::ALL {
        let (text, word) = (name.help(), name.as_str());
        assert!(text.starts_with(&format!("usage: straum {word}")), "{word}");
        assert!(HELP.contains(&format!("\n  {word} ")), "{word}");
        let taken = flags_of(name);
        for flag in Name::ALL.into_iter().flat_map(flags_of) {
            let named = text.contains(&format!("  {flag} "));
            assert_eq!(named, taken.contains(&flag), "{word} {flag}");
            if !named {
                let error = format!("straum {word} takes no {flag:?}");
                assert_eq!(usage(&format!("{word} {flag}")), error);
            }
        }
    }
}

/// Each default in the help is the default of the code.
#[test]
fn help_names_each_default() {
    let run = Name::Run.help();
    for default in [
        format!("({LISTEN})"),
        format!("({PUBLICATION})"),
        format!("({})", LIMITS.max_lag.as_secs()),
        format!("({}Gi;", LIMITS.max_retained_wal >> 30),
        format!("({MAX_TRANSACTION_ROWS})"),
        format!("({MAX_ANSWER_ROWS})"),
        format!("({MAX_DIM_ROWS})"),
        format!("({}Gi)", MAX_STREAM_MEMORY >> 30),
        "(off;".to_owned(),
    ] {
        assert!(run.contains(&default), "run {default}");
    }
    let plan = Name::Plan.help();
    assert!(plan.contains(&format!("({PUBLICATION})")));
    assert!(plan.contains(&format!("else {ROLE})")));
    assert!(Name::Check.help().contains(&format!("({PUBLICATION})")));
    for name in [Name::Status, Name::Views, Name::Ask, Name::Shell] {
        let default = format!("({URL_VARIABLE}, else {URL})");
        assert!(name.help().contains(&default), "{name:?}");
        let timeout = format!("part of the reply ({})", TIMEOUT.as_secs());
        assert!(name.help().contains(&timeout), "{name:?}");
    }
}

#[test]
fn failures_say_what_to_try() {
    assert_eq!(command(&[], &Environment::default()), Err(Usage::NoCommand));
    assert_eq!(Usage::NoCommand.to_string(), HELP.trim_end());
    for (line, printed) in [
        (
            "serve",
            "straum: unknown command \"serve\"\ntry: straum help",
        ),
        (
            "run",
            "straum: straum run needs a spec\ntry: straum run --help",
        ),
    ] {
        assert_eq!(command_of(line).unwrap_err().to_string(), printed);
    }
}

#[test]
fn command_errors() {
    for (line, error) in [
        ("stauts", "unknown command \"stauts\"; did you mean status?"),
        ("help vews", "unknown command \"vews\"; did you mean views?"),
        (
            "verison",
            "unknown command \"verison\"; did you mean version?",
        ),
        ("help --spec", "unknown command \"--spec\""),
        ("help run plan", "straum help takes one command"),
        ("version run", "straum version takes nothing"),
        ("run -spec.sql", "straum run takes no \"-spec.sql\""),
        ("run --spec=s", "straum run takes no \"--spec\""),
        (
            "ask --ulr=x SELECT",
            "straum ask takes no \"--ulr\"; did you mean --url?",
        ),
        (
            "status --jsno",
            "straum status takes no \"--jsno\"; did you mean --json?",
        ),
        ("shell now", "straum shell takes no \"now\""),
        ("run a b", "straum run takes one spec"),
        ("check a b", "straum check takes one spec"),
        (
            "plan a b",
            "straum plan takes one spec; --copy and --tables take several",
        ),
        ("plan --role r", "straum plan needs a spec"),
        ("check", "straum check needs a spec"),
        ("ask --url u", "straum ask needs a query"),
        ("ask --", "straum ask needs a query"),
        (
            "plan s --copy d --tables",
            "--copy and --tables don't go together",
        ),
        (
            "plan s --copy d --out f",
            "--copy and --out don't go together",
        ),
        ("plan s --copy", "--copy needs a value"),
        ("status --url=", "--url needs a value"),
        ("status --url=a --url b", "--url given twice"),
        ("status --json --json", "--json given twice"),
        ("status --json=yes", "--json takes no value"),
    ] {
        assert_eq!(usage(line), error, "{line}");
    }
}
