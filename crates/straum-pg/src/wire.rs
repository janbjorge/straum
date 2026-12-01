//! One connection to PostgreSQL, through libpq (`straum-libpq`), with
//! Straum's rules for it. The DSN gives the server, the role and TLS.
//! Straum then fixes its `application_name`, UTF-8 and the replication
//! mode, and turns off each timeout of the session that could cancel a
//! load. Every other module talks to PostgreSQL through `Connection`.

use std::env;
use std::ffi::OsStr;
use std::io;
use std::path::Path;
use std::time::Duration;

use crate::dsn::{Dsn, Tls};
use crate::error::Error;

pub(crate) use straum_libpq::{Closer, CopyData};

/// How long a connection may take to start, from the socket to the
/// sign-in, for each address of the host. It is libpq's `connect_timeout`
/// when neither a service file nor `PGCONNECT_TIMEOUT` sets one. The
/// server then has as long to answer the `SET` of the dates.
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

/// `transaction_timeout` off, as one more startup option.
const TRANSACTION_TIMEOUT_OFF: &str = "-c transaction_timeout=0";

/// The CA bundles of common systems, in the order Straum looks for them
/// when the DSN names no `sslrootcert`. The OpenSSL that is built in looks
/// only in a folder of the build machine. The first is Debian's, Ubuntu's,
/// Alpine's and the image's; the last is macOS's.
const CA_BUNDLES: [&str; 5] = [
    "/etc/ssl/certs/ca-certificates.crt",
    "/etc/pki/tls/certs/ca-bundle.crt",
    "/etc/pki/ca-trust/extracted/pem/tls-ca-bundle.pem",
    "/etc/ssl/ca-bundle.pem",
    "/etc/ssl/cert.pem",
];

/// The variables of OpenSSL's that name its roots.
const OPENSSL_ROOTS: [&str; 2] = ["SSL_CERT_FILE", "SSL_CERT_DIR"];

/// Dates as ISO in UTC, which `value` expects. A `SET`: `PGDATESTYLE` and
/// `PGTZ` come after the startup options and win over them.
const DATES: &str = "SET DateStyle = 'ISO'; SET TimeZone = 'UTC'";

