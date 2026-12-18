//! The spec: the views a user declares, as plain data. Straum SQL is
//! read into these types by `straum-notation`; [`Spec::new`] then checks
//! them and reports every error it finds as a [`SpecError`], which
//! `spec_error.rs` holds. A view
//! (`Fact`) counts the rows of one table, its fact table, by its keys and
//! time buckets; a dim (`Dim`) is a table a view joins through a ref
//! (`Ref`). The store reads a checked spec to lay out its cells.

use std::collections::HashSet;
use std::fmt;

use crate::aggregate::Aggregate;
use crate::identifier::Identifier;
use crate::spec_error::{JoinError, SpecError, ViaColumn};
use crate::width::Width;

/// Seconds per day. The narrowest width divides it, so its buckets lie
/// alike in every day; each wider width is a multiple of the one before.
const DAY: u32 = 86_400;

/// A `schema.table` in PostgreSQL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Table {
    pub schema: Identifier,
    pub name: Identifier,
}

/// A table facts join to by key, any number of rows per key. Straum holds
/// it projected to its key and the columns the views read, kept current
/// from the stream, and an ask reads a dim's values through a cell's join
/// columns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dim {
    pub name: Identifier,
    pub table: Table,
    /// One column or more; a row is named by their values together.
    pub key: Vec<Identifier>,
    /// Every column any ref reads of it.
    pub attributes: Vec<Identifier>,
    /// The columns written `alias.column::text`: read as the text
    /// PostgreSQL prints for them, whatever their type there.
    pub as_text: Vec<Identifier>,
}

impl Dim {
    /// The columns a row of this dim carries, in order: the key columns,
    /// then the attributes.
    // Borrows the names; callers count or walk them once, so no list is
    // built for them.
    pub fn columns(&self) -> impl Iterator<Item = &Identifier> {
        self.key.iter().chain(&self.attributes)
    }
}

/// A view: one `CREATE VIEW` of the spec, counting the rows of its fact
/// table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fact {
    pub name: Identifier,
    pub table: Table,
    pub time: Time,
    /// In join order: a ref joined through another comes after it.
    pub refs: Vec<Ref>,
    pub by_keys: Vec<ByKey>,
    pub measures: Vec<Measure>,
    /// The view's `WHERE`: a row counts, for every measure, only when
    /// every condition holds.
    pub filter: Vec<Condition>,
    /// The columns written `alias.column::text`: read as the text
    /// PostgreSQL prints for them, whatever their type there.
    pub as_text: Vec<Identifier>,
}

/// A rollup key a fact row gives: a column's value, or whether a column
/// is null, which a nullable column such as `completed` means by. Every
/// key has the name the view gives it with `AS`, which is what asks use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ByKey {
    /// `column AS name`.
    Column {
        column: Identifier,
        name: Identifier,
    },
    /// `(column IS NULL) AS name`, or `IS NOT NULL` when `negated`: a
    /// boolean key whatever the column's type.
    IsNull {
        column: Identifier,
        name: Identifier,
        negated: bool,
    },
}

impl ByKey {
    /// The name asks use for the key.
    pub fn name(&self) -> &Identifier {
        match self {
            ByKey::Column { name, .. } | ByKey::IsNull { name, .. } => name,
        }
    }

    /// The fact column the key reads.
    pub(crate) fn column(&self) -> &Identifier {
        match self {
            ByKey::Column { column, .. } | ByKey::IsNull { column, .. } => column,
        }
    }

    /// The part of the rollup key this key gives.
    pub(crate) fn key_part(&self) -> KeyPart<'_> {
        match self {
            ByKey::Column { column, .. } => KeyPart::Column(column),
            ByKey::IsNull {
                column, negated, ..
            } => KeyPart::IsNull {
                column,
                negated: *negated,
            },
        }
    }
}

