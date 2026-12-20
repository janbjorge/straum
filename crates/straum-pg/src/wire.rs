//! One connection to PostgreSQL, through libpq (`straum-libpq`), with
//! Straum's rules for it. The DSN, the service file, libpq's variables
//! and the password file give the server, the role and TLS, as for psql.
//! Straum then fixes its `application_name`, UTF-8 and the replication
//! mode, and turns off each timeout of the session that could cancel a
//! load. It gives the server short TCP times, which the DSN may change.
//! Every other module talks to PostgreSQL through `Connection`.

use std::io;
use std::net::Ipv6Addr;
use std::time::Duration;

use straum_libpq::Resolved;

use crate::Dsn;
use crate::error::Error;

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
                               -c idle_session_timeout=0";

/// The TCP times of each session on the server, as startup options before
/// the user's own, so that the user's options replace them. After a
/// network cut, the server on Linux ends each session after about 60 s,
/// idle or not. A test measured 62 s to 68 s (ADR-0009). Without
/// `tcp_user_timeout`, the server ends an idle session after about 120 s.
/// Its defaults kept both kinds for more than 7 minutes.
pub(crate) const TCP_TIMES: &str = "-c tcp_keepalives_idle=60 -c tcp_keepalives_interval=10 \
                                   -c tcp_keepalives_count=6 -c tcp_user_timeout=60000";

/// `transaction_timeout` off, as one more startup option.
const TRANSACTION_TIMEOUT_OFF: &str = "-c transaction_timeout=0";

/// Dates as ISO in UTC, which `value` expects. A `SET`: `PGDATESTYLE` and
/// `PGTZ` come after the startup options and win over them.
const DATES: &str = "SET DateStyle = 'ISO'; SET TimeZone = 'UTC'";

/// What a connection takes: SQL, or replication commands as well.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConnectionKind {
    Sql,
    Replication,
}

/// What a start does with `transaction_timeout`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TransactionTimeout {
    TurnedOff,
    /// Left out: PostgreSQL 16 lacks it, and ends a start that names it.
    LeftOut,
}

/// An open, signed-in connection to PostgreSQL.
pub(crate) struct Connection(straum_libpq::Connection);

impl Connection {
    /// Connects and signs in. A replication connection takes replication
    /// commands as well as SQL. The user's own startup options come from
    /// the DSN, a service file or `PGOPTIONS`, as libpq finds them.
    pub(crate) fn connect(dsn: &Dsn, kind: ConnectionKind) -> Result<Connection, Error> {
        let resolved = dsn.resolve()?;
        match Connection::open(dsn, &resolved, kind, TransactionTimeout::TurnedOff) {
            // PostgreSQL 16 lacks the setting. libpq keeps no SQLSTATE of a
            // failed start, so the setting's name tells. Without it, the
            // setup check can say that the server is too old.
            Err(Error::Libpq(text)) if text.contains("transaction_timeout") => {
                Connection::open(dsn, &resolved, kind, TransactionTimeout::LeftOut)
            }
            other => other,
        }
    }

