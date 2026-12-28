//! Specs that parse, compared with the dims and facts of the domain.

use straum_domain::{
    Aggregate, ByKey, Fraction, Literal, RefIndex, RefKind, Retention, Via, Width,
};
use straum_notation::parse;

use crate::common::{BASE, attribute, base, by_key, condition, id, key_text};

#[test]
fn taxi_parses() {
    let spec = parse(include_str!("../taxi.sql")).unwrap();
    let trips = spec.fact("trips").unwrap();
    assert_eq!(trips.time.width, Width { seconds: 900 });
    assert_eq!(
        spec.dim("taxi_zones").unwrap().attributes,
        [id("borough"), id("zone"), id("service_zone")]
    );
    assert_eq!(
        key_text(&spec, "trips"),
        [
            "payment_type",
            "vendor_id",
            "pu_location_id",
            "do_location_id",
            "bucket"
        ]
    );
    assert_eq!(
        trips.refs[0].reads,
        [
            attribute("borough", "borough"),
            attribute("zone", "zone"),
            attribute("service_zone", "service_zone")
        ]
    );
    assert_eq!(
        trips.measure("distance").unwrap().aggregate,
        Aggregate::Avg(id("trip_distance"))
    );
    assert_eq!(
        trips.measure("card").unwrap().filter,
        [condition("payment_type", vec![Literal::Int(1)])]
    );
    assert_eq!(
        trips.measure("manhattan_pickups").unwrap().filter[0].key,
        id("borough")
    );
}

#[test]
fn base_parses() {
    let spec = parse(BASE).unwrap();
    let fact = spec.fact("t").unwrap();
    assert_eq!(fact.table.schema, id("public"));
    assert_eq!(fact.by_keys, [by_key("a"), by_key("z_id")]);
    assert_eq!(fact.refs[0].alias, id("z"));
    assert_eq!(fact.refs[0].via, [Via::Fact(id("z_id"))]);
    assert_eq!(fact.refs[0].reads, [attribute("name", "name")]);
    assert_eq!(fact.time.name, id("bucket"));
    assert_eq!(fact.time.column, id("at"));
    assert_eq!(fact.time.wider, []);
    let z = spec.dim("z").unwrap();
    assert_eq!(
        (&z.key[..], &z.attributes[..]),
        (&[id("id")][..], &[id("name")][..])
    );
}

/// Keywords take any case.
#[test]
fn a_keyword_takes_any_case() {
    assert_eq!(parse(&BASE.to_lowercase()).unwrap(), parse(BASE).unwrap());
}

/// The time and a key go by the name that `AS` gives. A FILTER names the
/// column, as PostgreSQL reads the view.
#[test]
fn keys_go_by_their_select_name() {
    let spec = parse(
        "CREATE VIEW t AS
SELECT buckets(f.at, '1 hour') AS pickup,
       f.a AS bucket, z.name AS label,
       count(*) FILTER (WHERE f.a = 1 AND z.name = 'x') AS few
FROM public.t AS f
LEFT OUTER JOIN public.z AS z ON z.id = f.z_id
GROUP BY 1, 2, 3",
    )
    .unwrap();
    let fact = spec.fact("t").unwrap();
    assert_eq!(
        (&fact.time.name, &fact.time.column),
        (&id("pickup"), &id("at"))
    );
    let bucket = ByKey::Column {
        column: id("a"),
        name: id("bucket"),
    };
    assert_eq!(fact.by_keys, [bucket]);
    assert_eq!(fact.refs[0].reads, [attribute("label", "name")]);
    assert_eq!(
        fact.measures[0].filter,
        [
            condition("bucket", vec![Literal::Int(1)]),
            condition("label", vec![Literal::Text("x".into())])
        ]
    );
}

/// `keep('<width>', '<duration>')` in place of a width keeps that width for
/// a time.
#[test]
fn keep_retains_a_width_for_a_time() {
    let text = base(
        "'1 hour'",
        "keep('15 minutes', '1 day'), keep('1 hour', '14 days'), '1 day', '7 days'",
    );
    let spec = parse(&text).unwrap();
    let time = &spec.fact("t").unwrap().time;
    let [quarter, hour, day, week] = [900, 3_600, 86_400, 604_800].map(|seconds| Width { seconds });
    assert_eq!(time.width, quarter);
    assert_eq!(time.wider, [hour, day, week]);
    let fortnight = Width { seconds: 1_209_600 };
    assert_eq!(
        time.retained,
        [
            Retention {
                width: quarter,
                kept_for: day,
            },
            Retention {
                width: hour,
                kept_for: fortnight,
            },
        ]
    );
}

