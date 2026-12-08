//! `Error`, everything that stops straum-pg: the connection, PostgreSQL's
//! own errors, bytes it sent that don't read, a failed setup check, a
//! limit passed. Each module returns it; `source.rs` hands it to
//! `straum-app` as a `SourceError`, and Straum stops.

use std::fmt;
use std::io;

use straum_app::{Lsn, WalRemoved, format_mebibytes};
use straum_domain::RowError;

use crate::pgoutput::DecodeError;
use crate::problem::Problem;
use crate::unexpected::Unexpected;
use crate::value::ValueError;
use crate::wal::WalError;
use crate::watchdog::Verdict;

/// Whatever stops straum-pg, and Straum with it.
#[derive(Debug)]
pub(crate) enum Error {
    Io(io::Error),
    /// The server sent nothing within the read timeout.
    TimedOut,
    /// An error PostgreSQL sent.
    Server {
        code: String,
        message: String,
    },
    /// An error of the client, libpq, in its own words: a connection that
    /// failed to start, TLS, or a connection lost.
    Libpq(String),
    /// PostgreSQL sent something Straum didn't expect.
    Protocol(Unexpected),
    Decode(DecodeError),
    Value(ValueError),
    Wal(WalError),
    /// A loaded row that doesn't fit its table in straum.
    Row(RowError),
    /// The setup doesn't fit the spec; one line per problem, saying what to
    /// fix.
    Setup(Vec<Problem>),
    /// A transaction changed more rows Straum reads than
    /// `--max-transaction-rows` allows. Starting again is the cheap way
    /// through it: the new slot's snapshot is after the commit, so its rows
    /// come in the bulk load instead of being held and applied under the
    /// write lock.
    Transaction {
        lsn: Lsn,
        limit: usize,
    },
    /// A transaction's changes to the spec's tables hold more bytes than
    /// `--max-stream-memory` allows. Starting again is the way through
    /// it, as for [`Error::Transaction`].
    TransactionMemory {
        lsn: Lsn,
        limit: usize,
    },
    /// The physical stream holds more rows than `--max-page-memory`
    /// allows: pages, and changes of transactions not ended. Starting
    /// again lets go of them all.
    Memory {
        held: usize,
        limit: usize,
    },
    /// The stream queued more bytes of commits than `--max-stream-memory`
    /// allows while the tables loaded. Starting again lets go of them.
    StreamMemory {
        held: usize,
        limit: usize,
    },
    /// The watchdog ended the stream: the slot held more WAL than
    /// `--max-retained-wal` allows, or the watchdog couldn't read it.
    Watchdog(Verdict),
    /// The server lists no slot of this name: PostgreSQL ended the slot's
    /// session, which drops a temporary slot.
    SlotGone(String),
    /// The thread reading the stream has stopped.
    Stopped,
    /// The server no longer holds WAL that the physical stream asks for.
    /// The source gives the caller the inner error, so that it can choose.
    Removed(WalRemoved),
}

/// SQLSTATE `undefined_file`: a WAL file that a walsender cannot open
/// (`WalSndSegmentOpen` in `walsender.c`).
const UNDEFINED_FILE: &str = "58P01";
/// The text of that error. `CheckXLogRemoved` in `xlog.c` gives it with
/// another SQLSTATE when `errno` is not `ENOENT`.
const REMOVED: &str = "has already been removed";

impl Error {
    /// `self`, or [`Error::Removed`] when the server says that it removed
    /// the WAL that the physical stream asks for, which it read up to
    /// `reached`.
    pub(crate) fn removed_after(self, reached: Lsn) -> Error {
        match self {
            Error::Server { code, message }
                if code == UNDEFINED_FILE || message.contains(REMOVED) =>
            {
                Error::Removed(WalRemoved { reached })
            }
            other => other,
        }
    }
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Error {
        Error::Io(error)
    }
}

impl From<straum_libpq::Error> for Error {
    /// The end of a copy-both stream is a message that ended it.
    fn from(error: straum_libpq::Error) -> Error {
        match error {
            straum_libpq::Error::Server { code, message } => Error::Server { code, message },
            straum_libpq::Error::Libpq(text) => Error::Libpq(text),
            straum_libpq::Error::TimedOut => Error::TimedOut,
            straum_libpq::Error::CopyEnded => Error::Protocol(Unexpected::StreamEnded),
        }
    }
}

