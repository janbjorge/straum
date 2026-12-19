//! The Straum binary, where Straum SQL, the PostgreSQL source, the use
//! cases and HTTP meet. `main` reads the command line (`command_line.rs`)
//! and `execute` runs the command. `straum run` starts one writer thread,
//! which loads every table, then applies the stream, and ends the process
//! on a failure, while `straum-http` serves asks. A thread watches
//! resident memory where Linux gives it (`memory.rs`), records it for
//! `/status` and ends the process past `--max-memory`. With `--save-dir`,
//! the writer resumes from the save file and saves to it (`saved.rs`),
//! also once at a clean stop.
//! The other commands talk to a running
//! Straum through `client.rs`, or prompt at it (`shell.rs`). `straum inspect`
//! reads a save file only (`inspect.rs`).

#![forbid(unsafe_code)]

mod client;
mod command_line;
mod complete;
mod help;
mod inspect;
mod line;
mod memory;
mod saved;
mod shell;
#[cfg(test)]
mod testing;

use std::borrow::Cow;
use std::env;
use std::fmt::{self, Display, Write as _};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, IsTerminal, Write};
use std::net::{SocketAddr, TcpListener};
use std::os::unix::fs::OpenOptionsExt;
use std::panic;
use std::path::Path;
use std::process::{self, ExitCode};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::Duration;

use rustyline::error::ReadlineError;
use straum_app::{App, MemoryReadings, SourceError, Step, Writer};
use straum_disk::{LockError, ReadError};
use straum_domain::{Ask, Definition, Literal, Spec};
use straum_http::{AskSyntax, Listeners, QueryError, ServeLimits};
use straum_notation::SqlError;
use straum_pg::{Dsn, Postgres, Replication};

use crate::client::{ClientError, Server};
use crate::command_line::{
    Check, Command, Environment, Plan, Printed, ROLE, RUN_VARIABLES, Run, URL_VARIABLE, command,
};
use crate::help::HELP;
use crate::memory::MemoryError;
use crate::saved::SaveDirectory;
use crate::shell::PipeError;

// 2, not 1, so a script can tell a misused command line from a failed run.
const USAGE_FAILURE: u8 = 2;
// 3, as systemctl is-active says a unit is not running: Straum is loading
// or too far behind, and a script may ask again later.
const NOT_READY: u8 = 3;
// 4 and 5 for a save file that Straum cannot use: a script tells damage
// from a layout of another build, and both from an I/O error, which is 1.
const DAMAGED: u8 = 4;
const UNSUPPORTED: u8 = 5;

// What a failed writer ends the process with, as every other failure.
const WRITER_FAILED: i32 = 1;

// How long a clean stop waits for the writer's last save. The chart
// gives 30 s: 5 s of preStop sleep, 10 s of drain, this, and a margin.
// A save cut off keeps the old file, as a kill does. A signal cuts it off.
const LAST_SAVE_DEADLINE: Duration = Duration::from_secs(10);

// What the memory watch ends the process with, past `--max-memory` or
// on a figure it can no longer read, as every other failure.
const MEMORY_WATCH_ENDED: i32 = 1;

/// A command that started and failed.
#[derive(Debug)]
enum Failure {
    Client(ClientError),
    /// `straum status` printed the status of a Straum that is not ready.
    NotReady,
    Terminal(ReadlineError),
    CommandsFailed(usize),
    ReadingCommands(io::Error),
    WritingAnswer(io::Error),
    ReadingFile {
        path: String,
        error: io::Error,
    },
    WritingFile {
        path: String,
        error: io::Error,
    },
    Spec {
        path: String,
        error: straum_notation::Error,
    },
    /// libpq refused the DSN, in its words, with no part of the DSN.
    Dsn(String),
    /// A raw `@` or `/` in the password of a URL, which libpq would read
    /// as a part of the host or the database.
    StrayAt,
    /// A URL with no sign-in part whose port is no number, as when a
    /// password stands where libpq reads the port.
    BadPort,
    /// A DSN file that holds nothing, as a secret mounted empty does.
    EmptyDsnFile(String),
    /// libpq refused its settings, in its words: those of the DSN, its
    /// variables or the service file.
    Libpq(String),
    /// `straum inspect` found a problem in a save file.
    SaveFile {
        path: String,
        error: ReadError,
    },
    /// `straum check` found a problem, or could not read PostgreSQL.
    Check(SourceError),
    /// A role name with a control character, which would end a comment
    /// line of the setup SQL and start a statement.
    RoleControl(String),
    Listening {
        address: String,
        error: io::Error,
    },
    StartingWriter(io::Error),
    /// The save directory cannot be made, or another process holds it.
    SaveDirectory {
        path: String,
        error: LockError,
    },
    /// A set `--max-memory` whose reading failed at the start.
    Memory(MemoryError),
    StartingWatch(io::Error),
    Serving(io::Error),
}

impl Display for Failure {
    fn fmt(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Failure::Client(error) => error.fmt(formatter),
            Failure::NotReady => formatter.write_str("not ready"),
            Failure::Terminal(error) => write!(formatter, "reading the terminal: {error}"),
            Failure::CommandsFailed(count) => write!(formatter, "commands that failed: {count}"),
            Failure::ReadingCommands(error) => write!(formatter, "reading commands: {error}"),
            Failure::WritingAnswer(error) => write!(formatter, "writing the answer: {error}"),
            Failure::ReadingFile { path, error } => write!(formatter, "reading {path}: {error}"),
            Failure::WritingFile { path, error } => write!(formatter, "writing {path}: {error}"),
            Failure::Spec { path, error } => {
                // Each line names the file, as a compiler's errors do.
                let text = error.to_string();
                let mut lines = Vec::new();
                for line in text.lines() {
                    lines.push(format!("{path}: {line}"));
                }
                formatter.write_str(&lines.join("\n"))
            }
            Failure::Dsn(error) => write!(formatter, "DSN: {error}"),
            Failure::StrayAt => formatter.write_str(
                "DSN has an @ past its host; percent-encode @, ? and / in the password as \
                 %40, %3F and %2F",
            ),
            Failure::BadPort => formatter.write_str(
                "DSN has a port that is not a number; if it is a password, write \
                 user:password@host and percent-encode @, ? and / in it",
            ),
            Failure::EmptyDsnFile(path) => write!(formatter, "the DSN file {path} is empty"),
            Failure::Libpq(error) => write!(formatter, "libpq: {error}"),
            Failure::Check(error) => error.fmt(formatter),
            Failure::SaveFile { path, error } => write!(formatter, "{path}: {error}"),
            Failure::RoleControl(role) => {
                write!(formatter, "the role {role:?} holds a control character")
            }
            Failure::Listening { address, error } => {
                write!(formatter, "listening on {address}: {error}")
            }
            Failure::StartingWriter(error) => write!(formatter, "starting the writer: {error}"),
            Failure::SaveDirectory { path, error } => {
                write!(formatter, "the save directory {path}: {error}")
            }
            Failure::Memory(error) => error.fmt(formatter),
            Failure::StartingWatch(error) => {
                write!(formatter, "starting the memory watch: {error}")
            }
            Failure::Serving(error) => write!(formatter, "serving HTTP: {error}"),
        }
    }
}

