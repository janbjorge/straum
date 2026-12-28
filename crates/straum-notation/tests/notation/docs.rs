//! The examples of the README and the guide parse, and so do the spec files
//! that the benchmarks, Kubernetes and the quick start run. The asks of the
//! guide fit the `usage` view of the Spec page.

use std::fmt::Write;

use straum_domain::{Literal, Spec};
use straum_notation::{parse, parse_ask};

use crate::common::{described, strings};

/// The text of a file, by its path in the repository.
fn read(path: &str) -> String {
    let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../../");
    std::fs::read_to_string(format!("{root}{path}")).unwrap()
}

/// The `sql` fences of a page that contain `mark`, each with the path and
/// the line of its fence.
fn examples(path: &str, mark: &str) -> Vec<(String, String)> {
    let mut examples = Vec::new();
    let mut fence: Option<(String, String)> = None;
    for (index, line) in read(path).lines().enumerate() {
        match (&mut fence, line) {
            (None, "```sql") => fence = Some((format!("{path}:{}", index + 1), String::new())),
            (Some(_), "```") => examples.extend(fence.take()),
            (Some((_, text)), _) => {
                text.push_str(line);
                text.push('\n');
            }
            (None, _) => {}
        }
    }
    examples.retain(|(_, text)| text.contains(mark));
    assert!(!examples.is_empty(), "{path} has no example with {mark}");
    examples
}

/// The spec that `text` holds. A failure names `at`.
fn spec(at: &str, text: &str) -> Spec {
    parse(text).unwrap_or_else(|error| panic!("{at}: {error}"))
}

#[test]
fn every_spec_of_the_docs_parses() {
    for page in [
        "README.md",
        "docs/src/spec.md",
        "docs/src/quick-start.md",
        "docs/src/introduction.md",
        "docs/src/performance.md",
    ] {
        for (at, text) in examples(page, "CREATE VIEW") {
            spec(&at, &text);
        }
    }
}

/// A week in seconds. Each width of the `usage` view has a bucket edge at
/// each whole number of weeks.
const WEEK: i64 = 7 * 24 * 60 * 60;

#[test]
fn every_ask_of_the_docs_fits_the_usage_view() {
    let (at, text) = &examples("docs/src/spec.md", "CREATE VIEW usage AS")[0];
    let usage = spec(at, text);
    for page in ["docs/src/asks.md", "docs/src/how-it-works.md"] {
        for (at, query) in examples(page, "FROM usage") {
            let mut parameters = Vec::new();
            for number in 1..=20 {
                if query.contains(&format!("${number}")) {
                    parameters.push(Literal::Int(number * WEEK));
                }
            }
            let ask = parse_ask(&query, &parameters)
                .unwrap_or_else(|errors| panic!("{at}: {:?}", strings(&errors)));
            if let Err(errors) = usage.check_ask(&ask) {
                panic!("{at}: {:?}", described(&errors));
            }
        }
    }
}

/// The compose file of the quick start holds a copy of the trips spec.
#[test]
fn every_spec_file_parses() {
    let trips = read("docs/k8s/trips.sql");
    spec("docs/k8s/trips.sql", &trips);
    spec("bench/trips.sql", &read("bench/trips.sql"));
    let compose = read("docs/compose/quick-start.yaml");
    let mut copy = "  trips:\n    content: |\n".to_owned();
    for line in trips.lines() {
        writeln!(copy, "      {line}").unwrap();
    }
    assert!(compose.contains(&copy), "docs/compose/quick-start.yaml");
}