impl From<DecodeError> for Error {
    fn from(error: DecodeError) -> Error {
        Error::Decode(error)
    }
}

impl From<ValueError> for Error {
    fn from(error: ValueError) -> Error {
        Error::Value(error)
    }
}

impl From<WalError> for Error {
    fn from(error: WalError) -> Error {
        Error::Wal(error)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(error) => write!(formatter, "connection to PostgreSQL: {error}"),
            Error::TimedOut => write!(
                formatter,
                "connection to PostgreSQL: {}",
                straum_libpq::Error::TimedOut
            ),
            Error::Server { code, message } => write!(formatter, "PostgreSQL: {message} ({code})"),
            // libpq's text of a failed start names the connection itself.
            Error::Libpq(text) if text.starts_with("connection to server") => {
                formatter.write_str(text)
            }
            Error::Libpq(text) => write!(formatter, "connection to PostgreSQL: {text}"),
            Error::Protocol(what) => write!(formatter, "PostgreSQL sent {what}"),
            Error::Decode(error) => write!(formatter, "{error}"),
            Error::Value(error) => write!(formatter, "{error}"),
            Error::Wal(error) => write!(formatter, "{error}"),
            Error::Row(error) => write!(formatter, "loaded {error}"),
            Error::Setup(problems) => {
                for (index, problem) in problems.iter().enumerate() {
                    if index > 0 {
                        formatter.write_str("\n")?;
                    }
                    write!(formatter, "{problem}")?;
                }
                Ok(())
            }
            Error::Transaction { lsn, limit } => write!(
                formatter,
                "transaction {lsn} changes more than {limit} rows Straum reads, \
                 the --max-transaction-rows limit"
            ),
            Error::TransactionMemory { lsn, limit } => write!(
                formatter,
                "transaction {lsn} holds more than {limit} bytes of rows Straum reads, \
                 the --max-stream-memory limit"
            ),
            Error::Memory { held, limit } => write!(
                formatter,
                "the physical stream holds {held} bytes of rows, past the --max-page-memory \
                 limit of {limit}"
            ),
            Error::StreamMemory { held, limit } => write!(
                formatter,
                "the stream holds {held} bytes of commits while the tables load, past the \
                 --max-stream-memory limit of {limit}"
            ),
            Error::Watchdog(Verdict::Retained { retained, limit }) => write!(
                formatter,
                "PostgreSQL held {} of WAL for Straum's slot, past the --max-retained-wal \
                 limit of {}; the watchdog ended the slot's session",
                format_mebibytes(*retained),
                format_mebibytes(*limit)
            ),
            Error::Watchdog(Verdict::Unwatched { unwatched }) => write!(
                formatter,
                "the watchdog couldn't read Straum's slot for {} s, so it ended the stream \
                 rather than leave the slot's WAL unwatched",
                unwatched.as_secs()
            ),
            Error::SlotGone(slot) => write!(
                formatter,
                "slot {slot} is gone: PostgreSQL ended its session; the server log says why"
            ),
            Error::Stopped => formatter.write_str("the replication stream stopped"),
            Error::Removed(removed) => removed.fmt(formatter),
        }
    }
}

impl std::error::Error for Error {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::problem::{ServerProblem, WaitProblem};
    use straum_domain::ColumnType;

    /// The stream memory limit names the flag, what was held and the limit.
    #[test]
    fn display_stream_memory() {
        let error = Error::StreamMemory {
            held: 2048,
            limit: 1024,
        };
        assert_eq!(
            error.to_string(),
            "the stream holds 2048 bytes of commits while the tables load, past the \
             --max-stream-memory limit of 1024"
        );
    }

    /// A transaction past the stream memory limit names its LSN, the
    /// limit and the flag.
    #[test]
    fn display_transaction_memory() {
        let error = Error::TransactionMemory {
            lsn: Lsn(0x16_B374_D848),
            limit: 1 << 20,
        };
        assert_eq!(
            error.to_string(),
            "transaction 16/B374D848 holds more than 1048576 bytes of rows Straum reads, \
             the --max-stream-memory limit"
        );
    }

