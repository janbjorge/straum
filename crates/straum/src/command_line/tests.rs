//! The tests of `command_line.rs`: each command line read into the
//! `Command` it names or the `Usage` error it is, and the help checked
//! against the flags and defaults the code takes.

use std::time::Instant;

use super::*;
use crate::testing::{args, server};

/// A command line read with no `STRAUM_URL` set.
fn command_of(args: &[String]) -> Result<Command, Usage> {
    command(args, &Environment::default())
}

fn with_url(url: &str) -> Environment {
    Environment {
        url: Some(url.to_owned()),
        variables: Vec::new(),
    }
}

/// An environment that sets each `(name, value)` pair and no `STRAUM_URL`.
fn with_variables(variables: &[(&str, &str)]) -> Environment {
    let mut set = Vec::new();
    for (name, value) in variables {
        set.push(((*name).to_owned(), (*value).to_owned()));
    }
    Environment {
        url: None,
        variables: set,
    }
}

/// The variable that `straum run` reads for `flag`, by the rule and not
/// by the table in the code: `--max-lag` is `STRAUM_MAX_LAG`.
fn variable_of(flag: &str) -> String {
    let name = flag.trim_start_matches("--").to_uppercase();
    format!("STRAUM_{}", name.replace('-', "_"))
}

/// Each flag of `straum run`, a value for it, and a different value. The
/// line has `--wal physical`, so that `--max-page-memory` applies.
const RUN_VALUES: [(&str, &str, &str); 16] = [
    ("--listen", "0.0.0.0:8080", "127.0.0.1:9"),
    ("--health-listen", "0.0.0.0:8081", "127.0.0.1:10"),
    ("--allow-hosts", "straum:8080,localhost:8080", "straum"),
    ("--wal", "physical", "logical"),
    ("--reload-every", "10", "20"),
    ("--publication", "p", "q"),
    ("--dsn-file", "/run/secrets/dsn", "d"),
    ("--max-lag", "5", "6"),
    ("--max-retained-wal", "512Mi", "8589934592"),
    ("--max-transaction-rows", "2500", "7"),
    ("--max-answer-rows", "50", "8"),
    ("--max-page-memory", "256Mi", "2Gi"),
    ("--max-stream-memory", "512Mi", "3Gi"),
    ("--max-memory", "2Gi", "4Ki"),
    ("--save-dir", "/data", "/other"),
    ("--save-every", "60", "120"),
];

/// `run s`, with `flag` and its value, and with `--wal physical` unless
/// `flag` is `--wal` or `--reload-every`.
fn run_line(flag: Option<(&str, &str)>) -> Vec<String> {
    let mut line = args("run s");
    if !flag.is_some_and(|(flag, _)| [WAL_FLAG, RELOAD_EVERY_FLAG].contains(&flag)) {
        line.extend(args("--wal physical"));
    }
    if let Some((flag, value)) = flag {
        line.push(flag.to_owned());
        line.push(value.to_owned());
    }
    line
}

fn usage_with(line: &str, environment: &Environment) -> String {
    match command(&args(line), environment) {
        Err(Usage::Wrong { error, .. }) => error.to_string(),
        other => panic!("{line}: {other:?}"),
    }
}

/// Each flag of `straum run` has a variable. The variable sets the
/// value that the flag sets, so the two lines give the same `Run`.
#[test]
fn each_run_flag_reads_its_variable() {
    let mut flags: Vec<&str> = RUN_VALUES.iter().map(|(flag, ..)| *flag).collect();
    let mut taken = Name::Run.flags().to_vec();
    flags.sort_unstable();
    taken.sort_unstable();
    assert_eq!(flags, taken, "a run flag has no case here");
    for (flag, value, _) in RUN_VALUES {
        let variable = variable_of(flag);
        let set = with_variables(&[(variable.as_str(), value)]);
        let line = run_line(Some((flag, value)));
        // The same line without the flag and its value.
        let read = command(&line[..line.len() - 2], &set);
        let flagged = command_of(&line);
        assert!(flagged.is_ok(), "{flag}: {flagged:?}");
        assert_eq!(read, flagged, "{variable}={value}");
    }
    assert!(Name::Run.help().contains(&variable_of(MAX_LAG_FLAG)));
}

/// A flag on the line wins over its variable, and Straum does not check
/// the variable then.
#[test]
fn a_flag_wins_over_its_variable() {
    for (flag, value, other) in RUN_VALUES {
        let variable = variable_of(flag);
        let set = with_variables(&[(variable.as_str(), other)]);
        let line = run_line(Some((flag, value)));
        assert_eq!(command(&line, &set), command_of(&line), "{variable}");
    }
    let set = with_variables(&[("STRAUM_MAX_MEMORY", "4XB")]);
    let line = args("run s --wal logical --max-memory 1Gi");
    let Ok(Command::Run(run)) = command(&line, &set) else {
        panic!("{line:?}");
    };
    assert_eq!(run.max_memory, Some(1 << 30));
}

/// A bad value in a variable is a usage error, as on the line, and the
/// error names the variable.
#[test]
fn a_bad_variable_is_a_usage_error_that_names_it() {
    let cases = [
        (
            "STRAUM_MAX_MEMORY",
            "4XB",
            "STRAUM_MAX_MEMORY takes bytes above 0, as 4294967296 or 4Gi, not \"4XB\"",
        ),
        (
            "STRAUM_MAX_RETAINED_WAL",
            "0",
            "STRAUM_MAX_RETAINED_WAL takes bytes above 0, as 4294967296 or 4Gi, not \"0\"",
        ),
        (
            "STRAUM_MAX_STREAM_MEMORY",
            "1G",
            "STRAUM_MAX_STREAM_MEMORY takes bytes above 0, as 1073741824 or 1Gi, not \"1G\"",
        ),
        (
            "STRAUM_MAX_PAGE_MEMORY",
            "lots",
            "STRAUM_MAX_PAGE_MEMORY takes bytes above 0, as 1073741824 or 1Gi, not \"lots\"",
        ),
        (
            "STRAUM_MAX_LAG",
            "30s",
            "STRAUM_MAX_LAG takes whole seconds of 2 or more, not \"30s\"",
        ),
        (
            "STRAUM_MAX_TRANSACTION_ROWS",
            "10k",
            "STRAUM_MAX_TRANSACTION_ROWS takes a count of rows above 0, not \"10k\"",
        ),
        (
            "STRAUM_MAX_ANSWER_ROWS",
            "-1",
            "STRAUM_MAX_ANSWER_ROWS takes a count of rows above 0, not \"-1\"",
        ),
        (
            "STRAUM_ALLOW_HOSTS",
            "localhost:8080,",
            "STRAUM_ALLOW_HOSTS takes names with their port, as \
             localhost:8080,127.0.0.1:8080, not \"localhost:8080,\"",
        ),
        (
            "STRAUM_WAL",
            "both",
            "STRAUM_WAL takes logical or physical, not \"both\"",
        ),
    ];
    for (variable, value, error) in cases {
        let set = with_variables(&[(variable, value)]);
        let line = if variable == "STRAUM_WAL" {
            "run s"
        } else {
            "run s --wal physical"
        };
        assert_eq!(usage_with(line, &set), error, "{variable}");
    }
    let set = with_variables(&[("STRAUM_MAX_MEMORY", "4XB")]);
    let usage = command(&args("run s --wal logical"), &set).unwrap_err();
    assert_eq!(
        usage.to_string(),
        "straum: STRAUM_MAX_MEMORY takes bytes above 0, as 4294967296 or 4Gi, \
         not \"4XB\"\ntry: straum run --help"
    );
}

