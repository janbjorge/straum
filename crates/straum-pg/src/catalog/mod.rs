//! The setup check: does PostgreSQL hold the spec's tables in a shape
//! Straum can read and follow? `query` reads PostgreSQL's catalog (its
//! system tables: `pg_class`, `pg_attribute`, `pg_type`, `pg_enum`,
//! `pg_publication_tables`) on the connection that loads, so it sees the
//! tables as the load does; `check` compares that with the spec and gives
//! `source.rs` the tables ready to load, or every `Problem` found.
//! `query.rs` holds the reading, `followed.rs` what a running stream
//! checks of its tables again, `standby.rs` whether the server's
//! synchronous standbys could include Straum.

use postgres_protocol::escape::{escape_identifier, escape_literal};
use straum_domain::{
    ByKey, ColumnType, Dim, Fact, Identifier, Key, Literal, Reads, Spec, Via, decimal,
};

use crate::error::Error;
use crate::major::Major;
use crate::problem::{
    ColumnFix, ColumnProblem, Filter, Problem, ServerProblem, TableKind, TableNames, TableProblem,
    ViewProblem,
};
use crate::source::Replication;
use crate::unexpected::Unexpected;
use crate::value::{BPCHAR, FLOAT4, FLOAT8, Oid, type_of};
use crate::wire::{APPLICATION_NAME, Connection};

mod followed;
mod query;
mod standby;

pub(crate) use followed::{
    Followed, Logical, column_versions, publication_version, still_followed,
};
pub(crate) use query::{locked_tables, query};

/// A spec table as PostgreSQL has it, ready to read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Checked {
    /// The spec's name for it.
    pub(crate) name: Identifier,
    /// `pg_class.oid` when it was checked: another table made under its
    /// name has another, and pgoutput names a relation by it.
    pub(crate) oid: Oid,
    pub(crate) schema: Identifier,
    pub(crate) table_name: Identifier,
    /// What Straum reads of it, in order: `Fact::columns`, or the dim's
    /// key columns and then its attributes.
    pub(crate) columns: Vec<Identifier>,
    pub(crate) types: Vec<ColumnType>,
    /// The enum types its `::text` columns have, by OID. An enum's OID is
    /// its own, so the stream can't know one from a type Straum doesn't
    /// read without this list.
    pub(crate) enums: Vec<Oid>,
    /// Every column the publication sends, read or not, in the order a
    /// Relation lists them. Empty on a reload, which decodes none.
    pub(crate) layout: Vec<String>,
}

impl Checked {
    /// The type Straum reads `column` as; the column is one it reads.
    pub(crate) fn column_type(&self, column: &Identifier) -> ColumnType {
        let mut found = None;
        for (candidate, column_type) in self.columns.iter().zip(&self.types) {
            if candidate == column {
                found = Some(*column_type);
            }
        }
        found.expect("the column is in the table's row")
    }

    /// `schema.table`, unquoted, for messages.
    pub(crate) fn qualified(&self) -> String {
        qualified(&self.schema, &self.table_name)
    }

    /// How a problem names it.
    pub(crate) fn names(&self) -> TableNames {
        TableNames {
            name: self.name.clone(),
            qualified: self.qualified(),
        }
    }

    /// `name`, reading `columns` of `public.table`, none an enum.
    #[cfg(test)]
    pub(crate) fn public(
        name: &str,
        table: &str,
        columns: &[&str],
        types: Vec<ColumnType>,
    ) -> Checked {
        Checked {
            name: Identifier::new(name).unwrap(),
            oid: 0,
            schema: Identifier::new("public").unwrap(),
            table_name: Identifier::new(table).unwrap(),
            columns: identifiers(columns),
            types,
            enums: Vec::new(),
            layout: Vec::new(),
        }
    }
}

/// Each of `names` as an identifier, which a test knows is valid.
#[cfg(test)]
fn identifiers(names: &[&str]) -> Vec<Identifier> {
    let mut identifiers = Vec::new();
    for name in names {
        identifiers.push(Identifier::new(name).unwrap());
    }
    identifiers
}

/// `schema.table`, unquoted, for messages.
fn qualified(schema: &Identifier, table: &Identifier) -> String {
    format!("{schema}.{table}")
}

/// `"schema"."table"`, quoted for SQL.
pub(crate) fn escaped(schema: &Identifier, table: &Identifier) -> String {
    format!(
        "{}.{}",
        escape_identifier(schema.as_str()),
        escape_identifier(table.as_str())
    )
}