impl Failure {
    /// What the process exits with: not ready, a damaged save file and a
    /// save file of another layout apart from every other failure.
    fn exit_code(&self) -> ExitCode {
        match self {
            Failure::SaveFile {
                error: ReadError::Corrupt(_),
                ..
            } => ExitCode::from(DAMAGED),
            Failure::SaveFile {
                error: ReadError::Unsupported(_),
                ..
            } => ExitCode::from(UNSUPPORTED),
            Failure::NotReady => ExitCode::from(NOT_READY),
            Failure::Client(error) if error.is_not_ready() => ExitCode::from(NOT_READY),
            _ => ExitCode::FAILURE,
        }
    }
}

impl From<ClientError> for Failure {
    fn from(error: ClientError) -> Failure {
        Failure::Client(error)
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let mut variables = Vec::new();
    for (_, variable) in RUN_VARIABLES {
        if let Ok(value) = env::var(variable) {
            variables.push((variable.to_owned(), value));
        }
    }
    let environment = Environment {
        url: env::var(URL_VARIABLE).ok(),
        variables,
    };
    let command = match command(&args, &environment) {
        Ok(command) => command,
        Err(usage) => {
            // Nothing more to do if stderr is gone too.
            writeln!(io::stderr(), "{usage}").ok();
            return ExitCode::from(USAGE_FAILURE);
        }
    };
    match execute(command) {
        Ok(()) => ExitCode::SUCCESS,
        Err(failure) => {
            log(&failure.to_string());
            failure.exit_code()
        }
    }
}

fn execute(command: Command) -> Result<(), Failure> {
    match command {
        Command::Help(topic) => {
            let help = match topic {
                Some(name) => name.help(),
                None => HELP,
            };
            print(help)
        }
        Command::Version => print(&format!("straum {}\n", straum_http::VERSION)),
        Command::Plan(args) => plan(&args),
        Command::Check(args) => check(&args),
        Command::Inspect { path } => inspect(&path),
        Command::Run(args) => run(args),
        Command::Status { server, output } => {
            let status = client::status(&server, output)?;
            print(&status.text)?;
            if !status.ready {
                return Err(Failure::NotReady);
            }
            Ok(())
        }
        Command::Views { server, output } => print(&client::views(&server, output)?),
        Command::Ask {
            server,
            query,
            parameters,
            output,
        } => print(&client::ask(&server, &query, &parameters, output)?.text),
        Command::Shell { server } => {
            let (input, output) = (io::stdin(), io::stdout());
            // A prompt is for a person at both ends: not for a script
            // that feeds lines, nor for output that goes to a file.
            if input.is_terminal() && output.is_terminal() {
                return shell::interactive(&server).map_err(Failure::Terminal);
            }
            piped_shell(&server, input.lock(), output.lock(), io::stderr().lock())
        }
    }
}

/// Runs the shell on pipes, failing when a command failed or a stream
/// did.
// `impl`: the binary passes the locked streams, tests a writer that fails.
fn piped_shell(
    server: &Server,
    input: impl BufRead,
    output: impl Write,
    errors: impl Write,
) -> Result<(), Failure> {
    match shell::piped(server, input, output, errors) {
        Ok(0) => Ok(()),
        Ok(failed) => Err(Failure::CommandsFailed(failed)),
        Err(PipeError::Reading(error)) => Err(Failure::ReadingCommands(error)),
        Err(PipeError::Writing(error)) => Err(Failure::WritingAnswer(error)),
    }
}

/// Writes an answer to stdout.
fn print(text: &str) -> Result<(), Failure> {
    write_answer(io::stdout().lock(), &for_stream(&io::stdout(), text))
}

/// Writes an answer to `output` and flushes it: stdout holds a line
/// without its newline, and a write that fails at the exit is lost. A
/// reader that has left, as `head` does after its lines, is no failure.
// `impl`: the binary passes stdout, tests a writer that fails.
fn write_answer(mut output: impl Write, text: &str) -> Result<(), Failure> {
    let written = match output.write_all(text.as_bytes()) {
        Ok(()) => output.flush(),
        Err(error) => Err(error),
    };
    match written {
        Err(error) if error.kind() != io::ErrorKind::BrokenPipe => {
            Err(Failure::WritingAnswer(error))
        }
        _ => Ok(()),
    }
}

fn read_file(path: &str) -> Result<String, Failure> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(text),
        Err(error) => Err(reading(path, error)),
    }
}

fn reading(path: &str, error: io::Error) -> Failure {
    let path = path.to_owned();
    Failure::ReadingFile { path, error }
}

/// A spec file, read and checked, and each view's statement in it.
struct SpecFile {
    spec: Spec,
    definitions: Vec<Definition>,
}

fn read_spec(path: &str) -> Result<SpecFile, Failure> {
    let text = read_file(path)?;
    match straum_notation::parse(&text) {
        Ok(spec) => {
            let definitions = straum_notation::definitions(&text, &spec);
            Ok(SpecFile { spec, definitions })
        }
        Err(error) => {
            let path = path.to_owned();
            Err(Failure::Spec { path, error })
        }
    }
}

