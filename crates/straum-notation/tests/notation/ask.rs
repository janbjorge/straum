//! Asks that parse into an `Ask`, and the bounds and limits that
//! `refused_asks.txt` can not write.

use straum_domain::{Ask, AskKey, Comparison, Literal, MeasureCondition, Width};
use straum_notation::parse_ask;

use crate::common::{FEB, JAN, condition, id, strings};

fn key(name: &str) -> AskKey {
    AskKey::Key(id(name))
}

fn text(value: &str) -> Literal {
    Literal::Text(value.into())
}

fn errors(query: &str, parameters: &[Literal]) -> Vec<String> {
    strings(&parse_ask(query, parameters).unwrap_err())
}

#[test]
fn reads_every_part() {
    let ask = parse_ask(
        "SELECT bucket, payment_type, pu_location_id, borough, trips, fare
         FROM trips
         WHERE borough IN ($1, $2) AND payment_type = $3
           AND bucket >= $4 AND shared = $5 AND vendor_id = $3 AND bucket < $6
         GROUP BY borough, bucket, pu_location_id, payment_type",
        &[
            text("Manhattan"),
            text("Queens"),
            Literal::Int(1),
            text("2024-01-01T01:00:00+01:00"),
            Literal::Bool(false),
            Literal::Int(FEB),
        ],
    )
    .unwrap();
    assert_eq!(
        ask,
        Ask {
            view: id("trips"),
            measures: vec![id("trips"), id("fare")],
            keys: vec![
                AskKey::Key(id("bucket")),
                key("payment_type"),
                key("pu_location_id"),
                key("borough"),
            ],
            filter: vec![
                condition("borough", vec![text("Manhattan"), text("Queens")]),
                condition("payment_type", vec![Literal::Int(1)]),
                condition("shared", vec![Literal::Bool(false)]),
                condition("vendor_id", vec![Literal::Int(1)]),
            ],
            having: Vec::new(),
            from: Some(JAN),
            to: Some(FEB),
            bounded: Some(id("bucket")),
            bound_zone: straum_domain::BoundZone::Offset,
        }
    );
}

/// Each bound may be left out, and then its end is open.
#[test]
fn a_bound_left_out_leaves_its_end_open() {
    for (range, from, to) in [
        ("", None, None),
        ("WHERE bucket >= $1", Some(JAN), None),
        ("WHERE bucket < $1", None, Some(JAN)),
    ] {
        let parameters = vec![Literal::Int(JAN); usize::from(!range.is_empty())];
        let ask = parse_ask(&format!("SELECT n FROM t {range}"), &parameters).unwrap();
        assert_eq!((ask.from, ask.to), (from, to), "{range}");
    }
}

/// A bound is Unix seconds or a time in RFC 3339, in one spelling.
#[test]
fn a_bound_has_one_spelling() {
    let ask = "SELECT n FROM t WHERE bucket >= $1";
    let form = "write YYYY-MM-DDTHH:MM:SS, then Z or an offset such as +01:00";
    for (bound, error) in [
        ("2026-11-13", form),
        ("2026-11-13T09Z", form),
        ("2026-11-13T09:00:00.5Z", form),
        ("2026-11-13T23:59:60Z", form),
        ("2026-11-13 09:00:00Z", form),
        ("2026-11-13t09:00:00z", form),
        ("2026-11-13T09:00:00+00:00", "write Z for a zero offset"),
        ("2026-11-13T09:00:00-00:00", "write Z for a zero offset"),
        (
            "2026-02-30T09:00:00Z",
            "parsed date is not valid: parameter 'day' for `2026-02` is invalid, \
             must be in range `1..=28`",
        ),
    ] {
        assert_eq!(
            errors(ask, &[text(bound)]),
            [format!(
                "line 1: range bound $1 must be RFC 3339 or Unix seconds: {bound:?}: {error}"
            )],
        );
    }
    let half = Literal::Decimal { units: 5, scale: 1 };
    for (bound, error) in [
        (Literal::Bool(true), "is a boolean"),
        (half, "0.5 is not a whole second"),
    ] {
        assert_eq!(
            errors(ask, &[bound]),
            [format!(
                "line 1: range bound $1 must be RFC 3339 or Unix seconds: {error}"
            )],
        );
    }
    for bound in ["2024-01-01T00:00:00Z", "2024-01-01T01:00:00+01:00"] {
        let ask = parse_ask(ask, &[text(bound)]).unwrap();
        assert_eq!(ask.from, Some(JAN), "{bound}");
    }
}

