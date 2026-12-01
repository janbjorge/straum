//! Where and as whom Straum connects: a `postgres://` URL, as libpq
//! (PostgreSQL's client library) takes it, or libpq's environment
//! variables when no URL is set. `Dsn::parse` reads the URL and
//! `Dsn::from_pg` the variables, once at start; `wire.rs` connects with
//! the result through libpq, which checks the server's certificate
//! against what it says.

use std::fmt;

const DEFAULT_PORT: u16 = 5432;

/// libpq's environment variables that name one connection. Each is
/// `None` when the variable is unset.
pub struct PgEnv {
    /// `PGHOST`.
    pub host: Option<String>,
    /// `PGHOSTADDR`, used when `PGHOST` is unset.
    pub host_addr: Option<String>,
    /// `PGPORT`.
    pub port: Option<String>,
    /// `PGUSER`.
    pub user: Option<String>,
    /// The OS user, used when `PGUSER` is unset.
    pub os_user: Option<String>,
    /// `PGPASSWORD`.
    pub password: Option<String>,
    /// `PGDATABASE`.
    pub database: Option<String>,
    /// `PGSSLMODE`.
    pub sslmode: Option<String>,
    /// `PGSSLROOTCERT`.
    pub ssl_root_cert: Option<String>,
}

/// A parsed connection URL. Its `Display` leaves out the password.
#[derive(Clone, PartialEq, Eq)]
pub struct Dsn {
    pub(crate) host: String,
    pub(crate) port: u16,
    pub(crate) user: String,
    pub(crate) password: Option<String>,
    pub(crate) database: String,
    pub(crate) tls: Tls,
}

/// How Straum reaches PostgreSQL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Tls {
    /// Plain TCP.
    Off,
    /// TLS, with a certificate that chains to a root Straum trusts and names
    /// the host. The roots are those in the PEM file `root_cert`, else the
    /// host's.
    Verify { root_cert: Option<String> },
}

impl Dsn {
    /// The role to connect as.
    pub fn user(&self) -> &str {
        &self.user
    }

    /// The password, if the URL has one.
    pub fn password(&self) -> Option<&str> {
        self.password.as_deref()
    }