/// The view's time: the name the view gives its buckets, the column
/// they divide, and the bucket widths kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Time {
    /// The name an ask groups and bounds the buckets by.
    pub name: Identifier,
    pub column: Identifier,
    /// The narrowest width, the one every row is put in a bucket of.
    pub width: Width,
    /// Wider bucket widths kept beside `width`, narrowest first. Each is a
    /// whole multiple of the width before it, so one of its buckets is made
    /// of whole buckets of every narrower width.
    pub wider: Vec<Width>,
    /// The widths kept only for a time, narrowest first: each width from
    /// the narrowest on, up to some width short of the widest.
    pub retained: Vec<Retention>,
}

/// A width whose buckets are kept only for `kept_for`, a whole multiple
/// of the next wider width, back from the latest time the store was
/// advanced to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Retention {
    pub width: Width,
    pub kept_for: Width,
}

/// A join from the fact, or from a dim already joined, to a dim's key,
/// column for column, of any cardinality. The fact-side via columns are
/// rollup keys, so a cell is keyed by the dim rows it points at; the
/// dim's values are read from its projection when asked, as the dim is
/// then, so a dim change moves every answer at once. A key with several
/// rows repeats the cell once per row, as PostgreSQL repeats the fact
/// row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ref {
    pub alias: Identifier,
    pub dim: Identifier,
    pub kind: RefKind,
    /// In the dim's key order.
    pub via: Vec<Via>,
    /// The dim columns this ref reads, each under the name asks use;
    /// none for a semi or anti join.
    pub reads: Vec<Attribute>,
}

/// What the join keeps of a fact row, as SQL's join kinds do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RefKind {
    /// Every row, once per dim row matched, with null dim values when
    /// none is: `LEFT OUTER JOIN`.
    Left,
    /// Rows with a match, once per dim row matched: `INNER JOIN`.
    Inner,
    /// Rows with a match, once: `WHERE EXISTS (...)`.
    Semi,
    /// Rows without a match, once: `WHERE NOT EXISTS (...)`.
    Anti,
}

/// What a join makes of one fact row, given whether its key finds a dim row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum JoinRows {
    /// No row.
    Dropped,
    /// One row, with no dim row.
    Once,
    /// One row for each dim row found.
    Each,
}

impl RefKind {
    /// What a join of this kind makes of a row whose key finds a dim row
    /// when `found`, and none when not.
    #[inline]
    pub(crate) fn rows(self, found: bool) -> JoinRows {
        match (self, found) {
            (RefKind::Left | RefKind::Anti, false) | (RefKind::Semi, true) => JoinRows::Once,
            (RefKind::Left | RefKind::Inner, true) => JoinRows::Each,
            (RefKind::Inner | RefKind::Semi, false) | (RefKind::Anti, true) => JoinRows::Dropped,
        }
    }

    /// Whether a row can stay once per dim row it finds, so more than once.
    #[inline]
    pub(crate) fn repeats(self) -> bool {
        matches!(self, RefKind::Left | RefKind::Inner)
    }

    /// Whether the join keeps each row, whatever its key finds.
    #[inline]
    pub(crate) fn keeps_every_row(self) -> bool {
        matches!(self, RefKind::Left)
    }
}

/// A column a join reads its key from: the fact's, or a column of a dim
/// joined before, which that dim's projection then carries.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Via {
    Fact(Identifier),
    Attribute {
        /// A ref before this one.
        through: RefIndex,
        column: Identifier,
    },
}

/// A position among [`Fact::refs`], in join order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RefIndex(pub usize);

/// `alias.column AS name`: a dim column a ref reads, and what asks call
/// it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attribute {
    pub name: Identifier,
    pub column: Identifier,
}

/// A named aggregate of the view, with its own `FILTER`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Measure {
    pub name: Identifier,
    pub aggregate: Aggregate,
    /// A row counts only when every condition holds.
    pub filter: Vec<Condition>,
}

/// `key = value`, or `key in (values)` with more than one value, `key`
/// being a name the view gives a key; see [`Fact::resolve`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Condition {
    pub key: Identifier,
    pub values: Vec<Literal>,
}