/// The spec's tables as checked, facts and dims, each loaded whole and
/// followed through the publication.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Tables {
    pub(crate) facts: Vec<Checked>,
    pub(crate) dims: Vec<Checked>,
    /// The labels of the enums the tables' read columns have, as loaded.
    pub(crate) labels: Vec<EnumLabel>,
}

impl Tables {
    /// A table by the spec's name for it, dim or fact.
    pub(crate) fn get(&self, name: &Identifier) -> &Checked {
        if let Some(fact) = named(&self.facts, name) {
            return fact;
        }
        named(&self.dims, name).expect("the spec's tables are checked")
    }

    /// A fact by the spec's name for it.
    pub(crate) fn fact(&self, name: &Identifier) -> &Checked {
        named(&self.facts, name).expect("the spec's facts are checked")
    }

    /// A dim by the spec's name for it.
    pub(crate) fn dim(&self, name: &Identifier) -> &Checked {
        named(&self.dims, name).expect("the spec's dims are checked")
    }
}

/// The table of `tables` the spec calls `name`, if there is one.
// 'a: the table found is borrowed from `tables`, not from `name`.
fn named<'a>(tables: &'a [Checked], name: &Identifier) -> Option<&'a Checked> {
    for table in tables {
        if table.name == *name {
            return Some(table);
        }
    }
    None
}

/// What Straum reads from the catalog; `check` holds every rule.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Catalog {
    pub(crate) server_version: u32,
    /// The role Straum signed in as.
    pub(crate) role: String,
    pub(crate) wal_level: String,
    pub(crate) server_encoding: String,
    /// `pg_is_in_recovery()`: a standby, which has no current WAL
    /// position to read.
    pub(crate) in_recovery: bool,
    pub(crate) synchronous_standby_names: String,
    pub(crate) publication: PublicationState,
    pub(crate) classes: Vec<Class>,
    /// Every label of every enum type a spec column has, in type order.
    pub(crate) labels: Vec<EnumLabel>,
}

/// Whether the publication exists, and which changes it publishes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum PublicationState {
    #[default]
    Missing,
    /// It leaves out inserts, updates, deletes or truncates.
    SomeActions,
    /// It publishes inserts, updates, deletes and truncates.
    AllActions,
    /// It sends the changes of a partition as changes of its root.
    ViaRoot,
}

/// One value of an enum type, as `pg_enum` lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EnumLabel {
    /// The label's own OID, which is what a row on disk stores.
    pub(crate) oid: Oid,
    pub(crate) type_oid: Oid,
    pub(crate) label: String,
    /// The transaction that last wrote its catalog row: a rename writes
    /// it, so a label renamed and renamed back shows.
    pub(crate) xmin: String,
    /// `enumsortorder`, its place among the labels.
    pub(crate) order: String,
}

/// A spec table as `pg_class` (PostgreSQL's list of tables) has it, with
/// what the publication sends of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Class {
    pub(crate) oid: Oid,
    pub(crate) schema: String,
    pub(crate) name: String,
    /// `pg_class.relkind`: `r` for a plain table.
    pub(crate) relkind: String,
    pub(crate) scope: ReadScope,
    /// `pg_class.relreplident`: `d`efault, `f`ull, `i`ndex or `n`othing.
    pub(crate) identity: String,
    pub(crate) select: bool,
    /// The columns the publication sends; `None` when it leaves the table
    /// out.
    pub(crate) published: Option<Vec<String>>,
    pub(crate) row_filter: bool,
    /// The publication names the table in `FOR TABLE`, not only by its
    /// schema or by `FOR ALL TABLES`.
    pub(crate) named: bool,
    pub(crate) columns: Vec<Column>,
}

/// Where a query of a table and the stream of its changes part: rows a
/// query reads that the stream names otherwise, or rows it hides that the
/// stream sends.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ReadScope {
    /// Another table inherits from it (`pg_inherits`), and a query reads
    /// its rows too.
    pub(crate) children: bool,
    /// Row-level security filters what Straum's role reads of it.
    pub(crate) row_security: bool,
}

