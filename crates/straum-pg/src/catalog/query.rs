//! Reading PostgreSQL's catalog (its system tables: `pg_class`,
//! `pg_attribute`, `pg_index`, `pg_type`, `pg_enum`,
//! `pg_publication_tables`) into a `Catalog` for the setup check: the
//! server's settings, then the spec's tables, their columns, their unique
//! indexes and their enums' labels, a query each. Also,
//! from `pg_locks`, the spec tables and the tables of the publication
//! that another session locks against a read.

use postgres_protocol::escape::escape_literal;
use straum_domain::Spec;

use super::{Catalog, Class, Column, EnumLabel, PublicationState, ReadScope, is_true, shape};
use crate::error::Error;
use crate::wire::Connection;

/// Reads what the setup check needs from the catalog: settings, the spec's
/// tables, their columns, their unique indexes and their enums' labels.
pub(crate) fn query(
    connection: &mut Connection,
    spec: &Spec,
    publication: &str,
) -> Result<Catalog, Error> {
    let publication = escape_literal(publication);
    let tables = table_list(spec);
    let mut catalog = settings(connection, &publication)?;
    catalog.classes = classes(connection, &publication, &tables)?;
    read_columns(connection, &publication, &tables, &mut catalog.classes)?;
    read_unique_keys(connection, &tables, &mut catalog.classes)?;
    catalog.labels = labels(connection, &tables)?;
    Ok(catalog)
}

/// The spec's tables and the tables of `publication` that another session
/// holds, or waits for, an `ACCESS EXCLUSIVE` lock on, the one lock that
/// blocks a read, as `schema.table`. `pg_publication_tables` locks each
/// table of the publication.
pub(crate) fn locked_tables(
    connection: &mut Connection,
    spec: &Spec,
    publication: &str,
) -> Result<Vec<String>, Error> {
    let rows = connection.rows(&format!(
        "SELECT DISTINCT n.nspname || '.' || c.relname
           FROM pg_locks l
           JOIN pg_class c ON c.oid = l.relation
           JOIN pg_namespace n ON n.oid = c.relnamespace
          WHERE l.pid <> pg_backend_pid() AND l.mode = 'AccessExclusiveLock'
            AND ((n.nspname, c.relname) IN (VALUES {})
                 OR c.oid IN (SELECT r.prrelid FROM pg_publication_rel r
                                JOIN pg_publication p ON p.oid = r.prpubid
                               WHERE p.pubname = {publication})
                 OR c.relnamespace IN (SELECT s.pnnspid FROM pg_publication_namespace s
                                         JOIN pg_publication p ON p.oid = s.pnpubid
                                        WHERE p.pubname = {publication})
                 OR EXISTS (SELECT FROM pg_publication p
                             WHERE p.pubname = {publication} AND p.puballtables))
          ORDER BY 1",
        table_list(spec),
        publication = escape_literal(publication)
    ))?;
    let mut tables = Vec::new();
    for row in rows {
        let Some(Some(table)) = row.into_iter().next() else {
            return Err(shape("locks"));
        };
        tables.push(table);
    }
    Ok(tables)
}

/// The spec's tables as an SQL list of `(schema, table)` pairs.
fn table_list(spec: &Spec) -> String {
    let mut pairs = Vec::new();
    for table in spec.tables() {
        pairs.push(format!(
            "({}, {})",
            escape_literal(table.schema.as_str()),
            escape_literal(table.name.as_str())
        ));
    }
    pairs.join(", ")
}

/// The server's settings, in a catalog with nothing else yet.
fn settings(connection: &mut Connection, publication: &str) -> Result<Catalog, Error> {
    let settings = connection.rows(&format!(
        "SELECT current_setting('server_version_num'), current_user, current_setting('wal_level'),
                current_setting('server_encoding'), pg_is_in_recovery(),
                current_setting('synchronous_standby_names'),
                (SELECT CASE WHEN pubviaroot THEN 'root'
                             WHEN pubinsert AND pubupdate AND pubdelete AND pubtruncate THEN 't'
                             ELSE 'f'
                        END
                   FROM pg_publication WHERE pubname = {publication})"
    ))?;
    let Some(row) = settings.into_iter().next() else {
        return Err(shape("settings"));
    };
    let [
        version,
        role,
        wal_level,
        server_encoding,
        in_recovery,
        synchronous_standby_names,
        published,
    ] = row.try_into().map_err(|_| shape("settings"))?;
    let server_version =
        (version.as_deref().unwrap_or_default().parse()).map_err(|_| shape("settings"))?;
    Ok(Catalog {
        server_version,
        role: role.unwrap_or_default(),
        wal_level: wal_level.unwrap_or_default(),
        server_encoding: server_encoding.unwrap_or_default(),
        in_recovery: in_recovery.as_deref().is_some_and(is_true),
        synchronous_standby_names: synchronous_standby_names.unwrap_or_default(),
        publication: publication_state(published.as_deref()),
        ..Catalog::default()
    })
}

