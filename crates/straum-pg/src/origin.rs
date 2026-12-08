//! The origin of a start (ADR-0027): the system identifier and the
//! timeline from `IDENTIFY_SYSTEM`, and the hashes of the spec and of its
//! tables, which the server computes with SHA-256. A save file holds the
//! origin of the start that wrote it. A start resumes only from a file
//! whose origin agrees with its own.

use postgres_protocol::escape::escape_literal;
use straum_app::Origin;
use straum_domain::{Spec, Store};

use crate::Dsn;
use crate::error::Error;
use crate::plan::table_names;
use crate::unexpected::Unexpected;
use crate::wire::{Connection, ConnectionKind, first_row_value};

const IDENTIFY: &str = "IDENTIFY_SYSTEM";
const HASHES: &str = "the hashes of the spec and its tables";

/// The origin of a start now, read on a replication connection of its
/// own, and `dsn` kept on the server that the connection reached. It
/// makes no slot. With a list of hosts, the stream of the start must
/// reach this server, or the origin can name another server.
pub(crate) fn read(dsn: &Dsn, spec: &Spec) -> Result<(Origin, Dsn), Error> {
    let mut connection = Connection::connect(dsn, ConnectionKind::Replication)?;
    let server = connection.same_server(dsn);
    let identified = connection.rows(IDENTIFY)?;
    let system = first_row_value(&identified, 0).and_then(|value| value.parse().ok());
    let timeline = first_row_value(&identified, 1).and_then(|value| value.parse().ok());
    let (Some(system), Some(timeline)) = (system, timeline) else {
        return Err(Error::Protocol(Unexpected::CatalogShape(IDENTIFY)));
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

/// The SQL that gives two hashes. The spec hash covers the spec as
/// Straum parsed it, so a change of a comment or of white space keeps
/// it. The schema hash covers each spec table in the order of the spec:
/// its OID, its file node and its replica identity, then each column
/// with its number, name and type, dropped columns too. A rewrite of a
/// table, such as `VACUUM FULL` or `TRUNCATE`, gives a new file node,
/// so the physical WAL names the table differently. A table that is not
/// there still adds its name.
fn hashes(spec: &Spec) -> String {
    let mut names = Vec::new();
    for name in table_names(spec) {
        names.push(escape_literal(&name));
    }
    format!(
        "SELECT encode(sha256(convert_to({spec}, 'UTF8')), 'hex'),
                encode(sha256(convert_to(coalesce(string_agg(
                    concat_ws(' ', t.n, t.name, c.oid, pg_relation_filenode(c.oid),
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
    use super::digest;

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