/// An empty variable is unset, as an empty `STRAUM_URL` is: an
/// orchestrator often writes a variable that has no value.
#[test]
fn an_empty_variable_is_unset() {
    let mut empty = Vec::new();
    for (flag, ..) in RUN_VALUES {
        empty.push(variable_of(flag));
    }
    let mut pairs = Vec::new();
    for variable in &empty {
        pairs.push((variable.as_str(), ""));
    }
    let set = with_variables(&pairs);
    let line = args("run s --wal logical");
    assert_eq!(command(&line, &set), command_of(&line));
    assert_eq!(
        usage_with("run s", &set),
        "straum run needs --wal logical, --wal physical or --reload-every"
    );
}

/// `STRAUM_MAX_PAGE_MEMORY` applies only with `--wal physical`. With
/// `--wal logical` Straum ignores it and does not check it, so that one
/// set of variables can serve both WALs. The flag is still refused.
#[test]
fn the_page_memory_variable_applies_only_to_the_physical_wal() {
    for value in ["1Gi", "lots"] {
        let set = with_variables(&[("STRAUM_MAX_PAGE_MEMORY", value)]);
        let line = args("run s --wal logical");
        assert_eq!(command(&line, &set), command_of(&line), "{value}");
    }
    let set = with_variables(&[("STRAUM_MAX_PAGE_MEMORY", "256Mi")]);
    let Ok(Command::Run(run)) = command(&args("run s --wal physical"), &set) else {
        panic!("physical");
    };
    let page = Replication::Physical {
        max_page_memory: 256 << 20,
    };
    assert_eq!(run.replication, page);
    let logical = with_variables(&[("STRAUM_WAL", "logical")]);
    assert_eq!(
        usage_with("run s --max-page-memory 1Gi", &logical),
        "--max-page-memory takes --wal physical"
    );
    let physical = with_variables(&[("STRAUM_WAL", "physical")]);
    let line = args("run s --max-page-memory 256Mi");
    let Ok(Command::Run(run)) = command(&line, &physical) else {
        panic!("{line:?}");
    };
    assert_eq!(run.replication, page);
}

/// `--save-dir` applies only with `--wal physical`, as the logical stream
/// cannot resume. Its variable with `--wal logical` is ignored, so one
/// set of variables serves both WALs.
#[test]
fn the_save_directory_applies_only_to_the_physical_wal() {
    let set = with_variables(&[("STRAUM_SAVE_DIR", "/data")]);
    let Ok(Command::Run(run)) = command(&args("run s --wal logical"), &set) else {
        panic!("logical");
    };
    assert_eq!(run.save_dir, None);
    let Ok(Command::Run(run)) = command(&args("run s --wal physical"), &set) else {
        panic!("physical");
    };
    assert_eq!(run.save_dir.as_deref(), Some("/data"));
    assert_eq!(
        usage_with(
            "run s --wal logical --save-dir /data",
            &Environment::default()
        ),
        "--save-dir takes --wal physical or --reload-every: the logical stream cannot resume"
    );
    assert_eq!(
        usage_with(
            "run s --wal physical --save-every 0",
            &Environment::default()
        ),
        "--save-every takes whole seconds above 0, not \"0\""
    );
}

/// Straum reads only the variables of the run flags. Kubernetes puts
/// `STRAUM_PORT` and more in the environment of a pod, and the tests
/// read `STRAUM_TEST_*`, so a different name is not an error.
#[test]
fn other_straum_variables_are_ignored() {
    let set = with_variables(&[
        ("STRAUM_MAX_MEMOREY", "lots"),
        ("STRAUM_PORT", "tcp://10.0.0.1:8080"),
        ("STRAUM_SERVICE_HOST", "10.0.0.1"),
        ("STRAUM_TEST_POSTGRES", "18"),
        ("STRAUM_max_memory", "lots"),
        ("MAX_MEMORY", "lots"),
    ]);
    let line = args("run s --wal logical");
    assert_eq!(command(&line, &set), command_of(&line));
}

/// Only `straum run` reads the variables of its flags.
#[test]
fn plan_and_check_do_not_read_the_run_variables() {
    let set = with_variables(&[
        ("STRAUM_WAL", "logical"),
        ("STRAUM_PUBLICATION", "p"),
        ("STRAUM_DSN_FILE", "d"),
    ]);
    assert_eq!(
        usage_with("plan s", &set),
        "straum plan needs --wal logical, --wal physical or --reload-every"
    );
    let line = args("plan s --wal logical");
    assert_eq!(command(&line, &set), command_of(&line));
    assert_eq!(
        usage_with("check s", &set),
        "straum check needs --wal logical, --wal physical or --reload-every"
    );
    let line = args("check s --wal logical");
    assert_eq!(command(&line, &set), command_of(&line));
}

#[test]
fn the_url_is_the_flag_else_straum_url_else_the_default() {
    let line = args("status --url http://flag:1");
    let set = with_url("http://variable:2");
    let flag = command(&line, &set);
    assert_eq!(
        flag,
        Ok(Command::Status {
            server: server("http://flag:1"),
            output: Output::Text,
        })
    );
    let variable = command(&args("ask SELECT"), &set);
    let Ok(Command::Ask { server: asked, .. }) = variable else {
        panic!("{variable:?}");
    };
    assert_eq!(asked.url, "http://variable:2");
    let empty = command(&args("views"), &with_url(""));
    let views = Command::Views {
        server: server(URL),
        output: Output::Text,
    };
    assert_eq!(empty, Ok(views));
    let unset = command(&args("shell"), &Environment::default());
    assert_eq!(
        unset,
        Ok(Command::Shell {
            server: server(URL)
        })
    );
}

