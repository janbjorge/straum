//! Every join kind at once, inner, left, semi (`EXISTS`) and anti (`NOT
//! EXISTS`), over a shop's orders: dim rows come, move and go, and each
//! view still equals PostgreSQL's.

use super::references::*;
use super::support::*;

/// A shop with every join kind at once, under a standing `WHERE`. Orders
/// join to customers, which may lack a key, and to the tier of the
/// customer. A promo on the sku keeps an order, and a block on the customer
/// drops it. A second view of the same orders keeps every row. Each dim key
/// is unique, and can be null.
const SHOP: &str = "
CREATE TABLE $S.customers (id int UNIQUE, country text);
CREATE TABLE $S.tiers (customer_id int UNIQUE, label text);
CREATE TABLE $S.promos (sku int UNIQUE, note text);
CREATE TABLE $S.blocked (id int UNIQUE, reason text);
CREATE TABLE $S.orders (
    id int PRIMARY KEY,
    at timestamptz,
    customer_id int,
    sku int,
    qty int,
    status text,
    gift boolean
);
ALTER TABLE $S.customers REPLICA IDENTITY FULL;
ALTER TABLE $S.tiers REPLICA IDENTITY FULL;
ALTER TABLE $S.promos REPLICA IDENTITY FULL;
ALTER TABLE $S.blocked REPLICA IDENTITY FULL;
ALTER TABLE $S.orders REPLICA IDENTITY FULL;
CREATE PUBLICATION $S FOR TABLE $S.customers, $S.tiers, $S.promos, $S.blocked, $S.orders;
";

/// `c.id`, the key of an inner-joined dim, reads `o.customer_id`. Each
/// join column is a key, so an ask reads the keyed cells. The offers view
/// has bound cells.
const PAID_SPEC: &str = "
CREATE VIEW paid AS
SELECT buckets(o.at, '1 hour', '1 day') AS bucket,
       o.status AS status,
       o.sku AS sku,
       c.id AS customer,
       c.country AS country,
       t.label AS label,
       count(*) AS orders,
       sum(o.qty) AS qty,
       max(o.qty) AS qty_max,
       avg(o.qty) AS qty_avg,
       count(DISTINCT o.qty) AS sizes,
       count(*) FILTER (WHERE c.country = 'NO') AS norwegian,
       bool_and(o.gift) AS all_gifts,
       bool_or(o.gift) AS any_gift
FROM $S.orders AS o
INNER JOIN $S.customers AS c ON c.id = o.customer_id
LEFT OUTER JOIN $S.tiers AS t ON t.customer_id = o.customer_id
WHERE EXISTS (SELECT 1 FROM $S.promos AS p WHERE p.sku = o.sku)
  AND NOT EXISTS (SELECT 1 FROM $S.blocked AS b WHERE b.id = o.customer_id)
  AND o.status IN ('paid', 'shipped')
  AND c.country IN ('NO', 'SE', 'DK')
GROUP BY 1, 2, 3, 4, 5, 6;
";

const OFFERS_SPEC: &str = "
CREATE VIEW offers AS
SELECT buckets(o.at, '1 hour', '1 day') AS bucket,
       c.country AS country,
       p.note AS note,
       count(*) AS orders,
       sum(o.qty) AS qty,
       min(o.qty) AS qty_min,
       bool_or(o.gift) FILTER (WHERE c.country = 'NO') AS norwegian_gift
FROM $S.orders AS o
LEFT OUTER JOIN $S.customers AS c ON c.id = o.customer_id
LEFT OUTER JOIN $S.promos AS p ON p.sku = o.sku
GROUP BY 1, 2, 3;
";