/// The role and its password are libpq's, as `straum run` signs in, when
/// a DSN or a variable of libpq's names a connection. Then the setup and
/// `straum run` agree on them without being told twice.
/// `--out` writes the SQL there. Otherwise it is printed. `--tables` and
/// `--copy` take several specs and need no DSN.
fn plan(plan: &Plan) -> Result<(), Failure> {
    let mut read = Vec::new();
    for path in &plan.specs {
        read.push(read_spec(path)?.spec);
    }
    match &plan.printed {
        Printed::Tables => write_or_print(plan.out.as_deref(), &table_lines(&read)),
        Printed::Copy { directory } => write_copy_scripts(directory, &read),
        Printed::Setup { replication } => plan_setup(&read, plan, *replication),
    }
}

fn plan_setup(specs: &[Spec], plan: &Plan, replication: Replication) -> Result<(), Failure> {
    // plan_command lets only --copy and --tables have several specs.
    let Some(spec) = specs.first() else {
        return Ok(());
    };
    let dsn = match read_dsn(plan.dsn_file.as_deref())? {
        Some(dsn) => Some(dsn),
        None if connection_variable_is_set() => Some(Dsn::default()),
        None => None,
    };
    // libpq reads the password file and the service file, and opens no
    // connection.
    let resolved = match dsn {
        Some(dsn) => Some(
            dsn.resolve()
                .map_err(|error| Failure::Libpq(error.to_string()))?,
        ),
        None => None,
    };
    let role = match (&plan.role, &resolved) {
        (Some(role), _) => role.as_str(),
        (None, Some(resolved)) => resolved.user.as_str(),
        (None, None) => ROLE,
    };
    if role.chars().any(char::is_control) {
        return Err(Failure::RoleControl(role.to_owned()));
    }
    // The password is libpq's user's, so another --role gets none.
    let password = match &resolved {
        Some(resolved) if resolved.user == role => resolved.password.as_deref(),
        _ => None,
    };
    let sql = straum_pg::plan(spec, &plan.publication, role, password, replication);
    write_or_print(plan.out.as_deref(), &sql)
}

/// Runs the checks of a start, with no slot and no load, and prints that
/// they passed.
fn check(check: &Check) -> Result<(), Failure> {
    let SpecFile { spec, .. } = read_spec(&check.spec)?;
    let dsn = read_dsn(check.dsn_file.as_deref())?.unwrap_or_default();
    warn_plain_text(&dsn);
    let checked = straum_pg::check(dsn, &spec, &check.publication, check.replication);
    checked.map_err(Failure::Check)?;
    print(&format!(
        "{}: the setup check found no problem\n",
        check.spec
    ))
}

/// Prints each part of the save file at `path`, then fails with its first
/// problem. It opens the file to read, with no lock, so a running Straum
/// can hold it.
fn inspect(path: &str) -> Result<(), Failure> {
    let opened = File::open(path).and_then(|file| Ok((file.metadata()?.len(), file)));
    let (length, file) = opened.map_err(|error| reading(path, error))?;
    let mut report = straum_disk::inspect(file, length, inspect::KNOWN_TAGS);
    print(&inspect::text(path, &report))?;
    match report.problem.take() {
        Some(error) => Err(Failure::SaveFile {
            path: path.to_owned(),
            error,
        }),
        None => Ok(()),
    }
}

/// Every spec's tables, each once, a line each.
fn table_lines(specs: &[Spec]) -> String {
    let mut names: Vec<String> = Vec::new();
    for spec in specs {
        for name in straum_pg::table_names(spec) {
            if !names.contains(&name) {
                names.push(name);
            }
        }
    }
    let mut lines = names.join("\n");
    lines.push('\n');
    lines
}

/// Writes `export.sql` and `load.sql` into `directory`, made if missing,
/// and prints how to run them. The scripts name the directory by its
/// full path, so psql finds the files from wherever it runs.
fn write_copy_scripts(directory: &str, specs: &[Spec]) -> Result<(), Failure> {
    if let Err(error) = fs::create_dir_all(directory) {
        return Err(writing(directory, error));
    }
    let full = match fs::canonicalize(directory) {
        Ok(full) => full,
        Err(error) => return Err(writing(directory, error)),
    };
    let Some(full) = full.to_str() else {
        let error = io::Error::new(io::ErrorKind::InvalidData, "the path is not UTF-8");
        return Err(writing(directory, error));
    };
    let scripts = straum_pg::copy_scripts(specs, full);
    let export = format!("{full}/export.sql");
    let load = format!("{full}/load.sql");
    write_or_print(Some(&export), &scripts.export)?;
    write_or_print(Some(&load), &scripts.load)?;
    print(&format!(
        "wrote {export} and {load}\n\
         export: psql \"$SOURCE\" -f {}\n\
         load:   psql \"$DESTINATION\" -f {}\n",
        shell_word(&export),
        shell_word(&load)
    ))
}

