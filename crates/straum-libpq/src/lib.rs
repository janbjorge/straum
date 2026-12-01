//! A connection to PostgreSQL through libpq, PostgreSQL's own C client,
//! built from source and linked static with OpenSSL. [`connect`] signs in
//! with the keys that it gets, and libpq takes each other key from the
//! service file or the environment, as for psql. A [`Connection`] then
//! runs simple queries, `COPY ... TO STDOUT` and a copy-both stream. Each
//! wait for the server is a poll of the socket. Thus a read can time out,
//! and a [`Closer`] on another thread can wake it. This crate holds no
//! rule of Straum's: `straum-pg` says which keys to give. Every `unsafe`
//! block of the PostgreSQL client is in this file (ADR-0013), and each
//! one says why it is sound.

#![deny(clippy::undocumented_unsafe_blocks)]

use std::cell::Cell;
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::fmt;
use std::io;
use std::net::{Shutdown, TcpStream};
use std::os::fd::BorrowedFd;
use std::ptr::{self, NonNull};
use std::time::Duration;

use pq_sys::{self as pq, ConnStatusType, ExecStatusType};

/// One row of a result, each value as text; `None` for a null.
pub type Row = Vec<Option<String>>;

/// What stops a call to libpq.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// An error that PostgreSQL sent: its SQLSTATE, and its message with
    /// its detail.
    Server { code: String, message: String },
    /// An error on the client's side, in libpq's words or this crate's,
    /// on one line.
    Libpq(String),
    /// The server sent nothing within the read timeout.
    TimedOut,
    /// The server ended a copy-both stream.
    CopyEnded,
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Server { code, message } => write!(formatter, "{message} ({code})"),
            Error::Libpq(text) => formatter.write_str(text),
            Error::TimedOut => {
                formatter.write_str("the server sent nothing within the read timeout")
            }
            Error::CopyEnded => formatter.write_str("the server ended the copy"),
        }
    }
}

impl std::error::Error for Error {}

/// An open connection. `Drop` calls `PQfinish`, which sends Terminate:
/// PostgreSQL then ends the session, and its temporary slot, at once.
pub struct Connection {
    raw: NonNull<pq::PGconn>,
    /// How long one wait for the server may take; `None` waits for as
    /// long as the server takes.
    read_timeout: Cell<Option<Duration>>,
}

// SAFETY: libpq lets a PGconn move between threads; `&mut self` keeps each
// call on one thread at a time.
unsafe impl Send for Connection {}

/// One `CopyData` message of the server, in the buffer that libpq
/// allocated for it. `Drop` frees the buffer.
pub struct CopyData {
    buffer: NonNull<c_char>,
    length: usize,
}

impl CopyData {
    /// The bytes of the message.
    pub fn data(&self) -> &[u8] {
        // SAFETY: libpq wrote `length` bytes at `buffer`, which lives until Drop.
        unsafe { std::slice::from_raw_parts(self.buffer.as_ptr().cast::<u8>(), self.length) }
    }
}

impl Drop for CopyData {
    fn drop(&mut self) {
        // SAFETY: PQgetCopyData allocated the buffer, and it is freed once.
        unsafe { pq::PQfreemem(self.buffer.as_ptr().cast::<c_void>()) }
    }
}

/// The socket of a connection, which another thread can shut to wake a
/// read that waits on it.
pub struct Closer(TcpStream);

impl Closer {
    /// Shuts the socket both ways.
    pub fn close(&self) {
        // A socket already shut, or closed, needs nothing more.
        let _ = self.0.shutdown(Shutdown::Both);
    }
}

/// A result of a query, cleared when dropped.
struct QueryResult(NonNull<pq::PGresult>);

impl Drop for QueryResult {
    fn drop(&mut self) {
        // SAFETY: the result is libpq's, and it is cleared once.
        unsafe { pq::PQclear(self.0.as_ptr()) }
    }
}

