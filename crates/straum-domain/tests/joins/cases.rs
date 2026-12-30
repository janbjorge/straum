//! Hand-made join cases over two customers, two products and a few dim
//! rows: each test builds a store, asks it, checks the answer by hand and
//! against the reference, then changes a dim and asks again.

use crate::common::{condition, lit, text};
use crate::reference::check;
use crate::view::{
    BLOCKED, Dims, HOUR, KINDS, Kinds, Loaded, PROMOS, Replaced, START, Shape, TAGS, ask, load,
    order, spec,
};
use straum_domain::{AnswerRow, Ask, Condition, Datum, Literal, RefKind, Value};

/// Two customers, one in a tier and one not; product 1 with a tag, 2
/// with none; product 1 on promo; customer 2 blocked.
fn small_dims() -> Dims {
    let mut dims = Dims::new();
    for (dim, key, attributes) in [
        ("customers", 1, vec![text("NO")]),
        ("customers", 2, vec![text("SE")]),
        ("tiers", 1, vec![text("gold")]),
        ("tags", 1, vec![text("red")]),
        ("promos", 1, vec![text("x")]),
        ("blocked", 2, vec![text("y")]),
    ] {
        let rows = dims.entry(dim).or_default();
        rows.insert(vec![Datum::Int(key)], attributes);
    }
    dims
}

/// A store over [`small_dims`] and the orders given.
fn small(kinds: Kinds, filter: Vec<Condition>, orders: &[Vec<Datum>]) -> Loaded {
    load(spec(kinds, filter, Shape::ByKeys), small_dims(), orders)
}

/// An order at [`START`] of customer, product and quantity, all present.
fn order_of(customer: i64, product: i64, quantity: i64) -> Vec<Datum> {
    order(
        START,
        Datum::Int(customer),
        Datum::Int(product),
        Datum::Int(quantity),
    )
}

/// A row of an answer by one text key, of two integer measures.
fn text_row(key: &str, first: i128, second: i128) -> AnswerRow {
    AnswerRow {
        keys: vec![text(key)],
        values: vec![Value::Int(first), Value::Int(second)],
    }
}

/// A row of an answer by one key, of one integer measure.
fn key_row(key: Datum, value: i128) -> AnswerRow {
    AnswerRow {
        keys: vec![key],
        values: vec![Value::Int(value)],
    }
}

/// A row of an answer without keys: the measures asked.
fn values(loaded: &Loaded, ask: &Ask) -> Vec<Value> {
    loaded.store.ask(ask).unwrap().rows[0].values.clone()
}

/// One key's value in an answer, and its one measure.
#[derive(Debug, PartialEq)]
struct Labelled {
    key: Datum,
    value: Value,
}

fn labelled(key: Datum, value: i128) -> Labelled {
    Labelled {
        key,
        value: Value::Int(value),
    }
}

/// The answer to `ask`, an ask of one measure by one key.
fn labels(loaded: &Loaded, ask: &Ask) -> Vec<Labelled> {
    let mut labels = Vec::new();
    for row in loaded.store.ask(ask).unwrap().rows {
        labels.push(Labelled {
            key: row.keys[0].clone(),
            value: row.values[0].clone(),
        });
    }
    labels
}

/// The kinds of [`KINDS`] with promos and blocked as left joins, so they
/// drop no order.
fn with_left_promos_and_blocked() -> Kinds {
    let mut kinds = KINDS;
    kinds[PROMOS] = RefKind::Left;
    kinds[BLOCKED] = RefKind::Left;
    kinds
}

/// An inner join keeps the orders with a tag; a left join keeps every
/// order, those without a tag under null.
#[test]
fn inner_keeps_matched_rows_and_left_keeps_all() {
    let orders = [order_of(1, 1, 5), order_of(1, 2, 7)];
    let mut kinds = with_left_promos_and_blocked();
    let loaded = small(kinds, vec![], &orders);
    // Product 1 has a tag; product 2 has none.
    let by_tag = ask(&["n", "q"], &["tag"], vec![]);
    assert_eq!(
        loaded.store.ask(&by_tag).unwrap().rows,
        [text_row("red", 1, 5)]
    );
    assert_eq!(
        values(&loaded, &ask(&["n", "q"], &[], vec![])),
        [Value::Int(1), Value::Int(5)]
    );
    check(&loaded, &orders, &by_tag);

    kinds[TAGS] = RefKind::Left;
    let loaded = small(kinds, vec![], &orders);
    assert_eq!(
        loaded.store.ask(&by_tag).unwrap().rows,
        [
            AnswerRow {
                keys: vec![Datum::Null],
                values: vec![Value::Int(1), Value::Int(7)]
            },
            text_row("red", 1, 5),
        ]
    );
    assert_eq!(
        values(&loaded, &ask(&["n", "q"], &[], vec![])),
        [Value::Int(2), Value::Int(12)]
    );
    check(&loaded, &orders, &by_tag);
}

