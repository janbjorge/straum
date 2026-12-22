//! The setup check's problems: each thing wrong with PostgreSQL's setup
//! for the spec, and what to change. `catalog/` finds most of them in
//! PostgreSQL's catalog (its system tables), the decoder one more as the
//! stream runs, and a start the ones about waiting. Each prints as
//! one line of `Error::Setup`.

use std::fmt;

use postgres_protocol::escape::escape_identifier;

use straum_domain::{ColumnType, Identifier};

use crate::catalog::Purpose;
use crate::major::Major;
use crate::wire::APPLICATION_NAME;

/// A transaction id, as PostgreSQL numbers transactions in its WAL.
pub(crate) type Xid = u32;

/// One line of a failed setup check, naming what is wrong and what to run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Problem {
    Server(ServerProblem),
    Table {
        table: TableNames,
        problem: TableProblem,
    },
    Column {
        table: TableNames,
        column: Identifier,
        problem: ColumnProblem,
    },
    View {
        view: Identifier,
        problem: ViewProblem,
    },
    /// A start waited this long and gave up.
    Wait {
        waited_seconds: u64,
        problem: WaitProblem,
    },
}

/// How a problem names a table: the spec's name, then `schema.table`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TableNames {
    pub(crate) name: Identifier,
    pub(crate) qualified: String,
}

impl TableNames {
    /// `problem` with this table as a whole.
    /// The table as SQL to run names it.
    fn sql(&self) -> String {
        match self.qualified.split_once('.') {
            Some((schema, table)) => format!("{}.{}", sql_name(schema), sql_name(table)),
            None => sql_name(&self.qualified),
        }
    }

    pub(crate) fn table_problem(&self, problem: TableProblem) -> Problem {
        Problem::Table {
            table: self.clone(),
            problem,
        }
    }
}

/// What is wrong with the server's version, settings or publication.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ServerProblem {
    /// A standby in recovery, not the primary.
    Standby,
    /// Older than `Major::OLDEST` (ADR-0007).
    TooOld {
        major: Major,
    },
    /// Below what the replication needs; `enough` lists what would do.
    WalLevel {
        wal_level: String,
        enough: &'static [&'static str],
    },
    NoPublication {
        publication: String,
    },
    /// `publish_via_partition_root` is on: a spec table attached to a
    /// published root sends its changes as the root's.
    PublicationViaRoot {
        publication: String,
    },
    /// The publication leaves out inserts, updates, deletes or truncates.
    PublicationActions {
        publication: String,
    },
    /// The publication was altered after the load: a change made while it
    /// left a spec table out did not come.
    PublicationChanged {
        publication: String,
    },
    /// `synchronous_standby_names`, as `setting`, could count Straum as
    /// a synchronous standby, whose word alone a commit then waits for.
    SynchronousStandby {
        setting: String,
    },
    /// `role` may not run a function that reads the system identifier
    /// or the timeline, which the save file of a reload holds.
    NoIdentity {
        role: String,
    },
    /// Straum reads text as UTF-8, and `SQL_ASCII` bytes can be any
    /// bytes.
    Encoding {
        encoding: String,
    },
}

/// What is wrong with a spec table as a whole.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TableProblem {
    Missing,
    NotPlain,
    /// Another table inherits from it, whose rows a query of it reads.
    Children,
    NoSelect,
    /// Row-level security filters what Straum's role, `role`, reads of
    /// it.
    RowSecurity {
        role: String,
    },
    RowFilter {
        publication: String,
    },
    /// Published by its schema or by `FOR ALL TABLES` only.
    NotNamed {
        publication: String,
    },
    NotPublished {
        publication: String,
    },
    /// Under its name is now another table than the one loaded: renamed
    /// away and another made, or dropped and made again.
    Replaced,
    /// A label of an enum it reads was renamed or dropped: its rows
    /// loaded hold the old one.
    Relabelled,
    /// Rewritten after the load's snapshot was taken, which sees it empty.
    Rewritten,
    /// A column Straum reads was altered while streaming: `ALTER COLUMN ..
    /// TYPE` rewrites the rows, even to the same type, and the logical
    /// stream sends none of it.
    Altered,
    /// No `REPLICA IDENTITY FULL`.
    ReplicaIdentity {
        kind: TableKind,
    },
}