#[test]
fn reads_run_and_plan() {
    assert_eq!(
        command_of(&args("run s.sql --wal logical")),
        Ok(Command::Run(Run {
            spec: "s.sql".into(),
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
            save_every: SAVE_EVERY,
        }))
    );
    assert_eq!(
        command_of(&args(
            "run --dsn-file d --listen 127.0.0.1:9 s --publication p \
             --health-listen 127.0.0.1:10 \
             --max-lag 5 --max-retained-wal 512Mi --max-transaction-rows 2500 --wal physical \
             --max-page-memory 256Mi --max-memory 2Gi --max-answer-rows 50 \
             --max-stream-memory 512Mi --save-dir /data --save-every 60"
        )),
        Ok(Command::Run(Run {
            spec: "s".into(),
            listen: "127.0.0.1:9".into(),
            health_listen: Some("127.0.0.1:10".into()),
            allow_hosts: Vec::new(),
            replication: Replication::Physical {
                max_page_memory: 256 << 20,
            },
            publication: "p".into(),
            dsn_file: Some("d".into()),
            limits: Limits {
                max_lag: Duration::from_secs(5),
                max_retained_wal: 536_870_912,
                max_stream_memory: 512 << 20,
            },
            max_transaction_rows: 2500,
            max_answer_rows: 50,
            max_memory: Some(2 << 30),
            save_dir: Some("/data".into()),
            save_every: Duration::from_secs(60),
        }))
    );
}

#[test]
fn reads_check() {
    assert_eq!(
        command_of(&args("check s.sql --wal logical")),
        Ok(Command::Check(Check {
            spec: "s.sql".into(),
            replication: Replication::Logical,
            publication: PUBLICATION.into(),
            dsn_file: None,
        }))
    );
    assert_eq!(
        command_of(&args("check --dsn-file d s --publication p --wal physical")),
        Ok(Command::Check(Check {
            spec: "s".into(),
            replication: Replication::Physical {
                max_page_memory: MAX_PAGE_MEMORY,
            },
            publication: "p".into(),
            dsn_file: Some("d".into()),
        }))
    );
}

/// `inspect` takes one save file, also one that starts with `-` after
/// `--`, and no flag.
#[test]
fn reads_inspect() {
    for (line, path) in [
        ("inspect /data/save", "/data/save"),
        ("inspect -- -save", "-save"),
        ("inspect -- --json", "--json"),
    ] {
        let path = path.to_owned();
        assert_eq!(
            command_of(&args(line)),
            Ok(Command::Inspect { path }),
            "{line}"
        );
    }
    for (line, error) in [
        ("inspect", "straum inspect needs a save file"),
        ("inspect --", "straum inspect needs a save file"),
        ("inspect a b", "straum inspect takes one save file"),
        ("inspect s --json", "straum inspect takes no \"--json\""),
        ("inspect s --url u", "straum inspect takes no \"--url\""),
        ("inspect -save", "straum inspect takes no \"-save\""),
        (
            "inpsect s",
            "unknown command \"inpsect\"; did you mean inspect?",
        ),
    ] {
        assert_eq!(usage(line), error, "{line}");
    }
    // The noun of the other commands stays the spec.
    assert_eq!(usage("check a b"), "straum check takes one spec");
}

/// `--max-memory` is off unless set, and takes bytes with or without a
/// suffix.
#[test]
fn max_memory_is_off_unless_set() {
    let cases = [
        ("run s --wal logical", None),
        ("run s --wal logical --max-memory 4294967296", Some(4 << 30)),
        ("run s --wal physical --max-memory=512Mi", Some(512 << 20)),
    ];
    for (line, expected) in cases {
        let Ok(Command::Run(run)) = command_of(&args(line)) else {
            panic!("{line}");
        };
        assert_eq!(run.max_memory, expected, "{line}");
    }
    assert_eq!(
        usage("plan s --wal logical --max-memory 1Gi"),
        "straum plan takes no \"--max-memory\""
    );
}

/// `--max-stream-memory` is 1 GiB unless set, with either WAL, takes bytes
/// with or without a suffix, and refuses what is not bytes above 0.
#[test]
fn max_stream_memory_defaults_to_a_gibibyte() {
    assert_eq!(MAX_STREAM_MEMORY, 1 << 30);
    let cases = [
        ("run s --wal logical", MAX_STREAM_MEMORY),
        ("run s --wal physical", MAX_STREAM_MEMORY),
        (
            "run s --wal logical --max-stream-memory 4294967296",
            4 << 30,
        ),
        ("run s --wal physical --max-stream-memory=512Mi", 512 << 20),
    ];
    for (line, expected) in cases {
        let Ok(Command::Run(run)) = command_of(&args(line)) else {
            panic!("{line}");
        };
        assert_eq!(run.limits.max_stream_memory, expected, "{line}");
    }
    for value in ["0", "-1", "1Pi", "1G", "lots"] {
        assert_eq!(
            usage(&format!("run s --wal logical --max-stream-memory={value}")),
            format!("--max-stream-memory takes bytes above 0, as 1073741824 or 1Gi, not {value:?}")
        );
    }
    assert_eq!(
        usage("plan s --wal logical --max-stream-memory 1Gi"),
        "straum plan takes no \"--max-stream-memory\""
    );
}

/// `--allow-hosts` takes `Host` names split at commas, and is empty
/// unless set.
#[test]
fn allow_hosts_takes_names_with_their_port() {
    let cases = [
        ("run s --wal logical", vec![]),
        (
            "run s --wal logical --allow-hosts localhost:8080,127.0.0.1:8080",
            vec!["localhost:8080", "127.0.0.1:8080"],
        ),
        ("run s --wal logical --allow-hosts=straum", vec!["straum"]),
    ];
    for (line, expected) in cases {
        let Ok(Command::Run(run)) = command_of(&args(line)) else {
            panic!("{line}");
        };
        assert_eq!(run.allow_hosts, expected, "{line}");
    }
    for value in [
        "localhost:8080,",
        ",x",
        "localhost:x",
        ":8080",
        "localhost:8080, 127.0.0.1:8080",
        "http://straum:8080",
    ] {
        // One argument, as a shell passes a quoted value with a space.
        let mut line = args("run s --wal logical");
        line.push(format!("--allow-hosts={value}"));
        let Err(Usage::Wrong { error, .. }) = command_of(&line) else {
            panic!("{value}");
        };
        assert_eq!(
            error.to_string(),
            format!(
                "--allow-hosts takes names with their port, as \
                 localhost:8080,127.0.0.1:8080, not {value:?}"
            ),
            "{value}"
        );
    }
    assert_eq!(
        usage("plan s --wal logical --allow-hosts localhost:8080"),
        "straum plan takes no \"--allow-hosts\""
    );
}