/// The parse reads each width. The spec decides which widths a view keeps.
#[test]
fn buckets_asks_rows_at_a_wider_width() {
    let ask = parse_ask(
        "SELECT buckets(bucket, '7 days'), a, n FROM t GROUP BY a, buckets(bucket, '7 days')",
        &[],
    )
    .unwrap();
    let week = AskKey::WiderBucket {
        name: id("bucket"),
        width: Width { seconds: 604_800 },
    };
    assert_eq!(ask.keys, [week, key("a")]);
}

#[test]
fn having_compares_measures_with_parameters() {
    for (written, comparison) in [
        ("=", Comparison::Equal),
        ("<>", Comparison::NotEqual),
        ("<", Comparison::Less),
        ("<=", Comparison::LessOrEqual),
        (">", Comparison::Greater),
        (">=", Comparison::GreaterOrEqual),
    ] {
        let value = Literal::Decimal {
            units: 205,
            scale: 1,
        };
        let query = format!("SELECT n, fare FROM t HAVING n = $1 AND fare {written} $2");
        let ask = parse_ask(&query, &[Literal::Int(7), value.clone()]).unwrap();
        assert_eq!(
            ask.having[1],
            MeasureCondition {
                measure: id("fare"),
                comparison,
                value,
            }
        );
    }
}

/// An ask with `terms` more conditions after the first, each on a key
/// of its own, since a condition comes once.
fn chain(terms: usize) -> String {
    let mut conditions = vec!["kind = $1".to_owned()];
    for term in 0..terms {
        conditions.push(format!("kind_{term} = $1"));
    }
    format!("SELECT trips FROM t WHERE {}", conditions.join(" AND "))
}

/// A chain of operators is a tree as deep as the chain, and the parser
/// reads it with one call for each level. An ask with more than 512
/// operators is refused before the parser reads it.
#[test]
fn a_long_chain_of_operators_is_refused_before_it_is_parsed() {
    let refused = "line 1: more than 512 operators in one statement; Straum SQL takes fewer";
    // Two operators for each AND: 511 operators, then 513.
    let ask = parse_ask(&chain(255), &[text("cab")]).unwrap();
    assert_eq!(ask.filter.len(), 256);
    for deep in [
        chain(256),
        format!("SELECT {} AS n FROM t", vec!["1"; 3_000].join(" + ")),
        format!("SELECT n FROM t WHERE a{}", " IS NULL".repeat(3_000)),
        format!("SELECT n FROM t WHERE a{}", "::text".repeat(3_000)),
        format!("SELECT n FROM t WHERE a{}", " OPERATOR(a) a".repeat(3_000)),
    ] {
        assert_eq!(errors(&deep, &[text("cab")]), [refused], "{}", &deep[..40]);
    }
}