/// Which of the spec's two kinds of table a table is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TableKind {
    Fact,
    Dim,
}

/// What is wrong with one column of a spec table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ColumnProblem {
    Missing,
    NotPublished {
        publication: String,
    },
    /// A stored generated column the publication leaves out: pgoutput
    /// publishes one only from the major that `Major::publishes_generated`
    /// names, when asked.
    GeneratedNotPublished {
        publication: String,
        major: Major,
    },
    /// A virtual generated column, which no row on disk holds: pgoutput
    /// publishes none, and a column list can't name one.
    VirtualGenerated,
    /// A type the spec can't read the column as. `type_name` is as
    /// `format_type` prints it.
    Type {
        type_name: String,
        fix: ColumnFix,
    },
    /// Dropped or changed type while the stream ran.
    Changed,
}

/// What to change about a column's type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ColumnFix {
    /// Written `::text` but no enum.
    DropText,
    /// An enum not written `::text`.
    WriteText,
    /// A type the column's purpose doesn't allow.
    Needs(Purpose),
    /// `character(n)` as a key, which PostgreSQL compares without its
    /// trailing spaces.
    Padded,
    /// `real` or `double precision`, whatever the use.
    Float,
    /// A key with a collation that finds texts of unlike bytes equal.
    Nondeterministic,
}

/// What is wrong with a view's joins or filters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ViewProblem {
    /// A join whose two sides read as different types. `via` is the column
    /// the join reads its key from, `alias.column` for a chain.
    JoinTypes {
        join: Identifier,
        via: String,
        via_type: ColumnType,
        key: Identifier,
        key_type: ColumnType,
    },
    /// A filter literal, as SQL writes it, that doesn't fit its column.
    FilterType {
        filter: Filter,
        key: Identifier,
        column_type: ColumnType,
        literal: String,
    },
    /// A filter text that is no label of its enum column's type.
    NotALabel {
        filter: Filter,
        key: Identifier,
        literal: String,
        type_name: String,
    },
}

/// Which filter of a view a problem is in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Filter {
    Measure(Identifier),
    Where,
}

/// What a start waited for in vain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WaitProblem {
    /// These transactions, open on the server, to end before a logical
    /// slot could be made.
    SlotCreation(Vec<Xid>),
    /// Locks on these spec tables, `schema.table`, that another session
    /// holds or waits for against a read.
    Locked(Vec<String>),
}

/// The words PostgreSQL reserves: each needs quotes as a name.
const RESERVED: &str = " all analyse analyze and any array as asc asymmetric authorization \
    binary both case cast check collate collation column concurrently constraint create cross \
    current_catalog current_date current_role current_schema current_time current_timestamp \
    current_user default deferrable desc distinct do else end except false fetch for foreign \
    freeze from full grant group having ilike in initially inner intersect into is isnull join \
    lateral leading left like limit localtime localtimestamp natural not notnull null offset on \
    only or order outer overlaps placing primary references returning right select session_user \
    similar some symmetric system_user table tablesample then to trailing true union unique user \
    using variadic verbose when where window with ";

/// `name` as SQL to run writes it: in quotes only where it needs them.
fn sql_name(name: &str) -> String {
    let plain = name.starts_with(|first: char| first.is_ascii_lowercase() || first == '_')
        && name
            .chars()
            .all(|letter| letter.is_ascii_lowercase() || letter.is_ascii_digit() || letter == '_')
        && !RESERVED.contains(&format!(" {name} "));
    if plain {
        name.to_owned()
    } else {
        escape_identifier(name)
    }
}

