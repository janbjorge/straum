//! The reference that the store is checked against. It answers an ask from
//! the raw order rows and the dims as they are now, joined as PostgreSQL
//! would. Each order gives one view row, or none when a join drops it.
//! The rows are grouped by the ask's keys. Every measure is worked out from
//! the group's rows directly.

use std::collections::{BTreeMap, HashSet};

use crate::common::{
    GroupInputs, SPREAD_PLACES, aggregate_value, bools_at, bucket_key, holds, in_range, ints_at,
};
use crate::view::{
    AT, BLOCKED, CUSTOMER, CUSTOMERS, Dims, EVEN, HOUR_WIDTH, Loaded, PRODUCT, QUANTITY, TAGS,
    TIERS,
};
use straum_domain::{
    Aggregate, Answer, AnswerColumn, AnswerRow, Ask, AskKey, Condition, Datum, Fact, Identifier,
    Measure, RefKind, Spec, Value,
};

/// How an order's joins resolve: per ref, the dim row matched.
type JoinRow = Vec<Option<Vec<Datum>>>;

/// One row of the view: an order and how its joins resolve.
struct ViewRow<'a> {
    // Borrowed: the reference reads every order once per check.
    order: &'a [Datum],
    joined: JoinRow,
}

/// How an order's joins resolve, each ref of the fact by its own kind, in
/// ref order. None when a join drops the order.
fn join_row(row: &[Datum], dims: &Dims, fact: &Fact) -> Option<JoinRow> {
    let mut joined = Vec::with_capacity(fact.refs.len());
    for (index, reference) in fact.refs.iter().enumerate() {
        let key = match index {
            CUSTOMERS | TIERS | BLOCKED => &row[CUSTOMER],
            _ => &row[PRODUCT],
        };
        let found = matching_row(dims, reference.dim.as_str(), key);
        let kept = match reference.kind {
            RefKind::Left => true,
            RefKind::Inner | RefKind::Semi => found.is_some(),
            RefKind::Anti => found.is_none(),
        };
        if !kept {
            return None;
        }
        joined.push(found);
    }
    Some(joined)
}

/// The dim row under `key`: none for a null key, which joins nothing.
fn matching_row(dims: &Dims, dim: &str, key: &Datum) -> Option<Vec<Datum>> {
    if *key == Datum::Null {
        return None;
    }
    dims.get(dim)?.get(std::slice::from_ref(key)).cloned()
}

/// The one column of the dim row a join matched, null if it matched none.
fn joined_value(joined: &JoinRow, join: usize) -> Datum {
    match &joined[join] {
        Some(matched) => matched[0].clone(),
        None => Datum::Null,
    }
}

/// A key's value for one order and its join row.
fn value(row: &[Datum], joined: &JoinRow, key: &Identifier) -> Datum {
    match key.as_str() {
        "customer" => row[CUSTOMER].clone(),
        "product" => row[PRODUCT].clone(),
        "country" => joined_value(joined, CUSTOMERS),
        "label" => joined_value(joined, TIERS),
        "tag" => joined_value(joined, TAGS),
        other => panic!("no key {other}"),
    }
}

/// Whether one view row passes every condition of `filter`.
fn passes(row: &[Datum], joined: &JoinRow, filter: &[Condition]) -> bool {
    for condition in filter {
        if !holds(&value(row, joined, &condition.key), &condition.values) {
            return false;
        }
    }
    true
}

/// The values of the ask's keys for one view row.
fn group_key(ask: &Ask, row: &[Datum], joined: &JoinRow, at: i64) -> Vec<Datum> {
    let mut key = Vec::with_capacity(ask.keys.len());
    for ask_key in &ask.keys {
        key.push(match ask_key {
            AskKey::Key(name) if name.as_str() != "bucket" => value(row, joined, name),
            bucket => bucket_key(bucket, HOUR_WIDTH, at),
        });
    }
    key
}

/// The reference answer: the ask over the raw rows joined as the dims
/// are.
pub fn reference(spec: &Spec, ask: &Ask, rows: &[Vec<Datum>], dims: &Dims) -> Answer {
    let fact = spec.fact("orders").unwrap();
    let mut groups: BTreeMap<Vec<Datum>, Vec<ViewRow<'_>>> = BTreeMap::new();
    if ask.keys.is_empty() {
        groups.insert(Vec::new(), Vec::new());
    }
    for row in rows {
        let Datum::Int(at) = row[AT] else { continue };
        if !in_range(ask, at) {
            continue;
        }
        let Some(joined) = join_row(row, dims, fact) else {
            continue;
        };
        if !passes(row, &joined, &fact.filter) || !passes(row, &joined, &ask.filter) {
            continue;
        }
        let key = group_key(ask, row, &joined, at);
        groups
            .entry(key)
            .or_default()
            .push(ViewRow { order: row, joined });
    }
    let mut answer_rows = Vec::with_capacity(groups.len());
    for (keys, group) in groups {
        let mut values = Vec::with_capacity(ask.measures.len());
        for name in &ask.measures {
            values.push(reference_value(
                fact.measure(name.as_str()).unwrap(),
                &group,
            ));
        }
        answer_rows.push(AnswerRow { keys, values });
    }
    Answer {
        columns: answer_columns(ask),
        rows: answer_rows,
    }
}

/// The ask's keys, then its measures, over unscaled columns: a variance
/// or deviation keeps its places past them.
fn answer_columns(ask: &Ask) -> Vec<AnswerColumn> {
    let mut columns = Vec::with_capacity(ask.keys.len() + ask.measures.len());
    for key in &ask.keys {
        columns.push(AnswerColumn {
            name: key.to_string(),
            scale: 0,
            is_time: key.name().as_str() == "bucket",
        });
    }
    for name in &ask.measures {
        let scale = match name.as_str() {
            "q_var" | "q_sd_pop" => SPREAD_PLACES,
            _ => 0,
        };
        columns.push(AnswerColumn {
            name: name.to_string(),
            scale,
            is_time: false,
        });
    }
    columns
}

/// One measure over the view rows of a group, as SQL works it out.
fn reference_value(measure: &Measure, group: &[ViewRow<'_>]) -> Value {
    let mut rows = Vec::new();
    for row in group {
        if passes(row.order, &row.joined, &measure.filter) {
            rows.push(row.order);
        }
    }
    if let Aggregate::Avg(_) = measure.aggregate {
        unreachable!("no average here");
    }
    // The view's one count of distinct values is of the products; every
    // other measure reads the quantity, or whether it is even.
    let quantities = ints_at(&rows, QUANTITY);
    let mut products = HashSet::new();
    for row in &rows {
        if row[PRODUCT] != Datum::Null {
            products.insert(&row[PRODUCT]);
        }
    }
    let group = GroupInputs {
        rows: rows.len(),
        not_null: quantities.len(),
        ints: quantities,
        bools: bools_at(&rows, EVEN),
        distinct: products.len(),
    };
    aggregate_value(&measure.aggregate, group)
}

/// The store's answer to `ask` is the reference's over `rows`.
pub fn check(loaded: &Loaded, rows: &[Vec<Datum>], ask: &Ask) {
    assert_eq!(
        loaded.store.ask(ask).unwrap(),
        reference(&loaded.spec, ask, rows, &loaded.dims),
        "{ask:?}"
    );
}