/// What libpq holds of a copy, without a wait.
enum Taken {
    Data(CopyData),
    /// No whole message yet.
    Waiting,
    /// The copy ended.
    Ended,
}

/// Connects with `parameters`, libpq's keys and values. A later key wins
/// over an earlier one. libpq takes each key that the parameters leave
/// out from the service file or the environment, as for psql.
pub fn connect(parameters: &[(&str, &str)]) -> Result<Connection, Error> {
    let arrays = Arrays::new(parameters)?;
    // SAFETY: both arrays end in null, and their texts outlive the call.
    let raw = unsafe { pq::PQconnectdbParams(arrays.keys.as_ptr(), arrays.values.as_ptr(), 0) };
    let raw = NonNull::new(raw).expect("libpq allocates a connection");
    let connection = Connection {
        raw,
        read_timeout: Cell::new(None),
    };
    if connection.status() != ConnStatusType::CONNECTION_OK {
        return Err(connection.libpq_error());
    }
    // libpq writes a notice of the start to stderr, as for psql; this
    // keeps the notices after it silent.
    // SAFETY: a live PGconn; `silent` keeps no state.
    unsafe { pq::PQsetNoticeProcessor(raw.as_ptr(), Some(silent), ptr::null_mut()) };
    Ok(connection)
}

/// The value that libpq gives `key` when a connection leaves it out: from
/// the service file that `PGSERVICE` names, else from the key's environment
/// variable. `None` when neither sets it, or sets it empty.
pub fn default_value(key: &str) -> Option<String> {
    for option in defaults() {
        if option.key == key {
            return match option.value {
                Some(text) if !text.is_empty() => Some(text),
                _ => None,
            };
        }
    }
    None
}

/// The environment variables that libpq reads: one for each key that has
/// one, and those it reads apart from the keys.
pub fn environment_variables() -> Vec<String> {
    let mut variables = Vec::new();
    for option in defaults() {
        if let Some(variable) = option.variable {
            variables.push(variable);
        }
    }
    for variable in [
        "PGSERVICEFILE",
        "PGSYSCONFDIR",
        "PGTZ",
        "PGDATESTYLE",
        "PGGEQO",
    ] {
        variables.push(variable.to_owned());
    }
    variables
}

/// One key of libpq's, as `PQconndefaults` gives it.
struct DefaultOption {
    key: String,
    /// The environment variable that sets the key, if one does.
    variable: Option<String>,
    /// The value from the service file or the variable, else libpq's own.
    value: Option<String>,
}

/// Each key of libpq's, with its variable and its value when a connection
/// leaves it out. libpq reads the service file and the environment again
/// at each call.
fn defaults() -> Vec<DefaultOption> {
    // SAFETY: no arguments; libpq allocates the array.
    let array = unsafe { pq::PQconndefaults() };
    let array = NonNull::new(array).expect("libpq allocates its defaults");
    let mut options = Vec::new();
    let mut option = array.as_ptr();
    loop {
        // SAFETY: the array ends with an option whose keyword is null, and
        // `option` has not passed it.
        let entry = unsafe { &*option };
        let Some(key) = owned(entry.keyword) else {
            break;
        };
        options.push(DefaultOption {
            key,
            variable: owned(entry.envvar),
            value: owned(entry.val),
        });
        // SAFETY: the option with the null keyword is still ahead.
        option = unsafe { option.add(1) };
    }
    // SAFETY: the array that PQconndefaults allocated, freed once.
    unsafe { pq::PQconninfoFree(array.as_ptr()) };
    options
}

impl Connection {
    /// Runs one simple query and returns every row of its results, so it
    /// suits a small result. After an error the rest of the results are
    /// read, so the connection stays usable; the first error is the one
    /// returned.
    pub fn rows(&mut self, sql: &str) -> Result<Vec<Row>, Error> {
        self.send_query(sql)?;
        let mut rows = Vec::new();
        self.results(&mut rows)?;
        Ok(rows)
    }