/// A column of a spec table as `pg_attribute` and `pg_type` have it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Column {
    pub(crate) name: String,
    pub(crate) type_oid: Oid,
    pub(crate) typmod: i32,
    /// As `format_type` prints it, for messages.
    pub(crate) type_name: String,
    /// `pg_type.typtype`: `e` for an enum.
    pub(crate) typtype: String,
    /// `pg_attribute.attgenerated`: `v` for a virtual generated column,
    /// which no row on disk holds.
    pub(crate) generated: String,
    /// Whether its collation finds only equal bytes equal, or it has none.
    pub(crate) deterministic: bool,
}

/// Reads the catalog and checks it against the spec.
pub(crate) fn read(
    connection: &mut Connection,
    spec: &Spec,
    publication: &str,
    replication: Replication,
) -> Result<Tables, Error> {
    let catalog = query(connection, spec, publication)?;
    check(spec, &catalog, publication, replication).map_err(Error::Setup)
}

/// PostgreSQL's text for a true boolean.
fn is_true(text: &str) -> bool {
    text == "t"
}

fn shape(query: &'static str) -> Error {
    Error::Protocol(Unexpected::CatalogShape(query))
}

/// What a column is for, which decides the types it may have.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Purpose {
    /// The fact's time column: `timestamptz` or `timestamp`.
    Time,
    /// A value Straum sums, or keeps the least and greatest of.
    Number,
    /// A value Straum groups, joins or counts distinct.
    Key,
    /// A value Straum takes the `bool_and` or `bool_or` of.
    Boolean,
    /// A column whose null-ness is a key or is counted: any type Straum
    /// reads.
    Nullness,
}

impl Purpose {
    fn allows(self, column_type: ColumnType) -> bool {
        match self {
            Purpose::Time => matches!(column_type, ColumnType::Time { .. }),
            Purpose::Number => matches!(column_type, ColumnType::Int | ColumnType::Numeric { .. }),
            Purpose::Key => !matches!(column_type, ColumnType::Time { .. }),
            Purpose::Boolean => column_type == ColumnType::Bool,
            Purpose::Nullness => true,
        }
    }
}

/// Checks the catalog against the spec and returns every problem found,
/// each with what to change. On success, the tables ready to read.
pub(crate) fn check(
    spec: &Spec,
    catalog: &Catalog,
    publication: &str,
    replication: Replication,
) -> Result<Tables, Vec<Problem>> {
    let mut problems = Vec::new();
    check_server(catalog, publication, replication, &mut problems);
    // A replication connection it names may confirm commits alone.
    let streams = replication.streams();
    if streams && standby::names_standby(&catalog.synchronous_standby_names, APPLICATION_NAME) {
        problems.push(Problem::Server(ServerProblem::SynchronousStandby {
            setting: catalog.synchronous_standby_names.clone(),
        }));
    }
    // Its tables weren't read: the server's problems are all there is.
    if catalog.tables_unread() {
        return Err(problems);
    }
    let mut tables = Tables {
        facts: Vec::new(),
        dims: Vec::new(),
        labels: Vec::new(),
    };
    // Both kinds are loaded whole and followed through the publication.
    for dim in spec.dims() {
        let member = Member {
            name: dim.name.clone(),
            kind: TableKind::Dim,
            table: dim.table.clone(),
            uses: dim_uses(dim),
            as_text: dim.as_text.clone(),
        };
        let checked = check_table(member, catalog, publication, replication, &mut problems);
        tables.dims.extend(checked);
    }
    for fact in spec.facts() {
        let member = Member {
            name: fact.name.clone(),
            kind: TableKind::Fact,
            table: fact.table.clone(),
            uses: fact_uses(fact),
            as_text: fact.as_text.clone(),
        };
        let checked = check_table(member, catalog, publication, replication, &mut problems);
        tables.facts.extend(checked);
    }
    if problems.is_empty() {
        check_refs(spec, &tables, catalog, &mut problems);
    }
    for label in &catalog.labels {
        if reads_enum(&tables, label.type_oid) {
            tables.labels.push(label.clone());
        }
    }
    if problems.is_empty() {
        Ok(tables)
    } else {
        Err(problems)
    }
}

/// Whether a column of `tables` read is of the enum `type_oid`.
fn reads_enum(tables: &Tables, type_oid: Oid) -> bool {
    for table in tables.facts.iter().chain(&tables.dims) {
        if table.enums.contains(&type_oid) {
            return true;
        }
    }
    false
}

