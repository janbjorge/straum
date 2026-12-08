//! The views that the tests of the save encoding build: trips with a
//! cell state of each kind, joined to the zones on a column that is no
//! `by` key, so the view keeps bound cells. The quarter hour is kept for
//! an hour, and the hour for good.

use crate::aggregate::Aggregate;
use crate::identifier::Identifier;
use crate::spec::{
    Attribute, ByKey, Dim, Fact, Measure, Ref, RefKind, Retention, Spec, Table, Time, Via,
};
use crate::value::Datum;
use crate::width::Width;

pub(crate) const QUARTER: u32 = 900;
pub(crate) const HOUR: u32 = 3_600;
/// The start of an hour, and so of a quarter hour.
pub(crate) const AT: i64 = 25 * 3_600;

pub(crate) fn id(name: &str) -> Identifier {
    Identifier::new(name).expect("a valid identifier")
}

fn table(name: &str) -> Table {
    Table {
        schema: id("public"),
        name: id(name),
    }
}

fn measure(name: &str, aggregate: Aggregate) -> Measure {
    Measure {
        name: id(name),
        aggregate,
        filter: Vec::new(),
    }
}

/// One measure for each kind of cell state, and a count of rows.
pub(crate) fn measures() -> Vec<Measure> {
    vec![
        measure("trips", Aggregate::Count),
        measure("riders", Aggregate::CountNotNull(id("rider"))),
        measure("fare", Aggregate::Sum(id("fare"))),
        measure("tip_var", Aggregate::VarPop(id("tip"))),
        measure("longest", Aggregate::Max(id("dist"))),
        measure("pickups", Aggregate::CountDistinct(id("pu"))),
        measure("distinct_riders", Aggregate::CountDistinct(id("rider"))),
        measure("all_tolled", Aggregate::BoolAnd(id("tolled"))),
    ]
}

/// The quarter hour kept for an hour, so a level has a horizon.
pub(crate) fn kept() -> Vec<Retention> {
    vec![Retention {
        width: Width { seconds: QUARTER },
        kept_for: Width { seconds: HOUR },
    }]
}

/// Trips by pay at the quarter hour and the hour, the home zone joined.
pub(crate) fn trips(retained: Vec<Retention>, measures: Vec<Measure>) -> Fact {
    Fact {
        as_text: Vec::new(),
        name: id("trips"),
        table: table("trips"),
        time: Time {
            column: id("at"),
            width: Width { seconds: QUARTER },
            wider: vec![Width { seconds: HOUR }],
            retained,
            name: id("bucket"),
        },
        refs: vec![Ref {
            alias: id("home"),
            dim: id("zones"),
            kind: RefKind::Left,
            via: vec![Via::Fact(id("home"))],
            reads: vec![Attribute {
                name: id("borough"),
                column: id("borough"),
            }],
        }],
        by_keys: vec![ByKey::Column {
            column: id("pay"),
            name: id("pay"),
        }],
        filter: Vec::new(),
        measures,
    }
}

pub(crate) fn zones(attributes: &[&str]) -> Dim {
    let mut names = Vec::new();
    for name in attributes {
        names.push(id(name));
    }
    Dim {
        name: id("zones"),
        table: table("zones"),
        key: vec![id("id")],
        attributes: names,
        as_text: Vec::new(),
    }
}

/// The trips and the zones, as the golden store holds them.
pub(crate) fn spec() -> Spec {
    Spec::new(vec![zones(&["borough"])], vec![trips(kept(), measures())]).expect("a valid spec")
}

/// A row of `columns` with each named value, null in each other column.
pub(crate) fn row(columns: &[Identifier], values: &[(&str, Datum)]) -> Vec<Datum> {
    let mut row = vec![Datum::Null; columns.len()];
    for (name, value) in values {
        let mut found = false;
        for (position, column) in columns.iter().enumerate() {
            if column.as_str() == *name {
                row[position] = value.clone();
                found = true;
            }
        }
        assert!(found, "no column {name}");
    }
    row
}