/// The address `straum run` serves on for `line`.
fn listen_of(line: &str) -> std::net::SocketAddr {
    let Ok(Command::Run(run)) = command_of(&args(line)) else {
        panic!("{line}");
    };
    run.listen.parse().unwrap()
}

/// Straum has no authentication, so unless told it serves this host only.
#[test]
fn listens_on_this_host_only_unless_told() {
    assert!(listen_of("run s.sql --wal logical").ip().is_loopback());
    let every = listen_of("run s.sql --wal logical --listen 0.0.0.0:8080");
    assert!(!every.ip().is_loopback());
}

#[test]
fn reads_plan() {
    assert_eq!(
        command_of(&args("plan s --wal logical")),
        Ok(Command::Plan(Plan {
            specs: vec!["s".into()],
            publication: PUBLICATION.into(),
            role: None,
            dsn_file: None,
            out: None,
            printed: Printed::Setup {
                replication: Replication::Logical,
            },
        }))
    );
    assert_eq!(
        command_of(&args("plan --role r s --dsn-file d --wal physical")),
        Ok(Command::Plan(Plan {
            specs: vec!["s".into()],
            publication: PUBLICATION.into(),
            role: Some("r".into()),
            dsn_file: Some("d".into()),
            out: None,
            printed: Printed::Setup {
                replication: Replication::Physical {
                    max_page_memory: MAX_PAGE_MEMORY,
                },
            },
        }))
    );
    assert_eq!(
        command_of(&args("plan s --wal logical --out setup.sql")),
        Ok(Command::Plan(Plan {
            specs: vec!["s".into()],
            publication: PUBLICATION.into(),
            role: None,
            dsn_file: None,
            out: Some("setup.sql".into()),
            printed: Printed::Setup {
                replication: Replication::Logical,
            },
        }))
    );
    assert_eq!(
        command_of(&args("plan s --tables --out t.txt")),
        Ok(Command::Plan(Plan {
            specs: vec!["s".into()],
            publication: PUBLICATION.into(),
            role: None,
            dsn_file: None,
            out: Some("t.txt".into()),
            printed: Printed::Tables,
        }))
    );
    let refused = command_of(&args("run --tables s"));
    assert!(
        matches!(
            refused,
            Err(Usage::Wrong {
                error: UsageError::FlagNotTaken { .. },
                ..
            })
        ),
        "{refused:?}"
    );
}

/// `--copy` and `--tables` take several specs.
#[test]
fn reads_plan_with_several_specs() {
    assert_eq!(
        command_of(&args("plan a.sql b.sql --copy out")),
        Ok(Command::Plan(Plan {
            specs: vec!["a.sql".into(), "b.sql".into()],
            publication: PUBLICATION.into(),
            role: None,
            dsn_file: None,
            out: None,
            printed: Printed::Copy {
                directory: "out".into(),
            },
        }))
    );
    assert_eq!(
        command_of(&args("plan a b --tables")),
        Ok(Command::Plan(Plan {
            specs: vec!["a".into(), "b".into()],
            publication: PUBLICATION.into(),
            role: None,
            dsn_file: None,
            out: None,
            printed: Printed::Tables,
        }))
    );
}

#[test]
fn reads_the_commands_that_talk_to_a_running_straum() {
    assert_eq!(
        command_of(&args("status")),
        Ok(Command::Status {
            server: server(URL),
            output: Output::Text,
        })
    );
    assert_eq!(
        command_of(&args("status --url http://straum:9")),
        Ok(Command::Status {
            server: server("http://straum:9"),
            output: Output::Text,
        })
    );
    assert_eq!(
        command_of(&args("views --url http://straum:9")),
        Ok(Command::Views {
            server: server("http://straum:9"),
            output: Output::Text,
        })
    );
    assert_eq!(
        command_of(&args("shell")),
        Ok(Command::Shell {
            server: server(URL)
        })
    );
    assert_eq!(
        command_of(&args("ask SELECT")),
        Ok(Command::Ask {
            server: server(URL),
            query: "SELECT".into(),
            parameters: Vec::new(),
            output: Output::Text,
        })
    );
    // What follows the query is a parameter, whatever it looks like.
    assert_eq!(
        command_of(&args("ask --url http://straum:9 SELECT -h --url -7")),
        Ok(Command::Ask {
            server: server("http://straum:9"),
            query: "SELECT".into(),
            parameters: args("-h --url -7"),
            output: Output::Text,
        })
    );
}

#[test]
fn a_long_flag_takes_its_value_after_an_equals_sign_too() {
    for line in [
        "status --url=http://straum:9",
        "status --url http://straum:9",
    ] {
        let status = Command::Status {
            server: server("http://straum:9"),
            output: Output::Text,
        };
        assert_eq!(command_of(&args(line)), Ok(status), "{line}");
    }
    // The value is all after the first =, which a URL may hold again.
    let Ok(Command::Run(run)) = command_of(&args("run s --listen=a=b --wal=physical")) else {
        panic!("run");
    };
    assert_eq!(run.listen, "a=b");
    assert!(matches!(run.replication, Replication::Physical { .. }));
    // An ask's query starts after a flag with its value attached.
    let ask = command_of(&args("ask --url=http://straum:9 SELECT --url=x"));
    let Ok(Command::Ask {
        server: asked,
        query,
        parameters,
        ..
    }) = ask
    else {
        panic!("{ask:?}");
    };
    assert_eq!(
        (asked.url.as_str(), query.as_str()),
        ("http://straum:9", "SELECT")
    );
    assert_eq!(parameters, args("--url=x"));
    for (line, error) in [
        ("status --url=", "--url needs a value"),
        ("status --url=a --url b", "--url given twice"),
        ("status --json=yes", "--json takes no value"),
        (
            "ask --ulr=x SELECT",
            "straum ask takes no \"--ulr\"; did you mean --url?",
        ),
    ] {
        assert_eq!(usage(line), error, "{line}");
    }
}