/// A constant in a filter, or a parameter of an ask.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Literal {
    Int(i64),
    Text(String),
    Bool(bool),
    /// A number with digits after the point, exactly as written: `units`
    /// in units of `10^-scale`, so `20.50` is 2050 at scale 2.
    Decimal {
        units: i128,
        scale: u32,
    },
}

/// What a name in a view points at.
// Borrows from the fact it was resolved in, which outlives it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key<'a> {
    ByKey(&'a ByKey),
    /// An attribute a ref reads. A ref has no value of its own: asks name
    /// its attributes, or the fact columns it joins on.
    Attribute(&'a Ref, &'a Attribute),
}

/// One part of the rollup key: a fact column's value, whether a fact
/// column is null, or the time bucket.
// Borrows the fact's column names, so comparing parts copies no text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyPart<'a> {
    Column(&'a Identifier),
    IsNull {
        column: &'a Identifier,
        negated: bool,
    },
    Bucket,
}

impl Fact {
    /// The ref at `index`.
    pub fn reference(&self, index: RefIndex) -> &Ref {
        &self.refs[index.0]
    }

    /// The `by` keys, then every ref's fact-side via columns in ref
    /// order, each part once, then the time bucket.
    pub fn rollup_key(&self) -> Vec<KeyPart<'_>> {
        let mut parts = self.by_parts();
        for column in self.fact_vias() {
            let part = KeyPart::Column(column);
            if !parts.contains(&part) {
                parts.push(part);
            }
        }
        parts.push(KeyPart::Bucket);
        parts
    }

    /// The `by` keys' parts, each once.
    pub(crate) fn by_parts(&self) -> Vec<KeyPart<'_>> {
        let mut parts: Vec<KeyPart<'_>> = Vec::new();
        for by in &self.by_keys {
            let part = by.key_part();
            if !parts.contains(&part) {
                parts.push(part);
            }
        }
        parts
    }

    /// Whether every ref joins on fact columns, none through another dim.
    pub(crate) fn is_direct(&self) -> bool {
        for join in &self.refs {
            for via in &join.via {
                if let Via::Attribute { .. } = via {
                    return false;
                }
            }
        }
        true
    }

    /// Whether a ref's via column is a part of the rollup key that no
    /// `by` key is. Only then are the cells finer than the `by` keys, and
    /// cells keyed by the dim columns fewer (ADR-0006).
    pub fn vias_add_parts(&self) -> bool {
        self.rollup_key().len() > self.by_parts().len() + 1
    }

    /// The fact columns the refs join on, in ref order, a column as often
    /// as it is joined on.
    pub fn fact_vias(&self) -> Vec<&Identifier> {
        let mut columns = Vec::new();
        for join in &self.refs {
            for via in &join.via {
                if let Via::Fact(column) = via {
                    columns.push(column);
                }
            }
        }
        columns
    }

    /// Every ref's attributes, each with its ref, in ref order.
    pub fn attributes(&self) -> Vec<(&Ref, &Attribute)> {
        let mut attributes = Vec::new();
        for join in &self.refs {
            for attribute in &join.reads {
                attributes.push((join, attribute));
            }
        }
        attributes
    }

    /// The columns a row of this fact is read from, in order: the time
    /// column, the columns the `by` keys read in rollup-key order, the via
    /// columns of the refs, then the measure inputs, each column once.
    pub fn columns(&self) -> Vec<Identifier> {
        let mut read: Vec<&Identifier> = Vec::new();
        for by in &self.by_keys {
            read.push(by.column());
        }
        read.extend(self.fact_vias());
        for measure in &self.measures {
            if let Some(input) = measure.aggregate.input() {
                read.push(input);
            }
        }
        let mut columns: Vec<Identifier> = vec![self.time.column.clone()];
        for column in read {
            if !columns.contains(column) {
                columns.push(column.clone());
            }
        }
        columns
    }

    /// The measure of that name, if the view has one.
    pub fn measure(&self, name: &str) -> Option<&Measure> {
        for measure in &self.measures {
            if measure.name.as_str() == name {
                return Some(measure);
            }
        }
        None
    }

    /// The key the view names so: a `by` key, or an attribute a ref
    /// reads. Keys and attributes share one namespace.
    pub fn resolve(&self, name: &Identifier) -> Option<Key<'_>> {
        for by in &self.by_keys {
            if by.name() == name {
                return Some(Key::ByKey(by));
            }
        }
        for join in &self.refs {
            for attribute in &join.reads {
                if attribute.name == *name {
                    return Some(Key::Attribute(join, attribute));
                }
            }
        }
        None
    }

    /// Every name an ask may group or filter by, keys then attributes.
    pub fn keys(&self) -> Vec<&Identifier> {
        let mut names = Vec::new();
        for by in &self.by_keys {
            names.push(by.name());
        }
        for join in &self.refs {
            for attribute in &join.reads {
                names.push(&attribute.name);
            }
        }
        names
    }

    /// Every key an ask may group by: the time, then [`Fact::keys`].
    pub fn key_names(&self) -> Vec<&Identifier> {
        let mut names = vec![&self.time.name];
        names.extend(self.keys());
        names
    }

    /// Whether `name` is a key an ask may group by: one of
    /// [`Fact::keys`], or the view's time.
    pub(crate) fn names_key(&self, name: &Identifier) -> bool {
        self.key_names().contains(&name)
    }
}

