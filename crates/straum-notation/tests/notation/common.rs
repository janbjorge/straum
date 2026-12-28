//! Names, conditions and keys as the domain spells them, and `BASE`, the
//! correct view that most tests edit.

use std::fmt;

use straum_domain::{AskError, Attribute, ByKey, Condition, Identifier, KeyPart, Literal, Spec};
use straum_notation::describe_ask_error;

/// 2024-01-01, 00:00 UTC.
pub const JAN: i64 = 1_704_067_200;
/// 2024-02-01, 00:00 UTC.
pub const FEB: i64 = 1_706_745_600;

/// One fact `t` with a ref `z`.
pub const BASE: &str = "CREATE VIEW t AS
SELECT buckets(f.at, '1 hour') AS bucket,
       f.a AS a, f.z_id AS z_id, z.name AS name, count(*) AS n
FROM public.t AS f
LEFT OUTER JOIN public.z AS z ON z.id = f.z_id
GROUP BY 1, 2, 3, 4";

/// `BASE` with its first `from` replaced by `to`.
pub fn base(from: &str, to: &str) -> String {
    edit(BASE, from, to)
}

/// `text` with its first `from` replaced by `to`; a `from` it lacks is a
/// broken case, not a pass.
pub fn edit(text: &str, from: &str, to: &str) -> String {
    assert!(text.contains(from), "{from}");
    text.replacen(from, to, 1)
}

/// A name the tests know is valid.
pub fn id(name: &str) -> Identifier {
    Identifier::new(name).unwrap()
}

/// `key IN (values)`, as the domain holds it.
pub fn condition(key: &str, values: Vec<Literal>) -> Condition {
    Condition {
        key: id(key),
        values,
    }
}

/// A key over the fact column of the same name.
pub fn by_key(name: &str) -> ByKey {
    ByKey::Column {
        column: id(name),
        name: id(name),
    }
}

/// A dim column read under the name `name`.
pub fn attribute(name: &str, column: &str) -> Attribute {
    Attribute {
        name: id(name),
        column: id(column),
    }
}

/// Each ask error as a client reads it.
pub fn described(errors: &[AskError]) -> Vec<String> {
    let mut lines = Vec::with_capacity(errors.len());
    for error in errors {
        lines.push(describe_ask_error(error));
    }
    lines
}

/// Each error as printed.
// Any printable errors: the walker's or the spec's.
pub fn strings(items: &[impl fmt::Display]) -> Vec<String> {
    let mut lines = Vec::new();
    for item in items {
        lines.push(item.to_string());
    }
    lines
}

/// The rollup key as text: column names, null-ness tests and `bucket`.
pub fn key_text(spec: &Spec, fact: &str) -> Vec<String> {
    let mut texts = Vec::new();
    for part in spec.fact(fact).unwrap().rollup_key() {
        texts.push(key_part_text(part));
    }
    texts
}

fn key_part_text(part: KeyPart) -> String {
    match part {
        KeyPart::Column(column) => column.to_string(),
        KeyPart::IsNull { column, negated } => {
            format!("{column} is {}null", if negated { "not " } else { "" })
        }
        KeyPart::Bucket => "bucket".into(),
    }
}
