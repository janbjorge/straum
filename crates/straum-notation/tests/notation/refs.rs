//! Joins and the keys that read through them.

use straum_domain::{ByKey, Literal, RefIndex, Spec, Via};
use straum_notation::{parse, parse_ask};

use crate::common::{
    BASE, FEB, JAN, attribute, base, by_key, condition, described, edit, id, key_text,
};

/// One dim keyed by two columns, joined by two views in either order.
const GROUPED: &str = "CREATE VIEW t AS
SELECT buckets(f.at, '1 hour') AS bucket,
       f.org AS org, f.grp AS grp, g.label AS label, count(*) AS n
FROM public.t AS f
LEFT OUTER JOIN public.g AS g ON g.org_id = f.org AND g.grp_id = f.grp
GROUP BY 1, 2, 3, 4";

#[test]
fn a_ref_on_two_columns() {
    // Another view joins the same key in the other order. Its via follows
    // the key order of the dim.
    let other = GROUPED.replace("VIEW t", "VIEW u").replace(
        "ON g.org_id = f.org AND g.grp_id = f.grp",
        "ON g.grp_id = f.grp AND g.org_id = f.org",
    );
    let spec = parse(&format!("{GROUPED};\n{other}")).unwrap();
    let dim = spec.dim("g").unwrap();
    assert_eq!(dim.key, [id("org_id"), id("grp_id")]);
    assert_eq!(dim.attributes, [id("label")]);
    for view in ["t", "u"] {
        let fact = spec.fact(view).unwrap();
        assert_eq!(fact.by_keys, [by_key("org"), by_key("grp")]);
        assert_eq!(
            fact.refs[0].via,
            [Via::Fact(id("org")), Via::Fact(id("grp"))]
        );
    }
    // The key column of an inner-joined dim is the fact column joined to it.
    let inner = GROUPED.replace("LEFT OUTER JOIN", "INNER JOIN");
    let through = edit(&inner, "f.org AS org", "g.org_id AS org");
    assert_eq!(parse(&through).unwrap(), parse(&inner).unwrap());
}

/// Each view joins a dim on the same key, and reads a column of it as text
/// in each view or in none.
#[test]
fn views_read_a_dim_alike() {
    let on = "g.org_id = f.org AND g.grp_id = f.grp";
    for (first, second, error) in [
        (
            GROUPED.to_owned(),
            edit(GROUPED, on, "g.org_id = f.org"),
            "line 7: public.g is joined on org_id here and on org_id, grp_id elsewhere",
        ),
        (
            GROUPED.to_owned(),
            edit(GROUPED, on, "g.org_id = f.org AND g.other_id = f.grp"),
            "line 7: public.g is joined on org_id, other_id here and on org_id, grp_id elsewhere",
        ),
        (
            GROUPED.to_owned(),
            edit(GROUPED, "g.label", "g.label::text"),
            "line 7: public.g.label is read ::text here and without it in another view; \
             write it alike",
        ),
        (
            edit(GROUPED, "g.label", "g.label::text"),
            GROUPED.to_owned(),
            "line 7: public.g.label is read without ::text here and with it in another view; \
             write it alike",
        ),
    ] {
        let second = edit(&second, "VIEW t", "VIEW u");
        let refused = parse(&format!("{first};\n{second}")).unwrap_err();
        assert_eq!(refused.to_string(), error);
    }
}

/// The dim has each column that a view reads.
#[test]
fn views_share_a_dim() {
    let other = edit(BASE, "VIEW t", "VIEW u");
    let other = edit(&other, "z.name AS name", "z.code AS code");
    let other = edit(
        &other,
        "count(*) AS n",
        "count(*) FILTER (WHERE z.code = 'x') AS n",
    );
    let spec = parse(&format!("{BASE};\n{other}")).unwrap();
    assert_eq!(spec.dim("z").unwrap().attributes, [id("name"), id("code")]);
}

