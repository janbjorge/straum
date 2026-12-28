//! One connection to PostgreSQL, through libpq (`straum-libpq`), with
//! Straum's rules for it. The DSN, the service file, libpq's variables
//! and the password file give the server, the role and TLS, as for psql.
//! Straum then fixes its `application_name`, UTF-8 and the replication
//! mode, and turns off each timeout of the session that could cancel a
//! load. It gives the server short TCP times, which the DSN may change.
//! Every other module talks to PostgreSQL through `Connection`.

use std::io;
use std::time::Duration;

use crate::Dsn;
use crate::error::Error;
use crate::problem::{Problem, ServerProblem};

pub(crate) use straum_libpq::{Closer, CopyData, Row};

/// How long a connection may take to start, from the socket to the
/// sign-in, for each address of the host. It is libpq's `connect_timeout`
/// when neither the DSN, a service file nor `PGCONNECT_TIMEOUT` sets one.
/// The server then has as long to answer the `SET` of the dates.
pub(crate) const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// The `application_name` Straum connects with, which
/// `synchronous_standby_names` may name.
pub(crate) const APPLICATION_NAME: &str = "straum";

/// The settings of each session, as startup options after the user's own,
/// so that they win. A policy that would hide a row makes a read fail,
/// never come back short. A load runs as long as its table takes, and its
/// snapshot stays open between tables. A timeout set on the database or
/// the role would cancel it on every start, as `pg_dump` knows. The
/// connection that reads the layouts idles until the next DDL. A `SET`
/// after the start is too late: the start's own transaction can reach
/// a timeout first.
const SESSION_OPTIONS: &str = "-c row_security=off -c statement_timeout=0 -c lock_timeout=0 \
                               -c idle_in_transaction_session_timeout=0 \
                               -c idle_session_timeout=0 -c transaction_timeout=0";

/// The TCP times of each session on the server, as startup options before
/// the user's own, so that the user's options replace them. After a
/// network cut, the server on Linux ends each session after about 60 s,
/// idle or not. A test measured 62 s to 68 s (ADR-0009). Without
/// `tcp_user_timeout`, the server ends an idle session after about 120 s.
/// Its defaults kept both kinds for more than 7 minutes.
pub(crate) const TCP_TIMES: &str = "-c tcp_keepalives_idle=60 -c tcp_keepalives_interval=10 \
                                   -c tcp_keepalives_count=6 -c tcp_user_timeout=60000";

/// Dates as ISO in UTC, which `value` expects. A `SET`: `PGDATESTYLE` and
/// `PGTZ` come after the startup options and win over them.
const DATES: &str = "SET DateStyle = 'ISO'; SET TimeZone = 'UTC'";

/// What a connection takes: SQL, or replication commands as well.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConnectionKind {
    Sql,
    Replication,
}

/// An open, signed-in connection to PostgreSQL.
pub(crate) struct Connection(straum_libpq::Connection);

impl Connection {
    /// Connects and signs in. A replication connection takes replication
    /// commands as well as SQL. The user's own startup options come from
    /// the DSN, a service file or `PGOPTIONS`, as libpq finds them.
    pub(crate) fn connect(dsn: &Dsn, kind: ConnectionKind) -> Result<Connection, Error> {
        match Connection::open(dsn, kind) {
            // PostgreSQL 16 lacks the setting. libpq keeps no SQLSTATE of a
            // failed start, so the setting's name tells.
            Err(Error::Libpq(text)) if text.contains("transaction_timeout") => {
                Err(Error::Setup(vec![Problem::Server(ServerProblem::TooOld)]))
            }
            other => other,
        }
    }