    /// The host and port as `host:port`. An IPv6 host goes in brackets,
    /// so its colons stay its own.
    pub(crate) fn place(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    /// `postgres://user:password@host:port/database?sslmode=verify-full`.
    /// The port defaults to 5432 and the database to the user.
    ///
    /// `sslmode=disable` is plain TCP. Any other connection is TLS and
    /// checks the server's certificate and name: `require`, `verify-ca`,
    /// `verify-full` and no `sslmode` all mean that. `allow` and `prefer`,
    /// which may fall back to plain TCP, are refused. `sslrootcert=FILE`
    /// trusts the roots in FILE instead of the system's. The DSN names one
    /// host.
    pub fn parse(url: &str) -> Result<Dsn, DsnError> {
        let rest = match url.strip_prefix("postgres://") {
            Some(rest) => rest,
            None => match url.strip_prefix("postgresql://") {
                Some(rest) => rest,
                None => return Err(DsnError::Scheme),
            },
        };
        let (rest, query) = rest.split_once('?').unwrap_or((rest, ""));
        let (authority, database) = rest.split_once('/').unwrap_or((rest, ""));
        // A password with a raw `?` or `/` before its `@` puts the `@` in
        // the parameters or the database: refused, or the host after it
        // would be read from the password, and errors would quote it.
        if database.contains('@') || query.contains('@') {
            return Err(DsnError::StrayAt);
        }
        let (userinfo, hostport) = authority.rsplit_once('@').ok_or(DsnError::User)?;
        let (user, password) = match userinfo.split_once(':') {
            Some((user, password)) => (user, Some(decode(password)?)),
            None => (userinfo, None),
        };
        let user = decode(user)?;
        if user.is_empty() {
            return Err(DsnError::User);
        }
        let (host, port) = host_and_port(hostport)?;
        if host.is_empty() {
            return Err(DsnError::Host);
        }
        // libpq reads a list of hosts there, and Straum keeps to one.
        if host.contains(',') {
            return Err(DsnError::Hosts);
        }
        let mut transport = Transport::Tls;
        let mut root_cert = None;
        for pair in query.split('&') {
            if pair.is_empty() {
                continue;
            }
            match pair.split_once('=') {
                Some(("sslmode", mode)) => transport = transport_of(Some(mode))?,
                // libpq's word for the system's roots.
                Some(("sslrootcert", "system")) => root_cert = None,
                Some(("sslrootcert", file)) if !file.is_empty() => root_cert = Some(decode(file)?),
                _ => return Err(DsnError::Parameter(parameter_name(pair))),
            }
        }
        let tls = tls(transport, root_cert)?;
        let database = match decode(database)? {
            decoded if decoded.is_empty() => user.clone(),
            decoded => decoded,
        };
        Ok(Dsn {
            host: host.to_owned(),
            port,
            user,
            password,
            database,
            tls,
        })
    }

    /// The connection libpq's variables name. `None` when none of them is
    /// set, so a URL can stay the only way. `PGPORT` defaults to 5432,
    /// `PGUSER` to `os_user`, and the database to the user. No `PGSSLMODE`
    /// verifies TLS, as a URL with no `sslmode` does. `PGHOST` names one
    /// host.
    pub fn from_pg(env: &PgEnv) -> Result<Option<Dsn>, DsnError> {
        if !env.names_a_connection() {
            return Ok(None);
        }
        let host = match text(env.host.as_deref()) {
            Some(host) => host,
            None => match text(env.host_addr.as_deref()) {
                Some(host) => host,
                None => return Err(DsnError::PgHost),
            },
        };
        if host.contains(',') {
            return Err(DsnError::PgHosts);
        }
        // A URL's host can't hold a `/` or `@`; a variable's can.
        if host.starts_with('/') || host.starts_with('@') {
            return Err(DsnError::Socket(host.to_owned()));
        }
        let port = match text(env.port.as_deref()) {
            Some(port) => port.parse().map_err(|_| DsnError::PgPort)?,
            None => DEFAULT_PORT,
        };
        let user = match text(env.user.as_deref()) {
            Some(user) => user.to_owned(),
            None => match text(env.os_user.as_deref()) {
                Some(user) => user.to_owned(),
                None => return Err(DsnError::PgUser),
            },
        };
        let database = match text(env.database.as_deref()) {
            Some(database) => database.to_owned(),
            None => user.clone(),
        };
        let transport = match transport_of(text(env.sslmode.as_deref())) {
            Ok(transport) => transport,
            Err(DsnError::Parameter(_)) => return Err(DsnError::PgSslMode),
            Err(other) => return Err(other),
        };
        let root_cert = match text(env.ssl_root_cert.as_deref()) {
            Some("system") | None => None,
            Some(file) => Some(file.to_owned()),
        };
        let tls = tls(transport, root_cert)?;
        Ok(Some(Dsn {
            host: host.to_owned(),
            port,
            user,
            password: text(env.password.as_deref()).map(str::to_owned),
            database,
            tls,
        }))
    }
}

impl PgEnv {
    /// Whether any libpq variable is set. The OS user does not count: it
    /// is set on its own, and is only a default for `PGUSER`.
    fn names_a_connection(&self) -> bool {
        text(self.host.as_deref()).is_some()
            || text(self.host_addr.as_deref()).is_some()
            || text(self.port.as_deref()).is_some()
            || text(self.user.as_deref()).is_some()
            || text(self.password.as_deref()).is_some()
            || text(self.database.as_deref()).is_some()
            || text(self.sslmode.as_deref()).is_some()
            || text(self.ssl_root_cert.as_deref()).is_some()
    }
}

/// What an `sslmode` asks for, before the roots make it a `Tls`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Transport {
    PlainTcp,
    Tls,
}