/// A semi join keeps an order when a row matches, and drops it when none
/// does; an anti join is the opposite.
#[test]
fn semi_keeps_the_matched_and_anti_the_unmatched() {
    let orders = [order_of(1, 1, 5), order_of(2, 2, 7)];
    // Only semi and anti join, so the counts are theirs alone.
    let mut kinds = KINDS;
    kinds[TAGS] = RefKind::Left;
    let mut loaded = small(kinds, vec![], &orders);
    let count = ask(&["n", "q"], &[], vec![]);
    // Order 1: on promo, customer not blocked. Order 2: no promo.
    assert_eq!(values(&loaded, &count), [Value::Int(1), Value::Int(5)]);
    check(&loaded, &orders, &count);
    // Blocking customer 1 drops the order; unblocking customer 2 still
    // leaves order 2 off promo.
    loaded.add_dim("blocked", vec![Datum::Int(1)], vec![text("y")]);
    assert_eq!(values(&loaded, &count), [Value::Int(0), Value::Null]);
    loaded.remove_dim("blocked", &[Datum::Int(2)], &[text("y")]);
    assert_eq!(values(&loaded, &count), [Value::Int(0), Value::Null]);
    loaded.add_dim("promos", vec![Datum::Int(2)], vec![text("x")]);
    assert_eq!(values(&loaded, &count), [Value::Int(1), Value::Int(7)]);
    check(&loaded, &orders, &count);

    // Swapped: semi on blocked, anti on promos.
    kinds[PROMOS] = RefKind::Anti;
    kinds[BLOCKED] = RefKind::Semi;
    let loaded = small(kinds, vec![], &orders);
    assert_eq!(values(&loaded, &count), [Value::Int(1), Value::Int(7)]);
    check(&loaded, &orders, &count);
}

/// A left join reads its dim as it is now: a customer's tier label, null
/// when the customer has no tier.
#[test]
fn a_label_follows_its_dim() {
    let orders = [order_of(1, 1, 5), order_of(2, 1, 7), order_of(3, 1, 9)];
    let mut kinds = with_left_promos_and_blocked();
    kinds[TAGS] = RefKind::Left;
    let mut loaded = small(kinds, vec![], &orders);
    let by_label = ask(&["q"], &["label"], vec![]);
    // Customer 1 is gold; 2 and 3 have no tier.
    assert_eq!(
        labels(&loaded, &by_label),
        [labelled(Datum::Null, 16), labelled(text("gold"), 5)]
    );
    check(&loaded, &orders, &by_label);
    // The tier relabelled, then one for customer 2, then the first gone:
    // each moves the answer at once.
    loaded.replace_dim(Replaced {
        dim: "tiers",
        key: Datum::Int(1),
        old: vec![text("gold")],
        new: vec![text("vip")],
    });
    assert_eq!(
        labels(&loaded, &by_label),
        [labelled(Datum::Null, 16), labelled(text("vip"), 5)]
    );
    loaded.add_dim("tiers", vec![Datum::Int(2)], vec![text("vip")]);
    assert_eq!(
        labels(&loaded, &by_label),
        [labelled(Datum::Null, 9), labelled(text("vip"), 12)]
    );
    check(&loaded, &orders, &by_label);
    // Filtered on the label too.
    let vip = ask(&["n"], &[], vec![condition("label", vec![lit("vip")])]);
    assert_eq!(values(&loaded, &vip), [Value::Int(2)]);
    loaded.remove_dim("tiers", &[Datum::Int(1)], &[text("vip")]);
    assert_eq!(values(&loaded, &vip), [Value::Int(1)]);
    check(&loaded, &orders, &vip);
}