impl fmt::Display for Problem {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Problem::Server(problem) => write!(formatter, "{problem}"),
            Problem::Table { table, problem } => write_table(table, problem, formatter),
            Problem::Column {
                table,
                column,
                problem,
            } => write_column(table, column, problem, formatter),
            Problem::View { view, problem } => write!(formatter, "view {view}: {problem}"),
            Problem::Wait {
                waited_seconds,
                problem,
            } => write_wait(*waited_seconds, problem, formatter),
        }
    }
}

impl fmt::Display for ServerProblem {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ServerProblem::Standby => formatter
                .write_str("the server is a standby in recovery; give Straum the primary's DSN"),
            ServerProblem::TooOld { major } => write!(
                formatter,
                "PostgreSQL {major} is too old; Straum needs {} or newer",
                Major::OLDEST
            ),
            ServerProblem::WalLevel { wal_level, enough } => write!(
                formatter,
                "wal_level is {wal_level}; Straum needs {}, which takes a restart",
                enough.join(" or ")
            ),
            ServerProblem::NoPublication { publication } => write!(
                formatter,
                "publication {publication} does not exist; run the SQL straum plan prints"
            ),
            ServerProblem::PublicationActions { publication } => write!(
                formatter,
                "publication {publication} must publish insert, update, delete and truncate"
            ),
            ServerProblem::PublicationViaRoot { publication } => write!(
                formatter,
                "publication {publication} has publish_via_partition_root: ALTER PUBLICATION {} \
                 SET (publish_via_partition_root = false)",
                sql_name(publication)
            ),
            ServerProblem::PublicationChanged { publication } => write!(
                formatter,
                "publication {publication} was altered after the load; \
                 a change made in between can be missing"
            ),
            ServerProblem::SynchronousStandby { setting } => write!(
                formatter,
                "synchronous_standby_names is '{setting}', which names Straum's connection, \
                 application_name {APPLICATION_NAME}: a commit only Straum confirmed could be \
                 lost on failover; name your standbys there, not * or {APPLICATION_NAME}"
            ),
            ServerProblem::NoIdentity { role } => write!(
                formatter,
                "Straum's role can't read the system identifier and the timeline for the \
                 save file: GRANT EXECUTE ON FUNCTION pg_control_system(), \
                 pg_walfile_name(pg_lsn), pg_current_wal_insert_lsn() TO {role}",
                role = sql_name(role)
            ),
            ServerProblem::Encoding { encoding } => write!(
                formatter,
                "the database's encoding is {encoding}; Straum reads UTF8 text"
            ),
        }
    }
}

fn write_table(
    table: &TableNames,
    problem: &TableProblem,
    formatter: &mut fmt::Formatter<'_>,
) -> fmt::Result {
    let TableNames { name, qualified } = table;
    match problem {
        TableProblem::Missing => write!(formatter, "{name}: table {qualified} does not exist"),
        TableProblem::NotPlain => write!(formatter, "{name}: {qualified} is not a plain table"),
        TableProblem::Children => write!(
            formatter,
            "{name}: tables inherit from {qualified}; Straum reads a table without children"
        ),
        TableProblem::NoSelect => write!(
            formatter,
            "{name}: Straum's role can't read {qualified}: GRANT SELECT ON {}",
            table.sql()
        ),
        TableProblem::RowSecurity { role } => write!(
            formatter,
            "{name}: row-level security filters what {role} reads of {qualified}; \
             Straum needs every row: ALTER ROLE {} BYPASSRLS, as a superuser",
            sql_name(role)
        ),
        TableProblem::RowFilter { publication } => write!(
            formatter,
            "{name}: publication {publication} filters the rows of {qualified}; \
             Straum needs every row"
        ),
        TableProblem::NotNamed { publication } => write!(
            formatter,
            "{name}: publication {publication} holds {qualified} only by its schema or FOR ALL \
             TABLES; Straum needs FOR TABLE: DROP PUBLICATION {}, then run the SQL straum plan \
             prints",
            sql_name(publication)
        ),
        TableProblem::NotPublished { publication } => write!(
            formatter,
            "{name}: publication {publication} leaves out {qualified}: \
             ALTER PUBLICATION {} ADD TABLE {}",
            sql_name(publication),
            table.sql()
        ),
        TableProblem::Replaced => write!(
            formatter,
            "{name}: {qualified} is another table than the one Straum loaded"
        ),
        TableProblem::Relabelled => write!(
            formatter,
            "{name}: a label of an enum {qualified} reads was renamed"
        ),
        TableProblem::Rewritten => write!(
            formatter,
            "{name}: {qualified} was rewritten as Straum started"
        ),
        TableProblem::Altered => write!(
            formatter,
            "{name}: a column Straum reads of {qualified} was altered"
        ),
        TableProblem::ReplicaIdentity { kind } => write!(
            formatter,
            "{kind} {name}: Straum needs the whole old row of every update and delete: \
             ALTER TABLE {} REPLICA IDENTITY FULL",
            table.sql()
        ),
    }
}