/// After `--`, a word that starts with `-` is a spec or a query, not a
/// flag; before it, it is a flag.
#[test]
fn a_double_dash_ends_the_flags() {
    let Ok(Command::Run(run)) = command_of(&args("run --wal logical --listen a -- -spec.sql"))
    else {
        panic!("run");
    };
    assert_eq!((run.spec.as_str(), run.listen.as_str()), ("-spec.sql", "a"));
    let Ok(Command::Plan(plan)) = command_of(&args("plan --wal logical -- -h")) else {
        panic!("plan -- -h asks for no help");
    };
    assert_eq!(plan.specs, ["-h"]);
    let ask = command_of(&args("ask --json -- -x $1 -y"));
    let Ok(Command::Ask {
        query, parameters, ..
    }) = ask
    else {
        panic!("{ask:?}");
    };
    assert_eq!((query.as_str(), parameters), ("-x", args("$1 -y")));
    for (line, error) in [
        ("run -spec.sql", "straum run takes no \"-spec.sql\""),
        ("plan -- a b", "straum plan takes one spec"),
        ("ask --", "straum ask needs a query"),
    ] {
        assert!(usage(line).starts_with(error), "{line}: {}", usage(line));
    }
}

#[test]
fn json_is_a_switch_of_the_commands_that_print_what_straum_says() {
    let status = command_of(&args("status --json --url http://straum:9"));
    let json_status = Command::Status {
        server: server("http://straum:9"),
        output: Output::Json,
    };
    assert_eq!(status, Ok(json_status));
    let views = command_of(&args("views --json"));
    let json_views = Command::Views {
        server: server(URL),
        output: Output::Json,
    };
    assert_eq!(views, Ok(json_views));
    // Before the query a switch takes no value; after it, --json is
    // a parameter like any other word.
    let ask = command_of(&args("ask --json SELECT --json"));
    let json_ask = Command::Ask {
        server: server(URL),
        query: "SELECT".into(),
        parameters: args("--json"),
        output: Output::Json,
    };
    assert_eq!(ask, Ok(json_ask));
    for (line, error) in [
        ("status --json --json", "--json given twice"),
        ("shell --json", "straum shell takes no \"--json\""),
        ("plan s --json", "straum plan takes no \"--json\""),
    ] {
        assert_eq!(usage(line), error, "{line}");
    }
}

#[test]
fn reads_calls_for_help_and_the_version() {
    for help in ["help", "--help", "-h"] {
        assert_eq!(command_of(&args(help)), Ok(Command::Help(None)));
    }
    for version in ["version", "--version", "-V"] {
        assert_eq!(command_of(&args(version)), Ok(Command::Version));
    }
    for (line, name) in [
        ("help run", Name::Run),
        ("run s -h", Name::Run),
        ("plan --help", Name::Plan),
        ("check s -h", Name::Check),
        ("status -h --url", Name::Status),
        ("views -h", Name::Views),
        ("ask --help", Name::Ask),
        ("shell -h", Name::Shell),
        ("inspect save -h", Name::Inspect),
        ("help inspect", Name::Inspect),
        ("ask --url u -h SELECT", Name::Ask),
    ] {
        assert_eq!(
            command_of(&args(line)),
            Ok(Command::Help(Some(name))),
            "{line}"
        );
    }
}

/// The flags other commands take and `name` doesn't.
fn flags_of_others(name: Name) -> Vec<&'static str> {
    let mut flags = Vec::new();
    let mut taken = name.flags().to_vec();
    taken.extend(name.switches());
    for other in Name::ALL {
        for flag in other.flags().iter().chain(other.switches()) {
            if !taken.contains(flag) && !flags.contains(flag) {
                flags.push(*flag);
            }
        }
    }
    flags
}

#[test]
fn help_names_every_flag() {
    assert!(HELP.contains("usage: straum <command>"));
    for name in Name::ALL {
        let text = name.help();
        let word = name.as_str();
        assert!(text.starts_with(&format!("usage: straum {word}")), "{word}");
        assert!(HELP.contains(&format!("\n  {word} ")), "{word}");
        for flag in name.flags().iter().chain(name.switches()) {
            assert!(text.contains(&format!("  {flag} ")), "{word} {flag}");
        }
        for flag in flags_of_others(name) {
            assert!(!text.contains(flag), "{word} {flag}");
        }
    }
}

/// `bytes` in whole gibibytes, as the help writes a default.
fn gibibytes(bytes: u64) -> String {
    format!("{}Gi", bytes >> 30)
}

/// Each default the help shows is the one the code fills in.
#[test]
fn help_names_each_default() {
    let run = Name::Run.help();
    for default in [
        format!("({LISTEN})"),
        format!("({PUBLICATION})"),
        format!("({})", LIMITS.max_lag.as_secs()),
        format!("({};", gibibytes(LIMITS.max_retained_wal)),
        format!("({MAX_TRANSACTION_ROWS})"),
        format!("({MAX_ANSWER_ROWS})"),
        format!("({})", gibibytes(MAX_PAGE_MEMORY as u64)),
        format!("({})", gibibytes(MAX_STREAM_MEMORY as u64)),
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
        let timeout = format!("the reply may take ({})", TIMEOUT.as_secs());
        assert!(name.help().contains(&timeout), "{name:?}");
    }
}

fn usage(line: &str) -> String {
    match command_of(&args(line)) {
        Err(Usage::Wrong { error, .. }) => error.to_string(),
        other => panic!("{line}: {other:?}"),
    }
}

#[test]
fn failures_say_what_to_try() {
    assert_eq!(command_of(&[]), Err(Usage::NoCommand));
    assert_eq!(Usage::NoCommand.to_string(), HELP.trim_end());
    let cases = [
        (
            "serve",
            "straum: unknown command \"serve\"\ntry: straum help",
        ),
        (
            "help serve",
            "straum: unknown command \"serve\"\ntry: straum help",
        ),
        (
            "run",
            "straum: straum run needs a spec\ntry: straum run --help",
        ),
        (
            "status --spec s",
            "straum: straum status takes no \"--spec\"\ntry: straum status --help",
        ),
    ];
    for (line, printed) in cases {
        let usage = command_of(&args(line)).unwrap_err();
        assert_eq!(usage.to_string(), printed, "{line}");
    }
}

