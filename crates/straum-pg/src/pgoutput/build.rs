//! Builders of pgoutput messages for the tests of `decode` and `pgoutput`.

use super::{Message, Relation, RelationColumn, Tuple};

/// A Relation for `public.<name>`, with a column for each `(name, type
/// OID)` and no type modifier.
pub(crate) fn relation(id: u32, name: &str, columns: &[(&str, u32)]) -> Message<'static> {
    let mut relation_columns = Vec::new();
    for &(name, type_oid) in columns {
        relation_columns.push(RelationColumn {
            name: name.into(),
            type_oid,
            typmod: -1,
        });
    }
    Message::Relation(Relation {
        id,
        schema: "public".into(),
        name: name.into(),
        columns: relation_columns,
    })
}

/// An Insert of `new` into the relation `relation`.
pub(crate) fn insert(relation: u32, new: Tuple<'_>) -> Message<'_> {
    Message::Insert { relation, new }
}