/// `sslmode=disable` is plain TCP. Omitted, `require`, `verify-ca` and
/// `verify-full` verify. `allow` and `prefer` are refused.
fn transport_of(mode: Option<&str>) -> Result<Transport, DsnError> {
    match mode {
        Some("disable") => Ok(Transport::PlainTcp),
        None | Some("require" | "verify-ca" | "verify-full") => Ok(Transport::Tls),
        Some(mode @ ("allow" | "prefer")) => Err(DsnError::Fallback(mode.to_owned())),
        Some(_) => Err(DsnError::Parameter(Some("sslmode"))),
    }
}

fn tls(transport: Transport, root_cert: Option<String>) -> Result<Tls, DsnError> {
    match (transport, root_cert) {
        (Transport::PlainTcp, Some(_)) => Err(DsnError::RootCert),
        (Transport::PlainTcp, None) => Ok(Tls::Off),
        (Transport::Tls, root_cert) => Ok(Tls::Verify { root_cert }),
    }
}

/// A set variable, `None` when it is absent or empty.
fn text(value: Option<&str>) -> Option<&str> {
    match value {
        Some(text) if !text.is_empty() => Some(text),
        _ => None,
    }
}

/// Percent-decoding, for user names and passwords with reserved characters.
fn decode(text: &str) -> Result<String, DsnError> {
    let mut bytes = Vec::with_capacity(text.len());
    let mut rest = text.as_bytes();
    while let Some((&byte, tail)) = rest.split_first() {
        if byte == b'%' {
            let hex = tail.get(..2).ok_or(DsnError::Escape)?;
            // `from_str_radix` takes a leading sign, as in `%+1`.
            if !hex.iter().all(u8::is_ascii_hexdigit) {
                return Err(DsnError::Escape);
            }
            let hex = std::str::from_utf8(hex).map_err(|_| DsnError::Escape)?;
            bytes.push(u8::from_str_radix(hex, 16).map_err(|_| DsnError::Escape)?);
            rest = &tail[2..];
        } else {
            bytes.push(byte);
            rest = tail;
        }
    }
    String::from_utf8(bytes).map_err(|_| DsnError::Escape)
}

/// Says what Straum does: `require` and `verify-ca` show as `verify-full`.
impl fmt::Display for Dsn {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "postgres://{}@{}/{}",
            self.user,
            self.place(),
            self.database
        )?;
        match &self.tls {
            Tls::Off => formatter.write_str("?sslmode=disable"),
            Tls::Verify {
                root_cert: None, ..
            } => formatter.write_str("?sslmode=verify-full"),
            Tls::Verify {
                root_cert: Some(file),
                ..
            } => write!(formatter, "?sslmode=verify-full&sslrootcert={file}"),
        }
    }
}

/// Never shows the password.
impl fmt::Debug for Dsn {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "Dsn({self})")
    }
}

/// Why a connection URL doesn't parse.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DsnError {
    Scheme,
    User,
    Host,
    Port,
    Escape,
    /// `sslmode=allow` or `prefer`, which may connect without TLS.
    Fallback(String),
    /// `sslrootcert` with `sslmode=disable`.
    RootCert,
    /// A Unix socket as the host, which libpq reads in a host that starts
    /// with `/` or `@`.
    Socket(String),
    /// More than one host in the URL.
    Hosts,
    /// Libpq's variables name a connection and neither `PGHOST` nor
    /// `PGHOSTADDR` is set.
    PgHost,
    /// `PGHOST` lists more than one host.
    PgHosts,
    /// `PGPORT` is not a port number.
    PgPort,
    /// `PGUSER` is unset, and so is the OS user.
    PgUser,
    /// `PGSSLMODE` is no mode Straum takes.
    PgSslMode,
    /// A parameter not taken, or not with that value: by name when it is
    /// one libpq knows, never by its text, which may be a password's tail.
    Parameter(Option<&'static str>),
    /// An `@` past the host, as an unescaped `?` or `/` in the password
    /// puts it.
    StrayAt,
}