/// A view's `CREATE VIEW` statement as the spec's text wrote it, the
/// comments before it kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Definition {
    pub view: Identifier,
    pub text: String,
}

/// Every dim and view of a spec, checked to fit together.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Spec {
    dims: Vec<Dim>,
    facts: Vec<Fact>,
}

impl Spec {
    /// Column types and keys are checked against PostgreSQL elsewhere.
    pub fn new(dims: Vec<Dim>, facts: Vec<Fact>) -> Result<Spec, Vec<SpecError>> {
        let mut errors = Vec::new();

        let mut declared: Vec<&Identifier> = Vec::new();
        for dim in &dims {
            declared.push(&dim.name);
        }
        for fact in &facts {
            declared.push(&fact.name);
        }
        let mut names = HashSet::new();
        for name in declared {
            if !names.insert(name) {
                errors.push(SpecError::Duplicate {
                    scope: None,
                    name: name.clone(),
                });
            }
        }
        for dim in &dims {
            check_dim(dim, &mut errors);
        }
        for fact in &facts {
            check_fact(fact, &dims, &mut errors);
        }

        if errors.is_empty() {
            Ok(Spec { dims, facts })
        } else {
            Err(errors)
        }
    }

    /// Every dim, in declaration order.
    pub fn dims(&self) -> &[Dim] {
        &self.dims
    }

    /// Every view, in declaration order.
    pub fn facts(&self) -> &[Fact] {
        &self.facts
    }

    /// Every table the spec reads, each once, though a fact and a dim may
    /// read the same one: the dims' first, then the facts', in
    /// declaration order.
    pub fn tables(&self) -> Vec<&Table> {
        let mut tables: Vec<&Table> = Vec::new();
        for dim in &self.dims {
            if !tables.contains(&&dim.table) {
                tables.push(&dim.table);
            }
        }
        for fact in &self.facts {
            if !tables.contains(&&fact.table) {
                tables.push(&fact.table);
            }
        }
        tables
    }

    /// The views' names, grouped by the fact table they read, so a load
    /// reads a table once for every view of it. Groups come in the order
    /// of their first view, and a group's names in declaration order.
    pub fn facts_by_table(&self) -> Vec<Vec<Identifier>> {
        let mut tables: Vec<&Table> = Vec::new();
        let mut groups: Vec<Vec<Identifier>> = Vec::new();
        for fact in &self.facts {
            let mut index = tables.len();
            for (at, table) in tables.iter().enumerate() {
                if **table == fact.table {
                    index = at;
                }
            }
            if index == tables.len() {
                tables.push(&fact.table);
                groups.push(Vec::new());
            }
            groups[index].push(fact.name.clone());
        }
        groups
    }