/// No keyword of `sqlparser` makes a chain that overflows the 2 MiB stack
/// an ask is read on. Each keyword goes between two keys, after a key,
/// before `OF (kind)`, and before `(kind) kind`, 3,000 times. Each set
/// operation goes between two `SELECT`s 30,000 times, which a body of
/// 1 MiB holds. The thread has the keyword as its name, so an overflow
/// names the keyword that caused it. One thread for each core reads at a
/// time, because each long ask takes some milliseconds.
#[test]
fn no_chain_of_a_keyword_overflows_the_stack() {
    let mut links = Vec::new();
    for keyword in sqlparser::keywords::ALL_KEYWORDS {
        for link in [
            format!(" {keyword} kind"),
            format!(" {keyword}"),
            format!(" {keyword} OF (kind)"),
            format!(" {keyword}(kind) kind"),
        ] {
            links.push((*keyword, "SELECT trips FROM t WHERE kind", link, 3_000));
        }
    }
    for keyword in ["UNION", "EXCEPT", "INTERSECT", "MINUS"] {
        let select = "SELECT trips FROM t";
        links.push((keyword, select, format!(" {keyword} {select}"), 30_000));
    }
    let cores = std::thread::available_parallelism().map_or(1, usize::from);
    for batch in links.chunks(cores) {
        std::thread::scope(|scope| {
            let threads: Vec<_> = batch
                .iter()
                .map(|(keyword, start, link, times)| {
                    let read = move || {
                        let ask = format!("{start}{}", link.repeat(*times));
                        parse_ask(&ask, &[]).is_err()
                    };
                    let thread = std::thread::Builder::new()
                        .name((*keyword).to_owned())
                        .stack_size(2 << 20)
                        .spawn_scoped(scope, read)
                        .unwrap();
                    (keyword, thread)
                })
                .collect();
            for (keyword, thread) in threads {
                assert!(thread.join().unwrap(), "{keyword}");
            }
        });
    }
}

/// Each use of a parameter is a copy of it. The copies together hold at
/// most the text that the body of one ask holds.
#[test]
fn the_text_parameters_come_to_at_most_a_mebibyte() {
    let ask = parse_ask(&chain(19), &[text(&"x".repeat(50_000))]).unwrap();
    assert_eq!(ask.filter.len(), 20);
    assert_eq!(
        errors(&chain(199), &[text(&"x".repeat(50_000))]),
        [
            "line 1: the text parameters, as the ask uses them, come to more than 1048576 bytes; \
          use each once"
        ]
    );
}

/// An ask keeps its first 50 errors and counts the others, so its reply
/// stays small.
#[test]
fn an_ask_says_its_first_fifty_errors_and_counts_the_rest() {
    let items = vec!["1"; 256].join(", ");
    let found = errors(&format!("SELECT {items} FROM t"), &[]);
    assert_eq!(found.len(), 51);
    assert_eq!(found[50], "and 206 more errors");
}

/// An ask with more than 256 names in SELECT or in GROUP BY is refused
/// before a name is read.
#[test]
fn an_ask_names_at_most_256_items() {
    let refused = "line 1: an ask selects and groups by at most 256 names each";
    let mut names = Vec::new();
    for index in 0..257 {
        names.push(format!("a{index}"));
    }
    let (allowed, many) = (names[..256].join(", "), names.join(", "));
    let ask = parse_ask(&format!("SELECT {allowed} FROM t"), &[]).unwrap();
    assert_eq!(ask.measures.len(), 256);
    for query in [
        format!("SELECT {many} FROM t"),
        format!("SELECT n FROM t GROUP BY {many}"),
    ] {
        assert_eq!(errors(&query, &[]), [refused]);
    }
}

/// An error shows only the start of a long name, value or token, so a
/// reply is not as large as its ask.
#[test]
fn an_error_quotes_only_the_start_of_a_long_token() {
    let long = "k".repeat(1 << 16);
    let bound = "SELECT n FROM t WHERE bucket >= $1".to_owned();
    for query in [
        format!("SELECT a{long} FROM t"),
        format!("SELECT {} FROM t", long.to_uppercase()),
        format!("SELECT n FROM t WHERE a IN ('{long}', '{long}')"),
        format!("SELECT n FROM t WHERE a = '{long}' AND a = '{long}'"),
        format!("SELECT n FROM a.{long}"),
        format!("SELECT n FROM t '{long}'"),
        bound,
    ] {
        let parameters = vec![text(&long); usize::from(query.contains('$'))];
        for error in errors(&query, &parameters) {
            assert!(error.len() < 1024, "{}", &query[..40]);
        }
    }
}