/// Quotes `text` as one shell word, so a space in a path does not split it.
fn shell_word(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

fn writing(path: &str, error: io::Error) -> Failure {
    let path = path.to_owned();
    Failure::WritingFile { path, error }
}

/// Writes `text` to `path`, or prints it when there is no path.
fn write_or_print(path: Option<&str>, text: &str) -> Result<(), Failure> {
    let Some(path) = path else {
        return print(text);
    };
    // Mode 0600: the setup SQL can hold a SCRAM-SHA-256 verifier.
    let written = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .and_then(|mut file| file.write_all(text.as_bytes()));
    match written {
        Ok(()) => Ok(()),
        Err(error) => Err(writing(path, error)),
    }
}

/// Reads an ask's query as Straum SQL, for `straum-http`.
fn read_ask(query: &str, parameters: &[Literal]) -> Result<Ask, Vec<QueryError>> {
    let sql_errors = match straum_notation::parse_ask(query, parameters) {
        Ok(ask) => return Ok(ask),
        Err(sql_errors) => sql_errors,
    };
    let mut errors = Vec::with_capacity(sql_errors.len());
    for SqlError { line, message } in sql_errors {
        errors.push(QueryError { line, message });
    }
    Err(errors)
}

/// From the file, else from `STRAUM_DSN`; `None` when neither is set.
/// Never from the command line, where other users of the machine can read
/// it. An empty `STRAUM_DSN` is unset, as an empty `STRAUM_` variable is.
fn read_dsn(file: Option<&str>) -> Result<Option<Dsn>, Failure> {
    let text = match (file, env::var("STRAUM_DSN")) {
        (Some(path), _) => {
            let text = read_file(path)?;
            // A secret mounted empty must not fall back to libpq's variables.
            if text.trim().is_empty() {
                return Err(Failure::EmptyDsnFile(path.to_owned()));
            }
            text
        }
        (None, Ok(text)) if !text.trim().is_empty() => text,
        (None, _) => return Ok(None),
    };
    let text = text.trim();
    if let Some(failure) = stray_at(text) {
        return Err(failure);
    }
    Ok(Some(
        Dsn::parse(text).map_err(|error| Failure::Dsn(error.to_string()))?,
    ))
}

/// Whether a raw `@` or `/` in the password of a `postgres://` URL
/// makes libpq read a part of the password as the host or the database.
/// libpq ends the user and the password at the first `@`, unless a `/`
/// comes first. An `@` after that and before the `?` was the password's.
fn stray_at(dsn: &str) -> Option<Failure> {
    let rest = dsn
        .strip_prefix("postgresql://")
        .or_else(|| dsn.strip_prefix("postgres://"))?;
    let after_sign_in = match rest.find(['@', '/']) {
        Some(at) if rest[at..].starts_with('@') => &rest[at + 1..],
        _ => {
            // No sign-in part: libpq reads a password as the port, and its
            // error for that port would repeat the password.
            let hosts = rest.split(['/', '?']).next().unwrap_or(rest);
            let bad_port = |host: &str| {
                host.rsplit_once(':').is_some_and(|(_, port)| {
                    !port.contains(']') && !port.bytes().all(|byte| byte.is_ascii_digit())
                })
            };
            if hosts.split(',').any(bad_port) {
                return Some(Failure::BadPort);
            }
            rest
        }
    };
    let (before_query, _) = after_sign_in.split_once('?').unwrap_or((after_sign_in, ""));
    before_query.contains('@').then_some(Failure::StrayAt)
}

/// The variables of libpq's that name the server or the sign-in.
const CONNECTION_VARIABLES: [&str; 8] = [
    "PGHOST",
    "PGHOSTADDR",
    "PGPORT",
    "PGDATABASE",
    "PGUSER",
    "PGPASSWORD",
    "PGPASSFILE",
    "PGSERVICE",
];

/// Whether a variable of [`CONNECTION_VARIABLES`] is set, and not empty.
fn connection_variable_is_set() -> bool {
    for name in CONNECTION_VARIABLES {
        if env::var_os(name).is_some_and(|value| !value.is_empty()) {
            return true;
        }
    }
    false
}

fn run(
    Run {
        spec,
        listen,
        health_listen,
        allow_hosts,
        replication,
        publication,
        dsn_file,
        limits,
        max_transaction_rows,
        max_answer_rows,
        max_memory,
        save_dir,
        save_every,
    }: Run,
) -> Result<(), Failure> {
    let SpecFile { spec, definitions } = read_spec(&spec)?;
    let dsn = read_dsn(dsn_file.as_deref())?.unwrap_or_default();
    let Bound { listener, address } = bind(listen)?;
    let health = match health_listen {
        Some(listen) => Some(bind(listen)?),
        None => None,
    };

    // After a panic the store may be half written, or nothing writes it
    // any more. Stop, rather than answer from it.
    let report = panic::take_hook();
    panic::set_hook(Box::new(move |info| {
        report(info);
        if ends_straum(thread::current().name()) {
            process::abort();
        }
    }));

    let saved = lock_save_directory(save_dir)?;
    let app = App::new(spec, limits);
    start_memory_watch(max_memory, app.memory_readings())?;
    // Before the first connect, so a usage or bind error stands alone.
    warn_plain_text(&dsn);
    let postgres = Postgres::new(
        dsn,
        &publication,
        max_transaction_rows,
        limits.max_retained_wal,
        replication,
        limits.max_stream_memory,
    );
    let mut writer = Writer::new(app.clone(), postgres).reporting(log);
    if let Replication::Reload { every } = replication {
        writer = writer.reloading(every);
    }
    // The reload mode makes no last save, so a stop ends Straum at once.
    let saves_at_stop = saved.is_some() && !matches!(replication, Replication::Reload { .. });
    if let Some(saved) = saved {
        writer = writer.saving(Box::new(saved), save_every);
    }
    // Before the writer, whose failure may end the process at once.
    log(&format!("listening on {address}"));
    if let Some(Bound { address, .. }) = &health {
        log(&format!("serving /livez, /readyz and /status on {address}"));
    }
    let writer = spawn_writer(writer)?;

    // Asks are Straum SQL: read and their errors worded by straum-notation.
    let syntax = AskSyntax {
        read: read_ask,
        describe: straum_notation::describe_ask_error,
    };
    let listeners = Listeners {
        main: listener,
        health: health.map(|bound| bound.listener),
    };
    let serve_limits = ServeLimits {
        max_answer_rows,
        max_answer_bytes: answer_bytes(max_memory, limits.max_stream_memory),
        max_connections: straum_http::MAX_CONNECTIONS,
        connection_deadline: straum_http::CONNECTION_DEADLINE,
        connection_grace: straum_http::CONNECTION_GRACE,
    };
    straum_http::serve_until_signal(
        listeners,
        app,
        syntax,
        definitions,
        allow_hosts,
        serve_limits,
        say_stopping,
    )
    .map_err(Failure::Serving)?;
    if saves_at_stop {
        writer.stop();
    }
    log("stopped");
    // Leaving closes the replication connections, and PostgreSQL drops
    // their temporary slots.
    Ok(())
}

/// The save directory, made and locked, before the writer starts: a
/// second Straum on one directory stops here.
fn lock_save_directory(save_dir: Option<String>) -> Result<Option<SaveDirectory>, Failure> {
    let Some(path) = save_dir else {
        return Ok(None);
    };
    match SaveDirectory::lock(Path::new(&path)) {
        Ok(saved) => Ok(Some(saved)),
        Err(error) => Err(Failure::SaveDirectory { path, error }),
    }
}

/// Whether a panic on the thread named `thread` ends Straum. Only the
/// writer writes the store, so a panic on an HTTP thread, which only reads
/// it, ends one connection. A panic on any other thread ends Straum.
fn ends_straum(thread: Option<&str>) -> bool {
    thread != Some(straum_http::THREAD_NAME)
}

/// The bytes that ask bodies and unread answers may hold: a quarter of
/// `--max-memory`, as the chart gives `maxStreamMemory` a quarter of the
/// memory limit. Without
/// `--max-memory`, `--max-stream-memory`: it bounds the commits that wait
/// for the writer, as this bounds the answers that wait for a client.
fn answer_bytes(max_memory: Option<u64>, max_stream_memory: usize) -> usize {
    match max_memory {
        Some(bytes) => usize::try_from(bytes / 4).unwrap_or(usize::MAX),
        None => max_stream_memory,
    }
}

/// A socket bound for HTTP, and the address it took: with port 0 the
/// system picks the port.
struct Bound {
    listener: TcpListener,
    address: SocketAddr,
}

fn bind(listen: String) -> Result<Bound, Failure> {
    match bound(&listen) {
        Ok(bound) => Ok(bound),
        Err(error) => Err(Failure::Listening {
            address: listen,
            error,
        }),
    }
}

fn bound(listen: &str) -> io::Result<Bound> {
    let listener = TcpListener::bind(listen)?;
    let address = listener.local_addr()?;
    Ok(Bound { listener, address })
}

fn say_stopping() {
    log("stopping: finishing the asks in flight");
}

/// The writer thread: its stop flag, and the channel that says it ended.
struct WriterThread {
    stop: Arc<AtomicBool>,
    ended: mpsc::Receiver<()>,
}

fn spawn_writer(writer: Writer<Postgres>) -> Result<WriterThread, Failure> {
    let stop = writer.stopper();
    let (ending, ended) = mpsc::channel();
    thread::Builder::new()
        .name("straum-writer".into())
        .spawn(move || {
            run_writer(writer);
            ending.send(()).ok();
        })
        .map_err(Failure::StartingWriter)?;
    Ok(WriterThread { stop, ended })
}

impl WriterThread {
    /// Sets the stop flag, and waits for the writer's last save for
    /// [`LAST_SAVE_DEADLINE`] at most.
    fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
        if self.ended.recv_timeout(LAST_SAVE_DEADLINE).is_err() {
            log("the last save did not end in time: the next start uses the save before it");
        }
    }
}