    /// Runs one simple query and drops any rows.
    pub fn execute(&mut self, sql: &str) -> Result<(), Error> {
        self.rows(sql).map(drop)
    }

    /// Runs a `COPY ... TO STDOUT` and calls `each` with every `CopyData` as
    /// it comes, so a caller holds one message at a time. After an error
    /// the connection is in the copy still; drop it.
    // `E`: the caller's own error, which a failed `each` returns unchanged.
    pub fn copy_out<E: From<Error>>(
        &mut self,
        sql: &str,
        mut each: impl FnMut(&[u8]) -> Result<(), E>,
    ) -> Result<(), E> {
        self.start_copy(sql, ExecStatusType::PGRES_COPY_OUT)?;
        while let Some(data) = self.next_copy_data()? {
            each(data.data())?;
        }
        self.results(&mut Vec::new())?;
        Ok(())
    }

    /// Sends a command that starts a copy-both stream, such as
    /// `START_REPLICATION`, and waits until the server starts it.
    pub fn copy_both(&mut self, command: &str) -> Result<(), Error> {
        self.start_copy(command, ExecStatusType::PGRES_COPY_BOTH)
    }

    /// Sends `data` as one `CopyData` message on a copy-both stream.
    pub fn send_copy_data(&mut self, data: &[u8]) -> Result<(), Error> {
        let length = c_int::try_from(data.len())
            .map_err(|_| Error::Libpq("a message is too long for libpq".to_owned()))?;
        // SAFETY: a live PGconn, and `length` bytes at `data`.
        let queued = unsafe { pq::PQputCopyData(self.raw.as_ptr(), data.as_ptr().cast(), length) };
        // SAFETY: a live PGconn in blocking mode, so 0 means all is sent.
        if queued != 1 || unsafe { pq::PQflush(self.raw.as_ptr()) } != 0 {
            return Err(self.libpq_error());
        }
        Ok(())
    }

    /// The next `CopyData` of a copy-both stream, or `None` if none came
    /// within the read timeout. The end of the stream is an error: the
    /// server's, else [`Error::CopyEnded`].
    pub fn try_read(&mut self) -> Result<Option<CopyData>, Error> {
        if let Some(data) = self.ready_copy_data()? {
            return Ok(Some(data));
        }
        match self.wait() {
            Err(Error::TimedOut) => return Ok(None),
            waited => waited?,
        }
        self.consume()?;
        self.ready_copy_data()
    }

    /// How long each wait for the server may take before the read gives
    /// up; `None` waits for as long as the server takes.
    pub fn set_read_timeout(&self, timeout: Option<Duration>) {
        self.read_timeout.set(timeout);
    }