    /// The dim of that name, if the spec has one.
    pub fn dim(&self, name: &str) -> Option<&Dim> {
        find_dim(&self.dims, name)
    }

    /// The view of that name, if the spec has one.
    pub fn fact(&self, name: &str) -> Option<&Fact> {
        for fact in &self.facts {
            if fact.name.as_str() == name {
                return Some(fact);
            }
        }
        None
    }
}

fn check_dim(dim: &Dim, errors: &mut Vec<SpecError>) {
    if dim.key.is_empty() {
        errors.push(SpecError::NoKey {
            dim: dim.name.clone(),
        });
    }
    let mut columns = HashSet::new();
    for column in dim.columns() {
        if !columns.insert(column) {
            errors.push(SpecError::Duplicate {
                scope: Some(dim.name.clone()),
                name: column.clone(),
            });
        }
    }
}

fn check_fact(fact: &Fact, dims: &[Dim], errors: &mut Vec<SpecError>) {
    check_time(fact, errors);
    // The time, `by` keys, attributes refs read and measures share one
    // namespace, since an ask names each by its name alone.
    let mut keys: HashSet<&Identifier> = HashSet::new();
    keys.insert(&fact.time.name);
    check_by(fact, &mut keys, errors);
    let mut ref_names = HashSet::new();
    for (position, join) in fact.refs.iter().enumerate() {
        if !ref_names.insert(&join.alias) {
            errors.push(SpecError::Duplicate {
                scope: Some(fact.name.clone()),
                name: join.alias.clone(),
            });
        }
        check_ref(fact, RefIndex(position), dims, &mut keys, errors);
    }
    check_measures(fact, &mut keys, errors);
}

fn check_time(fact: &Fact, errors: &mut Vec<SpecError>) {
    let name = &fact.name;
    let seconds = fact.time.width.seconds;
    if seconds == 0 || !DAY.is_multiple_of(seconds) {
        errors.push(SpecError::BadWidth {
            fact: name.clone(),
            seconds,
        });
    }
    let mut below = fact.time.width;
    for &bucket in &fact.time.wider {
        if bucket.seconds <= below.seconds || !bucket.seconds.is_multiple_of(below.seconds) {
            errors.push(SpecError::BadBucket {
                fact: name.clone(),
                seconds: bucket.seconds,
                below: below.seconds,
            });
        }
        below = bucket;
    }
    check_retained(fact, errors);
}

/// The `n`th retention is for the `n`th width kept, so the retained
/// widths run on from the narrowest; each is kept for whole buckets of
/// the next wider width, and no shorter than the one before it.
fn check_retained(fact: &Fact, errors: &mut Vec<SpecError>) {
    let time = &fact.time;
    let mut kept = Vec::with_capacity(1 + time.wider.len());
    kept.push(time.width);
    kept.extend_from_slice(&time.wider);
    let mut narrower: Option<Width> = None;
    for (place, retention) in time.retained.iter().enumerate() {
        let fact = fact.name.clone();
        let width = retention.width;
        let Some(position) = place_of(&kept, width) else {
            errors.push(SpecError::RetainedNotKept { fact, width });
            continue;
        };
        let Some(&wider) = kept.get(position + 1) else {
            errors.push(SpecError::RetainedWidest { fact, width });
            continue;
        };
        if position != place {
            errors.push(SpecError::RetentionGap { fact, width });
            continue;
        }
        let kept_for = retention.kept_for;
        if kept_for.seconds < wider.seconds || !kept_for.seconds.is_multiple_of(wider.seconds) {
            errors.push(SpecError::RetentionNotMultiple {
                fact: fact.clone(),
                width,
                kept_for,
                wider,
            });
        }
        if let Some(narrower_kept_for) = narrower
            && kept_for.seconds < narrower_kept_for.seconds
        {
            errors.push(SpecError::RetentionShorter {
                fact,
                width,
                kept_for,
                narrower_kept_for,
            });
        }
        narrower = Some(kept_for);
    }
}

