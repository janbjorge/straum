//! The setup check: at each start Straum compares PostgreSQL's catalog
//! (its system tables describing tables, columns and types) with the
//! spec. Each problem it finds names what is wrong and what to run;
//! `straum plan` prints the setup that leaves none.

use straum_app::{App, Opened, Source, SourceError, Writer};

use super::references::*;
use super::support::*;
use crate::catalog;
use crate::error::Error;
use crate::source::Replication;

#[test]
fn plan_sets_up_what_straum_needs() {
    let pg = postgres();
    let mut db = Db::new(&pg, "plan", &TABLES.replace("CREATE PUBLICATION", "-- "));
    // No primary key: a published table without an identity refuses updates.
    db.run("ALTER TABLE $S.trips DROP CONSTRAINT trips_pkey, REPLICA IDENTITY DEFAULT");
    let spec = db.spec(SPEC);
    let sql = crate::plan(&spec, "plan", "straum_plan", None, Replication::Logical);
    assert_eq!(
        sql,
        "-- Straum setup: run once, as an owner of the tables that has CREATEROLE.
-- A line that only a superuser can run is a comment.
-- On a managed service, use its parameter or role for that line instead.
-- On 17 and 18, a superuser runs this and restarts the server:
-- ALTER SYSTEM SET wal_level = logical;
-- The role Straum connects as.
CREATE ROLE \"straum_plan\" LOGIN;
-- Then give \"straum_plan\" a password: \\password \"straum_plan\"
-- The role needs replication to read the stream; a superuser runs:
-- ALTER ROLE \"straum_plan\" REPLICATION;
GRANT USAGE ON SCHEMA \"plan\" TO \"straum_plan\";
GRANT SELECT ON \"plan\".\"zones\", \"plan\".\"trips\", \"plan\".\"logins\" TO \"straum_plan\";
-- If a policy of row-level security hides rows of a table, a superuser runs:
-- ALTER ROLE \"straum_plan\" BYPASSRLS;
-- fact trips: Straum needs the old row of every update and delete; inserts cost no more.
ALTER TABLE \"plan\".\"trips\" REPLICA IDENTITY FULL;
-- fact logins: Straum needs the old row of every update and delete; inserts cost no more.
ALTER TABLE \"plan\".\"logins\" REPLICA IDENTITY FULL;
-- dim zones: Straum holds its key and the columns the views read, and follows it.
ALTER TABLE \"plan\".\"zones\" REPLICA IDENTITY FULL;
CREATE PUBLICATION \"plan\" FOR TABLE \"plan\".\"zones\", \"plan\".\"trips\", \"plan\".\"logins\";
"
    );
    // The statements run as a table owner that is not a superuser, as on
    // a managed service: no statement needs more.
    db.run(
        "CREATE ROLE plan_owner LOGIN CREATEROLE PASSWORD 'o';
         GRANT CREATE ON DATABASE postgres TO plan_owner;
         ALTER SCHEMA $S OWNER TO plan_owner;
         ALTER TABLE $S.zones OWNER TO plan_owner;
         ALTER TABLE $S.trips OWNER TO plan_owner;
         ALTER TABLE $S.logins OWNER TO plan_owner",
    );
    let mut owner = sql_connection(&pg.dsn_as("plan_owner", "o"));
    for statement in sql.lines() {
        if !statement.starts_with("--") {
            owner
                .execute(statement)
                .unwrap_or_else(|error| panic!("{error}: {statement}"));
            db.run("UPDATE $S.trips SET tip = tip");
        }
    }
    db.run("ALTER ROLE straum_plan PASSWORD 'plan'");
    let dsn = pg.dsn_as("straum_plan", "plan");
    // Without the superuser line the role can't read the stream.
    let mut refused = Writer::new(
        App::new(spec.clone(), LIMITS),
        source_logical(dsn.clone(), "plan"),
    );
    let error = refused.step().unwrap_err().to_string();
    assert!(error.contains("WAL sender"), "{error}");
    db.run(
        sql.lines()
            .find_map(|line| line.strip_prefix("-- ALTER ROLE"))
            .map(|rest| format!("ALTER ROLE{rest}"))
            .as_deref()
            .unwrap(),
    );
    let pg = source_logical(dsn, "plan");
    let mut writer = Writer::new(App::new(spec, LIMITS), pg);
    writer.step().unwrap();
    db.run(&Rng::new(1).trip(1));
    applied(&mut writer);
    compare(&mut db, writer.app(), &taxi_oracles(2)).expect("ready");
}

/// A fact whose `doubled` is a stored generated column, published whole.
const GENERATED: &str = "
CREATE TABLE $S.f (
    id int PRIMARY KEY,
    at timestamptz,
    x int,
    doubled int GENERATED ALWAYS AS (x * 2) STORED
);
ALTER TABLE $S.f REPLICA IDENTITY FULL;
CREATE PUBLICATION $S FOR TABLE $S.f;
";

/// pgoutput publishes a stored generated column from 18 on, once the
/// publication asks for it; until then the check says why it is left out
/// and what to do on that major.
#[test]
fn a_stored_generated_column_is_followed_once_published() {
    let pg = postgres();
    let mut db = Db::new(&pg, "generated", GENERATED);
    let Fact { spec, .. } = fact("", "count(*) AS n, sum(t.doubled) AS total");
    let refused = if major() < 18 {
        "f: column doubled of generated.f is generated, which pgoutput on PostgreSQL 17 \
         can't publish: read the columns it is computed from"
    } else {
        "f: publication generated leaves out generated column doubled of generated.f: \
         ALTER PUBLICATION \"generated\" SET (publish_generated_columns = stored), \
         or name it in the publication's column list"
    };
    let found = setup_problems("generated", db.pg().open(&db.spec(&spec)));
    assert_eq!(found, [refused]);
    if major() < 18 {
        return;
    }
    db.run("ALTER PUBLICATION $S SET (publish_generated_columns = stored)");
    db.run(&format!(
        "INSERT INTO $S.f (id, at, x) VALUES (1, to_timestamp({START}), 2)"
    ));
    let mut writer = db.writer(&spec);
    started(&mut writer);
    let totals = [Reference {
        sql: format!(
            "SELECT extract(epoch FROM bucket)::int8, n, total FROM ({}) v",
            body(&spec, "f")
        ),
        ask: ask("f", &["n", "total"], &["bucket"]),
        scales: vec![0; 3],
    }];
    compare(&mut db, writer.app(), &totals).expect("ready after the load");
    db.run(&format!(
        "INSERT INTO $S.f (id, at, x) VALUES (2, to_timestamp({START}), 5)"
    ));
    applied(&mut writer);
    db.run("UPDATE $S.f SET x = 7 WHERE id = 1");
    applied(&mut writer);
    compare_after(&mut db, writer.app(), &totals, "the insert and update");
}