/// The view's `WHERE` drops rows from every measure of every ask, and
/// follows the dim when it names a dim column.
#[test]
fn where_drops_rows_from_every_ask() {
    let orders = [
        order_of(1, 1, 5),
        order_of(2, 2, 7),
        order(START + HOUR, Datum::Int(3), Datum::Int(2), Datum::Int(9)),
    ];
    let mut kinds = with_left_promos_and_blocked();
    kinds[TAGS] = RefKind::Left;
    let filter = vec![
        condition("country", vec![lit("NO"), lit("SE")]),
        condition("product", vec![Literal::Int(2)]),
    ];
    let mut loaded = small(kinds, filter, &orders);
    let all = ask(&["n", "q"], &[], vec![]);
    assert_eq!(values(&loaded, &all), [Value::Int(1), Value::Int(7)]);
    let by_customer = ask(&["n"], &["customer"], vec![]);
    assert_eq!(
        loaded.store.ask(&by_customer).unwrap().rows,
        [key_row(Datum::Int(2), 1)]
    );
    check(&loaded, &orders, &all);
    check(&loaded, &orders, &by_customer);
    // Customer 3 gets a row in NO: its order now passes.
    loaded.add_dim("customers", vec![Datum::Int(3)], vec![text("NO")]);
    assert_eq!(values(&loaded, &all), [Value::Int(2), Value::Int(16)]);
    check(&loaded, &orders, &all);
    // Without the WHERE every order counts.
    let loaded = small(kinds, vec![], &orders);
    assert_eq!(values(&loaded, &all), [Value::Int(3), Value::Int(21)]);
    check(&loaded, &orders, &all);
}

/// A null key joins nothing, on the side of the order and on the side of
/// the dim: a left join reads null, and an inner or semi join keeps
/// nothing.
#[test]
fn null_keys_join_nothing() {
    let orders = [
        order(START, Datum::Null, Datum::Int(1), Datum::Int(5)),
        order(START, Datum::Int(1), Datum::Null, Datum::Int(7)),
    ];
    let mut kinds = with_left_promos_and_blocked();
    let mut loaded = small(kinds, vec![], &orders);
    for tag in ["lost", "gone"] {
        loaded.add_dim("tags", vec![Datum::Null], vec![text(tag)]);
    }
    // Inner on tags: the null product keeps nothing; the null customer's
    // order has a tag.
    let all = ask(&["n"], &[], vec![]);
    assert_eq!(values(&loaded, &all), [Value::Int(1)]);
    check(&loaded, &orders, &all);
    let by = ask(&["n"], &["country", "label", "tag"], vec![]);
    check(&loaded, &orders, &by);

    kinds[TAGS] = RefKind::Left;
    kinds[PROMOS] = RefKind::Semi;
    let mut loaded = small(kinds, vec![], &orders);
    for note in ["x", "y"] {
        loaded.add_dim("promos", vec![Datum::Null], vec![text(note)]);
    }
    assert_eq!(values(&loaded, &all), [Value::Int(1)]);
    check(&loaded, &orders, &all);
}

/// Joined on its `by` keys alone, a fact keeps no bound cells: they
/// would be as many as its keyed cells. An ask reads the keyed cells
/// through the dims as they are, once each, passing over the cells an
/// inner, semi or anti join drops.
#[test]
fn joins_on_by_keys_keep_no_bound_cells() {
    let orders = [order_of(1, 1, 5), order_of(1, 2, 7), order_of(2, 1, 9)];
    let spec = spec(KINDS, vec![], Shape::ByKeys);
    let mut loaded = load(spec, small_dims(), &orders);
    assert_eq!(loaded.store.cells("orders"), Some(3));
    assert_eq!(loaded.store.bound_cells("orders"), None);
    // Product 2 has no tag and is on no promo; customer 2 is blocked.
    let by_tag = ask(&["n", "q"], &["tag"], vec![]);
    assert_eq!(
        loaded.store.ask(&by_tag).unwrap().rows,
        [text_row("red", 1, 5)]
    );
    check(&loaded, &orders, &by_tag);
    // The next ask reads the dims as they are then.
    for (dim, attribute) in [("tags", "big"), ("promos", "x")] {
        loaded.add_dim(dim, vec![Datum::Int(2)], vec![text(attribute)]);
    }
    assert_eq!(
        loaded.store.ask(&by_tag).unwrap().rows,
        [text_row("big", 1, 7), text_row("red", 1, 5)]
    );
    loaded.remove_dim("blocked", &[Datum::Int(2)], &[text("y")]);
    assert_eq!(
        loaded.store.ask(&by_tag).unwrap().rows,
        [text_row("big", 1, 7), text_row("red", 2, 14)]
    );
    check(&loaded, &orders, &by_tag);
    assert_eq!(loaded.store.bound_cells("orders"), None);
}