/// What `pg_publication` says of the publication: no row when it doesn't
/// exist, else whether it publishes all four actions.
fn publication_state(all_actions: Option<&str>) -> PublicationState {
    match all_actions {
        None => PublicationState::Missing,
        Some("root") => PublicationState::ViaRoot,
        Some(text) if is_true(text) => PublicationState::AllActions,
        Some(_) => PublicationState::SomeActions,
    }
}

/// The spec's tables as `pg_class` has them, with no columns yet.
fn classes(
    connection: &mut Connection,
    publication: &str,
    tables: &str,
) -> Result<Vec<Class>, Error> {
    let rows = connection.rows(&format!(
        "SELECT c.oid, n.nspname, c.relname, c.relkind, c.relreplident,
                has_table_privilege(c.oid, 'SELECT'),
                p.tablename IS NOT NULL, p.rowfilter IS NOT NULL,
                EXISTS (SELECT 1 FROM pg_inherits i WHERE i.inhparent = c.oid),
                row_security_active(c.oid),
                EXISTS (SELECT 1 FROM pg_publication_rel r
                          JOIN pg_publication b ON b.oid = r.prpubid
                         WHERE b.pubname = {publication} AND r.prrelid = c.oid)
           FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
           LEFT JOIN pg_publication_tables p
                  ON p.pubname = {publication}
                 AND p.schemaname = n.nspname AND p.tablename = c.relname
          WHERE (n.nspname, c.relname) IN (VALUES {tables})"
    ))?;
    let mut classes = Vec::new();
    for row in rows {
        let [
            oid,
            schema,
            name,
            relkind,
            identity,
            select,
            published,
            row_filter,
            children,
            row_security,
            named,
        ] = row.try_into().map_err(|_| shape("relations"))?;
        classes.push(Class {
            oid: (oid.as_deref().unwrap_or_default().parse()).map_err(|_| shape("relations"))?,
            schema: schema.unwrap_or_default(),
            name: name.unwrap_or_default(),
            relkind: relkind.unwrap_or_default(),
            scope: ReadScope {
                children: children.as_deref() == Some("t"),
                row_security: row_security.as_deref() == Some("t"),
            },
            identity: identity.unwrap_or_default(),
            select: select.as_deref() == Some("t"),
            // Filled with the columns, each tested against the publication.
            published: published.as_deref().and_then(published_table),
            row_filter: row_filter.as_deref() == Some("t"),
            named: named.as_deref() == Some("t"),
            columns: Vec::new(),
            unique_keys: Vec::new(),
        });
    }
    Ok(classes)
}

/// No columns yet for a table the publication sends, `None` for one it
/// leaves out.
fn published_table(published: &str) -> Option<Vec<String>> {
    if is_true(published) {
        Some(Vec::new())
    } else {
        None
    }
}