    /// Connects once, then sets the dates. The keys that Straum fixes go
    /// after the DSN, so they win. Straum's `connect_timeout` goes with
    /// them when nothing else sets one.
    fn open(dsn: &Dsn, kind: ConnectionKind) -> Result<Connection, Error> {
        let resolved = dsn.resolve()?;
        let seconds = CONNECT_TIMEOUT.as_secs().to_string();
        let replication = match kind {
            ConnectionKind::Sql => "false",
            ConnectionKind::Replication => "database",
        };
        let options = startup_options(resolved.options.as_deref());
        let mut keys = vec![
            ("application_name", APPLICATION_NAME),
            ("client_encoding", "UTF8"),
            ("replication", replication),
            ("options", options.as_str()),
        ];
        if resolved.connect_timeout.is_none() {
            keys.push(("connect_timeout", seconds.as_str()));
        }
        let mut connection = Connection(straum_libpq::connect(&dsn.with(&keys))?);
        // A server that falls silent after the sign-in fails the start, as
        // one silent before it does, and the error names it.
        connection.set_read_timeout(CONNECT_TIMEOUT);
        match connection.execute(DATES) {
            Err(Error::TimedOut) => {
                return Err(Error::Io(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!(
                        "PostgreSQL at {} sent nothing for {} s while the connection started",
                        connection.place(),
                        CONNECT_TIMEOUT.as_secs()
                    ),
                )));
            }
            set => set?,
        }
        connection.clear_read_timeout();
        Ok(connection)
    }

    /// Where the connection reached PostgreSQL, as [`place_of`] says it.
    pub(crate) fn place(&self) -> String {
        place_of(&self.0.host(), &self.0.port())
    }

    /// `dsn` with keys that keep a later connection on the server that this
    /// one reached. They go after the keys of `dsn`, and before the keys
    /// that Straum fixes. `host` keeps the name that the DSN gives, so that
    /// TLS and the password file check that name. `hostaddr` is the address
    /// reached; a Unix socket has none.
    pub(crate) fn same_server(&self, dsn: &Dsn) -> Dsn {
        let (host, port, address) = (self.0.host(), self.0.port(), self.0.hostaddr());
        let mut keys = vec![
            ("host", host.as_str()),
            ("port", port.as_str()),
            ("load_balance_hosts", "disable"),
        ];
        if !address.is_empty() {
            keys.push(("hostaddr", address.as_str()));
        }
        dsn.with(&keys)
    }

    /// Runs one simple query and returns every row of its result, owned,
    /// so it suits a small result. The rest of the result is read even
    /// after an error, so the connection stays usable.
    pub(crate) fn rows(&mut self, sql: &str) -> Result<Vec<Row>, Error> {
        Ok(self.0.rows(sql)?)
    }

    /// Sets `lock_timeout` to `timeout`, runs `run`, and sets it back to 0 on
    /// every exit. A failed `run` keeps its own error, and a reset that
    /// fails then is no news: the connection is in an error state still.
    pub(crate) fn with_lock_timeout<T>(
        &mut self,
        timeout: Duration,
        run: impl FnOnce(&mut Connection) -> Result<T, Error>,
    ) -> Result<T, Error> {
        self.execute(&format!("SET lock_timeout = '{}ms'", timeout.as_millis()))?;
        let result = run(self);
        let reset = self.execute("SET lock_timeout = 0");
        let value = result?;
        reset?;
        Ok(value)
    }

    /// Runs a `COPY ... TO STDOUT`, calling `each` with every `CopyData` as
    /// it comes, so a load holds one message of the table at a time. After
    /// an error the connection is mid-copy; drop it.
    pub(crate) fn copy_out(
        &mut self,
        sql: &str,
        each: impl FnMut(&[u8]) -> Result<(), Error>,
    ) -> Result<(), Error> {
        self.0.copy_out(sql, each)
    }

    /// Runs one simple query, ignoring any rows.
    pub(crate) fn execute(&mut self, sql: &str) -> Result<(), Error> {
        Ok(self.0.execute(sql)?)
    }

    /// Sends a command that answers with `CopyBothResponse`, such as
    /// `START_REPLICATION`, and waits for that answer.
    pub(crate) fn copy_both(&mut self, command: &str) -> Result<(), Error> {
        Ok(self.0.copy_both(command)?)
    }

    /// Sends `data` as one `CopyData` message on a copy-both stream.
    pub(crate) fn send_copy_data(&mut self, data: &[u8]) -> Result<(), Error> {
        Ok(self.0.send_copy_data(data)?)
    }

    /// The next `CopyData` of a copy-both stream, or `None` if none came
    /// within the read timeout.
    pub(crate) fn try_read(&mut self) -> Result<Option<CopyData>, Error> {
        Ok(self.0.try_read()?)
    }

    /// How long a read waits before `try_read` gives up, or a query
    /// fails with a timed-out read.
    pub(crate) fn set_read_timeout(&self, timeout: Duration) {
        self.0.set_read_timeout(Some(timeout));
    }

    /// Reads wait for as long as the server takes again.
    pub(crate) fn clear_read_timeout(&self) {
        self.0.set_read_timeout(None);
    }

    /// A handle that can close the socket from another thread.
    pub(crate) fn closer(&self) -> io::Result<Closer> {
        self.0.closer()
    }
}