#[test]
fn a_spec_has_comments_and_a_view() {
    assert!(parse(&format!("-- the trips\n{BASE}\n/* end */")).is_ok());
    assert_eq!(
        parse("-- nothing declared yet\n").unwrap_err().to_string(),
        "a spec is one or more CREATE VIEW statements; this has none"
    );
}

#[test]
fn a_filter_takes_each_literal() {
    let text = base(
        "count(*) AS n",
        "count(*) FILTER (WHERE f.a IN (-1, 2) AND z.name = 'it''s' AND f.a = true) AS n",
    );
    let spec = parse(&text).unwrap();
    assert_eq!(
        spec.fact("t").unwrap().measures[0].filter,
        [
            condition("a", vec![Literal::Int(-1), Literal::Int(2)]),
            condition("name", vec![Literal::Text("it's".into())]),
            condition("a", vec![Literal::Bool(true)]),
        ]
    );
}

#[test]
fn every_agg_grain_unit_and_key_form() {
    let text = "CREATE VIEW t AS
SELECT buckets(f.at, '30 seconds') AS bucket,
       f.a AS a, z.id AS z_id, z.name AS name,
       count(*) AS n, sum(f.x) AS s, min(f.x) AS lo, max(f.x) AS hi,
       avg(f.x) AS mean, count(DISTINCT f.x) AS uniq, sum(f.z_id) AS ids,
       count(f.x) AS known, bool_and(f.a) AS every_a, bool_or(f.a) AS any_a,
       var_samp(f.x) AS var_s, var_pop(f.x) AS var_p,
       stddev_samp(f.x) AS sd_s, stddev_pop(f.x) AS sd_p,
       mode() WITHIN GROUP (ORDER BY f.x) AS common,
       sum(DISTINCT f.x) AS uniq_sum, avg(DISTINCT f.x) AS uniq_avg
FROM public.t AS f
INNER JOIN public.z AS z ON z.id = f.z_id
GROUP BY 1, 2, 3, 4";
    let spec = parse(text).unwrap();
    let fact = spec.fact("t").unwrap();
    assert_eq!(fact.time.width, Width { seconds: 30 });
    // An inner-joined dim's key column names the fact column joined to it.
    assert_eq!(fact.by_keys, [by_key("a"), by_key("z_id")]);
    let mut aggregates = Vec::new();
    for measure in &fact.measures {
        aggregates.push(&measure.aggregate);
    }
    assert_eq!(
        aggregates,
        [
            &Aggregate::Count,
            &Aggregate::Sum(id("x")),
            &Aggregate::Min(id("x")),
            &Aggregate::Max(id("x")),
            &Aggregate::Avg(id("x")),
            &Aggregate::CountDistinct(id("x")),
            &Aggregate::Sum(id("z_id")),
            &Aggregate::CountNotNull(id("x")),
            &Aggregate::BoolAnd(id("a")),
            &Aggregate::BoolOr(id("a")),
            &Aggregate::VarSamp(id("x")),
            &Aggregate::VarPop(id("x")),
            &Aggregate::StddevSamp(id("x")),
            &Aggregate::StddevPop(id("x")),
            &Aggregate::Mode(id("x")),
            &Aggregate::SumDistinct(id("x")),
            &Aggregate::AvgDistinct(id("x")),
        ]
    );
    assert_eq!(spec.dim("z").unwrap().attributes, [id("name")]);

    for (width, seconds) in [("1 second", 1), ("5 minutes", 300), ("1 day", 86_400)] {
        let spec = parse(&base("1 hour", width).replace("1 hour", width)).unwrap();
        assert_eq!(spec.fact("t").unwrap().time.width, Width { seconds });
    }
}

