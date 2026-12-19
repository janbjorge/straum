//! The setup check's problems: each thing wrong with PostgreSQL's setup
//! for the spec, and what to change. `catalog/` finds most of them in
//! PostgreSQL's catalog (its system tables), the decoder one more as the
//! stream runs, and a start the ones about waiting. Each prints as
//! one line of `Error::Setup`.

use std::fmt;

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
    /// The publication leaves out inserts, updates, deletes or truncates.
    PublicationActions {
        publication: String,
    },
    /// The publication was altered after the load: a change made while it
    /// left a spec table out did not come.
    PublicationChanged {
        publication: String,
    },
    /// The physical stream needs a page whole after each checkpoint.
    FullPageWrites {
        setting: String,
    },
    /// Newer than the majors the physical stream's layouts were tested
    /// on, `Major::OLDEST` to `Major::NEWEST_PHYSICAL`.
    TooNewForPhysical {
        major: Major,
    },
    /// `synchronous_standby_names`, as `setting`, could count Straum as
    /// a synchronous standby, whose word alone a commit then waits for.
    SynchronousStandby {
        setting: String,
    },
    /// The physical stream can't read pages compressed with zstd.
    WalCompressionZstd,
    /// `role` may not run a function that reads the system identifier
    /// or the timeline, which the save file of a reload holds.
    NoIdentity {
        role: String,
    },
    /// The streams read text as UTF-8: the physical one from pages, the
    /// logical one from `SQL_ASCII` bytes, which can be any bytes.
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
    /// Unlogged, so the physical WAL holds none of its changes.
    Unlogged,
    /// Row-level security filters what Straum's role, `role`, reads of
    /// it.
    RowSecurity {
        role: String,
    },
    RowFilter {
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
    /// A type the spec can't read the column as. `type_name` is as
    /// `format_type` prints it.
    Type {
        type_name: String,
        fix: ColumnFix,
    },
    /// Dropped or changed type while the stream ran.
    Changed,
    /// A virtual generated column, which the physical WAL holds no value
    /// of.
    Virtual,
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
    /// PostgreSQL to log which transactions run.
    NotLogged,
    /// These transactions, open before the start, to end.
    OpenTransactions(Vec<Xid>),
    /// These transactions, open on the server, to end before a logical
    /// slot could be made.
    SlotCreation(Vec<Xid>),
    /// These transactions, whose commits the stream read, to show in a
    /// snapshot: the load's, or that of the layouts read after DDL.
    InvisibleCommits(Vec<Xid>),
    /// Locks on these spec tables, `schema.table`, that another session
    /// holds or waits for against a read.
    Locked(Vec<String>),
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
            ServerProblem::PublicationChanged { publication } => write!(
                formatter,
                "publication {publication} was altered after the load; \
                 a change made in between can be missing"
            ),
            ServerProblem::FullPageWrites { setting } => write!(
                formatter,
                "full_page_writes is {setting}; --wal physical needs on"
            ),
            ServerProblem::TooNewForPhysical { major } => write!(
                formatter,
                "--wal physical reads the WAL of PostgreSQL {} to \
                 {}, not {major}; \
                 read it through logical decoding",
                Major::OLDEST,
                Major::NEWEST_PHYSICAL
            ),
            ServerProblem::SynchronousStandby { setting } => write!(
                formatter,
                "synchronous_standby_names is '{setting}', which names Straum's connection, \
                 application_name {APPLICATION_NAME}: a commit only Straum confirmed could be \
                 lost on failover; name your standbys there, not * or {APPLICATION_NAME}"
            ),
            ServerProblem::WalCompressionZstd => formatter
                .write_str("wal_compression is zstd; --wal physical reads off, pglz and lz4"),
            ServerProblem::NoIdentity { role } => write!(
                formatter,
                "Straum's role can't read the system identifier and the timeline for the \
                 save file: GRANT EXECUTE ON FUNCTION pg_control_system(), \
                 pg_walfile_name(pg_lsn), pg_current_wal_insert_lsn() TO {role}"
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
            "{name}: Straum's role can't read {qualified}: GRANT SELECT ON {qualified}"
        ),
        TableProblem::Unlogged => write!(
            formatter,
            "{name}: {qualified} is unlogged, so the WAL holds none of its changes: \
             ALTER TABLE {qualified} SET LOGGED"
        ),
        TableProblem::RowSecurity { role } => write!(
            formatter,
            "{name}: row-level security filters what {role} reads of {qualified}; \
             Straum needs every row: ALTER ROLE {role} BYPASSRLS, as a superuser"
        ),
        TableProblem::RowFilter { publication } => write!(
            formatter,
            "{name}: publication {publication} filters the rows of {qualified}; \
             Straum needs every row"
        ),
        TableProblem::NotPublished { publication } => write!(
            formatter,
            "{name}: publication {publication} leaves out {qualified}: \
             ALTER PUBLICATION {publication} ADD TABLE {qualified}"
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
             ALTER TABLE {qualified} REPLICA IDENTITY FULL"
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
                 PostgreSQL {major} can't publish: read the columns it is computed from, \
                 or follow it with --wal physical"
            )
        }
        ColumnProblem::GeneratedNotPublished { publication, .. } => write!(
            formatter,
            "{name}: publication {publication} leaves out generated column {column} of \
             {qualified}: ALTER PUBLICATION {publication} SET (publish_generated_columns = \
             stored), or name it in the publication's column list"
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
                                     PostgreSQL's exactly: make it numeric(p, s) with p at most 18"
                    .to_owned(),
            };
            write!(
                formatter,
                "{name}: column {column} of {qualified} is {type_name}{fix}"
            )
        }
        ColumnProblem::Virtual => write!(
            formatter,
            "{name}: column {column} of {qualified} is virtual, so the WAL holds no value of it; \
             --wal physical needs it STORED"
        ),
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
        Purpose::Number => "Straum needs an integer type or numeric(p, s) with p at most 18 there",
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
        WaitProblem::NotLogged => write!(
            formatter,
            "--wal physical waited {waited_seconds} s for PostgreSQL to log which transactions \
             run; GRANT EXECUTE ON FUNCTION pg_log_standby_snapshot() TO Straum's role"
        ),
        WaitProblem::OpenTransactions(xids) => write!(
            formatter,
            "--wal physical waited {waited_seconds} s for transactions open before it started \
             to end: xid {}; a long or prepared one (pg_prepared_xacts) holds the start back",
            xid_list(xids)
        ),
        WaitProblem::SlotCreation(xids) => write!(
            formatter,
            "the start waited {waited_seconds} s for transactions open on the server to end \
             before its slot could be made: xid {}; a long or prepared one \
             (pg_prepared_xacts) holds the start back",
            xid_list(xids)
        ),
        WaitProblem::InvisibleCommits(xids) => write!(
            formatter,
            "--wal physical waited {waited_seconds} s for transactions it read the commits of \
             to end: xid {}; a synchronous standby that doesn't answer holds them",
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