/// The host and port of `hostport`: `host`, `host:port`, or an IPv6
/// address in brackets, `[::1]` or `[::1]:5432`, whose colons are its
/// own.
fn host_and_port(hostport: &str) -> Result<(&str, u16), DsnError> {
    let (host, port) = match hostport.strip_prefix('[') {
        Some(bracketed) => {
            let (host, after) = bracketed.split_once(']').ok_or(DsnError::Host)?;
            match after.strip_prefix(':') {
                Some(port) => (host, Some(port)),
                None if after.is_empty() => (host, None),
                None => return Err(DsnError::Port),
            }
        }
        None => match hostport.rsplit_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (hostport, None),
        },
    };
    let port = match port {
        Some(port) => port.parse().map_err(|_| DsnError::Port)?,
        None => DEFAULT_PORT,
    };
    Ok((host, port))
}

/// libpq's parameters a DSN may name, which an error may repeat.
const KNOWN_PARAMETERS: [&str; 16] = [
    "sslmode",
    "sslrootcert",
    "sslcert",
    "sslkey",
    "sslpassword",
    "sslnegotiation",
    "sslcrl",
    "connect_timeout",
    "application_name",
    "options",
    "target_session_attrs",
    "keepalives",
    "channel_binding",
    "gssencmode",
    "requiressl",
    "client_encoding",
];

/// The name of `pair`'s parameter, if it is one libpq knows.
fn parameter_name(pair: &str) -> Option<&'static str> {
    let name = match pair.split_once('=') {
        Some((name, _)) => name,
        None => pair,
    };
    for known in KNOWN_PARAMETERS {
        if known == name {
            return Some(known);
        }
    }
    None
}

impl fmt::Display for DsnError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DsnError::Scheme => {
                formatter.write_str("DSN must start with postgres:// or postgresql://")
            }
            DsnError::User => formatter.write_str("DSN must name a user, as user@host"),
            DsnError::Host => formatter.write_str("DSN must name a host"),
            DsnError::Port => formatter.write_str("DSN port is not a port number"),
            DsnError::Escape => formatter.write_str("DSN has a bad percent escape"),
            DsnError::Fallback(mode) => write!(
                formatter,
                "sslmode={mode} may connect without TLS; use sslmode=verify-full, \
                 or sslmode=disable on a trusted network"
            ),
            DsnError::RootCert => formatter.write_str("DSN gives sslrootcert with sslmode=disable"),
            DsnError::Socket(host) => write!(
                formatter,
                "DSN host {host:?} is a Unix socket; Straum takes a host name or an IP address"
            ),
            DsnError::Hosts => formatter.write_str("DSN names more than one host"),
            DsnError::Parameter(Some(name)) => write!(
                formatter,
                "DSN parameter {name} is not supported as given; Straum takes sslmode and \
                 sslrootcert"
            ),
            DsnError::Parameter(None) => formatter.write_str(
                "DSN has a parameter Straum doesn't know; it takes sslmode and sslrootcert",
            ),
            DsnError::StrayAt => formatter.write_str(
                "DSN has an @ past its host; percent-encode @, ? and / in the password as \
                 %40, %3F and %2F",
            ),
            DsnError::PgHost => formatter.write_str("set PGHOST"),
            DsnError::PgHosts => formatter.write_str("PGHOST names more than one host"),
            DsnError::PgPort => formatter.write_str("PGPORT is not a port number"),
            DsnError::PgUser => formatter.write_str("set PGUSER"),
            DsnError::PgSslMode => formatter.write_str(
                "PGSSLMODE is not one Straum takes: disable, require, verify-ca or verify-full",
            ),
        }
    }
}

impl std::error::Error for DsnError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_urls() {
        let dsn =
            Dsn::parse("postgres://straum:s%40cr%3At@db.local:6543/taxi?sslmode=disable").unwrap();
        assert_eq!(dsn.host, "db.local");
        assert_eq!(dsn.port, 6543);
        assert_eq!(dsn.user, "straum");
        assert_eq!(dsn.password.as_deref(), Some("s@cr:t"));
        assert_eq!((dsn.user(), dsn.password()), ("straum", Some("s@cr:t")));
        assert_eq!(dsn.database, "taxi");
        assert_eq!(dsn.tls, Tls::Off);
        assert_eq!(
            dsn.to_string(),
            "postgres://straum@db.local:6543/taxi?sslmode=disable"
        );
        assert_eq!(
            format!("{dsn:?}"),
            "Dsn(postgres://straum@db.local:6543/taxi?sslmode=disable)"
        );