#[test]
fn command_errors() {
    let cases = [
        ("serve", "unknown command \"serve\""),
        ("stauts", "unknown command \"stauts\"; did you mean status?"),
        ("help vews", "unknown command \"vews\"; did you mean views?"),
        (
            "verison",
            "unknown command \"verison\"; did you mean version?",
        ),
        (
            "ask --ulr x SELECT",
            "straum ask takes no \"--ulr\"; did you mean --url?",
        ),
        (
            "status --jsno",
            "straum status takes no \"--jsno\"; did you mean --json?",
        ),
        (
            "run s --max-lags 1",
            "straum run takes no \"--max-lags\"; did you mean --max-lag?",
        ),
        ("help --spec s", "straum help takes one command"),
        ("help --spec", "unknown command \"--spec\""),
        ("help serve", "unknown command \"serve\""),
        ("help run plan", "straum help takes one command"),
        ("version run", "straum version takes nothing"),
        ("-V --spec s", "straum version takes nothing"),
        ("run --spec", "straum run takes no \"--spec\""),
        ("run --spec a --spec b", "straum run takes no \"--spec\""),
        ("run a b", "straum run takes one spec"),
        (
            "plan a b",
            "straum plan takes one spec; --copy and --tables take several",
        ),
        (
            "plan s --copy d --tables",
            "--copy and --tables don't go together",
        ),
        (
            "plan s --copy d --out f",
            "--copy and --out don't go together",
        ),
        ("plan s --copy", "--copy needs a value"),
        ("plan s --listen x", "straum plan takes no \"--listen\""),
        ("plan --out", "--out needs a value"),
        ("run s --out setup.sql", "straum run takes no \"--out\""),
        ("run --spec=s", "straum run takes no \"--spec\""),
        ("run", "straum run needs a spec"),
        ("plan --role r", "straum plan needs a spec"),
        ("check --wal logical", "straum check needs a spec"),
        ("check a b", "straum check takes one spec"),
        ("check s --listen x", "straum check takes no \"--listen\""),
        ("check s --tables", "straum check takes no \"--tables\""),
        ("status --spec s", "straum status takes no \"--spec\""),
        ("status --url", "--url needs a value"),
        ("views --spec s", "straum views takes no \"--spec\""),
        ("shell now", "straum shell takes no \"now\""),
        ("ask", "straum ask needs a query"),
        ("ask --url u", "straum ask needs a query"),
        ("ask --url", "--url needs a value"),
        ("ask --spec s SELECT", "straum ask takes no \"--spec\""),
    ];
    for (line, error) in cases {
        assert_eq!(usage(line), error, "{line}");
    }
}

#[test]
fn wal_flags_say_what_they_take() {
    let cases = [
        (
            "run s --wal Physical",
            "--wal takes logical or physical, not \"Physical\"",
        ),
        (
            "plan s --wal both",
            "--wal takes logical or physical, not \"both\"",
        ),
        ("run s --wal", "--wal needs a value"),
        (
            "run s",
            "straum run needs --wal logical, --wal physical or --reload-every",
        ),
        (
            "run s --max-page-memory 1Gi",
            "straum run needs --wal logical, --wal physical or --reload-every",
        ),
        (
            "plan s",
            "straum plan needs --wal logical, --wal physical or --reload-every",
        ),
        (
            "check s",
            "straum check needs --wal logical, --wal physical or --reload-every",
        ),
        (
            "plan s --out setup.sql",
            "straum plan needs --wal logical, --wal physical or --reload-every",
        ),
        (
            "run s --wal logical --max-page-memory 1Gi",
            "--max-page-memory takes --wal physical",
        ),
        (
            "run s --wal physical --max-page-memory 0",
            "--max-page-memory takes bytes above 0, as 1073741824 or 1Gi, not \"0\"",
        ),
        (
            "run s --wal physical --max-page-memory 1Pi",
            "--max-page-memory takes bytes above 0, as 1073741824 or 1Gi, not \"1Pi\"",
        ),
        (
            "plan s --max-page-memory 1Gi",
            "straum plan takes no \"--max-page-memory\"",
        ),
        ("plan s --max-lag 5", "straum plan takes no \"--max-lag\""),
    ];
    for (line, error) in cases {
        assert_eq!(usage(line), error, "{line}");
    }
}

#[test]
fn a_switch_is_on_only_when_given() {
    let flags = Flags::read(Name::Plan, &args("s --tables")).unwrap();
    assert!(flags.switch(TABLES_FLAG));
    assert!(!flags.switch(JSON_FLAG));
    let none = Flags::read(Name::Status, &[]).unwrap();
    assert!(!none.switch(JSON_FLAG));
    assert_eq!(none.output(), Output::Text);
}

/// A command that talks to a running Straum waits `--timeout` seconds
/// for it, else ten.
#[test]
fn the_timeout_is_the_flag_else_ten_seconds() {
    for line in ["status", "views", "ask SELECT", "shell"] {
        let given = format!("{line} --timeout 3");
        let given = given.replacen(" SELECT --timeout 3", " --timeout 3 SELECT", 1);
        let timeout = match command_of(&args(&given)) {
            Ok(
                Command::Status { server, .. }
                | Command::Views { server, .. }
                | Command::Ask { server, .. }
                | Command::Shell { server },
            ) => server.timeout,
            other => panic!("{given}: {other:?}"),
        };
        assert_eq!(timeout, Duration::from_secs(3), "{given}");
    }
    let Ok(Command::Status { server, .. }) = command_of(&args("status")) else {
        panic!("status");
    };
    assert_eq!(server.timeout, Duration::from_secs(10));
    assert_eq!(
        usage("run s --timeout 3"),
        "straum run takes no \"--timeout\""
    );
}

/// A timeout is added to the clock: one past the maximum is refused on
/// the command line, before it can overflow the deadline.
#[test]
fn the_timeout_has_a_maximum() {
    let most = MAX_TIMEOUT.as_secs();
    assert!(
        TIMEOUT_TAKES.ends_with(&format!(" {most}")),
        "{TIMEOUT_TAKES}"
    );
    let Ok(Command::Status { server, .. }) = command_of(&args(&format!("status --timeout {most}")))
    else {
        panic!("status --timeout {most}");
    };
    assert_eq!(server.timeout, MAX_TIMEOUT);
    assert!(Instant::now().checked_add(server.timeout).is_some());
    for timeout in [most + 1, u64::MAX] {
        let line = format!("status --timeout {timeout}");
        let error = format!("--timeout takes {TIMEOUT_TAKES}, not \"{timeout}\"");
        assert_eq!(usage(&line), error, "{timeout}");
    }
}

/// Readings come a second apart, so an idle Straum can lag past 1 second.
#[test]
fn max_lag_is_at_least_two_seconds() {
    let Ok(Command::Run(run)) = command_of(&args("run s --wal logical --max-lag 2")) else {
        panic!("--max-lag 2");
    };
    assert_eq!(run.limits.max_lag, Duration::from_secs(2));
    assert_eq!(
        usage("run s --wal logical --max-lag 1"),
        "--max-lag takes whole seconds of 2 or more, not \"1\""
    );
}

