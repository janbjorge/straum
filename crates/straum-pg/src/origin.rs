//! The origin of a reload start (ADR-0027): the system identifier and
//! the timeline from SQL functions, and the hashes of the spec and of
//! its tables, which the server computes with SHA-256. A save file holds
//! the origin of the start that wrote it. A start uses only a file whose
//! origin agrees with its own.

use std::time::Duration;

use postgres_protocol::escape::escape_literal;
use straum_app::Origin;
use straum_domain::{Spec, Store};

use crate::Dsn;
use crate::error::Error;
use crate::plan::table_names;
use crate::problem::{Problem, ServerProblem};
use crate::unexpected::Unexpected;
use crate::wire::{Connection, ConnectionKind, first_row_value};

const HASHES: &str = "the hashes of the spec and its tables";
/// The system identifier, and the timeline as the first 8 hex digits
/// of the name of the WAL file that PostgreSQL writes now.
pub(crate) const IDENTITY: &str = "SELECT (pg_control_system()).system_identifier,
                               substr(pg_walfile_name(pg_current_wal_insert_lsn()), 1, 8)";
/// The SQLSTATE of an action that the role may not do.
const INSUFFICIENT_PRIVILEGE: &str = "42501";

/// The origin of a start now, read on a plain connection of its own,
/// which a role with only `SELECT` may open, and `dsn` kept on the
/// server that the connection reached. It makes no slot. With a list of
/// hosts, the snapshot of the start must reach this server, or the
/// origin can name another server. A read that gives nothing for
/// `timeout` fails. [`refused`] gives the fix of an error.
pub(crate) fn read_plain(
    dsn: &Dsn,
    spec: &Spec,
    timeout: Duration,
) -> Result<(Origin, Dsn), Error> {
    let mut connection = Connection::connect(dsn, ConnectionKind::Sql)?;
    connection.set_read_timeout(timeout);
    let server = connection.same_server(dsn);
    let identified = connection.rows(IDENTITY)?;
    let system = first_row_value(&identified, 0).and_then(|value| value.parse().ok());
    let timeline = first_row_value(&identified, 1).and_then(timeline_of);
    let (Some(system), Some(timeline)) = (system, timeline) else {
        return Err(Error::Protocol(Unexpected::CatalogShape(IDENTITY)));
    };
    let rows = connection.rows(&hashes(spec))?;
    let spec_hash = first_row_value(&rows, 0).and_then(digest);
    let schema = first_row_value(&rows, 1).and_then(digest);
    let (Some(spec_hash), Some(schema)) = (spec_hash, schema) else {
        return Err(Error::Protocol(Unexpected::CatalogShape(HASHES)));
    };
    let origin = Origin {
        system,
        timeline,
        spec_hash,
        format: Store::FORMAT_FINGERPRINT,
        schema,
    };
    Ok((origin, server))
}

/// The timeline in the first 8 hex digits of a WAL file name.
fn timeline_of(hex: &str) -> Option<u32> {
    u32::from_str_radix(hex, 16).ok()
}

/// `error` of [`read_plain`], or the setup problem of a role that may
/// not run the functions of [`IDENTITY`], which names the fix. It reads
/// the role on `connection`.
pub(crate) fn refused(connection: &mut Connection, error: Error) -> Error {
    let Error::Server { code, .. } = &error else {
        return error;
    };
    if code != INSUFFICIENT_PRIVILEGE {
        return error;
    }
    let rows = match connection.rows("SELECT current_user") {
        Ok(rows) => rows,
        Err(error) => return error,
    };
    let role = first_row_value(&rows, 0).unwrap_or_default().to_owned();
    let problem = ServerProblem::NoIdentity { role };
    Error::Setup(vec![Problem::Server(problem)])
}

/// The SQL that gives two hashes. The spec hash covers the spec as
/// Straum parsed it, so a change of a comment or of white space keeps
/// it. The schema hash covers each spec table in the order of the spec:
/// the OID of the database, then the OID of the table, its file node and
/// its replica identity, then each column with its number, name and type,
/// dropped columns too. A rewrite of a table, such as `VACUUM FULL` or
/// `TRUNCATE`, gives a new file node. A database made from a template
/// keeps the OIDs of the tables, but has its own OID. A table that is not
/// there still adds its name.
fn hashes(spec: &Spec) -> String {
    let mut names = Vec::new();
    for name in table_names(spec) {
        names.push(escape_literal(&name));
    }
    format!(
        "SELECT encode(sha256(convert_to({spec}, 'UTF8')), 'hex'),
                encode(sha256(convert_to(coalesce(string_agg(
                    concat_ws(' ', (SELECT d.oid FROM pg_catalog.pg_database d
                                     WHERE d.datname = current_database()),
                              t.n, t.name, c.oid, pg_relation_filenode(c.oid),
                              c.relreplident, a.attnum, a.attname,
                              format_type(a.atttypid, a.atttypmod), a.attisdropped),
                    E'\\n' ORDER BY t.n, a.attnum), ''), 'UTF8')), 'hex')
           FROM unnest(ARRAY[{names}]::text[]) WITH ORDINALITY AS t (name, n)
           LEFT JOIN pg_class c ON c.oid = to_regclass(t.name)
           LEFT JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum > 0",
        spec = escape_literal(&format!("{spec:?}")),
        names = names.join(", ")
    )
}

/// 64 hex digits as 32 bytes, or `None` for any other text.
fn digest(hex: &str) -> Option<[u8; 32]> {
    if hex.len() != 64 {
        return None;
    }
    let mut bytes = [0; 32];
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(hex.get(index * 2..index * 2 + 2)?, 16).ok()?;
    }
    Some(bytes)
}

#[cfg(test)]
mod tests {
    use super::{digest, timeline_of};

    #[test]
    fn a_timeline_is_hex() {
        assert_eq!(timeline_of("00000001"), Some(1));
        assert_eq!(timeline_of("0000000A"), Some(10));
        assert_eq!(timeline_of("00000010"), Some(16));
        assert_eq!(timeline_of("0000000Z"), None);
    }

    #[test]
    fn a_digest_is_64_hex_digits() {
        let hex = "00ff".repeat(16);
        let mut expected = [0; 32];
        for pair in expected.chunks_mut(2) {
            pair[1] = 0xff;
        }
        assert_eq!(digest(&hex), Some(expected));
    }

    #[test]
    fn other_text_is_no_digest() {
        for text in ["", "00", &"0".repeat(65), &"zz".repeat(32), &"é".repeat(32)] {
            assert_eq!(digest(text), None, "{text}");
        }
    }
}