/// The server's version and settings, and the publication.
fn check_server(
    catalog: &Catalog,
    publication: &str,
    replication: Replication,
    problems: &mut Vec<Problem>,
) {
    if catalog.in_recovery {
        problems.push(Problem::Server(ServerProblem::Standby));
    }
    // ADR-0007.
    if catalog.major().is_too_old() {
        problems.push(Problem::Server(ServerProblem::TooOld {
            major: catalog.major(),
        }));
    }
    match replication {
        Replication::Logical => {
            // From 19, a logical slot turns logical decoding on under replica.
            let enough: &'static [&'static str] = if catalog.major().slot_turns_decoding_on() {
                &["replica", "logical"]
            } else {
                &["logical"]
            };
            if !enough.contains(&catalog.wal_level.as_str()) {
                problems.push(Problem::Server(ServerProblem::WalLevel {
                    wal_level: catalog.wal_level.clone(),
                    enough,
                }));
            }
            let publication = publication.to_owned();
            match catalog.publication {
                PublicationState::Missing => {
                    problems.push(Problem::Server(ServerProblem::NoPublication {
                        publication,
                    }));
                }
                PublicationState::SomeActions => {
                    problems.push(Problem::Server(ServerProblem::PublicationActions {
                        publication,
                    }));
                }
                PublicationState::AllActions => {}
                PublicationState::ViaRoot => {
                    problems.push(Problem::Server(ServerProblem::PublicationViaRoot {
                        publication,
                    }));
                }
            }
        }
        // A reload reads no WAL, so any level serves, and no publication.
        Replication::Reload { .. } => {}
    }
    // A connection is sent text in the database's encoding. SQL_ASCII
    // keeps any byte, so Straum refuses it.
    if catalog.is_sql_ascii() {
        problems.push(Problem::Server(ServerProblem::Encoding {
            encoding: catalog.server_encoding.clone(),
        }));
    }
}

/// A column the spec reads, and what for.
struct ColumnUse {
    column: Identifier,
    purpose: Purpose,
}

/// Every column the dim reads, the key columns first, each a key.
fn dim_uses(dim: &Dim) -> Vec<ColumnUse> {
    let mut uses = Vec::new();
    for column in dim.columns() {
        uses.push(ColumnUse {
            column: column.clone(),
            purpose: Purpose::Key,
        });
    }
    uses
}

/// Every column the fact reads, with what it is for.
fn fact_uses(fact: &Fact) -> Vec<ColumnUse> {
    let mut uses = vec![ColumnUse {
        column: fact.time.column.clone(),
        purpose: Purpose::Time,
    }];
    for by in &fact.by_keys {
        uses.push(match by {
            ByKey::Column { column, .. } => ColumnUse {
                column: column.clone(),
                purpose: Purpose::Key,
            },
            ByKey::IsNull { column, .. } => ColumnUse {
                column: column.clone(),
                purpose: Purpose::Nullness,
            },
        });
    }
    // A ref's fact-side via columns key the cells, selected or not.
    for column in fact.fact_vias() {
        uses.push(ColumnUse {
            column: column.clone(),
            purpose: Purpose::Key,
        });
    }
    for measure in &fact.measures {
        let Some(reads) = measure.aggregate.reads() else {
            continue;
        };
        let Some(column) = measure.aggregate.input() else {
            continue;
        };
        let purpose = match reads {
            Reads::Numbers => Purpose::Number,
            Reads::Values => Purpose::Key,
            Reads::Nullness => Purpose::Nullness,
            Reads::Booleans => Purpose::Boolean,
        };
        uses.push(ColumnUse {
            column: column.clone(),
            purpose,
        });
    }
    uses
}

/// A spec table as the spec reads it: what it is called, which columns it
/// reads for what, and which of them are written `::text`.
struct Member {
    name: Identifier,
    kind: TableKind,
    table: straum_domain::Table,
    /// Every column read, with what it is for; a column may come twice.
    uses: Vec<ColumnUse>,
    /// The columns written `::text`: enums, read as their labels
    /// (ADR-0004).
    as_text: Vec<Identifier>,
}