    /// libpq's own errors, and a read that timed out, read as a
    /// connection's; a copy that ended says so.
    #[test]
    fn display_libpq() {
        let refused = "connection to server at \"h\" (10.0.0.1), port 5432 failed: \
                       FATAL: no pg_hba.conf entry";
        let cases = [
            (
                Error::from(straum_libpq::Error::Libpq(
                    "SSL error: certificate verify failed".into(),
                )),
                "connection to PostgreSQL: SSL error: certificate verify failed",
            ),
            // A failed start names the connection, so the prefix would say
            // it twice.
            (
                Error::from(straum_libpq::Error::Libpq(refused.into())),
                refused,
            ),
            (
                Error::from(straum_libpq::Error::TimedOut),
                "connection to PostgreSQL: the server sent nothing within the read timeout",
            ),
            (
                Error::from(straum_libpq::Error::CopyEnded),
                "PostgreSQL sent a message that ended the stream",
            ),
        ];
        for (error, message) in cases {
            assert_eq!(error.to_string(), message);
        }
    }

    /// The server's error for WAL it removed is the caller's to choose
    /// on, with the LSN the stream reached. Other errors stay as they are.
    #[test]
    fn a_removed_segment_is_its_own_error() {
        let reached = Lsn(0x1_7A2A30);
        let removed = |code: &str, message: &str| {
            let error = Error::Server {
                code: code.into(),
                message: message.into(),
            };
            error.removed_after(reached)
        };
        let text = "requested WAL segment 000000010000000000000001 has already been removed";
        for code in [UNDEFINED_FILE, "XX000"] {
            let error = removed(code, text);
            assert!(
                matches!(error, Error::Removed(WalRemoved { reached: at }) if at == reached),
                "{code}"
            );
        }
        assert!(matches!(
            removed(UNDEFINED_FILE, "could not open file"),
            Error::Removed(_)
        ));
        for (code, message) in [("XX000", "internal error"), ("42P01", "no table")] {
            assert!(
                matches!(removed(code, message), Error::Server { .. }),
                "{code}"
            );
        }
        assert!(matches!(
            Error::Stopped.removed_after(reached),
            Error::Stopped
        ));
    }

    #[test]
    fn display() {
        let cases = [
            (
                Error::from(io::Error::new(io::ErrorKind::BrokenPipe, "gone")),
                "connection to PostgreSQL: gone",
            ),
            (
                Error::Server {
                    code: "42P01".into(),
                    message: "relation \"x\" does not exist".into(),
                },
                "PostgreSQL: relation \"x\" does not exist (42P01)",
            ),
            (
                Error::Protocol(Unexpected::StreamEnded),
                "PostgreSQL sent a message that ended the stream",
            ),
            (
                Error::Memory {
                    held: 2048,
                    limit: 1024,
                },
                "the physical stream holds 2048 bytes of rows, past the --max-page-memory \
                 limit of 1024",
            ),
            (
                Error::from(DecodeError::Short),
                "pgoutput message ends early",
            ),
            (
                Error::from(crate::value::read(ColumnType::Bool, "x").unwrap_err()),
                r#"can't read "x" as a boolean"#,
            ),
            (
                Error::Row(RowError::Missing),
                "loaded removed row was never added",
            ),
            (
                Error::Setup(vec![
                    Problem::Server(ServerProblem::WalCompressionZstd),
                    Problem::Wait {
                        waited_seconds: 60,
                        problem: WaitProblem::NotLogged,
                    },
                ]),
                "wal_compression is zstd; --wal physical reads off, pglz and lz4\n\
                 --wal physical waited 60 s for PostgreSQL to log which transactions run; \
                 GRANT EXECUTE ON FUNCTION pg_log_standby_snapshot() TO Straum's role",
            ),
            (
                Error::Transaction {
                    lsn: Lsn(0x16_B374_D848),
                    limit: 100_000,
                },
                "transaction 16/B374D848 changes more than 100000 rows Straum reads, \
                 the --max-transaction-rows limit",
            ),
            (
                Error::SlotGone("straum_1".into()),
                "slot straum_1 is gone: PostgreSQL ended its session; the server log says why",
            ),
            (Error::Stopped, "the replication stream stopped"),
        ];
        for (error, message) in cases {
            assert_eq!(error.to_string(), message);
        }
    }
}