    /// A handle that can shut the socket from another thread.
    pub fn closer(&self) -> io::Result<Closer> {
        let socket = self.socket();
        if socket < 0 {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "the connection has no socket",
            ));
        }
        // SAFETY: libpq keeps the socket open while the connection lives;
        // the clone is a descriptor of its own.
        let socket = unsafe { BorrowedFd::borrow_raw(socket) }.try_clone_to_owned()?;
        Ok(Closer(TcpStream::from(socket)))
    }

    fn status(&self) -> ConnStatusType {
        // SAFETY: a live PGconn.
        unsafe { pq::PQstatus(self.raw.as_ptr()) }
    }

    fn socket(&self) -> c_int {
        // SAFETY: a live PGconn.
        unsafe { pq::PQsocket(self.raw.as_ptr()) }
    }

    /// libpq's last error on this connection, on one line.
    fn libpq_error(&self) -> Error {
        // SAFETY: a live PGconn; the text lives until the next call on it.
        let text = owned(unsafe { pq::PQerrorMessage(self.raw.as_ptr()) });
        Error::Libpq(one_line(&text.unwrap_or_default()))
    }

    fn send_query(&mut self, sql: &str) -> Result<(), Error> {
        let sql =
            CString::new(sql).map_err(|_| Error::Libpq("a query holds a NUL byte".to_owned()))?;
        // SAFETY: a live PGconn and a query that ends in NUL.
        if unsafe { pq::PQsendQuery(self.raw.as_ptr(), sql.as_ptr()) } == 0 {
            return Err(self.libpq_error());
        }
        Ok(())
    }

    /// Reads what the socket holds into libpq's buffer.
    fn consume(&mut self) -> Result<(), Error> {
        // SAFETY: a live PGconn.
        if unsafe { pq::PQconsumeInput(self.raw.as_ptr()) } == 0 {
            return Err(self.libpq_error());
        }
        Ok(())
    }

    /// Waits until the socket has bytes to read, or the read timeout
    /// passes.
    fn wait(&self) -> Result<(), Error> {
        if self.tls_pending() {
            return Ok(());
        }
        let socket = self.socket();
        if socket < 0 {
            return Err(self.libpq_error());
        }
        let end = match self.read_timeout.get() {
            None => -1,
            Some(timeout) => {
                let timeout = pq::pg_usec_time_t::try_from(timeout.as_micros())
                    .unwrap_or(pq::pg_usec_time_t::MAX);
                // SAFETY: no arguments.
                unsafe { pq::PQgetCurrentTimeUSec() }.saturating_add(timeout)
            }
        };
        let ready = loop {
            // SAFETY: plain values, and a socket that libpq keeps open.
            let ready = unsafe { pq::PQsocketPoll(socket, 1, 0, end) };
            if ready >= 0 || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                break ready;
            }
        };
        match ready {
            0 => Err(Error::TimedOut),
            ready if ready > 0 => Ok(()),
            _ => Err(Error::Libpq(io::Error::last_os_error().to_string())),
        }
    }

    /// Whether OpenSSL holds bytes of a record that libpq has not taken:
    /// a poll of the socket can't see them. libpq's own waits ask the same.
    fn tls_pending(&self) -> bool {
        // SAFETY: a live PGconn, and a name that ends in NUL.
        let tls = unsafe { pq::PQsslStruct(self.raw.as_ptr(), c"OpenSSL".as_ptr()) };
        if tls.is_null() {
            return false;
        }
        // SAFETY: libpq names it OpenSSL's SSL, which lives as long as the connection.
        unsafe { openssl_sys::SSL_pending(tls.cast()) > 0 }
    }

    /// The next result of the query sent, waiting for it; `None` once
    /// every result came.
    fn next_result(&mut self) -> Result<Option<QueryResult>, Error> {
        loop {
            // SAFETY: a live PGconn.
            if unsafe { pq::PQisBusy(self.raw.as_ptr()) } == 0 {
                // SAFETY: a live PGconn that is not busy, so this does not wait.
                let result = unsafe { pq::PQgetResult(self.raw.as_ptr()) };
                return Ok(NonNull::new(result).map(QueryResult));
            }
            self.wait()?;
            self.consume()?;
        }
    }

    /// Reads the results of the query sent until the last, and adds their
    /// rows to `rows`. The first error is the one returned: after a FATAL
    /// error the server hangs up, and its error says why, not the hang-up.
    fn results(&mut self, rows: &mut Vec<Row>) -> Result<(), Error> {
        let mut first_error = None;
        loop {
            let result = match self.next_result() {
                Ok(Some(result)) => result,
                Ok(None) => break,
                Err(error) => return Err(first_error.unwrap_or(error)),
            };
            match result.status() {
                ExecStatusType::PGRES_TUPLES_OK => result.push_rows(rows)?,
                ExecStatusType::PGRES_COMMAND_OK | ExecStatusType::PGRES_EMPTY_QUERY => {}
                // libpq gives the result of a copy again at each call.
                ExecStatusType::PGRES_COPY_OUT
                | ExecStatusType::PGRES_COPY_IN
                | ExecStatusType::PGRES_COPY_BOTH => {
                    return Err(Error::Libpq("the query started a copy".to_owned()));
                }
                _ => {
                    if first_error.is_none() {
                        first_error = Some(result.error());
                    }
                }
            }
        }
        match first_error {
            None => Ok(()),
            Some(error) => Err(error),
        }
    }

    /// Sends `sql` and reads its first result, which must start a copy of
    /// the `wanted` kind. Any other result is the error, and the results
    /// after it are read.
    fn start_copy(&mut self, sql: &str, wanted: ExecStatusType) -> Result<(), Error> {
        self.send_query(sql)?;
        let error = match self.next_result()? {
            Some(result) if result.status() == wanted => return Ok(()),
            Some(result) if result.status() == ExecStatusType::PGRES_FATAL_ERROR => result.error(),
            _ => Error::Libpq("the server started no copy".to_owned()),
        };
        // The error above says more than any after it.
        let _ = self.results(&mut Vec::new());
        Err(error)
    }

    /// What libpq holds of a copy now, without a wait.
    fn take_copy_data(&mut self) -> Result<Taken, Error> {
        let mut buffer = ptr::null_mut();
        // SAFETY: a live PGconn; async, so the call does not wait.
        let length = unsafe { pq::PQgetCopyData(self.raw.as_ptr(), &raw mut buffer, 1) };
        match length {
            0 => Ok(Taken::Waiting),
            -1 => Ok(Taken::Ended),
            length if length > 0 => {
                let buffer = NonNull::new(buffer).expect("PQgetCopyData gives the buffer it fills");
                let length = usize::try_from(length).expect("a length above 0");
                Ok(Taken::Data(CopyData { buffer, length }))
            }
            _ => Err(self.libpq_error()),
        }
    }

    /// The next `CopyData` of a copy, waiting for it; `None` once the copy
    /// ended.
    fn next_copy_data(&mut self) -> Result<Option<CopyData>, Error> {
        loop {
            match self.take_copy_data()? {
                Taken::Data(data) => return Ok(Some(data)),
                Taken::Ended => return Ok(None),
                Taken::Waiting => {
                    self.wait()?;
                    self.consume()?;
                }
            }
        }
    }

    /// The `CopyData` that libpq holds whole, if any, on a copy-both
    /// stream. The end of the stream is an error.
    fn ready_copy_data(&mut self) -> Result<Option<CopyData>, Error> {
        match self.take_copy_data()? {
            Taken::Data(data) => Ok(Some(data)),
            Taken::Waiting => Ok(None),
            Taken::Ended => Err(self.ended()),
        }
    }

    /// Why a copy-both stream ended: the server's error, if it sent one.
    fn ended(&mut self) -> Error {
        match self.next_result() {
            Ok(Some(result)) if result.status() == ExecStatusType::PGRES_FATAL_ERROR => {
                result.error()
            }
            Ok(_) => Error::CopyEnded,
            Err(error) => error,
        }
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        // SAFETY: a live PGconn, finished once.
        unsafe { pq::PQfinish(self.raw.as_ptr()) }
    }
}