/// The fraction as written, digits and places, in its one spelling.
#[test]
fn percentile_disc_takes_a_fraction_and_one_column() {
    let cases = [
        ("0.5", 5, 1),
        ("0.99", 99, 2),
        ("0", 0, 0),
        ("1", 1, 0),
        ("0.0000000000000000001", 1, 19),
    ];
    for (written, units, places) in cases {
        let measure = format!("percentile_disc({written}) WITHIN GROUP (ORDER BY f.x) AS n");
        let spec = parse(&base("count(*) AS n", &measure)).unwrap();
        assert_eq!(
            spec.fact("t").unwrap().measures[0].aggregate,
            Aggregate::PercentileDisc {
                fraction: Fraction::new(units, places).unwrap(),
                column: id("x"),
            },
            "{written}"
        );
    }
    let filtered = "percentile_disc(0.9) WITHIN GROUP (ORDER BY f.x) \
                    FILTER (WHERE f.a = 1) AS n";
    let spec = parse(&base("count(*) AS n", filtered)).unwrap();
    assert_eq!(
        spec.fact("t").unwrap().measures[0].filter,
        [condition("a", vec![Literal::Int(1)])]
    );
}

/// Inner and left outer joins, a join through a dim, and both forms of
/// EXISTS.
#[test]
fn joins_of_every_kind_parse() {
    let spec = parse(
        "CREATE VIEW t AS
SELECT buckets(f.at, '1 hour') AS bucket,
       f.a AS a, z.name AS name, w.label AS label, count(*) AS n
FROM public.t AS f
INNER JOIN public.z AS z ON z.id = f.z_id
LEFT OUTER JOIN public.w AS w ON w.id = z.w_id
WHERE EXISTS (SELECT 1 FROM public.p AS p WHERE p.k = f.a)
  AND NOT EXISTS (SELECT 1 FROM public.b AS b WHERE b.x = f.a AND b.y = z.name)
  AND f.a IN (1, 2) AND z.name = 'x'
GROUP BY 1, 2, 3, 4",
    )
    .unwrap();
    let fact = spec.fact("t").unwrap();
    let through_z = |column| Via::Attribute {
        through: RefIndex(0),
        column: id(column),
    };
    let mut joins = Vec::new();
    for joined in &fact.refs {
        joins.push((joined.alias.as_str(), joined.kind, joined.via.clone()));
    }
    assert_eq!(
        joins,
        [
            ("z", RefKind::Inner, vec![Via::Fact(id("z_id"))]),
            ("w", RefKind::Left, vec![through_z("w_id")]),
            ("p", RefKind::Semi, vec![Via::Fact(id("a"))]),
            (
                "b",
                RefKind::Anti,
                vec![Via::Fact(id("a")), through_z("name")]
            ),
        ]
    );
    // The dim that a join goes through has the column that the join reads.
    assert_eq!(spec.dim("z").unwrap().attributes, [id("name"), id("w_id")]);
    assert_eq!(spec.dim("b").unwrap().key, [id("x"), id("y")]);
    assert_eq!(
        fact.filter,
        [
            condition("a", vec![Literal::Int(1), Literal::Int(2)]),
            condition("name", vec![Literal::Text("x".into())]),
        ]
    );
    // Only the join columns of the fact key the cells.
    assert_eq!(key_text(&spec, "t"), ["a", "z_id", "bucket"]);
}

/// A view that reads a column as text writes `::text` at each place.
#[test]
fn enum_columns_are_cast_to_text() {
    let spec = parse(
        "CREATE VIEW t AS
SELECT buckets(f.at, '1 hour') AS bucket,
       f.a::text AS a, (f.b::text IS NOT NULL) AS b, z.name::text AS name,
       count(*) FILTER (WHERE f.a::text = 'x' AND f.b::text IS NOT NULL AND z.name::text = 'y') AS n
FROM public.t AS f
LEFT OUTER JOIN public.z AS z ON z.id = f.z_id
GROUP BY 1, 2, 3, 4",
    )
    .unwrap();
    let fact = spec.fact("t").unwrap();
    assert_eq!(fact.as_text, [id("a"), id("b")]);
    assert_eq!(spec.dim("z").unwrap().as_text, [id("name")]);
    assert_eq!(
        fact.measures[0].filter,
        [
            condition("a", vec![Literal::Text("x".into())]),
            condition("b", vec![Literal::Bool(true)]),
            condition("name", vec![Literal::Text("y".into())]),
        ]
    );
}