fn write_column(
    table: &TableNames,
    column: &Identifier,
    problem: &ColumnProblem,
    formatter: &mut fmt::Formatter<'_>,
) -> fmt::Result {
    let TableNames { name, qualified } = table;
    match problem {
        ColumnProblem::Missing => write!(formatter, "{name}: {qualified} has no column {column}"),
        ColumnProblem::NotPublished { publication } => write!(
            formatter,
            "{name}: publication {publication} leaves out column {column} of {qualified}"
        ),
        ColumnProblem::GeneratedNotPublished { major, .. } if !major.publishes_generated() => {
            write!(
                formatter,
                "{name}: column {column} of {qualified} is generated, which pgoutput on \
                 PostgreSQL {major} can't publish: read the columns it is computed from"
            )
        }
        ColumnProblem::GeneratedNotPublished { publication, .. } => write!(
            formatter,
            "{name}: publication {publication} leaves out generated column {column} of \
             {qualified}: ALTER PUBLICATION {} SET (publish_generated_columns = \
             stored), or name it in the publication's column list",
            sql_name(publication)
        ),
        ColumnProblem::VirtualGenerated => write!(
            formatter,
            "{name}: column {column} of {qualified} is a virtual generated column, which \
             pgoutput can't publish: read the columns it is computed from"
        ),
        ColumnProblem::Type { type_name, fix } => {
            let fix = match fix {
                ColumnFix::DropText => ", not an enum; drop the ::text".to_owned(),
                ColumnFix::WriteText => format!(", an enum; write {column}::text"),
                ColumnFix::Needs(purpose) => format!("; {}", needs(*purpose)),
                ColumnFix::Padded => "; PostgreSQL compares it without its trailing spaces, \
                                      and Straum can't: make it text or varchar"
                    .to_owned(),
                ColumnFix::Float => "; Straum reads no float type, as its sums can't equal \
                                     PostgreSQL's exactly: make it numeric(p, s) with p at most 18 and s at most 38"
                    .to_owned(),
                ColumnFix::Nondeterministic => "; its collation is not deterministic, so \
                                                PostgreSQL can find two texts equal that \
                                                Straum keeps apart: give it a deterministic \
                                                collation"
                    .to_owned(),
            };
            write!(
                formatter,
                "{name}: column {column} of {qualified} is {type_name}{fix}"
            )
        }
        ColumnProblem::Changed => write!(
            formatter,
            "{name}: column {column} of {qualified} was dropped or changed type"
        ),
    }
}