        let dsn = Dsn::parse("postgresql://ann@localhost").unwrap();
        assert_eq!(
            dsn.to_string(),
            "postgres://ann@localhost:5432/ann?sslmode=verify-full"
        );
        assert_eq!(dsn.tls, Tls::Verify { root_cert: None });
        assert_eq!(
            (dsn.port, dsn.password, dsn.database),
            (5432, None, "ann".to_owned())
        );
    }

    /// An IPv6 address goes in brackets, with or without a port, and
    /// `sslrootcert=system` trusts the system's roots, as libpq says it.
    #[test]
    fn reads_ipv6_hosts_and_system_roots() {
        for (url, port) in [
            ("postgres://ann@[::1]:6543/taxi?sslmode=disable", 6543),
            ("postgres://ann@[::1]/taxi?sslmode=disable", 5432),
        ] {
            let dsn = Dsn::parse(url).unwrap();
            assert_eq!((dsn.host.as_str(), dsn.port), ("::1", port), "{url}");
            assert!(
                dsn.to_string().starts_with("postgres://ann@[::1]:"),
                "{dsn}"
            );
        }
        let verified = Dsn::parse("postgres://ann@[2001:db8::1]/taxi").unwrap();
        assert!(matches!(verified.tls, Tls::Verify { .. }));
        let system = Dsn::parse("postgres://ann@h/taxi?sslrootcert=system").unwrap();
        assert_eq!(system.tls, verify(None));
        for (url, error) in [
            ("postgres://ann@[::1/taxi", DsnError::Host),
            ("postgres://ann@[::1]x/taxi", DsnError::Port),
            ("postgres://ann@[::1]:x/taxi", DsnError::Port),
        ] {
            assert_eq!(Dsn::parse(url), Err(error), "{url}");
        }
    }

    /// TLS, trusting the roots in `root_cert` if given.
    fn verify(root_cert: Option<&str>) -> Tls {
        Tls::Verify {
            root_cert: root_cert.map(str::to_owned),
        }
    }

    #[test]
    fn every_mode_but_disable_verifies() {
        let cases = [
            ("", verify(None)),
            ("sslmode=require", verify(None)),
            ("sslmode=verify-ca", verify(None)),
            ("sslmode=verify-full", verify(None)),
            ("sslmode=disable", Tls::Off),
            ("sslmode=disable&sslmode=require", verify(None)),
            ("sslmode=require&sslmode=disable", Tls::Off),
            ("sslrootcert=/ca%20s/a.pem", verify(Some("/ca s/a.pem"))),
            (
                "sslmode=verify-ca&sslrootcert=ca.pem",
                verify(Some("ca.pem")),
            ),
        ];
        for (query, tls) in cases {
            let dsn = Dsn::parse(&format!("postgres://a@h/d?{query}")).unwrap();
            assert_eq!(dsn.tls, tls, "{query}");
        }
        let dsn = Dsn::parse("postgres://a@h/d?sslmode=require&sslrootcert=ca.pem").unwrap();
        assert_eq!(
            dsn.to_string(),
            "postgres://a@h:5432/d?sslmode=verify-full&sslrootcert=ca.pem"
        );
        assert_eq!(Dsn::parse(&dsn.to_string()), Ok(dsn));
        // libpq looks a host up, with TLS or without.
        let dsn = Dsn::parse("postgres://a@-h/d?sslmode=disable").unwrap();
        assert_eq!((dsn.host.as_str(), dsn.tls), ("-h", Tls::Off));
    }

    #[test]
    fn rejects_urls() {
        let cases = [
            ("host=localhost user=straum", DsnError::Scheme),
            ("postgres://localhost/taxi", DsnError::User),
            ("postgres://:pw@localhost/taxi", DsnError::User),
            ("postgres://straum@/taxi", DsnError::Host),
            ("postgres://straum@h:99999/taxi", DsnError::Port),
            ("postgres://straum@h:x/taxi", DsnError::Port),
            ("postgres://we%2@h/taxi", DsnError::Escape),
            ("postgres://we%zz@h/taxi", DsnError::Escape),
            ("postgres://we%ff@h/taxi", DsnError::Escape),
            // Two hex digits, no sign, though Rust's parse takes one.
            ("postgres://we%+1@h/taxi", DsnError::Escape),
            (
                "postgres://straum@h/taxi?sslmode=allow",
                DsnError::Fallback("allow".into()),
            ),
            (
                "postgres://straum@h/taxi?sslmode=prefer",
                DsnError::Fallback("prefer".into()),
            ),
            (
                "postgres://straum@h/taxi?sslmode=Disable",
                DsnError::Parameter(Some("sslmode")),
            ),
            (
                "postgres://straum@h/taxi?sslmode=disable&sslrootcert=ca.pem",
                DsnError::RootCert,
            ),
            (
                "postgres://straum@h/taxi?sslrootcert=",
                DsnError::Parameter(Some("sslrootcert")),
            ),
            ("postgres://straum@h/taxi?sslrootcert=%g", DsnError::Escape),
            ("postgres://straum@h1,h2/taxi", DsnError::Hosts),
            (
                "postgres://straum@h1,h2:5432/taxi?sslmode=disable",
                DsnError::Hosts,
            ),
            (
                "postgres://straum@h/taxi?sslcert=me.pem",
                DsnError::Parameter(Some("sslcert")),
            ),
            (
                "postgres://straum@h/taxi?connect_timeout=5",
                DsnError::Parameter(Some("connect_timeout")),
            ),
            (
                "postgres://straum@h/taxi?sslmode",
                DsnError::Parameter(Some("sslmode")),
            ),
            // A password's tail is never repeated, nor read as the host.
            (
                "postgres://straum@h/taxi?secret=1",
                DsnError::Parameter(None),
            ),
            ("postgres://u:pa?ss@h/taxi", DsnError::StrayAt),
            ("postgres://u:pa/ss@evil/taxi", DsnError::StrayAt),
        ];
        for (url, error) in cases {
            assert_eq!(Dsn::parse(url), Err(error), "{url}");
        }
    }

    #[test]
    fn error_display() {
        let cases = [
            (
                DsnError::Scheme,
                "DSN must start with postgres:// or postgresql://",
            ),
            (DsnError::User, "DSN must name a user, as user@host"),
            (DsnError::Host, "DSN must name a host"),
            (DsnError::Port, "DSN port is not a port number"),
            (DsnError::Escape, "DSN has a bad percent escape"),
            (
                DsnError::Fallback("prefer".into()),
                "sslmode=prefer may connect without TLS; use sslmode=verify-full, \
                 or sslmode=disable on a trusted network",
            ),
            (
                DsnError::RootCert,
                "DSN gives sslrootcert with sslmode=disable",
            ),
            (
                DsnError::Parameter(Some("sslcert")),
                "DSN parameter sslcert is not supported as given; Straum takes sslmode and \
                 sslrootcert",
            ),
            (
                DsnError::Parameter(None),
                "DSN has a parameter Straum doesn't know; it takes sslmode and sslrootcert",
            ),
            (
                DsnError::StrayAt,
                "DSN has an @ past its host; percent-encode @, ? and / in the password as \
                 %40, %3F and %2F",
            ),
            (
                DsnError::Socket("/tmp".into()),
                "DSN host \"/tmp\" is a Unix socket; Straum takes a host name or an IP address",
            ),
            (DsnError::Hosts, "DSN names more than one host"),
            (DsnError::PgHost, "set PGHOST"),
            (DsnError::PgHosts, "PGHOST names more than one host"),
            (DsnError::PgPort, "PGPORT is not a port number"),
            (DsnError::PgUser, "set PGUSER"),
        ];
        for (error, message) in cases {
            assert_eq!(error.to_string(), message);
        }
    }

    fn blank() -> PgEnv {
        PgEnv {
            host: None,
            host_addr: None,
            port: None,
            user: None,
            os_user: None,
            password: None,
            database: None,
            sslmode: None,
            ssl_root_cert: None,
        }
    }

    #[test]
    fn reads_libpq_variables() {
        assert_eq!(Dsn::from_pg(&blank()).unwrap(), None);
        let mut env = blank();
        env.host = Some(String::new());
        env.user = Some(String::new());
        assert_eq!(Dsn::from_pg(&env).unwrap(), None);
        env.host = Some("db.example".into());
        env.port = Some("6543".into());
        env.user = Some("reader".into());
        env.password = Some("s@cr:t".into());
        env.database = Some("app".into());
        env.sslmode = Some("disable".into());
        let dsn = Dsn::from_pg(&env).unwrap().unwrap();
        assert_eq!(
            dsn,
            Dsn::parse("postgres://reader:s%40cr%3At@db.example:6543/app?sslmode=disable").unwrap()
        );
        env.sslmode = None;
        env.ssl_root_cert = Some("ca.pem".into());
        let verified = Dsn::from_pg(&env).unwrap().unwrap();
        assert_eq!(
            verified.tls,
            Tls::Verify {
                root_cert: Some("ca.pem".into()),
            }
        );
        env.user = None;
        env.os_user = Some("ann".into());
        env.database = None;
        env.password = None;
        env.ssl_root_cert = Some("system".into());
        env.host = None;
        env.host_addr = Some("127.0.0.1".into());
        env.port = None;
        let defaults = Dsn::from_pg(&env).unwrap().unwrap();
        assert_eq!(
            (
                defaults.user.as_str(),
                defaults.database.as_str(),
                defaults.port
            ),
            ("ann", "ann", 5432)
        );
        assert_eq!(defaults.host, "127.0.0.1");
        assert_eq!(defaults.password, None);
        assert_eq!(defaults.tls, Tls::Verify { root_cert: None });
    }

    #[test]
    fn refuses_bad_libpq_variables() {
        let mut env = blank();
        env.user = Some("reader".into());
        env.host = Some("a,b".into());
        assert_eq!(Dsn::from_pg(&env), Err(DsnError::PgHosts));
        env.host = None;
        assert_eq!(Dsn::from_pg(&env), Err(DsnError::PgHost));
        env.host = Some("db".into());
        env.port = Some("no".into());
        assert_eq!(Dsn::from_pg(&env), Err(DsnError::PgPort));
        env.port = None;
        env.user = None;
        assert_eq!(Dsn::from_pg(&env), Err(DsnError::PgUser));
        env.user = Some("reader".into());
        env.sslmode = Some("prefer".into());
        assert_eq!(Dsn::from_pg(&env), Err(DsnError::Fallback("prefer".into())));
        env.sslmode = Some("disable".into());
        env.ssl_root_cert = Some("ca.pem".into());
        assert_eq!(Dsn::from_pg(&env), Err(DsnError::RootCert));
        env.ssl_root_cert = None;
        // A Unix socket is refused, with TLS and without.
        for sslmode in [Some("disable"), None] {
            env.sslmode = sslmode.map(str::to_owned);
            for socket in ["/var/run/postgresql", "@abstract"] {
                env.host = Some(socket.into());
                assert_eq!(Dsn::from_pg(&env), Err(DsnError::Socket(socket.into())));
            }
        }
        env.host = Some("db".into());
        env.sslmode = Some("nope".into());
        let error = Dsn::from_pg(&env).unwrap_err();
        assert_eq!(error, DsnError::PgSslMode);
        assert_eq!(
            error.to_string(),
            "PGSSLMODE is not one Straum takes: disable, require, verify-ca or verify-full"
        );
    }
}