/// The checks every table gets.
fn check_table(
    Member {
        name,
        kind,
        table,
        uses,
        as_text,
    }: Member,
    catalog: &Catalog,
    publication: &str,
    replication: Replication,
    problems: &mut Vec<Problem>,
) -> Option<Checked> {
    let logical = replication.streams();
    let names = TableNames {
        name: name.clone(),
        qualified: qualified(&table.schema, &table.name),
    };
    let Some(class) = catalog.class(table.schema.as_str(), table.name.as_str()) else {
        problems.push(names.table_problem(TableProblem::Missing));
        return None;
    };
    let before = problems.len();
    if class.relkind != "r" {
        problems.push(names.table_problem(TableProblem::NotPlain));
        return None;
    }
    check_reads(class, catalog, &names, publication, replication, problems);
    // A missing publication is reported once, not per table.
    let published = match (&class.published, catalog.publication) {
        // A reload reads every table, every column.
        _ if !logical => None,
        (Some(published), _) => Some(published.as_slice()),
        (None, PublicationState::Missing) => None,
        (
            None,
            PublicationState::SomeActions
            | PublicationState::AllActions
            | PublicationState::ViaRoot,
        ) => {
            // The identity fix comes first: PostgreSQL refuses an update of
            // a published table with no identity.
            if class.identity != "f" {
                problems.push(names.table_problem(TableProblem::ReplicaIdentity { kind }));
            }
            problems.push(names.table_problem(TableProblem::NotPublished {
                publication: publication.to_owned(),
            }));
            return None;
        }
    };
    let reader = ColumnReader {
        table: &names,
        major: catalog.major(),
        publication,
        class,
        published,
        as_text: &as_text,
    };
    let read = reader.read(uses, problems);
    if problems.len() > before {
        return None;
    }
    // A reload reads no old row.
    if logical && class.identity != "f" {
        problems.push(names.table_problem(TableProblem::ReplicaIdentity { kind }));
    }
    Some(Checked {
        name,
        oid: class.oid,
        schema: table.schema.clone(),
        table_name: table.name.clone(),
        columns: read.columns,
        types: read.types,
        enums: read.enums,
        layout: class.published.clone().unwrap_or_default(),
    })
}

/// Whether the load and the stream read the plain table's rows alike: no
/// children, no policy, no row filter, readable, and in the WAL.
fn check_reads(
    class: &Class,
    catalog: &Catalog,
    names: &TableNames,
    publication: &str,
    replication: Replication,
    problems: &mut Vec<Problem>,
) {
    let logical = replication.streams();
    // A query of the table reads its children's rows too, the load
    // included, but their changes come under their own names.
    if class.scope.children {
        problems.push(names.table_problem(TableProblem::Children));
    }
    if !class.select {
        problems.push(names.table_problem(TableProblem::NoSelect));
    }
    // A policy filters the load, never the stream, which sends every row.
    if class.scope.row_security {
        problems.push(names.table_problem(TableProblem::RowSecurity {
            role: catalog.role.clone(),
        }));
    }
    if logical && class.row_filter {
        problems.push(names.table_problem(TableProblem::RowFilter {
            publication: publication.to_owned(),
        }));
    }
    // A table that only its schema or FOR ALL TABLES publishes can leave
    // the publication and return with no write that the check can see.
    if logical && class.published.is_some() && !class.named {
        problems.push(names.table_problem(TableProblem::NotNamed {
            publication: publication.to_owned(),
        }));
    }
}

/// What a table's columns are checked against, and named by in problems.
// Borrows the catalog's class and the member's lists for one table's check,
// which nothing outlives.
struct ColumnReader<'a> {
    table: &'a TableNames,
    /// The server's major, which says what may publish a generated column.
    major: Major,
    publication: &'a str,
    class: &'a Class,
    /// The columns the publication sends; `None` when it sends all.
    published: Option<&'a [String]>,
    as_text: &'a [Identifier],
}

/// The columns Straum reads of a table, each once, with their types, and
/// the enums among them.
struct ReadColumns {
    columns: Vec<Identifier>,
    types: Vec<ColumnType>,
    enums: Vec<Oid>,
}