/// pgoutput publishes no virtual generated column, and a column list
/// can't name one. So the check tells the user to read the columns that
/// it is computed from. A stored one beside it keeps its own fix.
#[test]
fn a_virtual_generated_column_says_to_read_its_sources() {
    if major() < 18 {
        return;
    }
    let pg = postgres();
    let tables = GENERATED.replace(
        "STORED\n",
        "STORED,\n    tripled int GENERATED ALWAYS AS (x * 3) VIRTUAL\n",
    );
    let db = Db::new(&pg, "generatedvirtual", &tables);
    let Fact { spec, .. } = fact("", "sum(t.doubled) AS d, sum(t.tripled) AS tr");
    let found = setup_problems("generatedvirtual", db.pg().open(&db.spec(&spec)));
    assert_eq!(
        found,
        [
            "f: publication generatedvirtual leaves out generated column doubled of \
             generatedvirtual.f: ALTER PUBLICATION \"generatedvirtual\" SET \
             (publish_generated_columns = stored), or name it in the publication's \
             column list",
            "f: column tripled of generatedvirtual.f is a virtual generated column, \
             which pgoutput can't publish: read the columns it is computed from",
        ]
    );
}

/// The fixes of the check, run in their order, never leave a published
/// table with no identity, which refuses each update.
#[test]
fn the_identity_fix_comes_before_the_publication_fix() {
    let pg = postgres();
    let tables = "CREATE TABLE $S.f (at timestamptz, x int); \
                  CREATE TABLE $S.g (); CREATE PUBLICATION $S FOR TABLE $S.g;";
    let mut db = Db::new(&pg, "fixorder", tables);
    let found = setup_problems("fixorder", db.pg().open(&db.spec(&summed_fact().spec)));
    for problem in &found {
        db.run(problem.rsplit_once(": ").unwrap().1);
        db.run("UPDATE $S.f SET x = x");
    }
    assert_eq!(found.len(), 2, "{found:?}");
}

/// The setup problems an open stopped at; none when it opened.
fn setup_problems(name: &str, opened: Result<Opened, SourceError>) -> Vec<String> {
    let Err(error) = opened else {
        return Vec::new();
    };
    match error.downcast::<Error>() {
        Ok(error) => match *error {
            Error::Setup(problems) => crate::problem::lines(&problems),
            other => panic!("{name}: Ok({other:?})"),
        },
        Err(other) => panic!("{name}: Err({other:?})"),
    }
}

/// One case of the setup check: a schema `name` holding `tables`, the
/// spec opened over it, and the one problem expected, or none.
struct Case {
    name: &'static str,
    tables: String,
    spec: String,
    // `'static`: every name and problem is a literal written here.
    expected: Option<&'static str>,
}

/// A case of `name`, its `tables` and `spec`, expecting `expected`.
fn case(name: &'static str, tables: String, spec: &str, expected: Option<&'static str>) -> Case {
    Case {
        name,
        tables,
        spec: spec.to_owned(),
        expected,
    }
}

/// Opens each case's spec against its tables and checks the setup
/// problems found.
fn expect_problems(pg: &PostgresContainer, cases: Vec<Case>) {
    for case in cases {
        let name = case.name;
        let db = Db::new(pg, name, &case.tables);
        let found = setup_problems(name, db.pg().open(&db.spec(&case.spec)));
        assert_eq!(found, Vec::from_iter(case.expected), "{name}");
    }
}

#[test]
fn setup_problems_say_what_to_fix() {
    let pg = postgres();
    publication_problems(&pg);
    column_list_problems(&pg);
    table_problems(&pg);
    column_type_problems(&pg);
    date_uuid_and_float_problems(&pg);
    padded_problems(&pg);
    aggregate_problems(&pg);
    filter_problems(&pg);
    enum_problems(&pg);
    dim_problems(&pg);
    dim_role_problems(&pg);
    row_security_problems(&pg);
    pair_problems(&pg);
    chain_problems(&pg);
}