impl QueryResult {
    fn status(&self) -> ExecStatusType {
        // SAFETY: a live result.
        unsafe { pq::PQresultStatus(self.0.as_ptr()) }
    }

    fn field(&self, code: u8) -> Option<String> {
        // SAFETY: a live result; the text lives as long as it.
        owned(unsafe { pq::PQresultErrorField(self.0.as_ptr(), c_int::from(code)) })
    }

    /// The error that the result holds: the server's, with its SQLSTATE,
    /// else libpq's own words.
    fn error(&self) -> Error {
        let Some(code) = self.field(pq::PG_DIAG_SQLSTATE) else {
            // SAFETY: a live result; the text lives as long as it.
            let text = owned(unsafe { pq::PQresultErrorMessage(self.0.as_ptr()) });
            return Error::Libpq(one_line(&text.unwrap_or_default()));
        };
        let mut message = self.field(pq::PG_DIAG_MESSAGE_PRIMARY).unwrap_or_default();
        if let Some(detail) = self.field(pq::PG_DIAG_MESSAGE_DETAIL) {
            message = format!("{message}: {detail}");
        }
        Error::Server { code, message }
    }

    /// Adds each row of the result to `rows`.
    fn push_rows(&self, rows: &mut Vec<Row>) -> Result<(), Error> {
        // SAFETY: a live result.
        let (count, width) = unsafe {
            (
                pq::PQntuples(self.0.as_ptr()),
                pq::PQnfields(self.0.as_ptr()),
            )
        };
        for row in 0..count {
            let mut values = Vec::new();
            for field in 0..width {
                values.push(self.value(row, field)?);
            }
            rows.push(values);
        }
        Ok(())
    }