/// A join column that the view does not select keys the cells, and is no
/// key of an ask.
#[test]
fn a_ref_reads_what_the_view_selects() {
    let spec = parse(
        "CREATE VIEW t AS
SELECT buckets(f.at, '1 hour') AS bucket,
       f.a AS a, z.name AS name, count(*) AS n
FROM public.t AS f
LEFT OUTER JOIN public.z AS z ON z.id = f.z_id
GROUP BY 1, 2, 3",
    )
    .unwrap();
    let fact = spec.fact("t").unwrap();
    assert_eq!(fact.by_keys, [by_key("a")]);
    assert_eq!(fact.columns(), [id("at"), id("a"), id("z_id")]);
    assert_eq!(key_text(&spec, "t"), ["a", "z_id", "bucket"]);
    for missing in ["z", "id", "z_id"] {
        assert_eq!(
            checked(
                &spec,
                &format!("SELECT {missing}, n FROM t GROUP BY {missing}"),
                &[]
            ),
            [format!(
                "{missing} is not a key of the view; the view's keys are bucket, a, name"
            )]
        );
    }
}

/// A null-ness key is whether a column is null. The `IS NULL` of a FILTER
/// reads that key, also a key that comes after the FILTER.
#[test]
fn null_ness_keys() {
    let spec = parse(
        "CREATE VIEW t AS
SELECT buckets(f.at, '1 hour') AS bucket,
       count(*) FILTER (WHERE f.done_at IS NULL) AS pending,
       (f.done_at IS NOT NULL) AS done,
       (f.gone_at IS NULL) AS open,
       count(*) FILTER (WHERE f.done_at IS NOT NULL AND f.gone_at IS NOT NULL) AS closed
FROM public.t AS f
GROUP BY 1, 3, 4",
    )
    .unwrap();
    let fact = spec.fact("t").unwrap();
    let null_ness = |column, name, negated| ByKey::IsNull {
        column: id(column),
        name: id(name),
        negated,
    };
    assert_eq!(
        fact.by_keys,
        [
            null_ness("done_at", "done", true),
            null_ness("gone_at", "open", false),
        ]
    );
    assert_eq!(fact.columns(), [id("at"), id("done_at"), id("gone_at")]);
    assert_eq!(
        key_text(&spec, "t"),
        ["done_at is not null", "gone_at is null", "bucket"]
    );
    assert_eq!(
        fact.measure("closed").unwrap().filter,
        [
            condition("done", vec![Literal::Bool(true)]),
            condition("open", vec![Literal::Bool(false)]),
        ]
    );
    assert_eq!(
        fact.measure("pending").unwrap().filter,
        [condition("done", vec![Literal::Bool(false)])]
    );
}

/// The guide's chain: `regions` joined through `accounts`.
const CHAIN: &str = "CREATE VIEW usage AS
SELECT buckets(e.at, '1 hour') AS bucket,
       a.region AS region, r.code AS code, count(*) AS n
FROM public.events AS e
INNER JOIN public.accounts AS a ON a.id = e.account_id
LEFT OUTER JOIN public.regions AS r ON r.name = a.region
GROUP BY 1, 2, 3";

/// The key column of a dim is the column that the dim is joined to, for a
/// key and for a join. Under LEFT OUTER JOIN it is refused, because it is
/// null where no row matches.
#[test]
fn a_dim_key_reads_the_column_it_is_joined_to() {
    let through = edit(
        CHAIN,
        "r.code AS code",
        "r.code AS code, r.name AS region_name, w.label AS label",
    );
    let through = edit(
        &through,
        "GROUP BY 1, 2, 3",
        "LEFT OUTER JOIN public.w AS w ON w.id = r.name AND w.account = a.id\nGROUP BY 1, 2, 3, 4, 5",
    );
    let refused = "r.name is null where no r row matches, and a.region is not; \
                   write a.region, or join r with INNER JOIN";
    assert_eq!(
        parse(&through).unwrap_err().to_string(),
        format!("line 7: {refused}\nline 3: {refused}\nline 3: unknown table alias w")
    );
    let spec = parse(&edit(
        &through,
        "LEFT OUTER JOIN public.r",
        "INNER JOIN public.r",
    ))
    .unwrap();
    let refs = &spec.fact("usage").unwrap().refs;
    assert_eq!(
        refs[0].reads,
        [
            attribute("region", "region"),
            attribute("region_name", "region")
        ]
    );
    let region = Via::Attribute {
        through: RefIndex(0),
        column: id("region"),
    };
    assert_eq!(refs[2].via, [region, Via::Fact(id("account_id"))]);
}

