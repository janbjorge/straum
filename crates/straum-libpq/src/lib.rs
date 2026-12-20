//! A connection to PostgreSQL through libpq, PostgreSQL's own C client,
//! built from source and linked static with OpenSSL. A [`Conninfo`] is a
//! connection string as psql takes it. [`connect`] signs in with it, and
//! libpq takes each other key from the service file, the environment or
//! its defaults, as for psql.
//! [`Conninfo::resolve`] reads those keys the same way, without a
//! connection. A [`Connection`] then runs simple queries,
//! `COPY ... TO STDOUT` and a copy-both stream. Each wait for the server
//! is a poll of the socket. Thus a read can time out, and a [`Closer`] on
//! another thread can wake it. This crate holds no rule of Straum's:
//! `straum-pg` says which keys to give. Every `unsafe` block of the
//! PostgreSQL client is in this file (ADR-0013), and each one says why it
//! is sound.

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

// SAFETY: libpq lets a PGconn move between threads; its OpenSSL handle belongs to `raw`
// and moves with it, and `&mut self` keeps each call on one thread at a time.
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
// A `TcpStream` only holds the descriptor: its shutdown(2) shuts a Unix
// socket too.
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

/// A connection string, as psql takes it: a `postgres://` URL, or
/// `key=value` pairs. libpq has checked its form and its keys, not its
/// values. Empty, as `Default` gives it, it leaves each key to libpq.
/// [`Conninfo::with`] adds keys that win over it. It may hold a password,
/// so it has no `Display`, and its `Debug` shows none of it.
#[derive(Clone, Default)]
pub struct Conninfo {
    text: String,
    /// Keys of libpq's and their values, which go after `text`.
    keys: Vec<(String, String)>,
}

impl fmt::Debug for Conninfo {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Conninfo(..)")
    }
}

/// What libpq signs in with for a connection string, after the service
/// file, the environment, its defaults and the password file. Each
/// `Option` is `None` when nothing sets it, or sets it empty.
pub struct Resolved {
    pub user: String,
    pub password: Option<String>,
    /// The startup options, `options`.
    pub options: Option<String>,
    pub connect_timeout: Option<String>,
    /// `sslmode`, as libpq resolved it.
    pub sslmode: Option<String>,
    /// `hostaddr` if set, else `host`: each host or address that libpq tries.
    pub hosts: Option<String>,
}

/// A key and a value that libpq refuses only after it has read every
/// other key and the password file, and before it opens a socket.
const STOP: (&str, &str) = ("max_protocol_version", "straum-resolve");

/// The quoted texts of libpq's own that may come first in a message about
/// a connection string, as in `missing "=" after "..."`.
const LIBPQS_OWN_QUOTES: [&str; 2] = ["\"=\" ", "\"]\" "];

impl Conninfo {
    /// Checks `text` as libpq reads a connection string. The error never
    /// holds a part of `text`, which may be a password.
    pub fn parse(text: &str) -> Result<Conninfo, Error> {
        let c_string = c_text(text)?;
        let mut message = ptr::null_mut();
        // SAFETY: a text that ends in NUL, and a place for libpq's message.
        let options = unsafe { pq::PQconninfoParse(c_string.as_ptr(), &raw mut message) };
        if options.is_null() {
            let said = owned(message).unwrap_or_default();
            // SAFETY: libpq allocated the message, or left it null.
            unsafe { pq::PQfreemem(message.cast::<c_void>()) };
            return Err(Error::Libpq(without_the_string(&one_line(&said))));
        }
        // SAFETY: the array that PQconninfoParse allocated, freed once.
        unsafe { pq::PQconninfoFree(options) };
        Ok(Conninfo {
            text: text.to_owned(),
            keys: Vec::new(),
        })
    }

    /// This connection string with `keys` after it, each a key of libpq's
    /// and its value. A key here wins over the same key of the string, of
    /// a service file and of the environment.
    #[must_use]
    pub fn with(&self, keys: &[(&str, &str)]) -> Conninfo {
        let mut with = self.clone();
        for (key, value) in keys {
            with.keys.push(((*key).to_owned(), (*value).to_owned()));
        }
        with
    }

    /// The keys that libpq reads: the string as the first `dbname`, which
    /// libpq reads as a connection string, then the keys after it.
    fn parameters(&self) -> Vec<(&str, &str)> {
        let mut parameters = vec![("dbname", self.text.as_str())];
        for (key, value) in &self.keys {
            parameters.push((key.as_str(), value.as_str()));
        }
        parameters
    }