    /// The value of `field` in `row` as text; `None` for a null.
    fn value(&self, row: c_int, field: c_int) -> Result<Option<String>, Error> {
        let raw = self.0.as_ptr();
        // SAFETY: a live result, and a row and field in range.
        if unsafe { pq::PQgetisnull(raw, row, field) } == 1 {
            return Ok(None);
        }
        // SAFETY: a live result, and a row and field in range.
        let length = unsafe { pq::PQgetlength(raw, row, field) };
        // SAFETY: a live result, and a row and field in range.
        let value = unsafe { pq::PQgetvalue(raw, row, field) };
        let length = usize::try_from(length).unwrap_or(0);
        // SAFETY: libpq holds `length` bytes at `value` while the result lives.
        let bytes = unsafe { std::slice::from_raw_parts(value.cast::<u8>(), length) };
        match std::str::from_utf8(bytes) {
            Ok(text) => Ok(Some(text.to_owned())),
            Err(_) => Err(Error::Libpq(
                "the server sent a value that is not UTF-8".to_owned(),
            )),
        }
    }
}

/// Keys and values as libpq takes them: two arrays of pointers into
/// `_texts`, each ending in null.
struct Arrays {
    _texts: Vec<CString>,
    keys: Vec<*const c_char>,
    values: Vec<*const c_char>,
}

impl Arrays {
    fn new(parameters: &[(&str, &str)]) -> Result<Arrays, Error> {
        let mut texts = Vec::new();
        let mut keys = Vec::new();
        let mut values = Vec::new();
        for (key, value) in parameters {
            let key = c_text(key)?;
            let value = c_text(value)?;
            keys.push(key.as_ptr());
            values.push(value.as_ptr());
            texts.push(key);
            texts.push(value);
        }
        keys.push(ptr::null());
        values.push(ptr::null());
        Ok(Arrays {
            _texts: texts,
            keys,
            values,
        })
    }
}

fn c_text(text: &str) -> Result<CString, Error> {
    CString::new(text)
        .map_err(|_| Error::Libpq("a connection key or value holds a NUL byte".to_owned()))
}

/// A copy of a text that ends in NUL and that libpq owns; `None` for null.
fn owned(text: *const c_char) -> Option<String> {
    if text.is_null() {
        return None;
    }
    // SAFETY: libpq's texts end in NUL.
    Some(
        unsafe { CStr::from_ptr(text) }
            .to_string_lossy()
            .into_owned(),
    )
}

/// The labels after which libpq writes two spaces, as in `FATAL:  `.
const LABELS: [&str; 6] = ["ERROR", "FATAL", "PANIC", "WARNING", "DETAIL", "HINT"];

/// libpq's text, whose lines end in newlines and start with tabs, as one
/// line. One space stays after each of the [`LABELS`].
fn one_line(text: &str) -> String {
    let mut joined = String::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if !joined.is_empty() {
            joined.push(' ');
        }
        joined.push_str(line);
    }
    for label in LABELS {
        joined = joined.replace(&format!("{label}:  "), &format!("{label}: "));
    }
    joined
}