/// Steps the writer until a clean stop sets its stop flag, then returns.
/// When a step fails, ends the process: Straum fails hard, and whatever
/// runs it starts it again, from a new slot. No
/// state of a failed run carries over to answer from. Ending the process
/// closes the replication connections, and PostgreSQL drops their
/// temporary slots.
fn run_writer(mut writer: Writer<Postgres>) {
    loop {
        match writer.step() {
            Ok(Step::Started(lsn)) => log(&format!("loaded every table; streaming from {lsn}")),
            Ok(Step::Resumed(lsn)) => {
                log(&format!("resumed from the save file; streaming from {lsn}"));
            }
            Ok(Step::Reloaded(lsn)) => log(&format!("loaded every table; serving {lsn}")),
            Ok(Step::Served(lsn)) => {
                let age = writer.app().status().lag.unwrap_or_default().as_secs();
                log(&format!("served the save file; serving {lsn}, {age} s old"));
            }
            Ok(Step::Applied(_) | Step::Kept) => {}
            Ok(Step::Stopped) => return,
            Err(error) => {
                log(&error.to_string());
                process::exit(WRITER_FAILED);
            }
        }
    }
}

/// Reads resident memory once, then watches it from before the load on,
/// recording each reading in `readings`. A set `--max-memory` that can't
/// be read fails the start instead of passing for no limit; without one,
/// a system with neither a status file nor `ps` goes without the watch.
fn start_memory_watch(limit: Option<u64>, readings: MemoryReadings) -> Result<(), Failure> {
    let resident = memory::Resident::of_this_process();
    if let Err(error) = resident.read() {
        if limit.is_none() {
            return Ok(());
        }
        return Err(Failure::Memory(error));
    }
    thread::Builder::new()
        .name("straum-memory".into())
        .spawn(move || {
            if watch_memory(&resident, limit, &readings) {
                process::exit(MEMORY_WATCH_ENDED);
            }
        })
        .map_err(Failure::StartingWatch)?;
    Ok(())
}

/// Watches resident memory until it passes `limit`, or until a figure
/// can no longer be read, and returns whether Straum must end, as a
/// failed writer does. A set limit that can't be checked ends it. With
/// no limit, an unread figure only ends the watch: nothing was
/// promised, and `/status` shows the last figure.
fn watch_memory(
    resident: &memory::Resident,
    limit: Option<u64>,
    readings: &MemoryReadings,
) -> bool {
    let stop = memory::watch(resident, limit, readings);
    match (limit, &stop) {
        (None, MemoryError::Unreadable { source, error }) => {
            log(&format!(
                "reading resident memory from {source}: {error}; Straum stops the memory watch"
            ));
        }
        _ => log(&stop.to_string()),
    }
    limit.is_some()
}

/// Logs one warning when libpq can fall back to plain text for `dsn`. A DSN
/// that libpq refuses gets no warning: the start fails on it.
fn warn_plain_text(dsn: &Dsn) {
    let Ok(resolved) = dsn.resolve() else {
        return;
    };
    let (Some(mode), Some(hosts)) = (&resolved.sslmode, &resolved.hosts) else {
        return;
    };
    if straum_pg::can_fall_back_to_plain_text(mode, hosts) {
        log(&format!(
            "the connection can fall back to plain text, as sslmode is {mode}: \
             give sslmode=verify-full, or give sslmode=disable on purpose for a private network"
        ));
    }
}

/// `message` to stderr, as `write_logged` words it. A stderr nobody reads
/// any more is no reason to stop: `eprintln!` would panic, and a panic
/// aborts.
fn log(message: &str) {
    write_logged(io::stderr().lock(), &for_stream(&io::stderr(), message)).ok();
}

/// `text` as `stream` should get it. A terminal reads a control
/// character as a command, and the text may come from a server, so
/// the terminal gets each one written out. A pipe or a file gets the
/// bytes as they are, so `--json` stays exact.
pub(crate) fn for_stream<'a>(stream: &impl IsTerminal, text: &'a str) -> Cow<'a, str> {
    if stream.is_terminal() {
        escape_controls(text)
    } else {
        Cow::Borrowed(text)
    }
}

