//! What a running stream checks of its tables with each reading of the
//! WAL: the changes that no message of the stream tells.

use std::collections::HashMap;

use postgres_protocol::escape::escape_literal;

use super::standby::names_standby;
use super::{Checked, EnumLabel, is_true, shape};
use crate::error::Error;
use crate::problem::{Problem, ServerProblem, TableProblem};
use crate::value::Oid;
use crate::wire::{APPLICATION_NAME, Connection};

/// The spec's tables a logical stream follows, as loaded.
#[derive(Debug, Clone)]
pub(crate) struct Followed {
    /// The facts, then the dims.
    pub(crate) tables: Vec<Checked>,
    /// The labels of their enums.
    pub(crate) labels: Vec<EnumLabel>,
    /// The versions of the columns read.
    pub(crate) versions: Vec<ColumnVersions>,
    /// The version of the publication.
    pub(crate) publication: String,
}

/// Fails once a change that sends no message the stream reads makes the
/// rows loaded, or the changes to come, wrong. The setup check of the next
/// start says what to do. No check here locks a table.
pub(crate) fn still_followed(
    connection: &mut Connection,
    followed: &Followed,
    publication: &str,
) -> Result<(), Error> {
    let mut problems = Vec::new();
    moved(connection, followed, &mut problems)?;
    relabelled(connection, followed, &mut problems)?;
    altered(connection, followed, &mut problems)?;
    // A table that was dropped left the publication too.
    if problems.is_empty() {
        publication_changed(connection, followed, publication, &mut problems)?;
    }
    standby_named(connection, &mut problems)?;
    if problems.is_empty() {
        return Ok(());
    }
    Err(Error::Setup(problems))
}

/// A problem for each table that is gone from under its name, that is
/// another table now, or that another table inherits from. A query of the
/// table counts a child's rows, but their changes come under the child's
/// name.
fn moved(
    connection: &mut Connection,
    followed: &Followed,
    problems: &mut Vec<Problem>,
) -> Result<(), Error> {
    let mut values = Vec::new();
    for (index, table) in followed.tables.iter().enumerate() {
        values.push(format!(
            "({index}, {}, {})",
            escape_literal(table.schema.as_str()),
            escape_literal(table.table_name.as_str())
        ));
    }
    let rows = connection.rows(&format!(
        "SELECT c.oid, EXISTS (SELECT FROM pg_inherits i WHERE i.inhparent = c.oid)
           FROM (VALUES {}) AS t(at, schema, name)
           LEFT JOIN pg_namespace n ON n.nspname = t.schema
           LEFT JOIN pg_class c ON c.relnamespace = n.oid AND c.relname = t.name
          ORDER BY t.at",
        values.join(", ")
    ))?;
    for (table, row) in followed.tables.iter().zip(rows) {
        let problem = match row.as_slice() {
            [None, _] => TableProblem::Missing,
            [Some(oid), _] if *oid != table.oid.to_string() => TableProblem::Replaced,
            [_, Some(children)] if is_true(children) => TableProblem::Children,
            _ => continue,
        };
        problems.push(table.names().table_problem(problem));
    }
    Ok(())
}

/// A problem when `publication` has another version than the one loaded:
/// a change made while it left a spec table out did not come.
fn publication_changed(
    connection: &mut Connection,
    followed: &Followed,
    publication: &str,
    problems: &mut Vec<Problem>,
) -> Result<(), Error> {
    let now = publication_version(connection, &followed.tables, publication)?;
    if now != followed.publication {
        problems.push(Problem::Server(ServerProblem::PublicationChanged {
            publication: publication.to_owned(),
        }));
    }
    Ok(())
}

/// The version of `publication` for `tables`: the `oid` and `xmin` of its
/// catalog row and of the row of each table in `pg_publication_rel`, where
/// the setup check needs each table. `ALTER PUBLICATION` writes these rows
/// anew when it drops, adds or filters a table, or sets the actions it
/// publishes. pgoutput reads each change with the publication of its time,
/// so a change made between two such statements does not come, though the
/// publication is then as it was.
/// The read takes no lock on a table.
pub(crate) fn publication_version(
    connection: &mut Connection,
    tables: &[Checked],
    publication: &str,
) -> Result<String, Error> {
    let mut oids = Vec::new();
    for table in tables {
        oids.push(table.oid.to_string());
    }
    let rows = connection.rows(&format!(
        "SELECT string_agg(v, ',' ORDER BY v) FROM (
             SELECT 'publication ' || p.oid || ':' || p.xmin
               FROM pg_publication p WHERE p.pubname = {publication}
             UNION ALL
             SELECT 'table ' || r.oid || ':' || r.xmin
               FROM pg_publication_rel r JOIN pg_publication p ON p.oid = r.prpubid
              WHERE p.pubname = {publication} AND r.prrelid IN ({oids})
         ) AS t(v)",
        publication = escape_literal(publication),
        oids = oids.join(", ")
    ))?;
    let Some(Ok([version])) = rows.into_iter().next().map(<[Option<String>; 1]>::try_from) else {
        return Err(shape("publication version"));
    };
    Ok(version.unwrap_or_default())
}

/// A problem when `synchronous_standby_names` names Straum's connection:
/// a reload changes it while Straum runs.
fn standby_named(connection: &mut Connection, problems: &mut Vec<Problem>) -> Result<(), Error> {
    let rows = connection.rows("SHOW synchronous_standby_names")?;
    let Some(Ok([setting])) = rows.into_iter().next().map(<[Option<String>; 1]>::try_from) else {
        return Err(shape("synchronous_standby_names"));
    };
    let setting = setting.unwrap_or_default();
    if names_standby(&setting, APPLICATION_NAME) {
        problems.push(Problem::Server(ServerProblem::SynchronousStandby {
            setting,
        }));
    }
    Ok(())
}