/// Where `width` is among the widths `kept`.
fn place_of(kept: &[Width], width: Width) -> Option<usize> {
    for (place, candidate) in kept.iter().enumerate() {
        if *candidate == width {
            return Some(place);
        }
    }
    None
}

// `'a`, here and in the checks below: the set of names taken borrows them
// from the fact, so checking copies none.
fn check_by<'a>(fact: &'a Fact, keys: &mut HashSet<&'a Identifier>, errors: &mut Vec<SpecError>) {
    let name = &fact.name;
    for by in &fact.by_keys {
        if *by.column() == fact.time.column {
            errors.push(match by {
                ByKey::Column { column, .. } => SpecError::TimeAsKey {
                    fact: name.clone(),
                    column: column.clone(),
                },
                ByKey::IsNull {
                    column, name: key, ..
                } => SpecError::NullTime {
                    fact: name.clone(),
                    name: key.clone(),
                    column: column.clone(),
                },
            });
        }
        if !keys.insert(by.name()) {
            errors.push(SpecError::Duplicate {
                scope: Some(name.clone()),
                name: by.name().clone(),
            });
        }
    }
}

/// The error `error` of the join `join` of `fact`.
fn join_error(fact: &Fact, join: &Ref, error: JoinError) -> SpecError {
    SpecError::Join {
        fact: fact.name.clone(),
        join: join.alias.clone(),
        error,
    }
}

fn check_ref<'a>(
    fact: &'a Fact,
    position: RefIndex,
    dims: &[Dim],
    keys: &mut HashSet<&'a Identifier>,
    errors: &mut Vec<SpecError>,
) {
    check_vias(fact, position, dims, errors);
    let join = fact.reference(position);
    let dim = check_ref_dim(fact, join, dims, errors);
    check_ref_kind(fact, join, errors);
    check_reads(fact, join, dim, keys, errors);
}

fn check_vias(fact: &Fact, position: RefIndex, dims: &[Dim], errors: &mut Vec<SpecError>) {
    let join = fact.reference(position);
    let mut seen = HashSet::new();
    for via in &join.via {
        if !seen.insert(via) {
            let column = ViaColumn::new(via, &fact.refs);
            errors.push(join_error(fact, join, JoinError::ViaReused { column }));
        }
        let Via::Attribute { through, column } = via else {
            continue;
        };
        if let Some(parent) = fact.refs.get(through.0)
            && *through < position
            && let RefKind::Semi | RefKind::Anti = parent.kind
        {
            let error = JoinError::ThroughExists {
                through: parent.alias.clone(),
                kind: parent.kind,
            };
            errors.push(join_error(fact, join, error));
        } else if !carried_before(fact, position, dims, *through, column) {
            let error = JoinError::ChainColumn {
                column: ViaColumn::new(via, &fact.refs),
            };
            errors.push(join_error(fact, join, error));
        }
    }
}

// A chain reads its key from a ref joined before it, whose dim must have
// the column.
fn carried_before(
    fact: &Fact,
    position: RefIndex,
    dims: &[Dim],
    through: RefIndex,
    column: &Identifier,
) -> bool {
    if through >= position {
        return false;
    }
    let parent = fact.reference(through);
    let Some(dim) = find_dim(dims, parent.dim.as_str()) else {
        return false;
    };
    dim.attributes.contains(column)
}

fn find_dim<'d>(dims: &'d [Dim], name: &str) -> Option<&'d Dim> {
    for dim in dims {
        if dim.name.as_str() == name {
            return Some(dim);
        }
    }
    None
}