/// The shop specs' references, the paid view's then the offers view's: each
/// by bucket, and the paid view by country and label over a window that
/// cuts the day bucket `START` begins, against the raw rows joined as the
/// view says.
fn shop_oracles() -> ShopReferences {
    const PAID: [&str; 8] = [
        "orders",
        "qty",
        "qty_max",
        "qty_avg",
        "sizes",
        "norwegian",
        "all_gifts",
        "any_gift",
    ];
    let paid = Reference {
        sql: format!(
            "SELECT extract(epoch FROM bucket)::int8, status, sku, customer, country, label,
                    orders, qty, qty_max, round(qty_avg, 6), sizes, norwegian, all_gifts, any_gift
               FROM ({}) v",
            body(PAID_SPEC, "paid")
        ),
        ask: ask(
            "paid",
            &PAID,
            &["bucket", "status", "sku", "customer", "country", "label"],
        ),
        scales: vec![0; 14],
    };
    let offers = Reference {
        sql: format!(
            "SELECT extract(epoch FROM bucket)::int8, country, note, orders, qty, qty_min,
                    norwegian_gift
               FROM ({}) v",
            body(OFFERS_SPEC, "offers")
        ),
        ask: ask(
            "offers",
            &["orders", "qty", "qty_min", "norwegian_gift"],
            &["bucket", "country", "note"],
        ),
        scales: vec![0; 7],
    };
    let window = Reference {
        sql: format!(
            "SELECT c.country, t.label, count(*), sum(o.qty), max(o.qty), round(avg(o.qty), 6),
                    count(DISTINCT o.qty), count(*) FILTER (WHERE c.country = 'NO'),
                    bool_and(o.gift), bool_or(o.gift)
               FROM $S.orders o
               JOIN $S.customers c ON c.id = o.customer_id
               LEFT JOIN $S.tiers t ON t.customer_id = o.customer_id
              WHERE EXISTS (SELECT 1 FROM $S.promos p WHERE p.sku = o.sku)
                AND NOT EXISTS (SELECT 1 FROM $S.blocked b WHERE b.id = o.customer_id)
                AND o.status IN ('paid', 'shipped')
                AND c.country IN ('NO', 'SE', 'DK')
                AND o.at >= to_timestamp({WINDOW_FROM}) AND o.at < to_timestamp({WINDOW_TO})
              GROUP BY 1, 2"
        ),
        ask: in_window(ask("paid", &PAID, &["country", "label"])),
        scales: vec![0; 10],
    };
    ShopReferences {
        paid: vec![paid, window],
        offers: vec![offers],
    }
}

/// The references of the paid view and of the offers view.
struct ShopReferences {
    paid: Vec<Reference>,
    offers: Vec<Reference>,
}

/// Every join kind answers as PostgreSQL's view does, through dim rows
/// that come, move and go.
#[test]
fn every_join_kind_matches_postgresql() {
    let pg = postgres();
    let mut db = Db::new(&pg, "shop", SHOP);
    let mut rng = Rng::new(31);
    fill_the_shop(&mut db, &mut rng);
    let mut paid = db.writer(PAID_SPEC);
    let mut offers = db.writer(OFFERS_SPEC);
    started(&mut paid);
    started(&mut offers);
    let references = shop_oracles();
    compare(&mut db, paid.app(), &references.paid).expect("ready");
    compare(&mut db, offers.app(), &references.offers).expect("ready");

    for change in shop_changes(&mut rng) {
        db.run(&change);
        applied(&mut paid);
        applied(&mut offers);
        compare_after(&mut db, paid.app(), &references.paid, &change);
        compare_after(&mut db, offers.app(), &references.offers, &change);
    }
}

/// The unique index of a dim goes while Straum follows it. The row that
/// repeats a key stops Straum, and the next start asks for the index.
#[test]
fn a_repeated_dim_key_stops_straum() {
    let pg = postgres();
    let mut db = Db::new(&pg, "repeated", SHOP);
    db.run("INSERT INTO $S.customers VALUES (1, 'NO')");
    let mut writer = db.writer(OFFERS_SPEC);
    started(&mut writer);
    db.run("ALTER TABLE $S.customers DROP CONSTRAINT customers_id_key");
    db.run("INSERT INTO $S.customers VALUES (1, 'SE')");
    assert_eq!(
        writer.step().unwrap_err().to_string(),
        "a change no longer fits customers: row has a key that dim customers already holds; \
         the key needs a unique index"
    );
    let error = db.writer(OFFERS_SPEC).step().unwrap_err().to_string();
    assert!(
        error.contains("dim customers: Straum needs a unique index on the key (id)"),
        "{error}"
    );
}