impl ColumnReader<'_> {
    /// Each column of `uses` once, the problems of all of them in
    /// `problems`.
    fn read(&self, uses: Vec<ColumnUse>, problems: &mut Vec<Problem>) -> ReadColumns {
        let mut read = ReadColumns {
            columns: Vec::new(),
            types: Vec::new(),
            enums: Vec::new(),
        };
        for ColumnUse { column, purpose } in uses {
            match self.column_type(&column, purpose, &mut read.enums) {
                Err(problem) => problems.push(problem),
                Ok(_) if read.columns.contains(&column) => {}
                Ok(column_type) => {
                    read.columns.push(column);
                    read.types.push(column_type);
                }
            }
        }
        read
    }

    /// The type Straum reads `column_name` as for `purpose`, or what is
    /// wrong with it. An enum it reads goes in `enums`.
    fn column_type(
        &self,
        column_name: &Identifier,
        purpose: Purpose,
        enums: &mut Vec<Oid>,
    ) -> Result<ColumnType, Problem> {
        let Some(column) = self.class.column(column_name) else {
            return Err(self.problem(column_name, ColumnProblem::Missing));
        };
        if let Some(published) = self.published
            && !published.contains(&column.name)
        {
            let publication = self.publication.to_owned();
            let problem = match column.generated.as_str() {
                "s" => ColumnProblem::GeneratedNotPublished {
                    publication,
                    major: self.major,
                },
                "v" => ColumnProblem::VirtualGenerated,
                _ => ColumnProblem::NotPublished { publication },
            };
            return Err(self.problem(column_name, problem));
        }
        let column_type = match (self.as_text.contains(column_name), column.typtype == "e") {
            (true, true) => {
                if !enums.contains(&column.type_oid) {
                    enums.push(column.type_oid);
                }
                Some(ColumnType::Text)
            }
            (true, false) => return Err(self.is(column_name, column, ColumnFix::DropText)),
            (false, true) => return Err(self.is(column_name, column, ColumnFix::WriteText)),
            (false, false) => type_of(column.type_oid, column.typmod),
        };
        if column.type_oid == FLOAT4 || column.type_oid == FLOAT8 {
            return Err(self.is(column_name, column, ColumnFix::Float));
        }
        // PostgreSQL compares character(n) without its trailing spaces,
        // so 'ab' finds 'ab   '; Straum keeps and compares the text whole.
        if column.type_oid == BPCHAR && purpose == Purpose::Key {
            return Err(self.is(column_name, column, ColumnFix::Padded));
        }
        // Straum compares bytes, which such a collation does not.
        if !column.deterministic && purpose == Purpose::Key {
            return Err(self.is(column_name, column, ColumnFix::Nondeterministic));
        }
        match column_type {
            Some(column_type) if purpose.allows(column_type) => Ok(column_type),
            _ => Err(self.is(column_name, column, ColumnFix::Needs(purpose))),
        }
    }

    /// A problem with a column's type, and how to fix it.
    fn is(&self, column_name: &Identifier, column: &Column, fix: ColumnFix) -> Problem {
        let type_name = column.type_name.clone();
        self.problem(column_name, ColumnProblem::Type { type_name, fix })
    }

    fn problem(&self, column: &Identifier, problem: ColumnProblem) -> Problem {
        Problem::Column {
            table: self.table.clone(),
            column: column.clone(),
            problem,
        }
    }
}

/// Refs join fact columns to dim keys of the same type, and filters compare
/// columns with literals of their type, an enum's with one of its labels.
fn check_refs(spec: &Spec, tables: &Tables, catalog: &Catalog, problems: &mut Vec<Problem>) {
    for fact in spec.facts() {
        check_joins(fact, tables, problems);
        check_filters(fact, tables, catalog, problems);
    }
}

/// Each join's key columns read alike on both sides.
fn check_joins(fact: &Fact, tables: &Tables, problems: &mut Vec<Problem>) {
    let facts = tables.fact(&fact.name);
    for reference in &fact.refs {
        let dim = tables.dim(&reference.dim);
        for (via, key) in reference.via.iter().zip(&dim.columns) {
            let (via_name, via_type) = match via {
                Via::Fact(column) => (column.to_string(), facts.column_type(column)),
                Via::Attribute { through, column } => {
                    let parent = fact.reference(*through);
                    let name = format!("{}.{column}", parent.alias);
                    (name, tables.dim(&parent.dim).column_type(column))
                }
            };
            let key_type = dim.column_type(key);
            if via_type != key_type {
                problems.push(Problem::View {
                    view: fact.name.clone(),
                    problem: ViewProblem::JoinTypes {
                        join: reference.alias.clone(),
                        via: via_name,
                        via_type,
                        key: key.clone(),
                        key_type,
                    },
                });
            }
        }
    }
}