/// The reload mode, every `seconds`.
fn reload(seconds: u64) -> Replication {
    Replication::Reload {
        every: Duration::from_secs(seconds),
    }
}

/// `--reload-every` alone selects the reload mode. The limits of the
/// streams are taken.
#[test]
fn run_takes_reload_every() {
    let Ok(Command::Run(run)) = command_of(&args("run s --reload-every 10")) else {
        panic!("--reload-every 10");
    };
    assert_eq!(run.replication, reload(10));
    assert_eq!(run.limits, LIMITS);
    assert_eq!(run.save_dir, None);
    let line = "run s --reload-every 10 --max-retained-wal 1Gi --max-stream-memory 1Gi \
                --max-transaction-rows 5 --publication p";
    let Ok(Command::Run(run)) = command_of(&args(line)) else {
        panic!("{line}");
    };
    assert_eq!(run.replication, reload(10));
}

#[test]
fn check_takes_reload_every() {
    assert_eq!(
        command_of(&args("check s --reload-every 60")),
        Ok(Command::Check(Check {
            spec: "s".into(),
            replication: reload(60),
            publication: PUBLICATION.into(),
            dsn_file: None,
        }))
    );
}

#[test]
fn plan_takes_reload_every() {
    let Ok(Command::Plan(plan)) = command_of(&args("plan s --reload-every 60")) else {
        panic!("plan s --reload-every 60");
    };
    let setup = Printed::Setup {
        replication: reload(60),
    };
    assert_eq!(plan.printed, setup);
}

/// `straum run` reads `STRAUM_RELOAD_EVERY`, and `plan` and `check` do
/// not.
#[test]
fn reload_every_reads_its_variable() {
    let set = with_variables(&[("STRAUM_RELOAD_EVERY", "10")]);
    let Ok(Command::Run(run)) = command(&args("run s"), &set) else {
        panic!("STRAUM_RELOAD_EVERY=10");
    };
    assert_eq!(run.replication, reload(10));
    assert_eq!(
        usage_with("check s", &set),
        "straum check needs --wal logical, --wal physical or --reload-every"
    );
    let zero = with_variables(&[("STRAUM_RELOAD_EVERY", "0")]);
    assert_eq!(
        usage_with("run s", &zero),
        "STRAUM_RELOAD_EVERY takes whole seconds from 1 to 86400, not \"0\""
    );
}

#[test]
fn reload_every_and_wal_do_not_go_together() {
    let together = "--reload-every and --wal don't go together";
    for line in [
        "run s --reload-every 10 --wal logical",
        "run s --wal physical --reload-every 10",
        "check s --reload-every 10 --wal logical",
        "plan s --reload-every 10 --wal physical",
    ] {
        assert_eq!(usage(line), together, "{line}");
    }
}

/// A variable of one mode and a flag of the other are refused too: the
/// two do not go together from any source.
#[test]
fn reload_every_and_wal_from_straum_wal_do_not_go_together() {
    let together = "--reload-every and --wal don't go together";
    let wal = with_variables(&[("STRAUM_WAL", "logical")]);
    assert_eq!(usage_with("run s --reload-every 10", &wal), together);
    let every = with_variables(&[("STRAUM_RELOAD_EVERY", "10")]);
    assert_eq!(usage_with("run s --wal logical", &every), together);
    let both = with_variables(&[("STRAUM_WAL", "physical"), ("STRAUM_RELOAD_EVERY", "10")]);
    assert_eq!(usage_with("run s", &both), together);
}

/// The interval takes the range of `--timeout`: the writer adds it to
/// the clock.
#[test]
fn reload_every_zero_is_refused() {
    for line in [
        "run s --reload-every 0",
        "check s --reload-every 0",
        "plan s --reload-every 0",
    ] {
        assert_eq!(
            usage(line),
            "--reload-every takes whole seconds from 1 to 86400, not \"0\"",
            "{line}"
        );
    }
}

#[test]
fn reload_every_above_a_day_is_refused() {
    for every in ["86401", "18446744073709551615"] {
        assert_eq!(
            usage(&format!("check s --reload-every {every}")),
            format!("--reload-every takes whole seconds from 1 to 86400, not \"{every}\"")
        );
    }
    let Ok(Command::Check(check)) = command_of(&args("check s --reload-every 86400")) else {
        panic!("--reload-every 86400");
    };
    assert_eq!(check.replication, reload(86400));
}

/// The lag grows until the next round swaps a store in, so `--max-lag`,
/// given or its default of 30, must be longer than the interval.
#[test]
fn max_lag_at_reload_every_is_refused() {
    let within = "--max-lag must be longer than --reload-every";
    assert_eq!(usage("run s --reload-every 10 --max-lag 10"), within);
    assert_eq!(usage("run s --reload-every 30"), within);
    let set = with_variables(&[("STRAUM_MAX_LAG", "10")]);
    assert_eq!(usage_with("run s --reload-every 10", &set), within);
    for (line, lag) in [
        ("run s --reload-every 10 --max-lag 11", 11),
        ("run s --reload-every 29", 30),
    ] {
        let Ok(Command::Run(run)) = command_of(&args(line)) else {
            panic!("{line}");
        };
        assert_eq!(run.limits.max_lag, Duration::from_secs(lag), "{line}");
    }
}

/// A reload takes a save directory. `--max-page-memory` is refused and
/// its variable ignored, as with `--wal logical`.
#[test]
fn save_dir_with_reload_every_is_taken() {
    let Ok(Command::Run(run)) = command_of(&args("run s --reload-every 10 --save-dir /data"))
    else {
        panic!("--save-dir /data");
    };
    assert_eq!(run.save_dir.as_deref(), Some("/data"));
    assert_eq!(
        usage("run s --reload-every 10 --max-page-memory 1Gi"),
        "--max-page-memory takes --wal physical"
    );
    let set = with_variables(&[
        ("STRAUM_SAVE_DIR", "/data"),
        ("STRAUM_MAX_PAGE_MEMORY", "lots"),
    ]);
    let Ok(Command::Run(run)) = command(&args("run s --reload-every 10"), &set) else {
        panic!("STRAUM_SAVE_DIR=/data");
    };
    assert_eq!(run.save_dir.as_deref(), Some("/data"));
    assert_eq!(run.replication, reload(10));
}