/// Drops a notice of the server: a caller has no use for one.
unsafe extern "C" fn silent(_: *mut c_void, _: *const c_char) {}

#[cfg(test)]
mod tests {
    use std::process::Command;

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
    /// nothing reaches a server, and no file of the tester's is read.
    const EXPLICIT: [(&str, &str); 7] = [
        ("host", "127.0.0.1"),
        ("port", "1"),
        ("user", "straum"),
        ("dbname", "straum"),
        ("password", "straum"),
        ("passfile", "/nonexistent"),
        ("sslmode", "disable"),
    ];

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

    /// A run of `test` alone in this binary, with no variable that starts
    /// with PG but `variables`.
    fn run_alone(test: &str, variables: &[(&str, &str)]) -> Command {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command.args(["--exact", test]);
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("PG") {
                command.env_remove(name);
            }
        }
        command.envs(variables.iter().copied());
        command
    }

    /// libpq's variables are those of its keys and the few it reads apart
    /// from them; a variable of the server's is none of them.
    #[test]
    fn libpq_names_its_variables() {
        let variables = environment_variables();
        for read in ["PGHOST", "PGSERVICE", "PGSSLCERT", "PGSERVICEFILE", "PGTZ"] {
            assert!(variables.iter().any(|name| name == read), "{read}");
        }
        assert!(!variables.iter().any(|name| name == "PGDATA"));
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
        let test = "tests::the_environment_is_the_tests_own";
        let output = run_alone(test, &[("PGDATA", "/nonexistent")])
            .output()
            .unwrap();
        let printed = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{printed}");
        let output = run_alone(test, &[("PGSERVICE", "nonexistent")])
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

    /// A key that no variable sets has libpq's own default, or none.
    #[test]
    fn defaults_come_from_libpq() {
        environment_is_overridden();
        assert_eq!(default_value("replication"), None);
        assert_eq!(default_value("no_such_key"), None);
    }

    /// The default of `connect_timeout` is `PGCONNECT_TIMEOUT` when it is
    /// set, and none when it is not. A test starts this one with the
    /// variable set and unset.
    #[test]
    fn a_default_follows_its_variable() {
        environment_is_overridden();
        let set = match std::env::var("PGCONNECT_TIMEOUT") {
            Ok(value) if !value.is_empty() => Some(value),
            _ => None,
        };
        assert_eq!(default_value("connect_timeout"), set);
    }

    /// A run of this binary with `PGCONNECT_TIMEOUT` set gets its value as
    /// the default, and a run without it gets none.
    #[test]
    fn the_environment_reaches_the_defaults() {
        for value in [Some("7"), None] {
            let mut variables = vec![(CHILD, "1")];
            if let Some(value) = value {
                variables.push(("PGCONNECT_TIMEOUT", value));
            }
            let test = "tests::a_default_follows_its_variable";
            let output = run_alone(test, &variables).output().unwrap();
            let printed = String::from_utf8_lossy(&output.stdout);
            assert!(output.status.success(), "{value:?}: {printed}");
            assert!(printed.contains("1 passed"), "{value:?}: {printed}");
        }
    }

    /// A value libpq refuses fails the connection before it reaches any
    /// server.
    #[test]
    fn a_value_libpq_refuses_fails_at_once() {
        environment_is_overridden();
        let mut parameters = EXPLICIT.to_vec();
        parameters.push(("sslmode", "sometimes"));
        let error = connect(&parameters).err().unwrap();
        assert_eq!(
            error,
            Error::Libpq("invalid sslmode value: \"sometimes\"".into())
        );
    }

    #[test]
    fn a_nul_byte_is_refused() {
        let error = connect(&[("host", "a\0b")]).err().unwrap();
        assert_eq!(
            error,
            Error::Libpq("a connection key or value holds a NUL byte".into())
        );
    }
}