fn check_ref_dim<'d>(
    fact: &Fact,
    join: &Ref,
    dims: &'d [Dim],
    errors: &mut Vec<SpecError>,
) -> Option<&'d Dim> {
    let Some(dim) = find_dim(dims, join.dim.as_str()) else {
        let error = JoinError::UnknownDim {
            dim: join.dim.clone(),
        };
        errors.push(join_error(fact, join, error));
        return None;
    };
    if dim.key.len() != join.via.len() {
        let error = JoinError::KeyLength {
            via: join.via.len(),
            dim: dim.name.clone(),
            key: dim.key.len(),
        };
        errors.push(join_error(fact, join, error));
    }
    Some(dim)
}

fn check_ref_kind(fact: &Fact, join: &Ref, errors: &mut Vec<SpecError>) {
    let reads = !join.reads.is_empty();
    match join.kind {
        RefKind::Left | RefKind::Inner if !reads => {
            errors.push(join_error(fact, join, JoinError::ReadsNothing));
        }
        RefKind::Semi | RefKind::Anti if reads => {
            let error = JoinError::ReadsColumns { kind: join.kind };
            errors.push(join_error(fact, join, error));
        }
        _ => {}
    }
}

fn check_reads<'a>(
    fact: &'a Fact,
    join: &'a Ref,
    dim: Option<&Dim>,
    keys: &mut HashSet<&'a Identifier>,
    errors: &mut Vec<SpecError>,
) {
    // A column may be read under two names, as a fact column may key
    // two `by` keys: each name is a key of its own.
    for attribute in &join.reads {
        if let Some(dim) = dim {
            check_read(fact, join, dim, &attribute.column, errors);
        }
        if !keys.insert(&attribute.name) {
            errors.push(SpecError::Duplicate {
                scope: Some(fact.name.clone()),
                name: attribute.name.clone(),
            });
        }
    }
}

/// A ref reads an attribute of its dim. A key column is no attribute:
/// the projection holds no value of it, and the via column has it.
fn check_read(
    fact: &Fact,
    join: &Ref,
    dim: &Dim,
    column: &Identifier,
    errors: &mut Vec<SpecError>,
) {
    if dim.key.contains(column) {
        let error = JoinError::ReadsKey {
            column: column.clone(),
        };
        errors.push(join_error(fact, join, error));
    } else if !dim.attributes.contains(column) {
        let error = JoinError::UnknownAttribute {
            attribute: column.clone(),
            dim: dim.name.clone(),
        };
        errors.push(join_error(fact, join, error));
    }
}

/// Measures share the key namespace too: an ask names both alike.
fn check_measures<'a>(
    fact: &'a Fact,
    keys: &mut HashSet<&'a Identifier>,
    errors: &mut Vec<SpecError>,
) {
    let name = &fact.name;
    if fact.measures.is_empty() {
        errors.push(SpecError::NoMeasures { fact: name.clone() });
    }
    for measure in &fact.measures {
        if !keys.insert(&measure.name) {
            errors.push(SpecError::Duplicate {
                scope: Some(name.clone()),
                name: measure.name.clone(),
            });
        }
        check_filter(fact, Some(&measure.name), &measure.filter, errors);
    }
    check_filter(fact, None, &fact.filter, errors);
}

/// Every condition of `filter`, a measure's or else the view's, names a
/// key of the view.
fn check_filter(
    fact: &Fact,
    measure: Option<&Identifier>,
    filter: &[Condition],
    errors: &mut Vec<SpecError>,
) {
    for condition in filter {
        if fact.resolve(&condition.key).is_none() {
            errors.push(SpecError::UnknownKey {
                fact: fact.name.clone(),
                measure: measure.cloned(),
                key: condition.key.clone(),
            });
        }
    }
}

impl fmt::Display for RefKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            RefKind::Left => "a left outer join",
            RefKind::Inner => "an inner join",
            RefKind::Semi => "a semi join",
            RefKind::Anti => "an anti join",
        })
    }
}