/// What to change about a column of the wrong type for `purpose`, after
/// what the column is.
fn needs(purpose: Purpose) -> &'static str {
    match purpose {
        Purpose::Time => "Straum needs timestamptz or timestamp there",
        Purpose::Number => {
            "Straum needs an integer type or numeric(p, s) with p at most 18 and s at most 38 there"
        }
        Purpose::Key => {
            "Straum needs an integer type, numeric(p, s), boolean, text, date or uuid there"
        }
        Purpose::Boolean => "Straum needs boolean there",
        Purpose::Nullness => {
            "Straum needs a type it reads there: an integer type, numeric(p, s), \
             boolean, text, timestamptz, timestamp, date or uuid"
        }
    }
}

impl fmt::Display for ViewProblem {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ViewProblem::JoinTypes {
                join,
                via,
                via_type,
                key,
                key_type,
            } => write!(
                formatter,
                "join {join} joins {via} ({via_type}) to {key} ({key_type}); they must read alike"
            ),
            ViewProblem::FilterType {
                filter,
                key,
                column_type,
                literal,
            } => {
                write!(
                    formatter,
                    "{filter} compares {key} ({column_type}) with {literal}"
                )?;
                match column_type.spelling() {
                    Some(spelling) => write!(formatter, "; {spelling}"),
                    None => Ok(()),
                }
            }
            ViewProblem::NotALabel {
                filter,
                key,
                literal,
                type_name,
            } => write!(
                formatter,
                "{filter} compares {key} with {literal}, which is no label of {type_name}"
            ),
        }
    }
}

impl fmt::Display for TableKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TableKind::Fact => formatter.write_str("fact"),
            TableKind::Dim => formatter.write_str("dim"),
        }
    }
}

impl fmt::Display for Filter {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Filter::Measure(name) => write!(formatter, "measure {name}"),
            Filter::Where => formatter.write_str("WHERE"),
        }
    }
}

fn write_wait(
    waited_seconds: u64,
    problem: &WaitProblem,
    formatter: &mut fmt::Formatter<'_>,
) -> fmt::Result {
    match problem {
        WaitProblem::SlotCreation(xids) => write!(
            formatter,
            "the start waited {waited_seconds} s for transactions open on the server to end \
             before its slot could be made: xid {}; a long or prepared one \
             (pg_prepared_xacts) holds the start back",
            xid_list(xids)
        ),
        WaitProblem::Locked(tables) => write!(
            formatter,
            "the start waited {waited_seconds} s for a lock on {}; another session holds \
             or waits for one that blocks a read, as ALTER TABLE takes",
            tables.join(", ")
        ),
    }
}

/// Each problem as the line it prints, for tests that compare text.
#[cfg(test)]
pub(crate) fn lines(problems: &[Problem]) -> Vec<String> {
    let mut lines = Vec::new();
    for problem in problems {
        lines.push(problem.to_string());
    }
    lines
}

/// Transaction ids, comma-separated.
fn xid_list(xids: &[Xid]) -> String {
    let mut texts = Vec::new();
    for xid in xids {
        texts.push(xid.to_string());
    }
    texts.join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A line of SQL to run must run: a name can be a word SQL reserves,
    /// or hold a capital or a hyphen. A plain name stays as it is.
    #[test]
    fn the_sql_to_run_quotes_each_name_that_needs_it() {
        let table = |qualified: &str| TableNames {
            name: Identifier::new("trips").unwrap(),
            qualified: qualified.to_owned(),
        };
        let not_published = table("public.order").table_problem(TableProblem::NotPublished {
            publication: "my-pub".to_owned(),
        });
        let sql = r#"ALTER PUBLICATION "my-pub" ADD TABLE public."order""#;
        assert!(not_published.to_string().ends_with(sql), "{not_published}");
        let hidden = table("public.trips").table_problem(TableProblem::RowSecurity {
            role: "Analyst".to_owned(),
        });
        let sql = r#"ALTER ROLE "Analyst" BYPASSRLS"#;
        assert!(hidden.to_string().contains(sql), "{hidden}");
    }
}