/// Each filter's literals fit their column, and an enum's are its labels.
fn check_filters(fact: &Fact, tables: &Tables, catalog: &Catalog, problems: &mut Vec<Problem>) {
    let mut filters = Vec::new();
    for measure in &fact.measures {
        filters.push((Filter::Measure(measure.name.clone()), &measure.filter));
    }
    filters.push((Filter::Where, &fact.filter));
    for (what, filter) in filters {
        for condition in filter {
            let FilterColumn {
                column_type,
                labels,
            } = filter_column(fact, &condition.key, tables, catalog);
            for value in &condition.values {
                // The rule asks follow too.
                let problem = if !column_type.fits(value) {
                    ViewProblem::FilterType {
                        filter: what.clone(),
                        key: condition.key.clone(),
                        column_type,
                        literal: literal(value),
                    }
                } else if let (Some(labels), Literal::Text(text)) = (&labels, value)
                    && !labels.labels.contains(text)
                {
                    ViewProblem::NotALabel {
                        filter: what.clone(),
                        key: condition.key.clone(),
                        literal: literal(value),
                        type_name: labels.type_name.clone(),
                    }
                } else {
                    continue;
                };
                problems.push(Problem::View {
                    view: fact.name.clone(),
                    problem,
                });
            }
        }
    }
}

/// What a filter's key compares its literals with.
struct FilterColumn {
    column_type: ColumnType,
    /// The labels of its column's enum; `None` when it is no enum.
    labels: Option<EnumLabels>,
}

/// The type a filter on `key` compares, and the labels of its column when
/// that is an enum.
fn filter_column(
    fact: &Fact,
    key: &Identifier,
    tables: &Tables,
    catalog: &Catalog,
) -> FilterColumn {
    let facts = tables.fact(&fact.name);
    match fact.resolve(key).expect("checked by Spec::new") {
        Key::ByKey(ByKey::Column { column, .. }) => FilterColumn {
            column_type: facts.column_type(column),
            labels: catalog.labels(facts, column),
        },
        // A null test is true or false, whatever its column.
        Key::ByKey(ByKey::IsNull { .. }) => FilterColumn {
            column_type: ColumnType::Bool,
            labels: None,
        },
        Key::Attribute(reference, attribute) => {
            let dim = tables.dim(&reference.dim);
            FilterColumn {
                column_type: dim.column_type(&attribute.column),
                labels: catalog.labels(dim, &attribute.column),
            }
        }
    }
}

/// An enum type's name, as `format_type` prints it, and its labels.
struct EnumLabels {
    type_name: String,
    labels: Vec<String>,
}

impl Catalog {
    /// The server's major.
    pub(crate) fn major(&self) -> Major {
        Major::of_version_num(self.server_version)
    }

    /// Whether the database keeps any byte, also bytes that are not UTF-8.
    fn is_sql_ascii(&self) -> bool {
        self.server_encoding == "SQL_ASCII"
    }

    /// Whether the catalog query leaves the spec's tables unread: the
    /// server is too old, or the database is `SQL_ASCII`.
    pub(crate) fn tables_unread(&self) -> bool {
        self.major().is_too_old() || self.is_sql_ascii()
    }

    /// An enum column's type name and labels; `None` for any other column.
    fn labels(&self, table: &Checked, column: &Identifier) -> Option<EnumLabels> {
        let class = self.class(table.schema.as_str(), table.table_name.as_str())?;
        let column = class.column(column)?;
        if column.typtype != "e" {
            return None;
        }
        let mut labels = Vec::new();
        for label in &self.labels {
            if label.type_oid == column.type_oid {
                labels.push(label.label.clone());
            }
        }
        Some(EnumLabels {
            type_name: column.type_name.clone(),
            labels,
        })
    }

    fn class(&self, schema: &str, name: &str) -> Option<&Class> {
        for class in &self.classes {
            if class.schema == schema && class.name == name {
                return Some(class);
            }
        }
        None
    }
}

impl Class {
    /// The column named `name`, if the table has one.
    fn column(&self, name: &Identifier) -> Option<&Column> {
        for column in &self.columns {
            if column.name == name.as_str() {
                return Some(column);
            }
        }
        None
    }
}

fn literal(value: &Literal) -> String {
    match value {
        Literal::Int(number) => number.to_string(),
        Literal::Text(text) => escape_literal(text),
        Literal::Bool(boolean) => boolean.to_string(),
        Literal::Decimal { units, scale } => decimal(*units, *scale),
    }
}