/// One dim column under two names is two keys. The dim has the column once.
#[test]
fn a_dim_column_may_be_selected_twice() {
    let twice = edit(CHAIN, "r.code AS code", "r.code AS code, r.code AS again");
    let twice = edit(&twice, "GROUP BY 1, 2, 3", "GROUP BY 1, 2, 3, 4");
    let spec = parse(&twice).unwrap();
    assert_eq!(spec.dim("regions").unwrap().attributes, [id("code")]);
    assert_eq!(
        spec.fact("usage").unwrap().refs[1].reads,
        [attribute("code", "code"), attribute("again", "code")]
    );
}

/// A dim goes by the name of its table, without the schema.
#[test]
fn two_dims_of_one_table_name_clash() {
    let two = edit(CHAIN, "public.regions", "billing.accounts");
    let refused = parse(&two).unwrap_err().to_string();
    assert!(
        refused.starts_with(
            "accounts declared twice: views and dims share one namespace, and a dim goes by its \
         table's name without the schema"
        ),
        "{refused}"
    );
}

/// An ask uses the name that the view gives its time.
#[test]
fn an_ask_names_the_time_as_the_view_does() {
    let spec = parse(&base(
        "'1 hour') AS bucket,",
        "'1 hour', '1 day') AS pickup,",
    ))
    .unwrap();
    let range = [Literal::Int(JAN), Literal::Int(FEB)];
    for (query, used, errors) in [
        (
            "SELECT pickup, a, n FROM t WHERE pickup >= $1 AND pickup < $2 GROUP BY pickup, a",
            2,
            &[][..],
        ),
        (
            "SELECT buckets(pickup, '1 day'), n FROM t GROUP BY buckets(pickup, '1 day')",
            0,
            &[],
        ),
        (
            "SELECT bucket, n FROM t GROUP BY bucket",
            0,
            &["bucket is not a key of the view; the view's keys are pickup, a, z_id, name"],
        ),
        (
            "SELECT n FROM t WHERE pickup = $1",
            1,
            &["pickup is the view's time; bound it with pickup >= and pickup <"],
        ),
        (
            "SELECT n FROM t WHERE a >= $1 AND a < $2",
            2,
            &["a is not the view's time; buckets and the range read pickup"],
        ),
        (
            "SELECT buckets(a, '1 day'), n FROM t GROUP BY buckets(a, '1 day')",
            0,
            &["a is not the view's time; buckets and the range read pickup"],
        ),
        (
            "SELECT buckets(pickup, '1 hour'), n FROM t GROUP BY buckets(pickup, '1 hour')",
            0,
            &["buckets(pickup, '1 hour') is the view's own width; write pickup"],
        ),
        // A refused width has no bucket edge for the bound.
        (
            "SELECT buckets(pickup, '7 hours'), n FROM t WHERE pickup >= $1 \
             GROUP BY buckets(pickup, '7 hours')",
            1,
            &["bucket width '7 hours' is not kept by the view; it keeps 1 hour, 1 day"],
        ),
        (
            "SELECT pickup, n FROM t",
            0,
            &["pickup is a key; add it to GROUP BY"],
        ),
        (
            "SELECT n FROM t HAVING pickup > $1",
            1,
            &["pickup is a key; filter it in WHERE"],
        ),
    ] {
        assert_eq!(checked(&spec, query, &range[..used]), errors, "{query}");
    }
}

/// The errors of an ask that parses, from the check against its spec.
fn checked(spec: &Spec, query: &str, parameters: &[Literal]) -> Vec<String> {
    let ask = parse_ask(query, parameters).unwrap();
    described(&spec.check_ask(&ask).err().unwrap_or_default())
}