    /// Connects once, then sets the dates. The keys that Straum fixes go
    /// after the DSN, so they win. Straum's `connect_timeout` goes with
    /// them when nothing else sets one.
    fn open(
        dsn: &Dsn,
        resolved: &Resolved,
        kind: ConnectionKind,
        transaction_timeout: TransactionTimeout,
    ) -> Result<Connection, Error> {
        let seconds = CONNECT_TIMEOUT.as_secs().to_string();
        let replication = match kind {
            ConnectionKind::Sql => "false",
            ConnectionKind::Replication => "database",
        };
        let options = startup_options(resolved.options.as_deref(), transaction_timeout);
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

    /// `dsn` with the keys of [`Reached::keys`], which reach the server
    /// that this connection reached. They go after the keys of `dsn`, and
    /// before the keys that Straum fixes. The other keys of `dsn` stay.
    pub(crate) fn same_server(&self, dsn: &Dsn) -> Dsn {
        let reached = Reached {
            host: self.0.host(),
            port: self.0.port(),
            address: self.0.hostaddr(),
        };
        dsn.with(&reached.keys())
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

/// Where a connection reached its server, as libpq gives it.
struct Reached {
    /// The host as the DSN names it, or the directory of a Unix socket.
    host: String,
    port: String,
    /// The IP address, without the zone of an IPv6 address; empty for a
    /// Unix socket.
    address: String,
}

impl Reached {
    /// The keys that keep a later connection on this server. `host` keeps
    /// the name, so that TLS and the password file check that name.
    /// `hostaddr` keeps the address, but not an IPv6 link-local address:
    /// libpq gives it without its zone, and a connection to it without the
    /// zone fails. Without `hostaddr`, the host may have several
    /// addresses, and `load_balance_hosts=disable` keeps their order.
    fn keys(&self) -> Vec<(&str, &str)> {
        let mut keys = vec![
            ("host", self.host.as_str()),
            ("port", self.port.as_str()),
            ("load_balance_hosts", "disable"),
        ];
        if !self.address.is_empty() && !link_local(&self.address) {
            keys.push(("hostaddr", self.address.as_str()));
        }
        keys
    }
}

/// Whether `address` is an IPv6 link-local address, in `fe80::/10`.
fn link_local(address: &str) -> bool {
    let Ok(address) = address.parse::<Ipv6Addr>() else {
        return false;
    };
    address.is_unicast_link_local()
}

/// The startup options: Straum's TCP times, the user's own, then Straum's
/// session settings. A later option replaces an earlier one.
fn startup_options(user: Option<&str>, transaction_timeout: TransactionTimeout) -> String {
    let mut options = format!("{TCP_TIMES} ");
    if let Some(user) = user {
        options.push_str(user);
        options.push(' ');
    }
    options.push_str(SESSION_OPTIONS);
    if transaction_timeout == TransactionTimeout::TurnedOff {
        options.push(' ');
        options.push_str(TRANSACTION_TIMEOUT_OFF);
    }
    options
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
        let options = startup_options(Some("endpoint=ep-1"), TransactionTimeout::TurnedOff);
        assert_eq!(
            options,
            format!("{TCP_TIMES} endpoint=ep-1 {SESSION_OPTIONS} -c transaction_timeout=0")
        );
        assert!(options.contains("tcp_user_timeout=60000 endpoint=ep-1 -c row_security=off "));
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

    /// A later connection gets the host and the port that the first
    /// reached, and no shuffle of addresses. An IPv4 or IPv6 address goes
    /// in `hostaddr`, up to the edge of `fe80::/10`. An IPv6 link-local
    /// address does not, since libpq gives it without its zone, and a Unix
    /// socket has no address.
    #[test]
    fn the_keys_keep_the_address_unless_it_is_link_local() {
        let cases = [
            ("db.example", "10.0.0.2", Some("10.0.0.2")),
            ("db.example", "2001:db8::2", Some("2001:db8::2")),
            ("db.example", "fec0::2", Some("fec0::2")),
            ("db.local", "fe80::2", None),
            ("db.local", "febf::2", None),
            ("/var/run/postgresql", "", None),
        ];
        for (host, address, kept) in cases {
            let reached = Reached {
                host: host.to_owned(),
                port: "5432".to_owned(),
                address: address.to_owned(),
            };
            let mut expected = vec![
                ("host", host),
                ("port", "5432"),
                ("load_balance_hosts", "disable"),
            ];
            if let Some(kept) = kept {
                expected.push(("hostaddr", kept));
            }
            assert_eq!(reached.keys(), expected, "{host} {address}");
        }
    }

    /// With no options of the user's, Straum's stand alone; a start
    /// for PostgreSQL 16 leaves `transaction_timeout` out.
    #[test]
    fn without_the_users_options_only_straums_go() {
        assert_eq!(
            startup_options(None, TransactionTimeout::LeftOut),
            format!("{TCP_TIMES} {SESSION_OPTIONS}")
        );
        assert!(!SESSION_OPTIONS.contains("transaction_timeout"));
    }
}