/// A max and a min in a view joined on its `by` keys, which answers from
/// its keyed cells: the largest order leaving reveals the next, and a
/// customer who moves takes their orders' ends to the new country.
#[test]
fn a_max_over_joined_keys_follows_deletes_and_dims() {
    let mut orders = vec![
        order_of(1, 1, 5),
        order_of(1, 1, 9),
        order_of(1, 2, 7),
        order_of(2, 1, 3),
    ];
    let kinds = [RefKind::Left; 5];
    let spec = spec(kinds, vec![], Shape::ByKeys);
    let mut loaded = load(spec, small_dims(), &orders);
    assert_eq!(loaded.store.bound_cells("orders"), None);
    let ends = ask(&["q_max", "q_min"], &["country"], vec![]);
    assert_eq!(
        loaded.store.ask(&ends).unwrap().rows,
        [text_row("NO", 9, 5), text_row("SE", 3, 3)]
    );
    check(&loaded, &orders, &ends);

    let largest = orders.remove(1);
    loaded.store.remove_row("orders", &largest).unwrap();
    assert_eq!(
        loaded.store.ask(&ends).unwrap().rows,
        [text_row("NO", 7, 5), text_row("SE", 3, 3)]
    );
    check(&loaded, &orders, &ends);

    loaded.replace_dim(Replaced {
        dim: "customers",
        key: Datum::Int(1),
        old: vec![text("NO")],
        new: vec![text("SE")],
    });
    assert_eq!(
        loaded.store.ask(&ends).unwrap().rows,
        [text_row("SE", 7, 3)]
    );
    check(&loaded, &orders, &ends);
}

/// Joined on a column no `by` key reads, a fact keeps bound cells, fewer
/// than its keyed cells where dim rows read alike.
#[test]
fn a_join_off_the_by_keys_keeps_fewer_bound_cells() {
    let orders = [order_of(1, 1, 5), order_of(1, 2, 5), order_of(1, 3, 5)];
    let kinds = [RefKind::Left; 5];
    let mut dims = small_dims();
    for (product, tag) in [(2, "red"), (3, "big")] {
        let tags = dims.get_mut("tags").unwrap();
        tags.insert(vec![Datum::Int(product)], vec![text(tag)]);
    }
    dims.remove("promos");
    let spec = spec(kinds, vec![], Shape::Bound);
    let loaded = load(spec, dims, &orders);
    // A cell a product; products 1 and 2 are both red.
    assert_eq!(loaded.store.cells("orders"), Some(3));
    assert_eq!(loaded.store.bound_cells("orders"), Some(2));
    let by_tag = ask(&["n"], &["tag"], vec![]);
    assert_eq!(
        loaded.store.ask(&by_tag).unwrap().rows,
        [key_row(text("big"), 1), key_row(text("red"), 2)]
    );
    check(&loaded, &orders, &by_tag);
}

/// A join reads its dim once per join code. Later cells of the same code
/// read alike, for matched keys and unmatched keys.
#[test]
fn later_cells_of_a_join_code_read_the_same_dim_row() {
    // Separate hour buckets put each `(customer, product)` pair in
    // distinct cells, so later buckets hit the memo of the join.
    let orders = [
        order(START, Datum::Int(1), Datum::Int(1), Datum::Int(2)),
        order(START + HOUR, Datum::Int(1), Datum::Int(1), Datum::Int(3)),
        order(
            START + 2 * HOUR,
            Datum::Int(1),
            Datum::Int(1),
            Datum::Int(4),
        ),
        order(START, Datum::Int(2), Datum::Int(2), Datum::Int(5)),
        order(START + HOUR, Datum::Int(2), Datum::Int(2), Datum::Int(6)),
        order(START, Datum::Int(99), Datum::Int(99), Datum::Int(7)),
        order(START + HOUR, Datum::Int(99), Datum::Int(99), Datum::Int(8)),
    ];
    let left = small([RefKind::Left; 5], vec![], &orders);
    let by_tag = ask(&["n", "q"], &["tag"], vec![]);
    assert_eq!(
        left.store.ask(&by_tag).unwrap().rows,
        [
            AnswerRow {
                keys: vec![Datum::Null],
                values: vec![Value::Int(4), Value::Int(26)],
            },
            text_row("red", 3, 9),
        ]
    );
    check(&left, &orders, &by_tag);
    let by_tier = ask(&["n"], &["label"], vec![]);
    assert_eq!(
        left.store.ask(&by_tier).unwrap().rows,
        [key_row(Datum::Null, 4), key_row(text("gold"), 3)]
    );
    check(&left, &orders, &by_tier);

    let mut inner_kinds = [RefKind::Left; 5];
    inner_kinds[TAGS] = RefKind::Inner;
    let inner = small(inner_kinds, vec![], &orders);
    assert_eq!(
        inner.store.ask(&by_tag).unwrap().rows,
        [text_row("red", 3, 9)]
    );
    check(&inner, &orders, &by_tag);
}