/// A column that compares unlike its bytes is refused as a key or as the
/// column of `count(DISTINCT ...)`. Another collation passes.
#[test]
fn a_nondeterministic_collation_is_refused_as_a_key() {
    let pg = postgres();
    let ci = "CREATE COLLATION $S.ci (provider = icu, locale = 'und-u-ks-level2', \
              deterministic = false);";
    let cases = vec![
        case(
            "collkey",
            format!("{ci} {}", published("k text COLLATE $S.ci")),
            &grouped("t.k AS k, count(*) AS n", "GROUP BY 1, 2"),
            Some(
                "f: column k of collkey.f is text; its collation is not deterministic, so \
                 PostgreSQL can find two texts equal that Straum keeps apart: give it a \
                 deterministic collation",
            ),
        ),
        case(
            "colldistinct",
            format!("{ci} {}", published("k text COLLATE $S.ci")),
            &grouped("count(DISTINCT t.k) AS n", "GROUP BY 1"),
            Some(
                "f: column k of colldistinct.f is text; its collation is not deterministic, so \
                 PostgreSQL can find two texts equal that Straum keeps apart: give it a \
                 deterministic collation",
            ),
        ),
        case(
            "collc",
            published(r#"k text COLLATE "C""#),
            &grouped("t.k AS k, count(*) AS n", "GROUP BY 1, 2"),
            None,
        ),
    ];
    expect_problems(&pg, cases);
}

/// The publication of the fact alone.
const PUBLISH: &str = "CREATE PUBLICATION $S FOR TABLE $S.f;";
/// An enum of two labels.
const MOOD: &str = "CREATE TYPE $S.mood AS ENUM ('ok', 'bad');";

/// A fact's tables and a spec over it.
struct Fact {
    table: String,
    spec: String,
}

/// A fact with `columns` besides its key and time, and a view selecting
/// `view` from it by the hour.
fn fact(columns: &str, view: &str) -> Fact {
    Fact {
        table: format!(
            "CREATE TABLE $S.f (id int PRIMARY KEY, at timestamptz, {columns});
             ALTER TABLE $S.f REPLICA IDENTITY FULL;"
        ),
        spec: format!(
            "CREATE VIEW f AS
             SELECT buckets(t.at, '1 hour') AS bucket, {view}
             FROM $S.f AS t GROUP BY 1;"
        ),
    }
}

/// The fact most cases change one thing of.
fn summed_fact() -> Fact {
    fact("x int", "count(*) AS n, sum(t.x) AS total")
}

/// The fact with `columns`, published.
fn published(columns: &str) -> String {
    format!("{} {PUBLISH}", fact(columns, "").table)
}

/// A spec selecting `view` from the fact by the hour, grouped by
/// `group_by`.
fn grouped(view: &str, group_by: &str) -> String {
    fact("", view).spec.replace("GROUP BY 1", group_by)
}

/// What the setup check says of a table that only its schema publishes.
const BY_SCHEMA_ONLY: &str = "f: publication byschema holds byschema.f only by its schema or FOR \
    ALL TABLES; Straum needs FOR TABLE: DROP PUBLICATION \"byschema\", then run the SQL straum \
    plan prints";

/// A publication that is missing, publishes too little or leaves out a
/// table or a row.
fn publication_problems(pg: &PostgresContainer) {
    let Fact { table, spec } = summed_fact();
    let cases = vec![
        case("ok", format!("{table} {PUBLISH}"), &spec, None),
        case(
            "nopub",
            table.clone(),
            &spec,
            Some("publication nopub does not exist; run the SQL straum plan prints"),
        ),
        case(
            "notrunc",
            format!(
                "{table} CREATE PUBLICATION $S FOR TABLE $S.f WITH (publish = 'insert, update, delete');"
            ),
            &spec,
            Some("publication notrunc must publish insert, update, delete and truncate"),
        ),
        case(
            "missing",
            "CREATE PUBLICATION $S;".into(),
            &spec,
            Some("f: table missing.f does not exist"),
        ),
        case(
            "unpub",
            format!("{table} CREATE TABLE $S.g (); CREATE PUBLICATION $S FOR TABLE $S.g;"),
            &spec,
            Some(
                r#"f: publication unpub leaves out unpub.f: ALTER PUBLICATION "unpub" ADD TABLE "unpub"."f""#,
            ),
        ),
        case(
            "byschema",
            format!("{table} CREATE PUBLICATION $S FOR TABLES IN SCHEMA $S;"),
            &spec,
            Some(BY_SCHEMA_ONLY),
        ),
        case(
            "partitioned",
            "CREATE TABLE $S.f (id int, at timestamptz, x int) PARTITION BY RANGE (id);
             CREATE PUBLICATION $S FOR TABLE $S.f;"
                .into(),
            &spec,
            Some("f: partitioned.f is not a plain table"),
        ),
        case(
            "inherited",
            format!("{table} CREATE TABLE $S.f_2026 () INHERITS ($S.f); {PUBLISH}"),
            &spec,
            Some("f: tables inherit from inherited.f; Straum reads a table without children"),
        ),
        case(
            "child",
            format!(
                "CREATE TABLE $S.parent (id int); {table} ALTER TABLE $S.f INHERIT $S.parent; \
                 {PUBLISH}"
            ),
            &spec,
            None,
        ),
        case(
            "filtered",
            format!("{table} CREATE PUBLICATION $S FOR TABLE $S.f WHERE (x > 0);"),
            &spec,
            Some("f: publication filtered filters the rows of filtered.f; Straum needs every row"),
        ),
    ];
    expect_problems(pg, cases);
}

/// A publication's column list leaves out a column the spec reads, or
/// lists it, whatever the other names hold.
fn column_list_problems(pg: &PostgresContainer) {
    let Fact { table, spec } = summed_fact();
    let cases = vec![
        case(
            "listed",
            format!("{table} CREATE PUBLICATION $S FOR TABLE $S.f (id, at);"),
            &spec,
            Some("f: publication listed leaves out column x of listed.f"),
        ),
        // A published name holding a comma names no other column.
        case(
            "comma",
            format!(
                "{} CREATE PUBLICATION $S FOR TABLE $S.f (id, at, \"y,x\");",
                fact("x int, \"y,x\" int", "").table
            ),
            &spec,
            Some("f: publication comma leaves out column x of comma.f"),
        ),
        case(
            "commalisted",
            format!(
                "{} CREATE PUBLICATION $S FOR TABLE $S.f (id, at, x, \"y,x\");",
                fact("x int, \"y,x\" int", "").table
            ),
            &spec,
            None,
        ),
    ];
    expect_problems(pg, cases);
}

/// A column missing, a fact without a key, and one without the whole old
/// row.
fn table_problems(pg: &PostgresContainer) {
    let Fact { spec, .. } = summed_fact();
    let cases = vec![
        case(
            "nocolumn",
            format!("CREATE TABLE $S.f (id int PRIMARY KEY, at timestamptz); {PUBLISH}"),
            &spec,
            Some("f: nocolumn.f has no column x"),
        ),
        case(
            "nokey",
            format!(
                "CREATE TABLE $S.f (at timestamptz, x int); ALTER TABLE $S.f REPLICA IDENTITY FULL; {PUBLISH}"
            ),
            &spec,
            None,
        ),
        case(
            "identity",
            format!("CREATE TABLE $S.f (id int PRIMARY KEY, at timestamptz, x int); {PUBLISH}"),
            &spec,
            Some(
                "fact f: Straum needs the whole old row of every update and delete: \
             ALTER TABLE \"identity\".\"f\" REPLICA IDENTITY FULL",
            ),
        ),
    ];
    expect_problems(pg, cases);
}

/// A `character(n)` key, which PostgreSQL compares without its padding;
/// its null-ness and a `varchar` key are read.
fn padded_problems(pg: &PostgresContainer) {
    let cases = vec![
        case(
            "padded",
            published("x int, k char(5)"),
            &grouped("t.k AS k, count(*) AS n", "GROUP BY 1, 2"),
            Some(
                "f: column k of padded.f is character(5); PostgreSQL compares it without its \
                 trailing spaces, and Straum can't: make it text or varchar",
            ),
        ),
        case(
            "paddednull",
            published("x int, k char(5)"),
            &grouped("(t.k IS NULL) AS no_k, count(*) AS n", "GROUP BY 1, 2"),
            None,
        ),
        case(
            "varying",
            published("x int, k varchar(5)"),
            &grouped("t.k AS k, count(*) AS n", "GROUP BY 1, 2"),
            None,
        ),
    ];
    expect_problems(pg, cases);
}

/// A measure, time or key column of a type Straum doesn't read there.
fn column_type_problems(pg: &PostgresContainer) {
    let Fact { table, spec } = summed_fact();
    let cases = vec![
        case(
            "float",
            published("x float8"),
            &spec,
            Some(
                "f: column x of float.f is double precision; Straum reads no float type, \
             as its sums can't equal PostgreSQL's exactly: make it numeric(p, s) with p at most 18 and s at most 38",
            ),
        ),
        // Either time type reads: a `timestamp` as wall clock in UTC.
        case(
            "naive",
            format!(
                "{} {PUBLISH}",
                table.replace("at timestamptz", "at timestamp")
            ),
            &spec,
            None,
        ),
        case(
            "notime",
            published("x int, k timestamptz"),
            &spec.replace("t.at", "t.x"),
            Some("f: column x of notime.f is integer; Straum needs timestamptz or timestamp there"),
        ),
        case(
            "timekey",
            published("x int, k timestamptz"),
            &grouped("t.k AS k, count(*) AS n", "GROUP BY 1, 2"),
            Some(
                "f: column k of timekey.f is timestamp with time zone; \
             Straum needs an integer type, numeric(p, s), boolean, text, date or uuid there",
            ),
        ),
        // count(DISTINCT t.x) reads text, but a sum of distinct values
        // takes numbers.
        case(
            "textdistinct",
            published("x text"),
            &fact("", "sum(DISTINCT t.x) AS xs").spec,
            Some(
                "f: column x of textdistinct.f is text; \
             Straum needs an integer type or numeric(p, s) with p at most 18 and s at most 38 there",
            ),
        ),
        case(
            "naivekey",
            published("x int, k timestamp"),
            &grouped("t.k AS k, count(*) AS n", "GROUP BY 1, 2"),
            Some(
                "f: column k of naivekey.f is timestamp without time zone; \
             Straum needs an integer type, numeric(p, s), boolean, text, date or uuid there",
            ),
        ),
    ];
    expect_problems(pg, cases);
}

/// Floats refused whatever their use, dates and uuids read as keys but
/// never summed, and their filter literals spelled as PostgreSQL prints
/// them.
fn date_uuid_and_float_problems(pg: &PostgresContainer) {
    let Fact { spec, .. } = summed_fact();
    let cases = vec![
        case(
            "realkey",
            published("x int, k real"),
            &grouped("t.k AS k, count(*) AS n", "GROUP BY 1, 2"),
            Some(
                "f: column k of realkey.f is real; Straum reads no float type, \
             as its sums can't equal PostgreSQL's exactly: make it numeric(p, s) with p at most 18 and s at most 38",
            ),
        ),
        case(
            "datesum",
            published("x date"),
            &spec,
            Some(
                "f: column x of datesum.f is date; \
             Straum needs an integer type or numeric(p, s) with p at most 18 and s at most 38 there",
            ),
        ),
        case(
            "uuidmax",
            published("x uuid"),
            &fact("", "max(t.x) AS greatest_x").spec,
            Some(
                "f: column x of uuidmax.f is uuid; \
             Straum needs an integer type or numeric(p, s) with p at most 18 and s at most 38 there",
            ),
        ),
        case(
            "datekeys",
            published("k date, u uuid"),
            &grouped(
                "t.k AS k, t.u AS u, count(DISTINCT t.u) AS us, count(t.k) AS ks, \
                 count(*) FILTER (WHERE t.k = '2024-01-15') AS n, \
                 count(*) FILTER (WHERE t.u = 'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11') AS m",
                "GROUP BY 1, 2, 3",
            ),
            None,
        ),
        case(
            "filterdatespelling",
            published("k date"),
            &grouped(
                "t.k AS k, count(*) FILTER (WHERE t.k = '2024-1-15') AS n",
                "GROUP BY 1, 2",
            ),
            Some(
                "view f: measure n compares k (a date) with '2024-1-15'; \
                 write a date as YYYY-MM-DD, such as 2024-01-15",
            ),
        ),
        case(
            "filteruuidspelling",
            published("k uuid"),
            &grouped(
                "t.k AS k, count(*) FILTER (WHERE t.k = 'A0EE') AS n",
                "GROUP BY 1, 2",
            ),
            Some(
                "view f: measure n compares k (a uuid) with 'A0EE'; write a uuid as lowercase \
                 hex in groups of 8-4-4-4-12, such as a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11",
            ),
        ),
    ];
    expect_problems(pg, cases);
}

/// A column counted or aggregated as a boolean.
fn aggregate_problems(pg: &PostgresContainer) {
    let cases = vec![
        case(
            "wide_scale",
            published("x numeric(5, 40)"),
            &fact("", "sum(t.x) AS xs").spec,
            Some(
                "f: column x of wide_scale.f is numeric(5,40); \
     Straum needs an integer type or numeric(p, s) with p at most 18 and s at most 38 there",
            ),
        ),
        case(
            "counted",
            published("x int, k timestamptz"),
            &fact("", "count(t.k) AS n").spec,
            None,
        ),
        case(
            "uncounted",
            published("x int, k interval"),
            &fact("", "count(t.k) AS n").spec,
            Some(
                "f: column k of uncounted.f is interval; Straum needs a type it reads there: \
             an integer type, numeric(p, s), boolean, text, timestamptz, timestamp, date or uuid",
            ),
        ),
        case(
            "boolean",
            published("x int, k boolean"),
            &fact("", "bool_and(t.k) AS every, bool_or(t.k) AS either").spec,
            None,
        ),
        case(
            "notboolean",
            published("x int, k int"),
            &fact("", "bool_or(t.k) AS either").spec,
            Some("f: column k of notboolean.f is integer; Straum needs boolean there"),
        ),
    ];
    expect_problems(pg, cases);
}

/// A `FILTER` or `WHERE` comparing a column with a literal of another
/// type.
fn filter_problems(pg: &PostgresContainer) {
    let by_key = "GROUP BY 1, 2";
    let cases = vec![
        case(
            "filter",
            published("k text"),
            &grouped("t.k AS k, count(*) FILTER (WHERE t.k = 1) AS n", by_key),
            Some("view f: measure n compares k (text) with 1"),
        ),
        case(
            "filtertext",
            published("k int"),
            &grouped("t.k AS k, count(*) FILTER (WHERE t.k = 'a') AS n", by_key),
            Some("view f: measure n compares k (an integer) with 'a'"),
        ),
        case(
            "filterbool",
            published("k text"),
            &grouped("t.k AS k, count(*) FILTER (WHERE t.k = true) AS n", by_key),
            Some("view f: measure n compares k (text) with true"),
        ),
        case(
            "filterscale",
            published("k numeric(6, 2)"),
            &grouped("t.k AS k, count(*) FILTER (WHERE t.k = 1) AS n", by_key),
            Some("view f: measure n compares k (a numeric of scale 2) with 1"),
        ),
        case(
            "filterwhole",
            published("k numeric(6, 0)"),
            &grouped("t.k AS k, count(*) FILTER (WHERE t.k = 1) AS n", by_key),
            None,
        ),
        case(
            "nullkeyok",
            published("k timestamp"),
            &grouped(
                "(t.k IS NULL) AS open, count(*) FILTER (WHERE t.k IS NOT NULL) AS n",
                by_key,
            ),
            None,
        ),
        case(
            "wheretype",
            published("k text"),
            &fact("", "t.k AS k, count(*) AS n")
                .spec
                .replace("AS t GROUP BY 1", "AS t WHERE t.k = 1 GROUP BY 1, 2"),
            Some("view f: WHERE compares k (text) with 1"),
        ),
    ];
    expect_problems(pg, cases);
}

/// An enum column is read as its label when written `::text` (ADR-0004).
fn enum_problems(pg: &PostgresContainer) {
    let cases = vec![
        case(
            "enumok",
            format!("{MOOD} {}", published("m $S.mood")),
            &grouped(
                "t.m::text AS m, (t.m::text IS NULL) AS moody, \
                 count(*) FILTER (WHERE t.m::text = 'ok') AS n",
                "GROUP BY 1, 2, 3",
            ),
            None,
        ),
        case(
            "enumbare",
            format!("{MOOD} {}", published("m $S.mood")),
            &grouped("t.m AS m, count(*) AS n", "GROUP BY 1, 2"),
            Some("f: column m of enumbare.f is enumbare.mood, an enum; write m::text"),
        ),
        case(
            "notenum",
            published("k text"),
            &grouped("t.k::text AS k, count(*) AS n", "GROUP BY 1, 2"),
            Some("f: column k of notenum.f is text, not an enum; drop the ::text"),
        ),
        case(
            "nolabel",
            format!("{MOOD} {}", published("m $S.mood")),
            &grouped(
                "t.m::text AS m, count(*) FILTER (WHERE t.m::text IN ('ok', 'meh')) AS n",
                "GROUP BY 1, 2",
            ),
            Some("view f: measure n compares m with 'meh', which is no label of nolabel.mood"),
        ),
    ];
    expect_problems(pg, cases);
}

/// A view joining the fact to dim `d` on its key `k`.
const DIM_SPEC: &str = "
        CREATE VIEW f AS
        SELECT buckets(t.at, '1 hour') AS bucket,
               t.d_id AS d_id, d.name AS name, count(*) AS n
        FROM $S.f AS t LEFT OUTER JOIN $S.d AS d ON d.k = t.d_id GROUP BY 1, 2, 3;";

/// A dim is held and followed, so it is published with the whole old
/// row, as a fact is. `dim` creates it; the fact joins it on `via`.
fn dim_tables(dim: &str, via: &str) -> String {
    format!(
        "CREATE TABLE $S.f (id int PRIMARY KEY, at timestamptz, d_id {via});
         ALTER TABLE $S.f REPLICA IDENTITY FULL;
         {dim}
         ALTER TABLE $S.d REPLICA IDENTITY FULL;
         CREATE PUBLICATION $S FOR TABLE $S.f, $S.d;"
    )
}

/// A dim unpublished, published without its whole old row, filtered or
/// cut, with any or no key of its own, or of a type its join can't read.
fn dim_problems(pg: &PostgresContainer) {
    let keyed = dim_tables("CREATE TABLE $S.d (k int PRIMARY KEY, name text);", "int");
    let cases = vec![
        case("dimok", keyed.clone(), DIM_SPEC, None),
        case(
            "dimunpublished",
            keyed.replace(", $S.d;", ";"),
            DIM_SPEC,
            Some(
                "d: publication dimunpublished leaves out dimunpublished.d: \
             ALTER PUBLICATION \"dimunpublished\" ADD TABLE \"dimunpublished\".\"d\"",
            ),
        ),
        case(
            "dimidentity",
            keyed.replace("ALTER TABLE $S.d REPLICA IDENTITY FULL;", ""),
            DIM_SPEC,
            Some(
                "dim d: Straum needs the whole old row of every update and delete: \
             ALTER TABLE \"dimidentity\".\"d\" REPLICA IDENTITY FULL",
            ),
        ),
        case(
            "dimfiltered",
            keyed.replace("$S.f, $S.d;", "$S.f, $S.d WHERE (k > 0);"),
            DIM_SPEC,
            Some(
                "d: publication dimfiltered filters the rows of dimfiltered.d; Straum needs every row",
            ),
        ),
        case(
            "dimlisted",
            keyed.replace("$S.f, $S.d;", "$S.f, $S.d (k);"),
            DIM_SPEC,
            Some("d: publication dimlisted leaves out column name of dimlisted.d"),
        ),
        case(
            "dimunique",
            dim_tables("CREATE TABLE $S.d (k int UNIQUE, name text);", "int"),
            DIM_SPEC,
            None,
        ),
        case(
            "dimpk",
            dim_tables(
                "CREATE TABLE $S.d (s serial PRIMARY KEY, k int, name text);",
                "int",
            ),
            DIM_SPEC,
            None,
        ),
        case(
            "dimnounique",
            dim_tables(
                "CREATE TABLE $S.d (k int, name text); ALTER TABLE $S.d REPLICA IDENTITY FULL;",
                "int",
            ),
            DIM_SPEC,
            None,
        ),
        case(
            "dimtype",
            dim_tables("CREATE TABLE $S.d (k text PRIMARY KEY, name text);", "int"),
            DIM_SPEC,
            Some("view f: join d joins d_id (an integer) to k (text); they must read alike"),
        ),
    ];
    expect_problems(pg, cases);
}

/// A dim Straum's role may not read.
fn dim_role_problems(pg: &PostgresContainer) {
    // As the role that may read the fact but not the dim.
    let name = "dimnoselect";
    let tables = dim_tables("CREATE TABLE $S.d (k int PRIMARY KEY, name text);", "int").replace(
        "CREATE PUBLICATION",
        "CREATE ROLE $S LOGIN REPLICATION PASSWORD 'r'; GRANT USAGE ON SCHEMA $S TO $S; \
             GRANT SELECT ON $S.f TO $S; CREATE PUBLICATION",
    );
    let db = Db::new(pg, name, &tables);
    let mut source = source_logical(pg.dsn_as(name, "r"), name);
    assert_eq!(
        setup_problems(name, source.open(&db.spec(DIM_SPEC))),
        [r#"d: Straum's role can't read dimnoselect.d: GRANT SELECT ON "dimnoselect"."d""#],
        "{name}"
    );
}

/// A policy that hides rows from Straum's role, which no owner,
/// superuser or `BYPASSRLS` role is subject to.
fn row_security_problems(pg: &PostgresContainer) {
    let name = "policed";
    let Fact { table, spec } = summed_fact();
    let tables = format!(
        "{table} {PUBLISH}
         CREATE ROLE $S LOGIN REPLICATION PASSWORD 'r'; GRANT USAGE ON SCHEMA $S TO $S;
         GRANT SELECT ON $S.f TO $S;
         ALTER TABLE $S.f ENABLE ROW LEVEL SECURITY;
         CREATE POLICY positive ON $S.f USING (x > 0);"
    );
    let mut db = Db::new(pg, name, &tables);
    let dsn = pg.dsn_as(name, "r");
    let spec = db.spec(&spec);
    assert_eq!(
        setup_problems(name, source_logical(dsn.clone(), name).open(&spec)),
        [
            "f: row-level security filters what policed reads of policed.f; \
             Straum needs every row: ALTER ROLE \"policed\" BYPASSRLS, as a superuser"
        ],
    );
    // Past the check, a read the policy would cut fails whole.
    let mut connection = sql_connection(&dsn);
    let error = connection
        .rows(&db.sql("SELECT count(*) FROM $S.f"))
        .unwrap_err()
        .to_string();
    assert!(error.contains("row-level security"), "{error}");
    db.run("ALTER ROLE $S BYPASSRLS");
    let opened = source_logical(dsn, name).open(&spec);
    assert_eq!(setup_problems(name, opened), Vec::<String>::new());
}

/// A dim keyed by two columns, with or without a key of its own.
const PAIR_SPEC: &str = "
        CREATE VIEW f AS
        SELECT buckets(t.at, '1 hour') AS bucket,
               t.a AS a, t.b AS b, d.name AS name, count(*) AS n
        FROM $S.f AS t LEFT OUTER JOIN $S.d AS d ON d.x = t.a AND d.y = t.b
        GROUP BY 1, 2, 3, 4;";

/// `dim` creates the dim; the fact's second key column is of `b_type`.
fn pair_tables(dim: &str, b_type: &str) -> String {
    format!(
        "CREATE TABLE $S.f (id int PRIMARY KEY, at timestamptz, a int, b {b_type});
         ALTER TABLE $S.f REPLICA IDENTITY FULL;
         {dim}
         ALTER TABLE $S.d REPLICA IDENTITY FULL;
         CREATE PUBLICATION $S FOR TABLE $S.f, $S.d;"
    )
}

/// A dim keyed by two columns in either order, by more, by a key of one
/// column, or by a column of another type.
fn pair_problems(pg: &PostgresContainer) {
    let cases = vec![
        case(
            "pairok",
            pair_tables(
                "CREATE TABLE $S.d (x int, y int, name text, PRIMARY KEY (x, y));",
                "int",
            ),
            PAIR_SPEC,
            None,
        ),
        case(
            "pairorder",
            pair_tables(
                "CREATE TABLE $S.d (x int, y int, name text, PRIMARY KEY (y, x));",
                "int",
            ),
            PAIR_SPEC,
            None,
        ),
        case(
            "pairfull",
            pair_tables(
                "CREATE TABLE $S.d (x int, y int, name text, UNIQUE (x, y));
                 ALTER TABLE $S.d REPLICA IDENTITY FULL;",
                "int",
            ),
            PAIR_SPEC,
            None,
        ),
        case(
            "pairsuper",
            pair_tables(
                "CREATE TABLE $S.d (x int, y int, name text, UNIQUE (x, y, name));
                 ALTER TABLE $S.d REPLICA IDENTITY FULL;",
                "int",
            ),
            PAIR_SPEC,
            None,
        ),
        case(
            "pairpk",
            pair_tables(
                "CREATE TABLE $S.d (x int PRIMARY KEY, y int, name text);",
                "int",
            ),
            PAIR_SPEC,
            None,
        ),
        case(
            "pairtype",
            pair_tables(
                "CREATE TABLE $S.d (x int, y text, name text, PRIMARY KEY (x, y));",
                "int",
            ),
            PAIR_SPEC,
            Some("view f: join d joins b (an integer) to y (text); they must read alike"),
        ),
    ];
    expect_problems(pg, cases);
}

/// A chain joins a dim's column to the next dim's key, and a semi join's
/// dim is published like any other.
const CHAIN_SPEC: &str = "
        CREATE VIEW f AS
        SELECT buckets(t.at, '1 hour') AS bucket,
               d.name AS name, e.label AS label, count(*) AS n
        FROM $S.f AS t
        LEFT OUTER JOIN $S.d AS d ON d.k = t.d_id
        LEFT OUTER JOIN $S.e AS e ON e.k = d.e_id
        WHERE EXISTS (SELECT 1 FROM $S.s AS s WHERE s.k = t.d_id)
        GROUP BY 1, 2, 3;";

/// The chain's tables, `e`'s key of `e_key`, `published` in the
/// publication.
fn chain_tables(e_key: &str, published: &str) -> String {
    format!(
        "CREATE TABLE $S.f (id int PRIMARY KEY, at timestamptz, d_id int);
         CREATE TABLE $S.d (k int, name text, e_id int);
         CREATE TABLE $S.e (k {e_key}, label text);
         CREATE TABLE $S.s (k int);
         ALTER TABLE $S.f REPLICA IDENTITY FULL;
         ALTER TABLE $S.d REPLICA IDENTITY FULL;
         ALTER TABLE $S.e REPLICA IDENTITY FULL;
         ALTER TABLE $S.s REPLICA IDENTITY FULL;
         CREATE PUBLICATION $S FOR TABLE {published};"
    )
}

/// A chain whose far key is of another type, and a semi join's dim left
/// out of the publication.
fn chain_problems(pg: &PostgresContainer) {
    let cases = vec![
        case(
            "chainok",
            chain_tables("int", "$S.f, $S.d, $S.e, $S.s"),
            CHAIN_SPEC,
            None,
        ),
        case(
            "chaintype",
            chain_tables("text", "$S.f, $S.d, $S.e, $S.s"),
            CHAIN_SPEC,
            Some("view f: join e joins d.e_id (an integer) to k (text); they must read alike"),
        ),
        case(
            "semiunpublished",
            chain_tables("int", "$S.f, $S.d, $S.e"),
            CHAIN_SPEC,
            Some(
                "s: publication semiunpublished leaves out semiunpublished.s: \
             ALTER PUBLICATION \"semiunpublished\" ADD TABLE \"semiunpublished\".\"s\"",
            ),
        ),
    ];
    expect_problems(pg, cases);
}

/// A role `name` that logs in, may use the schema and may `SELECT` from `tables`.
fn select_role(db: &mut Db, name: &str, tables: &str) {
    db.run(&format!(
        "CREATE ROLE {name} LOGIN PASSWORD 'r'; GRANT USAGE ON SCHEMA $S TO {name};
         GRANT SELECT ON {tables} TO {name}"
    ));
}

/// A role that may not read the tables can't open, and the error names
/// each table.
#[test]
fn the_role_must_read_every_table() {
    let pg = postgres();
    let mut db = Db::new(&pg, "access", TABLES);
    let spec = db.spec(SPEC);
    db.run("CREATE ROLE reader LOGIN REPLICATION PASSWORD 'r'; GRANT USAGE ON SCHEMA $S TO reader");
    let mut reader = source_logical(pg.dsn_as("reader", "r"), "access");
    let error = reader.open(&spec).unwrap_err().to_string();
    for table in ["zones", "trips", "logins"] {
        let line = format!(
            r#"Straum's role can't read access.{table}: GRANT SELECT ON "access"."{table}""#
        );
        assert!(error.contains(&line), "{error}");
    }
}

/// A reload reads no WAL: it needs no publication and no replica
/// identity. `a_reload_needs_no_wal_setting` in `server.rs` covers the
/// WAL settings.
#[test]
fn reload_check_passes_without_a_publication_or_identity() {
    let pg = postgres();
    let db = Db::new(&pg, "reloaded", &unpublished_tables());
    let spec = db.spec(SPEC);
    let checked = crate::check(db.dsn.clone(), &spec, &db.name, RELOAD);
    assert!(checked.is_ok(), "{checked:?}");
}

/// A role with only `SELECT` passes the reload check; the logical check
/// refuses the same role, which may not stream.
#[test]
fn reload_check_needs_no_replication_attribute() {
    let pg = postgres();
    let mut db = Db::new(&pg, "selectonly", TABLES);
    select_role(&mut db, "selectonly", "ALL TABLES IN SCHEMA $S");
    let spec = db.spec(SPEC);
    let dsn = pg.dsn_as("selectonly", "r");
    let checked = crate::check(dsn.clone(), &spec, &db.name, RELOAD);
    assert!(checked.is_ok(), "{checked:?}");
    let error = crate::check(dsn, &spec, &db.name, Replication::Logical)
        .unwrap_err()
        .to_string();
    assert!(error.contains("WAL sender"), "{error}");
}

/// The reload check names each table the role may not read, and no other.
#[test]
fn reload_check_still_refuses_a_table_without_select() {
    let pg = postgres();
    let mut db = Db::new(&pg, "noselect", &unpublished_tables());
    select_role(&mut db, "noselect", "$S.zones, $S.trips");
    let spec = db.spec(SPEC);
    let error = crate::check(pg.dsn_as("noselect", "r"), &spec, &db.name, RELOAD)
        .unwrap_err()
        .to_string();
    assert!(
        error.contains(
            r#"Straum's role can't read noselect.logins: GRANT SELECT ON "noselect"."logins""#
        ),
        "{error}"
    );
    assert!(!error.contains("noselect.trips"), "{error}");
}

/// `TABLES` with trips unlogged, which no publication may hold.
fn unlogged_tables() -> String {
    TABLES
        .replace("CREATE TABLE $S.trips", "CREATE UNLOGGED TABLE $S.trips")
        .replace("$S.zones, $S.trips, $S.logins;", "$S.zones, $S.logins;")
}

/// A reload reads an unlogged table as any other: it needs no WAL of it.
#[test]
fn reload_check_allows_an_unlogged_table() {
    let pg = postgres();
    let mut db = Db::new(&pg, "unloggedreload", &unlogged_tables());
    let spec = db.spec(SPEC);
    let catalog = catalog::query(&mut db.connection, &spec, &db.name).unwrap();
    assert_eq!(check_lines(&spec, &catalog, &db.name, RELOAD), None);
}

/// The logical check still refuses an unlogged table: no publication
/// holds it.
#[test]
fn logical_check_still_refuses_an_unlogged_table() {
    let pg = postgres();
    let mut db = Db::new(&pg, "unloggedlogical", &unlogged_tables());
    let spec = db.spec(SPEC);
    let catalog = catalog::query(&mut db.connection, &spec, &db.name).unwrap();
    assert_eq!(
        check_lines(&spec, &catalog, &db.name, Replication::Logical),
        Some(vec![
            "trips: publication unloggedlogical leaves out unloggedlogical.trips: \
             ALTER PUBLICATION \"unloggedlogical\" ADD TABLE \"unloggedlogical\".\"trips\""
                .to_owned()
        ])
    );
}

/// The line of the check for a database in `SQL_ASCII`.
const SQL_ASCII_LINE: &str = "the database's encoding is SQL_ASCII; Straum reads UTF8 text";

/// `SQL_ASCII` keeps any byte, so a reload refuses it as the logical
/// stream does; another encoding is sent to Straum as UTF8 and passes.
#[test]
fn reload_check_refuses_sql_ascii() {
    let pg = postgres();
    let mut db = Db::new(&pg, "asciireload", &unpublished_tables());
    let spec = db.spec(SPEC);
    let mut catalog = catalog::query(&mut db.connection, &spec, &db.name).unwrap();
    catalog.server_encoding = "LATIN1".into();
    assert_eq!(check_lines(&spec, &catalog, &db.name, RELOAD), None);
    catalog.server_encoding = "SQL_ASCII".into();
    assert_eq!(
        check_lines(&spec, &catalog, &db.name, RELOAD),
        Some(vec![SQL_ASCII_LINE.to_owned()])
    );
}

/// A `SQL_ASCII` database may name a column with a byte that is not
/// UTF-8. The check still says that the encoding is the problem.
#[test]
fn sql_ascii_is_the_problem_when_a_column_name_is_not_utf8() {
    let pg = postgres();
    let mut admin = sql_connection(&pg.dsn);
    admin
        .execute("CREATE DATABASE asciicolumn TEMPLATE template0 ENCODING 'SQL_ASCII' LOCALE 'C'")
        .unwrap();
    let text = format!(
        "host=127.0.0.1 port={} user=postgres password={PASSWORD} dbname=asciicolumn \
         sslmode=disable",
        pg.container.port
    );
    let dsn = crate::Dsn::parse(&text).unwrap();
    let mut db = Db {
        connection: sql_connection(&dsn),
        name: "asciicolumn".to_owned(),
        dsn,
    };
    db.run(&format!("CREATE SCHEMA $S; {}", unpublished_tables()));
    db.run(
        "DO $$ BEGIN EXECUTE format('ALTER TABLE %I.trips ADD COLUMN %I int', '$S', 'x' || chr(255));
         END $$",
    );
    let spec = db.spec(SPEC);
    let catalog = catalog::query(&mut db.connection, &spec, &db.name).unwrap();
    assert_eq!(
        check_lines(&spec, &catalog, &db.name, RELOAD),
        Some(vec![SQL_ASCII_LINE.to_owned()])
    );
}

/// A policy would filter what a reload reads with no error, so the reload
/// check refuses it until the role bypasses it.
#[test]
fn reload_check_still_refuses_row_security() {
    let pg = postgres();
    let mut db = Db::new(&pg, "policedreload", &unpublished_tables());
    select_role(&mut db, "policedreload", "ALL TABLES IN SCHEMA $S");
    db.run(
        "ALTER TABLE $S.trips ENABLE ROW LEVEL SECURITY;
         CREATE POLICY every ON $S.trips USING (true);",
    );
    let spec = db.spec(SPEC);
    let dsn = pg.dsn_as("policedreload", "r");
    let error = crate::check(dsn.clone(), &spec, &db.name, RELOAD)
        .unwrap_err()
        .to_string();
    assert!(
        error
            .contains("row-level security filters what policedreload reads of policedreload.trips"),
        "{error}"
    );
    db.run("ALTER ROLE $S BYPASSRLS");
    let checked = crate::check(dsn, &spec, &db.name, RELOAD);
    assert!(checked.is_ok(), "{checked:?}");
}