/// One row of a query's result, each value as text; `None` for a null.
pub(crate) type Row = Vec<Option<String>>;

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
    /// a service file or `PGOPTIONS`, as libpq finds them.
    pub(crate) fn connect(dsn: &Dsn, kind: ConnectionKind) -> Result<Connection, Error> {
        let options = straum_libpq::default_value("options");
        Connection::start(dsn, kind, options.as_deref())
    }

    /// As [`Connection::connect`], with `options` as the user's own startup
    /// options.
    pub(crate) fn start(
        dsn: &Dsn,
        kind: ConnectionKind,
        options: Option<&str>,
    ) -> Result<Connection, Error> {
        match Connection::open(dsn, kind, options, TransactionTimeout::TurnedOff) {
            // PostgreSQL 16 lacks the setting. libpq keeps no SQLSTATE of a
            // failed start, so the setting's name tells. Without it, the
            // setup check can say that the server is too old.
            Err(Error::Libpq(text)) if text.contains("transaction_timeout") => {
                Connection::open(dsn, kind, options, TransactionTimeout::LeftOut)
            }
            other => other,
        }
    }

    /// Connects once, then sets the dates.
    fn open(
        dsn: &Dsn,
        kind: ConnectionKind,
        options: Option<&str>,
        transaction_timeout: TransactionTimeout,
    ) -> Result<Connection, Error> {
        let keys = connect_keys(dsn, kind, options, transaction_timeout);
        let mut parameters = Vec::new();
        for (key, value) in &keys {
            parameters.push((*key, value.as_str()));
        }
        let mut connection = Connection(straum_libpq::connect(&parameters)?);
        // A server that falls silent after the sign-in fails the start, as
        // one silent before it does, and the error names it.
        connection.set_read_timeout(CONNECT_TIMEOUT);
        match connection.execute(DATES) {
            Err(Error::Io(error)) if timed_out(&error) => {
                return Err(Error::Io(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!(
                        "PostgreSQL at {} sent nothing for {} s while the connection started",
                        dsn.place(),
                        CONNECT_TIMEOUT.as_secs()
                    ),
                )));
            }
            set => set?,
        }
        connection.clear_read_timeout();
        Ok(connection)
    }

    /// Runs one simple query and returns every row of its result, owned,
    /// so it suits a small result. The rest of the result is read even
    /// after an error, so the connection stays usable.
    pub(crate) fn rows(&mut self, sql: &str) -> Result<Vec<Row>, Error> {
        Ok(self.0.rows(sql)?)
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

/// The startup options: the user's own, then Straum's, which win as the
/// later ones.
fn startup_options(user: Option<&str>, transaction_timeout: TransactionTimeout) -> String {
    let mut options = String::new();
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

/// The keys of libpq's that a connection of `kind` to `dsn` gives, in
/// order: a later key wins over an earlier one.
fn connect_keys(
    dsn: &Dsn,
    kind: ConnectionKind,
    options: Option<&str>,
    transaction_timeout: TransactionTimeout,
) -> Vec<(&'static str, String)> {
    let mut keys = Vec::new();
    // First, so that a service file or PGCONNECT_TIMEOUT can't be passed
    // over: only an unset timeout gets Straum's.
    if straum_libpq::default_value("connect_timeout").is_none() {
        keys.push(("connect_timeout", CONNECT_TIMEOUT.as_secs().to_string()));
    }
    keys.extend([
        ("host", dsn.host.clone()),
        ("port", dsn.port.to_string()),
        ("user", dsn.user.clone()),
        ("dbname", dsn.database.clone()),
    ]);
    if let Some(password) = &dsn.password {
        keys.push(("password", password.clone()));
    }
    keys.extend(tls_keys(&dsn.tls, openssl_roots(), &CA_BUNDLES));
    let replication = match kind {
        ConnectionKind::Sql => "false",
        ConnectionKind::Replication => "database",
    };
    keys.extend([
        ("application_name", APPLICATION_NAME.to_owned()),
        ("client_encoding", "UTF8".to_owned()),
        ("replication", replication.to_owned()),
        ("options", startup_options(options, transaction_timeout)),
    ]);
    keys
}

/// The keys of libpq's for `tls`: plain TCP, or TLS that checks the
/// certificate and the host name against the roots of [`tls_roots`].
fn tls_keys(tls: &Tls, openssl: Option<&OsStr>, bundles: &[&str]) -> Vec<(&'static str, String)> {
    match tls {
        Tls::Off => vec![("sslmode", "disable".to_owned())],
        Tls::Verify { root_cert } => vec![
            ("sslmode", "verify-full".to_owned()),
            (
                "sslrootcert",
                tls_roots(root_cert.as_deref(), openssl, bundles),
            ),
        ],
    }
}

/// The roots of a TLS connection: the DSN's `sslrootcert`, else the first
/// of `bundles` that exists, else libpq's `system`, the roots OpenSSL
/// finds. A variable of OpenSSL's, `openssl`, passes the bundles over.
fn tls_roots(root_cert: Option<&str>, openssl: Option<&OsStr>, bundles: &[&str]) -> String {
    if let Some(file) = root_cert {
        return file.to_owned();
    }
    if openssl.is_none() {
        for bundle in bundles {
            if Path::new(bundle).is_file() {
                return (*bundle).to_owned();
            }
        }
    }
    "system".to_owned()
}

/// The first variable of OpenSSL's that names its roots, if one is set.
fn openssl_roots() -> Option<&'static OsStr> {
    for name in OPENSSL_ROOTS {
        if env::var_os(name).is_some_and(|value| !value.is_empty()) {
            return Some(OsStr::new(name));
        }
    }
    None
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

/// Whether a read gave up at its timeout; platforms say so in either of
/// two ways.
pub(crate) fn timed_out(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}

/// The value in `column` of the first of `rows`, if there is one.
pub(crate) fn first_row_value(rows: &[Row], column: usize) -> Option<&str> {
    let row = rows.first()?;
    row.get(column)?.as_deref()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The user's own options stay, before Straum's: a later option wins.
    #[test]
    fn straums_options_come_after_the_users() {
        let options = startup_options(Some("endpoint=ep-1"), TransactionTimeout::TurnedOff);
        assert_eq!(
            options,
            format!("endpoint=ep-1 {SESSION_OPTIONS} -c transaction_timeout=0")
        );
        assert!(options.starts_with("endpoint=ep-1 -c row_security=off "));
    }

    /// The DSN's own roots win; without them, the first bundle that exists.
    #[test]
    fn the_dsns_roots_win_then_the_first_bundle_that_exists() {
        let bundle = std::env::temp_dir().join(format!("straum-{}-bundle.pem", std::process::id()));
        std::fs::write(&bundle, b"").unwrap();
        let bundle = bundle.to_str().unwrap().to_owned();
        let bundles = ["/nonexistent/a.pem", bundle.as_str()];
        assert_eq!(tls_roots(Some("ca.pem"), None, &bundles), "ca.pem");
        assert_eq!(tls_roots(None, None, &bundles), bundle);
        // A variable of OpenSSL's names the roots, so libpq asks OpenSSL.
        let file = Some(OsStr::new("SSL_CERT_FILE"));
        assert_eq!(tls_roots(None, file, &bundles), "system");
        std::fs::remove_file(&bundle).unwrap();
    }

    /// TLS gives verify-full with the DSN's roots, else the first bundle
    /// that exists; plain TCP gives sslmode=disable alone.
    #[test]
    fn the_tls_keys_name_the_roots() {
        let bundle = std::env::temp_dir().join(format!("straum-{}-keys.pem", std::process::id()));
        std::fs::write(&bundle, b"").unwrap();
        let bundle = bundle.to_str().unwrap().to_owned();
        let bundles = ["/nonexistent/a.pem", bundle.as_str()];
        let verify = |root_cert: Option<&str>| Tls::Verify {
            root_cert: root_cert.map(str::to_owned),
        };
        let keys = |file: &str| {
            vec![
                ("sslmode", "verify-full".to_owned()),
                ("sslrootcert", file.to_owned()),
            ]
        };
        assert_eq!(tls_keys(&verify(None), None, &bundles), keys(&bundle));
        assert_eq!(
            tls_keys(&verify(Some("ca.pem")), None, &bundles),
            keys("ca.pem")
        );
        assert_eq!(
            tls_keys(&Tls::Off, None, &bundles),
            [("sslmode", "disable".to_owned())]
        );
        std::fs::remove_file(&bundle).unwrap();
    }

    /// A connection with TLS and no roots of the DSN's gives libpq a CA
    /// bundle of the host, which each host of the tests has. A variable of
    /// OpenSSL's that names the roots passes the bundles over. The keys
    /// name the server and fix what Straum fixes.
    #[test]
    fn a_connection_gives_the_hosts_bundle() {
        let dsn = Dsn::parse("postgres://u:p@db.example:6543/app").unwrap();
        let keys = connect_keys(
            &dsn,
            ConnectionKind::Replication,
            None,
            TransactionTimeout::TurnedOff,
        );
        let value = |key: &str| {
            let mut found = None;
            for (name, value) in &keys {
                if *name == key {
                    found = Some(value.clone());
                }
            }
            found.unwrap()
        };
        let roots = value("sslrootcert");
        match openssl_roots() {
            Some(_) => assert_eq!(roots, "system"),
            None => assert!(
                CA_BUNDLES.contains(&roots.as_str()) && Path::new(&roots).is_file(),
                "{roots}"
            ),
        }
        assert_eq!(
            [
                value("host"),
                value("port"),
                value("user"),
                value("password"),
                value("dbname")
            ],
            ["db.example", "6543", "u", "p", "app"]
        );
        assert_eq!(
            [
                value("sslmode"),
                value("replication"),
                value("application_name"),
                value("client_encoding")
            ],
            ["verify-full", "database", "straum", "UTF8"]
        );
    }

    /// With no bundle on the host, libpq's `system` is left: the OpenSSL
    /// that is built in then finds no roots, and TLS fails.
    #[test]
    fn without_a_bundle_the_roots_are_openssls() {
        assert_eq!(tls_roots(None, None, &["/nonexistent/a.pem"]), "system");
        assert_eq!(tls_roots(None, None, &[]), "system");
    }

    /// With no options of the user's, Straum's stand alone; a start
    /// for PostgreSQL 16 leaves `transaction_timeout` out.
    #[test]
    fn without_the_users_options_only_straums_go() {
        assert_eq!(
            startup_options(None, TransactionTimeout::LeftOut),
            SESSION_OPTIONS
        );
        assert!(!SESSION_OPTIONS.contains("transaction_timeout"));
    }
}