/// Adds each class's columns, dropped ones left out, and the published
/// ones to its published list. Each name is tested against the
/// publication's list in SQL: a name may hold any separator.
fn read_columns(
    connection: &mut Connection,
    publication: &str,
    tables: &str,
    classes: &mut [Class],
) -> Result<(), Error> {
    let rows = connection.rows(&format!(
        "SELECT n.nspname, c.relname, a.attname, a.atttypid, a.atttypmod,
                format_type(a.atttypid, a.atttypmod), t.typtype, a.attgenerated,
                COALESCE(a.attname = ANY (p.attnames), false),
                COALESCE(l.collisdeterministic, true)
           FROM pg_attribute a
           JOIN pg_class c ON c.oid = a.attrelid
           JOIN pg_namespace n ON n.oid = c.relnamespace
           JOIN pg_type t ON t.oid = a.atttypid
           LEFT JOIN pg_collation l ON l.oid = a.attcollation
           LEFT JOIN pg_publication_tables p
                  ON p.pubname = {publication}
                 AND p.schemaname = n.nspname AND p.tablename = c.relname
          WHERE a.attnum > 0 AND NOT a.attisdropped
            AND (n.nspname, c.relname) IN (VALUES {tables})
          ORDER BY a.attnum"
    ))?;
    for row in rows {
        // None of these is ever null.
        let [
            schema,
            table,
            name,
            type_oid,
            typmod,
            type_name,
            typtype,
            generated,
            published,
            deterministic,
        ] = <[Option<String>; 10]>::try_from(row)
            .map_err(|_| shape("columns"))?
            .map(Option::unwrap_or_default);
        let Some(class) = class_mut(classes, &schema, &table) else {
            return Err(shape("columns"));
        };
        if let Some(names) = class.published.as_mut()
            && is_true(&published)
        {
            names.push(name.clone());
        }
        class.columns.push(Column {
            name,
            type_oid: type_oid.parse().map_err(|_| shape("columns"))?,
            typmod: typmod.parse().map_err(|_| shape("columns"))?,
            type_name,
            typtype,
            generated,
            deterministic: is_true(&deterministic),
        });
    }
    Ok(())
}

/// Adds to each class the key columns of each index that keeps them
/// unique for each row. PostgreSQL checks a deferrable constraint at the
/// end of the statement, or at the commit when it is `INITIALLY DEFERRED`.
/// So the stream can send a key two times.
fn read_unique_keys(
    connection: &mut Connection,
    tables: &str,
    classes: &mut [Class],
) -> Result<(), Error> {
    let rows = connection.rows(&format!(
        "SELECT n.nspname, c.relname, i.indexrelid, a.attname
           FROM pg_index i
           JOIN pg_class c ON c.oid = i.indrelid
           JOIN pg_namespace n ON n.oid = c.relnamespace
          CROSS JOIN unnest(i.indkey) WITH ORDINALITY AS k (attnum, place)
           JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum = k.attnum
          WHERE i.indisunique AND i.indisvalid AND i.indisready AND i.indimmediate
            AND i.indpred IS NULL AND i.indexprs IS NULL AND k.place <= i.indnkeyatts
            AND (n.nspname, c.relname) IN (VALUES {tables})
          ORDER BY i.indexrelid"
    ))?;
    let mut last_index = String::new();
    for row in rows {
        let [schema, table, index, column] = <[Option<String>; 4]>::try_from(row)
            .map_err(|_| shape("indexes"))?
            .map(Option::unwrap_or_default);
        let Some(class) = class_mut(classes, &schema, &table) else {
            return Err(shape("indexes"));
        };
        match class.unique_keys.last_mut() {
            Some(key) if index == last_index => key.push(column),
            _ => class.unique_keys.push(vec![column]),
        }
        last_index = index;
    }
    Ok(())
}

/// The class of `classes` that is `schema.table`, to add to.
// 'a: the class found is borrowed from `classes`, not from the names.
fn class_mut<'a>(classes: &'a mut [Class], schema: &str, table: &str) -> Option<&'a mut Class> {
    for class in classes {
        if class.schema == schema && class.name == table {
            return Some(class);
        }
    }
    None
}

/// Every label of every enum type a column of `tables`, an SQL list of
/// `(schema, table)` pairs, has.
pub(crate) fn labels(connection: &mut Connection, tables: &str) -> Result<Vec<EnumLabel>, Error> {
    let rows = connection.rows(&format!(
        "SELECT e.oid, e.enumtypid, e.enumlabel
           FROM pg_enum e
          WHERE e.enumtypid IN (SELECT a.atttypid
                                  FROM pg_attribute a
                                  JOIN pg_class c ON c.oid = a.attrelid
                                  JOIN pg_namespace n ON n.oid = c.relnamespace
                                 WHERE (n.nspname, c.relname) IN (VALUES {tables}))
          ORDER BY e.enumtypid, e.enumsortorder"
    ))?;
    let mut labels = Vec::new();
    for row in rows {
        let [oid, type_oid, label] = <[Option<String>; 3]>::try_from(row)
            .map_err(|_| shape("labels"))?
            .map(Option::unwrap_or_default);
        labels.push(EnumLabel {
            oid: oid.parse().map_err(|_| shape("labels"))?,
            type_oid: type_oid.parse().map_err(|_| shape("labels"))?,
            label,
        });
    }
    Ok(labels)
}