/// Customer 8 has no row; customer 4 has no tier and sku 5 no promo;
/// customer 3 is blocked. Each dim holds a null key, which joins no order.
/// Then 300 orders, some with no customer or no sku.
fn fill_the_shop(db: &mut Db, rng: &mut Rng) {
    db.run(
        "INSERT INTO $S.customers VALUES
           (1, 'NO'), (2, 'SE'), (3, 'NO'), (4, 'DK'), (5, 'FI'), (6, NULL), (7, 'NO'),
           (NULL, 'NO'), (NULL, 'SE');
         INSERT INTO $S.tiers VALUES (1, 'bronze'), (2, 'silver'), (3, 'gold'), (7, 'gold'),
                                     (NULL, 'gold');
         INSERT INTO $S.promos VALUES (1, 'two for one'), (2, 'sale'), (3, NULL), (4, 'sale'),
                                      (NULL, 'sale');
         INSERT INTO $S.blocked VALUES (3, 'fraud'), (NULL, 'fraud')",
    );
    for id in 0..300 {
        db.run(&rng.order(id));
    }
}

/// Twenty new orders, then changes to every table, each one commit.
fn shop_changes(rng: &mut Rng) -> Vec<String> {
    let mut changes = Vec::new();
    for id in 300..320 {
        changes.push(rng.order(id));
    }
    let statements = [
        // A dim row moves, under an inner join and a standing WHERE.
        "UPDATE $S.customers SET country = 'SE' WHERE id = 1",
        // A row comes for a customer without one, one goes, and one
        // commit puts another row under a key.
        "INSERT INTO $S.customers VALUES (8, 'DK')",
        "DELETE FROM $S.customers WHERE id = 7",
        "DELETE FROM $S.customers WHERE id = 4; INSERT INTO $S.customers VALUES (4, 'NO')",
        // One more null key, a key that comes to be null, and null keys
        // that go or come to be a key.
        "INSERT INTO $S.customers VALUES (NULL, 'DK')",
        "UPDATE $S.customers SET id = NULL WHERE id = 2",
        "DELETE FROM $S.customers WHERE id IS NULL AND country = 'NO'",
        "UPDATE $S.customers SET id = 2 WHERE id IS NULL AND country = 'DK'",
        // Under a left join: a label changes, a tier moves to a customer
        // without one, and a tier goes.
        "UPDATE $S.tiers SET label = 'platinum' WHERE customer_id = 7",
        "UPDATE $S.tiers SET customer_id = 4 WHERE customer_id = 2",
        "DELETE FROM $S.tiers WHERE customer_id = 1",
        // Semi and anti: a promo for the sku without one, a promo gone, a
        // customer blocked and one unblocked.
        "INSERT INTO $S.promos VALUES (5, 'late')",
        "DELETE FROM $S.promos WHERE sku = 1",
        "INSERT INTO $S.blocked VALUES (1, 'chargeback')",
        "DELETE FROM $S.blocked WHERE id = 3",
        // Fact rows move across the WHERE, the joins and out.
        "UPDATE $S.orders SET status = 'paid' WHERE id % 3 = 0",
        // The last false of a cell goes, and a true comes to be null.
        "UPDATE $S.orders SET gift = true WHERE id % 2 = 0 AND NOT gift",
        "UPDATE $S.orders SET gift = NULL WHERE id % 5 = 0 AND gift",
        "UPDATE $S.orders SET customer_id = 8 WHERE id % 7 = 0",
        "UPDATE $S.orders SET sku = 1 WHERE id % 5 = 0",
        "DELETE FROM $S.orders WHERE id % 11 = 0",
        // A dim key moves, a dim is emptied and filled again.
        "UPDATE $S.customers SET id = 7 WHERE id = 5",
        "TRUNCATE $S.tiers",
        "INSERT INTO $S.tiers VALUES (1, 'bronze'), (2, 'silver'), (NULL, 'silver again')",
    ];
    for statement in statements {
        changes.push(statement.to_owned());
    }
    changes
}