    /// What libpq would sign in with, read as a connection reads it, with
    /// no connection. libpq has no call for this. `PQconnectStartParams`
    /// reads every key, then `pqConnectOptions2` reads the password file
    /// and checks the values, `max_protocol_version` late. A value that
    /// it refuses ends the start there, and only `pqConnectDBStart`, after
    /// it, opens a socket. [`STOP`] is such a value.
    pub fn resolve(&self) -> Result<Resolved, Error> {
        let mut parameters = self.parameters();
        parameters.push(STOP);
        let arrays = Arrays::new(&parameters)?;
        // SAFETY: both arrays end in null, and their texts outlive the call.
        let raw =
            unsafe { pq::PQconnectStartParams(arrays.keys.as_ptr(), arrays.values.as_ptr(), 1) };
        // A connection that never started: Drop only frees it.
        let stopped = Connection {
            raw: NonNull::new(raw).expect("libpq allocates a connection"),
            read_timeout: Cell::new(None),
        };
        let (key, value) = STOP;
        let refused = Error::Libpq(format!("invalid {key} value: \"{value}\""));
        let error = stopped.libpq_error();
        if error != refused {
            return Err(error);
        }
        let mut resolved = Resolved {
            // SAFETY: a PGconn that libpq filled; the texts live until it is freed.
            user: owned(unsafe { pq::PQuser(raw) }).unwrap_or_default(),
            // SAFETY: as above.
            password: set(owned(unsafe { pq::PQpass(raw) })),
            options: None,
            connect_timeout: None,
            sslmode: None,
            hosts: None,
        };
        // SAFETY: as above; libpq allocates the array.
        for option in options(unsafe { pq::PQconninfo(raw) }) {
            match option.key.as_str() {
                "options" => resolved.options = set(option.value),
                "connect_timeout" => resolved.connect_timeout = set(option.value),
                "sslmode" => resolved.sslmode = set(option.value),
                "host" if resolved.hosts.is_none() => resolved.hosts = set(option.value),
                "hostaddr" if option.value.as_deref().is_some_and(|text| !text.is_empty()) => {
                    resolved.hosts = set(option.value);
                }
                _ => {}
            }
        }
        Ok(resolved)
    }
}

/// Whether a connection can fall back to plain text, with no warning from
/// libpq: `sslmode` is `prefer` or `allow`, and a host is a TCP host that is
/// not a loopback address. A Unix socket directory starts with `/`.
#[must_use]
pub fn can_fall_back_to_plain_text(sslmode: &str, hosts: &str) -> bool {
    matches!(sslmode, "prefer" | "allow")
        && hosts.split(',').map(str::trim).any(|host| {
            !host.is_empty()
                && !host.starts_with('/')
                && host != "localhost"
                && !host
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback())
        })
}

/// libpq's message about a connection string, cut at the first part of
/// the string that it quotes, with `"..."` in its place. The text before
/// the first quote is libpq's own, and so is a first quoted `=` or `]`.
fn without_the_string(message: &str) -> String {
    let Some(first) = message.find('"') else {
        return message.to_owned();
    };
    let mut kept = first;
    for literal in LIBPQS_OWN_QUOTES {
        if message[first..].starts_with(literal) {
            kept = first + literal.len();
        }
    }
    let Some(next) = message[kept..].find('"') else {
        return message.to_owned();
    };
    format!("{}\"...\"", &message[..kept + next])
}

/// A value that libpq gave, `None` when it is empty.
fn set(value: Option<String>) -> Option<String> {
    value.filter(|text| !text.is_empty())
}