/// The startup options: Straum's TCP times, the user's own, then Straum's
/// session settings. A later option replaces an earlier one.
fn startup_options(user: Option<&str>) -> String {
    match user {
        Some(user) => format!("{TCP_TIMES} {user} {SESSION_OPTIONS}"),
        None => format!("{TCP_TIMES} {SESSION_OPTIONS}"),
    }
}

/// Where a connection to `host` and `port` reaches PostgreSQL, with no
/// password: the host and port, or the file of the Unix socket in its
/// directory. An IPv6 address goes in brackets, so its colons stay its
/// own.
fn place_of(host: &str, port: &str) -> String {
    if host.starts_with(['/', '@']) {
        format!("{host}/.s.PGSQL.{port}")
    } else if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

/// The plain connection kept in `kept`, connecting first when it is empty;
/// a new one waits at most `read_timeout` on each read. Emptying `kept`
/// after a failure makes the next call connect again.
// 'c: the connection returned is the one held in `kept`.
pub(crate) fn plain_connection<'c>(
    kept: &'c mut Option<Connection>,
    dsn: &Dsn,
    read_timeout: Duration,
) -> Result<&'c mut Connection, Error> {
    if let Some(connection) = kept {
        return Ok(connection);
    }
    let connection = Connection::connect(dsn, ConnectionKind::Sql)?;
    connection.set_read_timeout(read_timeout);
    Ok(kept.insert(connection))
}

/// The value in `column` of the first of `rows`, if there is one.
pub(crate) fn first_row_value(rows: &[Row], column: usize) -> Option<&str> {
    let row = rows.first()?;
    row.get(column)?.as_deref()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The user's own options come after Straum's TCP times and before
    /// Straum's session settings. A later option replaces an earlier one.
    #[test]
    fn the_users_options_come_between_straums() {
        assert_eq!(
            startup_options(Some("endpoint=ep-1")),
            format!("{TCP_TIMES} endpoint=ep-1 {SESSION_OPTIONS}")
        );
        assert_eq!(
            startup_options(None),
            format!("{TCP_TIMES} {SESSION_OPTIONS}")
        );
    }

    /// A place names a host and its port, an IPv6 address in brackets, or
    /// the file of a Unix socket.
    #[test]
    fn a_place_names_where_the_connection_went() {
        assert_eq!(place_of("db.example", "5432"), "db.example:5432");
        assert_eq!(place_of("::1", "6543"), "[::1]:6543");
        assert_eq!(
            place_of("/var/run/postgresql", "5432"),
            "/var/run/postgresql/.s.PGSQL.5432"
        );
        assert_eq!(place_of("@straum", "5432"), "@straum/.s.PGSQL.5432");
    }
}