/// A problem for each table whose enum has a label loaded that is now
/// another, or gone. A label added is no problem: no row loaded has it.
fn relabelled(
    connection: &mut Connection,
    followed: &Followed,
    problems: &mut Vec<Problem>,
) -> Result<(), Error> {
    if followed.labels.is_empty() {
        return Ok(());
    }
    let mut oids = Vec::new();
    for label in &followed.labels {
        oids.push(label.oid.to_string());
    }
    let rows = connection.rows(&format!(
        "SELECT oid, enumlabel FROM pg_enum WHERE oid IN ({})",
        oids.join(", ")
    ))?;
    let mut now = HashMap::new();
    for row in rows {
        let [oid, label] = <[Option<String>; 2]>::try_from(row)
            .map_err(|_| shape("labels now"))?
            .map(Option::unwrap_or_default);
        let oid: Oid = oid.parse().map_err(|_| shape("labels now"))?;
        now.insert(oid, label);
    }
    let mut changed = Vec::new();
    for label in &followed.labels {
        if now.get(&label.oid) != Some(&label.label) && !changed.contains(&label.type_oid) {
            changed.push(label.type_oid);
        }
    }
    for table in &followed.tables {
        for type_oid in &changed {
            if table.enums.contains(type_oid) {
                problems.push(table.names().table_problem(TableProblem::Relabelled));
                break;
            }
        }
    }
    Ok(())
}

/// The version of a table's columns Straum reads: each one's type, the
/// transaction that last wrote its catalog row, and the table's file.
/// `ALTER COLUMN .. TYPE` writes the row anew and rewrites the table's
/// rows, to the same type too, which the logical stream sends nothing
/// of. `VACUUM FULL` and `CLUSTER` rewrite the rows alone, with the same
/// values, and leave the catalog row. A column-level `GRANT`, `SET
/// STATISTICS`, `SET STORAGE`, a first `SET DEFAULT`, `SET NOT NULL` or
/// `DROP NOT NULL` write the catalog row alone and leave the file. A
/// rename over a column, or a drop and an add again, puts another column
/// under its name at another `attnum`. So a column is altered when its
/// type or `attnum` changed, or its catalog row and the file both did;
/// the last also takes such a write and a `VACUUM FULL` both since the
/// load, and stops Straum for nothing, which is safe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ColumnVersions {
    pub(crate) oid: Oid,
    /// `name:attnum:atttypid:atttypmod:attcollation` of each column read,
    /// in column order.
    pub(crate) types: String,
    /// The `xmin` of each column's catalog row, in column order.
    pub(crate) rows: String,
    /// `pg_class.relfilenode`: the table's file.
    pub(crate) file: String,
}

impl ColumnVersions {
    /// Whether `now` is a version Straum did not load: see the type.
    fn is_altered_in(&self, now: &ColumnVersions) -> bool {
        self.types != now.types || (self.rows != now.rows && self.file != now.file)
    }
}

/// The versions of `tables`' columns read, as `connection` sees them.
pub(crate) fn column_versions(
    connection: &mut Connection,
    tables: &[Checked],
) -> Result<Vec<ColumnVersions>, Error> {
    let mut wanted = Vec::new();
    for table in tables {
        for column in &table.columns {
            wanted.push(format!(
                "({}::oid, {}::name)",
                table.oid,
                escape_literal(column.as_str())
            ));
        }
    }
    // A left join keeps a table whose read columns are all gone, so it
    // fails as altered. A dropped table leaves `pg_class` and fails as
    // missing.
    let rows = connection.rows(&format!(
        "SELECT c.oid,
                COALESCE(string_agg(
                    a.attname || ':' || a.attnum || ':' || a.atttypid || ':' || a.atttypmod
                        || ':' || a.attcollation,
                    ',' ORDER BY a.attnum
                ), ''),
                COALESCE(string_agg(a.xmin::text, ',' ORDER BY a.attnum), ''),
                c.relfilenode
           FROM (VALUES {}) AS t(rel, col)
           JOIN pg_class c ON c.oid = t.rel
           LEFT JOIN pg_attribute a
                  ON a.attrelid = c.oid AND a.attname = t.col AND NOT a.attisdropped
          GROUP BY c.oid, c.relfilenode",
        wanted.join(", ")
    ))?;
    let mut found = Vec::new();
    for row in rows {
        let [oid, types, rows, file] = <[Option<String>; 4]>::try_from(row)
            .map_err(|_| shape("column versions"))?
            .map(Option::unwrap_or_default);
        found.push(ColumnVersions {
            oid: oid.parse().map_err(|_| shape("column versions"))?,
            types,
            rows,
            file,
        });
    }
    Ok(found)
}

/// A problem for each table whose columns read have another version now.
/// A table gone or replaced has its own problem already.
fn altered(
    connection: &mut Connection,
    followed: &Followed,
    problems: &mut Vec<Problem>,
) -> Result<(), Error> {
    let now = column_versions(connection, &followed.tables)?;
    for table in &followed.tables {
        let loaded = versions_of(&followed.versions, table.oid);
        let current = versions_of(&now, table.oid);
        if let (Some(loaded), Some(current)) = (loaded, current)
            && loaded.is_altered_in(current)
        {
            problems.push(table.names().table_problem(TableProblem::Altered));
        }
    }
    Ok(())
}

/// The versions of `all` of the table `oid`, if it has any.
fn versions_of(all: &[ColumnVersions], oid: Oid) -> Option<&ColumnVersions> {
    let mut found = None;
    for versions in all {
        if versions.oid == oid {
            found = Some(versions);
        }
    }
    found
}