/// Connects with the keys of `info`. libpq takes each key that they leave
/// out from the service file, the environment or its defaults, as for
/// psql.
pub fn connect(info: &Conninfo) -> Result<Connection, Error> {
    let arrays = Arrays::new(&info.parameters())?;
    // SAFETY: both arrays end in null, and their texts outlive the call;
    // 1 reads the first dbname as a connection string.
    let raw = unsafe { pq::PQconnectdbParams(arrays.keys.as_ptr(), arrays.values.as_ptr(), 1) };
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

/// The environment variables that libpq reads: one for each key that has
/// one, and those it reads apart from the keys.
pub fn environment_variables() -> Vec<String> {
    let mut variables = Vec::new();
    // SAFETY: no arguments; libpq allocates the array.
    for option in options(unsafe { pq::PQconndefaults() }) {
        if let Some(variable) = option.variable {
            variables.push(variable);
        }
    }
    for variable in [
        "PGREQUIRESSL",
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

/// One key of libpq's, as `PQconndefaults` or `PQconninfo` gives it.
struct KeyOption {
    key: String,
    /// The environment variable that sets the key, if one does.
    variable: Option<String>,
    value: Option<String>,
}

/// Each key of libpq's in `array`, which libpq allocated, and which this
/// frees.
fn options(array: *mut pq::PQconninfoOption) -> Vec<KeyOption> {
    let array = NonNull::new(array).expect("libpq allocates the keys");
    let mut options = Vec::new();
    let mut option = array.as_ptr();
    loop {
        // SAFETY: the array ends with an option whose keyword is null, and
        // `option` has not passed it.
        let entry = unsafe { &*option };
        let Some(key) = owned(entry.keyword) else {
            break;
        };
        options.push(KeyOption {
            key,
            variable: owned(entry.envvar),
            value: owned(entry.val),
        });
        // SAFETY: the option with the null keyword is still ahead.
        option = unsafe { option.add(1) };
    }
    // SAFETY: the array that libpq allocated, freed once.
    unsafe { pq::PQconninfoFree(array.as_ptr()) };
    options
}

impl Connection {
    /// Runs one simple query and returns every row of its results, so it
    /// suits a small result. After an error the rest of the results are
    /// read, so the connection stays usable; the first error is the one
    /// returned. A query that starts a copy is the exception: the
    /// connection is in the copy still, so drop it.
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
        loop {
            let mut taken = self.take_copy_data()?;
            if matches!(taken, Taken::Waiting) {
                self.consume()?;
                taken = self.take_copy_data()?;
            }
            match taken {
                Taken::Data(data) => each(data.data())?,
                Taken::Ended => break,
                Taken::Waiting => {
                    self.wait()?;
                    self.consume()?;
                }
            }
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
        self.consume()?;
        if let Some(data) = self.ready_copy_data()? {
            return Ok(Some(data));
        }
        let end = self.deadline();
        loop {
            match self.wait_until(end) {
                Err(Error::TimedOut) => return Ok(None),
                waited => waited?,
            }
            self.consume()?;
            if let Some(data) = self.ready_copy_data()? {
                return Ok(Some(data));
            }
        }
    }

    /// How long each wait for the server may take before the read gives
    /// up; `None` waits for as long as the server takes.
    pub fn set_read_timeout(&self, timeout: Option<Duration>) {
        self.read_timeout.set(timeout);
    }

    /// The socket of the server, or -1 once libpq closed it. libpq closes it
    /// on a failed read, so each use asks again.
    fn socket(&self) -> c_int {
        // SAFETY: a live PGconn.
        unsafe { pq::PQsocket(self.raw.as_ptr()) }
    }

    /// OpenSSL's SSL handle, or none once libpq freed it. libpq frees it
    /// on a failed read, so each use asks again.
    fn tls(&self) -> Option<NonNull<c_void>> {
        // SAFETY: a live PGconn, and a name that ends in NUL.
        NonNull::new(unsafe { pq::PQsslStruct(self.raw.as_ptr(), c"OpenSSL".as_ptr()) })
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

    /// The host of the server that the connection reached, as the
    /// connection string names it: a name, an address, or the directory
    /// of a Unix socket.
    pub fn host(&self) -> String {
        // SAFETY: a live PGconn; the text lives until the next call on it.
        owned(unsafe { pq::PQhost(self.raw.as_ptr()) }).unwrap_or_default()
    }

    /// The port of the server that the connection reached.
    pub fn port(&self) -> String {
        // SAFETY: a live PGconn; the text lives until the next call on it.
        owned(unsafe { pq::PQport(self.raw.as_ptr()) }).unwrap_or_default()
    }

    /// The IP address that the connection reached, of the addresses of
    /// its host; empty for a Unix socket.
    pub fn hostaddr(&self) -> String {
        // SAFETY: a live PGconn; the text lives until the next call on it.
        owned(unsafe { pq::PQhostaddr(self.raw.as_ptr()) }).unwrap_or_default()
    }

    fn status(&self) -> ConnStatusType {
        // SAFETY: a live PGconn.
        unsafe { pq::PQstatus(self.raw.as_ptr()) }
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
        self.wait_until(self.deadline())
    }

    /// The absolute deadline for the current read timeout, or -1 for no
    /// timeout.
    fn deadline(&self) -> pq::pg_usec_time_t {
        match self.read_timeout.get() {
            None => -1,
            Some(timeout) => {
                let timeout = pq::pg_usec_time_t::try_from(timeout.as_micros())
                    .unwrap_or(pq::pg_usec_time_t::MAX);
                // SAFETY: no arguments.
                unsafe { pq::PQgetCurrentTimeUSec() }.saturating_add(timeout)
            }
        }
    }

    /// Waits until the socket has bytes to read, or `end` passes.
    fn wait_until(&self, end: pq::pg_usec_time_t) -> Result<(), Error> {
        if self.tls_pending() {
            return Ok(());
        }
        let socket = self.socket();
        if socket < 0 {
            return Err(self.libpq_error());
        }
        let ready = loop {
            // SAFETY: plain values, and a socket that libpq has not closed.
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
    /// This is a guard only. In libpq 19.0, each `pqReadData` that returns
    /// bytes moves all of them into libpq's buffer (fe-misc.c:634, 916).
    fn tls_pending(&self) -> bool {
        let Some(tls) = self.tls() else {
            return false;
        };
        // SAFETY: libpq names it OpenSSL's SSL, which stays until the next
        // call that can fail a read; none runs in this call.
        unsafe { openssl_sys::SSL_pending(tls.as_ptr().cast()) > 0 }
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
                ExecStatusType::PGRES_TUPLES_OK => {
                    if let Err(error) = result.push_rows(rows) {
                        first_error.get_or_insert(error);
                    }
                }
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
        // A name in the text can hold a newline, which would fake a log line.
        let message = one_line(&message);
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
        rows.reserve(usize::try_from(count).unwrap_or(0));
        let column_count = usize::try_from(width).unwrap_or(0);
        for row in 0..count {
            let mut values = Vec::with_capacity(column_count);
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
mod tests;

#[cfg(test)]
mod wire_tests {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::thread;

    use super::*;

    fn message(tag: u8, body: &[u8]) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(1 + 4 + body.len());
        bytes.push(tag);
        let length = u32::try_from(body.len() + 4).unwrap();
        bytes.extend_from_slice(&length.to_be_bytes());
        bytes.extend_from_slice(body);
        bytes
    }

    fn read_startup(stream: &mut TcpStream) {
        let mut header = [0_u8; 4];
        stream.read_exact(&mut header).unwrap();
        let length = usize::try_from(u32::from_be_bytes(header)).unwrap();
        let mut rest = vec![0_u8; length - 4];
        stream.read_exact(&mut rest).unwrap();
    }

    fn read_query(stream: &mut TcpStream) {
        let mut tag = [0_u8; 1];
        stream.read_exact(&mut tag).unwrap();
        assert_eq!(tag[0], b'Q');
        let mut header = [0_u8; 4];
        stream.read_exact(&mut header).unwrap();
        let length = usize::try_from(u32::from_be_bytes(header)).unwrap();
        let mut rest = vec![0_u8; length - 4];
        stream.read_exact(&mut rest).unwrap();
    }

    fn handshake(stream: &mut TcpStream) {
        read_startup(stream);
        stream
            .write_all(&message(b'R', &0_u32.to_be_bytes()))
            .unwrap();
        stream.write_all(&message(b'Z', b"I")).unwrap();
        stream.flush().unwrap();
    }

    fn row_description(columns: &[&str]) -> Vec<u8> {
        let mut body = u16::try_from(columns.len()).unwrap().to_be_bytes().to_vec();
        for name in columns {
            body.extend_from_slice(name.as_bytes());
            body.push(0);
            body.extend_from_slice(&[0_u8; 18]);
        }
        message(b'T', &body)
    }

    fn data_row(values: &[Option<&str>]) -> Vec<u8> {
        let mut body = u16::try_from(values.len()).unwrap().to_be_bytes().to_vec();
        for value in values {
            match value {
                None => body.extend_from_slice(&(-1_i32).to_be_bytes()),
                Some(text) => {
                    let length = i32::try_from(text.len()).unwrap();
                    body.extend_from_slice(&length.to_be_bytes());
                    body.extend_from_slice(text.as_bytes());
                }
            }
        }
        message(b'D', &body)
    }

    fn connect_local(port: u16) -> Connection {
        let dsn = format!(
            "host=127.0.0.1 port={port} user=straum dbname=straum \
             password='' passfile=/nonexistent sslmode=disable"
        );
        connect(&Conninfo::parse(&dsn).unwrap()).unwrap()
    }

    #[test]
    fn push_rows_presizes_and_reads_multiple_rows() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            handshake(&mut stream);
            read_query(&mut stream);
            stream
                .write_all(&row_description(&["a", "b", "c"]))
                .unwrap();
            stream
                .write_all(&data_row(&[Some("1"), None, Some("alpha")]))
                .unwrap();
            stream
                .write_all(&data_row(&[Some("2"), Some("mid"), Some("beta")]))
                .unwrap();
            stream
                .write_all(&data_row(&[None, Some(""), Some("gamma")]))
                .unwrap();
            stream
                .write_all(&data_row(&[Some("4"), Some("ok"), None]))
                .unwrap();
            stream.write_all(&message(b'C', b"SELECT 4\0")).unwrap();
            stream.write_all(&message(b'Z', b"I")).unwrap();
            stream.flush().unwrap();
        });
        let mut connection = connect_local(port);
        assert!(connection.socket() >= 0);
        assert!(connection.tls().is_none());
        let rows = connection.rows("SELECT 1").unwrap();
        assert_eq!(rows.len(), 4);
        assert!(rows.capacity() >= 4);
        for row in &rows {
            assert!(row.capacity() >= 3);
        }
        assert_eq!(
            rows,
            vec![
                vec![Some("1".to_owned()), None, Some("alpha".to_owned())],
                vec![
                    Some("2".to_owned()),
                    Some("mid".to_owned()),
                    Some("beta".to_owned())
                ],
                vec![None, Some(String::new()), Some("gamma".to_owned())],
                vec![Some("4".to_owned()), Some("ok".to_owned()), None],
            ]
        );
        drop(connection);
        server.join().unwrap();
    }

    #[test]
    fn try_read_reassembles_split_copy_data_and_times_out_when_idle() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let payload = vec![b'w'; 64];
        let copy_data = message(b'd', &payload);
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            handshake(&mut stream);
            read_query(&mut stream);
            stream.write_all(&message(b'W', &[0, 0, 0])).unwrap();
            stream.flush().unwrap();
            // Send a CopyData split across two writes with a gap between them.
            let split = copy_data.len() / 2;
            stream.write_all(&copy_data[..split]).unwrap();
            stream.flush().unwrap();
            thread::sleep(Duration::from_millis(15));
            stream.write_all(&copy_data[split..]).unwrap();
            stream.flush().unwrap();
            // Stay open and quiet so the next try_read hits its timeout.
            thread::sleep(Duration::from_millis(120));
        });
        let mut connection = connect_local(port);
        connection.copy_both("START_REPLICATION").unwrap();
        connection.set_read_timeout(Some(Duration::from_millis(200)));
        let received = connection.try_read().unwrap().expect("full CopyData");
        assert_eq!(received.data(), payload.as_slice());
        connection.set_read_timeout(Some(Duration::from_millis(30)));
        assert!(connection.try_read().unwrap().is_none());
        drop(connection);
        server.join().unwrap();
    }

    #[test]
    fn a_server_error_is_one_line() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            handshake(&mut stream);
            read_query(&mut stream);
            stream
                .write_all(&message(
                    b'E',
                    b"SERROR\0C42P01\0Mno\nrelation\0Dthe\ndetail\0\0",
                ))
                .unwrap();
            stream.write_all(&message(b'Z', b"I")).unwrap();
            stream.flush().unwrap();
        });
        let mut connection = connect_local(port);
        match connection.rows("SELECT 1") {
            Err(Error::Server { code, message }) => {
                assert_eq!(code, "42P01");
                assert_eq!(message, "no relation: the detail");
            }
            other => panic!("{other:?}"),
        }
        drop(connection);
        server.join().unwrap();
    }

    #[test]
    fn a_failed_read_leaves_no_socket_to_use() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            handshake(&mut stream);
        });
        let mut connection = connect_local(port);
        assert!(connection.socket() >= 0);
        server.join().unwrap();
        assert!(connection.rows("SELECT 1").is_err());
        assert!(connection.socket() < 0);
        assert!(!connection.tls_pending());
    }

    #[test]
    fn copy_out_reads_buffered_and_streamed_chunks() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            handshake(&mut stream);
            read_query(&mut stream);
            stream.write_all(&message(b'H', &[0, 0, 0])).unwrap();
            stream.write_all(&message(b'd', b"first\n")).unwrap();
            stream.write_all(&message(b'd', b"second\n")).unwrap();
            stream.write_all(&message(b'c', &[])).unwrap();
            stream.write_all(&message(b'C', b"COPY 2\0")).unwrap();
            stream.write_all(&message(b'Z', b"I")).unwrap();
            stream.flush().unwrap();
        });
        let mut connection = connect_local(port);
        let mut seen = Vec::new();
        connection
            .copy_out("COPY t TO STDOUT", |chunk| -> Result<(), Error> {
                seen.push(chunk.to_vec());
                Ok(())
            })
            .unwrap();
        assert_eq!(seen, vec![b"first\n".to_vec(), b"second\n".to_vec()]);
        drop(connection);
        server.join().unwrap();
    }
}