/// `text` with each C0 and C1 control character written as `\xNN`,
/// but `\n` and `\t`, which a terminal shows as space.
fn escape_controls(text: &str) -> Cow<'_, str> {
    let is_escaped = |character: char| character.is_control() && !matches!(character, '\n' | '\t');
    if !text.contains(is_escaped) {
        return Cow::Borrowed(text);
    }
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        if is_escaped(character) {
            // Writing to a String cannot fail.
            let _ = write!(escaped, "\\x{:02x}", u32::from(character));
        } else {
            escaped.push(character);
        }
    }
    Cow::Owned(escaped)
}

/// Writes each line of `message` to `to`, prefixed `straum: `, so a
/// reader can grep for every line Straum logs. Stops at the first write
/// that fails.
// `impl`: stderr, locked or not, and the shell's stream for errors,
// which tests make a byte buffer.
pub(crate) fn write_logged(mut to: impl Write, message: &str) -> io::Result<()> {
    for line in message.lines() {
        writeln!(to, "straum: {line}")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::Output;
    use crate::testing::{GET_VIEWS, POST_ASK, answering, args, server};

    #[test]
    fn a_terminal_gets_control_characters_written_out() {
        let text = "a\x1b]52;c;x\x07b\u{9b}";
        assert_eq!(escape_controls(text), "a\\x1b]52;c;x\\x07b\\x9b");
    }

    #[test]
    fn a_terminal_keeps_newline_tab_and_text_and_a_file_keeps_all() {
        let text = "é\tπ\n日本";
        assert!(matches!(escape_controls(text), Cow::Borrowed(_)));
        let file = File::open("/dev/null").unwrap();
        assert_eq!(for_stream(&file, "a\x1bb"), "a\x1bb");
    }

    #[test]
    fn a_panic_on_an_http_thread_does_not_end_straum() {
        assert!(!ends_straum(Some(straum_http::THREAD_NAME)));
    }

    #[test]
    fn a_panic_on_any_other_thread_ends_straum() {
        for name in [
            "straum-writer",
            "straum-memory",
            "straum-http-writer",
            "main",
        ] {
            assert!(ends_straum(Some(name)), "{name}");
        }
        assert!(ends_straum(None));
    }

    /// Without --save-dir nothing is locked. A save directory that another
    /// process holds stops the start, so that two processes never write
    /// one save file.
    #[test]
    fn a_held_save_directory_stops_the_start() {
        assert!(lock_save_directory(None).unwrap().is_none());
        let path = env::temp_dir().join(format!("straum-main-held-{}", process::id()));
        let _ = fs::remove_dir_all(&path);
        let text = path.display().to_string();
        let held = lock_save_directory(Some(text.clone())).unwrap();
        assert!(held.is_some());
        let failure = lock_save_directory(Some(text.clone()))
            .err()
            .expect("a second lock fails");
        assert_eq!(
            failure.to_string(),
            format!("the save directory {text}: another process holds straum.lock")
        );
        drop(held);
        assert!(lock_save_directory(Some(text)).unwrap().is_some());
        fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn reads_asks_as_straum_sql() {
        let Err(errors) = read_ask("SELECT trips", &[]) else {
            panic!("SELECT trips is an ask");
        };
        let first = errors[0].to_string();
        assert!(first.starts_with("line 1: "), "{first}");
    }

    #[test]
    fn unread_answers_get_a_quarter_of_max_memory() {
        assert_eq!(answer_bytes(Some(4 << 30), 1 << 30), 1 << 30);
        assert_eq!(answer_bytes(Some(7), 1 << 30), 1);
        assert_eq!(answer_bytes(Some(3), 1 << 30), 0);
        let quarter = usize::try_from(u64::MAX / 4).unwrap_or(usize::MAX);
        assert_eq!(answer_bytes(Some(u64::MAX), 1 << 30), quarter);
    }

    #[test]
    fn unread_answers_get_max_stream_memory_without_max_memory() {
        assert_eq!(answer_bytes(None, 256 << 20), 256 << 20);
        assert_eq!(answer_bytes(None, usize::MAX), usize::MAX);
    }

    #[test]
    fn shell_word_keeps_a_path_whole() {
        assert_eq!(shell_word("/tmp/my data"), "'/tmp/my data'");
        assert_eq!(shell_word("it's"), r"'it'\''s'");
    }

    #[test]
    fn each_line_logged_is_prefixed() {
        let mut written = Vec::new();
        write_logged(&mut written, "URL answered\nno view trips").unwrap();
        assert_eq!(
            String::from_utf8(written).unwrap(),
            "straum: URL answered\nstraum: no view trips\n"
        );
        let full: &mut [u8] = &mut [];
        let failed = write_logged(full, "URL answered\nno view trips");
        assert!(
            matches!(&failed, Err(error) if error.kind() == io::ErrorKind::WriteZero),
            "{failed:?}"
        );
    }

    fn gone() -> io::Error {
        io::Error::new(io::ErrorKind::NotFound, "gone")
    }

    #[test]
    fn failures_say_what_failed() {
        let cases = [
            (
                Failure::ReadingFile {
                    path: "s".into(),
                    error: gone(),
                },
                "reading s: gone",
            ),
            (
                Failure::RoleControl("a\nb".into()),
                "the role \"a\\nb\" holds a control character",
            ),
            (Failure::Check("gone".into()), "gone"),
            (Failure::NotReady, "not ready"),
            (Failure::CommandsFailed(2), "commands that failed: 2"),
            (Failure::ReadingCommands(gone()), "reading commands: gone"),
            (Failure::WritingAnswer(gone()), "writing the answer: gone"),
            (
                Failure::WritingFile {
                    path: "s".into(),
                    error: gone(),
                },
                "writing s: gone",
            ),
            (
                Failure::Listening {
                    address: "x".into(),
                    error: gone(),
                },
                "listening on x: gone",
            ),
            (
                Failure::Memory(memory::MemoryError::Unreadable {
                    source: "/nowhere/status".to_owned(),
                    error: memory::ReadError::File(gone()),
                }),
                "--max-memory needs /nowhere/status to read Straum's resident memory: gone",
            ),
            (
                Failure::StartingWatch(gone()),
                "starting the memory watch: gone",
            ),
            (Failure::Serving(gone()), "serving HTTP: gone"),
            (
                Failure::SaveDirectory {
                    path: "/data".into(),
                    error: LockError::Held,
                },
                "the save directory /data: another process holds straum.lock",
            ),
        ];
        for (failure, said) in cases {
            assert_eq!(failure.to_string(), said);
        }
        let error = straum_notation::parse("nonsense").unwrap_err();
        let failure = Failure::Spec {
            path: "s".into(),
            error,
        };
        for line in failure.to_string().lines() {
            assert!(line.starts_with("s: "), "{line}");
        }
    }

    /// Takes every byte into a buffer and fails as it flushes them, as
    /// stdout's buffer does onto a full disk.
    struct Full {
        kind: io::ErrorKind,
    }

    impl Write for Full {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Err(self.kind.into())
        }
    }

    #[test]
    fn an_answer_that_cannot_be_flushed_fails() {
        let full = Full {
            kind: io::ErrorKind::StorageFull,
        };
        let failure = write_answer(full, "{\"rows\":[]}\n").unwrap_err();
        assert!(matches!(failure, Failure::WritingAnswer(_)), "{failure}");
        // A reader that left as the answer was flushed is no failure.
        let left = Full {
            kind: io::ErrorKind::BrokenPipe,
        };
        assert!(write_answer(left, "{\"rows\":[]}\n").is_ok());
        let mut written = Vec::new();
        assert!(write_answer(&mut written, "a\n").is_ok());
        assert_eq!(written, b"a\n");
    }

    /// Fails every read, as a pipe whose writer broke does.
    struct Broken;

    impl io::Read for Broken {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::ErrorKind::ConnectionReset.into())
        }
    }

    fn piped_failure(input: impl BufRead, output: impl Write, errors: impl Write) -> Failure {
        let server = crate::testing::server("http://127.0.0.1:1");
        piped_shell(&server, input, output, errors).unwrap_err()
    }

    #[test]
    fn a_piped_shell_says_which_stream_failed() {
        let full = || Full {
            kind: io::ErrorKind::StorageFull,
        };
        // `\?` prints to the output, `\nope` to the errors.
        let failure = piped_failure(&b"\\?\n"[..], full(), Vec::new());
        assert!(matches!(failure, Failure::WritingAnswer(_)), "{failure}");
        let failure = piped_failure(&b"\\nope\n"[..], Vec::new(), full());
        assert!(matches!(failure, Failure::WritingAnswer(_)), "{failure}");
        // A writer that takes no byte fails the write itself.
        let failure = piped_failure(&b"\\?\n"[..], &mut [][..], Vec::new());
        assert!(matches!(failure, Failure::WritingAnswer(_)), "{failure}");
        let failure = piped_failure(io::BufReader::new(Broken), Vec::new(), Vec::new());
        assert!(matches!(failure, Failure::ReadingCommands(_)), "{failure}");
        let failure = piped_failure(&b"\\nope\n"[..], Vec::new(), Vec::new());
        assert!(matches!(failure, Failure::CommandsFailed(1)), "{failure}");
        let server = crate::testing::server("http://127.0.0.1:1");
        assert!(piped_shell(&server, &b"\\?\n"[..], Vec::new(), Vec::new()).is_ok());
    }

    fn refused(status_line: &str) -> Failure {
        Failure::Client(ClientError::Refused {
            url: "u".into(),
            status_line: status_line.into(),
            body: String::new(),
        })
    }

    /// Each failure about the DSN or libpq's settings says which.
    #[test]
    fn dsn_failures_say_what_failed() {
        let cases = [
            (
                Failure::Dsn("invalid connection option \"...\"".into()),
                "DSN: invalid connection option \"...\"",
            ),
            (
                Failure::StrayAt,
                "DSN has an @ past its host; percent-encode @, ? and / in the password as \
                 %40, %3F and %2F",
            ),
            (
                Failure::BadPort,
                "DSN has a port that is not a number; if it is a password, write \
                 user:password@host and percent-encode @, ? and / in it",
            ),
            (
                Failure::EmptyDsnFile("/run/secrets/dsn".into()),
                "the DSN file /run/secrets/dsn is empty",
            ),
            (
                Failure::Libpq("invalid sslmode value: \"x\"".into()),
                "libpq: invalid sslmode value: \"x\"",
            ),
        ];
        for (failure, said) in cases {
            assert_eq!(failure.to_string(), said);
        }
    }

    /// A raw `@` or `/` in the password of a URL is refused: libpq would
    /// read a part of the password as the host or the database. A
    /// percent-encoded password, an `@` in the query and `key=value` text
    /// are taken.
    #[test]
    fn a_raw_at_or_slash_in_a_url_password_is_refused() {
        for refused in [
            "postgres://straum:p@ss@db.example.com/app",
            "postgresql://u:pa/ss@evil/taxi",
            "postgres://u:a@b/c@h/db",
            "postgres://straum:S3cretPw/app",
            "postgres://u:p?x@y@h/db",
        ] {
            assert!(stray_at(refused).is_some(), "{refused}");
        }
        for taken in [
            "postgres://straum:p%40ss%2Fx@db.example.com/app",
            "postgres://u:p?x@h/db",
            "postgres://u@h/db?application_name=a@b",
            "postgres://h1:5432,h2:5433/db",
            "postgres://u@[::1]:5432/db",
            "postgres://h/db",
            "host=h password='p@ss/x@y'",
            "",
        ] {
            assert!(stray_at(taken).is_none(), "{taken}");
        }
    }

    #[test]
    fn a_bad_port_with_no_sign_in_never_shows_the_password() {
        let dsn = "postgres://straum:S3cretPw/app";
        let failure = stray_at(dsn).unwrap();
        assert!(matches!(failure, Failure::BadPort));
        let said = failure.to_string();
        assert!(
            said.starts_with("DSN has a port that is not a number"),
            "{said}"
        );
        assert!(!said.contains("S3cretPw"), "{said}");
    }

    /// A raw `@` past the host keeps its own message, not the port one.
    #[test]
    fn a_stray_at_past_the_host_says_so() {
        let failure = stray_at("postgres://straum:p@ss@db.example.com/app").unwrap();
        assert!(matches!(failure, Failure::StrayAt));
        assert!(
            failure
                .to_string()
                .starts_with("DSN has an @ past its host")
        );
    }

    /// With no limit, a watch that can't read memory ends only itself.
    /// With a limit, it ends Straum.
    #[test]
    fn an_unreadable_figure_ends_straum_only_with_a_limit() {
        let path = env::temp_dir().join(format!("straum-watch-{}", process::id()));
        fs::write(&path, "Name:\tstraum\n").unwrap();
        let status = || memory::Resident::Status {
            path: path.to_str().unwrap().to_owned(),
            file: fs::File::open(&path).unwrap(),
        };
        let readings = MemoryReadings::default();
        assert!(!watch_memory(&status(), None, &readings));
        assert!(watch_memory(&status(), Some(1 << 20), &readings));
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn the_out_file_is_created_with_mode_0600() {
        use std::os::unix::fs::PermissionsExt;
        let path = env::temp_dir().join(format!("straum-out-{}.sql", process::id()));
        let name = path.to_str().unwrap();
        write_or_print(Some(name), "PASSWORD 'x'").unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        fs::remove_file(&path).unwrap();
        assert_eq!(mode & 0o777, 0o600);
        assert!(write_or_print(Some("/no/such/dir/out.sql"), "x").is_err());
    }

    #[test]
    fn not_ready_exits_with_its_own_code() {
        let loading = refused("HTTP/1.1 503 Service Unavailable");
        assert_eq!(loading.exit_code(), ExitCode::from(NOT_READY));
        assert_eq!(Failure::NotReady.exit_code(), ExitCode::from(NOT_READY));
        assert!(HELP.contains(&format!("{USAGE_FAILURE} a command line misused")));
        assert!(HELP.contains(&format!("{NOT_READY} Straum not\nready")));
        let wrong = refused("HTTP/1.1 400 Bad Request");
        assert_eq!(wrong.exit_code(), ExitCode::FAILURE);
        assert_eq!(Failure::Dsn(String::new()).exit_code(), ExitCode::FAILURE);
    }

    /// A damaged save file, one of another layout and an I/O error each exit
    /// with a code of its own, and the help names each code.
    #[test]
    fn save_file_failures_exit_with_their_own_codes() {
        let failure = |error| Failure::SaveFile {
            path: "save".into(),
            error,
        };
        let damaged = failure(ReadError::Corrupt(straum_disk::Corrupt {
            problem: straum_disk::Problem::FrameCrc,
            offset: 152,
            section: Some(1),
            frame: Some(0),
        }));
        assert_eq!(damaged.exit_code(), ExitCode::from(DAMAGED));
        assert_eq!(
            damaged.to_string(),
            "save: damaged file: the CRC of the frame does not match at byte 152, section 1, frame 0"
        );
        let unsupported = failure(ReadError::Unsupported(straum_disk::Unsupported::Version {
            found: 2,
        }));
        assert_eq!(unsupported.exit_code(), ExitCode::from(UNSUPPORTED));
        let unread = failure(ReadError::Io(gone()));
        assert_eq!(unread.exit_code(), ExitCode::FAILURE);
        assert_eq!(unread.to_string(), "save: cannot read the file: gone");
        assert!(HELP.contains(&format!("{DAMAGED} a damaged save file")));
        assert!(HELP.contains(&format!("{UNSUPPORTED} a save file of\na layout")));
        let codes = [USAGE_FAILURE, NOT_READY, DAMAGED, UNSUPPORTED, 1];
        for (at, code) in codes.iter().enumerate() {
            assert!(!codes[at + 1..].contains(code), "{code} twice");
        }
    }

    const TOO_MANY_ROWS: &str = "HTTP/1.1 400 Bad Request\r\n\r\n\
        the answer has 100001 rows, past the 100000 an ask may get; narrow the ask\n";

    const BUSY: &str = "HTTP/1.1 503 Service Unavailable\r\n\r\n\
        busy: every core is answering an ask; ask again shortly\n";

    /// What `straum ask` fails with at a Straum that replies `reply`:
    /// the error it prints, and its exit code.
    fn ask_failure(reply: &'static str) -> (String, ExitCode) {
        let url = answering(POST_ASK, reply);
        let command = Command::Ask {
            server: server(&url),
            query: "SELECT \"x\"".into(),
            parameters: args("7 paid true"),
            output: Output::Text,
        };
        let failure = execute(command).unwrap_err();
        (
            failure.to_string().replace(&url, "URL"),
            failure.exit_code(),
        )
    }

    /// What `straum views` fails with at a Straum that replies `reply`.
    fn views_failure(reply: &'static str) -> (String, ExitCode) {
        let url = answering(GET_VIEWS, reply);
        let command = Command::Views {
            server: server(&url),
            output: Output::Text,
        };
        let failure = execute(command).unwrap_err();
        (
            failure.to_string().replace(&url, "URL"),
            failure.exit_code(),
        )
    }

    #[test]
    fn an_ask_past_the_row_cap_fails_with_its_reason() {
        let (said, code) = ask_failure(TOO_MANY_ROWS);
        assert_eq!(
            said,
            "URL answered \"HTTP/1.1 400 Bad Request\"\n\
             the answer has 100001 rows, past the 100000 an ask may get; narrow the ask"
        );
        assert_eq!(code, ExitCode::FAILURE);
        assert_ne!(code, ExitCode::from(NOT_READY));
    }

    #[test]
    fn a_busy_straum_exits_with_not_ready_and_says_busy() {
        let busy = "URL answered \"HTTP/1.1 503 Service Unavailable\"\n\
             busy: every core is answering an ask; ask again shortly";
        for (said, code) in [ask_failure(BUSY), views_failure(BUSY)] {
            assert_eq!(said, busy);
            assert_eq!(code, ExitCode::from(NOT_READY));
        }
        // Any other refusal of the views is a failure, not busy.
        let (said, code) = views_failure("HTTP/1.1 500 Internal Server Error\r\n\r\n");
        assert_eq!(said, "URL answered \"HTTP/1.1 500 Internal Server Error\"");
        assert_eq!(code, ExitCode::FAILURE);
    }
}