/// A reload saves after each swap. `--save-every` on the line is
/// refused, and its variable is ignored.
#[test]
fn save_every_with_reload_every_is_refused() {
    assert_eq!(
        usage("run s --reload-every 10 --save-every 60"),
        "--save-every and --reload-every don't go together"
    );
    let set = with_variables(&[("STRAUM_SAVE_EVERY", "60")]);
    let Ok(Command::Run(run)) = command(&args("run s --reload-every 10"), &set) else {
        panic!("STRAUM_SAVE_EVERY=60");
    };
    assert_eq!(run.replication, reload(10));
}

#[test]
fn needs_wal_names_reload_every() {
    for name in ["run", "plan", "check"] {
        assert_eq!(
            usage(&format!("{name} s")),
            format!("straum {name} needs --wal logical, --wal physical or --reload-every")
        );
    }
}

#[test]
fn number_flags_say_what_they_take() {
    for lag in ["0", "1", "-1", "1.5", "30s", ""] {
        let line = format!("run s --wal logical --max-lag {lag}");
        let error = if lag.is_empty() {
            "--max-lag needs a value".to_owned()
        } else {
            format!("--max-lag takes whole seconds of 2 or more, not {lag:?}")
        };
        assert_eq!(usage(&line), error, "{lag}");
    }
    for timeout in ["0", "-1", "1.5", "10s"] {
        let line = format!("status --timeout {timeout}");
        let error = format!("--timeout takes {TIMEOUT_TAKES}, not {timeout:?}");
        assert_eq!(usage(&line), error, "{timeout}");
    }
    for size in ["0", "0Gi", "4GB", "4gi", "Gi", "16777216Ti"] {
        let line = format!("run s --wal logical --max-retained-wal {size}");
        let error =
            format!("--max-retained-wal takes bytes above 0, as 4294967296 or 4Gi, not {size:?}");
        assert_eq!(usage(&line), error, "{size}");
    }
    for size in ["0", "0Gi", "4GB", "4gi", "Gi", "16777216Ti", "-1", "lots"] {
        let line = format!("run s --wal logical --max-memory {size}");
        let error = format!("--max-memory takes bytes above 0, as 4294967296 or 4Gi, not {size:?}");
        assert_eq!(usage(&line), error, "{size}");
    }
    for rows in ["0", "-1", "1.5", "10k", "1Ki"] {
        let line = format!("run s --wal logical --max-transaction-rows {rows}");
        let error = format!("--max-transaction-rows takes a count of rows above 0, not {rows:?}");
        assert_eq!(usage(&line), error, "{rows}");
    }
    for rows in ["0", "-1", "1.5", "10k", "1Ki", "lots"] {
        let line = format!("run s --wal logical --max-answer-rows {rows}");
        let error = format!("--max-answer-rows takes a count of rows above 0, not {rows:?}");
        assert_eq!(usage(&line), error, "{rows}");
    }
    assert_eq!(
        usage("plan s --wal logical --max-answer-rows 5"),
        "straum plan takes no \"--max-answer-rows\""
    );
}

#[test]
fn reads_sizes() {
    let cases = [
        ("1", 1),
        ("4294967296", 4_294_967_296),
        ("1Ki", 1_024),
        ("3Mi", 3_145_728),
        ("4Gi", 4_294_967_296),
        ("2Ti", 2_199_023_255_552),
        ("16777215Ti", 18_446_742_974_197_923_840),
    ];
    for (text, expected) in cases {
        assert_eq!(bytes(text), Some(expected), "{text}");
    }
}

/// Pieces a command line is built from: every command and flag, the
/// shapes values take, and the characters a parser trips on.
const PIECES: [&str; 37] = [
    "run",
    "inspect",
    "plan",
    "--copy",
    "status",
    "views",
    "ask",
    "shell",
    "help",
    "version",
    "--url",
    "--timeout",
    "--json",
    "--wal",
    "--listen",
    "--max-lag",
    "--max-retained-wal",
    "--max-page-memory",
    "--max-stream-memory",
    "--max-memory",
    "--max-answer-rows",
    "-h",
    "-V",
    "--",
    "-",
    "=",
    "",
    "physical",
    "4Gi",
    "0",
    "-7",
    "18446744073709551615",
    "http://x:1",
    "SELECT",
    "$1",
    "é",
    " ",
];

/// A small seeded generator, so a failing line comes back on every run.
struct Words {
    state: u64,
}

impl Words {
    fn next(&mut self) -> u64 {
        // xorshift64: enough spread for picking pieces, and no dependency.
        self.state ^= self.state << 13;
        self.state ^= self.state >> 7;
        self.state ^= self.state << 17;
        self.state
    }

    fn below(&mut self, bound: usize) -> usize {
        let bound = u64::try_from(bound).expect("a bound fits a u64");
        usize::try_from(self.next() % bound).expect("below a usize bound")
    }

    /// One word: a piece, or two joined, as `--url=x` or `-hx`.
    fn word(&mut self) -> String {
        let first = PIECES[self.below(PIECES.len())];
        if self.below(3) > 0 {
            return first.to_owned();
        }
        let second = PIECES[self.below(PIECES.len())];
        format!("{first}{second}")
    }

    fn line(&mut self) -> Vec<String> {
        let length = self.below(7);
        let mut words = Vec::with_capacity(length);
        for _ in 0..length {
            words.push(self.word());
        }
        words
    }
}

/// Everything a command line reaches: the parse, the error's words, the
/// help it may ask for, and the deadline a timeout sets.
fn read_all_of(words: &[String], environment: &Environment) {
    match command(words, environment) {
        Ok(Command::Help(Some(name))) => assert_ne!(name.help(), ""),
        Ok(
            Command::Status { server, .. }
            | Command::Views { server, .. }
            | Command::Ask { server, .. }
            | Command::Shell { server },
        ) => assert!(Instant::now().checked_add(server.timeout).is_some()),
        Ok(_) => {}
        Err(usage) => assert_ne!(usage.to_string(), ""),
    }
}

#[test]
fn no_command_line_panics() {
    let mut words = Words {
        state: 0x9E37_79B9_7F4A_7C15,
    };
    for _ in 0..20_000 {
        let line = words.line();
        let url = if words.below(2) == 0 {
            None
        } else {
            Some(words.word())
        };
        let mut variables = Vec::new();
        if words.below(2) == 0 {
            let (flag, ..) = RUN_VALUES[words.below(RUN_VALUES.len())];
            variables.push((variable_of(flag), words.word()));
        }
        let environment = Environment { url, variables };
        let read = std::panic::catch_unwind(|| read_all_of(&line, &environment));
        assert!(read.is_ok(), "panicked on {line:?} with {environment:?}");
    }
}
